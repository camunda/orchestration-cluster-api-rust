//! The Camunda contract kernel: pure state machines shared by every Camunda SDK.
//!
//! This is a port of `Camunda_Contract` from
//! [`camunda/orchestration-cluster-api-ada`](https://github.com/camunda/orchestration-cluster-api-ada)
//! (`src/camunda_contract.ads` is the spec; the SPARK proof stays in that repository).
//! Each machine is a pure `step(state, event) -> (output, state)`: no clock, no sleep, no
//! locks, no randomness. Time is an argument (`now_ms`), and waiter queues, sleeps,
//! mutexes and jitter stay in the adapters (`job_worker`, `backpressure`, `retry`).
//!
//! The golden traces in `tests/contract/traces/` (vendored from a pinned commit of the Ada
//! repository) are replayed against this module by `cargo test`; see
//! `contract_replay_tests.rs`.
//!
//! Invariants the traces do not check, which the adapters preserve:
//!
//! 1. Complete, fail and throw settle a job only while its lease is held.
//! 2. Only `activate` is admitted against the worker AIMD limit; settling RPCs are not gated.
//! 3. Worker slots ([`SlotState`]) and the HTTP permit gate ([`HttpGate`]) never share a
//!    counter. Completing, failing or throwing a job does not go through the HTTP gate.
//! 4. Adapters mutate kernel state only through these functions.
//! 5. Every REST call the SDK makes on its own HTTP client is admitted through the
//!    [`TransportPool`] (`transport_pool`), and a connection is opened only when the pool
//!    granted one (`New_Connection`).

// Some machines (lease, rpc gate, handler, settle) are not wired into the worker yet; each
// unwired item carries its own `allow(dead_code)` so new dead code in this module is still caught.

// ---------------------------------------------------------------------------------------
// Worker slots (`slots.json`)
// ---------------------------------------------------------------------------------------

/// Worker in-flight activation slots, counted against `capacity` (= `maxJobs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SlotState {
    pub capacity: u32,
    pub in_flight: u32,
    pub stopped: bool,
}

impl SlotState {
    /// `Make_Slot_State`.
    pub fn new(capacity: u32) -> Self {
        SlotState {
            capacity: capacity.max(1),
            in_flight: 0,
            stopped: false,
        }
    }

    /// `Free_Slots`.
    pub fn free_slots(&self) -> u32 {
        self.capacity - self.in_flight
    }

    /// `Requested_Batch_Size`: `min(capacity - inFlight, permitted)`, or 0 once stopped.
    pub fn requested_batch_size(&self, permitted: u32) -> u32 {
        if self.stopped {
            0
        } else {
            self.free_slots().min(permitted)
        }
    }

    /// `Reserve_Slots`: take up to `count` free slots; returns how many were taken.
    pub fn reserve(&mut self, count: u32) -> u32 {
        if self.stopped {
            return 0;
        }
        let taken = count.min(self.free_slots());
        self.in_flight += taken;
        taken
    }

    /// `Release_Slots` (clamps at 0); returns `Wake_Poller`.
    pub fn release(&mut self, count: u32) -> bool {
        let was_full = self.in_flight == self.capacity;
        self.in_flight = self.in_flight.saturating_sub(count);
        !self.stopped && was_full && self.in_flight < self.capacity
    }

    /// `Mark_Stopped`.
    pub fn mark_stopped(&mut self) {
        self.stopped = true;
    }

    /// `Is_Drained`.
    #[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
    pub fn is_drained(&self) -> bool {
        self.stopped && self.in_flight == 0
    }
}

// ---------------------------------------------------------------------------------------
// Worker-poller AIMD (`backpressure.json`, `rpc_gate.json`)
// ---------------------------------------------------------------------------------------

/// `Activation_Floor(capacity) = max(1, capacity / 4)`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) fn activation_floor(capacity: u32) -> u32 {
    (capacity / 4).max(1)
}

/// The worker-poller AIMD limit (`Backpressure_State`). Not the HTTP permit gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) struct Aimd {
    pub min_limit: u32,
    pub max_limit: u32,
    pub current_limit: u32,
    pub healthy_streak: u32,
    pub recovery_window: u32,
    pub observe_only: bool,
}

#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
impl Aimd {
    /// `Make_Backpressure`.
    pub fn new(min_limit: u32, max_limit: u32, recovery_window: u32, observe_only: bool) -> Self {
        Aimd {
            min_limit,
            max_limit,
            current_limit: max_limit,
            healthy_streak: 0,
            recovery_window: recovery_window.max(1),
            observe_only,
        }
    }

    /// `On_Backpressure`: shed at least one, round to nearest 90%, never below `min_limit`.
    pub fn on_backpressure(&mut self) {
        if self.observe_only {
            return;
        }
        let reduced = (self.current_limit - 1).min((self.current_limit * 9 + 5) / 10);
        self.current_limit = reduced.max(self.min_limit);
    }

    /// `On_Healthy`: every `recovery_window` healthy calls grow by `ceil(max_limit / 4)`.
    pub fn on_healthy(&mut self) {
        let step = self.max_limit.div_ceil(4);
        if self.healthy_streak + 1 >= self.recovery_window {
            self.healthy_streak = 0;
            self.current_limit = (self.current_limit + step).min(self.max_limit);
        } else {
            self.healthy_streak += 1;
        }
    }

    /// `Admits_RPC`: only `activate` is admitted against `current_limit`.
    pub fn admits(&self, rpc: RpcKind, outstanding: u32) -> bool {
        if uses_backpressure_gate(rpc) {
            outstanding < self.current_limit
        } else {
            true
        }
    }
}

/// `RPC_Kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum RpcKind {
    Activate,
    Complete,
    Fail,
    Throw,
}

/// `Uses_Backpressure_Gate(rpc) = (rpc = activate)`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) fn uses_backpressure_gate(rpc: RpcKind) -> bool {
    rpc == RpcKind::Activate
}

// ---------------------------------------------------------------------------------------
// Lease (`lease.json`)
// ---------------------------------------------------------------------------------------

/// `Lease_Status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum Lease {
    Held,
    Lost,
    Settled,
}

#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
impl Lease {
    /// `May_Settle`.
    pub fn may_settle(self) -> bool {
        self == Lease::Held
    }

    /// `Settle`: permitted only while held; then the lease is settled.
    pub fn settle(&mut self) -> bool {
        let permitted = *self == Lease::Held;
        if permitted {
            *self = Lease::Settled;
        }
        permitted
    }

    /// `Expire_Lease`: `held` becomes `lost`.
    pub fn expire(&mut self) {
        if *self == Lease::Held {
            *self = Lease::Lost;
        }
    }
}

