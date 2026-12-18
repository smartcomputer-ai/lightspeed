//! Configuration as documents (`lightspeed config …`): `export` writes the
//! configuration of a universe, a shared vault, a Platform organization or a
//! Platform template as a file, `apply` makes them match files, `diff` reports what `apply` would
//! change, and `schema` prints the JSON Schema of such a file.
//!
//! All three are ordinary clients of the public API. A document holds the
//! API's own inputs, so there is nothing here the other commands could not
//! do one resource at a time.

mod document;
mod environment_providers;
mod export;
mod plan;
mod platform;
mod resources;
mod schema;
mod templates;
mod workspaces;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};

use self::{
    document::Format,
    plan::{Action, DocumentPlan, Step},
};
use crate::connection::ResolvedConnection;

#[derive(Args, Debug, Clone)]
pub(crate) struct ConfigArgs {
    #[command(subcommand)]
    command: ConfigCommand,
}

#[derive(Subcommand, Debug, Clone)]
enum ConfigCommand {
    /// Write the configuration of the selected universe, with `--kind vault`
    /// of a shared vault, with `--kind organization` of the selected
    /// organization, with `--kind template` of a template, or with
    /// `--kind environment-provider` of a deployment environment provider,
    /// as a document.
    Export(ExportArgs),
    /// Report what `apply` would change, without writing anything. Exits
    /// with status 2 when something would change.
    Diff(DocumentArgs),
    /// Make universes, shared vaults, organizations, templates and
    /// environment providers match configuration documents. Safe to repeat: a document that already
    /// matches changes nothing.
    Apply(ApplyArgs),
    /// Print the JSON Schema of a configuration document, for editors and
    /// other tools to validate against. Contacts no runtime.
    Schema,
}

impl ConfigArgs {
    pub(crate) fn prepare_enrollment(&mut self) -> Result<Option<serde_json::Value>> {
        let ConfigCommand::Apply(args) = &mut self.command else {
            return Ok(None);
        };
        if !args.enroll {
            return Ok(None);
        }
        let documents = document::load(&args.document.files)?;
        anyhow::ensure!(
            args.document.universe_id.is_none() || documents.len() == 1,
            "--universe-id requires exactly one document"
        );
        let mut organizations = documents
            .iter()
            .filter_map(|loaded| match &loaded.document {
                document::Document::Organization(org) => Some(org),
                _ => None,
            });
        let org = organizations
            .next()
            .context("--enroll requires exactly one organization document")?;
        anyhow::ensure!(
            organizations.next().is_none(),
            "--enroll requires exactly one organization document"
        );
        anyhow::ensure!(
            org.personal.is_none(),
            "--enroll requires a shared organization"
        );
        let params = serde_json::json!({"handle": org.handle, "name": org.display_name.as_deref().unwrap_or(&org.handle)});
        args.loaded = Some(documents);
        Ok(Some(params))
    }

    pub(crate) fn wait_seconds(&self) -> Option<u64> {
        match &self.command {
            ConfigCommand::Apply(args) => args.wait,
            _ => None,
        }
    }
    /// Whether the command runs without a runtime connection.
    pub(crate) fn offline(&self) -> bool {
        matches!(self.command, ConfigCommand::Schema)
    }
}

pub(crate) async fn handle(args: ConfigArgs) -> Result<()> {
    match args.command {
        ConfigCommand::Export(args) => export(args).await,
        ConfigCommand::Diff(args) => diff(args).await,
        ConfigCommand::Apply(args) => apply(args).await,
        ConfigCommand::Schema => {
            print!("{}", schema::rendered());
            Ok(())
        }
    }
}

#[derive(Args, Debug, Clone)]
pub(crate) struct DocumentArgs {
    /// A configuration document, or a directory of them (read recursively).
    /// YAML and JSON are both accepted.
    #[arg(short = 'f', long = "file", required = true, num_args = 1..)]
    files: Vec<PathBuf>,
    #[command(flatten)]
    owner: crate::platform_cli::InitialOwnerArgs,
    /// Reuse a provisioning UUID when retrying one document after interruption.
    #[arg(long)]
    universe_id: Option<uuid::Uuid>,
    /// Print one JSON object per resource instead of lines for people.
    #[arg(long)]
    json: bool,
    /// Treat warnings, such as a vault or rule left out, as conflicts: the
    /// command fails and `apply` writes nothing.
    #[arg(long)]
    strict: bool,
}

