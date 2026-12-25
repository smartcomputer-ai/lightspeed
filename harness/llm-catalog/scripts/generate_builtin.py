#!/usr/bin/env python3
"""Generate harness/llm-catalog/builtin/models-dev.yaml from models.dev.

Reads the model files of a local models.dev checkout (https://github.com/sst/models.dev,
MIT licensed) and writes the facts the built-in catalog takes from it:

- under top-level `models`: name, release date, token limits, input types and
  tool support, which hold wherever a model is served;
- under `providers.<id>.models`: prices, and `visibility: hidden` for OpenAI
  models released more than the age cut before the generation date.

Reviewed Lightspeed data (effort lists, API kinds, hidden families, defaults)
lives in builtin/lightspeed.yaml, which this script never touches.

Python 3.11+ standard library only. Output is deterministic for a given
checkout revision and --as-of date. Run it isolated from the checkout:

    git clone https://github.com/sst/models.dev /tmp/models.dev
    python3 -I harness/llm-catalog/scripts/generate_builtin.py \\
        --models-dev /tmp/models.dev

A checkout without git metadata (an extracted archive) needs --revision.
"""

from __future__ import annotations

import argparse
import datetime as dt
import subprocess
import sys
import tomllib
from decimal import Decimal
from pathlib import Path

PROVIDERS = ("anthropic", "deepseek", "openai")
AGE_CUT_PROVIDERS = ("openai",)
DEFAULT_HIDE_OLDER_THAN_DAYS = 548
# Fields of a lab file that a provider model does not inherit (models.dev's own rule).
NOT_INHERITED = ("id", "benchmarks", "license", "links", "weights")
DEFAULT_OUT = Path(__file__).resolve().parent.parent / "builtin" / "models-dev.yaml"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--models-dev", required=True, type=Path, help="models.dev checkout")
    parser.add_argument("--revision", help="models.dev commit; read with git when omitted")
    parser.add_argument("--as-of", help="generation date YYYY-MM-DD (default: today, UTC)")
    parser.add_argument(
        "--hide-older-than-days",
        type=int,
        default=DEFAULT_HIDE_OLDER_THAN_DAYS,
        help="hide OpenAI models released more than this many days before --as-of",
    )
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT, help="output file, or - for stdout")
    args = parser.parse_args()

    root: Path = args.models_dev
    if not (root / "providers").is_dir() or not (root / "models").is_dir():
        parser.error(f"{root} is not a models.dev checkout (no providers/ and models/)")
    revision = args.revision or git_revision(root)
    if not revision:
        parser.error("cannot read the checkout's git revision; pass --revision")
    as_of = dt.date.fromisoformat(args.as_of) if args.as_of else dt.datetime.now(dt.UTC).date()
    cutoff = as_of - dt.timedelta(days=args.hide_older_than_days)

    general: dict[str, dict] = {}
    providers: dict[str, dict[str, dict]] = {}
    for provider in PROVIDERS:
        for model_id, record in provider_models(root, provider):
            facts = general_facts(record)
            if facts is None:
                continue
            if model_id in general and general[model_id] != facts:
                raise SystemExit(f"{model_id} is described differently by two providers")
            general[model_id] = facts
            specific = provider_facts(record, provider, cutoff)
            if specific:
                providers.setdefault(provider, {})[model_id] = specific

    text = render(revision, as_of, cutoff, args.hide_older_than_days, general, providers)
    if str(args.out) == "-":
        sys.stdout.write(text)
    else:
        args.out.write_text(text, encoding="utf-8")
    return 0


def git_revision(root: Path) -> str | None:
    try:
        result = subprocess.run(
            ["git", "-C", str(root), "rev-parse", "HEAD"],
            check=True,
            capture_output=True,
            text=True,
        )
    except (OSError, subprocess.CalledProcessError):
        return None
    return result.stdout.strip() or None


def provider_models(root: Path, provider: str):
    """Yield (model id, merged record) for each model file of a provider, by id."""
    directory = root / "providers" / provider / "models"
    files = sorted(directory.rglob("*.toml"), key=lambda path: path.relative_to(directory).as_posix())
    for path in files:
        model_id = path.relative_to(directory).with_suffix("").as_posix()
        yield model_id, resolve_base(root, load(path))


def load(path: Path) -> dict:
    with path.open("rb") as handle:
        return tomllib.load(handle)


def resolve_base(root: Path, record: dict) -> dict:
    """Apply models.dev's `base_model` inheritance: tables deep-merge, other values replace."""
    base_id = record.get("base_model")
    if base_id is None:
        return record
    base_path = root / "models" / f"{base_id}.toml"
    if not base_path.is_file():
        raise SystemExit(f"base_model {base_id} not found at {base_path}")
    base = {key: value for key, value in load(base_path).items() if key not in NOT_INHERITED}
    overrides = {key: value for key, value in record.items() if key not in ("base_model", "base_model_omit")}
    merged = deep_merge(base, overrides)
    for path in record.get("base_model_omit", []):
        omit(merged, path.split("."))
    return merged


def deep_merge(base: dict, overrides: dict) -> dict:
    merged = dict(base)
    for key, value in overrides.items():
        if isinstance(value, dict) and isinstance(merged.get(key), dict):
            merged[key] = deep_merge(merged[key], value)
        else:
            merged[key] = value
    return merged


def omit(target: dict, parts: list[str]) -> None:
    if len(parts) == 1:
        target.pop(parts[0], None)
        return
    child = target.get(parts[0])
    if isinstance(child, dict):
        omit(child, parts[1:])
        if not child:
            target.pop(parts[0])