// ---------------------------------------------------------------------------------------
// Retry (`retry.json`)
// ---------------------------------------------------------------------------------------

/// Largest attempt number (`Attempt_Count'Last`).
pub(crate) const MAX_ATTEMPT: u32 = 100;
/// Largest delay (`Positive_Ms'Last`).
pub(crate) const MAX_DELAY_MS: u64 = 600_000;

/// `Is_Retryable_Status`.
pub(crate) fn is_retryable_status(status: i32) -> bool {
    matches!(status, 0 | 429 | 502 | 503 | 504)
}

/// `Is_Backpressure_Status`.
pub(crate) fn is_backpressure_status(status: i32) -> bool {
    matches!(status, 429 | 503)
}

/// `Is_Job_Command_Retryable`: not applied (429, 503, or a failure before sending).
pub(crate) fn is_job_command_retryable(status: i32, request_sent: bool) -> bool {
    status == 429 || status == 503 || (status == 0 && !request_sent)
}

/// `Is_Job_Command_Outcome_Unknown`.
pub(crate) fn is_job_command_outcome_unknown(status: i32, request_sent: bool) -> bool {
    (status == 0 && request_sent) || (status >= 500 && status != 503)
}

/// `Retry_Delay_Ms`: `base * 2^(attempt-1)`, capped at `max_delay_ms`.
pub(crate) fn retry_delay_ms(attempt: u32, base_ms: u64, max_delay_ms: u64) -> u64 {
    let mut delay = base_ms;
    for _ in 2..=attempt {
        if delay > max_delay_ms / 2 {
            return max_delay_ms;
        }
        delay *= 2;
    }
    delay
}

/// `Call_Class`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallClass {
    Ordinary,
    Job,
}

/// `Retry_Command`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryCommand {
    Complete,
    Fail,
    Throw,
}

/// `Retry_Action`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryAction {
    Done,
    Retry,
    GiveUp,
}

/// `Give_Up_Reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GiveUpReason {
    None,
    Exhausted,
    OutcomeUnknown,
    NotFound,
    Terminal,
}

/// `Retry_Decision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RetryDecision {
    pub action: RetryAction,
    pub reason: GiveUpReason,
    pub delay_ms: u64,
    pub next_attempt: u32,
}

/// The arguments of [`step`] (`Step`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct StepInput {
    pub class: CallClass,
    /// 1-based attempt that just failed (or succeeded).
    pub attempt: u32,
    /// HTTP status; 0 is a transport error.
    pub status: i32,
    pub request_sent: bool,
    pub max_attempts: u32,
    pub base_ms: u64,
    pub max_delay_ms: u64,
    pub command: RetryCommand,
    pub fenced: bool,
    pub saw_unknown: bool,
    pub within_cutoff: bool,
}

/// `Step`: the single per-call retry decision for ordinary calls and job commands.
pub(crate) fn step(i: StepInput) -> RetryDecision {
    let attempt = i.attempt.clamp(1, MAX_ATTEMPT);
    let max_attempts = i.max_attempts.clamp(1, MAX_ATTEMPT);
    let max_delay_ms = i.max_delay_ms.clamp(1, MAX_DELAY_MS);
    let base_ms = i.base_ms.clamp(1, max_delay_ms);
    let retry_now = || RetryDecision {
        action: RetryAction::Retry,
        reason: GiveUpReason::None,
        delay_ms: retry_delay_ms(attempt, base_ms, max_delay_ms),
        next_attempt: attempt + 1,
    };
    let stop = |why| RetryDecision {
        action: RetryAction::GiveUp,
        reason: why,
        delay_ms: 0,
        next_attempt: attempt,
    };
    let success = RetryDecision {
        action: RetryAction::Done,
        reason: GiveUpReason::None,
        delay_ms: 0,
        next_attempt: attempt,
    };
    let can_retry = attempt < max_attempts && attempt < MAX_ATTEMPT;
    if (200..=299).contains(&i.status) {
        return success;
    }
    if i.class == CallClass::Job {
        let unknown_status = is_job_command_outcome_unknown(i.status, i.request_sent);
        let not_applied = is_job_command_retryable(i.status, i.request_sent);
        let unknown_now = i.saw_unknown || unknown_status;
        let may_send_retry =
            i.command == RetryCommand::Complete || i.fenced || !unknown_now || i.within_cutoff;
        if attempt > 1 && (i.status == 404 || (i.status == 409 && i.fenced)) {
            return success;
        }
        if (not_applied || unknown_status) && may_send_retry {
            return if can_retry {
                retry_now()
            } else if unknown_now {
                stop(GiveUpReason::OutcomeUnknown)
            } else {
                stop(GiveUpReason::Exhausted)
            };
        }
        if i.status == 404 {
            return stop(GiveUpReason::NotFound);
        }
        if unknown_status || (i.saw_unknown && not_applied) {
            return stop(GiveUpReason::OutcomeUnknown);
        }
        return stop(GiveUpReason::Terminal);
    }
    if is_retryable_status(i.status) {
        return if can_retry {
            retry_now()
        } else {
            stop(GiveUpReason::Exhausted)
        };
    }
    stop(GiveUpReason::Terminal)
}

// ---------------------------------------------------------------------------------------
// Initiating calls (`initiation.json`)
// ---------------------------------------------------------------------------------------

/// The arguments of [`initiation_step`] (`Initiation_Step`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct InitiationStepInput {
    /// 1-based attempt that just failed (or succeeded).
    pub attempt: u32,
    /// HTTP status; 0 is a transport error.
    pub status: i32,
    pub request_sent: bool,
    pub max_attempts: u32,
    pub base_ms: u64,
    pub max_delay_ms: u64,
    pub saw_unknown: bool,
    /// `false` for `createProcessInstance`: an unknown outcome is not resent unless
    /// `retry_unknown_outcome` is set.
    pub idempotent: bool,
    pub retry_unknown_outcome: bool,
    /// The `initiate.retry-backpressure` opt-in: retry 429 / 503 with the ordinary budget.
    pub retry_backpressure: bool,
}