#[derive(Args, Debug, Clone)]
pub(crate) struct ApplyArgs {
    /// Enroll the workload using the single organization document before planning.
    #[arg(long)]
    enroll: bool,
    #[arg(skip)]
    loaded: Option<Vec<document::LoadedDocument>>,
    #[command(flatten)]
    document: DocumentArgs,
    /// Wait up to this many seconds for Runtime startup (60 when no value is given).
    #[arg(long, num_args = 0..=1, default_missing_value = "60", value_parser = clap::value_parser!(u64).range(1..=3600))]
    wait: Option<u64>,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum ExportKind {
    /// The selected universe.
    Universe,
    /// The shared vault `--vault` names.
    Vault,
    /// The selected Platform organization.
    Organization,
    /// The Platform template `--template` names.
    Template,
    /// The deployment environment provider `--provider` names.
    EnvironmentProvider,
}

#[derive(Args, Debug, Clone)]
pub(crate) struct ExportArgs {
    /// What to export: the selected universe, a shared vault, or the
    /// selected organization or a template (Platform only).
    #[arg(long, value_enum, default_value = "universe")]
    kind: ExportKind,
    /// The shared vault to export with `--kind vault`, by handle or UUID.
    #[arg(long, value_name = "HANDLE")]
    vault: Option<String>,
    /// The template to export with `--kind template`, by handle or id.
    #[arg(long, value_name = "HANDLE")]
    template: Option<String>,
    /// The provider to export with `--kind environment-provider`, by id.
    #[arg(long, value_name = "ID")]
    provider: Option<String>,
    /// Write the document to this file instead of standard output.
    #[arg(short = 'o', long = "output")]
    output: Option<PathBuf>,
    /// The syntax to write; taken from the output file's extension when
    /// omitted, and YAML otherwise.
    #[arg(long, value_enum)]
    format: Option<Format>,
    /// Write each profile to a JSON file in this directory and include it
    /// from the document.
    #[arg(long = "profiles-dir", requires = "output")]
    profiles_dir: Option<PathBuf>,
    /// Write the files of workspaces kept as snapshots under this directory,
    /// a folder per workspace, and name them from the document with `from`.
    /// Needed when a template or a universe document's managed workspace
    /// holds files.
    #[arg(long = "files-dir", requires = "output")]
    files_dir: Option<PathBuf>,
}

impl ExportArgs {
    /// Where the written document's relative paths start: the output's
    /// directory.
    fn document_dir(&self) -> &std::path::Path {
        self.output
            .as_deref()
            .and_then(std::path::Path::parent)
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."))
    }

    fn files(&self) -> export::FilesExport<'_> {
        export::FilesExport {
            files_dir: self.files_dir.as_deref(),
            document_dir: self.document_dir(),
        }
    }
}

fn base_connection() -> ResolvedConnection {
    crate::connection::active().clone()
}

async fn plan_all(
    documents: &[document::LoadedDocument],
    args: &DocumentArgs,
) -> Result<(Vec<DocumentPlan>, platform::PersonalOrganizations)> {
    let (owner, universe_id) = (&args.owner, args.universe_id);
    anyhow::ensure!(
        universe_id.is_none() || documents.len() == 1,
        "--universe-id requires exactly one document"
    );
    let base = base_connection();
    let mut declared = platform::Declared::of(documents);
    let mut ordered: Vec<&document::LoadedDocument> = documents.iter().collect();
    ordered.sort_by_key(|loaded| apply_rank(&loaded.document));
    let mut plans = Vec::new();
    for loaded in ordered {
        plans.push(
            plan::plan_with_owner(&base, loaded, owner.value(), universe_id, &mut declared)
                .await
                .with_context(|| format!("{}", loaded.path.display()))?,
        );
    }
    if args.strict {
        plans
            .iter_mut()
            .for_each(DocumentPlan::treat_warnings_as_conflicts);
    }
    Ok((plans, declared.personal))
}

/// The order documents are planned and applied in: organizations first, so
/// the universes and grants that need them find them, then shared vaults and
/// environment providers, so the universes that use them and the credentials
/// in them find them, then templates, which name shared vaults and which
/// universes link.
fn apply_rank(document: &document::Document) -> u8 {
    match document {
        document::Document::Organization(_) => 0,
        document::Document::Vault(_) | document::Document::EnvironmentProvider(_) => 1,
        document::Document::Template(_) => 2,
        document::Document::Universe(_) => 3,
    }
}

