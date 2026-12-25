//! Runtime tool presentation and the reverse lookup for one provider request.

use std::collections::{BTreeMap, btree_map::Entry};

use harness::{
    LlmGenerationResult, ProviderNativeToolExecution, ResolvedToolTarget, ToolChoice, ToolId,
    ToolName, ToolSpec, storage::BlobStore,
};
use tools::{callable, runtime::ToolTarget};

pub(crate) use tools::callable::{
    NativeDefinition, ResolvedTool, ResolvedToolKind, valid_exposed_name,
};

use crate::error::{LlmAdapterError, LlmAdapterResult};

/// A tool choice lowered for one provider request: a specific choice names the tool as
/// that request presents it, which the session's choice by registry identity cannot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LoweredToolChoice {
    Auto,
    None,
    RequiredAny,
    Specific { wire_name: ToolName },
}

pub(crate) struct ToolCatalog {
    pub tools: Vec<ResolvedTool>,
    pub names: AdvertisedNames,
    primary_names: BTreeMap<ToolId, ToolName>,
    code_mode: Option<harness::CodeModePresentation>,
}

impl ToolCatalog {
    pub async fn resolve(
        blobs: &dyn BlobStore,
        target: &ToolTarget,
        tools: &[ToolSpec],
    ) -> LlmAdapterResult<Self> {
        let mut catalog = Self {
            tools: Vec::new(),
            names: AdvertisedNames::default(),
            primary_names: BTreeMap::new(),
            code_mode: None,
        };
        for tool in callable::resolve(blobs, target, tools)
            .await
            .map_err(catalog_error)?
        {
            catalog.push(tool)?;
        }
        Ok(catalog)
    }

    pub async fn resolve_for_request(
        blobs: &dyn BlobStore,
        request: &harness::LlmRequest,
    ) -> LlmAdapterResult<Self> {
        let mut catalog =
            Self::resolve(blobs, &ToolTarget::from(&request.model), &request.tools).await?;
        if let Some(input_types) = &request.input_types {
            catalog.fit_read_file_media(crate::media::MediaInputs::from_input_types(input_types));
        }
        let Some(presentation) = &request.code_mode else {
            return Ok(catalog);
        };
        for tool in &mut catalog.tools {
            let ResolvedToolKind::Function(definition) = &mut tool.kind else {
                continue;
            };
            if let Some(contract) = presentation.workflow_results.get(&tool.id) {
                let authored = request.tools.iter().any(|spec| {
                    spec.id == tool.id && matches!(spec.kind, harness::ToolKind::Function(_))
                });
                definition.output_schema = callable::workflow_result_schema(
                    blobs,
                    contract,
                    &tool.id,
                    authored,
                    definition.output_schema.take(),
                )
                .await
                .map_err(catalog_error)?;
            }
            let outer = tool.id.as_str() == "code.execute";
            let callable = !outer
                && tool.callable_binding.is_some()
                && presentation.allowed_tools.contains(&tool.id);
            let mut description = code_description(
                definition.description.as_deref(),
                tool.name.as_str(),
                definition.output_schema.as_ref(),
                callable,
                outer,
                tool.id.as_str() == harness::MCP_CALL_TOOL_ID,
            );
            match tool.id.as_str() {
                harness::MCP_CALL_TOOL_ID => description.push_str(" Obtain the selected remote tool's inputSchema and optional outputSchema with mcp_find_tools; that outputSchema describes the server's structuredContent."),
                harness::MCP_FIND_TOOLS_TOOL_ID => description.push_str(" Discovery results carry inputSchema and optional outputSchema. Remote outputSchema describes structuredContent within the MCP result envelope. Emit discovery results with text(value) if the model needs them to write a subsequent script."),
                _ => {},
            }
            definition.description = Some(description);
        }
        catalog.code_mode = Some(presentation.clone());
        Ok(catalog)
    }