/// `Initiation_Step`: the retry decision for an initiating call (`createProcessInstance`,
/// `deployResource`, `publishMessage`, `broadcastSignal`). A 429 / 503 gives up at once
/// (`initiate.fail-fast`) unless `retry_backpressure` is set; everything else follows
/// [`step`] for an ordinary call.
pub(crate) fn initiation_step(i: InitiationStepInput) -> RetryDecision {
    let attempt = i.attempt.clamp(1, MAX_ATTEMPT);
    if is_backpressure_status(i.status) && !i.retry_backpressure {
        return RetryDecision {
            action: RetryAction::GiveUp,
            reason: if i.saw_unknown {
                GiveUpReason::OutcomeUnknown
            } else {
                GiveUpReason::Terminal
            },
            delay_ms: 0,
            next_attempt: attempt,
        };
    }
    let ordinary = StepInput {
        class: CallClass::Ordinary,
        attempt,
        status: i.status,
        request_sent: i.request_sent,
        max_attempts: i.max_attempts,
        base_ms: i.base_ms,
        max_delay_ms: i.max_delay_ms,
        command: RetryCommand::Complete,
        fenced: false,
        saw_unknown: i.saw_unknown,
        within_cutoff: false,
    };
    if i.idempotent {
        return step(ordinary);
    }
    // `Step` with `Idempotent => False`.
    let max_attempts = i.max_attempts.clamp(1, MAX_ATTEMPT);
    let max_delay_ms = i.max_delay_ms.clamp(1, MAX_DELAY_MS);
    let base_ms = i.base_ms.clamp(1, max_delay_ms);
    let stop = |why| RetryDecision {
        action: RetryAction::GiveUp,
        reason: why,
        delay_ms: 0,
        next_attempt: attempt,
    };
    if (200..=299).contains(&i.status) {
        return RetryDecision {
            action: RetryAction::Done,
            reason: GiveUpReason::None,
            delay_ms: 0,
            next_attempt: attempt,
        };
    }
    let unknown_status = is_job_command_outcome_unknown(i.status, i.request_sent);
    let unknown_now = i.saw_unknown || unknown_status;
    if is_job_command_retryable(i.status, i.request_sent)
        || (i.retry_unknown_outcome && is_retryable_status(i.status) && unknown_status)
    {
        return if attempt < max_attempts && attempt < MAX_ATTEMPT {
            RetryDecision {
                action: RetryAction::Retry,
                reason: GiveUpReason::None,
                delay_ms: retry_delay_ms(attempt, base_ms, max_delay_ms),
                next_attempt: attempt + 1,
            }
        } else if unknown_now {
            stop(GiveUpReason::OutcomeUnknown)
        } else {
            stop(GiveUpReason::Exhausted)
        };
    }
    if unknown_now {
        // A later rejection does not show the earlier unknown attempt was not applied.
        return stop(GiveUpReason::OutcomeUnknown);
    }
    stop(GiveUpReason::Terminal)
}

#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
/// `Signal_Class`: which kind of call an HTTP outcome came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignalClass {
    Activation,
    Initiation,
    Exempt,
}

#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
/// Where `Route_Outcome` sends an HTTP outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutcomeRoute {
    /// Fed to the activation (HTTP permit) gate.
    HttpGate,
    /// Returned to the caller only: an initiating call's 429 / 503 never moves the
    /// activation gate.
    Caller,
    /// Not a signal.
    None,
}

#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
/// `Route_Outcome`: only activation outcomes move the HTTP gate.
pub(crate) fn route_outcome(class: SignalClass) -> OutcomeRoute {
    match class {
        SignalClass::Activation => OutcomeRoute::HttpGate,
        SignalClass::Initiation => OutcomeRoute::Caller,
        SignalClass::Exempt => OutcomeRoute::None,
    }
}

/// `Default_Initiation_Cap`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) const DEFAULT_INITIATION_CAP: u32 = 256;

/// `Initiation_Overflow`: what an admission does when the cap is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitiationOverflow {
    FailFast,
    Block,
}

/// `Initiation_Admission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitiationAdmission {
    Admitted,
    Wait,
    Rejected,
}

/// `Initiation_Limiter_State`: the optional in-flight cap on initiating calls. Disabled by
/// default, so initiating calls are ungated.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InitiationLimiter {
    pub enabled: bool,
    pub cap: u32,
    pub overflow: InitiationOverflow,
    pub max_wait_ms: u64,
    pub in_flight: u32,
}

#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
impl InitiationLimiter {
    /// `Make_Initiation_Limiter` without arguments: disabled.
    pub fn disabled() -> Self {
        InitiationLimiter {
            enabled: false,
            cap: DEFAULT_INITIATION_CAP,
            overflow: InitiationOverflow::FailFast,
            max_wait_ms: 0,
            in_flight: 0,
        }
    }

    /// `Make_Initiation_Limiter` with a cap: enabled.
    pub fn new(cap: u32, overflow: InitiationOverflow, max_wait_ms: u64) -> Self {
        InitiationLimiter {
            enabled: true,
            cap: cap.clamp(1, SLOTS_LAST),
            overflow,
            max_wait_ms,
            in_flight: 0,
        }
    }

    /// `Initiation_Acquire`.
    pub fn acquire(&mut self, waited_ms: u64) -> InitiationAdmission {
        if !self.enabled {
            InitiationAdmission::Admitted
        } else if self.overflow == InitiationOverflow::Block
            && waited_ms > 0
            && waited_ms >= self.max_wait_ms
        {
            // The BLOCK deadline expired while waiting: never admit late, even if a slot
            // just freed. A first try (waited 0) is still admitted immediately.
            InitiationAdmission::Rejected
        } else if self.in_flight < self.cap {
            self.in_flight += 1;
            InitiationAdmission::Admitted
        } else if self.overflow == InitiationOverflow::Block && waited_ms < self.max_wait_ms {
            InitiationAdmission::Wait
        } else {
            InitiationAdmission::Rejected
        }
    }

    /// `Initiation_Release`.
    pub fn release(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(1);
    }
}

// ---------------------------------------------------------------------------------------
// HTTP permit gate (`http_gate.json`)
// ---------------------------------------------------------------------------------------

/// `Gate_Ms'Last`: the gate clock wraps after this many milliseconds.
pub(crate) const GATE_MS_LAST: u64 = 1_000_000_000;
/// `Positive_Slots'Last` / `Slot_Count'Last`.
pub(crate) const SLOTS_LAST: u32 = 10_000;
/// `Gate_Generation'Last`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
const GENERATION_LAST: u64 = 1_000_000_000;

/// `Elapsed_Ms`: elapsed time on the wrapping gate clock.
fn elapsed_ms(now: u64, since: u64) -> u64 {
    if now >= since {
        now - since
    } else {
        now + (GATE_MS_LAST - since) + 1
    }
}

/// `Gate_Severity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum Severity {
    Healthy,
    Soft,
    Severe,
}

/// `Permit_Token`: whether the acquisition counted, and in which generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) struct PermitToken {
    pub counted: bool,
    pub generation: u64,
}

