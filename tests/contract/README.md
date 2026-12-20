# Vendored contract corpus

These files are copied verbatim from
[camunda/orchestration-cluster-api-ada](https://github.com/camunda/orchestration-cluster-api-ada)
at commit `d9f9bb04f4169495fab79ff06b3e465b7def2b3b`:

| Here | Upstream |
| --- | --- |
| `README.upstream.md` | `spec/README.md` (the rules) |
| `schema.json` | `spec/schema.json` |
| `traces/*.json` | `spec/traces/*.json` (the golden traces) |

Exception: `traces/initiation.json` is copied verbatim from the newer commit
`73f2d5999358bc5237595f630a50d010be9f26b4` (Ada main after
[orchestration-cluster-api-ada#99](https://github.com/camunda/orchestration-cluster-api-ada/issues/99):
initiating calls fail fast on 429 / 503, with the `initiate.retry-backpressure` opt-in). The
other files at that commit also carry unrelated upstream changes that the kernel does not
port yet, so they stay at the commit above until they are re-vendored together.

Exception: `traces/poll.json` and `decisions.json` (`spec/decisions.json`, the decision
registry) are copied verbatim from Ada commit `b70f64e259bdd2dd5c2fc884c48f303d24974410`
([orchestration-cluster-api-ada#118](https://github.com/camunda/orchestration-cluster-api-ada/pull/118),
issue [orchestration-cluster-api-ada#117](https://github.com/camunda/orchestration-cluster-api-ada/issues/117)):
activation backpressure — 429, or 503 titled `RESOURCE_EXHAUSTED` — is its own class with an
independent backoff (ceiling 500 ms doubling to the error cap, equal jitter, floored at
`max(pollIntervalMs, 100 ms)`, reset by any successful activation), decision
`activate.backpressure-pacing`. The poll machine (`PollState`, `classify_activate_error`,
`should_repoll` in `contract.rs`) ports `Poll_Step` / `Classify_Activate_Error` /
`Should_Repoll` and drives the job worker's activation pacing. `http_gate.json` and
`retry.json` changed upstream with state the kernel does not port yet, so they stay at the
commit above.

`src/runtime/contract.rs` ports `src/camunda_contract.ads` / `.adb` (the authority when
the traces and the README disagree). `src/runtime/contract_replay_tests.rs` replays every
trace here against that kernel in `cargo test` (no broker), and fails if a trace file is
added here without being replayed.

To update: fetch the same paths at a newer upstream commit (the repo is private, e.g.
`gh api -H "Accept: application/vnd.github.raw" repos/camunda/orchestration-cluster-api-ada/contents/spec/traces/<f>?ref=<sha>`),
update the SHA above, and fix the kernel until the replay passes. Never edit the JSON by hand.
