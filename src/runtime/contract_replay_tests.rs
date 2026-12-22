//! Replays the Camunda contract golden traces against [`super`] (the contract kernel).
//!
//! The traces are vendored, unedited, in `tests/contract/traces/` from a pinned commit of
//! `camunda/orchestration-cluster-api-ada` (see `tests/contract/README.md`). For each case:
//! construct the state from `initial`, apply each `event`, and assert `output` and the next
//! `state` match exactly. The event carries every argument; nothing is inferred from an
//! earlier step.

use serde_json::{json, Value};

use super::*;

const TRACES: [(&str, &str); 14] = [
    (
        "slots.json",
        include_str!("../../tests/contract/traces/slots.json"),
    ),
    (
        "backpressure.json",
        include_str!("../../tests/contract/traces/backpressure.json"),
    ),
    (
        "lease.json",
        include_str!("../../tests/contract/traces/lease.json"),
    ),
    (
        "rpc_gate.json",
        include_str!("../../tests/contract/traces/rpc_gate.json"),
    ),
    (
        "retry.json",
        include_str!("../../tests/contract/traces/retry.json"),
    ),
    (
        "http_gate.json",
        include_str!("../../tests/contract/traces/http_gate.json"),
    ),
    (
        "handler.json",
        include_str!("../../tests/contract/traces/handler.json"),
    ),
    (
        "settle.json",
        include_str!("../../tests/contract/traces/settle.json"),
    ),
    (
        "initiation.json",
        include_str!("../../tests/contract/traces/initiation.json"),
    ),
    (
        "poll.json",
        include_str!("../../tests/contract/traces/poll.json"),
    ),
    (
        "auth.json",
        include_str!("../../tests/contract/traces/auth.json"),
    ),
    (
        "falcon_link.json",
        include_str!("../../tests/contract/traces/falcon_link.json"),
    ),
    (
        "transport_pool.json",
        include_str!("../../tests/contract/traces/transport_pool.json"),
    ),
    (
        "defaults.json",
        include_str!("../../tests/contract/traces/defaults.json"),
    ),
];

fn u(v: &Value, k: &str) -> u64 {
    v[k].as_u64()
        .unwrap_or_else(|| panic!("missing integer {k} in {v}"))
}
fn u32_(v: &Value, k: &str) -> u32 {
    u32::try_from(u(v, k)).unwrap()
}
fn i(v: &Value, k: &str) -> i64 {
    v[k].as_i64()
        .unwrap_or_else(|| panic!("missing integer {k} in {v}"))
}
fn b(v: &Value, k: &str) -> bool {
    v[k].as_bool()
        .unwrap_or_else(|| panic!("missing bool {k} in {v}"))
}
fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str()
        .unwrap_or_else(|| panic!("missing string {k} in {v}"))
}

/// One machine under replay: applies an event, returns `(output, state)` as JSON.
trait Machine {
    fn apply(&mut self, event: &Value) -> Value;
    fn state(&self) -> Value;
}

impl Machine for SlotState {
    fn apply(&mut self, e: &Value) -> Value {
        match s(e, "type") {
            "observe" => json!({ "freeSlots": self.free_slots(), "isDrained": self.is_drained() }),
            "requestedBatchSize" => {
                json!({ "requestedBatchSize": self.requested_batch_size(u32_(e, "permitted")) })
            }
            "reserve" => json!({ "taken": self.reserve(u32_(e, "count")) }),
            "release" => json!({ "wakePoller": self.release(u32_(e, "count")) }),
            "markStopped" => {
                self.mark_stopped();
                json!({})
            }
            t => panic!("unknown slots event {t}"),
        }
    }
    fn state(&self) -> Value {
        json!({ "capacity": self.capacity, "inFlight": self.in_flight, "stopped": self.stopped })
    }
}

fn rpc_kind(name: &str) -> RpcKind {
    match name {
        "activate" => RpcKind::Activate,
        "complete" => RpcKind::Complete,
        "fail" => RpcKind::Fail,
        "throw" => RpcKind::Throw,
        other => panic!("unknown rpc {other}"),
    }
}

impl Machine for Aimd {
    fn apply(&mut self, e: &Value) -> Value {
        match s(e, "type") {
            "observe" => json!({}),
            "backpressure" => {
                self.on_backpressure();
                json!({})
            }
            "healthy" => {
                self.on_healthy();
                json!({})
            }
            "admits" => {
                let rpc = rpc_kind(s(e, "rpc"));
                json!({
                    "usesBackpressureGate": uses_backpressure_gate(rpc),
                    "admitted": self.admits(rpc, u32_(e, "outstanding")),
                })
            }
            t => panic!("unknown backpressure event {t}"),
        }
    }
    fn state(&self) -> Value {
        json!({
            "minLimit": self.min_limit,
            "maxLimit": self.max_limit,
            "currentLimit": self.current_limit,
            "healthyStreak": self.healthy_streak,
            "recoveryWindow": self.recovery_window,
            "observeOnly": self.observe_only,
        })
    }
}

