//! The HTTP transport pool adapter (decision `transport.pool-overflow`, #401).
//!
//! The kernel ([`contract::TransportPool`]) decides; this module only carries out its
//! answers:
//!
//! - **Admission.** Every REST call the SDK makes on its own HTTP client runs inside
//!   [`TransportPool::admit`]. The kernel admits it, asks it to wait (`block`, up to the
//!   configured deadline) or rejects it ([`CamundaError::Backpressure`]). Admitted calls
//!   never exceed the wire capacity, so no call waits unseen in the HTTP library's queue.
//! - **Connections.** The SDK's HTTP client is built with [`ConnectGateLayer`]: it opens a
//!   connection only when the kernel granted one (`New_Connection`, i.e. every open
//!   connection was busy). Otherwise the call reuses a kept-alive connection. Without the
//!   gate, reqwest (hyper) starts a speculative connect whenever its idle pool is
//!   momentarily empty, which is how a burst of 32 calls ended up on 36 sockets.
//!   A connect the kernel did not grant waits, with no timeout, for a connection returning
//!   to the idle pool; it opens a replacement only when nothing on the wire can return one.
//!   A granted connect holds its slot until it finishes, also when the HTTP library moves
//!   it to the background. Idle sockets are then left to the library's idle pool
//!   (`pool_max_idle_per_host` = the cap): a kept-alive socket closing is not observable
//!   through reqwest, so the number of idle sockets is bounded by that setting, not counted.
//! - **Timing.** Each call's `queuedMs` (admission to bytes on the wire) and `serverMs`
//!   (bytes on the wire to response) come from [`contract::split_timing`]; they are logged
//!   at `debug` and the last ones are kept in [`TransportPoolStats`].
//!
//! - **Streaming bodies.** A call that returns a [`reqwest::Response`] for the caller to
//!   read (document and resource downloads) keeps its admission until the body is read to
//!   its end, fails, or is dropped: the HTTP/1.1 connection carries the body until then.
//!   The response is rebuilt around a body that owns the release, keeping its URL, status,
//!   headers, version and extensions.
//! - **Probe answers.** `answer_probe` is admitted through a second, small pool
//!   ([`ANSWER_POOL_MAX_IN_FLIGHT`] calls and connections) with its own HTTP client, so an
//!   answer always progresses (also at a main cap of 1).
//! - **Awaiting probe creations.** `create_probe` holds its admission until its probe is
//!   answered, so it is admitted through the awaiting pool (below): the activation that
//!   collects the probe goes through the main pool, which it never fills.
//! - **Awaiting creates.** A REST `create_process_instance` with `await_completion` holds
//!   its admission until the instance finishes, so it is admitted through a third pool,
//!   sized like the main one, with its own HTTP client: the jobs it waits on are activated
//!   and completed through the main pool, which it never fills. The client's total socket
//!   limit is the sum of the three caps.
//! - **Known limitation: terminal job commands under fail-fast.** A REST worker's
//!   activation long poll and its job completions share the main pool. With
//!   `CAMUNDA_SDK_HTTP_POOL_OVERFLOW=fail-fast` and a small cap, a completion issued while
//!   the poll holds every slot is rejected locally with a backpressure error; the worker
//!   logs it and the job is redelivered after its timeout. Use the default `block`
//!   overflow or a cap above the number of concurrent long polls. The behaviour is
//!   tracked in the shared contract:
//!   <https://github.com/camunda/orchestration-cluster-api-ada/issues/124>.
//! - **One origin.** The pools' HTTP clients do not follow a redirect to another origin:
//!   the HTTP library keys idle connections by origin, so a socket to another one would go
//!   uncounted. Such a call fails after its first hop was sent.
//!
//! The admission lease travels with the call as a task-local, so the connector (which
//! reqwest polls inside the calling task) knows which call a connect is for.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::time::Instant;

use tokio::sync::Notify;

use super::clock::Clock;
use super::config::{PoolOverflow, TransportPoolConfig};
use super::contract::{self, InitiationAdmission, InitiationOverflow};
use super::errors::{CamundaError, Result};

/// How many scheduler turns an ungranted connect yields, once nothing on the wire can return
/// a connection, before it goes ahead as a replacement. A call that just finished hands its
/// connection back to the HTTP library's idle pool within a few turns; when it lands, the
/// library takes it and drops this connect. Counted in turns, not time: no timer decides
/// whether a connection closed.
const RETURN_TURNS: u32 = 16;

/// Streams per connection: the SDK speaks HTTP/1.1 (every client it builds is `http1_only`).
const STREAMS_PER_CONNECTION: u32 = 1;

/// The in-flight cap (and connection count) of the probe-answer pool. Answers are short,
/// one per pending probe the caller answers, so a few connections keep them moving.
pub(crate) const ANSWER_POOL_MAX_IN_FLIGHT: u32 = 4;

tokio::task_local! {
    static CURRENT: Arc<Lease>;
}

/// One admitted call.
#[derive(Debug)]
pub(crate) struct Lease {
    pool: Arc<TransportPool>,
    /// The admission moved to a streaming response body: the call's scope no longer
    /// releases it.
    held_by_body: AtomicBool,
    admitted_at: Instant,
    sent_at: Mutex<Option<Instant>>,
    done: AtomicBool,
    finished: Notify,
    /// A lease-bound job-command retry's send cut-off (epoch millis), bound by
    /// [`bind_send_cutoff`]: a connect still waiting for its grant then never goes out past
    /// it. `i64::MAX` when the call has none.
    send_stop_ms: AtomicI64,
    /// The kernel counts this call as orphaned: its connect found the kept-alive
    /// connection closed and its replacement has not opened. Its release then frees no
    /// stream (`Pool_Release` on a closed connection), so the orphan count never lands on
    /// another active call.
    orphaned: AtomicBool,
    /// The call's last poll left its gated connect pending in the call's task: no
    /// connection has been handed to the request yet. [`until_send_cutoff`] clears it before
    /// each poll; the connect gate sets it when it stays pending.
    connecting: AtomicBool,
}

impl Lease {
    fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    fn send_stop_ms(&self) -> Option<i64> {
        Some(self.send_stop_ms.load(Ordering::Acquire)).filter(|&s| s != i64::MAX)
    }

    /// Record when the request is handed to the wire. `overwrite`: a later, more precise
    /// boundary (its connection just opened) replaces an earlier estimate.
    fn mark_sent(&self, clock: &dyn Clock, overwrite: bool) {
        let mut sent = self.sent_at.lock().unwrap();
        if overwrite || sent.is_none() {
            *sent = Some(clock.now());
        }
    }
}

