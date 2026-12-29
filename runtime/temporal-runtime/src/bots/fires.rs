//! Schedule and poll trigger fires. `BotTriggerFireWorkflow` runs one of
//! these per Schedule action; the trigger row is re-read at fire time, so a
//! stale Schedule can never admit stale configuration. Refusals — the
//! trigger is gone, something is disabled or closed, the breaker tripped,
//! the poll failed — are results the workflow records, not activity
//! failures; only runtime problems raise a retryable activity error.

use std::time::Duration;

use api::{
    BotEventDocument, BotId, BotTriggerDisabledReason, BotTriggerId, BotTriggerKind,
    BotTriggerSpec, CredentialLeaseParams, PollCursorSpec, PollCursorState, PollHttpAuth,
    PollHttpMethod, PollSource,
};
use bots::{
    BotError, BotRecord, BotRefusalCode, BotStore, BotTriggerRecord, BotTriggerStore,
    ids::{poll_event_id, schedule_event_id},
    poll::{
        MAX_POLL_CONSECUTIVE_FAILURES, PollItem, diff_poll_items, extract_poll_items,
        parse_poll_payload, poll_item_summary,
    },
};
use serde_json::{Map, Value, json};
use temporal_workflow::bots::*;
use temporalio_sdk::activities::ActivityError;

use super::{
    admission::{AdmitTriggerOutcome, StoreBotEventInput},
    now_ms,
};
use crate::gateway::GatewayAgentApi;

/// Wall-clock budget of one HTTP poll request, body included.
pub const HTTP_POLL_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest payload a poll source may hand back.
pub const MAX_POLL_PAYLOAD_BYTES: usize = 1024 * 1024;

fn retryable(error: impl Into<anyhow::Error>) -> ActivityError {
    ActivityError::from(error.into())
}

// ── Refusals ────────────────────────────────────────────────────────────────

/// Why a fire delivers nothing. The reason string is what the workflow
/// records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FireRefusal {
    /// Bot or trigger gone, or the trigger is not of the fired kind.
    TriggerMissing,
    TriggerDisabled,
    BotDisabled,
    BotClosed,
    BreakerTripped,
    /// The poll source could not be fetched or parsed; the streak counted.
    PollFailed,
    /// The streak reached its cap and the trigger disabled itself.
    PollDisabled,
}

impl FireRefusal {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::TriggerMissing => "trigger_missing",
            Self::TriggerDisabled => "trigger_disabled",
            Self::BotDisabled => "bot_disabled",
            Self::BotClosed => "bot_closed",
            Self::BreakerTripped => "breaker_tripped",
            Self::PollFailed => "poll_failed",
            Self::PollDisabled => "poll_disabled",
        }
    }
}

/// The row-level checks every fire makes before touching anything: the
/// trigger belongs to the bot with the fired kind, and nothing is closed
/// or disabled. Closed is terminal and reads first.
pub(crate) fn fire_refusal(
    bot: &BotRecord,
    trigger: &BotTriggerRecord,
    kind: BotTriggerKind,
) -> Option<FireRefusal> {
    if trigger.bot_id != bot.bot_id || trigger.kind() != kind {
        return Some(FireRefusal::TriggerMissing);
    }
    if bot.is_closed() {
        Some(FireRefusal::BotClosed)
    } else if !trigger.enabled() {
        Some(FireRefusal::TriggerDisabled)
    } else if !bot.document.enabled {
        Some(FireRefusal::BotDisabled)
    } else {
        None
    }
}

/// Load the bot and trigger a fire names and run the shared refusals,
/// the flood breaker included (a tripped breaker disables the trigger and
/// drops its Schedule on the way).
async fn load_fire_target(
    api: &GatewayAgentApi,
    request: &BotTriggerFireRequest,
    kind: BotTriggerKind,
) -> Result<Result<(BotRecord, BotTriggerRecord), FireRefusal>, ActivityError> {
    let store = api.store();
    let bot = match store.read_bot(&request.bot_id).await {
        Ok(bot) => bot,
        Err(BotError::BotNotFound { .. }) => return Ok(Err(FireRefusal::TriggerMissing)),
        Err(error) => return Err(retryable(error)),
    };
    let trigger = match store
        .read_bot_trigger(&request.bot_id, &request.trigger_id)
        .await
    {
        Ok(trigger) => trigger,
        Err(BotError::TriggerNotFound { .. }) => {
            // The reconciliation sweep looks at existing triggers only.
            drop_schedule(api, &request.bot_id, &request.trigger_id).await;
            return Ok(Err(FireRefusal::TriggerMissing));
        }
        Err(error) => return Err(retryable(error)),
    };
    if let Some(refusal) = fire_refusal(&bot, &trigger, kind) {
        return Ok(Err(refusal));
    }
    match api.check_trigger_breaker(&bot, &trigger).await {
        Ok(()) => Ok(Ok((bot, trigger))),
        Err(BotError::Refused {
            code: BotRefusalCode::BreakerTripped,
            ..
        }) => Ok(Err(FireRefusal::BreakerTripped)),
        Err(error) => Err(retryable(error)),
    }
}

