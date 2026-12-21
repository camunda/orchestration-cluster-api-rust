"""Hook 08 — verify version-added response fields tolerate older servers.

Servers older than a property's ``x-properties-added-in-version`` omit it. The
preprocess step (``scripts/version_added.py``) drops every such property of a response
schema from ``required``, so the generator emits ``Option<T>`` with
``#[serde(default)]``. The rule is driven by the spec extension alone: there is no list
of models or fields here.

This hook fails closed on that rule: for every version-added response property it finds
the generated field and requires an ``Option<...>`` type and ``#[serde(default)]``
(adding ``default`` if the generator left it out). A missing model or field, or a
non-optional type, stops generation instead of shipping a model that fails to
deserialize a response from an older server.
"""

from __future__ import annotations

import re

from scripts.version_added import version_added_response_properties

from .common import Context, snake_case

NUMBER = 8
NAME = "version-skew-tolerance"


def _field_re(wire_name: str) -> re.Pattern:
    return re.compile(
        r"#\[serde\((?P<args>[^)\]]*\brename = \"%s\"[^)\]]*)\)\]\s*pub \w+: (?P<ty>[^,\n]+),"
        % re.escape(wire_name)
    )


def run(ctx: Context) -> None:
    fields = version_added_response_properties(ctx.spec)
    changed = 0
    for schema, wire_name in fields:
        filename = f"{snake_case(schema)}.rs"
        path = ctx.models_dir / filename
        if not path.exists():
            raise RuntimeError(
                f"{NAME}: {filename} (schema {schema}) does not exist, so the version-added "
                f"property {wire_name!r} cannot be checked for older-server tolerance."
            )
        text = path.read_text()
        match = _field_re(wire_name).search(text)
        if match is None:
            raise RuntimeError(
                f"{NAME}: no serde field renamed {wire_name!r} in {filename}; the "
                f"version-added property of {schema} cannot be checked."
            )
        if not match.group("ty").startswith("Option<"):
            raise RuntimeError(
                f"{NAME}: {schema}.{wire_name} is version-added but generated as "
                f"{match.group('ty')!r}; it must be Option<T> so older servers that omit "
                f"it still deserialize (see scripts/version_added.py)."
            )
        args = match.group("args")
        if re.search(r"\bdefault\b", args):
            continue
        start = match.start("args")
        text = text[:start] + "default, " + text[start:]
        path.write_text(text)
        changed += 1
    ctx.log(NAME, f"checked {len(fields)} version-added response fields ({changed} given serde(default))")
