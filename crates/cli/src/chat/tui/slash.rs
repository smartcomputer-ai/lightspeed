use anyhow::Result;

use crate::chat::protocol::parse_reasoning_effort;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlashCommand {
    Help,
    Status,
    Stats(Option<bool>),
    Refresh,
    NewSession,
    Sessions(Option<String>),
    Quit,
    Model(Option<String>),
    Provider(Option<String>),
    Effort(SlashEffort),
    MaxTokens(SlashMaxTokens),
    Interrupt(Option<String>),
    Steer(String),
    Approve {
        approval_id: String,
    },
    Reject {
        approval_id: String,
        note: Option<String>,
    },
    Answer {
        interaction_id: String,
        answer: String,
    },
    SkillsList,
    SkillPick,
    SkillUse {
        skill_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlashCommandKind {
    Help,
    Status,
    Stats,
    Refresh,
    NewSession,
    Sessions,
    Model,
    Provider,
    Effort,
    MaxTokens,
    Interrupt,
    Steer,
    Approve,
    Reject,
    Answer,
    SkillsList,
    SkillUse,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlashEffort {
    Pick,
    /// `None` returns to the session or model default.
    Set(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlashMaxTokens {
    Pick,
    Set(Option<u32>),
}

pub(crate) fn parse_slash_command(text: &str) -> Result<Option<SlashCommand>> {
    let trimmed = text.trim();
    let Some(command_line) = trimmed.strip_prefix('/') else {
        return Ok(None);
    };
    let command_line = command_line.trim();
    if command_line.is_empty() {
        anyhow::bail!("empty slash command");
    }

    let (name, rest) = split_command(command_line);
    let Some(kind) = SlashCommandKind::from_name(name) else {
        anyhow::bail!("unknown slash command /{name}");
    };
    let command = kind.command_with_args(rest)?;
    Ok(Some(command))
}

pub(crate) fn slash_query(text: &str) -> Option<&str> {
    if !text.starts_with('/') {
        return None;
    }
    let first_line = text.lines().next().unwrap_or(text);
    let query = first_line.strip_prefix('/')?;
    if query.chars().any(char::is_whitespace) {
        return None;
    }
    Some(query)
}

pub(crate) fn matching_slash_commands(query: &str) -> Vec<SlashCommandKind> {
    SlashCommandKind::all()
        .iter()
        .copied()
        .filter(|command| command.name().starts_with(query))
        .collect()
}

impl SlashCommandKind {
    pub(crate) fn all() -> &'static [SlashCommandKind] {
        &[
            SlashCommandKind::Model,
            SlashCommandKind::Sessions,
            SlashCommandKind::NewSession,
            SlashCommandKind::Provider,
            SlashCommandKind::Effort,
            SlashCommandKind::MaxTokens,
            SlashCommandKind::SkillsList,
            SlashCommandKind::SkillUse,
            SlashCommandKind::Interrupt,
            SlashCommandKind::Steer,
            SlashCommandKind::Approve,
            SlashCommandKind::Reject,
            SlashCommandKind::Answer,
            SlashCommandKind::Help,
            SlashCommandKind::Status,
            SlashCommandKind::Stats,
            SlashCommandKind::Refresh,
            SlashCommandKind::Quit,
        ]
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            SlashCommandKind::Help => "help",
            SlashCommandKind::Status => "status",
            SlashCommandKind::Stats => "stats",
            SlashCommandKind::Refresh => "refresh",
            SlashCommandKind::NewSession => "new",
            SlashCommandKind::Sessions => "sessions",
            SlashCommandKind::Model => "model",
            SlashCommandKind::Provider => "provider",
            SlashCommandKind::Effort => "effort",
            SlashCommandKind::MaxTokens => "max-tokens",
            SlashCommandKind::Interrupt => "interrupt",
            SlashCommandKind::Steer => "steer",
            SlashCommandKind::Approve => "approve",
            SlashCommandKind::Reject => "reject",
            SlashCommandKind::Answer => "answer",
            SlashCommandKind::SkillsList => "skills",
            SlashCommandKind::SkillUse => "skill",
            SlashCommandKind::Quit => "quit",
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            SlashCommandKind::Help => "show available chat commands",
            SlashCommandKind::Status => "show connection, universe and session details",
            SlashCommandKind::Stats => "toggle run statistics and context details (on|off)",
            SlashCommandKind::Refresh => "reload the session and retry transcript reads",
            SlashCommandKind::NewSession => "start a fresh session",
            SlashCommandKind::Sessions => "choose a known session",
            SlashCommandKind::Model => "choose the model for future runs",
            SlashCommandKind::Provider => "show the session provider and discovered models",
            SlashCommandKind::Effort => "choose thinking effort for future runs",
            SlashCommandKind::MaxTokens => "choose max output tokens",
            SlashCommandKind::Interrupt => "interrupt the active run",
            SlashCommandKind::Steer => "send guidance to the active run",
            SlashCommandKind::Approve => "approve one pending tool call",
            SlashCommandKind::Answer => "answer an open question",
            SlashCommandKind::Reject => "reject one pending tool call",
            SlashCommandKind::SkillsList => "list available session skills",
            SlashCommandKind::SkillUse => "use a skill by id",
            SlashCommandKind::Quit => "exit chat",
        }
    }

    pub(crate) fn command_without_args(self) -> SlashCommand {
        match self {
            SlashCommandKind::Help => SlashCommand::Help,
            SlashCommandKind::Status => SlashCommand::Status,
            SlashCommandKind::Stats => SlashCommand::Stats(None),
            SlashCommandKind::Refresh => SlashCommand::Refresh,
            SlashCommandKind::NewSession => SlashCommand::NewSession,
            SlashCommandKind::Sessions => SlashCommand::Sessions(None),
            SlashCommandKind::Model => SlashCommand::Model(None),
            SlashCommandKind::Provider => SlashCommand::Provider(None),
            SlashCommandKind::Effort => SlashCommand::Effort(SlashEffort::Pick),
            SlashCommandKind::MaxTokens => SlashCommand::MaxTokens(SlashMaxTokens::Pick),
            SlashCommandKind::Interrupt => SlashCommand::Interrupt(None),
            SlashCommandKind::Steer => SlashCommand::Steer(String::new()),
            SlashCommandKind::Approve => SlashCommand::Approve {
                approval_id: String::new(),
            },
            SlashCommandKind::Reject => SlashCommand::Reject {
                approval_id: String::new(),
                note: None,
            },
            SlashCommandKind::Answer => SlashCommand::Answer {
                interaction_id: String::new(),
                answer: String::new(),
            },
            SlashCommandKind::SkillsList => SlashCommand::SkillsList,
            SlashCommandKind::SkillUse => SlashCommand::SkillPick,
            SlashCommandKind::Quit => SlashCommand::Quit,
        }
    }

    fn command_with_args(self, args: &str) -> Result<SlashCommand> {
        Ok(match self {
            SlashCommandKind::Help => SlashCommand::Help,
            SlashCommandKind::Status => SlashCommand::Status,
            SlashCommandKind::Stats => SlashCommand::Stats(match args {
                "" => None,
                "on" => Some(true),
                "off" => Some(false),
                _ => anyhow::bail!("usage: /stats [on|off]"),
            }),
            SlashCommandKind::Refresh => SlashCommand::Refresh,
            SlashCommandKind::NewSession => SlashCommand::NewSession,
            SlashCommandKind::Sessions => SlashCommand::Sessions(optional_value(args)),
            SlashCommandKind::Quit => SlashCommand::Quit,
            SlashCommandKind::Model => SlashCommand::Model(optional_value(args)),
            SlashCommandKind::Provider => SlashCommand::Provider(optional_value(args)),
            SlashCommandKind::Effort => {
                if args.is_empty() {
                    SlashCommand::Effort(SlashEffort::Pick)
                } else {
                    SlashCommand::Effort(SlashEffort::Set(parse_reasoning_effort(args)?))
                }
            }
            SlashCommandKind::MaxTokens => {
                if args.is_empty() {
                    SlashCommand::MaxTokens(SlashMaxTokens::Pick)
                } else {
                    SlashCommand::MaxTokens(SlashMaxTokens::Set(parse_max_tokens(args)?))
                }
            }
            SlashCommandKind::Interrupt => SlashCommand::Interrupt(optional_value(args)),
            SlashCommandKind::Steer => {
                if args.is_empty() {
                    anyhow::bail!("slash command /steer requires an instruction");
                }
                SlashCommand::Steer(args.to_string())
            }
            SlashCommandKind::Approve => SlashCommand::Approve {
                approval_id: required_single_value(args, "/approve")?,
            },
            SlashCommandKind::Reject => {
                let (approval_id, note) = split_command(args);
                if approval_id.is_empty() {
                    anyhow::bail!("slash command /reject requires an approval id");
                }
                SlashCommand::Reject {
                    approval_id: approval_id.to_owned(),
                    note: optional_value(note),
                }
            }
            SlashCommandKind::Answer => {
                let (interaction_id, answer) = split_command(args);
                if interaction_id.is_empty() || answer.trim().is_empty() {
                    anyhow::bail!("slash command /answer requires an interaction id and an answer");
                }
                SlashCommand::Answer {
                    interaction_id: interaction_id.to_owned(),
                    answer: answer.trim().to_owned(),
                }
            }
            SlashCommandKind::SkillsList => SlashCommand::SkillsList,
            SlashCommandKind::SkillUse => parse_skill_use(args)?,
        })
    }

    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "help" | "?" => SlashCommandKind::Help,
            "status" => SlashCommandKind::Status,
            "stats" => SlashCommandKind::Stats,
            "refresh" => SlashCommandKind::Refresh,
            "new" => SlashCommandKind::NewSession,
            "sessions" | "session" => SlashCommandKind::Sessions,
            "quit" | "exit" => SlashCommandKind::Quit,
            "model" => SlashCommandKind::Model,
            "provider" => SlashCommandKind::Provider,
            "effort" | "thinking" => SlashCommandKind::Effort,
            "max-tokens" | "tokens" => SlashCommandKind::MaxTokens,
            "interrupt" | "stop" | "cancel" => SlashCommandKind::Interrupt,
            "steer" => SlashCommandKind::Steer,
            "approve" => SlashCommandKind::Approve,
            "answer" => SlashCommandKind::Answer,
            "reject" => SlashCommandKind::Reject,
            "skills" | "skills-list" => SlashCommandKind::SkillsList,
            "skill" => SlashCommandKind::SkillUse,
            _ => return None,
        })
    }
}