    /// Fits the media sentence of every built-in read-file tool, whatever
    /// name it is exposed under, to what the request's model reads. Stored
    /// descriptions are written for a model that reads images and PDFs, so
    /// a model switch changes the text on its next request.
    fn fit_read_file_media(&mut self, accepts: crate::media::MediaInputs) {
        let sentence = tools::builtin::read_file_media_sentence(accepts.images, accepts.pdfs);
        if sentence == tools::builtin::READ_FILE_MEDIA_SENTENCE {
            return;
        }
        for tool in &mut self.tools {
            let reads_files = tools::builtin::BuiltinTool::from_logical_id(tool.id.as_str())
                .is_some_and(|builtin| {
                    builtin.operation() == tools::builtin::BuiltinToolOperation::ReadFile
                });
            if !reads_files {
                continue;
            }
            let ResolvedToolKind::Function(definition) = &mut tool.kind else {
                continue;
            };
            if let Some(description) = definition.description.as_mut() {
                *description =
                    description.replace(tools::builtin::READ_FILE_MEDIA_SENTENCE, sentence);
            }
        }
    }

    pub fn runtime_mcp_description(
        &self,
        id: &ToolId,
        name: &str,
        tool: &crate::mcp::RuntimeMcpTool,
    ) -> Option<String> {
        self.code_mode.as_ref().map_or_else(
            || tool.description.clone(),
            |presentation| {
                Some(code_description(
                    tool.description.as_deref(),
                    name,
                    tool.output_schema.as_ref(),
                    presentation.allowed_tools.contains(id),
                    false,
                    true,
                ))
            },
        )
    }

    fn push(&mut self, tool: ResolvedTool) -> LlmAdapterResult<()> {
        let client = matches!(
            tool.kind,
            ResolvedToolKind::Function(_)
                | ResolvedToolKind::ProviderNative(NativeDefinition {
                    execution: ProviderNativeToolExecution::ClientEffect,
                    ..
                })
        );
        if !matches!(tool.kind, ResolvedToolKind::RemoteMcp(_)) {
            self.primary_names
                .entry(tool.id.clone())
                .or_insert_with(|| tool.name.clone());
            self.names
                .insert(tool.name.clone(), client.then(|| tool.id.clone().into()))?;
        }
        self.tools.push(tool);
        Ok(())
    }

    pub fn tool_choice(
        &self,
        choice: Option<&ToolChoice>,
    ) -> LlmAdapterResult<Option<LoweredToolChoice>> {
        choice
            .map(|choice| {
                Ok::<_, LlmAdapterError>(match choice {
                    ToolChoice::Auto => LoweredToolChoice::Auto,
                    ToolChoice::None => LoweredToolChoice::None,
                    ToolChoice::RequiredAny => LoweredToolChoice::RequiredAny,
                    ToolChoice::Specific { tool_id } => LoweredToolChoice::Specific {
                        wire_name: self.primary_names.get(tool_id).cloned().ok_or_else(|| {
                            LlmAdapterError::InvalidProviderRequest {
                                message: format!(
                                    "tool choice {tool_id} has no available presentation"
                                ),
                            }
                        })?,
                    },
                })
            })
            .transpose()
    }

    pub fn normalize(&self, result: &mut LlmGenerationResult) {
        for call in &mut result.facts.tool_calls {
            call.target = self.names.binding(&call.tool_name).cloned();
        }
    }
}

fn code_description(
    original: Option<&str>,
    name: &str,
    output_schema: Option<&serde_json::Value>,
    callable: bool,
    outer: bool,
    mcp: bool,
) -> String {
    let mut description = original.unwrap_or_default().to_owned();
    description.push_str("\n\nCode mode: ");
    if outer {
        description.push_str(
            "Call this tool directly to execute a script; recursive script calls are unavailable.",
        );
    } else if callable {
        let name = serde_json::to_string(name).expect("tool names serialize");
        description.push_str(&format!("Invoke as await tools[{name}](args), using the input schema above. Successful calls resolve to JSON; failures reject with kind, message, and optional value. "));
    } else {
        description.push_str("This tool is not available inside this session's scripts. ");
    }
    if mcp {
        description.push_str("MCP calls return an object with content and optional structuredContent. Remote tool errors reject with that envelope in error.value. The server's output schema describes only result.structuredContent, not the envelope. In content and structuredContent, inline image/audio data and resource blobs are replaced by blobRef artifact references. ");
    }
    if let Some(schema) = output_schema {
        description.push_str(if mcp {
            "\nMCP structuredContent JSON Schema: "
        } else {
            "\nReturn JSON Schema: "
        });
        description.push_str(&schema.to_string());
    } else {
        description
            .push_str("No output schema is declared; do not assume tool-specific return fields.");
    }
    description
}

