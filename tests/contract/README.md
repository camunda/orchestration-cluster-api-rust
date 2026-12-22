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
initiating calls fail fast on 429 / 503, with the `initiate.retry-backpressure` opt-in).

Exception: `traces/poll.json` and `traces/auth.json` are copied verbatim from the newer
commit `e543980cb5439c0ae85ecf46575aaf1f169cd52c` (the poll machine and the client-scoped
auth backoff, decision `activate.auth-backoff`;
[#372](https://github.com/camunda/orchestration-cluster-api-rust/issues/372)). The
other files at those commits also carry unrelated upstream changes that the kernel does not
port yet, so they stay at the commit above until they are re-vendored together.

`src/runtime/contract.rs` ports `src/camunda_contract.ads` / `.adb` (the authority when
the traces and the README disagree). `src/runtime/contract_replay_tests.rs` replays every
trace here against that kernel in `cargo test` (no broker), and fails if a trace file is
added here without being replayed.

Exception: `traces/transport_pool.json` is copied verbatim from the newer commit
`e48c2eacecb70a3456a76e76c817c9a31686a2fd` (the transport pool machine, decision
`transport.pool-overflow`, from
[orchestration-cluster-api-ada#108](https://github.com/camunda/orchestration-cluster-api-ada/issues/108);
[#401](https://github.com/camunda/orchestration-cluster-api-rust/issues/401)).

To update: fetch the same paths at a newer upstream commit (the repo is private, e.g.
`gh api -H "Accept: application/vnd.github.raw" repos/camunda/orchestration-cluster-api-ada/contents/spec/traces/<f>?ref=<sha>`),
update the SHA above, and fix the kernel until the replay passes. Never edit the JSON by hand.
