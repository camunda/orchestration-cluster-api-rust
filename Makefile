.PHONY: help bundle bundle-spec generate build test test-live lint fmt fmt-check clean vendor examples sync-readme sync-readme-check check publish-dry-run docs-json docs-md test-docs print-docs-toolchain api-compat test-api-compat conformance-behaviour

SPEC_REF ?= main

# Toolchain used ONLY for rustdoc JSON output, which is nightly-gated. This is
# deliberately separate from rust-toolchain.toml (which pins the stable channel
# used for build/test/lint). rustdoc JSON is an unstable format: its
# `format_version` must stay in the SUPPORTED_FORMAT_VERSIONS set declared in
# scripts/generate-docusaurus-md.py, so pin an exact nightly here.
DOCS_TOOLCHAIN ?= nightly-2026-08-03

help:
	@echo "Camunda Orchestration Cluster API — Rust SDK"
	@echo ""
	@echo "Targets:"
	@echo "  make bundle      Re-bundle the upstream OpenAPI spec (ref: $(SPEC_REF)) via camunda-schema-bundler"
	@echo "  make bundle-spec Re-bundle the spec only, skipping codegen (no JDK required)"
	@echo "  make generate    Regenerate the client crate from the bundled spec + run domain-type post-processing"
	@echo "  make vendor DEST=<dir>  Export a self-contained SDK copy for vendoring into a downstream repo"
	@echo "  make build       Build the whole workspace"
	@echo "  make test        Run all tests (unit + doctests)"
	@echo "  make test-live   Run the live-cluster tests (needs a running cluster)"
	@echo "  make examples    Type-check the example programs (incl. README snippet sources)"
	@echo "  make lint        Run clippy"
	@echo "  make fmt         Format all crates"
	@echo "  make fmt-check   Check formatting"
	@echo "  make sync-readme        Inject example snippets into README.md"
	@echo "  make sync-readme-check  Verify README snippets are in sync (CI mode)"
	@echo "  make docs-json   Emit rustdoc JSON for both crates (nightly: $(DOCS_TOOLCHAIN))"
	@echo "  make docs-md     Generate the Docusaurus markdown under docs-md/"
	@echo "  make test-docs   Unit-test the docs generator (no toolchain required)"
	@echo "  make api-compat  Check the public API against the newest published release of this major"
	@echo "  make test-api-compat  Test the API compatibility checker on synthetic crates"
	@echo "  make conformance-behaviour  Run the cross-SDK conformance behaviour phase (needs gh, node)"
	@echo "  make check       Run the full CI gate (build, test, examples, lint, fmt, README sync)"
	@echo "  make publish-dry-run  Package + verify both crates for crates.io without uploading"
	@echo "  make clean       Remove build artifacts"

# Re-bundle the upstream spec AND regenerate.
bundle:
	./scripts/generate.sh --bundle

# Refresh the bundled spec without regenerating. openapi-generator needs a JDK;
# this target is what environments without one (the agent workflows) use to make
# the coverage check read an up-to-date spec.
bundle-spec:
	./scripts/generate.sh --bundle-only

# Regenerate from the already-bundled spec (no network fetch).
generate:
	./scripts/generate.sh

# Export a self-contained copy of the SDK for vendoring into a downstream repo.
# Usage: make vendor DEST=../some-repo/path/to/camunda-orchestration-sdk
vendor:
	./scripts/vendor.sh "$(DEST)"

build:
	cargo build --workspace

test:
	cargo test --workspace

# Live-cluster tests are #[ignore]d so `make test` stays hermetic. They need a running,
# unauthenticated cluster at CAMUNDA_REST_ADDRESS (default http://localhost:8080).
test-live:
	cargo test --test 'live_*' -- --ignored

# Type-check the example programs. The README snippets are injected from these files
# (examples/readme.rs), so a green build guarantees the README cannot drift from the API.
examples:
	cargo build --examples

lint:
	cargo clippy --workspace --all-targets

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

# Inject region-tagged snippets from examples/*.rs into README.md.
sync-readme:
	python3 scripts/sync-readme-snippets.py

# CI mode: fail if README.md is out of sync with the example snippets, or if any
# rust code block in the README is not backed by a compilable example.
sync-readme-check:
	python3 scripts/sync-readme-snippets.py --check

# Emit the pinned rustdoc nightly so CI can install it without duplicating the value.
print-docs-toolchain:
	@echo $(DOCS_TOOLCHAIN)

# Emit rustdoc JSON for both workspace crates. Requires the pinned nightly:
#   rustup toolchain install $(DOCS_TOOLCHAIN)
docs-json:
	cargo +$(DOCS_TOOLCHAIN) rustdoc -p camunda-orchestration-sdk --lib -- \
		-Z unstable-options --output-format json
	cargo +$(DOCS_TOOLCHAIN) rustdoc -p camunda-orchestration-api-client --lib -- \
		-Z unstable-options --output-format json

# Unit tests for the docs generator. Pure-Python and fixture-driven: no rustdoc
# JSON, no nightly toolchain, no cargo. Runs in milliseconds, so it gates every
# push and fails before the expensive `docs-md` generation is attempted.
test-docs:
	python3 -m unittest discover -s scripts -t . -p 'test_*.py'

# Generate the Docusaurus markdown consumed by camunda-docs. The output is gitignored:
# the sync-rust-sdk-docs workflow in camunda/camunda-docs regenerates it and opens a PR
# against the docs site.
docs-md: docs-json
	python3 scripts/generate-docusaurus-md.py --validate-links

# Fail if the public API breaks code compiled against the newest published release of
# the SDK's major (BASELINE_MAJOR=N to pick another). Needs the pinned
# cargo-semver-checks and $(DOCS_TOOLCHAIN); see scripts/install-api-compat-tools.sh.
api-compat:
	python3 scripts/api_compat.py $(if $(BASELINE_MAJOR),--baseline-major $(BASELINE_MAJOR))

# End-to-end checker tests: one synthetic crate pair per break class.
test-api-compat:
	API_COMPAT_E2E=1 python3 -m unittest scripts/test_api_compat.py

# Cross-SDK conformance behaviour phase against the real Ada contract traces.
conformance-behaviour:
	./scripts/conformance-behaviour.sh

# Full local CI gate.
check: build test test-docs examples lint fmt-check sync-readme-check

# Package + verify both workspace crates for crates.io without uploading. Mirrors
# what the release workflow runs; publishes client first then the SDK, resolving
# the path dependency against a temp registry.
publish-dry-run:
	cargo publish --workspace --locked --dry-run

clean:
	cargo clean