/// Mark the current call (if it runs inside [`TransportPool::admit`]) as handed to the
/// wire: it holds its request, its credentials and its admission. Returns the HTTP client
/// of the pool that admitted it, which must carry it; `None` outside an admitted call.
pub(crate) fn wire_client(clock: &dyn Clock) -> Option<reqwest::Client> {
    CURRENT
        .try_with(|lease| {
            lease.mark_sent(clock, false);
            lease.pool.wire_client.get().cloned()
        })
        .ok()
        .flatten()
}

/// Bind a lease-bound retry's send cut-off (epoch millis) to the current admitted call, so
/// time spent waiting for a connection cannot carry the request past it: the call's
/// connect fails with [`PastSendCutoff`] instead. A no-op outside an admitted call.
///
/// The connect gate alone does not cover a kept-alive connection: the HTTP library races
/// its idle-pool checkout against the gated connect, so a connection returned just after
/// the cut-off could carry the request out before the gated connect observes it. The call
/// is therefore also run under [`until_send_cutoff`], which drops the whole send once the
/// cut-off passes while no connection has been handed over yet.
pub(crate) fn bind_send_cutoff(stop_ms: i64) {
    let _ = CURRENT.try_with(|lease| lease.send_stop_ms.store(stop_ms, Ordering::Release));
}

/// Run `send` (one REST attempt inside an admitted call) so that it never goes out past
/// the call's send cut-off ([`bind_send_cutoff`]), whether on a new connection or a
/// kept-alive one from the idle pool.
///
/// Before each poll of `send`, if the cut-off has passed and the previous poll left the
/// call's connect pending (so no connection was handed to the request), `send` is dropped
/// and [`PastSendCutoff`] returned: the checkout and the hand-over to the connection both
/// happen while `send` is polled, so nothing can carry the request out after that. A
/// timer, armed only while the connect is pending, wakes the call at the cut-off. Once a
/// connection was handed over (the request is ready for the wire and no connect is
/// pending) the timer is dropped, so it never runs (or moves the clock) while the request
/// awaits its response. The check is never switched off: if a later poll leaves a connect
/// pending again, the cut-off applies again. Outside an admitted call, or with no cut-off
/// bound, it is `send` unchanged.
pub(crate) async fn until_send_cutoff<F: Future>(
    send: F,
) -> std::result::Result<F::Output, PastSendCutoff> {
    let Ok(lease) = CURRENT.try_with(|l| l.clone()) else {
        return Ok(send.await);
    };
    let clock = lease.pool.clock.clone();
    tokio::pin!(send);
    // The timer for the cut-off it was made for; `None` once it fired.
    let mut timer: Option<(i64, Option<Timer<'_>>)> = None;
    std::future::poll_fn(|cx| {
        // The previous poll left the connect pending: drop the send if the cut-off passed.
        // Checked before every poll, never latched off: a poll that returned pending with no
        // connect marked (the request looked handed over) does not prove the next poll
        // will not wait for a connection again.
        if past_cutoff(&lease, clock.as_ref(), cx, &mut timer) {
            lease.connecting.store(false, Ordering::Release);
            return Poll::Ready(Err(PastSendCutoff));
        }
        lease.connecting.store(false, Ordering::Release);
        let polled = send.as_mut().poll(cx);
        if polled.is_pending() {
            if lease.connecting.load(Ordering::Acquire) {
                // Still waiting for a connection: arm the timer (or stop at once if the
                // cut-off passed meanwhile; nothing was handed over in this poll).
                if past_cutoff(&lease, clock.as_ref(), cx, &mut timer) {
                    lease.connecting.store(false, Ordering::Release);
                    return Poll::Ready(Err(PastSendCutoff));
                }
            } else {
                // No connect pending: the request has its connection. Drop the timer so it
                // never runs (or moves the clock) while the request awaits its response; it
                // is re-armed if a later poll waits for a connection again.
                timer = None;
            }
        }
        polled.map(Ok)
    })
    .await
}

/// The cut-off timer of [`until_send_cutoff`].
type Timer<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// While `lease`'s connect is pending: `true` once its send cut-off passed. Otherwise the
/// timer is armed to wake the call at the cut-off. Loops so the cut-off is re-checked
/// after the timer fires: polling the timer can itself move the clock past the cut-off
/// (a clock whose sleep advances time). With no connect pending the timer is not polled.
fn past_cutoff<'a>(
    lease: &Lease,
    clock: &'a dyn Clock,
    cx: &mut Context<'_>,
    timer: &mut Option<(i64, Option<Timer<'a>>)>,
) -> bool {
    while let Some(stop) = lease.send_stop_ms() {
        if !lease.connecting.load(Ordering::Acquire) {
            return false;
        }
        let now = wall_millis(clock);
        if stop <= now {
            return true;
        }
        if timer.as_ref().map(|t| t.0) != Some(stop) {
            let wait = std::time::Duration::from_millis(
                u64::try_from(stop.saturating_sub(now)).unwrap_or(0),
            );
            *timer = Some((stop, Some(clock.sleep(wait))));
        }
        let fired = match timer.as_mut() {
            Some((_, slot @ Some(_))) => {
                let ready = slot
                    .as_mut()
                    .is_some_and(|t| t.as_mut().poll(cx).is_ready());
                if ready {
                    *slot = None;
                }
                ready
            }
            _ => false,
        };
        if !fired {
            return false;
        }
    }
    false
}

/// The clock's wall time in epoch milliseconds.
fn wall_millis(clock: &dyn Clock) -> i64 {
    clock
        .now_wall()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Releases one admission when dropped, unless it moved to a response body.
struct ReleaseGuard {
    lease: Arc<Lease>,
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        self.lease.pool.release(&self.lease);
    }
}

impl std::fmt::Debug for ReleaseGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReleaseGuard")
    }
}

/// A response body that holds its call's admission until it ends, fails or is dropped.
#[derive(Debug)]
struct GuardedBody {
    inner: reqwest::Body,
    guard: Option<ReleaseGuard>,
}

impl GuardedBody {
    /// Hold `lease`'s admission until `inner` is done; an already-ended body (e.g. an empty
    /// one) frees it at once.
    fn new(inner: reqwest::Body, lease: Arc<Lease>) -> Self {
        let guard = ReleaseGuard { lease };
        let guard = (!http_body::Body::is_end_stream(&inner)).then_some(guard);
        GuardedBody { inner, guard }
    }
}

