//! Per-activation job command ledger.
//!
//! While a worker runs a handler, the job's activation is registered here, and the handler
//! runs inside that activation's scope. When the handler sends a terminal command for that
//! job itself ([`CamundaClient::complete_job`], [`CamundaClient::fail_job`] or
//! [`CamundaClient::throw_job_error`]), the command is recorded right before the request is
//! dispatched (after authentication and the pre-send checks), so "sent" covers a succeeded,
//! rejected or unknown outcome, but not a command that never left the client. The worker
//! consults the ledger before its automatic command and skips it when one was recorded.
//!
//! Each activation keeps its own state: overlapping activations of the same job key (a
//! reactivation while an earlier handler still runs) never inherit each other's commands.
//! A command sent from inside an activation's scope is recorded on that activation only;
//! one sent from outside any scope (e.g. a task the handler spawned) is recorded on every
//! activation of the key running at that moment, and never on later ones. A command that
//! carries a lease token is matched by job key and token instead: it marks only the
//! activation holding that token, wherever it was sent from.
//!
//! Each recorded command is a contract-kernel [`CommandSettle`]: dispatching it is `Send`,
//! and the attempt's outcome is fed as the matching settle event. A command the kernel puts
//! back to `Pending` (refused before dispatch, or itself answered 429 / 503, not a redirect
//! target it led to) was definitely not applied and does not count as sent. One in flight, answered, or with an unknown outcome
//! does, so no automatic command (in particular no `failJob`) follows it; final phases are
//! sticky in the kernel, so a later attempt never undoes them.
//!
//! The activation's right to settle its job is the kernel's [`Lease`]: a handler command that
//! counts as sent settles it, and one answered 404 / 409 (the job is gone or re-activated)
//! means it is lost. Either way the worker's automatic command is no longer permitted.
//! Passing the job's deadline does not lose the lease: the engine still accepts the command
//! until the job is activated again.
//!
//! [`CamundaClient::complete_job`]: super::client::CamundaClient::complete_job
//! [`CamundaClient::fail_job`]: super::client::CamundaClient::fail_job
//! [`CamundaClient::throw_job_error`]: super::client::CamundaClient::throw_job_error

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::contract::{CommandSettle, Lease, SettleEvent, SettleTransport};

/// A terminal job command a handler sent itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminalCommand {
    Complete,
    Fail,
    ThrowError,
}

/// Whether a recorded command's outcome counts as sent: everything except a definite
/// not-applied, which the kernel returns to `Pending`. A command whose call is still running
/// counts as sent regardless (see `ActivationEntry::live`).
fn counts_as_sent(settle: &CommandSettle) -> bool {
    !settle.may_send()
}

/// Process-wide activation and command ids, unique across ledgers.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

tokio::task_local! {
    /// The activation whose handler is running in the current task.
    static CURRENT: u64;
}

/// One live activation of a job: its lease token (when activated with a lease) and the
/// commands recorded for it, by pending command id in record order. Each command owns its
/// own entry, so settling one never changes another's.
#[derive(Debug)]
struct ActivationEntry {
    lease_token: Option<String>,
    commands: Vec<(u64, TerminalCommand, CommandSettle)>,
    /// The right to settle the job.
    lease: Lease,
    /// Commands whose [`PendingCommand`] is still alive: the call may still send another
    /// attempt (e.g. after a 503 back-off), so it counts as sent until it returns.
    live: std::collections::HashSet<u64>,
}

/// Live activations per job key, by activation id.
type Entries = HashMap<String, HashMap<u64, ActivationEntry>>;

/// Shared by every clone of a client. Only registered job keys are recorded, so commands
/// sent outside a worker never grow it.
#[derive(Debug, Clone, Default)]
pub(crate) struct CommandLedger {
    entries: Arc<Mutex<Entries>>,
}

impl CommandLedger {
    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Register a running activation of `job_key`, with the lease token it was activated
    /// with (if any); dropping the guard unregisters it.
    pub(crate) fn register(&self, job_key: &str, lease_token: Option<&str>) -> Activation {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        self.lock().entry(job_key.to_string()).or_default().insert(
            id,
            ActivationEntry {
                lease_token: lease_token.map(str::to_owned),
                commands: Vec::new(),
                lease: Lease::Held,
                live: Default::default(),
            },
        );
        Activation {
            ledger: self.clone(),
            job_key: job_key.to_string(),
            id,
        }
    }