impl Machine for Lease {
    fn apply(&mut self, e: &Value) -> Value {
        match s(e, "type") {
            "observe" => json!({ "maySettle": self.may_settle() }),
            "settle" => {
                // The kind is an argument of `Settle`; every kind settles the same way.
                assert!(matches!(s(e, "kind"), "complete" | "fail" | "throw"));
                json!({ "permitted": self.settle() })
            }
            "expire" => {
                self.expire();
                json!({})
            }
            t => panic!("unknown lease event {t}"),
        }
    }
    fn state(&self) -> Value {
        let lease = match self {
            Lease::Held => "held",
            Lease::Lost => "lost",
            Lease::Settled => "settled",
        };
        json!({ "lease": lease })
    }
}

/// The stateless retry machine, with the case's `initial` parameters.
struct Retry(Value);

impl Machine for Retry {
    fn apply(&mut self, e: &Value) -> Value {
        let init = &self.0;
        match s(e, "type") {
            "classifyStatus" => {
                let status = i32::try_from(i(e, "status")).unwrap();
                json!({
                    "isRetryable": is_retryable_status(status),
                    "isBackpressure": is_backpressure_status(status),
                    "notApplied": is_not_applied_status(status),
                    "outcomeUnknown": is_outcome_unknown_status(status),
                })
            }
            "classifyJobCommand" => {
                let status = i32::try_from(i(e, "status")).unwrap();
                let sent = b(e, "requestSent");
                json!({
                    "retryable": is_job_command_retryable(status, sent),
                    "outcomeUnknown": is_job_command_outcome_unknown(status, sent),
                })
            }
            "retryDelay" => json!({
                "delayMs": retry_delay_ms(u32_(e, "attempt"), u(init, "baseMs"), u(init, "maxDelayMs")),
            }),
            "step" => {
                let d = step(StepInput {
                    class: match s(init, "class") {
                        "ordinary" => CallClass::Ordinary,
                        "jobCommand" => CallClass::Job,
                        other => panic!("unknown class {other}"),
                    },
                    attempt: u32_(e, "attempt"),
                    status: i32::try_from(i(e, "status")).unwrap(),
                    request_sent: b(e, "requestSent"),
                    max_attempts: u32_(init, "maxAttempts"),
                    base_ms: u(init, "baseMs"),
                    max_delay_ms: u(init, "maxDelayMs"),
                    command: match s(e, "command") {
                        "complete" => RetryCommand::Complete,
                        "fail" => RetryCommand::Fail,
                        "throw" => RetryCommand::Throw,
                        other => panic!("unknown command {other}"),
                    },
                    fenced: b(e, "fenced"),
                    saw_unknown: b(e, "sawUnknown"),
                    within_cutoff: b(e, "withinCutoff"),
                    idempotent: e.get("idempotent").and_then(Value::as_bool).unwrap_or(true),
                    retry_unknown_outcome: opt_b(e, "retryUnknownOutcome"),
                });
                decision_json(d)
            }
            t => panic!("unknown retry event {t}"),
        }
    }
    fn state(&self) -> Value {
        json!({})
    }
}

fn decision_json(d: RetryDecision) -> Value {
    json!({
        "action": match d.action {
            RetryAction::Done => "done",
            RetryAction::Retry => "retry",
            RetryAction::GiveUp => "giveUp",
        },
        "reason": match d.reason {
            GiveUpReason::None => "none",
            GiveUpReason::Exhausted => "exhausted",
            GiveUpReason::OutcomeUnknown => "outcomeUnknown",
            GiveUpReason::NotFound => "notFound",
            GiveUpReason::Terminal => "terminal",
        },
        "delayMs": d.delay_ms,
        "nextAttempt": d.next_attempt,
    })
}

/// The initiation machine: the optional in-flight limiter, `Initiation_Step` and
/// `Route_Outcome` into the activation gate, with the case's `initial` parameters.
struct Initiation {
    init: Value,
    limiter: InitiationLimiter,
    activation_gate: HttpGate,
}

impl Initiation {
    fn new(init: &Value) -> Self {
        let limiter = if b(init, "enabled") {
            InitiationLimiter::new(
                u32_(init, "cap"),
                match s(init, "overflow") {
                    "failFast" => InitiationOverflow::FailFast,
                    "block" => InitiationOverflow::Block,
                    other => panic!("unknown overflow {other}"),
                },
                u(init, "maxWaitMs"),
            )
        } else {
            InitiationLimiter::disabled()
        };
        Initiation {
            init: init.clone(),
            limiter,
            activation_gate: HttpGate::new(false),
        }
    }
}