impl http_body::Body for GuardedBody {
    type Data = bytes::Bytes;
    type Error = reqwest::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if matches!(polled, Poll::Ready(None) | Poll::Ready(Some(Err(_))))
            || (polled.is_ready() && self.inner.is_end_stream())
        {
            // The body is done with its connection (it ended, failed, or reports its end
            // with its last frame): free the admission now, not on a later poll that a
            // reader who stops at the known length never makes.
            self.guard = None;
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// Keep the current call's admission until `response`'s body is read to its end, fails or
/// is dropped. Outside an admitted call the response is returned unchanged.
pub(crate) fn hold_until_body_done(response: reqwest::Response) -> reqwest::Response {
    let Ok(lease) = CURRENT.try_with(|l| l.clone()) else {
        return response;
    };
    if lease.is_done() || lease.held_by_body.swap(true, Ordering::AcqRel) {
        return response;
    }
    let url = response.url().clone();
    let (mut parts, body) = http::Response::<reqwest::Body>::from(response).into_parts();
    // `From<http::Response>` reads the URL from an extension only reqwest's builder
    // extension can set.
    let (url_parts, ()) = {
        use reqwest::ResponseBuilderExt;
        http::Response::builder()
            .url(url)
            .body(())
            .expect("an empty response builder is valid")
            .into_parts()
    };
    parts.extensions.extend(url_parts.extensions);
    let body = GuardedBody::new(body, lease);
    reqwest::Response::from(http::Response::from_parts(parts, reqwest::Body::wrap(body)))
}

/// A snapshot of a client's transport pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct TransportPoolStats {
    /// The in-flight cap (`CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT`).
    pub max_in_flight: u32,
    /// The most connections the pool opens (sized from the cap).
    pub max_connections: u32,
    /// REST calls on the wire now.
    pub in_flight: u32,
    /// Connections the kernel counts as open.
    pub open_connections: u32,
    /// Connections opened to replace a lost one.
    pub reconnects: u64,
    /// Connects the kernel granted (a new connection for a call that found every open
    /// connection busy).
    pub connects_granted: u64,
    /// Connects that went ahead without a grant (a kept-alive connection closed unseen).
    pub connects_ungranted: u64,
    /// Calls that waited for room (`block`).
    pub waited: u64,
    /// Calls rejected at the cap (`fail-fast`, or `block` past its deadline).
    pub rejected: u64,
    /// The last finished call's admission-to-wire time, in milliseconds.
    pub last_queued_ms: u64,
    /// The last finished call's wire-to-response time, in milliseconds.
    pub last_server_ms: u64,
}

/// Connection grants shared by the pool and the connector.
#[derive(Debug, Default)]
pub(crate) struct Grants {
    available: Mutex<u64>,
    granted: Notify,
    connects_granted: AtomicU64,
    connects_ungranted: AtomicU64,
    /// Admitted calls whose connect waits without a grant.
    ungranted_waiting: std::sync::atomic::AtomicU32,
    /// Woken when a call releases its admission (its connection returns to the idle pool).
    returned: Notify,
}

impl Grants {
    fn grant(&self) {
        *self.available.lock().unwrap() += 1;
        self.connects_granted.fetch_add(1, Ordering::Relaxed);
        self.granted.notify_one();
    }

    fn try_take(&self) -> bool {
        let mut n = self.available.lock().unwrap();
        if *n > 0 {
            *n -= 1;
            true
        } else {
            false
        }
    }
}

#[derive(Debug)]
struct Counters {
    waited: u64,
    rejected: u64,
    last: contract::CallTiming,
}

impl Default for Counters {
    fn default() -> Self {
        Counters {
            waited: 0,
            rejected: 0,
            last: contract::split_timing(0, 0, 0),
        }
    }
}

/// Adapter reconciliation (the shared kernel has no event for it): a connect granted by
/// `Pool_Acquire` never opened (it failed), so the connection the kernel counted for it is
/// not open. Clamps at 0.
fn connect_abandoned(k: &mut contract::TransportPool) {
    k.open = k.open.saturating_sub(1);
}

/// Adapter reconciliation (the shared kernel has no event for it): the replacement for a
/// kept-alive connection found closed while idle opened outside a grant. No-op when every
/// connection slot is already open.
/// Returns whether the reconnecting call stopped counting as orphaned.
fn replacement_opened(k: &mut contract::TransportPool) -> bool {
    if k.open < k.connections {
        k.open += 1;
        if k.lost > 0 {
            k.lost -= 1;
            k.reconnects = k.reconnects.saturating_add(1);
        }
        // The reconnecting call is live again on its replacement.
        let was = k.orphaned;
        k.orphaned = k.orphaned.saturating_sub(1);
        return was > k.orphaned;
    }
    false
}

/// The per-client transport pool: the kernel plus its waiters.
#[derive(Debug)]
pub(crate) struct TransportPool {
    kernel: Mutex<contract::TransportPool>,
    counters: Mutex<Counters>,
    released: Notify,
    grants: Arc<Grants>,
    clock: Arc<dyn Clock>,
    origin: Instant,
    /// The HTTP client that carries this pool's calls (built with its connect gate).
    wire_client: OnceLock<reqwest::Client>,
}

impl TransportPool {
    /// A pool sized from the configured in-flight cap (`Make_Transport_Pool`).
    pub(crate) fn new(config: &TransportPoolConfig, clock: Arc<dyn Clock>) -> Self {
        let overflow = match config.overflow {
            PoolOverflow::Block => InitiationOverflow::Block,
            PoolOverflow::FailFast => InitiationOverflow::FailFast,
        };
        let kernel = contract::TransportPool::from_cap(
            config.max_in_flight,
            STREAMS_PER_CONNECTION,
            overflow,
            config.max_wait_ms,
        );
        let origin = clock.now();
        TransportPool {
            kernel: Mutex::new(kernel),
            counters: Mutex::default(),
            released: Notify::new(),
            grants: Arc::default(),
            clock,
            origin,
            wire_client: OnceLock::new(),
        }
    }

    /// Set the HTTP client that carries this pool's calls. The first one set wins.
    pub(crate) fn set_wire_client(&self, client: reqwest::Client) {
        let _ = self.wire_client.set(client);
    }

    /// The most connections the pool opens: also the HTTP client's idle-pool size.
    pub(crate) fn max_connections(&self) -> u32 {
        self.kernel.lock().unwrap().connections
    }

    /// The connector layer that opens only granted connections.
    pub(crate) fn connect_gate(self: &Arc<Self>) -> ConnectGateLayer {
        // Weak: the pool owns the HTTP client this layer is built into.
        ConnectGateLayer {
            pool: Arc::downgrade(self),
        }
    }

    /// `Pool_Connection_Closed` for a kept-alive connection found closed while idle.
    /// Returns whether the kernel now counts a call as orphaned by the close.
    fn idle_connection_lost(&self) -> bool {
        let mut k = self.kernel.lock().unwrap();
        let before = k.orphaned;
        k.connection_closed(0);
        k.orphaned > before
    }