/// The HTTP permit gate (`Http_Gate_State`), with the JS `BackpressureManager` knobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) struct HttpGate {
    pub observe_only: bool,
    pub unlimited: bool,
    pub permits_max: u32,
    pub in_flight: u32,
    pub carried: u32,
    pub floor: u32,
    pub bootstrap: u32,
    pub soft_num: u32,
    pub soft_den: u32,
    pub severe_num: u32,
    pub severe_den: u32,
    pub grow_num: u32,
    pub grow_den: u32,
    pub grow_enabled: bool,
    pub severe_threshold: u32,
    pub consecutive: u32,
    pub severity: Severity,
    pub last_event_ms: u64,
    pub last_recover_ms: u64,
    pub healthy_since_ms: u64,
    pub has_healthy_since: bool,
    pub recovery_interval: u64,
    pub recovery_step: u32,
    pub decay_quiet_ms: u64,
    pub unlimited_after_ms: u64,
    pub unlimited_immediate: bool,
    pub generation: u64,
}

/// `Gate_Snapshot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) struct GateSnapshot {
    pub severity: Severity,
    /// 0 when unlimited.
    pub permits_max: u32,
    /// `in_flight + carried`.
    pub in_flight: u32,
    pub consecutive: u32,
}

/// `Scale_Down`: `ceil(permits * num / den)`, within `1..=permits`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
fn scale_down(permits: u32, num: u32, den: u32) -> u32 {
    let raw = (permits * num).div_ceil(den);
    raw.clamp(1, permits)
}

/// `Scale_Up`: `ceil(permits * num / den)`, within `permits..=SLOTS_LAST`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
fn scale_up(permits: u32, num: u32, den: u32) -> u32 {
    let raw = (u64::from(permits) * u64::from(num)).div_ceil(u64::from(den));
    raw.clamp(u64::from(permits), u64::from(SLOTS_LAST)) as u32
}

#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
impl HttpGate {
    /// `Make_Http_Gate` with the default (JS BALANCED) knobs.
    pub fn new(observe_only: bool) -> Self {
        HttpGate {
            observe_only,
            unlimited: true,
            permits_max: 16,
            in_flight: 0,
            carried: 0,
            floor: 1,
            bootstrap: 16,
            soft_num: 7,
            soft_den: 10,
            severe_num: 1,
            severe_den: 2,
            grow_num: 3,
            grow_den: 2,
            grow_enabled: true,
            severe_threshold: 3,
            consecutive: 0,
            severity: Severity::Healthy,
            last_event_ms: 0,
            last_recover_ms: 0,
            healthy_since_ms: 0,
            has_healthy_since: false,
            recovery_interval: 1_000,
            recovery_step: 1,
            decay_quiet_ms: 2_000,
            unlimited_after_ms: 30_000,
            unlimited_immediate: false,
            generation: 0,
        }
    }

    /// `Can_Acquire`.
    pub fn can_acquire(&self) -> bool {
        let used = self.in_flight + self.carried;
        if self.observe_only || self.unlimited {
            used < SLOTS_LAST
        } else {
            used < self.permits_max
        }
    }

    /// `Acquire_Permit`: returns `(acquired, token)`.
    pub fn acquire(&mut self) -> (bool, PermitToken) {
        let acquired = self.can_acquire();
        if acquired {
            if self.observe_only || self.unlimited {
                self.carried += 1;
            } else {
                self.in_flight += 1;
            }
        }
        (
            acquired,
            PermitToken {
                counted: acquired,
                generation: self.generation,
            },
        )
    }

    /// `Release_Permit`: consumes `token` (a second release is a no-op).
    pub fn release(&mut self, token: &mut PermitToken) {
        let live = token.counted;
        token.counted = false;
        if !live {
            return;
        }
        if self.unlimited || token.generation != self.generation {
            self.carried = self.carried.saturating_sub(1);
        } else if self.in_flight > 0 {
            self.in_flight -= 1;
        } else {
            self.carried = self.carried.saturating_sub(1);
        }
    }

    /// `On_Http_Backpressure`.
    pub fn on_backpressure(&mut self, now_ms: u64) {
        self.last_event_ms = now_ms;
        self.has_healthy_since = false;
        self.healthy_since_ms = 0;
        self.consecutive = self.consecutive.saturating_add(1);
        let severe = self.consecutive >= self.severe_threshold;
        if self.observe_only {
            if severe {
                self.severity = Severity::Severe;
            } else if self.severity == Severity::Healthy {
                self.severity = Severity::Soft;
            }
            return;
        }
        if self.unlimited {
            self.permits_max = self.bootstrap;
            self.unlimited = false;
            if self.generation < GENERATION_LAST {
                self.generation += 1;
            }
        }
        let next = if severe {
            self.severity = Severity::Severe;
            scale_down(self.permits_max, self.severe_num, self.severe_den)
        } else {
            if self.severity == Severity::Healthy {
                self.severity = Severity::Soft;
            }
            scale_down(self.permits_max, self.soft_num, self.soft_den)
        }
        .max(self.floor);
        if next < self.permits_max {
            let kept = self.in_flight.min(next);
            self.carried += self.in_flight - kept;
            self.in_flight = kept;
            self.permits_max = next;
        }
    }

    /// `On_Http_Healthy` (`Maybe_Recover`).
    pub fn on_healthy(&mut self, now_ms: u64) {
        if self.observe_only || self.unlimited {
            return;
        }
        if elapsed_ms(now_ms, self.last_recover_ms) < self.recovery_interval {
            return;
        }
        self.last_recover_ms = now_ms;
        if elapsed_ms(now_ms, self.last_event_ms) > self.decay_quiet_ms {
            match self.severity {
                Severity::Severe => self.severity = Severity::Soft,
                Severity::Soft => {
                    self.severity = Severity::Healthy;
                    self.has_healthy_since = true;
                    self.healthy_since_ms = now_ms;
                    self.consecutive = 0;
                }
                Severity::Healthy => {}
            }
        }
        if self.severity != Severity::Healthy {
            if self.permits_max < self.bootstrap {
                self.permits_max = self
                    .permits_max
                    .saturating_add(self.recovery_step)
                    .min(SLOTS_LAST)
                    .min(self.bootstrap);
            }
            return;
        }
        if self.has_healthy_since
            && self.generation <= GENERATION_LAST - 2
            && (self.unlimited_immediate
                || elapsed_ms(now_ms, self.healthy_since_ms) >= self.unlimited_after_ms)
        {
            self.carried += self.in_flight;
            self.in_flight = 0;
            self.generation += 1;
            self.unlimited = true;
            return;
        }
        if self.grow_enabled {
            self.permits_max = scale_up(self.permits_max, self.grow_num, self.grow_den);
        }
    }