    /// Prepare to record `command` for `job_key`, sent with `lease_token` (if any),
    /// capturing the calling task's activation scope. Call [`PendingCommand::record`] right
    /// before the request is dispatched.
    pub(crate) fn pending(
        &self,
        job_key: &str,
        lease_token: Option<&str>,
        command: TerminalCommand,
    ) -> PendingCommand {
        PendingCommand {
            ledger: self.clone(),
            job_key: job_key.to_string(),
            lease_token: lease_token.map(str::to_owned),
            command,
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            scope: CURRENT.try_with(|id| *id).ok(),
            state: Mutex::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

/// A handler's terminal command, recorded once it is about to be dispatched.
///
/// The activations it marks are fixed at the first [`record`](Self::record), so a retry
/// never marks an activation that started after the first dispatch:
///
/// - a command carrying a lease token marks the live activation holding that token only,
///   wherever it was sent from (a token of an ended activation marks nothing);
/// - otherwise, the activation whose scope it was sent from, if still live;
/// - otherwise, every live activation of the job key.
///
/// A recorded command is `Sent` while in flight, then takes the attempt's outcome through
/// [`settle`](Self::settle).
#[derive(Debug)]
pub(crate) struct PendingCommand {
    ledger: CommandLedger,
    job_key: String,
    lease_token: Option<String>,
    command: TerminalCommand,
    /// Identifies this command's own entries in the ledger.
    id: u64,
    scope: Option<u64>,
    state: Mutex<PendingState>,
}

#[derive(Debug, Default)]
struct PendingState {
    /// The activations targeted, fixed at the first record.
    targets: Option<Vec<u64>>,
}

impl PendingCommand {
    fn state(&self) -> std::sync::MutexGuard<'_, PendingState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record the command right before an attempt is dispatched (`Send`). Idempotent across
    /// retries: the kernel ignores it once the command is final.
    pub(crate) fn record(&self) {
        let mut state = self.state();
        let mut entries = self.ledger.lock();
        let Some(activations) = entries.get_mut(&self.job_key) else {
            state.targets.get_or_insert_with(Vec::new);
            return;
        };
        let targets = state
            .targets
            .get_or_insert_with(|| match &self.lease_token {
                Some(token) => activations
                    .iter()
                    .filter(|(_, a)| a.lease_token.as_deref() == Some(token.as_str()))
                    .map(|(id, _)| *id)
                    .collect(),
                None => match self.scope.filter(|id| activations.contains_key(id)) {
                    Some(id) => vec![id],
                    None => activations.keys().copied().collect(),
                },
            })
            .clone();
        for id in targets {
            if let Some(entry) = activations.get_mut(&id) {
                let command = match entry.commands.iter().position(|(id, ..)| *id == self.id) {
                    Some(i) => &mut entry.commands[i],
                    None => {
                        // The ack timeout is the HTTP client's own; no `Tick` is fed here.
                        let settle = CommandSettle::new(SettleTransport::Rest, u64::MAX);
                        entry.commands.push((self.id, self.command, settle));
                        entry.commands.last_mut().expect("just pushed")
                    }
                };
                command.2.step(SettleEvent::Send);
                entry.live.insert(self.id);
            }
        }
    }

    /// Feed the last attempt's outcome to the command's settle machine.
    pub(crate) fn settle(&self, outcome: SettleEvent) {
        self.on_targets(|command_id, entry| {
            let command = entry.commands.iter_mut().find(|(id, ..)| *id == command_id);
            if let Some((_, _, settle)) = command {
                settle.step(outcome);
            }
        });
    }

    /// The server answered that the job is no longer this activation's (404: gone, 409:
    /// re-activated): its lease is lost.
    pub(crate) fn lease_lost(&self) {
        self.on_targets(|_, entry| entry.lease.expire());
    }

    /// Run `f` on every live activation this command marked.
    fn on_targets(&self, f: impl Fn(u64, &mut ActivationEntry)) {
        let state = self.state();
        let Some(targets) = state.targets.as_ref() else {
            return;
        };
        let mut entries = self.ledger.lock();
        let Some(activations) = entries.get_mut(&self.job_key) else {
            return;
        };
        for id in targets {
            if let Some(entry) = activations.get_mut(id) {
                f(self.id, entry);
            }
        }
    }
}

impl Drop for PendingCommand {
    /// The call is over: no further attempt can follow, so only the settle phase decides
    /// whether the command counts as sent from now on.
    fn drop(&mut self) {
        self.on_targets(|command_id, entry| {
            entry.live.remove(&command_id);
        });
    }
}

/// A registered activation. Dropping it removes it from the ledger.
#[derive(Debug)]
pub(crate) struct Activation {
    ledger: CommandLedger,
    job_key: String,
    id: u64,
}

impl Activation {
    /// Run `fut` (the handler) inside this activation's scope.
    pub(crate) async fn scope<F: Future>(&self, fut: F) -> F::Output {
        CURRENT.scope(self.id, fut).await
    }

    /// The first terminal command the handler sent (or may have sent) for this activation,
    /// if any.
    #[cfg(test)]
    pub(crate) fn terminal_command_sent(&self) -> Option<TerminalCommand> {
        self.commands()
            .into_iter()
            .find(|(_, phase)| *phase != super::contract::SettlePhase::Pending)
            .map(|(c, _)| c)
    }

    /// Unregister this activation and return the first terminal command that counts as sent,
    /// with the activation's lease, both under one ledger lock. A handler-spawned command
    /// recorded before this call is seen; one recorded after it finds no live activation and
    /// marks nothing, so no command can slip in between the check and the removal.
    pub(crate) fn finish(self) -> (Option<TerminalCommand>, Lease) {
        let mut entries = self.ledger.lock();
        let Some(activations) = entries.get_mut(&self.job_key) else {
            return (None, Lease::Held);
        };
        let Some(entry) = activations.remove(&self.id) else {
            return (None, Lease::Held);
        };
        let mut lease = entry.lease;
        let live = entry.live;
        let sent = entry
            .commands
            .into_iter()
            .find(|(id, _, s)| counts_as_sent(s) || live.contains(id))
            .map(|(_, c, _)| c);
        if activations.is_empty() {
            entries.remove(&self.job_key);
        }
        if sent.is_some() {
            lease.settle();
        }
        (sent, lease)
    }

    /// Every command recorded for this activation, with its settle phase.
    #[cfg(test)]
    pub(crate) fn commands(&self) -> Vec<(TerminalCommand, super::contract::SettlePhase)> {
        self.ledger
            .lock()
            .get(&self.job_key)
            .and_then(|a| a.get(&self.id))
            .map(|e| e.commands.iter().map(|(_, c, s)| (*c, s.phase)).collect())
            .unwrap_or_default()
    }
}

impl Drop for Activation {
    fn drop(&mut self) {
        let mut entries = self.ledger.lock();
        if let Some(activations) = entries.get_mut(&self.job_key) {
            activations.remove(&self.id);
            if activations.is_empty() {
                entries.remove(&self.job_key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::contract::SettlePhase;
    use super::*;

    #[tokio::test]
    async fn a_command_backing_off_after_503_counts_as_sent_until_its_call_returns() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1", None);
        // A handler-spawned completion, answered 503 and sleeping before its retry.
        let pending = ledger.pending("1", None, TerminalCommand::Complete);
        pending.record();
        pending.settle(SettleEvent::AckNotApplied);
        // Still in its call: the worker must not send an automatic command.
        let (sent, _) = a.finish();
        assert_eq!(sent, Some(TerminalCommand::Complete));
        drop(pending);

        let a = ledger.register("1", None);
        let pending = ledger.pending("1", None, TerminalCommand::Complete);
        pending.record();
        pending.settle(SettleEvent::AckNotApplied);
        drop(pending);
        // The call gave up: definitely not applied, the automatic command may follow.
        assert_eq!(a.finish().0, None);
    }

    #[tokio::test]
    async fn records_only_registered_keys_and_cleans_up() {
        let ledger = CommandLedger::default();
        ledger.pending("1", None, TerminalCommand::Fail).record();
        let a = ledger.register("1", None);
        assert_eq!(a.terminal_command_sent(), None);
        a.scope(async {
            ledger.pending("1", None, TerminalCommand::Fail).record();
            ledger
                .pending("1", None, TerminalCommand::Complete)
                .record();
        })
        .await;
        assert_eq!(a.terminal_command_sent(), Some(TerminalCommand::Fail));
        drop(a);
        assert!(ledger.is_empty());
    }

    /// An activation registered after another's command does not inherit it, and a scoped
    /// command marks only its own activation.
    #[tokio::test]
    async fn overlapping_activations_are_isolated() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1", None);
        a.scope(async { ledger.pending("1", None, TerminalCommand::Fail).record() })
            .await;
        let b = ledger.register("1", None);
        assert_eq!(a.terminal_command_sent(), Some(TerminalCommand::Fail));
        assert_eq!(
            b.terminal_command_sent(),
            None,
            "a reactivation starts clean"
        );
        drop(a);
        assert_eq!(
            b.terminal_command_sent(),
            None,
            "a's exit does not leak into b"
        );
        b.scope(async {
            ledger
                .pending("1", None, TerminalCommand::Complete)
                .record()
        })
        .await;
        assert_eq!(b.terminal_command_sent(), Some(TerminalCommand::Complete));
        drop(b);
        assert!(ledger.is_empty());
    }

    /// A command from outside any scope marks the activations live at that moment only.
    #[tokio::test]
    async fn an_unscoped_command_marks_live_activations_only() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1", None);
        let pending = ledger.pending("1", None, TerminalCommand::Complete);
        pending.record();
        let b = ledger.register("1", None);
        assert_eq!(a.terminal_command_sent(), Some(TerminalCommand::Complete));
        assert_eq!(b.terminal_command_sent(), None);
    }

    /// Preparing a command records nothing: only dispatch does.
    #[tokio::test]
    async fn pending_records_nothing_until_dispatch() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1", None);
        let _pending = a
            .scope(async { ledger.pending("1", None, TerminalCommand::Fail) })
            .await;
        assert_eq!(a.terminal_command_sent(), None);
    }

    /// A retry marks only the activations live at the first dispatch, never a reactivation
    /// that started between attempts.
    #[tokio::test]
    async fn a_retry_does_not_mark_a_later_reactivation() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1", None);
        let pending = ledger.pending("1", None, TerminalCommand::Complete);
        pending.record();
        drop(a);
        let b = ledger.register("1", None);
        pending.record();
        assert_eq!(b.terminal_command_sent(), None);

        // Scoped variant: the scope's activation ended, a reactivation is live at retry.
        let c = ledger.register("2", None);
        let pending = c
            .scope(async { ledger.pending("2", None, TerminalCommand::Fail) })
            .await;
        pending.record();
        drop(c);
        let d = ledger.register("2", None);
        pending.record();
        assert_eq!(d.terminal_command_sent(), None);
    }

    /// A retry also never marks a reactivation when nothing was live at the first dispatch.
    #[tokio::test]
    async fn a_retry_with_no_initial_targets_marks_nothing() {
        let ledger = CommandLedger::default();
        let pending = ledger.pending("1", None, TerminalCommand::Complete);
        pending.record();
        let a = ledger.register("1", None);
        pending.record();
        assert_eq!(a.terminal_command_sent(), None);
    }

    /// A pre-send failure reverts the marks; one after a possibly-applied attempt does not.
    #[tokio::test]
    async fn discard_reverts_only_unconfirmed_marks() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1", None);
        let pending = a
            .scope(async { ledger.pending("1", None, TerminalCommand::Fail) })
            .await;
        pending.record();
        pending.settle(SettleEvent::AckNotApplied);
        assert_eq!(a.terminal_command_sent(), None);
        pending.record();
        pending.settle(SettleEvent::AckOk);
        pending.record();
        pending.settle(SettleEvent::AckNotApplied);
        assert_eq!(a.terminal_command_sent(), Some(TerminalCommand::Fail));
    }

    /// Discarding never clears a mark another command set.
    #[tokio::test]
    async fn discard_keeps_other_commands_marks() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1", None);
        let first = ledger.pending("1", None, TerminalCommand::Complete);
        first.record();
        first.settle(SettleEvent::AckOk);
        let second = ledger.pending("1", None, TerminalCommand::Fail);
        second.record();
        second.settle(SettleEvent::AckNotApplied);
        assert_eq!(a.terminal_command_sent(), Some(TerminalCommand::Complete));
    }