/// An optional boolean event argument (absent = the kernel's default, false).
fn opt_b(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool).unwrap_or(false)
}

impl Machine for Initiation {
    fn apply(&mut self, e: &Value) -> Value {
        let init = &self.init;
        match s(e, "type") {
            "acquire" => json!({
                "admission": match self.limiter.acquire(u(e, "waitedMs")) {
                    InitiationAdmission::Admitted => "admitted",
                    InitiationAdmission::Wait => "wait",
                    InitiationAdmission::Rejected => "rejected",
                },
            }),
            "release" => {
                self.limiter.release();
                json!({})
            }
            "step" => decision_json(initiation_step(InitiationStepInput {
                attempt: u32_(e, "attempt"),
                status: i32::try_from(i(e, "status")).unwrap(),
                request_sent: b(e, "requestSent"),
                max_attempts: u32_(init, "maxAttempts"),
                base_ms: u(init, "baseMs"),
                max_delay_ms: u(init, "maxDelayMs"),
                saw_unknown: b(e, "sawUnknown"),
                idempotent: opt_b(e, "idempotent"),
                retry_unknown_outcome: opt_b(e, "retryUnknownOutcome"),
                retry_backpressure: opt_b(e, "retryBackpressure"),
            })),
            "outcome" => {
                let class = match s(e, "class") {
                    "activation" => SignalClass::Activation,
                    "initiation" => SignalClass::Initiation,
                    "exempt" => SignalClass::Exempt,
                    other => panic!("unknown class {other}"),
                };
                let route = route_outcome(class);
                if route == OutcomeRoute::HttpGate {
                    let status = i32::try_from(i(e, "status")).unwrap();
                    if (200..=299).contains(&status) {
                        self.activation_gate.on_healthy(u(e, "nowMs"));
                    } else if is_backpressure_status(status) {
                        self.activation_gate.on_backpressure(u(e, "nowMs"));
                    }
                }
                json!({
                    "route": match route {
                        OutcomeRoute::HttpGate => "httpGate",
                        OutcomeRoute::Caller => "caller",
                        OutcomeRoute::None => "none",
                    },
                })
            }
            t => panic!("unknown initiation event {t}"),
        }
    }
    fn state(&self) -> Value {
        let l = &self.limiter;
        json!({
            "enabled": l.enabled,
            "cap": l.cap,
            "overflow": match l.overflow {
                InitiationOverflow::FailFast => "failFast",
                InitiationOverflow::Block => "block",
            },
            "maxWaitMs": l.max_wait_ms,
            "inFlight": l.in_flight,
            "activationGate": gate_observe(&self.activation_gate),
        })
    }
}

fn severity(s: Severity) -> &'static str {
    match s {
        Severity::Healthy => "healthy",
        Severity::Soft => "soft",
        Severity::Severe => "severe",
    }
}

/// An http-gate `observe` output.
fn gate_observe(g: &HttpGate) -> Value {
    let snap = g.snapshot();
    json!({
        "unlimited": g.unlimited,
        "permitsMax": snap.permits_max,
        "inFlight": g.in_flight,
        "severity": severity(snap.severity),
        "consecutive": snap.consecutive,
    })
}

impl Machine for HttpGate {
    fn apply(&mut self, e: &Value) -> Value {
        match s(e, "type") {
            "observe" => gate_observe(self),
            "acquire" => {
                let (acquired, token) = self.acquire();
                json!({
                    "acquired": acquired,
                    "token": { "counted": token.counted, "generation": token.generation },
                })
            }
            "release" => {
                // The event names the token as it was before the call.
                let mut token = PermitToken {
                    counted: b(e, "counted"),
                    generation: u(e, "generation"),
                };
                self.release(&mut token);
                json!({ "token": { "counted": token.counted, "generation": token.generation } })
            }
            "backpressure" => {
                self.on_backpressure(u(e, "nowMs"));
                json!({})
            }
            "healthy" => {
                self.on_healthy(u(e, "nowMs"));
                json!({})
            }
            "floorBackoff" => {
                let (min_ms, max_ms) = self.floor_backoff(
                    HttpGate::FLOOR_BACKOFF_BASE_MS,
                    HttpGate::FLOOR_BACKOFF_CAP_MS,
                );
                json!({ "atFloor": self.at_floor(), "minMs": min_ms, "maxMs": max_ms })
            }
            t => panic!("unknown httpGate event {t}"),
        }
    }
    fn state(&self) -> Value {
        json!({
            "observeOnly": self.observe_only,
            "unlimited": self.unlimited,
            "permitsMax": self.permits_max,
            "inFlight": self.in_flight,
            "carried": self.carried,
            "floor": self.floor,
            "bootstrap": self.bootstrap,
            "severity": severity(self.severity),
            "consecutive": self.consecutive,
            "lastEventMs": self.last_event_ms,
            "lastRecoverMs": self.last_recover_ms,
            "healthySinceMs": self.healthy_since_ms,
            "hasHealthySince": self.has_healthy_since,
            "generation": self.generation,
            "windowBackpressure": self.window_backpressure,
            "windowHealthy": self.window_healthy,
            "lastOutcomeMs": self.last_outcome_ms,
            "hasLastOutcome": self.has_last_outcome,
        })
    }
}

