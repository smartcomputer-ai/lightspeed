//! Commands that outlive the call that started them, as later calls refer to them.

use harness::{PromiseStatus, SessionCommand};
use serde_json::Value;

/// The arguments under which the command tools take the promise of a command.
const REFERENCE_FIELDS: [&str; 3] = ["promise", "bash_id", "shell_id"];

/// The command that a call's arguments name, or what to tell the model instead.
pub fn referenced_command<'a>(
    arguments: &Value,
    commands: &'a [SessionCommand],
) -> Result<&'a SessionCommand, String> {
    let given = REFERENCE_FIELDS
        .iter()
        .find_map(|field| arguments.get(field)?.as_str())
        .map(str::trim)
        .ok_or_else(|| {
            "name the running command by its promise, for example promise_7".to_owned()
        })?;
    commands
        .iter()
        .find(|command| command.promise_id.as_str() == given)
        .ok_or_else(|| {
            let running = commands
                .iter()
                .filter(|command| command.status == PromiseStatus::Pending)
                .map(|command| format!("{} `{}`", command.promise_id, command.command))
                .collect::<Vec<_>>();
            if running.is_empty() {
                format!("{given} is not a command of this session, and none is running")
            } else {
                format!(
                    "{given} is not a command of this session. Running: {}",
                    running.join(", ")
                )
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::{EnvironmentId, PromiseId};
    use serde_json::json;

    fn command(number: u64, status: PromiseStatus) -> SessionCommand {
        SessionCommand {
            promise_id: PromiseId::from_number(number),
            environment_id: EnvironmentId::new("env"),
            process_id: format!("cmd-{number}"),
            command: format!("command {number}"),
            status,
            payload_ref: None,
            error_ref: None,
            summary: None,
        }
    }

    #[test]
    fn every_surface_names_a_command_by_its_promise() {
        let commands = [
            command(3, PromiseStatus::Pending),
            command(4, PromiseStatus::Resolved),
        ];
        for field in REFERENCE_FIELDS {
            let found = referenced_command(&json!({ field: "promise_4" }), &commands).unwrap();
            assert_eq!(found.process_id, "cmd-4");
        }
        let unknown = referenced_command(&json!({"bash_id": "promise_9"}), &commands).unwrap_err();
        assert_eq!(
            unknown,
            "promise_9 is not a command of this session. Running: promise_3 `command 3`"
        );
        assert!(referenced_command(&json!({"cmd": "ls"}), &commands).is_err());
        assert!(
            referenced_command(&json!({"promise": "proc-1"}), &[])
                .unwrap_err()
                .contains("none is running")
        );
    }
}
