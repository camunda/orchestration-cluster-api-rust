//! Environment-driven configuration resolution.
//!
//! Mirrors the JS/Python/C# SDKs: configuration is sourced from environment variables,
//! with optional programmatic overrides supplied via [`CamundaOptions`](super::client::CamundaOptions).
//! The full set of `CAMUNDA_*` variables is documented in the README.

use std::collections::HashMap;

use super::auth::AuthStrategy;
use super::backpressure::BackpressureProfile;
use super::errors::{CamundaError, Result};

/// Default REST address used when none is configured.
const DEFAULT_REST_ADDRESS: &str = "http://localhost:8080";

/// Renders an optional credential as presence-only: `Some("<redacted>")` or `None`.
///
/// Keeping the `Option` shape preserves the diagnostic that matters when reading a debug
/// line — whether the value is set at all — while the value itself never reaches a
/// formatter. Used by the hand-written `Debug` impls below, which exist in place of
/// `#[derive(Debug)]` precisely so no credential can be printed.
struct Redacted<'a>(&'a Option<String>);

impl std::fmt::Debug for Redacted<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(_) => f.write_str(r#"Some("<redacted>")"#),
            None => f.write_str("None"),
        }
    }
}

/// What is printed for a value that may carry userinfo but that no URL parser can place.
const WITHHELD_URL: &str = "<unparseable url withheld: it may carry credentials>";

/// Strip any userinfo from a URL-shaped string, keeping scheme, host and path.
///
/// `CAMUNDA_REST_ADDRESS` and `CAMUNDA_OAUTH_URL` are accepted verbatim, and
/// `https://user:password@cluster.example` is a legal value for either — so redacting the
/// dedicated credential fields alone would still have printed a password, just one that
/// arrived by a different route. The host and path are the diagnostic worth keeping, so only
/// the userinfo is replaced.
///
/// Where the userinfo sits is decided by the HTTP client's own URL parser, not by a
/// hand-written scan: the parser accepts spellings a scan misses (missing or extra slashes
/// after the scheme, backslashes for slashes, tab/CR/LF anywhere, surrounding whitespace),
/// and the client will read the password out of every one of them.
///
/// A value without userinfo renders as itself, byte for byte, so a typo or a bare host is
/// not normalised into something the operator did not type. A value the parser rejects (or
/// reads as having no host) but that contains an `@` is withheld whole: it can still be a
/// mistyped credential-bearing URL, and failing closed costs a diagnostic, not a secret.
fn redact_userinfo(raw: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    let Ok(mut url) = reqwest::Url::parse(raw) else {
        return if raw.contains('@') {
            Cow::Borrowed(WITHHELD_URL)
        } else {
            Cow::Borrowed(raw)
        };
    };
    if url.username().is_empty() && url.password().is_none() {
        // `admin:secret@host` parses as a URL whose scheme is `admin` and which has no host,
        // so "no userinfo found" is only trustworthy when there is a host to have had it.
        return if url.host().is_none() && raw.contains('@') {
            Cow::Borrowed(WITHHELD_URL)
        } else {
            Cow::Borrowed(raw)
        };
    }
    // Userinfo is only ever settable on a URL with a host, so these cannot fail here.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let rest = url.as_str();
    match rest.find("://") {
        Some(i) => Cow::Owned(format!("{}<redacted>@{}", &rest[..i + 3], &rest[i + 3..])),
        None => Cow::Borrowed(WITHHELD_URL),
    }
}

/// Renders a URL with any embedded credentials removed.
struct RedactedUrl<'a>(&'a str);

impl std::fmt::Debug for RedactedUrl<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", redact_userinfo(self.0))
    }
}

/// The optional counterpart of [`RedactedUrl`], preserving the `Some`/`None` shape.
struct RedactedOptUrl<'a>(&'a Option<String>);

impl std::fmt::Debug for RedactedOptUrl<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            None => f.write_str("None"),
            Some(raw) => write!(f, "Some({:?})", redact_userinfo(raw)),
        }
    }
}

/// Resolved SDK configuration.
///
/// `Debug` is hand-written rather than derived: this struct holds the OAuth client secret
/// and the basic-auth password, it is re-exported from the crate root, and every client
/// hands out a reference to its resolved config — so `{config:?}` is reachable from user
/// code and from anything that embeds a `CamundaConfig` in its own derived `Debug`.
#[derive(Clone)]
pub struct CamundaConfig {
    /// Base REST address of the Orchestration Cluster, including the `/v2` suffix
    /// (unless `CAMUNDA_REST_ADDRESS_EXACT` is truthy, in which case the configured
    /// address is used as-is, with only trailing slashes trimmed — no `/v2` appended).
    pub rest_address: String,
    /// Whether `CAMUNDA_REST_ADDRESS_EXACT` opted the REST address out of the `/v2`
    /// suffix. Threaded into Falcon command-stream URL construction so an exact base
    /// path is reduced to the bare origin — even when that path itself ends in `/v2`.
    pub rest_address_exact: bool,
    /// Authentication strategy.
    pub auth_strategy: AuthStrategy,
    /// OAuth 2.0 client id (client-credentials grant).
    pub client_id: Option<String>,
    /// OAuth 2.0 client secret.
    pub client_secret: Option<String>,
    /// OAuth 2.0 token endpoint URL.
    pub oauth_url: Option<String>,
    /// OAuth token audience (sent as the `audience` form parameter).
    pub token_audience: Option<String>,
    /// OAuth scope (optional).
    pub oauth_scope: Option<String>,
    /// Directory for the on-disk OAuth token cache (`CAMUNDA_OAUTH_CACHE_DIR`). When set,
    /// fetched tokens are persisted so they survive process restarts.
    pub oauth_cache_dir: Option<String>,
    /// Basic-auth username.
    pub basic_auth_username: Option<String>,
    /// Basic-auth password.
    pub basic_auth_password: Option<String>,
    /// Static bearer token (`CAMUNDA_BEARER_TOKEN`) for the `BEARER` strategy. Sent as
    /// `Authorization: Bearer <token>` on every request, including the topology probe and
    /// the Falcon WebSocket upgrade. Never refreshed.
    pub bearer_token: Option<String>,
    /// Default tenant id applied to operations that accept one.
    pub default_tenant_id: Option<String>,
    /// Adaptive backpressure profile (`CAMUNDA_SDK_BACKPRESSURE_PROFILE`).
    pub backpressure_profile: BackpressureProfile,
    /// SDK log level (`CAMUNDA_SDK_LOG_LEVEL`).
    pub log_level: LogLevel,
    /// Default per-operation timeout, in milliseconds, for eventual-consistency polling
    /// helpers (`CAMUNDA_SDK_EVENTUAL_POLL_DEFAULT_MS`).
    pub eventual_poll_default_ms: u64,
    /// Transient-error HTTP retry policy.
    pub retry: RetryConfig,
    /// Job-command retry rule for unfenced fail / throw-error after an unknown outcome
    /// (`CAMUNDA_JOB_COMMAND_RETRY_*`).
    pub job_command_retry: JobCommandRetryConfig,
    /// Whether a non-idempotent call (`createProcessInstance`) is resent after an
    /// **unknown outcome** (HTTP 500/502/504, or a timeout or connection reset after the
    /// request was sent) (`CAMUNDA_SDK_RETRY_UNKNOWN_OUTCOME`, default `false`). Off, such a
    /// call fails at once with [`CamundaError::OutcomeUnknown`](super::errors::CamundaError::OutcomeUnknown);
    /// on, it is resent within the normal attempt budget and may create a duplicate.
    pub retry_unknown_outcome: bool,
    /// Whether an **initiating call** (`createProcessInstance`, `deployResource`,
    /// `publishMessage`, `broadcastSignal`) is retried when the server answers 429 / 503
    /// (`CAMUNDA_SDK_INITIATION_RETRY_BACKPRESSURE`, default `false`). Off, such a call is
    /// sent once and fails at once with
    /// [`CamundaError::ServerBackpressure`](super::errors::CamundaError::ServerBackpressure),
    /// so the SDK keeps no hidden queue on the producer path. On, it is retried with the
    /// [`retry`](Self::retry) backoff and budget; a spent budget still fails with
    /// `ServerBackpressure`.
    pub retry_initiation_backpressure: bool,
    /// TLS / mutual-TLS configuration.
    pub tls: TlsConfig,
    /// Default job-worker settings sourced from `CAMUNDA_WORKER_*`.
    pub worker_defaults: WorkerDefaults,
    /// Whether to upgrade to the nanobpmn command-stream transport when the gateway
    /// advertises it (`CAMUNDA_FALCON`, default on). When off, the SDK
    /// stays on pure REST even against a nanobpmn gateway.
    pub falcon: bool,
    /// HTTP transport pool: how many REST calls the client puts on the wire at once, and
    /// what a call does when that many are already in flight (`CAMUNDA_SDK_HTTP_*`).
    pub transport_pool: TransportPoolConfig,
}

