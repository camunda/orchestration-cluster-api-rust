"""Hook 23 — document ``uniqueItems`` arrays as ``Vec<T>``, matching the models.

openapi-generator's Rust *doc* template renders ``uniqueItems: true`` array
properties as ``HashSet<T>``, while its *model* template emits ``Vec<T>``. The
generated ``client/docs/*.md`` therefore documents a type the code never uses.
Rewrite ``HashSet<`` to ``Vec<`` in the docs. Fails the run if a model ever
starts using ``HashSet`` (the docs would then be right and this hook wrong).
"""

from __future__ import annotations

import re

from .common import Context

NUMBER = 23
NAME = "docs-unique-items-vec"

_HASHSET = re.compile(r"\bHashSet<")


def run(ctx: Context) -> None:
    if ctx.models_dir.is_dir():
        for model in sorted(ctx.models_dir.glob("*.rs")):
            if "HashSet" in model.read_text(encoding="utf-8"):
                raise RuntimeError(
                    f"[{NAME}] {model} uses HashSet; the docs rewrite to Vec<T> would be wrong"
                )
    docs_dir = ctx.client_dir / "docs"
    if not docs_dir.is_dir():
        return
    changed = 0
    for doc in sorted(docs_dir.glob("*.md")):
        text = doc.read_text(encoding="utf-8")
        new = _HASHSET.sub("Vec<", text)
        if new != text:
            doc.write_text(new, encoding="utf-8")
            changed += 1
    if changed:
        ctx.log(NAME, f"rewrote HashSet<T> to Vec<T> in {changed} doc file(s)")