    /// A granted connect failed: the
    /// connection the kernel counted for it is not open.
    fn connect_abandoned(&self) {
        connect_abandoned(&mut self.kernel.lock().unwrap());
    }

    /// The ungranted replacement for an idle connection found closed opened.
    fn replacement_opened(&self) -> bool {
        replacement_opened(&mut self.kernel.lock().unwrap())
    }

    pub(crate) fn stats(&self) -> TransportPoolStats {
        let k = *self.kernel.lock().unwrap();
        let c = self.counters.lock().unwrap();
        TransportPoolStats {
            max_in_flight: k.cap,
            max_connections: k.connections,
            in_flight: k.in_flight,
            open_connections: k.open,
            reconnects: u64::from(k.reconnects),
            connects_granted: self.grants.connects_granted.load(Ordering::Relaxed),
            connects_ungranted: self.grants.connects_ungranted.load(Ordering::Relaxed),
            waited: c.waited,
            rejected: c.rejected,
            last_queued_ms: c.last.queued_ms,
            last_server_ms: c.last.server_ms,
        }
    }

    fn ms(&self, at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(self.origin).as_millis()).unwrap_or(u64::MAX)
    }

    /// `Pool_Acquire`, waiting while the kernel says `wait`.
    async fn acquire(self: &Arc<Self>) -> Result<Arc<Lease>> {
        let start = self.clock.now();
        let mut counted_wait = false;
        loop {
            let notified = self.released.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // Until the kernel has said `wait`, the call has not waited for capacity: a
            // clock tick before the first attempt must not reject a zero-wait `Block`.
            let waited = if counted_wait {
                self.ms(self.clock.now()) - self.ms(start)
            } else {
                0
            };
            let (admission, new_connection, max_wait_ms) = {
                let mut k = self.kernel.lock().unwrap();
                let (a, n) = k.acquire(waited);
                (a, n, k.max_wait_ms)
            };
            match admission {
                InitiationAdmission::Admitted => {
                    if new_connection {
                        self.grants.grant();
                    }
                    return Ok(Arc::new(Lease {
                        pool: self.clone(),
                        held_by_body: AtomicBool::new(false),
                        admitted_at: self.clock.now(),
                        sent_at: Mutex::new(None),
                        done: AtomicBool::new(false),
                        finished: Notify::new(),
                        send_stop_ms: AtomicI64::new(i64::MAX),
                        orphaned: AtomicBool::new(false),
                        connecting: AtomicBool::new(false),
                    }));
                }
                InitiationAdmission::Rejected => {
                    if counted_wait {
                        // A release may have woken this call just as its wait ran out: pass
                        // that wake on, or a younger waiter sleeps while capacity is free.
                        self.released.notify_one();
                    }
                    self.counters.lock().unwrap().rejected += 1;
                    return Err(CamundaError::Backpressure(format!(
                        "transport pool full: {} REST calls in flight (CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT); \
                         waited {waited}ms",
                        self.kernel.lock().unwrap().cap
                    )));
                }
                InitiationAdmission::Wait => {
                    if !counted_wait {
                        counted_wait = true;
                        self.counters.lock().unwrap().waited += 1;
                    }
                    let remaining = Duration::from_millis(max_wait_ms.saturating_sub(waited));
                    tokio::select! {
                        _ = notified => {}
                        _ = self.clock.sleep(remaining) => {}
                    }
                }
            }
        }
    }

    fn release(&self, lease: &Lease) {
        if lease.done.swap(true, Ordering::AcqRel) {
            return;
        }
        // A call whose replacement connect failed or was cancelled is still the orphan
        // the kernel counted for the idle close: release it as such.
        let orphaned = lease.orphaned.swap(false, Ordering::AcqRel);
        self.kernel.lock().unwrap().release(orphaned);
        lease.finished.notify_waiters();
        self.released.notify_one();
        self.grants.returned.notify_waiters();
        let responded_at = self.clock.now();
        let sent_at = lease.sent_at.lock().unwrap().unwrap_or(lease.admitted_at);
        let timing = contract::split_timing(
            self.ms(lease.admitted_at),
            self.ms(sent_at),
            self.ms(responded_at),
        );
        tracing::debug!(
            queued_ms = timing.queued_ms,
            server_ms = timing.server_ms,
            "REST call finished"
        );
        self.counters.lock().unwrap().last = timing;
    }

    /// Run one REST call (one attempt) under the pool: admit it, run `call` with its lease
    /// in scope, and release it when `call` finishes or is dropped -- or, when `call`
    /// handed its admission to a response body ([`hold_until_body_done`]), when that body
    /// is done. A call already inside a scope this pool admitted runs as part of that call;
    /// a call inside another pool's scope (another client's, e.g. a clock-control client
    /// called while a lease-bound connect waits) is admitted here in a scope of its own, so
    /// it takes this pool's admission and runs on this pool's HTTP client.
    pub(crate) async fn admit<Fut: Future>(self: &Arc<Self>, call: Fut) -> Result<Fut::Output> {
        if CURRENT
            .try_with(|lease| Arc::ptr_eq(&lease.pool, self))
            .unwrap_or(false)
        {
            return Ok(call.await);
        }
        let lease = self.acquire().await?;
        /// Releases the admission when the call's scope ends, unless a body took it.
        struct ScopeRelease(Arc<Lease>);
        impl Drop for ScopeRelease {
            fn drop(&mut self) {
                if !self.0.held_by_body.load(Ordering::Acquire) {
                    self.0.pool.release(&self.0);
                }
            }
        }
        let _release = ScopeRelease(lease.clone());
        Ok(CURRENT.scope(lease, call).await)
    }
}

/// A connector layer that opens a connection only when the transport pool granted one.
#[derive(Debug, Clone)]
pub(crate) struct ConnectGateLayer {
    pool: std::sync::Weak<TransportPool>,
}

impl<S> tower_layer::Layer<S> for ConnectGateLayer {
    type Service = ConnectGate<S>;

    fn layer(&self, inner: S) -> ConnectGate<S> {
        ConnectGate {
            inner,
            pool: self.pool.clone(),
        }
    }
}

/// See [`ConnectGateLayer`].
#[derive(Debug, Clone)]
pub(crate) struct ConnectGate<S> {
    inner: S,
    pool: std::sync::Weak<TransportPool>,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The call this connect was started for no longer waits for it: it got a kept-alive
/// connection (the HTTP library moved the connect to the background) or it finished.
#[derive(Debug)]
struct NotNeeded;

impl std::fmt::Display for NotNeeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("connect not needed: the call got a kept-alive connection")
    }
}

impl std::error::Error for NotNeeded {}