    /// `Gate_Permits_Max`: 0 when unlimited.
    pub fn permits_max_or_zero(&self) -> u32 {
        if self.unlimited {
            0
        } else {
            self.permits_max
        }
    }

    /// `Snapshot`.
    pub fn snapshot(&self) -> GateSnapshot {
        GateSnapshot {
            severity: self.severity,
            permits_max: self.permits_max_or_zero(),
            in_flight: self.in_flight + self.carried,
            consecutive: self.consecutive,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Handler settlement (`handler.json`)
// ---------------------------------------------------------------------------------------

/// `Handler_Outcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum HandlerOutcome {
    Returned,
    Raised,
    CommandError,
}

/// `Settlement_Kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum SettlementKind {
    Complete,
    Leave,
    Fail,
    Throw,
}

/// `Handler_Command`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum HandlerCommand {
    None,
    Complete,
    Fail,
    Throw,
}

/// `Handler_Reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum HandlerReason {
    Apply,
    Leave,
    SkipLedger,
    CommandError,
}

/// `Handler_Decision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) struct HandlerDecision {
    pub command: HandlerCommand,
    pub retries: u32,
    pub reason: HandlerReason,
    pub suppressed: HandlerCommand,
}

#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
fn fail_retries(asked: i64, job_retries: u32) -> u32 {
    if asked >= 0 {
        u32::try_from(asked).unwrap_or(u32::MAX)
    } else {
        job_retries.saturating_sub(1)
    }
}

/// `Decide_Handler`: one command, or none, after the handler returns or raises.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) fn decide_handler(
    outcome: HandlerOutcome,
    kind: SettlementKind,
    ledger_terminal: bool,
    job_retries: u32,
    asked_retries: i64,
) -> HandlerDecision {
    let decision = |command, retries, reason| HandlerDecision {
        command,
        retries,
        reason,
        suppressed: HandlerCommand::None,
    };
    let returned = outcome == HandlerOutcome::Returned;
    if ledger_terminal && !(returned && kind == SettlementKind::Leave) {
        let suppressed = if !returned {
            HandlerCommand::Fail
        } else {
            match kind {
                SettlementKind::Complete => HandlerCommand::Complete,
                SettlementKind::Throw => HandlerCommand::Throw,
                SettlementKind::Leave | SettlementKind::Fail => HandlerCommand::Fail,
            }
        };
        return HandlerDecision {
            command: HandlerCommand::None,
            retries: 0,
            reason: HandlerReason::SkipLedger,
            suppressed,
        };
    }
    match (outcome, kind) {
        (HandlerOutcome::CommandError, _) => {
            decision(HandlerCommand::None, 0, HandlerReason::CommandError)
        }
        (HandlerOutcome::Raised, _) => decision(
            HandlerCommand::Fail,
            fail_retries(-1, job_retries),
            HandlerReason::Apply,
        ),
        (HandlerOutcome::Returned, SettlementKind::Complete) => {
            decision(HandlerCommand::Complete, 0, HandlerReason::Apply)
        }
        (HandlerOutcome::Returned, SettlementKind::Leave) => {
            decision(HandlerCommand::None, 0, HandlerReason::Leave)
        }
        (HandlerOutcome::Returned, SettlementKind::Throw) => {
            decision(HandlerCommand::Throw, 0, HandlerReason::Apply)
        }
        (HandlerOutcome::Returned, SettlementKind::Fail) => decision(
            HandlerCommand::Fail,
            fail_retries(asked_retries, job_retries),
            HandlerReason::Apply,
        ),
    }
}

// ---------------------------------------------------------------------------------------
// Command settlement (`settle.json`)
// ---------------------------------------------------------------------------------------

/// `Settle_Phase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum SettlePhase {
    Pending,
    Sent,
    Confirmed,
    Rejected,
    Unknown,
}

impl SettlePhase {
    #[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
    fn is_final(self) -> bool {
        matches!(
            self,
            SettlePhase::Confirmed | SettlePhase::Rejected | SettlePhase::Unknown
        )
    }
}

/// `Settle_Transport`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum SettleTransport {
    Rest,
    Falcon,
}

/// `Settle_Event` (`Tick` carries `Elapsed_Ms`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum SettleEvent {
    Send,
    AckOk,
    AckRejected,
    AckNotApplied,
    ErrorBeforeSend,
    ErrorAfterSend,
    DuplicateAck,
    AckForUnknownCommand,
    FallbackToRest,
    Abandon,
    Tick { elapsed_ms: u64 },
}

/// `Settle_Output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) struct SettleOutput {
    pub release_slot: bool,
    pub count_completed: bool,
    pub ignored: bool,
}

/// `Command_Settle`: one job command from send to confirmed outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) struct CommandSettle {
    pub phase: SettlePhase,
    pub transport: SettleTransport,
    pub attempted: bool,
    pub released: bool,
    pub completed: bool,
    pub ack_timeout_ms: u64,
}

#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
impl CommandSettle {
    /// `Make_Command_Settle`.
    pub fn new(transport: SettleTransport, ack_timeout_ms: u64) -> Self {
        CommandSettle {
            phase: SettlePhase::Pending,
            transport,
            attempted: false,
            released: false,
            completed: false,
            ack_timeout_ms,
        }
    }

    /// `Counts_As_Completed`.
    pub fn counts_as_completed(&self) -> bool {
        self.phase == SettlePhase::Confirmed
    }

    /// `May_Release_Slot`.
    pub fn may_release_slot(&self) -> bool {
        self.phase.is_final()
    }

    /// `May_Send`.
    pub fn may_send(&self) -> bool {
        self.phase == SettlePhase::Pending
    }

    /// `May_Retry`.
    pub fn may_retry(&self) -> bool {
        self.phase == SettlePhase::Pending && self.attempted
    }

    fn finish(&mut self, phase: SettlePhase) -> SettleOutput {
        self.phase = phase;
        self.released = true;
        self.completed = phase == SettlePhase::Confirmed;
        SettleOutput {
            release_slot: true,
            count_completed: self.completed,
            ignored: false,
        }
    }

