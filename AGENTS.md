# AGENTS.md

> This repo follows the central Camunda AGENTS guidelines:
> https://raw.githubusercontent.com/camunda/.github/refs/heads/main/AGENTS.md
> The instructions below extend those and take precedence on conflict.

## Role & boundary

This repo produces the **Rust SDK** for the Camunda 8 Orchestration Cluster REST API. It is a
sibling of the JS / Python / C# SDKs and follows the same pattern: a generated low-level
client wrapped by a hand-written ergonomic runtime. Target API version: **8.10** (`stable/10`).

Upstream dependencies — fix at the source when they misbehave, not by working around them here:

- [`camunda-schema-bundler`](https://github.com/camunda/camunda-schema-bundler) — fetches and
  bundles the upstream OpenAPI spec.
- [`@openapitools/openapi-generator-cli`](https://github.com/OpenAPITools/openapi-generator) —
  generates `client/` (the `rust` generator, reqwest + serde, async).
- [`camunda/camunda`](https://github.com/camunda/camunda) — source of the OpenAPI spec.

## Path map

| Path | Ownership and intent |
| --- | --- |
| `src/runtime/` | Hand-written runtime. Modules: `config` (env resolution), `auth` (OAuth/Basic/None + disk token cache), `errors`, `client` (curated facade), `facade_generated` (**generated** full-surface facade — never hand-edit), `job_worker` (workers + lifecycle), `backpressure`, `retry` (transient HTTP retry), `eventual` (consistency polling), `tls` (mTLS), `logging` (tracing). Primary edit surface. |
| `src/lib.rs` | Public crate surface and re-exports. |
| `client/` | **Generated.** Produced by `make generate`. Never hand-edit. |
| `scripts/generate.sh` | Pipeline orchestrator: bundle → generate → post-process → build. |
| `scripts/postprocess.py` | Orchestrates the numbered post-processing hooks (`scripts/hooks/`). |
| `scripts/hooks/` | Numbered hooks: `01` Domain Type System, `02` semantic field types, `03` module-path/`Object` fixes, `04` regex dep, `05` lint silencing, `06` cleanup, `07` full-surface SDK facade. Primary edit surface for fixing generated output. |
| `openapi-generator-config.yaml` | openapi-generator configuration. |
| `external-spec/bundled/` | Bundled spec (`rest-api.bundle.json`) + `spec-metadata.json`. Generator inputs. |
| `external-spec/upstream/` | Transient sparse clone of upstream. **Never commit** (gitignored). |
| `examples/` | Runnable examples. `readme.rs` hosts the region-tagged snippets injected into `README.md` (compiled by `make examples`). |
| `scripts/sync-readme-snippets.py` | Injects `examples/*.rs` region snippets into `README.md`; `--check` is the CI gate. |

## The Camunda Domain Type System (important)

The spec marks identifier schemas with `x-semantic-type` (`JobKey`, `ProcessInstanceKey`, …)
and defines `*ExactMatch` filter wrappers as `allOf: [<key>]`. `openapi-generator` handles
these **incorrectly** — it emits broken empty structs (`pub struct ScopeKey {}`) or drops the
model entirely, leaving dangling `models::JobKey` references.

`scripts/hooks/hook_01_domain_type_system.py` replaces them all with validated nominal
newtypes (`#[serde(transparent)] pub struct JobKey(String)`) carrying `try_new` /
`assume_exists` / `is_valid` and the `CamundaKey` trait. The generator also collapses plain
`type: string` semantic scalars (`ProcessDefinitionId`, `ElementId`, `TenantId`, …) to bare
`String` in field positions; `hook_02_semantic_field_types.py` rewrites those struct fields
and their `new()` params back to the generated newtypes. If you change how keys are
represented, change it there.

## Generation pipeline

```bash
make generate    # regenerate from the committed spec bundle (what CI and releases do)
make bundle      # refresh the bundle from upstream (ref: $SPEC_REF, default stable/8.10) + regenerate
```

CI and releases never fetch the spec: they generate from the committed
`external-spec/bundled/`. Upstream changes reach `main` and `stable/*` only through the
**Spec sync** PR (`.github/workflows/spec-sync.yml` on `main`, branch `spec-sync/<branch>`), which
runs `spec-refresh-commands` from `.github/sdk-agent.yml` (`make bundle-spec`), then
`regenerate` from `.github/backport.yml`, and is titled with the conventional commit that
releases it (`chore(gen)`, `fix(gen)`, `feat(gen)` or `feat(gen)!`). Its follow-up agent
(`agent-pr-followup-spec-sync.yml` on `main`) adds examples for new operations on the same branch,
and `agent-auto-merge.yml` merges it when its policy allows (`chore`, `fix` and `feat` on
`main`; `chore` and `fix` on `stable/*`; never a breaking change).

`scripts/generate.sh` runs:

1. (`--bundle`) `camunda-schema-bundler --ref stable/8.10` → `external-spec/bundled/*`.
2. `openapi-generator generate -c openapi-generator-config.yaml` → `client/`.
3. `scripts/postprocess.py` — runs the numbered hooks (`scripts/hooks/`): Domain Type
   System, semantic field types, generator-bug fixes, and the full-surface facade
   (`hook_07` parses `client/src/apis/*_api.rs` and emits `src/runtime/facade_generated.rs`,
   one `CamundaClient` method per operation routed through `guarded`). It parses the
   **unformatted** generator output, so it runs before step 4's `cargo fmt`.
4. `cargo fmt --all` (the client crate and the hook-emitted `src/runtime/*_generated.rs`),
   then `cargo build` on the client crate.

The hooks are **idempotent** and fix: missing/broken semantic keys, collapsed semantic
`String` fields, doubled
`models::models::` module paths, bare `Object` placeholders, and lint noise (it prepends
`#![allow(clippy::all)] #![allow(warnings)]` to the generated `client/src/lib.rs`).

## Build / test / lint

```bash
make build         # cargo build --workspace
make test          # cargo test --workspace  (unit + doctests)
make examples      # cargo build --examples  (type-checks README snippet sources)
make lint          # cargo clippy --workspace --all-targets
make fmt           # cargo fmt --all
make sync-readme       # inject examples/*.rs region snippets into README.md
make sync-readme-check # CI gate: README in sync + every ```rust block backed by an example
make check         # full local CI gate (build, test, examples, lint, fmt-check, readme-sync)
```

CI (`.github/workflows/ci.yml`) runs the same gate (clippy with `-D warnings`) plus a
required generation-drift job that regenerates from the committed spec and fails on any diff,
so a generator or hook change must land with its regenerated output. It uploads the diff as
the `generation-drift` artifact; `make generate` (or applying that patch) and committing the
result clears it.

### README examples are compiled (no drift)

Every `rust` code block in `README.md` is injected from a region in `examples/readme.rs` by
`scripts/sync-readme-snippets.py`. Regions are delimited by `// region <Name>` /
`// endregion <Name>` and are type-checked via `make examples`. To change a documented
snippet: edit the region, run `make sync-readme`, commit both files. **Run `cargo fmt`
before `make sync-readme`** — rustfmt may reflow snippet source, which would otherwise make
the README and CI disagree.

### Ambient time is banned outside the clock adapter

`clippy.toml` bans `Instant::now`, `SystemTime::now`, `tokio::time::sleep`/`sleep_until`
and `std::thread::sleep`. Cadence must resolve through the injected `Clock`, or a test
clock controls nothing. `tokio::time::timeout` is deliberately *not* banned -- a timeout
is an I/O bound, not cadence.

The handful of legitimate uses carry a narrow `#[allow(clippy::disallowed_methods)]` on
the specific statement or impl block, never a module-level allow, so new ambient-time
calls in those same files are still caught. If you need a new exception, scope it the
same way and say why.

### Always-green policy

The **hand-written** crate (`src/`) must be warning- and clippy-clean. Generated lint noise in
`client/` is suppressed at the crate root by the post-processor — do not silence lints in
`src/` to make a build pass.

## Separate generator changes from regenerated output

When a change modifies the generator (post-processor, config, scripts) **and** that change
alters `client/`, split into two commits:

1. Generator change only (scripts / config). No `client/` changes.
2. `chore(gen): regenerate client for <summary>` — the regenerated `client/` output.

This keeps cherry-picks clean and reviews readable, and preserves `git blame` on both surfaces.

## Versioning

The SDK major tracks the Camunda server minor (server 8.10 → SDK 10.x): `stable/10` is
10.x, `main` is the next line. Both crates share one version, set in `Cargo.toml`,
`client/Cargo.toml` (from `packageVersion` in `openapi-generator-config.yaml`) and the
SDK's path dependency on the client. A published version can only be yanked.

### Releases are automatic

Releases are cut by semantic-release (`.github/workflows/version.yml`, `release.config.cjs`
on top of the shared base config in `@camunda8/sdk-infra`) from the Conventional Commits
merged to a release branch:

- `stable/N` releases `N.x.y`: `fix`/`perf`/`revert` -> patch, `feat` -> minor.
- `main` releases prereleases of the next line, `<N+1>.0.0-alpha.M`.

`scripts/verify-release-major.sh` refuses any other version, so a breaking change (`feat!:`)
on `stable/N` stops the release instead of bumping the major.

Releases are tag-only (camunda/sdk-infra#157): semantic-release commits nothing. It pushes
the `vX.Y.Z` tag on the commit `version.yml` tested and creates the GitHub Release; if the
branch moved on during the run, it stands down and the newer push's run releases. The
committed manifests therefore keep an older version, and `CHANGELOG.md` is frozen (release
notes are on GitHub Releases). The tag triggers `release.yml`, which stamps the tag's
version into its workspace with `scripts/set-release-version.sh` (both crates, the client
path dependency, `packageVersion`, `client/README.md` and `Cargo.lock`) and publishes to
crates.io with `--allow-dirty`. **Never bump versions or push `v*` tags by hand.**

The workflow runs as the `camunda-sdk-automation` app, so that its tag push triggers
`release.yml`, and reads the repo variable `CAMUNDA_SDK_CURRENT_STABLE_MAJOR` (the newest `stable/N`).
When a new line is branched, update the variable and seed `main` with a
`v<N+1>.0.0-alpha.0` tag on a commit made **after** the branch point, with the git note
`refs/notes/semantic-release-v<N+1>.0.0-alpha.0` = `{"channels":["alpha"]}`. Without a
main-only tag, the stable branch's version range is empty and its releases fail.
`release.yml` ignores `*.0.0-alpha.0` tags, so the seed is never published.

Preview the next release locally with
`GITHUB_REF_NAME=<branch> CAMUNDA_SDK_CURRENT_STABLE_MAJOR=<N> npx semantic-release --dry-run --no-ci`
(needs a token that can read the repo in `GITHUB_TOKEN`).

### API compatibility on stable branches

`stable/N` regenerates from upstream `stable/8.x`, so spec drift can break the public API
of an `N.x` patch. The `API compatibility` check (`.github/workflows/api-compat.yml`) runs
on every PR to `stable/**` and compares it with its base branch, so a PR answers only for
its own changes. Once an `N.x` release exists, `release.yml` compares the version it is
about to publish with the newest non-yanked, non-prerelease `N.x.y` on crates.io. Both check
both crates (the client is public through `client`, `apis` and `models`) using
`scripts/api_compat.py`: pinned cargo-semver-checks plus a rustdoc JSON diff of every
public field/variant/fn/method signature, compared as written, which catches `T` ->
`Option<T>` (cargo-semver-checks does not). An equivalent respelling, such as a renamed
generic, is reported too. Run it locally with `make api-compat`; test the checker with
`make test-api-compat`.

A break is fixed by making the change compatible. If it is intended, a maintainer adds the
`api-break-approved` label to the PR. The release gate (`scripts/api-compat-release-gate.sh`)
accepts the label only on a PR merged into the release line since the baseline, and only
for the API as of that PR's merge: a break added afterwards needs its own approval (or a
`workflow_dispatch` run with `api_break_approved: true`).

## Commit messages

Conventional Commits. Use `fix` only for user-facing bug fixes (triggers a release); use
`chore` for review-comment fix-ups and regeneration commits.

PRs are squash-merged with the PR title as the commit header, so the PR title decides the
release; `pr-checks.yml` lints it. Mark a breaking change with `!` before the colon
(`feat!:`, `feat(api)!:`) and explain it in the body: it releases a new major and needs the
`breaking-change-approved` label. A `BREAKING CHANGE:` footer no longer counts, and the
breaking-change guard rejects it.
