#!/usr/bin/env bash
#
# generate.sh — Regenerate the low-level client crate from the bundled OpenAPI spec.
#
# Pipeline:
#   1. (optional) bundle:spec  — fetch + bundle upstream spec via camunda-schema-bundler
#   2. preprocess               — derive the generator input from the bundle (x-clearable
#                                  date-times → nullable date-times); see scripts/preprocess.py
#   3. openapi-generator         — generate the `client/` crate (reqwest + serde, async)
#   4. postprocess              — run the numbered hooks: Domain Type System, semantic
#                                  field types, known openapi-generator output fixes, and
#                                  the flat full-surface ergonomic facade
#
# Usage:
#   ./scripts/generate.sh              # generate from the existing bundled spec
#   ./scripts/generate.sh --bundle     # re-bundle the upstream spec first (ref: $SPEC_REF, default main)
#   ./scripts/generate.sh --bundle-only # re-bundle and stop, for callers without Java
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SPEC_REF_DEFAULT="main"
SPEC_REF="${SPEC_REF:-$SPEC_REF_DEFAULT}"
# Exact camunda-schema-bundler version. Pinned (not a range) so re-bundling the same
# SPEC_REF gives the same output on different days; a new bundler release reaches the
# committed spec only when this pin is bumped deliberately (then the Spec sync PR
# regenerates). Override for a one-off trial with SCHEMA_BUNDLER_VERSION=x.y.z.
SCHEMA_BUNDLER_VERSION="${SCHEMA_BUNDLER_VERSION:-2.8.0}"
BUNDLED_SPEC="external-spec/bundled/rest-api.bundle.json"
BUNDLED_META="external-spec/bundled/spec-metadata.json"
# Derived, gitignored generator input (openapi-generator-config.yaml `inputSpec`).
GENERATOR_SPEC="external-spec/generator/rest-api.json"

if [[ "${1:-}" == "--bundle" || "${1:-}" == "--bundle-only" ]]; then
  echo "==> Bundling upstream spec (ref: ${SPEC_REF}) via camunda-schema-bundler@${SCHEMA_BUNDLER_VERSION}..."
  # Without --deref-path-local, shared error responses stay as #/paths refs and
  # openapi-generator emits empty error variants instead of ProblemDetail.
  npx --yes "camunda-schema-bundler@${SCHEMA_BUNDLER_VERSION}" --ref "$SPEC_REF" --deref-path-local \
    --output-spec "$BUNDLED_SPEC" \
    --output-metadata "$BUNDLED_META"
fi

# openapi-generator is a Java tool; --bundle-only exists so environments without a
# JDK (the agent workflows) can still refresh the spec a coverage check reads.
if [[ "${1:-}" == "--bundle-only" ]]; then
  echo "==> Bundled spec written to $BUNDLED_SPEC (stopping before codegen)."
  exit 0
fi

echo "==> Preparing the generator input spec..."
python3 scripts/preprocess.py --spec "$BUNDLED_SPEC" --out "$GENERATOR_SPEC"

echo "==> Generating Rust client crate with openapi-generator..."
npx --yes @openapitools/openapi-generator-cli generate \
  -c openapi-generator-config.yaml

echo "==> Post-processing: Domain Type System + semantic fields + generator fixups..."
python3 scripts/postprocess.py \
  --client-dir client \
  --spec "$BUNDLED_SPEC" \
  --metadata "$BUNDLED_META"

# --all: hooks also emit src/runtime/*_generated.rs into the root crate.
echo "==> Formatting generated sources..."
cargo fmt --all

echo "==> Done. Verifying it builds..."
( cd client && cargo build )
echo "==> Client crate generated and builds cleanly."
