//! Transient-error retry with exponential backoff and full jitter.
//!
//! Every retry decision is made by the contract kernel's `Step`
//! ([`super::contract::step`]); this module is the adapter around it. It maps an error onto
//! the kernel's `(status, request_sent)` arguments, draws the jitter, sleeps on the injected
//! clock and checks the lease cut-off on the wall clock. Initiating operations that fail with
//! a retryable signal (HTTP 429/502/503/504, or a network-level error; a 504 that reports a
//! probe as over is not) are retried up to [`RetryConfig::max_attempts`] times with
//! exponentially increasing, fully-jittered delays. Non-retryable errors (4xx other than
//! 429, validation, serialization) fail immediately.

use std::future::Future;
use std::time::Duration;

use super::clock::Clock;
use super::config::{JobCommandRetryConfig, RetryConfig, UnfencedFailAndError};
use super::contract::{
    self, CallClass, GiveUpReason, InitiationStepInput, PoolCallKind, RetryAction, RetryCommand,
    StepInput,
};
use super::errors::{CamundaError, Result};
use super::random::Random;

/// Problem titles of a 504 that report the *end* of a probe rather than a transient failure:
/// a worker collected it and did not answer by its deadline, or it still waited for the values
/// of its secrets then. Retrying would create the probe again, and run the worker again, only
/// to fail the same way after another full timeout. A 504 titled `DEADLINE_EXCEEDED` (the
/// gateway timed out, for example after a leader change) stays retryable.
const TERMINAL_GATEWAY_TIMEOUTS: [&str; 2] = ["WORKER_DID_NOT_ANSWER", "SECRET_RESOLUTION_TIMEOUT"];

/// Whether an error body is a problem detail whose title is a terminal gateway timeout.
fn is_terminal_gateway_timeout(body: Option<&str>) -> bool {
    body.and_then(|b| serde_json::from_str::<serde_json::Value>(b).ok())
        .and_then(|v| v.get("title")?.as_str().map(str::to_owned))
        .is_some_and(|title| TERMINAL_GATEWAY_TIMEOUTS.contains(&title.as_str()))
}

/// Map an error onto the kernel's `(status, request_sent)` arguments. Status 0 is a
/// transport error; `request_sent` is false only when the connection failed before the
/// request went out. `None` means the call is over and is never retried: an error that is
/// not an HTTP or transport failure (validation, serialization, configuration), or a 504
/// that reports a probe as over.
fn call_status(err: &CamundaError) -> Option<(i32, bool)> {
    match err {
        // A request that could not be built was never sent and never will be: terminal.
        CamundaError::Network(e) if e.is_builder() => None,
        CamundaError::Network(e) => Some((0, !e.is_connect())),
        CamundaError::Api {
            status: 504, body, ..
        } if is_terminal_gateway_timeout(body.as_deref()) => None,
        CamundaError::Api { status, .. } => Some((i32::from(*status), true)),
        _ => None,
    }
}

/// Whether an error should trigger a retry of an ordinary call (`Is_Retryable_Status`).
#[cfg(test)]
pub(crate) fn is_retryable(err: &CamundaError) -> bool {
    call_status(err).is_some_and(|(status, _)| contract::is_retryable_status(status))
}

/// Whether a failed **job command** (`completeJob`, `failJob`, `throwJobError`) was **not
/// applied**: HTTP 429 or 503, or the connection failed before the request was sent
/// (`Is_Job_Command_Retryable`).
#[cfg(test)]
pub(crate) fn is_job_command_retryable(err: &CamundaError) -> bool {
    call_status(err).is_some_and(|(status, sent)| contract::is_job_command_retryable(status, sent))
}

/// Whether a failed job command's outcome is unknown: the server (or the network) failed
/// after the request may have reached the broker, so the command may have been applied
/// (`Is_Job_Command_Outcome_Unknown`).
pub(crate) fn is_unknown_outcome(err: &CamundaError) -> bool {
    match err {
        // A terminal probe timeout is still a 5xx after sending: its outcome is unknown.
        CamundaError::Api { status, .. } => {
            contract::is_job_command_outcome_unknown(i32::from(*status), true)
        }
        _ => call_status(err)
            .is_some_and(|(status, sent)| contract::is_job_command_outcome_unknown(status, sent)),
    }
}

/// Which job command is being sent, for the retry rule and its log lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobCommandKind {
    Complete,
    Fail,
    ThrowError,
}

impl JobCommandKind {
    fn name(self) -> &'static str {
        match self {
            JobCommandKind::Complete => "completeJob",
            JobCommandKind::Fail => "failJob",
            JobCommandKind::ThrowError => "throwError",
        }
    }

    /// The kernel's `RPC_Kind`, for the backpressure-gate rule.
    pub(crate) fn rpc(self) -> contract::RpcKind {
        match self {
            JobCommandKind::Complete => contract::RpcKind::Complete,
            JobCommandKind::Fail => contract::RpcKind::Fail,
            JobCommandKind::ThrowError => contract::RpcKind::Throw,
        }
    }

    /// The kernel's `Settle_Kind`, for `Rest_Resend_Safe`.
    pub(crate) fn settle_kind(self) -> contract::SettleKind {
        match self {
            JobCommandKind::Complete => contract::SettleKind::Complete,
            JobCommandKind::Fail => contract::SettleKind::Fail,
            JobCommandKind::ThrowError => contract::SettleKind::Throw,
        }
    }

    fn contract(self) -> RetryCommand {
        match self {
            JobCommandKind::Complete => RetryCommand::Complete,
            JobCommandKind::Fail => RetryCommand::Fail,
            JobCommandKind::ThrowError => RetryCommand::Throw,
        }
    }
}

/// The inputs of the job-command retry rule (issue #221) for one command.
#[derive(Debug, Clone, Copy)]
pub(crate) struct JobCommandPolicy {
    pub kind: JobCommandKind,
    /// The command carries a job lease token, so a late retry is fenced by the engine.
    pub fenced: bool,
    /// The trade-off switch for an unfenced fail / throw-error.
    pub retry: JobCommandRetryConfig,
    /// The job's deadline (epoch millis), when known. `within-lease` needs it: without a
    /// deadline there is no point before which a retry is safe, so it behaves as `off`.
    pub deadline_ms: Option<i64>,
    /// The answer an earlier attempt got on the Falcon command stream, counted as attempt 1
    /// of this (REST) command. `None` for a fresh command.
    pub prior: Option<PriorAttempt>,
}

/// How a Falcon attempt of a job command ended before the command moved to REST.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PriorAttempt {
    /// Answered with a not-applied status (429 / 503).
    NotApplied(u16),
    /// Sent, but the link dropped before its answer.
    Unknown,
}

impl PriorAttempt {
    fn into_result(self) -> Result<Attempt> {
        match self {
            PriorAttempt::NotApplied(status) => Err(CamundaError::Api {
                status,
                body: Some("rejected on the falcon command stream".into()),
            }),
            PriorAttempt::Unknown => Ok(Attempt::Unknown(CamundaError::Config(
                "falcon link dropped before the job command was acknowledged; outcome unknown"
                    .into(),
            ))),
        }
    }
}

/// How a job command ended.
#[derive(Debug)]
pub(crate) enum JobCommandOutcome {
    /// Applied, or a retry found it already applied / superseded (404, or 409 when fenced).
    Done,
    /// Failed with an error that is not retried under the rule. Not logged here.
    Failed(CamundaError),
    /// Retries ran out (or reached the lease deadline). Already logged once at warn.
    Exhausted(CamundaError),
}

impl JobCommandOutcome {
    pub(crate) fn into_result(self) -> Result<()> {
        match self {
            JobCommandOutcome::Done => Ok(()),
            JobCommandOutcome::Failed(e) | JobCommandOutcome::Exhausted(e) => Err(e),
        }
    }
}

/// The kernel's attempt bound for a configured `max_attempts`.
fn max_attempts(cfg: &RetryConfig) -> u32 {
    cfg.max_attempts.clamp(1, contract::MAX_ATTEMPT)
}