/// `lightspeed config diff`: exit status 0 when nothing would change, 2 when
/// something would.
async fn diff(args: DocumentArgs) -> Result<()> {
    let (plans, _) = plan_all(&document::load(&args.files)?, &args).await?;
    report(&plans, args.json)?;
    if plans.iter().any(DocumentPlan::has_conflicts) {
        bail!("the documents ask for changes apply will not make");
    }
    if plans.iter().any(DocumentPlan::has_changes) {
        std::process::exit(2);
    }
    Ok(())
}

/// `lightspeed config apply`: every document is planned before anything is
/// written, so a document that cannot be applied changes nothing.
async fn apply(args: ApplyArgs) -> Result<()> {
    let enrolled = args.enroll;
    let documents = match args.loaded {
        Some(documents) => documents,
        None => document::load(&args.document.files)?,
    };
    let args = args.document;
    let (mut plans, mut personal) = plan_all(&documents, &args).await?;
    if plans.iter().any(DocumentPlan::has_conflicts) {
        report(&plans, args.json)?;
        if enrolled {
            bail!("enrollment completed, but the configuration plan has conflicts");
        }
        bail!("the documents ask for changes apply will not make; nothing was written");
    }
    let mut outcome = Ok(());
    for plan in &mut plans {
        outcome = plan::apply(plan, &mut personal).await;
        if outcome.is_err() {
            break;
        }
    }
    report(&plans, args.json)?;
    outcome
}

/// `lightspeed config export`.
async fn export(args: ExportArgs) -> Result<()> {
    let base = base_connection();
    anyhow::ensure!(
        args.vault.is_none() || args.kind == ExportKind::Vault,
        "--vault names the vault to export with --kind vault"
    );
    anyhow::ensure!(
        args.template.is_none() || args.kind == ExportKind::Template,
        "--template names the template to export with --kind template"
    );
    anyhow::ensure!(
        args.provider.is_none() || args.kind == ExportKind::EnvironmentProvider,
        "--provider names the provider to export with --kind environment-provider"
    );
    if args.kind == ExportKind::EnvironmentProvider {
        anyhow::ensure!(
            args.profiles_dir.is_none() && args.files_dir.is_none(),
            "--profiles-dir and --files-dir apply to universe documents and templates"
        );
        let provider = args
            .provider
            .as_deref()
            .context("name the provider to export with --provider")?;
        let document = environment_providers::export(&base, provider).await?;
        return write_export(&args, &document);
    }
    if args.kind == ExportKind::Template {
        platform::require_platform(&base, "a template")?;
        anyhow::ensure!(
            args.profiles_dir.is_none(),
            "--profiles-dir applies to universe documents"
        );
        let template = args
            .template
            .as_deref()
            .context("name the template to export with --template")?;
        let target = plan::connect(&base, None).await?;
        let document = templates::export_template(&target, template, args.files()).await?;
        return write_export(&args, &document);
    }
    if args.kind == ExportKind::Vault {
        anyhow::ensure!(
            args.profiles_dir.is_none() && args.files_dir.is_none(),
            "--profiles-dir and --files-dir apply to universe documents and templates"
        );
        let vault = args
            .vault
            .as_deref()
            .context("name the vault to export with --vault")?;
        let document = export::vault(&base, vault).await?;
        return write_export(&args, &document);
    }
    if args.kind == ExportKind::Organization {
        platform::require_platform(&base, "an organization")?;
        anyhow::ensure!(
            args.profiles_dir.is_none() && args.files_dir.is_none(),
            "--profiles-dir and --files-dir apply to universe documents and templates"
        );
        let organization = base
            .selected_organization()
            .context("no organization selected; name one with --organization")?
            .to_owned();
        let target = plan::connect(&base, None).await?;
        let document = platform::export_organization(&target, &organization).await?;
        return write_export(&args, &document);
    }
    let universe = base
        .active_universe()
        .context("no universe selected; name one with --universe")?;
    let mut exported = export::universe(&base, &universe, args.files()).await?;
    if let Some(profiles_dir) = &args.profiles_dir {
        export::split_profiles(&mut exported, profiles_dir, args.document_dir())?;
    }
    write_export(&args, &exported)
}

