//! The ergonomic [`CamundaClient`] facade over the generated low-level client.

use std::collections::HashMap;
use std::sync::Arc;

use camunda_orchestration_api_client::apis::configuration::Configuration;
use camunda_orchestration_api_client::apis::{
    clock_api, cluster_api, conditional_api, decision_definition_api, expression_api, job_api,
    message_api, probe_api, process_instance_api, resource_api, signal_api, variable_api,
};
use camunda_orchestration_api_client::models;

use super::auth::Authentication;
use super::backpressure::{
    is_backpressure_error, BackpressureManager, BackpressureState, PermitGuard,
};
use super::clock::{self, Clock};
use super::config::{CamundaConfig, JobCommandRetryConfig, UnfencedFailAndError};
use super::contract::{route_outcome, uses_backpressure_gate, OutcomeRoute, SignalClass};
use super::errors::{CamundaError, Result};
use super::eventual::ConsistencyOptions;
use super::falcon::{FalconCaps, FalconLinkConfig, FalconProducer};
use super::job_worker::{Job, JobAction, JobWorker, JobWorkerConfig, JobWorkerHandle};
use super::random::{self, Random};
use super::transport_pool::{self, TransportPool, TransportPoolStats};
use super::{retry, tls};

/// Lazily-resolved nanobpmn command-stream state, shared across client clones.
#[derive(Clone, Default)]
pub(crate) struct FalconState {
    /// `None` until first probe; `Some(None)` = stock Camunda, `Some(Some(_))` = nanobpmn (Falcon).
    caps: Arc<tokio::sync::OnceCell<Option<FalconCaps>>>,
    /// Shared create producer, built on first falcon create.
    producer: Arc<tokio::sync::OnceCell<Arc<FalconProducer>>>,
}

/// Options for constructing a [`CamundaClient`].
///
/// Non-exhaustive: construct with [`CamundaOptions::new`] and the `with_*` builders, so that
/// later additions here are not breaking changes for callers.
#[derive(Default)]
#[non_exhaustive]
pub struct CamundaOptions {
    /// Programmatic overrides for `CAMUNDA_*` configuration keys. These take precedence
    /// over environment variables.
    pub config: HashMap<String, String>,
    /// A pre-built `reqwest::Client` to use for all requests (including OAuth token
    /// fetches). When `None`, a default client is created.
    ///
    /// Under the `BEARER` auth strategy, a custom client must carry the
    /// `Authorization: Bearer <token>` header itself (e.g. via
    /// `reqwest::ClientBuilder::default_headers`): the SDK attaches the token to operations
    /// the spec marks unauthenticated (`/status`, `/topology`, …) only on the client it
    /// builds, and a Nano >= 0.16.0 gateway rejects those calls without it.
    pub http_client: Option<reqwest::Client>,
    /// The clock the client's cadence resolves through. When `None`, real time is used.
    pub clock: Option<Arc<dyn Clock>>,
    /// The source jitter is drawn from. When `None`, [`LiveRandom`](super::random::LiveRandom)
    /// is used.
    pub random: Option<Arc<dyn Random>>,
    /// Job-command retry rule. When set, it overrides `CAMUNDA_JOB_COMMAND_RETRY_*` from the
    /// environment (and from [`config`](Self::config)); a worker's own setting overrides it.
    pub job_command_retry: Option<JobCommandRetryConfig>,
    /// Whether non-idempotent calls are resent after an unknown outcome. When set, it
    /// overrides `CAMUNDA_SDK_RETRY_UNKNOWN_OUTCOME`; a per-call
    /// [`CreateProcessInstanceOptions::retry_unknown_outcome`] overrides it.
    pub retry_unknown_outcome: Option<bool>,
    /// Whether initiating calls are retried on 429 / 503. When set, it overrides
    /// `CAMUNDA_SDK_INITIATION_RETRY_BACKPRESSURE`; a per-call
    /// [`CreateProcessInstanceOptions::retry_initiation_backpressure`] overrides it.
    pub retry_initiation_backpressure: Option<bool>,
    /// Reconnect / give-up policy of the FALCON command-stream links (the create producer
    /// and every stream worker). When `None`, [`FalconLinkConfig::default`] applies.
    pub falcon_link: Option<FalconLinkConfig>,
}

impl CamundaOptions {
    /// Create empty options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a single `CAMUNDA_*` configuration override.
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.config.insert(key.into(), value.into());
        self
    }

    /// Use a custom `reqwest::Client`. See [`http_client`](Self::http_client) for the
    /// header a custom client must carry under the `BEARER` auth strategy.
    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// Resolve the client's cadence through `clock` instead of real time.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Draw jitter (retry backoff, worker startup delay, FALCON endpoint selection) from
    /// `random`. Pass a [`SeededRandom`](super::random::SeededRandom) to make it
    /// reproducible.
    pub fn with_random(mut self, random: Arc<dyn Random>) -> Self {
        self.random = Some(random);
        self
    }

    /// Set the job-command retry rule for unfenced fail / throw-error explicitly. Takes
    /// precedence over `CAMUNDA_JOB_COMMAND_RETRY_*`; a worker's own setting overrides it.
    pub fn with_job_command_retry(mut self, retry: JobCommandRetryConfig) -> Self {
        self.job_command_retry = Some(retry);
        self
    }

    /// Resend non-idempotent calls (`createProcessInstance`) after an unknown outcome
    /// (500/502/504, or a reset after sending). Off by default: such a call fails with
    /// [`CamundaError::OutcomeUnknown`]. Takes precedence over
    /// `CAMUNDA_SDK_RETRY_UNKNOWN_OUTCOME`.
    pub fn with_retry_unknown_outcome(mut self, retry: bool) -> Self {
        self.retry_unknown_outcome = Some(retry);
        self
    }

    /// Retry initiating calls (`createProcessInstance`, `deployResource`, `publishMessage`,
    /// `broadcastSignal`) when the server answers 429 / 503, with the normal retry backoff
    /// and budget. Off by default: such a call is sent once and fails with
    /// [`CamundaError::ServerBackpressure`]. Takes precedence over
    /// `CAMUNDA_SDK_INITIATION_RETRY_BACKPRESSURE`.
    pub fn with_retry_initiation_backpressure(mut self, retry: bool) -> Self {
        self.retry_initiation_backpressure = Some(retry);
        self
    }

    /// Set the reconnect / give-up policy of the FALCON command-stream links (backoff,
    /// failure limit, re-probe interval, stable-link threshold). `reprobe_ms: 0` stops a
    /// link from re-probing once it gives up.
    pub fn with_falcon_link(mut self, policy: FalconLinkConfig) -> Self {
        self.falcon_link = Some(policy);
        self
    }
}

/// Per-call options for [`CamundaClient::create_process_instance_with_options`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct CreateProcessInstanceOptions {
    /// Resend after an unknown outcome. `None` uses the client setting
    /// ([`CamundaConfig::retry_unknown_outcome`]); `Some` wins over it and the environment.
    pub retry_unknown_outcome: Option<bool>,
    /// Retry on 429 / 503. `None` uses the client setting
    /// ([`CamundaConfig::retry_initiation_backpressure`]); `Some` wins over it and the
    /// environment.
    pub retry_initiation_backpressure: Option<bool>,
}

impl CreateProcessInstanceOptions {
    /// Create empty options (the client settings apply).
    pub fn new() -> Self {
        Self::default()
    }

    /// Override whether this call is resent after an unknown outcome.
    pub fn with_retry_unknown_outcome(mut self, retry: bool) -> Self {
        self.retry_unknown_outcome = Some(retry);
        self
    }

    /// Override whether this call is retried when the server answers 429 / 503.
    pub fn with_retry_initiation_backpressure(mut self, retry: bool) -> Self {
        self.retry_initiation_backpressure = Some(retry);
        self
    }
}

/// The adapter around the kernel's client-scoped [`AuthBackoff`](super::contract::AuthBackoff):
/// a mutex, and the epoch that maps the client's monotonic clock onto the kernel's
/// wrapping millisecond clock.
#[derive(Debug)]
struct AuthBackoffGate {
    state: std::sync::Mutex<super::contract::AuthBackoff>,
    epoch: tokio::time::Instant,
    /// Woken when a rejection clears, so workers sleeping out an auth window resume.
    recovered: tokio::sync::Notify,
}

/// The outcome of an activation attempt under the auth admission check.
#[derive(Debug)]
pub(crate) enum Activation<T> {
    /// Admitted and sent.
    Ran(T),
    /// The client's credentials are held as rejected and this window's probe is taken:
    /// nothing was sent. Retry after `wait_ms` (or on recovery).
    AuthHeld { wait_ms: u64 },
    /// The caller's `abandon` signal fired while waiting for the backpressure permit:
    /// nothing was sent and no permit is held.
    Abandoned,
    /// Sent and rejected with 401/403. The rejection was recorded on the client-scoped
    /// auth window *before* the backpressure permit was released, so an activation queued
    /// behind that permit sees the window closed. `auth` is that single step's decision.
    Rejected {
        error: CamundaError,
        auth: super::contract::AuthOutput,
    },
}

impl AuthBackoffGate {
    fn new(epoch: tokio::time::Instant) -> Self {
        Self {
            state: std::sync::Mutex::new(super::contract::AuthBackoff::default()),
            epoch,
            recovered: tokio::sync::Notify::new(),
        }
    }

    /// `now` on the kernel's wrapping gate clock (`0 ..= GATE_MS_LAST`).
    fn now_ms(&self, now: tokio::time::Instant) -> u64 {
        let ms = now.saturating_duration_since(self.epoch).as_millis();
        (ms % (u128::from(super::contract::GATE_MS_LAST) + 1)) as u64
    }

    /// The clock is read while the state mutex is held, so timestamps reach the machine
    /// in transition order (a stale earlier reading would look like a clock wrap).
    fn step(
        &self,
        event: super::contract::AuthEvent,
        clock: &dyn Clock,
    ) -> super::contract::AuthOutput {
        let out = {
            let mut st = self.state.lock().unwrap();
            let now_ms = self.now_ms(clock.now());
            st.step(event, now_ms)
        };
        if out.log_recovered {
            tracing::info!("credentials accepted again; activation resumed");
            self.recovered.notify_waiters();
        }
        out
    }

    /// `Request_Ok`. Stepping a machine that is not rejected changes nothing, so only a
    /// rejected one is stepped.
    fn request_ok(&self, clock: &dyn Clock) {
        let mut st = self.state.lock().unwrap();
        if st.is_rejected() {
            let now_ms = self.now_ms(clock.now());
            let out = st.step(super::contract::AuthEvent::RequestOk, now_ms);
            drop(st);
            if out.log_recovered {
                tracing::info!("credentials accepted again; activation resumed");
                self.recovered.notify_waiters();
            }
        }
    }
}

/// The primary entry point of the SDK.
///
/// A `CamundaClient` is cheap to clone — clones share the same configuration,
/// HTTP client, OAuth token cache, and worker registry.
#[derive(Clone)]
pub struct CamundaClient {
    config: CamundaConfig,
    auth: Authentication,
    /// The HTTP client handed out by [`configuration`](Self::configuration) and used for
    /// token requests: not admitted through the transport pool.
    http: reqwest::Client,
    /// The transport pool (decision `transport.pool-overflow`): one per client, shared by
    /// its clones.
    pool: Arc<TransportPool>,
    /// The probe-answer pool: a second, small pool with its own connections, so an
    /// answer always progresses while pending probe creations fill `pool`.
    answer_pool: Arc<TransportPool>,
    /// The awaiting-create pool, sized like `pool` with its own connections: a REST
    /// `create_process_instance` with `await_completion` holds its admission until the
    /// instance finishes, while the same client's workers need `pool` to activate and
    /// complete the jobs it waits on.
    await_pool: Arc<TransportPool>,
    user_agent: String,
    bp: Arc<BackpressureManager>,
    workers: Arc<std::sync::Mutex<Vec<JobWorkerHandle>>>,
    falcon: FalconState,
    /// The command-stream connector, fixed at construction ([`CamundaClient::new`]);
    /// `None` keeps the client on REST.
    falcon_tls: Option<super::falcon::FalconTls>,
    /// Reconnect / give-up policy of every command-stream link this client opens.
    falcon_link: FalconLinkConfig,
    clock: Arc<dyn Clock>,
    random: Arc<dyn Random>,
    ledger: super::command_ledger::CommandLedger,
    /// The client-scoped "credentials rejected" state (`activate.auth-backoff`), shared by
    /// every worker of this client and cleared by any successful request.
    auth_backoff: Arc<AuthBackoffGate>,
    /// Whether `http` reports followed redirects (the SDK built it with
    /// [`observed_redirect_policy`]). A caller-supplied client may follow redirects
    /// unobserved, so its connect failures are never known to be pre-dispatch.
    observes_redirects: bool,
    /// The optional in-flight cap on initiating calls
    /// ([`InitiationLimitConfig`](super::config::InitiationLimitConfig)), shared by every
    /// clone of the client.
    initiation: Arc<InitiationGate>,
    /// The resolved initiation-limit settings (`CAMUNDA_SDK_INITIATION_*`).
    initiation_limit: super::config::InitiationLimitConfig,
}

/// The shared initiation limiter plus a notifier woken whenever a slot is released, so a
/// `BLOCK` waiter is admitted as soon as capacity frees rather than on a polling tick.
struct InitiationGate {
    limiter: std::sync::Mutex<super::contract::InitiationLimiter>,
    released: tokio::sync::Notify,
}

/// Build the kernel limiter for the resolved [`InitiationLimitConfig`]: a cap of 0 disables it.
fn initiation_limiter(
    cfg: &super::config::InitiationLimitConfig,
) -> super::contract::InitiationLimiter {
    use super::config::InitiationOverflow as O;
    use super::contract::{InitiationLimiter, InitiationOverflow};
    if cfg.max_in_flight == 0 {
        return InitiationLimiter::disabled();
    }
    let overflow = match cfg.overflow {
        O::FailFast => InitiationOverflow::FailFast,
        O::Block => InitiationOverflow::Block,
    };
    InitiationLimiter::new(cfg.max_in_flight, overflow, cfg.max_wait_ms)
}

/// An admitted initiating call's slot; releases it on drop. The flag is false when the
/// limiter is disabled (nothing was counted).
struct InitiationSlot(bool, Arc<InitiationGate>);

impl Drop for InitiationSlot {
    fn drop(&mut self) {
        if self.0 {
            self.1
                .limiter
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .release();
            // Wake one waiter per released slot: waking all of them would make every
            // waiter re-check capacity for a single slot (quadratic work under load).
            self.1.released.notify_one();
        }
    }
}

impl CamundaClient {
    /// Construct a client from environment variables only.
    pub fn from_env() -> Result<Self> {
        Self::new(CamundaOptions::new())
    }

    /// Construct a client from [`CamundaOptions`] (environment + overrides).
    pub fn new(options: CamundaOptions) -> Result<Self> {
        // Explicit job-command retry settings outrank the environment, so apply them as
        // overrides before parsing: an invalid env value they replace must not fail here.
        let mut overrides = options.config;
        if let Some(retry) = options.job_command_retry {
            let unfenced = match retry.unfenced_fail_and_error {
                UnfencedFailAndError::Off => "off",
                UnfencedFailAndError::WithinLease => "within-lease",
            };
            overrides.insert("CAMUNDA_JOB_COMMAND_RETRY_UNFENCED".into(), unfenced.into());
            overrides.insert(
                "CAMUNDA_JOB_COMMAND_RETRY_LEASE_MARGIN_MS".into(),
                retry.lease_margin_ms.to_string(),
            );
        }
        let mut config = CamundaConfig::from_env_with_overrides(&overrides)?;
        if let Some(retry) = options.job_command_retry {
            config.job_command_retry = retry;
        }
        if let Some(retry) = options.retry_unknown_outcome {
            config.retry_unknown_outcome = retry;
        }
        if let Some(retry) = options.retry_initiation_backpressure {
            config.retry_initiation_backpressure = retry;
        }
        let observes_redirects = options.http_client.is_none();
        let clock = options.clock.unwrap_or_else(clock::live_clock);
        let pool = Arc::new(TransportPool::new(&config.transport_pool, clock.clone()));
        let await_pool = Arc::new(TransportPool::new(&config.transport_pool, clock.clone()));
        let answer_pool = Arc::new(TransportPool::new(
            &super::config::TransportPoolConfig {
                max_in_flight: transport_pool::ANSWER_POOL_MAX_IN_FLIGHT,
                ..config.transport_pool
            },
            clock.clone(),
        ));
        // The Falcon command-stream connector must apply the same TLS policy as REST, so
        // it is built here from the material the REST client was built from (read once:
        // a later rotation of the files cannot split the two transports). A
        // caller-supplied client carries a TLS policy the SDK cannot see, so it gets no
        // `wss://` connector and an `https://` gateway stays on REST.
        let (http, falcon_tls) = match options.http_client {
            Some(client) => {
                let falcon_tls = super::falcon::FalconTls::for_address(
                    &config.rest_address,
                    &tls::TlsMaterial::default(),
                )
                .filter(|t| !t.is_tls());
                // Calls are still admitted through the pools; the caller's client decides
                // its own connections.
                pool.set_wire_client(client.clone());
                answer_pool.set_wire_client(client.clone());
                await_pool.set_wire_client(client.clone());
                (client, falcon_tls)
            }
            None => {
                let material = tls::TlsMaterial::resolve(&config.tls)?;
                let builder = |same_origin_only: bool| -> Result<reqwest::ClientBuilder> {
                    tls::apply_material(
                        bearer_default_headers(
                            // HTTP/1.1 only: the transport pool counts one call per
                            // connection, so another crate in the build enabling reqwest's
                            // `http2` feature must not multiplex calls onto one socket.
                            reqwest::Client::builder()
                                .http1_only()
                                .redirect(observed_redirect_policy(same_origin_only)),
                            &config,
                        )?,
                        &material,
                    )
                };
                let http = builder(false)?.build().map_err(CamundaError::Network)?;
                // Sized from the in-flight cap (one HTTP/1.1 connection per call on the
                // wire), never from a library default; idle connections are kept alive
                // and reused, and a new one opens only when the pool grants it.
                for p in [&pool, &answer_pool, &await_pool] {
                    // Same-origin redirects only: the pool counts this client's connections
                    // to one origin, and the HTTP library keys its idle connections by
                    // origin, so a socket to another origin would go uncounted (or wait for
                    // a connection that can never serve it).
                    p.set_wire_client(
                        builder(true)?
                            .pool_max_idle_per_host(p.max_connections() as usize)
                            .connector_layer(p.connect_gate())
                            .build()
                            .map_err(CamundaError::Network)?,
                    );
                }
                let falcon_tls = if config.falcon {
                    super::falcon::FalconTls::for_address(&config.rest_address, &material)
                } else {
                    None
                };
                (http, falcon_tls)
            }
        };
        let auth = Authentication::from_config(&config, http.clone(), clock.clone());
        let auth_backoff = Arc::new(AuthBackoffGate::new(clock.now()));
        let initiation_limit =
            super::config::InitiationLimitConfig::from_env_with_overrides(&overrides);
        let initiation = Arc::new(InitiationGate {
            limiter: std::sync::Mutex::new(initiation_limiter(&initiation_limit)),
            released: tokio::sync::Notify::new(),
        });
        let bp = Arc::new(BackpressureManager::new(
            config.backpressure_profile,
            clock.clone(),
        ));
        Ok(CamundaClient {
            config,
            auth,
            http,
            pool,
            answer_pool,
            await_pool,
            user_agent: format!(
                "camunda-orchestration-sdk-rust/{}",
                env!("CARGO_PKG_VERSION")
            ),
            bp,
            workers: Arc::new(std::sync::Mutex::new(Vec::new())),
            falcon: FalconState::default(),
            falcon_tls,
            falcon_link: options.falcon_link.unwrap_or_default(),
            clock,
            random: options.random.unwrap_or_else(random::live_random),
            ledger: Default::default(),
            auth_backoff,
            observes_redirects,
            initiation,
            initiation_limit,
        })
    }

