//! Deployment user provisioning through the native Platform user operations.
use anyhow::{Result, ensure};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Map, Value, json};

/// Pages a full listing may follow before it stops, so a server that keeps
/// returning a cursor cannot make the command run forever.
const MAX_LIST_PAGES: usize = 10_000;

#[derive(Debug, Args)]
pub(crate) struct UserArgs {
    #[command(subcommand)]
    command: UserCommand,
}

#[derive(Debug, Subcommand)]
enum UserCommand {
    /// List the deployment's users in user ID order.
    List {
        #[command(flatten)]
        filter: ListFilter,
        /// Continue from a cursor a previous page returned.
        #[arg(long, conflicts_with = "all")]
        cursor: Option<String>,
        /// Users per page, 1 to 500.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=500))]
        limit: Option<u32>,
        /// Follow every page and print all matching users at once.
        #[arg(long)]
        all: bool,
    },
    /// Show one user by user ID or by directory external ID.
    Show {
        #[command(flatten)]
        target: UserTarget,
    },
    /// Create or update a company user by its directory external ID.
    /// Repeating the same values changes nothing.
    Put {
        /// Stable directory reference, such as an immutable object ID; not
        /// a display name or an email address that can be reassigned.
        #[arg(long)]
        external_id: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        email: String,
        #[command(flatten)]
        identity: IdentityArgs,
        /// Associate this existing company user with the external ID.
        /// Requires --expected-revision.
        #[arg(long, value_name = "USER_ID", requires = "expected_revision")]
        adopt_user: Option<String>,
        /// Refuse the change unless the user is still at this revision.
        #[arg(long)]
        expected_revision: Option<u64>,
    },
    /// Remove a user's company identity binding, optionally replacing it with
    /// an exact issuer and subject. Without one the next login from the
    /// configured issuer binds it again.
    ResetIdentity {
        #[arg(value_name = "USER_ID")]
        user: String,
        /// The revision the user must still be at.
        #[arg(long)]
        expected_revision: u64,
        #[command(flatten)]
        reason: Reason,
        #[command(flatten)]
        identity: IdentityArgs,
    },
    /// Suspend a user: they can no longer sign in or use their keys.
    Suspend(ChangeArgs),
    /// Restore a suspended user.
    Restore(ChangeArgs),
}

#[derive(Debug, Args)]
struct ListFilter {
    #[arg(long, value_enum)]
    identity_source: Option<IdentitySource>,
    #[arg(long, value_enum)]
    binding_state: Option<BindingState>,
    /// Active means not suspended; it does not mean the user may sign in
    /// with single sign-on.
    #[arg(long, value_enum)]
    status: Option<UserStatus>,
    #[arg(long)]
    email: Option<String>,
    #[arg(long)]
    external_id: Option<String>,
    /// Part of the name, email or external ID.
    #[arg(long)]
    search: Option<String>,
}

#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
struct UserTarget {
    #[arg(value_name = "USER_ID")]
    user: Option<String>,
    #[arg(long)]
    external_id: Option<String>,
}

#[derive(Debug, Args)]
struct IdentityArgs {
    /// The exact company identity issuer to bind; requires --subject.
    #[arg(long, requires = "subject")]
    issuer: Option<String>,
    /// The subject the issuer asserts for this user; requires --issuer.
    #[arg(long, requires = "issuer")]
    subject: Option<String>,
}

#[derive(Debug, Args)]
struct Reason {
    /// Why, for the audit log.
    #[arg(long)]
    reason: String,
}