fn split_command(command_line: &str) -> (&str, &str) {
    let Some((idx, _)) = command_line
        .char_indices()
        .find(|(_, ch)| ch.is_ascii_whitespace())
    else {
        return (command_line, "");
    };
    (&command_line[..idx], command_line[idx..].trim())
}

fn optional_value(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_string())
}

fn parse_max_tokens(value: &str) -> Result<Option<u32>> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "none" | "off" | "default" => Ok(None),
        _ => Ok(Some(value.trim().parse()?)),
    }
}

fn parse_skill_use(args: &str) -> Result<SlashCommand> {
    let parts = args.split_whitespace().collect::<Vec<_>>();
    match parts.as_slice() {
        [] => Ok(SlashCommand::SkillPick),
        [skill_id] if !skill_id.starts_with('-') => Ok(SlashCommand::SkillUse {
            skill_id: (*skill_id).to_owned(),
        }),
        _ => anyhow::bail!("usage: /skill [<skill-id>]"),
    }
}

fn required_single_value(args: &str, command: &str) -> Result<String> {
    let mut parts = args.split_whitespace();
    let Some(value) = parts.next() else {
        anyhow::bail!("slash command {command} requires a skill id");
    };
    if parts.next().is_some() {
        anyhow::bail!("slash command {command} accepts exactly one skill id");
    }
    Ok(value.to_owned())
}

