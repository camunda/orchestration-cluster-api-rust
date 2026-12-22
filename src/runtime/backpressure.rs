//! Adaptive global backpressure controller.
//!
//! Escalates on broker backpressure signals (HTTP 429 / 503 / `RESOURCE_EXHAUSTED`)
//! and throttles initiating operations via an adaptive concurrency limiter, while
//! letting drain operations (job completion / failure) bypass the gate.
//!
//! This is a Rust port of the Python/TypeScript SDK [`BackpressureManager`], mirroring
//! the same AIMD-style recovery and the two profiles:
//!
//! * [`BackpressureProfile::Balanced`] (default): adaptive gating with multiplicative
//!   shrink on backpressure and additive-then-multiplicative recovery while healthy.
//! * [`BackpressureProfile::Legacy`]: observe-only — record severity but never gate.
//!
//! The manager starts *unlimited* and only boots to an initial permit cap on the first
//! backpressure signal. Once the cluster has been quietly healthy for long enough it
//! returns to unlimited.
//!
//! Every admission, release and recovery decision is made by the contract kernel's HTTP
//! gate (`contract::HttpGate`, replayed against `tests/contract/traces/http_gate.json`); this
//! module is its adapter and only adds the waiter queue, the floor-backoff sleep and the
//! clock.

use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use super::clock::Clock;
use super::contract::{HttpGate, PermitToken, Severity, GATE_MS_LAST};

use super::errors::CamundaError;

/// Decrements the waiter count when dropped, so a cancelled acquisition deregisters.
struct WaiterGuard<'a>(&'a Mutex<Inner>);

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.0.lock().unwrap_or_else(|e| e.into_inner());
        st.waiters = st.waiters.saturating_sub(1);
    }
}

/// Maximum number of queued waiters before [`acquire`](BackpressureManager::acquire) fails fast.
const MAX_WAITERS: u32 = 1000;

/// Backpressure severity level reported by the manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackpressureSeverity {
    /// No recent backpressure.
    Healthy,
    /// Backpressure observed; mild throttling.
    Soft,
    /// Sustained backpressure; aggressive throttling.
    Severe,
}

/// Backpressure tuning profile, configured via `CAMUNDA_SDK_BACKPRESSURE_PROFILE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackpressureProfile {
    /// Adaptive global concurrency control (default).
    #[default]
    Balanced,
    /// Observe-only: record signals but never gate requests.
    Legacy,
}

impl FromStr for BackpressureProfile {
    type Err = CamundaError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_uppercase().as_str() {
            "BALANCED" => Ok(BackpressureProfile::Balanced),
            "LEGACY" => Ok(BackpressureProfile::Legacy),
            other => Err(CamundaError::config(format!(
                "invalid CAMUNDA_SDK_BACKPRESSURE_PROFILE '{other}' (expected BALANCED or LEGACY)"
            ))),
        }
    }
}

/// A point-in-time snapshot of the manager's internal state, for observability.
#[derive(Debug, Clone, Copy)]
pub struct BackpressureState {
    /// Current severity level.
    pub severity: BackpressureSeverity,
    /// Consecutive backpressure signals since the last successful response.
    pub consecutive: u32,
    /// Current permit cap, or `None` when unlimited.
    pub permits_max: Option<u32>,
    /// Permits currently held.
    pub permits_current: u32,
    /// Number of callers queued waiting for a permit.
    pub waiters: u32,
    /// Current backoff-at-floor delay in milliseconds.
    pub backoff_ms: u64,
}

/// Returns `true` if an HTTP status / body pair signals cluster backpressure.
///
/// Mirrors the JS/Python SDKs: 429, a bare 503, any response carrying
/// `RESOURCE_EXHAUSTED`, and 500 + `RESOURCE_EXHAUSTED` are all treated as backpressure.
pub fn is_backpressure_response(status: u16, body: Option<&str>) -> bool {
    let has_resource_exhausted = body.is_some_and(|b| b.contains("RESOURCE_EXHAUSTED"));
    match status {
        429 => true,
        503 => true,
        500 => has_resource_exhausted,
        _ => has_resource_exhausted,
    }
}

/// Returns `true` if an error represents a backpressure signal from the server.
pub fn is_backpressure_error(err: &CamundaError) -> bool {
    match err {
        CamundaError::Api { status, body } => is_backpressure_response(*status, body.as_deref()),
        // An unknown outcome wraps the server's answer; its backpressure signal still counts.
        CamundaError::OutcomeUnknown { source } | CamundaError::ServerBackpressure { source } => {
            is_backpressure_error(source)
        }
        _ => false,
    }
}

/// Converts the injected clock's `Instant` into the kernel's wrapping millisecond clock.
fn gate_ms(epoch: Instant, now: Instant) -> u64 {
    let ms = now.saturating_duration_since(epoch).as_millis();
    (ms % (u128::from(GATE_MS_LAST) + 1)) as u64
}

fn severity_of(s: Severity) -> BackpressureSeverity {
    match s {
        Severity::Healthy => BackpressureSeverity::Healthy,
        Severity::Soft => BackpressureSeverity::Soft,
        Severity::Severe => BackpressureSeverity::Severe,
    }
}

