"""Hook 22 — decode a tagged union whose discriminator may be omitted for one member.

A ``oneOf`` + ``discriminator`` schema may make the discriminator property optional on
one member, meaning "a value without it is this member". Upstream
``ProcessInstanceCreationRuntimeInstruction`` does this: ``type`` is optional on
``ProcessInstanceCreationTerminateInstruction`` ("an instruction without ``type`` is
treated as ``TERMINATE_PROCESS_INSTANCE``"), and required on the other members. The
discriminator object cannot express that default.

openapi-generator renders the union as a serde internally-tagged enum, which rejects a
value without the tag ("missing field ``type``"), so JSON the spec accepts no longer
decodes. This hook keeps the derived ``Serialize`` (which always writes the tag) and
replaces the derived ``Deserialize`` with one that supplies the default tag when the
value has none (or a null one), then decodes through a private copy of the tagged enum.

It is spec-driven: a ``oneOf`` schema whose discriminator is absent from ``required`` on
exactly one mapped member gets that member's value as the default. With several such
members there is no single default, and the union is left as it is. It is idempotent, and fails the run if an affected
enum is not in the expected shape, rather than leaving valid values undecodable.
"""

from __future__ import annotations

import re

from .common import Context, ref_name, snake_case

NUMBER = 22
NAME = "defaulted-discriminators"

MARKER = "// Hook 22: decodes a value without its discriminator as the default member."

_VARIANT_RE = re.compile(
    r'^[ \t]*#\[serde\(rename\s*=\s*"(?P<value>[^"]*)"\)\]\s*\n'
    r"[ \t]*(?P<ident>\w+)\(\s*Box<\s*models::(?P<member>\w+)\s*>\s*\),?[ \t]*\n",
    re.MULTILINE,
)


def _required(schema: dict, schemas: dict, seen: frozenset[str] = frozenset()) -> set[str]:
    """Properties ``schema`` requires, including through ``allOf`` references."""
    out = set(schema.get("required") or [])
    for part in schema.get("allOf") or []:
        if not isinstance(part, dict):
            continue
        if "$ref" in part:
            name = ref_name(part["$ref"])
            if name not in seen and isinstance(schemas.get(name), dict):
                out |= _required(schemas[name], schemas, seen | {name})
        else:
            out |= _required(part, schemas, seen)
    return out


def defaulted_unions(schemas: dict) -> dict[str, tuple[str, str]]:
    """``{union schema: (discriminator property, default value)}`` for every ``oneOf`` whose
    discriminator is optional on exactly one mapped member."""
    out: dict[str, tuple[str, str]] = {}
    for name, schema in schemas.items():
        if not isinstance(schema, dict) or "oneOf" not in schema:
            continue
        disc = schema.get("discriminator") or {}
        tag = disc.get("propertyName")
        mapping = disc.get("mapping") or {}
        # One member: openapi-generator collapses the union to that member's struct,
        # which needs no tag at all.
        if not tag or len({ref_name(r) for r in mapping.values()}) < 2:
            continue
        optional = sorted(
            value
            for value, ref in mapping.items()
            if isinstance(schemas.get(ref_name(ref)), dict)
            and tag not in _required(schemas[ref_name(ref)], schemas)
        )
        # On no member, every value carries the tag. On several (as on JobResult), a value
        # without it has no single member to stand for, so the union is left as it is.
        if len(optional) == 1:
            out[name] = (tag, optional[0])
    return out


def add_default(text: str, enum_name: str, tag: str, default: str) -> str:
    """Return ``text`` with ``enum_name``'s derived ``Deserialize`` replaced by one that
    treats a missing ``tag`` as ``default``."""
    if MARKER in text:
        return text
    head = re.search(
        r"#\[derive\((?P<derives>[^)]*)\)\]\s*\n"
        r'#\[serde\(tag\s*=\s*"' + re.escape(tag) + r'"\)\]\s*\n'
        r"pub enum " + re.escape(enum_name) + r"\s*\{",
        text,
    )
    if head is None:
        raise RuntimeError(
            f"{NAME}: no `#[serde(tag = \"{tag}\")] pub enum {enum_name}` found, so a "
            f"value without `{tag}` would not decode. Update {__name__}."
        )
    derives = [d.strip() for d in head.group("derives").split(",")]
    if "Deserialize" not in derives:
        raise RuntimeError(f"{NAME}: {enum_name} does not derive Deserialize. Update {__name__}.")
    close = text.find("\n}", head.end())
    if close < 0:
        raise RuntimeError(f"{NAME}: {enum_name} has no closing brace. Update {__name__}.")
    body = text[head.end(): close + 1]
    variants = list(_VARIANT_RE.finditer(body))
    if default not in {v.group("value") for v in variants}:
        raise RuntimeError(
            f"{NAME}: {enum_name} has no variant for its default `{tag}` value "
            f"{default!r}. Update {__name__}."
        )
    for value in (tag, default):
        if '"' in value or "\\" in value:
            raise RuntimeError(
                f"{NAME}: {enum_name} {value!r} contains a quote or backslash, which "
                f"this hook does not escape. Update {__name__}."
            )

    kept = ", ".join(d for d in derives if d != "Deserialize")
    shadow = "".join("            " + line.lstrip() + "\n" if line.strip() else "\n"
                     for line in body.strip("\n").splitlines())
    arms = "".join(
        f"            Tagged::{v.group('ident')}(v) => Self::{v.group('ident')}(v),\n"
        for v in variants
    )
    impl = (
        f"\n\n{MARKER}\n"
        f"impl<'de> Deserialize<'de> for {enum_name} {{\n"
        f"    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {{\n"
        f"        #[derive(Deserialize)]\n"
        f'        #[serde(tag = "{tag}")]\n'
        f"        enum Tagged {{\n"
        f"{shadow}"
        f"        }}\n"
        f"        let mut value = serde_json::Value::deserialize(deserializer)?;\n"
        f"        if let serde_json::Value::Object(map) = &mut value {{\n"
        f'            if map.get("{tag}").is_none_or(serde_json::Value::is_null) {{\n'
        f'                map.insert("{tag}".to_owned(), serde_json::Value::String("{default}".to_owned()));\n'
        f"            }}\n"
        f"        }}\n"
        f"        Ok(match Tagged::deserialize(value).map_err(serde::de::Error::custom)? {{\n"
        f"{arms}"
        f"        }})\n"
        f"    }}\n"
        f"}}"
    )
    new_head = head.group(0).replace(head.group("derives"), kept, 1)
    end = close + 2
    return text[: head.start()] + new_head + text[head.end(): end] + impl + text[end:]


def run(ctx: Context) -> None:
    for name, (tag, default) in sorted(defaulted_unions(ctx.schemas).items()):
        path = ctx.models_dir / f"{snake_case(name)}.rs"
        if not path.exists():
            raise RuntimeError(
                f"{NAME}: {path.name} does not exist, so a {name} without `{tag}` may not "
                f"decode. Update {__name__}."
            )
        text = path.read_text(encoding="utf-8")
        new = add_default(text, name, tag, default)
        if new != text:
            path.write_text(new, encoding="utf-8")
            ctx.log(NAME, f"{name}: a value without `{tag}` decodes as {default}")