/// The call's send cut-off ([`bind_send_cutoff`]) passed while its connect waited: the
/// request was never sent.
#[derive(Debug)]
pub(crate) struct PastSendCutoff;

impl std::fmt::Display for PastSendCutoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("connect abandoned: the job-command retry's lease cut-off passed")
    }
}

impl std::error::Error for PastSendCutoff {}

impl<S, R> tower_service::Service<R> for ConnectGate<S>
where
    S: tower_service::Service<R, Error = BoxError> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Response: Send + 'static,
    R: Send + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = std::result::Result<S::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<std::result::Result<(), BoxError>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: R) -> Self::Future {
        // Use the service that was polled ready; leave a fresh clone in its place.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        // reqwest polls the connector inside the calling task, so the call's lease is in
        // scope here. A connect outside any admitted call is not the pool's to gate.
        let lease = CURRENT.try_with(|l| l.clone()).ok();
        let pool = self.pool.upgrade();
        // Marks the call as still waiting for a connection while this connect stays
        // pending in the call's task (see `until_send_cutoff`).
        let marker = lease
            .clone()
            .filter(|l| pool.as_ref().is_some_and(|p| Arc::ptr_eq(&l.pool, p)));
        let mut connect = Box::pin(async move {
            let (Some(lease), Some(pool)) = (lease, pool) else {
                return inner.call(req).await;
            };
            if !Arc::ptr_eq(&lease.pool, &pool) {
                // Another pool's call: admitting through `admit` scopes a call to the pool
                // whose client carries it, so this connect is not this pool's to gate.
                return inner.call(req).await;
            }
            let granted = wait_for_grant(&pool, &lease).await?;
            /// Reconciles a granted connect whose future is dropped before it finishes
            /// (the call was cancelled, not moved to the background): the connection the
            /// kernel counted for the grant never opens.
            struct GrantGuard<'a>(Option<&'a TransportPool>);
            impl Drop for GrantGuard<'_> {
                fn drop(&mut self) {
                    if let Some(pool) = self.0.take() {
                        pool.connect_abandoned();
                    }
                }
            }
            let mut guard = GrantGuard(granted.then_some(&*pool));
            // Once granted (or let through as a replacement), the connect runs to its end
            // even if the HTTP library moves it to the background: the kernel already
            // counts that connection, so the socket it opens is the one it accounts for
            // and lands in the idle pool for the next call. Dropping it mid-connect would
            // waste a socket the server may already have accepted.
            let outcome = inner.call(req).await;
            // The connect finished either way: the guard's job is done.
            guard.0 = None;
            match outcome {
                Ok(conn) => {
                    // A lease-bound retry whose cut-off passed while it connected is never
                    // sent: by then another worker may hold the job. The opened socket is
                    // dropped, so the connection counted for it is not open.
                    if in_call(&lease)
                        && lease
                            .send_stop_ms()
                            .is_some_and(|stop| stop <= wall_millis(pool.clock.as_ref()))
                    {
                        if granted {
                            pool.connect_abandoned();
                        }
                        return Err(Box::new(PastSendCutoff));
                    }
                    if !granted {
                        // The replacement for the idle connection found closed is open now.
                        if pool.replacement_opened() {
                            lease.orphaned.store(false, Ordering::Release);
                        }
                    }
                    // The request goes on the wire only now that its connection is open:
                    // connect time is client-side, not server time.
                    if in_call(&lease) && !lease.is_done() {
                        lease.mark_sent(pool.clock.as_ref(), true);
                    }
                    Ok(conn)
                }
                Err(e) => {
                    if granted {
                        // The connection the kernel counted for this grant never opened.
                        pool.connect_abandoned();
                    }
                    Err(e)
                }
            }
        });
        Box::pin(std::future::poll_fn(move |cx| {
            let out = connect.as_mut().poll(cx);
            if out.is_pending() {
                if let Some(lease) = marker.as_ref().filter(|l| in_call(l)) {
                    lease.connecting.store(true, Ordering::Release);
                }
            }
            out
        }))
    }
}

/// Whether the future being polled is still part of `lease`'s call. The HTTP library moves a
/// connect it no longer needs to a background task, where the call's task-local is absent.
fn in_call(lease: &Arc<Lease>) -> bool {
    CURRENT
        .try_with(|current| Arc::ptr_eq(current, lease))
        .unwrap_or(false)
}

