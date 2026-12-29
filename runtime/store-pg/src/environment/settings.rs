//! Variables and network of an environment, and what a new one starts with.
//!
//! Both lock the environment's row for a change, so a variable or a
//! destination is never written to an environment that is closing at the same
//! moment, and concurrent writers of one environment see each other's names.

use credentials::{CredentialId, CredentialProviderId};
use environments::{
    ChangeEnvironmentNetwork, DestinationName, EnvironmentDestinationRecord,
    EnvironmentNetworkRecord, EnvironmentNetworkStore, EnvironmentVariableDelivery,
    EnvironmentVariableRecord, EnvironmentVariableSource, EnvironmentVariableStore, NetworkAccess,
    NetworkHost, PutEnvironmentVariables, ScheduleNetworkAttempt,
};

use super::*;

const VARIABLE_COLUMNS: &str = r#"
    environment_id, name, source_kind, value, credential_id, provider_id, vault_id,
    delivery, description, metadata_json, created_at_ms, updated_at_ms
"#;

const VARIABLE_CREDENTIAL_FK: &str = "environment_variables_credential_fk";
const VARIABLE_PROVIDER_FK: &str = "environment_variables_provider_fk";
const VARIABLE_VAULT_FK: &str = "environment_variables_vault_fk";

const DESTINATION_COLUMNS: &str =
    "name, host, ports, description, metadata_json, created_at_ms, updated_at_ms";

/// What a new environment starts with, written in the transaction that
/// creates it.
pub(super) struct NewSettings {
    variables: Vec<EnvironmentVariableRecord>,
    network: Option<EnvironmentNetworkRecord>,
    request: CreateEnvironment,
}

impl NewSettings {
    pub(super) fn of(request: &CreateEnvironment) -> Result<Self, EnvironmentRegistryError> {
        Ok(Self {
            variables: request.variable_records()?,
            network: request.network_record()?,
            request: request.clone(),
        })
    }

    pub(super) async fn insert(
        self,
        tx: &mut Transaction<'_, Postgres>,
        universe_id: Uuid,
    ) -> Result<(), EnvironmentRegistryError> {
        for variable in &self.variables {
            upsert_variable(tx, universe_id, variable).await?;
        }
        if let Some(network) = &self.network {
            write_network(tx, universe_id, network, &BTreeMap::new()).await?;
        }
        let numbers = workspaces::connection_numbers(tx, self.request.workspaces.len()).await?;
        for connection in &self.request.workspace_records(&numbers)? {
            workspaces::upsert_connection(tx, universe_id, connection).await?;
        }
        Ok(())
    }
}

impl PgStore {
    /// Nothing is owed any more once the provider reports the current
    /// revision.
    pub(super) async fn settle_reported_network(
        &self,
        record: &EnvironmentRecord,
    ) -> Result<(), EnvironmentRegistryError> {
        let Some(reported) = record.reported_network() else {
            return Ok(());
        };
        sqlx::query(
            r#"
            UPDATE environments SET
                network_next_attempt_at_ms = NULL, network_attempts = 0, network_message = NULL
            WHERE universe_id = $1 AND environment_id = $2 AND network_revision <= $3
              AND (network_next_attempt_at_ms IS NOT NULL OR network_message IS NOT NULL)
            "#,
        )
        .bind(self.config.universe_id)
        .bind(record.environment_id.as_str())
        .bind(i64::try_from(reported.revision).unwrap_or(i64::MAX))
        .execute(&self.pool)
        .await
        .map_err(|error| sql_error("settle environment network", error))?;
        Ok(())
    }

    /// Lock an environment for a change of its settings.
    async fn lock_changeable(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        environment_id: &EnvironmentId,
    ) -> Result<EnvironmentRecord, EnvironmentRegistryError> {
        let record = lock_environment(tx, self.config.universe_id, environment_id).await?;
        require_changeable(&record)?;
        Ok(record)
    }

    async fn change_network_row(
        &self,
        environment_id: &EnvironmentId,
        change: impl FnOnce(
            &EnvironmentRecord,
            &mut EnvironmentNetworkRecord,
        ) -> Result<bool, EnvironmentRegistryError>,
    ) -> Result<EnvironmentNetworkRecord, EnvironmentRegistryError> {
        let universe_id = self.config.universe_id;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| sql_error("begin network change", error))?;
        let environment = lock_environment(&mut tx, universe_id, environment_id).await?;
        let mut record = read_network(&mut tx, universe_id, environment_id).await?;
        let before = record.destinations.clone();
        if change(&environment, &mut record)? {
            write_network(&mut tx, universe_id, &record, &before).await?;
            tx.commit()
                .await
                .map_err(|error| sql_error("commit network change", error))?;
            self.changed(
                crate::changes::ChangeKind::Environment,
                environment_id.as_str(),
            );
        }
        Ok(record)
    }
}