/// What a REST call does when the transport pool's in-flight cap is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PoolOverflow {
    /// Wait for an in-flight call to finish, up to
    /// [`max_wait_ms`](TransportPoolConfig::max_wait_ms), then fail with
    /// [`CamundaError::Backpressure`].
    #[default]
    Block,
    /// Fail at once with [`CamundaError::Backpressure`].
    FailFast,
}

impl std::str::FromStr for PoolOverflow {
    type Err = CamundaError;

    fn from_str(s: &str) -> Result<Self> {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace(['-', '_'], "")
            .as_str()
        {
            "block" | "" => Ok(PoolOverflow::Block),
            "failfast" => Ok(PoolOverflow::FailFast),
            other => Err(CamundaError::config(format!(
                "unknown CAMUNDA_SDK_HTTP_POOL_OVERFLOW {other:?} (expected block/fail-fast)"
            ))),
        }
    }
}

/// The HTTP transport pool (decision `transport.pool-overflow`).
///
/// Every REST call the SDK sends on its own HTTP client is admitted through one pool per
/// client: at most [`max_in_flight`](Self::max_in_flight) calls are on the wire at once,
/// so no call waits unseen in the HTTP library's queue. The connection pool is sized from
/// that cap (one HTTP/1.1 connection per in-flight call), and a new connection is opened
/// only when every open one is busy; idle connections are kept alive and reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportPoolConfig {
    /// Maximum REST calls in flight at once (`CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT`, default
    /// `256`, bounded to `1..=10_000`). Also the maximum number of open connections.
    ///
    /// `answer_probe` is admitted through a second pool of its own (4 calls and
    /// connections, the same overflow and wait), so a probe answer progresses while
    /// pending probe creations fill this one. A `create_process_instance` that awaits
    /// completion is admitted through a third pool sized like this one. The client's total
    /// socket limit is the sum: `2 * max_in_flight + 4`. A streaming download (`get_document`,
    /// `get_resource_content_binary`) stays in flight until its body is read or dropped.
    pub max_in_flight: u32,
    /// What a call does when `max_in_flight` calls are already in flight
    /// (`CAMUNDA_SDK_HTTP_POOL_OVERFLOW`: `block` (default) or `fail-fast`).
    pub overflow: PoolOverflow,
    /// How long a `block` call waits for room before it fails, in milliseconds
    /// (`CAMUNDA_SDK_HTTP_POOL_MAX_WAIT_MS`, default `30000`, bounded to `0..=600_000`;
    /// `0` fails at once).
    pub max_wait_ms: u64,
}

impl Default for TransportPoolConfig {
    fn default() -> Self {
        TransportPoolConfig {
            max_in_flight: 256,
            overflow: PoolOverflow::Block,
            max_wait_ms: 30_000,
        }
    }
}

impl std::fmt::Debug for CamundaConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CamundaConfig")
            .field("rest_address", &RedactedUrl(&self.rest_address))
            .field("rest_address_exact", &self.rest_address_exact)
            .field("auth_strategy", &self.auth_strategy)
            // A client id identifies the client, it does not authenticate it; the secret
            // beside it is what must not be printed.
            .field("client_id", &self.client_id)
            .field("client_secret", &Redacted(&self.client_secret))
            .field("oauth_url", &RedactedOptUrl(&self.oauth_url))
            .field("token_audience", &self.token_audience)
            .field("oauth_scope", &self.oauth_scope)
            .field("oauth_cache_dir", &self.oauth_cache_dir)
            .field("basic_auth_username", &self.basic_auth_username)
            .field("basic_auth_password", &Redacted(&self.basic_auth_password))
            .field("bearer_token", &Redacted(&self.bearer_token))
            .field("default_tenant_id", &self.default_tenant_id)
            .field("backpressure_profile", &self.backpressure_profile)
            .field("log_level", &self.log_level)
            .field("eventual_poll_default_ms", &self.eventual_poll_default_ms)
            .field("retry", &self.retry)
            .field("job_command_retry", &self.job_command_retry)
            .field("retry_unknown_outcome", &self.retry_unknown_outcome)
            .field(
                "retry_initiation_backpressure",
                &self.retry_initiation_backpressure,
            )
            .field("tls", &self.tls)
            .field("worker_defaults", &self.worker_defaults)
            .field("falcon", &self.falcon)
            .field("transport_pool", &self.transport_pool)
            .finish()
    }
}