/// The stateless handler machine.
struct Handler;

fn handler_command(c: HandlerCommand) -> &'static str {
    match c {
        HandlerCommand::None => "none",
        HandlerCommand::Complete => "complete",
        HandlerCommand::Fail => "fail",
        HandlerCommand::Throw => "throw",
    }
}

impl Machine for Handler {
    fn apply(&mut self, e: &Value) -> Value {
        assert_eq!(s(e, "type"), "decide");
        let d = decide_handler(
            match s(e, "outcome") {
                "returned" => HandlerOutcome::Returned,
                "raised" => HandlerOutcome::Raised,
                "commandError" => HandlerOutcome::CommandError,
                other => panic!("unknown outcome {other}"),
            },
            match s(e, "kind") {
                "complete" => SettlementKind::Complete,
                "leave" => SettlementKind::Leave,
                "fail" => SettlementKind::Fail,
                "throw" => SettlementKind::Throw,
                other => panic!("unknown kind {other}"),
            },
            b(e, "ledgerTerminal"),
            u32_(e, "jobRetries"),
            i(e, "askedRetries"),
        );
        json!({
            "command": handler_command(d.command),
            "retries": d.retries,
            "reason": match d.reason {
                HandlerReason::Apply => "apply",
                HandlerReason::Leave => "leave",
                HandlerReason::SkipLedger => "skipLedger",
                HandlerReason::CommandError => "commandError",
            },
            "suppressed": handler_command(d.suppressed),
        })
    }
    fn state(&self) -> Value {
        json!({})
    }
}

impl Machine for CommandSettle {
    fn apply(&mut self, e: &Value) -> Value {
        let event = match s(e, "type") {
            "send" => SettleEvent::Send,
            "ackOk" => SettleEvent::AckOk,
            "ackRejected" => SettleEvent::AckRejected,
            "ackNotApplied" => SettleEvent::AckNotApplied,
            "errorBeforeSend" => SettleEvent::ErrorBeforeSend,
            "errorAfterSend" => SettleEvent::ErrorAfterSend,
            "duplicateAck" => SettleEvent::DuplicateAck,
            "ackForUnknownCommand" => SettleEvent::AckForUnknownCommand,
            "fallbackToRest" => SettleEvent::FallbackToRest,
            "abandon" => SettleEvent::Abandon,
            "tick" => SettleEvent::Tick {
                elapsed_ms: u(e, "elapsedMs"),
            },
            other => panic!("unknown settle event {other}"),
        };
        let out = self.step(event);
        json!({
            "releaseSlot": out.release_slot,
            "countCompleted": out.count_completed,
            "ignored": out.ignored,
            "countsAsCompleted": self.counts_as_completed(),
            "mayReleaseSlot": self.may_release_slot(),
            "maySend": self.may_send(),
            "mayRetry": self.may_retry(),
        })
    }
    fn state(&self) -> Value {
        json!({
            "phase": match self.phase {
                SettlePhase::Pending => "pending",
                SettlePhase::Sent => "sent",
                SettlePhase::Confirmed => "confirmed",
                SettlePhase::Rejected => "rejected",
                SettlePhase::Unknown => "unknown",
            },
            "transport": match self.transport {
                SettleTransport::Rest => "rest",
                SettleTransport::Falcon => "falcon",
            },
            "attempted": self.attempted,
            "released": self.released,
            "completed": self.completed,
        })
    }
}

fn pacing(p: PollPacing) -> &'static str {
    match p {
        PollPacing::Immediate => "immediate",
        PollPacing::Empty => "empty",
        PollPacing::Error => "error",
        PollPacing::AuthHold => "authHold",
    }
}