struct Inner {
    /// The contract kernel's HTTP permit gate: every admission, release and recovery
    /// decision is made here. The adapter only adds the waiter queue, the sleep and
    /// the clock.
    gate: HttpGate,
    waiters: u32,
    /// Test-only override of the kernel's floor backoff.
    #[cfg(test)]
    forced_backoff: Option<Duration>,
}

impl Inner {
    /// The backoff-at-floor wait (decision `gate.floor-backoff`), its upper bound.
    fn backoff(&self) -> Duration {
        #[cfg(test)]
        if let Some(d) = self.forced_backoff {
            return d;
        }
        let (_, max) = self.gate.floor_backoff(
            HttpGate::FLOOR_BACKOFF_BASE_MS,
            HttpGate::FLOOR_BACKOFF_CAP_MS,
        );
        Duration::from_millis(max)
    }
}

/// Adaptive backpressure manager shared (via `Arc`) by an SDK client and all its clones.
///
/// Initiating operations call [`acquire`](Self::acquire) before issuing a request and
/// [`release`](Self::release) afterwards, recording the outcome with
/// [`record_healthy_hint`](Self::record_healthy_hint) on success or
/// [`record_backpressure`](Self::record_backpressure) on a backpressure signal. Drain
/// operations (job completion / failure) bypass the gate entirely.
///
/// The decisions come from the contract kernel's HTTP gate
/// (`contract::HttpGate`, replayed by
/// `tests/contract/traces/http_gate.json`); this type is its adapter.
pub struct BackpressureManager {
    observe_only: bool,
    inner: Mutex<Inner>,
    notify: Notify,
    clock: Arc<dyn Clock>,
    epoch: Instant,
}

impl BackpressureManager {
    /// Create a manager for the given profile, resolving its cadence through `clock`.
    pub fn new(profile: BackpressureProfile, clock: Arc<dyn Clock>) -> Self {
        let observe_only = profile == BackpressureProfile::Legacy;
        BackpressureManager {
            observe_only,
            inner: Mutex::new(Inner {
                gate: HttpGate::new(observe_only),
                waiters: 0,
                #[cfg(test)]
                forced_backoff: None,
            }),
            notify: Notify::new(),
            epoch: clock.now(),
            clock,
        }
    }

    fn now_ms(&self) -> u64 {
        gate_ms(self.epoch, self.clock.now())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The current severity level.
    pub fn severity(&self) -> BackpressureSeverity {
        severity_of(self.lock().gate.severity)
    }

    /// A snapshot of the manager's internal state, for observability.
    ///
    /// `permits_current` counts the permits held against the current cap; calls
    /// admitted while unlimited or under an earlier cap are not included.
    pub fn state(&self) -> BackpressureState {
        let st = self.lock();
        let snap = st.gate.snapshot();
        BackpressureState {
            severity: severity_of(snap.severity),
            consecutive: snap.consecutive,
            permits_max: (!st.gate.unlimited && !st.gate.observe_only)
                .then_some(st.gate.permits_max),
            permits_current: st.gate.in_flight,
            waiters: st.waiters,
            backoff_ms: st.backoff().as_millis() as u64,
        }
    }

    /// Acquire a permit, awaiting until one is available.
    ///
    /// Returns [`CamundaError::Backpressure`] if the waiter queue is at capacity
    /// (`MAX_WAITERS`), preventing unbounded memory growth under sustained backpressure.
    /// In the `Legacy` profile this is a no-op.
    pub async fn acquire(&self) -> Result<(), CamundaError> {
        self.acquire_inner(true).await.map(|_| ())
    }

    /// Acquire a permit from the kernel gate, returning its [`PermitToken`].
    /// `apply_backoff == false` skips the backoff-at-floor sleep but still waits for a
    /// permit: for callers (the worker poll loop) that already own their retry delay.
    async fn acquire_inner(&self, apply_backoff: bool) -> Result<PermitToken, CamundaError> {
        if self.observe_only {
            // `observeOnly` never takes a permit.
            return Ok(PermitToken::default());
        }

        loop {
            // Backoff-at-floor: rate-limit at the concurrency floor. Sleep outside the lock.
            let backoff = {
                let st = self.lock();
                if st.gate.unlimited {
                    Duration::ZERO
                } else {
                    st.backoff()
                }
            };
            if apply_backoff && !backoff.is_zero() {
                self.clock.sleep(backoff).await;
            }

            // Register interest *before* re-checking, so a concurrent release cannot be lost.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut st = self.lock();
                let (acquired, token) = st.gate.acquire();
                if acquired {
                    return Ok(token);
                }
                if st.waiters >= MAX_WAITERS {
                    return Err(CamundaError::Backpressure(format!(
                        "backpressure waiter queue full ({MAX_WAITERS}); rejecting to \
                         prevent unbounded memory growth"
                    )));
                }
                st.waiters += 1;
            }

            // Deregister on every exit, including cancellation of this future while
            // parked (e.g. a REST admission wait abandoned on reconnect); otherwise
            // dropped waiters would leak and eventually exhaust MAX_WAITERS.
            let _waiter = WaiterGuard(&self.inner);
            notified.await;
            // Re-evaluate from the top (re-applies any backoff and re-checks permits).
        }
    }

