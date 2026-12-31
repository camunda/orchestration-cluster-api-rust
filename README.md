# Camunda Orchestration Cluster API — Rust SDK (Technical Preview)

[![crates.io](https://img.shields.io/crates/v/camunda-orchestration-sdk.svg)](https://crates.io/crates/camunda-orchestration-sdk)
[![docs.rs](https://img.shields.io/docsrs/camunda-orchestration-sdk)](https://docs.rs/camunda-orchestration-sdk)
[![license](https://img.shields.io/crates/l/camunda-orchestration-sdk.svg)](LICENSE)

Ergonomic Rust SDK for the [Camunda 8 Orchestration Cluster REST API](https://docs.camunda.io/docs/apis-tools/orchestration-cluster-api-rest/orchestration-cluster-api-rest-overview/).

This SDK follows the same architecture as the official
[JavaScript](https://github.com/camunda/orchestration-cluster-api-js),
[Python](https://github.com/camunda/orchestration-cluster-api-python), and
[C#](https://github.com/camunda/orchestration-cluster-api-csharp) SDKs:

- A **generated low-level client** (`camunda-orchestration-api-client`) produced from the
  upstream OpenAPI spec (sourced and bundled with
  [`camunda-schema-bundler`](https://github.com/camunda/camunda-schema-bundler)).
- A **hand-written runtime** (`camunda-orchestration-sdk`) on top: environment-driven
  configuration, authentication, typed errors, and **job workers**.
- The **Camunda Domain Type System**: semantic keys such as `JobKey` and
  `ProcessInstanceKey` are nominal newtypes with validation, not bare strings.

Target API version: **8.11** (`main`).

## Support status

This is a **Technical Preview** of the Rust client for the Camunda 8 Orchestration Cluster
API, provided for evaluation and feedback. It gives you a stable foundation to build on
now, with a clear path to full support: we do not intend to make breaking changes to the
application integration surface, but we do not guarantee that we will not. The SDK will
become fully supported with an SLA in a future release.

We don't anticipate major changes — and
[your feedback](https://github.com/camunda/orchestration-cluster-api-rust/issues) is what
helps close that gap.

> As a Technical Preview, the API surface may still evolve before it is declared fully
> supported. Pin a specific version if you need stability.

<!-- docs:cut:start -->

## Workspace layout

```
.
├── Cargo.toml                       # workspace + `camunda-orchestration-sdk` crate
├── src/                             # hand-written runtime (NEVER generated)
│   ├── lib.rs
│   └── runtime/{config,auth,errors,client,job_worker}.rs
├── client/                          # GENERATED low-level crate — never hand-edit
│   ├── src/apis/                    #   one module per API tag (reqwest, async)
│   └── src/models/                  #   request/response models + camunda_keys.rs (domain types)
├── external-spec/bundled/           # bundled OpenAPI spec + metadata (generator input)
├── scripts/
│   ├── generate.sh                  # bundle → preprocess → openapi-generator → post-process → build
│   ├── preprocess.py                # derives the generator input spec from the bundle
│   ├── postprocess.py               # orchestrates the numbered post-processing hooks
│   └── hooks/                       # numbered hooks: Domain Type System, semantic fields, fixups
├── openapi-generator-config.yaml
├── examples/
└── Makefile
```

<!-- docs:cut:end -->

## Installation

Add the SDK from crates.io:

```bash
cargo add camunda-orchestration-sdk
cargo add tokio --features full
```

Or add it to `Cargo.toml` directly:

```toml
[dependencies]
camunda-orchestration-sdk = "11"
tokio = { version = "1", features = ["full"] }
```

The async API requires a Tokio runtime. The low-level generated client is also
published as [`camunda-orchestration-api-client`](https://crates.io/crates/camunda-orchestration-api-client),
but most users only need the `camunda-orchestration-sdk` facade.

## TLS backends and post-quantum TLS

The SDK talks HTTPS through `reqwest`. The TLS backend is a crate feature:

| Feature | Backend | Post-quantum key exchange |
| --- | --- | --- |
| `rustls` (**default**) | rustls 0.23 with the aws-lc-rs crypto provider | Yes, on every platform: X25519MLKEM768 is offered and preferred. |
| `native-tls` (opt-in) | The platform library: OpenSSL (Linux), Secure Transport (macOS), SChannel (Windows) | Not guaranteed: depends on the platform library (see below). |

To use the platform TLS library instead:

```toml
[dependencies]
camunda-orchestration-sdk = { version = "11", default-features = false, features = ["native-tls"] }
```

### Post-quantum TLS

With the default `rustls` feature the client offers the hybrid key exchange
**X25519MLKEM768** (X25519 combined with ML-KEM-768) first, falling back to the classical
groups of the aws-lc-rs provider's defaults when the server does not support it. Nothing needs to be configured: the
server picks the hybrid group if it supports it. Building the default feature needs a C
compiler and CMake for aws-lc-sys (prebuilt NASM is used on Windows).

With `native-tls`, the hybrid is negotiated only if the platform library supports it and
enables it by default — for example OpenSSL 3.5 or later on Linux. Older OpenSSL, Secure
Transport and SChannel negotiate classical key exchange only.
The SDK gives **no post-quantum, curve or key-exchange guarantees** with `native-tls`:
what is negotiated is entirely the platform library's choice.

### Certificate and key guidance (CNSA 1.0)

For mTLS client keys (`CAMUNDA_MTLS_CERT` / `CAMUNDA_MTLS_KEY`) and private CAs
(`CAMUNDA_MTLS_CA`), use **ECDSA P-384 or RSA-3072 and up** (CNSA 1.0). Google Chrome stops
trusting TLS chains with an ECDSA P-256 CA key from 2027-03-15, so treat P-256 as
end-of-life for new material.

This is guidance only; the SDK's behaviour does not change:

- It keeps connecting to every Camunda 8 cluster (SaaS and Self-Managed) whatever chain
  the server presents, P-256 included.
- When the client key you supply is EC P-256 or RSA under 3072 bits, the SDK logs one
  warning naming the key type, and still uses the key. It never rejects it.
- The SDK deliberately does not pin key-exchange groups, curves or cipher suites, so the
  hybrid post-quantum key exchange (X25519MLKEM768) is negotiated whenever the server
  supports it.

**How to check.** Against a server that supports ML-KEM (for example OpenSSL 3.5+:
`openssl s_server -groups X25519MLKEM768 ...`), the server's handshake log shows the
negotiated group. From the server side, rustls reports it with
`ServerConnection::negotiated_key_exchange_group()` — that is what the SDK's own test
(`tests/pq_tls.rs`) asserts. Run `cargo tree -i aws-lc-rs` in your project to confirm the
default backend is linked, and `cargo tree -i ring` to confirm it is not mixed with `ring`
(the SDK enables no `ring` feature; the `ring` entry in `Cargo.lock` comes from optional
features of `quinn-proto` and `rustls-webpki` that are not enabled).

**Your own client or TLS config can disable it.** The SDK never pins TLS versions, key
exchange groups, curves or cipher suites (a test, `tests/tls_pinning_guard.rs`, fails if
SDK code does). If you pass your own `reqwest::Client`
(`CamundaOptions::with_http_client`), its TLS settings apply instead: restricting groups or
cipher suites, using a rustls provider without ML-KEM, building with `ring`, or enabling a
rustls build without the `prefer-post-quantum` feature can silently fall back to classical
key exchange.

## Versioning

The SDK major version tracks the Camunda server minor version: use the SDK line
that matches your server.

| Camunda server        | SDK version | Branch      |
| --------------------- | ----------- | ----------- |
| 8.10                  | `10.x`      | `stable/10` |
| 8.11 (in development) | `11.x`      | `main`      |

Releases before 10.0.0 (`0.x`) predate this scheme.

### Older servers and fields added in a later version

This SDK is generated from a spec that can run ahead of the server you connect to. A
response field that the spec marks as added in a later version (for example
`processName` on `CreateProcessInstanceResult`, added in 8.11) may be missing from an
older server's response. Such fields keep their generated Rust type, but deserialize to a
default when the server omits them instead of failing the call: an empty string or
collection, zero, `false`, the spec's own `default`, or an enum's `UNSPECIFIED` /
`UNKNOWN` variant. So `result.process_name == ""` can mean either "the BPMN defines no
name" or "the server is older than 8.11 and did not send it". Each affected field's
Rustdoc says so. The defaults come from the `x-properties-added-in-version` extension in
the spec (`scripts/hooks/hook_08_version_skew_tolerance.py`).

## Quick start

<!-- snippet-source: examples/readme.rs | regions: QuickStart -->
```rust
use camunda_orchestration_sdk::CamundaClient;

// Reads CAMUNDA_REST_ADDRESS, CAMUNDA_AUTH_STRATEGY, CAMUNDA_CLIENT_ID, ... from the env.
let client = CamundaClient::from_env()?;

let topology = client.topology().await?;
println!("Gateway version: {}", topology.gateway_version);
```

Programmatic configuration overrides take precedence over the environment:

<!-- snippet-source: examples/readme.rs | regions: Overrides -->
```rust
use camunda_orchestration_sdk::{CamundaClient, CamundaOptions};

let client = CamundaClient::new(
    CamundaOptions::new()
        .with("CAMUNDA_REST_ADDRESS", "https://my-cluster.camunda.io")
        .with("CAMUNDA_AUTH_STRATEGY", "OAUTH")
        .with("CAMUNDA_CLIENT_ID", "my-client-id")
        .with("CAMUNDA_CLIENT_SECRET", "my-secret")
        .with(
            "CAMUNDA_OAUTH_URL",
            "https://login.cloud.camunda.io/oauth/token",
        )
        .with("CAMUNDA_TOKEN_AUDIENCE", "zeebe.camunda.io"),
)?;
```

> For a complete, runnable program see
> [`examples/topology.rs`](https://github.com/camunda/orchestration-cluster-api-rust/blob/main/examples/topology.rs).

## Authentication

The strategy is chosen by `CAMUNDA_AUTH_STRATEGY`. When it is unset, it is inferred: OAuth
credentials select `OAUTH`, otherwise a `CAMUNDA_BEARER_TOKEN` alone selects `BEARER`,
otherwise `NONE`.

| Strategy | Required configuration |
| --- | --- |
| `OAUTH` | `CAMUNDA_CLIENT_ID`, `CAMUNDA_CLIENT_SECRET`, `CAMUNDA_OAUTH_URL`, optional `CAMUNDA_TOKEN_AUDIENCE`, `CAMUNDA_OAUTH_SCOPE` |
| `BASIC` | `CAMUNDA_BASIC_AUTH_USERNAME`, `CAMUNDA_BASIC_AUTH_PASSWORD` |
| `BEARER` | `CAMUNDA_BEARER_TOKEN` (a static token; never refreshed) |
| `NONE`  | — (local development) |

OAuth uses the client-credentials grant. Tokens are cached in memory and refreshed shortly
before expiry.

`BEARER` sends `Authorization: Bearer <CAMUNDA_BEARER_TOKEN>` on every request: all REST
operations, the `/v2/topology` capability probe and the Falcon WebSocket upgrade. Selecting
it without a token fails client construction. The token is redacted from `Debug` output.

### Connecting to a remote Nano (>= 0.16.0)

Nano 0.16.0 listens on loopback only by default. To bind to another address the server
needs `NANOBPM_API_TOKEN`, and every non-loopback request must then carry that token as a
bearer token. The server rejects tokens shorter than 32 characters, so generate a random
one, start the server with it, and give the SDK the same value:

```sh
TOKEN=$(openssl rand -hex 32)   # 64 characters; share it with the client securely
# server
export NANOBPM_API_TOKEN="$TOKEN"   # then start the Nano server, bound beyond loopback
# client
export CAMUNDA_REST_ADDRESS=http://nano.internal:8080
export CAMUNDA_AUTH_STRATEGY=BEARER   # optional: inferred from the token alone
export CAMUNDA_BEARER_TOKEN="$TOKEN"
```

<!-- snippet-source: examples/readme.rs | regions: RemoteNano -->
```rust
use camunda_orchestration_sdk::{CamundaClient, CamundaOptions};

// The same value the server was started with as NANOBPM_API_TOKEN.
let token = std::env::var("CAMUNDA_BEARER_TOKEN")?;
let client = CamundaClient::new(
    CamundaOptions::new()
        .with("CAMUNDA_REST_ADDRESS", "http://nano.internal:8080")
        .with("CAMUNDA_AUTH_STRATEGY", "BEARER")
        .with("CAMUNDA_BEARER_TOKEN", token),
)?;
```

If you pass your own HTTP client with `CamundaOptions::with_http_client`, operations that
the API marks unauthenticated (such as `/status`) are sent without the token; add it as a
default header on that client.

## Configuration reference

| Variable | Purpose |
| --- | --- |
| `CAMUNDA_REST_ADDRESS` | Base cluster address. `/v2` is appended automatically. |
| `CAMUNDA_REST_ADDRESS_EXACT` | When truthy (`true`/`1`/`yes`/`on`), use `CAMUNDA_REST_ADDRESS` as-is — no `/v2` suffix appended (only trailing slashes are trimmed). For gateway/reverse-proxy setups. |
| `ZEEBE_REST_ADDRESS` | Alias for `CAMUNDA_REST_ADDRESS`. |
| `CAMUNDA_AUTH_STRATEGY` | `OAUTH` \| `BASIC` \| `BEARER` \| `NONE`. |
| `CAMUNDA_CLIENT_ID` / `CAMUNDA_CLIENT_SECRET` | OAuth client credentials. |
| `CAMUNDA_OAUTH_URL` | OAuth token endpoint. |
| `CAMUNDA_TOKEN_AUDIENCE` | OAuth `audience` parameter. |
| `CAMUNDA_OAUTH_SCOPE` | OAuth `scope` parameter. |
| `CAMUNDA_BASIC_AUTH_USERNAME` / `CAMUNDA_BASIC_AUTH_PASSWORD` | Basic-auth credentials. |
| `CAMUNDA_BEARER_TOKEN` | Static bearer token for the `BEARER` strategy (e.g. a Nano server's `NANOBPM_API_TOKEN`). Secret: redacted in `Debug` output. |
| `CAMUNDA_DEFAULT_TENANT_ID` | Default tenant id (alias `CAMUNDA_TENANT_ID`). Injected into deploys, instance creation, messages, signals, decisions, and worker activation when none is set. |
| `CAMUNDA_SDK_BACKPRESSURE_PROFILE` | Adaptive backpressure profile: `BALANCED` (default, adaptive gating) or `LEGACY` (observe-only, no gating). |
| `CAMUNDA_OAUTH_CACHE_DIR` | Directory for the cross-process OAuth token cache. Unset disables disk caching (in-memory only). |
| `CAMUNDA_SDK_LOG_LEVEL` | SDK log level for `CamundaClient::init_logging`: `OFF` \| `ERROR` \| `WARN` \| `INFO` (default) \| `DEBUG` \| `TRACE`. |
| `CAMUNDA_SDK_EVENTUAL_POLL_DEFAULT_MS` | Default timeout for `CamundaClient::eventual` consistency polling (default `10000`). |
| `CAMUNDA_SDK_HTTP_RETRY_MAX_ATTEMPTS` | Max attempts for transient-error retry of initiating operations (default `3`; `1` disables retry). |
| `CAMUNDA_SDK_INITIATION_RETRY_BACKPRESSURE` | `on`/`true` retries initiating calls (`create_process_instance`, `deploy_resources` / `create_deployment`, `publish_message`, `broadcast_signal`) on `429`/`503` with the `CAMUNDA_SDK_HTTP_RETRY_*` backoff and budget; default `false`: sent once, fail with `CamundaError::ServerBackpressure`. |
| `CAMUNDA_SDK_RETRY_UNKNOWN_OUTCOME` | `true` resends non-idempotent calls (`create_process_instance`) after an unknown outcome (500/502/504, reset after send); default `false`: fail with `CamundaError::OutcomeUnknown`. |
| `CAMUNDA_SDK_INITIATION_MAX_IN_FLIGHT` | Client-side cap on initiating calls in flight at once (default `0`: no cap; a negative or malformed value is `0`). |
| `CAMUNDA_SDK_INITIATION_OVERFLOW` | At the cap: `FAIL_FAST` (default; fail at once with `CamundaError::Backpressure`) or `BLOCK` (wait for a slot, up to `CAMUNDA_SDK_INITIATION_MAX_WAIT_MS`). |
| `CAMUNDA_SDK_INITIATION_MAX_WAIT_MS` | How long a `BLOCK` call waits for a slot (default `0`). |
| `CAMUNDA_SDK_HTTP_RETRY_BASE_DELAY_MS` / `CAMUNDA_SDK_HTTP_RETRY_MAX_DELAY_MS` | Full-jitter backoff bounds for HTTP retry (defaults `100` / `2000`). |
| `CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT` | Most REST calls a client puts on the wire at once (default `256`, `1`–`10000`). The connection pool is sized from it: one kept-alive HTTP/1.1 connection per call, at most this many. See [HTTP transport pool](#http-transport-pool). |
| `CAMUNDA_SDK_HTTP_POOL_OVERFLOW` | What a call does when the cap is reached: `block` (default) waits for room, `fail-fast` fails at once with `CamundaError::Backpressure`. |
| `CAMUNDA_SDK_HTTP_POOL_MAX_WAIT_MS` | How long a `block` call waits for room before it fails with `CamundaError::Backpressure` (default `30000`, at most `600000`). |
| `CAMUNDA_MTLS_CERT` / `CAMUNDA_MTLS_CERT_PATH` | Client certificate (inline PEM or file path) for mutual TLS. |
| `CAMUNDA_MTLS_KEY` / `CAMUNDA_MTLS_KEY_PATH` | Client private key (inline PEM or file path) for mutual TLS. |
| `CAMUNDA_MTLS_CA` / `CAMUNDA_MTLS_CA_PATH` | Additional CA root (inline PEM or file path) to trust. |
| `CAMUNDA_MTLS_KEY_PASSPHRASE` | Passphrase for an encrypted client key (not supported by either TLS backend yet; errors clearly if set). |
| `CAMUNDA_WORKER_NAME` | Default worker name for `CamundaClient::worker_config`. |
| `CAMUNDA_WORKER_MAX_CONCURRENT_JOBS` | Default max concurrent jobs per worker (default `32`). |
| `CAMUNDA_WORKER_TIMEOUT` / `CAMUNDA_WORKER_REQUEST_TIMEOUT` | Default job-activation and long-poll timeouts (ms). |
| `CAMUNDA_WORKER_STARTUP_JITTER_MAX_SECONDS` | Max random startup delay before a worker's first poll, to spread activation stampedes. |
| `CAMUNDA_JOB_COMMAND_RETRY_UNFENCED` | `off` (default) \| `within-lease`: whether an unfenced `failJob` / `throwError` is retried after an unknown outcome. See [Job-command retry](#job-command-retry). |
| `CAMUNDA_JOB_COMMAND_RETRY_LEASE_MARGIN_MS` | With `within-lease`, stop retrying this long before the job's deadline (default `2000`). |

## HTTP transport pool

Every REST call the SDK makes is admitted through one transport pool per client (shared by
its clones; keep one client per process). At most `CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT` calls
are on the wire at once, so no call waits unseen in the HTTP library's own queue. A call
over the cap waits for room (`block`, up to `CAMUNDA_SDK_HTTP_POOL_MAX_WAIT_MS`) or fails at
once (`fail-fast`), with `CamundaError::Backpressure` either way.

The connection pool is sized from the same cap, never from a library default. Connections
are kept alive and reused: a new one is opened only when every open connection is busy, and
one that replaces a lost connection counts as a reconnect. A call that finds no idle
connection without being granted a new one waits for a connection returning to the pool
(no timer); a granted connect keeps its slot until it finishes. Idle sockets are bounded by
the HTTP library's idle pool (`pool_max_idle_per_host` = the cap): reqwest does not report
when a kept-alive socket closes, so the SDK does not count idle sockets exactly. Each call's `queued_ms`
(admission to the wire) and `server_ms` (wire to response) are logged at `debug`.
`CamundaClient::transport_pool_stats()` returns the cap, calls and connections in use,
reconnects and the last call's timing.

A streaming download (`get_document`, `get_resource_content_binary`) stays admitted until
its body is read to the end or the `reqwest::Response` is dropped, because the body still
occupies its connection. `answer_probe` is admitted through a second, small pool (4 calls
and connections) so an answer always progresses while pending `create_probe` calls fill
the main pool, also at a cap of 1. A `create_process_instance` that awaits completion is
admitted through a third pool, sized like the main one, so it never fills the pool its
workers activate and complete jobs through. The client's total socket limit is the sum of
the three: `2 * CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT + 4` (516 by default).

The same rule is specified for every Camunda SDK (decision `transport.pool-overflow`) and
replayed here from the shared golden trace. With `CamundaOptions::with_http_client` the
calls are still admitted through the pool, but the supplied client manages its own
connections. A `Configuration` from `CamundaClient::configuration()` is not admitted.

## Backpressure

The client includes an adaptive global backpressure controller, mirroring the JS/Python
SDKs. Job activation (`activate_jobs` and the job workers' polls) passes through an
AIMD-style concurrency gate that reacts to the cluster's answers to activations (HTTP `429` /
`503` / `RESOURCE_EXHAUSTED`):

- Starts **unlimited**; on the first backpressure signal it boots to an initial permit cap
  and shrinks multiplicatively (soft ×0.70, severe ×0.50 after 3 consecutive signals) down
  to a floor of 1, with an escalating 25 ms → 2 s backoff while stuck at the floor.
- Recovers when quiet: additive growth while unhealthy, then multiplicative growth while
  healthy, returning to unlimited after a sustained-healthy period.
- **Drain operations** (`complete_job`, `fail_job`, `throw_job_error`) bypass the gate so
  in-flight work always drains, even while new load is being shed.
- **All other calls** (`create_process_instance`, `deploy_resources`, `topology`, searches, ...)
  are not gated, and their `429` / `503` answers do not move the gate. Initiating calls fail
  fast instead (see below).

Each REST job worker also holds its activations to an adaptive limit: it starts at
`max_jobs_to_activate`, shrinks by 10% (never below a quarter) each time an activation is
answered with backpressure, and grows back while activations succeed.

Set `CAMUNDA_SDK_BACKPRESSURE_PROFILE=LEGACY` to observe signals without gating. Inspect the
live state via `CamundaClient::backpressure_state`.

## Reliability & convenience features

The runtime mirrors the JS/Python/C# SDKs:

- **Transient HTTP retry** — operations retry `429`/`502`/`503`/`504` and network
  errors with full-jitter backoff (`CAMUNDA_SDK_HTTP_RETRY_*`). Drain operations are never
  retried blindly.
- **Initiating calls fail fast on backpressure** — `create_process_instance`,
  `deploy_resources` / `create_deployment`, `publish_message` and `broadcast_signal` are
  sent **once** when the server answers `429`/`503`: the call fails with
  `CamundaError::ServerBackpressure` (check with `err.is_server_backpressure()`; distinct
  from `OutcomeUnknown` and other API errors), so the SDK keeps no hidden queue on the
  producer path. Back off and try again, or shed the load. Opt in to retrying with the normal
  backoff and budget with `CamundaOptions::with_retry_initiation_backpressure(true)` or
  `CAMUNDA_SDK_INITIATION_RETRY_BACKPRESSURE=on` (and per create with
  `CreateProcessInstanceOptions::with_retry_initiation_backpressure`); a spent budget still
  fails with `ServerBackpressure`. Other statuses keep their retry rules.
- **No resend after an unknown outcome** — `create_process_instance` is not idempotent. A
  `500`/`502`/`504`, or a timeout or reset after the request was sent, may already have
  created the instance, so it is not resent: the call fails with
  `CamundaError::OutcomeUnknown` (check with `err.is_outcome_unknown()`) and you reconcile,
  e.g. by searching for the instance. Failures before sending are still retried (`429`/`503`
  only with the opt-in above). Opt in to resending (within the normal attempt budget) with
  `CamundaOptions::with_retry_unknown_outcome(true)`, `CAMUNDA_SDK_RETRY_UNKNOWN_OUTCOME=true`,
  or per call with `create_process_instance_with_options(.., CreateProcessInstanceOptions::new().with_retry_unknown_outcome(true))`,
  which wins over both.
- **Job-command retry** — `complete_job`, `fail_job` and `throw_job_error` retry by whether
  the command is fenced by a job lease token; see
  [Job-command retry](#job-command-retry). No job-command error ever turns into a `failJob`.
- **Eventual-consistency polling** — `client.eventual(opts, op)` / `eventual_until(opts, op,
  predicate)` retry `404` reads (the symptom of replication lag) until consistent or the
  window elapses.
- **Mutual TLS** — client cert/key/CA from `CAMUNDA_MTLS_*` (inline PEM or file path). The
  same material secures the Falcon command stream: an `https://` gateway is reached over
  `wss://` (needs the default `rustls` feature; a `native-tls`-only build stays on REST).
  The files are read once, when the client is built. A client passed through
  `with_http_client` also stays on REST against an `https://` gateway, because the SDK
  cannot apply that client's TLS policy to the command stream.
- **OAuth disk token cache** — set `CAMUNDA_OAUTH_CACHE_DIR` to share tokens across processes
  (atomic write, namespaced per client/audience). The cached token is a live credential: on
  unix the SDK creates the cache file mode `0600` and, when it creates the directory itself,
  mode `0700` (a directory you created keeps your permissions). Windows has no mode bit, so
  the file inherits the directory's ACL — point `CAMUNDA_OAUTH_CACHE_DIR` at a per-user
  location there.
- **Default-tenant injection** — `CAMUNDA_DEFAULT_TENANT_ID` is applied automatically wherever
  a tenant is accepted.
- **Configurable logging** — `client.init_logging()` installs a `tracing` subscriber filtered
  to `CAMUNDA_SDK_LOG_LEVEL`.
- **Facade convenience methods** — `cancel_process_instance`, `get_process_instance`,
  `publish_message`, `correlate_message`, `broadcast_signal`, `evaluate_decision`,
  `search_variables` / `search_variables_as::<T>()`.
- **Worker lifecycle** — `client.spawn_worker(..)` registers managed workers;
  `running_workers()` lists them and `stop_all_workers().await` drains and stops them all
  gracefully. Per-worker control via the `JobWorkerHandle` returned from
  `JobWorker::spawn`.

## Job workers

<!-- snippet-source: examples/readme.rs | regions: JobWorker -->
```rust
use camunda_orchestration_sdk::{JobAction, JobWorkerConfig};

let worker = client.create_job_worker(
    JobWorkerConfig::new("payment-service")
        .max_jobs_to_activate(20)
        .worker_name("payment-worker"),
);

worker
    .run(|job| async move {
        println!("handling job {}", job.key());
        JobAction::complete_with(serde_json::json!({ "paid": true }))
    })
    .await?;
```

A handler returns a `JobAction`:

- `JobAction::complete()` / `JobAction::complete_with(vars)` — complete the job.
- `JobAction::complete_with_result(result)` /
  `JobAction::complete_with_variables_and_result(vars, result)` — complete the job with a
  job result (see [Job corrections](#job-corrections-user-task-listeners) and
  [Ad-hoc sub-process results](#ad-hoc-sub-process-results)).
- `JobAction::fail("message")` — fail the job (retries decremented by the engine).
- `JobAction::error("ERROR_CODE")` — throw a catchable BPMN error.
- `JobAction::leave()` — take no action; the job remains activated until timeout.

To set every option of the request a job command sends, build the action with
`JobFailure` (error message, retries, retry back-off, variables), `JobBpmnError` (error
code, error message, variables) or `JobCompletion` (variables, job result, business id)
and convert it with `.into()`. The worker adds the lease token itself. Variables must
serialize to a JSON object; anything else fails the job with a message saying so. Every
option is sent over REST. The Falcon command stream (nanobpmn gateways) cannot carry a job
result or a business id on a completion, nor variables on a failure: a completion with a
result or business id fails the job instead, and a failure with variables still fails the
job but without them, with a message saying so. Both messages name
`CAMUNDA_FORCE_REST=true`, which makes workers use REST.

<!-- snippet-source: examples/readme.rs | regions: JobActionOptions -->
```rust
use camunda_orchestration_sdk::{JobBpmnError, JobCompletion, JobFailure, JobWorkerConfig};

let worker = client.create_job_worker(JobWorkerConfig::new("payment-service"));
worker
    .run(|job| async move {
        match job.variables().get("amount").and_then(|a| a.as_i64()) {
            // Throw a BPMN error carrying variables for the catching scope.
            Some(amount) if amount > 10_000 => JobBpmnError::new("LIMIT_EXCEEDED")
                .error_message("amount over limit")
                .variables(serde_json::json!({ "limit": 10_000 }))
                .into(),
            // Complete with output variables and a business id.
            Some(_) => JobCompletion::new()
                .variables(serde_json::json!({ "paid": true }))
                .business_id("order-4711")
                .into(),
            // Fail with explicit retries, a retry back-off and variables.
            None => JobFailure::new("missing amount")
                .retries(2)
                .retry_backoff_ms(30_000)
                .variables(serde_json::json!({ "lastError": "missing amount" }))
                .into(),
        }
    })
    .await?;
```

**Behaviour change:** if the handler has already sent a terminal command for its own job
through the client (`complete_job`, `fail_job` or `throw_job_error` with the job's key), the
worker does not send the command for the returned `JobAction`, whether that is a
completion or a `fail`/`error` from the handler's error path. The worker records each such
command for the running activation right before it is dispatched, so a command with an
unknown outcome (a timeout or 504) also counts, while one that was definitely not applied does
not: it never left the client (e.g. authentication failed, or the request could not be built),
its connection was refused, or its last answer was `429` / `503`. The last two
count as not applied only when no redirect was followed and the client is the SDK's own:
with a client passed through `with_http_client`, redirects cannot be observed, so the command
counts as sent. Each activation is tracked separately: a reactivation of
the same job never inherits an earlier handler's command. The skip is logged at debug level. Previously the worker
sent its own command as well, which the engine then rejected.

If the handler **panics**, the worker logs the panic and sends one `failJob` with the message
`job handler panicked` (never the panic's own text) and one retry less, unless the handler had
already sent a terminal command for the job.

The `Job` exposes `key()`, `job_type()`, `process_instance_key()`, `variables()`, and
`variables_as::<T>()` for typed deserialization.

### Job variables are untrusted input

Job variables reach your handler from the server, but their **content is set by whoever can
write variables into the process instance**, and that is not only whoever started it. It is
also whoever published or correlated a message that carries variables, whatever completed an
earlier job, user task or connector step with a result (including workers owned by other
teams), and anyone who can set or update variables through the API. For a process started
from a public form, an inbound connector or another team's service, that is not you. Treat
`job.variables()` and `job.variables_as::<T>()` as untrusted input and validate them before
use, exactly as you would an HTTP request body. A value that was valid when an earlier step
produced it may have been overwritten since.

Custom headers are a different trust boundary: they are authored in the BPMN model, so they
come from whoever can deploy a process rather than from whoever wrote a variable. That is
a much smaller set of people, but it is still server-supplied data arriving over the network,
so validate `job.custom_headers()` before acting on it too.

What the SDK does:

- **Deserialization is JSON-shaped.** Variables and custom headers arrive as
  `HashMap<String, serde_json::Value>`. `variables_as::<T>()` deserializes only into the
  type you name. There is no mechanism that instantiates an arbitrary type chosen by the
  payload — Rust has no pickling analogue here — so a payload cannot select what it is
  deserialized into.
- **Nesting depth is bounded at 128 levels.** That bound is `serde_json`'s default recursion
  limit, applied when the activation response is parsed, and it is what stops a deeply
  nested payload from recursing without bound. The SDK inherits it rather than choosing it.
- **Each job's variables are its own.** Every activated job is moved into its own handler
  task, so no variable map is shared or mutated across concurrently running jobs.
- **The SDK never logs the variable map.** Its log lines on the job path carry an error or a
  job type, never the payload. Note the limit of that guarantee: it covers the SDK logging
  variables *directly*, not every way variable-derived text can reach a diagnostic. A failed
  follow-up command is logged as `CamundaError::Api`, whose `Display` includes the server's
  response body; and a panicking handler is logged with its panic message, which is whatever
  the handler put there — an `expect` on a failed typed deserialization can include the
  rejected value. If your logs must not contain variable-derived text, keep it out of your
  panic messages and consider what your cluster echoes in error bodies.

What the SDK does **not** do:

- It enforces **no size limit of its own** on an activation response. Bound the payload at
  the source — fetch only the variables you need with
  `JobWorkerConfig::fetch_variables(["orderId", "amount"])`, and keep large data out of
  process variables.
- It does **not validate** variable contents: no schema, no range, no string-length check.
  A `String` variable may be empty, enormous, or hold markup, SQL or a path; a number may be
  any `f64`. Validate in your handler before acting on it.

Enable **job leasing** with `JobWorkerConfig::new("...").with_lease(true)`. Each activated
job then carries a lease token that the worker sends back on complete, fail, and
throw-error, so the engine fences the command against a superseded activation (for example
after the job timed out and another worker picked it up). Leasing is off by default and
needs a server that supports it: rather than silently sending unfenced commands, a worker
that asked for a lease and is handed a job without a token stops with
`CamundaError::LeaseNotHonored`.

### Worker tenants

A worker activates jobs for the tenants in `JobWorkerConfig::tenant_ids([..])`, or for the
default tenant when none are set. To activate jobs for **all tenants assigned to the
authenticated principal**, set the tenant filter to `Assigned`; the default tenant is then not
injected. Such a worker always uses REST polling, because the Falcon command stream cannot
carry a tenant selection.

<!-- snippet-source: examples/readme.rs | regions: JobWorkerAssignedTenants -->
```rust
use camunda_orchestration_sdk::{models::TenantFilterEnum, JobWorkerConfig};

let worker = client.create_job_worker(
    JobWorkerConfig::new("payment-service").tenant_filter(TenantFilterEnum::Assigned),
);
```

### Job-command retry

A job command (complete, fail, throw BPMN error) that fails is classified as:

- **not applied** — `429`, `503`, or a connection failure before the request was sent
  (connect refused, DNS);
- **unknown** — `504`, a timeout, a connection reset after the request was sent, or any of the
  not-applied failures above after a followed redirect: the command may have been applied;
- **not found** — `404`.

Whether it is retried depends on whether it carries a **job lease token**:

| Command | Lease token present | No lease token |
| --- | --- | --- |
| `completeJob` | Retry not-applied and unknown | Retry not-applied and unknown |
| `failJob` | Retry not-applied and unknown | Retry not-applied only (default); unknown per the switch below |
| `throwError` (BPMN error) | Retry not-applied and unknown | Same as `failJob` |

Retries use the HTTP retry backoff (full jitter) and attempt limit
(`CAMUNDA_SDK_HTTP_RETRY_*`). A token makes a retry safe: the engine rejects a stale one.
Completion is always safe to retry: the handler's side effects are done, and a late retry at
worst completes a re-activated job early (that worker then gets a `404`). An unfenced fail
or throw-error is not: once the job's deadline has passed another worker may hold it, and a
late retry would fail or error-throw *that* worker's activation.

- A `404` on a retry means the first attempt landed or the job is gone: done (debug log).
- A `409` on a retry of a leased command means the job was re-activated: done (info log).
- On the Falcon command stream a command is sent once. If it was not sent, or was answered
  `429` / `503`, it continues over REST. If the link drops before the answer, a completion or
  failure continues over REST under the rules above, and a BPMN error is not resent. A command
  not acknowledged in time is not resent.
- When retries run out, the SDK logs one warning (`job <key>: <command> outcome unknown
  after N attempts; the job will time out and be re-activated`) and sends **no** `failJob`:
  the engine is unreachable, so it would fail the same way.

`failJob` is only ever sent for the handler's own outcome (`JobAction::fail`, a panic, or a
job result that cannot be serialized), never because a job command failed.

**The switch.** `CAMUNDA_JOB_COMMAND_RETRY_UNFENCED` (or
`CamundaOptions::with_job_command_retry(JobCommandRetryConfig { .. })` on the client, or
`JobWorkerConfig::unfenced_fail_and_error(..)` / `lease_margin_ms(..)` per worker) decides
whether an unfenced `failJob` / `throwError` is retried after an unknown outcome. `off` (the
default) never retries it. `within-lease` retries it only while this worker can still hold
the job, stopping at the job's deadline minus `CAMUNDA_JOB_COMMAND_RETRY_LEASE_MARGIN_MS`
(default 2000 ms). The trade-off: before the deadline no other worker can hold the job, so a
retry that lands only shortens the wait until the job is re-tried or errors, while a retry
after it could hit another worker's activation; with `off` a lost fail instead waits for the
job timeout. Precedence: per-worker option, explicit client config, environment, `off`.
Calls made directly through the client have no job deadline, so they behave as `off`.

Jobs activated without `with_lease(true)` are unfenced, so the default leaves their
`failJob` behaviour unchanged. A job command issued directly through the client is fenced
when its request carries `job_lease_token` (required for a leased job). Because a job whose
command outcome is unknown times out and runs again, **handlers must be idempotent** — as
they already must be under at-least-once delivery.

For managed lifecycle, register workers on the client and stop them all gracefully:

<!-- snippet-source: examples/readme.rs | regions: GracefulShutdown -->
```rust
// Spawn managed workers; the client retains them in its registry.
client.spawn_worker(client.worker_config("payment-service"), |job| async move {
    JobAction::complete_with(serde_json::json!({ "paid": true }))
});

// ... later, on shutdown: drain in-flight jobs and stop every worker gracefully.
client.stop_all_workers().await?;
```

> For complete, runnable programs see
> [`examples/worker.rs`](https://github.com/camunda/orchestration-cluster-api-rust/blob/main/examples/worker.rs)
> and
> [`examples/deploy_start_and_work.rs`](https://github.com/camunda/orchestration-cluster-api-rust/blob/main/examples/deploy_start_and_work.rs).

### Job corrections (user task listeners)

When a job worker handles a
[user task listener](https://docs.camunda.io/docs/components/concepts/user-task-listeners/),
it can correct task properties (assignee, due date, candidate groups, etc.) as part of the
completion by returning a `UserTaskResult`:

<!-- snippet-source: examples/readme.rs | regions: JobCorrections -->
```rust
use camunda_orchestration_sdk::{
    JobAction, JobWorkerConfig, UserTaskCorrections, UserTaskResult,
};

client
    .create_job_worker(JobWorkerConfig::new("io.camunda:userTaskListener"))
    .run(|_job| async move {
        JobAction::complete_with_variables_and_result(
            serde_json::json!({ "reviewed": true }),
            UserTaskResult::new().corrections(
                UserTaskCorrections::new()
                    .assignee("corrected-user")
                    .candidate_groups(["managers"])
                    .clear_follow_up_date()
                    .priority(80),
            ),
        )
    })
    .await?;
```

To deny a task completion (reject the work):

<!-- snippet-source: examples/readme.rs | regions: JobCorrectionsDenied -->
```rust
use camunda_orchestration_sdk::{JobAction, UserTaskResult};

JobAction::complete_with_result(UserTaskResult::deny("Insufficient documentation"))
```

| `UserTaskCorrections` setter | Type | To clear |
|---|---|---|
| `assignee` | `impl Into<String>` | `.assignee("")` |
| `due_date` | `impl Into<chrono::DateTime<FixedOffset>>` | `.clear_due_date()` |
| `follow_up_date` | `impl Into<chrono::DateTime<FixedOffset>>` | `.clear_follow_up_date()` |
| `candidate_users` | iterator of strings | an empty list |
| `candidate_groups` | iterator of strings | an empty list |
| `priority` | `i32` (0–100) | — |

An attribute you do not set preserves the persisted value. A cleared date is sent as
`""`; setting and clearing the same date overrides each other, so the last call wins.

The API clears a date with an empty string, while `null` or omitting it preserves the
value. The generated models that carry such dates (`models::JobResultCorrections`, and
`models::Changeset` for updating a user task) keep them typed as
`Option<Option<chrono::DateTime<FixedOffset>>>`: `None` preserves the value,
`Some(Some(date))` sets it, and `Some(None)` clears it and is sent as `""`. Each such model
has `clear_<field>()` and `is_<field>_cleared()` for this:

<!-- snippet-source: examples/readme.rs | regions: UpdateUserTaskDates -->
```rust
use camunda_orchestration_sdk::apis::user_task_api::UpdateUserTaskParams;
use camunda_orchestration_sdk::models::{Changeset, UserTaskUpdateRequest};

let mut changeset = Changeset::new();
changeset.clear_due_date(); // sent as "dueDate": ""
changeset.follow_up_date = Some(Some("2026-12-01T09:00:00+01:00".parse()?));

client
    .update_user_task(UpdateUserTaskParams {
        user_task_key,
        user_task_update_request: Some(UserTaskUpdateRequest {
            changeset: Some(Some(changeset)),
            ..UserTaskUpdateRequest::new()
        }),
    })
    .await?;
```

### Ad-hoc sub-process results

A job worker for an
[ad-hoc sub-process](https://docs.camunda.io/docs/components/modeler/bpmn/ad-hoc-subprocesses/)
decides which elements to activate, and whether the sub-process is done, by returning an
`AdHocSubProcessResult`:

<!-- snippet-source: examples/readme.rs | regions: AdHocSubProcessResult -->
```rust
use camunda_orchestration_sdk::{AdHocSubProcessResult, JobAction};

JobAction::complete_with_result(
    AdHocSubProcessResult::new()
        .activate_element("collect-documents")
        .activate_element_with("review", serde_json::json!({ "reviewer": "alice" }))
        .completion_condition_fulfilled(false)
        .cancel_remaining_instances(false),
)
```

Both builders convert into a `CompletionResult`, which wraps the generated
`models::JobResult` (whose variant sets the `type` discriminator, `userTask` /
`adHocSubProcess`, on the wire). A hand-built `models::JobResult` is accepted too; clear
a date in it with `JobResultCorrections::clear_due_date()` /
`clear_follow_up_date()`.

> **Falcon command stream (nanobpmn gateways):** job results are sent over REST only. The
> Falcon command stream's completion frame has no field for a result, so when a worker is
> receiving jobs over the stream, a handler that returns a job result has its job
> **failed** (never completed — that would approve a denied task) with a message saying
> so. To use job results against a nanobpmn gateway, set `CAMUNDA_FORCE_REST=true` so
> workers use the REST transport. Against stock Camunda the stream is never used, so this
> does not apply.

## Eventual consistency

Camunda's read APIs are eventually consistent. Wrap a read in `eventual` to poll through
replication lag, transparently retrying `404`s:

<!-- snippet-source: examples/readme.rs | regions: EventualConsistency -->
```rust
use camunda_orchestration_sdk::ConsistencyOptions;

// Reads are eventually consistent: poll until the instance is visible, retrying 404s.
let instance = client
    .eventual(ConsistencyOptions::default(), || {
        let client = client.clone();
        let key = process_instance_key.clone();
        async move { client.get_process_instance(&key).await }
    })
    .await?;
```

## Clocks

Every wait and every elapsed-time measurement in the runtime -- retry backoff, the
backpressure gate, token refresh, job-worker polling, eventual-consistency polling --
resolves through an injected clock rather than ambient time.

| Clock | Use |
| --- | --- |
| `LiveClock` | real time; the default when nothing is injected |
| `#[tokio::test(start_paused = true)]` | tests; tokio virtualises its own timer, so cadence settles without waiting |
| `EngineClock` | drives the Camunda engine's clock and the SDK's together |

`start_paused` is the lighter-weight option, but it only virtualises *tokio's* timer -- the
engine carries on in real time. A test whose process only completes once a BPMN timer fires
needs `EngineClock`.

### Waiting inside a handler

A `Job` carries its worker's clock, so a handler that needs to wait can do it on the same
clock as everything else:

<!-- snippet-source: examples/readme.rs | regions: HandlerWait -->
```rust
use camunda_orchestration_sdk::{CamundaClient, JobAction, JobWorkerConfig};
use std::time::Duration;

let client = CamundaClient::from_env()?;
client
    .create_job_worker(JobWorkerConfig::new("payment"))
    .run(|job| async move {
        // Short coordination only -- a business wait belongs in the process
        // as a BPMN timer event.
        job.clock().sleep(Duration::from_millis(500)).await;
        JobAction::complete()
    })
    .await?;
```

Keep those waits short -- spacing a retry, letting a resource settle. **A long or business
wait belongs in the process as a BPMN timer event, not in a handler.** A handler that sleeps
for minutes holds a worker slot for the duration, risks the job timeout expiring underneath
it, and hides the delay from the process model, where it would otherwise be visible and
changeable without a redeploy.

### Driving the engine's clock

`EngineClock` pins the engine's clock instead of passing time locally:

<!-- snippet-source: examples/readme.rs | regions: EngineClockSetup -->
```rust
use camunda_orchestration_sdk::{CamundaClient, CamundaOptions, Clock, EngineClock};
use std::sync::Arc;

// The control client issues the pin requests, and keeps real time itself.
let control = CamundaClient::from_env()?;
let clock: Arc<dyn Clock> = Arc::new(EngineClock::new(Arc::new(control)));

// Anything this client waits on now advances the engine instead of real time.
let client = CamundaClient::new(CamundaOptions::new().with_clock(clock))?;
```

A wait now moves the engine forward and reports the new instant, so the SDK and the engine
agree on what time it is. Overlapping waits settle at a single instant rather than summing:
ten concurrent one-second waits advance the engine by one second, not ten. `pin_to` and
`reset` are available directly for tests that need to move the engine without waiting.

Clock pinning is an alpha engine endpoint, intended for tests rather than production
clusters. Pass the control client the pin requests should travel on -- it keeps real time,
so the requests themselves are unaffected by the pinning.

### Writing your own

`Clock` is a public trait (`now`, `now_wall`, `sleep`); implement it and pass it to
`CamundaOptions::with_clock`. `ClockController` is the engine-side half, if you want
`EngineClock` to drive something other than a `CamundaClient`.

Ambient time is banned in the runtime by `clippy.toml` -- `Instant::now`, `SystemTime::now`,
`tokio::time::sleep` and friends -- so cadence cannot quietly drift back onto real time.

## Reproducible jitter

Retry backoff, worker startup delay (`CAMUNDA_WORKER_STARTUP_JITTER_MAX_SECONDS`) and
FALCON endpoint selection draw from an injected `Random` rather than an ambient generator.
The default, `LiveRandom`, is seeded once per process from OS entropy. A `SeededRandom`
replays the same sequence for the same seed, so a test can assert the exact delays the SDK
schedules instead of a range:

<!-- snippet-source: examples/readme.rs | regions: ReproducibleJitter -->
```rust
use camunda_orchestration_sdk::{CamundaClient, CamundaOptions, SeededRandom};
use std::sync::Arc;

// Seeds from CAMUNDA_TEST_SEED when it is set, otherwise from a fresh seed.
let random = Arc::new(SeededRandom::from_env()?);
// Log the source: it names the seed and how to replay this run.
println!("{random}"); // SeededRandom(seed=...; replay with CAMUNDA_TEST_SEED=...)

let client = CamundaClient::new(CamundaOptions::new().with_random(random))?;
```

The seeded generator is specified across the Camunda SDKs, so one seed produces the same
draws in every language. A worker draws its startup delay when it is started (`run`,
`start` or `spawn`), not when its task first runs, so workers started in sequence draw in
that order however the runtime schedules them.

`std::hash::RandomState`, the only entropy std exposes, is banned in the runtime by
`clippy.toml` outside the `LiveRandom` adapter.

## The Camunda Domain Type System

Camunda's spec marks identifier schemas with `x-semantic-type` (e.g. `JobKey`,
`ProcessInstanceKey`, and `*ExactMatch` filter variants). The SDK models each as a nominal
newtype over its string value, serialized transparently:

<!-- snippet-source: examples/readme.rs | regions: SemanticKeys -->
```rust
use camunda_orchestration_sdk::models::{CamundaKey, JobKey};

let key = JobKey::try_new("2251799813653498")?; // validates pattern & length
assert_eq!(key.value(), "2251799813653498");
// Side-load without validation:
let loose = JobKey::assume_exists("123");
```

These types are **generated by post-processing**, because `openapi-generator` does not handle
the semantic-key schemas correctly (it emits broken empty structs or drops them).

## The full API surface

The ergonomic facade is **flat and complete**: every REST operation has a method directly
on `CamundaClient` (mirroring the JavaScript, Python, and C# SDKs). Each method builds an
authenticated request, runs under the transient-retry policy, and maps failures to a typed `CamundaError`. Parameter types are re-exported
under `camunda_orchestration_sdk::apis::<area>_api`, so everything imports from one crate:

<!-- snippet-source: examples/readme.rs | regions: FullSurface -->
```rust
// Every REST operation has a flat, ergonomic method on the client. Parameter types
// are imported from `camunda_orchestration_sdk::apis::<area>_api`.
use camunda_orchestration_sdk::apis::process_instance_api::SearchProcessInstancesParams;

let page = client
    .search_process_instances(SearchProcessInstancesParams {
        process_instance_search_query: None,
    })
    .await?;
println!("found {} process instance(s)", page.items.len());
```

A curated set of hot-path operations (`topology`, `create_process_instance`,
`deploy_resources`, job operations, messages, decisions, variables) have hand-written
wrappers with extra ergonomics — semantic key arguments, typed variables, and default
tenant injection. The remaining ~180 methods are **generated** from the operation list by
a post-processing hook, so the facade tracks the upstream spec automatically.

### Raw client access

If you ever need to drop below the facade, build a generated `Configuration` (base URL +
auth applied) and call the generated API directly:

<!-- snippet-source: examples/readme.rs | regions: EscapeHatch -->
```rust
use camunda_orchestration_sdk::client::apis::authentication_api;
use camunda_orchestration_sdk::CamundaClient;

let client = CamundaClient::from_env()?;
let cfg = client.configuration().await?; // base URL + auth applied
let me = authentication_api::get_authentication(&cfg).await?;
```

<!-- docs:cut:start -->

## Regenerating the client

Requirements: Rust toolchain, Java 17+ (for openapi-generator), Node.js (for
`camunda-schema-bundler` and `@openapitools/openapi-generator-cli`, both run via `npx`).

```bash
make generate    # regenerate from the committed spec bundle (what CI and releases do)
make bundle      # refresh the bundle from the upstream spec (ref: camunda main), then regenerate
make build
make test
make lint
```

The generation pipeline (`scripts/generate.sh`):

1. (`--bundle` only) `camunda-schema-bundler` fetches and bundles the upstream OpenAPI spec.
2. `scripts/preprocess.py` derives the generator input from the bundle (gitignored
   `external-spec/generator/`), rewriting shapes the generator cannot type — such as
   `x-clearable` date-times — into ones it can.
3. `openapi-generator` produces the `client/` crate (reqwest + serde, async).
4. `scripts/postprocess.py` runs the numbered hooks under `scripts/hooks/`: generate the
   Domain Type System, apply semantic newtypes to fields the generator collapsed to
   `String`, fix known generator output bugs (doubled `models::models::` paths, bare
   `Object` placeholders, lint noise), and generate the full-surface ergonomic facade
   (`src/runtime/facade_generated.rs`) — one `CamundaClient` method per REST operation.

**`client/` is generated and must never be hand-edited.** Fix generator output in the
post-processor instead. The same applies to `src/runtime/facade_generated.rs`, which is
emitted by hook 07 — edit the hook (or add a curated wrapper in `client.rs`) instead.

## Documentation examples

Every `rust` code block in this README is injected from a **compilable** example in
`examples/readme.rs`, so the documentation can never drift from the real API.

- Snippets live between `// region <Name>` / `// endregion <Name>` markers in
  `examples/readme.rs` (or any `examples/*.rs`) and are type-checked by `make examples`
  (`cargo build --examples`).
- README code blocks are tagged with `<!-- snippet-source: examples/readme.rs | regions: <Name> -->`.
- `make sync-readme` injects the current example code into the README;
  `make sync-readme-check` (run in CI) fails if the README is out of date or if a `rust`
  block is not backed by an example.

To change a documented example, edit the region in `examples/readme.rs`, then run
`make sync-readme`. The full local gate is `make check`.

## Releasing

Both workspace crates are published to crates.io together, at the same version:

- `camunda-orchestration-api-client` — the generated low-level client.
- `camunda-orchestration-sdk` — the ergonomic SDK (depends on the client).

Publishing is automated by [`.github/workflows/release.yml`](.github/workflows/release.yml),
which triggers on any `v*` tag and uploads via [crates.io Trusted Publishing](https://crates.io/docs/trusted-publishing)
(OIDC) — no long-lived registry token is stored in the repo.

### Cutting a release

1. Bump the version in both `Cargo.toml` and `client/Cargo.toml` (keep them in
   lockstep), refresh `Cargo.lock` (`cargo update -p camunda-orchestration-sdk`),
   and commit on the release line's branch (`stable/N` for server 8.N, `main` for
   the in-development line).
2. Dry-run locally to be sure both crates package cleanly:

   ```bash
   make publish-dry-run   # cargo publish --workspace --locked --dry-run
   ```

3. Tag the commit and push the tag:

   ```bash
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```

The workflow verifies the tag matches the crate version, runs the test gate, then
publishes the workspace atomically — the client first, then the SDK (`cargo publish
--workspace` resolves the order and swaps the path dependency for the registry
version).

You can also run the workflow manually from the Actions tab with `dry_run: true`
(the default) to exercise everything except the final upload.

### One-time setup (Trusted Publishing)

Trusted Publishing is configured **per crate**, and a crate must already exist on
crates.io before you can register a trusted publisher for it. So the very first
publish needs a bootstrap token:

1. Create a scoped crates.io API token and add it as the repo secret
   `CARGO_REGISTRY_TOKEN`. The workflow uses this token in preference to OIDC, so
   the first tagged release publishes both crates with it.
2. On crates.io, open each crate's **Settings → Trusted Publishing** and add a
   publisher pointing at this repository and the `release.yml` workflow — for
   **both** `camunda-orchestration-sdk` and `camunda-orchestration-api-client`.
3. **Delete the `CARGO_REGISTRY_TOKEN` secret** (and revoke it on crates.io). Every
   subsequent release then authenticates via OIDC with no stored credentials.

Merging to `main` never publishes anything — only pushing a `v*` tag (or a manual
dispatch) triggers a release — so you can merge and set up crates.io in either order.

<!-- docs:cut:end -->

## License

This SDK is licensed under the [Apache License, Version 2.0](LICENSE).

The Camunda OpenAPI specification from which the low-level client is generated is subject
to the
[Camunda License Version 1.0](https://github.com/camunda/camunda/blob/main/licenses/CAMUNDA-LICENSE-1.0.txt).