impl Machine for PollState {
    fn apply(&mut self, e: &Value) -> Value {
        let event = match s(e, "type") {
            "shouldRepoll" => {
                let mut slots = SlotState::new(u32_(e, "capacity"));
                slots.reserve(u32_(e, "inFlight"));
                if b(e, "stopped") {
                    slots.mark_stopped();
                }
                return json!({ "shouldRepoll": should_repoll(&slots) });
            }
            "activateOk" => PollEvent::ActivateOk {
                n_jobs: u32_(e, "nJobs"),
            },
            "activateError" => {
                let class = classify_activate_error(i(e, "status") as i32);
                let expected = match s(e, "class") {
                    "auth" => ActivateErrorClass::Auth,
                    "transient" => ActivateErrorClass::Transient,
                    other => panic!("unknown class {other}"),
                };
                assert_eq!(class, expected, "classification of {e}");
                PollEvent::ActivateError { class }
            }
            "tick" => PollEvent::Tick {
                elapsed_ms: u(e, "elapsedMs"),
            },
            t => panic!("unknown poll event {t}"),
        };
        let o = self.step(event);
        json!({ "minMs": o.min_ms, "maxMs": o.max_ms, "pacing": pacing(o.pacing), "ready": o.ready })
    }
    fn state(&self) -> Value {
        json!({
            "pollIntervalMs": self.poll_interval_ms,
            "errorBaseMs": self.error_base_ms,
            "errorCapMs": self.error_cap_ms,
            "streak": self.streak,
            "backoffMs": self.backoff_ms,
            "pacing": pacing(self.pacing),
            "waitMinMs": self.wait_min_ms,
            "waitMaxMs": self.wait_max_ms,
        })
    }
}

impl Machine for AuthBackoff {
    fn apply(&mut self, e: &Value) -> Value {
        let event = match s(e, "type") {
            "rejected" => AuthEvent::Rejected,
            "requestOk" => AuthEvent::RequestOk,
            "transientError" => AuthEvent::TransientError,
            "probe" => AuthEvent::Probe,
            "tick" => AuthEvent::Tick,
            t => panic!("unknown auth event {t}"),
        };
        let o = self.step(event, u(e, "nowMs"));
        json!({
            "probeAllowed": o.probe_allowed,
            "logRejected": o.log_rejected,
            "logRecovered": o.log_recovered,
            "logReminder": o.log_reminder,
            "waitMs": o.wait_ms,
        })
    }
    fn state(&self) -> Value {
        json!({
            "isRejected": self.is_rejected,
            "streak": self.streak,
            "windowMs": self.window_ms,
            "windowStartMs": self.window_start_ms,
            "probeTaken": self.probe_taken,
            "lastLogMs": self.last_log_ms,
        })
    }
}

fn settle_event_name(e: SettleEvent) -> &'static str {
    match e {
        SettleEvent::Send => "send",
        SettleEvent::AckOk => "ackOk",
        SettleEvent::AckRejected => "ackRejected",
        SettleEvent::AckNotApplied => "ackNotApplied",
        SettleEvent::ErrorBeforeSend => "errorBeforeSend",
        SettleEvent::ErrorAfterSend => "errorAfterSend",
        SettleEvent::DuplicateAck => "duplicateAck",
        SettleEvent::AckForUnknownCommand => "ackForUnknownCommand",
        SettleEvent::FallbackToRest => "fallbackToRest",
        SettleEvent::Abandon => "abandon",
        SettleEvent::Tick { .. } => "tick",
    }
}

impl Machine for FalconLink {
    fn apply(&mut self, e: &Value) -> Value {
        let event = match s(e, "type") {
            "mapFrame" => {
                let frame = match s(e, "frame") {
                    "commandResult" => FalconFrame::CommandResult,
                    "createResult" => FalconFrame::CreateResult,
                    "activationResponse" => FalconFrame::ActivationResponse,
                    "activationError" => FalconFrame::ActivationError,
                    "protocolError" => FalconFrame::ProtocolError,
                    other => panic!("unknown frame {other}"),
                };
                let r = map_frame(frame, i(e, "status"));
                return json!({
                    "class": match r.class {
                        SignalClass::Activation => "activation",
                        SignalClass::Initiation => "initiation",
                        SignalClass::Exempt => "exempt",
                    },
                    "route": match route_outcome(r.class) {
                        OutcomeRoute::HttpGate => "httpGate",
                        OutcomeRoute::Caller => "caller",
                        OutcomeRoute::None => "nowhere",
                    },
                    "hasSettle": r.settle.is_some(),
                    "settle": r.settle.map(settle_event_name),
                    "fallback": r.fallback,
                    "status": r.status,
                    "loseLink": r.lose_link,
                });
            }
            "settleOnLinkLoss" => {
                let kind = match s(e, "kind") {
                    "complete" => SettleKind::Complete,
                    "fail" => SettleKind::Fail,
                    "throw" => SettleKind::Throw,
                    other => panic!("unknown kind {other}"),
                };
                let mut c = CommandSettle::new(SettleTransport::Falcon, 0);
                match s(e, "commandPhase") {
                    "pending" => {}
                    "sent" => {
                        c.step(SettleEvent::Send);
                    }
                    other => panic!("unknown commandPhase {other}"),
                }
                let out = c.settle_on_link_loss();
                return json!({
                    "phase": match c.phase {
                        SettlePhase::Pending => "pending",
                        SettlePhase::Sent => "sent",
                        SettlePhase::Confirmed => "confirmed",
                        SettlePhase::Rejected => "rejected",
                        SettlePhase::Unknown => "unknown",
                    },
                    "transport": match c.transport {
                        SettleTransport::Rest => "rest",
                        SettleTransport::Falcon => "falcon",
                    },
                    "releaseSlot": out.release_slot,
                    "countCompleted": out.count_completed,
                    "restResendSafe": rest_resend_safe(kind, b(e, "hasJobKey")),
                });
            }
            "probeOk" => LinkEvent::ProbeOk,
            "probeRejected" => LinkEvent::ProbeRejected,
            "probeUnsupported" => LinkEvent::ProbeUnsupported,
            "linkLost" => LinkEvent::LinkLost,
            "reconnectOk" => LinkEvent::ReconnectOk,
            "reconnectFailed" => LinkEvent::ReconnectFailed,
            "tick" => LinkEvent::Tick,
            other => panic!("unknown falconLink event {other}"),
        };
        let out = self.step(event, u(e, "nowMs"));
        json!({
            "action": match out.action {
                LinkAction::None => "none",
                LinkAction::Dial => "dial",
                LinkAction::UseFalcon => "useFalcon",
                LinkAction::UseRest => "useRest",
            },
            "failInFlight": out.fail_in_flight,
            "waitMinMs": out.wait_min_ms,
            "waitMaxMs": out.wait_max_ms,
            "logGiveUp": out.log_give_up,
            "ignored": out.ignored,
        })
    }
    fn state(&self) -> Value {
        json!({
            "phase": match self.phase {
                LinkPhase::Probing => "probing",
                LinkPhase::Up => "up",
                LinkPhase::Lost => "lost",
                LinkPhase::Reconnecting => "reconnecting",
                LinkPhase::RestOnly => "restOnly",
            },
            "supported": self.supported,
            "failures": self.failures,
            "backoffMs": self.backoff_ms,
            "waitMinMs": self.wait_min_ms,
            "waitMaxMs": self.wait_max_ms,
            "sinceMs": self.since_ms,
            "usesFalcon": self.uses_falcon(),
        })
    }
}

