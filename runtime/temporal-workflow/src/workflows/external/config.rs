use super::*;
use crate::{
    SessionOperation, SessionOperationOutcome, SessionOperationReceipt, SessionOperationRequest,
};
use acp::ConfigOption;
use api::AgentApiError;
use harness::external::ExternalConfigValue as ConfigValue;
use std::collections::BTreeSet;

type Overrides = BTreeMap<String, ConfigValue>;

/// Preparation progress. The committed revision and overrides are in the log.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Settings {
    // Keep the last discovery result available between its receipt and its query
    // even if the idle-retirement timer fires in between.
    retired_options: Vec<ConfigOption>,
    pending: Option<Preparation>,
    attempt: Option<Attempt>,
    // A failed multi-option write may already have changed the harness. Require
    // a new successful put before letting a run use those unconfirmed settings.
    partial_write: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Preparation {
    receipt: SessionOperationReceipt,
    started_at_ms: u64,
    // Discovery can open an idle conversation without changing any options.
    desired: Option<Overrides>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Attempt {
    started_at_ms: u64,
    last: String,
    seen: BTreeSet<String>,
}

impl Settings {
    pub(super) fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn remaining_ms(&self, at: u64) -> Option<u64> {
        let started = self
            .pending
            .as_ref()
            .map(|p| p.started_at_ms)
            .or_else(|| self.attempt.as_ref().map(|a| a.started_at_ms));
        started.map(|start| {
            millis(timing::CONFIG_PREPARATION).saturating_sub(at.saturating_sub(start))
        })
    }

    fn fail(&mut self, last_set_rejected: bool) -> Option<SessionOperationReceipt> {
        let writes = self.attempt.take().map_or(0, |a| a.seen.len());
        let pending = self.pending.take()?;
        self.partial_write |= pending.desired.is_some() && writes > usize::from(last_set_rejected);
        Some(pending.receipt)
    }

    pub(super) fn retire(&mut self, driver: &AcpDriver) {
        self.retired_options = driver.config_options().to_vec();
    }

    pub(super) fn snapshot(
        &self,
        driver: &AcpDriver,
        log: &ExternalSessionState,
    ) -> crate::ExternalConfigOptions {
        crate::ExternalConfigOptions {
            options: if driver.session_id().is_some() {
                driver.config_options().to_vec()
            } else {
                self.retired_options.clone()
            },
            overrides: log.config_overrides.clone(),
            revision: log.config_revision,
            requires_confirmation: self.partial_write,
        }
    }
}

fn receipt(
    ctx: &Context,
    s: &Snapshot,
    receipt: SessionOperationReceipt,
    result: Result<(), AgentApiError>,
) {
    // The receipt's reader queries the menu and revision right away.
    ctx.state_mut(|w| {
        w.state.config = s.config.clone();
        w.state.driver = s.driver.clone();
        w.state.log = s.log.clone();
        w.state
            .operations
            .insert(SessionOperationOutcome { receipt, result })
    });
}

fn check_menu(driver: &AcpDriver) -> Result<(), AgentApiError> {
    if driver.config_options_too_large() {
        Err(AgentApiError::new(
            api::AgentApiErrorKind::ResponseTooLarge,
            "the external agent's configuration options exceed the supported 128 KiB limit",
        ))
    } else {
        Ok(())
    }
}

fn discovered(ctx: &Context, s: &Snapshot, token: SessionOperationReceipt) {
    receipt(ctx, s, token, check_menu(&s.driver));
}

pub(super) async fn start(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    request: SessionOperationRequest,
) -> anyhow::Result<()> {
    let token = request.receipt()?;
    // Concurrent retries can both enter the queue before the first receipt
    // becomes visible. Re-check their identity at the serialization boundary.
    if !matches!(ctx.state(|w| w.state.operations.lookup(&token)), Ok(None)) {
        return Ok(());
    }
    let busy = s.log.active.is_some() || !s.log.queued.is_empty();
    let desired = match request.operation {
        SessionOperation::DiscoverExternalOptions
            if busy
                && s.log.live_instance().is_some()
                && s.log.conversation.is_some()
                && s.driver.session_id().is_some()
                && !s.restoring =>
        {
            discovered(ctx, s, token);
            return Ok(());
        }
        _ if busy => {
            receipt(
                ctx,
                s,
                token,
                Err(AgentApiError::rejected(
                    "external session configuration requires no active or queued run",
                )),
            );
            return Ok(());
        }
        SessionOperation::DiscoverExternalOptions => None,
        SessionOperation::ConfigureExternal {
            options,
            expected_revision,
        } => {
            if expected_revision.is_some_and(|want| want != s.log.config_revision) {
                receipt(
                    ctx,
                    s,
                    token,
                    Err(AgentApiError::conflict(
                        "session configuration revision changed",
                    )),
                );
                return Ok(());
            }
            Some(options)
        }
        _ => unreachable!("only external operations enter this queue"),
    };
    let clear = desired.as_ref().is_some_and(Overrides::is_empty);
    s.idle_since = None;
    s.config.pending = Some(Preparation {
        receipt: token,
        started_at_ms: now(ctx),
        desired,
    });
    if clear {
        // Releasing the final override needs no ACP round-trip, including when
        // the previous process has retired or the environment is offline.
        ready(ctx, args, s).await
    } else {
        instance::begin(ctx, args, s).await
    }
}

pub(super) fn failed(ctx: &Context, s: &mut Snapshot, reason: &str) {
    failed_with(ctx, s, AgentApiError::rejected(reason));
}

pub(super) fn failed_with(ctx: &Context, s: &mut Snapshot, error: AgentApiError) {
    if let Some(token) = s.config.fail(false) {
        receipt(ctx, s, token, Err(error));
    }
}

pub(super) async fn reject(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    error: AgentApiError,
    last_set_rejected: bool,
) -> anyhow::Result<()> {
    if let Some(token) = s.config.fail(last_set_rejected) {
        receipt(ctx, s, token, Err(error.clone()));
    }
    if let Some(run) = s.active_run() {
        finish(ctx, args, s, run, Terminal::Failed(error.message)).await?;
    }
    Ok(())
}

// Each ACK must confirm the value just written. It can also reset previously
// confirmed options (e.g. when changing models), which may need another write.
fn next_setting<'a>(
    descriptors: &[ConfigOption],
    desired: &'a Overrides,
    last: Option<&str>,
) -> Result<Option<(&'a String, &'a ConfigValue)>, String> {
    let offered: BTreeMap<_, _> = descriptors.iter().map(|o| (o.id.as_str(), o)).collect();
    let mut available = None;
    let mut unavailable = None;
    for (id, value) in desired {
        let option = offered.get(id.as_str());
        if option.is_some_and(|o| o.current_value() == *value && o.accepts(value)) {
            continue;
        }
        if last == Some(id.as_str()) {
            return Err(format!(
                "external agent did not confirm the requested value for option '{id}'"
            ));
        }
        if option.is_some_and(|o| o.accepts(value)) {
            available.get_or_insert((id, value));
        } else {
            unavailable.get_or_insert_with(|| not_offered(descriptors, id));
        }
    }
    if available.is_none()
        && let Some(reason) = unavailable
    {
        return Err(reason);
    }
    Ok(available)
}