#[derive(Debug, Args)]
struct ChangeArgs {
    #[arg(value_name = "USER_ID")]
    user: String,
    #[command(flatten)]
    reason: Reason,
    /// Refuse the change unless the user is still at this revision.
    #[arg(long)]
    expected_revision: Option<u64>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum IdentitySource {
    Local,
    Company,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
enum BindingState {
    Local,
    Unbound,
    Bound,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
enum UserStatus {
    Active,
    Suspended,
}

/// The wire value of a unit `ValueEnum`, its kebab-case name: every value
/// here is one lowercase word.
fn wire(value: impl ValueEnum) -> Value {
    json!(
        value
            .to_possible_value()
            .expect("no skipped values")
            .get_name()
    )
}

impl IdentityArgs {
    fn value(self) -> Option<Value> {
        match (self.issuer, self.subject) {
            (Some(issuer), Some(subject)) => Some(json!({"issuer":issuer,"subject":subject})),
            _ => None,
        }
    }
}

impl ListFilter {
    fn params(self) -> Map<String, Value> {
        let mut params = Map::new();
        let mut set = |key: &str, value: Option<Value>| {
            if let Some(value) = value {
                params.insert(key.to_owned(), value);
            }
        };
        set("identitySource", self.identity_source.map(wire));
        set("bindingState", self.binding_state.map(wire));
        set("status", self.status.map(wire));
        set("email", self.email.map(Value::from));
        set("externalId", self.external_id.map(Value::from));
        set("search", self.search.map(Value::from));
        params
    }
}

impl ChangeArgs {
    fn params(self) -> Value {
        let mut params = json!({"userId": self.user, "reason": self.reason.reason});
        if let Some(revision) = self.expected_revision {
            params["expectedRevision"] = json!(revision);
        }
        params
    }
}

/// The operation and parameters a command sends; a full listing sends the
/// first page and follows its cursors.
fn request(command: UserCommand) -> (&'static str, Value) {
    match command {
        UserCommand::List {
            filter,
            cursor,
            limit,
            all: _,
        } => {
            let mut params = filter.params();
            if let Some(cursor) = cursor {
                params.insert("cursor".into(), json!(cursor));
            }
            if let Some(limit) = limit {
                params.insert("limit".into(), json!(limit));
            }
            ("platform/users/list", Value::Object(params))
        }
        UserCommand::Show {
            target: UserTarget { user, external_id },
        } => (
            "platform/users/get",
            match user {
                Some(id) => json!({"userId": id}),
                None => json!({"externalId": external_id}),
            },
        ),
        UserCommand::Put {
            external_id,
            name,
            email,
            identity,
            adopt_user,
            expected_revision,
        } => {
            let mut params = json!({"externalId": external_id, "name": name, "email": email});
            if let Some(identity) = identity.value() {
                params["identity"] = identity;
            }
            if let Some(id) = adopt_user {
                params["adoptUserId"] = json!(id);
            }
            if let Some(revision) = expected_revision {
                params["expectedRevision"] = json!(revision);
            }
            ("platform/users/put", params)
        }
        UserCommand::ResetIdentity {
            user,
            expected_revision,
            reason,
            identity,
        } => {
            let mut params = json!({
                "userId": user, "expectedRevision": expected_revision, "reason": reason.reason,
            });
            if let Some(identity) = identity.value() {
                params["identity"] = identity;
            }
            ("platform/users/reset-identity", params)
        }
        UserCommand::Suspend(args) => ("platform/users/suspend", args.params()),
        UserCommand::Restore(args) => ("platform/users/restore", args.params()),
    }
}

/// Follows `nextCursor` from the first page until the listing ends, keeping
/// the first page's filter and limit, and returns every user in one result.
async fn list_all<F, Fut>(mut params: Value, mut page: F) -> Result<Value>
where
    F: FnMut(Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let mut users = Vec::new();
    for _ in 0..MAX_LIST_PAGES {
        let mut result = page(params.clone()).await?;
        let Some(batch) = result.get_mut("users").and_then(Value::as_array_mut) else {
            anyhow::bail!("invalid user list response");
        };
        users.append(batch);
        match result.get("nextCursor") {
            Some(Value::String(cursor)) => {
                ensure!(
                    params.get("cursor").and_then(Value::as_str) != Some(cursor.as_str()),
                    "the Platform returned the same user list cursor twice"
                );
                params["cursor"] = json!(cursor);
            }
            None | Some(Value::Null) => return Ok(json!({"users": users, "nextCursor": null})),
            Some(_) => anyhow::bail!("invalid user list cursor"),
        }
    }
    anyhow::bail!("stopped listing users after {MAX_LIST_PAGES} pages")
}

pub(crate) async fn user(args: UserArgs) -> Result<()> {
    let all = matches!(args.command, UserCommand::List { all: true, .. });
    let (operation, params) = request(args.command);
    let result = if all {
        list_all(params, |params| {
            crate::platform_cli::call(operation, params)
        })
        .await?
    } else {
        crate::platform_cli::call(operation, params).await?
    };
    crate::platform_cli::show(&result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Command {
        #[command(subcommand)]
        command: UserCommand,
    }
    fn parse(args: &[&str]) -> Result<(&'static str, Value), clap::Error> {
        Command::try_parse_from(std::iter::once("user").chain(args.iter().copied()))
            .map(|command| request(command.command))
    }

    #[test]
    fn commands_send_contract_parameters_and_omit_absent_options() {
        assert_eq!(
            parse(&[
                "list",
                "--status",
                "suspended",
                "--identity-source",
                "company"
            ])
            .unwrap(),
            (
                "platform/users/list",
                json!({"status":"suspended","identitySource":"company"})
            )
        );
        assert_eq!(
            parse(&["show", "--external-id", "dir/1"]).unwrap(),
            ("platform/users/get", json!({"externalId":"dir/1"}))
        );
        assert_eq!(
            parse(&["show", "user-1"]).unwrap(),
            ("platform/users/get", json!({"userId":"user-1"}))
        );
        assert_eq!(
            parse(&[
                "put",
                "--external-id",
                "e1",
                "--name",
                "Ada",
                "--email",
                "ada@example.com",
                "--issuer",
                "https://id.example.com",
                "--subject",
                "s1",
            ])
            .unwrap(),
            (
                "platform/users/put",
                json!({"externalId":"e1","name":"Ada","email":"ada@example.com",
                       "identity":{"issuer":"https://id.example.com","subject":"s1"}})
            )
        );
        assert_eq!(
            parse(&[
                "reset-identity",
                "u",
                "--expected-revision",
                "3",
                "--reason",
                "Lost device"
            ])
            .unwrap(),
            (
                "platform/users/reset-identity",
                json!({"userId":"u","expectedRevision":3,"reason":"Lost device"})
            )
        );
        assert_eq!(
            parse(&["suspend", "u", "--reason", "Left"]).unwrap(),
            (
                "platform/users/suspend",
                json!({"userId":"u","reason":"Left"})
            )
        );
        assert_eq!(
            parse(&[
                "restore",
                "u",
                "--reason",
                "Back",
                "--expected-revision",
                "0"
            ])
            .unwrap(),
            (
                "platform/users/restore",
                json!({"userId":"u","reason":"Back","expectedRevision":0})
            )
        );
    }

    #[test]
    fn incomplete_or_ambiguous_requests_are_refused_before_sending() {
        for args in [
            vec!["show"],
            vec!["show", "u", "--external-id", "e"],
            vec![
                "put",
                "--external-id",
                "e",
                "--name",
                "A",
                "--email",
                "a@b.c",
                "--issuer",
                "https://i",
            ],
            vec![
                "put",
                "--external-id",
                "e",
                "--name",
                "A",
                "--email",
                "a@b.c",
                "--adopt-user",
                "u",
            ],
            vec!["reset-identity", "u", "--reason", "r"],
            vec!["suspend", "u"],
            vec!["list", "--limit", "0"],
            vec!["list", "--limit", "501"],
            vec!["list", "--all", "--cursor", "c"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_full_listing_follows_cursors_with_the_same_filter() {
        let seen = std::sync::Mutex::new(Vec::new());
        let result = list_all(json!({"status":"active"}), |params| {
            seen.lock().unwrap().push(params.clone());
            let page = match params.get("cursor").and_then(Value::as_str) {
                None => json!({"users":[{"id":"a"}],"nextCursor":"c1"}),
                Some("c1") => json!({"users":[{"id":"b"}],"nextCursor":null}),
                other => panic!("unexpected cursor {other:?}"),
            };
            async move { Ok(page) }
        })
        .await
        .unwrap();
        assert_eq!(
            result,
            json!({"users":[{"id":"a"},{"id":"b"}],"nextCursor":null})
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                json!({"status":"active"}),
                json!({"status":"active","cursor":"c1"})
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_full_listing_stops_on_a_repeated_cursor() {
        let error = list_all(json!({}), |_| async {
            Ok(json!({"users":[],"nextCursor":"same"}))
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("same user list cursor"));
    }
}