fn overflow(name: &str) -> InitiationOverflow {
    match name {
        "failFast" => InitiationOverflow::FailFast,
        "block" => InitiationOverflow::Block,
        other => panic!("unknown overflow {other}"),
    }
}

impl Machine for TransportPool {
    fn apply(&mut self, e: &Value) -> Value {
        match s(e, "type") {
            "acquire" => {
                let (admission, new_connection) = self.acquire(u(e, "waitedMs"));
                json!({
                    "admission": match admission {
                        InitiationAdmission::Admitted => "admitted",
                        InitiationAdmission::Wait => "wait",
                        InitiationAdmission::Rejected => "rejected",
                    },
                    "newConnection": new_connection,
                })
            }
            "release" => {
                self.release(b(e, "onClosedConnection"));
                json!({})
            }
            "connectionClosed" => {
                self.connection_closed(u32_(e, "callsOnConnection"));
                json!({})
            }
            "timing" => {
                let t = split_timing(
                    u(e, "admittedAtMs"),
                    u(e, "sentAtMs"),
                    u(e, "respondedAtMs"),
                );
                json!({ "queuedMs": t.queued_ms, "serverMs": t.server_ms })
            }
            other => panic!("unknown transportPool event {other}"),
        }
    }
    fn state(&self) -> Value {
        json!({
            "connections": self.connections,
            "streamsPerConnection": self.streams,
            "wireCapacity": wire_capacity(self.connections, self.streams),
            "cap": self.cap,
            "overflow": match self.overflow {
                InitiationOverflow::FailFast => "failFast",
                InitiationOverflow::Block => "block",
            },
            "maxWaitMs": self.max_wait_ms,
            "inFlight": self.in_flight,
            "openConnections": self.open,
            "lostConnections": self.lost,
            "orphanedCalls": self.orphaned,
            "idleStreams": self.idle_streams(),
            "reconnects": self.reconnects,
        })
    }
}