    /// Apply one event to the client-scoped auth backoff machine
    /// ([`contract::AuthBackoff`](super::contract::AuthBackoff)) at the clock's current time.
    pub(crate) fn auth_backoff_step(
        &self,
        event: super::contract::AuthEvent,
    ) -> super::contract::AuthOutput {
        self.auth_backoff.step(event, self.clock.as_ref())
    }

    /// A future that completes when the client's credentials rejection clears. Create
    /// (and `enable`) it before observing the auth state so a recovery in between is
    /// not missed.
    pub(crate) fn auth_recovered(&self) -> tokio::sync::futures::Notified<'_> {
        self.auth_backoff.recovered.notified()
    }

    /// `Request_Ok` on the auth backoff: any successful request clears a credentials
    /// rejection for every worker of this client.
    fn record_request_ok(&self) {
        self.auth_backoff.request_ok(self.clock.as_ref());
    }

    pub(crate) fn command_ledger(&self) -> &super::command_ledger::CommandLedger {
        &self.ledger
    }

    /// The resolved configuration.
    pub fn config(&self) -> &CamundaConfig {
        &self.config
    }

    /// The clock this client's cadence resolves through.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// The reconnect / give-up policy of this client's command-stream links.
    pub(crate) fn falcon_link(&self) -> FalconLinkConfig {
        self.falcon_link
    }

    /// The source this client draws jitter from.
    pub fn random(&self) -> &Arc<dyn Random> {
        &self.random
    }

    /// The authentication handler.
    pub fn auth(&self) -> &Authentication {
        &self.auth
    }

    /// Install a formatting `tracing` subscriber filtered to the configured
    /// `CAMUNDA_SDK_LOG_LEVEL`. No-op if a global subscriber is already set or logging is
    /// off. Returns `true` if this call installed the subscriber.
    ///
    /// Events emitted during construction (such as the weak mTLS key warning) happen
    /// before this can run. To see them, call [`crate::logging::try_init`] with the
    /// configured level (or install your own subscriber) before `CamundaClient::new`.
    pub fn init_logging(&self) -> bool {
        super::logging::try_init(self.config.log_level)
    }

    /// A snapshot of the adaptive backpressure controller's state, for observability.
    pub fn backpressure_state(&self) -> BackpressureState {
        self.bp.state()
    }

    /// Apply the configured default tenant id to an optional tenant value, leaving an
    /// explicitly-provided value untouched.
    pub(crate) fn with_default_tenant(
        &self,
        provided: Option<models::TenantId>,
    ) -> Option<models::TenantId> {
        apply_default_tenant(provided, &self.config)
    }

    /// Run an ordinary operation under the transient retry policy. It is `Exempt` in the
    /// kernel's `Route_Outcome`: it takes no backpressure permit and its outcome does not
    /// move the gate, which only activations use.
    pub(crate) async fn guarded<T: 'static, F, Fut>(&self, op: F) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        self.guarded_on(SignalClass::Exempt, &self.pool, op).await
    }

    /// [`Self::guarded`] for a call that holds its admission until other calls on this
    /// client finish (`create_probe` waits for its probe to be activated and answered):
    /// it is admitted through the awaiting pool, so it cannot fill the main pool those
    /// calls need, also at a cap of 1.
    pub(crate) async fn guarded_awaiting<T: 'static, F, Fut>(&self, op: F) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        self.guarded_on(SignalClass::Exempt, &self.await_pool, op)
            .await
    }

    /// The HTTP permit a call of `class` runs under: only a class whose outcomes
    /// `Route_Outcome` sends to the HTTP gate takes one.
    async fn gate_permit(&self, class: SignalClass) -> Result<Option<PermitGuard>> {
        match route_outcome(class) {
            OutcomeRoute::HttpGate => self.bp.acquire_guard().await.map(Some),
            OutcomeRoute::Caller | OutcomeRoute::None => Ok(None),
        }
    }

    /// Record a call's outcome where `Route_Outcome` sends it.
    fn record_outcome<T>(&self, class: SignalClass, result: &Result<T>) {
        if result.is_ok() {
            self.record_request_ok();
        }
        if route_outcome(class) != OutcomeRoute::HttpGate {
            return;
        }
        match result {
            Ok(_) => self.bp.record_healthy_hint(),
            Err(e) if is_backpressure_error(e) => self.bp.record_backpressure(),
            Err(_) => {}
        }
    }

    async fn guarded_on<T: 'static, F, Fut>(
        &self,
        class: SignalClass,
        pool: &Arc<TransportPool>,
        op: F,
    ) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let _permit = self.gate_permit(class).await?;
        let result = retry::with_retry(
            &self.config.retry,
            self.clock.as_ref(),
            self.random.as_ref(),
            &|| Self::admit_on(pool, op()),
        )
        .await;
        self.record_outcome(class, &result);
        result
    }

    /// Run an initiating call (`deployResource`, `publishMessage`, `broadcastSignal`) under
    /// the initiation limiter and [`retry::with_retry_initiating`]: a 429 / 503 is
    /// sent once and fails with [`CamundaError::ServerBackpressure`] unless
    /// [`CamundaConfig::retry_initiation_backpressure`] is on.
    pub(crate) async fn guarded_initiating<T: 'static, F, Fut>(&self, op: F) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let _slot = self.admit_initiation().await?;
        let result = retry::with_retry_initiating(
            &self.config.retry,
            self.clock.as_ref(),
            self.random.as_ref(),
            self.config.retry_initiation_backpressure,
            &|| self.on_wire(op()),
        )
        .await;
        self.record_outcome(SignalClass::Initiation, &result);
        result
    }

    /// Admit one initiating call under the client's initiation limiter
    /// ([`CamundaClient::initiation_limit`]). Disabled (the default), every call is
    /// admitted. At the cap, `FAIL_FAST` fails at once and `BLOCK` waits up to
    /// `max_wait_ms` for a slot; both fail with [`CamundaError::Backpressure`]. The slot
    /// is released when the returned guard drops.
    async fn admit_initiation(&self) -> Result<InitiationSlot> {
        use super::contract::InitiationAdmission as A;
        let limit = self.initiation_limit;
        let mut start = None;
        // Set when this call consumed a release wake; if it then gives up, it passes the
        // wake on so the released slot is not stranded with waiters still queued.
        let mut woken = false;
        loop {
            // Register for the release notification before checking capacity, so a slot
            // freed between the check and the wait still wakes this call.
            let released = self.initiation.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            // The first attempt has waited 0 ms by definition: measuring it against the
            // clock could reject a zero-budget BLOCK call before capacity is even checked.
            let waited_ms = match start {
                None => {
                    start = Some(self.clock.now());
                    0
                }
                Some(s) => self.clock.now().saturating_duration_since(s).as_millis() as u64,
            };
            let admission = self
                .initiation
                .limiter
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .acquire(waited_ms);
            match admission {
                A::Admitted => {
                    return Ok(InitiationSlot(
                        limit.max_in_flight > 0,
                        self.initiation.clone(),
                    ))
                }
                A::Rejected => {
                    if woken {
                        self.initiation.released.notify_one();
                    }
                    return Err(CamundaError::Backpressure(format!(
                        "initiation limit reached: {} initiating calls in flight (CAMUNDA_SDK_INITIATION_MAX_IN_FLIGHT)",
                        limit.max_in_flight
                    )));
                }
                A::Wait => {
                    // Wake on a release or at the deadline, whichever is first; the next
                    // pass re-checks capacity, and the kernel rejects once the deadline has
                    // passed. One timer per wait: no polling while capacity is unchanged.
                    let step = limit.max_wait_ms.saturating_sub(waited_ms).max(1);
                    tokio::select! {
                        biased;
                        _ = released => { woken = true; }
                        _ = self.clock.sleep(std::time::Duration::from_millis(step)) => {}
                    }
                }
            }
        }
    }

    /// The resolved client-side initiation limit (`CAMUNDA_SDK_INITIATION_*`).
    pub fn initiation_limit(&self) -> super::config::InitiationLimitConfig {
        self.initiation_limit
    }

    /// Run a **non-idempotent** ordinary operation exactly once, *without* the
    /// transient-retry policy.
    ///
    /// Use this for mutations that must not be auto-retried on an unknown outcome — a
    /// retry after a lost 5xx/network response would apply the effect twice.
    pub(crate) async fn guarded_once<T: 'static, Fut>(&self, op: Fut) -> Result<T>
    where
        Fut: std::future::Future<Output = Result<T>>,
    {
        let result = self.on_wire(op).await;
        self.record_outcome(SignalClass::Exempt, &result);
        result
    }

    /// One activation attempt for the worker poll loop: the HTTP gate's permit cap and
    /// outcome tracking apply, but the gate's backoff-at-floor sleep does not — the
    /// poll loop has already waited its own `activate.error-backoff` delay.
    /// Without `skip_backoff` that sleep applies too.
    #[cfg(test)]
    async fn guarded_activation<T: 'static, Fut>(&self, skip_backoff: bool, op: Fut) -> Result<T>
    where
        Fut: std::future::Future<Output = Result<T>>,
    {
        match self.admitted_activation(skip_backoff, false, op).await? {
            Activation::Ran(v) => Ok(v),
            Activation::AuthHeld { .. } | Activation::Rejected { .. } | Activation::Abandoned => {
                unreachable!("auth admission was not requested and nothing abandons")
            }
        }
    }

    /// Test-only: the client's backpressure gate, so a test can saturate it.
    #[cfg(test)]
    pub(crate) fn test_backpressure(&self) -> &Arc<BackpressureManager> {
        &self.bp
    }

    /// Wait for a backpressure permit, then (when `auth_probe`) take the client-scoped
    /// `activate.auth-backoff` probe *after* that wait, so an activation queued behind the
    /// permit never dispatches on admission that went stale while it waited. A denied
    /// probe releases the permit and returns [`Activation::AuthHeld`] without running `op`.
    #[cfg(test)]
    async fn admitted_activation<T: 'static, Fut>(
        &self,
        skip_backoff: bool,
        auth_probe: bool,
        op: Fut,
    ) -> Result<Activation<T>>
    where
        Fut: std::future::Future<Output = Result<T>>,
    {
        self.admitted_activation_or_abandon(skip_backoff, auth_probe, std::future::pending(), op)
            .await
    }

    /// [`admitted_activation`](Self::admitted_activation) whose permit wait ends early
    /// when `abandon` resolves first, returning [`Activation::Abandoned`] without sending.
    /// Only the waits *before* the request starts (the backpressure permit and the transport
    /// admission) race `abandon`: once the request starts, it always runs to completion,
    /// since a sent activation may already have activated jobs.
    async fn admitted_activation_or_abandon<T: 'static, Fut, A>(
        &self,
        skip_backoff: bool,
        auth_probe: bool,
        abandon: A,
        op: Fut,
    ) -> Result<Activation<T>>
    where
        Fut: std::future::Future<Output = Result<T>>,
        A: std::future::Future<Output = ()>,
    {
        let acquire = async {
            if skip_backoff {
                self.bp.acquire_guard_without_backoff().await
            } else {
                self.bp.acquire_guard().await
            }
        };
        tokio::pin!(abandon);
        // `biased`: a permit that is already available wins over an abandon signal.
        let permit = tokio::select! {
            biased;
            permit = acquire => permit?,
            () = abandon.as_mut() => return Ok(Activation::Abandoned),
        };
        // Set once the request itself starts (its transport admission was granted): from
        // then on it runs to completion, since a sent activation may have activated jobs.
        let started = std::sync::atomic::AtomicBool::new(false);
        // The auth probe and the rejection bookkeeping run inside the transport lease: an
        // activation queued for transport admission checks the auth window current at
        // dispatch, and a 401/403 closes the window before the transport slot is freed.
        let wire = self.on_wire(async {
            started.store(true, std::sync::atomic::Ordering::Release);
            if auth_probe {
                let probe = self.auth_backoff_step(super::contract::AuthEvent::Probe);
                if !probe.probe_allowed {
                    return Ok(Activation::AuthHeld {
                        wait_ms: probe.wait_ms,
                    });
                }
            }
            match op.await {
                Ok(v) => Ok(Activation::Ran(v)),
                Err(error)
                    if auth_probe
                        && super::job_worker::classify_poll_error(&error)
                            == super::contract::ActivateErrorClass::Auth =>
                {
                    let auth = self.auth_backoff_step(super::contract::AuthEvent::Rejected);
                    Ok(Activation::Rejected { error, auth })
                }
                Err(e) => Err(e),
            }
        });
        tokio::pin!(wire);
        // The wait for transport admission stays abandonable; the race stops only when the
        // request itself starts, so a started request is never dropped.
        let outcome = std::future::poll_fn(|cx| {
            if let std::task::Poll::Ready(out) = std::future::Future::poll(wire.as_mut(), cx) {
                return std::task::Poll::Ready(Some(out));
            }
            if !started.load(std::sync::atomic::Ordering::Acquire)
                && std::future::Future::poll(abandon.as_mut(), cx).is_ready()
            {
                return std::task::Poll::Ready(None);
            }
            std::task::Poll::Pending
        })
        .await;
        let Some(outcome) = outcome else {
            drop(permit);
            return Ok(Activation::Abandoned);
        };
        match &outcome {
            // Held, rejected or abandoned: not an outcome of a sent activation.
            Ok(
                Activation::AuthHeld { .. } | Activation::Rejected { .. } | Activation::Abandoned,
            ) => {}
            _ => self.record_outcome(SignalClass::Activation, &outcome),
        }
        drop(permit);
        outcome
    }

    /// Run a job command (complete / fail / throw error) under the job-command retry rule
    /// ([`retry::run_job_command`]). Like other drain operations it bypasses the
    /// backpressure gate.
    pub(crate) async fn job_command<F, Fut>(
        &self,
        job_key: &str,
        policy: retry::JobCommandPolicy,
        op: F,
    ) -> retry::JobCommandOutcome
    where
        F: FnMut(retry::SendCutoff) -> Fut,
        Fut: std::future::Future<Output = Result<retry::Attempt>>,
    {
        // `Uses_Backpressure_Gate`: false for every settling command, so work drains while
        // the gate sheds new load.
        let _permit = if uses_backpressure_gate(policy.kind.rpc()) {
            match self.bp.acquire_guard().await {
                Ok(permit) => Some(permit),
                Err(e) => return retry::JobCommandOutcome::Failed(e),
            }
        } else {
            None
        };
        retry::run_job_command(
            &self.config.retry,
            self.clock.as_ref(),
            self.random.as_ref(),
            job_key,
            policy,
            op,
        )
        .await
    }

    /// [`job_command`](Self::job_command) for a REST command: each attempt is admitted
    /// through the transport pool. Command-stream (WebSocket) commands use
    /// `job_command` directly and never take a REST slot.
    pub(crate) async fn rest_job_command<F, Fut>(
        &self,
        job_key: &str,
        policy: retry::JobCommandPolicy,
        mut op: F,
    ) -> retry::JobCommandOutcome
    where
        F: FnMut(retry::SendCutoff) -> Fut,
        Fut: std::future::Future<Output = Result<retry::Attempt>>,
    {
        // A lease-bound retry must never go out past its cut-off, also not on a kept-alive
        // connection returned to the idle pool after it: the send is dropped there.
        self.job_command(job_key, policy, |cutoff| {
            // Boxed: the attempt future is large, and nesting it inline overflows the stack
            // of a debug-build worker task.
            let attempt = Box::pin(op(cutoff));
            let pool = self.pool.clone();
            async move {
                let admitted = pool
                    .admit(async move {
                        match transport_pool::until_send_cutoff(attempt).await {
                            Ok(attempt) => attempt,
                            Err(transport_pool::PastSendCutoff) => Ok(retry::Attempt::PastCutoff),
                        }
                    })
                    .await;
                match admitted {
                    Ok(attempt) => attempt,
                    // The pool rejected the command locally: it was never sent
                    // (decision `transport.pool-rejected-command`).
                    Err(rejected) => Ok(retry::Attempt::PoolRejected(rejected)),
                }
            }
        })
        .await
    }

    /// The retry policy for a job command issued directly through the client, where the
    /// job's deadline is unknown (so `within-lease` cannot apply).
    fn direct_policy(&self, kind: retry::JobCommandKind, fenced: bool) -> retry::JobCommandPolicy {
        retry::JobCommandPolicy {
            kind,
            fenced,
            retry: self.config.job_command_retry,
            deadline_ms: None,
            prior: None,
        }
    }

    /// Build a generated-client [`Configuration`] with the base URL set and the current
    /// authentication applied (refreshing the OAuth token if needed).
    ///
    /// Use this to call generated operations that the facade does not yet wrap:
    ///
    /// ```no_run
    /// # use camunda_orchestration_sdk::CamundaClient;
    /// use camunda_orchestration_sdk::client::apis::authentication_api;
    /// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let client = CamundaClient::from_env()?;
    /// let cfg = client.configuration().await?;
    /// let me = authentication_api::get_authentication(&cfg).await?;
    /// # let _ = me;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn configuration(&self) -> Result<Configuration> {
        let mut cfg = Configuration {
            base_path: self.config.rest_address.clone(),
            rest_address_exact: self.config.rest_address_exact,
            user_agent: Some(self.user_agent.clone()),
            client: self.http.clone(),
            basic_auth: None,
            oauth_access_token: None,
            bearer_access_token: None,
            api_key: None,
        };
        self.auth.apply(&mut cfg).await?;
        // Inside an admitted call the request is ready for the wire now: it goes on the
        // pooled client, and its queued time ends here.
        if let Some(client) = transport_pool::wire_client(self.clock.as_ref()) {
            cfg.client = client;
        }
        Ok(cfg)
    }

    /// A snapshot of this client's HTTP transport pool: the in-flight cap, calls and
    /// connections in use, reconnects, and the last call's `queued_ms` / `server_ms`.
    pub fn transport_pool_stats(&self) -> TransportPoolStats {
        self.pool.stats()
    }

    /// Run one REST call (one attempt) under the transport pool. A call that returns a
    /// streaming [`reqwest::Response`] keeps its admission until the body is done.
    async fn on_wire<T: 'static, Fut>(&self, call: Fut) -> Result<T>
    where
        Fut: std::future::Future<Output = Result<T>>,
    {
        Self::admit_on(&self.pool, call).await
    }

    async fn admit_on<T: 'static, Fut>(pool: &Arc<TransportPool>, call: Fut) -> Result<T>
    where
        Fut: std::future::Future<Output = Result<T>>,
    {
        pool.admit(async {
            let mut out = Some(call.await);
            if let Some(slot) = (&mut out as &mut dyn std::any::Any)
                .downcast_mut::<Option<Result<reqwest::Response>>>()
            {
                *slot = match slot.take() {
                    Some(Ok(response)) => Some(Ok(transport_pool::hold_until_body_done(response))),
                    other => other,
                };
            }
            out.expect("the call's result is put back")
        })
        .await?
    }

    // --- Ergonomic operation wrappers ---------------------------------------

    /// Fetch the cluster topology.
    pub async fn topology(&self) -> Result<models::TopologyResponse> {
        self.guarded(|| async {
            let cfg = self.configuration().await?;
            Ok(cluster_api::get_topology(&cfg).await?)
        })
        .await
    }

    /// Add a relative offset to the cluster's internal clock (`POST /clock/add`).
    ///
    /// Unlike most operations this is **not idempotent** — each call shifts the clock by
    /// the supplied offset — so it deliberately runs *without*
    /// the transient-retry policy (`Self::guarded_once`). Auto-retrying a lost 5xx or
    /// network response would risk applying the offset twice. Callers that want at-least /
    /// exactly-once semantics must handle an uncertain outcome themselves (e.g. by reading
    /// the clock back).
    pub async fn add_clock(
        &self,
        params: clock_api::AddClockParams,
    ) -> Result<models::ClockResult> {
        self.guarded_once(async move {
            // Build the configuration (which refreshes the OAuth token if needed) *after*
            // the permit is acquired, so a request queued behind a capped gate does not
            // send a token that expired while it waited.
            let cfg = self.configuration().await?;
            Ok(clock_api::add_clock(&cfg, params).await?)
        })
        .await
    }

    /// Probe the gateway once for nanobpmn command-stream support. Returns `None` for
    /// stock Camunda (or when disabled by config). Cached for the client's lifetime.
    pub(crate) async fn falcon_caps(&self) -> Option<&FalconCaps> {
        if !self.config.falcon {
            return None;
        }
        // Discovery is a REST call (`GET /topology`): it goes through the transport pool
        // on the pooled client like any other. A rejection at the cap is not cached, so a
        // later call probes again.
        self.falcon
            .caps
            .get_or_try_init(|| {
                self.pool.admit(async {
                    let client = transport_pool::wire_client(self.clock.as_ref())
                        .unwrap_or_else(|| self.http.clone());
                    super::falcon::detect(
                        &self.config.rest_address,
                        self.config.rest_address_exact,
                        &client,
                        self.auth.static_bearer_token(),
                        self.falcon_tls.clone(),
                    )
                    .await
                })
            })
            .await
            .ok()?
            .as_ref()
    }

    /// The shared, lazily-built falcon create producer (one persistent, failover-capable
    /// link per client, dialing the cluster's command-stream directory).
    async fn falcon_producer(&self, caps: &FalconCaps) -> Result<&Arc<FalconProducer>> {
        let endpoints = caps.endpoints.clone();
        let tls = caps.tls.clone();
        self.falcon
            .producer
            .get_or_try_init(|| async {
                FalconProducer::start(
                    endpoints,
                    self.random.clone(),
                    self.auth.static_bearer_token().map(str::to_owned),
                    tls,
                    self.falcon_link,
                )
                .await
            })
            .await
    }

    /// Create (start) a process instance. The configured default tenant id is applied when
    /// the instruction does not already specify one.
    ///
    /// A **429 / 503** is not retried by default: the call is sent once and fails with
    /// [`CamundaError::ServerBackpressure`]. Opt in to retrying it with
    /// [`CamundaOptions::with_retry_initiation_backpressure`],
    /// `CAMUNDA_SDK_INITIATION_RETRY_BACKPRESSURE`, or per call. A connect failure before
    /// sending is retried. An **unknown outcome** (500/502/504, or a timeout or reset after sending) is not
    /// resent, since the instance may already exist: the call fails with
    /// [`CamundaError::OutcomeUnknown`]. Opt in to resending with
    /// [`CamundaOptions::with_retry_unknown_outcome`], `CAMUNDA_SDK_RETRY_UNKNOWN_OUTCOME`,
    /// or per call with [`Self::create_process_instance_with_options`].
    pub async fn create_process_instance(
        &self,
        instruction: models::ProcessInstanceCreationInstruction,
    ) -> Result<models::CreateProcessInstanceResult> {
        // Injection is idempotent; `_with_options` applies it too.
        let instruction = self.inject_instance_tenant(instruction);
        self.create_process_instance_with_options(
            instruction,
            CreateProcessInstanceOptions::default(),
        )
        .await
    }

    /// [`Self::create_process_instance`] with per-call options; a per-call
    /// `retry_unknown_outcome` or `retry_initiation_backpressure` wins over the client
    /// setting and the environment.
    pub async fn create_process_instance_with_options(
        &self,
        instruction: models::ProcessInstanceCreationInstruction,
        options: CreateProcessInstanceOptions,
    ) -> Result<models::CreateProcessInstanceResult> {
        let retry_unknown_outcome = options
            .retry_unknown_outcome
            .unwrap_or(self.config.retry_unknown_outcome);
        let retry_backpressure = options
            .retry_initiation_backpressure
            .unwrap_or(self.config.retry_initiation_backpressure);
        let instruction = self.inject_instance_tenant(instruction);
        // An awaiting create holds its REST admission until the instance finishes, so it is
        // admitted through its own pool: the jobs it waits on are activated and completed
        // through `pool`, which it must not fill (also at a cap of 1).
        let rest_pool = if awaits_completion(&instruction) {
            &self.await_pool
        } else {
            &self.pool
        };
        let _slot = self.admit_initiation().await?;

        // Each attempt goes over the Falcon command stream when the gateway advertises it,
        // else REST; both feed the same unknown-outcome policy. Only REST attempts take a
        // backpressure permit: the Falcon stream is credit-metered by the gateway, and an
        // `await_completion` create would otherwise hold a permit for the whole wait and
        // starve other initiating calls (e.g. job activation) on the same client.
        let result = retry::with_retry_non_idempotent(
            &self.config.retry,
            self.clock.as_ref(),
            self.random.as_ref(),
            retry_unknown_outcome,
            retry_backpressure,
            &|| {
                let instruction = instruction.clone();
                async move {
                    use retry::NonIdempotentFailure as F;
                    if self.falcon_caps().await.is_some() {
                        if let Some(result) =
                            self.create_process_instance_falcon(&instruction).await?
                        {
                            return Ok(result);
                        }
                    }
                    rest_pool
                        .admit(async {
                            // Preparing (e.g. fetching an OAuth token) never sends the create.
                            let cfg = self.configuration().await.map_err(F::NotSent)?;
                            let params = process_instance_api::CreateProcessInstanceParams {
                                process_instance_creation_instruction: instruction,
                            };
                            let (result, redirected) = observe_redirects(
                                process_instance_api::create_process_instance(&cfg, params),
                            )
                            .await;
                            result.map_err(|e| F::Dispatched {
                                err: e.into(),
                                pre_dispatch_known: self.observes_redirects && !redirected,
                                // A caller-supplied client cannot report redirects, so a
                                // not-applied status may have come from a redirect target after the
                                // POST was sent: fail closed and treat it as redirected.
                                redirected: redirected || !self.observes_redirects,
                            })
                        })
                        .await
                        .map_err(F::NotSent)?
                }
            },
        )
        .await;
        self.record_outcome(SignalClass::Initiation, &result);
        result
    }

    /// Create a process instance over the falcon stream. Returns `Ok(None)` to
    /// signal a transparent fall-back to REST (e.g. the socket could not be opened).
    async fn create_process_instance_falcon(
        &self,
        instruction: &models::ProcessInstanceCreationInstruction,
    ) -> std::result::Result<Option<models::CreateProcessInstanceResult>, retry::NonIdempotentFailure>
    {
        use models::ProcessInstanceCreationInstruction as I;

        if let Some(field) = falcon_create_rest_only_field(instruction) {
            tracing::debug!(field, "falcon create cannot carry this field; using REST");
            return Ok(None);
        }

        // Extract the fields the command stream understands. The stream create takes a
        // process-definition id OR key + variables (+ awaitCompletion/fetchVariables).
        let (
            id,
            key,
            variables,
            await_completion,
            fetch_variables,
            request_timeout,
            version,
            tenant,
        ) = match instruction {
            I::ProcessInstanceCreationInstructionById(b) => (
                Some(b.process_definition_id.value().to_string()),
                None,
                b.variables.clone(),
                b.await_completion.unwrap_or(false),
                b.fetch_variables.clone(),
                b.request_timeout,
                b.process_definition_version,
                b.tenant_id.clone(),
            ),
            I::ProcessInstanceCreationInstructionByKey(b) => (
                None,
                Some(b.process_definition_key.value().to_string()),
                b.variables.clone(),
                b.await_completion.unwrap_or(false),
                b.fetch_variables.clone(),
                b.request_timeout,
                b.process_definition_version,
                b.tenant_id.clone(),
            ),
            // The command stream resolves a definition by id or key only; a version-tag
            // lookup is REST-only, so fall back transparently.
            I::ProcessInstanceCreationInstructionByVersionTag(_) => return Ok(None),
        };

        // The stream create frame carries no tenant, so the server applies `<default>`.
        // Any other selected tenant (explicit or the effective default) must go over REST.
        let tenant_id = tenant
            .map(|t| t.value().to_string())
            .unwrap_or_else(|| effective_default_tenant(&self.config));
        if !falcon_supports_tenants(std::slice::from_ref(&tenant_id)) {
            return Ok(None);
        }

        let Some(caps) = self.falcon_caps().await.cloned() else {
            return Ok(None);
        };
        let producer = match self.falcon_producer(&caps).await {
            Ok(p) => p.clone(),
            // Socket unavailable: fall back to REST rather than failing the create.
            Err(e) => {
                tracing::warn!(error = %e, "falcon producer unavailable; falling back to REST");
                return Ok(None);
            }
        };

        let variables_map = variables.map(|m| m.into_iter().collect());
        let outcome = producer
            .create(
                id.as_deref(),
                key.as_deref(),
                variables_map,
                await_completion,
                fetch_variables,
                request_timeout,
            )
            .await;
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(e) => match falcon_create_failure(e) {
                // The frame never left the client (link reconnecting/closed): nothing was
                // sent, so fall back to REST like an unavailable producer does.
                retry::NonIdempotentFailure::NotSent(e) => {
                    tracing::warn!(error = %e, "falcon create not sent; falling back to REST");
                    return Ok(None);
                }
                failure => return Err(failure),
            },
        };
        tracing::debug!(
            process_instance_key = %outcome.process_instance_key,
            process_completed = outcome.process_completed,
            "created process instance over falcon stream"
        );

        // The stream create returns the instance key (+ completion outcome). Synthesise a
        // typed result, echoing the request's definition identity (the stream ack does not
        // re-send every definition field) and any awaited output variables. The process
        // name comes from the ack, and is empty when the ack does not carry it.
        let tenant_id = models::TenantId::assume_exists(tenant_id);

        let result_variables = outcome
            .variables
            .and_then(|v| match v {
                serde_json::Value::Object(m) => Some(m.into_iter().collect()),
                _ => None,
            })
            .unwrap_or_default();

        Ok(Some(models::CreateProcessInstanceResult {
            process_definition_id: models::ProcessDefinitionId::assume_exists(
                id.unwrap_or_default(),
            ),
            process_definition_version: version.unwrap_or(0),
            tenant_id,
            variables: result_variables,
            process_definition_key: Box::new(models::ProcessDefinitionKey::assume_exists(
                key.unwrap_or_default(),
            )),
            process_instance_key: Box::new(models::ProcessInstanceKey::assume_exists(
                outcome.process_instance_key,
            )),
            tags: Vec::new(),
            business_id: None,
            process_name: outcome.process_name,
        }))
    }

    /// Fetch a process instance by key (a read; not subject to backpressure). Returns a
    /// `404` [`CamundaError::Api`] if not yet visible — compose with [`CamundaClient::eventual`]
    /// to wait through replication lag.
    pub async fn get_process_instance(
        &self,
        process_instance_key: &str,
    ) -> Result<models::ProcessInstanceResult> {
        let out = self
            .on_wire(async {
                let cfg = self.configuration().await?;
                let params = process_instance_api::GetProcessInstanceParams {
                    process_instance_key: process_instance_key.to_string(),
                };
                Ok(process_instance_api::get_process_instance(&cfg, params).await?)
            })
            .await?;
        self.record_request_ok();
        Ok(out)
    }

    /// Cancel a running process instance by key.
    pub async fn cancel_process_instance(
        &self,
        process_instance_key: &str,
        request: Option<models::CancelProcessInstanceRequest>,
    ) -> Result<()> {
        self.guarded(|| {
            let request = request.clone();
            async move {
                let cfg = self.configuration().await?;
                let params = process_instance_api::CancelProcessInstanceParams {
                    process_instance_key: process_instance_key.to_string(),
                    cancel_process_instance_request: request,
                };
                Ok(process_instance_api::cancel_process_instance(&cfg, params).await?)
            }
        })
        .await
    }

    /// Deploy one or more resources (BPMN, DMN, forms) from local file paths. The
    /// configured default tenant id is applied when `tenant_id` is `None`.
    ///
    /// An initiating call: a 429 / 503 is sent once and fails with
    /// [`CamundaError::ServerBackpressure`] unless
    /// [`CamundaOptions::with_retry_initiation_backpressure`] is on.
    pub async fn deploy_resources(
        &self,
        resources: Vec<std::path::PathBuf>,
        tenant_id: Option<String>,
    ) -> Result<models::DeploymentResult> {
        let tenant_id = apply_default_tenant_str(tenant_id, &self.config);
        self.guarded_initiating(|| {
            let resources = resources.clone();
            let tenant_id = tenant_id.clone();
            async move {
                let cfg = self.configuration().await?;
                let params = resource_api::CreateDeploymentParams {
                    resources,
                    tenant_id,
                };
                Ok(resource_api::create_deployment(&cfg, params).await?)
            }
        })
        .await
    }

    /// Deploy resources (`POST /deployments`). The configured default tenant id is applied
    /// when the params carry no `tenant_id`.
    ///
    /// This is the params-struct twin of [`CamundaClient::deploy_resources`], kept so the
    /// generated-facade surface applies the default tenant like the sibling SDKs do.
    ///
    /// An initiating call: a 429 / 503 is sent once and fails with
    /// [`CamundaError::ServerBackpressure`] unless
    /// [`CamundaOptions::with_retry_initiation_backpressure`] is on.
    pub async fn create_deployment(
        &self,
        params: resource_api::CreateDeploymentParams,
    ) -> Result<models::DeploymentResult> {
        let tenant_id = apply_default_tenant_str(params.tenant_id, &self.config);
        self.guarded_initiating(|| {
            let resources = params.resources.clone();
            let tenant_id = tenant_id.clone();
            async move {
                let cfg = self.configuration().await?;
                let params = resource_api::CreateDeploymentParams {
                    resources,
                    tenant_id,
                };
                Ok(resource_api::create_deployment(&cfg, params).await?)
            }
        })
        .await
    }

    // --- Messaging, signals, decisions --------------------------------------

    /// Publish a message (no correlation key matching against active subscriptions only —
    /// buffered). The configured default tenant id is applied when unset.
    ///
    /// An initiating call: a 429 / 503 is sent once and fails with
    /// [`CamundaError::ServerBackpressure`] unless
    /// [`CamundaOptions::with_retry_initiation_backpressure`] is on.
    pub async fn publish_message(
        &self,
        mut request: models::MessagePublicationRequest,
    ) -> Result<models::MessagePublicationResult> {
        request.tenant_id = self.with_default_tenant(request.tenant_id);
        self.guarded_initiating(|| {
            let request = request.clone();
            async move {
                let cfg = self.configuration().await?;
                let params = message_api::PublishMessageParams {
                    message_publication_request: request,
                };
                Ok(message_api::publish_message(&cfg, params).await?)
            }
        })
        .await
    }

    /// Correlate a message to a waiting process instance. The configured default tenant id
    /// is applied when unset.
    pub async fn correlate_message(
        &self,
        mut request: models::MessageCorrelationRequest,
    ) -> Result<models::MessageCorrelationResult> {
        request.tenant_id = self.with_default_tenant(request.tenant_id);
        self.guarded(|| {
            let request = request.clone();
            async move {
                let cfg = self.configuration().await?;
                let params = message_api::CorrelateMessageParams {
                    message_correlation_request: request,
                };
                Ok(message_api::correlate_message(&cfg, params).await?)
            }
        })
        .await
    }

    /// Broadcast a signal. The configured default tenant id is applied when unset.
    ///
    /// An initiating call: a 429 / 503 is sent once and fails with
    /// [`CamundaError::ServerBackpressure`] unless
    /// [`CamundaOptions::with_retry_initiation_backpressure`] is on.
    pub async fn broadcast_signal(
        &self,
        mut request: models::SignalBroadcastRequest,
    ) -> Result<models::SignalBroadcastResult> {
        request.tenant_id = self.with_default_tenant(request.tenant_id);
        self.guarded_initiating(|| {
            let request = request.clone();
            async move {
                let cfg = self.configuration().await?;
                let params = signal_api::BroadcastSignalParams {
                    signal_broadcast_request: request,
                };
                Ok(signal_api::broadcast_signal(&cfg, params).await?)
            }
        })
        .await
    }

    /// Evaluate a decision (DMN). The configured default tenant id is applied when unset.
    pub async fn evaluate_decision(
        &self,
        instruction: models::DecisionEvaluationInstruction,
    ) -> Result<models::EvaluateDecisionResult> {
        let instruction = self.inject_decision_tenant(instruction);
        self.guarded(|| {
            let instruction = instruction.clone();
            async move {
                let cfg = self.configuration().await?;
                let params = decision_definition_api::EvaluateDecisionParams {
                    decision_evaluation_instruction: instruction,
                };
                Ok(decision_definition_api::evaluate_decision(&cfg, params).await?)
            }
        })
        .await
    }

    /// Evaluate root level conditional start events (`POST /conditionals/evaluation`). The
    /// configured default tenant id is applied when the instruction carries no `tenant_id`.
    pub async fn evaluate_conditionals(
        &self,
        params: conditional_api::EvaluateConditionalsParams,
    ) -> Result<models::EvaluateConditionalResult> {
        let mut instruction = params.conditional_evaluation_instruction;
        instruction.tenant_id = apply_default_tenant(instruction.tenant_id, &self.config);
        self.guarded(|| {
            let instruction = instruction.clone();
            async move {
                let cfg = self.configuration().await?;
                let params = conditional_api::EvaluateConditionalsParams {
                    conditional_evaluation_instruction: instruction,
                };
                Ok(conditional_api::evaluate_conditionals(&cfg, params).await?)
            }
        })
        .await
    }

    /// Evaluate an expression (`POST /expression/evaluation`). The configured default
    /// tenant id is applied when the request carries no `tenant_id`.
    pub async fn evaluate_expression(
        &self,
        params: expression_api::EvaluateExpressionParams,
    ) -> Result<models::ExpressionEvaluationResult> {
        let mut request = params.expression_evaluation_request;
        request.tenant_id = apply_default_tenant(request.tenant_id, &self.config);
        self.guarded(|| {
            let request = request.clone();
            async move {
                let cfg = self.configuration().await?;
                let params = expression_api::EvaluateExpressionParams {
                    expression_evaluation_request: request,
                };
                Ok(expression_api::evaluate_expression(&cfg, params).await?)
            }
        })
        .await
    }

    // --- Variable search ----------------------------------------------------

    /// Search variables, returning the raw generated result.
    ///
    /// Long variable values are truncated in the response (`truncateValues=true`, the
    /// server-side default) to match the sibling SDKs. Use
    /// [`CamundaClient::search_variables_with_options`] to pass an explicit
    /// `truncateValues` (for example `false` to read full values).
    pub async fn search_variables(
        &self,
        request: models::VariableSearchQuery,
    ) -> Result<models::VariableSearchQueryResult> {
        self.search_variables_with_options(request, None).await
    }

    /// Search variables with an explicit `truncateValues` query parameter.
    ///
    /// `truncate_values` defaults to `true` (the server-side default) when `None`, so the
    /// parameter is always sent; pass `Some(false)` to read full, untruncated values.
    pub async fn search_variables_with_options(
        &self,
        request: models::VariableSearchQuery,
        truncate_values: Option<bool>,
    ) -> Result<models::VariableSearchQueryResult> {
        let truncate_values = truncate_values.unwrap_or(true);
        self.guarded(|| {
            let request = request.clone();
            async move {
                let cfg = self.configuration().await?;
                let params = variable_api::SearchVariablesParams {
                    variable_search_query: Some(request),
                    truncate_values: Some(truncate_values),
                };
                Ok(variable_api::search_variables(&cfg, params).await?)
            }
        })
        .await
    }

    /// Search variables and deserialize each variable's JSON `value` into a typed `T`.
    ///
    /// Returns the deserialized values in result order; variables whose `value` is absent
    /// are skipped. A server that predates `value` omits it, and it then deserializes to
    /// an empty string, which is never valid JSON; such variables are skipped too.
    pub async fn search_variables_as<T: serde::de::DeserializeOwned>(
        &self,
        request: models::VariableSearchQuery,
    ) -> Result<Vec<T>> {
        let result = self.search_variables(request).await?;
        let mut out = Vec::with_capacity(result.items.len());
        for item in result.items {
            if item.value.is_empty() {
                continue;
            }
            let parsed: T =
                serde_json::from_str(&item.value).map_err(CamundaError::Serialization)?;
            out.push(parsed);
        }
        Ok(out)
    }

    // --- Eventual consistency -----------------------------------------------

    /// Poll a read operation until it returns `Ok`, retrying `404 Not Found` (the typical
    /// symptom of a not-yet-replicated read) until the eventual-consistency window elapses.
    ///
    /// The default timeout is `CAMUNDA_SDK_EVENTUAL_POLL_DEFAULT_MS`; override per-call with
    /// [`ConsistencyOptions`].
    pub async fn eventual<T, F, Fut>(&self, options: ConsistencyOptions, op: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        super::eventual::poll(
            &options,
            self.config.eventual_poll_default_ms,
            self.clock.as_ref(),
            op,
            |_| true,
        )
        .await
    }

    /// Poll a read operation until `predicate` is satisfied by its result, retrying `404`
    /// and ignoring consistent-but-not-yet-matching reads, until the eventual-consistency
    /// window elapses.
    pub async fn eventual_until<T, F, Fut, P>(
        &self,
        options: ConsistencyOptions,
        op: F,
        predicate: P,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
        P: FnMut(&T) -> bool,
    {
        super::eventual::poll(
            &options,
            self.config.eventual_poll_default_ms,
            self.clock.as_ref(),
            op,
            predicate,
        )
        .await
    }

    /// Inject the configured default tenant id into a process-instance creation instruction
    /// when none is set.
    fn inject_instance_tenant(
        &self,
        instruction: models::ProcessInstanceCreationInstruction,
    ) -> models::ProcessInstanceCreationInstruction {
        use models::ProcessInstanceCreationInstruction as I;
        match instruction {
            I::ProcessInstanceCreationInstructionById(mut b) => {
                b.tenant_id = self.with_default_tenant(b.tenant_id);
                I::ProcessInstanceCreationInstructionById(b)
            }
            I::ProcessInstanceCreationInstructionByKey(mut b) => {
                b.tenant_id = self.with_default_tenant(b.tenant_id);
                I::ProcessInstanceCreationInstructionByKey(b)
            }
            I::ProcessInstanceCreationInstructionByVersionTag(mut b) => {
                b.tenant_id = self.with_default_tenant(b.tenant_id);
                I::ProcessInstanceCreationInstructionByVersionTag(b)
            }
        }
    }

    /// Inject the configured default tenant id into a decision-evaluation instruction when
    /// none is set.
    fn inject_decision_tenant(
        &self,
        instruction: models::DecisionEvaluationInstruction,
    ) -> models::DecisionEvaluationInstruction {
        use models::DecisionEvaluationInstruction as I;
        match instruction {
            I::DecisionEvaluationById(mut b) => {
                b.tenant_id = self.with_default_tenant(b.tenant_id);
                I::DecisionEvaluationById(b)
            }
            I::DecisionEvaluationByKey(mut b) => {
                b.tenant_id = self.with_default_tenant(b.tenant_id);
                I::DecisionEvaluationByKey(b)
            }
        }
    }

    // --- Job operations (also used by the job worker) -----------------------

    /// Activate jobs of a given type. When `tenant_filter` is `PROVIDED` or unset and no
    /// tenant ids are given, the effective default tenant is sent. Prefer [`CamundaClient::create_job_worker`] for
    /// continuous polling.
    pub async fn activate_jobs(
        &self,
        mut request: models::JobActivationRequest,
    ) -> Result<models::JobActivationResult> {
        apply_default_job_tenants(&mut request, &self.config);
        self.guarded_on(SignalClass::Activation, &self.pool, || {
            let request = request.clone();
            async move {
                let cfg = self.configuration().await?;
                let params = job_api::ActivateJobsParams {
                    job_activation_request: request,
                };
                Ok(job_api::activate_jobs(&cfg, params).await?)
            }
        })
        .await
    }

    /// Activate jobs for the worker poll loop: like [`activate_jobs`](Self::activate_jobs)
    /// but sent once, without the transient HTTP retry. The poll loop owns the retry
    /// cadence (`activate.error-backoff`), so a transient failure must reach it instead of
    /// being hidden by an HTTP-layer retry.
    ///
    /// `abandon` ends the wait for the backpressure permit (before anything is sent) with
    /// [`Activation::Abandoned`]; pass `std::future::pending()` to wait as long as it takes.
    ///
    /// `after_error_backoff` is `true` only when the poll loop has just waited its own
    /// `activate.error-backoff` delay; then the gate's backoff-at-floor sleep is skipped.
    /// Otherwise (first poll, poll after a success) the normal gate applies.
    pub(crate) async fn activate_jobs_once(
        &self,
        mut request: models::JobActivationRequest,
        after_error_backoff: bool,
        abandon: impl std::future::Future<Output = ()>,
    ) -> Result<Activation<models::JobActivationResult>> {
        apply_default_job_tenants(&mut request, &self.config);
        self.admitted_activation_or_abandon(after_error_backoff, true, abandon, async move {
            // A transport failure fetching the OAuth token never sent an activation, so it
            // must not grow the transient activation streak: report it as an auth failure.
            // Configuration errors (and every other error) pass through unchanged.
            let cfg = self.configuration().await.map_err(|e| match e {
                CamundaError::Network(err) => {
                    CamundaError::auth(format!("token request failed: {err}"))
                }
                other => other,
            })?;
            let params = job_api::ActivateJobsParams {
                job_activation_request: request,
            };
            Ok(job_api::activate_jobs(&cfg, params).await?)
        })
        .await
    }

    /// Complete a job, optionally with output variables.
    ///
    /// Job completion is a *drain* operation and intentionally bypasses the backpressure
    /// gate so in-flight work can always be drained, even while new load is being shed.
    ///
    /// For a job activated with a lease, set `job_lease_token` on the request (a leased
    /// job rejects a command without it). Retries follow the job-command retry rule (see
    /// the README): completion is retried after a not-applied or unknown outcome, and a
    /// 404 on a retry counts as done.
    pub async fn complete_job(
        &self,
        job_key: &str,
        request: Option<models::JobCompletionRequest>,
    ) -> Result<()> {
        let lease = request
            .as_ref()
            .and_then(|r| r.job_lease_token.clone().flatten())
            .map(|t| t.value().to_owned());
        let lease = lease.as_deref();
        let fenced = lease.is_some();
        let policy = self.direct_policy(retry::JobCommandKind::Complete, fenced);
        // Recorded right before dispatch, so an unknown outcome also stops the worker's own
        // command, but a command that never left the client (e.g. failed auth) does not.
        let pending = self.ledger.pending(
            job_key,
            lease,
            super::command_ledger::TerminalCommand::Complete,
        );
        self.complete_job_with(job_key, request, policy, Some(&pending))
            .await
            .into_result()
    }

    pub(crate) async fn complete_job_with(
        &self,
        job_key: &str,
        request: Option<models::JobCompletionRequest>,
        policy: retry::JobCommandPolicy,
        pending: Option<&super::command_ledger::PendingCommand>,
    ) -> retry::JobCommandOutcome {
        self.rest_job_command(job_key, policy, |cutoff| {
            let request = request.clone();
            async move {
                let cfg = self.configuration().await?;
                // Authenticating may refresh a token: re-check the lease cut-off after it.
                if cutoff.passed(self.clock.as_ref()) {
                    return Ok(retry::Attempt::PastCutoff);
                }
                // Build the request first: a build failure never left the client, so it
                // is returned before anything is recorded.
                preflight_job_command(&cfg, job_key, "completion", request.as_ref())?;
                if let Some(pending) = pending {
                    pending.record();
                }
                let params = job_api::CompleteJobParams {
                    job_key: job_key.to_string(),
                    job_completion_request: request,
                };
                let (result, redirected) =
                    observe_redirects(job_api::complete_job(&cfg, params)).await;
                let result = result.map_err(CamundaError::from);
                if result.is_ok() {
                    self.record_request_ok();
                }
                let answered_by = AnsweredBy::new(self.observes_redirects, redirected);
                settle_pending(pending, &result, answered_by);
                finish_attempt(result, answered_by)
            }
        })
        .await
    }

    /// Fail a job, decrementing retries.
    ///
    /// For a job activated with a lease, set `job_lease_token` on the request. Without a
    /// token, an unknown outcome (504, timeout) is not retried: the job may already belong
    /// to another worker. See the job-command retry rule in the README.
    pub async fn fail_job(
        &self,
        job_key: &str,
        request: Option<models::JobFailRequest>,
    ) -> Result<()> {
        let lease = request
            .as_ref()
            .and_then(|r| r.job_lease_token.clone().flatten())
            .map(|t| t.value().to_owned());
        let lease = lease.as_deref();
        let fenced = lease.is_some();
        let policy = self.direct_policy(retry::JobCommandKind::Fail, fenced);
        // Recorded right before dispatch, so an unknown outcome also stops the worker's own
        // command, but a command that never left the client (e.g. failed auth) does not.
        let pending =
            self.ledger
                .pending(job_key, lease, super::command_ledger::TerminalCommand::Fail);
        self.fail_job_with(job_key, request, policy, Some(&pending))
            .await
            .into_result()
    }

    pub(crate) async fn fail_job_with(
        &self,
        job_key: &str,
        request: Option<models::JobFailRequest>,
        policy: retry::JobCommandPolicy,
        pending: Option<&super::command_ledger::PendingCommand>,
    ) -> retry::JobCommandOutcome {
        self.rest_job_command(job_key, policy, |cutoff| {
            let request = request.clone();
            async move {
                let cfg = self.configuration().await?;
                // Authenticating may refresh a token: re-check the lease cut-off after it.
                if cutoff.passed(self.clock.as_ref()) {
                    return Ok(retry::Attempt::PastCutoff);
                }
                // Build the request first: a build failure never left the client, so it
                // is returned before anything is recorded.
                preflight_job_command(&cfg, job_key, "failure", request.as_ref())?;
                if let Some(pending) = pending {
                    pending.record();
                }
                let params = job_api::FailJobParams {
                    job_key: job_key.to_string(),
                    job_fail_request: request,
                };
                let (result, redirected) = observe_redirects(job_api::fail_job(&cfg, params)).await;
                let result = result.map_err(CamundaError::from);
                if result.is_ok() {
                    self.record_request_ok();
                }
                let answered_by = AnsweredBy::new(self.observes_redirects, redirected);
                settle_pending(pending, &result, answered_by);
                finish_attempt(result, answered_by)
            }
        })
        .await
    }

    /// Throw a BPMN error from a job.
    ///
    /// For a job activated with a lease, set `job_lease_token` on the request. Retried like
    /// [`fail_job`](Self::fail_job).
    pub async fn throw_job_error(
        &self,
        job_key: &str,
        request: models::JobErrorRequest,
    ) -> Result<()> {
        let lease = request
            .job_lease_token
            .clone()
            .flatten()
            .map(|t| t.value().to_owned());
        let lease = lease.as_deref();
        let fenced = lease.is_some();
        let policy = self.direct_policy(retry::JobCommandKind::ThrowError, fenced);
        // Recorded right before dispatch, so an unknown outcome also stops the worker's own
        // command, but a command that never left the client (e.g. failed auth) does not.
        let pending = self.ledger.pending(
            job_key,
            lease,
            super::command_ledger::TerminalCommand::ThrowError,
        );
        self.throw_job_error_with(job_key, request, policy, Some(&pending))
            .await
            .into_result()
    }

    pub(crate) async fn throw_job_error_with(
        &self,
        job_key: &str,
        request: models::JobErrorRequest,
        policy: retry::JobCommandPolicy,
        pending: Option<&super::command_ledger::PendingCommand>,
    ) -> retry::JobCommandOutcome {
        self.rest_job_command(job_key, policy, |cutoff| {
            let request = request.clone();
            async move {
                let cfg = self.configuration().await?;
                // Authenticating may refresh a token: re-check the lease cut-off after it.
                if cutoff.passed(self.clock.as_ref()) {
                    return Ok(retry::Attempt::PastCutoff);
                }
                // Build the request first: a build failure never left the client, so it
                // is returned before anything is recorded.
                preflight_job_command(&cfg, job_key, "error", Some(&request))?;
                if let Some(pending) = pending {
                    pending.record();
                }
                let params = job_api::ThrowJobErrorParams {
                    job_key: job_key.to_string(),
                    job_error_request: request,
                };
                let (result, redirected) =
                    observe_redirects(job_api::throw_job_error(&cfg, params)).await;
                let result = result.map_err(CamundaError::from);
                if result.is_ok() {
                    self.record_request_ok();
                }
                let answered_by = AnsweredBy::new(self.observes_redirects, redirected);
                settle_pending(pending, &result, answered_by);
                finish_attempt(result, answered_by)
            }
        })
        .await
    }

    // --- Probe operations ---------------------------------------------------

    /// Answer an activated probe (`POST /probes/{probeKey}/answer`).
    ///
    /// Answering finishes work a worker already activated, so, like job completion, it is a
    /// *drain* operation and intentionally bypasses the backpressure gate. Pending probe
    /// creations and activation long polls hold permits; queued behind them, an answer could
    /// miss its probe's deadline and be rejected with a 404.
    pub async fn answer_probe(&self, params: probe_api::AnswerProbeParams) -> Result<()> {
        // Admitted through the answer pool: pending `create_probe` calls holding every
        // slot of the main pool wait for these answers.
        Self::admit_on(&self.answer_pool, async {
            let cfg = self.configuration().await?;
            Ok(probe_api::answer_probe(&cfg, params).await?)
        })
        .await?;
        self.record_request_ok();
        Ok(())
    }

    // --- Job workers --------------------------------------------------------

    /// Build a [`JobWorkerConfig`] for `job_type` pre-seeded from the SDK's resolved
    /// worker defaults (env-driven: `CAMUNDA_WORKER_*`). Builder methods override fields.
    pub fn worker_config(&self, job_type: impl Into<String>) -> JobWorkerConfig {
        JobWorkerConfig::from_defaults(job_type, &self.config.worker_defaults)
    }

    /// Create a [`JobWorker`] that continuously polls for and processes jobs of the
    /// configured type. Call [`JobWorker::run`] (or [`JobWorker::start`] /
    /// [`JobWorker::spawn`]) to begin.
    pub fn create_job_worker(&self, config: JobWorkerConfig) -> JobWorker {
        JobWorker::new(self.clone(), config)
    }

    /// Spawn a managed job worker and register it for lifecycle control. The returned
    /// handle can stop the individual worker; [`CamundaClient::stop_all_workers`] stops
    /// every registered worker. The worker is also retained by the client so it keeps
    /// running even if the returned handle is dropped.
    pub fn spawn_worker<F, Fut>(&self, config: JobWorkerConfig, handler: F)
    where
        F: Fn(Job) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = JobAction> + Send + 'static,
    {
        let handle = JobWorker::new(self.clone(), config).spawn(handler);
        self.workers
            .lock()
            .expect("worker registry poisoned")
            .push(handle);
    }

    /// The job types of all currently-registered workers that are still running.
    pub fn running_workers(&self) -> Vec<String> {
        self.workers
            .lock()
            .expect("worker registry poisoned")
            .iter()
            .filter(|w| !w.is_finished())
            .map(|w| w.job_type().to_string())
            .collect()
    }

    /// Gracefully stop every registered worker, letting in-flight jobs drain, and await
    /// their completion. Clears the registry.
    pub async fn stop_all_workers(&self) -> Result<()> {
        let handles: Vec<JobWorkerHandle> = {
            let mut guard = self.workers.lock().expect("worker registry poisoned");
            std::mem::take(&mut *guard)
        };
        let mut first_err = None;
        for handle in handles {
            if let Err(e) = handle.shutdown().await {
                tracing::warn!(error = %e, "worker did not shut down cleanly");
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// Apply the configured default tenant id to an optional [`models::TenantId`], leaving an
/// explicitly-provided value untouched. Free function (rather than a method) so the
/// injection is unit-testable without standing up a full client.
pub(crate) fn apply_default_tenant(
    provided: Option<models::TenantId>,
    config: &CamundaConfig,
) -> Option<models::TenantId> {
    Some(
        provided
            .unwrap_or_else(|| models::TenantId::assume_exists(effective_default_tenant(config))),
    )
}

/// The tenant sent when the caller passes none: the configured default tenant
/// (`CAMUNDA_DEFAULT_TENANT_ID`) or, when nothing is configured, `<default>` — the same
/// rule the Camunda Java client applies.
pub(crate) fn effective_default_tenant(config: &CamundaConfig) -> String {
    config
        .default_tenant_id
        .clone()
        .unwrap_or_else(|| DEFAULT_TENANT_IDENTIFIER.to_string())
}

/// The server's built-in default tenant identifier.
/// Whether a falcon stream request can serve `tenant_ids`. The stream protocol carries no
/// tenant selection (the server uses `<default>`), so only exactly `[<default>]` qualifies;
/// anything else must use REST so the tenant actually reaches the server.
pub(crate) fn falcon_supports_tenants(tenant_ids: &[String]) -> bool {
    matches!(tenant_ids, [only] if only == DEFAULT_TENANT_IDENTIFIER)
}

pub const DEFAULT_TENANT_IDENTIFIER: &str = "<default>";

/// Apply the effective default tenant to a job activation request: when `tenant_filter` is
/// `PROVIDED` or unset and no tenant ids are given (absent or empty), send
/// `[<effective default tenant>]`. With `ASSIGNED` the ids are left untouched.
pub(crate) fn apply_default_job_tenants(
    request: &mut models::JobActivationRequest,
    config: &CamundaConfig,
) {
    apply_default_tenant_ids(request.tenant_filter, &mut request.tenant_ids, config);
}

/// The default-tenant rule shared by every activation-style request (`activateJobs`,
/// `activateProbes`): when `tenant_filter` is `PROVIDED` or unset and no tenant ids are given
/// (absent or empty), send `[<effective default tenant>]`. With `ASSIGNED` the ids are left
/// untouched. The generated facade calls this for each operation the spec metadata flags as
/// `optionalTenantIdsInBody` (hook 07), so a new one needs no hand-written wrapper.
pub(crate) fn apply_default_tenant_ids(
    tenant_filter: Option<models::TenantFilterEnum>,
    tenant_ids: &mut Option<Vec<models::TenantId>>,
    config: &CamundaConfig,
) {
    if matches!(tenant_filter, Some(models::TenantFilterEnum::Assigned)) {
        return;
    }
    if tenant_ids.as_ref().is_none_or(|ids| ids.is_empty()) {
        *tenant_ids = Some(vec![models::TenantId::assume_exists(
            effective_default_tenant(config),
        )]);
    }
}

/// Apply the configured default tenant id to an optional `String` tenant value, leaving an
/// explicitly-provided value untouched. Used by operations whose generated request model
/// carries the tenant as a plain `String` rather than a [`models::TenantId`] newtype.
pub(crate) fn apply_default_tenant_str(
    provided: Option<String>,
    config: &CamundaConfig,
) -> Option<String> {
    Some(provided.unwrap_or_else(|| effective_default_tenant(config)))
}

#[async_trait::async_trait]
impl super::clock::ClockController for CamundaClient {
    async fn pin(&self, epoch_millis: i64) -> Result<()> {
        self.pin_clock(
            camunda_orchestration_api_client::apis::clock_api::PinClockParams {
                clock_pin_request: camunda_orchestration_api_client::models::ClockPinRequest::new(
                    epoch_millis,
                ),
            },
        )
        .await
    }

    async fn reset(&self) -> Result<()> {
        self.reset_clock().await
    }
}

tokio::task_local! {
    /// Set when the SDK-built client follows a redirect for the request running in this task.
    static REDIRECTED: std::cell::Cell<bool>;
}

/// reqwest's default redirect policy (at most 10 hops), which also reports each followed
/// redirect to the running [`observe_redirects`] scope. With `same_origin_only` (the
/// transport pool's clients), a redirect to another scheme, host or port is not followed:
/// the request fails instead, after its first hop was sent.
fn observed_redirect_policy(same_origin_only: bool) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        let _ = REDIRECTED.try_with(|r| r.set(true));
        let cross_origin = attempt
            .previous()
            .first()
            .is_some_and(|first| first.origin() != attempt.url().origin());
        if same_origin_only && cross_origin {
            attempt.error("cross-origin redirect not followed by the transport pool's client")
        } else if attempt.previous().len() > 10 {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    })
}

/// Whether a create waits for the process instance to finish before it answers.
fn awaits_completion(instruction: &models::ProcessInstanceCreationInstruction) -> bool {
    use models::ProcessInstanceCreationInstruction as I;
    match instruction {
        I::ProcessInstanceCreationInstructionById(b) => b.await_completion,
        I::ProcessInstanceCreationInstructionByKey(b) => b.await_completion,
        I::ProcessInstanceCreationInstructionByVersionTag(b) => b.await_completion,
    }
    .unwrap_or(false)
}

/// Run `fut` (one request), returning its output and whether a redirect was followed.
async fn observe_redirects<F: std::future::Future>(fut: F) -> (F::Output, bool) {
    REDIRECTED
        .scope(std::cell::Cell::new(false), async {
            let out = fut.await;
            (out, REDIRECTED.with(|r| r.get()))
        })
        .await
}

/// Classify a Falcon create failure for the non-idempotent retry policy. A failure to
/// send the frame (link reconnecting/closed) never left the client. A server answer is
/// classified by its status; a lost or timed-out acknowledgement (or await-completion
/// result) comes after the frame was sent, so its outcome is unknown.
/// The first field of a create that the falcon create frame cannot carry, if any.
///
/// The frame carries only a definition id or key, variables, `awaitCompletion`,
/// `fetchVariables` and `requestTimeout`. A request that sets any other field goes over
/// REST with its payload intact: dropping it would, say, start the latest version instead
/// of the one asked for, or run called processes a runtime instruction should have stubbed.
fn falcon_create_rest_only_field(
    instruction: &models::ProcessInstanceCreationInstruction,
) -> Option<&'static str> {
    use models::ProcessInstanceCreationInstruction as I;
    macro_rules! first_set {
        ($b:expr) => {
            [
                (
                    "processDefinitionVersion",
                    $b.process_definition_version.is_some(),
                ),
                (
                    "startInstructions",
                    $b.start_instructions
                        .as_ref()
                        .is_some_and(|v| !v.is_empty()),
                ),
                (
                    "runtimeInstructions",
                    $b.runtime_instructions
                        .as_ref()
                        .is_some_and(|v| !v.is_empty()),
                ),
                ("tags", $b.tags.as_ref().is_some_and(|v| !v.is_empty())),
                ("businessId", $b.business_id.is_some()),
                ("operationReference", $b.operation_reference.is_some()),
            ]
            .into_iter()
            .find(|(_, set)| *set)
            .map(|(name, _)| name)
        };
    }
    match instruction {
        I::ProcessInstanceCreationInstructionById(b) => first_set!(b),
        I::ProcessInstanceCreationInstructionByKey(b) => first_set!(b),
        // Resolved by version tag, which only REST can do; the caller falls back for it.
        I::ProcessInstanceCreationInstructionByVersionTag(_) => None,
    }
}

fn falcon_create_failure(err: CamundaError) -> retry::NonIdempotentFailure {
    use retry::NonIdempotentFailure as F;
    match err {
        err @ (CamundaError::Api { .. } | CamundaError::OutcomeUnknown { .. }) => F::Dispatched {
            err,
            pre_dispatch_known: true,
            redirected: false,
        },
        err => F::NotSent(err),
    }
}

/// Under the `BEARER` strategy, attach the static token as a default header on the SDK's
/// HTTP client. Operations the spec marks unauthenticated (`/status`, `/topology`, …) skip
/// the generated client's bearer handling, but a Nano >= 0.16.0 gateway requires the token
/// on every request from a non-loopback peer. The header is marked sensitive.
fn bearer_default_headers(
    builder: reqwest::ClientBuilder,
    config: &CamundaConfig,
) -> Result<reqwest::ClientBuilder> {
    if config.auth_strategy != super::auth::AuthStrategy::Bearer {
        return Ok(builder);
    }
    let Some(token) = config.bearer_token.as_deref() else {
        return Ok(builder);
    };
    let mut value =
        reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
            CamundaError::config("CAMUNDA_BEARER_TOKEN is not a valid HTTP header value")
        })?;
    value.set_sensitive(true);
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(reqwest::header::AUTHORIZATION, value);
    Ok(builder.default_headers(headers))
}