    /// `Settle_Step`.
    pub fn step(&mut self, event: SettleEvent) -> SettleOutput {
        let ignored = SettleOutput {
            release_slot: false,
            count_completed: false,
            ignored: true,
        };
        let applied = SettleOutput {
            ignored: false,
            ..ignored
        };
        if self.phase.is_final() {
            return ignored;
        }
        let pending = self.phase == SettlePhase::Pending;
        let sent = self.phase == SettlePhase::Sent;
        match event {
            SettleEvent::Send if pending => {
                self.phase = SettlePhase::Sent;
                applied
            }
            SettleEvent::AckOk if sent => self.finish(SettlePhase::Confirmed),
            SettleEvent::AckRejected if sent => self.finish(SettlePhase::Rejected),
            SettleEvent::AckNotApplied if sent => {
                self.phase = SettlePhase::Pending;
                self.attempted = true;
                applied
            }
            SettleEvent::ErrorBeforeSend if pending => {
                self.attempted = true;
                applied
            }
            SettleEvent::ErrorAfterSend if sent => self.finish(SettlePhase::Unknown),
            SettleEvent::FallbackToRest if sent => self.finish(SettlePhase::Unknown),
            SettleEvent::FallbackToRest if self.transport == SettleTransport::Falcon => {
                self.transport = SettleTransport::Rest;
                applied
            }
            SettleEvent::Abandon if pending => self.finish(SettlePhase::Rejected),
            SettleEvent::Tick { elapsed_ms } if sent && elapsed_ms >= self.ack_timeout_ms => {
                self.finish(SettlePhase::Unknown)
            }
            _ => ignored,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Poll machine (`poll.json`)
// ---------------------------------------------------------------------------------------

/// `Default_Poll_Interval_Ms`: empty-poll pacing and the floor of every wait.
#[allow(dead_code)] // the worker passes its configured interval; kept for parity
pub(crate) const DEFAULT_POLL_INTERVAL_MS: u64 = 100;
/// `Default_Poll_Error_Base_Ms` (`activate.error-backoff` base).
pub(crate) const DEFAULT_POLL_ERROR_BASE_MS: u64 = 2_000;
/// `Default_Poll_Error_Cap_Ms` (`activate.error-backoff` cap).
pub(crate) const DEFAULT_POLL_ERROR_CAP_MS: u64 = 60_000;
/// `Poll_Ms'Last`: the largest wait the poll and auth machines hand out.
pub(crate) const POLL_MS_LAST: u64 = 600_000;
/// `Error_Streak'Last`: the saturating streak counter's ceiling.
const ERROR_STREAK_LAST: u32 = 100;

/// `Activate_Error_Class`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActivateErrorClass {
    Transient,
    Auth,
}

/// `Classify_Activate_Error`: 401 / 403 are auth rejections, anything else is transient.
pub(crate) fn classify_activate_error(status: i32) -> ActivateErrorClass {
    if status == 401 || status == 403 {
        ActivateErrorClass::Auth
    } else {
        ActivateErrorClass::Transient
    }
}

/// `Poll_Event_Kind` with its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PollEvent {
    ActivateOk {
        n_jobs: u32,
    },
    ActivateError {
        class: ActivateErrorClass,
    },
    #[allow(dead_code)] // the adapter sleeps the drawn delay; replayed by the golden traces
    Tick {
        elapsed_ms: u64,
    },
}

/// `Poll_Pacing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PollPacing {
    Immediate,
    Empty,
    Error,
    AuthHold,
}

/// `Poll_Output`: the next delay as a range; the adapter draws uniformly in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PollOutput {
    pub min_ms: u64,
    pub max_ms: u64,
    pub pacing: PollPacing,
    pub ready: bool,
}

/// `Poll_State`: one worker's activation pacing (`activate.error-backoff`,
/// `activate.backoff-reset`, `activate.empty-pacing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PollState {
    pub(crate) error_base_ms: u64,
    pub(crate) error_cap_ms: u64,
    pub(crate) poll_interval_ms: u64,
    pub(crate) streak: u32,
    pub(crate) backoff_ms: u64,
    pub(crate) pacing: PollPacing,
    pub(crate) wait_min_ms: u64,
    pub(crate) wait_max_ms: u64,
}

/// `Jitter_Min`: equal jitter, half fixed, half random.
fn jitter_min(d: u64) -> u64 {
    d - d / 2
}

/// `Floored`.
fn floored(d: u64, floor: u64) -> u64 {
    d.max(floor)
}

impl PollState {
    /// `Make_Poll`. Out-of-range settings are clamped into the Ada subtypes
    /// (`Positive_Ms`, `Poll_Ms`) so the state predicate `base <= cap` always holds.
    pub fn new(poll_interval_ms: u64, error_base_ms: u64, error_cap_ms: u64) -> Self {
        let error_cap_ms = error_cap_ms.clamp(1, MAX_DELAY_MS);
        let error_base_ms = error_base_ms.clamp(1, error_cap_ms);
        PollState {
            error_base_ms,
            error_cap_ms,
            poll_interval_ms: poll_interval_ms.min(POLL_MS_LAST),
            streak: 0,
            backoff_ms: 0,
            pacing: PollPacing::Immediate,
            wait_min_ms: 0,
            wait_max_ms: 0,
        }
    }

    /// `Poll_Step`.
    pub fn step(&mut self, event: PollEvent) -> PollOutput {
        let floor = self.poll_interval_ms;
        match event {
            PollEvent::Tick { elapsed_ms } => {
                return PollOutput {
                    min_ms: self.wait_min_ms,
                    max_ms: self.wait_max_ms,
                    pacing: self.pacing,
                    ready: elapsed_ms >= self.wait_min_ms,
                };
            }
            PollEvent::ActivateOk { n_jobs } => {
                self.streak = 0;
                self.backoff_ms = 0;
                if n_jobs == 0 {
                    self.pacing = PollPacing::Empty;
                    self.wait_min_ms = floor;
                    self.wait_max_ms = floor;
                } else {
                    self.pacing = PollPacing::Immediate;
                    self.wait_min_ms = 0;
                    self.wait_max_ms = 0;
                }
            }
            PollEvent::ActivateError {
                class: ActivateErrorClass::Auth,
            } => {
                self.pacing = PollPacing::AuthHold;
                self.wait_min_ms = floor;
                self.wait_max_ms = floor;
            }
            PollEvent::ActivateError {
                class: ActivateErrorClass::Transient,
            } => {
                let next = if self.streak == 0 {
                    self.error_base_ms
                } else if self.backoff_ms > self.error_cap_ms / 2 {
                    self.error_cap_ms
                } else {
                    2 * self.backoff_ms
                };
                if self.streak < ERROR_STREAK_LAST {
                    self.streak += 1;
                }
                self.backoff_ms = next;
                self.pacing = PollPacing::Error;
                self.wait_min_ms = floored(jitter_min(next), floor);
                self.wait_max_ms = floored(next, floor);
            }
        }
        PollOutput {
            min_ms: self.wait_min_ms,
            max_ms: self.wait_max_ms,
            pacing: self.pacing,
            ready: self.wait_min_ms == 0,
        }
    }
}