fn not_offered(offered: &[ConfigOption], id: &str) -> String {
    // Somebody who chose without a list, such as another agent, can choose again from this.
    const MAX_LISTED: usize = 4_000;
    let mut listed = String::new();
    for option in offered {
        let option = option.to_string();
        if listed.len() + option.len() > MAX_LISTED {
            listed.push_str("; …");
            break;
        }
        if !listed.is_empty() {
            listed.push_str("; ");
        }
        listed.push_str(&option);
    }
    let listed = if listed.is_empty() {
        "none".to_owned()
    } else {
        listed
    };
    format!(
        "external agent does not offer the requested option or value for '{id}'. It offers: {listed}"
    )
}

// The same effective values and available choices yield the same next setter.
// Detect cycles even if a harness changes unrelated labels or menu ordering.
fn menu_state(options: &[ConfigOption], desired: &Overrides) -> String {
    use sha2::{Digest, Sha256};
    let state: BTreeMap<_, _> = options
        .iter()
        .filter_map(|option| {
            desired
                .get(&option.id)
                .map(|value| (&option.id, (option.current_value(), option.accepts(value))))
        })
        .collect();
    hex::encode(Sha256::digest(
        serde_json::to_vec(&state).expect("serializable config controls"),
    ))
}

pub(super) async fn ready(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    if let Some(p) = &s.config.pending {
        if p.desired.is_none() {
            let pending = s.config.pending.take().unwrap();
            discovered(ctx, s, pending.receipt);
            return Ok(());
        }
    } else if s.log.active.is_none() {
        return Ok(());
    } else if s.config.partial_write {
        return reject(ctx, args, s, AgentApiError::rejected("external settings were partially applied; save the session configuration before starting a run"), false).await;
    }
    let target = s
        .config
        .pending
        .as_ref()
        .and_then(|p| p.desired.as_ref())
        .unwrap_or(&s.log.config_overrides);
    if !target.is_empty()
        && let Err(error) = check_menu(&s.driver)
    {
        return reject(ctx, args, s, error, false).await;
    }
    let last = s
        .config
        .attempt
        .as_ref()
        .map(|attempt| attempt.last.as_str());
    match next_setting(s.driver.config_options(), target, last) {
        Ok(Some((id, value))) => {
            let state = menu_state(s.driver.config_options(), target);
            let attempt = s.config.attempt.get_or_insert_with(|| Attempt {
                started_at_ms: now(ctx),
                last: String::new(),
                seen: BTreeSet::new(),
            });
            if !attempt.seen.insert(state) {
                return reject(
                    ctx,
                    args,
                    s,
                    AgentApiError::rejected(
                        "external agent repeatedly resets the requested combination of settings",
                    ),
                    false,
                )
                .await;
            }
            id.clone_into(&mut attempt.last);
            let command = s
                .driver
                .set_config_option(id, value)
                .map_err(instance::generation_error)?;
            instance::send(ctx, args, s, command, None, None, None).await
        }
        Err(reason) => reject(ctx, args, s, AgentApiError::rejected(reason), false).await,
        Ok(None) => {
            s.config.attempt = None;
            if let Some(pending) = s.config.pending.take() {
                let desired = pending.desired.expect("discovery handled above");
                let changed = desired != s.log.config_overrides;
                if changed {
                    let revision =
                        s.log.config_revision.checked_add(1).ok_or_else(|| {
                            anyhow::anyhow!("external config revisions exhausted")
                        })?;
                    append(
                        ctx,
                        args,
                        s,
                        vec![ExternalEvent::ConfigChanged {
                            revision,
                            options: desired,
                        }],
                    )
                    .await?;
                }
                s.config.partial_write = false;
                receipt(ctx, s, pending.receipt, Ok(()));
                Ok(())
            } else {
                instance::prompt(ctx, args, s).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp::ConfigControl;

    fn option(id: &str, current: bool) -> ConfigOption {
        ConfigOption {
            id: id.into(),
            name: id.into(),
            description: None,
            category: None,
            control: ConfigControl::Boolean {
                current_value: current,
            },
        }
    }

    #[test]
    fn each_ack_rechecks_dependent_choices_before_prompt() {
        let value = ConfigValue::Boolean(true);
        let desired = Overrides::from([
            ("fast".into(), value.clone()),
            ("profile".into(), value.clone()),
        ]);
        let offered = [option("profile", false)];
        let first = next_setting(&offered, &desired, None).unwrap().unwrap();
        assert_eq!(first.0, "profile");
        let last = Some("profile");
        let next = [option("profile", true), option("fast", false)];
        assert_eq!(
            next_setting(&next, &desired, last).unwrap().unwrap().0,
            "fast"
        );
        // An ACK must confirm the earlier write even if another available
        // option sorts ahead of it.
        assert!(
            next_setting(
                &[option("profile", false), option("fast", false)],
                &desired,
                last
            )
            .is_err()
        );
        let missing = next_setting(&[option("profile", true)], &desired, last).unwrap_err();
        assert!(
            missing.contains("'fast'") && missing.contains("offers: profile ("),
            "{missing}"
        );
        assert_eq!(
            next_setting(
                &[option("profile", true), option("fast", true)],
                &desired,
                last
            )
            .unwrap(),
            None
        );
        // Changing the model can reset a previously confirmed choice.
        // The previous option may be sent again after this successful ACK.
        let reset = [option("profile", true), option("fast", false)];
        assert_eq!(
            next_setting(&reset, &desired, Some("profile"))
                .unwrap()
                .unwrap()
                .0,
            "fast"
        );
        let ordered = [option("fast", false), option("profile", true)];
        assert_eq!(menu_state(&reset, &desired), menu_state(&ordered, &desired));
        assert_ne!(
            menu_state(&reset, &desired),
            menu_state(&[option("fast", true), option("profile", false)], &desired)
        );
        // Releasing both overrides leaves the live harness values alone.
        assert_eq!(next_setting(&next, &Overrides::new(), None).unwrap(), None);
    }

    fn preparing(writes: usize) -> Settings {
        let token = SessionOperationRequest {
            operation_id: "update".into(),
            submitted_at_ms: 1,
            operation: SessionOperation::ConfigureExternal {
                options: Overrides::new(),
                expected_revision: Some(7),
            },
        }
        .receipt()
        .unwrap();
        Settings {
            pending: Some(Preparation {
                receipt: token,
                started_at_ms: 2,
                desired: Some(Overrides::new()),
            }),
            attempt: (writes > 0).then(|| Attempt {
                started_at_ms: 3,
                last: "existing".into(),
                seen: (0..writes).map(|i| i.to_string()).collect(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn failed_or_uncertain_writes_keep_committed_revision_and_settle_the_receipt() {
        for (writes, definitive, blocked) in [
            (0, false, false),
            (1, true, false),
            (2, true, true),
            (1, false, true),
        ] {
            let original = preparing(writes);
            let log = ExternalSessionState {
                config_revision: 7,
                config_overrides: Overrides::from([(
                    "existing".into(),
                    ConfigValue::Boolean(true),
                )]),
                ..Default::default()
            };
            let mut restored: Settings =
                serde_json::from_slice(&serde_json::to_vec(&original).unwrap()).unwrap();
            assert_eq!(restored.remaining_ms(60_001), Some(1));
            assert_eq!(restored.remaining_ms(60_002), Some(0));
            assert_eq!(restored.fail(definitive).unwrap().operation_id, "update");
            let view = restored.snapshot(&AcpDriver::default(), &log);
            assert_eq!(view.requires_confirmation, blocked);
            assert_eq!(view.overrides, log.config_overrides);
            assert_eq!(view.revision, 7);
            assert!(!restored.pending());
            assert_eq!(restored.remaining_ms(100_000), None);
            assert!(restored.fail(false).is_none());
        }
    }
}