    /// Release a permit and wake one waiter. In the `Legacy` profile this is a no-op.
    ///
    /// This is the bare counterpart to [`acquire`](Self::acquire): it releases a permit
    /// of the current cap era. Permits held across an `.await` must use `acquire_guard`
    /// instead, whose guard releases exactly the permit it acquired, in its era.
    pub fn release(&self) {
        if self.observe_only {
            return;
        }
        let mut st = self.lock();
        let generation = st.gate.generation;
        st.gate.release(&mut PermitToken {
            counted: true,
            generation,
        });
        drop(st);
        self.notify.notify_one();
    }

    /// Release a specific token through the kernel (a stale-era token drains only the
    /// carried count; a second release is a no-op).
    fn release_token(&self, token: &mut PermitToken) {
        if !token.counted {
            return;
        }
        self.lock().gate.release(token);
        self.notify.notify_one();
    }

    /// Acquire a permit, returning an RAII [`PermitGuard`] that releases it when
    /// dropped — including if the holding future is **cancelled** (dropped before it
    /// completes, e.g. under `tokio::time::timeout` or task abortion).
    ///
    /// Prefer this over the bare [`acquire`](Self::acquire) / [`release`](Self::release)
    /// pair for any permit held across an `.await`: a cancellation between the two calls
    /// leaks the permit. The guard also only releases the permit it actually acquired, in
    /// the cap era it acquired it.
    pub(crate) async fn acquire_guard(self: &Arc<Self>) -> Result<PermitGuard, CamundaError> {
        let token = self.acquire_inner(true).await?;
        Ok(PermitGuard {
            mgr: Arc::clone(self),
            token,
        })
    }

    /// Like [`acquire_guard`](Self::acquire_guard), but without the backoff-at-floor
    /// sleep: the permit cap still applies. For callers that already waited their own
    /// retry delay (the worker poll loop's `activate.error-backoff`), so the gate's timed
    /// backoff is not added on top of it.
    pub(crate) async fn acquire_guard_without_backoff(
        self: &Arc<Self>,
    ) -> Result<PermitGuard, CamundaError> {
        let token = self.acquire_inner(false).await?;
        Ok(PermitGuard {
            mgr: Arc::clone(self),
            token,
        })
    }

    /// Test-only: set the backoff-at-floor delay.
    #[cfg(test)]
    pub(crate) fn test_force_backoff(&self, backoff: Duration) {
        self.lock().forced_backoff = Some(backoff);
    }

    /// Test-only: mimic the kernel's capped → unlimited transition without driving the
    /// time-based recovery loop.
    #[cfg(test)]
    fn force_cap_reset_to_unlimited(&self) {
        let mut st = self.lock();
        let g = &mut st.gate;
        g.carried += g.in_flight;
        g.in_flight = 0;
        g.generation += 1;
        g.unlimited = true;
        g.window_backpressure = 0;
        g.window_healthy = 0;
    }

    /// Test-only: pin the gate to a fixed, deterministic capacity (`max` concurrent
    /// permits, none outstanding in the new era) so a test can saturate it predictably.
    #[cfg(test)]
    pub(crate) fn test_force_cap(&self, max: u32) {
        let mut st = self.lock();
        st.forced_backoff = Some(Duration::ZERO);
        let g = &mut st.gate;
        g.carried += g.in_flight;
        g.in_flight = 0;
        g.generation += 1;
        g.unlimited = false;
        g.permits_max = max;
        g.consecutive = 0;
        g.window_backpressure = 0;
        g.window_healthy = 0;
    }

    /// Record a backpressure signal from the server (kernel `On_Http_Backpressure`).
    pub fn record_backpressure(&self) {
        // Sample the clock under the lock: samples taken before it could be applied out
        // of order, and the kernel reads a backwards step as a huge elapsed time.
        let mut st = self.lock();
        let now = self.now_ms();
        st.gate.on_backpressure(now);
    }

    /// Record a successful (non-backpressure) completion, triggering passive recovery
    /// (kernel `On_Http_Healthy`).
    pub fn record_healthy_hint(&self) {
        // Under the lock, for the same monotonic-ordering reason as `record_backpressure`.
        let mut st = self.lock();
        let now = self.now_ms();
        let before = (st.gate.unlimited, st.gate.permits_max);
        st.gate.on_healthy(now);
        let after = (st.gate.unlimited, st.gate.permits_max);
        drop(st);
        if after != before {
            // The cap grew or the gate went unlimited: let every parked waiter re-check.
            self.notify.notify_waiters();
        }
    }
}

/// RAII guard returned by [`BackpressureManager::acquire_guard`]. Releases the held
/// permit exactly once when dropped, so a cancelled operation cannot leak it. The kernel
/// release consumes the token: a permit from an earlier cap era drains only that era's
/// carried count and never the current era's.
#[must_use = "the permit is released as soon as the guard is dropped"]
pub(crate) struct PermitGuard {
    mgr: Arc<BackpressureManager>,
    token: PermitToken,
}

