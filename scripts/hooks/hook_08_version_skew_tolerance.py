"""Hook 08 — tolerate server version skew on version-added fields.

The upstream `main` spec (which this crate is generated from) runs ahead of released
Camunda servers. A field the spec marks *required* may be missing from the responses of
a server released before the field existed, so strict serde deserialization fails with
`missing field <x>` and the whole call errors out (e.g. `processName` on the
create-process-instance response of an 8.10.x server).

The spec records when each property appeared: a schema may carry
`x-properties-added-in-version: [{propertyName, addedInVersion | addedInVersionOverride}]`.
This hook reads that extension from the bundled spec and makes **every** listed property
of every response schema (any schema reachable from an operation's responses) optional on
the wire, with no hand-maintained list:

- a field already typed `Option<T>`, or already `#[serde(default)]`, is left alone;
- any other field gets `#[serde(default)]`, so a server that omits it yields the type's
  default (empty string / collection, zero, `false`, the default enum variant, ...). The
  Rust type stays as generated, so the public API is unchanged.

Properties inherited through `allOf` apply to every schema that inherits them, because
the generator flattens `allOf` parents into each child struct. A newly defaulted field
also gets a doc note (Rustdoc and the Markdown model docs) saying the default can stand
for "the server omitted it".

Request-only schemas are left alone: the SDK builds those itself, and a required field
there is what tells the variants of an untagged request union apart (defaulting it would
let `{"processDefinitionId": ...}` decode as the by-version-tag variant).

The hook fails the run if a listed property cannot be found in its generated model, so
an upstream rename or a generator shape change cannot silently drop the tolerance.
"""

from __future__ import annotations

import re

from .common import Context, ref_name, snake_case

NUMBER = 8
NAME = "version-skew-tolerance"

EXTENSION = "x-properties-added-in-version"


def _own_added(schema: dict) -> dict[str, str]:
    out: dict[str, str] = {}
    for entry in schema.get(EXTENSION) or []:
        if not isinstance(entry, dict) or not entry.get("propertyName"):
            raise RuntimeError(f"{NAME}: malformed {EXTENSION} entry {entry!r}")
        version = entry.get("addedInVersion") or entry.get("addedInVersionOverride") or ""
        out[entry["propertyName"]] = str(version)
    return out


def version_added_properties(schemas: dict) -> dict[str, dict[str, str]]:
    """Schema name -> {wire property name: added-in version}, including properties
    inherited through `allOf` parents."""

    def effective(name: str, seen: frozenset) -> dict[str, str]:
        schema = schemas.get(name)
        if not isinstance(schema, dict) or name in seen:
            return {}
        out: dict[str, str] = {}
        for sub in schema.get("allOf") or []:
            if isinstance(sub, dict) and sub.get("$ref"):
                out.update(effective(ref_name(sub["$ref"]), seen | {name}))
        out.update(_own_added(schema))
        return out

    result = {}
    for name in schemas:
        props = effective(name, frozenset())
        if props:
            result[name] = props
    return result


def response_schemas(spec: dict) -> set[str]:
    """Every component schema reachable from an operation's (or a shared) response."""
    schemas = spec.get("components", {}).get("schemas", {})
    seen: set[str] = set()
    stack: list = []
    for path_item in (spec.get("paths") or {}).values():
        if isinstance(path_item, dict):
            for op in path_item.values():
                if isinstance(op, dict):
                    stack.append(op.get("responses") or {})
    stack.append(spec.get("components", {}).get("responses") or {})
    while stack:
        node = stack.pop()
        if isinstance(node, dict):
            ref = node.get("$ref")
            if isinstance(ref, str) and ref.startswith("#/components/schemas/"):
                name = ref_name(ref)
                if name not in seen:
                    seen.add(name)
                    stack.append(schemas.get(name))
            stack.extend(v for k, v in node.items() if k != "$ref")
        elif isinstance(node, list):
            stack.extend(node)
    return seen


def response_version_added_properties(spec: dict) -> dict[str, dict[str, str]]:
    """`version_added_properties` restricted to response schemas."""
    schemas = spec.get("components", {}).get("schemas", {})
    responses = response_schemas(spec)
    return {n: p for n, p in version_added_properties(schemas).items() if n in responses}


def discriminator_names(schemas: dict) -> set[str]:
    names = set()
    for schema in schemas.values():
        if isinstance(schema, dict):
            disc = schema.get("discriminator")
            if isinstance(disc, dict) and disc.get("propertyName"):
                names.add(disc["propertyName"])
    return names