/// SDK log level, controlling the verbosity of the SDK's structured logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogLevel {
    /// Suppress all SDK logging.
    Off,
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

impl std::str::FromStr for LogLevel {
    type Err = CamundaError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "silent" => Ok(LogLevel::Off),
            "error" => Ok(LogLevel::Error),
            "warn" | "warning" => Ok(LogLevel::Warn),
            "info" | "" => Ok(LogLevel::Info),
            "debug" => Ok(LogLevel::Debug),
            "trace" | "silly" | "verbose" => Ok(LogLevel::Trace),
            other => Err(CamundaError::config(format!(
                "unknown CAMUNDA_SDK_LOG_LEVEL {other:?} (expected off/error/warn/info/debug/trace)"
            ))),
        }
    }
}

impl LogLevel {
    /// The matching [`tracing::Level`], or `None` when logging is off.
    pub fn to_tracing(self) -> Option<tracing::Level> {
        match self {
            LogLevel::Off => None,
            LogLevel::Error => Some(tracing::Level::ERROR),
            LogLevel::Warn => Some(tracing::Level::WARN),
            LogLevel::Info => Some(tracing::Level::INFO),
            LogLevel::Debug => Some(tracing::Level::DEBUG),
            LogLevel::Trace => Some(tracing::Level::TRACE),
        }
    }
}

/// Transient-error HTTP retry policy (`CAMUNDA_SDK_HTTP_RETRY_*`).
///
/// Operations that fail with a retryable signal (HTTP 429/502/503/504, or a network
/// error) are retried with exponential backoff and full jitter. Job commands
/// (complete / fail / throw error) use the same backoff and attempt limit under the
/// job-command retry rule (see [`JobCommandRetryConfig`]).
#[derive(Debug, Clone)]
pub struct RetryConfig {
    /// Maximum number of attempts (1 disables retries).
    ///
    /// Bounded by the shared SDK retry contract to `1..=100`: `0` behaves as `1` and
    /// values above `100` behave as `100`.
    pub max_attempts: u32,
    /// Base backoff delay, in milliseconds.
    ///
    /// Bounded to `1..=max_delay_ms` (after `max_delay_ms` is itself bounded).
    pub base_delay_ms: u64,
    /// Maximum backoff delay, in milliseconds.
    ///
    /// Bounded by the shared SDK retry contract to `1..=600_000` (10 minutes): larger
    /// values behave as `600_000`.
    pub max_delay_ms: u64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        RetryConfig {
            max_attempts: 3,
            base_delay_ms: 100,
            max_delay_ms: 2_000,
        }
    }
}

/// Whether a `failJob` / `throwError` **without a lease token** is retried after an
/// unknown outcome (504, a timeout, or a connection reset after sending).
///
/// A command with a lease token is fenced: a retry that lands after the job was
/// re-activated is rejected, so it is always retried. An unfenced fail or throw-error is
/// not: once the job's lease has expired, another worker may hold the job, and a late
/// retry would fail or error-throw *that* worker's activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnfencedFailAndError {
    /// Never retry an unfenced fail / throw-error after an unknown outcome (default).
    #[default]
    Off,
    /// Retry it, but only while this worker can still hold the job: retries stop at the
    /// job's deadline minus [`JobCommandRetryConfig::lease_margin_ms`].
    WithinLease,
}

impl std::str::FromStr for UnfencedFailAndError {
    type Err = CamundaError;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(UnfencedFailAndError::Off),
            "within-lease" => Ok(UnfencedFailAndError::WithinLease),
            other => Err(CamundaError::config(format!(
                "CAMUNDA_JOB_COMMAND_RETRY_UNFENCED must be 'off' or 'within-lease', got {other:?}"
            ))),
        }
    }
}

/// Default for [`JobCommandRetryConfig::lease_margin_ms`].
pub const DEFAULT_LEASE_MARGIN_MS: u64 = 2_000;

/// The job-command retry rule's one trade-off switch (`CAMUNDA_JOB_COMMAND_RETRY_*`).
///
/// Set it on the client with [`CamundaOptions::with_job_command_retry`](crate::CamundaOptions::with_job_command_retry)
/// or the environment, or per worker on [`JobWorkerConfig`](crate::JobWorkerConfig).
/// Precedence: per-worker option, explicit client config, environment, default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobCommandRetryConfig {
    /// `CAMUNDA_JOB_COMMAND_RETRY_UNFENCED` (`off` | `within-lease`, default `off`).
    pub unfenced_fail_and_error: UnfencedFailAndError,
    /// `CAMUNDA_JOB_COMMAND_RETRY_LEASE_MARGIN_MS` (default 2000): with `within-lease`,
    /// retries stop this long before the job's deadline.
    pub lease_margin_ms: u64,
}

impl Default for JobCommandRetryConfig {
    fn default() -> Self {
        JobCommandRetryConfig {
            unfenced_fail_and_error: UnfencedFailAndError::Off,
            lease_margin_ms: DEFAULT_LEASE_MARGIN_MS,
        }
    }
}

/// TLS / mutual-TLS configuration (`CAMUNDA_MTLS_*`).
///
/// A client certificate (`cert` + `key`) enables mutual TLS; a `ca` enables trusting a
/// private certificate authority. Inline PEM values take precedence over the `*_path`
/// file locations.
///
/// `Debug` is hand-written for the same reason as [`CamundaConfig`]'s: the inline PEM
/// fields carry private key material.
#[derive(Clone, Default)]
pub struct TlsConfig {
    /// Inline client-certificate PEM (`CAMUNDA_MTLS_CERT`).
    pub cert: Option<String>,
    /// Inline client-key PEM (`CAMUNDA_MTLS_KEY`).
    pub key: Option<String>,
    /// Inline CA-certificate PEM (`CAMUNDA_MTLS_CA`).
    pub ca: Option<String>,
    /// Path to a client-certificate PEM (`CAMUNDA_MTLS_CERT_PATH`).
    pub cert_path: Option<String>,
    /// Path to a client-key PEM (`CAMUNDA_MTLS_KEY_PATH`).
    pub key_path: Option<String>,
    /// Path to a CA-certificate PEM (`CAMUNDA_MTLS_CA_PATH`).
    pub ca_path: Option<String>,
    /// Passphrase for an encrypted client key (`CAMUNDA_MTLS_KEY_PASSPHRASE`).
    pub key_passphrase: Option<String>,
}