fn aimd_from(init: &Value) -> Aimd {
    Aimd::new(
        u32_(init, "minLimit"),
        u32_(init, "maxLimit"),
        u32_(init, "recoveryWindow"),
        init.get("observeOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    )
}

fn construct(machine: &str, init: &Value) -> Box<dyn Machine> {
    match machine {
        "slots" => Box::new(SlotState::new(u32_(init, "capacity"))),
        "backpressure" | "rpcGate" => Box::new(aimd_from(init)),
        "lease" => Box::new(Lease::Held),
        "retry" => Box::new(Retry(init.clone())),
        "httpGate" => Box::new(HttpGate::new(b(init, "observeOnly"))),
        "handler" => Box::new(Handler),
        "initiation" => Box::new(Initiation::new(init)),
        "poll" => Box::new(PollState::new(
            u(init, "pollIntervalMs"),
            u(init, "errorBaseMs"),
            u(init, "errorCapMs"),
        )),
        "auth" => Box::new(AuthBackoff::new(
            u(init, "baseMs"),
            u(init, "capMs"),
            u(init, "reminderMs"),
        )),
        "settle" => Box::new(CommandSettle::new(
            match s(init, "transport") {
                "rest" => SettleTransport::Rest,
                "falcon" => SettleTransport::Falcon,
                other => panic!("unknown transport {other}"),
            },
            u(init, "ackTimeoutMs"),
        )),
        "falconLink" => Box::new(FalconLink::new(
            u(init, "baseMs"),
            u(init, "capMs"),
            u32_(init, "maxFailures"),
            u(init, "reprobeMs"),
            u(init, "minUpMs"),
            u(init, "nowMs"),
        )),
        "transportPool" => Box::new(match s(init, "sizing") {
            "fromCap" => TransportPool::from_cap(
                u32_(init, "cap"),
                u32_(init, "streamsPerConnection"),
                overflow(s(init, "overflow")),
                u(init, "maxWaitMs"),
            ),
            "boundedToPool" => TransportPool::bounded(
                u32_(init, "connections"),
                u32_(init, "streamsPerConnection"),
                u32_(init, "cap"),
                overflow(s(init, "overflow")),
                u(init, "maxWaitMs"),
            ),
            other => panic!("unknown sizing {other}"),
        }),
        other => panic!("unknown machine {other}"),
    }
}

/// `generation` is optional in an http-gate state; absent means 0.
fn normalise_state(machine: &str, mut expected: Value) -> Value {
    if machine == "httpGate" {
        if let Some(obj) = expected.as_object_mut() {
            obj.entry("generation").or_insert(json!(0));
        }
    }
    expected
}

#[test]
fn every_golden_trace_replays_against_the_kernel() {
    let mut steps = 0usize;
    for (file, text) in TRACES {
        let doc: Value = serde_json::from_str(text).expect("trace is JSON");
        let machine = s(&doc, "machine");
        if machine == "defaults" {
            // No steps: replayed by `every_defaults_case_resolves` below.
            continue;
        }
        let cases = doc["cases"].as_array().expect("cases[]");
        assert!(!cases.is_empty(), "{file}: no cases");
        for case in cases {
            let name = s(case, "name");
            let mut m = construct(machine, &case["initial"]);
            for (n, st) in case["steps"]
                .as_array()
                .expect("steps[]")
                .iter()
                .enumerate()
            {
                let output = m.apply(&st["event"]);
                assert_eq!(
                    output, st["output"],
                    "{file} / {name} step {n}: output for event {}",
                    st["event"]
                );
                assert_eq!(
                    m.state(),
                    normalise_state(machine, st["state"].clone()),
                    "{file} / {name} step {n}: state after event {}",
                    st["event"]
                );
                steps += 1;
            }
        }
    }
    assert!(steps > 0);
}

/// Every vendored trace file is replayed: a new file upstream must be added to `TRACES`.
#[test]
fn every_vendored_trace_file_is_replayed() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/contract/traces");
    let mut on_disk: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".json"))
        .collect();
    on_disk.sort();
    let mut replayed: Vec<String> = TRACES.iter().map(|(f, _)| f.to_string()).collect();
    replayed.sort();
    assert_eq!(on_disk, replayed);
}

// ---------------------------------------------------------------------------------------
// Defaults conformance (`defaults.json`, machine `defaults`)
// ---------------------------------------------------------------------------------------

/// Keys this SDK deliberately does not resolve to the Ada default yet: an explicit,
/// reviewed exception list (key, reason). Every case of a listed key is skipped; an entry
/// whose key is no longer in the trace fails, so the list cannot go stale.
const DEFAULTS_EXCEPTIONS: [(&str, &str); 12] = [
    (
        "worker.maxJobsActive",
        "JobWorkerConfig defaults max_jobs_to_activate to 10 (CAMUNDA_WORKER_MAX_CONCURRENT_JOBS), Ada 32; tracked in the follow-up linked from tests/contract/README.md",
    ),
    (
        "worker.commandAckTimeoutMs",
        "the Falcon ack timeout is the worker request timeout (10 s), not a separate 30 s knob; tracked in the follow-up",
    ),
    (
        "call.maxAttempts",
        "RetryConfig defaults max_attempts to 4 (CAMUNDA_SDK_HTTP_RETRY_MAX_ATTEMPTS), Ada 3; tracked in the follow-up",
    ),
    (
        "call.retryMaxMs",
        "RetryConfig defaults max_delay_ms to 5000 (CAMUNDA_SDK_HTTP_RETRY_MAX_DELAY_MS), Ada 2000; tracked in the follow-up",
    ),
    (
        "initiation.maxInFlight",
        "the initiation limiter is kernel-only: not wired into the client, no CAMUNDA_SDK_INITIATION_* config; tracked in the follow-up",
    ),
    (
        "initiation.overflow",
        "the initiation limiter is kernel-only; tracked in the follow-up",
    ),
    (
        "initiation.maxWaitMs",
        "the initiation limiter is kernel-only; tracked in the follow-up",
    ),
    (
        "falcon.reconnectBaseMs",
        "the Falcon adapter does not drive the falconLink kernel yet (no reconnect config); tracked in the follow-up",
    ),
    (
        "falcon.reconnectCapMs",
        "the Falcon adapter does not drive the falconLink kernel yet; tracked in the follow-up",
    ),
    (
        "falcon.maxFailures",
        "the Falcon adapter does not drive the falconLink kernel yet; tracked in the follow-up",
    ),
    (
        "falcon.reprobeMs",
        "the Falcon adapter does not drive the falconLink kernel yet; tracked in the follow-up",
    ),
    (
        "falcon.minUpMs",
        "the Falcon adapter does not drive the falconLink kernel yet; tracked in the follow-up",
    ),
];

