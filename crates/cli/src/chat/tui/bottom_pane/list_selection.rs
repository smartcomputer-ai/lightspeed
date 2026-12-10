use crossterm::event::{KeyCode, KeyEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use crate::chat::protocol::{ChatSessionSummary, reasoning_effort_label};
use crate::chat::tui::slash::{SlashCommandKind, matching_slash_commands};

/// Fixed output limits offered beside "default"; those above the model's
/// output limit are dropped and the limit itself is added.
const TOKEN_CHOICES: &[u32] = &[1024, 2048, 4096, 8192, 16384];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListSelectionView {
    title: Option<String>,
    rows: Vec<ListSelectionRow>,
    selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListSelectionRow {
    label: String,
    description: String,
    value: PickerSelection,
    disabled_reason: Option<String>,
    current: bool,
}

/// Rows visible at once; the window scrolls to keep the selection in view.
const VISIBLE_ROWS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickerSelection {
    Model(String),
    Provider(String),
    /// A discovered model: provider, API kind, and model switch together.
    Route {
        provider: String,
        api_kind: String,
        model: String,
    },
    /// A discovered provider; the model picker for it opens next.
    ProviderModels(String),
    /// `None` returns to the session or model default.
    Effort(Option<String>),
    MaxTokens(Option<u32>),
    SlashCommand(SlashCommandKind),
    Session(String),
    Skill {
        skill_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListSelectionAction {
    None,
    Changed,
    Close,
    Selected(PickerSelection),
    Rejected(String),
}

impl ListSelectionView {
    pub(crate) fn slash_commands(query: &str) -> Self {
        let rows = matching_slash_commands(query)
            .into_iter()
            .map(|command| {
                ListSelectionRow::new(
                    format!("/{}", command.name()),
                    command.description(),
                    PickerSelection::SlashCommand(command),
                )
            })
            .collect::<Vec<_>>();
        if rows.is_empty() {
            return Self::new_untitled(vec![
                ListSelectionRow::new(
                    "no matches",
                    "keep typing or press Esc",
                    PickerSelection::SlashCommand(SlashCommandKind::Help),
                )
                .with_disabled_reason(Some("no matching command".into())),
            ]);
        }
        Self::new_untitled(rows)
    }

    pub(crate) fn sessions(
        sessions: &[ChatSessionSummary],
        current_session_id: Option<&str>,
    ) -> Self {
        let rows = sessions
            .iter()
            .map(|summary| {
                let current = current_session_id == Some(summary.session_id.as_str());
                ListSelectionRow::new(
                    short(&summary.session_id),
                    session_description(summary, current),
                    PickerSelection::Session(summary.session_id.clone()),
                )
                .with_current(current)
            })
            .collect::<Vec<_>>();
        if rows.is_empty() {
            return Self::new(
                "Select session",
                vec![
                    ListSelectionRow::new(
                        "no sessions",
                        "start one with /new",
                        PickerSelection::Session(String::new()),
                    )
                    .with_disabled_reason(Some("no known sessions in this world".into())),
                ],
            );
        }
        Self::new("Select session", rows)
    }

    pub(crate) fn skills(catalogs: &[api::SkillCatalogView]) -> Self {
        let mut rows = Vec::new();
        for catalog in catalogs {
            rows.push(
                ListSelectionRow::new(
                    crate::skills_cli::catalog_source_label(&catalog.source),
                    format!(
                        "{:?} · {} · {}",
                        catalog.availability,
                        catalog.catalog_ref.as_deref().unwrap_or("-"),
                        catalog.warnings.join("; ")
                    ),
                    PickerSelection::Skill {
                        skill_id: String::new(),
                    },
                )
                .with_disabled_reason(Some("catalog heading".into())),
            );
            for skill in &catalog.skills {
                rows.push(
                    ListSelectionRow::new(
                        skill.skill_id.clone(),
                        format!(
                            "{} · {}",
                            skill_description(skill),
                            skill.location.skill_doc_path
                        ),
                        PickerSelection::Skill {
                            skill_id: skill.skill_id.clone(),
                        },
                    )
                    .with_disabled_reason(
                        if catalog.availability == api::SkillCatalogAvailability::Unavailable {
                            Some("skill catalog is unavailable".into())
                        } else {
                            (!skill.enabled).then(|| "skill is disabled".to_string())
                        },
                    ),
                );
            }
        }
        if rows.is_empty() {
            return Self::new(
                "Select skill",
                vec![
                    ListSelectionRow::new(
                        "no skills",
                        "enable VFS or environment skill discovery",
                        PickerSelection::Skill {
                            skill_id: String::new(),
                        },
                    )
                    .with_disabled_reason(Some("no skills in the current catalog".into())),
                ],
            );
        }
        let mut view = Self::new("Select skill", rows);
        view.selected = view
            .rows
            .iter()
            .position(|row| row.disabled_reason.as_deref() != Some("catalog heading"))
            .unwrap_or(0);
        view
    }

    /// Discovered models for `provider`. `current` is marked only on the
    /// current provider. Models of another API kind than the session's are
    /// listed last and disabled: a session keeps its API kind for life.
    pub(crate) fn discovered_models(
        provider: &str,
        current: Option<(&str, &str)>,
        editable: bool,
        session_api_kind: Option<&str>,
        models: &[api::ModelView],
    ) -> Self {
        let disabled_reason =
            (!editable).then(|| "model switching is locked while a run is active".to_string());
        let mut models = models
            .iter()
            .filter(|model| model.provider_id == provider)
            .map(|model| {
                let incompatible =
                    incompatible_api_kind(session_api_kind, [model.api_kind.as_str()]);
                (model, incompatible)
            })
            .collect::<Vec<_>>();
        models.sort_by_key(|(_, incompatible)| incompatible.is_some());
        let mut rows = models
            .into_iter()
            .map(|(model, incompatible)| {
                let is_current = current == Some((model.api_kind.as_str(), model.model.as_str()));
                ListSelectionRow::new(
                    model.model.clone(),
                    model_description(model, is_current),
                    PickerSelection::Route {
                        provider: model.provider_id.clone(),
                        api_kind: model.api_kind.clone(),
                        model: model.model.clone(),
                    },
                )
                .with_current(is_current)
                .with_disabled_reason(incompatible.or_else(|| disabled_reason.clone()))
            })
            .collect::<Vec<_>>();
        if let Some((_, model)) = current
            && !rows.iter().any(|row| row.current)
        {
            rows.push(
                ListSelectionRow::new(
                    model,
                    "current model (not listed by provider)",
                    PickerSelection::Model(model.to_owned()),
                )
                .with_current(true)
                .with_disabled_reason(disabled_reason),
            );
        }
        if rows.is_empty() {
            rows.push(
                ListSelectionRow::new(
                    "no models",
                    format!("{provider} reported no selectable models"),
                    PickerSelection::Model(String::new()),
                )
                .with_disabled_reason(Some("no models discovered".into())),
            );
        }
        Self::new(format!("Select {provider} model"), rows)
    }

    /// Discovered providers with credential status. Providers without the
    /// session's provider identity or API kind are listed last and disabled.
    pub(crate) fn discovered_providers(
        current: &str,
        editable: bool,
        session_api_kind: Option<&str>,
        providers: &[api::ModelProviderDiscoveryView],
        models: &[api::ModelView],
        session_provider: Option<&str>,
    ) -> Self {
        let locked =
            (!editable).then(|| "provider switching is locked while a run is active".to_string());
        let mut providers = providers
            .iter()
            .map(|provider| {
                let incompatible = session_provider
                    .filter(|pinned| *pinned != provider.provider_id)
                    .map(|pinned| {
                        format!("provider is fixed to {pinned}; create a new session to change it")
                    })
                    .or_else(|| {
                        incompatible_api_kind(
                            session_api_kind,
                            provider.api_kinds.iter().map(String::as_str),
                        )
                    });
                (provider, incompatible)
            })
            .collect::<Vec<_>>();
        providers.sort_by_key(|(_, incompatible)| incompatible.is_some());
        let mut rows = providers
            .into_iter()
            .map(|(provider, incompatible)| {
                let count = models
                    .iter()
                    .filter(|model| model.provider_id == provider.provider_id)
                    .count();
                let is_current = provider.provider_id == current;
                let unusable = match provider.credential {
                    api::ModelProviderCredentialStatus::Missing => {
                        Some("no credential configured".to_string())
                    }
                    api::ModelProviderCredentialStatus::Invalid => {
                        Some("credential disabled or rejected".to_string())
                    }
                    api::ModelProviderCredentialStatus::Configured
                    | api::ModelProviderCredentialStatus::NotRequired => None,
                };
                let mut description = vec![format!("{count} models")];
                if is_current {
                    description.insert(0, "current provider".to_string());
                }
                if let Some(error) = provider.error.as_ref() {
                    description.push(error.clone());
                }
                ListSelectionRow::new(
                    provider.provider_id.clone(),
                    description.join("  "),
                    if count > 0 {
                        PickerSelection::ProviderModels(provider.provider_id.clone())
                    } else {
                        PickerSelection::Provider(provider.provider_id.clone())
                    },
                )
                .with_current(is_current)
                .with_disabled_reason(incompatible.or_else(|| locked.clone()).or(unusable))
            })
            .collect::<Vec<_>>();
        if !current.is_empty() && !rows.iter().any(|row| row.current) {
            rows.push(
                ListSelectionRow::new(
                    current,
                    "current provider (not discovered)",
                    PickerSelection::Provider(current.to_owned()),
                )
                .with_current(true)
                .with_disabled_reason(locked),
            );
        }
        if rows.is_empty() {
            rows.push(
                ListSelectionRow::new(
                    "no providers",
                    "configure a model provider on the server",
                    PickerSelection::Provider(String::new()),
                )
                .with_disabled_reason(Some("no providers discovered".into())),
            );
        }
        Self::new("Select provider", rows)
    }

    /// Offers "default" (no effort sent: the session's or model's default
    /// applies), then `supported`, the model's discovered efforts, or when
    /// those are unknown, `vocabulary`, its API kind's efforts. The current
    /// value always stays selectable.
    pub(crate) fn effort(
        current: Option<&str>,
        editable: bool,
        supported: Option<&[String]>,
        vocabulary: &[String],
        model_default: Option<&str>,
    ) -> Self {
        let disabled_reason =
            (!editable).then(|| "wait for the current run before changing effort".to_string());
        let mut choices: Vec<Option<&str>> = vec![None];
        for effort in supported.unwrap_or(vocabulary) {
            if !choices.contains(&Some(effort.as_str())) {
                choices.push(Some(effort));
            }
        }
        if !choices.contains(&current) {
            choices.push(current);
        }
        Self::new(
            "Select thinking effort",
            choices
                .into_iter()
                .map(|effort| {
                    let is_current = effort == current;
                    let description = match (effort, model_default) {
                        (None, Some(default)) => format!("model default: {default}"),
                        (None, None) => "session or model default".to_string(),
                        (Some(_), _) if is_current => "current effort".to_string(),
                        (Some(_), _) => "use for future runs".to_string(),
                    };
                    ListSelectionRow::new(
                        reasoning_effort_label(effort),
                        description,
                        PickerSelection::Effort(effort.map(str::to_owned)),
                    )
                    .with_current(is_current)
                    .with_disabled_reason(disabled_reason.clone())
                })
                .collect(),
        )
    }

    /// Offers "default" (no limit sent: the session's or model's default
    /// applies), then fixed limits within `model`'s output limit and that
    /// limit itself. The current value always stays selectable.
    pub(crate) fn max_tokens(
        current: Option<u32>,
        editable: bool,
        model: Option<&api::ModelView>,
    ) -> Self {
        let disabled_reason =
            (!editable).then(|| "wait for the current run before changing max tokens".to_string());
        let output_limit = model
            .and_then(|model| model.capabilities.max_output_tokens)
            .map(|limit| u32::try_from(limit).unwrap_or(u32::MAX));
        let model_default = model.and_then(|model| model.defaults.max_output_tokens);
        let mut choices = vec![None];
        choices.extend(
            TOKEN_CHOICES
                .iter()
                .copied()
                .filter(|tokens| output_limit.is_none_or(|limit| *tokens < limit))
                .map(Some),
        );
        if output_limit.is_some() {
            choices.push(output_limit);
        }
        if !choices.contains(&current) {
            choices.push(current);
        }
        Self::new(
            "Select max tokens",
            choices
                .into_iter()
                .map(|tokens| {
                    let label = tokens
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "default".into());
                    let description = match (tokens, model_default) {
                        (None, Some(default)) => format!("model default: {default}"),
                        (None, None) => "session or model default".to_string(),
                        (Some(_), _) if tokens == current => "current limit".to_string(),
                        (Some(_), _) if tokens == output_limit => "model output limit".to_string(),
                        (Some(_), _) => "use for future runs".to_string(),
                    };
                    ListSelectionRow::new(label, description, PickerSelection::MaxTokens(tokens))
                        .with_current(tokens == current)
                        .with_disabled_reason(disabled_reason.clone())
                })
                .collect(),
        )
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ListSelectionAction {
        match key.code {
            KeyCode::Esc => ListSelectionAction::Close,
            KeyCode::Up => {
                self.move_previous();
                ListSelectionAction::Changed
            }
            KeyCode::Down => {
                self.move_next();
                ListSelectionAction::Changed
            }
            KeyCode::Home => {
                self.selected = 0;
                ListSelectionAction::Changed
            }
            KeyCode::End => {
                self.selected = self.rows.len().saturating_sub(1);
                ListSelectionAction::Changed
            }
            KeyCode::Enter => self
                .rows
                .get(self.selected)
                .map(|row| match row.disabled_reason.as_ref() {
                    Some(reason) => ListSelectionAction::Rejected(reason.clone()),
                    None => ListSelectionAction::Selected(row.value.clone()),
                })
                .unwrap_or(ListSelectionAction::None),
            _ => ListSelectionAction::None,
        }
    }

    pub(crate) fn desired_height(&self) -> u16 {
        self.title_height() + self.rows.len().min(VISIBLE_ROWS) as u16
    }

    pub(crate) fn render(&self, area: Rect, buf: &mut Buffer) {
        Paragraph::new(self.render_lines(area.width)).render(area, buf);
    }

    fn new(title: impl Into<String>, rows: Vec<ListSelectionRow>) -> Self {
        Self::with_title(Some(title.into()), rows)
    }

    fn new_untitled(rows: Vec<ListSelectionRow>) -> Self {
        Self::with_title(None, rows)
    }

    fn with_title(title: Option<String>, rows: Vec<ListSelectionRow>) -> Self {
        let selected = rows.iter().position(|row| row.current).unwrap_or(0);
        Self {
            title,
            rows,
            selected,
        }
    }

    fn move_previous(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = self.selected.saturating_sub(1);
    }

    fn move_next(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = (self.selected + 1).min(self.rows.len() - 1);
    }

    fn render_lines(&self, _width: u16) -> Vec<Line<'static>> {
        let mut lines = Vec::with_capacity(self.rows.len() + usize::from(self.title.is_some()));
        if let Some(title) = &self.title {
            let position = if self.rows.len() > VISIBLE_ROWS {
                format!("  {}/{}", self.selected + 1, self.rows.len())
            } else {
                String::new()
            };
            lines.push(Line::from(vec![
                Span::styled(
                    title.clone(),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{position}  Esc close"),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
        }
        let first = (self.selected + 1).saturating_sub(VISIBLE_ROWS);
        for (idx, row) in self.rows.iter().enumerate().skip(first).take(VISIBLE_ROWS) {
            let selected = idx == self.selected;
            let base = if row.disabled_reason.is_some() {
                Style::default().fg(Color::DarkGray)
            } else if selected {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            let marker = if selected { "> " } else { "  " };
            let current = if row.current { " *" } else { "" };
            let detail = row
                .disabled_reason
                .as_deref()
                .unwrap_or(row.description.as_str());
            lines.push(Line::from(vec![
                Span::styled(marker, base),
                Span::styled(row.label.clone(), base),
                Span::styled(current, Style::default().fg(Color::Green)),
                Span::styled("  ", Style::default().fg(Color::DarkGray)),
                Span::styled(detail.to_string(), Style::default().fg(Color::DarkGray)),
            ]));
        }
        lines
    }

    fn title_height(&self) -> u16 {
        u16::from(self.title.is_some())
    }
}

impl ListSelectionRow {
    fn new(
        label: impl Into<String>,
        description: impl Into<String>,
        value: PickerSelection,
    ) -> Self {
        Self {
            label: label.into(),
            description: description.into(),
            value,
            disabled_reason: None,
            current: false,
        }
    }

    fn with_disabled_reason(mut self, disabled_reason: Option<String>) -> Self {
        self.disabled_reason = disabled_reason;
        self
    }

    fn with_current(mut self, current: bool) -> Self {
        self.current = current;
        self
    }
}

/// Why a route offering `api_kinds` cannot serve a session pinned to
/// `session_api_kind`; `None` when compatible or the session is unknown.
fn incompatible_api_kind<'a>(
    session_api_kind: Option<&str>,
    api_kinds: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let pinned = session_api_kind.filter(|kind| !kind.is_empty())?;
    (!api_kinds.into_iter().any(|kind| kind == pinned))
        .then(|| format!("incompatible API kind (session uses {pinned})"))
}

fn model_description(model: &api::ModelView, current: bool) -> String {
    let mut parts = Vec::new();
    if current {
        parts.push("current".to_string());
    }
    if model.display_name != model.model {
        parts.push(model.display_name.clone());
    }
    parts.push(model.api_kind.clone());
    if let Some(efforts) = model.capabilities.reasoning_efforts.as_ref()
        && !efforts.is_empty()
    {
        parts.push(format!("effort {}", efforts.join("/")));
    }
    if let Some(tokens) = model.capabilities.max_input_tokens {
        parts.push(format!("{} input", compact_tokens(tokens)));
    }
    if let Some(input) = input_types_note(model.input_types.as_deref()) {
        parts.push(input.to_string());
    }
    if let Some(pricing) = model.pricing.as_ref()
        && let (Some(input), Some(output)) = (pricing.input.as_ref(), pricing.output.as_ref())
    {
        parts.push(format!("${input}/${output}"));
    }
    parts.join("  ")
}

/// Token counts as `922k` or `1.05M`, for picker rows.
fn compact_tokens(tokens: u64) -> String {
    if tokens >= 999_500 {
        let millions = format!("{:.2}", tokens as f64 / 1_000_000.0);
        format!("{}M", millions.trim_end_matches('0').trim_end_matches('.'))
    } else if tokens >= 1_000 {
        format!("{}k", (tokens + 500) / 1_000)
    } else {
        tokens.to_string()
    }
}

/// Only what is missing, to keep rows short; `None` when every input type is
/// accepted or the types are unknown.
fn input_types_note(input_types: Option<&[api::ModelInputType]>) -> Option<&'static str> {
    let input_types = input_types?;
    let image = input_types.contains(&api::ModelInputType::Image);
    let pdf = input_types.contains(&api::ModelInputType::Pdf);
    match (image, pdf) {
        (false, false) => Some("text only"),
        (true, false) => Some("no PDF"),
        (false, true) => Some("no images"),
        (true, true) => None,
    }
}

fn session_description(summary: &ChatSessionSummary, current: bool) -> String {
    let mut parts = Vec::new();
    if current {
        parts.push("current".to_string());
    }
    if let Some(lifecycle) = summary.lifecycle {
        parts.push(format!("{lifecycle:?}").to_ascii_lowercase());
    }
    parts.push(format!("{} runs", summary.run_count));
    if let Some(model) = summary.model.as_ref() {
        parts.push(model.clone());
    }
    parts.join("  ")
}

fn skill_description(skill: &api::SkillListItem) -> String {
    let mut parts = Vec::new();
    if !skill.enabled {
        parts.push("disabled".to_string());
    }
    parts.push(skill.name.clone());
    if let Some(short_description) = &skill.short_description {
        parts.push(short_description.clone());
    } else if !skill.description.trim().is_empty() {
        parts.push(skill.description.clone());
    }
    parts.join("  ")
}

fn short(value: &str) -> String {
    value.get(..8).unwrap_or(value).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    #[test]
    fn provider_picker_keeps_same_protocol_providers_disabled() {
        let models = [
            model("deepseek", "openai:completions", "deepseek-model", &[]),
            model("glm", "openai:completions", "glm-model", &[]),
        ];
        let providers = [
            provider("deepseek", "configured"),
            provider("glm", "configured"),
        ];
        let mut picker = ListSelectionView::discovered_providers(
            "deepseek",
            true,
            None,
            &providers,
            &models,
            Some("deepseek"),
        );
        assert_eq!(
            enter(&mut picker),
            ListSelectionAction::Selected(PickerSelection::ProviderModels("deepseek".into()))
        );
        picker.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(matches!(
            enter(&mut picker),
            ListSelectionAction::Rejected(_)
        ));
    }

    #[test]
    fn picker_confirms_selected_value() {
        let vocabulary = ["low".to_owned(), "high".to_owned()];
        let mut picker = ListSelectionView::effort(None, true, None, &vocabulary, None);
        assert_eq!(
            picker.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            ListSelectionAction::Changed
        );
        assert_eq!(
            picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ListSelectionAction::Selected(PickerSelection::Effort(Some("low".into())))
        );
    }

    fn model(provider: &str, api_kind: &str, model: &str, efforts: &[&str]) -> api::ModelView {
        serde_json::from_value(serde_json::json!({
            "providerId": provider,
            "apiKind": api_kind,
            "model": model,
            "displayName": model,
            "capabilities": {
                "reasoningEfforts": efforts,
            },
            "source": "provider",
            "fetchedAtMs": 0,
        }))
        .expect("model view")
    }

    fn provider(id: &str, credential: &str) -> api::ModelProviderDiscoveryView {
        serde_json::from_value(serde_json::json!({
            "providerId": id,
            "apiKinds": ["openai:responses"],
            "credential": credential,
            "credentialSource": "universe",
        }))
        .expect("provider view")
    }

    fn enter(picker: &mut ListSelectionView) -> ListSelectionAction {
        picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
    }

    #[test]
    fn discovered_model_picker_lists_provider_routes_and_marks_current() {
        let models = [
            model(
                "openai",
                "openai:responses",
                "gpt-6.2-sol",
                &["low", "high"],
            ),
            model("anthropic", "anthropic:messages", "claude-opus-5-5", &[]),
            model("openai", "openai:responses", "gpt-6.1-terra", &[]),
        ];
        let mut picker = ListSelectionView::discovered_models(
            "openai",
            Some(("openai:responses", "gpt-6.1-terra")),
            true,
            None,
            &models,
        );
        let labels = picker
            .rows
            .iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, ["gpt-6.2-sol", "gpt-6.1-terra"]);
        assert!(picker.rows[0].description.contains("effort low/high"));
        assert_eq!(
            enter(&mut picker),
            ListSelectionAction::Selected(PickerSelection::Route {
                provider: "openai".into(),
                api_kind: "openai:responses".into(),
                model: "gpt-6.1-terra".into(),
            })
        );
    }

    #[test]
    fn discovered_model_picker_keeps_unlisted_current_and_has_no_fallback() {
        let models = [model("openai", "openai:responses", "gpt-6.2-sol", &[])];
        let picker = ListSelectionView::discovered_models(
            "openai",
            Some(("openai:responses", "my-fine-tune")),
            true,
            None,
            &models,
        );
        assert_eq!(picker.rows.len(), 2);
        assert!(picker.rows[1].current);
        assert_eq!(
            picker.rows[1].value,
            PickerSelection::Model("my-fine-tune".into())
        );

        let mut empty = ListSelectionView::discovered_models("openai", None, true, None, &[]);
        assert_eq!(empty.rows.len(), 1);
        assert_eq!(
            enter(&mut empty),
            ListSelectionAction::Rejected("no models discovered".into())
        );

        let mut no_providers =
            ListSelectionView::discovered_providers("", true, None, &[], &[], None);
        assert_eq!(
            enter(&mut no_providers),
            ListSelectionAction::Rejected("no providers discovered".into())
        );
    }

    #[test]
    fn discovered_provider_picker_opens_models_and_blocks_missing_credentials() {
        let models = [
            model("openai", "openai:responses", "gpt-6.2-sol", &[]),
            model("anthropic", "anthropic:messages", "claude-opus-5-5", &[]),
        ];
        let providers = [
            provider("openai", "configured"),
            provider("anthropic", "missing"),
        ];
        let mut picker = ListSelectionView::discovered_providers(
            "openai", true, None, &providers, &models, None,
        );
        assert_eq!(
            enter(&mut picker),
            ListSelectionAction::Selected(PickerSelection::ProviderModels("openai".into()))
        );
        picker.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            enter(&mut picker),
            ListSelectionAction::Rejected("no credential configured".into())
        );
    }

    #[test]
    fn pickers_disable_routes_of_another_api_kind() {
        let pinned = "incompatible API kind (session uses openai:completions)";
        let models = [
            model("openai", "openai:responses", "gpt-6.2-sol", &[]),
            model("openai", "openai:completions", "gpt-6.1-terra", &[]),
        ];
        let mut picker = ListSelectionView::discovered_models(
            "openai",
            None,
            true,
            Some("openai:completions"),
            &models,
        );
        let labels = picker
            .rows
            .iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, ["gpt-6.1-terra", "gpt-6.2-sol"]);
        assert_eq!(
            enter(&mut picker),
            ListSelectionAction::Selected(PickerSelection::Route {
                provider: "openai".into(),
                api_kind: "openai:completions".into(),
                model: "gpt-6.1-terra".into(),
            })
        );
        picker.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            enter(&mut picker),
            ListSelectionAction::Rejected(pinned.into())
        );

        let providers: [api::ModelProviderDiscoveryView; 2] =
            serde_json::from_value(serde_json::json!([
                {
                    "providerId": "anthropic",
                    "apiKinds": ["anthropic:messages"],
                    "credential": "configured",
                    "credentialSource": "universe",
                },
                {
                    "providerId": "openai",
                    "apiKinds": ["openai:responses", "openai:completions"],
                    "credential": "configured",
                    "credentialSource": "universe",
                },
            ]))
            .expect("provider views");
        let mut picker = ListSelectionView::discovered_providers(
            "openai",
            true,
            Some("openai:completions"),
            &providers,
            &models,
            None,
        );
        assert_eq!(
            enter(&mut picker),
            ListSelectionAction::Selected(PickerSelection::ProviderModels("openai".into()))
        );
        picker.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            enter(&mut picker),
            ListSelectionAction::Rejected(pinned.into())
        );
    }

    fn labels(picker: &ListSelectionView) -> Vec<&str> {
        picker.rows.iter().map(|row| row.label.as_str()).collect()
    }

    #[test]
    fn effort_picker_narrows_to_supported_values_but_keeps_current() {
        let supported = ["low".to_owned(), "high".to_owned()];
        let vocabulary = ["none".to_owned(), "xhigh".to_owned()];
        let picker =
            ListSelectionView::effort(Some("medium"), true, Some(&supported), &vocabulary, None);
        assert_eq!(labels(&picker), ["default", "low", "high", "medium"]);
        assert!(picker.rows[3].current);
        assert_eq!(
            picker.rows[3].value,
            PickerSelection::Effort(Some("medium".into()))
        );
    }

    #[test]
    fn effort_picker_offers_the_api_kind_vocabulary_when_unknown() {
        let vocabulary = ["none".to_owned(), "low".to_owned(), "max".to_owned()];
        let mut picker = ListSelectionView::effort(None, true, None, &vocabulary, None);
        assert_eq!(labels(&picker), ["default", "none", "low", "max"]);
        assert!(picker.rows[0].current);
        assert_eq!(picker.rows[0].description, "session or model default");
        assert_eq!(
            enter(&mut picker),
            ListSelectionAction::Selected(PickerSelection::Effort(None))
        );
    }

    #[test]
    fn effort_picker_names_the_model_default() {
        let supported = ["low".to_owned(), "medium".to_owned()];
        let picker =
            ListSelectionView::effort(Some("low"), true, Some(&supported), &[], Some("medium"));
        assert_eq!(labels(&picker), ["default", "low", "medium"]);
        assert_eq!(picker.rows[0].description, "model default: medium");
        assert!(!picker.rows[0].current);
        assert!(picker.rows[1].current);
    }

    #[test]
    fn max_tokens_picker_stays_within_the_model_output_limit() {
        let mut limited = model("openai", "openai:responses", "small", &[]);
        limited.capabilities.max_output_tokens = Some(4096);
        limited.defaults.max_output_tokens = Some(2048);
        let picker = ListSelectionView::max_tokens(None, true, Some(&limited));
        assert_eq!(labels(&picker), ["default", "1024", "2048", "4096"]);
        assert_eq!(picker.rows[0].description, "model default: 2048");
        assert_eq!(picker.rows[3].description, "model output limit");

        let picker = ListSelectionView::max_tokens(Some(100_000), true, Some(&limited));
        assert_eq!(
            labels(&picker),
            ["default", "1024", "2048", "4096", "100000"]
        );
        assert!(picker.rows[4].current);

        let picker = ListSelectionView::max_tokens(None, true, None);
        assert_eq!(
            labels(&picker),
            ["default", "1024", "2048", "4096", "8192", "16384"]
        );
        assert_eq!(picker.rows[0].description, "session or model default");
    }

    #[test]
    fn model_rows_show_input_limit_input_types_and_price() {
        let mut view = model("openai", "openai:responses", "gpt-6.2-sol", &[]);
        view.capabilities.max_input_tokens = Some(922_000);
        view.input_types = Some(vec![api::ModelInputType::Text, api::ModelInputType::Image]);
        view.pricing = Some(api::ModelPricing {
            input: Some("2".into()),
            output: Some("10".into()),
            cache_read: None,
            cache_write: None,
        });
        let description = model_description(&view, false);
        assert_eq!(description, "openai:responses  922k input  no PDF  $2/$10");

        view.input_types = Some(vec![api::ModelInputType::Text]);
        view.capabilities.max_input_tokens = Some(1_048_576);
        view.pricing = None;
        assert_eq!(
            model_description(&view, false),
            "openai:responses  1.05M input  text only"
        );

        view.input_types = None;
        view.capabilities.max_input_tokens = None;
        assert_eq!(model_description(&view, false), "openai:responses");
    }

    #[test]
    fn long_picker_scrolls_to_keep_selection_visible() {
        let rows = (0..12)
            .map(|n| {
                ListSelectionRow::new(
                    format!("s-{n}"),
                    "",
                    PickerSelection::Session(format!("s-{n}")),
                )
            })
            .collect();
        let mut picker = ListSelectionView::new("Select session", rows);
        for _ in 0..10 {
            picker.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        let lines = picker
            .render_lines(80)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 1 + VISIBLE_ROWS);
        assert!(lines[0].contains("11/12"));
        assert!(lines.last().expect("row").starts_with("> s-10"));
        assert!(lines[1].contains("s-3"));
    }

    #[test]
    fn disabled_picker_rows_do_not_confirm() {
        let models = [model("openai", "openai:responses", "gpt-6.2-sol", &[])];
        let mut picker = ListSelectionView::discovered_models("openai", None, false, None, &models);
        assert_eq!(
            picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ListSelectionAction::Rejected("model switching is locked while a run is active".into())
        );
    }

    #[test]
    fn slash_command_picker_filters_by_prefix() {
        let mut picker = ListSelectionView::slash_commands("mo");
        assert_eq!(
            picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ListSelectionAction::Selected(PickerSelection::SlashCommand(SlashCommandKind::Model))
        );
    }

    #[test]
    fn skill_picker_confirms_enabled_skill() {
        let mut picker = ListSelectionView::skills(&[api::SkillCatalogView {
            source: api::SkillCatalogSource::Vfs,
            catalog_ref: None,
            availability: api::SkillCatalogAvailability::Available,
            warnings: vec![],
            skills: vec![api::SkillListItem {
                skill_id: "lightspeed:review".into(),
                name: "Review".into(),
                description: "Review diffs".into(),
                short_description: None,
                enabled: true,
                location: api::SkillLocationView {
                    skill_dir_path: "/skills/review".into(),
                    skill_doc_path: "/skills/review/SKILL.md".into(),
                },
            }],
        }]);

        assert_eq!(
            picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ListSelectionAction::Selected(PickerSelection::Skill {
                skill_id: "lightspeed:review".into(),
            })
        );
    }

    #[test]
    fn skill_picker_keeps_catalog_sections_and_unavailable_entries() {
        let skill = api::SkillListItem {
            skill_id: "vfs:review".into(),
            name: "Review".into(),
            description: "review".into(),
            short_description: None,
            enabled: true,
            location: api::SkillLocationView {
                skill_dir_path: "/skills/review".into(),
                skill_doc_path: "/skills/review/SKILL.md".into(),
            },
        };
        let vfs = api::SkillCatalogView {
            source: api::SkillCatalogSource::Vfs,
            catalog_ref: Some("vfs-ref".into()),
            availability: api::SkillCatalogAvailability::Available,
            skills: vec![skill],
            warnings: vec![],
        };
        let mut environment = vfs.clone();
        environment.source = api::SkillCatalogSource::Environment {
            environment_id: "machine".into(),
        };
        environment.availability = api::SkillCatalogAvailability::Unavailable;
        environment.catalog_ref = Some("env-ref".into());
        environment.skills[0].skill_id = "environment:review".into();
        let mut picker = ListSelectionView::skills(&[vfs, environment]);
        assert_eq!(picker.rows.len(), 4);
        assert_eq!(picker.rows[0].label, "VFS");
        assert_eq!(picker.rows[2].label, "Environment machine");
        assert!(picker.rows[2].description.contains("Unavailable"));
        picker.handle_key(KeyEvent::new(
            KeyCode::Down,
            crossterm::event::KeyModifiers::NONE,
        ));
        picker.handle_key(KeyEvent::new(
            KeyCode::Down,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(
            picker.handle_key(KeyEvent::new(
                KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE
            )),
            ListSelectionAction::Rejected("skill catalog is unavailable".into())
        );
    }

    #[test]
    fn skill_picker_rejects_disabled_skill() {
        let mut picker = ListSelectionView::skills(&[api::SkillCatalogView {
            source: api::SkillCatalogSource::Vfs,
            catalog_ref: None,
            availability: api::SkillCatalogAvailability::Available,
            warnings: vec![],
            skills: vec![api::SkillListItem {
                skill_id: "lightspeed:review".into(),
                name: "Review".into(),
                description: "Review diffs".into(),
                short_description: None,
                enabled: false,
                location: api::SkillLocationView {
                    skill_dir_path: "/skills/review".into(),
                    skill_doc_path: "/skills/review/SKILL.md".into(),
                },
            }],
        }]);

        assert_eq!(
            picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ListSelectionAction::Rejected("skill is disabled".into())
        );
    }
}