#[cfg(test)]
mod tests {
    #[test]
    fn stats_accepts_toggle_and_explicit_visibility() {
        for (input, expected) in [
            ("/stats", None),
            ("/stats on", Some(true)),
            ("/stats off", Some(false)),
        ] {
            assert_eq!(
                super::parse_slash_command(input).unwrap(),
                Some(super::SlashCommand::Stats(expected))
            );
        }
        assert!(super::parse_slash_command("/stats yes").is_err());
        assert!(super::parse_slash_command("/stats on off").is_err());
    }

    use super::*;

    #[test]
    fn status_is_available_directly_and_in_the_picker() {
        assert_eq!(
            parse_slash_command("/status").unwrap(),
            Some(SlashCommand::Status)
        );
        assert_eq!(
            matching_slash_commands("sta"),
            vec![SlashCommandKind::Status, SlashCommandKind::Stats]
        );
        assert_eq!(
            SlashCommandKind::Status.command_without_args(),
            SlashCommand::Status
        );
    }

    #[test]
    fn refresh_command_reloads_the_session() {
        assert_eq!(
            parse_slash_command("/refresh").unwrap(),
            Some(SlashCommand::Refresh)
        );
        assert_eq!(
            matching_slash_commands("ref"),
            vec![SlashCommandKind::Refresh]
        );
    }

    #[test]
    fn parses_skill_selection_without_lifecycle_controls() {
        assert_eq!(
            parse_slash_command("/skills").unwrap(),
            Some(SlashCommand::SkillsList)
        );
        assert_eq!(
            parse_slash_command("/skill").unwrap(),
            Some(SlashCommand::SkillPick)
        );
        assert_eq!(
            parse_slash_command("/skill skill:review").unwrap(),
            Some(SlashCommand::SkillUse {
                skill_id: "skill:review".into()
            })
        );
        for command in [
            "/skills-active",
            "/active-skills",
            "/skill-off skill:review",
            "/skill-activate skill:review",
            "/skill skill:review session",
            "/skill --scope session",
        ] {
            assert!(parse_slash_command(command).is_err(), "{command}");
        }
    }

