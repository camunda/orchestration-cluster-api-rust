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

/// `Is_Not_Applied_Status`: the server rejected the command before applying it, so a
/// resend is always safe.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) fn is_not_applied_status(status: i32) -> bool {
    status == 429 || status == 503
}

/// `Is_Outcome_Unknown_Status`: the command reached the server and may have been applied.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) fn is_outcome_unknown_status(status: i32) -> bool {
    status >= 500 && status != 503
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
    /// False for a non-idempotent ordinary call (create, deploy, broadcast, publish
    /// without id): an unknown outcome is never resent unless `retry_unknown_outcome`.
    pub idempotent: bool,
    /// The caller's opt-in to resend a non-idempotent call after an unknown outcome.
    pub retry_unknown_outcome: bool,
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
    if !i.idempotent {
        let unknown_status = is_job_command_outcome_unknown(i.status, i.request_sent);
        let unknown_now = i.saw_unknown || unknown_status;
        if is_job_command_retryable(i.status, i.request_sent)
            || (i.retry_unknown_outcome && is_retryable_status(i.status) && unknown_status)
        {
            return if can_retry {
                retry_now()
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
        idempotent: i.idempotent,
        retry_unknown_outcome: i.retry_unknown_outcome,
    };
    step(ordinary)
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
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitiationOverflow {
    FailFast,
    Block,
}

/// `Initiation_Admission`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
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
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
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
    /// Outcomes in the current recovery window (Rust SDK #203 rules).
    pub window_backpressure: u32,
    pub window_healthy: u32,
    pub last_outcome_ms: u64,
    pub has_last_outcome: bool,
}

/// `Min_Ratio_Samples`: a recovery window is judged once it holds this many outcomes.
const MIN_RATIO_SAMPLES: u32 = 10;
/// `Low_Ratio_Percent`: a sampled window below this backpressure ratio is recovering.
const LOW_RATIO_PERCENT: u32 = 10;
/// `Window_Idle_Reset_Ms`: no outcome for this long drops the carried window.
const WINDOW_IDLE_RESET_MS: u64 = 10_000;
/// `Window_Count'Last`.
const WINDOW_COUNT_LAST: u32 = 1_000_000;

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
    /// `Default_Floor_Backoff_Base_Ms`.
    pub const FLOOR_BACKOFF_BASE_MS: u64 = 25;
    /// `Default_Floor_Backoff_Cap_Ms`.
    pub const FLOOR_BACKOFF_CAP_MS: u64 = 2_000;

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
            window_backpressure: 0,
            window_healthy: 0,
            last_outcome_ms: 0,
            has_last_outcome: false,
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

    /// `Count_Outcome`: count one outcome; halve both counters first when either is full,
    /// so the judged ratio is preserved.
    fn count_outcome(&mut self, is_bp: bool) {
        if self.window_backpressure == WINDOW_COUNT_LAST || self.window_healthy == WINDOW_COUNT_LAST
        {
            self.window_backpressure /= 2;
            self.window_healthy /= 2;
        }
        if is_bp {
            self.window_backpressure += 1;
        } else {
            self.window_healthy += 1;
        }
    }

    fn clear_healthy_since(&mut self) {
        self.has_healthy_since = false;
        self.healthy_since_ms = 0;
    }

    fn clear_window(&mut self) {
        self.window_backpressure = 0;
        self.window_healthy = 0;
    }

    /// `Judge_Window`: returns `(sampled, low)`; resets the window when sampled.
    fn judge_window(&mut self) -> (bool, bool) {
        let bp = u64::from(self.window_backpressure);
        let total = bp + u64::from(self.window_healthy);
        let sampled = total >= u64::from(MIN_RATIO_SAMPLES);
        if sampled {
            self.clear_window();
        }
        (
            sampled,
            sampled && bp * 100 < total * u64::from(LOW_RATIO_PERCENT),
        )
    }

    /// `Begin_Outcome`: stamp an outcome; drop a carried window after an idle gap.
    fn begin_outcome(&mut self, now_ms: u64) {
        if self.has_last_outcome && elapsed_ms(now_ms, self.last_outcome_ms) > WINDOW_IDLE_RESET_MS
        {
            // Unjudged pressure must not keep a sustained-health clock alive.
            if self.window_backpressure > 0 {
                self.clear_healthy_since();
            }
            self.clear_window();
        }
        self.last_outcome_ms = now_ms;
        self.has_last_outcome = true;
    }

    /// `Judge_Unlimited_Window`: while unlimited with a sustained-health clock, once per
    /// recovery interval a sampled window that is not low-ratio clears the clock.
    fn judge_unlimited_window(&mut self, now_ms: u64) {
        if self.observe_only || !self.unlimited || !self.has_healthy_since {
            return;
        }
        if elapsed_ms(now_ms, self.last_recover_ms) < self.recovery_interval {
            return;
        }
        self.last_recover_ms = now_ms;
        let (sampled, low) = self.judge_window();
        if sampled && !low {
            self.clear_healthy_since();
        }
    }

    /// `Permits_Max + Recovery_Step` (saturating), raised to the multiplicative step
    /// when growth is enabled.
    fn grown_low(&self) -> u32 {
        let mut grown = self
            .permits_max
            .saturating_add(self.recovery_step)
            .min(SLOTS_LAST);
        if self.grow_enabled {
            grown = grown.max(scale_up(self.permits_max, self.grow_num, self.grow_den));
        }
        grown
    }

    /// `On_Http_Backpressure`.
    pub fn on_backpressure(&mut self, now_ms: u64) {
        // A signal after a long silence while unlimited is a fresh episode: expire the
        // stale sustained-health clock.
        if self.unlimited
            && self.has_healthy_since
            && elapsed_ms(now_ms, self.last_event_ms) >= self.unlimited_after_ms
        {
            self.clear_healthy_since();
        }
        self.begin_outcome(now_ms);
        self.last_event_ms = now_ms;
        self.consecutive = self.consecutive.saturating_add(1);
        self.count_outcome(true);
        self.judge_unlimited_window(now_ms);
        if self.consecutive > 1 || self.consecutive >= self.severe_threshold {
            self.clear_healthy_since();
        }
        if !self.observe_only && self.unlimited && !self.has_healthy_since {
            self.permits_max = self.bootstrap;
            self.unlimited = false;
            if self.generation < GENERATION_LAST {
                self.generation += 1;
            }
            self.clear_window();
        }
        let next = if self.consecutive >= self.severe_threshold {
            self.severity = Severity::Severe;
            if self.observe_only || self.unlimited {
                return;
            }
            scale_down(self.permits_max, self.severe_num, self.severe_den)
        } else {
            if self.severity == Severity::Healthy && !self.has_healthy_since {
                self.severity = Severity::Soft;
            }
            if self.observe_only
                || self.unlimited
                || self.severity == Severity::Healthy
                || self.has_healthy_since
            {
                return;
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

    /// `On_Http_Healthy`.
    pub fn on_healthy(&mut self, now_ms: u64) {
        self.begin_outcome(now_ms);
        // A success breaks the run: `consecutive` counts back-to-back signals.
        self.consecutive = 0;
        if !self.unlimited || self.has_healthy_since {
            self.count_outcome(false);
        }
        self.judge_unlimited_window(now_ms);
        self.maybe_recover(now_ms);
    }

    /// `Maybe_Recover`.
    fn maybe_recover(&mut self, now_ms: u64) {
        if self.observe_only || self.unlimited {
            return;
        }
        if elapsed_ms(now_ms, self.last_recover_ms) < self.recovery_interval {
            return;
        }
        self.last_recover_ms = now_ms;
        let (sampled, low) = self.judge_window();
        // A sampled window that is not low-ratio is sustained pressure.
        let worsening = sampled && !low;
        if worsening {
            self.clear_healthy_since();
            if self.severity == Severity::Healthy {
                self.severity = Severity::Soft;
            }
        }
        // Quiet only counts while no unjudged signal is carried over.
        let quiet = elapsed_ms(now_ms, self.last_event_ms) > self.decay_quiet_ms
            && self.window_backpressure == 0;
        if (quiet || low) && !worsening {
            match self.severity {
                Severity::Severe => self.severity = Severity::Soft,
                Severity::Soft => self.severity = Severity::Healthy,
                Severity::Healthy => {}
            }
            if self.severity == Severity::Healthy {
                self.consecutive = 0;
                if !self.has_healthy_since {
                    self.has_healthy_since = true;
                    self.healthy_since_ms = now_ms;
                }
            }
        }
        if self.severity == Severity::Healthy {
            if self.window_backpressure > 0 {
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
                self.clear_window();
                return;
            }
            if low {
                self.permits_max = self.grown_low();
            } else if self.grow_enabled {
                self.permits_max = scale_up(self.permits_max, self.grow_num, self.grow_den);
            }
            return;
        }
        if low {
            self.permits_max = self.grown_low();
            return;
        }
        if self.permits_max < self.bootstrap {
            self.permits_max = self
                .permits_max
                .saturating_add(self.recovery_step)
                .min(SLOTS_LAST)
                .min(self.bootstrap);
        }
    }

    /// `At_Floor`: capped at the floor.
    pub fn at_floor(&self) -> bool {
        !self.unlimited && self.permits_max == self.floor
    }

    /// `Gate_Floor_Backoff` (decision `gate.floor-backoff`): the `(min, max)` wait before
    /// the next call when the gate is capped at its floor and calls keep getting 429.
    /// `(0, 0)` when not at the floor or no backpressure was seen.
    pub fn floor_backoff(&self, base_ms: u64, cap_ms: u64) -> (u64, u64) {
        if self.at_floor() && self.consecutive > 0 {
            let d = retry_delay_ms(self.consecutive.min(MAX_ATTEMPT), base_ms, cap_ms);
            return (jitter_min(d), d);
        }
        (0, 0)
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

#[cfg(test)]
#[path = "contract_replay_tests.rs"]
mod replay_tests;

// ---------------------------------------------------------------------------------------
// Falcon adapter kernel (`falcon_link.json`)
// ---------------------------------------------------------------------------------------

/// `Default_Link_Base_Ms`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) const DEFAULT_LINK_BASE_MS: u64 = 250;
/// `Default_Link_Cap_Ms`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) const DEFAULT_LINK_CAP_MS: u64 = 30_000;
/// `Default_Link_Max_Failures`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) const DEFAULT_LINK_MAX_FAILURES: u32 = 6;
/// `Default_Link_Reprobe_Ms`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) const DEFAULT_LINK_REPROBE_MS: u64 = 30_000;
/// `Default_Link_Min_Up_Ms`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) const DEFAULT_LINK_MIN_UP_MS: u64 = 5_000;

/// `Falcon_Frame`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum FalconFrame {
    CommandResult,
    CreateResult,
    ActivationResponse,
    ActivationError,
    ProtocolError,
}

/// `Frame_Route`: the kernel events a Falcon frame maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) struct FrameRoute {
    pub class: SignalClass,
    /// `Some(event)`: the settle-machine event for this frame (`Has_Settle`).
    pub settle: Option<SettleEvent>,
    /// After `settle`, also `FallbackToRest`: retry over REST with the Falcon answer as
    /// attempt 1 (`Prior_Backpressure`).
    pub fallback: bool,
    /// The status to report on `class`.
    pub status: i64,
    /// The frame ends the link (`Link_Step Link_Lost`).
    pub lose_link: bool,
}

/// `Map_Frame`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) fn map_frame(frame: FalconFrame, status: i64) -> FrameRoute {
    let route = |class, settle, fallback, status, lose_link| FrameRoute {
        class,
        settle,
        fallback,
        status,
        lose_link,
    };
    match frame {
        FalconFrame::CommandResult => {
            let (settle, fallback) = if (200..=299).contains(&status) {
                (SettleEvent::AckOk, false)
            } else if status == 429 || status == 503 {
                (SettleEvent::AckNotApplied, true)
            } else if (400..=499).contains(&status) {
                (SettleEvent::AckRejected, false)
            } else {
                (SettleEvent::ErrorAfterSend, false)
            };
            route(SignalClass::Exempt, Some(settle), fallback, status, false)
        }
        FalconFrame::CreateResult => route(SignalClass::Initiation, None, false, status, false),
        FalconFrame::ActivationResponse => route(SignalClass::Activation, None, false, 200, false),
        FalconFrame::ActivationError => route(SignalClass::Activation, None, false, status, false),
        FalconFrame::ProtocolError => route(SignalClass::Exempt, None, false, status, true),
    }
}

#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
impl CommandSettle {
    /// `Settle_On_Link_Loss`: a command still in flight when the link drops. Sent ->
    /// Unknown (slot released once, never completed, never resent); Pending -> Pending on
    /// REST; final -> unchanged.
    pub fn settle_on_link_loss(&mut self) -> SettleOutput {
        self.step(SettleEvent::FallbackToRest)
    }
}

/// `Settle_Kind` of a job command (for `Rest_Resend_Safe`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum SettleKind {
    Complete,
    Fail,
    Throw,
}

/// `Rest_Resend_Safe`: may a port send a fresh REST command for a command left Unknown by
/// a lost link? Only complete / fail carrying a job key.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) fn rest_resend_safe(kind: SettleKind, has_job_key: bool) -> bool {
    has_job_key && matches!(kind, SettleKind::Complete | SettleKind::Fail)
}