fn log_exhausted(job_key: &str, command: &str, attempt: u32, err: &CamundaError) {
    tracing::warn!(
        job_key,
        command,
        attempts = attempt,
        error = %err,
        "job {job_key}: {command} outcome unknown after {attempt} attempts; \
         the job will time out and be re-activated"
    );
}

/// Run a job command under the job-command retry rule (issue #221), deciding every attempt
/// with the contract kernel's `Step`:
///
/// | Command | Lease token present | No lease token |
/// |---|---|---|
/// | `completeJob` | retry not-applied and unknown | retry not-applied and unknown |
/// | `failJob` / `throwError` | retry not-applied and unknown | retry not-applied; unknown only with `within-lease`, until `deadline - margin` |
///
/// A 404 on a retry means the first attempt landed (or the job is gone): done. A 409 on a
/// retry of a fenced command means the job was re-activated: done (superseded). When the
/// retries run out, one warning is logged and no `failJob` is sent: the job times out and
/// is re-activated, so handlers must be idempotent.
pub(crate) async fn run_job_command<F, Fut>(
    cfg: &RetryConfig,
    clock: &dyn Clock,
    random: &dyn Random,
    job_key: &str,
    policy: JobCommandPolicy,
    mut op: F,
) -> JobCommandOutcome
where
    F: FnMut(SendCutoff) -> Fut,
    Fut: Future<Output = Result<Attempt>>,
{
    let command = policy.kind.name();
    let max_attempts = max_attempts(cfg);
    let within_lease = policy.retry.unfenced_fail_and_error == UnfencedFailAndError::WithinLease;
    let unknown_retry_bounded = !policy.fenced && policy.kind != JobCommandKind::Complete;
    // Unfenced fail / throw-error may retry an unknown outcome only until this point.
    let stop_at_ms = policy
        .deadline_ms
        .map(|d| d.saturating_sub(to_i64_saturating(u128::from(policy.retry.lease_margin_ms))));
    let mut attempt = 0u32;
    // Whether an earlier attempt's outcome was unknown (the kernel's `Saw_Unknown`).
    let mut saw_unknown = false;
    // Once an unfenced fail / throw-error saw an unknown outcome, every later attempt (for
    // any retryable error) must land before `stop_at_ms`: the first may still apply.
    let mut lease_bound = false;
    let mut last_err: Option<CamundaError> = None;
    // Once a pool rejection is retried, every later attempt must be sent before the job's
    // lease deadline: a late send of an unfenced command could hit a re-activated job.
    let mut pool_deadline_ms: Option<i64> = None;
    let mut prior = policy.prior;
    loop {
        // A lease-bound retry carries the cut-off, so the send path can re-check it after
        // work that may take time (an OAuth refresh) and right before the request goes out.
        let cutoff = SendCutoff {
            stop_ms: earliest(
                if lease_bound { stop_at_ms } else { None },
                pool_deadline_ms,
            ),
        };
        let attempted = match prior.take() {
            Some(prior) => prior.into_result(),
            None => op(cutoff).await,
        };
        let (err, status) = match attempted {
            Ok(Attempt::Sent) => return JobCommandOutcome::Done,
            Ok(Attempt::PastCutoff) => {
                let err = last_err.expect("a cut-off is only set on a retry");
                log_exhausted(job_key, command, attempt, &err);
                return JobCommandOutcome::Exhausted(err);
            }
            Ok(Attempt::PoolRejected(err)) => {
                // Never sent: retry with the contract backoff while the retry is sent
                // before the job's lease deadline, then report the failure.
                attempt = (attempt + 1).min(contract::MAX_ATTEMPT);
                let now = u64::try_from(wall_millis(clock)).unwrap_or(0);
                let deadline = policy
                    .deadline_ms
                    .and_then(|d| u64::try_from(d).ok())
                    .unwrap_or(0);
                let decision = contract::pool_rejection_step(
                    PoolCallKind::JobCommand,
                    attempt,
                    now,
                    deadline,
                    cfg.base_delay_ms,
                    cfg.max_delay_ms,
                );
                if decision.action != RetryAction::Retry {
                    tracing::warn!(
                        job_key,
                        command,
                        attempts = attempt,
                        error = %err,
                        "job {job_key}: {command} was never sent: the transport pool stayed \
                         full until the job's lease deadline; the job will time out and be \
                         re-activated"
                    );
                    return JobCommandOutcome::Exhausted(err);
                }
                // Jitter only shortens the delay, so the retry still lands before the deadline.
                let delay = jitter(decision.delay_ms, random);
                tracing::debug!(
                    job_key,
                    command,
                    attempt,
                    delay_ms = delay.as_millis() as u64,
                    error = %err,
                    "transport pool full: retrying job command"
                );
                pool_deadline_ms = policy.deadline_ms;
                clock.sleep(delay).await;
                let stop = earliest(
                    if lease_bound { stop_at_ms } else { None },
                    pool_deadline_ms,
                );
                if stop.is_some_and(|stop| wall_millis(clock) >= stop) {
                    log_exhausted(job_key, command, attempt, &err);
                    return JobCommandOutcome::Exhausted(err);
                }
                last_err = Some(err);
                continue;
            }
            // Unknown whatever its type: a transport failure after the request was sent.
            Ok(Attempt::Unknown(err)) => (err, Some((0, true))),
            Err(err) => {
                let status = call_status(&err);
                (err, status)
            }
        };
        attempt = (attempt + 1).min(contract::MAX_ATTEMPT);
        let Some((status, request_sent)) = status else {
            return JobCommandOutcome::Failed(err);
        };
        let unknown = contract::is_job_command_outcome_unknown(status, request_sent);
        let decision = contract::step(StepInput {
            class: CallClass::Job,
            attempt,
            status,
            request_sent,
            max_attempts,
            base_ms: cfg.base_delay_ms,
            max_delay_ms: cfg.max_delay_ms,
            command: policy.kind.contract(),
            fenced: policy.fenced,
            saw_unknown,
            // `within-lease` needs a known deadline: without one it behaves as `off`.
            within_cutoff: within_lease && stop_at_ms.is_some_and(|stop| wall_millis(clock) < stop),
            idempotent: true,
            retry_unknown_outcome: false,
        });
        saw_unknown |= unknown;
        lease_bound |= unknown && unknown_retry_bounded;
        match decision.action {
            RetryAction::Done => {
                tracing::debug!(
                    job_key,
                    command,
                    attempt,
                    status,
                    "job command retry got {status}: the first attempt landed, the job is \
                     gone, or it was re-activated (stale lease token)"
                );
                return JobCommandOutcome::Done;
            }
            RetryAction::GiveUp => {
                let ran_out = matches!(
                    decision.reason,
                    GiveUpReason::Exhausted | GiveUpReason::OutcomeUnknown
                ) && (attempt >= max_attempts
                    || (lease_bound && within_lease && stop_at_ms.is_some()));
                if ran_out {
                    log_exhausted(job_key, command, attempt, &err);
                    return JobCommandOutcome::Exhausted(err);
                }
                return JobCommandOutcome::Failed(err);
            }
            RetryAction::Retry => {}
        }
        let delay = jitter(decision.delay_ms, random);
        let past_lease = lease_bound
            && stop_at_ms.is_some_and(|stop| {
                wall_millis(clock).saturating_add(to_i64_saturating(delay.as_millis())) >= stop
            });
        if past_lease {
            log_exhausted(job_key, command, attempt, &err);
            return JobCommandOutcome::Exhausted(err);
        }
        tracing::debug!(
            job_key,
            command,
            attempt,
            delay_ms = delay.as_millis() as u64,
            error = %err,
            "retrying job command"
        );
        clock.sleep(delay).await;
        // The sleep may resume late: re-check the lease bound before the next attempt.
        if lease_bound && stop_at_ms.is_some_and(|stop| wall_millis(clock) >= stop) {
            log_exhausted(job_key, command, attempt, &err);
            return JobCommandOutcome::Exhausted(err);
        }
        last_err = Some(err);
    }
}