impl Drop for PermitGuard {
    fn drop(&mut self) {
        self.mgr.release_token(&mut self.token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The kernel's default (JS BALANCED) knobs, as the tests below read them.
    const INITIAL_MAX: u32 = 16;
    const SOFT_FACTOR: f64 = 0.70;
    const SEVERE_FACTOR: f64 = 0.50;
    const SEVERE_THRESHOLD: u32 = 3;
    const RECOVERY_INTERVAL: Duration = Duration::from_secs(1);
    const DECAY_QUIET: Duration = Duration::from_secs(2);
    const SOFT_DECREASE_INTERVAL: Duration = Duration::from_secs(1);

    #[test]
    fn profile_parsing_is_case_insensitive() {
        assert_eq!(
            "balanced".parse::<BackpressureProfile>().unwrap(),
            BackpressureProfile::Balanced
        );
        assert_eq!(
            "LEGACY".parse::<BackpressureProfile>().unwrap(),
            BackpressureProfile::Legacy
        );
        assert!("bogus".parse::<BackpressureProfile>().is_err());
    }

    #[test]
    fn detects_backpressure_responses() {
        assert!(is_backpressure_response(429, None));
        assert!(is_backpressure_response(503, None));
        assert!(is_backpressure_response(
            500,
            Some("RESOURCE_EXHAUSTED: ...")
        ));
        assert!(is_backpressure_response(400, Some("RESOURCE_EXHAUSTED")));
        assert!(!is_backpressure_response(500, Some("other error")));
        assert!(!is_backpressure_response(404, None));
        assert!(!is_backpressure_response(200, None));
    }

    #[test]
    fn is_backpressure_error_classifies_api_errors() {
        assert!(is_backpressure_error(&CamundaError::Api {
            status: 429,
            body: None
        }));
        assert!(!is_backpressure_error(&CamundaError::Api {
            status: 404,
            body: None
        }));
        assert!(!is_backpressure_error(&CamundaError::Validation(
            "x".into()
        )));
    }

    /// A create's 500 + RESOURCE_EXHAUSTED surfaces as outcome-unknown; it is still
    /// backpressure.
    #[test]
    fn is_backpressure_error_sees_through_outcome_unknown() {
        let wrap = |status, body: Option<&str>| CamundaError::OutcomeUnknown {
            source: Box::new(CamundaError::Api {
                status,
                body: body.map(str::to_owned),
            }),
        };
        assert!(is_backpressure_error(&wrap(
            500,
            Some("RESOURCE_EXHAUSTED")
        )));
        assert!(!is_backpressure_error(&wrap(504, None)));
    }

    #[test]
    fn starts_unlimited() {
        let bp = BackpressureManager::new(
            BackpressureProfile::Balanced,
            super::super::clock::live_clock(),
        );
        let s = bp.state();
        assert_eq!(s.permits_max, None);
        assert_eq!(s.severity, BackpressureSeverity::Healthy);
    }

    #[test]
    fn boots_and_shrinks_on_backpressure() {
        let bp = BackpressureManager::new(
            BackpressureProfile::Balanced,
            super::super::clock::live_clock(),
        );
        bp.record_backpressure();
        let s = bp.state();
        // First signal: boots to INITIAL_MAX then shrinks by the soft factor.
        assert_eq!(s.severity, BackpressureSeverity::Soft);
        assert_eq!(
            s.permits_max,
            Some((INITIAL_MAX as f64 * SOFT_FACTOR).ceil() as u32)
        );
    }

    #[test]
    fn escalates_to_severe_after_threshold() {
        let bp = BackpressureManager::new(
            BackpressureProfile::Balanced,
            super::super::clock::live_clock(),
        );
        for _ in 0..SEVERE_THRESHOLD {
            bp.record_backpressure();
        }
        assert_eq!(bp.severity(), BackpressureSeverity::Severe);
    }

    #[test]
    fn legacy_profile_never_gates() {
        let bp = BackpressureManager::new(
            BackpressureProfile::Legacy,
            super::super::clock::live_clock(),
        );
        for _ in 0..10 {
            bp.record_backpressure();
        }
        // Severity is still tracked, but permits stay unlimited (observe-only).
        assert_eq!(bp.state().permits_max, None);
    }

    #[tokio::test]
    async fn acquire_release_round_trips_when_capped() {
        let bp = BackpressureManager::new(
            BackpressureProfile::Balanced,
            super::super::clock::live_clock(),
        );
        // Force a cap.
        bp.record_backpressure();
        // Acquire and release should not deadlock.
        bp.acquire().await.unwrap();
        let held = bp.state().permits_current;
        assert_eq!(held, 1);
        bp.release();
        assert_eq!(bp.state().permits_current, 0);
    }

    #[tokio::test]
    async fn legacy_acquire_is_noop() {
        let bp = BackpressureManager::new(
            BackpressureProfile::Legacy,
            super::super::clock::live_clock(),
        );
        bp.acquire().await.unwrap();
        assert_eq!(bp.state().permits_current, 0);
    }

    #[tokio::test]
    async fn acquire_guard_releases_on_scope_exit() {
        let bp = Arc::new(BackpressureManager::new(
            BackpressureProfile::Balanced,
            super::super::clock::live_clock(),
        ));
        bp.record_backpressure(); // force a cap
        {
            let _permit = bp.acquire_guard().await.unwrap();
            assert_eq!(bp.state().permits_current, 1);
        }
        assert_eq!(
            bp.state().permits_current,
            0,
            "dropping the guard must release the permit"
        );
    }

    /// A permit acquired while **unlimited** must never decrement a counted permit after
    /// the manager later caps. This is the exact "releases permits it did not acquire"
    /// class: the unlimited-era guard counted nothing, so dropping it after a cap must not
    /// steal another request's counted permit and let concurrency exceed the cap.
    #[tokio::test]
    async fn guard_from_unlimited_era_does_not_release_a_counted_permit() {
        let bp = Arc::new(BackpressureManager::new(
            BackpressureProfile::Balanced,
            super::super::clock::live_clock(),
        ));
        // Starts unlimited — this acquisition counts nothing.
        assert_eq!(bp.state().permits_max, None);
        let unlimited_guard = bp.acquire_guard().await.unwrap();
        assert_eq!(bp.state().permits_current, 0);

        // Backpressure now caps the manager (new cap era).
        bp.record_backpressure();
        assert!(bp.state().permits_max.is_some());

        // A real request counts a permit in the new era.
        let counted_guard = bp.acquire_guard().await.unwrap();
        assert_eq!(bp.state().permits_current, 1);

        // Dropping the unlimited-era guard must NOT touch the counted permit.
        drop(unlimited_guard);
        assert_eq!(
            bp.state().permits_current,
            1,
            "a guard that counted nothing while unlimited must not release a counted permit"
        );

        // The genuinely counted guard releases its own permit.
        drop(counted_guard);
        assert_eq!(bp.state().permits_current, 0);
    }

    /// A permit counted in one cap era must not be released against a *different* era's
    /// count after a full recovery to unlimited (which zeroes the counter) and a fresh cap.
    #[tokio::test]
    async fn guard_does_not_release_across_a_cap_era_reset() {
        let bp = Arc::new(BackpressureManager::new(
            BackpressureProfile::Balanced,
            super::super::clock::live_clock(),
        ));
        bp.record_backpressure(); // era 1: capped
        let stale_guard = bp.acquire_guard().await.unwrap();
        assert_eq!(bp.state().permits_current, 1);

        // Simulate a full recovery to unlimited followed by a fresh cap.
        // `force_cap_reset_to_unlimited` mirrors what maybe_recover's Phase-3 transition
        // does: zero the count and bump the generation, then re-cap.
        bp.force_cap_reset_to_unlimited();
        assert_eq!(bp.state().permits_max, None);
        assert_eq!(bp.state().permits_current, 0);
        bp.record_backpressure(); // era 2: capped again

        // A new request counts a permit in era 2.
        let fresh_guard = bp.acquire_guard().await.unwrap();
        assert_eq!(bp.state().permits_current, 1);

        // Dropping the era-1 guard must not decrement era 2's count.
        drop(stale_guard);
        assert_eq!(
            bp.state().permits_current,
            1,
            "a stale-era guard must not release a later era's counted permit"
        );
        drop(fresh_guard);
        assert_eq!(bp.state().permits_current, 0);
    }

    /// Cancelling an operation that holds a permit (its future dropped before it
    /// completes) must release the permit via the guard's `Drop`. Without the RAII
    /// guard the permit leaks, and once the manager is capped the leak is permanent,
    /// eventually stalling every guarded operation at the one-permit floor.
    #[tokio::test]
    async fn cancelling_a_guarded_operation_releases_the_permit() {
        use std::future::{pending, Future};
        use std::task::{Context, Poll, Waker};

        let bp = Arc::new(BackpressureManager::new(
            BackpressureProfile::Balanced,
            super::super::clock::live_clock(),
        ));
        bp.record_backpressure(); // force a cap so leaks are observable

        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        // A guarded operation that acquires the permit, then parks forever. `Box::pin`
        // so we *own* the future and dropping it really drops its captured guard (a
        // `Pin<&mut _>` from `pin!` would only drop the reference, not the future).
        let mut fut = Box::pin(async {
            let _permit = bp.acquire_guard().await.unwrap();
            pending::<()>().await;
        });

        // Drive it once: it acquires the permit and then parks (Pending).
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(
            bp.state().permits_current,
            1,
            "permit should be held while the operation is in flight"
        );

        // Cancel the operation: dropping its future must release the permit.
        drop(fut);
        assert_eq!(
            bp.state().permits_current,
            0,
            "cancelling a guarded operation must release the backpressure permit"
        );
    }

    /// The gate's backoff must be spent on the injected clock, not on ambient
    /// time. Without this the seam exists but `acquire` still blocks the whole
    /// runtime for real seconds under test — the defect the JS and C# SDKs
    /// shipped with.
    #[tokio::test(start_paused = true)]
    async fn the_acquire_gate_waits_on_the_injected_clock() {
        let clock = std::sync::Arc::new(super::super::clock::RecordingClock::default());
        let mgr = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());

        // Backoff only engages once the gate is severe *and* pinned at the permit
        // floor, so hammer it until it gets there — one signal is not enough.
        for _ in 0..64 {
            mgr.record_backpressure();
        }
        mgr.acquire().await.unwrap();
        mgr.release();

        assert!(
            !clock.sleeps().is_empty(),
            "acquire backed off without going through the injected clock"
        );
        assert!(
            clock.now_calls() > 0,
            "the recovery window was measured against ambient time"
        );
    }

    #[test]
    fn success_resets_consecutive_so_sparse_signals_stay_soft() {
        let bp = BackpressureManager::new(
            BackpressureProfile::Balanced,
            super::super::clock::live_clock(),
        );
        for _ in 0..10 {
            bp.record_backpressure();
            bp.record_healthy_hint();
        }
        assert_eq!(bp.state().consecutive, 0);
        assert_ne!(bp.severity(), BackpressureSeverity::Severe);
    }

    /// Regression for #203: a steady sender where 1 in 20 requests hits backpressure
    /// must recover to (and beyond) the bootstrap cap, not stay pinned near the floor —
    /// and must keep going all the way back to unlimited: a trickle that decays severity
    /// but leaves the gate capped at an ever-growing, meaningless limit is not recovery.
    #[test]
    fn steady_trickle_of_backpressure_recovers() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        // Drive it into severe first, as a burst would.
        for _ in 0..8 {
            bp.record_backpressure();
        }
        assert_eq!(bp.severity(), BackpressureSeverity::Severe);
        // 50 req/s for 300 s; every 20th is a 503.
        for i in 1..=15000u32 {
            clock.advance(Duration::from_millis(20));
            if i % 20 == 0 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
        }
        let s = bp.state();
        assert_ne!(s.severity, BackpressureSeverity::Severe, "{s:?}");
        assert_eq!(
            s.permits_max, None,
            "a sustained low-ratio trickle must recover all the way to unlimited: {s:?}"
        );
    }