/// `Link_Phase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum LinkPhase {
    Probing,
    Up,
    Lost,
    Reconnecting,
    RestOnly,
}

/// `Link_Event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum LinkEvent {
    ProbeOk,
    ProbeRejected,
    ProbeUnsupported,
    LinkLost,
    ReconnectOk,
    ReconnectFailed,
    Tick,
}

/// `Link_Action`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) enum LinkAction {
    None,
    Dial,
    UseFalcon,
    UseRest,
}

/// `Link_Output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) struct LinkOutput {
    pub action: LinkAction,
    pub fail_in_flight: bool,
    pub wait_min_ms: u64,
    pub wait_max_ms: u64,
    pub log_give_up: bool,
    pub ignored: bool,
}

/// `Falcon_Link_State`: the Falcon link lifecycle (probe, reconnect backoff, give-up and
/// re-probe).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) struct FalconLink {
    pub phase: LinkPhase,
    pub base_ms: u64,
    pub cap_ms: u64,
    pub max_failures: u32,
    /// 0: never probe again after giving up.
    pub reprobe_ms: u64,
    pub min_up_ms: u64,
    /// False after `ProbeUnsupported` (stock gateway): never re-probed.
    pub supported: bool,
    pub failures: u32,
    /// The un-jittered reconnect backoff (0 after a stable link).
    pub backoff_ms: u64,
    pub wait_min_ms: u64,
    pub wait_max_ms: u64,
    /// When the current phase was entered (gate clock).
    pub since_ms: u64,
}