fn require_changeable(environment: &EnvironmentRecord) -> Result<(), EnvironmentRegistryError> {
    if environment.state == EnvironmentState::Closed {
        return invalid(format!(
            "environment {} is closed",
            environment.environment_id
        ));
    }
    Ok(())
}

#[async_trait]
impl EnvironmentVariableStore for PgStore {
    async fn put_variables(
        &self,
        request: PutEnvironmentVariables,
    ) -> Result<Vec<EnvironmentVariableRecord>, EnvironmentRegistryError> {
        let universe_id = self.config.universe_id;
        let environment_id = request.environment_id.clone();
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| sql_error("begin environment variables put", error))?;
        self.lock_changeable(&mut tx, &environment_id).await?;
        let existing = list_variables(&mut *tx, universe_id, &environment_id).await?;
        let records = request.records(&existing)?;
        for record in &records {
            upsert_variable(&mut tx, universe_id, record).await?;
        }
        tx.commit()
            .await
            .map_err(|error| sql_error("commit environment variables put", error))?;
        self.changed(
            crate::changes::ChangeKind::Environment,
            environment_id.as_str(),
        );
        Ok(records)
    }

    async fn list_variables(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<Vec<EnvironmentVariableRecord>, EnvironmentRegistryError> {
        list_variables(&self.pool, self.config.universe_id, environment_id).await
    }

    async fn delete_variable(
        &self,
        environment_id: &EnvironmentId,
        name: &str,
    ) -> Result<EnvironmentVariableRecord, EnvironmentRegistryError> {
        let query = format!(
            "DELETE FROM environment_variables WHERE universe_id = $1 AND environment_id = $2 AND name = $3 RETURNING {VARIABLE_COLUMNS}"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(environment_id.as_str())
            .bind(name)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| sql_error("delete environment variable", error))?
            .ok_or_else(|| {
                not_found("environment_variable", &format!("{environment_id}/{name}"))
            })?;
        self.changed(
            crate::changes::ChangeKind::Environment,
            environment_id.as_str(),
        );
        variable_from_row(&row)
    }
}