    /// The recovery window measures the current capped period only: successes recorded
    /// while the gate is unlimited must not dilute the first capped window's ratio, or a
    /// burst that caps the gate after a long healthy run would decay Severe on its very
    /// first recovery check (8/1,009 looking "low" when the capped period saw 8/9).
    #[test]
    fn unlimited_successes_do_not_dilute_the_first_capped_window() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        // 1,000 successful requests while unlimited.
        for _ in 0..1000 {
            bp.record_healthy_hint();
        }
        assert_eq!(bp.state().permits_max, None);
        // A burst of backpressure caps the gate and escalates to severe.
        for _ in 0..8 {
            bp.record_backpressure();
        }
        assert_eq!(bp.severity(), BackpressureSeverity::Severe);
        // One success, then let the first recovery window elapse. The window must
        // contain only the capped outcomes (8 signals / 9 outcomes), so severity must
        // NOT decay on a diluted 8/1,009 ratio.
        bp.record_healthy_hint();
        clock.advance(RECOVERY_INTERVAL + Duration::from_millis(1));
        bp.record_healthy_hint();
        assert_eq!(
            bp.severity(),
            BackpressureSeverity::Severe,
            "unlimited-era successes leaked into the capped recovery window"
        );
    }

    /// A sustained low-ratio trickle while already `Healthy` must converge to the same
    /// end state as a fully quiet window — unlimited — instead of growing the cap
    /// multiplicatively forever while phase 3 never fires.
    #[test]
    fn low_ratio_trickle_while_healthy_returns_to_unlimited() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        // Cap the gate, then keep a 5% trickle of signals for well past
        // UNLIMITED_AFTER_HEALTHY: the low-ratio windows must decay severity and then
        // keep the sustained-health clock running until the gate returns to unlimited.
        bp.record_backpressure();
        for i in 1..=3000u32 {
            clock.advance(Duration::from_millis(20));
            if i % 20 == 0 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
        }
        let s = bp.state();
        assert_eq!(s.severity, BackpressureSeverity::Healthy, "{s:?}");
        assert_eq!(
            s.permits_max, None,
            "a low-ratio trickle must not pin the gate at an ever-growing cap: {s:?}"
        );
    }

    /// Recover to unlimited, then sustain interleaved 50% pressure (never two 503s in
    /// a row): the window judge must clear the stale clock and re-cap the gate.
    #[test]
    fn interleaved_pressure_while_unlimited_recaps() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        bp.record_backpressure();
        for i in 1..=3000u32 {
            clock.advance(Duration::from_millis(20));
            if i % 20 == 0 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
        }
        assert_eq!(bp.state().permits_max, None, "must be unlimited first");
        let mut capped = false;
        // Start with a success: the warmup ended with a 503, so starting with another
        // would re-cap via the consecutive-signal path, not the window ratio.
        for i in 0..1000u32 {
            clock.advance(Duration::from_millis(10));
            if i % 2 == 1 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
            capped |= bp.state().permits_max.is_some();
        }
        assert!(
            capped,
            "interleaved 50% pressure must re-cap: {:?}",
            bp.state()
        );
    }

    /// Recover to unlimited (ending on a success), then sustain 50% pressure at a low
    /// rate (eight alternating outcomes per second, so every interval is below
    /// MIN_RATIO_SAMPLES): the undersampled windows must accumulate and re-cap.
    #[test]
    fn low_rate_interleaved_pressure_while_unlimited_recaps() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        bp.record_backpressure();
        for i in 1..=3001u32 {
            clock.advance(Duration::from_millis(20));
            if i % 20 == 0 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
        }
        assert_eq!(bp.state().permits_max, None, "must be unlimited first");
        let mut capped = false;
        for i in 0..400u32 {
            clock.advance(Duration::from_millis(125));
            if i % 2 == 1 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
            capped |= bp.state().permits_max.is_some();
        }
        assert!(
            capped,
            "low-rate 50% pressure must re-cap: {:?}",
            bp.state()
        );
    }

    /// While capped, low-rate 50% pressure (eight alternating outcomes per second)
    /// must never reach unlimited: undersampled windows accumulate into a judged one.
    #[test]
    fn low_rate_interleaved_pressure_while_capped_stays_capped() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        bp.record_backpressure();
        for i in 0..800u32 {
            clock.advance(Duration::from_millis(125));
            if i % 2 == 1 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
            assert!(
                bp.state().permits_max.is_some(),
                "low-rate 50% pressure reached unlimited at step {i}: {:?}",
                bp.state()
            );
        }
    }

    /// A lone signal long after the gate returned to unlimited is a fresh episode:
    /// the stale sustained-health clock must not suppress the boot.
    #[test]
    fn lone_signal_long_after_unlimited_boots_cap() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        bp.record_backpressure();
        for i in 1..=3000u32 {
            clock.advance(Duration::from_millis(20));
            if i % 20 == 0 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
        }
        assert_eq!(bp.state().permits_max, None, "must be unlimited first");
        clock.advance(Duration::from_secs(3600));
        bp.record_backpressure();
        assert!(bp.state().permits_max.is_some(), "{:?}", bp.state());
    }

    /// After phase 3 returns to unlimited the sustained-health clock is left set. A
    /// fresh burst of *consecutive* 503s there is real pressure, not a lone trickle
    /// signal: it must clear the clock so the boot caps the gate again — otherwise
    /// severity goes Severe while the gate stays unlimited (the boot is suppressed by
    /// the still-running clock and scaling an unlimited cap does nothing).
    #[test]
    fn consecutive_signals_while_unlimited_clear_the_healthy_clock_and_recap() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        // Cap, then recover all the way to unlimited via a low-ratio trickle.
        bp.record_backpressure();
        for i in 1..=3000u32 {
            clock.advance(Duration::from_millis(20));
            if i % 20 == 0 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
        }
        assert_eq!(bp.state().permits_max, None, "must be unlimited first");
        // A fresh burst of consecutive 503s while unlimited must re-cap the gate: the
        // first signal keeps the stale clock (lone-signal exemption), the second clears
        // it, and the third boots the cap.
        bp.record_backpressure();
        bp.record_backpressure();
        bp.record_backpressure();
        let s = bp.state();
        assert!(
            s.permits_max.is_some(),
            "consecutive 503s while unlimited must boot a fresh cap: {s:?}"
        );
        assert_eq!(s.severity, BackpressureSeverity::Severe, "{s:?}");
    }

    /// A severe signal already shrinks by SEVERE_FACTOR; the rate-limited soft shrink
    /// must not also fire on the same signal just because SOFT_DECREASE_INTERVAL
    /// elapsed. Three consecutive signals one second apart must produce
    /// 12 -> 9 -> 5, not 12 -> 9 -> 4 (both factors on the third signal).
    #[test]
    fn severe_signals_shrink_once_per_signal_not_twice() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        bp.record_backpressure();
        assert_eq!(
            bp.state().permits_max,
            Some((INITIAL_MAX as f64 * SOFT_FACTOR).ceil() as u32) // 16 * 0.7 = 12
        );
        clock.advance(SOFT_DECREASE_INTERVAL + Duration::from_millis(1));
        bp.record_backpressure();
        assert_eq!(
            bp.state().permits_max,
            Some(((INITIAL_MAX as f64 * SOFT_FACTOR).ceil() * SOFT_FACTOR).ceil() as u32) // 9
        );
        clock.advance(SOFT_DECREASE_INTERVAL + Duration::from_millis(1));
        bp.record_backpressure(); // third consecutive: severe
        assert_eq!(bp.severity(), BackpressureSeverity::Severe);
        assert_eq!(
            bp.state().permits_max,
            Some(
                (((INITIAL_MAX as f64 * SOFT_FACTOR).ceil() * SOFT_FACTOR).ceil() * SEVERE_FACTOR)
                    .ceil() as u32,
            ), // 9 * 0.5 = 5
            "a severe signal must apply SEVERE_FACTOR only, not SEVERE_FACTOR * SOFT_FACTOR"
        );
    }

    /// A well-sampled window whose backpressure ratio is NOT low (e.g. alternating
    /// 503s and successes, where no two signals are consecutive so the clock is never
    /// cleared per-signal) must invalidate the sustained-health stretch and resume
    /// throttling — not keep growing the cap toward unlimited while the cluster fails
    /// half its requests.
    #[test]
    fn worsening_interleaved_pressure_invalidates_the_healthy_stretch() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        // Establish a low-ratio trickle long enough to start the healthy clock.
        bp.record_backpressure();
        for i in 1..=400u32 {
            clock.advance(Duration::from_millis(20));
            if i % 20 == 0 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
        }
        let cap_after_trickle = bp.state().permits_max.unwrap();
        // Switch to alternating 503 / success (50% backpressure): never consecutive,
        // well sampled, high ratio. The healthy stretch must be dropped and the cap
        // must stop growing toward unlimited.
        for _ in 0..40u32 {
            clock.advance(Duration::from_millis(50));
            bp.record_backpressure();
            clock.advance(Duration::from_millis(50));
            bp.record_healthy_hint();
        }
        let s = bp.state();
        assert!(
            s.permits_max.is_some(),
            "50% backpressure must not return the gate to unlimited: {s:?}"
        );
        assert!(
            s.permits_max.unwrap() <= cap_after_trickle,
            "the cap must not keep growing under 50% backpressure: {} -> {}",
            cap_after_trickle,
            s.permits_max.unwrap()
        );
    }

    /// Sparse traffic after a burst — one success every 3s — never fills a recovery
    /// window quickly, so severity decays by quietude alone once the burst's window has
    /// been judged. Reaching Healthy that way must still start the sustained-health
    /// clock, or phase 3 never returns to unlimited and the cap keeps growing forever.
    #[test]
    fn quiet_recovery_to_healthy_starts_the_clock_and_returns_to_unlimited() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        for _ in 0..8 {
            bp.record_backpressure();
        }
        assert_eq!(bp.severity(), BackpressureSeverity::Severe);
        for _ in 0..30u32 {
            clock.advance(Duration::from_secs(3));
            bp.record_healthy_hint();
        }
        let s = bp.state();
        assert_eq!(s.severity, BackpressureSeverity::Healthy, "{s:?}");
        assert_eq!(
            s.permits_max, None,
            "sparse healthy traffic that reaches Healthy must return to unlimited: {s:?}"
        );
    }

    /// A half-failing stream at one outcome every 3s makes every recovery check
    /// "quiet" (> DECAY_QUIET since the last signal). While capped, the quiet clause
    /// must not decay severity on the strength of an undersampled window that still
    /// carries unjudged signals, or the gate walks back to unlimited under 50% failure.
    #[test]
    fn low_rate_half_failing_stream_while_capped_never_goes_unlimited() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        for _ in 0..8 {
            bp.record_backpressure();
        }
        for i in 0..400u32 {
            clock.advance(Duration::from_secs(3));
            if i % 2 == 0 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
            assert!(bp.state().permits_max.is_some(), "went unlimited at {i}");
        }
        assert_ne!(bp.severity(), BackpressureSeverity::Healthy);
    }

    /// Same stream after phase 3 has returned to unlimited: the carried-over window
    /// must survive quiet checks until it is sampled, so the half-failing stream
    /// clears the sustained-health clock and re-caps the gate.
    #[test]
    fn low_rate_half_failing_stream_while_unlimited_recaps() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        bp.record_backpressure();
        for _ in 0..40u32 {
            clock.advance(Duration::from_secs(1));
            bp.record_healthy_hint();
        }
        assert_eq!(bp.state().permits_max, None, "precondition: unlimited");
        for i in 0..200u32 {
            clock.advance(Duration::from_secs(3));
            if i % 2 == 0 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
        }
        assert!(
            bp.state().permits_max.is_some(),
            "a 50% stream must re-cap: {:?}",
            bp.state()
        );
    }

    /// An already-Healthy capped gate whose carried window holds unjudged
    /// backpressure must not grow to unlimited before that window is judged.
    #[test]
    fn healthy_capped_gate_does_not_go_unlimited_with_unjudged_pressure() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        bp.record_backpressure();
        for _ in 0..10u32 {
            clock.advance(Duration::from_secs(1));
            bp.record_healthy_hint();
        }
        assert!(bp.state().permits_max.is_some(), "precondition: capped");
        for i in 0..200u32 {
            clock.advance(Duration::from_secs(3));
            if i % 2 == 0 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
            assert!(bp.state().permits_max.is_some(), "went unlimited at {i}");
        }
    }

    /// After recovery to unlimited, a 50% stream slower than WINDOW_IDLE_RESET must
    /// not keep the sustained-health tolerance alive via idle resets.
    #[test]
    fn slow_half_failing_stream_after_idle_resets_recaps() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        bp.record_backpressure();
        for _ in 0..40u32 {
            clock.advance(Duration::from_secs(1));
            bp.record_healthy_hint();
        }
        assert_eq!(bp.state().permits_max, None, "precondition: unlimited");
        for i in 0..20u32 {
            clock.advance(Duration::from_secs(12));
            if i % 2 == 0 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
        }
        assert!(
            bp.state().permits_max.is_some(),
            "a slow 50% stream must re-cap: {:?}",
            bp.state()
        );
    }

    /// A window can be quiet AND well-sampled at once (a burst of outcomes, then >
    /// DECAY_QUIET of silence before the next success). When its backpressure ratio is
    /// high, the sampled ratio is the fresher evidence: the check must invalidate the
    /// healthy stretch and must NOT decay severity on the quiet clause in the same
    /// breath.
    #[test]
    fn a_quiet_but_high_ratio_window_does_not_decay() {
        let clock = Arc::new(super::super::clock::ManualClock::new());
        let bp = BackpressureManager::new(BackpressureProfile::Balanced, clock.clone());
        // Cap the gate and get the healthy clock running via a low-ratio trickle.
        bp.record_backpressure();
        for i in 1..=400u32 {
            clock.advance(Duration::from_millis(20));
            if i % 20 == 0 {
                bp.record_backpressure();
            } else {
                bp.record_healthy_hint();
            }
        }
        assert_eq!(bp.severity(), BackpressureSeverity::Healthy);
        // A burst of 20 alternating 503s / successes inside one window (50% ratio,
        // well sampled, never consecutive), then 3s of quiet so the next recovery
        // check sees a window that is both quiet and high-ratio.
        for _ in 0..10u32 {
            bp.record_backpressure();
            bp.record_healthy_hint();
        }
        clock.advance(DECAY_QUIET + Duration::from_secs(1));
        bp.record_healthy_hint();
        let s = bp.state();
        assert_ne!(
            s.severity,
            BackpressureSeverity::Healthy,
            "a quiet but high-ratio window must drop severity out of Healthy, not keep it: {s:?}"
        );
        assert!(
            s.permits_max.is_some(),
            "the gate must stay capped under sampled high-ratio pressure: {s:?}"
        );
    }
}