/// Best-effort removal of a trigger's Schedule once the row is gone or says
/// that it must not fire again; the reconciliation sweep converges a row that
/// was missed.
async fn drop_schedule(api: &GatewayAgentApi, bot_id: &BotId, trigger_id: &BotTriggerId) {
    if let Err(error) = api.delete_bot_trigger_schedule(bot_id, trigger_id).await {
        tracing::warn!(
            target: "temporal_runtime",
            %bot_id,
            %trigger_id,
            %error,
            "delete trigger schedule after disable failed; reconciliation will retry"
        );
    }
}

// ── Schedule fires ──────────────────────────────────────────────────────────

/// The envelope of one schedule fire. The prompt carries everything the
/// session needs in a few lines; the machine data keeps only what filters
/// and replay can use.
pub(crate) fn schedule_event_document(
    trigger_id: &BotTriggerId,
    cron: Option<&str>,
    at_ms: Option<i64>,
    timezone: &str,
    summary: &str,
    scheduled_at_ms: i64,
) -> BotEventDocument {
    let mut data = Map::new();
    data.insert("trigger".to_owned(), json!(trigger_id));
    if let Some(cron) = cron {
        data.insert("cron".to_owned(), json!(cron));
    }
    if let Some(at_ms) = at_ms {
        data.insert("atMs".to_owned(), json!(at_ms));
    }
    data.insert("timezone".to_owned(), json!(timezone));
    data.insert("scheduledAtMs".to_owned(), json!(scheduled_at_ms));
    let summary = summary.trim();
    let summary = if summary.is_empty() {
        format!("scheduled trigger {trigger_id} fired")
    } else {
        summary.to_owned()
    };
    BotEventDocument {
        version: BotEventDocument::VERSION,
        kind: "schedule".to_owned(),
        source: format!("schedule:{trigger_id}"),
        occurred_at_ms: scheduled_at_ms,
        summary,
        data: Some(Value::Object(data)),
        headers: Default::default(),
        correlation_id: None,
        links: Vec::new(),
        sender: None,
        hops: 0,
        in_reply_to: None,
    }
}

pub async fn admit_schedule_event(
    api: &GatewayAgentApi,
    request: BotTriggerFireRequest,
) -> Result<BotScheduleFireResult, ActivityError> {
    let refused = |refusal: FireRefusal| BotScheduleFireResult::Refused {
        reason: refusal.reason().to_owned(),
    };
    let (bot, trigger) = match load_fire_target(api, &request, BotTriggerKind::Schedule).await? {
        Ok(target) => target,
        Err(refusal) => return Ok(refused(refusal)),
    };
    let BotTriggerSpec::Schedule {
        cron,
        at_ms,
        timezone,
        summary,
    } = &trigger.document.spec
    else {
        return Ok(refused(FireRefusal::TriggerMissing));
    };
    let one_shot = at_ms.is_some();
    let document = schedule_event_document(
        &trigger.trigger_id,
        cron.as_deref(),
        *at_ms,
        timezone,
        summary,
        request.scheduled_at_ms,
    );
    // A retried fire reuses the stored row's identity so #N stays stable.
    // Schedule triggers carry no filter, route, or coalescing: the event
    // goes to the main session as is.
    let event_id = schedule_event_id(&trigger.trigger_id, request.scheduled_at_ms);
    let mut input = StoreBotEventInput::new(event_id.clone(), document);
    input.trigger_id = Some(trigger.trigger_id.clone());
    let stored = match api.store_bot_event(&bot, input).await {
        Ok(stored) => stored,
        Err(BotError::Refused {
            code: BotRefusalCode::BotClosed,
            ..
        }) => return Ok(refused(FireRefusal::BotClosed)),
        Err(error) => return Err(retryable(error)),
    };
    if one_shot {
        // It has fired: the trigger reads as spent and cannot fire again.
        api.store()
            .disable_bot_trigger(
                &bot.bot_id,
                &trigger.trigger_id,
                BotTriggerDisabledReason::OneShot,
                now_ms(),
            )
            .await
            .map_err(retryable)?;
        drop_schedule(api, &bot.bot_id, &trigger.trigger_id).await;
    }
    Ok(BotScheduleFireResult::Admitted {
        event_id,
        duplicate: stored.duplicate,
    })
}