/// The SDK adapter: resolve `key` from a client and worker built with no configuration in
/// a clean environment (only `env`, when given). `Err` means resolving failed. `None`
/// means the adapter does not map the key.
fn resolve_default(key: &str, env: Option<(&str, &str)>) -> Option<Result<Value, String>> {
    let lookup = |k: &str| env.filter(|(n, _)| *n == k).map(|(_, v)| v.to_string());
    let config = match crate::CamundaConfig::resolve(&lookup, &std::collections::HashMap::new()) {
        Ok(c) => c,
        Err(e) => return Some(Err(e.to_string())),
    };
    let worker = crate::JobWorkerConfig::from_defaults("defaults", &config.worker_defaults);
    let auth = AuthBackoff::default();
    let v = match key {
        "worker.pollIntervalMs" => json!(worker.poll_interval_ms),
        "worker.pollErrorBaseMs" => json!(worker.poll_backoff_base_ms),
        "worker.pollErrorCapMs" => json!(worker.max_poll_backoff_ms),
        "auth.backoffBaseMs" => json!(auth.base_ms),
        "auth.backoffCapMs" => json!(auth.cap_ms),
        "jobCommandRetry.unfencedFailAndError" => {
            json!(match config.job_command_retry.unfenced_fail_and_error {
                crate::UnfencedFailAndError::Off => "Off",
                crate::UnfencedFailAndError::WithinLease => "Within_Lease",
            })
        }
        "jobCommandRetry.leaseMarginMs" => json!(config.job_command_retry.lease_margin_ms),
        "call.retryBaseMs" => json!(config.retry.base_delay_ms),
        "call.retryUnknownOutcome" => json!(config.retry_unknown_outcome),
        "gate.floorBackoffBaseMs" => {
            json!(crate::runtime::backpressure::BACKOFF_INITIAL.as_millis() as u64)
        }
        "gate.floorBackoffCapMs" => {
            json!(crate::runtime::backpressure::BACKOFF_MAX.as_millis() as u64)
        }
        "initiation.retryBackpressure" => json!(config.retry_initiation_backpressure),
        _ => return None,
    };
    Some(Ok(v))
}

#[test]
fn every_defaults_case_resolves() {
    let doc: Value =
        serde_json::from_str(include_str!("../../tests/contract/traces/defaults.json"))
            .expect("trace is JSON");
    assert_eq!(s(&doc, "machine"), "defaults");
    let cases = doc["cases"].as_array().expect("cases[]");
    let excepted = |k: &str| DEFAULTS_EXCEPTIONS.iter().any(|(e, _)| *e == k);
    for (key, _) in DEFAULTS_EXCEPTIONS {
        assert!(
            cases.iter().any(|c| s(c, "key") == key),
            "exception for {key}, which is no longer in defaults.json"
        );
        assert!(
            resolve_default(key, None).is_none(),
            "exception for {key}, which the adapter maps"
        );
    }
    let mut checked = 0usize;
    for case in cases {
        let (name, key) = (s(case, "name"), s(case, "key"));
        if excepted(key) {
            continue;
        }
        let env = case["env"]
            .as_object()
            .map(|e| (e["name"].as_str().unwrap(), e["value"].as_str().unwrap()));
        let got = resolve_default(key, env)
            .unwrap_or_else(|| panic!("{name}: key {key} is neither mapped nor an exception"));
        if case["expect"]["error"] == json!(true) {
            assert!(got.is_err(), "{name}: expected an error, got {got:?}");
        } else {
            assert_eq!(
                got.as_ref().ok(),
                Some(&case["expect"]["value"]),
                "{name}: resolved value"
            );
        }
        checked += 1;
    }
    assert!(checked > 0);
}