/// The exact function namespace advertised in this request, including expanded
/// MCP functions and provider-hosted helpers. Only client functions can route
/// back into the harness.
#[derive(Default)]
pub(crate) struct AdvertisedNames {
    entries: BTreeMap<ToolName, Option<ResolvedToolTarget>>,
}

impl AdvertisedNames {
    fn binding(&self, name: &ToolName) -> Option<&ResolvedToolTarget> {
        self.entries.get(name)?.as_ref()
    }

    pub fn insert(
        &mut self,
        name: ToolName,
        binding: Option<ResolvedToolTarget>,
    ) -> LlmAdapterResult<()> {
        if !valid_exposed_name(name.as_str()) {
            return Err(LlmAdapterError::InvalidProviderRequest {
                message: format!("invalid exposed tool name {name}"),
            });
        }
        match self.entries.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(binding);
                Ok(())
            }
            Entry::Occupied(entry) => Err(LlmAdapterError::InvalidProviderRequest {
                message: format!("duplicate exposed tool name {}", entry.key()),
            }),
        }
    }
}

fn catalog_error(error: callable::CatalogError) -> LlmAdapterError {
    match error {
        callable::CatalogError::BlobStore(error) => error.into(),
        callable::CatalogError::InvalidUtf8 { blob_ref, message } => {
            LlmAdapterError::InvalidUtf8 { blob_ref, message }
        }
        callable::CatalogError::InvalidJson { blob_ref, message } => {
            LlmAdapterError::InvalidJson { blob_ref, message }
        }
        callable::CatalogError::Tool(error) => LlmAdapterError::InvalidProviderRequest {
            message: error.to_string(),
        },
        callable::CatalogError::InvalidCatalog { message } => {
            LlmAdapterError::InvalidProviderRequest { message }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::{
        BlobRef, BuiltinToolSpec, FunctionToolSpec, LlmFinish, LlmGenerationFacts,
        LlmGenerationStatus, ObservedToolCall, RunId, ToolCallId, ToolParallelism, TurnId,
        storage::InMemoryBlobStore,
    };
    use harness::{ProviderApiKind, ToolKind};
    use serde_json::json;
    use std::collections::BTreeMap;
    use tools::definitions;

    fn builtin(id: &str) -> ToolSpec {
        definitions::register(
            id,
            Default::default(),
            ToolParallelism::Exclusive,
            Default::default(),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn one_registration_uses_the_turn_model_and_rejects_unadvertised_aliases() {
        let blobs = InMemoryBlobStore::new();
        let registration = builtin("env.continue_process");
        let claude = ToolCatalog::resolve(
            &blobs,
            &ToolTarget::api_kind(ProviderApiKind::AnthropicMessages),
            std::slice::from_ref(&registration),
        )
        .await
        .expect("Claude catalog");
        let codex = ToolCatalog::resolve(
            &blobs,
            &ToolTarget::api_kind(ProviderApiKind::OpenAiResponses),
            &[registration],
        )
        .await
        .expect("Codex catalog");
        let mut result = LlmGenerationResult {
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: Vec::new(),
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: None,
                finish: LlmFinish::ToolCalls,
                usage: None,
                approval_requests: Vec::new(),
                context_token_estimate: None,
                tool_calls: ["BashOutput", "KillShell", "write_stdin", "continue_process"]
                    .into_iter()
                    .enumerate()
                    .map(|(index, name)| ObservedToolCall {
                        call_id: ToolCallId::new(format!("call_{index}")),
                        tool_name: ToolName::new(name),
                        target: None,
                        provider_kind: None,
                        arguments_ref: BlobRef::from_bytes(b"{}"),
                        native_call_ref: Some(BlobRef::from_bytes(name.as_bytes())),
                    })
                    .collect(),
            },
        };
        let original = result.clone();
        claude.normalize(&mut result);
        assert_eq!(
            result
                .facts
                .tool_calls
                .iter()
                .map(|call| call.tool_id().map(ToolId::as_str))
                .collect::<Vec<_>>(),
            [
                Some("env.continue_process"),
                Some("env.continue_process"),
                None,
                None
            ]
        );
        for (call, original) in result
            .facts
            .tool_calls
            .iter()
            .zip(&original.facts.tool_calls)
        {
            assert_eq!(call.tool_name, original.tool_name);
            assert_eq!(call.native_call_ref, original.native_call_ref);
            assert_eq!(call.arguments_ref, original.arguments_ref);
        }
        codex.normalize(&mut result);
        assert_eq!(
            result
                .facts
                .tool_calls
                .iter()
                .map(|call| call.tool_id().map(ToolId::as_str))
                .collect::<Vec<_>>(),
            [None, None, Some("env.continue_process"), None]
        );
        let choice = ToolChoice::Specific {
            tool_id: ToolId::new("env.continue_process"),
        };
        assert_eq!(
            claude.tool_choice(Some(&choice)).unwrap(),
            Some(LoweredToolChoice::Specific {
                wire_name: ToolName::new("BashOutput")
            })
        );
        assert_eq!(
            codex.tool_choice(Some(&choice)).unwrap(),
            Some(LoweredToolChoice::Specific {
                wire_name: ToolName::new("write_stdin")
            })
        );
        assert!(
            claude
                .tool_choice(Some(&ToolChoice::Specific {
                    tool_id: ToolId::new("env.run_process")
                }))
                .is_err()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn completions_admit_only_currently_advertised_process_and_editing_names() {
        let blobs = InMemoryBlobStore::new();
        let target = ToolTarget::api_kind(ProviderApiKind::OpenAiCompletions);
        let registrations = [
            builtin("env.run_process"),
            builtin("env.continue_process"),
            builtin("env.edit_file"),
            builtin("env.apply_patch"),
            builtin("vfs.apply_patch"),
        ];
        let catalog = ToolCatalog::resolve(&blobs, &target, &registrations)
            .await
            .unwrap();
        for (name, id) in [
            ("exec_command", "env.run_process"),
            ("write_stdin", "env.continue_process"),
            ("edit_file", "env.edit_file"),
        ] {
            assert_eq!(
                catalog
                    .names
                    .binding(&ToolName::new(name))
                    .map(ResolvedToolTarget::tool_id),
                Some(&ToolId::new(id))
            );
        }
        for name in [
            "run_process",
            "continue_process",
            "apply_patch",
            "vfs_apply_patch",
            "Bash",
        ] {
            assert!(catalog.names.binding(&ToolName::new(name)).is_none());
        }
        for id in ["env.apply_patch", "vfs.apply_patch"] {
            assert!(matches!(
                catalog.tool_choice(Some(&ToolChoice::Specific {
                    tool_id: ToolId::new(id)
                })),
                Err(LlmAdapterError::InvalidProviderRequest { .. })
            ));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn collisions_and_provider_unsafe_authored_names_fail_before_transport() {
        let blobs = InMemoryBlobStore::new();
        let schema = blobs
            .put_bytes(br#"{"type":"object"}"#.to_vec())
            .await
            .unwrap();
        for name in ["exec_command", "custom.operation"] {
            let custom = ToolSpec {
                id: ToolId::new(name),
                kind: ToolKind::Function(FunctionToolSpec {
                    description_ref: None,
                    input_schema_ref: schema.clone(),
                    output_schema_ref: None,
                    strict: None,
                    provider_options_ref: None,
                }),
                parallelism: ToolParallelism::ParallelSafe,
                execution: Default::default(),
            };
            assert!(matches!(
                ToolCatalog::resolve(
                    &blobs,
                    &ToolTarget::api_kind(ProviderApiKind::OpenAiResponses),
                    &[builtin("env.run_process"), custom]
                )
                .await,
                Err(LlmAdapterError::InvalidProviderRequest { .. })
            ));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hosted_tools_and_unknown_definitions_cannot_become_client_calls() {
        let blobs = InMemoryBlobStore::new();
        let target = ToolTarget::api_kind(ProviderApiKind::AnthropicMessages);
        let catalog = ToolCatalog::resolve(
            &blobs,
            &target,
            &[builtin("web.fetch"), builtin("web.search")],
        )
        .await
        .expect("hosted catalog");
        assert!(catalog.names.entries.values().all(Option::is_none));
        assert!(matches!(
            ToolCatalog::resolve(&blobs, &target, &[builtin("unknown.operation")]).await,
            Err(LlmAdapterError::InvalidProviderRequest { .. })
        ));
        let invalid = ToolSpec {
            kind: ToolKind::Builtin(BuiltinToolSpec {
                settings: json!({"unknown_option": true}),
            }),
            ..builtin("env.run_process")
        };
        assert!(matches!(
            ToolCatalog::resolve(&blobs, &target, &[invalid]).await,
            Err(LlmAdapterError::InvalidProviderRequest { .. })
        ));
    }

    fn read_file_request(
        api_kind: ProviderApiKind,
        input_types: Option<&[harness::ModelInputType]>,
    ) -> harness::LlmRequest {
        harness::LlmRequest {
            code_mode: None,
            model: harness::ModelSelection {
                provider_id: "provider".to_owned(),
                api_kind: api_kind.clone(),
                model: "model".to_owned(),
            },
            request_fingerprint: "sha256:test".to_owned(),
            context: harness::ContextSnapshot {
                api_kind: api_kind.clone(),
                context_revision: 0,
                entries: Vec::new(),
                token_estimate: None,
            },
            tools: vec![
                builtin("vfs.read_file"),
                builtin("env.read_file"),
                builtin("env.grep"),
            ],
            tool_choice: None,
            output_limit: None,
            reasoning_effort: None,
            parallel_tool_use: None,
            processing_tier: None,
            compaction: None,
            input_types: input_types.map(|types| types.iter().copied().collect()),
            params: None,
        }
    }

    /// The description of every function tool, by its registry identity.
    async fn descriptions(request: &harness::LlmRequest) -> BTreeMap<String, String> {
        let blobs = InMemoryBlobStore::new();
        ToolCatalog::resolve_for_request(&blobs, request)
            .await
            .expect("catalog")
            .tools
            .into_iter()
            .filter_map(|tool| match tool.kind {
                ResolvedToolKind::Function(definition) => {
                    Some((tool.id.as_str().to_owned(), definition.description?))
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_file_media_sentence_fits_the_model() {
        use harness::ModelInputType::{Image, Pdf, Text};
        use tools::builtin::{READ_FILE_MEDIA_SENTENCE, read_file_media_sentence};
        for api_kind in [
            ProviderApiKind::OpenAiResponses,
            ProviderApiKind::OpenAiCompletions,
            ProviderApiKind::AnthropicMessages,
        ] {
            let unknown = descriptions(&read_file_request(api_kind.clone(), None)).await;
            let every = descriptions(&read_file_request(
                api_kind.clone(),
                Some(&[Text, Image, Pdf]),
            ))
            .await;
            assert_eq!(unknown, every, "{api_kind:?}");
            for (types, sentence) in [
                (&[Text][..], read_file_media_sentence(false, false)),
                (&[Text, Image][..], read_file_media_sentence(true, false)),
            ] {
                let fitted = descriptions(&read_file_request(api_kind.clone(), Some(types))).await;
                for id in ["vfs.read_file", "env.read_file"] {
                    let original = &unknown[id];
                    assert!(original.contains(READ_FILE_MEDIA_SENTENCE), "{original}");
                    assert_eq!(
                        fitted[id],
                        original.replace(READ_FILE_MEDIA_SENTENCE, sentence),
                        "{api_kind:?} {id}"
                    );
                }
                assert_eq!(fitted["env.grep"], unknown["env.grep"]);
            }
        }

        // Code mode rewrites the fitted description, not the stored one.
        let mut code_mode = read_file_request(ProviderApiKind::OpenAiResponses, Some(&[Text]));
        code_mode.code_mode = Some(harness::CodeModePresentation::default());
        let fitted = descriptions(&code_mode).await;
        let description = &fitted["vfs.read_file"];
        assert!(description.contains(read_file_media_sentence(false, false)));
        assert!(!description.contains(READ_FILE_MEDIA_SENTENCE));
        assert!(description.contains("Code mode: "), "{description}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn malformed_native_names_return_request_errors() {
        let blobs = InMemoryBlobStore::new();
        let native_tool_ref = blobs
            .put_bytes(br#"{"type":"custom","name":"bad/name"}"#.to_vec())
            .await
            .unwrap();
        let native = ToolSpec {
            id: ToolId::new("custom"),
            kind: ToolKind::ProviderNative(harness::ProviderNativeToolSpec {
                api_kind: ProviderApiKind::OpenAiResponses,
                native_tool_ref,
                execution: ProviderNativeToolExecution::ClientEffect,
            }),
            parallelism: ToolParallelism::ParallelSafe,
            execution: Default::default(),
        };
        assert!(matches!(
            ToolCatalog::resolve(
                &blobs,
                &ToolTarget::api_kind(ProviderApiKind::OpenAiResponses),
                &[native]
            )
            .await,
            Err(LlmAdapterError::InvalidProviderRequest { .. })
        ));
    }
}