#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
impl FalconLink {
    /// `Make_Falcon_Link`.
    pub fn new(
        base_ms: u64,
        cap_ms: u64,
        max_failures: u32,
        reprobe_ms: u64,
        min_up_ms: u64,
        now_ms: u64,
    ) -> Self {
        let base_ms = base_ms.max(1);
        FalconLink {
            phase: LinkPhase::Probing,
            base_ms,
            cap_ms: cap_ms.max(base_ms),
            max_failures: max_failures.clamp(1, 100),
            reprobe_ms,
            min_up_ms,
            supported: true,
            failures: 0,
            backoff_ms: 0,
            wait_min_ms: 0,
            wait_max_ms: 0,
            since_ms: now_ms,
        }
    }

    /// `Next_Link_Backoff`: `base_ms` first, then x2 up to `cap_ms`.
    fn next_backoff(&self) -> u64 {
        if self.backoff_ms == 0 {
            self.base_ms
        } else if self.backoff_ms > self.cap_ms / 2 {
            self.cap_ms
        } else {
            2 * self.backoff_ms
        }
    }

    /// `Uses_Falcon`.
    pub fn uses_falcon(&self) -> bool {
        self.phase == LinkPhase::Up
    }

    fn enter(&mut self, phase: LinkPhase, wait_ms: (u64, u64), now_ms: u64) {
        self.phase = phase;
        self.wait_min_ms = wait_ms.0;
        self.wait_max_ms = wait_ms.1;
        self.since_ms = now_ms;
    }

