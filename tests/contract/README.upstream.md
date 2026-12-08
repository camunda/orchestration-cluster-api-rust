# Camunda_Contract golden traces

Language-neutral conformance traces for the SPARK-proved state machines in
[`src/camunda_contract.ads`](../src/camunda_contract.ads). Any SDK (D, Go, Java,
TS, C#, Python, PHP, Rust, …) can replay them with only a JSON parser.

| File | Machine | Ada subprograms |
|---|---|---|
| `traces/slots.json` | Worker in-flight slots | `Make_Slot_State`, `Free_Slots`, `Requested_Batch_Size`, `Reserve_Slots`, `Release_Slots`, `Mark_Stopped`, `Is_Drained` |
| `traces/backpressure.json` | AIMD backpressure (worker poller) | `Make_Backpressure`, `On_Backpressure`, `On_Healthy` |
| `traces/lease.json` | Job lease (`Held` / `Lost` / `Settled`) | `May_Settle`, `Settle`, `Expire_Lease` |
| `traces/rpc_gate.json` | RPC-scoped AIMD gate | `Make_Backpressure`, `On_Backpressure`, `On_Healthy`, `Uses_Backpressure_Gate`, `Admits_RPC` |
| `traces/retry.json` | Retry / backoff, plus the per-call `Step` loop | `Is_Retryable_Status`, `Is_Backpressure_Status`, `Retry_Delay_Ms`, `Is_Job_Command_Retryable`, `Is_Job_Command_Outcome_Unknown`, `Step` |
| `traces/http_gate.json` | HTTP permit gate (JS knobs) | `Make_Http_Gate`, `Acquire_Permit`, `Release_Permit`, `On_Http_Backpressure`, `On_Http_Healthy`, `Gate_Is_Unlimited`, `Gate_Permits_Max` |
| `traces/handler.json` | Handler settlement | `Decide_Handler` |
| `traces/settle.json` | Job command settlement (REST + Falcon ack) | `Make_Command_Settle`, `Settle_Step`, `Counts_As_Completed`, `May_Release_Slot`, `May_Send`, `May_Retry` |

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
| `admits` (rpcGate) | none; args `rpc` (`activate`/`complete`/`fail`/`throw`), `outstanding` | `usesBackpressureGate`, `admitted` |
| `observe` (lease) | none | `maySettle` |
| `settle` | `Settle(kind)`; arg `kind` (`complete`/`fail`/`throw`) | `permitted` |
| `expire` | `Expire_Lease` (`held` → `lost`) | `{}` |
| `classifyStatus` | none; arg `status` | `isRetryable`, `isBackpressure` |
| `classifyJobCommand` | none; args `status` (0 = transport error), `requestSent` | `retryable`, `outcomeUnknown` (job commands only; see #15). `retryable` covers not-applied statuses only; whether an `outcomeUnknown` result may be retried is decided by `Step` (item 7): fenced always, unfenced fail/throw only with `Within_Lease` before `deadline - leaseMarginMs`, never with the default `Off` |
| `retryDelay` | none; arg `attempt` with case `initial.baseMs/maxDelayMs` | `delayMs` |
| `step` | none (`Step`); args `attempt`, `status`, `requestSent`, `command`, `fenced`, `sawUnknown`, `withinCutoff`, with case `initial.class/maxAttempts/baseMs/maxDelayMs` | `action` (`done`/`retry`/`giveUp`), `reason`, `delayMs`, `nextAttempt` |
| `observe` (httpGate) | none | `unlimited`, `permitsMax` (0 when unlimited), `inFlight`, `severity`, `consecutive` |
| `acquire` (httpGate) | `Acquire_Permit` | `acquired`, `token`: the token the call returned (`counted`, `generation`). A port must assert both, so a port that stamps the wrong generation fails replay |
| `release` (httpGate) | `Release_Permit` with the event's token: `counted` and `generation` as they were before the call. Two counted tokens of the same generation are interchangeable. A second release of the same token is the next event with `counted: false`. Do not reconstruct a token from a stack or from the state. | `token`: the token after the call (`counted` is always `false`; `generation` unchanged) |
| `backpressure` (httpGate) | `On_Http_Backpressure(nowMs)` | `{}` |
| `healthy` (httpGate) | `On_Http_Healthy(nowMs)` | `{}` |
| `decide` (handler) | none (`Decide_Handler`); args `outcome` (`returned`/`raised`/`commandError`), `kind` (`complete`/`leave`/`fail`/`throw`), `ledgerTerminal`, `jobRetries`, `askedRetries` (`-1` means `retries - 1`) | `command` (`none`/`complete`/`fail`/`throw`), `retries`, `reason` (`apply`/`leave`/`skipLedger`/`commandError`), `suppressed` |
| `send`, `ackOk`, `ackRejected`, `ackNotApplied`, `errorBeforeSend`, `errorAfterSend`, `duplicateAck`, `ackForUnknownCommand`, `fallbackToRest`, `abandon` (settle) | `Settle_Step(event)` with case `initial.transport` (`rest`/`falcon`) and `initial.ackTimeoutMs` | `releaseSlot`, `countCompleted`, `ignored`, and the observations after the step: `countsAsCompleted`, `mayReleaseSlot`, `maySend`, `mayRetry` |
| `tick` (settle) | `Settle_Step(Tick, elapsedMs)`: `elapsedMs` since `send` | same as above |

Lease cases have `initial: {}` and always start in `{ "lease": "held" }`.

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
   `spec/schema-tests/invalid/` holds fixtures the schema must reject;
   a same-named fixture in `valid/` differs only in the property under
   test, so each invalid fixture fails for its own reason
   (`scripts/check-schema-tests.py`).
7. **Per-call retry (`Step`)** — one decision for ordinary calls and job
   commands. Ordinary retries status 0, 429, 502, 503, 504 until
   `maxAttempts`, then `exhausted`. A job command retries a not-applied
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
