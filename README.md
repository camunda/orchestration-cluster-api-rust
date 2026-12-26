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

Target API version: **8.10** (`stable/10`).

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
│   ├── generate.sh                  # bundle → openapi-generator → post-process → build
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
camunda-orchestration-sdk = "10"
tokio = { version = "1", features = ["full"] }
```

The async API requires a Tokio runtime. The low-level generated client is also
published as [`camunda-orchestration-api-client`](https://crates.io/crates/camunda-orchestration-api-client),
but most users only need the `camunda-orchestration-sdk` facade.

## Versioning

The SDK major version tracks the Camunda server minor version: use the SDK line
that matches your server.

| Camunda server        | SDK version | Branch      |
| --------------------- | ----------- | ----------- |
| 8.10                  | `10.x`      | `stable/10` |
| 8.11 (in development) | `11.x`      | `main`      |

Releases before 10.0.0 (`0.x`) predate this scheme.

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
| `CAMUNDA_SDK_HTTP_RETRY_MAX_ATTEMPTS` | Max attempts for transient-error retry of initiating operations (default `4`; `1` disables retry). |
| `CAMUNDA_SDK_HTTP_RETRY_BASE_DELAY_MS` / `CAMUNDA_SDK_HTTP_RETRY_MAX_DELAY_MS` | Full-jitter backoff bounds for HTTP retry (defaults `250` / `5000`). |
| `CAMUNDA_MTLS_CERT` / `CAMUNDA_MTLS_CERT_PATH` | Client certificate (inline PEM or file path) for mutual TLS. |
| `CAMUNDA_MTLS_KEY` / `CAMUNDA_MTLS_KEY_PATH` | Client private key (inline PEM or file path) for mutual TLS. |
| `CAMUNDA_MTLS_CA` / `CAMUNDA_MTLS_CA_PATH` | Additional CA root (inline PEM or file path) to trust. |
| `CAMUNDA_MTLS_KEY_PASSPHRASE` | Passphrase for an encrypted client key (not supported by the default `native-tls` backend; errors clearly if set). |
| `CAMUNDA_WORKER_NAME` | Default worker name for `CamundaClient::worker_config`. |
| `CAMUNDA_WORKER_MAX_CONCURRENT_JOBS` | Default max concurrent jobs per worker. |
| `CAMUNDA_WORKER_TIMEOUT` / `CAMUNDA_WORKER_REQUEST_TIMEOUT` | Default job-activation and long-poll timeouts (ms). |
| `CAMUNDA_WORKER_STARTUP_JITTER_MAX_SECONDS` | Max random startup delay before a worker's first poll, to spread activation stampedes. |
| `CAMUNDA_JOB_COMMAND_RETRY_UNFENCED` | `off` (default) \| `within-lease`: whether an unfenced `failJob` / `throwError` is retried after an unknown outcome. See [Job-command retry](#job-command-retry). |
| `CAMUNDA_JOB_COMMAND_RETRY_LEASE_MARGIN_MS` | With `within-lease`, stop retrying this long before the job's deadline (default `2000`). |

## Backpressure

The client includes an adaptive global backpressure controller, mirroring the JS/Python
SDKs. Initiating operations (`create_process_instance`, `activate_jobs`, `deploy_resources`,
`topology`) pass through an AIMD-style concurrency gate that reacts to cluster backpressure
signals (HTTP `429` / `503` / `RESOURCE_EXHAUSTED`):

- Starts **unlimited**; on the first backpressure signal it boots to an initial permit cap
  and shrinks multiplicatively (soft ×0.70, severe ×0.50 after 3 consecutive signals) down
  to a floor of 1, with an escalating 25 ms → 2 s backoff while stuck at the floor.
- Recovers when quiet: additive growth while unhealthy, then multiplicative growth while
  healthy, returning to unlimited after a sustained-healthy period.
- **Drain operations** (`complete_job`, `fail_job`, `throw_job_error`) bypass the gate so
  in-flight work always drains, even while new load is being shed.

Set `CAMUNDA_SDK_BACKPRESSURE_PROFILE=LEGACY` to observe signals without gating. Inspect the
live state via `CamundaClient::backpressure_state`.

## Reliability & convenience features

The runtime mirrors the JS/Python/C# SDKs:

- **Transient HTTP retry** — initiating operations retry `429`/`502`/`503`/`504` and network
  errors with full-jitter backoff (`CAMUNDA_SDK_HTTP_RETRY_*`). Drain operations are never
  retried blindly.
- **Job-command retry** — `complete_job`, `fail_job` and `throw_job_error` retry by whether
  the command is fenced by a job lease token; see
  [Job-command retry](#job-command-retry). No job-command error ever turns into a `failJob`.
- **Eventual-consistency polling** — `client.eventual(opts, op)` / `eventual_until(opts, op,
  predicate)` retry `404` reads (the symptom of replication lag) until consistent or the
  window elapses.
- **Mutual TLS** — client cert/key/CA from `CAMUNDA_MTLS_*` (inline PEM or file path).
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
- `JobAction::fail("message")` — fail the job (retries decremented by the engine).
- `JobAction::error("ERROR_CODE")` — throw a catchable BPMN error.
- `JobAction::leave()` — take no action; the job remains activated until timeout.

**Behaviour change:** if the handler has already sent a terminal command for its own job
through the client (`complete_job`, `fail_job` or `throw_job_error` with the job's key), the
worker does not send the command for the returned `JobAction`, whether that is a
completion or a `fail`/`error` from the handler's error path. The worker records each such
command for the running activation right before it is dispatched, so a command with an
unknown outcome (a timeout or 504) also counts, while one that never left the client (e.g.
authentication failed, or the request could not be built) does not. A refused connection
counts as never sent only when no redirect was followed and the client is the SDK's own:
with a client passed through `with_http_client`, redirects cannot be observed, so it
counts as sent. Each activation is tracked separately: a reactivation of
the same job never inherits an earlier handler's command. The skip is logged at debug level. Previously the worker
sent its own command as well, which the engine then rejected.

The `Job` exposes `key()`, `job_type()`, `process_instance_key()`, `variables()`, and
`variables_as::<T>()` for typed deserialization.

Enable **job leasing** with `JobWorkerConfig::new("...").with_lease(true)`. Each activated
job then carries a lease token that the worker sends back on complete, fail, and
throw-error, so the engine fences the command against a superseded activation (for example
after the job timed out and another worker picked it up). Leasing is off by default and
needs a server that supports it: rather than silently sending unfenced commands, a worker
that asked for a lease and is handed a job without a token stops with
`CamundaError::LeaseNotHonored`.

### Job-command retry

A job command (complete, fail, throw BPMN error) that fails is classified as:

- **not applied** — `429`, `503`, or a connection failure before the request was sent
  (connect refused, DNS);
- **unknown** — `504`, a timeout, or a connection reset after the request was sent: the
  command may have been applied;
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
- When retries run out, the SDK logs one warning (`job <key>: <command> outcome unknown
  after N attempts; the job will time out and be re-activated`) and sends **no** `failJob`:
  the engine is unreachable, so it would fail the same way.

`failJob` is only ever sent for the handler's own outcome (`JobAction::fail`, or a job
result that cannot be serialized), never because a job command failed.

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
authenticated request, runs under the adaptive backpressure gate and transient-retry
policy, and maps failures to a typed `CamundaError`. Parameter types are re-exported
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
make bundle      # refresh the bundle from the upstream spec (ref: camunda stable/8.10), then regenerate
make build
make test
make lint
```

The generation pipeline (`scripts/generate.sh`):

1. (`--bundle` only) `camunda-schema-bundler` fetches and bundles the upstream OpenAPI spec.
2. `openapi-generator` produces the `client/` crate (reqwest + serde, async).
3. `scripts/postprocess.py` runs the numbered hooks under `scripts/hooks/`: generate the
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