/// The point a job-command attempt must be sent before, when the attempt is a lease-bound
/// retry of an unfenced fail / throw-error. The send path checks it with
/// [`SendCutoff::passed`] after authenticating, right before sending.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SendCutoff {
    stop_ms: Option<i64>,
}

impl SendCutoff {
    /// Whether the cut-off has passed: the attempt must not be sent.
    ///
    /// When it has not, the cut-off is bound to the current admitted REST call, so a wait
    /// for a connection after this check cannot carry the request past it either.
    pub(crate) fn passed(&self, clock: &dyn Clock) -> bool {
        let Some(stop) = self.stop_ms else {
            return false;
        };
        if wall_millis(clock) >= stop {
            return true;
        }
        super::transport_pool::bind_send_cutoff(stop);
        false
    }
}

/// What a job-command attempt did.
#[derive(Debug)]
pub(crate) enum Attempt {
    /// The command was sent and applied.
    Sent,
    /// The cut-off passed before sending; nothing was sent.
    PastCutoff,
    /// The command failed with an error whose outcome is unknown whatever its type: e.g. a
    /// connect failure or a 429 / 503 after a redirect (the original request was sent and
    /// answered).
    Unknown(CamundaError),
    /// The transport pool rejected the attempt locally: nothing was sent. Decided by
    /// `Pool_Rejection_Step` (decision `transport.pool-rejected-command`).
    PoolRejected(CamundaError),
}

/// The stricter (earlier) of two optional cut-offs.
fn earliest(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Converts to `i64`, clamping values above `i64::MAX` instead of wrapping negative.
fn to_i64_saturating(v: u128) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// The clock's wall time in epoch milliseconds.
fn wall_millis(clock: &dyn Clock) -> i64 {
    clock
        .now_wall()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| to_i64_saturating(d.as_millis()))
        .unwrap_or(0)
}

/// Full jitter over the kernel's delay: `random(0, delay_ms)`. The jitter draw stays in the
/// adapter; the kernel decides the window.
fn jitter(delay_ms: u64, random: &dyn Random) -> Duration {
    Duration::from_millis((delay_ms as f64 * random.next_f64()) as u64)
}

/// The backoff delay for a given (zero-based) attempt: full jitter over the kernel's
/// `Retry_Delay_Ms`, i.e. `random(0, min(max_delay, base * 2^attempt))`.
#[cfg(test)]
fn backoff_delay(cfg: &RetryConfig, attempt: u32, random: &dyn Random) -> Duration {
    let max = cfg.max_delay_ms.clamp(1, contract::MAX_DELAY_MS);
    let base = cfg.base_delay_ms.clamp(1, max);
    let window = contract::retry_delay_ms((attempt + 1).min(contract::MAX_ATTEMPT), base, max);
    jitter(window, random)
}

/// Run `op`, retrying on transient failures per `cfg`, each decision made by the kernel's
/// `Step` for an ordinary call.
///
/// `op` is a factory so each attempt gets a fresh future.
pub(crate) async fn with_retry<T, F, Fut>(
    cfg: &RetryConfig,
    clock: &dyn Clock,
    random: &dyn Random,
    mut op: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let max_attempts = max_attempts(cfg);
    let mut attempt = 0u32;
    loop {
        let err = match op().await {
            Ok(value) => return Ok(value),
            Err(err) => err,
        };
        attempt = (attempt + 1).min(contract::MAX_ATTEMPT);
        let Some((status, request_sent)) = call_status(&err) else {
            return Err(err);
        };
        let decision = contract::step(StepInput {
            class: CallClass::Ordinary,
            attempt,
            status,
            request_sent,
            max_attempts,
            base_ms: cfg.base_delay_ms,
            max_delay_ms: cfg.max_delay_ms,
            command: RetryCommand::Complete,
            fenced: false,
            saw_unknown: false,
            within_cutoff: false,
            idempotent: true,
            retry_unknown_outcome: false,
        });
        if decision.action != RetryAction::Retry {
            return Err(err);
        }
        let delay = jitter(decision.delay_ms, random);
        tracing::debug!(
            attempt,
            max_attempts,
            delay_ms = delay.as_millis() as u64,
            error = %err,
            "retrying transient error"
        );
        clock.sleep(delay).await;
    }
}

/// Run an **initiating call** (`deployResource`, `publishMessage`, `broadcastSignal`),
/// each decision made by the kernel's `Initiation_Step`. A 429 / 503 is not retried
/// (`initiate.fail-fast`) unless `retry_backpressure` is set, and surfaces as
/// [`CamundaError::ServerBackpressure`], also once an opted-in retry budget is spent.
/// Every other failure is retried as [`with_retry`] does.
pub(crate) async fn with_retry_initiating<T, F, Fut>(
    cfg: &RetryConfig,
    clock: &dyn Clock,
    random: &dyn Random,
    retry_backpressure: bool,
    mut op: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let max_attempts = max_attempts(cfg);
    let mut attempt = 0u32;
    loop {
        let err = match op().await {
            Ok(value) => return Ok(value),
            Err(err) => err,
        };
        attempt = (attempt + 1).min(contract::MAX_ATTEMPT);
        let Some((status, request_sent)) = call_status(&err) else {
            return Err(err);
        };
        let decision = contract::initiation_step(InitiationStepInput {
            attempt,
            status,
            request_sent,
            max_attempts,
            base_ms: cfg.base_delay_ms,
            max_delay_ms: cfg.max_delay_ms,
            saw_unknown: false,
            idempotent: true,
            retry_unknown_outcome: false,
            retry_backpressure,
        });
        if decision.action != RetryAction::Retry {
            return Err(if contract::is_backpressure_status(status) {
                server_backpressure(err)
            } else {
                err
            });
        }
        let delay = jitter(decision.delay_ms, random);
        tracing::debug!(
            attempt,
            max_attempts,
            delay_ms = delay.as_millis() as u64,
            error = %err,
            "retrying initiating call"
        );
        clock.sleep(delay).await;
    }
}

/// Wrap a 429 / 503 as [`CamundaError::ServerBackpressure`] (once).
fn server_backpressure(err: CamundaError) -> CamundaError {
    if err.is_server_backpressure() {
        err
    } else {
        CamundaError::ServerBackpressure {
            source: Box::new(err),
        }
    }
}

/// How a non-idempotent attempt failed, so the retry policy can tell a failure that never
/// reached the server from one whose request was dispatched.
#[derive(Debug)]
pub(crate) enum NonIdempotentFailure {
    /// The request was never dispatched (e.g. an auth/token or configuration failure while
    /// preparing it). Retried like an ordinary call; never an unknown outcome on its own.
    NotSent(CamundaError),
    /// The request was dispatched (or may have been). `pre_dispatch_known` says a connect
    /// failure is known to be pre-dispatch: no redirect was followed, on a client that
    /// reports redirects. Otherwise a connect failure may be on a later hop, after the
    /// original request was sent, so its outcome is unknown.
    Dispatched {
        err: CamundaError,
        pre_dispatch_known: bool,
        /// The SDK observed a followed redirect. The original request was then sent and
        /// answered with a redirect, so *any* failure on a later hop (including a 429 /
        /// 503 that would otherwise mean "not applied") leaves the create's outcome
        /// unknown.
        redirected: bool,
    },
}

impl NonIdempotentFailure {
    /// A dispatched failure on a request that followed no redirect (tests, transports
    /// without redirects).
    #[cfg(test)]
    pub(crate) fn sent(err: CamundaError) -> Self {
        NonIdempotentFailure::Dispatched {
            err,
            pre_dispatch_known: true,
            redirected: false,
        }
    }
}

/// Wrap `err` as [`CamundaError::OutcomeUnknown`] (once).
fn outcome_unknown(err: CamundaError) -> CamundaError {
    if err.is_outcome_unknown() {
        err
    } else {
        CamundaError::OutcomeUnknown {
            source: Box::new(err),
        }
    }
}

