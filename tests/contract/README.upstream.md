# Camunda_Contract golden traces

Language-neutral conformance traces for the SPARK-proved state machines in
[`src/camunda_contract.ads`](../src/camunda_contract.ads). Any SDK (D, Go, Java,
TS, C#, Python, PHP, Rust, …) can replay them with only a JSON parser.

| File | Machine | Ada subprograms |
|---|---|---|
| `traces/slots.json` | Worker in-flight slots | `Make_Slot_State`, `Free_Slots`, `Requested_Batch_Size`, `Reserve_Slots`, `Release_Slots`, `Mark_Stopped`, `Is_Drained` |
| `traces/backpressure.json` | **v1-simple** AIMD backpressure (worker poller); see below | `Make_Backpressure`, `On_Backpressure`, `On_Healthy` |
| `traces/lease.json` | Job lease (`Held` / `Lost` / `Settled`) | `May_Settle`, `Settle`, `Expire_Lease` |
| `traces/rpc_gate.json` | RPC-scoped AIMD gate | `Make_Backpressure`, `On_Backpressure`, `On_Healthy`, `Uses_Backpressure_Gate`, `Admits_RPC` |
| `traces/retry.json` | Retry / backoff, plus the per-call `Step` loop | `Is_Retryable_Status`, `Is_Backpressure_Status`, `Is_Not_Applied_Status`, `Is_Outcome_Unknown_Status`, `Retry_Delay_Ms`, `Is_Job_Command_Retryable`, `Is_Job_Command_Outcome_Unknown`, `Step` |
| `traces/http_gate.json` | HTTP permit gate (JS knobs) | `Make_Http_Gate`, `Acquire_Permit`, `Release_Permit`, `On_Http_Backpressure`, `On_Http_Healthy`, `Gate_Is_Unlimited`, `Gate_Permits_Max` |
| `traces/handler.json` | Handler settlement | `Decide_Handler` |
| `traces/poll.json` | Activation pacing (error backoff, reset, empty pacing, re-poll threshold) | `Make_Poll`, `Poll_Step`, `Classify_Activate_Error`, `Should_Repoll` |
| `traces/auth.json` | Client-scoped auth backoff | `Make_Auth_Backoff`, `Auth_Step` |
| `traces/initiation.json` | Call-class routing and the optional initiation limiter (#85): initiating calls ungated and fail fast by default; opt-in fixed cap (fail fast, or block with a deadline) | `Route_Of`, `Route_Outcome`, `Make_Initiation_Limiter`, `Initiation_Acquire`, `Initiation_Release`, `Initiation_Step` |
| `traces/transport_pool.json` | Transport pool (#108): admitted in-flight ≤ wire capacity (no hidden queue in the HTTP library), overflow policy, connection reuse and reconnect count, `queuedMs` / `serverMs` split | `Pool_Size_For`, `Wire_Capacity`, `Make_Transport_Pool`, `Make_Bounded_Transport_Pool`, `Pool_Acquire`, `Pool_Release`, `Pool_Connection_Closed`, `Idle_Streams`, `Split_Timing`, `Pool_Rejection_Step` |
| `traces/settle.json` | Job command settlement (REST + Falcon ack) | `Make_Command_Settle`, `Settle_Step`, `Counts_As_Completed`, `May_Release_Slot`, `May_Send`, `May_Retry` |
| `traces/defaults.json` | Defaults conformance (#105): what a client and worker built with no configuration resolve each `defaults.json` key to, and how the env vars override it | generated from `defaults.json` by `scripts/gen-defaults.py`; replayed by `tests/defaults_replay_test.adb`, see [Defaults conformance](#defaults-conformance) |
| `defaults.json` | SDK defaults as data (#104): one entry per configuration knob | not a trace; generated from the Ada constants, see [SDK defaults](#sdk-defaults) |
| `traces/falcon_link.json` | Falcon adapter kernel `falconLink` (#103): link lifecycle, reconnect backoff, give-up and re-probe; frame → kernel event mapping; in-flight commands on link loss | `Make_Falcon_Link`, `Link_Step`, `Uses_Falcon`, `Map_Frame`, `Route_Of`, `Settle_On_Link_Loss`, `Rest_Resend_Safe` |

Format: [`schema.json`](schema.json) (JSON Schema 2020-12). Each file has
`cases[]`; each case has `initial` (constructor args) and ordered `steps[]` of
`{ event, output, state }`. To replay: construct the state from `initial`, then
for each step apply `event` and assert `output` and the resulting `state` match
exactly (`state` is `{}` for the stateless retry machine). The event carries
every argument. A port does not keep a side stack, and does not infer an
argument from an earlier step.

Events:

| `type` | Effect | `output` |
|---|---|---|
| `observe` | none (read-only) | slots: `freeSlots`, `isDrained`; backpressure: `{}` |
| `requestedBatchSize` | none; arg `permitted` | `requestedBatchSize` |
| `reserve` | `Reserve_Slots(count)` | `taken` |
| `release` | `Release_Slots(count, Wake_Poller)` (clamps at 0) | `wakePoller` |
| `markStopped` | `Mark_Stopped` | `{}` |
| `backpressure` | `On_Backpressure`; `status` (429/503) is informational | `{}` |
| `healthy` | `On_Healthy` | `{}` |
| `acquire` (initiation) | `Initiation_Acquire(waitedMs)` | `admission` (`admitted` / `wait` / `rejected`) |
| `release` (initiation) | `Initiation_Release` (clamps at 0) | `{}` |
| `outcome` (initiation) | `Route_Outcome(activationGate, class, status, nowMs)`; only `activation` changes the gate | `route` (`httpGate` / `caller` / `none`) |
| `step` (initiation) | none; `Initiation_Step`: 429 / 503 give up at once unless `retryBackpressure` (opt-in, #99), else the ordinary retry `Step` (not idempotent) | `action`, `reason`, `delayMs`, `nextAttempt` |
| `acquire` (transportPool) | `Pool_Acquire(waitedMs)` | `admission` (`admitted` / `wait` / `rejected`), `newConnection` (the adapter connects one more connection for this call; otherwise it reuses an open one) |
| `release` (transportPool) | `Pool_Release(onClosedConnection)` (clamps at 0); the connection stays open (keep-alive). `onClosedConnection`: the call's connection closed while it was in flight, so its release frees no stream | `{}` |
| `connectionClosed` (transportPool) | `Pool_Connection_Closed(callsOnConnection)`: an open connection closed with `callsOnConnection` calls in flight on it (clamped to `streamsPerConnection` and the live calls, and raised to the live calls the remaining open connections cannot carry, so `inFlight − orphanedCalls <= openConnections × streamsPerConnection` always holds); they move to `orphanedCalls`. The next connection opened replaces it and counts in `reconnects` | `{}` |
| `rejectionStep` (transportPool) | none; `Pool_Rejection_Step(kind, attempt, nowMs, deadlineMs, baseMs, maxDelayMs)` for a call `acquire` answered `rejected` (never sent, #124). `jobCommand`: retry after `Retry_Delay_Ms(attempt)` while `nowMs + delayMs < deadlineMs` (the job's lease deadline), else give up `exhausted`. `ordinary`: give up `terminal` at once | `action` (`retry`/`giveUp`), `reason`, `delayMs` (jitter stays in the adapter), `nextAttempt` |
| `timing` (transportPool) | none; `Split_Timing(admittedAtMs, sentAtMs, respondedAtMs)` | `queuedMs` (admission to bytes on the wire), `serverMs` (bytes on the wire to response) |
| `admits` (rpcGate) | none; args `rpc` (`activate`/`complete`/`fail`/`throw`), `outstanding` | `usesBackpressureGate`, `admitted` |
| `observe` (lease) | none | `maySettle` |
| `settle` | `Settle(kind)`; arg `kind` (`complete`/`fail`/`throw`) | `permitted` |
| `expire` | `Expire_Lease` (`held` → `lost`) | `{}` |
| `classifyStatus` | none; arg `status` | `isRetryable`, `isBackpressure`, `notApplied` (429, 503: rejected, a resend is safe), `outcomeUnknown` (5xx except 503: may have been applied). Status 0 is neither; `Step` decides it from `requestSent` |
| `classifyJobCommand` | none; args `status` (0 = transport error), `requestSent` | `retryable`, `outcomeUnknown` (job commands only; see #15). `retryable` covers not-applied statuses only; whether an `outcomeUnknown` result may be retried is decided by `Step` (item 7): fenced always, unfenced fail/throw only with `Within_Lease` before `deadline - leaseMarginMs`, never with the default `Off` |
| `retryDelay` | none; arg `attempt` with case `initial.baseMs/maxDelayMs` | `delayMs` |
| `step` | none (`Step`); args `attempt`, `status`, `requestSent`, `command`, `fenced`, `sawUnknown`, `withinCutoff`, `idempotent`, `retryUnknownOutcome`, with case `initial.class/maxAttempts/baseMs/maxDelayMs` | `action` (`done`/`retry`/`giveUp`), `reason`, `delayMs`, `nextAttempt` |
| `observe` (httpGate) | none | `unlimited`, `permitsMax` (0 when unlimited), `inFlight`, `severity`, `consecutive` |
| `acquire` (httpGate) | `Acquire_Permit` | `acquired`, `token`: the token the call returned (`counted`, `generation`). A port must assert both, so a port that stamps the wrong generation fails replay |
| `release` (httpGate) | `Release_Permit` with the event's token: `counted` and `generation` as they were before the call. Two counted tokens of the same generation are interchangeable. A second release of the same token is the next event with `counted: false`. Do not reconstruct a token from a stack or from the state. | `token`: the token after the call (`counted` is always `false`; `generation` unchanged) |
| `backpressure` (httpGate) | `On_Http_Backpressure(nowMs)` | `{}` |
| `healthy` (httpGate) | `On_Http_Healthy(nowMs)` | `{}` |
| `decide` (handler) | none (`Decide_Handler`); args `outcome` (`returned`/`raised`/`commandError`), `kind` (`complete`/`leave`/`fail`/`throw`), `ledgerTerminal`, `jobRetries`, `askedRetries` (`-1` means `retries - 1`) | `command` (`none`/`complete`/`fail`/`throw`), `retries`, `reason` (`apply`/`leave`/`skipLedger`/`commandError`), `suppressed` |
| `send`, `ackOk`, `ackRejected`, `ackNotApplied`, `errorBeforeSend`, `errorAfterSend`, `duplicateAck`, `ackForUnknownCommand`, `fallbackToRest`, `abandon` (settle) | `Settle_Step(event)` with case `initial.transport` (`rest`/`falcon`) and `initial.ackTimeoutMs` | `releaseSlot`, `countCompleted`, `ignored`, and the observations after the step: `countsAsCompleted`, `mayReleaseSlot`, `maySend`, `mayRetry` |
| `tick` (settle) | `Settle_Step(Tick, elapsedMs)`: `elapsedMs` since `send` | same as above |
| `floorBackoff` (httpGate) | none (`Gate_Floor_Backoff`) | `atFloor`, `minMs`, `maxMs` (both 0 when not at the floor) |
| `activateOk` (poll) | `Poll_Step(Activate_Ok, nJobs)` | `minMs`, `maxMs` (next activation waits a uniform draw in the range), `pacing`, `ready` |
| `activateError` (poll) | `Poll_Step(Activate_Error, class)`; `status` is informational, `class` = `Classify_Activate_Error(status)` | same as above |
| `tick` (poll) | `Poll_Step(Tick, elapsedMs)` | same as above |
| `shouldRepoll` (poll) | none; args `capacity`, `inFlight`, `stopped` | `shouldRepoll` (free slots >= capacity / 4, at least 1) |
| `rejected`, `requestOk`, `transientError`, `probe`, `tick` (auth) | `Auth_Step(event, nowMs)` | `probeAllowed`, `logRejected`, `logRecovered`, `logReminder`, `waitMs` |
| `probeOk`, `probeRejected`, `probeUnsupported`, `linkLost`, `reconnectOk`, `reconnectFailed`, `tick` (falconLink) | `Link_Step(event, nowMs)` with case `initial.baseMs/capMs/maxFailures/reprobeMs/minUpMs/nowMs` (`Make_Falcon_Link`) | `action` (`none`/`dial`/`useFalcon`/`useRest`), `failInFlight` (fail every unacknowledged command: `settleOnLinkLoss`), `waitMinMs`/`waitMaxMs` (the next dial waits a uniform draw in the range after entering the phase), `logGiveUp`, `ignored` |
| `mapFrame` (falconLink) | none (`Map_Frame(frame, status)`); `frame` is `commandResult`/`createResult`/`activationResponse`/`activationError`/`protocolError` | `class`, `route` (`Route_Of(class)`), `hasSettle`, `settle` (settle event, or `null`), `fallback` (then `fallbackToRest`, retry over REST with `Prior_Backpressure`), `status` (to report on `route`), `loseLink` |
| `settleOnLinkLoss` (falconLink) | none on the link; a fresh Falcon `Command_Settle` (after `send` when `commandPhase` is `sent`) gets `Settle_On_Link_Loss` | `phase`, `transport`, `releaseSlot`, `countCompleted`, `restResendSafe` (`Rest_Resend_Safe(kind, hasJobKey)`) |

The decision registry [`decisions.json`](decisions.json) (schema:
`$defs/decisionRegistry` in `schema.json`) names each pacing / retry
decision, its owning machine (`machine`: `poll`, `auth`, `slots`, `retry`,
`settle`, `httpGate`, `initiation`, `falconLink` or `transportPool`) and what a port must observe. Every sleep or
timer in `src/*.adb` is a site of a row or of an allow-list entry with a
reason; `scripts/check-decisions.py` (run by `make schema`) enforces it.

## SDK defaults

[`defaults.json`](defaults.json) (schema: `$defs/defaultsRegistry` in
`schema.json`) publishes the default of every configuration knob an SDK
exposes, as data. The traces take their configuration as input
(`"initial": { "pollIntervalMs": … }`), so an SDK can replay every trace
green and still ship different defaults; this file closes that gap.
Vendor it with the traces.

It is **generated** by `scripts/gen-defaults.py` (run by `make schema`)
from the Ada declarations, never edited by hand. `make schema` fails when
the committed file is stale, or when a `defaultRefs` entry in
`decisions.json` is not published here with the same value.

Each entry has:

| Field | Meaning |
|---|---|
| `key` | stable, language-neutral key `<area>.<camelCaseName>`, e.g. `worker.pollIntervalMs` |
| `type` | `integer`, `boolean` or `enum` |
| `value` | the default; an `enum` value is the Ada literal (`Off`, `Fail_Fast`) |
| `unit` | unit of an integer (`ms`, `jobs`, `attempts`, `calls`; `attempts` counts the initial attempt) |
| `env` | environment variable that overrides it, or `null` |
| `decision` | the `decisions.json` id the default implements |
| `source` | the Ada declaration it is read from |

**Mapping an SDK's config onto the keys.** Keep a table in the SDK, from
each `defaults.json` key to the SDK's own config field (for example
`worker.pollIntervalMs` → JS `pollIntervalMs`, Go `PollInterval`), and a
test that loads the vendored `defaults.json` and asserts every mapped
field's default equals `value` (converted from `unit`, e.g. ms to a
`Duration`). A key the SDK does not expose is listed in the table as
unsupported, not silently skipped, so a new key fails the test until the
SDK decides. An SDK that reads `env` must use the same variable name. A
deliberate divergence is a decision for `decisions.json`, not a local
override.

Reviewed divergences of other SDKs are recorded in the `sdkDivergences`
list of `decisions.json`: one entry per `defaults.json` key or
`traces/defaults.json` case, with the SDK, `kind` (`accepted` or
`not-applicable`), what the SDK does instead, the reason and the issue
that decided it. `scripts/check-decisions.py` fails when an entry names a
key or case that no longer exists.

### Defaults conformance

[`traces/defaults.json`](traces/defaults.json) (machine `defaults`) turns
`defaults.json` into replayable cases, so default drift fails a test
instead of staying invisible. It is generated by `scripts/gen-defaults.py`
(`make schema`, checked fresh in CI) and replayed by Ada itself
(`tests/defaults_replay_test.adb`, run by `make test`). It has no steps:
each case is

```json
{ "name": "env/initiation.overflow=block", "key": "initiation.overflow",
  "env": { "name": "CAMUNDA_SDK_INITIATION_OVERFLOW", "value": "block" },
  "expect": { "value": "Block" } }
```

To replay a case: build a client and a worker with **no configuration**,
in a **clean environment** (no `CAMUNDA_*` variables) except, when `env`
is not `null`, that one variable set to `value`. Resolve `key` and assert
it equals `expect.value` (same JSON type; an `enum` is the Ada literal,
map your own spelling onto it). `expect: { "error": true }` means
resolving the configuration must fail (raise / return an error); an SDK
must not silently fall back there. There is one `default/<key>` case per
`defaults.json` entry (`env: null`), plus `env/<key>=<value>` cases for
the knobs that have an env var: a valid value overrides, and an invalid
one falls back to the default (`expect.value` is the default) or fails,
as the knob's decision says.

**SDK adapter contract.** An SDK that vendors the trace:

1. exposes a *resolved configuration* view keyed by the Ada keys: a
   mapping table, in the SDK's replay adapter, from each key to how the SDK
   reads its resolved setting (converting units, e.g. ms to a `Duration`);
2. asserts **every** case in its trace replay. A key the adapter does not
   map fails the replay;
3. lists a key it deliberately does not support as an **explicit, reviewed
   exception** in the adapter (key plus reason, e.g. a link to the issue or
   decision), never as a silent skip. An exception for a key that is no
   longer in the trace also fails, so the list cannot go stale.

A replay that is green with a non-empty exception list is an honest
statement of divergence; a different default is a red case. Ada's own
adapter (`Resolve` in `tests/defaults_replay_test.adb`) maps every key and
has no exceptions.

Lease cases have `initial: {}` and always start in `{ "lease": "held" }`.

### `backpressure.json` is the v1-simple model

`backpressure.json` covers the v1-simple model: one AIMD limit
(`currentLimit` between `minLimit` and `maxLimit`) that `backpressure`
lowers and `healthy` raises. It has no clock, no permits, no severity and no
`Unlimited` state. The full HTTP permit gate, which matches the JS
`BackpressureManager`, is `traces/http_gate.json`. A port of the HTTP gate
replays `http_gate.json`. `backpressure.json` stays as a golden for the
worker poller's limit and for SDKs that already replay it; it is not retired
(https://github.com/camunda/orchestration-cluster-api-ada/issues/11).

## Invariants a port must preserve

1. **Lease state** — `Complete` / `Fail` / `Throw` settle a job only while its
   lease is `held`; a `lost` or already `settled` lease is never settled.
2. **RPC-scoped AIMD** — `Uses_Backpressure_Gate(rpc) = (rpc = activate)`. Only
   `activate` is admitted against `currentLimit`; settling RPCs are never gated
   (avoids the deadlock in
   https://github.com/camunda/orchestration-cluster-api-dlang/issues/50).
   **AIMD tuning** (https://github.com/camunda/orchestration-cluster-api-ada/issues/32):
   Camunda 8 emits 429/503 as a routine flow signal, so one signal must not
   collapse the limit. `backpressure` sets
   `currentLimit = max(minLimit, min(currentLimit - 1, floor((currentLimit * 9 + 5) / 10)))`
   (round to nearest, always shed at least one) and leaves
   `healthyStreak` unchanged. Every `recoveryWindow` healthy calls,
   `currentLimit += ceil(maxLimit / 4)` (clamped at `maxLimit`); a step tied to
   `currentLimit` let integer rounding trap the limit in low cycles.
   The activation floor is `Activation_Floor(capacity) = max(1, capacity / 4)`
   (default `minLimit` 8 for `maxLimit` 32). With `observeOnly` (the LEGACY
   profile) backpressure never lowers `currentLimit`; it stays at `maxLimit`.
   `initial.observeOnly` is optional (default `false`); `state.observeOnly` is
   always present. The case `steady-one-in-ten-holds-half-capacity` checks that
   one backpressure signal per 10 calls keeps `currentLimit >= maxLimit / 2`;
   `burst-then-routine-recovers-half-capacity` and
   `small-capacity-routine-holds-half-capacity` check the same after a burst
   to the floor and at `maxLimit` 8.
3. **Activation slots vs handler slots** — `inFlight` counts *activation* slots
   (activated, not yet settled/lost jobs) against `capacity` (= `maxJobs`), and
   is the only counter `Requested_Batch_Size` reads:
   `min(capacity - inFlight, permitted)`. Handler-execution concurrency
   (`Handler_Permit_State`) is an independent bound and must not be subtracted
   from `maxJobs` again.
4. **`Wake_Poller`** — `Release_Slots` returns
   `wakePoller = not stopped and old.inFlight = capacity and inFlight < capacity`.
   When true the port wakes its poller immediately instead of waiting out
   `pollInterval` (https://github.com/camunda/orchestration-cluster-api-go/issues/234).
5. **Two kernels, two counters** — the HTTP permit gate
   (`Http_Gate_State`) and the worker slot machine (`Worker_Slot_State`)
   are independent. The gate answers “how many *initiating* RPCs may be
   in the air?” (create, deploy, activate, search…). Slots answer “how
   many *activated jobs* may this worker hold against `maxJobs`?”
   Completing / failing / throwing a job MUST NOT go through the HTTP
   gate (https://github.com/camunda/orchestration-cluster-api-dlang/issues/50).
   A port MUST NOT share one counter between them.
6. **HTTP gate (JS knobs, integer/time)** — starts `Unlimited`. First
   backpressure bootstraps to 16 then soft-scales
   `ceil(permits * 7 / 10)`. Three consecutive events escalate to
   severe (`ceil(permits / 2)`). Scale never drops below `floor` (1).
   Time is an argument (`nowMs`); waiter queues, sleep and jitter stay
   in the language adapter. Sustained healthy for 30s returns to
   `Unlimited`. Leaving Unlimited, and returning to it, bumps
   `generation` (optional in a state; absent means `0`). `Release` consumes the token the event names (`counted`
   and `generation` as they were before the call): a second release is a
   no-op. A token from a previous generation drains `carried` only and
   never the new epoch's `inFlight`. A port must not keep a second
   release table beside this. Live calls are not forgotten (an unlimited
   acquire stays in `carried`); that differs from a port that treats an
   unlimited acquire as uncounted. `observeOnly` records severity but
   never caps and never takes a permit. Floats in the JS manager are
   these integer ratios; a port that still uses `0.7` / `1.5` must match
   `ceil` of the same products. See
   https://github.com/camunda/orchestration-cluster-api-ada/issues/6.
   **Recovery-window rules**
   (https://github.com/camunda/orchestration-cluster-api-ada/issues/81, ported
   from https://github.com/camunda/orchestration-cluster-api-rust/issues/203):
   a `healthy` event resets `consecutive`, so sparse signals stay soft. While
   capped, each recovery check (every `Recovery_Interval`) judges the window
   of outcomes since the last check (`windowBackpressure`,
   `windowHealthy`): with at least 10 outcomes and fewer than 10% signals it
   decays severity one step and grows the cap (`max(ceil(P * 3/2), P + 1)`,
   including when it lands or stays `healthy`) even without a quiet period; a sampled window at or above 10% is
   sustained pressure (healthy → soft, healthy clock cleared). An
   undersampled window is carried to the next check, and the 2 s quiet decay
   only applies while it holds no signal. A lone signal (`consecutive = 1`)
   keeps a running healthy clock, keeps `healthy` severity and does not
   shrink, so a steady 1-in-20 trickle returns to `Unlimited` and stays
   there. No outcome for 10 s (`lastOutcomeMs`) drops the carried window. The
   four window fields are optional in a state. Cases
   `success-resets-consecutive-so-sparse-signals-stay-soft` and
   `steady-trickle-of-backpressure-recovers` mirror the Rust tests.
   `spec/schema-tests/invalid/` holds fixtures the schema must reject;
   a same-named fixture in `valid/` differs only in the property under
   test, so each invalid fixture fails for its own reason
   (`scripts/check-schema-tests.py`).
7. **Per-call retry (`Step`)** — one decision for ordinary calls and job
   commands. An idempotent ordinary call (`idempotent: true`) retries
   status 0, 429, 502, 503, 504 until `maxAttempts`, then `exhausted`. A
   non-idempotent ordinary call (create, deploy, broadcast signal, publish
   message without id) retries a not-applied outcome (429, 503, status 0
   with `requestSent: false`) until `maxAttempts`, then `exhausted`; after
   an unknown outcome (500, 502, 504, other 5xx except 503, status 0 with
   `requestSent: true`) it gives up with `outcomeUnknown` and sends nothing
   more, unless `retryUnknownOutcome` (the caller's opt-in) is true: then
   0, 502 and 504 are retried and exhausting the budget gives up with
   `outcomeUnknown` (issue 87). Per-operation idempotency is data, in
   [`operations.json`](operations.json). A job command retries a not-applied
   status always. After an unknown outcome it retries `complete` and any
   fenced command (lease token sent) always, even past the lease cutoff:
   the server rejects a stale token, so a late retry cannot act on a
   re-activated job. An unfenced `fail` / `throwError` after an unknown
   outcome is retried only with the `Within_Lease` setting and only while
   `withinCutoff` is true (now before `deadline - leaseMarginMs`); with
   the default `Off` it is never retried (issue 21). A 404 on attempt 1
   is `notFound`; a 404, or a fenced 409, on a later attempt is `done`.
   `Retry` means `nextAttempt = attempt + 1` and `delayMs` in
   `[baseMs, maxDelayMs]`. Jitter, sleep, and the clock that produces
   `withinCutoff` stay in the adapter. A port must not keep a second
   status table beside `Step`.
8. **Handler settlement (`Decide_Handler`)** — one command, or none, after
   the user handler returns or raises. A raise is `fail` with
   `max(0, jobRetries - 1)`, never `throw`. A returned `fail` uses
   `askedRetries` when it is `>= 0`, otherwise the same decrement. A
   returned `throw` does not carry a retry count. `ledgerTerminal`
   suppresses that command (`reason = skipLedger`, `suppressed` names it)
   except a returned `leave`, which already sends nothing. A
   `commandError` for this job sends nothing. Exception identity, the
   ledger store, HTTP, variable JSON and slot release stay in the adapter.
9. **Command settlement (`Settle_Step`)** — one job command from send to
   confirmed outcome, identical for REST and Falcon
   (`pending` → `sent` → `confirmed` | `rejected` | `unknown`). The adapter
   maps a REST response or a Falcon `commandResult` onto the events:
   2xx → `ackOk`; 404 / 409 / other terminal 4xx → `ackRejected`; 429 / 503
   → `ackNotApplied`; a failure before the write → `errorBeforeSend`; a
   timeout, 504 or a drop after the write → `errorAfterSend`; Falcon link
   loss → `fallbackToRest`; pre-send retries exhausted → `abandon`; the
   ack clock → `tick`. Guarantees: `releaseSlot` is true exactly once, on
   entering a final state (final states are absorbing); `countCompleted`
   only on entering `confirmed` (a handler return never counts); after an
   unknown outcome there is no resend and no failJob; a command is sent,
   retried or switched to REST only while `pending` (a Falcon link drop
   after the write is `unknown`, never a REST resend); `tick` with
   `elapsedMs >= ackTimeoutMs` ends a `sent` command as `unknown`, and a
   late ack after that changes nothing; `duplicateAck` and
   `ackForUnknownCommand` are no-ops.
10. **Falcon adapter (`falconLink`, #103)** — how Falcon's own events
   become kernel events. `Map_Frame`: a `commandResult` is class `exempt`
   (never the HTTP gate) and maps onto the settle events (2xx → `ackOk`;
   429 / 503 → `ackNotApplied` then `fallbackToRest`, retried over REST
   with the Falcon answer as attempt 1; other 4xx → `ackRejected`; else
   `errorAfterSend`); an activation response / error is class
   `activation` and reaches the HTTP gate exactly like REST (a pushed job
   is a 200); a create result goes to the caller; a protocol error loses
   the link. `Link_Step`: `probing` → `up` | `restOnly`; `up` →(`linkLost`,
   `failInFlight`)→ `lost` →(`tick` after the jittered backoff, `dial`)→
   `reconnecting` → `up` | `lost` | `restOnly` (after `maxFailures`
   consecutive failed dials, `logGiveUp`); `restOnly` →(`tick` after
   `reprobeMs`, `dial`)→ `probing`, never for a stock gateway
   (`probeUnsupported`) or with `reprobeMs` 0. The reconnect backoff has
   the poll backoff's shape (`baseMs`, ×2 to `capMs`, equal jitter) and
   resets only after `minUpMs` in `up`, so a flapping link keeps backing
   off. While the link is not `up`, new work goes over REST. A command
   sent and not acknowledged when the link drops becomes `unknown`
   (slot released once, never counted, never resent on the same
   command); `restResendSafe` says a port may send a fresh REST command
   only for complete / fail with a job key (a 404 then means already
   settled). The Ada SDK does not resend.
11. **Transport pool (`transportPool`, #108)** — the layer between "the
   kernel admitted this call" and "the bytes are on the wire". Wire
   capacity is `connections × streamsPerConnection` (1 for HTTP/1.1, the
   server's max concurrent streams for HTTP/2).
   - *Capacity:* `inFlight <= cap <= wireCapacity` always. An admitted
     call always has a free stream, so it is never parked in the HTTP
     library's own queue (the httpx/httpcore pool, a libcurl multi queue,
     `SocketsHttpHandler`'s per-server queue).
   - *Defaults:* `sizing: fromCap` (`Make_Transport_Pool`) sizes the pool
     from the configured in-flight / concurrency cap:
     `connections = ceil(cap / streamsPerConnection)`, never a library
     default; its `initial.connections` is 0. `boundedToPool` (`Make_Bounded_Transport_Pool`) keeps a fixed
     pool and bounds admission to it: `cap = min(cap, wireCapacity)`; its
     `initial.connections` is at least 1.
   - *Overflow:* the same policy as the initiation limiter: `failFast`
     rejects a call over the cap at once; `block` answers `wait` until the
     call has waited `maxWaitMs`, then `rejected` (even if a stream has just
     freed). The waiting happens in the kernel, visible to the caller;
     never unbounded inside the library.
   - *Reuse:* one shared client and pool per process, keep-alive on.
     `newConnection` is true only when `idleStreams = 0` (every open
     connection's streams are busy); a release keeps the connection open.
     `openConnections <= connections`.
   - *Reconnects:* `connectionClosed` moves one open connection to
     `lostConnections`; the next new connection replaces it and increments
     `reconnects` (saturating). The calls that were in flight on it
     (`callsOnConnection`) become `orphanedCalls`: they keep their
     admission slot (`inFlight`) until released with
     `onClosedConnection: true`, but occupy no stream, so
     `idleStreams = openConnections × streamsPerConnection −
     (inFlight − orphanedCalls)` and a live connection freed after a loss
     is reused rather than a new one opened.
   - *Rejected calls (#124):* a call `acquire` rejects was never sent.
     A terminal job command (complete / fail / throw error) is retried
     (`rejectionStep`, `Pool_Rejection_Step`) with the contract backoff
     (`Retry_Delay_Ms`) while the retry would be sent before the job's lease
     deadline, then its failure is reported; a pending long poll holding the
     pool must not make finished work run again. A user's ordinary request
     keeps fail-fast semantics: the rejection is final.
   - *Timing:* every call reports `queuedMs = sentAt - admittedAt` and
     `serverMs = respondedAt - sentAt` (monotonic clock), the same
     definition in every SDK. With `inFlight <= cap`, `queuedMs` stays near
     zero; a growing `queuedMs` below the cap is a hidden queue.

   The language-specific mechanism stays in each SDK (Python: httpx
   `Limits` sized from the cap, or a bounded semaphore in front of them;
   D: libcurl handle and share reuse; .NET:
   `SocketsHttpHandler.MaxConnectionsPerServer`). Conformance check (in
   camunda-sdk-conformance-test): N concurrent creates against a mock with
   fixed latency L reach about N / L creates/s with `queuedMs` near zero
   while N <= cap; offered above the CPU ceiling, throughput plateaus
   rather than collapses.

## Out of scope

The contract deliberately does not specify, and the traces do not cover:

- long-polling vs. streaming job activation;
- I/O model (curl-multi event loop vs. thread-per-handler);
- TLS configuration;
- authentication (OAuth, basic, token refresh). When auth is added, a
  credential is a `Camunda_Secret.Secret` (#29), not a plain string, and
  that is not a trace machine;
- JSON encoding/decoding of requests and responses.

## Regenerating

The traces are produced by [`tools/gen_traces.adb`](../tools/gen_traces.adb),
which calls `Camunda_Contract` directly. Never edit them by hand:

```
scripts/check-traces.sh          # regenerate + fail on drift
```

CI (`.github/workflows/traces.yml`) runs the same check and the GNATprove proof.

## Parity notes (HTTP gate vs JS `BackpressureManager`)

- `permitsMax` recovery saturates at 10,000 (`Positive_Slots'Last`); JS stores
  the unbounded multiplicative result. Intentional and behaviourally
  irrelevant: it only differs when more than 10,000 requests are in flight in
  the ~14 s before the gate goes unlimited.
- An explicit healthy recovery multiplier <= 100 means no multiplicative
  growth (as in JS).
- Complete / Fail / Throw responses never feed the gate.

## JS recordings

[`recordings/`](recordings/) holds a deterministic dump of the JS
`BackpressureManager` driven with a pinned clock (event sequences from an
earlier `traces/http_gate.json`; 9 cases still match the current traces). It is **not** a SPARK golden and is not
produced by `gen_traces`. See [`recordings/README.md`](recordings/README.md)
and https://github.com/camunda/orchestration-cluster-api-ada/issues/10.