    /// A records first, B records and succeeds, then A fails before sending: B's mark stays.
    #[tokio::test]
    async fn discard_after_a_later_command_confirms_keeps_its_mark() {
        let ledger = CommandLedger::default();
        let act = ledger.register("1", None);
        let a = ledger.pending("1", None, TerminalCommand::Complete);
        let b = ledger.pending("1", None, TerminalCommand::Fail);
        a.record();
        b.record();
        b.settle(SettleEvent::AckOk);
        a.settle(SettleEvent::AckNotApplied);
        assert_eq!(act.terminal_command_sent(), Some(TerminalCommand::Fail));
        drop(act);
        assert!(ledger.is_empty());
    }

    /// Issue #232: a command with a lease token marks the activation holding that token,
    /// even from outside any scope or from another activation's scope.
    #[tokio::test]
    async fn a_leased_command_marks_the_matching_activation_only() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1", Some("a"));
        let b = ledger.register("1", Some("b"));
        ledger
            .pending("1", Some("b"), TerminalCommand::Complete)
            .record();
        assert_eq!(a.terminal_command_sent(), None);
        assert_eq!(b.terminal_command_sent(), Some(TerminalCommand::Complete));
        a.scope(async {
            ledger
                .pending("1", Some("b"), TerminalCommand::Fail)
                .record()
        })
        .await;
        assert_eq!(
            a.terminal_command_sent(),
            None,
            "the token wins over the scope"
        );
        // A token of an activation that already ended marks no reactivation.
        drop(b);
        let pending = ledger.pending("1", Some("b"), TerminalCommand::Fail);
        pending.record();
        let c = ledger.register("1", Some("b2"));
        pending.record();
        assert_eq!(c.terminal_command_sent(), None);
    }

    /// Finishing an activation checks and unregisters it under one lock: a command
    /// recorded before is seen, one recorded after marks nothing.
    #[tokio::test]
    async fn finish_is_atomic_with_unregistration() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1", Some("t"));
        ledger
            .pending("1", Some("t"), TerminalCommand::Fail)
            .record();
        assert_eq!(a.finish(), (Some(TerminalCommand::Fail), Lease::Settled));
        assert!(ledger.is_empty());
        let b = ledger.register("1", Some("u"));
        assert_eq!(b.finish(), (None, Lease::Held));
        ledger
            .pending("1", Some("u"), TerminalCommand::Complete)
            .record();
        assert!(ledger.is_empty(), "a late command marks nothing");
    }

    /// Issue #232: a pre-dispatch failure is recorded as not-sent and stays retryable: a
    /// retry that reaches the server counts as sent, and a response is never undone.
    #[tokio::test]
    async fn a_pre_dispatch_failure_is_not_sent_and_retryable() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1", Some("t"));
        let pending = ledger.pending("1", Some("t"), TerminalCommand::Complete);
        pending.record();
        assert_eq!(
            a.commands(),
            vec![(TerminalCommand::Complete, SettlePhase::Sent)],
            "in flight counts as sent"
        );
        pending.settle(SettleEvent::AckNotApplied);
        assert_eq!(
            a.commands(),
            vec![(TerminalCommand::Complete, SettlePhase::Pending)]
        );
        assert_eq!(a.terminal_command_sent(), None);
        pending.record();
        pending.settle(SettleEvent::ErrorAfterSend);
        pending.record();
        pending.settle(SettleEvent::AckNotApplied);
        assert_eq!(
            a.commands(),
            vec![(TerminalCommand::Complete, SettlePhase::Unknown)],
            "not-sent after an unknown attempt stays unknown"
        );
        // A response is final too.
        let answered = ledger.pending("1", Some("t"), TerminalCommand::Fail);
        answered.record();
        answered.settle(SettleEvent::AckOk);
        answered.record();
        answered.settle(SettleEvent::AckNotApplied);
        assert_eq!(
            a.commands()[1],
            (TerminalCommand::Fail, SettlePhase::Confirmed)
        );
    }

    /// A 404 / 409 answer loses the lease (`lease.json`, `expire`), which then never settles.
    #[tokio::test]
    async fn a_lost_lease_is_not_settled() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1", None);
        let pending = ledger.pending("1", None, TerminalCommand::Complete);
        pending.record();
        pending.settle(SettleEvent::AckRejected);
        pending.lease_lost();
        let (sent, mut lease) = a.finish();
        assert_eq!(sent, Some(TerminalCommand::Complete));
        assert_eq!(lease, Lease::Lost);
        assert!(!lease.settle());
    }
}
