//! Job workers: poll for jobs of a given type, run a handler, and apply the result
//! (complete / fail / throw BPMN error) automatically.
//!
//! ```no_run
//! use camunda_orchestration_sdk::{CamundaClient, JobAction, JobWorkerConfig};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let client = CamundaClient::from_env()?;
//! let worker = client.create_job_worker(JobWorkerConfig::new("payment-service"));
//! worker
//!     .run(|job| async move {
//!         println!("handling job {}", job.key());
//!         JobAction::complete_with(serde_json::json!({ "paid": true }))
//!     })
//!     .await?;
//! # Ok(())
//! # }
//! ```

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use serde::Serialize;
use serde_json::Value;

use camunda_orchestration_api_client::models;

use super::backpressure::{is_backpressure_error, BackpressureProfile};
use super::client::{Activation as Admission, CamundaClient};
use super::clock::Clock;
use super::command_ledger::Activation;
use super::config::{JobCommandRetryConfig, UnfencedFailAndError, WorkerDefaults};
use super::contract;
use super::errors::{CamundaError, Result};
use super::falcon::CommandReply;
use super::job_result::CompletionResult;
use super::retry::{JobCommandKind, JobCommandOutcome, JobCommandPolicy, PriorAttempt};

/// Upper bound on how many credits the REST poller materializes — and jobs it asks
/// for — in a single `activate_jobs` request. `max_jobs_to_activate` is a positive
/// `i32`, so a pathological value (e.g. `i32::MAX`) would otherwise make the poll
/// loop eagerly build one `OwnedSemaphorePermit` per credit, spending enormous memory
/// before the first activation ever fires. Capping the per-poll batch keeps that in
/// check: the full in-flight window is still honoured — it just fills over successive
/// polls instead of in one giant grab.
const MAX_ACTIVATE_BATCH: usize = 1024;

/// The worker's activation slots: the contract kernel's [`SlotState`] behind a mutex, with
/// a [`tokio::sync::Notify`] as the waiter queue. The kernel owns the arithmetic (batch
/// size, reserve, release, wake-poller); this adapter only locks, waits and wakes. It is
/// independent of the HTTP permit gate: settling a job never touches the gate.
///
/// REST activations are also held to the kernel's worker-poller limit ([`Aimd`]): it starts
/// at the capacity, shrinks when the server answers an activation with backpressure and
/// grows back while activations succeed. Settling commands are never held by it.
///
/// [`SlotState`]: super::contract::SlotState
/// [`Aimd`]: super::contract::Aimd
struct WorkerSlots {
    state: std::sync::Mutex<super::contract::SlotState>,
    limit: std::sync::Mutex<contract::Aimd>,
    freed: tokio::sync::Notify,
}

/// Successful activations before the worker's activation limit grows a step
/// (`Aimd::recovery_window`).
const ACTIVATION_RECOVERY_WINDOW: u32 = 16;

impl WorkerSlots {
    #[cfg(test)]
    fn new(capacity: usize) -> Arc<Self> {
        Self::with_profile(capacity, BackpressureProfile::Balanced)
    }

    /// Slots for `capacity` jobs. The `Legacy` profile only observes backpressure, so its
    /// activation limit never shrinks.
    fn with_profile(capacity: usize, profile: BackpressureProfile) -> Arc<Self> {
        // The kernel's arithmetic is over `i32`-sized capacities (`max_jobs_to_activate`).
        let capacity = u32::try_from(capacity.clamp(1, i32::MAX as usize)).unwrap_or(1);
        Arc::new(WorkerSlots {
            state: std::sync::Mutex::new(super::contract::SlotState::new(capacity)),
            limit: std::sync::Mutex::new(contract::Aimd::new(
                contract::activation_floor(capacity),
                capacity,
                ACTIVATION_RECOVERY_WINDOW,
                profile == BackpressureProfile::Legacy,
            )),
            freed: tokio::sync::Notify::new(),
        })
    }

    /// Wait until at least `at_least` slots are free (`Free_Slots`).
    async fn wait_free(&self, at_least: u32) {
        self.wait_until(|st| st.free_slots() >= at_least).await;
    }

    /// Wait until the next REST activation may go out: enough slots are free
    /// (`Should_Repoll`, or the configured `threshold`) and the activation limit admits it
    /// (`Admits_RPC`).
    async fn wait_activatable(&self, threshold: Option<u32>) {
        self.wait_until(|st| {
            let batch_free = match threshold {
                Some(n) => st.free_slots() >= n,
                None => contract::should_repoll(st),
            };
            batch_free
                && self
                    .limit
                    .lock()
                    .unwrap()
                    .admits(contract::RpcKind::Activate, st.in_flight)
        })
        .await;
    }

    /// Reserve the next REST activation's batch, within the activation limit.
    fn reserve_activation(self: &Arc<Self>) -> SlotLease {
        let limit = self.limit.lock().unwrap().current_limit;
        let in_flight = self.state.lock().unwrap().in_flight;
        self.reserve_batch(
            limit
                .saturating_sub(in_flight)
                .min(MAX_ACTIVATE_BATCH as u32),
        )
    }

    /// An activation succeeded (`On_Healthy`).
    fn activation_healthy(&self) {
        self.limit.lock().unwrap().on_healthy();
    }

    /// The server answered an activation with backpressure (`On_Backpressure`).
    fn activation_backpressure(&self) {
        self.limit.lock().unwrap().on_backpressure();
    }

    async fn wait_until(&self, ready: impl Fn(&contract::SlotState) -> bool) {
        loop {
            // Register interest before checking, so a concurrent release is not lost.
            let freed = self.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            if ready(&self.state.lock().unwrap()) {
                return;
            }
            freed.await;
        }
    }

    /// Reserve the batch the kernel sizes (`Requested_Batch_Size`, then `Reserve_Slots`),
    /// asking for at most `permitted`.
    fn reserve_batch(self: &Arc<Self>, permitted: u32) -> SlotLease {
        let mut st = self.state.lock().unwrap();
        let want = st.requested_batch_size(permitted);
        let count = st.reserve(want);
        SlotLease {
            slots: Arc::clone(self),
            count,
        }
    }

    /// `Mark_Stopped`: no further batch is sized or reserved.
    fn mark_stopped(&self) {
        self.state.lock().unwrap().mark_stopped();
    }
}

/// Reserved activation slots, released through the kernel (`Release_Slots`) on drop, so a
/// cancelled or panicking job still frees its slot.
#[must_use = "the slots are released as soon as the lease is dropped"]
struct SlotLease {
    slots: Arc<WorkerSlots>,
    count: u32,
}

impl SlotLease {
    /// The number of slots this lease holds.
    fn count(&self) -> u32 {
        self.count
    }

    /// Release every slot beyond the first `keep`.
    fn truncate(&mut self, keep: u32) {
        if keep < self.count {
            let _surplus = SlotLease {
                slots: Arc::clone(&self.slots),
                count: self.count - keep,
            };
            self.count = keep;
        }
    }

    /// Split one slot off this lease, for one dispatched job.
    fn split_one(&mut self) -> SlotLease {
        debug_assert!(self.count > 0);
        let one = self.count.min(1);
        self.count -= one;
        SlotLease {
            slots: Arc::clone(&self.slots),
            count: one,
        }
    }
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        if self.count == 0 {
            return;
        }
        let wake_poller = self.slots.state.lock().unwrap().release(self.count);
        if wake_poller {
            tracing::trace!("worker was full; waking the poller");
        }
        // The poller may be waiting for a batch threshold, not just for a non-full window.
        self.slots.freed.notify_waiters();
    }
}

/// Default ceiling for the poll-failure back-off (`activate.error-backoff` cap).
const DEFAULT_MAX_POLL_BACKOFF_MS: u64 = contract::DEFAULT_POLL_ERROR_CAP_MS;

/// Default base of the poll-failure back-off (`activate.error-backoff` base).
const DEFAULT_POLL_BACKOFF_BASE_MS: u64 = contract::DEFAULT_POLL_ERROR_BASE_MS;

/// Whether a poll error is a configuration error that no amount of retrying fixes. Every
/// other error (network, 5xx, backpressure, auth refresh races, ...) is ridden out with a
/// back-off, matching the other Camunda clients' workers.
fn is_fatal_poll_error(e: &CamundaError) -> bool {
    match e {
        CamundaError::Config(_)
        | CamundaError::Validation(_)
        | CamundaError::LeaseNotHonored { .. } => true,
        // The gateway rejected the activation request itself (e.g. an invalid job type).
        CamundaError::Api { status, .. } => *status == 400,
        _ => false,
    }
}

/// Classify a poll error for the kernel (`Classify_Activate_Error`): 401 / 403, or a
/// failed token fetch (no status, but the credentials were refused), are auth rejections;
/// everything else is transient.
pub(crate) fn classify_poll_error(e: &CamundaError) -> contract::ActivateErrorClass {
    match e {
        CamundaError::Auth(_) => contract::ActivateErrorClass::Auth,
        _ => contract::classify_activate_error(e.status().map_or(0, i32::from)),
    }
}

/// What is left of the poll-interval floor when an auth wait ends early on recovery:
/// the floor (never beyond the full wait) minus the time already slept in that wait.
fn floor_after_recovery(floor: Duration, delay: Duration, elapsed: Duration) -> Duration {
    floor.min(delay).saturating_sub(elapsed)
}

/// Whether a poll error is an authentication / authorization rejection.
#[cfg(test)]
fn is_auth_poll_error(e: &CamundaError) -> bool {
    classify_poll_error(e) == contract::ActivateErrorClass::Auth
}

/// Draw the wait uniformly from the kernel's closed range `[min_ms, max_ms]` (equal
/// jitter is in the contract; only the random draw lives here). Never zero: a zero delay
/// skips the clock entirely and would hot-loop on fast failures.
fn draw_delay(min_ms: u64, max_ms: u64, random: &dyn super::random::Random) -> Duration {
    let hi = max_ms.max(min_ms);
    // Whole milliseconds in the closed range: `next_f64` is in [0, 1), so scale by the
    // count of values (`hi - min_ms + 1`) or the upper endpoint is never drawn.
    let jitter = ((hi - min_ms).saturating_add(1) as f64 * random.next_f64()) as u64;
    Duration::from_millis((min_ms + jitter).min(hi).max(1))
}

/// Boxed, shareable job handler. You normally pass a closure to [`JobWorker::run`]
/// rather than constructing this directly.
pub type JobHandler =
    Arc<dyn Fn(Job) -> Pin<Box<dyn Future<Output = JobAction> + Send>> + Send + Sync>;

/// Callback invoked once, when a worker becomes ready to receive jobs — i.e. its
/// Falcon command-stream subscription has been established, or (when Falcon is
/// unavailable) its REST poll loop has been entered. Useful for readiness gates and
/// probes; the SDK guarantees it fires at most once per worker run.
pub type ReadyCallback = Arc<dyn Fn() + Send + Sync>;

/// Configuration for a [`JobWorker`].
///
/// Build with [`JobWorkerConfig::new`] and the builder methods rather than a struct
/// literal: the type is `#[non_exhaustive]`, so new fields are added without breaking
/// callers.
#[non_exhaustive]
#[derive(Clone)]
pub struct JobWorkerConfig {
    /// The job type to poll for (required).
    pub job_type: String,
    /// Maximum number of jobs to activate per poll. Also bounds in-flight concurrency.
    pub max_jobs_to_activate: i32,
    /// How long the engine reserves an activated job for this worker, in milliseconds.
    pub job_timeout_ms: i64,
    /// Long-poll timeout for the activate-jobs request, in milliseconds.
    pub request_timeout_ms: i64,
    /// Delay between polls when the last poll returned no jobs, in milliseconds.
    pub poll_interval_ms: u64,
    /// Worker name reported to the engine.
    pub worker_name: String,
    /// Variable names to fetch with each job. `None` fetches all variables.
    pub fetch_variables: Option<Vec<String>>,
    /// Tenant ids to activate jobs for. When unset or empty, the client's default tenant is
    /// used, unless [`tenant_filter`](Self::tenant_filter) is `Assigned`.
    pub tenant_ids: Option<Vec<String>>,
    /// How the engine selects the tenants to activate jobs for. `None` (the default) leaves
    /// the filter out of the request, which the engine treats as `Provided`: the tenants in
    /// [`tenant_ids`](Self::tenant_ids).
    ///
    /// With [`TenantFilterEnum::Assigned`](models::TenantFilterEnum::Assigned) the engine
    /// uses every tenant assigned to the authenticated principal instead, and the worker does
    /// not fall back to the default tenant. The Falcon command stream cannot carry a tenant
    /// selection, so such a worker always polls over REST.
    pub tenant_filter: Option<models::TenantFilterEnum>,
    /// Maximum random startup delay before the first poll, in seconds. Spreads the initial
    /// activate-jobs stampede when many workers start at once.
    pub startup_jitter_max_seconds: u64,
    /// Activate jobs with a lease. Each job then carries a lease token that the worker
    /// sends back on complete, fail, and throw-error, so the engine can fence the command
    /// against a superseded activation (for example after the job timed out and another
    /// worker picked it up). Off by default, matching the engine.
    ///
    /// Requires a server that supports job leases: rather than degrade to unfenced
    /// commands, a worker that asked for a lease and is handed a job without a token stops
    /// with [`CamundaError::LeaseNotHonored`]. Has no effect on jobs delivered over the
    /// Falcon command stream, which activates them outside the REST activation API.
    pub with_lease: bool,
    /// Optional callback fired once when the worker becomes ready to receive jobs
    /// (Falcon subscription established, or REST poll loop entered). Set via
    /// [`JobWorkerConfig::on_ready`]. Excluded from [`Debug`] output.
    pub on_ready: Option<ReadyCallback>,
    /// Ceiling for the back-off between polls after consecutive transient poll failures,
    /// in milliseconds (default 60 000). A failed `activate_jobs` call (gateway restart,
    /// network blip, sustained `503` / `429`) does not stop the worker: after the n-th
    /// consecutive failure it waits a jittered delay in `[max(D/2, P), max(D, P)]`, where
    /// `D = min(max_poll_backoff_ms, poll_backoff_base_ms × 2^(n-1))` and `P` is
    /// `poll_interval_ms`, then polls again. Any successful poll, with or without jobs,
    /// resets the streak. Capped at 600 000 ms (the contract kernel's range).
    ///
    /// A `401` / `403` (or a refused token fetch) is not a transient failure: it waits for
    /// the client-scoped auth window instead (`activate.auth-backoff`: 2 000 ms doubling
    /// to 60 000 ms, no jitter, one activation probe per window across all of the
    /// client's workers, cleared by any successful request).
    pub max_poll_backoff_ms: u64,
    /// Base of the back-off between polls after a transient poll failure, in
    /// milliseconds (default 2 000). See [`max_poll_backoff_ms`](Self::max_poll_backoff_ms).
    pub poll_backoff_base_ms: u64,
    /// Stop the worker with the last poll error after this many consecutive poll
    /// failures. `None` (the default) retries until the worker is stopped. Set it to
    /// fail fast instead of riding out an outage.
    pub max_consecutive_poll_failures: Option<u32>,
    /// Minimum number of free in-flight credits the REST poller waits for before it sends
    /// the next activation while jobs are still in flight. `None` (the default) uses
    /// `max(1, max_jobs_to_activate / 4)`, like the other Camunda SDKs. When no job is in
    /// flight the worker polls immediately regardless. Clamped to
    /// `1..=max_jobs_to_activate`. Waiting for a batch of credits avoids a flood of tiny
    /// activations (one per finished handler) under load; the in-flight cap is unaffected.
    pub activation_threshold: Option<u32>,
    /// Per-worker override of
    /// [`JobCommandRetryConfig::unfenced_fail_and_error`](super::config::JobCommandRetryConfig::unfenced_fail_and_error).
    /// `None` (default) uses the client's setting.
    pub unfenced_fail_and_error: Option<UnfencedFailAndError>,
    /// Per-worker override of
    /// [`JobCommandRetryConfig::lease_margin_ms`](super::config::JobCommandRetryConfig::lease_margin_ms).
    /// `None` (default) uses the client's setting.
    pub lease_margin_ms: Option<u64>,
    /// How long a job command (complete / fail / throw error) sent over the Falcon
    /// command stream waits for the gateway's acknowledgement, in milliseconds (default
    /// 30 000). A command not acknowledged in time has an unknown outcome. `0` uses the
    /// default.
    pub command_ack_timeout_ms: u64,
}

impl std::fmt::Debug for JobWorkerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobWorkerConfig")
            .field("job_type", &self.job_type)
            .field("max_jobs_to_activate", &self.max_jobs_to_activate)
            .field("job_timeout_ms", &self.job_timeout_ms)
            .field("request_timeout_ms", &self.request_timeout_ms)
            .field("poll_interval_ms", &self.poll_interval_ms)
            .field("worker_name", &self.worker_name)
            .field("fetch_variables", &self.fetch_variables)
            .field("tenant_ids", &self.tenant_ids)
            .field("tenant_filter", &self.tenant_filter)
            .field(
                "startup_jitter_max_seconds",
                &self.startup_jitter_max_seconds,
            )
            .field("with_lease", &self.with_lease)
            .field("max_poll_backoff_ms", &self.max_poll_backoff_ms)
            .field("poll_backoff_base_ms", &self.poll_backoff_base_ms)
            .field(
                "max_consecutive_poll_failures",
                &self.max_consecutive_poll_failures,
            )
            .field("activation_threshold", &self.activation_threshold)
            .field("unfenced_fail_and_error", &self.unfenced_fail_and_error)
            .field("lease_margin_ms", &self.lease_margin_ms)
            .field("command_ack_timeout_ms", &self.command_ack_timeout_ms)
            .field("on_ready", &self.on_ready.as_ref().map(|_| "<callback>"))
            .finish()
    }
}

impl JobWorkerConfig {
    /// Create a config for the given job type with sensible defaults.
    pub fn new(job_type: impl Into<String>) -> Self {
        JobWorkerConfig {
            job_type: job_type.into(),
            max_jobs_to_activate: 32,
            job_timeout_ms: 60_000,
            request_timeout_ms: 10_000,
            poll_interval_ms: 100,
            worker_name: "rust-sdk-worker".to_string(),
            fetch_variables: None,
            tenant_ids: None,
            tenant_filter: None,
            startup_jitter_max_seconds: 0,
            with_lease: false,
            on_ready: None,
            max_poll_backoff_ms: DEFAULT_MAX_POLL_BACKOFF_MS,
            poll_backoff_base_ms: DEFAULT_POLL_BACKOFF_BASE_MS,
            max_consecutive_poll_failures: None,
            activation_threshold: None,
            unfenced_fail_and_error: None,
            lease_margin_ms: None,
            command_ack_timeout_ms: DEFAULT_COMMAND_ACK_TIMEOUT_MS,
        }
    }

    /// Create a config seeded from the SDK's resolved [`WorkerDefaults`] (env-driven), for
    /// the given job type. Builder methods can still override individual fields.
    pub fn from_defaults(job_type: impl Into<String>, defaults: &WorkerDefaults) -> Self {
        JobWorkerConfig {
            job_type: job_type.into(),
            max_jobs_to_activate: defaults.max_concurrent_jobs,
            job_timeout_ms: defaults.timeout_ms,
            request_timeout_ms: defaults.request_timeout_ms,
            poll_interval_ms: 100,
            worker_name: defaults.name.clone(),
            fetch_variables: None,
            tenant_ids: None,
            tenant_filter: None,
            startup_jitter_max_seconds: defaults.startup_jitter_max_seconds,
            with_lease: false,
            on_ready: None,
            max_poll_backoff_ms: DEFAULT_MAX_POLL_BACKOFF_MS,
            poll_backoff_base_ms: DEFAULT_POLL_BACKOFF_BASE_MS,
            max_consecutive_poll_failures: None,
            activation_threshold: None,
            unfenced_fail_and_error: None,
            lease_margin_ms: None,
            command_ack_timeout_ms: DEFAULT_COMMAND_ACK_TIMEOUT_MS,
        }
    }

    /// Set the maximum number of jobs activated per poll.
    pub fn max_jobs_to_activate(mut self, n: i32) -> Self {
        self.max_jobs_to_activate = n;
        self
    }

    /// Set the job activation timeout, in milliseconds.
    pub fn job_timeout_ms(mut self, ms: i64) -> Self {
        self.job_timeout_ms = ms;
        self
    }

    /// Set the worker name.
    pub fn worker_name(mut self, name: impl Into<String>) -> Self {
        self.worker_name = name.into();
        self
    }

    /// Restrict fetched variables to the given names.
    pub fn fetch_variables<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.fetch_variables = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Set the tenant ids to activate jobs for.
    pub fn tenant_ids<I, S>(mut self, ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tenant_ids = Some(ids.into_iter().map(Into::into).collect());
        self
    }

    /// Set how the engine selects the tenants to activate jobs for. Use
    /// [`TenantFilterEnum::Assigned`](models::TenantFilterEnum::Assigned) to activate jobs
    /// for all tenants assigned to the authenticated principal. See
    /// [`JobWorkerConfig::tenant_filter`](Self::tenant_filter).
    pub fn tenant_filter(mut self, filter: models::TenantFilterEnum) -> Self {
        self.tenant_filter = Some(filter);
        self
    }

    /// Set the maximum random startup delay (seconds) applied before the first poll.
    pub fn startup_jitter_max_seconds(mut self, seconds: u64) -> Self {
        self.startup_jitter_max_seconds = seconds;
        self
    }

    /// Activate jobs with a lease (off by default). Each job then carries a lease token the
    /// worker sends back on complete, fail, and throw-error, so the engine can fence the
    /// command against a superseded activation. Requires a server that supports job leases;
    /// see [`JobWorkerConfig::with_lease`](Self::with_lease) for the fail-loud behaviour
    /// against one that does not.
    pub fn with_lease(mut self, enabled: bool) -> Self {
        self.with_lease = enabled;
        self
    }

    /// Set the ceiling (milliseconds) for the back-off between polls after consecutive
    /// poll failures. See [`JobWorkerConfig::max_poll_backoff_ms`](Self::max_poll_backoff_ms).
    pub fn max_poll_backoff_ms(mut self, ms: u64) -> Self {
        self.max_poll_backoff_ms = ms;
        self
    }

    /// Set the base (milliseconds) of the back-off between polls after a transient poll
    /// failure. See [`JobWorkerConfig::poll_backoff_base_ms`](Self::poll_backoff_base_ms).
    pub fn poll_backoff_base_ms(mut self, ms: u64) -> Self {
        self.poll_backoff_base_ms = ms;
        self
    }

    /// Stop the worker after `n` consecutive poll failures instead of retrying until it
    /// is stopped (the default). `n` is clamped to at least 1.
    pub fn max_consecutive_poll_failures(mut self, n: u32) -> Self {
        self.max_consecutive_poll_failures = Some(n.max(1));
        self
    }

    /// Set the number of free credits the REST poller waits for before activating more
    /// jobs while others are in flight. See
    /// [`JobWorkerConfig::activation_threshold`](Self::activation_threshold).
    pub fn activation_threshold(mut self, n: u32) -> Self {
        self.activation_threshold = Some(n);
        self
    }

    /// Retry an unfenced `failJob` / `throwError` after an unknown outcome for this worker
    /// (overrides the client's `CAMUNDA_JOB_COMMAND_RETRY_UNFENCED`). See the job-command
    /// retry rule in the README.
    pub fn unfenced_fail_and_error(mut self, mode: UnfencedFailAndError) -> Self {
        self.unfenced_fail_and_error = Some(mode);
        self
    }

    /// Set the lease margin (milliseconds) for `within-lease` retries for this worker
    /// (overrides the client's `CAMUNDA_JOB_COMMAND_RETRY_LEASE_MARGIN_MS`).
    pub fn lease_margin_ms(mut self, ms: u64) -> Self {
        self.lease_margin_ms = Some(ms);
        self
    }

    /// Set [`command_ack_timeout_ms`](Self::command_ack_timeout_ms).
    pub fn command_ack_timeout_ms(mut self, ms: u64) -> Self {
        self.command_ack_timeout_ms = ms;
        self
    }

    /// This worker's job-command retry setting: its own options over the client's.
    pub(crate) fn effective_job_command_retry(
        &self,
        client: JobCommandRetryConfig,
    ) -> JobCommandRetryConfig {
        JobCommandRetryConfig {
            unfenced_fail_and_error: self
                .unfenced_fail_and_error
                .unwrap_or(client.unfenced_fail_and_error),
            lease_margin_ms: self.lease_margin_ms.unwrap_or(client.lease_margin_ms),
        }
    }

    /// The configured activation threshold, clamped to `1..=max_jobs_to_activate` and to the
    /// per-poll batch cap. `None`: the kernel decides (`Should_Repoll`).
    pub(crate) fn effective_activation_threshold(&self) -> Option<u32> {
        let capacity = self.max_jobs_to_activate.max(1) as u32;
        self.activation_threshold
            .map(|n| n.clamp(1, capacity.min(MAX_ACTIVATE_BATCH as u32)))
    }

    /// Register a callback fired once when this worker becomes ready to receive jobs
    /// (its Falcon subscription is established, or it has entered the REST poll loop).
    ///
    /// Useful for readiness gates — e.g. deferring load generation until every worker
    /// is actually subscribed. The callback runs on a Tokio worker thread, so keep it
    /// cheap and non-blocking (increment a counter, send on a channel, etc.).
    pub fn on_ready<F>(mut self, f: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.on_ready = Some(Arc::new(f));
        self
    }
}

/// A job delivered to a worker handler. Wraps the activated job with convenient
/// accessors for variables and custom headers.
#[derive(Debug, Clone)]
pub struct Job {
    inner: models::ActivatedJobResult,
    clock: Arc<dyn Clock>,
}

impl Job {
    /// The job key, as a string.
    pub fn key(&self) -> &str {
        self.inner.job_key.value()
    }

    /// The job type.
    pub fn job_type(&self) -> &str {
        &self.inner.r#type
    }

    /// The process instance key, as a string.
    pub fn process_instance_key(&self) -> &str {
        self.inner.process_instance_key.value()
    }

    /// The BPMN element id that created this job.
    pub fn element_id(&self) -> &str {
        self.inner.element_id.value()
    }

    /// Remaining retries for this job.
    pub fn retries(&self) -> i32 {
        self.inner.retries
    }

    /// The job variables as a JSON map.
    ///
    /// # Untrusted input
    ///
    /// Variables reach the handler from the server, but their content is set by whoever can
    /// write variables into the process instance, not only whoever started it: also a
    /// message publisher, whatever completed an earlier job, user task or connector step
    /// (including workers owned by other teams), and anyone who can set variables through
    /// the API. For a process started from a public form, an inbound connector or another
    /// team's service, that is not you. Treat this map as untrusted input and validate it
    /// before use.
    ///
    /// The SDK deserializes variables only into JSON values ([`serde_json::Value`]) or into
    /// the type [`Job::variables_as`] is asked for, so a payload cannot choose what it is
    /// deserialized into; nesting depth is bounded at `serde_json`'s default 128 levels by
    /// the activation-response parse; and each job's variables belong to its own handler
    /// task. The SDK enforces no size limit of its own and performs no validation of
    /// variable contents.
    ///
    /// The SDK does not log the variable map. That is narrower than a guarantee that no
    /// variable-derived text reaches a diagnostic: a rejected follow-up command is logged as
    /// [`CamundaError::Api`](crate::CamundaError::Api), whose `Display` includes the server's
    /// response body, and a panicking handler is logged with its own panic message. See the
    /// "Job variables are untrusted input" section of the README.
    pub fn variables(&self) -> &HashMap<String, Value> {
        &self.inner.variables
    }

    /// Deserialize the job variables into a typed value.
    ///
    /// `T` is chosen by the caller, never by the payload — a variable map cannot select
    /// what it is deserialized into. Deserializing successfully still says nothing about
    /// whether the values are sensible: see the untrusted-input note on [`Job::variables`]
    /// and validate before acting on them.
    pub fn variables_as<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        let value = serde_json::to_value(&self.inner.variables)?;
        Ok(serde_json::from_value(value)?)
    }

    /// The job custom headers.
    ///
    /// Custom headers are authored in the BPMN model rather than supplied per instance, so
    /// they come from whoever can deploy a process rather than from whoever started this
    /// instance — a different, much smaller trust boundary than [`Job::variables`]. They are
    /// still server-supplied data arriving over the network, so validate before acting on
    /// them.
    pub fn custom_headers(&self) -> &HashMap<String, Value> {
        &self.inner.custom_headers
    }

    /// The lease token for this job, or `None` if it was not activated with a lease.
    ///
    /// Present exactly when the worker set [`JobWorkerConfig::with_lease`]; the worker
    /// threads it back onto the fenced commands automatically, so a handler rarely needs
    /// to read it directly.
    pub fn lease_token(&self) -> Option<&str> {
        self.inner.job_lease_token.as_ref().map(|t| t.value())
    }

    /// The clock this job's worker resolves cadence through. Handlers that need to wait
    /// must use this rather than `tokio::time::sleep`, so an injected clock controls them.
    ///
    /// For short in-handler coordination only -- spacing a retry, waiting for a resource to
    /// settle. A long or business wait belongs in the process as a BPMN timer event: a
    /// handler holding a job for minutes occupies a worker slot, risks the job timeout
    /// expiring underneath it, and hides the wait from the process model where it cannot be
    /// seen or changed.
    ///
    /// ```no_run
    /// # use camunda_orchestration_sdk::{Job, JobAction};
    /// # async fn handle(job: Job) -> JobAction {
    /// job.clock().sleep(std::time::Duration::from_secs(1)).await;
    /// JobAction::complete()
    /// # }
    /// ```
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// The underlying generated activated-job model.
    pub fn raw(&self) -> &models::ActivatedJobResult {
        &self.inner
    }
}

/// The action a handler asks the worker to take after processing a job.
#[derive(Debug, Clone)]
pub enum JobAction {
    /// Complete the job, optionally with output variables.
    Complete { variables: Option<Value> },
    /// Complete the job with a job result -- user-task listener corrections or denial, or
    /// the elements an ad-hoc sub-process activates -- optionally with output variables.
    ///
    /// Build it with [`JobAction::complete_with_result`] or
    /// [`JobAction::complete_with_variables_and_result`]. The variant is
    /// `#[non_exhaustive]` so further completion options can be added without breaking
    /// callers; match it with `..`.
    ///
    /// Job results are sent over REST only. On the Falcon command stream (nanobpmn
    /// gateways), whose completion frame cannot carry a result, the job is failed instead
    /// with a message naming the workaround: set `CAMUNDA_FORCE_REST=true`.
    ///
    /// Also built by [`JobCompletion`] when the completion carries a business id. Then
    /// `result` may be [absent](CompletionResult::is_absent): the completion sends no job
    /// result. A business id is REST-only: on the Falcon command stream the job is failed
    /// instead, so set `CAMUNDA_FORCE_REST=true` when completing with a business id there.
    #[non_exhaustive]
    CompleteWithResult {
        variables: Option<Value>,
        result: CompletionResult,
        /// The business id to assign to the process instance on completion.
        business_id: Option<String>,
    },
    /// Fail the job, decrementing retries (unless `retries` is set explicitly).
    Fail {
        error_message: String,
        retries: Option<i32>,
        retry_backoff_ms: Option<i64>,
        variables: Option<Value>,
    },
    /// Throw a BPMN error to be caught by an error boundary event.
    Error {
        error_code: String,
        error_message: Option<String>,
        variables: Option<Value>,
    },
    /// Take no action; the job remains activated until its timeout elapses.
    Leave,
}

impl JobAction {
    /// Complete the job with no output variables.
    pub fn complete() -> Self {
        JobAction::Complete { variables: None }
    }

    /// Complete the job with output variables.
    pub fn complete_with(variables: impl Serialize) -> Self {
        JobAction::Complete {
            variables: serde_json::to_value(variables).ok(),
        }
    }