    /// `Link_Step`.
    pub fn step(&mut self, event: LinkEvent, now_ms: u64) -> LinkOutput {
        let elapsed = elapsed_ms(now_ms, self.since_ms);
        let mut action = LinkAction::None;
        let mut lose = false;
        let mut give_up = false;
        let mut changed = true;
        match (self.phase, event) {
            (LinkPhase::Probing, LinkEvent::ProbeOk) => {
                self.enter(LinkPhase::Up, (0, 0), now_ms);
                action = LinkAction::UseFalcon;
            }
            (LinkPhase::Probing, LinkEvent::ProbeRejected | LinkEvent::ProbeUnsupported) => {
                let again = event == LinkEvent::ProbeRejected;
                let w = if again { self.reprobe_ms } else { 0 };
                self.supported = again;
                self.failures = 0;
                self.backoff_ms = 0;
                self.enter(LinkPhase::RestOnly, (w, w), now_ms);
                action = LinkAction::UseRest;
            }
            (LinkPhase::Up, LinkEvent::LinkLost) => {
                let next = self.next_backoff();
                self.backoff_ms = next;
                self.enter(LinkPhase::Lost, (jitter_min(next), next), now_ms);
                lose = true;
            }
            (LinkPhase::Up, LinkEvent::Tick) if elapsed >= self.min_up_ms => {
                self.failures = 0;
                self.backoff_ms = 0;
            }
            (LinkPhase::Lost, LinkEvent::Tick) if elapsed >= self.wait_min_ms => {
                self.enter(LinkPhase::Reconnecting, (0, 0), now_ms);
                action = LinkAction::Dial;
            }
            (LinkPhase::Reconnecting, LinkEvent::ReconnectOk) => {
                self.phase = LinkPhase::Up;
                self.since_ms = now_ms;
                action = LinkAction::UseFalcon;
            }
            (LinkPhase::Reconnecting, LinkEvent::ReconnectFailed) => {
                if self.failures + 1 >= self.max_failures {
                    let w = if self.supported { self.reprobe_ms } else { 0 };
                    self.failures = 0;
                    self.backoff_ms = 0;
                    self.enter(LinkPhase::RestOnly, (w, w), now_ms);
                    action = LinkAction::UseRest;
                    give_up = true;
                } else {
                    let next = self.next_backoff();
                    self.failures += 1;
                    self.backoff_ms = next;
                    self.enter(LinkPhase::Lost, (jitter_min(next), next), now_ms);
                }
            }
            (LinkPhase::RestOnly, LinkEvent::Tick)
                if self.supported && self.reprobe_ms > 0 && elapsed >= self.reprobe_ms =>
            {
                self.enter(LinkPhase::Probing, (0, 0), now_ms);
                action = LinkAction::Dial;
            }
            _ => changed = false,
        }
        LinkOutput {
            action,
            fail_in_flight: lose,
            wait_min_ms: self.wait_min_ms,
            wait_max_ms: self.wait_max_ms,
            log_give_up: give_up,
            ignored: !changed,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Transport pool (`transport_pool.json`)
// ---------------------------------------------------------------------------------------

/// `Reconnect_Count'Last`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
const RECONNECT_COUNT_LAST: u32 = 1_000_000_000;

/// `Wire_Capacity`: how many calls the pool's connections carry at once.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) fn wire_capacity(connections: u32, streams: u32) -> u32 {
    connections * streams
}

/// `Pool_Size_For`: the fewest connections whose wire capacity covers `cap`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) fn pool_size_for(cap: u32, streams: u32) -> u32 {
    cap.div_ceil(streams.max(1)).max(1)
}

/// `Call_Timing`: `Split_Timing`'s result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
pub(crate) struct CallTiming {
    /// Admission to bytes on the wire.
    pub queued_ms: u64,
    /// Bytes on the wire to response.
    pub server_ms: u64,
}

/// `Split_Timing`.
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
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

/// `Pool_Call_Kind`: the class of a call that `Pool_Acquire` rejected locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoolCallKind {
    /// A user's ordinary request: the rejection is final.
    Ordinary,
    /// A terminal job command (complete / fail / throw error).
    JobCommand,
}

