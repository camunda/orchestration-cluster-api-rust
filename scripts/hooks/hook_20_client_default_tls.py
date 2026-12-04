"""Hook 20 — make rustls (aws-lc-rs, post-quantum preferred) the generated crate's default TLS.

openapi-generator's reqwest template declares ``default = ["native-tls"]``. The SDK makes
rustls the default so the hybrid post-quantum key exchange X25519MLKEM768 is negotiated on
every platform (issue #250); the client crate is published too, so it gets the same
default. reqwest's ``rustls`` feature leaves rustls' ``prefer-post-quantum`` off (X25519
would then be preferred), so the client's ``rustls`` feature also enables an otherwise
unused optional ``rustls`` dependency that turns it on. ``native-tls`` stays an opt-in.

Fails the run if the generated ``[features]`` block has an unexpected shape.
"""

from __future__ import annotations

import re

from .common import Context

NUMBER = 20
NAME = "client-default-tls"

RUSTLS_DEP = (
    'rustls = { version = "0.23", default-features = false, '
    'features = ["aws_lc_rs", "prefer-post-quantum"], optional = true }'
)
RUSTLS_FEATURE = 'rustls = ["reqwest/rustls", "dep:rustls"]'


def transform(text: str) -> str:
    if re.search(r"^rustls\s*=\s*\{", text, re.MULTILINE) is None:
        text, n = re.subn(r"(\[dependencies\]\n)", rf"\1{RUSTLS_DEP}\n", text, count=1)
        if n != 1:
            raise SystemExit(f"[{NAME}] no [dependencies] section in client/Cargo.toml")
    for old, new in (
        ('default = ["native-tls"]', 'default = ["rustls"]'),
        ('rustls = ["reqwest/rustls"]', RUSTLS_FEATURE),
    ):
        if new in text:
            continue
        if old not in text:
            raise SystemExit(f"[{NAME}] unexpected client/Cargo.toml features: missing {old!r}")
        text = text.replace(old, new, 1)
    return text


def run(ctx: Context) -> None:
    cargo = ctx.client_dir / "Cargo.toml"
    before = cargo.read_text()
    after = transform(before)
    if after != before:
        cargo.write_text(after)
        ctx.log(NAME, "made rustls (prefer-post-quantum) the default TLS feature")