/// `Should_Repoll`: activate again once at least `max(1, capacity / 4)` slots are free.
#[allow(dead_code)] // the worker waits on `activation_floor` directly; replayed by the traces
pub(crate) fn should_repoll(s: &SlotState) -> bool {
    !s.stopped && s.free_slots() >= activation_floor(s.capacity)
}

// ---------------------------------------------------------------------------------------
// Client-scoped auth backoff (`auth.json`)
// ---------------------------------------------------------------------------------------

/// `Default_Auth_Base_Ms` (`activate.auth-backoff` base).
pub(crate) const DEFAULT_AUTH_BASE_MS: u64 = 2_000;
/// `Default_Auth_Cap_Ms` (`activate.auth-backoff` cap).
pub(crate) const DEFAULT_AUTH_CAP_MS: u64 = 60_000;

/// `Auth_Event_Kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthEvent {
    Rejected,
    RequestOk,
    TransientError,
    Probe,
    #[allow(dead_code)] // reminder logging is off (`reminderMs = 0`); replayed by the traces
    Tick,
}

/// `Auth_Output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AuthOutput {
    pub probe_allowed: bool,
    pub log_rejected: bool,
    pub log_recovered: bool,
    pub log_reminder: bool,
    /// How long until the window reopens (0 when not rejected).
    pub wait_ms: u64,
}

/// `Auth_Backoff_State`: one "credentials rejected" state per client, shared by all of
/// its workers. At most one activation probe per window; any successful request clears
/// it; the window doubles from `base_ms` up to `cap_ms`, without jitter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AuthBackoff {
    pub(crate) base_ms: u64,
    pub(crate) cap_ms: u64,
    pub(crate) reminder_ms: u64,
    pub(crate) is_rejected: bool,
    pub(crate) streak: u32,
    pub(crate) window_ms: u64,
    pub(crate) window_start_ms: u64,
    pub(crate) probe_taken: bool,
    pub(crate) last_log_ms: u64,
}

impl Default for AuthBackoff {
    fn default() -> Self {
        Self::new(DEFAULT_AUTH_BASE_MS, DEFAULT_AUTH_CAP_MS, 0)
    }
}

impl AuthBackoff {
    /// `Make_Auth_Backoff`. Out-of-range settings are clamped into the Ada subtypes.
    pub fn new(base_ms: u64, cap_ms: u64, reminder_ms: u64) -> Self {
        let cap_ms = cap_ms.clamp(1, MAX_DELAY_MS);
        AuthBackoff {
            base_ms: base_ms.clamp(1, cap_ms),
            cap_ms,
            reminder_ms: reminder_ms.min(POLL_MS_LAST),
            is_rejected: false,
            streak: 0,
            window_ms: 0,
            window_start_ms: 0,
            probe_taken: false,
            last_log_ms: 0,
        }
    }

    /// Whether the credentials are currently held as rejected.
    pub fn is_rejected(&self) -> bool {
        self.is_rejected
    }

    /// `Auth_Step`. `now_ms` is on the wrapping gate clock (`0 ..= GATE_MS_LAST`).
    pub fn step(&mut self, event: AuthEvent, now_ms: u64) -> AuthOutput {
        let was = self.is_rejected;
        let mut out = AuthOutput {
            probe_allowed: true,
            log_rejected: false,
            log_recovered: false,
            log_reminder: false,
            wait_ms: 0,
        };
        match event {
            AuthEvent::Rejected => {
                if !self.is_rejected {
                    *self = AuthBackoff {
                        is_rejected: true,
                        streak: 1,
                        window_ms: self.base_ms,
                        window_start_ms: now_ms,
                        probe_taken: true,
                        last_log_ms: now_ms,
                        ..*self
                    };
                } else {
                    self.window_ms = if self.window_ms > self.cap_ms / 2 {
                        self.cap_ms
                    } else {
                        2 * self.window_ms
                    };
                    if self.streak < ERROR_STREAK_LAST {
                        self.streak += 1;
                    }
                    self.window_start_ms = now_ms;
                    self.probe_taken = true;
                }
            }
            AuthEvent::RequestOk => {
                let last_log_ms = if was { now_ms } else { self.last_log_ms };
                *self = AuthBackoff {
                    last_log_ms,
                    ..AuthBackoff::new(self.base_ms, self.cap_ms, self.reminder_ms)
                };
            }
            AuthEvent::TransientError => {}
            AuthEvent::Probe => {
                if self.is_rejected {
                    if !self.probe_taken
                        || elapsed_ms(now_ms, self.window_start_ms) >= self.window_ms
                    {
                        self.window_start_ms = now_ms;
                        self.probe_taken = true;
                    } else {
                        out.probe_allowed = false;
                    }
                }
            }
            AuthEvent::Tick => {
                if self.is_rejected
                    && self.reminder_ms > 0
                    && elapsed_ms(now_ms, self.last_log_ms) >= self.reminder_ms
                {
                    self.last_log_ms = now_ms;
                    out.log_reminder = true;
                }
            }
        }
        if event != AuthEvent::Probe {
            out.probe_allowed = !self.is_rejected;
        }
        out.log_rejected = self.is_rejected && !was;
        out.log_recovered = was && !self.is_rejected;
        if self.is_rejected {
            let e = elapsed_ms(now_ms, self.window_start_ms);
            out.wait_ms = self.window_ms.saturating_sub(e);
        }
        out
    }
}

// ---------------------------------------------------------------------------------------
// Transport pool (`transport_pool.json`, decision `transport.pool-overflow`)
// ---------------------------------------------------------------------------------------

/// `Pool_Streams'Last`.
const POOL_STREAMS_LAST: u32 = 1_000;
/// `Pool_Connections'Last`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
const POOL_CONNECTIONS_LAST: u32 = 10_000;
/// `Reconnect_Count'Last`.
const RECONNECTS_LAST: u64 = 1_000_000_000;
/// `Initiation_Wait_Ms'Last`.
pub(crate) const POOL_WAIT_MS_LAST: u64 = 600_000;

/// `Wire_Capacity`: connections x streams per connection.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) fn wire_capacity(connections: u32, streams: u32) -> u32 {
    connections * streams
}

/// `Pool_Size_For`: the connections needed to carry `cap` concurrent requests
/// (`ceil(cap / streams)`).
pub(crate) fn pool_size_for(cap: u32, streams: u32) -> u32 {
    cap.div_ceil(streams)
}