/// `Pool_Rejection_Step` (decision `transport.pool-rejected-command`): what to do with a
/// call the transport pool rejected locally (it was never sent). An ordinary call gives
/// up (`Terminal`). A job command retries with [`retry_delay_ms`] while the retry would be
/// sent before the job's lease deadline (`now_ms + delay < deadline_ms`), else gives up
/// (`Exhausted`). A deadline at or before `now_ms` (or unknown, 0) never retries.
pub(crate) fn pool_rejection_step(
    kind: PoolCallKind,
    attempt: u32,
    now_ms: u64,
    deadline_ms: u64,
    base_ms: u64,
    max_delay_ms: u64,
) -> RetryDecision {
    let attempt = attempt.clamp(1, MAX_ATTEMPT);
    let give_up = |reason| RetryDecision {
        action: RetryAction::GiveUp,
        reason,
        delay_ms: 0,
        next_attempt: attempt,
    };
    if kind == PoolCallKind::Ordinary {
        return give_up(GiveUpReason::Terminal);
    }
    // Bound the delays as `step` does, so both paths honour `RetryConfig`'s documented range.
    let max_delay_ms = max_delay_ms.clamp(1, MAX_DELAY_MS);
    let base_ms = base_ms.clamp(1, max_delay_ms);
    let delay = retry_delay_ms(attempt, base_ms, max_delay_ms);
    if deadline_ms > now_ms && delay < deadline_ms - now_ms {
        RetryDecision {
            action: RetryAction::Retry,
            reason: GiveUpReason::None,
            delay_ms: delay,
            next_attempt: (attempt + 1).min(MAX_ATTEMPT),
        }
    } else {
        give_up(GiveUpReason::Exhausted)
    }
}

