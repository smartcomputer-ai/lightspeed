# llm-clients

Clients for the APIs of model providers. Each keeps the provider's own request,
response, and stream types. The crate has no common message format, provider
registry, agent loop, or tool dispatcher; `llm-runtime` connects the clients to
sessions.

| Module | API | Operations |
| --- | --- | --- |
| `openai::responses` | OpenAI Responses (`openai:responses`) | Create, stream, retrieve, cancel, delete, compact, list input items, count input tokens, list models |
| `openai::completions` | OpenAI Chat Completions (`openai:completions`) | Create, stream, list models |
| `openai::audio` | OpenAI Audio Transcriptions (`openai:audio-transcriptions`) | Transcribe |
| `openai::decisions` | OpenAI Decisions (`openai:decisions`) | Decide |
| `openai::images` | OpenAI Images (`openai:images`) | Generate, edit |
| `openrouter::decisions` | OpenRouter Decisions (`openrouter:decisions`) | Decide |
| `openrouter::images` | OpenRouter Images (`openrouter:images`) | Generate, also from reference images |
| `anthropic::messages` | Anthropic Messages (`anthropic:messages`) | Create, stream, count tokens, list models |

`transport` holds what they share: the HTTP client, headers, `Retry-After`, and
the parser for server-sent events. A response keeps the raw JSON or events next
to the decoded form. `error` classifies failures of the transport and of the
provider.

```bash
cargo test -p llm-clients
```

The live tests call the providers and are ignored by default. They read
`OPENAI_API_KEY` and `ANTHROPIC_API_KEY` from the environment or `.env`:

```bash
cargo test -p llm-clients --test anthropic_messages_live -- --ignored
```