// ── Poll fires ──────────────────────────────────────────────────────────────

/// The cursor after a failed fire — the streak incremented, everything
/// else kept — and whether the trigger crossed the disable threshold.
pub(crate) fn poll_failure_state(
    state: Option<&PollCursorState>,
    now_ms: i64,
) -> (PollCursorState, bool) {
    let mut next = state.cloned().unwrap_or_default();
    next.consecutive_failures = next.consecutive_failures.saturating_add(1);
    next.last_polled_at_ms = Some(now_ms);
    let disable = next.consecutive_failures >= MAX_POLL_CONSECUTIVE_FAILURES;
    (next, disable)
}

/// The credential header of an HTTP poll: `auth.header` (default
/// `authorization`) carrying the leased token under `auth.scheme` (default
/// `Bearer`; an empty scheme sends the token raw).
pub(crate) fn credential_header(auth: &PollHttpAuth, token: &str) -> (String, String) {
    let name = auth
        .header
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("authorization")
        .to_owned();
    (name, credential_header_value(token, auth.scheme.as_deref()))
}

pub(crate) fn credential_header_value(token: &str, scheme: Option<&str>) -> String {
    match scheme.map(str::trim) {
        None => format!("Bearer {token}"),
        Some("") => token.to_owned(),
        Some(scheme) => format!("{scheme} {token}"),
    }
}

/// The occurrence time of one polled item: a watermark cursor's field
/// when it is an ISO-8601 instant, otherwise the fire's nominal time.
pub(crate) fn item_occurred_at_ms(item: &Value, cursor: &PollCursorSpec, fallback_ms: i64) -> i64 {
    if let PollCursorSpec::Watermark { field } = cursor
        && let Some(Value::String(value)) = item.get(field)
        && let Ok(instant) = chrono::DateTime::parse_from_rfc3339(value)
    {
        return instant.timestamp_millis();
    }
    fallback_ms
}

/// The envelope of one newly seen poll item.
pub(crate) fn poll_item_document(
    trigger_id: &BotTriggerId,
    entry: &PollItem,
    cursor: &PollCursorSpec,
    fallback_ms: i64,
) -> BotEventDocument {
    BotEventDocument {
        version: BotEventDocument::VERSION,
        kind: "poll.item".to_owned(),
        source: format!("poll:{trigger_id}"),
        occurred_at_ms: item_occurred_at_ms(&entry.item, cursor, fallback_ms),
        summary: poll_item_summary(&entry.item, &entry.key),
        data: Some(entry.item.clone()),
        headers: Default::default(),
        correlation_id: None,
        links: Vec::new(),
        sender: None,
        hops: 0,
        in_reply_to: None,
    }
}

