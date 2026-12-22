# Vendored contract corpus

These files are copied verbatim from
[camunda/orchestration-cluster-api-ada](https://github.com/camunda/orchestration-cluster-api-ada)
at commit `e543980cb5439c0ae85ecf46575aaf1f169cd52c` (Ada `main`):

| Here | Upstream |
| --- | --- |
| `README.upstream.md` | `spec/README.md` (the rules) |
| `schema.json` | `spec/schema.json` |
| `traces/*.json` | `spec/traces/*.json` (the golden traces) |

`src/runtime/contract.rs` ports `src/camunda_contract.ads` / `.adb` (the authority when
the traces and the README disagree). `src/runtime/contract_replay_tests.rs` replays every
trace here against that kernel in `cargo test` (no broker), and fails if a trace file is
added here without being replayed. `traces/defaults.json` has no steps: it is replayed by
`every_defaults_case_resolves` against the SDK's resolved configuration, with the keys the
SDK does not match yet listed in `DEFAULTS_EXCEPTIONS` (tracked in
https://github.com/camunda/orchestration-cluster-api-rust/issues/403).

Exception: `traces/transport_pool.json` is copied verbatim from the newer commit
`e48c2eacecb70a3456a76e76c817c9a31686a2fd` (the transport pool machine, decision
`transport.pool-overflow`, from
[orchestration-cluster-api-ada#108](https://github.com/camunda/orchestration-cluster-api-ada/issues/108);
[#401](https://github.com/camunda/orchestration-cluster-api-rust/issues/401)), then
re-vendored from `791be38b34a4cd49fa6ef042d16aac0f08cd73a2` for the `rejectionStep` cases
(`Pool_Rejection_Step`, decision `transport.pool-rejected-command`, from
[orchestration-cluster-api-ada#124](https://github.com/camunda/orchestration-cluster-api-ada/issues/124);
[#412](https://github.com/camunda/orchestration-cluster-api-rust/issues/412)).

To update: fetch the same paths at a newer upstream commit (the repo is private, e.g.
`gh api -H "Accept: application/vnd.github.raw" repos/camunda/orchestration-cluster-api-ada/contents/spec/traces/<f>?ref=<sha>`),
update the SHA above, and fix the kernel until the replay passes. Never edit the JSON by hand.