def general_facts(record: dict) -> dict | None:
    """Facts true of the model wherever it is served; None for models that do not produce text."""
    modalities = record.get("modalities", {})
    if "text" not in modalities.get("output", []):
        return None
    facts: dict = {}
    if isinstance(record.get("name"), str) and record["name"].strip():
        facts["name"] = record["name"].strip()
    released = full_date(record.get("release_date"))
    if released:
        facts["released"] = released.isoformat()
    limits = {
        key: value
        for key in ("input", "output", "context")
        if isinstance(value := record.get("limit", {}).get(key), int) and value > 0
    }
    if limits:
        facts["limits"] = limits
    input_types = input_types_of(modalities.get("input", []))
    if input_types:
        facts["input"] = input_types
    tools = record.get("capabilities", {}).get("tools")
    if isinstance(tools, dict):
        tools = tools.get("supported")
    if isinstance(tools, bool):
        facts["tools"] = tools
    return facts


def input_types_of(modalities: list[str]) -> list[str]:
    found = set()
    for modality in modalities:
        if modality == "text":
            found.add("text")
        elif modality == "image" or modality.startswith("image/"):
            found.add("image")
        elif modality in ("pdf", "application/pdf"):
            found.add("pdf")
    # The catalog requires text in every input list; leave others unknown.
    if "text" not in found:
        return []
    return [kind for kind in ("text", "image", "pdf") if kind in found]


def provider_facts(record: dict, provider: str, cutoff: dt.date) -> dict:
    facts: dict = {}
    pricing = pricing_of(record.get("cost", {}).get("text", {}))
    if pricing:
        facts["pricing"] = pricing
    released = first_day(record.get("release_date"))
    if provider in AGE_CUT_PROVIDERS and released is not None and released < cutoff:
        facts["visibility"] = "hidden"
        facts["reason"] = (
            f"Released {record['release_date']}; OpenAI models released before "
            f"{cutoff.isoformat()} are hidden."
        )
    return facts


def pricing_of(text_cost: dict) -> dict:
    pricing: dict = {}
    input_cost = text_cost.get("input", {})
    output_cost = text_cost.get("output", {})
    if is_price(input_cost.get("price")):
        pricing["input"] = input_cost["price"]
    if is_price(output_cost.get("price")):
        pricing["output"] = output_cost["price"]
    cache = input_cost.get("cache", {})
    if isinstance(cache, dict):
        if is_price(cache.get("read")):
            pricing["cacheRead"] = cache["read"]
        write = cache.get("write")
        if isinstance(write, dict) and write:
            # Several TTLs: the shortest is the default write.
            write = write[min(write, key=ttl_seconds)]
        if is_price(write):
            pricing["cacheWrite"] = write
    return pricing


def ttl_seconds(ttl: str) -> int:
    units = {"s": 1, "m": 60, "h": 3600, "d": 86400}
    return int(ttl[:-1]) * units[ttl[-1]]


def is_price(value) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool) and value >= 0


def full_date(value) -> dt.date | None:
    if isinstance(value, dt.date):
        return value
    if isinstance(value, str) and len(value) == 10:
        try:
            return dt.date.fromisoformat(value)
        except ValueError:
            return None
    return None


def first_day(value) -> dt.date | None:
    if isinstance(value, str) and len(value) == 7:
        value = f"{value}-01"
    return full_date(value)


# ---------------------------------------------------------------------------
# A small deterministic YAML writer for the shapes above.


def render(revision, as_of, cutoff, days, general, providers) -> str:
    lines = [
        "# Generated by harness/llm-catalog/scripts/generate_builtin.py; do not edit.",
        "# Regenerate it instead, and put reviewed changes in lightspeed.yaml.",
        "#",
        f"# Source: models.dev (https://models.dev) at revision {revision},",
        f"# generated {as_of.isoformat()}. models.dev data is MIT licensed; see NOTICE.",
        f"# OpenAI models released before {cutoff.isoformat()} ({days} days earlier) are hidden.",
        "version: 1",
        "",
        "models:",
    ]
    for model_id in sorted(general):
        lines.extend(entry_lines(model_id, general[model_id], indent=2))
    lines.append("")
    lines.append("providers:")
    for provider in sorted(providers):
        lines.append(f"  {provider}:")
        lines.append("    models:")
        for model_id in sorted(providers[provider]):
            lines.extend(entry_lines(model_id, providers[provider][model_id], indent=6))
    return "\n".join(lines) + "\n"


FIELD_ORDER = ("name", "released", "limits", "input", "tools", "pricing", "visibility", "reason")


def entry_lines(model_id: str, facts: dict, indent: int) -> list[str]:
    pad = " " * indent
    lines = [f"{pad}{quote(model_id)}:"]
    if not facts:
        lines[0] += " {}"
        return lines
    for field in FIELD_ORDER:
        if field in facts:
            lines.append(f"{pad}  {field}: {scalar_or_flow(facts[field])}")
    unknown = set(facts) - set(FIELD_ORDER)
    if unknown:
        raise SystemExit(f"unexpected fields {sorted(unknown)} for {model_id}")
    return lines


def scalar_or_flow(value) -> str:
    if isinstance(value, dict):
        return "{ " + ", ".join(f"{key}: {scalar_or_flow(item)}" for key, item in value.items()) + " }"
    if isinstance(value, list):
        return "[" + ", ".join(scalar_or_flow(item) for item in value) + "]"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, float):
        return format(Decimal(repr(value)).normalize(), "f")
    if isinstance(value, str) and value in ("text", "image", "pdf", "hidden"):
        return value
    return quote(value)


def quote(value: str) -> str:
    escaped = value.replace("\\", "\\\\").replace('"', '\\"')
    if any(ord(ch) < 0x20 for ch in escaped):
        raise SystemExit(f"control character in {value!r}")
    return f'"{escaped}"'


if __name__ == "__main__":
    sys.exit(main())