/// Build a terminal job command's request exactly as the generated operation does (same
/// URL, headers and body). The generated operation builds the request before dispatch, so
/// a failure here (e.g. an invalid auth header) never left the client; it is returned
/// before the command is recorded, so it never suppresses the worker's own command.
fn preflight_job_command<B: serde::Serialize>(
    cfg: &camunda_orchestration_api_client::apis::configuration::Configuration,
    job_key: &str,
    segment: &str,
    body: Option<&B>,
) -> Result<()> {
    let uri = format!(
        "{}/jobs/{}/{segment}",
        cfg.base_path,
        camunda_orchestration_api_client::apis::urlencode(job_key)
    );
    let mut req = cfg.client.request(reqwest::Method::POST, &uri);
    if let Some(ref user_agent) = cfg.user_agent {
        req = req.header(reqwest::header::USER_AGENT, user_agent.clone());
    }
    if let Some(ref auth) = cfg.basic_auth {
        req = req.basic_auth(auth.0.to_owned(), auth.1.to_owned());
    }
    if let Some(ref token) = cfg.bearer_access_token {
        req = req.bearer_auth(token.to_owned());
    }
    if let Some(body) = body {
        req = req.json(body);
    }
    req.build().map_err(CamundaError::Network)?;
    Ok(())
}