def serde_field(wire_name: str) -> re.Pattern:
    """A serde attribute renaming `wire_name` (single-line, or wrapped by rustfmt) and
    the field declaration that follows it. `ty` is the rest of the declaration line,
    which is enough to tell an `Option<...>` (rustfmt may wrap a long type)."""
    return re.compile(
        r"#\[serde\((?P<args>[^)\]]*\brename = \"%s\"[^)\]]*)\)\]"
        r"\s*pub (?P<field>r#\w+|\w+):\s*(?P<ty>[^\n]*)"
        % re.escape(wire_name)
    )


def _serde_attr(wire_name: str) -> re.Pattern:
    return re.compile(
        r"#\[serde\((?P<args>[^)\]]*\brename = \"%s\"[^)\]]*)\)\]" % re.escape(wire_name)
    )


def is_optional(args: str, ty: str) -> bool:
    """An absent key deserializes: a `#[serde(default)]` field, or a plain `Option<T>`.

    An `Option<T>` with `deserialize_with = "Option::deserialize"` (the generator's
    required-but-nullable shape) still fails on an absent key, so it is not optional.
    """
    if re.search(r"\bdefault\b", args):
        return True
    return ty.strip().startswith("Option<") and "deserialize_with" not in args


def doc_note(version: str) -> str:
    since = f"before {version}" if version else "that predate it"
    return (
        f"Servers {since} may omit this field; it then deserializes to its default, "
        "so the default value does not prove what the server holds."
    )


def _add_doc_note(text: str, attr_start: int, note: str) -> str:
    line_start = text.rfind("\n", 0, attr_start) + 1
    indent = text[line_start:attr_start]
    if line_start > 0:
        doc_end = line_start - 1  # newline ending the line before the attribute
        doc_start = text.rfind("\n", 0, doc_end) + 1
        doc_line = text[doc_start:doc_end]
        if doc_line.lstrip().startswith("///"):
            if note in doc_line:
                return text
            return text[:doc_start] + doc_line.rstrip() + " " + note + text[doc_end:]
    return text[:line_start] + f"{indent}/// {note}\n" + text[line_start:]


def _add_md_note(path, field: str, note: str) -> None:
    if not path.exists():
        return  # the generator emitted no Markdown doc for this model
    lines = path.read_text().split("\n")
    row_re = re.compile(r"^\*\*" + re.escape(field) + r"\*\*\s*\|")
    for i, ln in enumerate(lines):
        if row_re.match(ln):
            if note in ln:
                return
            cells = ln.split(" | ")
            if len(cells) < 4:
                raise RuntimeError(f"{NAME}: unexpected row shape for {field!r} in {path.name}")
            cells[2] = cells[2].rstrip() + " " + note
            lines[i] = " | ".join(cells)
            path.write_text("\n".join(lines))
            return
    raise RuntimeError(f"{NAME}: no {field!r} row in {path.name}; cannot add version-skew note")


def run(ctx: Context) -> None:
    discriminators = discriminator_names(ctx.schemas)
    docs_dir = ctx.client_dir / "docs"
    changed = 0
    for schema_name, props in sorted(response_version_added_properties(ctx.spec).items()):
        filename = f"{snake_case(schema_name)}.rs"
        path = ctx.models_dir / filename
        if not path.exists():
            raise RuntimeError(
                f"{NAME}: {schema_name} lists {EXTENSION} but {filename} does not exist, "
                f"so its version-added fields were not made optional."
            )
        text = original = path.read_text()
        for wire_name, version in sorted(props.items()):
            match = serde_field(wire_name).search(text)
            if match is None:
                if wire_name in discriminators and _serde_attr(wire_name).search(text) is None:
                    continue  # the tag of a tagged union, not a struct field
                raise RuntimeError(
                    f"{NAME}: no serde field renamed {wire_name!r} in {filename}, so the "
                    f"version-added property of {schema_name} was not made optional and a "
                    f"server omitting it would fail the whole response."
                )
            args, ty = match.group("args"), match.group("ty")
            if is_optional(args, ty):
                continue
            note = doc_note(version)
            attr_end = match.end("args") + 2  # past `)]`
            text = text[: match.start()] + f"#[serde(default, {args})]" + text[attr_end:]
            text = _add_doc_note(text, match.start(), note)
            field = match.group("field")
            _add_md_note(docs_dir / f"{schema_name}.md", field, note)
            changed += 1
        if text != original:
            path.write_text(text)
    ctx.log(NAME, f"made {changed} version-added field(s) serde(default)")