    /// Complete the job with a job result and no output variables.
    ///
    /// `result` is a [`UserTaskResult`](super::job_result::UserTaskResult), an
    /// [`AdHocSubProcessResult`](super::job_result::AdHocSubProcessResult), or a
    /// hand-built [`models::JobResult`] (anything that converts into a
    /// [`CompletionResult`]).
    ///
    /// ```
    /// use camunda_orchestration_sdk::{JobAction, UserTaskResult};
    ///
    /// let action = JobAction::complete_with_result(UserTaskResult::deny("Incomplete"));
    /// # let _ = action;
    /// ```
    ///
    /// If part of the result failed to serialize (for example, element variables passed
    /// to [`AdHocSubProcessResult::activate_element_with`]), this returns a
    /// [`JobAction::Fail`] naming the failure instead: completing without that data would
    /// silently change what the job did, and leaving the job to time out would only
    /// redeliver it into the same failure.
    ///
    /// [`AdHocSubProcessResult::activate_element_with`]: super::job_result::AdHocSubProcessResult::activate_element_with
    pub fn complete_with_result(result: impl Into<CompletionResult>) -> Self {
        Self::result_completion(Ok(None), result.into())
    }

    /// Complete the job with output variables and a job result.
    ///
    /// As with [`complete_with_result`](Self::complete_with_result), this returns a
    /// [`JobAction::Fail`] if `variables` or part of the result fails to serialize.
    pub fn complete_with_variables_and_result(
        variables: impl Serialize,
        result: impl Into<CompletionResult>,
    ) -> Self {
        Self::result_completion(serde_json::to_value(variables).map(Some), result.into())
    }

    fn result_completion(
        variables: serde_json::Result<Option<Value>>,
        result: CompletionResult,
    ) -> Self {
        let variables = match variables {
            Ok(variables) => variables,
            Err(e) => return Self::fail(format!("failed to serialize job variables: {e}")),
        };
        if let Some(error) = result.error() {
            return Self::fail(format!("failed to build job result: {error}"));
        }
        JobAction::CompleteWithResult {
            variables,
            result,
            business_id: None,
        }
    }

    /// Fail the job with an error message (retries are decremented by the engine).
    pub fn fail(error_message: impl Into<String>) -> Self {
        JobAction::Fail {
            error_message: error_message.into(),
            retries: None,
            retry_backoff_ms: None,
            variables: None,
        }
    }

    /// Throw a BPMN error with the given error code.
    pub fn error(error_code: impl Into<String>) -> Self {
        JobAction::Error {
            error_code: error_code.into(),
            error_message: None,
            variables: None,
        }
    }

    /// Leave the job activated (take no action).
    pub fn leave() -> Self {
        JobAction::Leave
    }
}

