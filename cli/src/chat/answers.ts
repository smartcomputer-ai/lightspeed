import type { InteractionChoiceView, InteractionValue, InteractionView } from "@lightspeed-ai/sdk";
import { CliError } from "../output.js";

/** What an open interaction asks, in plain lines. */
export function interactionText({ subject }: InteractionView): string {
  switch (subject.kind) {
    case "mcpToolCall": return `${subject.toolName} on ${subject.serverLabel}\n${subject.argumentsPreview}`.trimEnd();
    case "externalAgent": return subject.title;
    case "question": return subject.message;
  }
}

/** Whether one line of chat input can answer the question. */
export function answerableInChat(interaction: InteractionView): boolean {
  return interaction.kind === "input" && interaction.fields?.length === 1;
}

/** Read one line as the value of a question with a single field. Several choices are separated by commas. */
export function answerValues(interaction: InteractionView, answer: string): Record<string, InteractionValue> {
  const [field, ...others] = interaction.fields ?? [];
  if (!field || others.length) throw new CliError(`This question has ${interaction.fields?.length ?? 0} fields. The chat can answer only one. Use \`lightspeed api session/interactions/respond\`, or the web app if your server has one.`);
  const text = answer.trim();
  if (!text) throw new CliError("The answer is empty.");
  const { input } = field;
  const value = ((): InteractionValue => {
    switch (input.type) {
      case "text": return text;
      case "boolean":
        if (/^(yes|y|true)$/i.test(text)) return true;
        if (/^(no|n|false)$/i.test(text)) return false;
        throw new CliError("Answer yes or no.");
      case "number": {
        const number = Number(text);
        if (!Number.isFinite(number)) throw new CliError("Answer with a number.");
        return number;
      }
      case "choice":
        return input.multiple
          ? text.split(",").map(item => item.trim()).filter(Boolean).map(item => choose(input.options, input.allowOther, item))
          : choose(input.options, input.allowOther, text);
    }
  })();
  return { [field.id]: value };
}

function choose(options: InteractionChoiceView[], allowOther: boolean | undefined, text: string): string {
  const same = (value: string | null | undefined) => value?.toLowerCase() === text.toLowerCase();
  const option = options.find(({ value, label }) => same(value) || same(label));
  if (option) return option.value;
  if (allowOther) return text;
  throw new CliError(`"${text}" is not one of the options: ${options.map(({ value, label }) => label ?? value).join(", ")}`);
}