    #[test]
    fn parses_picker_commands_without_arguments() {
        assert_eq!(
            parse_slash_command("/model").unwrap(),
            Some(SlashCommand::Model(None))
        );
        assert_eq!(
            parse_slash_command("/effort").unwrap(),
            Some(SlashCommand::Effort(SlashEffort::Pick))
        );
        assert_eq!(
            parse_slash_command("/sessions").unwrap(),
            Some(SlashCommand::Sessions(None))
        );
    }

    #[test]
    fn parses_direct_setting_commands() {
        assert_eq!(
            parse_slash_command("/model gpt-6.1-terra").unwrap(),
            Some(SlashCommand::Model(Some("gpt-6.1-terra".into())))
        );
        assert_eq!(
            parse_slash_command("/effort high").unwrap(),
            Some(SlashCommand::Effort(SlashEffort::Set(Some("high".into()))))
        );
        assert_eq!(
            parse_slash_command("/effort xhigh").unwrap(),
            Some(SlashCommand::Effort(SlashEffort::Set(Some("xhigh".into()))))
        );
        assert_eq!(
            parse_slash_command("/effort default").unwrap(),
            Some(SlashCommand::Effort(SlashEffort::Set(None)))
        );
        assert_eq!(
            parse_slash_command("/max-tokens none").unwrap(),
            Some(SlashCommand::MaxTokens(SlashMaxTokens::Set(None)))
        );
        assert_eq!(
            parse_slash_command("/session 018f2a66-31cc-7b25-a4f7-37e3310fdc6c").unwrap(),
            Some(SlashCommand::Sessions(Some(
                "018f2a66-31cc-7b25-a4f7-37e3310fdc6c".into()
            )))
        );
        assert_eq!(
            parse_slash_command("/interrupt wrong direction").unwrap(),
            Some(SlashCommand::Interrupt(Some("wrong direction".into())))
        );
        assert_eq!(
            parse_slash_command("/steer focus on tests").unwrap(),
            Some(SlashCommand::Steer("focus on tests".into()))
        );
    }

    #[test]
    fn parses_single_use_approval_commands() {
        assert_eq!(
            parse_slash_command("/approve approval_7").unwrap(),
            Some(SlashCommand::Approve {
                approval_id: "approval_7".to_owned(),
            })
        );
        assert_eq!(
            parse_slash_command("/reject approval_8 duplicate message").unwrap(),
            Some(SlashCommand::Reject {
                approval_id: "approval_8".to_owned(),
                note: Some("duplicate message".to_owned()),
            })
        );
        assert!(parse_slash_command("/approve").is_err());
        assert!(parse_slash_command("/reject").is_err());
        assert_eq!(
            parse_slash_command("/answer interaction_3 the glider").unwrap(),
            Some(SlashCommand::Answer {
                interaction_id: "interaction_3".to_owned(),
                answer: "the glider".to_owned(),
            })
        );
        assert!(parse_slash_command("/answer interaction_3").is_err());
    }

    #[test]
    fn steer_requires_instruction() {
        let error = parse_slash_command("/steer").expect_err("steer needs text");
        assert!(
            error
                .to_string()
                .contains("slash command /steer requires an instruction")
        );
    }

    #[test]
    fn resume_is_not_a_slash_command() {
        let error = parse_slash_command("/resume").expect_err("resume should be removed");
        assert!(error.to_string().contains("unknown slash command /resume"));
    }

    #[test]
    fn non_slash_input_is_not_a_command() {
        assert_eq!(parse_slash_command("hello").unwrap(), None);
    }

    #[test]
    fn slash_query_only_matches_first_token() {
        assert_eq!(slash_query("/mo"), Some("mo"));
        assert_eq!(slash_query("/model extra"), None);
        assert_eq!(slash_query("hello /mo"), None);
    }

    #[test]
    fn command_matches_filter_by_prefix() {
        assert_eq!(matching_slash_commands("mo"), vec![SlashCommandKind::Model]);
        assert_eq!(
            matching_slash_commands("se"),
            vec![SlashCommandKind::Sessions]
        );
        assert!(matching_slash_commands("skill").contains(&SlashCommandKind::SkillUse));
        assert!(matching_slash_commands("").contains(&SlashCommandKind::Provider));
    }
}