fn write_export(args: &ExportArgs, exported: &impl serde::Serialize) -> Result<()> {
    let format = args.format.unwrap_or_else(|| {
        match args
            .output
            .as_deref()
            .and_then(|path| path.extension())
            .and_then(|extension| extension.to_str())
        {
            Some("json") => Format::Json,
            _ => Format::Yaml,
        }
    });
    let text = format.render(exported)?;
    match &args.output {
        Some(output) => {
            if let Some(parent) = output
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create {}", parent.display()))?;
            }
            std::fs::write(output, text).with_context(|| format!("write {}", output.display()))?;
            // A template never holds a secret, so it has no sources to bind.
            if args.kind == ExportKind::Template {
                eprintln!("Wrote {} ({}).", output.display(), format.extension());
            } else {
                eprintln!(
                    "Wrote {} ({}). Secrets are named by placeholder sources; bind them before applying it elsewhere.",
                    output.display(),
                    format.extension()
                );
            }
        }
        None => print!("{text}"),
    }
    Ok(())
}

/// Whether the report shows a step: a step that only carries work out is
/// shown when it failed.
fn shown(step: &&Step) -> bool {
    !step.quiet || step.action == Action::Failed
}

fn report(plans: &[DocumentPlan], json: bool) -> Result<()> {
    if json {
        let steps: Vec<&Step> = plans
            .iter()
            .flat_map(|plan| &plan.steps)
            .filter(shown)
            .collect();
        println!("{}", serde_json::to_string_pretty(&steps)?);
        return Ok(());
    }
    for plan in plans {
        println!("{}", plan.subject);
        let steps: Vec<&Step> = plan.steps.iter().filter(shown).collect();
        let mut unchanged = 0;
        for step in &steps {
            if step.action == Action::Unchanged {
                unchanged += 1;
            } else {
                println!("{}", step.line());
                for detail in &step.details {
                    println!("      {detail}");
                }
            }
        }
        let changed = steps.iter().filter(|step| step.done).count();
        let pending = steps
            .iter()
            .filter(|step| !step.done && is_change(step))
            .count();
        let warnings = steps
            .iter()
            .filter(|step| step.action == Action::Skipped)
            .count();
        println!("  {}", summary(changed, pending, unchanged, warnings));
    }
    Ok(())
}

fn is_change(step: &Step) -> bool {
    step.action.changes()
}

fn summary(changed: usize, pending: usize, unchanged: usize, warnings: usize) -> String {
    let mut parts = Vec::new();
    if changed > 0 {
        parts.push(format!("{changed} changed"));
    }
    if pending > 0 {
        parts.push(format!("{pending} to change"));
    }
    parts.push(format!("{unchanged} unchanged"));
    match warnings {
        0 => {}
        1 => parts.push("1 warning".to_owned()),
        _ => parts.push(format!("{warnings} warnings")),
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_documents_are_applied_after_organizations_and_before_templates_and_universes() {
        let directory = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for (name, text) in [
            (
                "0.yaml",
                "schemaVersion: 1\nkind: template\nhandle: analyst-tools\n",
            ),
            (
                "a.yaml",
                "schemaVersion: 1\nkind: universe\nhandle: research\n",
            ),
            ("b.yaml", "schemaVersion: 1\nkind: vault\nhandle: shared\n"),
            (
                "c.yaml",
                "schemaVersion: 1\nkind: organization\nhandle: acme\n",
            ),
        ] {
            let path = directory.path().join(name);
            std::fs::write(&path, text).unwrap();
            paths.push(path);
        }
        let documents = document::load(&paths).unwrap();
        let mut ordered: Vec<_> = documents.iter().collect();
        ordered.sort_by_key(|loaded| apply_rank(&loaded.document));
        let subjects: Vec<String> = ordered.iter().map(|loaded| loaded.subject()).collect();
        assert_eq!(
            subjects,
            [
                "organization acme",
                "vault shared",
                "template analyst-tools",
                "universe research"
            ]
        );
    }

    #[test]
    fn the_summary_counts_what_was_and_what_would_be_changed() {
        assert_eq!(summary(0, 0, 4, 0), "4 unchanged");
        assert_eq!(summary(0, 3, 4, 0), "3 to change, 4 unchanged");
        assert_eq!(summary(2, 1, 0, 0), "2 changed, 1 to change, 0 unchanged");
        assert_eq!(summary(0, 1, 2, 1), "1 to change, 2 unchanged, 1 warning");
        assert_eq!(summary(0, 0, 0, 3), "0 unchanged, 3 warnings");
    }
}