/// Wait until the pool grants this connect. Fails with [`NotNeeded`] once the call no
/// longer waits for it, so an ungranted connect never opens a socket in the background.
///
/// An ungranted connect waits, with no timeout, for a connection returning to the idle pool
/// (the HTTP library then drops this connect) or for a grant. It goes ahead as the
/// replacement for a kept-alive connection closed while idle only when nothing can return
/// one: every admitted call is itself waiting for an ungranted connect, and a few scheduler
/// turns passed for a just-released connection to land.
async fn wait_for_grant(
    pool: &TransportPool,
    lease: &Arc<Lease>,
) -> std::result::Result<bool, BoxError> {
    let grants = &pool.grants;
    /// Counts this connect among the ungranted waiters while it waits.
    struct Waiting<'a>(&'a Grants);
    impl Drop for Waiting<'_> {
        fn drop(&mut self) {
            self.0.ungranted_waiting.fetch_sub(1, Ordering::AcqRel);
        }
    }
    grants.ungranted_waiting.fetch_add(1, Ordering::AcqRel);
    let _waiting = Waiting(grants);
    let mut idle_turns = 0u32;
    loop {
        let granted = grants.granted.notified();
        let returned = grants.returned.notified();
        tokio::pin!(granted);
        tokio::pin!(returned);
        granted.as_mut().enable();
        returned.as_mut().enable();
        if !in_call(lease) || lease.is_done() {
            return Err(Box::new(NotNeeded));
        }
        // A lease-bound retry never opens a connection past its cut-off: by then another
        // worker may hold the job, and nothing fences this command.
        let stop_ms = lease.send_stop_ms();
        let remaining_ms =
            stop_ms.map(|stop| stop.saturating_sub(wall_millis(pool.clock.as_ref())));
        if remaining_ms.is_some_and(|r| r <= 0) {
            return Err(Box::new(PastSendCutoff));
        }
        if grants.try_take() {
            return Ok(true);
        }
        let in_flight = pool.kernel.lock().unwrap().in_flight;
        let waiting = grants.ungranted_waiting.load(Ordering::Acquire);
        if in_flight > waiting {
            // A call on the wire (or on a granted connect) returns a connection when it
            // finishes. A move to the background re-polls this future from the new task,
            // where the check above ends it.
            idle_turns = 0;
            let cutoff = async {
                match remaining_ms {
                    Some(r) => {
                        pool.clock
                            .sleep(std::time::Duration::from_millis(
                                u64::try_from(r).unwrap_or(0),
                            ))
                            .await
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = granted => {}
                _ = returned => {}
                _ = cutoff => {}
            }
            continue;
        }
        if idle_turns < RETURN_TURNS {
            idle_turns += 1;
            tokio::task::yield_now().await;
            continue;
        }
        grants.connects_ungranted.fetch_add(1, Ordering::Relaxed);
        if pool.idle_connection_lost() {
            lease.orphaned.store(true, Ordering::Release);
        }
        tracing::debug!("kept-alive connection closed while idle: opening its replacement");
        return Ok(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn pool(
        max_in_flight: u32,
        overflow: PoolOverflow,
        max_wait_ms: u64,
    ) -> Arc<TransportPool> {
        Arc::new(TransportPool::new(
            &TransportPoolConfig {
                max_in_flight,
                overflow,
                max_wait_ms,
            },
            crate::runtime::clock::live_clock(),
        ))
    }

    #[tokio::test]
    async fn fail_fast_rejects_at_the_cap_and_admits_after_release() {
        let p = pool(1, PoolOverflow::FailFast, 0);
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let (in_tx, in_rx) = tokio::sync::oneshot::channel::<()>();
        let p2 = p.clone();
        let first = tokio::spawn(async move {
            p2.admit(async move {
                in_tx.send(()).unwrap();
                hold_rx.await.unwrap();
            })
            .await
        });
        in_rx.await.unwrap();
        assert_eq!(p.stats().in_flight, 1);
        let err = p.admit(async {}).await.unwrap_err();
        assert!(matches!(err, CamundaError::Backpressure(_)), "{err:?}");
        assert_eq!(p.stats().rejected, 1);
        hold_tx.send(()).unwrap();
        first.await.unwrap().unwrap();
        p.admit(async {}).await.unwrap();
        let s = p.stats();
        assert_eq!(s.in_flight, 0);
        // One connection carried both calls: the second reused it.
        assert_eq!(s.open_connections, 1);
        assert_eq!(s.connects_granted, 1);
    }

    /// A call admitted by one pool that calls through another client's pool (e.g. a clock
    /// control client while a lease-bound connect waits) takes the other pool's admission
    /// and runs on that pool's HTTP client, not the outer call's.
    #[tokio::test]
    async fn a_nested_call_on_another_pool_is_admitted_there() {
        let outer = pool(1, PoolOverflow::FailFast, 0);
        let other = pool(1, PoolOverflow::FailFast, 0);
        let marker = reqwest::Client::new();
        other.set_wire_client(marker);
        let clock = crate::runtime::clock::live_clock();
        let (o, x) = (outer.clone(), other.clone());
        outer
            .admit(async move {
                assert_eq!(o.stats().in_flight, 1);
                x.admit(async {
                    assert_eq!(x.stats().in_flight, 1, "the other pool admits the call");
                    assert!(
                        CURRENT.with(|l| Arc::ptr_eq(&l.pool, &x)),
                        "the call runs in the other pool's scope"
                    );
                    assert!(wire_client(clock.as_ref()).is_some());
                })
                .await
                .unwrap();
                assert_eq!(x.stats().in_flight, 0);
                // The same pool still runs a nested call as part of the outer one.
                o.admit(async {}).await.unwrap();
            })
            .await
            .unwrap();
        assert_eq!(outer.stats().in_flight, 0);
    }

    #[tokio::test]
    async fn block_waits_for_a_release() {
        let p = pool(1, PoolOverflow::Block, 600_000);
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let (in_tx, in_rx) = tokio::sync::oneshot::channel::<()>();
        let p2 = p.clone();
        let first = tokio::spawn(async move {
            p2.admit(async move {
                in_tx.send(()).unwrap();
                hold_rx.await.unwrap();
            })
            .await
        });
        in_rx.await.unwrap();
        let p3 = p.clone();
        let second = tokio::spawn(async move { p3.admit(async { 7 }).await });
        tokio::task::yield_now().await;
        assert!(!second.is_finished());
        hold_tx.send(()).unwrap();
        first.await.unwrap().unwrap();
        assert_eq!(second.await.unwrap().unwrap(), 7);
        assert_eq!(p.stats().waited, 1);
        assert_eq!(p.stats().max_connections, 1);
    }

    #[tokio::test]
    async fn nested_admission_is_one_call() {
        let p = pool(1, PoolOverflow::FailFast, 0);
        let p2 = p.clone();
        let v = p
            .admit(async move { p2.admit(async { 3 }).await.unwrap() })
            .await
            .unwrap();
        assert_eq!(v, 3);
    }

    #[tokio::test]
    async fn the_pool_is_sized_from_the_cap() {
        let p = pool(32, PoolOverflow::Block, 1_000);
        assert_eq!(p.max_connections(), 32);
        assert_eq!(p.stats().max_in_flight, 32);
    }

    #[tokio::test]
    async fn a_connect_goes_only_with_a_grant_or_for_a_stalled_call() {
        let p = pool(2, PoolOverflow::Block, 1_000);
        let lease = p.acquire().await.unwrap();
        // The admission granted one connect: it goes at once.
        CURRENT
            .scope(lease.clone(), wait_for_grant(&p, &lease))
            .await
            .unwrap();
        // A connect moved out of its call (the library got a kept-alive connection) never
        // opens a socket.
        assert!(wait_for_grant(&p, &lease).await.is_err());
        assert_eq!(p.stats().open_connections, 1);
        // A connect its call still waits for, with no grant, means the kept-alive
        // connection was closed while idle: it goes ahead and the kernel learns the loss.
        CURRENT
            .scope(lease.clone(), wait_for_grant(&p, &lease))
            .await
            .unwrap();
        let s = p.stats();
        assert_eq!(s.connects_ungranted, 1);
        assert_eq!(s.open_connections, 0);
        p.release(&lease);
        // The next call is granted the replacement, counted as a reconnect.
        let next = p.acquire().await.unwrap();
        assert_eq!(p.stats().reconnects, 1);
        p.release(&next);
    }

    #[tokio::test]
    async fn an_ungranted_connect_waits_while_a_call_on_the_wire_can_return_its_connection() {
        let p = pool(2, PoolOverflow::Block, 1_000);
        let on_wire = p.acquire().await.unwrap();
        let waiter = p.acquire().await.unwrap();
        // Consume the grants: the waiter's connect has none.
        while p.grants.try_take() {}
        let connect = tokio::spawn({
            let (p, waiter) = (p.clone(), waiter.clone());
            async move {
                CURRENT
                    .scope(waiter.clone(), wait_for_grant(&p, &waiter))
                    .await
            }
        });
        for _ in 0..(RETURN_TURNS * 4) {
            tokio::task::yield_now().await;
        }
        assert!(
            !connect.is_finished(),
            "no timer lets an ungranted connect through"
        );
        assert_eq!(p.stats().connects_ungranted, 0);
        // The call on the wire finishes; its connection never lands (closed), so the
        // waiting connect becomes the replacement.
        p.release(&on_wire);
        assert!(!connect.await.unwrap().unwrap());
        assert_eq!(p.stats().connects_ungranted, 1);
        p.release(&waiter);
    }

    fn wall_now_ms() -> i64 {
        wall_millis(crate::runtime::clock::live_clock().as_ref())
    }

    #[tokio::test]
    async fn a_lease_bound_retry_waiting_for_a_connection_never_connects_past_its_cutoff() {
        // Cap 2: a long poll holds one connection, the other kept-alive connection closed
        // while idle. A within-lease retry's connect waits for the long poll's connection;
        // its cut-off passes first, so it must give up rather than open a socket late.
        let p = pool(2, PoolOverflow::Block, 1_000);
        let long_poll = p.acquire().await.unwrap();
        let retry = p.acquire().await.unwrap();
        while p.grants.try_take() {}
        let connect = tokio::spawn({
            let (p, retry) = (p.clone(), retry.clone());
            async move {
                CURRENT
                    .scope(retry.clone(), async {
                        bind_send_cutoff(wall_now_ms() + 50);
                        wait_for_grant(&p, &retry).await
                    })
                    .await
            }
        });
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), connect)
            .await
            .expect("the cut-off ends the wait")
            .unwrap()
            .unwrap_err();
        assert!(err.is::<PastSendCutoff>(), "{err:?}");
        assert_eq!(p.stats().connects_ungranted, 0);
        p.release(&long_poll);
        p.release(&retry);
    }

    #[tokio::test]
    async fn a_passed_cutoff_blocks_even_a_granted_or_replacement_connect() {
        let p = pool(2, PoolOverflow::Block, 1_000);
        let lease = p.acquire().await.unwrap();
        // A grant is available, but the cut-off already passed.
        let err = CURRENT
            .scope(lease.clone(), async {
                bind_send_cutoff(wall_now_ms() - 1);
                wait_for_grant(&p, &lease).await
            })
            .await
            .unwrap_err();
        assert!(err.is::<PastSendCutoff>(), "{err:?}");
        // With no grant and nothing on the wire (the replacement path), likewise.
        while p.grants.try_take() {}
        let err = CURRENT
            .scope(lease.clone(), wait_for_grant(&p, &lease))
            .await
            .unwrap_err();
        assert!(err.is::<PastSendCutoff>(), "{err:?}");
        assert_eq!(p.stats().connects_ungranted, 0);
        p.release(&lease);
    }

    #[tokio::test]
    async fn a_call_without_a_cutoff_is_unaffected_and_binding_outside_a_call_is_a_no_op() {
        bind_send_cutoff(0);
        let p = pool(2, PoolOverflow::Block, 1_000);
        let lease = p.acquire().await.unwrap();
        assert_eq!(lease.send_stop_ms(), None);
        assert!(CURRENT
            .scope(lease.clone(), wait_for_grant(&p, &lease))
            .await
            .unwrap());
        p.release(&lease);
    }

    /// The cut-off timer runs on the pool's clock; a clock whose sleep advances time
    /// crosses the cut-off while the timer is polled. The cut-off must be re-checked then,
    /// before `send` is polled, so a send whose connect is pending never runs.
    #[tokio::test]
    async fn the_cutoff_is_rechecked_after_its_timer_advances_the_clock() {
        let clock = Arc::new(crate::runtime::clock::ManualClock::new());
        let p = Arc::new(TransportPool::new(
            &TransportPoolConfig {
                max_in_flight: 2,
                overflow: PoolOverflow::Block,
                max_wait_ms: 1_000,
            },
            clock.clone(),
        ));
        let lease = p.acquire().await.unwrap();
        let sent = Arc::new(AtomicBool::new(false));
        let out = CURRENT
            .scope(lease.clone(), {
                let (lease, sent, clock) = (lease.clone(), sent.clone(), clock.clone());
                async move {
                    let now = wall_millis(clock.as_ref());
                    bind_send_cutoff(now + 50);
                    let mut polls = 0;
                    until_send_cutoff(std::future::poll_fn(move |cx| {
                        polls += 1;
                        if polls == 1 {
                            // Waiting on its connect, as when no connection is free (the
                            // connector marks it on each pending poll).
                            lease.connecting.store(true, Ordering::Release);
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                        sent.store(true, Ordering::SeqCst);
                        Poll::Ready(())
                    }))
                    .await
                }
            })
            .await;
        assert!(out.is_err(), "the send ran past its cut-off");
        assert!(!sent.load(Ordering::SeqCst));
        p.release(&lease);
    }

    /// Once the request has its connection, the cut-off timer is dropped: it must not run
    /// (and move a clock whose sleep advances time) while the request awaits its response.
    #[tokio::test]
    async fn the_cutoff_timer_is_dropped_once_the_connection_is_handed_over() {
        let clock = Arc::new(crate::runtime::clock::ManualClock::new());
        let p = Arc::new(TransportPool::new(
            &TransportPoolConfig {
                max_in_flight: 2,
                overflow: PoolOverflow::Block,
                max_wait_ms: 1_000,
            },
            clock.clone(),
        ));
        let lease = p.acquire().await.unwrap();
        let start = wall_millis(clock.as_ref());
        let out = CURRENT
            .scope(lease.clone(), {
                let (lease, clock) = (lease.clone(), clock.clone());
                async move {
                    bind_send_cutoff(start + 50);
                    let mut polls = 0;
                    until_send_cutoff(std::future::poll_fn(move |cx| {
                        polls += 1;
                        match polls {
                            1 => {
                                // A kept-alive connection is handed over at once: the
                                // request is on the wire.
                                lease.mark_sent(clock.as_ref(), false);
                                cx.waker().wake_by_ref();
                                Poll::Pending
                            }
                            2..=5 => {
                                // Awaiting the response.
                                cx.waker().wake_by_ref();
                                Poll::Pending
                            }
                            _ => Poll::Ready(wall_millis(clock.as_ref())),
                        }
                    }))
                    .await
                }
            })
            .await;
        let at_response = out.expect("a handed-over send runs to its end");
        assert!(
            at_response < start + 50,
            "the cut-off timer moved the clock while the request awaited its response"
        );
        p.release(&lease);
    }

    /// A body that reports `is_end_stream` with its last frame frees the admission then:
    /// a reader that stops at the known length never polls for the trailing `None`.
    #[tokio::test]
    async fn a_body_releases_its_admission_when_it_reports_its_end() {
        use http_body::Body as _;
        let p = Arc::new(TransportPool::new(
            &TransportPoolConfig {
                max_in_flight: 1,
                overflow: PoolOverflow::Block,
                max_wait_ms: 1_000,
            },
            Arc::new(crate::runtime::clock::ManualClock::new()),
        ));
        let lease = p.acquire().await.unwrap();
        lease.held_by_body.store(true, Ordering::Release);
        let mut body = GuardedBody::new(reqwest::Body::from("{}"), lease.clone());
        let frame = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await;
        assert!(frame.is_some_and(|f| f.is_ok()));
        assert!(body.is_end_stream());
        assert!(
            lease.is_done(),
            "the admission outlived the body's last frame"
        );
        assert_eq!(p.stats().in_flight, 0);

        // An already-ended (empty) body holds nothing.
        let lease = p.acquire().await.unwrap();
        lease.held_by_body.store(true, Ordering::Release);
        let body = GuardedBody::new(reqwest::Body::from(""), lease.clone());
        assert!(lease.is_done(), "an empty body held its admission");
        drop(body);
        assert_eq!(p.stats().in_flight, 0);
    }

    /// A poll that leaves no connect pending (the request looks handed over) must not turn
    /// the cut-off off: if a later poll waits for a connection again, a connection
    /// returned after the cut-off must still never carry the send.
    #[tokio::test]
    async fn the_cutoff_still_applies_when_a_later_poll_waits_for_a_connection() {
        let clock = Arc::new(crate::runtime::clock::ManualClock::new());
        let p = Arc::new(TransportPool::new(
            &TransportPoolConfig {
                max_in_flight: 2,
                overflow: PoolOverflow::Block,
                max_wait_ms: 1_000,
            },
            clock.clone(),
        ));
        let lease = p.acquire().await.unwrap();
        let sent = Arc::new(AtomicBool::new(false));
        let start = wall_millis(clock.as_ref());
        let out = CURRENT
            .scope(lease.clone(), {
                let (lease, sent, clock) = (lease.clone(), sent.clone(), clock.clone());
                async move {
                    bind_send_cutoff(start + 50);
                    let mut polls = 0;
                    until_send_cutoff(std::future::poll_fn(move |cx| {
                        polls += 1;
                        match polls {
                            1 => {
                                // Ready for the wire, no connect pending yet.
                                lease.mark_sent(clock.as_ref(), false);
                                cx.waker().wake_by_ref();
                                Poll::Pending
                            }
                            2 => {
                                // Now it waits for a connection; the cut-off passes.
                                lease.connecting.store(true, Ordering::Release);
                                clock.advance(std::time::Duration::from_millis(100));
                                cx.waker().wake_by_ref();
                                Poll::Pending
                            }
                            _ => {
                                // A connection returned after the cut-off carries it.
                                sent.store(true, Ordering::SeqCst);
                                Poll::Ready(())
                            }
                        }
                    }))
                    .await
                }
            })
            .await;
        assert!(out.is_err(), "the send ran past its cut-off");
        assert!(!sent.load(Ordering::SeqCst));
        p.release(&lease);
    }
}

#[cfg(test)]
mod reconcile_tests {
    use crate::runtime::contract::{self, InitiationOverflow};

    #[test]
    fn an_idle_close_and_its_replacement_keep_the_live_socket_counted() {
        let mut k = contract::TransportPool::from_cap(1, 1, InitiationOverflow::FailFast, 0);
        let (_, new) = k.acquire(0);
        assert!(new);
        k.release(false);
        // The kept-alive connection closes while idle; the next call reuses nothing.
        let (_, new) = k.acquire(0);
        assert!(!new, "the kernel still thinks the socket is open");
        k.connection_closed(0);
        super::replacement_opened(&mut k);
        assert_eq!((k.open, k.reconnects), (1, 1));
        k.release(false);
        let (_, new) = k.acquire(0);
        assert!(!new, "the replacement is idle and must be reused");
    }

    #[test]
    fn a_failed_granted_connect_is_not_counted_open() {
        let mut k = contract::TransportPool::from_cap(1, 1, InitiationOverflow::FailFast, 0);
        let (_, new) = k.acquire(0);
        assert!(new);
        super::connect_abandoned(&mut k);
        assert_eq!(k.open, 0);
        k.release(false);
        let (_, new) = k.acquire(0);
        assert!(new, "the next call needs a connection again");
    }

    #[test]
    fn a_reconnected_call_does_not_leave_its_busy_replacement_idle() {
        let mut k = contract::TransportPool::from_cap(2, 1, InitiationOverflow::FailFast, 0);
        let (_, new) = k.acquire(0);
        assert!(new);
        k.release(false);
        let (_, new) = k.acquire(0);
        assert!(!new);
        k.connection_closed(0);
        super::replacement_opened(&mut k);
        assert_eq!(
            k.idle_streams(),
            0,
            "the replacement carries the reconnected call"
        );
        let (_, new) = k.acquire(0);
        assert!(new, "a concurrent call gets a connection grant");
    }

    #[test]
    fn a_failed_replacement_releases_its_own_orphan() {
        let mut k = contract::TransportPool::from_cap(2, 1, InitiationOverflow::FailFast, 0);
        let (_, new) = k.acquire(0);
        assert!(new);
        k.release(false);
        // A call finds the kept-alive connection closed and starts its replacement.
        let (_, new) = k.acquire(0);
        assert!(!new);
        k.connection_closed(0);
        assert_eq!(k.orphaned, 1);
        // Another call is admitted meanwhile on its own granted connection.
        let (_, new) = k.acquire(0);
        assert!(new);
        // The replacement fails: the reconnecting call releases as the orphan it is.
        k.release(true);
        assert_eq!((k.in_flight, k.open, k.orphaned), (1, 1, 0));
        assert_eq!(k.idle_streams(), 0, "the surviving connection is busy");
        let (_, new) = k.acquire(0);
        assert!(new, "a new call gets a connection grant");
    }

    #[test]
    fn replacement_opened_reports_whether_it_cleared_the_orphan() {
        let mut k = contract::TransportPool::from_cap(1, 1, InitiationOverflow::FailFast, 0);
        let (_, _) = k.acquire(0);
        assert!(
            !super::replacement_opened(&mut k),
            "every slot already open"
        );
        k.connection_closed(0);
        assert!(super::replacement_opened(&mut k));
        assert_eq!(k.orphaned, 0);
    }

    #[tokio::test]
    async fn zero_wait_block_admits_on_the_first_attempt() {
        let p = super::tests::pool(1, super::PoolOverflow::Block, 0);
        assert!(p.admit(async {}).await.is_ok());
    }
}