/// `Transport_Pool_State`: admitted in-flight calls never exceed the wire capacity, so the
/// HTTP library holds no hidden queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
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
    pub reconnects: u32,
}

#[allow(dead_code)] // not wired into an adapter yet; replayed by the golden traces
impl TransportPool {
    fn with(
        connections: u32,
        streams: u32,
        cap: u32,
        overflow: InitiationOverflow,
        max_wait_ms: u64,
    ) -> Self {
        TransportPool {
            connections,
            streams,
            cap,
            overflow,
            max_wait_ms,
            in_flight: 0,
            open: 0,
            lost: 0,
            orphaned: 0,
            reconnects: 0,
        }
    }

    /// `Make_Transport_Pool`: size the pool from the cap.
    pub fn from_cap(
        cap: u32,
        streams: u32,
        overflow: InitiationOverflow,
        max_wait_ms: u64,
    ) -> Self {
        let cap = cap.clamp(1, SLOTS_LAST);
        let streams = streams.max(1);
        Self::with(
            pool_size_for(cap, streams),
            streams,
            cap,
            overflow,
            max_wait_ms,
        )
    }

    /// `Make_Bounded_Transport_Pool`: a fixed pool; the cap is clamped to its wire capacity.
    pub fn bounded(
        connections: u32,
        streams: u32,
        cap: u32,
        overflow: InitiationOverflow,
        max_wait_ms: u64,
    ) -> Self {
        let connections = connections.max(1);
        let streams = streams.max(1);
        let cap = cap
            .clamp(1, SLOTS_LAST)
            .min(wire_capacity(connections, streams));
        Self::with(connections, streams, cap, overflow, max_wait_ms)
    }