#[async_trait]
impl EnvironmentNetworkStore for PgStore {
    async fn read_network(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<EnvironmentNetworkRecord, EnvironmentRegistryError> {
        let mut connection = self
            .pool
            .acquire()
            .await
            .map_err(|error| sql_error("acquire connection", error))?;
        read_network(&mut connection, self.config.universe_id, environment_id).await
    }

    async fn change_network(
        &self,
        request: ChangeEnvironmentNetwork,
    ) -> Result<EnvironmentNetworkRecord, EnvironmentRegistryError> {
        let environment_id = request.environment_id.clone();
        self.change_network_row(&environment_id, |environment, record| {
            require_changeable(environment)?;
            request.apply(record, environment.provisioned().is_some())
        })
        .await
    }

    async fn schedule_network_attempt(
        &self,
        request: ScheduleNetworkAttempt,
    ) -> Result<EnvironmentNetworkRecord, EnvironmentRegistryError> {
        let environment_id = request.environment_id.clone();
        // An environment that closed since is owed nothing.
        self.change_network_row(&environment_id, |environment, record| {
            Ok(environment.state != EnvironmentState::Closed && request.apply(record))
        })
        .await
    }

    async fn list_network_work(
        &self,
        now_ms: i64,
        limit: u32,
    ) -> Result<Vec<EnvironmentRecord>, EnvironmentRegistryError> {
        let query = format!(
            "SELECT {ENVIRONMENT_COLUMNS} {ENVIRONMENT_FROM} WHERE e.universe_id = $1 AND e.state = 'open' AND e.network_next_attempt_at_ms <= $2 ORDER BY e.network_next_attempt_at_ms, e.environment_id LIMIT $3"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(now_ms)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await
            .map_err(|error| sql_error("list environment network work", error))?;
        Ok(decode_rows(&rows, environment_from_row, "environment"))
    }
}

async fn list_variables(
    executor: impl sqlx::PgExecutor<'_>,
    universe_id: Uuid,
    environment_id: &EnvironmentId,
) -> Result<Vec<EnvironmentVariableRecord>, EnvironmentRegistryError> {
    let query = format!(
        "SELECT {VARIABLE_COLUMNS} FROM environment_variables WHERE universe_id = $1 AND environment_id = $2 ORDER BY name COLLATE \"C\""
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(universe_id)
        .bind(environment_id.as_str())
        .fetch_all(executor)
        .await
        .map_err(|error| sql_error("list environment variables", error))?;
    Ok(decode_rows(
        &rows,
        variable_from_row,
        "environment variable",
    ))
}

async fn upsert_variable(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    record: &EnvironmentVariableRecord,
) -> Result<(), EnvironmentRegistryError> {
    let (kind, value, credential_id, provider_id) = source_columns(&record.source);
    sqlx::query(
        r#"
        INSERT INTO environment_variables (
            universe_id, environment_id, name, source_kind, value, credential_id, provider_id,
            vault_id, delivery, description, metadata_json, created_at_ms, updated_at_ms
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
        ON CONFLICT (universe_id, environment_id, name) DO UPDATE SET
            source_kind = EXCLUDED.source_kind, value = EXCLUDED.value,
            credential_id = EXCLUDED.credential_id, provider_id = EXCLUDED.provider_id,
            vault_id = EXCLUDED.vault_id, delivery = EXCLUDED.delivery,
            description = EXCLUDED.description, metadata_json = EXCLUDED.metadata_json,
            updated_at_ms = EXCLUDED.updated_at_ms
        "#,
    )
    .bind(universe_id)
    .bind(record.environment_id.as_str())
    .bind(&record.name)
    .bind(kind)
    .bind(value)
    .bind(credential_id)
    .bind(provider_id)
    .bind(record.source.vault_id())
    .bind(record.delivery.as_str())
    .bind(record.description.as_deref())
    .bind(metadata_filter_json(&record.metadata))
    .bind(record.created_at_ms)
    .bind(record.updated_at_ms)
    .execute(&mut **tx)
    .await
    .map_err(|error| map_variable_error(&record.source, error))?;
    Ok(())
}

/// The source kind with its value, credential id and provider id columns;
/// exactly one of the three is set.
fn source_columns(
    source: &EnvironmentVariableSource,
) -> (&'static str, Option<&str>, Option<&str>, Option<&str>) {
    match source {
        EnvironmentVariableSource::Value { value } => ("value", Some(value), None, None),
        EnvironmentVariableSource::Credential { credential_id, .. } => {
            ("credential", None, Some(credential_id.as_str()), None)
        }
        EnvironmentVariableSource::ProviderKey { provider_id, .. } => {
            ("provider_key", None, None, Some(provider_id.as_str()))
        }
    }
}

fn map_variable_error(
    source: &EnvironmentVariableSource,
    error: sqlx::Error,
) -> EnvironmentRegistryError {
    match (foreign_key_of(&error), source) {
        (
            Some(VARIABLE_CREDENTIAL_FK),
            EnvironmentVariableSource::Credential {
                credential_id,
                vault_id,
            },
        ) => invalid_error(format!(
            "credential {credential_id} does not exist in vault {vault_id}"
        )),
        (
            Some(VARIABLE_PROVIDER_FK),
            EnvironmentVariableSource::ProviderKey {
                provider_id,
                vault_id,
            },
        ) => invalid_error(format!(
            "credential provider {provider_id} does not exist in vault {vault_id}"
        )),
        (
            Some(VARIABLE_VAULT_FK),
            EnvironmentVariableSource::Credential { vault_id, .. }
            | EnvironmentVariableSource::ProviderKey { vault_id, .. },
        ) => invalid_error(format!(
            "credential vault {vault_id} is not attached to this universe"
        )),
        _ => sql_error("put environment variable", error),
    }
}

fn variable_from_row(row: &PgRow) -> Result<EnvironmentVariableRecord, EnvironmentRegistryError> {
    let kind = column(row, "source_kind")?;
    let vault_id = || -> Result<Uuid, EnvironmentRegistryError> {
        row.try_get::<Option<Uuid>, _>("vault_id")
            .map_err(|e| sql_error("decode variable vault", e))?
            .ok_or_else(|| store_message("a secret variable has no vault"))
    };
    let source = match kind.as_str() {
        "value" => EnvironmentVariableSource::Value {
            value: column(row, "value")?,
        },
        "credential" => EnvironmentVariableSource::Credential {
            credential_id: parse_id(row, "credential_id", CredentialId::try_new)?,
            vault_id: vault_id()?,
        },
        "provider_key" => EnvironmentVariableSource::ProviderKey {
            provider_id: parse_id(row, "provider_id", CredentialProviderId::try_new)?,
            vault_id: vault_id()?,
        },
        other => return Err(store_message(format!("unknown variable source: {other}"))),
    };
    let delivery = column(row, "delivery")?;
    let record = EnvironmentVariableRecord {
        environment_id: parse_id(row, "environment_id", EnvironmentId::try_new)?,
        name: column(row, "name")?,
        source,
        delivery: EnvironmentVariableDelivery::parse(&delivery)
            .ok_or_else(|| store_message(format!("unknown variable delivery: {delivery}")))?,
        description: optional_string(row, "description")?,
        metadata: json_column(row, "metadata_json")?,
        created_at_ms: scalar(row, "created_at_ms")?,
        updated_at_ms: scalar(row, "updated_at_ms")?,
    };
    record.validate()?;
    Ok(record)
}

async fn read_network(
    connection: &mut sqlx::PgConnection,
    universe_id: Uuid,
    environment_id: &EnvironmentId,
) -> Result<EnvironmentNetworkRecord, EnvironmentRegistryError> {
    let row = sqlx::query(
        r#"
        SELECT network_access, network_revision, network_next_attempt_at_ms, network_attempts,
               network_message
        FROM environments WHERE universe_id = $1 AND environment_id = $2
        "#,
    )
    .bind(universe_id)
    .bind(environment_id.as_str())
    .fetch_optional(&mut *connection)
    .await
    .map_err(|error| sql_error("read environment network", error))?
    .ok_or_else(|| not_found("environment", environment_id))?;
    let query = format!(
        "SELECT {DESTINATION_COLUMNS} FROM environment_destinations WHERE universe_id = $1 AND environment_id = $2"
    );
    let destinations = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(universe_id)
        .bind(environment_id.as_str())
        .fetch_all(&mut *connection)
        .await
        .map_err(|error| sql_error("read environment destinations", error))?;
    let access = column(&row, "network_access")?;
    Ok(EnvironmentNetworkRecord {
        environment_id: environment_id.clone(),
        access: network_access_from_str(&access)?,
        // A destination that no longer decodes must not vanish from a
        // restricted machine's list without a word, so it fails the read.
        destinations: destinations
            .iter()
            .map(destination_from_row)
            .collect::<Result<_, _>>()?,
        revision: scalar(&row, "network_revision")?
            .try_into()
            .map_err(|_| store_message("network revision is negative"))?,
        next_attempt_at_ms: optional_i64(&row, "network_next_attempt_at_ms")?,
        attempts: row
            .try_get::<i32, _>("network_attempts")
            .map_err(|e| sql_error("decode network attempts", e))?
            .try_into()
            .map_err(|_| store_message("network attempts is negative"))?,
        message: optional_string(&row, "network_message")?,
    })
}

/// Write a network whose environment row is locked. `before` is what the
/// destinations were.
async fn write_network(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    record: &EnvironmentNetworkRecord,
    before: &BTreeMap<DestinationName, EnvironmentDestinationRecord>,
) -> Result<(), EnvironmentRegistryError> {
    let environment_id = record.environment_id.as_str();
    sqlx::query(
        r#"
        UPDATE environments SET
            network_access = $3, network_revision = $4, network_next_attempt_at_ms = $5,
            network_attempts = $6, network_message = $7
        WHERE universe_id = $1 AND environment_id = $2
        "#,
    )
    .bind(universe_id)
    .bind(environment_id)
    .bind(network_access_str(record.access))
    .bind(
        i64::try_from(record.revision)
            .map_err(|_| invalid_error("network revision is out of range"))?,
    )
    .bind(record.next_attempt_at_ms)
    .bind(i32::try_from(record.attempts).unwrap_or(i32::MAX))
    .bind(record.message.as_deref())
    .execute(&mut **tx)
    .await
    .map_err(|error| sql_error("write environment network", error))?;
    let removed: Vec<&str> = before
        .keys()
        .filter(|name| !record.destinations.contains_key(*name))
        .map(DestinationName::as_str)
        .collect();
    if !removed.is_empty() {
        sqlx::query(
            "DELETE FROM environment_destinations WHERE universe_id = $1 AND environment_id = $2 AND name = ANY($3)",
        )
        .bind(universe_id)
        .bind(environment_id)
        .bind(&removed)
        .execute(&mut **tx)
        .await
        .map_err(|error| sql_error("delete environment destinations", error))?;
    }
    for (name, destination) in &record.destinations {
        if before.get(name) == Some(destination) {
            continue;
        }
        sqlx::query(
            r#"
            INSERT INTO environment_destinations (
                universe_id, environment_id, name, host, ports, description, metadata_json,
                created_at_ms, updated_at_ms
            ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)
            ON CONFLICT (universe_id, environment_id, name) DO UPDATE SET
                host = EXCLUDED.host, ports = EXCLUDED.ports,
                description = EXCLUDED.description, metadata_json = EXCLUDED.metadata_json,
                updated_at_ms = EXCLUDED.updated_at_ms
            "#,
        )
        .bind(universe_id)
        .bind(environment_id)
        .bind(name.as_str())
        .bind(destination.host.as_str())
        .bind(
            destination
                .ports
                .iter()
                .map(|port| i32::from(*port))
                .collect::<Vec<_>>(),
        )
        .bind(destination.description.as_deref())
        .bind(metadata_filter_json(&destination.metadata))
        .bind(destination.created_at_ms)
        .bind(destination.updated_at_ms)
        .execute(&mut **tx)
        .await
        .map_err(|error| sql_error("write environment destination", error))?;
    }
    Ok(())
}

fn destination_from_row(
    row: &PgRow,
) -> Result<(DestinationName, EnvironmentDestinationRecord), EnvironmentRegistryError> {
    let ports: Vec<i32> = row
        .try_get("ports")
        .map_err(|e| sql_error("decode destination ports", e))?;
    Ok((
        parse_id(row, "name", DestinationName::new)?,
        EnvironmentDestinationRecord {
            host: parse_id(row, "host", NetworkHost::new)?,
            ports: ports
                .into_iter()
                .map(u16::try_from)
                .collect::<Result<_, _>>()
                .map_err(|_| store_message("a destination port is out of range"))?,
            description: optional_string(row, "description")?,
            metadata: json_column(row, "metadata_json")?,
            created_at_ms: scalar(row, "created_at_ms")?,
            updated_at_ms: scalar(row, "updated_at_ms")?,
        },
    ))
}

fn network_access_str(access: NetworkAccess) -> &'static str {
    match access {
        NetworkAccess::Open => "open",
        NetworkAccess::Restricted => "restricted",
    }
}

fn network_access_from_str(value: &str) -> Result<NetworkAccess, EnvironmentRegistryError> {
    match value {
        "open" => Ok(NetworkAccess::Open),
        "restricted" => Ok(NetworkAccess::Restricted),
        other => Err(store_message(format!("unknown network access: {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_source_kinds_and_deliveries_match_the_schema() {
        let schema = crate::ENVIRONMENT_VARIABLES_AND_NETWORK_SCHEMA_SQL;
        for source in [
            EnvironmentVariableSource::Value {
                value: "eu-west-1".to_owned(),
            },
            EnvironmentVariableSource::Credential {
                credential_id: CredentialId::new("cred_repo"),
                vault_id: Uuid::nil(),
            },
            EnvironmentVariableSource::ProviderKey {
                provider_id: CredentialProviderId::new("model:openai"),
                vault_id: Uuid::nil(),
            },
        ] {
            let (kind, value, credential, provider) = source_columns(&source);
            assert!(
                schema.contains(&format!("source_kind = '{kind}'")),
                "{kind}"
            );
            assert_eq!(
                [value, credential, provider].iter().flatten().count(),
                1,
                "{kind}"
            );
        }
        assert!(schema.contains("CHECK (delivery IN ('value', 'file'))"));
        for access in [NetworkAccess::Open, NetworkAccess::Restricted] {
            let stored = network_access_str(access);
            assert!(schema.contains(&format!("'{stored}'")), "{stored}");
            assert_eq!(network_access_from_str(stored).unwrap(), access);
        }
    }

    #[test]
    fn variable_constraints_are_the_migrated_ones() {
        for constraint in [
            VARIABLE_CREDENTIAL_FK,
            VARIABLE_PROVIDER_FK,
            VARIABLE_VAULT_FK,
        ] {
            assert!(
                crate::migrations::migrated_constraint_exists(constraint),
                "{constraint}"
            );
        }
    }
}