/// `Transport_Pool_State`: the layer between "the kernel admitted this call" and "the
/// bytes are on the wire" (decision `transport.pool-overflow`).
///
/// Admitted in-flight never exceeds the wire capacity (`connections x streams`), so no
/// call waits in the HTTP library's own queue; overflow is decided here (fail fast, or
/// block to a deadline); a new connection is opened only when every open one is busy, and
/// reconnects are counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TransportPool {
    pub connections: u32,
    pub streams: u32,
    pub cap: u32,
    pub overflow: InitiationOverflow,
    pub max_wait_ms: u64,
    pub in_flight: u32,
    pub open: u32,
    pub lost: u32,
    pub orphaned: u32,
    pub reconnects: u64,
}

impl TransportPool {
    /// `Make_Transport_Pool`: the pool sized from the admission cap (the default).
    pub fn new(cap: u32, streams: u32, overflow: InitiationOverflow, max_wait_ms: u64) -> Self {
        let cap = cap.clamp(1, SLOTS_LAST);
        let streams = streams.clamp(1, POOL_STREAMS_LAST);
        TransportPool {
            connections: pool_size_for(cap, streams),
            streams,
            cap,
            overflow,
            max_wait_ms: max_wait_ms.min(POOL_WAIT_MS_LAST),
            in_flight: 0,
            open: 0,
            lost: 0,
            orphaned: 0,
            reconnects: 0,
        }
    }

    /// `Make_Bounded_Transport_Pool`: admission bounded to a fixed pool.
    #[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
    pub fn bounded(
        connections: u32,
        streams: u32,
        cap: u32,
        overflow: InitiationOverflow,
        max_wait_ms: u64,
    ) -> Self {
        let connections = connections.clamp(1, POOL_CONNECTIONS_LAST);
        let streams = streams.clamp(1, POOL_STREAMS_LAST);
        TransportPool {
            connections,
            streams,
            cap: cap
                .clamp(1, SLOTS_LAST)
                .min(wire_capacity(connections, streams)),
            overflow,
            max_wait_ms: max_wait_ms.min(POOL_WAIT_MS_LAST),
            in_flight: 0,
            open: 0,
            lost: 0,
            orphaned: 0,
            reconnects: 0,
        }
    }

    /// `Wire_Capacity` of this pool.
    #[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
    pub fn wire_capacity(&self) -> u32 {
        wire_capacity(self.connections, self.streams)
    }

    /// `Live_In_Flight`: calls in flight on connections that are still open.
    pub fn live_in_flight(&self) -> u32 {
        self.in_flight - self.orphaned
    }

    /// `Idle_Streams`: free streams on the connections that are open now.
    pub fn idle_streams(&self) -> u32 {
        (self.open * self.streams).saturating_sub(self.live_in_flight())
    }

    /// `Closed_Orphans`: the calls orphaned when one open connection closes.
    fn closed_orphans(&self, calls: u32) -> u32 {
        let live = self.live_in_flight();
        let remaining = (self.open - 1) * self.streams;
        calls
            .min(self.streams.min(live))
            .max(live.saturating_sub(remaining))
    }

    /// `Pool_Acquire`: ask to put one call on the wire. `waited_ms` is how long it has
    /// already waited. Returns the admission and `New_Connection` (the adapter opens one
    /// more connection for this call; otherwise it reuses an open one).
    pub fn acquire(&mut self, waited_ms: u64) -> (InitiationAdmission, bool) {
        if self.overflow == InitiationOverflow::Block
            && waited_ms > 0
            && waited_ms >= self.max_wait_ms
        {
            (InitiationAdmission::Rejected, false)
        } else if self.in_flight < self.cap {
            let new_connection = self.idle_streams() == 0;
            if new_connection {
                // Every open stream is busy and in_flight < cap <= wire capacity, so a
                // connection slot is free.
                debug_assert!(self.open < self.connections);
                self.open += 1;
                if self.lost > 0 {
                    self.lost -= 1;
                    self.reconnects = (self.reconnects + 1).min(RECONNECTS_LAST);
                }
            }
            self.in_flight += 1;
            (InitiationAdmission::Admitted, new_connection)
        } else if self.overflow == InitiationOverflow::Block && waited_ms < self.max_wait_ms {
            (InitiationAdmission::Wait, false)
        } else {
            (InitiationAdmission::Rejected, false)
        }
    }

    /// `Pool_Release`: a call is done (response, error or timeout). Its connection stays
    /// open (keep-alive). `on_closed_connection`: the call's connection closed while it
    /// was in flight, so its release frees no stream. Clamps at 0.
    pub fn release(&mut self, on_closed_connection: bool) {
        if on_closed_connection && self.orphaned > 0 {
            self.orphaned -= 1;
            self.in_flight -= 1;
        } else if self.in_flight > 0 {
            self.in_flight -= 1;
            self.orphaned = self.orphaned.min(self.in_flight);
        }
    }

    /// `Pool_Connection_Closed`: an open connection closed with `calls` calls in flight
    /// on it. No-op when none is open.
    #[allow(dead_code)] // the reqwest connector cannot observe a close; replayed by the golden traces
    pub fn connection_closed(&mut self, calls: u32) {
        if self.open > 0 {
            self.orphaned += self.closed_orphans(calls);
            self.open -= 1;
            self.lost += 1;
        }
    }

    /// Adapter reconciliation: a connect granted by [`acquire`](Self::acquire) never
    /// opened (it failed, or its call reused another connection). Clamps at 0.
    pub fn connect_abandoned(&mut self) {
        self.open = self.open.saturating_sub(1);
    }

    /// Adapter reconciliation: a lost connection's replacement opened outside a grant
    /// (a kept-alive connection closed while idle and its call reconnected). No-op when
    /// every connection slot is already open.
    pub fn replacement_opened(&mut self) {
        if self.open < self.connections {
            self.open += 1;
            if self.lost > 0 {
                self.lost -= 1;
                self.reconnects = (self.reconnects + 1).min(RECONNECTS_LAST);
            }
            // The reconnecting call is live again on its replacement.
            self.orphaned = self.orphaned.saturating_sub(1);
        }
    }
}

/// `Call_Timing`: same definition in every SDK.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct CallTiming {
    /// Admission to bytes on the wire.
    pub queued_ms: u64,
    /// Bytes on the wire to response.
    pub server_ms: u64,
}

/// `Split_Timing`: requires `admitted_at <= sent_at <= responded_at` (monotonic ms).
pub(crate) fn split_timing(
    admitted_at_ms: u64,
    sent_at_ms: u64,
    responded_at_ms: u64,
) -> CallTiming {
    CallTiming {
        queued_ms: sent_at_ms.saturating_sub(admitted_at_ms),
        server_ms: responded_at_ms.saturating_sub(sent_at_ms),
    }
}

#[cfg(test)]
#[path = "contract_replay_tests.rs"]
mod replay_tests;
