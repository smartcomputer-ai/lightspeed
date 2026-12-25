# eval

Runs prompts against a real model with the harness and its tools, and checks what
the model did. It needs no server, database, or Temporal.

```bash
cargo run -p eval -- list
cargo run -p eval -- case read-file
cargo run -p eval -- all --runs 3
cargo run -p eval -- --provider openai-completions all
cargo run -p eval -- --provider anthropic all
```

`case` and `all` call the provider, which costs money. They need
`OPENAI_API_KEY` or `ANTHROPIC_API_KEY`, in the environment or in `.env`.

The cases are the JSON files in `cases/`.
[Evaluate model and tool behavior](../../docs/development/testing-and-evaluation.md#evaluate-model-and-tool-behavior)
explains how to write a case, choose a model, and read the results.