impl std::fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsConfig")
            // `cert` is redacted alongside `key`: operators routinely paste a combined
            // certificate-and-key PEM into `CAMUNDA_MTLS_CERT`, so the inline certificate
            // field cannot be assumed to hold public material only. The same argument
            // applies to `ca`: a CA *certificate* carries no private key, but this field is
            // not a parsed certificate — it is whatever string `CAMUNDA_MTLS_CA` was set to,
            // and the SDK does not inspect it before storing it. Redacting all three inline
            // PEM fields makes the property hold for the field rather than for the value an
            // operator was supposed to put in it.
            .field("cert", &Redacted(&self.cert))
            .field("key", &Redacted(&self.key))
            .field("ca", &Redacted(&self.ca))
            // Paths to TLS material are not the material, and they are the useful
            // diagnostic when a file cannot be read.
            .field("cert_path", &self.cert_path)
            .field("key_path", &self.key_path)
            .field("ca_path", &self.ca_path)
            .field("key_passphrase", &Redacted(&self.key_passphrase))
            .finish()
    }
}

impl TlsConfig {
    /// Whether any TLS material has been configured.
    pub fn is_configured(&self) -> bool {
        self.cert.is_some()
            || self.key.is_some()
            || self.ca.is_some()
            || self.cert_path.is_some()
            || self.key_path.is_some()
            || self.ca_path.is_some()
    }
}

/// What an initiating call does when the [`InitiationLimitConfig`] cap is reached
/// (`CAMUNDA_SDK_INITIATION_OVERFLOW`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InitiationOverflow {
    /// Fail at once with [`CamundaError::Backpressure`] (`FAIL_FAST`, the default; any
    /// unrecognised value also resolves here).
    #[default]
    FailFast,
    /// Wait up to [`InitiationLimitConfig::max_wait_ms`] for a slot, then fail with
    /// [`CamundaError::Backpressure`] (`BLOCK`).
    Block,
}

/// Optional client-side cap on the number of **initiating calls** (`createProcessInstance`,
/// `deployResource`, `publishMessage`, `broadcastSignal`) in flight at once. Disabled by
/// default, so initiating calls are not gated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InitiationLimitConfig {
    /// Maximum initiating calls in flight (`CAMUNDA_SDK_INITIATION_MAX_IN_FLIGHT`, default
    /// `0` = disabled; a negative or malformed value resolves to `0`). Capped at 10 000.
    pub max_in_flight: u32,
    /// What a call does when the cap is reached (`CAMUNDA_SDK_INITIATION_OVERFLOW`:
    /// `FAIL_FAST` (default) or `BLOCK`).
    pub overflow: InitiationOverflow,
    /// How long a `BLOCK` call waits for a slot, in milliseconds
    /// (`CAMUNDA_SDK_INITIATION_MAX_WAIT_MS`, default `0`; a malformed value resolves to `0`).
    pub max_wait_ms: u64,
}

impl InitiationLimitConfig {
    /// Resolve from environment variables (`CAMUNDA_SDK_INITIATION_*`).
    pub fn from_env() -> Self {
        Self::resolve(&env_lookup, &HashMap::new())
    }

    /// Resolve from environment variables, with `overrides` taking precedence.
    pub fn from_env_with_overrides(overrides: &HashMap<String, String>) -> Self {
        Self::resolve(&env_lookup, overrides)
    }

    /// Kept off [`CamundaConfig`] so that adding it does not break struct literals of that
    /// exhaustive public type; the client resolves it beside the config.
    pub(crate) fn resolve(
        env: &dyn Fn(&str) -> Option<String>,
        overrides: &HashMap<String, String>,
    ) -> Self {
        let get = |key: &str| -> Option<String> {
            overrides
                .get(key)
                .cloned()
                .or_else(|| env(key))
                .filter(|v| !v.is_empty())
        };
        InitiationLimitConfig {
            max_in_flight: lenient_u64(&get, "CAMUNDA_SDK_INITIATION_MAX_IN_FLIGHT")
                .min(u64::from(super::contract::SLOTS_LAST)) as u32,
            overflow: match get("CAMUNDA_SDK_INITIATION_OVERFLOW")
                .map(|v| v.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("block") => InitiationOverflow::Block,
                _ => InitiationOverflow::FailFast,
            },
            max_wait_ms: lenient_u64(&get, "CAMUNDA_SDK_INITIATION_MAX_WAIT_MS"),
        }
    }
}

/// Default job-worker settings sourced from `CAMUNDA_WORKER_*`. Used to seed
/// [`JobWorkerConfig`](super::job_worker::JobWorkerConfig) defaults.
#[derive(Debug, Clone)]
pub struct WorkerDefaults {
    /// Job activation timeout, in milliseconds (`CAMUNDA_WORKER_TIMEOUT`).
    pub timeout_ms: i64,
    /// Maximum concurrent jobs per worker (`CAMUNDA_WORKER_MAX_CONCURRENT_JOBS`).
    pub max_concurrent_jobs: i32,
    /// Long-poll request timeout, in milliseconds (`CAMUNDA_WORKER_REQUEST_TIMEOUT`).
    pub request_timeout_ms: i64,
    /// Worker name reported to the engine (`CAMUNDA_WORKER_NAME`).
    pub name: String,
    /// Maximum random startup delay, in seconds (`CAMUNDA_WORKER_STARTUP_JITTER_MAX_SECONDS`).
    pub startup_jitter_max_seconds: u64,
}

impl Default for WorkerDefaults {
    fn default() -> Self {
        WorkerDefaults {
            timeout_ms: 60_000,
            max_concurrent_jobs: 32,
            request_timeout_ms: 10_000,
            name: "rust-sdk-worker".to_string(),
            startup_jitter_max_seconds: 0,
        }
    }
}

impl CamundaConfig {
    /// Resolve configuration from process environment variables.
    pub fn from_env() -> Result<Self> {
        Self::resolve(&env_lookup, &HashMap::new())
    }

    /// Resolve configuration from environment variables, with `overrides` taking precedence.
    pub fn from_env_with_overrides(overrides: &HashMap<String, String>) -> Result<Self> {
        Self::resolve(&env_lookup, overrides)
    }

