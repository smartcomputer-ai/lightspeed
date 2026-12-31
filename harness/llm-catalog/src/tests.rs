use super::*;

const EVERY_API_KIND: [&str; 8] = [
    "openai:responses",
    "openai:completions",
    "anthropic:messages",
    "openai:decisions",
    "openrouter:decisions",
    "openai:images",
    "openrouter:images",
    "openai:audio-transcriptions",
];
const TRANSCRIPTION_API_KIND: &str = "openai:audio-transcriptions";

fn catalog(files: &[&str]) -> ModelCatalog {
    let names: Vec<String> = (0..files.len())
        .map(|index| format!("site-{index}.yaml"))
        .collect();
    let sources: Vec<CatalogSource<'_>> = files
        .iter()
        .zip(&names)
        .map(|(text, name)| CatalogSource { name, text })
        .collect();
    ModelCatalog::with_deployment_files(&sources).expect("valid catalog files")
}

fn parse_error(text: &str) -> CatalogError {
    ModelCatalog::parse_file(CatalogSource {
        name: "site.yaml",
        text,
    })
    .expect_err("invalid catalog file")
}

fn efforts(values: &[&str]) -> Option<Vec<String>> {
    Some(values.iter().map(|value| (*value).to_owned()).collect())
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

// ---------------------------------------------------------------------------
// Parsing and validation

#[test]
fn unknown_field_reports_file_line_and_column() {
    let error = parse_error("version: 1\nmodels:\n  zeta-1:\n    contextWindow: 5\n");
    let CatalogError::Syntax {
        file,
        line,
        column,
        message,
    } = &error
    else {
        panic!("expected a located error, got {error:?}");
    };
    assert_eq!(file, "site.yaml");
    assert_eq!((*line, *column), (4, 5));
    assert!(
        message.contains("unknown field `contextWindow`"),
        "{message}"
    );
    assert!(error.to_string().starts_with("site.yaml:4:5: "), "{error}");
}

#[test]
fn pricing_outside_a_provider_reports_a_location() {
    let error = parse_error("version: 1\nmodels:\n  zeta-1:\n    pricing: { input: 1 }\n");
    assert_eq!(
        error,
        CatalogError::Invalid {
            file: "site.yaml".to_owned(),
            path: "models.\"zeta-1\".pricing".to_owned(),
            message: "pricing is accepted only under providers.<id>.models, so a price never reaches a provider that does not charge it".to_owned(),
        }
    );
    let error =
        parse_error("version: 1\nmodels:\n  zeta-1:\n    apiKinds: [\"openai:responses\"]\n");
    assert!(
        matches!(&error, CatalogError::Invalid { path, .. } if path == "models.\"zeta-1\".apiKinds"),
        "{error:?}"
    );
}

#[test]
fn duplicate_keys_are_rejected() {
    let error =
        parse_error("version: 1\nmodels:\n  zeta-1: { tools: true }\n  zeta-1: { tools: false }\n");
    assert!(
        matches!(&error, CatalogError::Syntax { line: 4, message, .. } if message.contains("duplicate key \"zeta-1\"")),
        "{error:?}"
    );
    let error = parse_error("version: 1\nproviders:\n  acme: {}\n  ACME: {}\n");
    assert!(
        matches!(error, CatalogError::Syntax { line: 4, .. }),
        "{error:?}"
    );
    let error = parse_error("version: 1\nmodels:\n  zeta-1: { tools: true, tools: false }\n");
    assert!(
        matches!(error, CatalogError::Syntax { line: 3, .. }),
        "{error:?}"
    );
}

#[test]
fn version_must_be_one() {
    let error = parse_error("version: 2\n");
    assert!(
        matches!(&error, CatalogError::Syntax { line: 1, message, .. } if message.contains("unsupported catalog version 2")),
        "{error:?}"
    );
    assert!(matches!(
        parse_error("models: {}\n"),
        CatalogError::Syntax { .. }
    ));
    assert!(matches!(
        parse_error(""),
        CatalogError::Unlocated { .. } | CatalogError::Syntax { .. }
    ));
}

#[test]
fn reason_requires_visibility() {
    let error = parse_error(
        "version: 1\nproviders:\n  acme:\n    models:\n      zeta-1: { reason: \"Retired.\" }\n",
    );
    assert!(
        matches!(&error, CatalogError::Invalid { path, .. } if path == "providers.acme.models.\"zeta-1\".reason"),
        "{error:?}"
    );
}

#[test]
fn released_must_be_a_calendar_date() {
    for bad in [
        "2026-02-30",
        "2026-13-01",
        "2026-6-1",
        "June 2026",
        "2025-02-29",
    ] {
        let error = parse_error(&format!(
            "version: 1\nmodels:\n  zeta-1:\n    released: \"{bad}\"\n"
        ));
        assert!(
            matches!(error, CatalogError::Syntax { line: 4, .. }),
            "{bad}: {error:?}"
        );
    }
    let file = ModelCatalog::parse_file(CatalogSource {
        name: "site.yaml",
        text: "version: 1\nmodels:\n  zeta-1: { released: 2024-02-29 }\n",
    })
    .expect("leap day");
    assert_eq!(
        file.models["zeta-1"]
            .0
            .released
            .map(|date| date.to_string()),
        Some("2024-02-29".to_owned())
    );
}

#[test]
fn negative_or_non_finite_price_is_rejected() {
    for bad in ["-1", "-0.5", ".nan", ".inf", "\"1e3\"", "\"1.\"", "\"\""] {
        let text = format!(
            "version: 1\nproviders:\n  acme:\n    models:\n      zeta-1:\n        pricing: {{ input: {bad} }}\n"
        );
        let error = parse_error(&text);
        assert!(
            matches!(error, CatalogError::Syntax { line: 6, .. }),
            "{bad}: {error:?}"
        );
    }
}

#[test]
fn prices_are_normalized_decimals() {
    let file = ModelCatalog::parse_file(CatalogSource {
        name: "site.yaml",
        text: "version: 1\nproviders:\n  acme:\n    models:\n      zeta-1:\n        pricing: { input: 2.50, output: \"010.000\", cacheRead: 0.044, cacheWrite: 0 }\n",
    })
    .expect("valid prices");
    let pricing = file.providers["acme"].models["zeta-1"]
        .pricing
        .clone()
        .expect("pricing");
    let rendered = [
        pricing.input,
        pricing.output,
        pricing.cache_read,
        pricing.cache_write,
    ]
    .map(|price| price.map(|price| price.to_string()));
    assert_eq!(
        rendered,
        [Some("2.5"), Some("10"), Some("0.044"), Some("0")].map(|value| value.map(str::to_owned))
    );
}

#[test]
fn empty_allow_list_is_rejected() {
    let error = parse_error("version: 1\nproviders:\n  acme:\n    allow: []\n");
    assert!(
        matches!(error, CatalogError::Syntax { line: 4, .. }),
        "{error:?}"
    );
}

#[test]
fn entry_values_are_checked_where_they_are_written() {
    for (text, line) in [
        ("version: 1\nmodels:\n  zeta-1:\n    input: [image]\n", 4),
        (
            "version: 1\nmodels:\n  zeta-1:\n    input: [text, text]\n",
            4,
        ),
        (
            "version: 1\nmodels:\n  zeta-1:\n    input: [text, video]\n",
            4,
        ),
        (
            "version: 1\nmodels:\n  zeta-1:\n    limits: { context: 0 }\n",
            4,
        ),
        (
            "version: 1\nmodels:\n  zeta-1:\n    limits: { output: 5000000000 }\n",
            4,
        ),
        (
            "version: 1\nmodels:\n  zeta-1:\n    reasoningEfforts: [low, low]\n",
            4,
        ),
        ("version: 1\nmodels:\n  \"gpt-**\": {}\n", 3),
        (
            "version: 1\nmodels:\n  zeta-1:\n    match: [\" zeta\"]\n",
            4,
        ),
        ("version: 1\nproviders:\n  \"ac me\": {}\n", 3),
        (
            "version: 1\nproviders:\n  acme:\n    models:\n      zeta-1: { apiKinds: [\"openai:embeddings\"] }\n",
            5,
        ),
        (
            "version: 1\nmodels:\n  zeta-1:\n    defaults: { maxOutputTokens: 0 }\n",
            4,
        ),
        (
            "version: 1\nmodels:\n  zeta-1:\n    visibility: secret\n",
            4,
        ),
    ] {
        let error = parse_error(text);
        assert!(
            matches!(error, CatalogError::Syntax { line: found, .. } if found == line),
            "{text}: {error:?}"
        );
    }
    for (text, path) in [
        (
            "version: 1\nmodels:\n  zeta-1: { limits: {} }\n",
            "models.\"zeta-1\".limits",
        ),
        (
            "version: 1\nmodels:\n  zeta-1: { name: \" \" }\n",
            "models.\"zeta-1\".name",
        ),
        (
            "version: 1\nmodels:\n  zeta-1: { reasoningEfforts: [low], defaults: { reasoningEffort: high } }\n",
            "models.\"zeta-1\".defaults.reasoningEffort",
        ),
        (
            "version: 1\nproviders:\n  acme:\n    models:\n      zeta-1: { pricing: {} }\n",
            "providers.acme.models.\"zeta-1\".pricing",
        ),
    ] {
        let error = parse_error(text);
        assert!(
            matches!(&error, CatalogError::Invalid { path: found, .. } if found == path),
            "{text}: {error:?}"
        );
    }
}

#[test]
fn provider_ids_follow_the_vault_rules() {
    let file = ModelCatalog::parse_file(CatalogSource {
        name: "site.yaml",
        text: "version: 1\nproviders:\n  Acme.EU/gw+1:\n    models:\n      zeta-1: { reason: Old }\n",
    });
    assert!(
        matches!(&file, Err(CatalogError::Invalid { path, .. }) if path == "providers.\"Acme.EU/gw+1\".models.\"zeta-1\".reason"),
        "{file:?}"
    );
    let site = catalog(&["version: 1\nproviders:\n  Acme.EU/gw+1:\n    deny: [zeta-1]\n"]);
    assert!(
        site.resolve("acme.eu/GW+1", "zeta-1", None)
            .refusal(ModelUse::Agent)
            .is_some()
    );
    for bad in [
        "\"ac me\"",
        "\"acme\\t\"",
        &format!("{:?}", "a".repeat(129)),
    ] {
        let error = parse_error(&format!("version: 1\nproviders:\n  {bad}: {{}}\n"));
        assert!(
            matches!(error, CatalogError::Syntax { line: 3, .. }),
            "{bad}: {error:?}"
        );
    }
}

#[test]
fn compaction_default_reads_the_session_setting_shape() {
    let file = ModelCatalog::parse_file(CatalogSource {
        name: "site.yaml",
        text: "version: 1\nmodels:\n  zeta-1:\n    defaults:\n      compaction: { mode: providerStandalone, compactThresholdTokens: 1000 }\n  zeta-2:\n    defaults: { compaction: { mode: disabled } }\n",
    })
    .expect("valid compaction defaults");
    assert_eq!(
        file.models["zeta-1"]
            .0
            .defaults
            .as_ref()
            .and_then(|defaults| defaults.compaction),
        Some(CompactionDefault::ProviderStandalone {
            compact_threshold_tokens: Some(1000),
            target_tokens: None,
        })
    );
    assert_eq!(
        file.models["zeta-2"]
            .0
            .defaults
            .as_ref()
            .and_then(|defaults| defaults.compaction),
        Some(CompactionDefault::Disabled)
    );
    for bad in [
        "{ mode: providerStandalone, threshold: 5 }",
        "{ mode: automatic }",
        "{ compactThresholdTokens: 5 }",
        "{ mode: disabled, compactThresholdTokens: 5 }",
        "{ mode: providerTriggered, targetTokens: 5 }",
    ] {
        let text =
            format!("version: 1\nmodels:\n  zeta-1:\n    defaults:\n      compaction: {bad}\n");
        assert!(
            ModelCatalog::parse_file(CatalogSource {
                name: "site.yaml",
                text: &text
            })
            .is_err(),
            "{bad}"
        );
    }
}

#[test]
fn default_models_are_refused_with_their_key_path() {
    for text in [
        "version: 1\ndefaultModels:\n  agentRun: { providerId: acme, apiKind: \"openai:completions\", model: zeta-1 }\n",
        "version: 1\ndefaultModels: {}\n",
        "version: 1\ndefaultModels: null\n",
    ] {
        let error = parse_error(text);
        assert!(
            matches!(&error, CatalogError::Invalid { path, .. } if path == "defaultModels"),
            "{error:?}"
        );
    }
}

#[test]
fn a_bad_deployment_file_names_itself() {
    let sources = [
        CatalogSource {
            name: "/etc/lightspeed/a.yaml",
            text: "version: 1\n",
        },
        CatalogSource {
            name: "/etc/lightspeed/b.yaml",
            text: "version: 1\nmodels:\n  zeta-1: { tool: true }\n",
        },
    ];
    let error = ModelCatalog::with_deployment_files(&sources).expect_err("unknown field");
    assert_eq!(error.file(), "/etc/lightspeed/b.yaml");
    assert!(
        error.to_string().starts_with("/etc/lightspeed/b.yaml:3:"),
        "{error}"
    );
}

// ---------------------------------------------------------------------------
// Matching order and merging

#[test]
fn globs_apply_by_literal_length_then_variants_then_exact() {
    let site = catalog(&["version: 1
models:
  \"*\": { name: any, tools: false, parallelToolCalls: false, reasoningEfforts: [a] }
  \"zeta-*\": { name: glob, tools: true, parallelToolCalls: true }
  zeta-1: { name: exact }
"]);
    let resolved = site.resolve("acme", "zeta-1", None);
    assert_eq!(resolved.facts.name.as_deref(), Some("exact"));
    assert_eq!(resolved.facts.tools, Some(true));
    assert_eq!(resolved.facts.reasoning_efforts, efforts(&["a"]));

    let variant = site.resolve("acme", "vendor/zeta-1-2026-01-31", None);
    assert_eq!(variant.facts.name.as_deref(), Some("exact"));
    let glob_only = site.resolve("acme", "zeta-2", None);
    assert_eq!(glob_only.facts.name.as_deref(), Some("glob"));

    let variants = catalog(&["version: 1
models:
  zeta-1-2026-01-31: { name: dated }
  zeta-1: { name: base }
"]);
    assert_eq!(
        variants
            .resolve("acme", "vendor/zeta-1-2026-01-31", None)
            .facts
            .name
            .as_deref(),
        Some("dated"),
        "the longer variant is more specific"
    );
    assert_eq!(
        variants
            .resolve("acme", "zeta-1-2026-01-31", None)
            .facts
            .name
            .as_deref(),
        Some("dated")
    );
}

#[test]
fn general_entries_apply_before_provider_entries() {
    let site = catalog(&["version: 1
models:
  zeta-1: { name: general, tools: true }
providers:
  acme:
    models:
      \"zeta-*\": { name: provider glob }
"]);
    let acme = site.resolve("ACME", "zeta-1", None);
    assert_eq!(acme.facts.name.as_deref(), Some("provider glob"));
    assert_eq!(acme.facts.tools, Some(true));
    assert_eq!(
        site.resolve("other", "zeta-1", None).facts.name.as_deref(),
        Some("general")
    );
}

#[test]
fn ties_break_by_key_not_file_order() {
    let forwards =
        catalog(&["version: 1\nmodels:\n  \"zeta-*\": { name: a }\n  \"*eta-1\": { name: b }\n"]);
    let backwards =
        catalog(&["version: 1\nmodels:\n  \"*eta-1\": { name: b }\n  \"zeta-*\": { name: a }\n"]);
    for site in [forwards, backwards] {
        // Both globs have 5 literal characters; "zeta-*" sorts after "*eta-1".
        assert_eq!(
            site.resolve("acme", "zeta-1", None).facts.name.as_deref(),
            Some("a")
        );
    }
}

#[test]
fn match_list_adds_ids_and_globs_at_their_own_tier() {
    let site = catalog(&["version: 1
models:
  zeta-1:
    match: [\"zeta-one\", \"z1-*\"]
    name: listed
  \"z1-*\": { name: plain glob, tools: true }
"]);
    assert_eq!(
        site.resolve("acme", "zeta-one", None).facts.name.as_deref(),
        Some("listed")
    );
    assert_eq!(
        site.resolve("acme", "vendor/zeta-one-20260101", None)
            .facts
            .name
            .as_deref(),
        Some("listed")
    );
    // Same glob tier and length: the key "zeta-1" sorts after "z1-*".
    let globbed = site.resolve("acme", "z1-large", None);
    assert_eq!(globbed.facts.name.as_deref(), Some("listed"));
    assert_eq!(globbed.facts.tools, Some(true));
}

#[test]
fn layers_apply_builtin_then_reported_then_files_in_order() {
    let first = "version: 1\nproviders:\n  openai:\n    models:\n      gpt-5.5: { name: first, limits: { output: 1000 } }\n";
    let second =
        "version: 1\nproviders:\n  openai:\n    models:\n      gpt-5.5: { name: second }\n";
    let site = catalog(&[first, second]);
    let reported = ModelFacts {
        name: Some("reported".to_owned()),
        tools: Some(true),
        limits: LimitFacts {
            output: Some(2000),
            ..LimitFacts::default()
        },
        ..ModelFacts::default()
    };
    let resolved = site.resolve("openai", "gpt-5.5", Some(&reported));
    assert_eq!(resolved.facts.name.as_deref(), Some("second"));
    assert_eq!(resolved.facts.limits.output, Some(1000));
    assert_eq!(
        resolved.facts.limits.input,
        Some(922_000),
        "built-in limit kept"
    );
    assert_eq!(
        resolved.facts.reasoning_efforts,
        efforts(&["none", "low", "medium", "high", "xhigh"])
    );

    let builtin = ModelCatalog::builtin();
    let only_reported = builtin.resolve("openai", "gpt-5.5", Some(&reported));
    assert_eq!(only_reported.facts.name.as_deref(), Some("reported"));
    assert_eq!(only_reported.facts.limits.output, Some(2000));
}

#[test]
fn fact_sources_name_the_contributing_layers() {
    let site = catalog(&["version: 1\nmodels:\n  zeta-1: { tools: true }\n"]);
    let reported = ModelFacts {
        parallel_tool_calls: Some(true),
        ..ModelFacts::default()
    };
    assert_eq!(
        site.resolve("acme", "zeta-1", Some(&reported)).fact_sources,
        BTreeSet::from([FactSource::Provider, FactSource::Deployment])
    );
    assert_eq!(
        site.resolve("acme", "zeta-1", Some(&ModelFacts::default()))
            .fact_sources,
        BTreeSet::from([FactSource::Deployment])
    );
    assert_eq!(
        site.resolve("openai", "gpt-5.5", None).fact_sources,
        BTreeSet::from([FactSource::BuiltIn])
    );
    assert!(
        site.resolve("acme", "unknown-model", None)
            .fact_sources
            .is_empty()
    );
}

#[test]
fn site_file_limits_override_a_builtin_input_limit() {
    let site = catalog(&["version: 1
providers:
  litellm:
    models:
      deepseek-v4-pro: { limits: { context: 128000 } }
"]);
    let litellm = site.resolve("litellm", "deepseek-v4-pro", None);
    // DeepSeek's window with its 393,216-token output limit: a quarter of the
    // window is reserved for output.
    assert_eq!(litellm.input_limit_tokens(), Some(96_000));
    assert_eq!(
        site.resolve("deepseek", "deepseek-v4-pro", None)
            .input_limit_tokens(),
        Some(1_048_576 - 262_144)
    );
}

// ---------------------------------------------------------------------------
// Policy

#[test]
fn denied_visibility_refuses_with_its_reason() {
    let site = catalog(&["version: 1
providers:
  acme:
    models:
      zeta-1: { visibility: denied, reason: \"Superseded; use zeta-2.\" }
"]);
    let refusal = site
        .resolve("acme", "zeta-1", None)
        .refusal(ModelUse::Agent)
        .expect("denied");
    assert_eq!(refusal.cause, RefusalCause::Denied);
    assert_eq!(refusal.reason.as_deref(), Some("Superseded; use zeta-2."));
    assert!(
        site.resolve("other", "zeta-1", None)
            .refusal(ModelUse::Agent)
            .is_none()
    );
}

#[test]
fn deny_list_refuses_with_the_pattern() {
    let site = catalog(&[
        "version: 1\nproviders:\n  openrouter:\n    deny: [\"*:free\", \"*-preview\"]\n",
    ]);
    let refusal = site
        .resolve("openrouter", "deepseek/deepseek-v4-pro:free", None)
        .refusal(ModelUse::Agent)
        .expect("denied by pattern");
    assert_eq!(
        refusal.cause,
        RefusalCause::InDenyList {
            pattern: "*:free".to_owned()
        }
    );
    assert!(
        site.resolve("openrouter", "deepseek/deepseek-v4-pro", None)
            .refusal(ModelUse::Agent)
            .is_none()
    );
}

#[test]
fn outside_allow_list_is_refused() {
    let site = catalog(&["version: 1\nproviders:\n  acme:\n    allow: [zeta-1, \"omega-*\"]\n"]);
    assert!(
        site.resolve("acme", "zeta-1-2026-01-01", None)
            .refusal(ModelUse::Agent)
            .is_none()
    );
    assert!(
        site.resolve("acme", "omega-large", None)
            .refusal(ModelUse::Agent)
            .is_none()
    );
    assert_eq!(
        site.resolve("acme", "zeta-2", None)
            .refusal(ModelUse::Agent)
            .map(|refusal| refusal.cause),
        Some(RefusalCause::NotInAllowList)
    );
    assert!(
        site.resolve("other", "zeta-2", None)
            .refusal(ModelUse::Agent)
            .is_none()
    );
}

#[test]
fn deny_beats_allow() {
    let site = catalog(&[
        "version: 1\nproviders:\n  acme:\n    allow: [\"zeta-*\"]\n    deny: [zeta-1]\n",
    ]);
    assert_eq!(
        site.resolve("acme", "zeta-1", None)
            .refusal(ModelUse::Agent)
            .map(|refusal| refusal.cause),
        Some(RefusalCause::InDenyList {
            pattern: "zeta-1".to_owned()
        })
    );
}

#[test]
fn a_later_file_replaces_allow_and_deny_separately() {
    let first = "version: 1\nproviders:\n  acme:\n    allow: [\"zeta-*\"]\n    deny: [zeta-1]\n";
    let second = "version: 1\nproviders:\n  acme:\n    deny: [zeta-2]\n";
    let site = catalog(&[first, second]);
    assert!(
        site.resolve("acme", "zeta-1", None)
            .refusal(ModelUse::Agent)
            .is_none()
    );
    assert!(
        site.resolve("acme", "zeta-2", None)
            .refusal(ModelUse::Agent)
            .is_some()
    );
    assert_eq!(
        site.resolve("acme", "omega-1", None)
            .refusal(ModelUse::Agent)
            .map(|refusal| refusal.cause),
        Some(RefusalCause::NotInAllowList)
    );
}

#[test]
fn a_model_without_tools_is_refused_for_agents_only() {
    let site = catalog(&["version: 1\nmodels:\n  zeta-1: { tools: false }\n"]);
    let resolved = site.resolve("acme", "zeta-1", None);
    assert_eq!(
        resolved
            .refusal(ModelUse::Agent)
            .map(|refusal| refusal.cause),
        Some(RefusalCause::NoToolSupport)
    );
    for usage in ModelUse::CALLS {
        assert!(resolved.refusal(usage).is_none(), "{usage:?}");
    }
}

#[test]
fn each_api_kind_serves_one_operation() {
    assert_eq!(
        ModelUse::CALLS.map(ModelUse::api_kinds).concat(),
        EVERY_API_KIND
    );
    assert_eq!(ModelUse::of_call("openai:images"), Some(ModelUse::Image));
    assert_eq!(ModelUse::of_call("openai:embeddings"), None);
    assert_eq!(ModelUse::Agent.api_kinds(), ModelUse::Generate.api_kinds());
}

#[test]
fn input_types_are_those_that_the_use_can_send() {
    let site = catalog(&["version: 1\nmodels:\n  zeta-1: { input: [text, pdf, audio, image] }\n"]);
    let input = |model, usage| {
        site.resolve("acme", model, None)
            .input_types(usage)
            .map(|types| types.iter().map(|input| input.as_str()).collect::<Vec<_>>())
    };
    assert_eq!(
        input("zeta-1", ModelUse::Generate),
        Some(vec!["text", "image", "pdf"])
    );
    assert_eq!(
        input("zeta-1", ModelUse::Decide),
        Some(vec!["text", "image"])
    );
    assert_eq!(
        input("zeta-1", ModelUse::Transcribe),
        Some(vec!["text", "audio"])
    );
    assert_eq!(input("zeta-2", ModelUse::Generate), None);
}

#[test]
fn unknown_tool_support_is_allowed() {
    let site = catalog(&["version: 1\nmodels:\n  zeta-1: { name: Zeta }\n"]);
    let resolved = site.resolve("acme", "zeta-1", None);
    assert_eq!(resolved.facts.tools, None);
    assert!(resolved.refusal(ModelUse::Agent).is_none());
}

#[test]
fn hidden_never_refuses() {
    let site = catalog(&["version: 1\nmodels:\n  zeta-1: { visibility: hidden, reason: Old }\n"]);
    let resolved = site.resolve("acme", "zeta-1", None);
    assert!(resolved.is_hidden());
    assert_eq!(resolved.visibility_reason(), Some("Old"));
    assert!(resolved.refusal(ModelUse::Agent).is_none());
}

#[test]
fn api_kinds_restrict_listing_to_the_provider_kinds() {
    let site = catalog(&["version: 1
providers:
  acme:
    models:
      zeta-1: { apiKinds: [\"openai:responses\", \"anthropic:messages\"] }
"]);
    let provider_kinds = strings(&["openai:completions", "openai:responses"]);
    assert_eq!(
        site.resolve("acme", "zeta-1", None)
            .listed_under(&provider_kinds),
        strings(&["openai:responses"])
    );
}

#[test]
fn absent_api_kinds_list_under_every_provider_kind() {
    let provider_kinds = strings(&["openai:completions", "openai:responses"]);
    assert_eq!(
        catalog(&[])
            .resolve("acme", "zeta-1", None)
            .listed_under(&provider_kinds),
        provider_kinds
    );
}

#[test]
fn no_api_kinds_list_a_model_nowhere_but_refuse_nothing() {
    let site = catalog(&[
        "version: 1\nproviders:\n  acme:\n    models:\n      zeta-1: { apiKinds: [] }\n",
    ]);
    let resolved = site.resolve("acme", "zeta-1", None);
    assert!(resolved.listed_under(&strings(&EVERY_API_KIND)).is_empty());
    assert!(resolved.refusal(ModelUse::Agent).is_none());
}

#[test]
fn refusals_explain_themselves() {
    let denied = ModelRefusal {
        cause: RefusalCause::Denied,
        reason: Some("Retired.".to_owned()),
    };
    assert_eq!(
        denied.to_string(),
        "the model catalog denies this model: Retired."
    );
    let deny_list = ModelRefusal {
        cause: RefusalCause::InDenyList {
            pattern: "*:free".to_owned(),
        },
        reason: None,
    };
    assert_eq!(
        deny_list.to_string(),
        "the model matches \"*:free\" in its provider's deny list"
    );
}

// ---------------------------------------------------------------------------
// Built-in data

#[test]
fn builtin_parses() {
    for source in BUILTIN_SOURCES {
        ModelCatalog::parse_file(source).unwrap_or_else(|error| panic!("{error}"));
    }
    let builtin = ModelCatalog::builtin();
    assert!(
        Arc::ptr_eq(&builtin, &ModelCatalog::builtin()),
        "parsed once"
    );
    assert!(builtin.deployment_files().is_empty());
}

#[test]
fn builtin_sets_no_allow_deny() {
    for source in BUILTIN_SOURCES {
        let file = ModelCatalog::parse_file(source).expect("built-in file");
        for (provider, section) in &file.providers {
            assert!(section.allow.is_none(), "{} {provider}", source.name);
            assert!(section.deny.is_none(), "{} {provider}", source.name);
        }
    }
}

#[test]
fn every_builtin_entry_matches_a_plausible_id() {
    let builtin = ModelCatalog::builtin();
    for (layer, source) in builtin.builtin.iter().zip(BUILTIN_SOURCES) {
        let sections = std::iter::once(("general", &layer.general)).chain(
            layer
                .providers
                .iter()
                .map(|(id, section)| (id.as_str(), section)),
        );
        for (section_name, section) in sections {
            for (index, (key, _)) in section.entries.iter().enumerate() {
                let mut patterns = vec![ModelPattern::parse(key).expect("valid key")];
                patterns.extend(section_match_items(section, index));
                let samples = patterns.iter().flat_map(|pattern| {
                    let raw = pattern.as_str();
                    if pattern.is_glob() {
                        vec![raw.replace('*', "x")]
                    } else {
                        vec![
                            raw.to_owned(),
                            format!("{raw}-2026-01-31"),
                            format!("{raw}-20260131"),
                            format!("vendor/{raw}"),
                        ]
                    }
                });
                for sample in samples {
                    let lower = crate::pattern::model_key(&sample);
                    let matched = section.matches(&lower);
                    assert!(
                        matched
                            .iter()
                            .any(|(_, facts)| std::ptr::eq(*facts, &section.entries[index].1)),
                        "{} {section_name} {key:?} does not match {sample:?}",
                        source.name
                    );
                }
            }
        }
    }
}

/// The `match` items of one compiled entry.
fn section_match_items(section: &CompiledSection, index: usize) -> Vec<ModelPattern> {
    let key = &section.entries[index].0;
    let literals = section
        .literals
        .iter()
        .filter(|(_, refs)| refs.iter().any(|(entry, _)| *entry == index))
        .map(|(literal, _)| ModelPattern::parse(literal).expect("valid literal"));
    let globs = section
        .globs
        .iter()
        .filter(|(_, entry)| *entry == index)
        .map(|(pattern, _)| pattern.clone());
    literals
        .chain(globs)
        .filter(|pattern| !pattern.as_str().eq_ignore_ascii_case(key))
        .collect()
}

#[test]
fn builtin_entries_have_facts_and_valid_defaults() {
    let builtin = ModelCatalog::builtin();
    for layer in builtin.builtin.iter() {
        let sections = std::iter::once(&layer.general).chain(layer.providers.values());
        for section in sections {
            for (key, facts) in &section.entries {
                assert!(!facts.is_empty(), "{key} sets no fact");
            }
        }
    }
    for provider in ["openai", "anthropic", "deepseek", "openrouter"] {
        for layer in builtin.builtin.iter() {
            for (key, _) in &layer.general.entries {
                let resolved = builtin.resolve(provider, key, None);
                if let (Some(effort), Some(efforts)) = (
                    &resolved.facts.defaults.reasoning_effort,
                    &resolved.facts.reasoning_efforts,
                ) {
                    assert!(efforts.contains(effort), "{provider} {key}: {effort}");
                }
            }
        }
    }
}

#[test]
fn api_kinds_for_every_openai_model_offer_no_other_models_to_agents() {
    let site = catalog(&[
        "version: 1\nproviders:\n  openai:\n    models:\n      \"*\": { apiKinds: [\"openai:responses\"] }\n",
    ]);
    let offered = |model: &str| {
        let resolved = site.resolve("openai", model, None);
        assert_eq!(
            resolved.listed_under(&strings(&EVERY_API_KIND)),
            strings(&["openai:responses"]),
            "{model}"
        );
        !resolved.is_hidden() && resolved.refusal(ModelUse::Agent).is_none()
    };
    for model in [
        "text-embedding-3-large",
        "omni-moderation-2024-09-26",
        "tts-1",
        "tts-1-hd-1106",
        "gpt-4o-mini-tts-2025-12-15",
        "gpt-realtime-2.1-mini",
        "gpt-live-1.2",
        "gpt-live-transcribe",
        "gpt-audio-1.5",
        "gpt-image-2",
        "gpt-image-2.6-flare",
        "gpt-image-3",
        "gpt-transcribe",
        "whisper-1",
        "sora-2",
    ] {
        assert!(!offered(model), "{model}");
    }
    for model in ["gpt-6.2-sol", "gpt-6-luna", "custom-fine-tune"] {
        assert!(offered(model), "{model}");
    }
}

#[test]
fn builtin_lists_openai_models_under_the_apis_that_serve_them() {
    let builtin = ModelCatalog::builtin();
    let listed = |model: &str| {
        let resolved = builtin.resolve("openai", model, None);
        (
            resolved.listed_under(&strings(&EVERY_API_KIND)),
            resolved.is_hidden(),
        )
    };
    for model in [
        "text-embedding-3-large",
        "omni-moderation-latest",
        "chatgpt-image-latest",
        "sora-2",
        "tts-1",
        "gpt-realtime",
        "gpt-live-transcribe",
        "gpt-audio-1.5",
        "computer-use-preview",
        "o3-deep-research",
        "gpt-4o-mini-tts",
        "dall-e-3",
    ] {
        assert_eq!(listed(model).0, strings(&[]), "{model}");
    }
    for (model, hidden) in [
        ("gpt-image-1", true),
        ("gpt-image-2-2026-04-21", true),
        ("gpt-image-2.5-flare-2026-09-08", true),
        ("gpt-image-2.6-flare", false),
        ("gpt-image-3", false),
    ] {
        assert_eq!(
            listed(model),
            (strings(&["openai:images"]), hidden),
            "{model}"
        );
    }
    for model in ["gpt-4o-search-preview", "gpt-5-search-api"] {
        assert_eq!(
            listed(model),
            (strings(&["openai:completions"]), true),
            "{model}"
        );
    }
    assert_eq!(
        listed("gpt-6-luna"),
        (strings(&["openai:responses", "openai:decisions"]), false)
    );
    assert_eq!(
        listed("gpt-6-luna-healthcare").0,
        strings(&["openai:responses"])
    );
    assert_eq!(
        listed("custom-fine-tune").0,
        strings(&["openai:responses", "openai:completions"])
    );
    for model in [
        "gpt-6.2-sol",
        "gpt-6-luna-2026-07-01",
        "custom-fine-tune",
        "ft:gpt-5.5:acme::abc",
    ] {
        let resolved = builtin.resolve("openai", model, None);
        assert!(!resolved.is_hidden(), "{model}");
        assert!(resolved.refusal(ModelUse::Agent).is_none(), "{model}");
    }
}

#[test]
fn builtin_compaction_defaults_cover_model_families_including_later_ones() {
    let builtin = ModelCatalog::builtin();
    let compaction = |provider: &str, model: &str| {
        builtin
            .resolve(provider, model, None)
            .facts
            .defaults
            .compaction
    };
    let standalone = |threshold: Option<u32>| {
        Some(CompactionDefault::ProviderStandalone {
            compact_threshold_tokens: threshold,
            target_tokens: None,
        })
    };
    // Claude, current and not yet released, on any provider.
    for model in [
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-fable-5-2",
        "claude-fable-5-3",
    ] {
        assert_eq!(
            compaction("anthropic", model),
            standalone(Some(350_000)),
            "{model}"
        );
    }
    assert_eq!(
        compaction("litellm", "claude-opus-5-5"),
        standalone(Some(350_000))
    );
    // OpenRouter names them behind a vendor prefix, with dots in the version.
    for model in [
        "anthropic/claude-opus-5.5",
        "anthropic/claude-sonnet-5",
        "anthropic/claude-fable-5.3",
    ] {
        assert_eq!(
            compaction("openrouter", model),
            standalone(Some(350_000)),
            "{model}"
        );
    }
    assert_eq!(
        compaction("openrouter", "anthropic/claude-haiku-5.5"),
        standalone(Some(90_000))
    );
    assert_eq!(
        compaction("openrouter", "openai/gpt-6.2-sol"),
        standalone(Some(200_000))
    );
    assert_eq!(
        compaction("openrouter", "anthropic/claude-opus-4.5"),
        standalone(None)
    );
    assert_eq!(
        compaction("openrouter", "anthropic/claude-haiku-4.5"),
        standalone(Some(90_000))
    );
    // A more specific pattern wins: Haiku's price step, and the 200k-window
    // 4.5 models, which compact at the engine's share of their limit.
    for model in [
        "claude-haiku-5-5",
        "claude-haiku-4-5",
        "claude-haiku-4-5-20251001",
    ] {
        assert_eq!(
            compaction("anthropic", model),
            standalone(Some(90_000)),
            "{model}"
        );
    }
    for model in ["claude-opus-4-5", "claude-opus-4-5-20251101"] {
        assert_eq!(compaction("anthropic", model), standalone(None), "{model}");
    }
    // GPT-6: provider-triggered at OpenAI, engine-managed elsewhere.
    for model in ["gpt-6.2-sol", "gpt-6.1-terra", "gpt-6-luna", "gpt-6.3-sol"] {
        assert_eq!(
            compaction("openai", model),
            Some(CompactionDefault::ProviderTriggered {
                compact_threshold_tokens: Some(200_000),
            }),
            "{model}"
        );
        assert_eq!(
            compaction("azure", model),
            standalone(Some(200_000)),
            "{model}"
        );
    }
    // DeepSeek, on its own API and through OpenRouter.
    assert_eq!(
        compaction("deepseek", "deepseek-v4-pro"),
        standalone(Some(300_000))
    );
    assert_eq!(
        compaction("openrouter", "deepseek/deepseek-v4-pro"),
        standalone(Some(300_000))
    );
    // Other models keep the engine default.
    assert_eq!(compaction("openrouter", "qwen/qwen3.6-27b"), None);
}

#[test]
fn builtin_lists_openai_gpt_6_for_agents_through_responses_only() {
    let builtin = ModelCatalog::builtin();
    let provider_kinds = strings(&[
        "openai:responses",
        "openai:completions",
        TRANSCRIPTION_API_KIND,
    ]);
    for model in [
        "gpt-6-sol",
        "gpt-6.1-terra",
        "gpt-6.2-sol",
        "gpt-6.2-sol-2026-09-01",
    ] {
        let resolved = builtin.resolve("openai", model, None);
        assert_eq!(
            resolved.listed_under(&provider_kinds),
            strings(&["openai:responses"]),
            "{model}"
        );
        // Naming it on Chat Completions is not refused.
        assert!(resolved.refusal(ModelUse::Agent).is_none(), "{model}");
    }
    assert_eq!(
        builtin
            .resolve("openai", "gpt-5.5", None)
            .listed_under(&provider_kinds),
        strings(&["openai:responses", "openai:completions"])
    );
}

#[test]
fn builtin_hides_superseded_openai_models_but_keeps_them_usable() {
    let builtin = ModelCatalog::builtin();
    for model in [
        "gpt-5",
        "gpt-5-mini",
        "gpt-5.5",
        "gpt-5.5-pro",
        "gpt-5.6-sol",
        "gpt-5.4-mini-2026-03-17",
        "o3-pro",
        "chat-latest",
        "gpt-6-sol",
        "gpt-6.1-sol",
        "gpt-6-astra-healthcare",
        "gpt-6.2-astra",
    ] {
        let resolved = builtin.resolve("openai", model, None);
        assert!(resolved.is_hidden(), "{model}");
        assert!(resolved.refusal(ModelUse::Agent).is_none(), "{model}");
    }
    assert!(
        builtin
            .resolve("openrouter", "openai/gpt-5.5", None)
            .is_hidden()
    );
}

#[test]
fn builtin_hides_older_families_on_every_provider() {
    let builtin = ModelCatalog::builtin();
    for model in [
        "gpt-4o",
        "gpt-4o-2024-05-13",
        "gpt-4-turbo",
        "gpt-3.5-turbo",
        "o1",
        "o4-mini",
        "gpt-4.1-nano",
        "babbage-002",
        "text-embedding-ada-002",
    ] {
        assert!(
            builtin.resolve("openai", model, None).is_hidden(),
            "{model}"
        );
    }
    // Older families are hidden on every route; the non-generation
    // families stay an OpenAI-only rule.
    for model in [
        "openai/gpt-4o",
        "openai/gpt-4.1",
        "openai/o3",
        "openai/gpt-6-sol",
        "openai/gpt-6-sol-pro",
        "openai/gpt-6.1-sol-pro",
        "openai/gpt-6-astra-pro",
        "openai/gpt-chat-latest",
        "deepseek/deepseek-chat-v3.1",
        "deepseek/deepseek-r1-0528",
        "anthropic/claude-opus-4.8",
        "anthropic/claude-sonnet-4.5",
        "anthropic/claude-3.7-sonnet",
        "anthropic/claude-opus-5.5",
        "anthropic/claude-sonnet-5",
        "openai/gpt-6.2-astra-pro",
        "google/gemini-2.5-pro-preview",
    ] {
        assert!(
            builtin.resolve("openrouter", model, None).is_hidden(),
            "{model}"
        );
    }
    for model in [
        "claude-opus-4-8",
        "claude-haiku-4-5-20251001",
        "claude-opus-5-5",
        "claude-fable-5-1",
    ] {
        assert!(
            builtin.resolve("anthropic", model, None).is_hidden(),
            "{model}"
        );
    }
    for model in [
        "openai/gpt-6.2-sol",
        "openai/gpt-6.1-terra",
        "openai/gpt-6.2-sol-pro",
        "openai/gpt-6.3-astra",
        "deepseek/deepseek-v4-pro",
        "anthropic/claude-opus-5.6",
        "anthropic/claude-opus-5.7",
        "anthropic/claude-fable-5.2",
        "anthropic/claude-sonnet-5.6",
        "anthropic/claude-haiku-5.5",
        "google/gemini-3.5-flash",
        "google/gemini-4-argon",
        "openai/text-embedding-3-large",
    ] {
        assert!(
            !builtin.resolve("openrouter", model, None).is_hidden(),
            "{model}"
        );
    }
}

#[test]
fn builtin_offers_a_few_decision_models_and_says_why_not_the_others() {
    let builtin = ModelCatalog::builtin();
    for model in [
        "celeris/celeris-1.1-decision",
        "cloudflare/clef-2",
        "google/gemini-decision-2",
        "liquid/d1.3",
        "microsoft/microsoft-decision-1.1",
        "nace-ai/drex-max-v2",
        "nvidia/nemotron-3.5-decision-8b",
        "perplexity/guardian-1-decider",
        "respan/span-02",
        "typesafe/jev-1.16",
        // One that nobody has tried yet.
        "somebody/new-decider",
    ] {
        assert!(
            !builtin.resolve("openrouter", model, None).is_hidden(),
            "{model}"
        );
    }
    for model in ["typesafe/jev-1.14", "morph/prism", "baseten/bison-1"] {
        let resolved = builtin.resolve("openrouter", model, None);
        assert!(resolved.is_hidden(), "{model}");
        assert!(resolved.visibility_reason().is_some(), "{model}");
        assert!(resolved.refusal(ModelUse::Decide).is_none(), "{model}");
    }
}

#[test]
fn builtin_hides_openrouter_variants_aliases_and_routers() {
    let builtin = ModelCatalog::builtin();
    for model in [
        "openai/gpt-6.2-sol:batch",
        "qwen/qwen3.6-27b:free",
        "qwen/qwen3.6-27b:tee",
        "~anthropic/claude-opus-latest",
        "openrouter/auto",
    ] {
        let resolved = builtin.resolve("openrouter", model, None);
        assert!(resolved.is_hidden(), "{model}");
        assert!(resolved.refusal(ModelUse::Agent).is_none(), "{model}");
    }
    // Only OpenRouter's: another provider's ids are not read this way.
    assert!(
        !builtin
            .resolve("litellm", "acme/model:free", None)
            .is_hidden()
    );
}

#[test]
fn builtin_lists_transcription_models_only_under_audio() {
    let builtin = ModelCatalog::builtin();
    let provider_kinds = strings(&EVERY_API_KIND);
    for model in [
        "whisper-1",
        "gpt-transcribe",
        "gpt-4o-transcribe",
        "gpt-4o-mini-transcribe",
        "gpt-4o-mini-transcribe-2025-12-15",
    ] {
        let resolved = builtin.resolve("openai", model, None);
        assert_eq!(
            resolved.listed_under(&provider_kinds),
            strings(&[TRANSCRIPTION_API_KIND]),
            "{model}"
        );
        // The older ones still transcribe, but pickers offer gpt-transcribe.
        assert_eq!(resolved.is_hidden(), model != "gpt-transcribe", "{model}");
        assert!(resolved.refusal(ModelUse::Transcribe).is_none(), "{model}");
        assert_eq!(resolved.facts.reasoning_efforts, None, "{model}");
    }
    for model in [
        "gpt-4o-transcribe-diarize",
        "gpt-live-transcribe",
        "gpt-realtime-whisper",
        "gpt-6-sol",
        "gpt-4o-mini-tts",
    ] {
        let listed = builtin
            .resolve("openai", model, None)
            .listed_under(&provider_kinds);
        assert!(
            !listed.iter().any(|kind| kind == TRANSCRIPTION_API_KIND),
            "{model}"
        );
    }
}

#[test]
fn builtin_openai_efforts_match_the_documented_families() {
    let builtin = ModelCatalog::builtin();
    let efforts_of = |model: &str| {
        builtin
            .resolve("openai", model, None)
            .facts
            .reasoning_efforts
    };
    for model in ["gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna", "gpt-6-sol"] {
        assert_eq!(
            efforts_of(model),
            efforts(&["none", "low", "medium", "high", "xhigh", "max"]),
            "{model}"
        );
    }
    assert_eq!(
        efforts_of("gpt-5.4-mini-2026-03-17"),
        efforts(&["none", "low", "medium", "high", "xhigh"])
    );
    assert_eq!(
        efforts_of("gpt-5.5-pro-2026-04-23"),
        efforts(&["medium", "high", "xhigh"])
    );
    assert_eq!(
        efforts_of("gpt-5.1-2025-11-13"),
        efforts(&["none", "low", "medium", "high"])
    );
    assert_eq!(
        efforts_of("gpt-5-2025-08-07"),
        efforts(&["minimal", "low", "medium", "high"])
    );
    assert_eq!(efforts_of("gpt-5-pro"), efforts(&["high"]));
    for model in ["gpt-6.2-sol", "gpt-6.3-astra"] {
        assert_eq!(
            efforts_of(model),
            efforts(&["low", "medium", "high", "xhigh", "max"]),
            "{model}"
        );
    }
    assert_eq!(efforts_of("gpt-5.3-chat-latest"), None);
    // OpenRouter's vendor-prefixed ids receive the same general facts.
    assert_eq!(
        builtin
            .resolve("openrouter", "openai/gpt-5.5", None)
            .facts
            .reasoning_efforts,
        efforts(&["none", "low", "medium", "high", "xhigh"])
    );
}

#[test]
fn builtin_gpt_5_5_has_no_minimal_or_max() {
    let builtin = ModelCatalog::builtin();
    for model in ["gpt-5.5", "gpt-5.5-2026-04-23"] {
        let efforts = builtin
            .resolve("openai", model, None)
            .facts
            .reasoning_efforts
            .expect("known efforts");
        assert!(
            !efforts
                .iter()
                .any(|effort| effort == "minimal" || effort == "max"),
            "{model}"
        );
    }
}

#[test]
fn builtin_deepseek_input_types() {
    let builtin = ModelCatalog::builtin();
    let input_of = |model: &str| builtin.resolve("deepseek", model, None).facts.input;
    assert_eq!(
        input_of("deepseek-v4-pro"),
        Some(BTreeSet::from([InputType::Text]))
    );
    for model in ["deepseek-flash", "deepseek-v4-flash"] {
        assert_eq!(
            input_of(model),
            Some(BTreeSet::from([InputType::Text, InputType::Image])),
            "{model}"
        );
    }
    for model in ["deepseek-v4-pro", "deepseek-flash"] {
        assert_eq!(
            builtin
                .resolve("deepseek", model, None)
                .facts
                .reasoning_efforts,
            efforts(&["none", "low", "high", "max"]),
            "{model}"
        );
    }
    // The pro model is text-only wherever it is served.
    assert_eq!(
        builtin
            .resolve("litellm", "deepseek/deepseek-v4-pro", None)
            .facts
            .input,
        Some(BTreeSet::from([InputType::Text]))
    );
}

#[test]
fn builtin_gives_openai_and_anthropic_limits_inputs_and_prices() {
    let builtin = ModelCatalog::builtin();
    let gpt = builtin.resolve("openai", "gpt-5.5", None);
    assert_eq!(gpt.input_limit_tokens(), Some(922_000));
    assert_eq!(
        gpt.facts.input,
        Some(BTreeSet::from([
            InputType::Text,
            InputType::Image,
            InputType::Pdf
        ]))
    );
    assert!(gpt.facts.pricing.input.is_some());
    assert_eq!(
        gpt.facts.defaults.reasoning_effort.as_deref(),
        Some("medium")
    );

    let claude = builtin.resolve("anthropic", "claude-opus-5-6", None);
    assert_eq!(
        claude.facts.input,
        Some(BTreeSet::from([
            InputType::Text,
            InputType::Image,
            InputType::Pdf
        ]))
    );
    assert!(claude.facts.pricing.cache_write.is_some());
    assert_eq!(
        claude.facts.reasoning_efforts, None,
        "Anthropic reports its own efforts"
    );

    // Prices belong to the provider that charges them.
    let routed = builtin.resolve("openrouter", "openai/gpt-5.5", None);
    assert_eq!(routed.facts.pricing, Pricing::default());
    assert_eq!(routed.input_limit_tokens(), Some(922_000));
}

// ---------------------------------------------------------------------------
// Snapshot and provenance

fn snapshot_entry<'a>(
    snapshot: &'a CatalogSnapshot,
    provider_id: Option<&str>,
    key: &str,
) -> &'a EntrySnapshot {
    snapshot
        .models
        .iter()
        .find(|entry| entry.provider_id.as_deref() == provider_id && entry.key == key)
        .unwrap_or_else(|| panic!("no entry {key} under {provider_id:?}"))
}

fn source_of<'a>(entry: &'a EntrySnapshot, path: &str) -> Option<&'a str> {
    entry.field_sources.get(path).map(String::as_str)
}

#[test]
fn snapshot_lists_the_built_in_files_then_deployment_files_in_order() {
    let snapshot = catalog(&["version: 1\n", "version: 1\n"]).snapshot();
    let sources: Vec<_> = snapshot
        .sources
        .iter()
        .map(|source| (source.name.as_str(), source.kind))
        .collect();
    assert_eq!(
        sources,
        [
            ("builtin/models-dev.yaml", SourceKind::BuiltIn),
            ("builtin/lightspeed.yaml", SourceKind::BuiltIn),
            ("site-0.yaml", SourceKind::Deployment),
            ("site-1.yaml", SourceKind::Deployment),
        ]
    );
    let revision = snapshot.sources[0].revision.as_deref().expect("revision");
    assert!(
        revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "{revision}"
    );
    assert_eq!(snapshot.sources[1].revision, None);
    assert_eq!(snapshot.sources[2].revision, None);
    // The built-in data sets no policy.
    assert!(snapshot.providers.is_empty());
    assert!(!snapshot.models.is_empty());
}

#[test]
fn a_deployment_file_overriding_a_built_in_field_is_named_as_its_source() {
    let builtin = ModelCatalog::builtin().snapshot();
    let (key, name_source) = builtin
        .models
        .iter()
        .filter(|entry| entry.provider_id.is_none())
        .find_map(|entry| Some((entry.key.clone(), source_of(entry, "name")?.to_owned())))
        .expect("a built-in general entry with a name");
    assert!(name_source.starts_with("builtin/"), "{name_source}");

    let snapshot = catalog(&[&format!(
        "version: 1\nmodels:\n  {key}:\n    limits: {{ output: 1234 }}\n    tools: false\n"
    )])
    .snapshot();
    let entry = snapshot_entry(&snapshot, None, &key);
    assert_eq!(entry.facts.limits.output, Some(1234));
    assert_eq!(source_of(entry, "limits.output"), Some("site-0.yaml"));
    assert_eq!(source_of(entry, "tools"), Some("site-0.yaml"));
    assert_eq!(source_of(entry, "name"), Some(name_source.as_str()));
}

#[test]
fn a_later_file_is_the_source_of_the_fields_it_sets_and_only_those() {
    let snapshot = catalog(&[
        "version: 1\nmodels:\n  zeta-1:\n    tools: true\n    reasoningEfforts: [low, high]\n    limits: { input: 1000, output: 100 }\n",
        "version: 1\nmodels:\n  Zeta-1:\n    tools: false\n    limits: { context: 4000 }\n",
    ])
    .snapshot();
    let entry = snapshot_entry(&snapshot, None, "Zeta-1");
    assert_eq!(entry.facts.tools, Some(false));
    assert_eq!(source_of(entry, "tools"), Some("site-1.yaml"));
    assert_eq!(source_of(entry, "reasoningEfforts"), Some("site-0.yaml"));
    assert_eq!(source_of(entry, "limits.output"), Some("site-0.yaml"));
    // Input limit and window are one slot: the later window clears the
    // earlier input limit, which then has no source.
    assert_eq!(source_of(entry, "limits.context"), Some("site-1.yaml"));
    assert_eq!(entry.facts.limits.input, None);
    assert_eq!(source_of(entry, "limits.input"), None);
}

#[test]
fn a_provider_entry_overrides_the_general_entry_and_is_named_as_the_origin() {
    let catalog = catalog(&[
        "version: 1\nmodels:\n  zeta-1:\n    tools: true\n    limits: { context: 8000 }\nproviders:\n  Acme:\n    models:\n      zeta-1:\n        limits: { context: 4000 }\n        pricing: { input: 2.50 }\n",
    ]);
    let explained = catalog.explain("acme", "zeta-1-2026-01-01");
    assert_eq!(explained.facts.limits.context, Some(4000));
    assert_eq!(
        explained.field_sources.get("limits.context"),
        Some(&FieldOrigin {
            source: "site-0.yaml".to_owned(),
            provider_id: Some("acme".to_owned()),
            key: "zeta-1".to_owned(),
        })
    );
    assert_eq!(
        explained.field_sources.get("tools"),
        Some(&FieldOrigin {
            source: "site-0.yaml".to_owned(),
            provider_id: None,
            key: "zeta-1".to_owned(),
        })
    );
    assert_eq!(
        explained.field_sources["pricing.input"]
            .provider_id
            .as_deref(),
        Some("acme")
    );
    // Without the provider section the general entry is the origin.
    let other = catalog.explain("other", "zeta-1");
    assert_eq!(other.facts.limits.context, Some(8000));
    assert_eq!(other.field_sources["limits.context"].provider_id, None);

    // The snapshot keeps the two entries apart.
    let snapshot = catalog.snapshot();
    let general = snapshot_entry(&snapshot, None, "zeta-1");
    let provider = snapshot_entry(&snapshot, Some("acme"), "zeta-1");
    assert_eq!(general.facts.limits.context, Some(8000));
    assert_eq!(provider.facts.limits.context, Some(4000));
    assert_eq!(provider.facts.tools, None);
    assert_eq!(source_of(provider, "pricing.input"), Some("site-0.yaml"));
}

#[test]
fn explain_agrees_with_resolve_on_the_static_facts() {
    let catalog = catalog(&["version: 1\nmodels:\n  gpt-5.5:\n    limits: { output: 64000 }\n"]);
    let explained = catalog.explain("openai", "gpt-5.5");
    assert_eq!(
        explained.facts,
        catalog.resolve("openai", "gpt-5.5", None).facts
    );
    assert_eq!(
        explained.field_sources["limits.output"].source,
        "site-0.yaml"
    );
    assert_eq!(
        explained.field_sources["reasoningEfforts"].source,
        "builtin/lightspeed.yaml"
    );
}

#[test]
fn snapshot_reports_match_patterns_and_policy_with_their_files() {
    let snapshot = catalog(&[
        "version: 1\nmodels:\n  zeta-1:\n    match: [zeta-1-mini, \"zeta-*-preview\"]\n    tools: true\nproviders:\n  acme:\n    allow: [\"zeta-*\"]\n    deny: [zeta-0]\n",
        "version: 1\nmodels:\n  zeta-1:\n    match: [ZETA-1-MINI, zeta-1-max]\nproviders:\n  acme:\n    deny: [zeta-old]\n",
    ])
    .snapshot();
    let entry = snapshot_entry(&snapshot, None, "zeta-1");
    let patterns: Vec<_> = entry
        .match_
        .iter()
        .map(|item| (item.pattern.as_str(), item.source.as_str()))
        .collect();
    assert_eq!(
        patterns,
        [
            ("zeta-1-mini", "site-0.yaml"),
            ("zeta-*-preview", "site-0.yaml"),
            ("zeta-1-max", "site-1.yaml"),
        ]
    );
    assert_eq!(
        snapshot.providers,
        [ProviderPolicySnapshot {
            provider_id: "acme".to_owned(),
            allow: Some(SourcedPatterns {
                patterns: strings(&["zeta-*"]),
                source: "site-0.yaml".to_owned(),
            }),
            deny: Some(SourcedPatterns {
                patterns: strings(&["zeta-old"]),
                source: "site-1.yaml".to_owned(),
            }),
        }]
    );
}

#[test]
fn snapshot_serializes_with_catalog_file_key_names() {
    let snapshot = catalog(&[
        "version: 1\nproviders:\n  acme:\n    models:\n      zeta-1:\n        match: [zeta-1-mini]\n        pricing: { cacheRead: \"0.10\" }\n        visibility: hidden\n        reason: Preview\n        defaults: { compaction: { mode: providerTriggered, compactThresholdTokens: 9000 } }\n",
    ])
    .snapshot();
    let entry = snapshot_entry(&snapshot, Some("acme"), "zeta-1");
    let written = serde_yaml::to_string(entry).unwrap();
    let value: serde_yaml::Value = serde_yaml::from_str(&written).unwrap();
    let expected: serde_yaml::Value = serde_yaml::from_str(
        "providerId: acme\nkey: zeta-1\nmatch:\n  - { pattern: zeta-1-mini, source: site-0.yaml }\nfacts:\n  pricing: { cacheRead: \"0.1\" }\n  visibility: hidden\n  reason: Preview\n  defaults: { compaction: { mode: providerTriggered, compactThresholdTokens: 9000 } }\nfieldSources:\n  defaults.compaction: site-0.yaml\n  pricing.cacheRead: site-0.yaml\n  reason: site-0.yaml\n  visibility: site-0.yaml\n",
    )
    .unwrap();
    assert_eq!(value, expected, "{written}");
    // The facts read back as a catalog entry.
    let facts = serde_yaml::to_string(&entry.facts).unwrap();
    let reread: ModelEntry = serde_yaml::from_str(&facts).unwrap();
    assert_eq!(ModelFacts::from_entry(&reread), entry.facts);
}
