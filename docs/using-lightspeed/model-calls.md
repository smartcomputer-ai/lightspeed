# Ask other models

An agent can ask another model one question and continue with the answer. That
model sees only what the agent gives it: no conversation, tools, or instructions
of the session. This is useful for tasks that another model does better, faster,
or cheaper:

| Operation | Gives | Example |
| --- | --- | --- |
| `generate` | Text, or JSON that satisfies a schema | Extract the total of an invoice |
| `decide` | Answers to bounded questions, with probabilities | Look at a screenshot and say whether a page has loaded |
| `image` | New or edited images | Make an illustration for a report |
| `transcribe` | Text from speech | Turn a voice note into text |

For work that needs tools or several steps, let the agent [start another
agent](subagents-and-federation.md) instead.

Programs and people can use the same operations [without an
agent](#ask-a-model-without-an-agent).

## Allow an agent to ask models

Name the models in the `models` section of a [profile](profiles-and-instructions.md):

```json
{
  "models": [
    "openai/openai:decisions/gpt-6-luna",
    "openai/openai:images/gpt-image-2.6-flare"
  ]
}
```

`"models": "all"` allows every model of the universe, also those that are added
later. The section is separate from `model`, which runs the agent itself.

An ID has three parts: provider, API, and model. `lightspeed model list` prints them
for each [operation](models-and-credentials.md):

```bash
lightspeed model list --operation decide
```

The agent gets the tool `model_call`. With `universe_list` and `universe_read`, it
finds the models that it may ask, and reads what each one takes. You can simply
tell it what you want, such as "make a picture of a lighthouse at dawn and save it
as `cover.png`".

**What the agent passes on goes to the provider of that model**, also files. Name the
models yourself if that matters, because `"all"` includes every provider.

## Give a model files

The agent passes text, JSON, and files in any order. A file comes from a message, from
another tool, or from a path with `file_reference`. The model has to support the type:
images and PDFs for many models, only text for others. If it doesn't, the call fails
before anything is sent.

The agent doesn't see an image that a model has made until it opens it. It can link the
image, save it with `write_file`, or give it to another model.

## Make decisions with a small model

Decision models can't write. They pick from what you offer them, and most answer in less
than a second. There are three types of questions, and one call can ask up to 100
of them about the same content:

| Type | Answer |
| --- | --- |
| `yes_no` | The probability of yes |
| `choice` | One of 2 to 255 names, and the probability of each |
| `score` | A place on a scale of 2 to 10 levels |

They fit well into a script in [code mode](code-mode.md), because the script can act on
the answer without asking the main model. This one waits for a report to finish. The
machine has a command that captures its screen:

```js
for (let attempt = 1; attempt <= 3; attempt++) {
  const path = `/tmp/screen-${attempt}.png`;
  const capture = await tools.exec_command({ cmd: `./capture-screen ${path}` });
  if (capture.exit_code !== 0) throw new Error("The screen could not be captured");

  const screen = await tools.file_reference({ path });
  const { answers } = await tools.model_call({
    model: "openai/openai:decisions/gpt-6-luna",
    operation: "decide",
    input: {
      content: [screen],
      questions: {
        state: {
          type: "choice",
          question: "What is the state of the report?",
          choices: {
            finished: "The report is complete",
            loading: "The report is still loading",
            unclear: "A dialog blocks it, or something else is wrong"
          }
        }
      }
    }
  });

  if (answers.state.choice === "finished") return { finished: true };
  if (answers.state.choice !== "loading") {
    await media(screen);
    return { finished: false };
  }
}
return { finished: false, reason: "still loading" };
```

- **Offer a way out**, such as `other` or `unclear`. Otherwise the model has to pick
  something wrong.
- **A probability is no guarantee.** Try your questions on examples before you rely on a
  threshold.
- **A decision model notices less than a large one.** It sees that a report is on the
  screen, but not that its numbers don't add up.
- **A model can refuse a single question.** Its answer is then `{ "refused": true }`.

## When a call fails

An answer is complete, or the call fails. The error has a `kind`:

| Kind | Meaning |
| --- | --- |
| `invalid_request` | The input or an option is wrong, or the model can't do this. The message names the field. |
| `refused` | The model or its provider declined to answer. |
| `truncated` | The answer was cut off at its length limit. The error has the text so far. |
| `invalid_output` | The answer doesn't fit the schema or the questions. |
| `unavailable` | The provider can't be reached, has no usable key, or failed. |

In a script, the call throws: `error.kind` has the kind, and `error.value.text` the text
so far.

If a provider is busy or fails for a moment, Lightspeed tries up to three times. Your
provider can charge for more than one of them.

The agent waits for the answer. A call may take up to five minutes. The best quality of an
image can take one or two, so a [script](code-mode.md#enable-code-mode) that makes images
needs a higher `timeoutMs`.

## Ask a model without an agent

With the command line, name the model and what you want to know. Files are uploaded, and
images are saved to the current directory or to `--output`:

```bash
lightspeed model call openai/openai:responses/MODEL_ID "What is on this picture?" --file photo.jpg

lightspeed model call openai/openai:images/gpt-image-2.6-flare "A lighthouse at dawn" \
  --options '{"quality":"low"}' --output lighthouse.png

lightspeed model call openai/openai:decisions/gpt-6-luna --file screen.png \
  --input '{"questions":{"ready":{"type":"yesNo","question":"Has the page loaded?"}}}'
```

From a program, use [`models/call`](../integrating-and-extending/api-and-sdks.md#ask-a-model-from-a-program).
Neither is limited by the `models` of an agent. Models that your [deployment
denies](../deployment/configuration.md#describe-models) stay denied.