    pub(crate) fn resolve(
        env: &dyn Fn(&str) -> Option<String>,
        overrides: &HashMap<String, String>,
    ) -> Result<Self> {
        let get = |key: &str| -> Option<String> {
            overrides
                .get(key)
                .cloned()
                .or_else(|| env(key))
                .filter(|v| !v.is_empty())
        };

        // Base address: CAMUNDA_REST_ADDRESS, falling back to ZEEBE_REST_ADDRESS.
        let raw_address = get("CAMUNDA_REST_ADDRESS")
            .or_else(|| get("ZEEBE_REST_ADDRESS"))
            .unwrap_or_else(|| DEFAULT_REST_ADDRESS.to_string());
        // When truthy, use the configured address as-is (no `/v2` suffix appended).
        let rest_address_exact = parse_bool(&get, "CAMUNDA_REST_ADDRESS_EXACT", false);
        let rest_address = if rest_address_exact {
            raw_address.trim_end_matches('/').to_string()
        } else {
            normalize_rest_address(&raw_address)
        };

        let client_id = get("CAMUNDA_CLIENT_ID").or_else(|| get("CAMUNDA_CLIENT_AUTH_CLIENTID"));
        let client_secret =
            get("CAMUNDA_CLIENT_SECRET").or_else(|| get("CAMUNDA_CLIENT_AUTH_CLIENTSECRET"));
        let oauth_url = get("CAMUNDA_OAUTH_URL");

        let bearer_token = get("CAMUNDA_BEARER_TOKEN");

        // Strategy: explicit, otherwise inferred (OAuth creds present -> OAUTH, else a
        // bearer token present -> BEARER, else NONE).
        let auth_strategy = match get("CAMUNDA_AUTH_STRATEGY") {
            Some(s) => s.parse::<AuthStrategy>()?,
            None => {
                if oauth_url.is_some() && client_id.is_some() && client_secret.is_some() {
                    AuthStrategy::OAuth
                } else if bearer_token.is_some() {
                    AuthStrategy::Bearer
                } else {
                    AuthStrategy::None
                }
            }
        };

        let config = CamundaConfig {
            rest_address,
            rest_address_exact,
            auth_strategy,
            client_id,
            client_secret,
            oauth_url,
            token_audience: get("CAMUNDA_TOKEN_AUDIENCE"),
            oauth_scope: get("CAMUNDA_OAUTH_SCOPE"),
            oauth_cache_dir: get("CAMUNDA_OAUTH_CACHE_DIR"),
            basic_auth_username: get("CAMUNDA_BASIC_AUTH_USERNAME"),
            basic_auth_password: get("CAMUNDA_BASIC_AUTH_PASSWORD"),
            bearer_token,
            default_tenant_id: get("CAMUNDA_DEFAULT_TENANT_ID")
                .or_else(|| get("CAMUNDA_TENANT_ID")),
            backpressure_profile: match get("CAMUNDA_SDK_BACKPRESSURE_PROFILE") {
                Some(s) => s.parse::<BackpressureProfile>()?,
                None => BackpressureProfile::default(),
            },
            log_level: match get("CAMUNDA_SDK_LOG_LEVEL") {
                Some(s) => s.parse::<LogLevel>()?,
                None => LogLevel::default(),
            },
            eventual_poll_default_ms: parse_u64(
                &get,
                "CAMUNDA_SDK_EVENTUAL_POLL_DEFAULT_MS",
                10_000,
            )?,
            retry: RetryConfig {
                max_attempts: parse_u64(&get, "CAMUNDA_SDK_HTTP_RETRY_MAX_ATTEMPTS", 3)? as u32,
                base_delay_ms: parse_u64(&get, "CAMUNDA_SDK_HTTP_RETRY_BASE_DELAY_MS", 100)?,
                max_delay_ms: parse_u64(&get, "CAMUNDA_SDK_HTTP_RETRY_MAX_DELAY_MS", 2_000)?,
            },
            job_command_retry: JobCommandRetryConfig {
                unfenced_fail_and_error: match get("CAMUNDA_JOB_COMMAND_RETRY_UNFENCED") {
                    Some(s) => s.parse::<UnfencedFailAndError>()?,
                    None => UnfencedFailAndError::Off,
                },
                lease_margin_ms: parse_u64(
                    &get,
                    "CAMUNDA_JOB_COMMAND_RETRY_LEASE_MARGIN_MS",
                    DEFAULT_LEASE_MARGIN_MS,
                )?,
            },
            retry_unknown_outcome: parse_bool(&get, "CAMUNDA_SDK_RETRY_UNKNOWN_OUTCOME", false),
            retry_initiation_backpressure: parse_bool(
                &get,
                "CAMUNDA_SDK_INITIATION_RETRY_BACKPRESSURE",
                false,
            ),
            tls: TlsConfig {
                cert: get("CAMUNDA_MTLS_CERT"),
                key: get("CAMUNDA_MTLS_KEY"),
                ca: get("CAMUNDA_MTLS_CA"),
                cert_path: get("CAMUNDA_MTLS_CERT_PATH"),
                key_path: get("CAMUNDA_MTLS_KEY_PATH"),
                ca_path: get("CAMUNDA_MTLS_CA_PATH"),
                key_passphrase: get("CAMUNDA_MTLS_KEY_PASSPHRASE"),
            },
            worker_defaults: WorkerDefaults {
                timeout_ms: parse_u64(&get, "CAMUNDA_WORKER_TIMEOUT", 60_000)? as i64,
                max_concurrent_jobs: parse_u64(&get, "CAMUNDA_WORKER_MAX_CONCURRENT_JOBS", 32)?
                    as i32,
                request_timeout_ms: parse_u64(&get, "CAMUNDA_WORKER_REQUEST_TIMEOUT", 10_000)?
                    as i64,
                name: get("CAMUNDA_WORKER_NAME").unwrap_or_else(|| "rust-sdk-worker".to_string()),
                startup_jitter_max_seconds: parse_u64(
                    &get,
                    "CAMUNDA_WORKER_STARTUP_JITTER_MAX_SECONDS",
                    0,
                )?,
            },
            falcon: match get("CAMUNDA_FALCON") {
                Some(v) => !matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "0" | "off" | "false" | "no"
                ),
                None => true,
            },
            transport_pool: TransportPoolConfig {
                max_in_flight: parse_u64(&get, "CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT", 256)?
                    .clamp(1, 10_000) as u32,
                overflow: match get("CAMUNDA_SDK_HTTP_POOL_OVERFLOW") {
                    Some(v) => v.parse()?,
                    None => PoolOverflow::Block,
                },
                max_wait_ms: parse_u64(&get, "CAMUNDA_SDK_HTTP_POOL_MAX_WAIT_MS", 30_000)?
                    .min(600_000),
            },
        };

        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        match self.auth_strategy {
            AuthStrategy::OAuth => {
                if self.client_id.is_none()
                    || self.client_secret.is_none()
                    || self.oauth_url.is_none()
                {
                    return Err(CamundaError::config(
                        "OAUTH strategy requires CAMUNDA_CLIENT_ID, CAMUNDA_CLIENT_SECRET and CAMUNDA_OAUTH_URL",
                    ));
                }
            }
            AuthStrategy::Basic => {
                if self.basic_auth_username.is_none() || self.basic_auth_password.is_none() {
                    return Err(CamundaError::config(
                        "BASIC strategy requires CAMUNDA_BASIC_AUTH_USERNAME and CAMUNDA_BASIC_AUTH_PASSWORD",
                    ));
                }
            }
            AuthStrategy::Bearer => {
                if self
                    .bearer_token
                    .as_deref()
                    .is_none_or(|t| t.trim().is_empty())
                {
                    return Err(CamundaError::config(
                        "BEARER strategy requires CAMUNDA_BEARER_TOKEN (a static bearer token, e.g. the server's NANOBPM_API_TOKEN)",
                    ));
                }
            }
            AuthStrategy::None => {}
        }
        Ok(())
    }
}