/// Serialize handler-supplied variables, naming the failure on error.
fn serialize_variables(variables: impl Serialize) -> std::result::Result<Value, String> {
    match serde_json::to_value(variables) {
        Ok(v @ (Value::Object(_) | Value::Null)) => Ok(v),
        Ok(other) => Err(format!(
            "job variables must serialize to a JSON object, got {}",
            json_kind(&other)
        )),
        Err(e) => Err(format!("failed to serialize job variables: {e}")),
    }
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// A job completion with every option of the `JobCompletionRequest` body: output
/// variables, a job result and a business id. The worker adds the lease token itself.
///
/// Converts into a [`JobAction`]; return it from a handler with `.into()`.
///
/// ```
/// use camunda_orchestration_sdk::{JobAction, JobCompletion};
///
/// let action: JobAction = JobCompletion::new()
///     .variables(serde_json::json!({ "paid": true }))
///     .business_id("order-4711")
///     .into();
/// # let _ = action;
/// ```
#[derive(Debug, Clone, Default)]
pub struct JobCompletion {
    variables: Option<std::result::Result<Value, String>>,
    result: Option<CompletionResult>,
    business_id: Option<String>,
}

impl JobCompletion {
    /// A completion with no options set (equivalent to [`JobAction::complete`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the output variables. A serialization failure fails the job instead.
    pub fn variables(mut self, variables: impl Serialize) -> Self {
        self.variables = Some(serialize_variables(variables));
        self
    }

    /// Set the job result (see [`JobAction::complete_with_result`]).
    pub fn result(mut self, result: impl Into<CompletionResult>) -> Self {
        self.result = Some(result.into());
        self
    }

    /// Set the business id to assign to the process instance.
    pub fn business_id(mut self, business_id: impl Into<String>) -> Self {
        self.business_id = Some(business_id.into());
        self
    }
}

impl From<JobCompletion> for JobAction {
    fn from(c: JobCompletion) -> Self {
        let variables = match c.variables.transpose() {
            Ok(v) => v,
            Err(message) => return JobAction::fail(message),
        };
        match (c.result, c.business_id) {
            (None, None) => JobAction::Complete { variables },
            (Some(result), business_id) => {
                match JobAction::result_completion(Ok(variables), result) {
                    JobAction::CompleteWithResult {
                        variables, result, ..
                    } => JobAction::CompleteWithResult {
                        variables,
                        result,
                        business_id,
                    },
                    other => other,
                }
            }
            (None, business_id) => JobAction::CompleteWithResult {
                variables,
                result: CompletionResult::absent(),
                business_id,
            },
        }
    }
}

/// A job failure with every option of the `JobFailRequest` body: error message, retries,
/// retry back-off and variables. The worker adds the lease token itself.
///
/// ```
/// use camunda_orchestration_sdk::{JobAction, JobFailure};
///
/// let action: JobAction = JobFailure::new("downstream unavailable")
///     .retries(3)
///     .retry_backoff_ms(30_000)
///     .variables(serde_json::json!({ "lastError": "503" }))
///     .into();
/// # let _ = action;
/// ```
#[derive(Debug, Clone)]
pub struct JobFailure {
    error_message: String,
    retries: Option<i32>,
    retry_backoff_ms: Option<i64>,
    variables: Option<std::result::Result<Value, String>>,
}

impl JobFailure {
    /// A failure with an error message (equivalent to [`JobAction::fail`]).
    pub fn new(error_message: impl Into<String>) -> Self {
        Self {
            error_message: error_message.into(),
            retries: None,
            retry_backoff_ms: None,
            variables: None,
        }
    }

    /// Set the job's remaining retries explicitly.
    pub fn retries(mut self, retries: i32) -> Self {
        self.retries = Some(retries);
        self
    }

    /// Delay the next retry by this many milliseconds.
    pub fn retry_backoff_ms(mut self, ms: i64) -> Self {
        self.retry_backoff_ms = Some(ms);
        self
    }

    /// Set variables on the job's local scope. A serialization failure fails the job
    /// with a message naming it instead.
    pub fn variables(mut self, variables: impl Serialize) -> Self {
        self.variables = Some(serialize_variables(variables));
        self
    }
}

impl From<JobFailure> for JobAction {
    fn from(f: JobFailure) -> Self {
        match f.variables.transpose() {
            Ok(variables) => JobAction::Fail {
                error_message: f.error_message,
                retries: f.retries,
                retry_backoff_ms: f.retry_backoff_ms,
                variables,
            },
            Err(message) => JobAction::Fail {
                error_message: format!("{}; {message}", f.error_message),
                retries: f.retries,
                retry_backoff_ms: f.retry_backoff_ms,
                variables: None,
            },
        }
    }
}

/// A BPMN error with every option of the `JobErrorRequest` body: error code, error
/// message and variables. The worker adds the lease token itself.
///
/// ```
/// use camunda_orchestration_sdk::{JobAction, JobBpmnError};
///
/// let action: JobAction = JobBpmnError::new("CARD_DECLINED")
///     .error_message("card declined by issuer")
///     .variables(serde_json::json!({ "reason": "insufficient funds" }))
///     .into();
/// # let _ = action;
/// ```
#[derive(Debug, Clone)]
pub struct JobBpmnError {
    error_code: String,
    error_message: Option<String>,
    variables: Option<std::result::Result<Value, String>>,
}

impl JobBpmnError {
    /// A BPMN error with the given error code (equivalent to [`JobAction::error`]).
    pub fn new(error_code: impl Into<String>) -> Self {
        Self {
            error_code: error_code.into(),
            error_message: None,
            variables: None,
        }
    }

    /// Set the error message.
    pub fn error_message(mut self, message: impl Into<String>) -> Self {
        self.error_message = Some(message.into());
        self
    }

    /// Set variables on the error's catch scope. A serialization failure fails the job
    /// with a message naming it instead of throwing the error without them.
    pub fn variables(mut self, variables: impl Serialize) -> Self {
        self.variables = Some(serialize_variables(variables));
        self
    }
}

impl From<JobBpmnError> for JobAction {
    fn from(e: JobBpmnError) -> Self {
        match e.variables.transpose() {
            Ok(variables) => JobAction::Error {
                error_code: e.error_code,
                error_message: e.error_message,
                variables,
            },
            Err(message) => JobAction::fail(message),
        }
    }
}

/// A continuously-polling job worker. Build one via
/// [`CamundaClient::create_job_worker`](super::client::CamundaClient::create_job_worker).
pub struct JobWorker {
    client: CamundaClient,
    config: JobWorkerConfig,
    stop: Arc<AtomicBool>,
}

/// A handle to a spawned [`JobWorker`], used to stop it and await its completion.
///
/// Dropping the handle does **not** stop the worker; call [`JobWorkerHandle::stop`] (or
/// [`CamundaClient::stop_all_workers`](super::client::CamundaClient::stop_all_workers)) for a
/// graceful shutdown that lets in-flight jobs drain.
pub struct JobWorkerHandle {
    job_type: String,
    worker_name: String,
    stop: Arc<AtomicBool>,
    join: tokio::task::JoinHandle<Result<()>>,
}

impl JobWorkerHandle {
    /// The job type this worker polls for.
    pub fn job_type(&self) -> &str {
        &self.job_type
    }

    /// The worker name reported to the engine.
    pub fn worker_name(&self) -> &str {
        &self.worker_name
    }

    /// Signal the worker to stop. It finishes draining any in-flight jobs from the current
    /// batch, then exits before the next poll. Non-blocking.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Whether the worker task has finished. A worker keeps polling through transient
    /// poll failures (with back-off), so it finishes only when stopped, on a configuration
    /// error, or after [`JobWorkerConfig::max_consecutive_poll_failures`].
    pub fn is_finished(&self) -> bool {
        self.join.is_finished()
    }

    /// Signal the worker to stop and await its graceful shutdown.
    pub async fn shutdown(self) -> Result<()> {
        self.stop.store(true, Ordering::SeqCst);
        match self.join.await {
            Ok(result) => result,
            Err(e) => Err(CamundaError::worker(format!("worker task panicked: {e}"))),
        }
    }
}

impl JobWorker {
    pub(crate) fn new(client: CamundaClient, config: JobWorkerConfig) -> Self {
        JobWorker {
            client,
            config,
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Wrap an activated job for the handler. The single place a job's clock is chosen,
    /// so the REST and Falcon paths cannot drift apart on which clock handlers observe.
    fn wrap_job(&self, activated: models::ActivatedJobResult) -> Job {
        wrap_job(&self.client, activated)
    }

    /// Invoke the configured `on_ready` callback, if any. Each run path calls this
    /// exactly once at the moment the worker is ready to receive jobs.
    fn fire_ready(&self) {
        if let Some(cb) = &self.config.on_ready {
            cb();
        }
    }

    /// Run the worker loop, processing jobs with `handler` until stopped or an
    /// unrecoverable error occurs.
    ///
    /// The startup delay is drawn here, before the returned future is first polled, so
    /// workers started in sequence draw in that order however their tasks are scheduled.
    pub fn run<F, Fut>(self, handler: F) -> impl Future<Output = Result<()>> + Send + 'static
    where
        F: Fn(Job) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = JobAction> + Send + 'static,
    {
        let startup_delay = self.draw_startup_delay();
        let handler: JobHandler = Arc::new(move |job| Box::pin(handler(job)));
        self.run_boxed(handler, startup_delay)
    }

    fn draw_startup_delay(&self) -> Duration {
        if self.config.startup_jitter_max_seconds == 0 {
            return Duration::ZERO;
        }
        let max_ms = self.config.startup_jitter_max_seconds.saturating_mul(1000);
        Duration::from_millis((self.client.random().next_f64() * max_ms as f64) as u64)
    }

    /// Spawn the worker loop on the Tokio runtime, returning a [`tokio::task::JoinHandle`].
    pub fn start<F, Fut>(self, handler: F) -> tokio::task::JoinHandle<Result<()>>
    where
        F: Fn(Job) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = JobAction> + Send + 'static,
    {
        tokio::spawn(self.run(handler))
    }

    /// Spawn the worker loop and return a [`JobWorkerHandle`] for graceful shutdown.
    pub fn spawn<F, Fut>(self, handler: F) -> JobWorkerHandle
    where
        F: Fn(Job) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = JobAction> + Send + 'static,
    {
        let stop = self.stop.clone();
        let job_type = self.config.job_type.clone();
        let worker_name = self.config.worker_name.clone();
        let join = tokio::spawn(self.run(handler));
        JobWorkerHandle {
            job_type,
            worker_name,
            stop,
            join,
        }
    }

    async fn run_boxed(self, handler: JobHandler, startup_delay: Duration) -> Result<()> {
        // `max_jobs_to_activate` is the in-flight cap and the activation batch size. A
        // non-positive value is invalid — silently rewriting it to 1 would violate the
        // documented maximum and make an explicitly disabled/misconfigured worker
        // activate jobs anyway. Reject it up front (covers both the Falcon and REST
        // paths) rather than papering over it.
        if self.config.max_jobs_to_activate <= 0 {
            return Err(CamundaError::worker(format!(
                "max_jobs_to_activate must be positive, got {}",
                self.config.max_jobs_to_activate
            )));
        }

        // Spread the initial activate-jobs stampede when many workers start together.
        if !startup_delay.is_zero() {
            self.client.clock().sleep(startup_delay).await;
        }

        // Falcon upgrade: when the gateway advertises the command stream, take pushed
        // jobs over a WebSocket subscription instead of REST long-polling. When the
        // subscription cannot be established (e.g. a proxy blocks WebSockets), fall
        // back to the REST poll loop instead of failing the worker.
        if !self.falcon_can_serve_tenants() {
            tracing::debug!(
                job_type = %self.config.job_type,
                "non-default tenant selection; using REST job polling instead of falcon",
            );
        } else if let Some(caps) = self.client.falcon_caps().await {
            let caps = caps.clone();
            match self.try_run_falcon_stream(handler.clone(), caps).await {
                Ok(()) => return Ok(()),
                Err(FalconStartError::RestPollFailed(e)) => return Err(e),
                Err(FalconStartError::SubscribeFailed(e)) => {
                    tracing::warn!(
                        job_type = %self.config.job_type,
                        error = %e,
                        "falcon subscribe failed; falling back to REST job polling",
                    );
                }
            }
        }

        self.run_rest_poll(handler).await
    }

    async fn run_rest_poll(self, handler: JobHandler) -> Result<()> {
        // Ready in the REST case = the poll loop is about to start (there is no
        // subscription handshake). Fires whether we're pure-REST or fell back from a
        // failed Falcon subscribe.
        self.fire_ready();
        let slots = WorkerSlots::with_profile(
            self.config.max_jobs_to_activate as usize,
            self.client.config().backpressure_profile,
        );
        let mut tasks = tokio::task::JoinSet::new();
        self.rest_poll_loop(handler, None, &slots, &mut tasks).await
    }

    /// The REST poll loop. With `falcon`, it also ends once that stream worker's link has
    /// left REST-only mode: its in-flight jobs then stay in `tasks` (holding their slots
    /// and delivery credits) so push dispatch resumes at once instead of waiting for them.
    /// `slots` and `tasks` are shared with the Falcon dispatch loop, so the capacity bound
    /// spans both, and whoever stops last drains `tasks`.
    async fn rest_poll_loop(
        &self,
        handler: JobHandler,
        falcon: Option<&super::falcon::FalconStreamWorker>,
        slots: &Arc<WorkerSlots>,
        tasks: &mut tokio::task::JoinSet<()>,
    ) -> Result<()> {
        let poll_interval = Duration::from_millis(self.config.poll_interval_ms);

        // Credit-based dispatch: the contract kernel's activation slots, `capacity` =
        // `max_jobs_to_activate` (see `WorkerSlots`). Each dispatched job holds one slot until its
        // handler and the follow-up command finish, so the poller never has more jobs
        // running than the cap — but it keeps polling instead of waiting for the batch,
        // mirroring the credit window the Falcon (push) transport already uses. A single
        // slow handler no longer blocks the next `activate_jobs` call, it only occupies
        // one of the credits.
        // `run_boxed` rejects a non-positive `max_jobs_to_activate`, so the slot capacity is
        // always >= 1 here and the window always hands out at least one slot.
        let threshold = self.config.effective_activation_threshold();

        // In-flight handler tasks. We spawn dispatched jobs here instead of dropping the
        // handles so shutdown can drain them: on `stop` we stop polling but still await
        // every running handler + follow-up command, honouring the documented graceful
        // drain of `JobWorkerHandle::shutdown`/`stop_all_workers`. Reaping the set also
        // preserves the panic reporting a plain `tokio::spawn` would swallow.

        // Activation pacing comes from the contract kernel: this worker's poll machine
        // (`activate.error-backoff`, `activate.backoff-reset`, `activate.empty-pacing`)
        // and the client-scoped auth machine (`activate.auth-backoff`). The loop only
        // classifies the outcome and sleeps the wait the machines hand back.
        // `consecutive_failures` counts every failure (for `max_consecutive_poll_failures`).
        let mut consecutive_failures: u32 = 0;
        let mut pacing = contract::PollState::new(
            poll_interval.as_millis().try_into().unwrap_or(u64::MAX),
            self.config.poll_backoff_base_ms,
            self.config.max_poll_backoff_ms,
        );
        let mut last_backoff_step: u64 = 0;
        // The kernel's `Poll_Ms` subtype tops out at `POLL_MS_LAST`; a longer configured
        // interval is still honoured here, so every wait is floored by the requested one.
        let interval_floor_ms = self.config.poll_interval_ms;

        loop {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            if falcon.is_some_and(|w| !w.is_rest_only()) {
                // Hand over to push dispatch without draining: the in-flight REST jobs
                // keep their slots and credits in the shared `tasks`.
                Self::reap_finished(tasks);
                return Ok(());
            }
            if let Some(w) = falcon {
                // A re-probe may have reconnected, buffered a delivery and given up again
                // between two checks of the mode: run such stranded deliveries now (they
                // hold a delivery credit but no slot) instead of leaving them unread.
                dispatch_buffered_over_rest(
                    &self.client,
                    w,
                    &handler,
                    self.config
                        .effective_job_command_retry(self.client.config().job_command_retry),
                    slots,
                    tasks,
                )
                .await;
            }

            // Block until enough credits are free (`Should_Repoll`, or the configured
            // threshold) and the activation limit admits another activation, then take up to a
            // bounded batch of the other free credits without blocking. When the worker
            // is idle every credit is free, so this returns at once; while jobs are in
            // flight it waits for a worthwhile batch instead of polling for each credit
            // a finished handler returns (as the Go and Java clients do). We request
            // exactly as many jobs as we hold credits for, so activation never
            // over-fetches beyond the in-flight cap. The batch is capped at
            // `MAX_ACTIVATE_BATCH` so a huge configured `max_jobs_to_activate` cannot
            // request an unbounded batch — the full window fills over successive polls.
            // With a link, wake periodically while parked so a reconnect hands over to
            // push dispatch at once instead of waiting for a REST job to free a slot.
            match falcon {
                Some(w) => {
                    let wait = Duration::from_millis(self.config.poll_interval_ms.clamp(10, 500));
                    // The wake-up is cadence, so it runs on the injected clock (a test
                    // clock drives the reconnect and shutdown checks it enables).
                    let freed = tokio::select! {
                        () = slots.wait_activatable(threshold) => true,
                        () = self.client.clock().sleep(wait) => false,
                    };
                    if !freed {
                        if !w.is_rest_only() {
                            Self::reap_finished(tasks);
                            return Ok(());
                        }
                        continue;
                    }
                }
                None => slots.wait_activatable(threshold).await,
            }
            // Shutdown may have been requested while we were parked waiting for a slot.
            // Recheck before building an activation request so we never activate and
            // dispatch a fresh job after `shutdown()` was called.
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            // The kernel sizes the batch: `min(limit - inFlight, MAX_ACTIVATE_BATCH)`.
            let permits = slots.reserve_activation();
            // In REST-only mode the link's delivery window is shared with this loop: hold
            // a credit per requested job (before the request goes out), so a re-probe that
            // reconnects mid-activation never re-grants credits REST jobs still occupy.
            // If a re-probe reconnected after the mode check above, the gateway already owns
            // these credits: decline, release the slots and hand back to push dispatch.
            let mut permits = permits;
            let credit_hold = match falcon {
                Some(w) => match w.try_hold_credits(permits.count()) {
                    Some(hold) if hold.count() == 0 => {
                        // Every credit is held by deliveries not yet settled: activate
                        // nothing until one settles.
                        drop((hold, permits));
                        Self::reap_finished(tasks);
                        self.client
                            .clock()
                            .sleep(Duration::from_millis(interval_floor_ms.clamp(10, 500)))
                            .await;
                        continue;
                    }
                    Some(hold) => {
                        permits.truncate(hold.count());
                        Some(hold)
                    }
                    None => {
                        drop(permits);
                        Self::reap_finished(tasks);
                        return Ok(());
                    }
                },
                None => None,
            };

            // Only a retry that already slept its `activate.error-backoff` delay skips the
            // gate's backoff-at-floor sleep; the first poll (and any poll after a success)
            // honours the shared backpressure gate like every other request.
            // `activate.auth-backoff`: while the client's credentials are held as rejected,
            // at most one activation probe per window goes out across all of its workers.
            // The probe is taken inside `poll`, after the backpressure permit wait, so a
            // queued activation never dispatches on stale admission. Arm the recovery
            // notification first so a rejection cleared mid-attempt is never missed.
            let want = permits.count() as i32;
            let recovered = self.client.auth_recovered();
            tokio::pin!(recovered);
            recovered.as_mut().enable();
            // A 401/403 comes back with the auth window already stepped (inside the
            // permit); carry that decision so the worker never steps `Rejected` twice.
            let polled = match self.poll(want, consecutive_failures > 0, falcon).await {
                Ok(Admission::Rejected { error, auth }) => Err((error, Some(auth))),
                Ok(other) => Ok(other),
                Err(e) => Err((e, None)),
            };
            let jobs = match polled {
                Ok(Admission::Abandoned) => {
                    // The link reconnected while this activation waited for its
                    // backpressure permit; nothing was sent. Release the slots and the
                    // credit hold and hand back to push dispatch.
                    drop((permits, credit_hold));
                    Self::reap_finished(tasks);
                    return Ok(());
                }
                Ok(Admission::AuthHeld { wait_ms }) => {
                    drop(permits);
                    Self::reap_finished(tasks);
                    tokio::select! {
                        _ = self.sleep_auth_wait(
                            Duration::from_millis(wait_ms.max(1)),
                            Duration::ZERO,
                            recovered,
                        ) => {}
                        _ = self.until_reconnected(falcon) => {}
                    }
                    continue;
                }
                Ok(Admission::Ran(jobs)) => {
                    slots.activation_healthy();
                    // `activate.backoff-reset`: any successful activation, with or
                    // without jobs, resets the transient streak.
                    pacing.step(contract::PollEvent::ActivateOk {
                        n_jobs: u32::try_from(jobs.len()).unwrap_or(u32::MAX),
                    });
                    if consecutive_failures > 0 {
                        tracing::info!(
                            job_type = %self.config.job_type,
                            failures = consecutive_failures,
                            "job polling recovered",
                        );
                        consecutive_failures = 0;
                        last_backoff_step = 0;
                    }
                    jobs
                }
                Ok(Admission::Rejected { .. }) => unreachable!("mapped to Err above"),
                Err((e, recorded_auth)) => {
                    drop(permits);
                    if is_backpressure_error(&e) {
                        slots.activation_backpressure();
                    }
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    let give_up = is_fatal_poll_error(&e)
                        || self
                            .config
                            .max_consecutive_poll_failures
                            .is_some_and(|max| consecutive_failures >= max);
                    if give_up {
                        // A rejection still opens the client-scoped auth window, so the
                        // other workers of this client hold even though this one stops.
                        if recorded_auth.is_none()
                            && classify_poll_error(&e) == contract::ActivateErrorClass::Auth
                        {
                            self.client.auth_backoff_step(contract::AuthEvent::Rejected);
                        }
                        // A poll failure must not abort jobs we already dispatched. Drain
                        // the in-flight handlers (letting them finish and report their
                        // actions) before propagating, exactly as the stop path does —
                        // otherwise dropping `tasks` here would cancel running handlers
                        // and leave activated jobs uncompleted.
                        tracing::error!(
                            job_type = %self.config.job_type,
                            failures = consecutive_failures,
                            error = %e,
                            "job polling failed; stopping worker",
                        );
                        Self::drain_all(tasks).await;
                        return Err(e);
                    }
                    let class = classify_poll_error(&e);
                    let auth = class == contract::ActivateErrorClass::Auth;
                    let out = pacing.step(contract::PollEvent::ActivateError { class });
                    // An auth rejection waits for the client-scoped window (never under the
                    // poll machine's floor); a transient error waits a draw from the poll
                    // machine's jittered range and leaves the auth window as it is.
                    let mut auth_floor = Duration::ZERO;
                    let (delay, warn) = if auth {
                        auth_floor = Duration::from_millis(out.min_ms.max(interval_floor_ms));
                        let a = recorded_auth.unwrap_or_else(|| {
                            self.client.auth_backoff_step(contract::AuthEvent::Rejected)
                        });
                        (
                            Duration::from_millis(
                                a.wait_ms.max(out.min_ms).max(interval_floor_ms).max(1),
                            ),
                            a.log_rejected || consecutive_failures == 1,
                        )
                    } else {
                        self.client
                            .auth_backoff_step(contract::AuthEvent::TransientError);
                        // Warn once per escalation of the transient back-off; once it has
                        // hit the ceiling, further failures are only logged at debug.
                        let step = pacing.backoff_ms;
                        let warn = step > last_backoff_step;
                        last_backoff_step = step;
                        (
                            draw_delay(
                                out.min_ms.max(interval_floor_ms),
                                out.max_ms.max(interval_floor_ms),
                                self.client.random().as_ref(),
                            ),
                            warn,
                        )
                    };
                    if warn {
                        tracing::warn!(
                            job_type = %self.config.job_type,
                            failures = consecutive_failures,
                            retry_in_ms = delay.as_millis() as u64,
                            error = %e,
                            "job polling failed; backing off",
                        );
                    } else {
                        tracing::debug!(
                            job_type = %self.config.job_type,
                            failures = consecutive_failures,
                            retry_in_ms = delay.as_millis() as u64,
                            error = %e,
                            "job polling still failing",
                        );
                    }
                    Self::reap_finished(tasks);
                    // A reconnect cuts the wait short so pushed jobs are not left unread.
                    tokio::select! {
                        _ = async {
                            if auth {
                                self.sleep_auth_wait(delay, auth_floor, recovered).await;
                            } else {
                                self.sleep_unless_stopped(delay).await;
                            }
                        } => {}
                        _ = self.until_reconnected(falcon) => {}
                    }
                    continue;
                }
            };
            if jobs.is_empty() {
                // Release the credits we speculatively held and back off before retrying.
                drop(permits);
                // Reap any finished handlers so panics are reported and the set stays
                // bounded during idle stretches.
                Self::reap_finished(tasks);
                // `activate.empty-pacing`: the poll machine's empty wait (the interval),
                // cut short by a reconnect so pushed jobs are not left unread.
                tokio::select! {
                    _ = self.client.clock().sleep(Duration::from_millis(
                        pacing.wait_min_ms.max(interval_floor_ms),
                    )) => {}
                    _ = self.until_reconnected(falcon) => {}
                }
                continue;
            }

            // Pair each activated job with a credit and dispatch it without waiting.
            // Any surplus credits (fewer jobs returned than requested) are dropped here,
            // returning them to the window for the next poll.
            let mut credit_hold = credit_hold;
            for activated in jobs {
                let permit = permits.split_one();
                let credit = credit_hold.as_mut().map(|h| h.split_one());
                let job = self.wrap_job(activated);
                let client = self.client.clone();
                let handler = handler.clone();
                let job_command_retry = self
                    .config
                    .effective_job_command_retry(self.client.config().job_command_retry);
                tasks.spawn(async move {
                    // Hold the credit for the whole job lifetime; releasing it on drop
                    // frees the slot back to the poller.
                    let _permit = permit;
                    let _credit = credit;
                    run_job(&client, job, handler, job_command_retry).await;
                });
            }
            // Reap already-finished handlers without blocking, so a fast, steady stream
            // of jobs doesn't accumulate completed handles between polls.
            Self::reap_finished(tasks);
        }

        // Graceful drain: stop polling but wait for every in-flight handler (and its
        // follow-up command) to finish before the worker task returns.
        slots.mark_stopped();
        Self::drain_all(tasks).await;
        Ok(())
    }

    /// Sleep for `delay` through the client's clock, in slices of at most one second, so a
    /// long poll-failure back-off does not hold up `stop()` / `shutdown()`.
    /// Sleep out a client-scoped auth window, but resume early when the rejection clears
    /// (another request succeeded). `floor` is the independent poll-interval / back-off
    /// floor still honoured after an early wake.
    async fn sleep_auth_wait(
        &self,
        delay: Duration,
        floor: Duration,
        recovered: Pin<&mut tokio::sync::futures::Notified<'_>>,
    ) {
        let started = self.client.clock().now();
        tokio::select! {
            _ = self.sleep_unless_stopped(delay) => {}
            _ = async {
                recovered.await;
                // Only the part of the floor not already slept remains after recovery.
                let elapsed = self.client.clock().now().saturating_duration_since(started);
                self.sleep_unless_stopped(floor_after_recovery(floor, delay, elapsed)).await;
            } => {}
        }
    }

    /// Resolve once `falcon`'s link has left REST-only mode (never without a link), so a
    /// REST-loop wait can end early and hand over to push dispatch: jobs pushed after a
    /// reconnect sit unread until that loop returns.
    async fn until_reconnected(&self, falcon: Option<&super::falcon::FalconStreamWorker>) {
        let Some(w) = falcon else {
            return std::future::pending().await;
        };
        while w.is_rest_only() {
            self.client.clock().sleep(RECONNECT_CHECK_INTERVAL).await;
        }
    }

    async fn sleep_unless_stopped(&self, delay: Duration) {
        const SLICE: Duration = Duration::from_secs(1);
        let mut remaining = delay;
        while !remaining.is_zero() && !self.stop.load(Ordering::SeqCst) {
            let step = remaining.min(SLICE);
            self.client.clock().sleep(step).await;
            remaining -= step;
        }
    }

    /// Await every in-flight handler task in `tasks` to completion, logging any that
    /// panicked. Used both on graceful shutdown and before propagating a poll error, so
    /// dispatched jobs are never aborted by the worker task returning.
    async fn drain_all(tasks: &mut tokio::task::JoinSet<()>) {
        while let Some(res) = tasks.join_next().await {
            if let Err(e) = res {
                tracing::warn!(error = %e, "job handler task panicked");
            }
        }
    }

    /// Drain the already-finished handler tasks from `tasks` without blocking, logging any
    /// that panicked. Keeps the in-flight set bounded and preserves panic reporting.
    fn reap_finished(tasks: &mut tokio::task::JoinSet<()>) {
        while let Some(res) = tasks.try_join_next() {
            if let Err(e) = res {
                tracing::warn!(error = %e, "job handler task panicked");
            }
        }
    }

    async fn poll(
        &self,
        max_jobs_to_activate: i32,
        after_error_backoff: bool,
        falcon: Option<&super::falcon::FalconStreamWorker>,
    ) -> Result<Admission<Vec<models::ActivatedJobResult>>> {
        let mut request = self.build_activation_request(max_jobs_to_activate);
        if falcon.is_some() {
            // A long poll cannot be abandoned (the server may activate jobs for it), so
            // bound it while a link may reconnect: the loop then sees the reconnect and
            // hands over before pushed jobs wait out a full request timeout unread.
            // `0`/unset means the server default, which may be longer than the bound; a
            // negative value disables long polling and is kept as it is.
            request.request_timeout = Some(fallback_request_timeout(request.request_timeout));
        }
        match self
            .client
            // While a link may reconnect, the wait for the backpressure permit (before the
            // request is sent) ends on reconnect, so pushed jobs are not left unread
            // behind a backpressured admission. A sent request is never abandoned.
            .activate_jobs_once(request, after_error_backoff, self.until_reconnected(falcon))
            .await?
        {
            Admission::Ran(result) => {
                enforce_lease_presence(self.config.with_lease, &result.jobs)?;
                Ok(Admission::Ran(drop_unacknowledgeable_jobs(result.jobs)))
            }
            Admission::AuthHeld { wait_ms } => Ok(Admission::AuthHeld { wait_ms }),
            Admission::Abandoned => Ok(Admission::Abandoned),
            Admission::Rejected { error, auth } => Ok(Admission::Rejected { error, auth }),
        }
    }

    /// Whether a Falcon stream subscription selects the same tenants as this worker's REST
    /// activation would. The subscription carries neither tenant ids nor a tenant filter (the
    /// server uses `<default>`), so any other selection must use REST polling to reach the
    /// server.
    fn falcon_can_serve_tenants(&self) -> bool {
        let request = self.build_activation_request(1);
        if request.tenant_filter == Some(models::TenantFilterEnum::Assigned) {
            return false;
        }
        super::client::falcon_supports_tenants(
            &request
                .tenant_ids
                .unwrap_or_default()
                .iter()
                .map(|t| t.value().to_string())
                .collect::<Vec<_>>(),
        )
    }

    /// Build the activate-jobs request from the worker config. Split out so the request
    /// shape — notably the lease flag — is unit-testable without a live server.
    fn build_activation_request(&self, max_jobs_to_activate: i32) -> models::JobActivationRequest {
        let mut tenant_ids = self
            .config
            .tenant_ids
            .as_ref()
            .filter(|ids| !ids.is_empty())
            .map(|ids| ids.iter().map(models::TenantId::assume_exists).collect());
        // Fall back to the effective default tenant, unless the filter is `ASSIGNED`.
        super::client::apply_default_tenant_ids(
            self.config.tenant_filter,
            &mut tenant_ids,
            self.client.config(),
        );
        models::JobActivationRequest {
            r#type: self.config.job_type.clone(),
            worker: Some(self.config.worker_name.clone()),
            timeout: self.config.job_timeout_ms,
            max_jobs_to_activate,
            fetch_variable: self.config.fetch_variables.clone(),
            request_timeout: Some(self.config.request_timeout_ms),
            tenant_ids,
            tenant_filter: self.config.tenant_filter,
            with_lease: if self.config.with_lease {
                Some(Some(true))
            } else {
                None
            },
        }
    }

    /// Attempt to run the falcon push-based worker loop. Returns a
    /// `FalconStartError` when the initial subscribe fails so the caller can
    /// transparently fall back to REST polling.
    async fn try_run_falcon_stream(
        &self,
        handler: JobHandler,
        caps: super::falcon::FalconCaps,
    ) -> std::result::Result<(), FalconStartError> {
        let worker = match super::falcon::FalconStreamWorker::subscribe(
            caps.endpoints.clone(),
            &self.config.job_type,
            self.config.max_jobs_to_activate as i64,
            self.config.fetch_variables.clone(),
            Some(self.config.job_timeout_ms.max(0) as u64),
            Some(self.config.worker_name.clone()),
            super::falcon::LinkSettings {
                random: self.client.random().clone(),
                bearer: self.client.auth().static_bearer_token().map(str::to_owned),
                tls: caps.tls.clone(),
                policy: self.client.falcon_link(),
            },
        )
        .await
        {
            Ok(w) => Arc::new(w),
            Err(e) => return Err(FalconStartError::SubscribeFailed(e)),
        };

        // Ready in the Falcon case = the subscription handshake completed, so the
        // gateway will now push jobs to this worker. Fire before entering the loop.
        self.fire_ready();
        self.run_falcon_with_rest_fallback(worker, handler).await
    }

    /// Dispatch pushed jobs from `worker`, polling over REST while its link is REST-only.
    async fn run_falcon_with_rest_fallback(
        &self,
        worker: Arc<super::falcon::FalconStreamWorker>,
        handler: JobHandler,
    ) -> std::result::Result<(), FalconStartError> {
        let ctx = FalconCommandCtx {
            retry: self
                .config
                .effective_job_command_retry(self.client.config().job_command_retry),
            ack_timeout: falcon_ack_timeout(self.config.command_ack_timeout_ms),
        };
        let capacity = self.config.max_jobs_to_activate.max(1) as usize;
        // One slot window and one in-flight set across push dispatch and REST polling, so a
        // handover in either direction neither waits on the other's jobs nor exceeds
        // `max_jobs_to_activate`.
        let slots = WorkerSlots::with_profile(capacity, self.client.config().backpressure_profile);
        let mut tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
        let result = self
            .falcon_rest_handover_loop(&worker, &handler, ctx, &slots, &mut tasks)
            .await;
        // Every exit (shutdown seen by either loop, or a REST poll failure) awaits the
        // shared in-flight set: dropping it would abort running REST and pushed handlers.
        Self::drain_all(&mut tasks).await;
        result
    }

    /// Alternate push dispatch and REST polling over the shared `slots` and `tasks` until
    /// the worker stops. Leaves draining `tasks` to the caller.
    async fn falcon_rest_handover_loop(
        &self,
        worker: &Arc<super::falcon::FalconStreamWorker>,
        handler: &JobHandler,
        ctx: FalconCommandCtx,
        slots: &Arc<WorkerSlots>,
        tasks: &mut tokio::task::JoinSet<()>,
    ) -> std::result::Result<(), FalconStartError> {
        loop {
            let ended = run_falcon_dispatch_shared(
                &self.client,
                worker.clone(),
                handler.clone(),
                ctx,
                &self.stop,
                slots,
                tasks,
            )
            .await;
            if ended == FalconDispatchEnd::Stopped {
                return Ok(());
            }
            // The link gave up reconnecting: poll over REST while it re-probes, and go
            // back to pushed jobs once a re-probe reconnects (the subscription is re-sent).
            tracing::warn!(
                job_type = %self.config.job_type,
                "falcon link gave up reconnecting; polling jobs over REST",
            );
            self.rest_poll_loop(handler.clone(), Some(worker), slots, tasks)
                .await
                .map_err(FalconStartError::RestPollFailed)?;
            if self.stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            tracing::info!(
                job_type = %self.config.job_type,
                "falcon link reconnected; taking pushed jobs again",
            );
        }
    }
}

/// The activation `requestTimeout` used while polling as a Falcon fallback: a positive
/// value is capped at [`FALLBACK_MAX_REQUEST_TIMEOUT_MS`], `0`/unset (server default) is
/// replaced by the cap, and a negative value (long polling disabled) is preserved.
fn fallback_request_timeout(configured: Option<i64>) -> i64 {
    match configured {
        Some(t) if t < 0 => t,
        Some(t) if t > 0 => t.min(FALLBACK_MAX_REQUEST_TIMEOUT_MS),
        _ => FALLBACK_MAX_REQUEST_TIMEOUT_MS,
    }
}

/// Why [`run_falcon_dispatch`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FalconDispatchEnd {
    /// The worker was stopped.
    Stopped,
    /// The link gave up reconnecting; jobs must be polled over REST.
    RestOnly,
}

/// The Falcon dispatch loop: take pushed jobs and run each on its own task until `stop`,
/// or until the link gives up reconnecting (in-flight jobs then stay in `tasks`).
///
/// One permit per job, held until the job's command is acknowledged (or the job is left),
/// mirroring the REST path: jobs in flight plus unacknowledged commands never exceed
/// `capacity` (`max_jobs_to_activate`), even if a reconnect re-grants the credit window.
#[cfg(test)]
async fn run_falcon_dispatch(
    client: &CamundaClient,
    worker: Arc<super::falcon::FalconStreamWorker>,
    handler: JobHandler,
    capacity: usize,
    ctx: FalconCommandCtx,
    stop: &AtomicBool,
) -> FalconDispatchEnd {
    let slots = WorkerSlots::with_profile(capacity, client.config().backpressure_profile);
    let mut tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let end =
        run_falcon_dispatch_shared(client, worker, handler, ctx, stop, &slots, &mut tasks).await;
    JobWorker::drain_all(&mut tasks).await;
    end
}

/// [`run_falcon_dispatch`] over a slot window and in-flight set shared with the REST poll
/// loop. `tasks` may already hold REST jobs handed over on reconnect; they are drained
/// with the pushed ones.
async fn run_falcon_dispatch_shared(
    client: &CamundaClient,
    worker: Arc<super::falcon::FalconStreamWorker>,
    handler: JobHandler,
    ctx: FalconCommandCtx,
    stop: &AtomicBool,
    slots: &Arc<WorkerSlots>,
    tasks: &mut tokio::task::JoinSet<()>,
) -> FalconDispatchEnd {
    let mut end = FalconDispatchEnd::Stopped;
    // In-flight jobs (handler + command + ack wait). Tracked so shutdown drains them
    // instead of returning while a command is still unsettled.
    loop {
        JobWorker::reap_finished(tasks);
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if worker.is_rest_only() {
            end = FalconDispatchEnd::RestOnly;
            break;
        }
        slots.wait_free(1).await;
        // Shutdown may have been requested while we were parked waiting for a slot.
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let permit = slots.reserve_batch(1);
        let Some(activated) = worker.next_job(Duration::from_millis(500)).await else {
            continue;
        };
        if !is_dispatchable(&activated) {
            warn_undispatchable(&activated);
            // The delivery consumed a credit; return it, or a one-credit window would
            // stall every later delivery (and resubscribe) after one malformed job.
            worker.replenish(1);
            continue;
        }
        let job = wrap_job(client, activated);
        let handler = handler.clone();
        let worker = worker.clone();
        let client = client.clone();
        tasks.spawn(async move {
            let _permit = permit;
            run_job_falcon(&client, worker, job, handler, ctx).await;
        });
    }
    if end == FalconDispatchEnd::RestOnly {
        // Hand buffered deliveries over to REST: run them now (commands over REST, since
        // the link is down) rather than leaving them unread until a later re-probe would
        // dispatch them past their activation deadline. Each keeps its delivery credit
        // until it settles, and a slot, so the capacity bound still holds.
        dispatch_buffered_over_rest(client, &worker, &handler, ctx.retry, slots, tasks).await;
    }
    if end == FalconDispatchEnd::Stopped {
        slots.mark_stopped();
        JobWorker::drain_all(tasks).await;
    } else {
        // Handing over to REST: in-flight jobs (including REST jobs handed over earlier)
        // keep their slots in the shared `tasks`, so REST polling starts at once.
        JobWorker::reap_finished(tasks);
    }
    end
}

/// Run every pushed job still buffered by `worker` over REST (the link is down), each
/// holding its delivery credit until it settles and a worker slot, so the capacity bound
/// still holds.
async fn dispatch_buffered_over_rest(
    client: &CamundaClient,
    worker: &super::falcon::FalconStreamWorker,
    handler: &JobHandler,
    retry: JobCommandRetryConfig,
    slots: &Arc<WorkerSlots>,
    tasks: &mut tokio::task::JoinSet<()>,
) {
    for (activated, credit) in worker.take_buffered() {
        if !is_dispatchable(&activated) {
            warn_undispatchable(&activated);
            continue;
        }
        slots.wait_free(1).await;
        let permit = slots.reserve_batch(1);
        let job = wrap_job(client, activated);
        let handler = handler.clone();
        let client = client.clone();
        tasks.spawn(async move {
            let _permit = permit;
            let _credit = credit;
            run_job(&client, job, handler, retry).await;
        });
    }
}

/// Wrap an activated job for its handler, with the client's clock. The single place a
/// [`Job`] is built, so every delivery path hands handlers the same clock.
fn wrap_job(client: &CamundaClient, activated: models::ActivatedJobResult) -> Job {
    Job {
        inner: activated,
        clock: client.clock().clone(),
    }
}

/// How often a REST-fallback wait checks whether the Falcon link reconnected.
const RECONNECT_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Longest activation long poll while a Falcon link is in REST-only mode, so a reconnect
/// is noticed within about this long even mid-request.
const FALLBACK_MAX_REQUEST_TIMEOUT_MS: i64 = 1_000;

/// Default [`JobWorkerConfig::command_ack_timeout_ms`] (Ada `worker.commandAckTimeoutMs`).
pub(crate) const DEFAULT_COMMAND_ACK_TIMEOUT_MS: u64 = 30_000;

/// The ack timeout of a Falcon job command: the worker's command ack timeout (`0` falls
/// back to the default).
fn falcon_ack_timeout(command_ack_timeout_ms: u64) -> Duration {
    if command_ack_timeout_ms > 0 {
        Duration::from_millis(command_ack_timeout_ms)
    } else {
        super::falcon::DEFAULT_JOB_COMMAND_ACK_TIMEOUT
    }
}

/// What the Falcon path needs to send a job command under the job-command retry rule.
#[derive(Debug, Clone, Copy)]
struct FalconCommandCtx {
    retry: JobCommandRetryConfig,
    /// How long to wait for the command's `commandResult` before its outcome is unknown.
    ack_timeout: Duration,
}

/// Run one Falcon-path job: the handler, then its command-stream frame -- unless the
/// handler already sent a terminal command for the job itself. The job settles (its
/// delivery credit is replenished) only once the command is acknowledged, fails, or its
/// outcome becomes unknown.
async fn run_job_falcon(
    client: &CamundaClient,
    worker: Arc<super::falcon::FalconStreamWorker>,
    job: Job,
    handler: JobHandler,
    ctx: FalconCommandCtx,
) {
    // Settle the delivery credit exactly once on every exit, including a panicking
    // handler or an aborted task: a leaked credit would shrink every later resubscribe.
    let _settle = SettleOnDrop(worker.clone());
    let key = job.key().to_string();
    let deadline_ms = job.inner.deadline;
    let lease_token = job.lease_token().map(str::to_owned);
    let activation = client.command_ledger().register(&key, job.lease_token());
    let run = run_handler(activation, job, handler).await;
    let Some(action) = run.action else {
        // No frame is sent; `_settle` replenishes the consumed delivery credit.
        return resume_panic(run.panic);
    };
    let outcome = apply_action_falcon_or_rest(
        client,
        &worker,
        &key,
        Some(deadline_ms),
        lease_token.as_deref(),
        ctx,
        action,
    )
    .await;
    match outcome {
        JobCommandOutcome::Failed(e) => log_job_command_failure(&key, &e),
        JobCommandOutcome::Exhausted(_) | JobCommandOutcome::Done => {}
    }
    resume_panic(run.panic);
}

/// Replenishes one Falcon delivery credit when dropped, so a job settles on every path.
struct SettleOnDrop(Arc<super::falcon::FalconStreamWorker>);

impl Drop for SettleOnDrop {
    fn drop(&mut self) {
        self.0.replenish(1);
    }
}

/// Falcon worker startup outcomes distinguishable from normal loop errors.
enum FalconStartError {
    /// The initial WebSocket subscribe/handshake failed. The caller falls back
    /// to REST polling.
    SubscribeFailed(CamundaError),
    /// The REST poll loop run while the link was REST-only failed for good.
    RestPollFailed(CamundaError),
}

/// The fail message for a result-bearing completion on the Falcon command stream.
pub(crate) const FALCON_JOB_RESULT_UNSUPPORTED: &str = "Job results (user task \
corrections or denial, ad-hoc sub-process results) cannot be sent over the Falcon command \
stream; set CAMUNDA_FORCE_REST=true to use the REST transport";

/// The fail message for a business-id completion on the Falcon command stream, whose
/// `completeJob` frame has no business id field.
pub(crate) const FALCON_BUSINESS_ID_UNSUPPORTED: &str = "A business id cannot be sent over \
the Falcon command stream; set CAMUNDA_FORCE_REST=true to use the REST transport";

/// Appended to a failure's message when its variables were not sent: the Falcon command
/// stream's `failJob` frame has no variables field.
pub(crate) const FALCON_FAILURE_VARIABLES_UNSUPPORTED: &str = "failure variables were not \
set: they cannot be sent over the Falcon command stream; set CAMUNDA_FORCE_REST=true to use \
the REST transport";

/// [`apply_action_falcon_or_rest`] without a lease token (tests).
#[cfg(test)]
async fn apply_action_falcon(
    client: &CamundaClient,
    worker: &super::falcon::FalconStreamWorker,
    job_key: &str,
    deadline_ms: Option<i64>,
    ctx: FalconCommandCtx,
    action: JobAction,
) -> JobCommandOutcome {
    apply_action_falcon_or_rest(client, worker, job_key, deadline_ms, None, ctx, action).await
}

/// Send a [`JobAction`] over the command stream, once, and follow the kernel's settle
/// machine from there. Does not replenish the delivery credit: the caller does, once the
/// returned outcome is known.
///
/// The gateway's `commandResult` maps through `Map_Frame`. A command that was not sent, or
/// was refused with a not-applied status (429 / 503), continues over REST with the Falcon
/// answer counted as attempt 1. After a lost link the outcome is unknown: a command that is
/// `Rest_Resend_Safe` continues over REST under the job-command retry rule, any other is
/// left to the job timeout. An unacknowledged command is never resent.
async fn apply_action_falcon_or_rest(
    client: &CamundaClient,
    worker: &super::falcon::FalconStreamWorker,
    job_key: &str,
    deadline_ms: Option<i64>,
    lease_token: Option<&str>,
    ctx: FalconCommandCtx,
    action: JobAction,
) -> JobCommandOutcome {
    let mut rest_ctx = CommandContext {
        lease_token,
        deadline_ms,
        retry: ctx.retry,
        prior: None,
    };
    let ack_timeout_ms = u64::try_from(ctx.ack_timeout.as_millis()).unwrap_or(u64::MAX);
    let mut settle =
        contract::CommandSettle::new(contract::SettleTransport::Falcon, ack_timeout_ms);
    if worker.is_rest_only() {
        settle.step(contract::SettleEvent::FallbackToRest);
        return apply_action(client, job_key, rest_ctx, action).await;
    }
    let sendable = falcon_action(action.clone());
    let Some((kind, frame)) = action_frame(job_key, sendable.clone()) else {
        return JobCommandOutcome::Done;
    };
    let reply = worker.send_command(frame, ctx.ack_timeout).await;
    if !matches!(reply, CommandReply::NotSent(_)) {
        settle.step(contract::SettleEvent::Send);
    }
    let (error, link_lost) = match reply {
        CommandReply::NotSent(reason) => {
            settle.step(contract::SettleEvent::ErrorBeforeSend);
            settle.step(contract::SettleEvent::FallbackToRest);
            tracing::debug!(job_key, reason, "falcon link is down; sending over REST");
            (CamundaError::Config(reason), false)
        }
        CommandReply::Answered { status, body } => {
            let route =
                contract::map_frame(contract::FalconFrame::CommandResult, i64::from(status));
            if let Some(event) = route.settle {
                settle.step(event);
            }
            if route.fallback {
                settle.step(contract::SettleEvent::FallbackToRest);
                rest_ctx.prior = Some(PriorAttempt::NotApplied(status));
            }
            (CamundaError::Api { status, body }, false)
        }
        CommandReply::LinkLost => {
            settle.settle_on_link_loss();
            rest_ctx.prior = Some(PriorAttempt::Unknown);
            let e = "falcon link dropped before the job command was acknowledged; outcome unknown";
            (CamundaError::Config(e.into()), true)
        }
        CommandReply::TimedOut => {
            settle.step(contract::SettleEvent::Tick {
                elapsed_ms: ack_timeout_ms,
            });
            let e = format!(
                "no acknowledgement for the falcon job command within {ack_timeout_ms}ms; \
                 outcome unknown"
            );
            (CamundaError::Config(e), false)
        }
    };
    if settle.counts_as_completed() {
        return JobCommandOutcome::Done;
    }
    if settle.may_send() {
        // Definitely not applied, so REST may send the full action, including what the
        // command stream cannot carry.
        return apply_action(client, job_key, rest_ctx, action).await;
    }
    if link_lost && contract::rest_resend_safe(kind.settle_kind(), !job_key.is_empty()) {
        // It may have been applied: only ever resend the same command.
        return apply_action(client, job_key, rest_ctx, sendable).await;
    }
    JobCommandOutcome::Failed(error)
}

/// The action as the command stream can carry it. Its `completeJob` frame has neither a
/// result nor a business id field: completing without them would silently drop them
/// (approving a denied task, say), so the job is failed loudly instead. Its `failJob` frame
/// has no variables field: the failure keeps its retries and back-off, drops the variables
/// and says so in the message. A REST resend after link loss sends exactly this action, so
/// it never carries what the possibly-applied stream command did not.
fn falcon_action(action: JobAction) -> JobAction {
    match action {
        JobAction::Fail {
            error_message,
            retries,
            variables,
            retry_backoff_ms,
        } => {
            let error_message = match variables.and_then(value_to_obj) {
                Some(vars) if !vars.is_empty() => {
                    format!("{error_message}; {FALCON_FAILURE_VARIABLES_UNSUPPORTED}")
                }
                _ => error_message,
            };
            JobAction::Fail {
                error_message,
                retries,
                retry_backoff_ms,
                variables: None,
            }
        }
        JobAction::CompleteWithResult {
            variables,
            result,
            business_id,
        } => {
            let unsupported = if !result.is_absent() {
                FALCON_JOB_RESULT_UNSUPPORTED
            } else if business_id.is_some() {
                FALCON_BUSINESS_ID_UNSUPPORTED
            } else {
                return JobAction::Complete { variables };
            };
            JobAction::Fail {
                error_message: unsupported.to_string(),
                retries: None,
                retry_backoff_ms: None,
                variables: None,
            }
        }
        other => other,
    }
}

/// The command-stream frame for an action from [`falcon_action`]; `None` for `Leave`.
fn action_frame(job_key: &str, action: JobAction) -> Option<(JobCommandKind, Value)> {
    use super::falcon::{complete_frame, fail_frame, throw_error_frame};
    Some(match action {
        JobAction::Leave => return None,
        JobAction::Complete { variables } | JobAction::CompleteWithResult { variables, .. } => (
            JobCommandKind::Complete,
            complete_frame(job_key, variables.and_then(value_to_obj)),
        ),
        JobAction::Fail {
            error_message,
            retries,
            retry_backoff_ms,
            ..
        } => (
            JobCommandKind::Fail,
            // Variables were already dropped (and noted) by `falcon_action`.
            fail_frame(job_key, retries, Some(error_message), retry_backoff_ms),
        ),
        JobAction::Error {
            error_code,
            error_message,
            variables,
        } => (
            JobCommandKind::ThrowError,
            throw_error_frame(
                job_key,
                &error_code,
                error_message,
                variables.and_then(value_to_obj),
            ),
        ),
    })
}

/// Run one REST-path job: the handler, then the worker's automatic command for the
/// returned [`JobAction`] -- unless the handler already sent a terminal command for the job
/// itself, as recorded in the per-activation command ledger.
async fn run_job(
    client: &CamundaClient,
    job: Job,
    handler: JobHandler,
    job_command_retry: JobCommandRetryConfig,
) {
    let key = job.key().to_string();
    // Capture the lease token before the handler consumes the job, so the fenced command
    // can present it back and be accepted for a leased job.
    let lease_token = job.lease_token().map(str::to_owned);
    let deadline_ms = job.inner.deadline;
    let activation = client
        .command_ledger()
        .register(&key, lease_token.as_deref());
    let run = run_handler(activation, job, handler).await;
    let Some(action) = run.action else {
        return resume_panic(run.panic);
    };
    // A job-command error is only logged: it never turns into a failJob.
    let ctx = CommandContext {
        lease_token: lease_token.as_deref(),
        deadline_ms: Some(deadline_ms),
        retry: job_command_retry,
        prior: None,
    };
    match apply_action(client, &key, ctx, action).await {
        JobCommandOutcome::Failed(e) => log_job_command_failure(&key, &e),
        // Already logged once by the retry loop.
        JobCommandOutcome::Exhausted(_) | JobCommandOutcome::Done => {}
    }
    resume_panic(run.panic);
}

/// What a finished handler leaves for the worker to do.
struct HandlerRun {
    /// The one automatic command to send; `None` when none may follow.
    action: Option<JobAction>,
    /// The handler's panic, to resume once the command settled so the task still reports it.
    panic: Option<Box<dyn std::any::Any + Send>>,
}

/// Resume a handler's panic, if it had one.
fn resume_panic(panic: Option<Box<dyn std::any::Any + Send>>) {
    if let Some(payload) = panic {
        std::panic::resume_unwind(payload);
    }
}

/// Run the handler inside its activation's scope, then let the kernel decide the worker's
/// automatic command (`Decide_Handler`): the returned action, a `failJob` for a panicking
/// handler, or nothing when the handler already sent a terminal command itself. The command
/// is only handed out while the activation's lease may still settle the job.
async fn run_handler(activation: Activation, job: Job, handler: JobHandler) -> HandlerRun {
    let key = job.key().to_string();
    let job_retries = u32::try_from(job.inner.retries).unwrap_or(0);
    let result = std::panic::AssertUnwindSafe(activation.scope(async move { handler(job).await }))
        .catch_unwind()
        .await;
    // The check and the unregistration happen under one ledger lock, so a handler-spawned
    // command cannot be recorded between them.
    let (sent, mut lease) = activation.finish();
    let (outcome, action, panic) = match result {
        Ok(action) => (contract::HandlerOutcome::Returned, action, None),
        Err(payload) => (
            contract::HandlerOutcome::Raised,
            JobAction::Fail {
                error_message: PANICKED_HANDLER_MESSAGE.to_string(),
                retries: None,
                retry_backoff_ms: None,
                variables: None,
            },
            Some(payload),
        ),
    };
    let (kind, asked_retries) = match &action {
        JobAction::Complete { .. } | JobAction::CompleteWithResult { .. } => {
            (contract::SettlementKind::Complete, -1)
        }
        JobAction::Leave => (contract::SettlementKind::Leave, -1),
        JobAction::Error { .. } => (contract::SettlementKind::Throw, -1),
        JobAction::Fail { retries, .. } => (
            contract::SettlementKind::Fail,
            retries.map_or(-1, i64::from),
        ),
    };
    let decision =
        contract::decide_handler(outcome, kind, sent.is_some(), job_retries, asked_retries);
    if decision.reason == contract::HandlerReason::SkipLedger {
        tracing::debug!(
            job_key = key,
            handler_sent = ?sent,
            suppressed = ?decision.suppressed,
            "skipping the worker's automatic job command: the handler already sent a terminal \
             command for this job",
        );
    }
    let action = match decision.command {
        contract::HandlerCommand::None => None,
        // `Settle`: one command per lease, and only while it is held.
        _ if !lease.settle() => None,
        contract::HandlerCommand::Fail => Some(with_retries(action, decision.retries)),
        contract::HandlerCommand::Complete | contract::HandlerCommand::Throw => Some(action),
    };
    HandlerRun { action, panic }
}

/// The `failJob` message for a panicking handler. The panic payload stays in the worker's
/// log: it may hold data that must not reach the cluster.
const PANICKED_HANDLER_MESSAGE: &str = "job handler panicked";

/// A fail action with the retries the kernel decided.
fn with_retries(action: JobAction, decided: u32) -> JobAction {
    match action {
        JobAction::Fail {
            error_message,
            retry_backoff_ms,
            variables,
            ..
        } => JobAction::Fail {
            error_message,
            retries: Some(i32::try_from(decided).unwrap_or(i32::MAX)),
            retry_backoff_ms,
            variables,
        },
        other => other,
    }
}

/// Convert a JSON value into a `serde_json` object map (dropping non-objects).
fn value_to_obj(value: Value) -> Option<serde_json::Map<String, Value>> {
    match value {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

/// Log a failed job command. No follow-up `failJob` is ever sent: a 404 means the job is
/// already gone, and an unknown outcome (504, 5xx, a post-send network error) may mean the
/// command was applied; if it was not, the job timeout re-activates the job.
fn log_job_command_failure(job_key: &str, err: &CamundaError) {
    match err {
        CamundaError::Api { status: 404, .. } => tracing::warn!(
            job_key,
            "failed to apply job action: job not found (already completed, failed or timed out)"
        ),
        e if super::retry::is_unknown_outcome(e) => {
            tracing::warn!(
                job_key,
                error = %e,
                "failed to apply job action: outcome unknown; the job may have completed, \
                 otherwise it will time out and be re-activated"
            )
        }
        e => tracing::warn!(job_key, error = %e, "failed to apply job action"),
    }
}

/// What the worker knows about a job when it sends the handler's command.
#[derive(Debug, Clone, Copy)]
struct CommandContext<'a> {
    lease_token: Option<&'a str>,
    deadline_ms: Option<i64>,
    retry: JobCommandRetryConfig,
    /// How the command's Falcon attempt ended, when it moved from the command stream to REST.
    prior: Option<PriorAttempt>,
}

impl CommandContext<'_> {
    fn policy(&self, kind: JobCommandKind) -> JobCommandPolicy {
        JobCommandPolicy {
            kind,
            fenced: self.lease_token.is_some(),
            retry: self.retry,
            deadline_ms: self.deadline_ms,
            prior: self.prior,
        }
    }
}

async fn apply_action(
    client: &CamundaClient,
    job_key: &str,
    ctx: CommandContext<'_>,
    action: JobAction,
) -> JobCommandOutcome {
    let lease_token = ctx.lease_token;
    match action {
        JobAction::Leave => JobCommandOutcome::Done,
        JobAction::Complete { variables } => {
            let request = build_completion_request(variables, None, lease_token);
            client
                .complete_job_with(job_key, request, ctx.policy(JobCommandKind::Complete), None)
                .await
        }
        JobAction::CompleteWithResult {
            variables,
            result,
            business_id,
        } if result.is_absent() => {
            let request = build_completion_request(variables, business_id, lease_token);
            client
                .complete_job_with(job_key, request, ctx.policy(JobCommandKind::Complete), None)
                .await
        }
        JobAction::CompleteWithResult {
            variables,
            result,
            business_id,
        } => match build_result_completion_request(variables, &result, business_id, lease_token) {
            Ok(request) => {
                client
                    .complete_job_with(
                        job_key,
                        Some(request),
                        ctx.policy(JobCommandKind::Complete),
                        None,
                    )
                    .await
            }
            Err(e) => {
                let request = build_fail_request(
                    result_serialization_failure(&e),
                    None,
                    None,
                    None,
                    lease_token,
                );
                client
                    .fail_job_with(
                        job_key,
                        Some(request),
                        ctx.policy(JobCommandKind::Fail),
                        None,
                    )
                    .await
            }
        },
        JobAction::Fail {
            error_message,
            retries,
            retry_backoff_ms,
            variables,
        } => {
            let request = build_fail_request(
                error_message,
                retries,
                retry_backoff_ms,
                variables,
                lease_token,
            );
            client
                .fail_job_with(
                    job_key,
                    Some(request),
                    ctx.policy(JobCommandKind::Fail),
                    None,
                )
                .await
        }
        JobAction::Error {
            error_code,
            error_message,
            variables,
        } => {
            let request = build_error_request(error_code, error_message, variables, lease_token);
            client
                .throw_job_error_with(
                    job_key,
                    request,
                    ctx.policy(JobCommandKind::ThrowError),
                    None,
                )
                .await
        }
    }
}

/// Brand a lease token for a generated request's `Option<Option<JobLeaseToken>>` field:
/// `Some(Some(token))` when leased, `None` otherwise.
fn lease_token_field(lease_token: Option<&str>) -> Option<Option<models::JobLeaseToken>> {
    lease_token.map(|t| Some(models::JobLeaseToken::assume_exists(t.to_string())))
}

/// Reject a whole activation when a requested lease was not honoured for any job, on the
/// existing error path — before any job reaches a handler that would finish it unfenced.
fn enforce_lease_presence(with_lease: bool, jobs: &[models::ActivatedJobResult]) -> Result<()> {
    for job in jobs {
        super::present_when::require_lease_presence(
            with_lease,
            job.job_key.value(),
            job.job_lease_token.as_ref().map(|t| t.value()),
        )?;
    }
    Ok(())
}

/// Whether an activated job carries an identity the worker can acknowledge. A response
/// that omitted `jobKey` still decodes (the field is defaultable because the spec lists
/// it in `x-properties-added-in-version`), leaving an empty key: running a handler for
/// such a job would do work that can never be completed, failed or errored.
fn is_dispatchable(job: &models::ActivatedJobResult) -> bool {
    !job.job_key.value().trim().is_empty()
}

fn warn_undispatchable(job: &models::ActivatedJobResult) {
    tracing::warn!(
        job_type = %job.r#type,
        "skipping activated job without a jobKey: the response is malformed and the job \
         cannot be acknowledged; it will time out and be retried by the engine"
    );
}

/// Remove (and log) activated jobs that cannot be acknowledged, so no handler runs for them.
fn drop_unacknowledgeable_jobs(
    jobs: Vec<models::ActivatedJobResult>,
) -> Vec<models::ActivatedJobResult> {
    jobs.into_iter()
        .filter(|job| {
            let ok = is_dispatchable(job);
            if !ok {
                warn_undispatchable(job);
            }
            ok
        })
        .collect()
}

/// Build the optional completion body. A completion needs a body only when it carries
/// output variables or a lease token to present back; without either, `None` lets the
/// worker complete with an empty request.
fn build_completion_request(
    variables: Option<Value>,
    business_id: Option<String>,
    lease_token: Option<&str>,
) -> Option<models::JobCompletionRequest> {
    if variables.is_none() && business_id.is_none() && lease_token.is_none() {
        return None;
    }
    Some(models::JobCompletionRequest {
        variables: variables.map(value_to_map),
        result: None,
        job_lease_token: lease_token_field(lease_token),
        business_id: business_id_field(business_id),
    })
}

/// Build a completion request carrying a job result.
///
/// # Errors
///
/// [`CamundaError::Validation`] if a result builder failed to serialize part of the result.
fn build_result_completion_request(
    variables: Option<Value>,
    result: &CompletionResult,
    business_id: Option<String>,
    lease_token: Option<&str>,
) -> Result<models::JobCompletionRequest> {
    Ok(models::JobCompletionRequest {
        variables: variables.map(value_to_map),
        result: Some(Box::new(result.model()?.clone())),
        job_lease_token: lease_token_field(lease_token),
        business_id: business_id_field(business_id),
    })
}

/// Brand a business id for the completion request's `Option<Option<BusinessId>>` field.
fn business_id_field(business_id: Option<String>) -> Option<Option<models::BusinessId>> {
    business_id.map(|id| Some(models::BusinessId::assume_exists(id)))
}

/// The fail message for a result completion whose body could not be serialized.
fn result_serialization_failure(error: &CamundaError) -> String {
    format!("failed to serialize job result: {error}")
}

/// Build a fail-job request, threading the lease token so the engine can fence it.
fn build_fail_request(
    error_message: String,
    retries: Option<i32>,
    retry_backoff_ms: Option<i64>,
    variables: Option<Value>,
    lease_token: Option<&str>,
) -> models::JobFailRequest {
    models::JobFailRequest {
        retries,
        error_message: Some(error_message),
        retry_back_off: retry_backoff_ms,
        variables: variables.and_then(value_to_map),
        job_lease_token: lease_token_field(lease_token),
    }
}

/// Build a throw-BPMN-error request, threading the lease token so the engine can fence it.
fn build_error_request(
    error_code: String,
    error_message: Option<String>,
    variables: Option<Value>,
    lease_token: Option<&str>,
) -> models::JobErrorRequest {
    models::JobErrorRequest {
        error_code,
        error_message: Some(error_message),
        variables: Some(value_to_map(variables.unwrap_or(Value::Null))),
        job_lease_token: lease_token_field(lease_token),
    }
}

/// Convert a JSON value into the `Option<Option<map>>` shape used by generated request
/// bodies. A non-object value is rejected as a validation error at the call site by the
/// engine; here we coerce `Null` to `None` and objects to a map.
fn value_to_map(value: Value) -> Option<HashMap<String, Value>> {
    match value {
        Value::Null => None,
        Value::Object(map) => Some(map.into_iter().collect()),
        other => {
            // Wrap a non-object payload so it is still transmitted; the engine expects
            // an object, so this is a best-effort fallback.
            let _ = &other;
            None
        }
    }
}

impl CamundaError {
    /// Helper to build a validation error from the worker layer.
    #[allow(dead_code)]
    pub(crate) fn worker(msg: impl Into<String>) -> Self {
        CamundaError::Validation(msg.into())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fallback_request_timeout_preserves_disabled_long_polling_and_caps_the_rest() {
        let cap = super::FALLBACK_MAX_REQUEST_TIMEOUT_MS;
        assert_eq!(super::fallback_request_timeout(Some(-1)), -1);
        assert_eq!(super::fallback_request_timeout(Some(-500)), -500);
        assert_eq!(super::fallback_request_timeout(Some(0)), cap);
        assert_eq!(super::fallback_request_timeout(None), cap);
        assert_eq!(super::fallback_request_timeout(Some(cap + 1)), cap);
        assert_eq!(super::fallback_request_timeout(Some(1)), 1);
    }

    use super::super::random::Random;
    use super::*;

    /// A client pointed at a local address, enough to construct workers for building and
    /// inspecting requests without any network I/O.
    fn test_client() -> super::super::client::CamundaClient {
        super::super::client::CamundaClient::new(
            super::super::client::CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", "http://localhost:8080"),
        )
        .expect("client should build from an address alone")
    }

    #[test]
    fn config_defaults_are_sensible() {
        let c = JobWorkerConfig::new("my-type");
        assert_eq!(c.job_type, "my-type");
        assert_eq!(c.max_jobs_to_activate, 32);
        assert_eq!(c.job_timeout_ms, 60_000);
    }

    #[test]
    fn builder_overrides_apply() {
        let c = JobWorkerConfig::new("t")
            .max_jobs_to_activate(5)
            .job_timeout_ms(1234)
            .worker_name("w")
            .fetch_variables(["a", "b"])
            .tenant_ids(["t1"]);
        assert_eq!(c.max_jobs_to_activate, 5);
        assert_eq!(c.job_timeout_ms, 1234);
        assert_eq!(c.worker_name, "w");
        assert_eq!(
            c.fetch_variables.as_deref(),
            Some(&["a".to_string(), "b".to_string()][..])
        );
        assert_eq!(c.tenant_ids.as_deref(), Some(&["t1".to_string()][..]));
    }

    #[test]
    fn complete_with_serializes_payload() {
        let action = JobAction::complete_with(serde_json::json!({ "ok": true }));
        match action {
            JobAction::Complete { variables: Some(v) } => {
                assert_eq!(v, serde_json::json!({ "ok": true }));
            }
            _ => panic!("expected Complete with variables"),
        }
    }

    /// The JSON body the REST worker path sends for a completion action.
    fn completion_body(action: JobAction) -> Value {
        let (variables, result, business_id) = match action {
            JobAction::Complete { variables } => (variables, None, None),
            JobAction::CompleteWithResult {
                variables,
                result,
                business_id,
            } => (variables, Some(result), business_id),
            other => panic!("expected a completion, got {other:?}"),
        };
        match result.filter(|r| !r.is_absent()) {
            Some(result) => serde_json::to_value(
                build_result_completion_request(variables, &result, business_id, None).unwrap(),
            )
            .unwrap(),
            None => serde_json::to_value(
                build_completion_request(variables, business_id, None).unwrap_or_default(),
            )
            .unwrap(),
        }
    }

    #[test]
    fn plain_completion_sends_no_result() {
        assert_eq!(
            completion_body(JobAction::complete()),
            serde_json::json!({})
        );
        let body = completion_body(JobAction::complete_with(serde_json::json!({ "ok": true })));
        assert_eq!(body, serde_json::json!({ "variables": { "ok": true } }));
    }

    #[test]
    fn user_task_corrections_are_sent_as_a_user_task_result() {
        use super::super::job_result::{UserTaskCorrections, UserTaskResult};
        let due = chrono::DateTime::parse_from_rfc3339("2026-12-01T09:00:00+02:00").unwrap();
        let action = JobAction::complete_with_variables_and_result(
            serde_json::json!({ "reviewed": true }),
            UserTaskResult::new().corrections(
                UserTaskCorrections::new()
                    .assignee("alice")
                    .due_date(due)
                    .candidate_groups(["managers"])
                    .candidate_users(Vec::<String>::new())
                    .priority(80),
            ),
        );
        assert_eq!(
            completion_body(action),
            serde_json::json!({
                "variables": { "reviewed": true },
                "result": {
                    "type": "userTask",
                    "corrections": {
                        "assignee": "alice",
                        "dueDate": "2026-12-01T09:00:00+02:00",
                        "candidateGroups": ["managers"],
                        "candidateUsers": [],
                        "priority": 80
                    }
                }
            })
        );
    }

    #[test]
    fn user_task_denial_is_sent_with_its_reason() {
        use super::super::job_result::UserTaskResult;
        let action = JobAction::complete_with_result(UserTaskResult::deny("Missing documents"));
        assert_eq!(
            completion_body(action),
            serde_json::json!({
                "result": {
                    "type": "userTask",
                    "denied": true,
                    "deniedReason": "Missing documents"
                }
            })
        );
    }

    #[test]
    fn ad_hoc_result_is_sent_with_elements_and_flags() {
        use super::super::job_result::AdHocSubProcessResult;
        let action = JobAction::complete_with_result(
            AdHocSubProcessResult::new()
                .activate_element("collect")
                .activate_element_with("review", serde_json::json!({ "reviewer": "alice" }))
                .completion_condition_fulfilled(true)
                .cancel_remaining_instances(false),
        );
        assert_eq!(
            completion_body(action),
            serde_json::json!({
                "result": {
                    "type": "adHocSubProcess",
                    "activateElements": [
                        { "elementId": "collect" },
                        { "elementId": "review", "variables": { "reviewer": "alice" } }
                    ],
                    "isCompletionConditionFulfilled": true,
                    "isCancelRemainingInstances": false
                }
            })
        );
    }

    /// The completion body for a user-task result carrying only these corrections.
    fn corrections_body(corrections: super::super::job_result::UserTaskCorrections) -> Value {
        use super::super::job_result::UserTaskResult;
        completion_body(JobAction::complete_with_result(
            UserTaskResult::new().corrections(corrections),
        ))
    }

    #[test]
    fn cleared_due_date_is_sent_as_an_empty_string() {
        use super::super::job_result::UserTaskCorrections;
        assert_eq!(
            corrections_body(UserTaskCorrections::new().clear_due_date()),
            serde_json::json!({
                "result": { "type": "userTask", "corrections": { "dueDate": "" } }
            })
        );
    }

    #[test]
    fn cleared_follow_up_date_is_sent_as_an_empty_string() {
        use super::super::job_result::UserTaskCorrections;
        assert_eq!(
            corrections_body(UserTaskCorrections::new().clear_follow_up_date()),
            serde_json::json!({
                "result": { "type": "userTask", "corrections": { "followUpDate": "" } }
            })
        );
    }

    #[test]
    fn set_dates_keep_their_iso_form_and_unset_dates_are_omitted() {
        use super::super::job_result::UserTaskCorrections;
        let due = chrono::DateTime::parse_from_rfc3339("2026-12-01T09:00:00+02:00").unwrap();
        assert_eq!(
            corrections_body(UserTaskCorrections::new().due_date(due)),
            serde_json::json!({
                "result": {
                    "type": "userTask",
                    "corrections": { "dueDate": "2026-12-01T09:00:00+02:00" }
                }
            })
        );
        assert_eq!(
            corrections_body(UserTaskCorrections::new().assignee("alice")),
            serde_json::json!({
                "result": { "type": "userTask", "corrections": { "assignee": "alice" } }
            })
        );
    }

    #[test]
    fn date_clears_combine_with_other_corrections() {
        use super::super::job_result::{UserTaskCorrections, UserTaskResult};
        let follow_up = chrono::DateTime::parse_from_rfc3339("2026-11-20T08:30:00+00:00").unwrap();
        let action = JobAction::complete_with_variables_and_result(
            serde_json::json!({ "reviewed": true }),
            UserTaskResult::new().corrections(
                UserTaskCorrections::new()
                    .assignee("")
                    .clear_due_date()
                    .follow_up_date(follow_up)
                    .candidate_groups(["managers"])
                    .priority(80),
            ),
        );
        assert_eq!(
            completion_body(action),
            serde_json::json!({
                "variables": { "reviewed": true },
                "result": {
                    "type": "userTask",
                    "corrections": {
                        "assignee": "",
                        "dueDate": "",
                        "followUpDate": "2026-11-20T08:30:00Z",
                        "candidateGroups": ["managers"],
                        "priority": 80
                    }
                }
            })
        );
    }

    #[test]
    fn setting_and_clearing_a_date_is_last_call_wins() {
        use super::super::job_result::UserTaskCorrections;
        let date = chrono::DateTime::parse_from_rfc3339("2026-12-01T09:00:00+00:00").unwrap();
        assert_eq!(
            corrections_body(UserTaskCorrections::new().due_date(date).clear_due_date()),
            serde_json::json!({
                "result": { "type": "userTask", "corrections": { "dueDate": "" } }
            })
        );
        assert_eq!(
            corrections_body(
                UserTaskCorrections::new()
                    .clear_follow_up_date()
                    .follow_up_date(date)
            ),
            serde_json::json!({
                "result": {
                    "type": "userTask",
                    "corrections": { "followUpDate": "2026-12-01T09:00:00Z" }
                }
            })
        );
    }

    #[tokio::test]
    async fn cleared_date_reaches_the_rest_endpoint_as_an_empty_string() {
        use super::super::job_result::{UserTaskCorrections, UserTaskResult};
        let (client, mut rest) = recording_rest_server().await;
        let action = JobAction::complete_with_result(
            UserTaskResult::new().corrections(UserTaskCorrections::new().clear_due_date()),
        );
        apply_action(&client, "1", None, action).await.unwrap();
        let (_, body) = rest.try_recv().expect("the completion reached REST");
        assert_eq!(
            body,
            serde_json::json!({
                "result": { "type": "userTask", "corrections": { "dueDate": "" } }
            })
        );
    }

    #[test]
    fn result_alone_with_lease_token_builds_a_fenced_body() {
        use super::super::job_result::UserTaskResult;
        let request =
            build_result_completion_request(None, &UserTaskResult::new().into(), None, Some("tok"))
                .unwrap();
        let request = serde_json::to_value(request).unwrap();
        assert_eq!(
            request,
            serde_json::json!({ "result": { "type": "userTask" }, "jobLeaseToken": "tok" })
        );
    }

    /// Serve REST requests on a local port, answering each with `204 No Content` and
    /// reporting its request line and body.
    async fn recording_rest_server() -> (
        CamundaClient,
        tokio::sync::mpsc::UnboundedReceiver<(String, Value)>,
    ) {
        recording_rest_server_with_status(204).await
    }

    /// As [`recording_rest_server_with_status`], answering every request with `status`.
    async fn recording_rest_server_with_status(
        status: u16,
    ) -> (
        CamundaClient,
        tokio::sync::mpsc::UnboundedReceiver<(String, Value)>,
    ) {
        recording_rest_server_with_statuses(vec![status]).await
    }

    /// As [`recording_rest_server`], but answering the n-th request with `statuses[n]` (the
    /// last one repeating; an empty body for 204, a problem detail otherwise). Retries use a
    /// 1 ms backoff.
    async fn recording_rest_server_with_statuses(
        statuses: Vec<u16>,
    ) -> (
        CamundaClient,
        tokio::sync::mpsc::UnboundedReceiver<(String, Value)>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let tx = tx.clone();
                let statuses = statuses.clone();
                let served = served.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    let header_end = loop {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break pos + 4;
                                }
                            }
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let request_line = head.lines().next().unwrap_or_default().to_string();
                    let body = serde_json::from_slice(&buf[header_end..]).unwrap_or(Value::Null);
                    let _ = tx.send((request_line, body));
                    let n = served.fetch_add(1, Ordering::SeqCst);
                    let status = statuses[n.min(statuses.len() - 1)];
                    let response = if status == 204 {
                        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string()
                    } else {
                        let body = format!(r#"{{"title":"X","status":{status}}}"#);
                        format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/problem+json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    let _ = sock.write_all(response.as_bytes()).await;
                });
            }
        });
        // Pin auth off: overrides beat the environment, so OAuth configured in the
        // developer's shell cannot send this client to a real token endpoint first.
        let client = CamundaClient::new(
            super::super::client::CamundaOptions::new()
                // Pinned so a tenant set in the environment cannot change the requests.
                .with("CAMUNDA_DEFAULT_TENANT_ID", "<default>")
                .with("CAMUNDA_REST_ADDRESS", format!("http://{addr}"))
                .with("CAMUNDA_AUTH_STRATEGY", "NONE")
                .with("CAMUNDA_FALCON", "false")
                .with("CAMUNDA_SDK_HTTP_RETRY_BASE_DELAY_MS", "1")
                .with("CAMUNDA_SDK_HTTP_RETRY_MAX_DELAY_MS", "1"),
        )
        .expect("client should build from an address alone");
        (client, rx)
    }

    /// A value whose `Serialize` impl always fails.
    struct Unserializable;

    impl Serialize for Unserializable {
        fn serialize<S: serde::Serializer>(&self, _: S) -> std::result::Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("boom"))
        }
    }

    fn fail_message(action: &JobAction) -> &str {
        match action {
            JobAction::Fail {
                error_message,
                retries: None,
                ..
            } => error_message,
            other => panic!("expected a fail action, got {other:?}"),
        }
    }

    #[test]
    fn unserializable_result_variables_fail_the_job() {
        use super::super::job_result::{AdHocSubProcessResult, UserTaskResult};
        let action =
            JobAction::complete_with_variables_and_result(Unserializable, UserTaskResult::new());
        let message = fail_message(&action);
        assert!(
            message.contains("failed to serialize job variables") && message.contains("boom"),
            "{message}"
        );

        let action = JobAction::complete_with_result(
            AdHocSubProcessResult::new()
                .activate_element("first")
                .activate_element_with("review", Unserializable),
        );
        let message = fail_message(&action);
        assert!(
            message.contains("element 'review'") && message.contains("boom"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn unserializable_results_fail_the_job_on_both_paths() {
        use super::super::job_result::AdHocSubProcessResult;
        let action = || {
            JobAction::complete_with_result(
                AdHocSubProcessResult::new().activate_element_with("review", Unserializable),
            )
        };

        // REST worker path: a fail request, carrying the lease token, and no completion.
        let (client, mut rest) = recording_rest_server().await;
        apply_action(&client, "7", Some("tok"), action())
            .await
            .unwrap();
        let (line, body) = rest.try_recv().expect("the job was failed over REST");
        assert!(
            line.starts_with("POST ") && line.contains("/jobs/7/failure"),
            "{line}"
        );
        assert!(
            body["errorMessage"]
                .as_str()
                .is_some_and(|m| m.contains("element 'review'")),
            "{body}"
        );
        assert_eq!(body["jobLeaseToken"], "tok");
        assert!(rest.try_recv().is_err());

        // Stream path: a fail frame naming the serialization failure.
        let (worker, mut frames) = falcon_worker().await;
        falcon_apply(&client, &worker, "8", action()).await;
        let frame = bounded("the fail frame", frames.recv()).await.unwrap();
        assert_eq!(frame["type"], "failJob");
        assert_eq!(frame["jobKey"], "8");
        assert!(
            frame["errorMessage"]
                .as_str()
                .is_some_and(|m| m.contains("element 'review'")),
            "{frame}"
        );
        assert!(rest.try_recv().is_err());
    }

    /// The properties of a request schema in the bundled spec, minus `jobLeaseToken`
    /// (which the runtime injects). Driven from the spec, so a property added upstream
    /// fails the surface-parity test below until the job surfaces carry it.
    fn spec_request_properties(schema: &str) -> Vec<String> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/external-spec/bundled/rest-api.bundle.json"
        );
        let spec: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let props = spec["components"]["schemas"][schema]["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{schema} has no properties in the bundled spec"));
        props
            .keys()
            .filter(|k| k.as_str() != "jobLeaseToken")
            .cloned()
            .collect()
    }

    fn assert_carries(what: &str, sent: &Value, props: &[String]) {
        for prop in props {
            assert!(
                sent.get(prop).is_some_and(|v| !v.is_null()),
                "{what} dropped spec property `{prop}`: {sent}"
            );
        }
    }

    /// Issue #269: every hand-written job surface carries every property of its spec
    /// request schema (except the runtime-owned `jobLeaseToken`) on every transport.
    #[tokio::test]
    async fn job_surfaces_carry_every_spec_request_property_on_every_transport() {
        let vars = serde_json::json!({ "k": 1 });
        let fail = || -> JobAction {
            JobFailure::new("boom")
                .retries(2)
                .retry_backoff_ms(1_000)
                .variables(&vars)
                .into()
        };
        let error = || -> JobAction {
            JobBpmnError::new("E1")
                .error_message("bad")
                .variables(&vars)
                .into()
        };
        let complete_full = || -> JobAction {
            JobCompletion::new()
                .variables(&vars)
                .result(super::super::job_result::UserTaskResult::deny("no"))
                .business_id("biz-1")
                .into()
        };
        let complete_no_result = || -> JobAction {
            JobCompletion::new()
                .variables(&vars)
                .business_id("biz-1")
                .into()
        };

        let fail_props = spec_request_properties("JobFailRequest");
        let error_props = spec_request_properties("JobErrorRequest");
        let complete_props = spec_request_properties("JobCompletionRequest");

        // REST.
        let (client, mut rest) = recording_rest_server().await;
        for (action, path, props) in [
            (fail(), "/jobs/7/failure", &fail_props),
            (error(), "/jobs/7/error", &error_props),
            (complete_full(), "/jobs/7/completion", &complete_props),
        ] {
            apply_action(&client, "7", Some("tok"), action)
                .await
                .unwrap();
            let (line, body) = rest.try_recv().expect("a REST command was sent");
            assert!(line.contains(path), "{line}");
            assert_carries(&line, &body, props);
            assert_eq!(body["jobLeaseToken"], "tok");
        }
        // A business-id-only completion (absent result, no variables) sends the business
        // id and no `result`, with and without a lease token.
        for token in [Some("tok"), None] {
            let action: JobAction = JobCompletion::new().business_id("biz-1").into();
            apply_action(&client, "7", token, action).await.unwrap();
            let (line, body) = rest.try_recv().expect("a REST command was sent");
            assert!(line.contains("/jobs/7/completion"), "{line}");
            assert_eq!(body["businessId"], "biz-1", "{body}");
            assert!(body.get("result").is_none_or(Value::is_null), "{body}");
            match token {
                Some(t) => assert_eq!(body["jobLeaseToken"], t, "{body}"),
                None => assert!(
                    body.get("jobLeaseToken").is_none_or(Value::is_null),
                    "{body}"
                ),
            }
        }

        // Falcon command stream (nano-bpm gateway). Its completeJob frame has no `result`
        // or `businessId` field and its failJob frame no `variables` field: such commands
        // fail the job loudly instead of silently dropping the data.
        let without = |props: &[String], drop: &[&str]| -> Vec<String> {
            props
                .iter()
                .filter(|p| !drop.contains(&p.as_str()))
                .cloned()
                .collect()
        };
        let falcon_complete_props = without(&complete_props, &["result", "businessId"]);
        let falcon_fail_props = without(&fail_props, &["variables"]);
        let complete_vars_only = || -> JobAction { JobCompletion::new().variables(&vars).into() };
        let (worker, mut frames) = falcon_worker().await;
        for (action, frame_type, props) in [
            (fail(), "failJob", &falcon_fail_props),
            (error(), "throwError", &error_props),
            (complete_vars_only(), "completeJob", &falcon_complete_props),
        ] {
            falcon_apply(&client, &worker, "8", action).await;
            let frame = bounded("a command frame", frames.recv()).await.unwrap();
            assert_eq!(frame["type"], frame_type);
            assert_carries(frame_type, &frame, props);
        }
        for (action, message) in [
            (complete_full(), FALCON_JOB_RESULT_UNSUPPORTED.to_string()),
            (
                complete_no_result(),
                FALCON_BUSINESS_ID_UNSUPPORTED.to_string(),
            ),
        ] {
            falcon_apply(&client, &worker, "8", action).await;
            let frame = bounded("the fail frame", frames.recv()).await.unwrap();
            assert_eq!(frame["type"], "failJob");
            assert_eq!(frame["errorMessage"], message);
        }
    }

    /// The Falcon failJob frame has no variables field: the job still fails with its
    /// retries and back-off, and the message says the variables were not set.
    #[tokio::test]
    async fn falcon_failure_with_variables_says_they_were_not_set() {
        let (client, _rest) = recording_rest_server().await;
        let (worker, mut frames) = falcon_worker().await;
        let action: JobAction = JobFailure::new("boom")
            .retries(2)
            .retry_backoff_ms(500)
            .variables(serde_json::json!({ "k": 1 }))
            .into();
        falcon_apply(&client, &worker, "8", action).await;
        let frame = bounded("the fail frame", frames.recv()).await.unwrap();
        assert_eq!(frame["type"], "failJob");
        assert_eq!(frame["retries"], 2);
        assert_eq!(frame["retryBackOff"], 500);
        assert!(frame.get("variables").is_none(), "{frame}");
        assert_eq!(
            frame["errorMessage"],
            format!("boom; {FALCON_FAILURE_VARIABLES_UNSUPPORTED}")
        );
    }

    /// A REST resend after link loss sends `falcon_action`'s output: a failure carrying
    /// variables must be the same variable-free failure the stream command carried.
    #[test]
    fn falcon_failure_action_matches_its_frame() {
        let action: JobAction = JobFailure::new("boom")
            .retries(2)
            .retry_backoff_ms(500)
            .variables(serde_json::json!({ "k": 1 }))
            .into();
        match falcon_action(action) {
            JobAction::Fail {
                error_message,
                retries,
                retry_backoff_ms,
                variables,
            } => {
                assert_eq!(variables, None);
                assert_eq!(retries, Some(2));
                assert_eq!(retry_backoff_ms, Some(500));
                assert_eq!(
                    error_message,
                    format!("boom; {FALCON_FAILURE_VARIABLES_UNSUPPORTED}")
                );
            }
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    /// Builder variables must serialize to an object (or null): anything else would be
    /// dropped by the transports, so the builders fail the job instead.
    #[test]
    fn builders_reject_non_object_variables() {
        let expect_fail = |action: JobAction, what: &str| match action {
            JobAction::Fail { error_message, .. } => assert!(
                error_message.contains("must serialize to a JSON object, got an array"),
                "{what}: {error_message}"
            ),
            other => panic!("{what}: expected a fail action, got {other:?}"),
        };
        expect_fail(
            JobCompletion::new().variables(vec![1, 2]).into(),
            "completion",
        );
        expect_fail(
            JobBpmnError::new("E").variables(vec![1, 2]).into(),
            "bpmn error",
        );
        match JobFailure::new("boom").variables(vec![1, 2]).into() {
            JobAction::Fail {
                error_message,
                variables: None,
                ..
            } => assert!(
                error_message.starts_with("boom; job variables must"),
                "{error_message}"
            ),
            other => panic!("expected a fail action, got {other:?}"),
        }
        assert!(matches!(
            JobCompletion::new()
                .variables(serde_json::json!({"a": 1}))
                .into(),
            JobAction::Complete {
                variables: Some(Value::Object(_))
            }
        ));
        assert!(matches!(
            JobCompletion::new().variables(()).into(),
            JobAction::Complete {
                variables: Some(Value::Null)
            }
        ));
    }

    #[test]
    fn builder_defaults_match_the_plain_helpers() {
        assert!(matches!(
            JobCompletion::new().into(),
            JobAction::Complete { variables: None }
        ));
        assert!(matches!(
            JobFailure::new("m").into(),
            JobAction::Fail {
                retries: None,
                retry_backoff_ms: None,
                variables: None,
                ..
            }
        ));
        assert!(matches!(
            JobBpmnError::new("E").into(),
            JobAction::Error {
                error_message: None,
                variables: None,
                ..
            }
        ));
    }

    /// [`apply_action`] with the client's job-command retry setting and no known deadline.
    async fn apply_action(
        client: &CamundaClient,
        job_key: &str,
        lease_token: Option<&str>,
        action: JobAction,
    ) -> Result<()> {
        let ctx = CommandContext {
            lease_token,
            deadline_ms: None,
            prior: None,
            retry: client.config().job_command_retry,
        };
        super::apply_action(client, job_key, ctx, action)
            .await
            .into_result()
    }

    /// Drain every request line the recording server has reported so far.
    fn drain_lines(rx: &mut tokio::sync::mpsc::UnboundedReceiver<(String, Value)>) -> Vec<String> {
        let mut lines = Vec::new();
        while let Ok((line, _)) = rx.try_recv() {
            lines.push(line);
        }
        lines
    }

    /// A 502 or 500 on a completion is an unknown outcome under the contract kernel's
    /// `Is_Job_Command_Outcome_Unknown` (any 5xx but 503), so the completion is retried like
    /// a 504 until the attempts run out, and no `failJob` follows (issue #218).
    #[tokio::test]
    async fn a_server_error_on_completion_is_retried_and_not_failed() {
        for status in [502, 500] {
            let (client, mut rest) = recording_rest_server_with_status(status).await;
            let err = apply_action(&client, "7", None, JobAction::complete())
                .await
                .expect_err("the completion failed");
            log_job_command_failure("7", &err);
            let lines = drain_lines(&mut rest);
            let attempts = client.config().retry.max_attempts as usize;
            assert_eq!(lines.len(), attempts, "{status}: {lines:?}");
            assert!(
                lines.iter().all(|l| l.contains("/jobs/7/completion")),
                "{lines:?}"
            );
            assert!(!lines.iter().any(|l| l.contains("/failure")), "{lines:?}");
        }
    }

    /// Issue #221: a completion with an unknown outcome (504) is retried, with and without
    /// a lease token, and a 404 on the retry counts as done.
    #[tokio::test]
    async fn an_unknown_completion_is_retried_and_a_404_on_retry_is_done() {
        for token in [None, Some("tok")] {
            for second in [204, 404] {
                let (client, mut rest) =
                    recording_rest_server_with_statuses(vec![504, second]).await;
                apply_action(&client, "7", token, JobAction::complete())
                    .await
                    .expect("the retry settles the completion");
                let lines = drain_lines(&mut rest);
                assert_eq!(lines.len(), 2, "{token:?}/{second}: {lines:?}");
                assert!(
                    lines.iter().all(|l| l.contains("/jobs/7/completion")),
                    "{lines:?}"
                );
            }
        }
    }

    /// Issue #221: a 409 on a retry of a leased command means the job was re-activated:
    /// done, not an error.
    #[tokio::test]
    async fn a_409_on_a_retry_of_a_leased_fail_is_done() {
        let (client, mut rest) = recording_rest_server_with_statuses(vec![504, 409]).await;
        apply_action(&client, "7", Some("tok"), JobAction::fail("boom"))
            .await
            .expect("superseded counts as done");
        let lines = drain_lines(&mut rest);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines.iter().all(|l| l.contains("/jobs/7/failure")),
            "{lines:?}"
        );
    }

    /// Issue #221: an unfenced fail with an unknown outcome is not retried under `off`.
    #[tokio::test]
    async fn an_unfenced_fail_with_an_unknown_outcome_is_not_retried_when_off() {
        let (client, mut rest) = recording_rest_server_with_statuses(vec![504, 204]).await;
        apply_action(&client, "7", None, JobAction::fail("boom"))
            .await
            .expect_err("not retried");
        assert_eq!(drain_lines(&mut rest).len(), 1);
    }

    /// Issue #221: a handler's own failure still becomes a `failJob`.
    #[tokio::test]
    async fn a_handler_failure_still_fails_the_job() {
        let (client, mut rest) = recording_rest_server().await;
        apply_action(&client, "7", None, JobAction::fail("handler said no"))
            .await
            .unwrap();
        let (line, body) = rest.try_recv().expect("the job was failed");
        assert!(line.contains("/jobs/7/failure"), "{line}");
        assert_eq!(body["errorMessage"], "handler said no");
    }

    /// What a test handler sends for its own job before returning.
    #[derive(Clone, Copy, Debug)]
    enum HandlerSends {
        Complete,
        Fail,
        ThrowError,
    }

    impl HandlerSends {
        fn path(self) -> &'static str {
            match self {
                HandlerSends::Complete => "/jobs/1/completion",
                HandlerSends::Fail => "/jobs/1/failure",
                HandlerSends::ThrowError => "/jobs/1/error",
            }
        }
    }

    /// Run a REST-path job (key `1`) whose handler first sends `sends` for its own job
    /// (if any), then returns `returns`.
    async fn run_handler(client: &CamundaClient, sends: Option<HandlerSends>, returns: JobAction) {
        let handler_client = client.clone();
        let handler: JobHandler = Arc::new(move |job: Job| {
            let client = handler_client.clone();
            let returns = returns.clone();
            Box::pin(async move {
                let key = job.key().to_string();
                let _ = match sends {
                    None => Ok(()),
                    Some(HandlerSends::Complete) => client.complete_job(&key, None).await,
                    Some(HandlerSends::Fail) => client.fail_job(&key, None).await,
                    Some(HandlerSends::ThrowError) => {
                        let request = models::JobErrorRequest::new("E".to_string());
                        client.throw_job_error(&key, request).await
                    }
                };
                returns
            })
        });
        let job = Job {
            inner: fake_activated(),
            clock: client.clock().clone(),
        };
        run_job(client, job, handler, client.config().job_command_retry).await;
    }

    /// Issue #228: a handler that sends a terminal command itself and then returns normally
    /// (`complete`) or fails (`fail`, Rust's form of a throwing handler) gets no automatic
    /// command: exactly one command, the handler's, reaches the server.
    #[tokio::test]
    async fn a_terminal_command_sent_by_the_handler_skips_the_automatic_one() {
        for sends in [
            HandlerSends::Complete,
            HandlerSends::Fail,
            HandlerSends::ThrowError,
        ] {
            for returns in [JobAction::complete(), JobAction::fail("handler threw")] {
                let (client, mut rest) = recording_rest_server().await;
                run_handler(&client, Some(sends), returns.clone()).await;
                let lines = drain_lines(&mut rest);
                assert_eq!(lines.len(), 1, "{sends:?}/{returns:?}: {lines:?}");
                assert!(lines[0].contains(sends.path()), "{sends:?}: {lines:?}");
                assert!(
                    client.command_ledger().is_empty(),
                    "the activation is unregistered"
                );
            }
        }
    }

    /// Issue #228: a terminal command whose outcome is unknown (504, not retried for an
    /// unfenced fail) still counts as sent.
    #[tokio::test]
    async fn a_handler_command_with_an_unknown_outcome_skips_the_automatic_one() {
        let (client, mut rest) = recording_rest_server_with_status(504).await;
        run_handler(&client, Some(HandlerSends::Fail), JobAction::fail("threw")).await;
        let lines = drain_lines(&mut rest);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("/jobs/1/failure"), "{lines:?}");
    }

    /// Issue #228: without a command from the handler, the automatic one is still sent.
    #[tokio::test]
    async fn without_a_handler_command_the_automatic_one_is_sent() {
        let (client, mut rest) = recording_rest_server().await;
        run_handler(&client, None, JobAction::complete()).await;
        let lines = drain_lines(&mut rest);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("/jobs/1/completion"), "{lines:?}");
    }

    /// Issue #228: an overlapping reactivation of the same job does not inherit the
    /// earlier activation's command. Handler A fails its job and keeps running; reactivation
    /// B sends nothing and returns `complete`, so B's automatic completion is still sent.
    #[tokio::test]
    async fn an_overlapping_reactivation_does_not_inherit_the_earlier_command() {
        let (client, mut rest) = recording_rest_server().await;
        let (a_sent_tx, a_sent_rx) = tokio::sync::oneshot::channel::<()>();
        let (b_done_tx, b_done_rx) = tokio::sync::oneshot::channel::<()>();
        let a_sent_tx = Arc::new(std::sync::Mutex::new(Some(a_sent_tx)));
        let b_done_rx = Arc::new(tokio::sync::Mutex::new(Some(b_done_rx)));
        let handler_client = client.clone();
        let handler_a: JobHandler = Arc::new(move |job: Job| {
            let client = handler_client.clone();
            let a_sent_tx = a_sent_tx.clone();
            let b_done_rx = b_done_rx.clone();
            Box::pin(async move {
                let _ = client.fail_job(job.key(), None).await;
                if let Some(tx) = a_sent_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = b_done_rx.lock().await.take() {
                    let _ = rx.await;
                }
                JobAction::fail("a threw")
            })
        });
        let job = |client: &CamundaClient| Job {
            inner: fake_activated(),
            clock: client.clock().clone(),
        };
        let retry = client.config().job_command_retry;
        let a = {
            let client = client.clone();
            let job = job(&client);
            tokio::spawn(async move { run_job(&client, job, handler_a, retry).await })
        };
        bounded("handler a's command", a_sent_rx).await.unwrap();
        let handler_b: JobHandler = Arc::new(|_job: Job| Box::pin(async { JobAction::complete() }));
        run_job(&client, job(&client), handler_b, retry).await;
        b_done_tx.send(()).unwrap();
        bounded("handler a", a).await.unwrap();
        let lines = drain_lines(&mut rest);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("/jobs/1/failure"), "{lines:?}");
        assert!(lines[1].contains("/jobs/1/completion"), "{lines:?}");
        assert!(client.command_ledger().is_empty());
    }

    /// Issue #228: a handler command that never left the client (authentication failed)
    /// is not recorded, so it does not suppress the worker's automatic command.
    #[tokio::test]
    async fn a_handler_command_that_fails_authentication_is_not_recorded() {
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let oauth = format!("http://{}/token", dead.local_addr().unwrap());
        drop(dead);
        let client = CamundaClient::new(
            super::super::client::CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", "http://127.0.0.1:9")
                .with("CAMUNDA_AUTH_STRATEGY", "OAUTH")
                .with("CAMUNDA_OAUTH_URL", oauth)
                .with("CAMUNDA_CLIENT_ID", "id")
                .with("CAMUNDA_CLIENT_SECRET", "secret")
                .with("CAMUNDA_FALCON", "false"),
        )
        .expect("client builds");
        let activation = client.command_ledger().register("1", None);
        for result in [
            activation.scope(client.complete_job("1", None)).await,
            activation.scope(client.fail_job("1", None)).await,
            activation
                .scope(client.throw_job_error("1", models::JobErrorRequest::new("E".into())))
                .await,
        ] {
            assert!(result.is_err(), "authentication cannot succeed");
        }
        assert_eq!(activation.terminal_command_sent(), None);
    }

    /// Issue #232: a handler command that fails before dispatch (the connection is
    /// refused) is recorded as not-sent: it is retryable and never suppresses the worker's
    /// automatic command.
    #[tokio::test]
    async fn a_handler_command_that_fails_before_dispatch_is_not_sent() {
        use super::super::command_ledger::TerminalCommand;
        use super::super::contract::SettlePhase;
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rest = format!("http://{}", dead.local_addr().unwrap());
        drop(dead);
        let client = CamundaClient::new(
            super::super::client::CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", rest)
                .with("CAMUNDA_AUTH_STRATEGY", "NONE")
                .with("CAMUNDA_FALCON", "false"),
        )
        .expect("client builds");
        let activation = client.command_ledger().register("1", Some("tok"));
        let request = models::JobFailRequest {
            job_lease_token: Some(Some(models::JobLeaseToken::assume_exists("tok"))),
            ..Default::default()
        };
        let result = bounded(
            "the refused fail",
            activation.scope(client.fail_job("1", Some(request))),
        )
        .await;
        assert!(result.is_err(), "the connection is refused");
        assert_eq!(
            activation.commands(),
            vec![(TerminalCommand::Fail, SettlePhase::Pending)]
        );
        assert_eq!(activation.terminal_command_sent(), None);
        assert_eq!(activation.finish().0, None);
    }

    /// Issue #232: a terminal command answered with a redirect whose target refuses the
    /// connection was sent (the server answered the original request), so its connect
    /// failure counts as sent, never as not-sent.
    #[tokio::test]
    async fn a_connect_failure_after_a_redirect_counts_as_sent() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut tmp = [0u8; 4096];
                    let _ = sock.read(&mut tmp).await;
                    let response = format!(
                        "HTTP/1.1 307 Temporary Redirect\r\nLocation: \
                         http://{dead_addr}/v2/jobs/1/failure\r\nContent-Length: 0\r\n\
                         Connection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(response.as_bytes()).await;
                });
            }
        });
        let client = CamundaClient::new(
            super::super::client::CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", format!("http://{addr}"))
                .with("CAMUNDA_AUTH_STRATEGY", "NONE")
                .with("CAMUNDA_FALCON", "false"),
        )
        .expect("client builds");
        let activation = client.command_ledger().register("1", Some("tok"));
        let request = models::JobFailRequest {
            job_lease_token: Some(Some(models::JobLeaseToken::assume_exists("tok"))),
            ..Default::default()
        };
        let result = bounded(
            "the redirected fail",
            activation.scope(client.fail_job("1", Some(request))),
        )
        .await;
        assert!(
            result.is_err(),
            "the redirect target refuses the connection"
        );
        assert_eq!(
            activation.finish().0,
            Some(super::super::command_ledger::TerminalCommand::Fail)
        );
    }

    /// Issue #232: an unfenced fail redirected to a refused connection has an unknown
    /// outcome (the original request was sent), so it is not retried as a safe connect
    /// failure: the original endpoint is called exactly once.
    #[tokio::test]
    async fn an_unfenced_redirected_fail_is_not_retried() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let counter = counter.clone();
                tokio::spawn(async move {
                    let mut tmp = [0u8; 4096];
                    let _ = sock.read(&mut tmp).await;
                    counter.fetch_add(1, Ordering::SeqCst);
                    let response = format!(
                        "HTTP/1.1 307 Temporary Redirect\r\nLocation: \
                         http://{dead_addr}/v2/jobs/1/failure\r\nContent-Length: 0\r\n\
                         Connection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(response.as_bytes()).await;
                });
            }
        });
        let client = CamundaClient::new(
            super::super::client::CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", format!("http://{addr}"))
                .with("CAMUNDA_AUTH_STRATEGY", "NONE")
                .with("CAMUNDA_FALCON", "false"),
        )
        .expect("client builds");
        let result = bounded(
            "the unfenced redirected fail",
            client.fail_job("1", Some(models::JobFailRequest::default())),
        )
        .await;
        assert!(
            result.is_err(),
            "the redirect target refuses the connection"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "no retry of an unknown outcome"
        );
    }

    /// A POST answered 303 may have been applied; the 429 / 503 is the follow-up GET's. The
    /// command counts as sent, so no automatic command follows, and an unfenced fail / throw
    /// is not resent.
    #[tokio::test]
    async fn a_not_applied_status_after_a_redirect_counts_as_sent() {
        use super::super::command_ledger::TerminalCommand;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for status in ["429 Too Many Requests", "503 Service Unavailable"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let posts = Arc::new(AtomicUsize::new(0));
            let counter = posts.clone();
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let counter = counter.clone();
                    tokio::spawn(async move {
                        let mut tmp = [0u8; 4096];
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        let head = if tmp[..n].starts_with(b"POST") {
                            counter.fetch_add(1, Ordering::SeqCst);
                            "303 See Other\r\nLocation: /v2/result".to_string()
                        } else {
                            status.to_string()
                        };
                        let response = format!(
                            "HTTP/1.1 {head}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(response.as_bytes()).await;
                    });
                }
            });
            let client = CamundaClient::new(
                super::super::client::CamundaOptions::new()
                    .with("CAMUNDA_REST_ADDRESS", format!("http://{addr}"))
                    .with("CAMUNDA_AUTH_STRATEGY", "NONE")
                    .with("CAMUNDA_FALCON", "false"),
            )
            .expect("client builds");
            for command in [
                TerminalCommand::Complete,
                TerminalCommand::Fail,
                TerminalCommand::ThrowError,
            ] {
                posts.store(0, Ordering::SeqCst);
                let activation = client.command_ledger().register("1", None);
                let result = bounded(
                    "the redirected command",
                    activation.scope(async {
                        match command {
                            TerminalCommand::Complete => client.complete_job("1", None).await,
                            TerminalCommand::Fail => client.fail_job("1", None).await,
                            TerminalCommand::ThrowError => {
                                let request = models::JobErrorRequest::new("E".into());
                                client.throw_job_error("1", request).await
                            }
                        }
                    }),
                )
                .await;
                assert!(result.is_err(), "{command:?} {status}");
                assert_eq!(
                    activation.finish().0,
                    Some(command),
                    "{command:?} {status}: no automatic command may follow"
                );
                if command != TerminalCommand::Complete {
                    assert_eq!(
                        posts.load(Ordering::SeqCst),
                        1,
                        "{command:?} {status}: an unknown outcome is not resent"
                    );
                }
            }
        }
    }

    /// Issue #232: tracking is keyed by job key and lease token. With two overlapping
    /// activations, a command sent from outside any handler scope (a spawned task) marks
    /// only the activation holding its lease token; a stale token marks neither.
    #[tokio::test]
    async fn overlapping_leased_activations_are_matched_by_lease_token() {
        use super::super::command_ledger::TerminalCommand;
        use super::super::contract::SettlePhase;
        let (client, mut rest) = recording_rest_server_with_status(504).await;
        let a = client.command_ledger().register("1", Some("a"));
        let b = client.command_ledger().register("1", Some("b"));
        let fail = |token: &str| models::JobFailRequest {
            job_lease_token: Some(Some(models::JobLeaseToken::assume_exists(token))),
            ..Default::default()
        };
        let spawned = {
            let client = client.clone();
            let request = fail("b");
            tokio::spawn(async move { client.fail_job("1", Some(request)).await })
        };
        assert!(bounded("b's fail", spawned).await.unwrap().is_err());
        assert_eq!(a.terminal_command_sent(), None);
        assert_eq!(
            b.commands(),
            vec![(TerminalCommand::Fail, SettlePhase::Unknown)],
            "an unknown outcome counts as sent"
        );
        // No automatic command (in particular no failJob) follows an unknown outcome.
        assert_eq!(b.finish().0, Some(TerminalCommand::Fail));
        let b = client.command_ledger().register("1", Some("b"));
        let _ = a.scope(client.fail_job("1", Some(fail("stale")))).await;
        assert_eq!(
            a.terminal_command_sent(),
            None,
            "a stale token marks nothing"
        );
        drop((a, b));
        assert!(client.command_ledger().is_empty());
        // A fenced fail is retried after an unknown outcome; every attempt is a failure.
        let lines = drain_lines(&mut rest);
        assert!(!lines.is_empty() && lines.iter().all(|l| l.contains("/jobs/1/failure")));
    }

    /// Issue #228 (Falcon): a handler that sends a terminal command itself gets no
    /// automatic frame; the consumed credit is replenished exactly once and the activation
    /// is unregistered.
    #[tokio::test]
    async fn falcon_skips_the_automatic_frame_and_replenishes_one_credit() {
        let (client, mut rest) = recording_rest_server().await;
        let (worker, mut frames) = falcon_worker().await;
        let handler_client = client.clone();
        let handler: JobHandler = Arc::new(move |job: Job| {
            let client = handler_client.clone();
            Box::pin(async move {
                let _ = client.complete_job(job.key(), None).await;
                JobAction::complete()
            })
        });
        let job = Job {
            inner: fake_activated(),
            clock: client.clock().clone(),
        };
        run_job_falcon(&client, Arc::new(worker), job, handler, falcon_ctx()).await;
        let lines = drain_lines(&mut rest);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("/jobs/1/completion"), "{lines:?}");
        let credit = bounded("the credit frame", frames.recv()).await.unwrap();
        assert_eq!(credit["type"], "jobCredits", "no terminal frame: {credit}");
        assert_eq!(credit["n"], 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), frames.recv())
                .await
                .is_err(),
            "exactly one frame"
        );
        assert!(client.command_ledger().is_empty());
    }

    /// Issue #228: a command for another job does not suppress this job's automatic one.
    #[tokio::test]
    async fn a_command_for_another_job_does_not_skip_the_automatic_one() {
        let (client, mut rest) = recording_rest_server().await;
        let handler_client = client.clone();
        let handler: JobHandler = Arc::new(move |_job: Job| {
            let client = handler_client.clone();
            Box::pin(async move {
                let _ = client.fail_job("99", None).await;
                JobAction::complete()
            })
        });
        let job = Job {
            inner: fake_activated(),
            clock: client.clock().clone(),
        };
        run_job(&client, job, handler, client.config().job_command_retry).await;
        let lines = drain_lines(&mut rest);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains("/jobs/1/completion"), "{lines:?}");
    }

    /// Issue #221: per-worker option, then client config, then environment, then `off`.
    #[test]
    fn job_command_retry_precedence() {
        use super::super::client::CamundaOptions;
        use super::super::config::JobCommandRetryConfig;
        let build = |opts: CamundaOptions| {
            CamundaClient::new(
                opts.with("CAMUNDA_AUTH_STRATEGY", "NONE")
                    .with("CAMUNDA_FALCON", "false"),
            )
            .unwrap()
            .config()
            .job_command_retry
        };
        // Default (no override, environment pinned via an empty override map elsewhere).
        let env = build(
            CamundaOptions::new()
                .with("CAMUNDA_JOB_COMMAND_RETRY_UNFENCED", "within-lease")
                .with("CAMUNDA_JOB_COMMAND_RETRY_LEASE_MARGIN_MS", "500"),
        );
        assert_eq!(
            env.unfenced_fail_and_error,
            UnfencedFailAndError::WithinLease
        );
        assert_eq!(env.lease_margin_ms, 500);
        // Explicit client config beats the environment.
        let explicit = build(
            CamundaOptions::new()
                .with("CAMUNDA_JOB_COMMAND_RETRY_UNFENCED", "within-lease")
                .with_job_command_retry(JobCommandRetryConfig::default()),
        );
        assert_eq!(explicit, JobCommandRetryConfig::default());
        // The worker option beats the client.
        let worker = JobWorkerConfig::new("t")
            .unfenced_fail_and_error(UnfencedFailAndError::Off)
            .effective_job_command_retry(env);
        assert_eq!(worker.unfenced_fail_and_error, UnfencedFailAndError::Off);
        assert_eq!(
            worker.lease_margin_ms, 500,
            "unset worker fields inherit the client"
        );
        let worker = JobWorkerConfig::new("t")
            .lease_margin_ms(10)
            .effective_job_command_retry(JobCommandRetryConfig::default());
        assert_eq!(worker.lease_margin_ms, 10);
        assert_eq!(worker.unfenced_fail_and_error, UnfencedFailAndError::Off);
    }

    /// Issue #218: 429 and 503 mean the command was not applied, so it is retried.
    #[tokio::test]
    async fn a_not_applied_job_command_is_retried() {
        for status in [429, 503] {
            let (client, mut rest) = recording_rest_server_with_status(status).await;
            apply_action(&client, "7", None, JobAction::complete())
                .await
                .expect_err("the completion failed");
            let lines = drain_lines(&mut rest);
            assert_eq!(
                lines.len(),
                client.config().retry.max_attempts as usize,
                "{status}: {lines:?}"
            );
            assert!(
                lines.iter().all(|l| l.contains("/jobs/7/completion")),
                "{lines:?}"
            );
        }
    }

    /// Await `fut`, failing the test rather than hanging if it does not finish in time.
    async fn bounded<T>(what: &str, fut: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), fut)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    /// How the stub gateway answers job commands.
    #[derive(Clone, Copy)]
    enum StubAck {
        /// Ack every job command at once with this status.
        Auto(u16),
        /// Never ack on its own; the test answers through [`FalconStub::send`].
        Hold,
    }

    /// The test side of a stub Falcon gateway.
    struct FalconStub {
        /// Frames the stub received after the subscribe.
        frames: tokio::sync::mpsc::UnboundedReceiver<Value>,
        /// Frames for the stub to send; `{"type": "close"}` closes the socket.
        out: tokio::sync::mpsc::UnboundedSender<Value>,
    }

    impl FalconStub {
        fn send(&self, frame: Value) {
            self.out.send(frame).unwrap();
        }

        /// Ack the command `frame` with `status`.
        fn ack(&self, frame: &Value, status: u16) {
            self.send(serde_json::json!({
                "type": "commandResult",
                "corr": frame["corr"],
                "status": status,
                "body": if status < 300 { Value::Null } else { serde_json::json!("rejected") },
            }));
        }

        /// The next frame of `kind`, skipping others.
        async fn next_of(&mut self, kind: &str) -> Value {
            loop {
                let frame = bounded("a frame", self.frames.recv()).await.unwrap();
                if frame["type"] == kind {
                    return frame;
                }
            }
        }

        /// Whether a frame of `kind` arrives within 200 ms.
        async fn sees_within_200ms(&mut self, kind: &str) -> bool {
            tokio::time::timeout(Duration::from_millis(200), self.next_of(kind))
                .await
                .is_ok()
        }
    }

    /// A Falcon stream worker subscribed to a local stub gateway that acks job commands
    /// with 204, and the frames the stub receives after the subscribe.
    async fn falcon_worker() -> (
        super::super::falcon::FalconStreamWorker,
        tokio::sync::mpsc::UnboundedReceiver<Value>,
    ) {
        let (worker, stub) = falcon_stub(1, StubAck::Auto(204)).await;
        // Keep the stub's sender alive for the socket's life.
        std::mem::forget(stub.out);
        (worker, stub.frames)
    }

    /// A Falcon stream worker subscribed with `credits` to a stub gateway answering job
    /// commands per `ack`.
    async fn falcon_stub(
        credits: i64,
        ack: StubAck,
    ) -> (super::super::falcon::FalconStreamWorker, FalconStub) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/falcon", listener.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else {
                return;
            };
            loop {
                tokio::select! {
                    msg = ws.next() => {
                        let Some(Ok(msg)) = msg else { return };
                        let Ok(text) = msg.into_text() else { continue };
                        let Ok(frame) = serde_json::from_str::<Value>(&text) else { continue };
                        let is_command = matches!(
                            frame["type"].as_str(),
                            Some("completeJob" | "failJob" | "throwError")
                        );
                        if let (true, StubAck::Auto(status)) = (is_command, ack) {
                            let reply = serde_json::json!({
                                "type": "commandResult",
                                "corr": frame["corr"],
                                "status": status,
                            });
                            let _ = ws.send(Message::Text(reply.to_string().into())).await;
                        }
                        let _ = tx.send(frame);
                    }
                    out = out_rx.recv() => {
                        let Some(out) = out else { continue };
                        if out["type"] == "close" {
                            let _ = ws.close(None).await;
                            return;
                        }
                        let _ = ws.send(Message::Text(out.to_string().into())).await;
                    }
                }
            }
        });
        let worker = bounded(
            "the stream to connect",
            super::super::falcon::FalconStreamWorker::subscribe(
                vec![endpoint],
                "t",
                credits,
                None,
                None,
                None,
                super::super::falcon::LinkSettings {
                    random: Arc::new(super::super::random::LiveRandom),
                    bearer: None,
                    tls: super::super::falcon::FalconTls::plain(),
                    policy: Default::default(),
                },
            ),
        )
        .await
        .expect("the stream connects to the stub");
        let subscribe = bounded("the subscribe frame", rx.recv()).await.unwrap();
        assert_eq!(subscribe["type"], "subscribe");
        (
            worker,
            FalconStub {
                frames: rx,
                out: out_tx,
            },
        )
    }

    /// The Falcon command context the tests use: the default retry rule, a 2 s ack timeout.
    fn falcon_ctx() -> FalconCommandCtx {
        FalconCommandCtx {
            retry: JobCommandRetryConfig::default(),
            ack_timeout: Duration::from_secs(2),
        }
    }

    /// Send `action` for job `key` on the stream path, under the test context.
    async fn falcon_apply(
        client: &CamundaClient,
        worker: &super::super::falcon::FalconStreamWorker,
        key: &str,
        action: JobAction,
    ) -> JobCommandOutcome {
        apply_action_falcon(client, worker, key, None, falcon_ctx(), action).await
    }

    /// A pushed job that finishes while the link is REST-only sends its (definitely unsent)
    /// command over REST, not on the dead command stream.
    #[tokio::test]
    async fn rest_only_link_sends_pushed_job_commands_over_rest() {
        let (client, mut rest) = recording_rest_server().await;
        let (worker, _frames) = falcon_worker().await;
        worker.set_rest_only_for_test(true);

        let outcome = falcon_apply(&client, &worker, "77", JobAction::complete()).await;
        assert!(matches!(outcome, JobCommandOutcome::Done), "{outcome:?}");
        let outcome = falcon_apply(&client, &worker, "78", JobAction::fail("boom")).await;
        assert!(matches!(outcome, JobCommandOutcome::Done), "{outcome:?}");

        let (path, _) = bounded("the REST completion", rest.recv()).await.unwrap();
        assert!(path.contains("/jobs/77/completion"), "{path}");
        let (path, _) = bounded("the REST failure", rest.recv()).await.unwrap();
        assert!(path.contains("/jobs/78/failure"), "{path}");
    }

    #[tokio::test]
    async fn stream_path_fails_result_completions() {
        use super::super::job_result::UserTaskResult;
        let (client, _rest) = recording_rest_server().await;
        let (worker, mut frames) = falcon_worker().await;

        let action = JobAction::complete_with_result(UserTaskResult::deny("no"));
        let outcome = falcon_apply(&client, &worker, "42", action).await;
        assert!(matches!(outcome, JobCommandOutcome::Done), "{outcome:?}");

        // The job is failed, never completed (that would approve a denied task); the fail
        // frame names the limitation and the workaround.
        let fail = bounded("the fail frame", frames.recv()).await.unwrap();
        assert_eq!(fail["type"], "failJob");
        assert_eq!(fail["jobKey"], "42");
        assert_eq!(fail["errorMessage"], FALCON_JOB_RESULT_UNSUPPORTED);
        assert!(fail.get("retries").is_none());
        assert!(
            FALCON_JOB_RESULT_UNSUPPORTED.contains("CAMUNDA_FORCE_REST=true"),
            "the message names the workaround"
        );
    }

    #[tokio::test]
    async fn stream_path_sends_plain_completions_as_frames() {
        let (client, _rest) = recording_rest_server().await;
        let (worker, mut frames) = falcon_worker().await;

        falcon_apply(&client, &worker, "1", JobAction::complete()).await;
        falcon_apply(
            &client,
            &worker,
            "2",
            JobAction::complete_with(serde_json::json!({ "ok": true })),
        )
        .await;

        let mut completes = Vec::new();
        while completes.len() < 2 {
            let frame = bounded("the completion frames", frames.recv())
                .await
                .unwrap();
            if frame["type"] == "completeJob" {
                completes.push(frame);
            }
        }
        assert_eq!(completes[0]["jobKey"], "1");
        assert!(completes[0].get("variables").is_none());
        assert_eq!(completes[1]["jobKey"], "2");
        assert_eq!(completes[1]["variables"], serde_json::json!({ "ok": true }));
        // Each command carries its own non-zero correlation id.
        let (c1, c2) = (completes[0]["corr"].as_u64(), completes[1]["corr"].as_u64());
        assert!(c1.is_some_and(|c| c > 0) && c2.is_some_and(|c| c > 0) && c1 != c2);
    }

    /// Issue #254: the job command resolves, and the credit is returned, only once the
    /// gateway acknowledges it.
    #[tokio::test]
    async fn falcon_command_settles_only_on_its_ack() {
        let (client, _rest) = recording_rest_server().await;
        let (worker, mut stub) = falcon_stub(1, StubAck::Hold).await;
        let worker = Arc::new(worker);
        let handler: JobHandler = Arc::new(|_job: Job| Box::pin(async { JobAction::complete() }));
        let job = Job {
            inner: fake_activated(),
            clock: client.clock().clone(),
        };
        let run_client = client.clone();
        let run_worker = worker.clone();
        let run = tokio::spawn(async move {
            run_job_falcon(&run_client, run_worker, job, handler, falcon_ctx()).await;
        });

        let complete = stub.next_of("completeJob").await;
        assert!(
            !stub.sees_within_200ms("jobCredits").await,
            "no credit before the ack"
        );
        assert!(!run.is_finished(), "the job is unsettled before the ack");
        assert_eq!(worker.unacknowledged(), 1);

        stub.ack(&complete, 204);
        bounded("the job to settle", run).await.unwrap();
        let credit = stub.next_of("jobCredits").await;
        assert_eq!(credit["n"], 1);
        assert_eq!(worker.unacknowledged(), 0);
    }

    /// Issue #254: a rejected ack is attributed to its job and follows the retry rule --
    /// a 503 (not applied) falls back to REST (`Map_Frame`), a 404 is not resent.
    #[tokio::test]
    async fn falcon_rejected_ack_follows_the_retry_rule() {
        let (client, mut rest) = recording_rest_server().await;
        let (worker, mut stub) = falcon_stub(2, StubAck::Hold).await;
        let worker = Arc::new(worker);

        let (w, c) = (worker.clone(), client.clone());
        let run = tokio::spawn(async move {
            apply_action_falcon(&c, &w, "5", None, falcon_ctx(), JobAction::complete()).await
        });
        let first = stub.next_of("completeJob").await;
        assert_eq!(first["jobKey"], "5");
        stub.ack(&first, 503);
        let (path, _) = bounded("the REST retry", rest.recv()).await.unwrap();
        assert!(path.contains("/jobs/5/completion"), "{path}");
        let outcome = bounded("the retried command", run).await.unwrap();
        assert!(matches!(outcome, JobCommandOutcome::Done), "{outcome:?}");

        let (w, c) = (worker.clone(), client.clone());
        let run = tokio::spawn(async move {
            apply_action_falcon(&c, &w, "6", None, falcon_ctx(), JobAction::complete()).await
        });
        let cmd = stub.next_of("completeJob").await;
        stub.ack(&cmd, 404);
        let outcome = bounded("the rejected command", run).await.unwrap();
        assert!(
            matches!(
                outcome,
                JobCommandOutcome::Failed(CamundaError::Api { status: 404, .. })
            ),
            "{outcome:?}"
        );
        assert!(
            !stub.sees_within_200ms("completeJob").await,
            "a 404 is not retried"
        );
        assert!(rest.try_recv().is_err(), "nor sent over REST");
    }

    /// Issue #254: a link drop with the ack outstanding is an unknown outcome, never success.
    #[tokio::test]
    async fn falcon_link_drop_with_pending_ack_is_not_success() {
        let (client, _rest) = recording_rest_server().await;
        let (worker, mut stub) = falcon_stub(1, StubAck::Hold).await;
        let worker = Arc::new(worker);

        let (w, c) = (worker.clone(), client.clone());
        let run = tokio::spawn(async move {
            apply_action_falcon(&c, &w, "9", None, falcon_ctx(), JobAction::fail("boom")).await
        });
        stub.next_of("failJob").await;
        stub.send(serde_json::json!({"type": "close"}));
        let outcome = bounded("the dropped command", run).await.unwrap();
        match outcome {
            JobCommandOutcome::Failed(e) | JobCommandOutcome::Exhausted(e) => assert!(
                e.to_string().contains("outcome unknown") || e.to_string().contains("not sent"),
                "{e}"
            ),
            JobCommandOutcome::Done => panic!("a dropped ack must not report success"),
        }
        assert_eq!(worker.unacknowledged(), 0);
    }

    /// `Rest_Resend_Safe`: after a lost link a completion is resent over REST, a BPMN error
    /// never is.
    #[tokio::test]
    async fn falcon_link_loss_resends_only_safe_commands_over_rest() {
        for (action, resent) in [
            (JobAction::complete(), true),
            (JobAction::error("CODE"), false),
        ] {
            let (client, mut rest) = recording_rest_server().await;
            let (worker, mut stub) = falcon_stub(1, StubAck::Hold).await;
            let ctx = FalconCommandCtx {
                ack_timeout: Duration::from_secs(60),
                ..falcon_ctx()
            };
            let run = tokio::spawn(async move {
                apply_action_falcon(&client, &worker, "9", None, ctx, action).await
            });
            stub.next_of(if resent { "completeJob" } else { "throwError" })
                .await;
            stub.send(serde_json::json!({"type": "close"}));
            let outcome = bounded("the dropped command", run).await.unwrap();
            assert_eq!(
                matches!(outcome, JobCommandOutcome::Done),
                resent,
                "{outcome:?}"
            );
            let lines = drain_lines(&mut rest);
            assert_eq!(lines.len(), usize::from(resent), "{lines:?}");
            assert!(lines.iter().all(|l| l.contains("/jobs/9/completion")));
        }
    }

    /// `backpressure.json` / `rpc_gate.json`: backpressure on activations shrinks the
    /// worker's activation limit, which then bounds the next batch and holds the poller;
    /// `Legacy` only observes.
    #[tokio::test]
    async fn activation_backpressure_shrinks_the_worker_limit() {
        use futures_util::FutureExt;
        let slots = WorkerSlots::new(20);
        for _ in 0..50 {
            slots.activation_backpressure();
        }
        let held = slots.reserve_activation();
        assert_eq!(held.count(), 5, "the floor, not the 20 free slots");
        assert!(
            slots.wait_activatable(None).now_or_never().is_none(),
            "15 slots are free, but the limit admits no further activation"
        );
        for _ in 0..ACTIVATION_RECOVERY_WINDOW {
            slots.activation_healthy();
        }
        assert!(slots.wait_activatable(None).now_or_never().is_some());
        assert_eq!(slots.reserve_activation().count(), 5, "one step of growth");
        drop(held);

        let legacy = WorkerSlots::with_profile(20, BackpressureProfile::Legacy);
        legacy.activation_backpressure();
        assert_eq!(legacy.reserve_activation().count(), 20);
    }

    /// `Should_Repoll`: the default batch is a quarter of the capacity.
    #[tokio::test]
    async fn the_default_repoll_threshold_is_the_kernels() {
        use futures_util::FutureExt;
        let slots = WorkerSlots::new(20);
        let mut held = slots.reserve_activation();
        held.truncate(16);
        assert!(slots.wait_activatable(None).now_or_never().is_none());
        assert!(slots.wait_activatable(Some(4)).now_or_never().is_some());
        held.truncate(15);
        assert!(slots.wait_activatable(None).now_or_never().is_some());
    }

    /// Issue #254: while acks are outstanding the worker holds at most `max-parallel`
    /// jobs, even though the gateway keeps pushing.
    #[tokio::test]
    async fn falcon_worker_bounds_jobs_while_acks_are_outstanding() {
        let (client, _rest) = recording_rest_server().await;
        let (worker, mut stub) = falcon_stub(2, StubAck::Hold).await;
        let worker = Arc::new(worker);
        // An over-eager gateway pushes more jobs than the credit window.
        for key in 1..=5 {
            let mut job = serde_json::to_value(fake_activated()).unwrap();
            job["jobKey"] = serde_json::json!(key.to_string());
            stub.send(serde_json::json!({"type": "job", "job": job}));
        }
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = started.clone();
        let handler: JobHandler = Arc::new(move |_job: Job| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { JobAction::complete() })
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (c, w, s) = (client.clone(), worker.clone(), stop.clone());
        let dispatch = tokio::spawn(async move {
            run_falcon_dispatch(&c, w, handler, 2, falcon_ctx(), &s).await;
        });

        let a = stub.next_of("completeJob").await;
        let b = stub.next_of("completeJob").await;
        assert!(
            !stub.sees_within_200ms("completeJob").await,
            "no third job while two acks are outstanding"
        );
        assert_eq!(started.load(Ordering::SeqCst), 2);
        assert_eq!(worker.unacknowledged(), 2);

        stub.ack(&a, 204);
        let c3 = stub.next_of("completeJob").await;
        assert_eq!(started.load(Ordering::SeqCst), 3);
        stub.ack(&b, 204);
        stub.ack(&c3, 204);
        stop.store(true, Ordering::SeqCst);
        bounded("the dispatch loop to stop", dispatch)
            .await
            .unwrap();
    }

    /// Issue #378: a delivery without a usable jobKey is skipped without running the
    /// handler, and its credit is returned so later deliveries still flow.
    #[tokio::test]
    async fn falcon_dispatch_returns_credit_of_skipped_malformed_jobs() {
        let (client, _rest) = recording_rest_server().await;
        let (worker, mut stub) = falcon_stub(1, StubAck::Auto(204)).await;
        let worker = Arc::new(worker);
        for key in ["", "  ", "7"] {
            let mut job = serde_json::to_value(fake_activated()).unwrap();
            job["jobKey"] = serde_json::json!(key);
            stub.send(serde_json::json!({"type": "job", "job": job}));
        }
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let rec = seen.clone();
        let handler: JobHandler = Arc::new(move |job: Job| {
            rec.lock().unwrap().push(job.key().to_string());
            Box::pin(async { JobAction::complete() })
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (c, w, s) = (client.clone(), worker.clone(), stop.clone());
        let dispatch = tokio::spawn(async move {
            run_falcon_dispatch(&c, w, handler, 1, falcon_ctx(), &s).await;
        });
        let done = stub.next_of("completeJob").await;
        assert_eq!(done["jobKey"], "7");
        assert_eq!(*seen.lock().unwrap(), vec!["7".to_string()]);
        stop.store(true, Ordering::SeqCst);
        bounded("the dispatch loop to stop", dispatch)
            .await
            .unwrap();
        assert_eq!(worker.subscribe_credits(), 1, "every credit returned");
    }

    /// Issue #254: a healthy connection that never acks is an unknown outcome after the
    /// ack timeout -- never success, no retry with unfenced retries off -- the pending entry
    /// is cleared, the job's credit is returned, and a late ack touches nothing.
    #[tokio::test]
    async fn falcon_ack_timeout_on_a_healthy_link_is_unknown_and_settles() {
        let (client, _rest) = recording_rest_server().await;
        let (worker, mut stub) = falcon_stub(1, StubAck::Hold).await;
        let worker = Arc::new(worker);
        let ctx = FalconCommandCtx {
            retry: JobCommandRetryConfig {
                unfenced_fail_and_error: UnfencedFailAndError::Off,
                ..JobCommandRetryConfig::default()
            },
            ack_timeout: Duration::from_millis(200),
        };

        // The command outcome itself.
        let (w, c) = (worker.clone(), client.clone());
        let run = tokio::spawn(async move {
            apply_action_falcon(&c, &w, "11", None, ctx, JobAction::fail("boom")).await
        });
        let held = stub.next_of("failJob").await;
        let outcome = bounded("the timed-out command", run).await.unwrap();
        match outcome {
            JobCommandOutcome::Failed(e) | JobCommandOutcome::Exhausted(e) => {
                assert!(e.to_string().contains("outcome unknown"), "{e}")
            }
            JobCommandOutcome::Done => panic!("an unacknowledged command must not succeed"),
        }
        assert!(
            !stub.sees_within_200ms("failJob").await,
            "no retry with unfenced retries off"
        );
        assert_eq!(worker.unacknowledged(), 0, "the pending entry is cleared");

        // The whole job: the slot's credit is returned once the outcome is unknown.
        let handler: JobHandler = Arc::new(|_job: Job| Box::pin(async { JobAction::fail("x") }));
        let job = Job {
            inner: fake_activated(),
            clock: client.clock().clone(),
        };
        let (w, c) = (worker.clone(), client.clone());
        let run = tokio::spawn(async move { run_job_falcon(&c, w, job, handler, ctx).await });
        stub.next_of("failJob").await;
        bounded("the job to settle", run).await.unwrap();
        assert_eq!(stub.next_of("jobCredits").await["n"], 1);
        assert_eq!(worker.unacknowledged(), 0);

        // A late ack for the timed-out command does not settle a newer one.
        let (w, c) = (worker.clone(), client.clone());
        let run = tokio::spawn(async move {
            apply_action_falcon(&c, &w, "12", None, falcon_ctx(), JobAction::complete()).await
        });
        let fresh = stub.next_of("completeJob").await;
        stub.ack(&held, 204);
        assert!(
            !stub.sees_within_200ms("jobCredits").await && !run.is_finished(),
            "a late ack is isolated from other commands"
        );
        stub.ack(&fresh, 204);
        let outcome = bounded("the fresh command", run).await.unwrap();
        assert!(matches!(outcome, JobCommandOutcome::Done), "{outcome:?}");
    }

    /// Issue #254: cancelling an ack wait (an aborted worker task) clears its pending entry.
    #[tokio::test]
    async fn falcon_cancelled_ack_wait_clears_its_pending_entry() {
        let (client, _rest) = recording_rest_server().await;
        let (worker, mut stub) = falcon_stub(1, StubAck::Hold).await;
        let worker = Arc::new(worker);
        let (w, c) = (worker.clone(), client.clone());
        let run = tokio::spawn(async move {
            apply_action_falcon(&c, &w, "13", None, falcon_ctx(), JobAction::complete()).await
        });
        stub.next_of("completeJob").await;
        assert_eq!(worker.unacknowledged(), 1);
        run.abort();
        let _ = run.await;
        assert_eq!(worker.unacknowledged(), 0);
    }

    /// Issue #254: a panicking handler (or an aborted job task) still settles its delivery
    /// credit, so later resubscribes keep the full window.
    #[tokio::test]
    async fn falcon_panicking_or_aborted_job_returns_its_credit() {
        let (client, _rest) = recording_rest_server().await;
        let (worker, stub) = falcon_stub(2, StubAck::Hold).await;
        let worker = Arc::new(worker);
        for key in 1..=2 {
            let mut job = serde_json::to_value(fake_activated()).unwrap();
            job["jobKey"] = serde_json::json!(key.to_string());
            stub.send(serde_json::json!({"type": "job", "job": job}));
        }
        bounded("the jobs to buffer", async {
            while worker.subscribe_credits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let job = || Job {
            inner: fake_activated(),
            clock: client.clock().clone(),
        };
        let panics: JobHandler = Arc::new(|_job: Job| Box::pin(async { panic!("handler boom") }));
        let (w, c, j) = (worker.clone(), client.clone(), job());
        let run = tokio::spawn(async move { run_job_falcon(&c, w, j, panics, falcon_ctx()).await });
        assert!(run.await.unwrap_err().is_panic());
        assert_eq!(worker.subscribe_credits(), 1, "panic returned its credit");
        // The handler signals once it runs, so the abort lands after the settle guard exists
        // (aborting before the first poll would drop the task without ever running it).
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
        let hangs: JobHandler = Arc::new(move |_job: Job| {
            if let Some(tx) = started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            Box::pin(std::future::pending::<JobAction>())
        });
        let (w, c, j) = (worker.clone(), client.clone(), job());
        let run = tokio::spawn(async move { run_job_falcon(&c, w, j, hangs, falcon_ctx()).await });
        bounded("the hanging handler to start", started_rx)
            .await
            .unwrap();
        run.abort();
        let _ = run.await;
        assert_eq!(worker.subscribe_credits(), 2, "abort returned its credit");
    }

    /// Issue #254: deliveries not yet settled (buffered or running) hold their credit, so a
    /// reconnect's subscribe re-grants only the rest of the window, not the full window.
    #[tokio::test]
    async fn falcon_resubscribe_grants_only_unheld_credits() {
        let (worker, stub) = falcon_stub(3, StubAck::Hold).await;
        assert_eq!(worker.subscribe_credits(), 3);
        for key in 1..=2 {
            let mut job = serde_json::to_value(fake_activated()).unwrap();
            job["jobKey"] = serde_json::json!(key.to_string());
            stub.send(serde_json::json!({"type": "job", "job": job}));
        }
        bounded("the jobs to buffer", async {
            while worker.subscribe_credits() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        // Buffered jobs (not yet taken) still count; settling returns their credit.
        worker.replenish(1);
        assert_eq!(worker.subscribe_credits(), 2);
        // An over-eager gateway can push past the window; never grant a negative credit.
        for _ in 0..5 {
            let job = serde_json::to_value(fake_activated()).unwrap();
            stub.send(serde_json::json!({"type": "job", "job": job}));
        }
        bounded("the overflow to buffer", async {
            while worker.subscribe_credits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    /// A REST reservation racing a reconnect is declined: once the link is connected the
    /// subscribe snapshot already gave the gateway the window, so REST must not hold it.
    #[tokio::test]
    async fn falcon_rest_credit_hold_declined_once_reconnected() {
        let (worker, _stub) = falcon_stub(3, StubAck::Hold).await;
        worker.set_rest_only_for_test(true);
        let hold = worker.try_hold_credits(2).expect("REST-only reserves");
        assert_eq!(worker.subscribe_credits(), 1);
        drop(hold);
        // The reconnect cleared REST-only: decline and reserve nothing.
        worker.set_rest_only_for_test(false);
        assert!(worker.try_hold_credits(2).is_none());
        assert_eq!(worker.subscribe_credits(), 3, "nothing reserved");
    }

    /// A REST reservation never exceeds the credits still free: a delivery buffered by a
    /// brief reconnect holds a credit without a worker slot.
    #[tokio::test]
    async fn falcon_rest_credit_hold_is_bounded_by_free_credits() {
        let (worker, _stub) = falcon_stub(3, StubAck::Hold).await;
        worker.set_rest_only_for_test(true);
        let held = worker.hold_credits(2);
        let hold = worker.try_hold_credits(3).expect("REST-only reserves");
        assert_eq!(hold.count(), 1, "clamped to the one free credit");
        let none = worker.try_hold_credits(3).expect("REST-only reserves");
        assert_eq!(none.count(), 0, "nothing left to reserve");
        assert_eq!(worker.subscribe_credits(), 0);
        drop((held, hold, none));
        assert_eq!(worker.subscribe_credits(), 3);
    }

    /// A delivery buffered while a re-probe was briefly connected, and stranded by a
    /// second give-up the REST loop never observed, is run by the REST loop.
    #[tokio::test]
    async fn rest_loop_runs_deliveries_stranded_by_a_brief_reconnect() {
        let client = client_serving_activations(vec![r#"{"jobs":[]}"#.to_string(); 64]).await;
        let (worker, stub) = falcon_stub(2, StubAck::Auto(204)).await;
        let worker = Arc::new(worker);
        // Buffer a pushed job while connected, then give up before dispatch sees it.
        let mut job = serde_json::to_value(fake_activated()).unwrap();
        job["jobKey"] = serde_json::json!("stranded-1");
        stub.send(serde_json::json!({"type": "job", "job": job}));
        bounded("the job to buffer", async {
            while worker.subscribe_credits() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        worker.set_rest_only_for_test(true);

        let (ran_tx, mut ran) = tokio::sync::mpsc::unbounded_channel();
        let handler: JobHandler = Arc::new(move |job: Job| {
            let ran_tx = ran_tx.clone();
            Box::pin(async move {
                let _ = ran_tx.send(job.key().to_string());
                JobAction::complete()
            })
        });
        let jw = Arc::new(JobWorker::new(
            client,
            JobWorkerConfig::new("t").max_jobs_to_activate(2),
        ));
        let run = {
            let (jw, w) = (jw.clone(), worker.clone());
            tokio::spawn(async move {
                let slots = WorkerSlots::new(2);
                let mut tasks = tokio::task::JoinSet::new();
                let _ = jw
                    .rest_poll_loop(handler, Some(&w), &slots, &mut tasks)
                    .await;
                JobWorker::drain_all(&mut tasks).await;
            })
        };
        let key = bounded("the stranded delivery to run", ran.recv())
            .await
            .unwrap();
        assert_eq!(key, "stranded-1");
        jw.stop.store(true, Ordering::SeqCst);
        bounded("the worker to stop", run).await.unwrap();
    }

    /// REST-only mode shares the delivery window: credits held for REST activations are
    /// not re-granted by a resubscribe, and dropping the hold returns them.
    #[tokio::test]
    async fn falcon_rest_credit_hold_shares_the_window() {
        let (worker, _stub) = falcon_stub(3, StubAck::Hold).await;
        let mut hold = worker.hold_credits(2);
        assert_eq!(worker.subscribe_credits(), 1);
        let one = hold.split_one();
        drop(hold);
        assert_eq!(worker.subscribe_credits(), 2, "unused credits returned");
        drop(one);
        assert_eq!(worker.subscribe_credits(), 3, "the job's credit returned");
    }

    /// On reconnect, push dispatch resumes at once: a REST job still running from REST-only
    /// mode keeps its slot but does not hold pushed jobs back from their handlers.
    #[tokio::test]
    async fn falcon_reconnect_dispatches_pushed_jobs_while_rest_jobs_run() {
        let rest_job =
            serde_json::to_string(&models::JobActivationResult::new(vec![fake_activated()]))
                .unwrap();
        let client = client_serving_activations(vec![rest_job, r#"{"jobs":[]}"#.to_string()]).await;
        let (worker, stub) = falcon_stub(2, StubAck::Auto(204)).await;
        let worker = Arc::new(worker);
        worker.set_rest_only_for_test(true);

        let (rest_started_tx, mut rest_started) = tokio::sync::mpsc::unbounded_channel();
        let (pushed_tx, mut pushed) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let gate = release.clone();
        let handler: JobHandler = Arc::new(move |job: Job| {
            let key = job.key().to_string();
            let (rest_started_tx, pushed_tx, gate) =
                (rest_started_tx.clone(), pushed_tx.clone(), gate.clone());
            Box::pin(async move {
                if key == "push-1" {
                    let _ = pushed_tx.send(());
                } else {
                    let _ = rest_started_tx.send(());
                    gate.notified().await;
                }
                JobAction::complete()
            })
        });
        let jw = Arc::new(JobWorker::new(
            client,
            JobWorkerConfig::new("t").max_jobs_to_activate(2),
        ));
        let run = {
            let (jw, w) = (jw.clone(), worker.clone());
            tokio::spawn(async move {
                let _ = jw.run_falcon_with_rest_fallback(w, handler).await;
            })
        };

        bounded("the REST job to start", rest_started.recv())
            .await
            .unwrap();
        // The link reconnects and the gateway pushes a job.
        worker.set_rest_only_for_test(false);
        let mut job = serde_json::to_value(fake_activated()).unwrap();
        job["jobKey"] = serde_json::json!("push-1");
        stub.send(serde_json::json!({"type": "job", "job": job}));
        bounded(
            "the pushed job to reach its handler while the REST job runs",
            pushed.recv(),
        )
        .await
        .unwrap();

        jw.stop.store(true, Ordering::SeqCst);
        release.notify_waiters();
        bounded("the worker to stop", run).await.unwrap();
    }

    /// A reconnect during the REST loop's empty-poll wait hands over at once: a pushed job
    /// reaches its handler long before a (here one-minute) poll interval elapses.
    #[tokio::test]
    async fn falcon_reconnect_cuts_the_rest_empty_poll_wait_short() {
        let client = client_serving_activations(vec![r#"{"jobs":[]}"#.to_string()]).await;
        let (worker, stub) = falcon_stub(2, StubAck::Auto(204)).await;
        let worker = Arc::new(worker);
        worker.set_rest_only_for_test(true);

        let (pushed_tx, mut pushed) = tokio::sync::mpsc::unbounded_channel();
        let handler: JobHandler = Arc::new(move |_job: Job| {
            let pushed_tx = pushed_tx.clone();
            Box::pin(async move {
                let _ = pushed_tx.send(());
                JobAction::complete()
            })
        });
        let mut config = JobWorkerConfig::new("t").max_jobs_to_activate(2);
        config.poll_interval_ms = 60_000;
        let jw = Arc::new(JobWorker::new(client, config));
        let run = {
            let (jw, w) = (jw.clone(), worker.clone());
            tokio::spawn(async move {
                let _ = jw.run_falcon_with_rest_fallback(w, handler).await;
            })
        };

        // Let the REST loop poll (empty) and park in its pacing wait.
        #[allow(clippy::disallowed_methods)] // a test pause, not worker cadence
        tokio::time::sleep(Duration::from_millis(200)).await;
        worker.set_rest_only_for_test(false);
        let mut job = serde_json::to_value(fake_activated()).unwrap();
        job["jobKey"] = serde_json::json!("push-1");
        stub.send(serde_json::json!({"type": "job", "job": job}));
        bounded("the pushed job to reach its handler", pushed.recv())
            .await
            .unwrap();

        jw.stop.store(true, Ordering::SeqCst);
        bounded("the worker to stop", run).await.unwrap();
    }

    /// A reconnect while the REST loop waits for its backpressure admission permit hands
    /// over to push dispatch: the wait (before anything is sent) is abandoned on the
    /// injected clock's reconnect check, without the permit being granted or a request
    /// going out, and the slots and credits it held are released.
    #[tokio::test]
    async fn falcon_reconnect_abandons_a_backpressured_rest_admission_wait() {
        let clock = Arc::new(super::super::clock::RecordingClock::default());
        let (client, served) = client_serving_activations_with(
            vec![r#"{"jobs":[]}"#.to_string()],
            Some(clock.clone()),
        )
        .await;
        // Saturate the gate so the REST activation blocks on admission.
        let bp = client.test_backpressure().clone();
        bp.test_force_cap(1);
        let held = bp.acquire_guard_without_backoff().await.unwrap();

        let (worker, _stub) = falcon_stub(2, StubAck::Auto(204)).await;
        worker.set_rest_only_for_test(true);
        let handler: JobHandler = Arc::new(|_job: Job| Box::pin(async { JobAction::complete() }));
        let jw = JobWorker::new(client, JobWorkerConfig::new("t").max_jobs_to_activate(2));
        let slots = WorkerSlots::new(2);
        let mut tasks = tokio::task::JoinSet::new();

        let checks = || {
            clock
                .sleeps()
                .iter()
                .filter(|d| **d == RECONNECT_CHECK_INTERVAL)
                .count()
        };
        let looped = jw.rest_poll_loop(handler, Some(&worker), &slots, &mut tasks);
        tokio::pin!(looped);
        // Run the loop until it is parked on admission, polling for reconnect.
        bounded("the REST loop to park on admission", async {
            loop {
                tokio::select! {
                    biased;
                    _ = &mut looped => panic!("the REST loop returned while still REST-only"),
                    () = tokio::task::yield_now() => {}
                }
                if checks() >= 2 {
                    break;
                }
            }
        })
        .await;
        let parked = checks();

        worker.set_rest_only_for_test(false);
        bounded("the REST loop to hand over to push dispatch", &mut looped)
            .await
            .expect("the handover is not an error");
        assert!(
            checks() <= parked + 2,
            "the handover took more than a couple of reconnect checks"
        );
        assert_eq!(
            served.load(Ordering::SeqCst),
            0,
            "no activation may be sent"
        );
        assert_eq!(
            slots.reserve_batch(2).count(),
            2,
            "the reserved slots were released"
        );
        assert_eq!(
            worker.subscribe_credits(),
            2,
            "the credit hold was released"
        );
        drop(held);
    }

    /// Buffered pushed jobs are taken on handover with their credit held until dropped,
    /// leaving nothing unread for a later re-probe.
    #[tokio::test]
    async fn falcon_take_buffered_drains_the_queue_and_holds_credits() {
        let (worker, stub) = falcon_stub(2, StubAck::Hold).await;
        for key in 1..=2 {
            let mut job = serde_json::to_value(fake_activated()).unwrap();
            job["jobKey"] = serde_json::json!(key.to_string());
            stub.send(serde_json::json!({"type": "job", "job": job}));
        }
        bounded("the jobs to buffer", async {
            while worker.subscribe_credits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let taken = worker.take_buffered();
        assert_eq!(taken.len(), 2);
        assert_eq!(worker.subscribe_credits(), 0, "held while running");
        assert!(worker.take_buffered().is_empty(), "queue drained");
        drop(taken);
        assert_eq!(worker.subscribe_credits(), 2);
    }

    /// Build an activation-response body whose single job carries one variable nested
    /// `depth` levels deep, as the JSON the server would send.
    fn activation_body_with_nesting(depth: usize) -> String {
        let mut nested = Value::from(0);
        for _ in 0..depth {
            nested = Value::Array(vec![nested]);
        }
        let mut body =
            serde_json::to_value(models::JobActivationResult::new(vec![fake_activated()]))
                .expect("the fake activation result serializes");
        body["jobs"][0]["variables"] = serde_json::json!({ "payload": nested });
        serde_json::to_string(&body).expect("the response body serializes")
    }

    /// Serve `body` as the response to one activation request, and return a client pointed
    /// at it. The nesting tests go through `CamundaClient::activate_jobs` rather than
    /// calling `serde_json::from_str` themselves, so what they exercise is the production
    /// parse — the one a future change to the reader (an `unbounded_depth` builder, a
    /// hand-rolled parse) would actually affect. A test that parsed the payload itself
    /// would keep passing through exactly that change.
    async fn client_serving_activation(body: String) -> CamundaClient {
        client_serving_activations(vec![body]).await
    }

    /// As [`client_serving_activation`], answering the n-th request with `bodies[n]` (the
    /// last one repeating).
    async fn client_serving_activations(bodies: Vec<String>) -> CamundaClient {
        client_serving_activations_with(bodies, None).await.0
    }

    /// [`client_serving_activations`] with an optional injected clock, also returning the
    /// number of requests the server has accepted.
    async fn client_serving_activations_with(
        bodies: Vec<String>,
        clock: Option<Arc<dyn Clock>>,
    ) -> (CamundaClient, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted = served.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let n = served.fetch_add(1, Ordering::SeqCst);
                let body = bodies[n.min(bodies.len() - 1)].clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    let header_end = loop {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break pos + 4;
                                }
                            }
                        }
                    };
                    let content_len = String::from_utf8_lossy(&buf[..header_end])
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });

        let mut options = crate::CamundaOptions::new()
            .with("CAMUNDA_REST_ADDRESS", format!("http://{addr}"))
            // Pinned, as `recording_rest_server` does: configuration merges these
            // overrides with the process environment, so exported `CAMUNDA_*` OAuth
            // settings on a developer's machine would otherwise send these tests to a
            // real token endpoint and fail them before the local response is ever
            // parsed.
            .with("CAMUNDA_AUTH_STRATEGY", "NONE")
            .with("CAMUNDA_FALCON", "false");
        if let Some(clock) = clock {
            options = options.with_clock(clock);
        }
        let client =
            CamundaClient::new(options).expect("client should build from an address alone");
        (client, accepted)
    }

    /// The README and the `Job::variables` rustdoc state that variable nesting depth is
    /// bounded at `serde_json`'s default 128 levels by the activation-response parse, and
    /// that this is what keeps a hostile payload from recursing without bound. The bound is
    /// inherited rather than chosen, so nothing in this repo pinned it: a later switch to a
    /// reader configured with `unbounded_depth`, or a hand-rolled parse, would remove it
    /// silently and leave the documentation claiming a guarantee that no longer holds.
    /// These two cases make the documented position an asserted one.
    #[tokio::test]
    async fn variable_nesting_is_bounded_by_the_activation_response_parse() {
        // Past the limit: the parse must fail cleanly as a deserialization error rather
        // than exhausting the stack.
        let client = client_serving_activation(activation_body_with_nesting(200)).await;
        let err = client
            .activate_jobs(models::JobActivationRequest::new(
                "test-type".to_string(),
                1_000,
                1,
            ))
            .await
            .expect_err("a 200-level nested variable payload must be rejected");

        assert!(
            err.to_string().contains("recursion limit exceeded"),
            "expected a recursion-limit error, got: {err}"
        );
    }

    /// The other side of the same bound: it must sit well clear of payloads a legitimate
    /// process produces, so the limit is a guard rather than a functional ceiling.
    #[tokio::test]
    async fn ordinary_variable_nesting_is_accepted() {
        let client = client_serving_activation(activation_body_with_nesting(32)).await;
        let result = client
            .activate_jobs(models::JobActivationRequest::new(
                "test-type".to_string(),
                1_000,
                1,
            ))
            .await
            .expect("a 32-level nested variable payload is ordinary and must parse");

        assert_eq!(result.jobs.len(), 1);
        assert!(result.jobs[0].variables.contains_key("payload"));
    }

    #[test]
    fn value_to_map_handles_objects_and_null() {
        assert!(value_to_map(Value::Null).is_none());
        let map = value_to_map(serde_json::json!({ "k": 1 })).unwrap();
        assert_eq!(map.get("k"), Some(&serde_json::json!(1)));
        // Non-object payloads are dropped (the engine requires an object).
        assert!(value_to_map(serde_json::json!(42)).is_none());
    }

    #[test]
    fn with_lease_defaults_off_and_builder_sets_it() {
        assert!(!JobWorkerConfig::new("t").with_lease);
        assert!(JobWorkerConfig::new("t").with_lease(true).with_lease);
        assert!(!JobWorkerConfig::new("t").with_lease(false).with_lease);
    }

    #[test]
    fn activation_request_opts_into_lease_only_when_asked() {
        let client = test_client();
        let unleased = client
            .create_job_worker(JobWorkerConfig::new("t"))
            .build_activation_request(10);
        assert_eq!(unleased.with_lease, None);

        let leased = client
            .create_job_worker(JobWorkerConfig::new("t").with_lease(true))
            .build_activation_request(10);
        assert_eq!(leased.with_lease, Some(Some(true)));
    }

    /// Run a worker with `config` against a recording server and return the `activateJobs`
    /// body it sent. The server answers 400, which stops the worker.
    async fn activation_body_sent_by(config: JobWorkerConfig) -> Value {
        let (client, mut requests) = recording_rest_server_with_statuses(vec![400]).await;
        client
            .create_job_worker(config)
            .run(|_job| async { JobAction::Leave })
            .await
            .expect_err("a 400 activation stops the worker");
        let (request_line, body) = requests.recv().await.expect("an activation request");
        assert!(request_line.contains("/jobs/activation"), "{request_line}");
        body
    }

    #[tokio::test]
    async fn worker_sends_the_configured_tenant_filter() {
        use models::TenantFilterEnum::{Assigned, Provided};
        let config = || JobWorkerConfig::new("t");

        let body = activation_body_sent_by(config()).await;
        assert_eq!(body.get("tenantFilter"), None);
        assert_eq!(body["tenantIds"], serde_json::json!(["<default>"]));

        let body = activation_body_sent_by(config().tenant_filter(Provided)).await;
        assert_eq!(body["tenantFilter"], "PROVIDED");
        assert_eq!(body["tenantIds"], serde_json::json!(["<default>"]));

        // No default tenant is injected: the engine selects the assigned tenants.
        for config in [config(), config().tenant_ids(Vec::<String>::new())] {
            let body = activation_body_sent_by(config.tenant_filter(Assigned)).await;
            assert_eq!(body["tenantFilter"], "ASSIGNED");
            assert_eq!(body.get("tenantIds"), None);
        }

        // Explicit ids are passed through, as `CamundaClient::activate_jobs` does.
        let body =
            activation_body_sent_by(config().tenant_ids(["a"]).tenant_filter(Assigned)).await;
        assert_eq!(body["tenantFilter"], "ASSIGNED");
        assert_eq!(body["tenantIds"], serde_json::json!(["a"]));
    }

    #[test]
    fn falcon_serves_only_the_default_tenant_selection() {
        use models::TenantFilterEnum::{Assigned, Provided};
        let client = test_client();
        let falcon_ok = |config: JobWorkerConfig| {
            client
                .create_job_worker(config.tenant_ids(["<default>"]))
                .falcon_can_serve_tenants()
        };
        assert!(falcon_ok(JobWorkerConfig::new("t")));
        assert!(falcon_ok(JobWorkerConfig::new("t").tenant_filter(Provided)));
        assert!(!falcon_ok(
            JobWorkerConfig::new("t").tenant_filter(Assigned)
        ));
        assert!(!client
            .create_job_worker(JobWorkerConfig::new("t").tenant_filter(Assigned))
            .falcon_can_serve_tenants());
        assert!(!client
            .create_job_worker(JobWorkerConfig::new("t").tenant_ids(["a"]))
            .falcon_can_serve_tenants());
    }

    #[test]
    fn activation_request_asks_only_for_the_free_credits() {
        // The REST poller passes the number of currently-free in-flight credits, not the
        // configured cap, so a partially-busy worker never over-fetches beyond its
        // `max_jobs_to_activate` window. A worker configured for 10 with 7 in flight polls
        // for the 3 free slots.
        let client = test_client();
        let worker = client.create_job_worker(JobWorkerConfig::new("t").max_jobs_to_activate(10));
        assert_eq!(worker.build_activation_request(3).max_jobs_to_activate, 3);
        assert_eq!(worker.build_activation_request(10).max_jobs_to_activate, 10);
    }

    #[tokio::test]
    async fn run_rejects_non_positive_max_jobs_to_activate() {
        // A zero or negative in-flight cap is a misconfiguration: rather than silently
        // running as a one-job worker, the run should fail fast with a clear error.
        let client = test_client();
        for bad in [0, -1] {
            let worker =
                client.create_job_worker(JobWorkerConfig::new("t").max_jobs_to_activate(bad));
            let err = worker
                .run(|_job| async { JobAction::Leave })
                .await
                .expect_err("non-positive max_jobs_to_activate should be rejected");
            assert!(
                err.to_string().contains("max_jobs_to_activate"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn a_configured_activation_threshold_is_clamped() {
        let t = |cap: i32, n: Option<u32>| {
            let mut c = JobWorkerConfig::new("t").max_jobs_to_activate(cap);
            if let Some(n) = n {
                c = c.activation_threshold(n);
            }
            c.effective_activation_threshold()
        };
        assert_eq!(t(32, None), None, "the kernel's Should_Repoll decides");
        assert_eq!(t(10, Some(0)), Some(1));
        assert_eq!(t(10, Some(7)), Some(7));
        assert_eq!(t(10, Some(50)), Some(10));
        assert_eq!(t(5000, Some(5000)), Some(MAX_ACTIVATE_BATCH as u32));
    }

    /// A saturated worker with a backlog must activate near-capacity batches, not one job
    /// per freed credit (https://github.com/camunda/orchestration-cluster-api-rust/issues/212),
    /// while never holding more jobs in flight than `max_jobs_to_activate`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn saturated_worker_activates_near_capacity_batches() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        const CAPACITY: usize = 20;
        const BACKLOG: usize = 400;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let remaining = Arc::new(std::sync::Mutex::new(BACKLOG));
        // (requested, returned) per activation.
        let log = Arc::new(std::sync::Mutex::new(Vec::<(usize, usize)>::new()));
        {
            let remaining = remaining.clone();
            let log = log.clone();
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let remaining = remaining.clone();
                    let log = log.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let header_end = loop {
                            match sock.read(&mut tmp).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => {
                                    buf.extend_from_slice(&tmp[..n]);
                                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        break pos + 4;
                                    }
                                }
                            }
                        };
                        let content_len = String::from_utf8_lossy(&buf[..header_end])
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        while buf.len() < header_end + content_len {
                            match sock.read(&mut tmp).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        }
                        let req: Value = serde_json::from_slice(&buf[header_end..]).unwrap();
                        let requested = req["maxJobsToActivate"].as_u64().unwrap() as usize;
                        let granted = {
                            let mut r = remaining.lock().unwrap();
                            let g = (*r).min(requested);
                            *r -= g;
                            g
                        };
                        log.lock().unwrap().push((requested, granted));
                        let body = serde_json::to_string(&models::JobActivationResult::new(
                            (0..granted).map(|_| fake_activated()).collect(),
                        ))
                        .unwrap();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.flush().await;
                    });
                }
            });
        }

        let client = CamundaClient::new(
            super::super::client::CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", format!("http://{addr}"))
                .with("CAMUNDA_FALCON", "false"),
        )
        .expect("client should build from an address alone");

        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicUsize::new(0));
        // Handlers park until the test hands them a permit, so the test alone decides
        // when (and how many) credits return -- no timer-dependent scheduling.
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let worker = client.create_job_worker(
            JobWorkerConfig::new("test-type").max_jobs_to_activate(CAPACITY as i32),
        );
        let handle = {
            let (in_flight, peak, done, gate) =
                (in_flight.clone(), peak.clone(), done.clone(), gate.clone());
            worker.spawn(move |_job| {
                let (in_flight, peak, done, gate) =
                    (in_flight.clone(), peak.clone(), done.clone(), gate.clone());
                async move {
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    gate.acquire().await.unwrap().forget();
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    done.fetch_add(1, Ordering::SeqCst);
                    JobAction::Leave
                }
            })
        };

        async fn until(what: &str, cond: impl Fn() -> bool) {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !cond() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
        }
        let threshold = CAPACITY / 4; // `Activation_Floor`
        let activations = || log.lock().unwrap().iter().filter(|(_, g)| *g > 0).count();

        // Idle: the first poll asks for the full capacity at once.
        until("saturation", || {
            in_flight.load(Ordering::SeqCst) == CAPACITY
        })
        .await;
        assert_eq!(log.lock().unwrap()[0].0, CAPACITY);
        assert_eq!(activations(), 1);

        // Saturated: freeing threshold-1 credits must not trigger a poll.
        gate.add_permits(threshold - 1);
        until("sub-threshold completions", || {
            done.load(Ordering::SeqCst) == threshold - 1
        })
        .await;
        let early = tokio::time::timeout(Duration::from_millis(300), async {
            while log.lock().unwrap().len() == 1 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(
            early.is_err(),
            "polled with fewer than {threshold} free credits: {:?}",
            log.lock().unwrap()
        );

        // The threshold-th freed credit resumes polling with a threshold-sized batch.
        gate.add_permits(1);
        until("second activation", || log.lock().unwrap().len() >= 2).await;
        assert_eq!(log.lock().unwrap()[1].0, threshold);

        // Drain the rest one credit at a time: the worst case for per-credit polling.
        let mut released = threshold;
        while released < BACKLOG {
            gate.add_permits(1);
            released += 1;
            until("one completion", || done.load(Ordering::SeqCst) >= released).await;
        }
        handle.shutdown().await.unwrap();

        let log = log.lock().unwrap().clone();
        let busy: Vec<_> = log.iter().filter(|(_, got)| *got > 0).collect();
        let jobs: usize = busy.iter().map(|(_, got)| got).sum();
        assert_eq!(jobs, BACKLOG);
        for (requested, _) in &log {
            assert!(
                (threshold..=CAPACITY).contains(requested),
                "every activation must ask for threshold ({threshold})..=capacity: {log:?}"
            );
        }
        // Per-credit polling would need ~BACKLOG - CAPACITY activations.
        assert!(
            busy.len() <= (BACKLOG - CAPACITY) / threshold + 2,
            "too many activations ({}) for {BACKLOG} jobs: {log:?}",
            busy.len()
        );
        assert!(
            peak.load(Ordering::SeqCst) <= CAPACITY,
            "in-flight cap exceeded"
        );
    }

    /// The REST poller must not block on the slowest handler: a job whose handler is
    /// still running may not stall the next `activate_jobs` call, and a graceful shutdown
    /// must still drain that in-flight handler. This exercises `run_rest_poll` end to end
    /// against a controllable activation endpoint (rather than only `build_activation_request`),
    /// so the regression fix cannot silently revert to batch-joining without a failing test.
    #[tokio::test]
    async fn poller_overlaps_slow_handlers_and_shutdown_drains_them() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // A minimal HTTP/1.1 activation endpoint: every request returns exactly one job
        // and pings `act_tx`, so the test can observe how many `activate_jobs` calls the
        // poller issues. Kept dependency-free (no mock-server crate) — it speaks just
        // enough HTTP for reqwest and closes each connection after responding.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = serde_json::to_string(&models::JobActivationResult::new(vec![fake_activated()]))
            .unwrap();
        let (act_tx, mut act_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

        tokio::spawn(async move {
            loop {
                let (mut sock, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let body = body.clone();
                let act_tx = act_tx.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    // Read until the end of the request headers.
                    let header_end = loop {
                        match sock.read(&mut tmp).await {
                            Ok(0) => return,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break pos + 4;
                                }
                            }
                            Err(_) => return,
                        }
                    };
                    // Drain the request body (Content-Length) so reqwest sees a clean
                    // exchange before we close the connection.
                    let content_len = String::from_utf8_lossy(&buf[..header_end])
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        match sock.read(&mut tmp).await {
                            Ok(0) => break,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            Err(_) => break,
                        }
                    }
                    let _ = act_tx.send(());
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });

        // Handlers block until released, so the first dispatched job is still in flight
        // while the poller decides whether to activate again.
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let completed = Arc::new(AtomicUsize::new(0));

        let client = CamundaClient::new(
            super::super::client::CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", format!("http://{addr}"))
                .with("CAMUNDA_FALCON", "false"),
        )
        .expect("client should build from an address alone");

        // Cap the in-flight window at 2 so the poller issues a bounded, deterministic
        // number of activations (one per free credit) before parking.
        let worker =
            client.create_job_worker(JobWorkerConfig::new("test-type").max_jobs_to_activate(2));
        let handle = {
            let completed = completed.clone();
            worker.spawn(move |_job| {
                let mut rx = release_rx.clone();
                let completed = completed.clone();
                async move {
                    while !*rx.borrow_and_update() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                    completed.fetch_add(1, Ordering::SeqCst);
                    JobAction::Leave
                }
            })
        };

        // The poller dispatched the first job (its handler is now blocked) and, crucially,
        // issued a *second* activation without waiting for that handler to finish.
        act_rx.recv().await.expect("first activate_jobs call");
        act_rx.recv().await.expect("second activate_jobs call");
        assert_eq!(
            completed.load(Ordering::SeqCst),
            0,
            "the poller must issue a subsequent activate_jobs before the first handler completes",
        );

        // Stop polling *before* releasing the handlers so no further activation races in,
        // then release the in-flight handlers and confirm graceful shutdown drains them.
        handle.stop();
        release_tx.send(true).unwrap();
        handle.shutdown().await.expect("worker shuts down cleanly");
        assert_eq!(
            completed.load(Ordering::SeqCst),
            2,
            "shutdown must drain both in-flight handlers to completion",
        );
    }

    #[test]
    fn lease_token_is_threaded_into_every_fenced_command() {
        let expected = Some(Some(models::JobLeaseToken::assume_exists("tok")));

        // Complete: a body is built for the token alone, even with no variables.
        let complete = build_completion_request(None, None, Some("tok"));
        assert_eq!(complete.and_then(|r| r.job_lease_token), expected);

        // Fail: the token rides the fail request.
        let fail = build_fail_request("boom".into(), None, None, None, Some("tok"));
        assert_eq!(fail.job_lease_token, expected);

        // Error: the token rides the throw-error request.
        let error = build_error_request("E1".into(), None, None, Some("tok"));
        assert_eq!(error.job_lease_token, expected);
    }

    #[test]
    fn no_lease_token_leaves_commands_unbranded() {
        // No variables and no token => no completion body at all (unchanged behaviour).
        assert!(build_completion_request(None, None, None).is_none());
        assert_eq!(lease_token_field(None), None);
        // Variables but no token => body present, token field empty.
        let complete = build_completion_request(Some(serde_json::json!({ "k": 1 })), None, None);
        assert_eq!(complete.and_then(|r| r.job_lease_token), None);
        // Fail and error unbranded when no lease.
        assert_eq!(
            build_fail_request("boom".into(), None, None, None, None).job_lease_token,
            None
        );
        assert_eq!(
            build_error_request("E1".into(), None, None, None).job_lease_token,
            None
        );
    }

    #[test]
    fn on_ready_builder_stores_callback() {
        let c = JobWorkerConfig::new("t");
        assert!(c.on_ready.is_none());
        let c = c.on_ready(|| {});
        assert!(c.on_ready.is_some());
    }

    #[test]
    fn on_ready_callback_is_invoked() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        let c = JobWorkerConfig::new("t").on_ready(move || {
            hits2.fetch_add(1, Ordering::SeqCst);
        });
        // Invoke the stored callback the way the run loop would.
        (c.on_ready.as_ref().unwrap())();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn debug_omits_callback_body() {
        let c = JobWorkerConfig::new("t").on_ready(|| {});
        let s = format!("{c:?}");
        assert!(s.contains("on_ready"));
        assert!(s.contains("<callback>"));
    }

    /// Seed 42's first draws, from the cross-SDK conformance vector.
    const SEED_42: [f64; 2] = [0.7415648787718233, 0.1599103928769201];

    /// Records each wait, then never returns -- so a worker's startup wait is the only
    /// one it makes, and the test reads it without the worker going on to poll.
    #[derive(Debug, Default)]
    struct ParkingClock {
        inner: super::super::clock::LiveClock,
        waits: std::sync::Mutex<Vec<Duration>>,
    }

    #[async_trait::async_trait]
    impl Clock for ParkingClock {
        fn now(&self) -> tokio::time::Instant {
            self.inner.now()
        }
        fn now_wall(&self) -> std::time::SystemTime {
            self.inner.now_wall()
        }
        async fn sleep(&self, duration: Duration) {
            self.waits.lock().expect("poisoned").push(duration);
            std::future::pending::<()>().await;
        }
    }

    fn seeded_client(
        clock: Arc<dyn Clock>,
        random: Arc<super::super::random::SeededRandom>,
    ) -> super::super::client::CamundaClient {
        super::super::client::CamundaClient::new(
            super::super::client::CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", "http://localhost:8080")
                .with_clock(clock)
                .with_random(random),
        )
        .expect("client should build from an address alone")
    }

    async fn noop(_: Job) -> JobAction {
        JobAction::Complete { variables: None }
    }

    /// The delay is drawn when the worker is started, not when its task first runs: on a
    /// current-thread runtime the spawned task has not run yet, but the draw is gone.
    /// Covers every way to start a worker.
    #[tokio::test]
    async fn startup_delay_is_drawn_when_the_worker_is_started() {
        type Start = fn(JobWorker);
        let starts: [(&str, Start); 3] = [
            ("run", |w| drop(tokio::spawn(w.run(noop)))),
            ("start", |w| drop(w.start(noop))),
            ("spawn", |w| drop(w.spawn(noop))),
        ];
        for (name, start) in starts {
            let random = Arc::new(super::super::random::SeededRandom::new(42));
            let client = seeded_client(Arc::new(ParkingClock::default()), random.clone());
            start(
                client.create_job_worker(JobWorkerConfig::new("t").startup_jitter_max_seconds(10)),
            );
            assert_eq!(
                random.next_f64(),
                SEED_42[1],
                "`{name}` did not take the startup draw before returning"
            );
        }
    }

    /// Workers started in sequence take the sequence's draws in that order, whatever
    /// order their tasks run in. Different maxima tell the two workers' waits apart.
    #[tokio::test]
    async fn workers_started_in_sequence_draw_in_that_order() {
        let clock = Arc::new(ParkingClock::default());
        let client = seeded_client(
            clock.clone(),
            Arc::new(super::super::random::SeededRandom::new(42)),
        );
        let first = client
            .create_job_worker(JobWorkerConfig::new("a").startup_jitter_max_seconds(10))
            .start(noop);
        let second = client
            .create_job_worker(JobWorkerConfig::new("b").startup_jitter_max_seconds(20))
            .start(noop);

        for _ in 0..1_000 {
            if clock.waits.lock().expect("poisoned").len() == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        first.abort();
        second.abort();

        let mut waits = clock.waits.lock().expect("poisoned").clone();
        waits.sort();
        let mut want = vec![
            Duration::from_millis((SEED_42[0] * 10_000.0) as u64),
            Duration::from_millis((SEED_42[1] * 20_000.0) as u64),
        ];
        want.sort();
        assert_eq!(waits, want);
    }

    /// With no startup jitter a worker neither waits nor consumes a draw, so turning the
    /// feature off leaves every other draw where it was.
    #[tokio::test]
    async fn a_worker_without_startup_jitter_draws_nothing() {
        let random = Arc::new(super::super::random::SeededRandom::new(42));
        let client = seeded_client(Arc::new(ParkingClock::default()), random.clone());
        client
            .create_job_worker(JobWorkerConfig::new("t"))
            .start(noop)
            .abort();
        assert_eq!(random.next_f64(), SEED_42[0], "a worker consumed a draw");
    }

    /// Build an activated job. Only the clock wiring is under test, so the field values
    /// are arbitrary.
    fn fake_activated() -> models::ActivatedJobResult {
        fake_activated_with_lease(None)
    }

    /// Build an activated job carrying the given lease token (or none), for exercising the
    /// activation-boundary lease guard.
    fn fake_activated_with_lease(token: Option<&str>) -> models::ActivatedJobResult {
        models::ActivatedJobResult::new(
            "test-type".to_string(),
            models::ProcessDefinitionId::assume_exists("proc".to_string()),
            1,
            models::ElementId::assume_exists("element".to_string()),
            HashMap::new(),
            "worker".to_string(),
            3,
            0,
            HashMap::new(),
            models::TenantId::assume_exists("<default>".to_string()),
            "physical".to_string(),
            models::JobKey::assume_exists("1".to_string()),
            models::ProcessInstanceKey::assume_exists("2".to_string()),
            models::ProcessDefinitionKey::assume_exists("3".to_string()),
            models::ElementInstanceKey::assume_exists("4".to_string()),
            models::JobKindEnum::BpmnElement,
            models::JobListenerEventTypeEnum::Assigning,
            None,
            Vec::new(),
            None,
            None,
            0,
            token.map(models::JobLeaseToken::assume_exists),
        )
    }

    #[test]
    fn enforce_lease_presence_rejects_only_an_unhonored_lease() {
        let leased = [fake_activated_with_lease(Some("tok"))];
        let unleased = [fake_activated_with_lease(None)];

        // Not requested: neither shape is rejected.
        assert!(enforce_lease_presence(false, &unleased).is_ok());
        assert!(enforce_lease_presence(false, &leased).is_ok());
        // Requested and honoured: accepted.
        assert!(enforce_lease_presence(true, &leased).is_ok());
        // Requested but a tokenless job is present: the whole activation is rejected.
        assert!(matches!(
            enforce_lease_presence(true, &unleased),
            Err(CamundaError::LeaseNotHonored { .. })
        ));
        // A single unhonoured job in an otherwise-leased batch still fails.
        let mixed = [
            fake_activated_with_lease(Some("tok")),
            fake_activated_with_lease(None),
        ];
        assert!(enforce_lease_presence(true, &mixed).is_err());
    }

    #[test]
    fn jobs_without_a_job_key_are_never_dispatched() {
        let mut missing = fake_activated();
        *missing.job_key = models::JobKey::default();
        let mut blank = fake_activated();
        *blank.job_key = models::JobKey::assume_exists("  ".to_string());
        assert!(!is_dispatchable(&missing));
        assert!(!is_dispatchable(&blank));
        assert!(is_dispatchable(&fake_activated()));

        // A response body that omitted jobKey decodes to the default and is filtered out.
        let mut value = serde_json::to_value(fake_activated()).unwrap();
        value.as_object_mut().unwrap().remove("jobKey");
        let decoded: models::ActivatedJobResult = serde_json::from_value(value).unwrap();
        let kept = drop_unacknowledgeable_jobs(vec![decoded, fake_activated()]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].job_key.value(), "1");
    }

    /// A handler that waits must be controllable by an injected clock. That only holds if
    /// the job carries the *client's* clock -- handing it `live_clock()` would compile,
    /// pass every other test, and silently leave handlers on real time.
    #[test]
    fn a_job_carries_the_clients_clock() {
        let clock: Arc<dyn Clock> = Arc::new(super::super::clock::RecordingClock::default());
        let client = super::super::client::CamundaClient::new(
            super::super::client::CamundaOptions::new()
                .with("CAMUNDA_REST_ADDRESS", "http://localhost:8080")
                .with_clock(clock.clone()),
        )
        .expect("client should build from an address alone");

        let worker = client.create_job_worker(JobWorkerConfig::new("test-type"));
        let job = worker.wrap_job(fake_activated());

        assert!(
            Arc::ptr_eq(job.clock(), &clock),
            "the job was handed a different clock than the client's"
        );
    }

    /// `wrap_job` is the only place a job's clock is chosen. A second construction site
    /// could wire the REST path and leave Falcon on real time -- the half-injected failure
    /// this contract exists to prevent -- and no behavioural test would catch it, because
    /// the Falcon path needs a live gateway to reach. Guard it structurally instead.
    #[test]
    fn jobs_are_only_ever_built_by_wrap_job() {
        let source = include_str!("job_worker.rs");
        let constructions = count_job_constructions(source);
        assert_eq!(
            constructions, 1,
            "found {constructions} `Job {{ inner: .. }}` construction sites; expected exactly \
             one, inside `wrap_job`. Route the new site through `wrap_job` so every delivery \
             path hands handlers the same clock."
        );
    }

    /// Counts `Job { inner: .. }` struct literals, tolerating any whitespace before the
    /// field. Skips the `struct Job {` definition, which has the same shape. Kept
    /// dependency-free -- the crate has no regex dev-dep.
    fn count_job_constructions(source: &str) -> usize {
        // Production code only: the test module discusses this pattern in prose, and
        // counting itself would make the guard fail on its own documentation. Matching
        // "mod tests" alone tolerates brace and whitespace reformatting; if it ever stops
        // matching, the guard over-counts and fails loudly rather than going quiet.
        let production = source
            .split_once("mod tests")
            .map_or(source, |(before, _)| before);
        production
            .match_indices("Job {")
            .filter(|(i, _)| !production[..*i].ends_with("struct "))
            .filter(|(i, _)| {
                production[i + "Job {".len()..]
                    .trim_start()
                    .starts_with("inner:")
            })
            .count()
    }

    /// The policy's "handler exceptions" baseline case.
    ///
    /// `poller_overlaps_slow_handlers_and_shutdown_drains_them` already covers shutdown
    /// during in-flight jobs. The handler-failure half had nothing: no test anywhere ran a
    /// handler that panicked, or one whose follow-up command the server rejected, or a poll
    /// that failed while a handler was still running. All three paths exist in the worker
    /// with comments explaining deliberate design choices, and none of those choices was
    /// asserted — so each of these tests pins current behaviour rather than changing it.
    mod handler_failures {
        use super::*;
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        /// How the stub should answer.
        #[derive(Clone, Copy)]
        struct StubBehaviour {
            /// Status for `POST /jobs/{key}/completion`. `"204 No Content"` accepts.
            completion_status: &'static str,
            /// Serve this many activations successfully, then answer 500. `None` never
            /// errors. 500 is deliberate: `retry::is_retryable` covers 429/502/503/504, so
            /// a 500 reaches the worker's poll error path on the first attempt instead of
            /// being retried underneath the test.
            activations_before_error: Option<usize>,
            /// With `activations_before_error`, serve jobs again from this activation
            /// number on. `None` keeps failing.
            recover_at: Option<usize>,
            /// Activation numbers that answer 500 regardless of the
            /// `activations_before_error`/`recover_at` window, and — when `Some` — the
            /// *only* failures served: the window fields are ignored. Lets a test script
            /// several failing stretches separated by successes, which the single window
            /// above cannot express.
            fail_activations: Option<&'static [usize]>,
            /// Activation numbers that answer `200 OK` with an empty job list — an idle
            /// gateway with nothing to activate. Distinct from a successful activation
            /// that returns a job: the worker takes the reset-and-release path without
            /// dispatching a handler.
            empty_activations: &'static [usize],
            /// Status line for a failed activation. Most tests use a 500, which the HTTP
            /// retry never resends; a retryable status (e.g. 502) pins that the poll loop
            /// sends activations once and owns the retry cadence itself.
            failure_status: &'static str,
        }

        /// An in-process stand-in for the job endpoints, routing on the request path.
        /// Extends the activation stub `poller_overlaps_slow_handlers_and_shutdown_drains_them`
        /// uses rather than introducing new machinery, as the issue suggested. Each
        /// activation serves exactly one job whose key is the activation number, so a test
        /// can tell which job a handler received and which job a completion is for.
        struct JobStub {
            address: String,
            activations: Arc<AtomicUsize>,
            completions: Arc<AtomicUsize>,
            /// The request line of every per-job follow-up the server received (completion,
            /// failure, error, ...), so a test can say which jobs were *not* touched.
            follow_ups: Arc<std::sync::Mutex<Vec<String>>>,
        }

        impl JobStub {
            async fn start(behaviour: StubBehaviour) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let activations = Arc::new(AtomicUsize::new(0));
                let completions = Arc::new(AtomicUsize::new(0));
                let follow_ups = Arc::new(std::sync::Mutex::new(Vec::new()));
                let (acts, comps, ups) =
                    (activations.clone(), completions.clone(), follow_ups.clone());

                tokio::spawn(async move {
                    loop {
                        let Ok((mut sock, _)) = listener.accept().await else {
                            break;
                        };
                        let (acts, comps, ups) = (acts.clone(), comps.clone(), ups.clone());
                        tokio::spawn(async move {
                            let mut buf = Vec::new();
                            let mut tmp = [0u8; 1024];
                            let header_end = loop {
                                match sock.read(&mut tmp).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => {
                                        buf.extend_from_slice(&tmp[..n]);
                                        if let Some(pos) =
                                            buf.windows(4).position(|w| w == b"\r\n\r\n")
                                        {
                                            break pos + 4;
                                        }
                                    }
                                }
                            };
                            let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                            // Drain the request body so reqwest sees a clean exchange.
                            let content_len = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            while buf.len() < header_end + content_len {
                                match sock.read(&mut tmp).await {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            }

                            let path = head.lines().next().unwrap_or_default().to_string();
                            if !path.contains("/jobs/activation") && path.contains("/jobs/") {
                                ups.lock().unwrap().push(path.clone());
                            }
                            let (status, body) = if path.contains("/jobs/activation") {
                                let n = acts.fetch_add(1, Ordering::SeqCst) + 1;
                                let scripted_failure = behaviour
                                    .fail_activations
                                    .is_some_and(|fails| fails.contains(&n));
                                let window_failure = behaviour.fail_activations.is_none()
                                    && matches!(behaviour.activations_before_error,
                                        Some(limit)
                                            if n > limit
                                                && behaviour.recover_at.is_none_or(|r| n < r));
                                if scripted_failure || window_failure {
                                    (behaviour.failure_status, r#"{"title":"boom"}"#.to_string())
                                } else if behaviour.empty_activations.contains(&n) {
                                    (
                                        "200 OK",
                                        serde_json::to_string(&models::JobActivationResult::new(
                                            vec![],
                                        ))
                                        .unwrap(),
                                    )
                                } else {
                                    (
                                        "200 OK",
                                        serde_json::to_string(&models::JobActivationResult::new(
                                            vec![job_with_key(&n.to_string())],
                                        ))
                                        .unwrap(),
                                    )
                                }
                            } else if path.contains("/completion") {
                                comps.fetch_add(1, Ordering::SeqCst);
                                (behaviour.completion_status, String::new())
                            } else {
                                ("204 No Content", String::new())
                            };

                            let resp = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.flush().await;
                        });
                    }
                });

                JobStub {
                    address: format!("http://{addr}"),
                    activations,
                    completions,
                    follow_ups,
                }
            }

            fn client(&self) -> CamundaClient {
                CamundaClient::new(
                    crate::CamundaOptions::new()
                        .with("CAMUNDA_REST_ADDRESS", self.address.clone())
                        // Pinned, as `recording_rest_server` does: configuration merges
                        // these overrides with the process environment, so exported
                        // `CAMUNDA_*` OAuth settings would otherwise send these tests to a
                        // real token endpoint before they ever reach the stub.
                        .with("CAMUNDA_AUTH_STRATEGY", "NONE")
                        .with("CAMUNDA_FALCON", "false"),
                )
                .expect("client should build from an address alone")
            }

            fn activations(&self) -> usize {
                self.activations.load(Ordering::SeqCst)
            }

            fn completions(&self) -> usize {
                self.completions.load(Ordering::SeqCst)
            }

            /// The request lines of the follow-up commands (completion, failure, error)
            /// addressed to the job with this key.
            fn follow_ups_for(&self, job_key: usize) -> Vec<String> {
                let needle = format!("/jobs/{job_key}/");
                self.follow_ups
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|line| line.contains(&needle))
                    .cloned()
                    .collect()
            }
        }

        /// `fake_activated` always uses job key "1"; these tests need jobs they can tell
        /// apart.
        fn job_with_key(key: &str) -> models::ActivatedJobResult {
            let mut job = fake_activated();
            job.job_key = Box::new(models::JobKey::assume_exists(key.to_string()));
            job
        }

        /// Wait until `condition` holds, failing with `what` rather than hanging the suite if
        /// it never does. Every wait in this module goes through here, and every assertion
        /// waits on something the *stub* observed rather than on a counter the handler bumped
        /// before its follow-up command was sent — a handler finishing and the server seeing
        /// the completion are two different events, and conflating them is a race.
        ///
        /// The poll interval resolves through the injected `Clock` rather than
        /// `tokio::time::sleep`, which `clippy.toml` bans, so no narrow `allow` is needed and
        /// the runtime parks between polls instead of spinning.
        async fn wait_for(clock: &Arc<dyn Clock>, what: &str, condition: impl Fn() -> bool) {
            let result = tokio::time::timeout(Duration::from_secs(10), async {
                while !condition() {
                    clock.sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(result.is_ok(), "timed out waiting for {what}");
        }

        /// A `tracing` writer that appends to a shared buffer.
        struct LogSink(Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for LogSink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        /// Capture WARN and above on the current thread until the guard drops.
        ///
        /// A per-thread subscriber alone is flaky under the parallel test harness. While
        /// it is the only live dispatcher, tracing-core takes a "just one" shortcut: a
        /// callsite first hit on another thread (another test, with no subscriber) caches
        /// `Interest::never` for every thread, so this subscriber never sees that event
        /// (tokio-rs/tracing#3611). Two dispatchers that live for the whole process keep
        /// the shortcut off, so every registration consults every live subscriber.
        fn capture_warnings() -> (
            Arc<std::sync::Mutex<Vec<u8>>>,
            tracing::subscriber::DefaultGuard,
        ) {
            static KEEP_INTEREST_RESOLUTION_GLOBAL: std::sync::LazyLock<[tracing::Dispatch; 2]> =
                std::sync::LazyLock::new(|| {
                    std::array::from_fn(|_| {
                        tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new())
                    })
                });
            std::sync::LazyLock::force(&KEEP_INTEREST_RESOLUTION_GLOBAL);

            let logs = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
            let guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_ansi(false)
                    .with_max_level(tracing::Level::WARN)
                    .with_writer({
                        let logs = logs.clone();
                        move || LogSink(logs.clone())
                    })
                    .finish(),
            );
            (logs, guard)
        }

        /// Await a worker's graceful shutdown under the same bound as [`wait_for`], so a
        /// shutdown that stalls fails the test with a named reason instead of hanging the
        /// suite. `tokio::time::timeout` is an I/O bound, not cadence, so it is not banned.
        async fn shutdown_within(handle: JobWorkerHandle, what: &str) {
            let result = tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
            result.unwrap_or_else(|e| panic!("{what} failed: {e}"));
        }

        /// A panicking handler must not take the worker down with it, and — the part worth
        /// pinning hardest — must not leak its credit. The permit is released by `_permit`
        /// dropping with the panicking task, so a run of panicking handlers has to leave the
        /// poller's window intact.
        ///
        /// Four consecutive handlers panic against a two-credit window, and then the next
        /// two handlers each wait until *both* are running before either returns. That
        /// barrier is what makes the test prove the whole window survived rather than merely
        /// some of it: reaching a completion requires two handlers in flight at once, which
        /// requires two credits. Asserting only that a later job completed would also pass
        /// with one credit permanently leaked, since a single credit can serve every
        /// subsequent job sequentially — a silent halving of the worker's capacity.
        ///
        /// The panic is reported rather than swallowed (what the `JoinSet` is for, per the
        /// comment at the top of `run_rest_poll`), and the panicked job is failed once
        /// (`handler.json`, outcome `raised`), without the panic payload.
        #[tokio::test]
        async fn a_panicking_handler_neither_stops_the_worker_nor_leaks_its_credit() {
            let stub = JobStub::start(StubBehaviour {
                completion_status: "204 No Content",
                activations_before_error: None,
                recover_at: None,
                fail_activations: None,
                empty_activations: &[],
                failure_status: "500 Internal Server Error",
            })
            .await;
            let client = stub.client();

            // Capture warnings so the panic *reporting* is asserted as well as the survival.
            // The default subscriber is per-thread and `#[tokio::test]` runs the worker and
            // its handler tasks on this thread, so the guard sees them all.
            let (logs, _log_guard) = capture_warnings();

            let panicked = Arc::new(AtomicUsize::new(0));
            let completed = Arc::new(AtomicUsize::new(0));
            // Counts handlers that have reached the barrier. It only ever rises, so once two
            // have met, later handlers pass straight through and shutdown cannot deadlock on
            // a straggler waiting for a partner that will never come.
            let (arrived_tx, arrived_rx) = tokio::sync::watch::channel(0usize);
            let arrived_tx = Arc::new(arrived_tx);

            let worker =
                client.create_job_worker(JobWorkerConfig::new("test-type").max_jobs_to_activate(2));
            let handle = {
                let (panicked, completed) = (panicked.clone(), completed.clone());
                let arrived_tx = arrived_tx.clone();
                worker.spawn(move |job| {
                    let (panicked, completed) = (panicked.clone(), completed.clone());
                    let arrived_tx = arrived_tx.clone();
                    let mut arrived_rx = arrived_rx.clone();
                    let key: usize = job.key().parse().expect("the stub numbers its jobs");
                    async move {
                        if key <= 4 {
                            panicked.fetch_add(1, Ordering::SeqCst);
                            panic!("handler panics on job {key}");
                        }
                        // Hold the credit until a second handler is running too. With only
                        // one credit left this never releases, and the wait below fails.
                        arrived_tx.send_modify(|n| *n += 1);
                        while *arrived_rx.borrow_and_update() < 2 {
                            if arrived_rx.changed().await.is_err() {
                                break;
                            }
                        }
                        completed.fetch_add(1, Ordering::SeqCst);
                        JobAction::complete()
                    }
                })
            };

            // Only reachable if the window is still two wide: two handlers had to be in
            // flight simultaneously for either to get past the barrier and complete.
            wait_for(
                client.clock(),
                "four panicking handlers, then two concurrent handlers completing \
                 (a leaked credit would stall here)",
                || panicked.load(Ordering::SeqCst) == 4 && stub.completions() >= 2,
            )
            .await;

            assert!(
                completed.load(Ordering::SeqCst) >= 2,
                "the worker must keep dispatching and completing after a handler panics"
            );

            // And a worker that survived panics still shuts down gracefully.
            handle.stop();
            shutdown_within(
                handle,
                "the worker to shut down cleanly after handler panics",
            )
            .await;

            // `Decide_Handler`: a raised handler gets exactly one automatic `failJob`.
            // Asserted after shutdown so a follow-up still in flight has landed.
            for key in 1..=4 {
                let sent = stub.follow_ups_for(key);
                assert_eq!(sent.len(), 1, "job {key}: {sent:?}");
                assert!(sent[0].contains("/failure"), "job {key}: {sent:?}");
            }

            // The panics are reported, not swallowed: one warning per panicked handler, and
            // each carries the handler's own panic message. (Panic messages here are test
            // strings, so printing the captured log on failure is safe.)
            let captured = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
            assert_eq!(
                captured.matches("job handler task panicked").count(),
                4,
                "each panicked handler must be reported exactly once; captured log:\n{captured}"
            );
            for key in 1..=4 {
                assert!(
                    captured.contains(&format!("handler panics on job {key}")),
                    "the report for job {key} must carry its panic message; captured log:\n{captured}"
                );
            }
        }

        /// When the follow-up command is rejected — the completion call refused by the
        /// server, as happens when the job already timed out and was reactivated elsewhere —
        /// `apply_action` errors, the worker logs a warning and moves on. Nothing asserted
        /// that it survives and keeps polling. A 409 is used because it is not retryable, so
        /// the rejection reaches the worker rather than being retried underneath the test.
        #[tokio::test]
        async fn a_rejected_follow_up_command_does_not_stop_the_worker() {
            let stub = JobStub::start(StubBehaviour {
                completion_status: "409 Conflict",
                activations_before_error: None,
                recover_at: None,
                fail_activations: None,
                empty_activations: &[],
                failure_status: "500 Internal Server Error",
            })
            .await;
            let client = stub.client();
            let handled = Arc::new(AtomicUsize::new(0));

            let worker =
                client.create_job_worker(JobWorkerConfig::new("test-type").max_jobs_to_activate(2));
            let handle = {
                let handled = handled.clone();
                worker.spawn(move |_job| {
                    let handled = handled.clone();
                    async move {
                        handled.fetch_add(1, Ordering::SeqCst);
                        JobAction::complete()
                    }
                })
            };

            // Three rejected completions in a row: the worker keeps going rather than
            // stopping at the first refusal.
            wait_for(client.clock(), "three rejected completion calls", || {
                stub.completions() >= 3
            })
            .await;
            assert!(
                handled.load(Ordering::SeqCst) >= 3,
                "handlers must keep being dispatched after a rejected completion"
            );

            handle.stop();
            shutdown_within(
                handle,
                "the worker to shut down cleanly after rejected completions",
            )
            .await;
        }

        /// Issues #218 / #221: a 504 on a completion is an unknown outcome. The worker
        /// retries the completion up to the attempt limit, never follows it with a
        /// `failJob`, logs one warning per job when the retries run out, and releases the
        /// slot so later jobs are still served.
        #[tokio::test]
        async fn an_unknown_completion_outcome_releases_the_slot_without_failing_the_job() {
            let stub = JobStub::start(StubBehaviour {
                completion_status: "504 Gateway Timeout",
                activations_before_error: None,
                recover_at: None,
                fail_activations: None,
                empty_activations: &[],
                failure_status: "500 Internal Server Error",
            })
            .await;
            let client = stub.client();

            let (logs, _log_guard) = capture_warnings();

            // One slot: serving job 3 requires the slots of jobs 1 and 2 to be released.
            let worker =
                client.create_job_worker(JobWorkerConfig::new("test-type").max_jobs_to_activate(1));
            let handle = worker.spawn(|_job| async { JobAction::complete() });

            let attempts = client.config().retry.max_attempts as usize;
            wait_for(
                client.clock(),
                "three jobs' completions through one slot",
                || stub.completions() >= 3 * attempts,
            )
            .await;
            handle.stop();
            shutdown_within(handle, "the worker to shut down after unknown outcomes").await;

            let follow_ups = stub.follow_ups.lock().unwrap().clone();
            for key in 1..=3 {
                let completion = format!("/jobs/{key}/completion");
                assert_eq!(
                    follow_ups
                        .iter()
                        .filter(|l| l.contains(&completion))
                        .count(),
                    attempts,
                    "job {key} must be completed once per attempt: {follow_ups:?}"
                );
            }
            assert!(
                follow_ups.iter().all(|l| l.contains("/completion")),
                "no failure or error may follow an unknown outcome: {follow_ups:?}"
            );
            let captured = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
            for key in 1..=3 {
                assert_eq!(
                    captured
                        .matches(&format!("job {key}: completeJob outcome unknown after"))
                        .count(),
                    1,
                    "one warning per exhausted job; captured log:\n{captured}"
                );
            }
        }

        /// Issue #200: a poll failure must not end the worker. It backs off and keeps
        /// polling, and dispatches jobs again once the gateway recovers.
        #[tokio::test]
        async fn a_failing_poll_backs_off_and_recovers() {
            let stub = JobStub::start(StubBehaviour {
                completion_status: "204 No Content",
                // Activation 1 succeeds, 2..=4 fail, 5+ succeed again.
                activations_before_error: Some(1),
                recover_at: Some(5),
                fail_activations: None,
                empty_activations: &[],
                failure_status: "500 Internal Server Error",
            })
            .await;
            let client = stub.client();
            let worker = client.create_job_worker(
                JobWorkerConfig::new("test-type")
                    .max_jobs_to_activate(1)
                    .max_poll_backoff_ms(400),
            );
            let handle = worker.spawn(|_job| async { JobAction::complete() });

            wait_for(client.clock(), "jobs after the outage", || {
                stub.completions() >= 2
            })
            .await;
            assert!(stub.activations() >= 5);
            assert!(
                !handle.is_finished(),
                "the worker must survive poll failures"
            );
            shutdown_within(handle, "the worker to shut down after recovering").await;
        }

        /// Configuration errors (here: a rejected request) still end the worker.
        #[test]
        fn only_configuration_errors_are_fatal_to_the_poll_loop() {
            assert!(is_fatal_poll_error(&CamundaError::Config("x".into())));
            assert!(is_fatal_poll_error(&CamundaError::Api {
                status: 400,
                body: None,
            }));
            for status in [401, 429, 500, 503] {
                assert!(!is_fatal_poll_error(&CamundaError::Api {
                    status,
                    body: None,
                }));
            }
            assert!(!is_fatal_poll_error(&CamundaError::Backpressure(
                "x".into()
            )));
        }

        /// The wait after the `streak`-th consecutive transient failure, as the poll loop
        /// computes it: the kernel's poll machine, then the adapter's draw. Returns the
        /// delay and the un-jittered backoff.
        fn poll_failure_backoff(
            base_ms: u64,
            cap_ms: u64,
            poll_interval: Duration,
            streak: u32,
            random: &dyn super::super::super::random::Random,
        ) -> (Duration, u64) {
            let mut p = contract::PollState::new(poll_interval.as_millis() as u64, base_ms, cap_ms);
            let mut o = None;
            for _ in 0..streak.max(1) {
                o = Some(p.step(contract::PollEvent::ActivateError {
                    class: contract::ActivateErrorClass::Transient,
                }));
            }
            let o = o.unwrap();
            (draw_delay(o.min_ms, o.max_ms, random), p.backoff_ms)
        }

        /// A zero base, cap and poll interval must still yield a non-zero delay, or fast
        /// failures hot-loop.
        #[test]
        fn poll_failure_backoff_is_never_zero_for_tiny_caps() {
            let random = super::super::super::random::SeededRandom::new(7);
            for cap in [0u64, 1, 2] {
                for n in 1..=5 {
                    let (delay, _) = poll_failure_backoff(0, cap, Duration::ZERO, n, &random);
                    assert!(
                        delay >= Duration::from_millis(1),
                        "cap {cap} n {n}: {delay:?}"
                    );
                }
            }
        }

        /// Settings beyond the kernel's ranges are clamped (`Positive_Ms`): the cap to
        /// 600 000 ms, and the base to at most the cap.
        #[test]
        fn poll_failure_backoff_clamps_into_the_kernel_ranges() {
            let random = super::super::super::random::SeededRandom::new(7);
            let cap = 1u64 << 33;
            for n in [21u32, 64, 101, 200] {
                let (_, d) = poll_failure_backoff(1, cap, Duration::ZERO, n, &random);
                assert_eq!(d, contract::MAX_DELAY_MS, "n {n}");
            }
            let (_, d) = poll_failure_backoff(5_000, 1_000, Duration::ZERO, 1, &random);
            assert_eq!(d, 1_000);
        }

        /// `activate.error-backoff` with the defaults (base 2000 ms, cap 60000 ms) and the
        /// default 100 ms poll interval: after the n-th consecutive transient failure the
        /// delay lies in `[D - D/2, D]`, `D = min(cap, base * 2^(n-1))` -- one error gives
        /// [1000, 2000] ms, a streak of two [2000, 4000] ms (`poll.json`
        /// `poll:errors-success-empty-polls`, `poll:transient-errors-then-success`).
        #[test]
        fn poll_failure_backoff_follows_the_error_backoff_rule() {
            let random = super::super::super::random::SeededRandom::new(42);
            let p = Duration::from_millis(100);
            let ds: Vec<u64> = (1..=8)
                .map(|n| poll_failure_backoff(2_000, 60_000, p, n, &random).1)
                .collect();
            assert_eq!(
                ds,
                [2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000, 60_000]
            );
            let (mut saw_low, mut saw_high) = (false, false);
            for n in 1..=40 {
                for _ in 0..50 {
                    let (delay, d) = poll_failure_backoff(2_000, 60_000, p, n, &random);
                    let ms = delay.as_millis() as u64;
                    assert!(
                        ms >= d - d / 2 && ms <= d,
                        "{ms} outside [{}, {d}]",
                        d - d / 2
                    );
                    if n == 1 {
                        saw_low |= ms < 1_250;
                        saw_high |= ms > 1_750;
                    }
                }
            }
            assert!(saw_low && saw_high, "equal jitter must span the range");
            let (first, _) = poll_failure_backoff(2_000, 60_000, p, 1, &random);
            assert!((1_000..=2_000).contains(&(first.as_millis() as u64)));
            let (second, _) = poll_failure_backoff(2_000, 60_000, p, 2, &random);
            assert!((2_000..=4_000).contains(&(second.as_millis() as u64)));
        }

        /// The poll interval floors the back-off (`poll:floor-above-backoff`): with a
        /// 5000 ms poll interval a streak of one or two waits exactly 5000 ms (`D` is 2000
        /// / 4000, under the floor) and a streak of three waits in [5000, 8000].
        #[test]
        fn poll_failure_backoff_is_floored_by_the_poll_interval() {
            let random = super::super::super::random::SeededRandom::new(3);
            let p = Duration::from_millis(5_000);
            for _ in 0..50 {
                let (one, _) = poll_failure_backoff(2_000, 60_000, p, 1, &random);
                assert_eq!(one, p);
                let (two, _) = poll_failure_backoff(2_000, 60_000, p, 2, &random);
                assert_eq!(two, p);
                let (three, _) = poll_failure_backoff(2_000, 60_000, p, 3, &random);
                let ms = three.as_millis() as u64;
                assert!((5_000..=8_000).contains(&ms), "{ms}");
            }
        }

        /// `activate.backoff-reset`: a successful activation (with or without jobs) resets
        /// the streak, so the next error waits in the base range again; an auth rejection
        /// holds the streak (`poll:auth-rejection-holds-transient-streak`).
        #[test]
        fn a_successful_activation_resets_the_streak_and_auth_holds_it() {
            let random = super::super::super::random::SeededRandom::new(9);
            let in_range = |d: Duration, lo: u64, hi: u64| {
                let ms = d.as_millis() as u64;
                assert!((lo..=hi).contains(&ms), "{ms} outside [{lo}, {hi}]");
            };
            let e503 = CamundaError::Api {
                status: 503,
                body: None,
            };
            let e401 = CamundaError::Api {
                status: 401,
                body: None,
            };
            let mut p = contract::PollState::new(100, 2_000, 60_000);
            let on_error = |p: &mut contract::PollState, class| {
                let o = p.step(contract::PollEvent::ActivateError { class });
                draw_delay(o.min_ms, o.max_ms, &random)
            };
            let transient = classify_poll_error(&e503);
            let auth = classify_poll_error(&e401);
            in_range(on_error(&mut p, transient), 1_000, 2_000);
            in_range(on_error(&mut p, transient), 2_000, 4_000);
            p.step(contract::PollEvent::ActivateOk { n_jobs: 0 });
            in_range(on_error(&mut p, transient), 1_000, 2_000);
            // The poll machine only keeps the floor on an auth rejection and does not
            // grow the streak...
            assert_eq!(on_error(&mut p, auth), Duration::from_millis(100));
            // ...nor reset it: the next transient error is the second of the streak.
            in_range(on_error(&mut p, transient), 2_000, 4_000);
            p.step(contract::PollEvent::ActivateOk { n_jobs: 1 });
            in_range(on_error(&mut p, transient), 1_000, 2_000);
        }

        /// `activate.auth-backoff`: the client-scoped window doubles across a rejection
        /// streak (2 s, then 4 s after the probe at the end of the first window) and any
        /// successful request clears it (`poll:auth-rejection-holds-transient-streak` in
        /// the conformance suite).
        #[tokio::test(start_paused = true)]
        async fn the_auth_window_doubles_across_a_rejection_streak() {
            let client = CamundaClient::new(
                crate::CamundaOptions::new()
                    .with("CAMUNDA_REST_ADDRESS", "http://localhost:8080")
                    .with("CAMUNDA_AUTH_STRATEGY", "NONE"),
            )
            .unwrap();
            let step = |e| client.auth_backoff_step(e);
            assert!(step(contract::AuthEvent::Probe).probe_allowed);
            let first = step(contract::AuthEvent::Rejected);
            assert!(first.log_rejected);
            assert_eq!(first.wait_ms, 2_000);
            assert!(!step(contract::AuthEvent::Probe).probe_allowed);
            tokio::time::advance(Duration::from_millis(2_000)).await;
            assert!(step(contract::AuthEvent::Probe).probe_allowed);
            assert_eq!(step(contract::AuthEvent::Rejected).wait_ms, 4_000);
            assert_eq!(step(contract::AuthEvent::RequestOk).wait_ms, 0);
            assert!(step(contract::AuthEvent::Probe).probe_allowed);
        }

        /// The jitter window is closed: a draw just below 1 reaches the upper endpoint, so
        /// a 2 ms back-off over a 1 ms poll interval jitters across both 1 and 2 ms.
        #[test]
        fn poll_failure_backoff_includes_the_upper_endpoint() {
            #[derive(Debug)]
            struct Fixed(f64);
            impl super::super::super::random::Random for Fixed {
                fn next_f64(&self) -> f64 {
                    self.0
                }
            }
            let p = Duration::from_millis(1);
            assert_eq!(
                poll_failure_backoff(2, 60_000, p, 1, &Fixed(0.0))
                    .0
                    .as_millis(),
                1
            );
            assert_eq!(
                poll_failure_backoff(2, 60_000, p, 1, &Fixed(0.999))
                    .0
                    .as_millis(),
                2
            );
            assert_eq!(
                poll_failure_backoff(2_000, 60_000, p, 1, &Fixed(0.99999))
                    .0
                    .as_millis(),
                2_000
            );
        }

        // Recovery mid-wait sleeps only the unslept rest of the floor, not the whole floor.
        #[test]
        fn recovery_sleeps_only_the_remaining_floor() {
            let s = Duration::from_secs;
            assert_eq!(super::floor_after_recovery(s(30), s(60), s(20)), s(10));
            assert_eq!(super::floor_after_recovery(s(30), s(60), s(45)), s(0));
            assert_eq!(super::floor_after_recovery(s(30), s(10), s(4)), s(6));
            assert_eq!(super::floor_after_recovery(s(30), s(60), s(0)), s(30));
        }

        /// Auth rejections are held apart from the transient streak; transport, 5xx and
        /// 429 failures are transient.
        #[test]
        fn auth_poll_errors_are_classified_apart() {
            assert!(is_auth_poll_error(&CamundaError::Auth("x".into())));
            for status in [401, 403] {
                assert!(is_auth_poll_error(&CamundaError::Api {
                    status,
                    body: None
                }));
            }
            for status in [429, 500, 503] {
                assert!(!is_auth_poll_error(&CamundaError::Api {
                    status,
                    body: None
                }));
            }
        }

        /// A poll failure must not abort jobs already dispatched. `run_rest_poll` drains the
        /// in-flight handlers before propagating the error — "exactly as the stop path
        /// does", per the comment — rather than dropping the `JoinSet` and cancelling them,
        /// which would leave activated jobs with a handler killed mid-flight and nothing
        /// completing or failing them.
        ///
        /// The existing drain test only covers the stop path. This one covers the error
        /// path, and asserts the ordering that makes the guarantee real: `run` cannot return
        /// while the handler is still running.
        #[tokio::test]
        async fn a_poll_failure_drains_in_flight_handlers_before_propagating() {
            let stub = JobStub::start(StubBehaviour {
                completion_status: "204 No Content",
                // One activation succeeds, the next fails — while the first job's handler is
                // still in flight.
                activations_before_error: Some(1),
                recover_at: None,
                fail_activations: None,
                empty_activations: &[],
                failure_status: "500 Internal Server Error",
            })
            .await;
            let client = stub.client();

            let (release_tx, release_rx) = tokio::sync::watch::channel(false);
            let started = Arc::new(AtomicUsize::new(0));
            let finished = Arc::new(AtomicUsize::new(0));

            // A two-credit window, so the poller can issue its second (failing) activation
            // while the first handler still holds a credit. Fail fast on the first poll
            // failure: by default the worker backs off and keeps polling instead.
            let worker = client.create_job_worker(
                JobWorkerConfig::new("test-type")
                    .max_jobs_to_activate(2)
                    .max_consecutive_poll_failures(1),
            );
            let mut run = {
                let (started, finished) = (started.clone(), finished.clone());
                tokio::spawn(worker.run(move |_job| {
                    let (started, finished) = (started.clone(), finished.clone());
                    let mut rx = release_rx.clone();
                    async move {
                        started.fetch_add(1, Ordering::SeqCst);
                        while !*rx.borrow_and_update() {
                            if rx.changed().await.is_err() {
                                break;
                            }
                        }
                        finished.fetch_add(1, Ordering::SeqCst);
                        JobAction::Leave
                    }
                }))
            };

            wait_for(client.clock(), "the first handler to start", || {
                started.load(Ordering::SeqCst) == 1
            })
            .await;
            wait_for(client.clock(), "the second, failing activation", || {
                stub.activations() >= 2
            })
            .await;

            // The poll has failed and the handler is still blocked: `run` must be waiting on
            // it, not returning. This is the ordering guarantee — asserted by `run` refusing
            // to finish rather than by inspecting the drain.
            assert!(
                tokio::time::timeout(Duration::from_millis(250), &mut run)
                    .await
                    .is_err(),
                "run returned while an in-flight handler was still running"
            );
            assert_eq!(
                finished.load(Ordering::SeqCst),
                0,
                "the handler should still be blocked at this point"
            );

            release_tx.send(true).unwrap();

            let result = tokio::time::timeout(Duration::from_secs(10), run)
                .await
                .expect("run finishes once the drained handler completes")
                .expect("the worker task itself must not panic");

            let err = result.expect_err("a failing poll must propagate");
            assert_eq!(
                err.status(),
                Some(500),
                "the poll failure should surface as the server's status: {err}"
            );
            assert_eq!(
                finished.load(Ordering::SeqCst),
                1,
                "the in-flight handler must be awaited, not aborted, before run returns"
            );
        }

        /// A successful poll must reset the consecutive-failure budget, or a worker under a
        /// flaky gateway dies on accumulated failures the successes should have forgiven.
        /// Neither neighbouring test pins the reset: `a_failing_poll_backs_off_and_recovers`
        /// sets no failure limit, and `a_poll_failure_drains_in_flight_handlers_before_propagating`
        /// uses a limit of 1, so both would still pass if the reset were deleted.
        ///
        /// With `max_consecutive_poll_failures(2)` the stub serves job 1, fails activation
        /// 2, serves job 3 (its completion proves the worker kept polling), then fails 4
        /// and 5. The worker must survive 4 and stop at 5: without the reset, the budget
        /// still holds the failure at 2, so 4 would already be the second consecutive
        /// failure and the worker would stop one poll early.
        #[tokio::test]
        async fn a_successful_poll_resets_the_consecutive_failure_budget() {
            let stub = JobStub::start(StubBehaviour {
                completion_status: "204 No Content",
                activations_before_error: None,
                recover_at: None,
                fail_activations: Some(&[2, 4, 5]),
                empty_activations: &[],
                failure_status: "500 Internal Server Error",
            })
            .await;
            let client = stub.client();
            let worker = client.create_job_worker(
                JobWorkerConfig::new("test-type")
                    .max_jobs_to_activate(1)
                    .max_poll_backoff_ms(50)
                    .max_consecutive_poll_failures(2),
            );
            let handle = worker.spawn(|_job| async { JobAction::complete() });

            // Two completions prove the worker dispatched job 3 after the failure at 2:
            // it kept polling rather than stopping at the first sign of trouble.
            wait_for(client.clock(), "the job between the two failures", || {
                stub.completions() >= 2
            })
            .await;

            // Failures 4 and 5 are again consecutive, so the worker stops at 5 — unless
            // the activation-3 success never reset the counter, in which case it would
            // already have stopped at 4 and the error would surface one failure early.
            // Wait for the worker to stop on its own: `shutdown()` would flip the stop
            // flag first and mask the error with a clean exit.
            wait_for(
                client.clock(),
                "the worker to stop at the failure limit",
                || handle.is_finished(),
            )
            .await;
            let result = handle.shutdown().await;
            let err = result.expect_err("the second outage must hit the failure limit");
            assert_eq!(
                err.status(),
                Some(500),
                "the poll failure should surface as the server's status: {err}"
            );
            assert_eq!(
                stub.activations(),
                5,
                "the worker must stop on the second failure *after* the success, not on the \
                 first — a missing reset would have counted the pre-success failure along"
            );
        }

        /// The idle variant of the reset above: an *empty* successful poll — the gateway
        /// answers 200 with no jobs — must forgive the failure budget exactly as a busy
        /// one does. The reset lives in the shared `Ok(jobs)` arm before the empty check,
        /// so this pins it against being moved below the `jobs.is_empty()` early
        /// `continue`, where an idle stretch would stop forgiving failures.
        ///
        /// Same script as the busy variant with activation 3 answering an empty list:
        /// fail 2, idle success 3, fail 4, fail 5 — the worker must stop at 5, not 4.
        #[tokio::test]
        async fn an_empty_successful_poll_resets_the_consecutive_failure_budget() {
            let stub = JobStub::start(StubBehaviour {
                completion_status: "204 No Content",
                activations_before_error: None,
                recover_at: None,
                fail_activations: Some(&[2, 4, 5]),
                empty_activations: &[3],
                failure_status: "500 Internal Server Error",
            })
            .await;
            let client = stub.client();
            let worker = client.create_job_worker(
                JobWorkerConfig::new("test-type")
                    .max_jobs_to_activate(1)
                    .max_poll_backoff_ms(50)
                    .max_consecutive_poll_failures(2),
            );
            let handle = worker.spawn(|_job| async { JobAction::complete() });

            // Wait for the worker to stop on its own at the failure limit: `shutdown()`
            // would flip the stop flag first and mask the error with a clean exit.
            wait_for(
                client.clock(),
                "the worker to stop at the failure limit",
                || handle.is_finished(),
            )
            .await;
            let result = handle.shutdown().await;
            let err = result.expect_err("the failures after the idle poll must hit the limit");
            assert_eq!(
                err.status(),
                Some(500),
                "the poll failure should surface as the server's status: {err}"
            );
            assert_eq!(
                stub.activations(),
                5,
                "an idle success must reset the budget: the worker stops at the second \
                 failure after it, not the first"
            );
        }

        /// The poll loop sends each activation once: a *retryable* failure (502, which the
        /// HTTP-layer retry would resend) must reach the poll loop on its first attempt,
        /// and an empty success must still reset the streak. Script: job 1, fail 2, idle
        /// success 3, fail 4, fail 5. With `max_consecutive_poll_failures(2)` the worker
        /// stops at exactly activation 5; an activation path that retried underneath would
        /// have sent more requests, and a missing reset would stop at 4.
        #[tokio::test]
        async fn a_retryable_activation_failure_is_sent_once_and_reaches_the_poll_loop() {
            let stub = JobStub::start(StubBehaviour {
                completion_status: "204 No Content",
                activations_before_error: None,
                recover_at: None,
                fail_activations: Some(&[2, 4, 5]),
                empty_activations: &[3],
                failure_status: "502 Bad Gateway",
            })
            .await;
            let client = stub.client();
            let worker = client.create_job_worker(
                JobWorkerConfig::new("test-type")
                    .max_jobs_to_activate(1)
                    .max_poll_backoff_ms(50)
                    .max_consecutive_poll_failures(2),
            );
            let handle = worker.spawn(|_job| async { JobAction::complete() });

            wait_for(
                client.clock(),
                "the worker to stop at the failure limit",
                || handle.is_finished(),
            )
            .await;
            let err = handle
                .shutdown()
                .await
                .expect_err("two consecutive failures must hit the limit");
            assert_eq!(err.status(), Some(502), "{err}");
            assert_eq!(
                stub.activations(),
                5,
                "each failed activation must be sent once (no HTTP-layer retry) and the \
                 idle success must reset the streak"
            );
        }

        /// A back-off longer than one second is slept in one-second slices so `stop()`
        /// lands mid-back-off, not after it. The recovery test above caps its back-off at
        /// 400 ms, so it never enters the slicing loop: replacing it with one long sleep
        /// would still pass every other test while delaying shutdown by up to 30 s.
        ///
        /// Here the outage never ends, so every back-off is at least one second; the test
        /// waits for the first one-second slice to be recorded, stops the worker during
        /// it, and asserts through the injected clock that no further slice is slept and
        /// no further activation is attempted. A handler is left in flight across the
        /// stop so the graceful drain is exercised on the same path.
        #[tokio::test]
        async fn stop_during_a_sliced_recovery_backoff_ends_the_wait_and_drains() {
            let stub = JobStub::start(StubBehaviour {
                completion_status: "204 No Content",
                // Activation 1 succeeds (its job stays in flight); every later one fails,
                // so the back-off (2 s base) is slept in slices.
                activations_before_error: Some(1),
                recover_at: None,
                fail_activations: None,
                empty_activations: &[],
                failure_status: "500 Internal Server Error",
            })
            .await;
            let clock = Arc::new(crate::runtime::clock::RecordingClock::default());
            let client = CamundaClient::new(
                crate::CamundaOptions::new()
                    .with("CAMUNDA_REST_ADDRESS", stub.address.clone())
                    .with("CAMUNDA_AUTH_STRATEGY", "NONE")
                    .with("CAMUNDA_FALCON", "false")
                    .with_clock(clock.clone()),
            )
            .expect("client should build from an address alone");

            let (release_tx, release_rx) = tokio::sync::watch::channel(false);
            let started = Arc::new(AtomicUsize::new(0));
            let finished = Arc::new(AtomicUsize::new(0));

            // Two credits, so the poller issues its second (failing) activation while the
            // first job's handler is still blocked.
            let worker =
                client.create_job_worker(JobWorkerConfig::new("test-type").max_jobs_to_activate(2));
            let handle = {
                let (started, finished) = (started.clone(), finished.clone());
                worker.spawn(move |_job| {
                    let (started, finished) = (started.clone(), finished.clone());
                    let mut rx = release_rx.clone();
                    async move {
                        started.fetch_add(1, Ordering::SeqCst);
                        while !*rx.borrow_and_update() {
                            if rx.changed().await.is_err() {
                                break;
                            }
                        }
                        finished.fetch_add(1, Ordering::SeqCst);
                        JobAction::complete()
                    }
                })
            };

            // The worker is backing off once the second activation has failed. The first
            // back-off is already at least one second (2 s base), so it is slept in
            // one-second slices.
            wait_for(client.clock(), "the second, failing activation", || {
                stub.activations() >= 2
            })
            .await;
            wait_for(client.clock(), "a one-second back-off slice", || {
                clock.sleeps().last() == Some(&Duration::from_secs(1))
            })
            .await;

            let activations_at_stop = stub.activations();
            let sleeps_at_stop = clock.sleeps().len();
            handle.stop();
            // The in-flight handler still holds its credit, so shutdown must be parked in
            // the drain — not waiting on the back-off, and not having aborted the handler.
            assert!(
                !handle.is_finished(),
                "shutdown must wait for the in-flight handler, not abort it"
            );

            release_tx.send(true).unwrap();
            shutdown_within(handle, "the worker to shut down promptly from mid-back-off").await;

            assert_eq!(
                finished.load(Ordering::SeqCst),
                1,
                "the in-flight handler must drain to completion"
            );
            let sleeps = clock.sleeps();
            assert_eq!(
                sleeps.len(),
                sleeps_at_stop,
                "no further slice may be slept after stop: {sleeps:?}"
            );
            assert_eq!(
                sleeps.last(),
                Some(&Duration::from_secs(1)),
                "a back-off over one second must be slept in one-second slices: {sleeps:?}"
            );
            assert_eq!(
                stub.activations(),
                activations_at_stop,
                "no further activation may be attempted after stop"
            );
        }
    }
}