    /// `Live_In_Flight`.
    pub fn live_in_flight(&self) -> u32 {
        self.in_flight - self.orphaned
    }

    /// `Idle_Streams`.
    pub fn idle_streams(&self) -> u32 {
        (self.open * self.streams).saturating_sub(self.live_in_flight())
    }

    /// `Closed_Orphans`.
    fn closed_orphans(&self, calls: u32) -> u32 {
        let live = self.live_in_flight();
        let rest = (self.open - 1) * self.streams;
        calls
            .min(self.streams.min(live))
            .max(live.saturating_sub(rest))
    }

    /// `Pool_Acquire`: the admission, and whether the adapter opens one more connection
    /// for this call.
    pub fn acquire(&mut self, waited_ms: u64) -> (InitiationAdmission, bool) {
        let block = self.overflow == InitiationOverflow::Block;
        if block && waited_ms > 0 && waited_ms >= self.max_wait_ms {
            (InitiationAdmission::Rejected, false)
        } else if self.in_flight < self.cap {
            let new_connection = self.idle_streams() == 0;
            if new_connection {
                self.open += 1;
                if self.lost > 0 {
                    self.lost -= 1;
                    self.reconnects = (self.reconnects + 1).min(RECONNECT_COUNT_LAST);
                }
            }
            self.in_flight += 1;
            (InitiationAdmission::Admitted, new_connection)
        } else if block && waited_ms < self.max_wait_ms {
            (InitiationAdmission::Wait, false)
        } else {
            (InitiationAdmission::Rejected, false)
        }
    }

    /// `Pool_Release`. `on_closed_connection`: the call's connection closed while it was in
    /// flight, so its release frees no stream.
    pub fn release(&mut self, on_closed_connection: bool) {
        if on_closed_connection && self.orphaned > 0 {
            self.orphaned -= 1;
            self.in_flight -= 1;
        } else if self.in_flight > 0 {
            self.in_flight -= 1;
            self.orphaned = self.orphaned.min(self.in_flight);
        }
    }

    /// `Pool_Connection_Closed`: an open connection closed with `calls` in flight on it.
    pub fn connection_closed(&mut self, calls: u32) {
        if self.open > 0 {
            self.orphaned += self.closed_orphans(calls);
            self.open -= 1;
            self.lost += 1;
        }
    }
}

#[cfg(test)]
mod pool_rejection_bounds_tests {
    use super::*;

    /// `pool_rejection_step` bounds its delays like `step`: a base above the cap is
    /// capped, and a zero base still backs off.
    #[test]
    fn pool_rejection_step_normalizes_delays() {
        let d = pool_rejection_step(PoolCallKind::JobCommand, 1, 0, 2_500, 3_000, 2_000);
        assert_eq!(d.action, RetryAction::Retry);
        assert!(d.delay_ms <= 2_000, "{d:?}");
        let d = pool_rejection_step(PoolCallKind::JobCommand, 3, 0, 60_000, 0, 1_000);
        assert_eq!(d.action, RetryAction::Retry);
        assert!(d.delay_ms > 0, "{d:?}");
    }
}
