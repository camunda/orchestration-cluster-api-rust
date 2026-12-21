"""Make version-added response properties optional in the generator input.

The spec lists, per schema, the properties added after the API's first version in
``x-properties-added-in-version`` (``[{"propertyName": ..., "addedInVersion": ...}]``).
A server older than that version omits them, so a response schema that marks one
*required* fails strict deserialization (``missing field``) against older servers
(e.g. ``CreateProcessInstanceResult.processName``, added in 8.11).

``relax_version_added`` drops every such property from ``required`` in every schema
reachable from a response body, so openapi-generator emits ``Option<T>`` with
``#[serde(default)]`` / ``skip_serializing_if``. The rule is driven only by the spec
extension: no model or field is listed here. Request-only schemas are untouched (the
SDK sends them, so the server's version does not affect their shape).
``addedInVersionOverride`` entries are not version-added (they predate the extension's
baseline), so they are left as is.
"""

from __future__ import annotations

from typing import Any

EXTENSION = "x-properties-added-in-version"
_SCHEMA_PREFIX = "#/components/schemas/"


def _version_added(schema: dict) -> set[str]:
    out = set()
    for entry in schema.get(EXTENSION) or []:
        if isinstance(entry, dict) and entry.get("addedInVersion") and entry.get("propertyName"):
            out.add(entry["propertyName"])
    return out


def _response_schemas(spec: dict) -> list[dict]:
    """Every schema object reachable from a response body (following $refs)."""
    components = spec.get("components", {}).get("schemas", {})
    seen_refs: set[str] = set()
    seen_ids: set[int] = set()
    found: list[dict] = []
    stack: list[Any] = []
    for path in spec.get("paths", {}).values():
        for op in path.values():
            if isinstance(op, dict):
                for resp in (op.get("responses") or {}).values():
                    stack.append(resp)
    for resp in spec.get("components", {}).get("responses", {}).values():
        stack.append(resp)
    while stack:
        node = stack.pop()
        if isinstance(node, list):
            stack.extend(node)
            continue
        if not isinstance(node, dict) or id(node) in seen_ids:
            continue
        seen_ids.add(id(node))
        ref = node.get("$ref")
        if isinstance(ref, str) and ref.startswith(_SCHEMA_PREFIX):
            name = ref[len(_SCHEMA_PREFIX):]
            if name not in seen_refs and name in components:
                seen_refs.add(name)
                stack.append(components[name])
        if "properties" in node or EXTENSION in node or "required" in node:
            found.append(node)
        for key, value in node.items():
            if key not in ("$ref", "example", "examples", EXTENSION):
                stack.append(value)
    return found


def version_added_response_properties(spec: dict) -> list[tuple[str, str]]:
    """``(component schema name, property)`` for every version-added property of a
    named schema reachable from a response. Read from the extension, so it gives the
    same answer on the bundled spec and on the relaxed generator input."""
    names = {id(s): n for n, s in spec.get("components", {}).get("schemas", {}).items()}
    out = set()
    for schema in _response_schemas(spec):
        name = names.get(id(schema))
        if name is None:
            continue
        props = schema.get("properties") or {}
        out.update((name, p) for p in _version_added(schema) if p in props)
    return sorted(out)


def relax_version_added(spec: dict) -> list[str]:
    """Drop version-added properties from ``required`` in response schemas, in place.

    Returns ``Schema.property`` labels relaxed (component schemas by name, inline ones
    as ``<inline>``).
    """
    names = {id(s): n for n, s in spec.get("components", {}).get("schemas", {}).items()}
    relaxed: list[str] = []
    for schema in _response_schemas(spec):
        added = _version_added(schema)
        required = schema.get("required")
        if not added or not isinstance(required, list):
            continue
        keep = [p for p in required if p not in added]
        if len(keep) == len(required):
            continue
        label = names.get(id(schema), "<inline>")
        relaxed.extend(f"{label}.{p}" for p in required if p in added)
        if keep:
            schema["required"] = keep
        else:
            del schema["required"]
    return sorted(relaxed)