fn env_lookup(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// Parse a non-empty numeric env var, falling back to `default` when unset.
fn parse_u64(get: &dyn Fn(&str) -> Option<String>, key: &str, default: u64) -> Result<u64> {
    match get(key) {
        Some(s) => s.trim().parse::<u64>().map_err(|_| {
            CamundaError::config(format!("{key} must be a non-negative integer, got {s:?}"))
        }),
        None => Ok(default),
    }
}

/// Parse a non-negative integer env var leniently: unset, negative or malformed is 0
/// (the Ada `initiation.*` resolution, where 0 means "off" / "no wait").
fn lenient_u64(get: &dyn Fn(&str) -> Option<String>, key: &str) -> u64 {
    get(key)
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Parse a boolean env var (`1/true/yes/on` → true, `0/false/no/off` → false),
/// falling back to `default` when unset or empty.
fn parse_bool(get: &dyn Fn(&str) -> Option<String>, key: &str, default: bool) -> bool {
    match get(key) {
        Some(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        None => default,
    }
}

/// Normalize a configured base address into a REST base path ending in `/v2`.
///
/// * trims a trailing slash
/// * appends `/v2` when not already present
fn normalize_rest_address(raw: &str) -> String {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.ends_with("/v2") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v2")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(pairs: &[(&str, &str)]) -> Result<CamundaConfig> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        // Use a closure env that returns nothing so only overrides apply.
        CamundaConfig::resolve(&|_| None, &map)
    }

    #[test]
    fn defaults_to_localhost_v2_none_auth() {
        let c = cfg(&[]).unwrap();
        assert_eq!(c.rest_address, "http://localhost:8080/v2");
        assert_eq!(c.auth_strategy, AuthStrategy::None);
    }

    #[test]
    fn appends_v2_suffix_once() {
        assert_eq!(normalize_rest_address("https://x.io"), "https://x.io/v2");
        assert_eq!(normalize_rest_address("https://x.io/"), "https://x.io/v2");
        assert_eq!(normalize_rest_address("https://x.io/v2"), "https://x.io/v2");
        assert_eq!(
            normalize_rest_address("https://x.io/v2/"),
            "https://x.io/v2"
        );
    }

    #[test]
    fn zeebe_rest_address_alias() {
        let c = cfg(&[("ZEEBE_REST_ADDRESS", "https://z.example")]).unwrap();
        assert_eq!(c.rest_address, "https://z.example/v2");
    }

    #[test]
    fn rest_address_exact_skips_v2_suffix() {
        let c = cfg(&[
            (
                "CAMUNDA_REST_ADDRESS",
                "https://gateway.example/api/camunda",
            ),
            ("CAMUNDA_REST_ADDRESS_EXACT", "true"),
        ])
        .unwrap();
        assert_eq!(c.rest_address, "https://gateway.example/api/camunda");
    }

    #[test]
    fn rest_address_exact_trims_trailing_slash_but_keeps_path() {
        let c = cfg(&[
            ("CAMUNDA_REST_ADDRESS", "https://gateway.example/custom/"),
            ("CAMUNDA_REST_ADDRESS_EXACT", "1"),
        ])
        .unwrap();
        assert_eq!(c.rest_address, "https://gateway.example/custom");
    }

    #[test]
    fn rest_address_exact_false_still_appends_v2() {
        let c = cfg(&[
            ("CAMUNDA_REST_ADDRESS", "https://x.io"),
            ("CAMUNDA_REST_ADDRESS_EXACT", "false"),
        ])
        .unwrap();
        assert_eq!(c.rest_address, "https://x.io/v2");
    }

    #[test]
    fn infers_oauth_from_credentials() {
        let c = cfg(&[
            ("CAMUNDA_OAUTH_URL", "https://login/oauth/token"),
            ("CAMUNDA_CLIENT_ID", "id"),
            ("CAMUNDA_CLIENT_SECRET", "secret"),
        ])
        .unwrap();
        assert_eq!(c.auth_strategy, AuthStrategy::OAuth);
    }

    #[test]
    fn oauth_requires_credentials() {
        let err = cfg(&[("CAMUNDA_AUTH_STRATEGY", "OAUTH")]).unwrap_err();
        assert!(matches!(err, CamundaError::Config(_)));
    }

    /// Every `CAMUNDA_*` variable whose name says it carries a credential, paired with a
    /// sentinel value and the config field it lands in. Driving the redaction tests off one
    /// table is what makes them class-scoped: a new credential variable is added here, and
    /// every assertion below covers it automatically.
    /// Why these assertions do not print the string they just scanned.
    ///
    /// A failure here means a credential survived redaction. Interpolating the rendered
    /// output into the panic message would then copy that credential into the CI log — the
    /// test would leak the secret it exists to catch, into a place that is kept and often
    /// world-readable. CodeQL flags it as cleartext logging of sensitive information, and
    /// it is right to. The variable name says which credential leaked, which is what a
    /// maintainer needs; reproducing it locally shows the rest.
    const DO_NOT_PRINT: &str =
        "rendered output withheld: it contains the credential that leaked; run the test locally";

    const SECRET_ENV: &[(&str, &str)] = &[
        ("CAMUNDA_CLIENT_SECRET", "SENTINEL-CLIENT-SECRET-d41d8c"),
        (
            "CAMUNDA_BASIC_AUTH_PASSWORD",
            "SENTINEL-BASIC-PASSWORD-9e107d",
        ),
        ("CAMUNDA_BEARER_TOKEN", "SENTINEL-BEARER-TOKEN-a87ff679"),
        ("CAMUNDA_MTLS_KEY", "SENTINEL-MTLS-KEY-e4d909c2"),
        ("CAMUNDA_MTLS_CERT", "SENTINEL-MTLS-CERT-0cc175b9"),
        // Not a credential by intent, but the field holds an unparsed user-supplied string:
        // a combined certificate-and-key PEM pasted here would carry a private key.
        ("CAMUNDA_MTLS_CA", "SENTINEL-MTLS-CA-8277e091"),
        (
            "CAMUNDA_MTLS_KEY_PASSPHRASE",
            "SENTINEL-MTLS-PASSPHRASE-92eb5f",
        ),
    ];

    /// A config with every credential variable set to its sentinel, plus enough
    /// non-credential context to check that readable fields stay readable.
    fn config_with_all_secrets() -> CamundaConfig {
        let mut pairs: Vec<(&str, &str)> = vec![
            ("CAMUNDA_REST_ADDRESS", "https://cluster.example"),
            ("CAMUNDA_AUTH_STRATEGY", "BASIC"),
            ("CAMUNDA_BASIC_AUTH_USERNAME", "demo-user"),
            ("CAMUNDA_MTLS_CA_PATH", "/etc/camunda/ca.pem"),
        ];
        pairs.extend(SECRET_ENV.iter().copied());
        cfg(&pairs).unwrap()
    }

    /// `CamundaConfig` is re-exported from the crate root and every client hands out a
    /// reference to its resolved config, so `{config:?}` is reachable from user code — and
    /// from any `#[derive(Debug)]` struct that embeds one. No credential may survive that
    /// formatting. Scanning the whole rendered string for every sentinel catches the class:
    /// a credential added to `SECRET_ENV` is covered without touching this test.
    #[test]
    fn debug_of_config_redacts_every_credential() {
        let config = config_with_all_secrets();
        let rendered = format!("{config:?}");
        for (var, sentinel) in SECRET_ENV {
            assert!(
                !rendered.contains(sentinel),
                "{var} leaked into CamundaConfig's Debug output ({DO_NOT_PRINT})"
            );
        }
    }

    /// `TlsConfig` is re-exported and formatted on its own too, so the property has to hold
    /// for the nested type directly, not only when it is reached through a `CamundaConfig`.
    #[test]
    fn debug_of_tls_config_redacts_key_material() {
        let tls = config_with_all_secrets().tls;
        let rendered = format!("{tls:?}");
        for (var, sentinel) in SECRET_ENV {
            assert!(
                !rendered.contains(sentinel),
                "{var} leaked into TlsConfig's Debug output ({DO_NOT_PRINT})"
            );
        }
    }

    /// Redaction must not cost the diagnostics the output exists for. Non-credential fields
    /// stay readable, and a redacted field still shows whether it was set — which is the
    /// part an operator debugging "why is auth failing" actually needs.
    #[test]
    fn debug_keeps_non_secret_fields_and_shows_presence() {
        let config = config_with_all_secrets();
        let rendered = format!("{config:?}");

        assert!(
            rendered.contains("https://cluster.example"),
            "the REST address is not a secret and must stay readable ({DO_NOT_PRINT})"
        );
        assert!(
            rendered.contains("demo-user"),
            "the basic-auth username is not a secret and must stay readable ({DO_NOT_PRINT})"
        );
        assert!(
            rendered.contains("/etc/camunda/ca.pem"),
            "a path to TLS material is not the material; it must stay readable ({DO_NOT_PRINT})"
        );
        assert!(
            rendered.contains("<redacted>"),
            "a set credential must still show as present ({DO_NOT_PRINT})"
        );

        // An unset credential reads as `None`, not as a redacted placeholder — otherwise
        // "configured but wrong" and "not configured" look identical in a debug line.
        let bare = cfg(&[("CAMUNDA_REST_ADDRESS", "https://cluster.example")]).unwrap();
        let bare_rendered = format!("{bare:?}");
        assert!(
            bare_rendered.contains("client_secret: None"),
            "an unset credential must read as None: {bare_rendered}"
        );
    }

    /// Redacting the dedicated credential fields is not enough on its own: both URL
    /// variables are accepted verbatim, and `https://user:password@host` is a legal value
    /// for either, so a password can arrive by a route that has nothing to do with
    /// `CAMUNDA_CLIENT_SECRET`. The host and path must survive, or the redaction costs the
    /// diagnostic the line exists for.
    #[test]
    fn debug_redacts_credentials_embedded_in_urls() {
        const URL_PASSWORD: &str = "SENTINEL-URL-PASSWORD-7d793037";
        let rest = format!("https://admin:{URL_PASSWORD}@cluster.example/v2");
        let oauth = format!("https://admin:{URL_PASSWORD}@login.example/oauth/token");
        let config = cfg(&[
            ("CAMUNDA_REST_ADDRESS", rest.as_str()),
            ("CAMUNDA_OAUTH_URL", oauth.as_str()),
            ("CAMUNDA_CLIENT_ID", "id"),
            ("CAMUNDA_CLIENT_SECRET", "secret"),
        ])
        .unwrap();

        let rendered = format!("{config:?}");
        assert!(
            !rendered.contains(URL_PASSWORD),
            "a password embedded in a URL leaked into Debug output ({DO_NOT_PRINT})"
        );
        assert!(
            rendered.contains("cluster.example") && rendered.contains("login.example"),
            "the host is the diagnostic and must survive redaction ({DO_NOT_PRINT})"
        );
    }

    /// URL parsers discard tab, carriage return and line feed wherever they occur, so
    /// `https:\n//user:password@host` is the URL `https://user:password@host`, and the
    /// config stores the value verbatim. A scheme separator split by one of those
    /// characters must not hide the userinfo from redaction.
    #[test]
    fn debug_redacts_userinfo_behind_a_split_scheme_separator() {
        const URL_PASSWORD: &str = "SENTINEL-URL-PASSWORD-7d793037";
        for split in ["https:\n//", "https:\t//", "https:/\r/", "https\n://"] {
            for var in ["CAMUNDA_REST_ADDRESS", "CAMUNDA_OAUTH_URL"] {
                let value = format!("{split}admin:{URL_PASSWORD}@cluster.example/v2");
                let config = cfg(&[(var, value.as_str())]).unwrap();
                let rendered = format!("{config:?}");
                assert!(
                    !rendered.contains(URL_PASSWORD),
                    "a password behind a split scheme separator leaked from {var} \
                     ({DO_NOT_PRINT})"
                );
                assert!(
                    rendered.contains("cluster.example"),
                    "the host is the diagnostic and must survive redaction ({DO_NOT_PRINT})"
                );
            }
        }
    }

    /// The HTTP client accepts far more spellings of a credential-bearing URL than the
    /// canonical `scheme://user:password@host`: missing or extra slashes after the scheme,
    /// backslashes in place of slashes, a mixed-case scheme, surrounding whitespace. The
    /// config stores the value verbatim, so redaction has to agree with the client's own URL
    /// parser about where the userinfo is, not with a hand-written idea of it.
    #[test]
    fn debug_redacts_userinfo_in_every_spelling_the_url_parser_accepts() {
        const URL_PASSWORD: &str = "SENTINEL-URL-PASSWORD-5b0c2e91";
        for prefix in [
            "https:/",
            "https:///",
            "https:////",
            "https:\\\\",
            "https:\\/",
            "https:/\\",
            "HTTPS://",
            "  https://",
        ] {
            for var in ["CAMUNDA_REST_ADDRESS", "CAMUNDA_OAUTH_URL"] {
                let value = format!("{prefix}admin:{URL_PASSWORD}@cluster.example/v2");
                // The point of the table is that the client accepts every spelling in it.
                assert!(
                    reqwest::Url::parse(value.trim()).is_ok_and(|u| u.password().is_some()),
                    "test premise: the URL parser must read a password in {prefix:?}"
                );
                let config = cfg(&[(var, value.as_str())]).unwrap();
                let rendered = format!("{config:?}");
                let pretty = format!("{config:#?}");
                for output in [&rendered, &pretty] {
                    assert!(
                        !output.contains(URL_PASSWORD),
                        "a password behind the {prefix:?} spelling leaked from {var} \
                         ({DO_NOT_PRINT})"
                    );
                    assert!(
                        output.contains("cluster.example"),
                        "the host is the diagnostic and must survive redaction ({DO_NOT_PRINT})"
                    );
                }
            }
        }
    }

    /// A value the parser rejects can still carry a password a human typed, and it is
    /// printed verbatim by a derived-style `Debug`. Anything that holds an `@` and does not
    /// parse to a host is withheld whole rather than guessed at.
    #[test]
    fn debug_withholds_unparseable_values_that_may_carry_userinfo() {
        const URL_PASSWORD: &str = "SENTINEL-URL-PASSWORD-9e4a7c13";
        for template in [
            // Invalid port: the parser rejects the whole URL.
            "https://admin:{pw}@cluster.example:notaport/v2",
            // No scheme: a scheme-relative reference and a bare userinfo-and-host.
            "//admin:{pw}@cluster.example/v2",
            "admin:{pw}@cluster.example",
        ] {
            for var in ["CAMUNDA_REST_ADDRESS", "CAMUNDA_OAUTH_URL"] {
                let value = template.replace("{pw}", URL_PASSWORD);
                let config = cfg(&[(var, value.as_str())]).unwrap();
                let rendered = format!("{config:?}");
                assert!(
                    !rendered.contains(URL_PASSWORD),
                    "a password in an unparseable {var} leaked ({DO_NOT_PRINT})"
                );
            }
        }
    }

    /// Values that carry no userinfo are rendered as typed, so values that are not URLs must
    /// render as themselves rather than vanish or come back normalised into something the
    /// operator never typed.
    #[test]
    fn url_redaction_leaves_everything_else_alone() {
        for untouched in [
            "https://cluster.example/v2",
            "http://localhost:8080/v2",
            "not a url at all",
            "",
            // An `@` outside the authority is part of the path, not userinfo.
            "https://cluster.example/v2/users/me@example.com",
        ] {
            assert_eq!(
                redact_userinfo(untouched),
                untouched,
                "a value with no embedded credentials must be left as-is"
            );
        }

        // Userinfo without a password, and a port, both still resolve to the host.
        assert_eq!(
            redact_userinfo("https://admin@cluster.example:8443/v2"),
            "https://<redacted>@cluster.example:8443/v2"
        );
    }

    #[test]
    fn basic_requires_username_password() {
        let err = cfg(&[("CAMUNDA_AUTH_STRATEGY", "BASIC")]).unwrap_err();
        assert!(matches!(err, CamundaError::Config(_)));
        let ok = cfg(&[
            ("CAMUNDA_AUTH_STRATEGY", "BASIC"),
            ("CAMUNDA_BASIC_AUTH_USERNAME", "demo"),
            ("CAMUNDA_BASIC_AUTH_PASSWORD", "demo"),
        ])
        .unwrap();
        assert_eq!(ok.auth_strategy, AuthStrategy::Basic);
    }

    #[test]
    fn bearer_explicit_with_token() {
        let c = cfg(&[
            ("CAMUNDA_AUTH_STRATEGY", "bearer"),
            ("CAMUNDA_BEARER_TOKEN", "tok"),
        ])
        .unwrap();
        assert_eq!(c.auth_strategy, AuthStrategy::Bearer);
        assert_eq!(c.bearer_token.as_deref(), Some("tok"));
    }

    #[test]
    fn bearer_inferred_from_token_alone() {
        let c = cfg(&[("CAMUNDA_BEARER_TOKEN", "tok")]).unwrap();
        assert_eq!(c.auth_strategy, AuthStrategy::Bearer);
    }

    #[test]
    fn oauth_inference_takes_precedence_over_bearer_token() {
        let c = cfg(&[
            ("CAMUNDA_CLIENT_ID", "id"),
            ("CAMUNDA_CLIENT_SECRET", "secret"),
            ("CAMUNDA_OAUTH_URL", "https://login.example/token"),
            ("CAMUNDA_BEARER_TOKEN", "tok"),
        ])
        .unwrap();
        assert_eq!(c.auth_strategy, AuthStrategy::OAuth);
    }

    #[test]
    fn bearer_without_token_is_a_config_error() {
        for pairs in [
            vec![("CAMUNDA_AUTH_STRATEGY", "BEARER")],
            vec![
                ("CAMUNDA_AUTH_STRATEGY", "BEARER"),
                ("CAMUNDA_BEARER_TOKEN", "  "),
            ],
        ] {
            let err = cfg(&pairs).unwrap_err();
            assert!(err.to_string().contains("CAMUNDA_BEARER_TOKEN"), "{err}");
        }
    }

    #[test]
    fn initiation_max_in_flight_is_clamped_to_the_kernel_cap() {
        let mut o = HashMap::new();
        o.insert(
            "CAMUNDA_SDK_INITIATION_MAX_IN_FLIGHT".to_string(),
            "20000".to_string(),
        );
        let c = InitiationLimitConfig::resolve(&|_| None, &o);
        assert_eq!(c.max_in_flight, super::super::contract::SLOTS_LAST);
    }
}
