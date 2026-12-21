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
  default (empty string / collection, zero, `false`, ...). Where that default would look
  like real data, the field gets `#[serde(default = "default_<field>")]` instead: the
  spec's own `default` (a user-task priority of 50, not 0), or an enum's `UNSPECIFIED`
  (else `UNKNOWN`) variant (not its first real value). The Rust type stays as generated, so the public
  API is unchanged.

Properties listed on `allOf` parents or inline `allOf` branches apply to every schema that inherits them, because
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
        return collect(schema, seen | {name})

    def collect(schema: dict, seen: frozenset) -> dict[str, str]:
        # Walks `$ref` parents and inline `allOf` branches at any nesting depth.
        out: dict[str, str] = {}
        for sub in schema.get("allOf") or []:
            if isinstance(sub, dict) and sub.get("$ref"):
                out.update(effective(ref_name(sub["$ref"]), seen))
            elif isinstance(sub, dict):
                out.update(collect(sub, seen))  # an inline `allOf` branch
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


def is_union_tag(text: str, wire_name: str) -> bool:
    """`wire_name` is the serde tag of the tagged enum generated in this very model file
    (the discriminator is the enum's tag, not a struct field). A discriminator of some
    other union in the spec does not count."""
    return re.search(r'#\[serde\(tag = "%s"\)\]' % re.escape(wire_name), text) is not None


def _resolve(schemas: dict, schema, seen: frozenset = frozenset()):
    while isinstance(schema, dict) and isinstance(schema.get("$ref"), str):
        name = ref_name(schema["$ref"])
        if name in seen:
            return {}
        seen = seen | {name}
        schema = schemas.get(name)
    return schema if isinstance(schema, dict) else {}


def property_schema(schemas: dict, schema_name: str, wire_name: str) -> dict:
    """The property schema of `wire_name` in `schema_name`, looked up through `allOf`."""

    def search(schema, seen: frozenset):
        if not isinstance(schema, dict):
            return None
        prop = (schema.get("properties") or {}).get(wire_name)
        if isinstance(prop, dict):
            return prop
        for sub in schema.get("allOf") or []:
            if isinstance(sub, dict) and sub.get("$ref"):
                found = find(ref_name(sub["$ref"]), seen)
            else:
                found = search(sub, seen)  # an inline `allOf` branch
            if found is not None:
                return found
        return None

    def find(name: str, seen: frozenset):
        if name in seen:
            return None
        return search(schemas.get(name), seen | {name})

    return find(schema_name, frozenset()) or {}


def _spec_default(schemas: dict, prop: dict):
    """(default value, enum values) of a property, looking through `$ref` / one-entry
    `allOf` wrappers; the property's own `default` wins over the referenced schema's."""
    default = prop.get("default")
    target = prop
    if not prop.get("$ref") and len(prop.get("allOf") or []) == 1:
        target = prop["allOf"][0]
    resolved = _resolve(schemas, target)
    if default is None:
        default = resolved.get("default")
    return default, resolved.get("enum")


_SCALARS = {"i32", "i64", "u32", "u64", "f32", "f64", "bool"}


def _enum_variant(models_dir, ty: str, wire_value: str) -> str | None:
    m = re.fullmatch(r"models::(\w+)", ty)
    if m is None:
        return None
    path = models_dir / f"{snake_case(m.group(1))}.rs"
    if not path.exists():
        return None
    v = re.search(
        r'#\[serde\(rename = "%s"\)\]\s*(\w+),' % re.escape(wire_value), path.read_text()
    )
    return f"models::{m.group(1)}::{v.group(1)}" if v else None


def default_expr(ctx: Context, schema_name: str, wire_name: str, ty: str) -> str | None:
    """A Rust expression for the value an omitted field should take, when the type's
    `Default` would look like real data: the spec's `default` (e.g. a priority of 50,
    not 0), or an enum's `UNSPECIFIED` (else `UNKNOWN`) variant (not its first real value). `None` means
    the type's `Default` is the right neutral value."""
    ty = ty.strip().rstrip(",").strip()
    default, enum = _spec_default(ctx.schemas, property_schema(ctx.schemas, schema_name, wire_name))
    if ty in _SCALARS and isinstance(default, (int, float)) and not isinstance(default, bool):
        return repr(default) if not ty.startswith("f") else repr(float(default))
    if ty == "bool" and isinstance(default, bool):
        return "true" if default else "false"
    if ty.startswith("models::") and enum:
        if isinstance(default, str) and default in enum:
            return _enum_variant(ctx.models_dir, ty, default)
        for neutral in ("UNSPECIFIED", "UNKNOWN"):
            if neutral in enum:
                return _enum_variant(ctx.models_dir, ty, neutral)
    return None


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
    # Drop quoted values first: `rename = "default"` names a wire key, not a Serde default.
    if re.search(r"\bdefault\b", re.sub(r'"[^"]*"', '""', args)):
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
                if is_union_tag(text, wire_name) and _serde_attr(wire_name).search(text) is None:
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
            field = match.group("field")
            expr = default_expr(ctx, schema_name, wire_name, ty)
            if expr is None:
                default = "default"
            else:
                fn_name = f"default_{field.removeprefix('r#')}"
                default = f'default = "{fn_name}"'
                ret = ty.strip().rstrip(",").strip()
                text = text.rstrip("\n") + f"\n\nfn {fn_name}() -> {ret} {{\n    {expr}\n}}\n"
                match = serde_field(wire_name).search(text)
            attr_end = match.end("args") + 2  # past `)]`
            text = text[: match.start()] + f"#[serde({default}, {args})]" + text[attr_end:]
            text = _add_doc_note(text, match.start(), note)
            _add_md_note(docs_dir / f"{schema_name}.md", field, note)
            changed += 1
        if text != original:
            path.write_text(text)
    ctx.log(NAME, f"made {changed} version-added field(s) serde(default)")