/// Which request an attempt's result belongs to. Once a redirect is followed, the original
/// POST was sent and answered, and may have been applied (e.g. a 303 followed by a GET), so
/// a failure of a later hop says nothing about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnsweredBy {
    /// No redirect was followed: the result is the original request's.
    Original,
    /// A redirect was followed: the result is a later hop's.
    LaterHop,
    /// A caller-supplied client, which cannot report redirects.
    Unobserved,
}

impl AnsweredBy {
    fn new(observes_redirects: bool, redirected: bool) -> Self {
        match (observes_redirects, redirected) {
            (_, true) => AnsweredBy::LaterHop,
            (true, false) => AnsweredBy::Original,
            (false, false) => AnsweredBy::Unobserved,
        }
    }
}

/// Whether an error reads as "not applied": 429 / 503, or a connect failure. It proves that
/// for the original request only when [`AnsweredBy::Original`].
fn reads_as_not_applied(err: &CamundaError) -> bool {
    match err {
        CamundaError::Network(e) => e.is_connect(),
        CamundaError::Api { status, .. } => {
            super::contract::is_not_applied_status(i32::from(*status))
        }
        _ => false,
    }
}

/// Map a terminal attempt's result for the retry loop. A not-applied failure of a later
/// redirect hop leaves the original request's outcome unknown, so it must not be retried as
/// safe. On a client that cannot report redirects a connect failure is unknown too, but a
/// 429 / 503 keeps its normal retry: it is almost always the gateway's own backpressure.
fn finish_attempt(
    result: std::result::Result<(), CamundaError>,
    answered_by: AnsweredBy,
) -> Result<retry::Attempt> {
    let Err(err) = result else {
        return Ok(retry::Attempt::Sent);
    };
    let unknown = match answered_by {
        AnsweredBy::Original => false,
        AnsweredBy::LaterHop => reads_as_not_applied(&err),
        AnsweredBy::Unobserved => matches!(&err, CamundaError::Network(e) if e.is_connect()),
    };
    if unknown {
        Ok(retry::Attempt::Unknown(err))
    } else {
        Err(err)
    }
}