/// Run a **non-idempotent** call (`createProcessInstance`), retrying failures that were
/// not applied (429 / 503, transport failure before sending, a failure preparing the
/// request) as [`with_retry`] does. A failure whose outcome is unknown (500 / 502 / 504,
/// a transport failure after sending or on a redirect hop) is not resent unless
/// `retry_unknown_outcome` is set; it surfaces as [`CamundaError::OutcomeUnknown`]. With
/// the opt-in it is resent within the same attempt budget. A 429 / 503 is not retried
/// unless `retry_backpressure` is set (`initiate.fail-fast`); it surfaces as
/// [`CamundaError::ServerBackpressure`]. Once any attempt had an
/// unknown outcome, every later terminal error is still reported as outcome-unknown: a
/// later not-applied response does not resolve whether the earlier attempt applied.
pub(crate) async fn with_retry_non_idempotent<T, F, Fut>(
    cfg: &RetryConfig,
    clock: &dyn Clock,
    random: &dyn Random,
    retry_unknown_outcome: bool,
    retry_backpressure: bool,
    mut op: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<T, NonIdempotentFailure>>,
{
    let max_attempts = max_attempts(cfg);
    let mut attempt = 0u32;
    let mut saw_unknown = false;
    loop {
        let failure = match op().await {
            Ok(value) => return Ok(value),
            Err(failure) => failure,
        };
        attempt = (attempt + 1).min(contract::MAX_ATTEMPT);
        let (err, unknown, status) = match failure {
            NonIdempotentFailure::NotSent(err) => {
                let status = match &err {
                    // A request that could not be built is a permanent client error.
                    CamundaError::Network(e) if e.is_builder() => None,
                    CamundaError::Network(_) => Some((0, false)),
                    _ => None,
                };
                (err, false, status)
            }
            NonIdempotentFailure::Dispatched {
                err,
                pre_dispatch_known,
                redirected,
            } => {
                let builder = matches!(&err, CamundaError::Network(e) if e.is_builder());
                let later_hop = matches!(&err, CamundaError::Network(e) if e.is_connect() && !pre_dispatch_known);
                let unknown = !builder
                    && (redirected
                        || later_hop
                        || err.is_outcome_unknown()
                        || is_unknown_outcome(&err));
                let status = if unknown { None } else { call_status(&err) };
                (err, unknown, status)
            }
        };
        saw_unknown |= unknown;
        let finish = |err: CamundaError| {
            if saw_unknown {
                outcome_unknown(err)
            } else {
                err
            }
        };
        let delay_ms = if unknown {
            // A 429 / 503 is only resent with the backpressure opt-in, even when the
            // outcome is unknown (redirected, or classified unknown by a custom client).
            let backpressure = err
                .status()
                .is_some_and(|s| contract::is_backpressure_status(i32::from(s)));
            if !retry_unknown_outcome
                || attempt >= max_attempts
                || (backpressure && !retry_backpressure)
            {
                return Err(finish(err));
            }
            let max = cfg.max_delay_ms.clamp(1, contract::MAX_DELAY_MS);
            contract::retry_delay_ms(attempt, cfg.base_delay_ms.clamp(1, max), max)
        } else {
            let Some((status, request_sent)) = status else {
                return Err(finish(err));
            };
            // Earlier unknown outcomes are reported by `finish`; the kernel decides only
            // whether this not-applied failure is retried.
            let decision = contract::initiation_step(InitiationStepInput {
                attempt,
                status,
                request_sent,
                max_attempts,
                base_ms: cfg.base_delay_ms,
                max_delay_ms: cfg.max_delay_ms,
                saw_unknown: false,
                idempotent: false,
                retry_unknown_outcome,
                retry_backpressure,
            });
            if decision.action != RetryAction::Retry {
                return Err(
                    if !saw_unknown && contract::is_backpressure_status(status) {
                        server_backpressure(err)
                    } else {
                        finish(err)
                    },
                );
            }
            decision.delay_ms
        };
        let delay = jitter(delay_ms, random);
        tracing::debug!(
            attempt,
            max_attempts,
            unknown_outcome = unknown,
            delay_ms = delay.as_millis() as u64,
            error = %err,
            "retrying non-idempotent call"
        );
        clock.sleep(delay).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::LazyLock;

    /// These exercise retry ordering, not clock behaviour, so they keep real time — which is
    /// already virtual under start_paused.
    static LIVE: LazyLock<std::sync::Arc<dyn Clock>> =
        LazyLock::new(super::super::clock::live_clock);
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Draws the same value every time.
    #[derive(Debug)]
    struct Fixed(f64);

    impl Random for Fixed {
        fn next_f64(&self) -> f64 {
            self.0
        }
    }

    /// The backoff is the draw scaled onto the capped exponential window, so a controlled
    /// draw yields the exact delay rather than a range.
    #[test]
    fn backoff_scales_the_draw_onto_the_capped_window() {
        let cfg = RetryConfig {
            max_attempts: 10,
            base_delay_ms: 100,
            max_delay_ms: 5_000,
        };
        for (attempt, want_ms) in [(0, 25), (3, 200), (6, 1_250), (40, 1_250)] {
            assert_eq!(
                backoff_delay(&cfg, attempt, &Fixed(0.25)),
                Duration::from_millis(want_ms),
                "attempt {attempt}"
            );
        }
    }

    fn cfg() -> RetryConfig {
        RetryConfig {
            max_attempts: 4,
            base_delay_ms: 1,
            max_delay_ms: 2,
        }
    }

    #[test]
    fn retryable_classification() {
        assert!(is_retryable(&CamundaError::Api {
            status: 503,
            body: None
        }));
        assert!(is_retryable(&CamundaError::Api {
            status: 429,
            body: None
        }));
        assert!(!is_retryable(&CamundaError::Api {
            status: 404,
            body: None
        }));
        assert!(!is_retryable(&CamundaError::Validation("x".into())));
    }

    #[test]
    fn job_commands_retry_only_when_not_applied() {
        for status in [429, 503] {
            let e = CamundaError::Api { status, body: None };
            assert!(is_job_command_retryable(&e), "{status}");
            assert!(!is_unknown_outcome(&e), "{status}");
        }
        for status in [500, 502, 504] {
            let e = CamundaError::Api { status, body: None };
            assert!(!is_job_command_retryable(&e), "{status}");
            assert!(is_unknown_outcome(&e), "{status}");
        }
        for status in [400, 404, 409] {
            let e = CamundaError::Api { status, body: None };
            assert!(!is_job_command_retryable(&e), "{status}");
            assert!(!is_unknown_outcome(&e), "{status}");
        }
    }

    /// An unfenced fail whose outcome is unknown (504) is attempted once under `off`.
    #[tokio::test]
    async fn a_job_command_504_is_attempted_once() {
        let calls = AtomicU32::new(0);
        let outcome = run_job_command(
            &cfg(),
            LIVE.as_ref(),
            &Fixed(0.5),
            "7",
            policy(JobCommandKind::Fail, false),
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(gateway_timeout(Some("DEADLINE_EXCEEDED"))) }
            },
        )
        .await;
        assert!(outcome.into_result().is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// Run an unfenced `failJob` over real transport against `url`, counting attempts,
    /// under the job-command retry rule. `timeout` bounds each request.
    async fn post_job_command(url: &str, timeout: Duration, calls: &AtomicU32) -> Result<()> {
        let http = reqwest::Client::builder().timeout(timeout).build().unwrap();
        run_job_command(
            &cfg(),
            LIVE.as_ref(),
            &Fixed(0.5),
            "7",
            policy(JobCommandKind::Fail, false),
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                let http = http.clone();
                async move {
                    http.post(url).body("{}").send().await?;
                    Ok(Attempt::Sent)
                }
            },
        )
        .await
        .into_result()
    }

    /// A server that accepts each connection, reads the request, then either closes the
    /// socket without answering (`hold == false`) or holds it open unanswered. Returns its
    /// URL and the number of requests it received.
    async fn mute_server(hold: bool) -> (String, std::sync::Arc<AtomicU32>) {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v2/jobs/7/completion",
            listener.local_addr().unwrap()
        );
        let received = std::sync::Arc::new(AtomicU32::new(0));
        let seen = received.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    seen.fetch_add(1, Ordering::SeqCst);
                    if hold {
                        // Keep the socket open until the client gives up: drain any
                        // remaining request bytes (e.g. a separately sent body) until
                        // EOF or an error, so fragmentation cannot close it early.
                        while let Ok(n) = sock.read(&mut tmp).await {
                            if n == 0 {
                                break;
                            }
                        }
                    }
                });
            }
        });
        (url, received)
    }

    /// Issue #218: a refused connection never reached the server, so the job command is
    /// retried up to `max_attempts`.
    #[tokio::test]
    async fn a_refused_connection_is_retried_up_to_max_attempts() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let calls = AtomicU32::new(0);
        let err = post_job_command(
            &format!("http://{addr}/v2/jobs/7/completion"),
            Duration::from_secs(5),
            &calls,
        )
        .await
        .expect_err("nothing is listening");
        assert!(
            matches!(&err, CamundaError::Network(e) if e.is_connect()),
            "{err:?}"
        );
        assert!(!is_unknown_outcome(&err));
        assert_eq!(calls.load(Ordering::SeqCst), cfg().max_attempts);
    }

    /// An earlier unknown outcome is not resolved by later not-applied or client errors.
    #[tokio::test]
    async fn non_idempotent_unknown_outcome_survives_mixed_statuses() {
        for statuses in [
            &[504, 503][..],
            &[500, 429],
            &[502, 400],
            &[504, 503, 503, 503],
        ] {
            let (res, calls) = non_idempotent(statuses, true).await;
            let err = res.expect_err("fails");
            assert!(err.is_outcome_unknown(), "{statuses:?}: {err:?}");
            assert_eq!(err.status(), Some(*statuses.last().unwrap()));
            let want = if statuses.last() == Some(&400) {
                2
            } else {
                cfg().max_attempts
            };
            assert_eq!(calls, want, "{statuses:?}");
        }
    }

    /// A failure preparing the request (e.g. a token fetch) never sent the create: it is
    /// retried when transient and never reported as outcome-unknown.
    #[tokio::test]
    async fn non_idempotent_preparation_failures_are_not_unknown() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead = format!("http://{}/", listener.local_addr().unwrap());
        drop(listener);
        let (url, _received) = mute_server(false).await;
        let http = reqwest::Client::new();
        for target in [dead, url] {
            let calls = AtomicU32::new(0);
            let err =
                with_retry_non_idempotent(&cfg(), LIVE.as_ref(), &Fixed(0.5), false, true, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let req = http.post(&target).body("{}");
                    async move {
                        req.send()
                            .await
                            .map_err(|e| NonIdempotentFailure::NotSent(e.into()))?;
                        Ok(())
                    }
                })
                .await
                .expect_err("token endpoint fails");
            assert!(!err.is_outcome_unknown(), "{err:?}");
            assert_eq!(calls.load(Ordering::SeqCst), cfg().max_attempts, "{target}");
        }
        let calls = AtomicU32::new(0);
        let err =
            with_retry_non_idempotent(&cfg(), LIVE.as_ref(), &Fixed(0.5), false, true, || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err::<(), _>(NonIdempotentFailure::NotSent(CamundaError::config("bad"))) }
            })
            .await
            .expect_err("config");
        assert!(!err.is_outcome_unknown());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// Issue #218: the server read the command, then closed without answering. The command
    /// may have been applied, so it is sent exactly once and classed as an unknown outcome.
    #[tokio::test]
    async fn a_connection_closed_after_sending_is_not_retried() {
        let (url, received) = mute_server(false).await;
        let calls = AtomicU32::new(0);
        let err = post_job_command(&url, Duration::from_secs(5), &calls)
            .await
            .expect_err("the server closed without answering");
        assert!(is_unknown_outcome(&err), "{err:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(received.load(Ordering::SeqCst), 1);
    }

    /// Issue #218: a read timeout after sending is an unknown outcome: sent exactly once.
    #[tokio::test]
    async fn a_read_timeout_after_sending_is_not_retried() {
        let (url, received) = mute_server(true).await;
        let calls = AtomicU32::new(0);
        let err = post_job_command(&url, Duration::from_millis(200), &calls)
            .await
            .expect_err("the server never answers");
        assert!(
            matches!(&err, CamundaError::Network(e) if e.is_timeout()),
            "{err:?}"
        );
        assert!(is_unknown_outcome(&err), "{err:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(received.load(Ordering::SeqCst), 1);
    }

    fn gateway_timeout(title: Option<&str>) -> CamundaError {
        CamundaError::Api {
            status: 504,
            body: title.map(|t| format!(r#"{{"type":"about:blank","title":"{t}","status":504}}"#)),
        }
    }

    /// A probe that ran out of time is over: retrying would run its worker again for the same
    /// outcome. Every other 504, including one with no readable body, stays transient.
    #[test]
    fn terminal_probe_timeouts_are_not_retryable() {
        for title in ["WORKER_DID_NOT_ANSWER", "SECRET_RESOLUTION_TIMEOUT"] {
            assert!(!is_retryable(&gateway_timeout(Some(title))), "{title}");
        }
        assert!(is_retryable(&gateway_timeout(Some("DEADLINE_EXCEEDED"))));
        assert!(is_retryable(&gateway_timeout(None)));
        for body in ["not json", "[]", r#"{"title":7}"#, r#"{"detail":"x"}"#, ""] {
            assert!(
                is_retryable(&CamundaError::Api {
                    status: 504,
                    body: Some(body.to_string())
                }),
                "{body:?}"
            );
        }
    }

    /// The titles only mean "terminal" on a 504: the same title on another status is not
    /// special-cased, so 429/502/503 keep their retry behaviour whatever the body says.
    #[test]
    fn the_terminal_titles_do_not_change_other_statuses() {
        for status in [429, 502, 503] {
            assert!(is_retryable(&CamundaError::Api {
                status,
                body: Some(r#"{"title":"WORKER_DID_NOT_ANSWER"}"#.to_string())
            }));
        }
        assert!(!is_retryable(&CamundaError::Api {
            status: 404,
            body: None
        }));
    }

    #[tokio::test]
    async fn a_terminal_probe_timeout_is_attempted_once() {
        let calls = AtomicU32::new(0);
        let result: Result<u32> = with_retry(&cfg(), LIVE.as_ref(), &Fixed(0.5), || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err(gateway_timeout(Some("WORKER_DID_NOT_ANSWER"))) }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_transient_gateway_timeout_is_still_retried() {
        let calls = AtomicU32::new(0);
        let result: Result<u32> = with_retry(&cfg(), LIVE.as_ref(), &Fixed(0.5), || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err(gateway_timeout(Some("DEADLINE_EXCEEDED"))) }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn retries_until_success() {
        let calls = AtomicU32::new(0);
        let result: Result<u32> = with_retry(&cfg(), LIVE.as_ref(), &Fixed(0.5), || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 2 {
                    Err(CamundaError::Api {
                        status: 503,
                        body: None,
                    })
                } else {
                    Ok(n)
                }
            }
        })
        .await;
        assert_eq!(result.unwrap(), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn gives_up_after_max_attempts() {
        let calls = AtomicU32::new(0);
        let result: Result<u32> = with_retry(&cfg(), LIVE.as_ref(), &Fixed(0.5), || {
            calls.fetch_add(1, Ordering::SeqCst);
            async {
                Err(CamundaError::Api {
                    status: 503,
                    body: None,
                })
            }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn does_not_retry_non_retryable() {
        let calls = AtomicU32::new(0);
        let result: Result<u32> = with_retry(&cfg(), LIVE.as_ref(), &Fixed(0.5), || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err(CamundaError::Validation("nope".into())) }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
    #[tokio::test(start_paused = true)]
    async fn backoff_waits_on_the_injected_clock() {
        // Slice 1 built the seam and changed nothing; this is the assertion that would have
        // caught it staying unused. The recorded sleeps are the proof the wait came here
        // rather than going to `tokio::time::sleep` directly.
        let clock = std::sync::Arc::new(super::super::clock::RecordingClock::default());
        let calls = AtomicU32::new(0);

        let result: Result<u32> = with_retry(&cfg(), clock.as_ref(), &Fixed(0.5), || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 2 {
                    Err(CamundaError::Api {
                        status: 503,
                        body: None,
                    })
                } else {
                    Ok(n)
                }
            }
        })
        .await;

        assert!(result.is_ok());
        assert_eq!(
            clock.sleeps().len(),
            2,
            "two retries should have produced two waits on the injected clock"
        );
    }

    /// The same property for an arbitrary seed: the wait is exactly the one a replay of the
    /// seed predicts. Set CAMUNDA_TEST_SEED to the reported seed to reproduce.
    #[tokio::test(start_paused = true)]
    async fn backoff_is_replayable_for_any_seed() {
        use super::super::random::SeededRandom;
        let random = SeededRandom::from_env().expect("CAMUNDA_TEST_SEED should be a valid seed");
        let clock = std::sync::Arc::new(super::super::clock::RecordingClock::default());
        let cfg = RetryConfig {
            max_attempts: 2,
            base_delay_ms: 100,
            max_delay_ms: 5_000,
        };

        let _: Result<u32> = with_retry(&cfg, clock.as_ref(), &random, || async {
            Err(CamundaError::Api {
                status: 503,
                body: None,
            })
        })
        .await;

        let want =
            Duration::from_millis((100.0 * SeededRandom::new(random.seed()).next_f64()) as u64);
        assert!(
            want < Duration::from_millis(100),
            "{random}: predicted wait {want:?} is outside the full-jitter window"
        );
        assert_eq!(clock.sleeps(), vec![want], "{random}");
    }

    fn policy(kind: JobCommandKind, fenced: bool) -> JobCommandPolicy {
        JobCommandPolicy {
            kind,
            fenced,
            retry: JobCommandRetryConfig::default(),
            deadline_ms: None,
            prior: None,
        }
    }

    /// Run a job command whose every attempt times out at the gateway; return the outcome
    /// and the number of attempts.
    async fn always_unknown(
        cfg: &RetryConfig,
        clock: &dyn Clock,
        policy: JobCommandPolicy,
    ) -> (JobCommandOutcome, u32) {
        let calls = AtomicU32::new(0);
        let outcome = run_job_command(cfg, clock, &Fixed(1.0), "7", policy, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err(gateway_timeout(None)) }
        })
        .await;
        (outcome, calls.load(Ordering::SeqCst))
    }

    /// Issue #221: a fenced fail or throw-error is retried after an unknown outcome, as is
    /// a completion with or without a token; when retries run out it is `Exhausted`.
    #[tokio::test]
    async fn fenced_commands_and_completions_retry_unknown_outcomes() {
        for (kind, fenced) in [
            (JobCommandKind::Fail, true),
            (JobCommandKind::ThrowError, true),
            (JobCommandKind::Complete, true),
            (JobCommandKind::Complete, false),
        ] {
            let (outcome, calls) = always_unknown(&cfg(), &**LIVE, policy(kind, fenced)).await;
            assert_eq!(calls, 4, "{kind:?}/{fenced}");
            assert!(
                matches!(outcome, JobCommandOutcome::Exhausted(_)),
                "{outcome:?}"
            );
        }
    }

    /// Issue #221: unfenced fail / throw-error are not retried after an unknown outcome
    /// under `off`, nor under `within-lease` without a known deadline.
    #[tokio::test]
    async fn unfenced_fail_and_error_do_not_retry_unknown_when_off() {
        for kind in [JobCommandKind::Fail, JobCommandKind::ThrowError] {
            let (outcome, calls) = always_unknown(&cfg(), &**LIVE, policy(kind, false)).await;
            assert_eq!(calls, 1, "{kind:?}");
            assert!(
                matches!(outcome, JobCommandOutcome::Failed(_)),
                "{outcome:?}"
            );
            let mut p = policy(kind, false);
            p.retry.unfenced_fail_and_error = UnfencedFailAndError::WithinLease;
            let (_, calls) = always_unknown(&cfg(), &**LIVE, p).await;
            assert_eq!(calls, 1, "{kind:?}: no deadline, no within-lease retry");
        }
    }

    /// Issue #221: with `within-lease`, an unfenced fail is retried after an unknown outcome
    /// and stops before `deadline - margin`.
    #[tokio::test]
    async fn within_lease_retries_unfenced_fail_until_deadline_minus_margin() {
        let clock = super::super::clock::ManualClock::new();
        let now = wall_millis(&clock);
        let cfg = RetryConfig {
            max_attempts: 100,
            base_delay_ms: 1_000,
            max_delay_ms: 1_000,
        };
        let mut p = policy(JobCommandKind::Fail, false);
        p.retry.unfenced_fail_and_error = UnfencedFailAndError::WithinLease;
        p.retry.lease_margin_ms = 2_000;
        p.deadline_ms = Some(now + 7_500);
        let (outcome, calls) = always_unknown(&cfg, &clock, p).await;
        // Each backoff is 1 s (full jitter drawn at 1.0); the cut-off is now + 5.5 s, so
        // retries happen at +1 .. +5 s and the next one (+6 s) would pass it.
        assert_eq!(calls, 6);
        assert!(
            matches!(outcome, JobCommandOutcome::Exhausted(_)),
            "{outcome:?}"
        );
        assert!(wall_millis(&clock) < now + 5_500);
    }

    fn pool_full() -> CamundaError {
        CamundaError::Backpressure("transport pool full".into())
    }

    /// Decision `transport.pool-rejected-command`: a job command the transport pool
    /// rejected locally was never sent; it is retried with the contract backoff and sent
    /// once the pool admits it.
    #[tokio::test]
    async fn pool_rejected_job_command_is_retried_until_admitted() {
        let clock = super::super::clock::ManualClock::new();
        let mut p = policy(JobCommandKind::Complete, true);
        p.deadline_ms = Some(wall_millis(&clock) + 60_000);
        let calls = AtomicU32::new(0);
        let outcome = run_job_command(&cfg(), &clock, &Fixed(1.0), "7", p, |_| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 2 {
                    Ok(Attempt::PoolRejected(pool_full()))
                } else {
                    Ok(Attempt::Sent)
                }
            }
        })
        .await;
        assert!(matches!(outcome, JobCommandOutcome::Done), "{outcome:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    /// A rejected job command stops retrying once the next retry would not be sent before
    /// the job's lease deadline, and reports the failure.
    #[tokio::test]
    async fn pool_rejected_job_command_gives_up_at_the_lease_deadline() {
        let clock = super::super::clock::ManualClock::new();
        let now = wall_millis(&clock);
        let cfg = RetryConfig {
            max_attempts: 3,
            base_delay_ms: 1_000,
            max_delay_ms: 1_000,
        };
        let mut p = policy(JobCommandKind::Fail, false);
        p.deadline_ms = Some(now + 5_500);
        let calls = AtomicU32::new(0);
        let outcome = run_job_command(&cfg, &clock, &Fixed(1.0), "7", p, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok(Attempt::PoolRejected(pool_full())) }
        })
        .await;
        // Not bounded by max_attempts: retries at +1 .. +5 s; the next (+6 s) is past it.
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        assert!(
            matches!(
                outcome,
                JobCommandOutcome::Exhausted(CamundaError::Backpressure(_))
            ),
            "{outcome:?}"
        );
    }

    /// Without a known deadline (a command issued directly through the client) a
    /// rejection is not retried.
    #[tokio::test]
    async fn pool_rejected_job_command_without_deadline_is_not_retried() {
        let calls = AtomicU32::new(0);
        let outcome = run_job_command(
            &cfg(),
            &**LIVE,
            &Fixed(1.0),
            "7",
            policy(JobCommandKind::Complete, true),
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(Attempt::PoolRejected(pool_full())) }
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            matches!(outcome, JobCommandOutcome::Exhausted(_)),
            "{outcome:?}"
        );
    }

    /// A pool-rejection retry carries the lease deadline as its send cut-off, and a late
    /// wake-up past the deadline gives up without sending.
    #[tokio::test]
    async fn pool_rejected_retry_is_bound_by_the_lease_deadline() {
        let manual = super::super::clock::ManualClock::new();
        let now = wall_millis(&manual);
        let mut p = policy(JobCommandKind::Fail, false);
        p.deadline_ms = Some(now + 5_500);
        let cutoffs = std::sync::Mutex::new(Vec::new());
        let calls = AtomicU32::new(0);
        let outcome = run_job_command(&cfg(), &manual, &Fixed(1.0), "7", p, |c| {
            cutoffs.lock().unwrap().push(c.stop_ms);
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    Ok(Attempt::PoolRejected(pool_full()))
                } else {
                    Ok(Attempt::Sent)
                }
            }
        })
        .await;
        assert!(matches!(outcome, JobCommandOutcome::Done), "{outcome:?}");
        assert_eq!(*cutoffs.lock().unwrap(), vec![None, Some(now + 5_500)]);

        let late = LateClock {
            inner: super::super::clock::ManualClock::new(),
            extra: Duration::from_millis(10_000),
        };
        let now = wall_millis(&late);
        let mut p = policy(JobCommandKind::Fail, false);
        p.deadline_ms = Some(now + 5_500);
        let calls = AtomicU32::new(0);
        let outcome = run_job_command(&cfg(), &late, &Fixed(1.0), "7", p, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok(Attempt::PoolRejected(pool_full())) }
        })
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            matches!(outcome, JobCommandOutcome::Exhausted(_)),
            "{outcome:?}"
        );
    }

    /// A clock whose sleeps overshoot by a fixed amount (a late wake-up).
    #[derive(Debug)]
    struct LateClock {
        inner: super::super::clock::ManualClock,
        extra: Duration,
    }

    #[async_trait::async_trait]
    impl Clock for LateClock {
        fn now(&self) -> tokio::time::Instant {
            self.inner.now()
        }
        fn now_wall(&self) -> std::time::SystemTime {
            self.inner.now_wall()
        }
        async fn sleep(&self, d: Duration) {
            self.inner.sleep(d + self.extra).await;
        }
    }

    fn within_lease_policy(now: i64) -> JobCommandPolicy {
        let mut p = policy(JobCommandKind::Fail, false);
        p.retry.unfenced_fail_and_error = UnfencedFailAndError::WithinLease;
        p.retry.lease_margin_ms = 2_000;
        p.deadline_ms = Some(now + 7_500);
        p
    }

    /// An oversized margin clamps (never wraps negative), so an unknown outcome is not retried.
    #[tokio::test]
    async fn within_lease_oversized_margin_does_not_wrap() {
        assert_eq!(to_i64_saturating(u128::from(u64::MAX)), i64::MAX);
        assert_eq!(to_i64_saturating(9_223_372_036_854_775_808), i64::MAX);
        assert_eq!(to_i64_saturating(5), 5);
    }

    /// Issue #221: a sleep that resumes past `deadline - margin` does not send the retry.
    #[tokio::test]
    async fn within_lease_rechecks_the_deadline_after_a_late_wake_up() {
        let clock = LateClock {
            inner: super::super::clock::ManualClock::new(),
            extra: Duration::from_secs(10),
        };
        let now = wall_millis(&clock);
        let cfg = RetryConfig {
            max_attempts: 100,
            base_delay_ms: 1_000,
            max_delay_ms: 1_000,
        };
        let (outcome, calls) = always_unknown(&cfg, &clock, within_lease_policy(now)).await;
        assert_eq!(calls, 1, "the late wake-up passed the cut-off");
        assert!(
            matches!(outcome, JobCommandOutcome::Exhausted(_)),
            "{outcome:?}"
        );
    }

    /// Issue #221: a retry whose send path passes the cut-off after the sleep (e.g. an
    /// OAuth refresh crosses it) is not sent; the first attempt always carries no cut-off.
    #[tokio::test]
    async fn within_lease_rechecks_the_cutoff_in_the_send_path() {
        let clock = super::super::clock::ManualClock::new();
        let now = wall_millis(&clock);
        let cfg = RetryConfig {
            max_attempts: 100,
            base_delay_ms: 1_000,
            max_delay_ms: 1_000,
        };
        let sent = AtomicU32::new(0);
        let calls = AtomicU32::new(0);
        let outcome = run_job_command(
            &cfg,
            &clock,
            &Fixed(1.0),
            "7",
            within_lease_policy(now),
            |cutoff| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                let clock = &clock;
                let sent = &sent;
                async move {
                    if n == 0 {
                        assert!(!cutoff.passed(clock));
                    } else {
                        // Simulated slow token refresh crossing the cut-off.
                        clock.advance(Duration::from_secs(10));
                    }
                    if cutoff.passed(clock) {
                        return Ok(Attempt::PastCutoff);
                    }
                    sent.fetch_add(1, Ordering::SeqCst);
                    Err(gateway_timeout(None))
                }
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(sent.load(Ordering::SeqCst), 1, "the late retry was sent");
        assert!(
            matches!(outcome, JobCommandOutcome::Exhausted(_)),
            "{outcome:?}"
        );
    }

    /// Issue #221: after an unknown outcome, a later 429/503 retry is still lease-bounded.
    #[tokio::test]
    async fn within_lease_keeps_the_bound_after_a_504_then_503() {
        let clock = super::super::clock::ManualClock::new();
        let now = wall_millis(&clock);
        let cfg = RetryConfig {
            max_attempts: 100,
            base_delay_ms: 1_000,
            max_delay_ms: 1_000,
        };
        let calls = AtomicU32::new(0);
        let outcome = run_job_command(
            &cfg,
            &clock,
            &Fixed(1.0),
            "7",
            within_lease_policy(now),
            |_| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        Err(gateway_timeout(None))
                    } else {
                        Err(CamundaError::Api {
                            status: 503,
                            body: None,
                        })
                    }
                }
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        assert!(
            matches!(outcome, JobCommandOutcome::Exhausted(_)),
            "{outcome:?}"
        );
        assert!(wall_millis(&clock) < now + 5_500);
    }

    /// Issue #221: 404 on a retry is done for any command; 409 on a retry is done only when
    /// fenced; neither counts on the first attempt.
    #[tokio::test]
    async fn retry_outcomes_404_and_409() {
        async fn run(first: u16, second: u16, fenced: bool) -> JobCommandOutcome {
            let calls = AtomicU32::new(0);
            run_job_command(
                &cfg(),
                &**LIVE,
                &Fixed(0.0),
                "7",
                policy(JobCommandKind::Fail, fenced),
                |_| {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    let status = if n == 0 { first } else { second };
                    async move { Err(CamundaError::Api { status, body: None }) }
                },
            )
            .await
        }
        assert!(matches!(
            run(503, 404, false).await,
            JobCommandOutcome::Done
        ));
        assert!(matches!(run(504, 409, true).await, JobCommandOutcome::Done));
        assert!(matches!(
            run(503, 409, false).await,
            JobCommandOutcome::Failed(_)
        ));
        assert!(matches!(
            run(404, 404, true).await,
            JobCommandOutcome::Failed(_)
        ));
    }

    // --- Non-idempotent calls (issue #337) ---------------------------------

    async fn non_idempotent(statuses: &[u16], opt_in: bool) -> (Result<()>, u32) {
        let calls = AtomicU32::new(0);
        let res =
            with_retry_non_idempotent(&cfg(), LIVE.as_ref(), &Fixed(0.5), opt_in, true, || {
                let n = calls.fetch_add(1, Ordering::SeqCst) as usize;
                let status = statuses[n.min(statuses.len() - 1)];
                async move {
                    if status == 200 {
                        Ok(())
                    } else {
                        Err(NonIdempotentFailure::sent(CamundaError::Api {
                            status,
                            body: None,
                        }))
                    }
                }
            })
            .await;
        (res, calls.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn non_idempotent_unknown_outcome_is_attempted_once() {
        for status in [500, 502, 504] {
            let (res, calls) = non_idempotent(&[status], false).await;
            let err = res.expect_err("fails");
            assert!(err.is_outcome_unknown(), "{status}");
            assert_eq!(err.status(), Some(status));
            assert_eq!(calls, 1, "{status}");
        }
    }

    #[tokio::test]
    async fn non_idempotent_not_applied_is_retried() {
        let (res, calls) = non_idempotent(&[429, 429, 200], false).await;
        assert!(res.is_ok());
        assert_eq!(calls, 3);
        let (res, calls) = non_idempotent(&[503], false).await;
        assert!(!res.expect_err("fails").is_outcome_unknown());
        assert_eq!(calls, cfg().max_attempts);
        let (res, calls) = non_idempotent(&[400], false).await;
        assert!(!res.expect_err("fails").is_outcome_unknown());
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn non_idempotent_opt_in_resends_to_the_budget() {
        for status in [500, 502, 504] {
            let (res, calls) = non_idempotent(&[status], true).await;
            assert!(res.expect_err("fails").is_outcome_unknown());
            assert_eq!(calls, cfg().max_attempts, "{status}");
        }
        let (res, calls) = non_idempotent(&[504, 200], true).await;
        assert!(res.is_ok());
        assert_eq!(calls, 2);
    }

    /// A reset after sending is an unknown outcome: sent once; a refused connection was
    /// never sent, so it is retried.
    #[tokio::test]
    async fn non_idempotent_transport_failures() {
        let http = reqwest::Client::new();
        let (url, received) = mute_server(false).await;
        let calls = AtomicU32::new(0);
        let err =
            with_retry_non_idempotent(&cfg(), LIVE.as_ref(), &Fixed(0.5), false, true, || {
                calls.fetch_add(1, Ordering::SeqCst);
                let req = http.post(&url).body("{}");
                async move {
                    req.send()
                        .await
                        .map_err(|e| NonIdempotentFailure::sent(e.into()))?;
                    Ok(())
                }
            })
            .await
            .expect_err("closed without answering");
        assert!(err.is_outcome_unknown(), "{err:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(received.load(Ordering::SeqCst), 1);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead = format!("http://{}/", listener.local_addr().unwrap());
        drop(listener);
        let calls = AtomicU32::new(0);
        let err =
            with_retry_non_idempotent(&cfg(), LIVE.as_ref(), &Fixed(0.5), false, true, || {
                calls.fetch_add(1, Ordering::SeqCst);
                let req = http.post(&dead).body("{}");
                async move {
                    req.send()
                        .await
                        .map_err(|e| NonIdempotentFailure::sent(e.into()))?;
                    Ok(())
                }
            })
            .await
            .expect_err("refused");
        assert!(!err.is_outcome_unknown(), "{err:?}");
        assert_eq!(calls.load(Ordering::SeqCst), cfg().max_attempts);

        // The same refused connect on a redirect hop: the original request was sent.
        let calls = AtomicU32::new(0);
        let err =
            with_retry_non_idempotent(&cfg(), LIVE.as_ref(), &Fixed(0.5), false, true, || {
                calls.fetch_add(1, Ordering::SeqCst);
                let req = http.post(&dead).body("{}");
                async move {
                    req.send()
                        .await
                        .map_err(|e| NonIdempotentFailure::Dispatched {
                            err: e.into(),
                            pre_dispatch_known: false,
                            redirected: true,
                        })?;
                    Ok(())
                }
            })
            .await
            .expect_err("refused on a later hop");
        assert!(err.is_outcome_unknown(), "{err:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// POST -> 303 -> GET answered 429/503: the original create was sent and answered, so
    /// the later-hop "not applied" status does not make a resend safe.
    #[tokio::test(start_paused = true)]
    async fn redirected_not_applied_status_is_outcome_unknown() {
        for status in [429u16, 503] {
            let calls = AtomicU32::new(0);
            let err =
                with_retry_non_idempotent(&cfg(), LIVE.as_ref(), &Fixed(0.5), false, true, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        Err::<(), _>(NonIdempotentFailure::Dispatched {
                            err: CamundaError::Api { status, body: None },
                            pre_dispatch_known: false,
                            redirected: true,
                        })
                    }
                })
                .await
                .expect_err("redirected failure");
            assert!(err.is_outcome_unknown(), "{status}: {err:?}");
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{status}");
        }
    }

    /// An unknown-outcome 429/503 (here: redirected) is resent with the unknown-outcome
    /// opt-in only when the backpressure opt-in is also set; otherwise one attempt.
    #[tokio::test(start_paused = true)]
    async fn unknown_outcome_backpressure_honours_backpressure_opt_out() {
        for status in [429u16, 503] {
            for wrapped in [false, true] {
                for (retry_bp, expected) in [(false, 1u32), (true, max_attempts(&cfg()))] {
                    let calls = AtomicU32::new(0);
                    let err = with_retry_non_idempotent(
                        &cfg(),
                        LIVE.as_ref(),
                        &Fixed(0.5),
                        true,
                        retry_bp,
                        || {
                            calls.fetch_add(1, Ordering::SeqCst);
                            async move {
                                let api = CamundaError::Api { status, body: None };
                                Err::<(), _>(NonIdempotentFailure::Dispatched {
                                    // Pre-wrapped OutcomeUnknown (custom client) or redirected.
                                    err: if wrapped { outcome_unknown(api) } else { api },
                                    pre_dispatch_known: false,
                                    redirected: !wrapped,
                                })
                            }
                        },
                    )
                    .await
                    .expect_err("redirected failure");
                    assert!(err.is_outcome_unknown(), "{status}: {err:?}");
                    assert_eq!(
                        calls.load(Ordering::SeqCst),
                        expected,
                        "{status} wrapped={wrapped} bp={retry_bp}"
                    );
                }
            }
        }
    }

    /// A request that fails to build (invalid URL) was never sent: terminal, not unknown,
    /// and not retried even with the opt-in.
    #[tokio::test(start_paused = true)]
    async fn builder_error_is_terminal_not_unknown() {
        let http = reqwest::Client::new();
        for opt_in in [false, true] {
            let calls = AtomicU32::new(0);
            let err =
                with_retry_non_idempotent(&cfg(), LIVE.as_ref(), &Fixed(0.5), opt_in, true, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let req = http.post("https://exa mple.invalid:notaport/").body("{}");
                    async move {
                        req.send()
                            .await
                            .map_err(|e| NonIdempotentFailure::sent(e.into()))?;
                        Ok(())
                    }
                })
                .await
                .expect_err("builder");
            assert!(!err.is_outcome_unknown(), "{err:?}");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    /// A preparation-stage builder error (reported before dispatch, e.g. an invalid URL)
    /// is a permanent client error: exactly one attempt, the error returned as-is.
    #[tokio::test(start_paused = true)]
    async fn preparation_builder_error_makes_exactly_one_attempt() {
        let http = reqwest::Client::new();
        for opt_in in [false, true] {
            let calls = AtomicU32::new(0);
            let err =
                with_retry_non_idempotent(&cfg(), LIVE.as_ref(), &Fixed(0.5), opt_in, true, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let req = http.post("https://exa mple.invalid:notaport/").body("{}");
                    async move {
                        req.send()
                            .await
                            .map_err(|e| NonIdempotentFailure::NotSent(e.into()))?;
                        Ok(())
                    }
                })
                .await
                .expect_err("builder");
            assert!(
                matches!(&err, CamundaError::Network(e) if e.is_builder()),
                "{err:?}"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1, "opt_in={opt_in}");
        }
    }
}
