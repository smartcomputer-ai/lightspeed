import type { ModelInputType, ModelOption, ModelPricing } from "@/api";

/// Short token counts for pickers: 922000 → "922k", 1000000 → "1M",
/// 1048576 → "1.05M".
export function formatTokenCount(tokens: number): string {
  if (tokens >= 1_000_000) {
    const millions = tokens / 1_000_000;
    return `${Number(millions.toFixed(millions < 10 ? 2 : 1))}M`;
  }
  if (tokens >= 1_000) return `${Math.round(tokens / 1_000)}k`;
  return String(tokens);
}

/// A price per million tokens as the catalog gives it (a decimal string).
function dollars(value: string): string {
  return `$${value}`;
}

/// "$2/$10 per 1M tokens" style prices: input/output, then cached input when
/// known. Undefined when neither input nor output is priced.
export function formatModelPrice(pricing: ModelPricing | null | undefined, { long = false } = {}): string | undefined {
  if (!pricing?.input && !pricing?.output) return undefined;
  const pair = `${pricing.input ? dollars(pricing.input) : "?"}/${pricing.output ? dollars(pricing.output) : "?"}`;
  if (!long) return pair;
  const cached = pricing.cacheRead ? `, cached input ${dollars(pricing.cacheRead)}` : "";
  return `${pair} per 1M tokens${cached}`;
}

/// What a model reads besides text, for details lines; undefined when
/// unknown.
export function formatInputTypes(inputTypes: readonly ModelInputType[] | null | undefined): string | undefined {
  if (!inputTypes) return undefined;
  const images = inputTypes.includes("image");
  const pdfs = inputTypes.includes("pdf");
  if (images && pdfs) return "images and PDFs";
  if (images) return "images, no PDFs";
  if (pdfs) return "PDFs, no images";
  return "text only";
}

/// The terse form for one-line picker rows: only the limitations.
function inputLimitation(inputTypes: readonly ModelInputType[] | null | undefined): string | undefined {
  if (!inputTypes) return undefined;
  if (!inputTypes.includes("image") && !inputTypes.includes("pdf")) return "text only";
  if (!inputTypes.includes("pdf")) return "no PDFs";
  if (!inputTypes.includes("image")) return "no images";
  return undefined;
}

/// Milliseconds for a `YYYY-MM-DD` release date, read as UTC so the day does
/// not shift with the viewer's time zone.
export function releasedAtMs(releasedAt: string | null | undefined): number | undefined {
  const match = releasedAt ? /^(\d{4})-(\d{2})-(\d{2})$/.exec(releasedAt) : null;
  if (!match) return undefined;
  return Date.UTC(Number(match[1]), Number(match[2]) - 1, Number(match[3]));
}

/// "Jun 2026" for a release date.
export function formatReleasedAt(releasedAt: string | null | undefined): string | undefined {
  const ms = releasedAtMs(releasedAt);
  if (ms === undefined) return undefined;
  return new Intl.DateTimeFormat("en-US", { year: "numeric", month: "short", timeZone: "UTC" }).format(new Date(ms));
}

/// When the model came out, for sorting newest first: the catalog's release
/// date, else the provider's creation time.
export function modelReleaseMs(option: Pick<ModelOption, "releasedAt" | "createdAtMs">): number | undefined {
  return releasedAtMs(option.releasedAt) ?? option.createdAtMs ?? undefined;
}

/// A one-line summary for model pickers: input limit, price, and what the
/// model cannot read, e.g. "922k input · $2/$10 · no PDFs". Empty when
/// nothing is known.
export function modelSummary(option: Pick<ModelOption, "capabilities" | "pricing" | "inputTypes">): string {
  return [
    option.capabilities.maxInputTokens ? `${formatTokenCount(option.capabilities.maxInputTokens)} input` : undefined,
    formatModelPrice(option.pricing),
    inputLimitation(option.inputTypes),
  ].filter(Boolean).join(" · ");
}