/// Feed an attempt's outcome to a handler command's settle machine in the ledger. An
/// attempt that was definitely not applied (429 / 503, or a connect failure, known to be
/// the original request's) puts the command back to `Pending`, so it never suppresses the
/// worker's own command. When a redirect was followed, or the client cannot report one,
/// the original request may have been applied, so the same failure is unknown.
fn settle_pending(
    pending: Option<&super::command_ledger::PendingCommand>,
    result: &std::result::Result<(), CamundaError>,
    answered_by: AnsweredBy,
) {
    use super::contract::SettleEvent;
    let Some(pending) = pending else { return };
    if let Err(CamundaError::Api {
        status: 404 | 409, ..
    }) = result
    {
        pending.lease_lost();
    }
    pending.settle(match result {
        Ok(()) => SettleEvent::AckOk,
        Err(e) if reads_as_not_applied(e) => match answered_by {
            AnsweredBy::Original => SettleEvent::AckNotApplied,
            AnsweredBy::LaterHop | AnsweredBy::Unobserved => SettleEvent::ErrorAfterSend,
        },
        Err(e) if retry::is_unknown_outcome(e) => SettleEvent::ErrorAfterSend,
        Err(CamundaError::Api { .. }) => SettleEvent::AckRejected,
        Err(_) => SettleEvent::ErrorAfterSend,
    });
}

