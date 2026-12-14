"""Hook 21 — emit a variant for every discriminator value mapped to a shared schema.

A ``oneOf`` + ``discriminator`` schema may map several discriminator values to the same
member schema. Upstream ``ClusterRestoreOperation`` does this:

    "mapping": {
      "UpdateIncarnationNumberOperation": "#/components/schemas/ClusterRestoreBrokerOperation",
      "SchemaInitializationOperation":    "#/components/schemas/ClusterRestoreBrokerOperation",
      "UpdateRoutingState":               "#/components/schemas/ClusterRestoreBrokerOperation",
      ...
    }

openapi-generator renders the union as a serde internally-tagged enum with one variant per
``oneOf`` member, named after just *one* of the values that map to it. The other values
have no variant, so a payload carrying them fails to deserialize ("unknown variant").

This hook adds a ``#[serde(rename = "<value>")] <Value>(Box<models::<Member>>)`` variant,
right after the generated one, for every mapped value the enum does not accept yet. Each
value then deserializes into its own variant and serializes back to the same value.

It is spec-driven (any ``oneOf`` schema whose discriminator mapping has values the enum
lacks) and idempotent: a value that already has a variant is skipped. It fails the run if
an affected enum is not in the expected shape, rather than leaving values undecodable.
"""

from __future__ import annotations

import re

from .common import Context, ref_name, snake_case

NUMBER = 21
NAME = "multi-value-discriminators"

_VARIANT_RE = re.compile(
    r'^(?P<indent>[ \t]*)#\[serde\(rename\s*=\s*"(?P<value>[^"]*)"\)\]\s*\n'
    r"[ \t]*(?P<ident>\w+)\(\s*Box<\s*models::(?P<member>\w+)\s*>\s*\),?[ \t]*\n",
    re.MULTILINE,
)


def variant_ident(value: str) -> str:
    """The Rust variant identifier openapi-generator derives from a discriminator value."""
    parts = [p for p in re.split(r"[^0-9A-Za-z]+", value) if p]
    ident = "".join(p[0].upper() + p[1:] for p in parts)
    if not ident or ident[0].isdigit():
        ident = "Variant" + ident
    return ident


def _enum_block(text: str, enum_name: str, tag: str) -> tuple[int, int] | None:
    m = re.search(
        r'#\[serde\(tag\s*=\s*"' + re.escape(tag) + r'"\)\]\s*\npub enum '
        + re.escape(enum_name)
        + r"\s*\{",
        text,
    )
    if m is None:
        return None
    close = text.find("\n}", m.end())
    if close < 0:
        return None
    return m.end(), close + 1


def add_missing_variants(text: str, enum_name: str, tag: str, mapping: dict[str, str]) -> str:
    """Return ``text`` with a variant added for every value in ``mapping`` (value -> member
    schema name) that the tagged enum ``enum_name`` does not already accept."""
    block = _enum_block(text, enum_name, tag)
    if block is None:
        raise RuntimeError(
            f"{NAME}: no `#[serde(tag = \"{tag}\")] pub enum {enum_name}` found, so its "
            f"discriminator values {sorted(mapping)} may not all deserialize. Update {__name__}."
        )
    start, end = block
    body = text[start:end]
    variants = list(_VARIANT_RE.finditer(body))
    known_values = {v.group("value") for v in variants}
    idents = {v.group("ident") for v in variants}
    missing = [(val, member) for val, member in mapping.items() if val not in known_values]
    if not missing:
        return text

    for value, member in missing:
        if '"' in value or "\\" in value:
            # Written verbatim into a Rust string literal, so an escape would change it.
            raise RuntimeError(
                f"{NAME}: {enum_name} discriminator value {value!r} contains a quote or "
                f"backslash, which this hook does not escape. Update {__name__}."
            )
        anchors = [v for v in variants if v.group("member") == member]
        if not anchors:
            raise RuntimeError(
                f"{NAME}: {enum_name} has no variant wrapping {member}, so discriminator "
                f"value {value!r} cannot be added next to it. Update {__name__}."
            )
        ident = variant_ident(value)
        if ident in idents:
            raise RuntimeError(
                f"{NAME}: variant name {ident} for {enum_name} value {value!r} collides "
                f"with an existing variant. Update {__name__}."
            )
        idents.add(ident)
        anchor = anchors[-1]
        indent = anchor.group("indent")
        insert = f'{indent}#[serde(rename = "{value}")]\n{indent}{ident}(Box<models::{member}>),\n'
        body = body[: anchor.end()] + insert + body[anchor.end():]
        variants = list(_VARIANT_RE.finditer(body))
    return text[:start] + body + text[end:]


def multi_value_mappings(schemas: dict) -> dict[str, tuple[str, dict[str, str]]]:
    """Schemas whose discriminator maps more than one value to the same member.

    Returns ``{schema name: (discriminator property, {value: member schema name})}``.
    """
    out: dict[str, tuple[str, dict[str, str]]] = {}
    for name, schema in schemas.items():
        if not isinstance(schema, dict) or "oneOf" not in schema:
            continue
        disc = schema.get("discriminator") or {}
        mapping = disc.get("mapping") or {}
        tag = disc.get("propertyName")
        if not tag or not mapping:
            continue
        members = {v: ref_name(r) for v, r in mapping.items()}
        if len(set(members.values())) == len(members):
            continue
        out[name] = (tag, members)
    return out


def run(ctx: Context) -> None:
    for name, (tag, mapping) in sorted(multi_value_mappings(ctx.schemas).items()):
        path = ctx.models_dir / f"{snake_case(name)}.rs"
        if not path.exists():
            raise RuntimeError(
                f"{NAME}: {path.name} does not exist, so {name}'s discriminator values "
                f"{sorted(mapping)} may not all deserialize. Update {__name__}."
            )
        text = path.read_text(encoding="utf-8")
        new = add_missing_variants(text, name, tag, mapping)
        if new != text:
            path.write_text(new, encoding="utf-8")
            ctx.log(NAME, f"added variants for every `{tag}` value of {name}")