pub async fn poll_trigger(
    api: &GatewayAgentApi,
    request: BotTriggerFireRequest,
) -> Result<BotPollFireResult, ActivityError> {
    let refused = |refusal: FireRefusal| BotPollFireResult::Refused {
        reason: refusal.reason().to_owned(),
    };
    let (bot, trigger) = match load_fire_target(api, &request, BotTriggerKind::Poll).await? {
        Ok(target) => target,
        Err(refusal) => return Ok(refused(refusal)),
    };
    let BotTriggerSpec::Poll {
        source,
        items: items_path,
        cursor,
        ..
    } = &trigger.document.spec
    else {
        return Ok(refused(FireRefusal::TriggerMissing));
    };

    let payload = match fetch_poll_payload(api, source).await {
        Ok(payload) => payload,
        Err(message) => {
            return note_poll_failure(api, &bot, &trigger, &message).await;
        }
    };
    let items = match extract_poll_items(&payload, items_path.as_deref()) {
        Ok(items) => items,
        Err(message) => return note_poll_failure(api, &bot, &trigger, &message).await,
    };
    let store = api.store();
    let diff = diff_poll_items(&items, cursor, trigger.cursor.as_ref(), now_ms());
    if diff.baselined {
        // First contact: the cursor initializes from the current payload
        // and nothing delivers — a deep history must not flood the bot.
        store
            .set_bot_trigger_cursor(&bot.bot_id, &trigger.trigger_id, Some(diff.next_state))
            .await
            .map_err(retryable)?;
        tracing::info!(
            target: "temporal_runtime",
            bot_id = %bot.bot_id,
            trigger_id = %trigger.trigger_id,
            items = items.len(),
            "poll trigger baselined"
        );
        return Ok(BotPollFireResult::Polled {
            baselined: true,
            admitted: 0,
            filtered: 0,
        });
    }

    let mut admitted = 0;
    let mut filtered = 0;
    for entry in &diff.new_items {
        // Retried fires and overlapping polls converge on one row per item.
        let event_id = poll_event_id(&trigger.trigger_id, &entry.key);
        let document =
            poll_item_document(&trigger.trigger_id, entry, cursor, request.scheduled_at_ms);
        let input = StoreBotEventInput::new(event_id, document);
        match api.admit_trigger_event(&bot, &trigger, input).await {
            Ok(AdmitTriggerOutcome::Admitted(_)) => admitted += 1,
            // Filtered items advance the cursor but are deliberately not
            // stored: feeds where most items filter out would bury the
            // envelope store. The per-fire count keeps it observable.
            Ok(AdmitTriggerOutcome::Filtered { .. }) => filtered += 1,
            Err(BotError::Refused {
                code: BotRefusalCode::BotClosed,
                ..
            }) => return Ok(refused(FireRefusal::BotClosed)),
            Err(error) => return Err(retryable(error)),
        }
    }
    store
        .set_bot_trigger_cursor(&bot.bot_id, &trigger.trigger_id, Some(diff.next_state))
        .await
        .map_err(retryable)?;
    Ok(BotPollFireResult::Polled {
        baselined: false,
        admitted,
        filtered,
    })
}

/// Count the failed fire on the cursor and, past the streak cap, disable
/// the trigger and drop its Schedule for a human to look at.
async fn note_poll_failure(
    api: &GatewayAgentApi,
    bot: &BotRecord,
    trigger: &BotTriggerRecord,
    message: &str,
) -> Result<BotPollFireResult, ActivityError> {
    let now = now_ms();
    let (state, disable) = poll_failure_state(trigger.cursor.as_ref(), now);
    tracing::warn!(
        target: "temporal_runtime",
        bot_id = %bot.bot_id,
        trigger_id = %trigger.trigger_id,
        consecutive_failures = state.consecutive_failures,
        disable,
        message = %message,
        "poll fire failed"
    );
    let store = api.store();
    store
        .set_bot_trigger_cursor(&bot.bot_id, &trigger.trigger_id, Some(state))
        .await
        .map_err(retryable)?;
    if !disable {
        return Ok(BotPollFireResult::Refused {
            reason: FireRefusal::PollFailed.reason().to_owned(),
        });
    }
    store
        .disable_bot_trigger(
            &bot.bot_id,
            &trigger.trigger_id,
            BotTriggerDisabledReason::PollFailed,
            now,
        )
        .await
        .map_err(retryable)?;
    drop_schedule(api, &bot.bot_id, &trigger.trigger_id).await;
    Ok(BotPollFireResult::Refused {
        reason: FireRefusal::PollDisabled.reason().to_owned(),
    })
}

/// The payload of a poll source, or why there is none. That is a failed fire,
/// which counts on the cursor.
async fn fetch_poll_payload(api: &GatewayAgentApi, source: &PollSource) -> Result<Value, String> {
    let PollSource::Http {
        url,
        method,
        headers,
        auth,
        body,
    } = source;
    fetch_http_payload(api, url, method, headers, auth.as_ref(), body.as_deref()).await
}

// ── HTTP sources ────────────────────────────────────────────────────────────