#[cfg(test)]
mod tests {
    /// Decision `transport.pool-rejected-command`, end to end through the adapter: a REST
    /// job command the saturated transport pool rejects locally (`fail-fast`) is never
    /// sent, is retried within the job's lease, and is sent once capacity frees.
    #[tokio::test]
    async fn a_pool_rejected_rest_job_command_is_sent_once_capacity_frees() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        let clock = Arc::new(super::clock::ManualClock::new());
        let client = super::CamundaClient::new(
            super::CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", "http://localhost:1")
                .with("CAMUNDA_AUTH_STRATEGY", "NONE")
                .with("CAMUNDA_FALCON", "off")
                .with("CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT", "1")
                .with("CAMUNDA_SDK_HTTP_POOL_OVERFLOW", "fail-fast")
                .with_clock(clock.clone()),
        )
        .unwrap();
        let now_ms = i64::try_from(
            clock
                .now_wall()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();

        // Saturate the pool; free the slot only after a rejection was observed.
        let holder = {
            let c = client.clone();
            let (in_tx, in_rx) = tokio::sync::oneshot::channel::<()>();
            let h = tokio::spawn(async move {
                let c2 = c.clone();
                c.on_wire(async move {
                    in_tx.send(()).unwrap();
                    while c2.transport_pool_stats().rejected == 0 {
                        tokio::task::yield_now().await;
                    }
                    Ok::<(), super::CamundaError>(())
                })
                .await
            });
            in_rx.await.unwrap();
            h
        };

        let sent = Arc::new(AtomicU32::new(0));
        let policy = super::retry::JobCommandPolicy {
            kind: super::retry::JobCommandKind::Complete,
            fenced: true,
            retry: client.config.job_command_retry,
            deadline_ms: Some(now_ms + 600_000),
            prior: None,
        };
        let s = sent.clone();
        let outcome = client
            .rest_job_command("7", policy, move |_| {
                let s = s.clone();
                async move {
                    s.fetch_add(1, Ordering::SeqCst);
                    Ok(super::retry::Attempt::Sent)
                }
            })
            .await;
        holder.await.unwrap().unwrap();

        assert!(
            matches!(outcome, super::retry::JobCommandOutcome::Done),
            "{outcome:?}"
        );
        assert!(client.transport_pool_stats().rejected >= 1);
        // Only the admitted attempt ran: rejected attempts never reached the wire.
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    /// A lease-bound job-command retry admitted while the pool is at capacity waits for a
    /// connection; its cut-off passes before the kept-alive connection it waits for returns
    /// to the idle pool. The retry must never reach the server and ends as past its cut-off.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lease_bound_retry_is_never_sent_on_a_connection_returned_after_its_cutoff() {
        // Deterministic: no real sleeps. The server holds each response until the test lets
        // it go, and the client runs on a manual clock, so the cut-off passes exactly when
        // the retry waits for a connection, never because the host was slow.
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let retried = Arc::new(AtomicUsize::new(0));
        // `/close` is answered only once `/slow` arrived too: two connections open.
        let setup = Arc::new(tokio::sync::Barrier::new(2));
        // `/slow` is answered only once released, after the retry's outcome is known.
        let slow_seen = Arc::new(tokio::sync::Notify::new());
        let (release_slow, slow_released) = tokio::sync::watch::channel(false);
        let (r, setup2, seen2) = (retried.clone(), setup.clone(), slow_seen.clone());
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (r, setup, seen) = (r.clone(), setup2.clone(), seen2.clone());
                let mut released = slow_released.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            match sock.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        buf.drain(..end);
                        let path = head
                            .split_whitespace()
                            .nth(1)
                            .and_then(|p| p.rsplit('/').next())
                            .map(|p| format!("/{p}"))
                            .unwrap_or_default();
                        match path.as_str() {
                            "/retry" => {
                                r.fetch_add(1, Ordering::SeqCst);
                            }
                            "/close" => {
                                setup.wait().await;
                            }
                            "/slow" => {
                                setup.wait().await;
                                seen.notify_one();
                                let _ = released.wait_for(|r| *r).await;
                            }
                            _ => {}
                        }
                        let close = path == "/close";
                        let conn = if close { "close" } else { "keep-alive" };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nConnection: {conn}\r\nContent-Length: 2\r\n\r\n{{}}"
                        );
                        if sock.write_all(resp.as_bytes()).await.is_err() || close {
                            return;
                        }
                    }
                });
            }
        });

        let clock = Arc::new(super::clock::ManualClock::new());
        let client = super::CamundaClient::new(
            super::CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", &base)
                .with("CAMUNDA_AUTH_STRATEGY", "NONE")
                .with("CAMUNDA_FALCON", "off")
                .with("CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT", "2")
                .with("CAMUNDA_SDK_HTTP_RETRY_BASE_DELAY_MS", "1")
                .with("CAMUNDA_SDK_HTTP_RETRY_MAX_DELAY_MS", "1")
                .with_clock(clock.clone()),
        )
        .unwrap();
        let wall_ms = {
            let clock = clock.clone();
            move || {
                i64::try_from(
                    clock
                        .now_wall()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis(),
                )
                .unwrap()
            }
        };
        let get = |client: super::CamundaClient, path: &'static str| async move {
            let url = format!("{}{path}", client.config.rest_address.trim_end_matches('/'));
            client
                .on_wire(async {
                    let cfg = client.configuration().await?;
                    cfg.client
                        .get(&url)
                        .send()
                        .await
                        .map(|_| ())
                        .map_err(super::CamundaError::Network)
                })
                .await
        };
        // Two connections: the pool counts both, but one closes after its response and the
        // long call holds the other, so the pool is at capacity on the wire. The long call
        // opens its own connection rather than reusing one a finished call returns: if that
        // return came late, it would open a replacement and leave the returned connection
        // idle, for the retry to be sent on (correctly) before its cut-off.
        let long = tokio::spawn(get(client.clone(), "/slow"));
        get(client.clone(), "/close").await.unwrap();
        slow_seen.notified().await;
        let stats = client.transport_pool_stats();
        assert_eq!((stats.in_flight, stats.open_connections), (1, 2));
        assert_eq!(stats.connects_ungranted, 0, "no idle connection is left");
        let policy = super::retry::JobCommandPolicy {
            kind: super::retry::JobCommandKind::Fail,
            fenced: false,
            retry: super::JobCommandRetryConfig {
                unfenced_fail_and_error: super::UnfencedFailAndError::WithinLease,
                lease_margin_ms: 0,
            },
            deadline_ms: Some(wall_ms() + 60_000),
            prior: None,
        };
        let attempts = AtomicUsize::new(0);
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.rest_job_command("1", policy, |_cutoff| {
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                let (client, wall_ms) = (client.clone(), wall_ms.clone());
                async move {
                    if n == 0 {
                        // The first attempt's outcome is unknown: the next is lease-bound.
                        return Ok(super::retry::Attempt::Unknown(
                            super::CamundaError::Validation("unknown".into()),
                        ));
                    }
                    // The retry's cut-off falls 50ms ahead on the manual clock; the slow
                    // call returns its kept-alive connection only after the outcome.
                    super::transport_pool::bind_send_cutoff(wall_ms() + 50);
                    let cfg = client.configuration().await?;
                    let url = format!("{}/retry", client.config.rest_address.trim_end_matches('/'));
                    cfg.client
                        .get(&url)
                        .send()
                        .await
                        .map_err(super::CamundaError::Network)?;
                    Ok(super::retry::Attempt::Sent)
                }
            }),
        )
        .await
        .expect("the cut-off ends the retry");
        assert!(
            matches!(outcome, super::retry::JobCommandOutcome::Exhausted(_)),
            "{outcome:?}"
        );
        // Now return the kept-alive connection to the idle pool, after the cut-off.
        release_slow.send(true).unwrap();
        long.await.unwrap().unwrap();
        // A later call goes out on that connection; the retry never does.
        get(client.clone(), "/ok").await.unwrap();
        assert_eq!(retried.load(Ordering::SeqCst), 0, "the retry was sent");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    /// A failed streaming call (`Result<reqwest::Response>` that is an `Err`) must come back
    /// to the caller as its error, not panic while the response is wrapped.
    #[tokio::test]
    async fn admit_on_returns_a_failed_streaming_call_as_its_error() {
        let pool = std::sync::Arc::new(super::TransportPool::new(
            &super::super::config::TransportPoolConfig {
                max_in_flight: 1,
                overflow: super::super::config::PoolOverflow::FailFast,
                max_wait_ms: 0,
            },
            super::clock::live_clock(),
        ));
        let out: super::Result<reqwest::Response> = super::CamundaClient::admit_on(&pool, async {
            Err(crate::runtime::errors::CamundaError::Validation(
                "boom".into(),
            ))
        })
        .await;
        assert!(matches!(
            out,
            Err(crate::runtime::errors::CamundaError::Validation(m)) if m == "boom"
        ));
        assert_eq!(pool.stats().in_flight, 0);
    }

    /// A streaming call releases its admission once its body is read to the end, while the
    /// caller still holds the response.
    #[tokio::test]
    async fn a_streaming_call_releases_its_admission_when_its_body_is_read_while_kept() {
        let pool = std::sync::Arc::new(super::TransportPool::new(
            &super::super::config::TransportPoolConfig {
                max_in_flight: 1,
                overflow: super::super::config::PoolOverflow::FailFast,
                max_wait_ms: 0,
            },
            super::clock::live_clock(),
        ));
        let mut response: reqwest::Response = super::CamundaClient::admit_on(&pool, async {
            Ok(reqwest::Response::from(http::Response::new(
                reqwest::Body::from("payload"),
            )))
        })
        .await
        .unwrap();
        assert_eq!(
            pool.stats().in_flight,
            1,
            "the unread body holds the admission"
        );
        let mut read = Vec::new();
        while let Some(chunk) = response.chunk().await.unwrap() {
            read.extend_from_slice(&chunk);
        }
        assert_eq!(read, b"payload");
        assert_eq!(
            pool.stats().in_flight,
            0,
            "a fully read body released its admission"
        );
        drop(response);
        assert_eq!(pool.stats().in_flight, 0);
    }

    #[cfg(feature = "rustls")]
    fn self_signed_ca_pem() -> String {
        rcgen::generate_simple_self_signed(vec!["localhost".into()])
            .unwrap()
            .cert
            .pem()
    }

    fn https_options() -> super::CamundaOptions {
        super::CamundaOptions::new()
            .with("CAMUNDA_REST_ADDRESS", "https://localhost:8443")
            .with("CAMUNDA_AUTH_STRATEGY", "NONE")
    }

    /// A caller-supplied HTTP client carries a TLS policy the SDK cannot see (custom
    /// verifier, pinned or restricted roots), so an `https://` gateway must never get a
    /// Falcon `wss://` connector built from `config.tls`: it stays on REST.
    #[tokio::test]
    async fn custom_http_client_gets_no_falcon_tls_for_https() {
        let client =
            super::CamundaClient::new(https_options().with_http_client(reqwest::Client::new()))
                .unwrap();
        assert!(client.falcon_tls.is_none());
    }

    /// A caller-supplied HTTP client against a plaintext gateway keeps plain `ws://`:
    /// there is no TLS policy to diverge from.
    #[tokio::test]
    async fn custom_http_client_keeps_plain_falcon_for_http() {
        let client = super::CamundaClient::new(
            super::CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", "http://localhost:8080")
                .with("CAMUNDA_AUTH_STRATEGY", "NONE")
                .with_http_client(reqwest::Client::new()),
        )
        .unwrap();
        assert!(!client.falcon_tls.as_ref().unwrap().is_tls());
    }

    /// The SDK-built client resolves the TLS files once, at construction: removing (or
    /// rotating) `CAMUNDA_MTLS_CA_PATH` afterwards cannot leave Falcon with different
    /// roots than REST, or without a connector while REST still works.
    #[cfg(feature = "rustls")]
    #[tokio::test]
    async fn falcon_tls_is_snapshotted_at_construction() {
        let path = std::env::temp_dir().join(format!(
            "camunda-sdk-falcon-ca-{}-{:?}.pem",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&path, self_signed_ca_pem()).unwrap();
        let client = super::CamundaClient::new(
            https_options().with("CAMUNDA_MTLS_CA_PATH", path.to_string_lossy()),
        );
        std::fs::remove_file(&path).unwrap();
        let client = client.unwrap();
        assert!(client.falcon_tls.as_ref().unwrap().is_tls());
    }

    /// With Falcon disabled by config no connector is built at all.
    #[tokio::test]
    async fn falcon_disabled_builds_no_connector() {
        let client =
            super::CamundaClient::new(https_options().with("CAMUNDA_FALCON", "false")).unwrap();
        assert!(client.falcon_tls.is_none());
    }

    /// A terminal command answered 429/503 was definitely not applied (`settle.json`,
    /// `ackNotApplied`): it does not count as sent, so the worker's automatic command still
    /// goes out. A 4xx rejection and an unknown outcome do count.
    #[tokio::test]
    async fn only_a_definite_not_applied_answer_clears_the_ledger_mark() {
        use crate::runtime::command_ledger::{CommandLedger, TerminalCommand};
        let sent = Some(TerminalCommand::Complete);
        use super::AnsweredBy::{LaterHop, Original, Unobserved};
        for (status, answered_by, expected) in [
            (429u16, Original, None),
            (503, Original, None),
            (400, Original, sent),
            (504, Original, sent),
            // Not provably the original request's answer: it may have been applied.
            (429, LaterHop, sent),
            (503, LaterHop, sent),
            (429, Unobserved, sent),
            (503, Unobserved, sent),
        ] {
            let ledger = CommandLedger::default();
            let act = ledger.register("1", None);
            let pending = ledger.pending("1", None, TerminalCommand::Complete);
            pending.record();
            let err = super::CamundaError::Api { status, body: None };
            super::settle_pending(Some(&pending), &Err(err), answered_by);
            assert_eq!(
                act.terminal_command_sent(),
                expected,
                "status {status} {answered_by:?}"
            );
        }
    }

    /// A 429 / 503 is retried as not-applied unless a redirect was followed.
    #[test]
    fn a_not_applied_status_of_a_later_hop_is_an_unknown_attempt() {
        use super::AnsweredBy::{LaterHop, Original, Unobserved};
        for status in [429u16, 503] {
            for (answered_by, unknown) in [(Original, false), (Unobserved, false), (LaterHop, true)]
            {
                let err = super::CamundaError::Api { status, body: None };
                let got = super::finish_attempt(Err(err), answered_by);
                assert_eq!(
                    matches!(got, Ok(super::retry::Attempt::Unknown(_))),
                    unknown,
                    "status {status} {answered_by:?}"
                );
            }
        }
    }

    /// Issue #232: a request that cannot be built (an invalid auth header) fails before
    /// dispatch, in the preflight, so it is returned before the command is recorded.
    #[test]
    fn a_request_build_failure_is_caught_before_dispatch() {
        use camunda_orchestration_api_client::apis::configuration::Configuration;
        let ok = Configuration {
            base_path: "http://localhost:8080/v2".into(),
            ..Default::default()
        };
        assert!(super::preflight_job_command::<()>(&ok, "1", "completion", None).is_ok());
        let bad = Configuration {
            bearer_access_token: Some("bad\ntoken".into()),
            ..ok
        };
        assert!(super::preflight_job_command::<()>(&bad, "1", "completion", None).is_err());
    }

    /// Issue #232: a connect failure is not-sent only when it is known to be pre-dispatch
    /// (no redirect followed, on a client that reports redirects).
    #[tokio::test]
    async fn a_connect_failure_is_not_sent_only_when_known_pre_dispatch() {
        use crate::runtime::command_ledger::{CommandLedger, TerminalCommand};
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/x", dead.local_addr().unwrap());
        drop(dead);
        let sent = Some(TerminalCommand::Complete);
        for (answered_by, expected) in [
            (super::AnsweredBy::Original, None),
            (super::AnsweredBy::LaterHop, sent),
            (super::AnsweredBy::Unobserved, sent),
        ] {
            let ledger = CommandLedger::default();
            let act = ledger.register("1", None);
            let pending = ledger.pending("1", None, TerminalCommand::Complete);
            pending.record();
            let err = reqwest::Client::new().post(&url).send().await.unwrap_err();
            assert!(err.is_connect());
            super::settle_pending(
                Some(&pending),
                &Err(super::CamundaError::Network(err)),
                answered_by,
            );
            assert_eq!(act.terminal_command_sent(), expected);
        }
    }

    /// Issue #221: explicit job-command retry settings replace lower-priority values before
    /// parsing, so an invalid value they override cannot fail client construction.
    #[test]
    fn explicit_job_command_retry_overrides_invalid_lower_priority_values() {
        let client = super::CamundaClient::new(
            super::CamundaOptions::new()
                .with("CAMUNDA_JOB_COMMAND_RETRY_UNFENCED", "bogus")
                .with("CAMUNDA_JOB_COMMAND_RETRY_LEASE_MARGIN_MS", "nan")
                .with_job_command_retry(super::JobCommandRetryConfig {
                    unfenced_fail_and_error: super::UnfencedFailAndError::WithinLease,
                    lease_margin_ms: 500,
                }),
        )
        .expect("explicit settings win");
        let got = client.config().job_command_retry;
        assert_eq!(
            got.unfenced_fail_and_error,
            super::UnfencedFailAndError::WithinLease
        );
        assert_eq!(got.lease_margin_ms, 500);
    }

    #[test]
    fn falcon_only_serves_the_default_tenant() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(super::falcon_supports_tenants(&v(&["<default>"])));
        assert!(!super::falcon_supports_tenants(&v(&["tenant-a"])));
        assert!(!super::falcon_supports_tenants(&v(&[
            "<default>",
            "tenant-a"
        ])));
        assert!(!super::falcon_supports_tenants(&v(&[])));
    }

    use super::*;

    /// A create that sets a field the falcon frame cannot carry goes over REST, so the
    /// field is not silently dropped; a plain one may use the stream.
    #[test]
    fn falcon_create_keeps_fields_it_cannot_carry_on_rest() {
        use models::ProcessInstanceCreationInstruction as I;
        let by_id = || {
            models::ProcessInstanceCreationInstructionById::new(
                models::ProcessDefinitionId::assume_exists("p"),
            )
        };
        let plain = I::ProcessInstanceCreationInstructionById(Box::new(by_id()));
        assert_eq!(falcon_create_rest_only_field(&plain), None);

        let mut b = by_id();
        b.runtime_instructions = Some(vec![Default::default()]);
        assert_eq!(
            falcon_create_rest_only_field(&I::ProcessInstanceCreationInstructionById(Box::new(b))),
            Some("runtimeInstructions")
        );
        let mut b = by_id();
        b.runtime_instructions = Some(vec![]);
        assert_eq!(
            falcon_create_rest_only_field(&I::ProcessInstanceCreationInstructionById(Box::new(b))),
            None
        );
        let mut b = by_id();
        b.process_definition_version = Some(3);
        assert_eq!(
            falcon_create_rest_only_field(&I::ProcessInstanceCreationInstructionById(Box::new(b))),
            Some("processDefinitionVersion")
        );
        let mut b = by_id();
        b.start_instructions = Some(vec![Default::default()]);
        assert_eq!(
            falcon_create_rest_only_field(&I::ProcessInstanceCreationInstructionById(Box::new(b))),
            Some("startInstructions")
        );

        let mut k = models::ProcessInstanceCreationInstructionByKey::new(
            models::ProcessDefinitionKey::assume_exists("1"),
        );
        k.tags = Some(vec!["t".into()]);
        assert_eq!(
            falcon_create_rest_only_field(&I::ProcessInstanceCreationInstructionByKey(Box::new(k))),
            Some("tags")
        );
        let mut k = models::ProcessInstanceCreationInstructionByKey::new(
            models::ProcessDefinitionKey::assume_exists("1"),
        );
        k.operation_reference = Some(7);
        assert_eq!(
            falcon_create_rest_only_field(&I::ProcessInstanceCreationInstructionByKey(Box::new(k))),
            Some("operationReference")
        );
    }

    /// Falcon create failures: an answer is classified by status; a lost ack is an
    /// unknown outcome; a failure to send the frame never reached the server.
    #[test]
    fn falcon_create_failures_are_classified() {
        use retry::NonIdempotentFailure as F;
        assert!(matches!(
            falcon_create_failure(CamundaError::Api {
                status: 503,
                body: None
            }),
            F::Dispatched {
                err: CamundaError::Api { status: 503, .. },
                ..
            }
        ));
        assert!(matches!(
            falcon_create_failure(CamundaError::OutcomeUnknown {
                source: Box::new(CamundaError::config("falcon create timed out")),
            }),
            F::Dispatched {
                err: CamundaError::OutcomeUnknown { .. },
                ..
            }
        ));
        assert!(matches!(
            falcon_create_failure(CamundaError::config("link closed")),
            F::NotSent(_)
        ));
    }
    use camunda_orchestration_api_client::apis::process_definition_api;

    /// Build a config carrying the given default tenant id (and nothing else).
    fn cfg_with_tenant(tenant: Option<&str>) -> CamundaConfig {
        let mut map = std::collections::HashMap::new();
        if let Some(t) = tenant {
            map.insert("CAMUNDA_TENANT_ID".to_string(), t.to_string());
        }
        CamundaConfig::resolve(&|_| None, &map).expect("valid config")
    }

    #[test]
    fn default_tenant_fills_missing_newtype() {
        let cfg = cfg_with_tenant(Some("acme"));
        let out = apply_default_tenant(None, &cfg);
        assert_eq!(out.as_ref().map(|t| t.value()), Some("acme"));
    }

    #[test]
    fn default_tenant_keeps_explicit_newtype() {
        let cfg = cfg_with_tenant(Some("acme"));
        let explicit = models::TenantId::assume_exists("other");
        let out = apply_default_tenant(Some(explicit), &cfg);
        assert_eq!(out.as_ref().map(|t| t.value()), Some("other"));
    }

    #[test]
    fn default_tenant_is_builtin_when_unconfigured() {
        let cfg = cfg_with_tenant(None);
        assert_eq!(
            apply_default_tenant(None, &cfg).as_ref().map(|t| t.value()),
            Some("<default>")
        );
        assert_eq!(
            apply_default_tenant_str(None, &cfg).as_deref(),
            Some("<default>")
        );
    }

    fn suspend_by_id(
        tenant: Option<&str>,
    ) -> process_definition_api::SuspendProcessDefinitionsParams {
        let mut b = models::ProcessDefinitionSuspensionInstructionById::new(
            models::ProcessDefinitionId::assume_exists("p"),
        );
        b.tenant_id = tenant.map(models::TenantId::assume_exists);
        process_definition_api::SuspendProcessDefinitionsParams {
            process_definition_suspension_instruction:
                models::ProcessDefinitionSuspensionInstruction::ProcessDefinitionSuspensionInstructionById(
                    Box::new(b),
                ),
        }
    }

    fn suspend_tenant(
        p: &process_definition_api::SuspendProcessDefinitionsParams,
    ) -> Option<String> {
        match &p.process_definition_suspension_instruction {
            models::ProcessDefinitionSuspensionInstruction::ProcessDefinitionSuspensionInstructionById(b) => {
                b.tenant_id.as_ref().map(|t| t.value().to_string())
            }
            _ => panic!("by-id variant expected"),
        }
    }

    #[test]
    fn suspend_by_id_gets_default_tenant() {
        use crate::runtime::facade_generated::inject_default_tenant_suspend_process_definitions as inject;
        let p = inject(suspend_by_id(None), &cfg_with_tenant(Some("acme")));
        assert_eq!(suspend_tenant(&p).as_deref(), Some("acme"));
        let p = inject(suspend_by_id(None), &cfg_with_tenant(None));
        assert_eq!(suspend_tenant(&p).as_deref(), Some("<default>"));
        let p = inject(suspend_by_id(Some("other")), &cfg_with_tenant(Some("acme")));
        assert_eq!(suspend_tenant(&p).as_deref(), Some("other"));
    }

    #[test]
    fn suspend_by_key_gets_no_tenant() {
        use crate::runtime::facade_generated::inject_default_tenant_suspend_process_definitions as inject;
        let p = process_definition_api::SuspendProcessDefinitionsParams {
            process_definition_suspension_instruction:
                models::ProcessDefinitionSuspensionInstruction::ProcessDefinitionSuspensionInstructionByKey(
                    Box::new(models::ProcessDefinitionSuspensionInstructionByKey::new(
                        models::ProcessDefinitionKey::assume_exists("1"),
                    )),
                ),
        };
        let p = inject(p, &cfg_with_tenant(Some("acme")));
        let json = serde_json::to_value(&p.process_definition_suspension_instruction).unwrap();
        assert!(json.get("tenantId").is_none(), "{json}");
    }

    #[test]
    fn resume_by_id_gets_default_tenant() {
        use crate::runtime::facade_generated::inject_default_tenant_resume_process_definitions as inject;
        let mut b = models::ProcessDefinitionResumptionInstructionById::new(
            models::ProcessDefinitionId::assume_exists("p"),
        );
        b.tenant_id = None;
        let p = process_definition_api::ResumeProcessDefinitionsParams {
            process_definition_resumption_instruction:
                models::ProcessDefinitionResumptionInstruction::ProcessDefinitionResumptionInstructionById(
                    Box::new(b),
                ),
        };
        let p = inject(p, &cfg_with_tenant(None));
        let json = serde_json::to_value(&p.process_definition_resumption_instruction).unwrap();
        assert_eq!(json["tenantId"], "<default>");
    }

    fn activation(
        ids: Option<Vec<&str>>,
        filter: Option<models::TenantFilterEnum>,
    ) -> models::JobActivationRequest {
        let mut r = models::JobActivationRequest::new("t".into(), 1000, 5);
        r.tenant_ids = ids.map(|v| v.into_iter().map(models::TenantId::assume_exists).collect());
        r.tenant_filter = filter;
        r
    }

    fn ids(r: &models::JobActivationRequest) -> Option<Vec<String>> {
        r.tenant_ids
            .as_ref()
            .map(|v| v.iter().map(|t| t.value().to_string()).collect())
    }

    #[test]
    fn activate_jobs_defaults_tenant_ids() {
        let unconfigured = cfg_with_tenant(None);
        let configured = cfg_with_tenant(Some("acme"));
        for filter in [None, Some(models::TenantFilterEnum::Provided)] {
            for given in [None, Some(vec![])] {
                let mut r = activation(given.clone(), filter);
                apply_default_job_tenants(&mut r, &unconfigured);
                assert_eq!(ids(&r), Some(vec!["<default>".to_string()]));
                let mut r = activation(given, filter);
                apply_default_job_tenants(&mut r, &configured);
                assert_eq!(ids(&r), Some(vec!["acme".to_string()]));
            }
        }
        let mut r = activation(Some(vec!["x"]), None);
        apply_default_job_tenants(&mut r, &configured);
        assert_eq!(ids(&r), Some(vec!["x".to_string()]));
        let mut r = activation(None, Some(models::TenantFilterEnum::Assigned));
        apply_default_job_tenants(&mut r, &configured);
        assert_eq!(ids(&r), None);
    }

    #[test]
    fn activate_probes_defaults_tenant_ids() {
        use crate::runtime::facade_generated::inject_default_tenant_ids_activate_probes as inject;
        let probe = |ids: Option<Vec<&str>>, filter: Option<models::TenantFilterEnum>| {
            let mut r =
                models::ProbeActivationRequest::new(vec![models::ProbeId::assume_exists("p")], 1);
            r.tenant_ids =
                ids.map(|v| v.into_iter().map(models::TenantId::assume_exists).collect());
            r.tenant_filter = filter;
            probe_api::ActivateProbesParams {
                probe_activation_request: r,
            }
        };
        let tenants = |p: &probe_api::ActivateProbesParams| -> Option<Vec<String>> {
            p.probe_activation_request
                .tenant_ids
                .as_ref()
                .map(|v| v.iter().map(|t| t.value().to_string()).collect())
        };
        let unconfigured = cfg_with_tenant(None);
        let configured = cfg_with_tenant(Some("acme"));
        for filter in [None, Some(models::TenantFilterEnum::Provided)] {
            for given in [None, Some(vec![])] {
                let p = inject(probe(given.clone(), filter), &unconfigured);
                assert_eq!(tenants(&p), Some(vec!["<default>".to_string()]));
                let p = inject(probe(given, filter), &configured);
                assert_eq!(tenants(&p), Some(vec!["acme".to_string()]));
            }
        }
        let p = inject(probe(Some(vec!["x"]), None), &configured);
        assert_eq!(tenants(&p), Some(vec!["x".to_string()]));
        let p = inject(
            probe(None, Some(models::TenantFilterEnum::Assigned)),
            &configured,
        );
        assert_eq!(tenants(&p), None);
    }

    #[test]
    fn default_tenant_str_fills_missing() {
        let cfg = cfg_with_tenant(Some("acme"));
        assert_eq!(
            apply_default_tenant_str(None, &cfg).as_deref(),
            Some("acme")
        );
    }

    #[test]
    fn default_tenant_str_keeps_explicit() {
        let cfg = cfg_with_tenant(Some("acme"));
        let out = apply_default_tenant_str(Some("other".to_string()), &cfg);
        assert_eq!(out.as_deref(), Some("other"));
    }

    #[test]
    fn tenant_id_roundtrips_through_string() {
        // The deployment param and expression request carry the tenant as a plain String;
        // the conditional instruction carries it as a TenantId newtype. Both must serialize
        // the same value onto the wire.
        let cfg = cfg_with_tenant(Some("acme"));
        let as_str = apply_default_tenant_str(None, &cfg).expect("injected");
        let as_newtype = apply_default_tenant(None, &cfg).expect("injected");
        assert_eq!(as_str, as_newtype.value());
    }

    fn client_with_tenant(tenant: Option<&str>) -> CamundaClient {
        let mut options = CamundaOptions::new();
        if let Some(t) = tenant {
            options = options.with("CAMUNDA_DEFAULT_TENANT_ID", t);
        }
        CamundaClient::new(options).expect("client builds")
    }

    fn tenant_of(
        instruction: &models::ProcessInstanceCreationInstruction,
    ) -> Option<&models::TenantId> {
        use models::ProcessInstanceCreationInstruction as I;
        match instruction {
            I::ProcessInstanceCreationInstructionById(b) => b.tenant_id.as_ref(),
            I::ProcessInstanceCreationInstructionByKey(b) => b.tenant_id.as_ref(),
            I::ProcessInstanceCreationInstructionByVersionTag(b) => b.tenant_id.as_ref(),
        }
    }

    #[test]
    fn injects_default_tenant_into_every_creation_instruction_variant() {
        use models::ProcessInstanceCreationInstruction as I;
        let client = client_with_tenant(Some("acme"));

        let by_id = I::ProcessInstanceCreationInstructionById(Box::new(
            models::ProcessInstanceCreationInstructionById::new(
                models::ProcessDefinitionId::assume_exists("order-process"),
            ),
        ));
        let by_key = I::ProcessInstanceCreationInstructionByKey(Box::new(
            models::ProcessInstanceCreationInstructionByKey::new(
                models::ProcessDefinitionKey::assume_exists("2251799813686749"),
            ),
        ));
        let by_version_tag = I::ProcessInstanceCreationInstructionByVersionTag(Box::new(
            models::ProcessInstanceCreationInstructionByVersionTag::new(
                models::ProcessDefinitionId::assume_exists("order-process"),
                "v2.1".to_string(),
            ),
        ));

        for instruction in [by_id, by_key, by_version_tag] {
            let injected = client.inject_instance_tenant(instruction);
            assert_eq!(
                tenant_of(&injected).map(|t| t.value()),
                Some("acme"),
                "default tenant must be injected into {injected:?}"
            );
        }
    }

    #[test]
    fn explicit_tenant_wins_over_the_default() {
        use models::ProcessInstanceCreationInstruction as I;
        let client = client_with_tenant(Some("acme"));

        let mut instruction = models::ProcessInstanceCreationInstructionByVersionTag::new(
            models::ProcessDefinitionId::assume_exists("order-process"),
            "v2.1".to_string(),
        );
        instruction.tenant_id = Some(models::TenantId::assume_exists("other"));
        let injected = client.inject_instance_tenant(
            I::ProcessInstanceCreationInstructionByVersionTag(Box::new(instruction)),
        );
        assert_eq!(tenant_of(&injected).map(|t| t.value()), Some("other"));
    }

    // --- Untagged-enum deserialization ordering (hook 16) --------------------

    #[test]
    fn version_tag_variant_wins_over_by_id_during_deserialization() {
        use models::ProcessInstanceCreationInstruction as I;
        // A payload carrying BOTH id and version tag must decode as the more-specific
        // ByVersionTag variant, not greedily as ById (which would silently drop the tag).
        let json = r#"{"processDefinitionId":"orders","processDefinitionVersionTag":"v2"}"#;
        let decoded: I = serde_json::from_str(json).expect("decodes");
        match &decoded {
            I::ProcessInstanceCreationInstructionByVersionTag(b) => {
                assert_eq!(b.process_definition_version_tag, "v2");
            }
            other => panic!("expected ByVersionTag, got {other:?}"),
        }
        // Round-trip must preserve the tag.
        let reencoded = serde_json::to_value(&decoded).expect("encodes");
        assert_eq!(reencoded["processDefinitionVersionTag"], "v2");
    }

    #[test]
    fn id_only_payload_still_decodes_as_by_id() {
        use models::ProcessInstanceCreationInstruction as I;
        let decoded: I =
            serde_json::from_str(r#"{"processDefinitionId":"orders"}"#).expect("decodes");
        assert!(matches!(
            decoded,
            I::ProcessInstanceCreationInstructionById(_)
        ));
    }

    #[test]
    fn key_payload_still_decodes_as_by_key() {
        use models::ProcessInstanceCreationInstruction as I;
        let decoded: I = serde_json::from_str(r#"{"processDefinitionKey":"2251799813686749"}"#)
            .expect("decodes");
        assert!(matches!(
            decoded,
            I::ProcessInstanceCreationInstructionByKey(_)
        ));
    }

    // --- Enum-backed exact-match wrappers (hook 15) --------------------------

    #[test]
    fn enum_exact_match_preserves_the_enum_value() {
        use models::BatchOperationStateFilterProperty as P;
        // A bare enum string must decode as the exact-match branch and round-trip.
        let decoded: P = serde_json::from_str(r#""ACTIVE""#).expect("decodes");
        match &decoded {
            P::BatchOperationStateExactMatch(b) => {
                assert_eq!(b.0, models::BatchOperationStateEnum::Active);
            }
            other => panic!("expected BatchOperationStateExactMatch, got {other:?}"),
        }
        assert_eq!(serde_json::to_value(&decoded).expect("encodes"), "ACTIVE");
    }

    #[test]
    fn enum_advanced_filter_is_not_swallowed_by_exact_match() {
        use models::BatchOperationStateFilterProperty as P;
        // The advanced-filter object must NOT be captured by the exact-match branch.
        let decoded: P = serde_json::from_str(r#"{"$in":["ACTIVE"]}"#).expect("decodes");
        match &decoded {
            P::AdvancedBatchOperationStateFilter(b) => {
                assert_eq!(
                    b.dollar_in.as_deref(),
                    Some(&[models::BatchOperationStateEnum::Active][..])
                );
            }
            other => panic!("expected AdvancedBatchOperationStateFilter, got {other:?}"),
        }
    }

    // --- Drain operations bypass the backpressure gate -----------------------

    // Regression: a probe answer finishes work a worker already activated, so it must not queue
    // behind the permits that pending probe creations and activation long polls hold. With the
    // only permit held, the answer must still be sent. The address refuses connections, so the
    // request fails at once; a gated answer would instead wait for the permit and time out.
    #[tokio::test(flavor = "current_thread")]
    async fn answer_probe_is_sent_while_every_permit_is_held() {
        // Authentication is pinned off: the environment may export OAuth settings, and a token
        // request would then be what this test waits on, not the refused connection.
        let client = CamundaClient::new(
            CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", "http://127.0.0.1:1")
                .with("CAMUNDA_AUTH_STRATEGY", "NONE"),
        )
        .expect("client builds");
        client.bp.test_force_cap(1);
        let _held = client.bp.acquire_guard().await.expect("first permit");

        let params = probe_api::AnswerProbeParams {
            probe_key: "2251799813685249".to_string(),
            probe_answer_request: models::ProbeAnswerRequest::Unsupported(Box::new(
                models::ProbeUnsupportedAnswerRequest::new(),
            )),
        };
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.answer_probe(params),
        )
        .await;

        let result =
            outcome.expect("answer_probe queued behind a held permit instead of being sent");
        assert!(
            matches!(result, Err(CamundaError::Network(_))),
            "expected the refused connection, got {result:?}"
        );
    }

    // --- Gated operations defer auth until a permit is acquired --------------

    // Regression: a gated operation must build its
    // `Configuration` — which captures / refreshes the OAuth bearer token — *inside* the
    // guarded future, so the token is read only after a backpressure permit is acquired.
    // Capturing it earlier meant a request queued behind a capped gate could send a token
    // that expired while it waited. The ordering is proved generically below
    // (`a_gated_call_defers_op_until_a_permit_is_available`).

    // An activation queued behind the backpressure permit must take its auth probe after
    // the wait: a rejection opened meanwhile holds it without dispatching.
    #[tokio::test]
    async fn activation_permit_wait_is_abandonable_before_sending() {
        let client = client_with_tenant(None);
        client.bp.test_force_cap(1);
        let hold = client.bp.acquire_guard_without_backoff().await.unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran2 = ran.clone();
        let c2 = client.clone();
        let queued = tokio::spawn(async move {
            c2.admitted_activation_or_abandon(
                true,
                true,
                async move {
                    let _ = rx.await;
                },
                async move {
                    ran2.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok::<u8, CamundaError>(7)
                },
            )
            .await
        });
        // Wait until the queued activation is parked as a backpressure waiter.
        for _ in 0..1000 {
            if client.bp.state().waiters == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            client.bp.state().waiters,
            1,
            "the activation must be queued"
        );
        tx.send(()).unwrap();
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), queued)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(out, Activation::Abandoned));
        // The abandoned wait deregistered: no waiter leaks toward MAX_WAITERS.
        assert_eq!(client.bp.state().waiters, 0);
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        // The abandoned wait took no permit: once the holder releases, one is free.
        drop(hold);
        let again = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.bp.acquire_guard_without_backoff(),
        )
        .await
        .expect("the abandoned wait must not leak a permit");
        assert!(again.is_ok());
    }

    #[tokio::test]
    async fn activation_transport_admission_wait_is_abandonable() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let client = client_with_tenant(None);
        // Fill the transport pool: the activation queues for transport admission.
        let cap = client.transport_pool_stats().max_in_flight;
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let mut holders = Vec::new();
        for _ in 0..cap {
            let (c, mut rx) = (client.clone(), release_rx.clone());
            holders.push(tokio::spawn(async move {
                c.on_wire(async move {
                    let _ = rx.wait_for(|r| *r).await;
                    Ok::<(), CamundaError>(())
                })
                .await
            }));
        }
        while client.transport_pool_stats().in_flight < cap {
            tokio::task::yield_now().await;
        }
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let (c2, ran2) = (client.clone(), ran.clone());
        let queued = tokio::spawn(async move {
            c2.admitted_activation_or_abandon(
                true,
                false,
                async move {
                    let _ = rx.await;
                },
                async move {
                    ran2.store(true, Ordering::SeqCst);
                    Ok::<u8, CamundaError>(7)
                },
            )
            .await
        });
        while client.transport_pool_stats().waited == 0 {
            tokio::task::yield_now().await;
        }
        tx.send(()).unwrap();
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), queued)
            .await
            .expect("the abandon ends the transport admission wait")
            .unwrap()
            .unwrap();
        assert!(matches!(out, Activation::Abandoned));
        assert!(!ran.load(Ordering::SeqCst));
        release_tx.send(true).unwrap();
        for h in holders {
            h.await.unwrap().unwrap();
        }
        assert_eq!(client.transport_pool_stats().in_flight, 0);
    }

    #[tokio::test]
    async fn a_started_activation_is_not_dropped_by_abandon() {
        let client = client_with_tenant(None);
        let (abandon_tx, abandon_rx) = tokio::sync::oneshot::channel::<()>();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let c2 = client.clone();
        let queued = tokio::spawn(async move {
            c2.admitted_activation_or_abandon(
                true,
                false,
                async move {
                    let _ = abandon_rx.await;
                },
                async move {
                    // The request has started: the abandon fires while it runs.
                    abandon_tx.send(()).unwrap();
                    let _ = go_rx.await;
                    Ok::<u8, CamundaError>(7)
                },
            )
            .await
        });
        while client.transport_pool_stats().in_flight == 0 {
            tokio::task::yield_now().await;
        }
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        go_tx.send(()).unwrap();
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), queued)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(out, Activation::Ran(7)),
            "a started request was dropped"
        );
    }

    #[tokio::test]
    async fn activation_admission_is_checked_after_the_permit_wait() {
        let client = client_with_tenant(None);
        client.bp.test_force_cap(1);
        let hold = client.bp.acquire_guard_without_backoff().await.unwrap();
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran2 = ran.clone();
        let c2 = client.clone();
        let queued = tokio::spawn(async move {
            c2.admitted_activation(true, true, async move {
                ran2.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok::<u8, CamundaError>(7)
            })
            .await
        });
        tokio::task::yield_now().await;
        client.auth_backoff_step(super::super::contract::AuthEvent::Rejected);
        drop(hold);
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), queued)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(out, Activation::AuthHeld { wait_ms } if wait_ms > 0));
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    // A 401/403 is recorded on the auth window before the permit is released, so an
    // activation queued behind that permit is held instead of dispatching.
    #[tokio::test]
    async fn rejection_is_recorded_before_a_queued_activation_is_admitted() {
        let client = client_with_tenant(None);
        client.bp.test_force_cap(1);
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let c1 = client.clone();
        let first = tokio::spawn(async move {
            c1.admitted_activation(true, true, async move {
                let _ = go_rx.await;
                Err::<u8, CamundaError>(CamundaError::auth("401"))
            })
            .await
        });
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran2 = ran.clone();
        let c2 = client.clone();
        let queued = tokio::spawn(async move {
            c2.admitted_activation(true, true, async move {
                ran2.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok::<u8, CamundaError>(7)
            })
            .await
        });
        tokio::task::yield_now().await;
        go_tx.send(()).unwrap();
        let first = first.await.unwrap().unwrap();
        assert!(matches!(first, Activation::Rejected { auth, .. } if auth.wait_ms > 0));
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), queued)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(out, Activation::AuthHeld { wait_ms } if wait_ms > 0));
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    // A success that clears a rejection wakes workers waiting out the auth window.
    #[tokio::test]
    async fn auth_recovery_wakes_waiters() {
        let client = client_with_tenant(None);
        let recovered = client.auth_recovered();
        tokio::pin!(recovered);
        recovered.as_mut().enable();
        client.auth_backoff_step(super::super::contract::AuthEvent::Rejected);
        client.record_request_ok();
        tokio::time::timeout(std::time::Duration::from_secs(1), recovered)
            .await
            .expect("recovery must notify auth waiters");
    }

    // The worker poll loop owns its retry delay: the activation path must take a free
    // permit without adding the gate's backoff-at-floor sleep (#346).
    #[tokio::test(flavor = "current_thread")]
    async fn guarded_activation_skips_the_gate_backoff_but_keeps_the_cap() {
        let client = client_with_tenant(None);
        client.bp.test_force_cap(1);
        client
            .bp
            .test_force_backoff(std::time::Duration::from_secs(3600));
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.guarded_activation(true, async { Ok::<u8, CamundaError>(7) }),
        )
        .await
        .expect("activation must not sleep the gate backoff");
        assert_eq!(r.unwrap(), 7);

        // The cap still applies: with the only permit held, the op waits. (Re-pin the cap:
        // the success above may have started recovery.)
        client.bp.test_force_cap(1);
        let _hold = client.bp.acquire_guard_without_backoff().await.unwrap();
        let blocked = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            client.guarded_activation(true, async { Ok::<u8, CamundaError>(7) }),
        )
        .await;
        assert!(blocked.is_err(), "activation must still wait for a permit");
    }

    // A first poll (or any poll that did not just wait `activate.error-backoff`) must
    // honour the gate's backoff-at-floor sleep like every other request.
    #[tokio::test(flavor = "current_thread")]
    async fn guarded_activation_without_prior_backoff_honours_the_gate_backoff() {
        let client = client_with_tenant(None);
        client.bp.test_force_cap(1);
        client
            .bp
            .test_force_backoff(std::time::Duration::from_secs(3600));
        let r = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            client.guarded_activation(false, async { Ok::<u8, CamundaError>(7) }),
        )
        .await;
        assert!(r.is_err(), "a first poll must wait the gate backoff");
    }

    fn limited_client(cap: &str, overflow: &str, wait: &str) -> CamundaClient {
        let clock: Arc<dyn Clock> = Arc::new(super::super::clock::ManualClock::new());
        CamundaClient::new(
            CamundaOptions::new()
                .with("CAMUNDA_SDK_INITIATION_MAX_IN_FLIGHT", cap)
                .with("CAMUNDA_SDK_INITIATION_OVERFLOW", overflow)
                .with("CAMUNDA_SDK_INITIATION_MAX_WAIT_MS", wait)
                .with_clock(clock),
        )
        .expect("client builds")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initiation_limiter_is_disabled_by_default() {
        let client = CamundaClient::new(CamundaOptions::new()).expect("client builds");
        let mut slots = Vec::new();
        for _ in 0..300 {
            slots.push(client.admit_initiation().await.expect("admitted"));
        }
        assert_eq!(slots.len(), 300);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initiation_limiter_fail_fast_rejects_at_the_cap_and_frees_on_drop() {
        let client = limited_client("2", "FAIL_FAST", "0");
        let a = client.admit_initiation().await.expect("first");
        let _b = client.admit_initiation().await.expect("second");
        let err = client
            .admit_initiation()
            .await
            .err()
            .expect("third is rejected");
        assert!(matches!(err, CamundaError::Backpressure(_)), "{err:?}");
        drop(a);
        client
            .admit_initiation()
            .await
            .expect("a freed slot admits");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initiation_limiter_block_waits_then_rejects_at_the_deadline() {
        let client = limited_client("1", "BLOCK", "50");
        let _a = client.admit_initiation().await.expect("first");
        let start = client.clock().now();
        let err = client
            .admit_initiation()
            .await
            .err()
            .expect("rejected after waiting");
        assert!(matches!(err, CamundaError::Backpressure(_)), "{err:?}");
        assert!(client.clock().now() - start >= std::time::Duration::from_millis(50));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initiation_limiter_block_admits_when_a_slot_frees() {
        let client = limited_client("1", "BLOCK", "1000");
        let a = client.admit_initiation().await.expect("first");
        let (second, ()) = tokio::join!(client.admit_initiation(), async move {
            tokio::task::yield_now().await;
            drop(a);
        });
        second.expect("admitted once the slot frees");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initiation_limiter_block_with_short_budget_admits_on_release() {
        // A wait budget shorter than any polling step must still see a release before it.
        let client = limited_client("1", "BLOCK", "3");
        let a = client.admit_initiation().await.expect("first");
        let (second, ()) = tokio::join!(client.admit_initiation(), async move {
            tokio::task::yield_now().await;
            drop(a);
        });
        second.expect("admitted on the release notification");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initiation_limiter_block_zero_budget_admits_first_attempt() {
        let client = limited_client("1", "BLOCK", "0");
        let _a = client
            .admit_initiation()
            .await
            .expect("first try waits 0 ms");
        let err = client.admit_initiation().await.err().expect("at the cap");
        assert!(matches!(err, CamundaError::Backpressure(_)), "{err:?}");
    }

    /// A BLOCK client on the system clock: a manual clock's sleep advances time at once,
    /// so a waiter would hit its deadline before any release is observed.
    fn realtime_block_client() -> CamundaClient {
        CamundaClient::new(
            CamundaOptions::new()
                .with("CAMUNDA_SDK_INITIATION_MAX_IN_FLIGHT", "1")
                .with("CAMUNDA_SDK_INITIATION_OVERFLOW", "BLOCK")
                .with("CAMUNDA_SDK_INITIATION_MAX_WAIT_MS", "60000"),
        )
        .expect("client builds")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initiation_limiter_block_admits_every_waiter_in_turn_at_cap_one() {
        let client = Arc::new(realtime_block_client());
        let first = client.admit_initiation().await.expect("first");
        let admitted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..20 {
            let (c, n) = (client.clone(), admitted.clone());
            tasks.push(tokio::spawn(async move {
                let slot = c.admit_initiation().await.expect("admitted in turn");
                n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::task::yield_now().await;
                drop(slot);
            }));
        }
        tokio::task::yield_now().await;
        assert_eq!(admitted.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(first);
        for t in tasks {
            t.await.expect("waiter task");
        }
        assert_eq!(admitted.load(std::sync::atomic::Ordering::SeqCst), 20);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initiation_limiter_cancelled_waiter_does_not_lose_the_wake() {
        let client = Arc::new(realtime_block_client());
        let first = client.admit_initiation().await.expect("first");
        // The cancelled waiter queues first, so it is the one a release would wake.
        let c = client.clone();
        let cancelled = tokio::spawn(async move { c.admit_initiation().await.map(|_| ()) });
        tokio::task::yield_now().await;
        let c = client.clone();
        let survivor = tokio::spawn(async move { c.admit_initiation().await.map(|_| ()) });
        tokio::task::yield_now().await;
        // Release, then cancel the notified waiter before it runs.
        drop(first);
        cancelled.abort();
        survivor
            .await
            .expect("survivor task")
            .expect("the wake passes on to the next waiter");
    }

    #[test]
    fn initiation_limit_is_resolved_beside_the_config() {
        let client = limited_client("4", "BLOCK", "25");
        let limit = client.initiation_limit();
        assert_eq!(limit.max_in_flight, 4);
        assert_eq!(limit.overflow, crate::InitiationOverflow::Block);
        assert_eq!(limit.max_wait_ms, 25);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_gated_call_defers_op_until_a_permit_is_available() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let client = client_with_tenant(None);
        // Pin the gate to a single permit and take it, so any further acquire must queue.
        client.bp.test_force_cap(1);
        let hold = client.bp.acquire_guard().await.expect("first permit");

        let polled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&polled);
        let worker = client.clone();
        let task = tokio::spawn(async move {
            worker
                .guarded_on(SignalClass::Activation, &worker.pool, || {
                    let flag = Arc::clone(&flag);
                    async move {
                        flag.store(true, Ordering::SeqCst);
                        Ok::<(), CamundaError>(())
                    }
                })
                .await
        });

        // Let the spawned task run until it parks waiting for the (held) permit.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            !polled.load(Ordering::SeqCst),
            "op future (which would capture the auth token) was polled before a permit was acquired"
        );

        // Releasing the permit lets the queued op acquire one and only then run.
        drop(hold);
        task.await.expect("task joins").expect("op succeeds");
        assert!(
            polled.load(Ordering::SeqCst),
            "op future must run once a permit is available"
        );
    }

    /// `initiation.json` (`Route_Outcome`): only activation outcomes reach the HTTP gate.
    /// Initiating and exempt calls run while it is saturated, and their 429 / 503 does not
    /// move it.
    #[tokio::test]
    async fn only_activation_calls_use_the_http_gate() {
        let rejected = || async {
            Err::<(), _>(CamundaError::Api {
                status: 503,
                body: None,
            })
        };
        let client = client_with_tenant(None);
        client.bp.test_force_cap(1);
        let hold = client.bp.acquire_guard().await.expect("the only permit");
        let before = client.backpressure_state();
        let bounded = std::time::Duration::from_secs(30);
        tokio::time::timeout(bounded, client.guarded_once(rejected()))
            .await
            .expect("an exempt call does not wait for the gate")
            .expect_err("503");
        tokio::time::timeout(bounded, client.guarded_initiating(rejected))
            .await
            .expect("an initiating call does not wait for the gate")
            .expect_err("503");
        assert_eq!(
            format!("{:?}", client.backpressure_state()),
            format!("{before:?}"),
            "neither outcome moved the gate"
        );
        drop(hold);

        let client = client_with_tenant(None);
        let before = format!("{:?}", client.backpressure_state());
        let _ = client
            .guarded_on(SignalClass::Activation, &client.pool, rejected)
            .await;
        assert_ne!(
            format!("{:?}", client.backpressure_state()),
            before,
            "a rejected activation shrinks the gate"
        );
    }

    // --- Static bearer token (BEARER strategy) -------------------------------

    /// With `CAMUNDA_AUTH_STRATEGY=BEARER` a REST operation carries the static token.
    #[tokio::test]
    async fn bearer_strategy_sends_the_token_on_rest_calls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                head.extend_from_slice(&buf[..n]);
            }
            sock.write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8_lossy(&head).to_ascii_lowercase()
        });
        let client = CamundaClient::new(
            CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", format!("http://{addr}"))
                .with("CAMUNDA_AUTH_STRATEGY", "BEARER")
                .with("CAMUNDA_BEARER_TOKEN", "static-token-123"),
        )
        .expect("client builds");
        client.get_status().await.expect("status call succeeds");
        let head = server.await.unwrap();
        assert!(
            head.contains("authorization: bearer static-token-123"),
            "REST request lacked the bearer header: {head}"
        );
    }

    /// `search_variables_as` skips a variable whose `value` was omitted (an older
    /// server), but still decodes the JSON texts `""` and `null`, in result order.
    #[tokio::test]
    async fn search_variables_as_skips_omitted_values_and_keeps_order() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let mut req = Vec::new();
            let head_end = loop {
                if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break req.len();
                }
                req.extend_from_slice(&buf[..n]);
            };
            let head = String::from_utf8_lossy(&req[..head_end]).to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map(|v| v.trim().parse().unwrap())
                .unwrap_or(0);
            while req.len() < head_end + len {
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
            }
            let body = concat!(
                r#"{"items":["#,
                r#"{"name":"missing"},"#,
                r#"{"name":"empty","value":"\"\""},"#,
                r#"{"name":"null","value":"null"}"#,
                r#"]}"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let client = CamundaClient::new(
            CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", format!("http://{addr}"))
                .with("CAMUNDA_AUTH_STRATEGY", "NONE"),
        )
        .expect("client builds");
        let values: Vec<Option<String>> = client
            .search_variables_as(models::VariableSearchQuery::default())
            .await
            .expect("search succeeds");
        server.await.unwrap();
        assert_eq!(values, vec![Some(String::new()), None]);
    }

    /// `BEARER` without a token fails at client construction.
    #[test]
    fn bearer_strategy_without_token_fails_client_construction() {
        let err = CamundaClient::new(
            CamundaOptions::new()
                .with("CAMUNDA_AUTH_STRATEGY", "BEARER")
                .with("CAMUNDA_BEARER_TOKEN", ""),
        )
        .err()
        .expect("construction must fail");
        assert!(err.to_string().contains("CAMUNDA_BEARER_TOKEN"), "{err}");
    }

    // --- Unknown outcome on createProcessInstance (issue #337) ----------------

    const SCRIPTED_OK_BODY: &str = concat!(
        r#"{"processDefinitionId":"p","processDefinitionVersion":1,"tenantId":"<default>","#,
        r#""variables":{},"processDefinitionKey":"1","processInstanceKey":"2","tags":[],"businessId":null,"#,
        r#""processName":"","#,
        r#""deploymentKey":"3","deployments":[],"messageKey":"4","signalKey":"5"}"#
    );

    /// A server answering request `n` with `statuses[n]` (the last one repeats). Returns
    /// its address and the number of requests it received.
    async fn scripted_server(
        statuses: Vec<u16>,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicU32>) {
        use std::sync::atomic::{AtomicU32, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicU32::new(0));
        let seen = count.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let mut req = Vec::new();
                // Read the head, then the body by content-length.
                let head_end = loop {
                    if let Some(p) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break 0,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                };
                if head_end == 0 {
                    continue;
                }
                let head = String::from_utf8_lossy(&req[..head_end]).to_ascii_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                // A streamed (multipart file) body is chunked: read to the last chunk, so
                // the answer never races the upload.
                let chunked = head.contains("transfer-encoding: chunked");
                while if chunked {
                    !req[head_end..].ends_with(b"0\r\n\r\n")
                } else {
                    req.len() < head_end + len
                } {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let n = seen.fetch_add(1, Ordering::SeqCst) as usize;
                let status = statuses[n.min(statuses.len() - 1)];
                // A 2xx body every initiating result (create, deploy, publish, broadcast)
                // deserializes from; serde ignores the fields a result does not have.
                let body = if (200..300).contains(&status) {
                    SCRIPTED_OK_BODY
                } else {
                    "{}"
                };
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (addr, count)
    }

    fn unknown_outcome_client(addr: std::net::SocketAddr, opts: CamundaOptions) -> CamundaClient {
        CamundaClient::new(
            opts.with("CAMUNDA_REST_ADDRESS", format!("http://{addr}"))
                .with("CAMUNDA_AUTH_STRATEGY", "NONE")
                .with("CAMUNDA_FALCON", "false")
                .with("CAMUNDA_SDK_HTTP_RETRY_MAX_ATTEMPTS", "4")
                .with("CAMUNDA_SDK_HTTP_RETRY_BASE_DELAY_MS", "1")
                .with("CAMUNDA_SDK_HTTP_RETRY_MAX_DELAY_MS", "2"),
        )
        .expect("client builds")
    }

    fn create_instruction() -> models::ProcessInstanceCreationInstruction {
        serde_json::from_value(serde_json::json!({"processDefinitionId": "p"})).unwrap()
    }

    async fn run_create(
        statuses: Vec<u16>,
        opts: CamundaOptions,
        call: CreateProcessInstanceOptions,
    ) -> (Result<models::CreateProcessInstanceResult>, u32) {
        let (addr, count) = scripted_server(statuses).await;
        let client = unknown_outcome_client(addr, opts);
        let res = client
            .create_process_instance_with_options(create_instruction(), call)
            .await;
        (res, count.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[tokio::test]
    async fn create_unknown_outcome_is_attempted_once_by_default() {
        for status in [500, 502, 504] {
            let (res, attempts) = run_create(
                vec![status],
                CamundaOptions::new(),
                CreateProcessInstanceOptions::new(),
            )
            .await;
            let err = res.expect_err("fails");
            assert!(err.is_outcome_unknown(), "{status}: {err:?}");
            assert_eq!(err.status(), Some(status));
            assert_eq!(attempts, 1, "{status}");
        }
    }

    // --- Initiating calls on 429 / 503 (issue #339) ----------------------------

    /// By default a create that gets 429 / 503 is sent once and fails with the typed
    /// backpressure error, not an unknown outcome.
    #[tokio::test]
    async fn create_backpressure_fails_fast_by_default() {
        for status in [429, 503] {
            let (res, attempts) = run_create(
                vec![status, 200],
                CamundaOptions::new(),
                CreateProcessInstanceOptions::new(),
            )
            .await;
            let err = res.expect_err("fails fast");
            assert!(err.is_server_backpressure(), "{status}: {err:?}");
            assert!(!err.is_outcome_unknown());
            assert_eq!(err.status(), Some(status));
            assert_eq!(attempts, 1, "{status}");
        }
    }

    /// With the opt-in, a create that gets 429 / 503 is retried and succeeds once the
    /// server recovers; a spent budget still fails with the typed backpressure error.
    #[tokio::test]
    async fn create_backpressure_is_retried_with_the_opt_in() {
        for status in [429, 503] {
            let (res, attempts) = run_create(
                vec![status, status, 200],
                CamundaOptions::new().with_retry_initiation_backpressure(true),
                CreateProcessInstanceOptions::new(),
            )
            .await;
            res.expect("succeeds once the server recovers");
            assert_eq!(attempts, 3, "{status}");
        }
        let (res, attempts) = run_create(
            vec![503],
            CamundaOptions::new().with_retry_initiation_backpressure(true),
            CreateProcessInstanceOptions::new(),
        )
        .await;
        let err = res.expect_err("budget spent");
        assert!(err.is_server_backpressure(), "{err:?}");
        assert_eq!(attempts, 4, "max attempts");
        // A later terminal error ends the retries as itself.
        let (res, attempts) = run_create(
            vec![429, 400],
            CamundaOptions::new().with_retry_initiation_backpressure(true),
            CreateProcessInstanceOptions::new(),
        )
        .await;
        let err = res.expect_err("ends with 400");
        assert_eq!(err.status(), Some(400));
        assert!(!err.is_server_backpressure());
        assert_eq!(attempts, 2);
    }

    /// The env var turns the opt-in on; the client setting beats it and a per-call
    /// setting beats both.
    #[tokio::test]
    async fn create_backpressure_opt_in_precedence() {
        for (opts, call, want_attempts) in [
            (
                CamundaOptions::new().with("CAMUNDA_SDK_INITIATION_RETRY_BACKPRESSURE", "on"),
                CreateProcessInstanceOptions::new(),
                2,
            ),
            (
                CamundaOptions::new()
                    .with("CAMUNDA_SDK_INITIATION_RETRY_BACKPRESSURE", "true")
                    .with_retry_initiation_backpressure(false),
                CreateProcessInstanceOptions::new(),
                1,
            ),
            (
                CamundaOptions::new().with_retry_initiation_backpressure(true),
                CreateProcessInstanceOptions::new().with_retry_initiation_backpressure(false),
                1,
            ),
            (
                CamundaOptions::new(),
                CreateProcessInstanceOptions::new().with_retry_initiation_backpressure(true),
                2,
            ),
        ] {
            let (res, attempts) = run_create(vec![429, 200], opts, call).await;
            assert_eq!(attempts, want_attempts);
            assert_eq!(res.is_ok(), want_attempts == 2);
        }
        let client = unknown_outcome_client("127.0.0.1:1".parse().unwrap(), CamundaOptions::new());
        assert!(
            !client.config().retry_initiation_backpressure,
            "off by default"
        );
    }

    /// A connect failure before sending is still retried by default.
    #[tokio::test]
    async fn create_not_sent_failures_are_still_retried() {
        // Nothing listens on the port: every attempt fails before sending.
        let client = unknown_outcome_client("127.0.0.1:1".parse().unwrap(), CamundaOptions::new());
        let err = client
            .create_process_instance(create_instruction())
            .await
            .expect_err("unreachable");
        assert!(!err.is_server_backpressure());
        assert!(!err.is_outcome_unknown(), "{err:?}");
    }

    /// Which initiating call [`run_initiating`] makes.
    #[derive(Debug, Clone, Copy)]
    enum Initiating {
        Deploy,
        Publish,
        Broadcast,
    }

    async fn run_initiating(
        call: Initiating,
        statuses: Vec<u16>,
        opts: CamundaOptions,
    ) -> (Result<()>, u32) {
        let (addr, count) = scripted_server(statuses).await;
        let client = unknown_outcome_client(addr, opts);
        let res = match call {
            Initiating::Deploy => {
                let path = std::env::temp_dir().join(format!(
                    "camunda-sdk-339-{}-{}.bpmn",
                    std::process::id(),
                    addr.port()
                ));
                std::fs::write(&path, "<definitions/>").unwrap();
                let res = client
                    .create_deployment(resource_api::CreateDeploymentParams {
                        resources: vec![path.clone()],
                        tenant_id: None,
                    })
                    .await
                    .map(drop);
                let _ = std::fs::remove_file(&path);
                res
            }
            Initiating::Publish => client
                .publish_message(
                    serde_json::from_value(serde_json::json!({"name": "m", "correlationKey": "k"}))
                        .unwrap(),
                )
                .await
                .map(drop),
            Initiating::Broadcast => client
                .broadcast_signal(
                    serde_json::from_value(serde_json::json!({"signalName": "s"})).unwrap(),
                )
                .await
                .map(drop),
        };
        (res, count.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// Deploy, publish message and broadcast signal fail fast on 429 / 503 by default and
    /// retry them with the opt-in.
    #[tokio::test]
    async fn other_initiating_calls_fail_fast_on_backpressure_unless_opted_in() {
        for call in [
            Initiating::Deploy,
            Initiating::Publish,
            Initiating::Broadcast,
        ] {
            for status in [429, 503] {
                let (res, attempts) =
                    run_initiating(call, vec![status, 200], CamundaOptions::new()).await;
                let err = res.expect_err("fails fast");
                assert!(err.is_server_backpressure(), "{call:?} {status}: {err:?}");
                assert_eq!(err.status(), Some(status));
                assert_eq!(attempts, 1, "{call:?} {status}");

                let (res, attempts) = run_initiating(
                    call,
                    vec![status, status, 200],
                    CamundaOptions::new().with_retry_initiation_backpressure(true),
                )
                .await;
                res.unwrap_or_else(|e| panic!("{call:?} {status}: {e:?}"));
                assert_eq!(attempts, 3, "{call:?} {status}");
            }
            let (res, attempts) = run_initiating(
                call,
                vec![503],
                CamundaOptions::new().with_retry_initiation_backpressure(true),
            )
            .await;
            assert!(res.expect_err("spent").is_server_backpressure(), "{call:?}");
            assert_eq!(attempts, 4, "{call:?}");
            // Other retryable statuses keep their retry rule.
            let (res, attempts) = run_initiating(call, vec![502, 200], CamundaOptions::new()).await;
            res.unwrap_or_else(|e| panic!("{call:?} 502: {e:?}"));
            assert_eq!(attempts, 2, "{call:?}");
        }
    }

    /// A caller-supplied client cannot report redirects, so a not-applied status (which
    /// may come from a redirect target after the POST was sent) is not retried without
    /// the opt-in: it is an unknown outcome.
    #[tokio::test]
    async fn create_on_custom_client_does_not_retry_not_applied_status() {
        for status in [429, 503] {
            let (res, attempts) = run_create(
                vec![status],
                CamundaOptions::new().with_http_client(reqwest::Client::new()),
                CreateProcessInstanceOptions::new(),
            )
            .await;
            let err = res.expect_err("fails");
            assert!(err.is_outcome_unknown(), "{status}: {err:?}");
            assert_eq!(attempts, 1, "{status}");
        }
    }

    #[tokio::test]
    async fn create_opt_in_resends_up_to_the_budget() {
        let (res, attempts) = run_create(
            vec![504],
            CamundaOptions::new().with_retry_unknown_outcome(true),
            CreateProcessInstanceOptions::new(),
        )
        .await;
        assert!(res.expect_err("fails").is_outcome_unknown());
        assert_eq!(attempts, 4);
        // The environment variable enables it too.
        let (_, attempts) = run_create(
            vec![504],
            CamundaOptions::new().with("CAMUNDA_SDK_RETRY_UNKNOWN_OUTCOME", "true"),
            CreateProcessInstanceOptions::new(),
        )
        .await;
        assert_eq!(attempts, 4);
    }

    #[tokio::test]
    async fn create_per_call_override_wins() {
        let (_, attempts) = run_create(
            vec![504],
            CamundaOptions::new()
                .with("CAMUNDA_SDK_RETRY_UNKNOWN_OUTCOME", "true")
                .with_retry_unknown_outcome(true),
            CreateProcessInstanceOptions::new().with_retry_unknown_outcome(false),
        )
        .await;
        assert_eq!(attempts, 1);
        let (_, attempts) = run_create(
            vec![504],
            CamundaOptions::new()
                .with("CAMUNDA_SDK_RETRY_UNKNOWN_OUTCOME", "false")
                .with_retry_unknown_outcome(false),
            CreateProcessInstanceOptions::new().with_retry_unknown_outcome(true),
        )
        .await;
        assert_eq!(attempts, 4);
    }

    #[test]
    fn client_setting_overrides_the_env_var() {
        let client = CamundaClient::new(
            CamundaOptions::new()
                .with("CAMUNDA_SDK_RETRY_UNKNOWN_OUTCOME", "true")
                .with_retry_unknown_outcome(false),
        )
        .unwrap();
        assert!(!client.config().retry_unknown_outcome);
        let client = CamundaClient::new(CamundaOptions::new()).unwrap();
        assert!(!client.config().retry_unknown_outcome, "off by default");
    }
}