/// Lease the poll's credential in-process through the auth broker; the
/// token never enters the trigger document or the event.
async fn lease_poll_credential(
    api: &GatewayAgentApi,
    auth: &PollHttpAuth,
) -> Result<String, String> {
    api.lease_bot_poll_credential(CredentialLeaseParams {
        credential_id: auth.credential_id.clone(),
        audience: auth.audience.clone(),
    })
    .await
    .map(|outcome| outcome.token)
    .map_err(|error| format!("lease credential {}: {}", auth.credential_id, error.message))
}

fn payload_too_large(label: &str) -> String {
    format!("poll {label} exceeds {MAX_POLL_PAYLOAD_BYTES} bytes")
}

/// Read a response body up to the payload cap.
async fn read_capped_body(mut response: reqwest::Response) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_POLL_PAYLOAD_BYTES as u64)
    {
        return Err(payload_too_large("response body"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("read poll response: {error}"))?
    {
        if bytes.len() + chunk.len() > MAX_POLL_PAYLOAD_BYTES {
            return Err(payload_too_large("response body"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Fetch the HTTP source with a wall-clock timeout and a size cap. The
/// non-secret headers ride on the request as authored (credential headers
/// were refused at put time); the leased credential is added last. One
/// retry with a fresh lease after a 401/403 covers a token that expired
/// between lease and use.
async fn fetch_http_payload(
    api: &GatewayAgentApi,
    url: &str,
    method: &PollHttpMethod,
    headers: &std::collections::BTreeMap<String, String>,
    auth: Option<&PollHttpAuth>,
    body: Option<&str>,
) -> Result<Value, String> {
    // A poll carries a leased credential to whatever the URL resolves to, so
    // it gets the same pinned client as outbound MCP: public addresses over
    // HTTPS unless the deployment lists the host or the network it resolves
    // into, and no redirects (a 3xx is a failed fire, not a forwarded token).
    let parsed = url::Url::parse(url).map_err(|error| format!("invalid poll URL: {error}"))?;
    let client = credentials::PinnedHttpPolicy::public_only()
        .with_private_access(api.private_networks().access(url, true))
        .with_timeout(HTTP_POLL_TIMEOUT)
        .client_for_url(&parsed)
        .await
        .map_err(|error| format!("poll URL refused: {error}"))?;
    let mut retried = false;
    loop {
        let mut request = match method {
            PollHttpMethod::Get => client.get(url),
            PollHttpMethod::Post => client.post(url),
        };
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(auth) = auth {
            let token = lease_poll_credential(api, auth).await?;
            let (name, value) = credential_header(auth, &token);
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(body) = body {
            request = request.body(body.to_owned());
        }
        let response = request
            .send()
            .await
            .map_err(|error| format!("poll request failed: {error}"))?;
        let status = response.status();
        if auth.is_some()
            && !retried
            && matches!(
                status,
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
            )
        {
            retried = true;
            continue;
        }
        if !status.is_success() {
            return Err(format!("poll source responded {status}"));
        }
        let bytes = read_capped_body(response).await?;
        return parse_poll_payload(&bytes, "response body");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::{BotDocument, BotId, BotTriggerDocument, ProfileId};

    const T0: i64 = 1_788_091_200_000; // 2026-08-30T12:00:00Z

    fn bot(enabled: bool, closed: bool) -> BotRecord {
        BotRecord {
            bot_id: BotId::new("triage"),
            revision: 1,
            document: BotDocument {
                display_name: None,
                description: None,
                profile_id: ProfileId::new("p"),
                brief: None,
                runs_per_day: None,
                breaker: None,
                routed_session_close_after_ms: None,
                self_config: false,
                emit: false,
                enabled,
            },
            event_seq: 0,
            closed_at_ms: closed.then_some(T0),
            closed_sessions: Vec::new(),
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    fn trigger(spec: BotTriggerSpec, enabled: bool) -> BotTriggerRecord {
        BotTriggerRecord {
            bot_id: BotId::new("triage"),
            trigger_id: BotTriggerId::new("nightly"),
            revision: 1,
            document: BotTriggerDocument {
                spec,
                filter: None,
                route: None,
                coalesce: None,
                deliver: None,
                session_close_after_ms: None,
                enabled,
            },
            secrets: Default::default(),
            disabled_reason: None,
            disabled_at_ms: None,
            last_filter_error: None,
            last_filter_error_at_ms: None,
            cursor: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    fn schedule_spec() -> BotTriggerSpec {
        BotTriggerSpec::Schedule {
            cron: Some("0 3 * * *".to_owned()),
            at_ms: None,
            timezone: "UTC".to_owned(),
            summary: "Triage overnight".to_owned(),
        }
    }

    fn poll_spec() -> BotTriggerSpec {
        BotTriggerSpec::Poll {
            source: PollSource::Http {
                url: "https://api.example.com/issues".to_owned(),
                method: Default::default(),
                headers: Default::default(),
                auth: None,
                body: None,
            },
            interval_ms: 60_000,
            items: None,
            cursor: PollCursorSpec::IdSet {
                id: "id".to_owned(),
            },
        }
    }

    #[test]
    fn refusals_read_closed_first_then_the_trigger_then_the_bot() {
        let schedule = BotTriggerKind::Schedule;
        assert_eq!(
            fire_refusal(&bot(true, false), &trigger(schedule_spec(), true), schedule),
            None
        );
        assert_eq!(
            fire_refusal(
                &bot(false, true),
                &trigger(schedule_spec(), false),
                schedule
            ),
            Some(FireRefusal::BotClosed)
        );
        assert_eq!(
            fire_refusal(
                &bot(false, false),
                &trigger(schedule_spec(), false),
                schedule
            ),
            Some(FireRefusal::TriggerDisabled)
        );
        assert_eq!(
            fire_refusal(
                &bot(false, false),
                &trigger(schedule_spec(), true),
                schedule
            ),
            Some(FireRefusal::BotDisabled)
        );
        // A poll fire against a schedule trigger (or a trigger of another
        // bot) is a missing trigger, whatever its state.
        assert_eq!(
            fire_refusal(
                &bot(true, false),
                &trigger(schedule_spec(), true),
                BotTriggerKind::Poll
            ),
            Some(FireRefusal::TriggerMissing)
        );
        let mut foreign = trigger(poll_spec(), true);
        foreign.bot_id = BotId::new("other");
        assert_eq!(
            fire_refusal(&bot(true, false), &foreign, BotTriggerKind::Poll),
            Some(FireRefusal::TriggerMissing)
        );
        assert_eq!(FireRefusal::TriggerMissing.reason(), "trigger_missing");
        assert_eq!(FireRefusal::BreakerTripped.reason(), "breaker_tripped");
        assert_eq!(FireRefusal::PollFailed.reason(), "poll_failed");
        assert_eq!(FireRefusal::PollDisabled.reason(), "poll_disabled");
    }

    #[test]
    fn schedule_documents_carry_the_spec_and_the_nominal_time() {
        let trigger_id = BotTriggerId::new("nightly");
        let cron = schedule_event_document(
            &trigger_id,
            Some("0 3 * * *"),
            None,
            "Europe/Berlin",
            "Triage overnight",
            T0,
        );
        assert_eq!(cron.version, BotEventDocument::VERSION);
        assert_eq!(cron.kind, "schedule");
        assert_eq!(cron.source, "schedule:nightly");
        assert_eq!(cron.occurred_at_ms, T0);
        assert_eq!(cron.summary, "Triage overnight");
        assert_eq!(
            cron.data,
            Some(json!({
                "trigger": "nightly",
                "cron": "0 3 * * *",
                "timezone": "Europe/Berlin",
                "scheduledAtMs": T0,
            }))
        );
        assert!(cron.sender.is_none());
        assert_eq!(cron.hops, 0);

        let one_shot = schedule_event_document(&trigger_id, None, Some(T0), "UTC", "  ", T0 + 5);
        let data = one_shot.data.unwrap();
        assert_eq!(data["atMs"], json!(T0));
        assert!(data.get("cron").is_none());
        assert_eq!(data["scheduledAtMs"], json!(T0 + 5));
        assert_eq!(one_shot.summary, "scheduled trigger nightly fired");
    }

    #[test]
    fn poll_failures_count_up_and_disable_at_the_cap() {
        let (first, disable) = poll_failure_state(None, T0);
        assert_eq!(first.consecutive_failures, 1);
        assert_eq!(first.last_polled_at_ms, Some(T0));
        assert!(!disable);

        let state = PollCursorState {
            ids: vec!["a".to_owned()],
            watermark: Some(json!(7)),
            consecutive_failures: MAX_POLL_CONSECUTIVE_FAILURES - 2,
            baselined_at_ms: Some(T0 - 1),
            last_polled_at_ms: Some(T0 - 1),
        };
        let (next, disable) = poll_failure_state(Some(&state), T0);
        assert_eq!(next.consecutive_failures, MAX_POLL_CONSECUTIVE_FAILURES - 1);
        assert!(!disable);
        // The cursor itself survives a failed fire.
        assert_eq!(next.ids, vec!["a".to_owned()]);
        assert_eq!(next.watermark, Some(json!(7)));
        assert_eq!(next.baselined_at_ms, Some(T0 - 1));
        assert_eq!(next.last_polled_at_ms, Some(T0));

        let (last, disable) = poll_failure_state(Some(&next), T0 + 1);
        assert_eq!(last.consecutive_failures, MAX_POLL_CONSECUTIVE_FAILURES);
        assert!(disable);
        let (past, disable) = poll_failure_state(Some(&last), T0 + 2);
        assert!(disable);
        assert_eq!(past.consecutive_failures, MAX_POLL_CONSECUTIVE_FAILURES + 1);
    }

    #[test]
    fn credential_headers_default_to_a_bearer_authorization() {
        let auth = |header: Option<&str>, scheme: Option<&str>| PollHttpAuth {
            credential_id: "cred_1".to_owned(),
            header: header.map(str::to_owned),
            scheme: scheme.map(str::to_owned),
            audience: None,
        };
        assert_eq!(
            credential_header(&auth(None, None), "tok"),
            ("authorization".to_owned(), "Bearer tok".to_owned())
        );
        assert_eq!(
            credential_header(&auth(Some("x-api-key"), Some("")), "tok"),
            ("x-api-key".to_owned(), "tok".to_owned())
        );
        assert_eq!(
            credential_header(&auth(Some(" x-token "), Some(" Token ")), "tok"),
            ("x-token".to_owned(), "Token tok".to_owned())
        );
        assert_eq!(
            credential_header(&auth(Some(""), None), "tok").0,
            "authorization"
        );
        assert_eq!(credential_header_value("tok", None), "Bearer tok");
        assert_eq!(credential_header_value("tok", Some("   ")), "tok");
        assert_eq!(credential_header_value("tok", Some("Basic")), "Basic tok");
    }

    #[test]
    fn poll_item_documents_prefer_the_watermark_instant() {
        let trigger_id = BotTriggerId::new("issues");
        let watermark = PollCursorSpec::Watermark {
            field: "updatedAt".to_owned(),
        };
        let entry = PollItem {
            key: "2026-08-30T12:00:00Z".to_owned(),
            item: json!({ "title": "Broken build", "updatedAt": "2026-08-30T12:00:00Z" }),
        };
        let document = poll_item_document(&trigger_id, &entry, &watermark, T0 + 99);
        assert_eq!(document.kind, "poll.item");
        assert_eq!(document.source, "poll:issues");
        assert_eq!(document.occurred_at_ms, T0);
        assert_eq!(document.summary, "Broken build");
        assert_eq!(document.data, Some(entry.item.clone()));
        assert!(document.sender.is_none());

        // A non-instant watermark, an id-set cursor, or a scalar item fall
        // back to the fire's nominal time.
        assert_eq!(
            item_occurred_at_ms(&json!({ "updatedAt": 5 }), &watermark, T0 + 1),
            T0 + 1
        );
        assert_eq!(
            item_occurred_at_ms(&json!({ "updatedAt": "yesterday" }), &watermark, T0 + 1),
            T0 + 1
        );
        let id_set = PollCursorSpec::IdSet {
            id: "id".to_owned(),
        };
        assert_eq!(
            item_occurred_at_ms(
                &json!({ "id": 1, "updatedAt": "2026-08-30T12:00:00Z" }),
                &id_set,
                T0 + 1
            ),
            T0 + 1
        );
        assert_eq!(
            item_occurred_at_ms(&json!("scalar"), &watermark, T0 + 1),
            T0 + 1
        );
        let keyed = PollItem {
            key: "77".to_owned(),
            item: json!({ "id": 77 }),
        };
        assert_eq!(
            poll_item_document(&trigger_id, &keyed, &id_set, T0).summary,
            "new item 77"
        );
    }
}
