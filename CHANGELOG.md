> **This file is no longer updated.** Release notes for later versions are on
> [GitHub Releases](https://github.com/camunda/orchestration-cluster-api-rust/releases):
> releases no longer commit to the release branch (camunda/sdk-infra#157).

# [11.0.0-alpha.23](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.22...v11.0.0-alpha.23) (2026-12-17)


### Bug Fixes

* **worker:** activation error backoff and streak reset per the poll contract ([#349](https://github.com/camunda/orchestration-cluster-api-rust/issues/349)) ([aa96819](https://github.com/camunda/orchestration-cluster-api-rust/commit/aa968197d5e749e4abcea3b8cdb4cb6defdf9bbc)), closes [#346](https://github.com/camunda/orchestration-cluster-api-rust/issues/346)

# [11.0.0-alpha.22](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.21...v11.0.0-alpha.22) (2026-12-16)


### Features

* fail fast on 429/503 for initiating calls, with an opt-in retry ([#341](https://github.com/camunda/orchestration-cluster-api-rust/issues/341)) ([13a62ae](https://github.com/camunda/orchestration-cluster-api-rust/commit/13a62aef31d983537bf84c66b2f8620389eda080)), closes [#339](https://github.com/camunda/orchestration-cluster-api-rust/issues/339)

# [11.0.0-alpha.21](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.20...v11.0.0-alpha.21) (2026-12-16)


### Bug Fixes

* don't auto-retry createProcessInstance after an unknown outcome ([#338](https://github.com/camunda/orchestration-cluster-api-rust/issues/338)) ([c4c70bb](https://github.com/camunda/orchestration-cluster-api-rust/commit/c4c70bb32165d3c44d6e3e28f0a1298b9e536f84)), closes [#337](https://github.com/camunda/orchestration-cluster-api-rust/issues/337)

# [11.0.0-alpha.20](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.19...v11.0.0-alpha.20) (2026-12-16)


### Features

* add example coverage for getCase ([#331](https://github.com/camunda/orchestration-cluster-api-rust/issues/331)) ([85dbfae](https://github.com/camunda/orchestration-cluster-api-rust/commit/85dbfae175100c90226d78d36179cd3c59b90a6e))

# [11.0.0-alpha.19](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.18...v11.0.0-alpha.19) (2026-12-14)


### Bug Fixes

* decode every discriminator value mapped to a shared schema ([#316](https://github.com/camunda/orchestration-cluster-api-rust/issues/316)) ([3ba673b](https://github.com/camunda/orchestration-cluster-api-rust/commit/3ba673b06085df3b409d6f2aaec2917ced970252))

# [11.0.0-alpha.18](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.17...v11.0.0-alpha.18) (2026-12-08)


### Features

* add example coverage for searchCases ([#282](https://github.com/camunda/orchestration-cluster-api-rust/issues/282)) ([ab00517](https://github.com/camunda/orchestration-cluster-api-rust/commit/ab00517c1a1908bf48db663f635ec18d33361284))

# [11.0.0-alpha.17](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.16...v11.0.0-alpha.17) (2026-12-08)


### Features

* extract the contract kernel and replay the golden traces (part of [#239](https://github.com/camunda/orchestration-cluster-api-rust/issues/239)) ([#278](https://github.com/camunda/orchestration-cluster-api-rust/issues/278)) ([688c16e](https://github.com/camunda/orchestration-cluster-api-rust/commit/688c16e3df82b122b9b0a22a4f73a88b2fa08cc1))

# [11.0.0-alpha.16](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.15...v11.0.0-alpha.16) (2026-12-08)


### Features

* **falcon:** support wss:// and mTLS using the REST client's TLS config ([#276](https://github.com/camunda/orchestration-cluster-api-rust/issues/276)) ([7506c25](https://github.com/camunda/orchestration-cluster-api-rust/commit/7506c254cd865db7db2f86aec82e6244d4afb495)), closes [#275](https://github.com/camunda/orchestration-cluster-api-rust/issues/275)

# [11.0.0-alpha.15](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.14...v11.0.0-alpha.15) (2026-12-07)


### Bug Fixes

* carry every job-command option on both worker transports ([#270](https://github.com/camunda/orchestration-cluster-api-rust/issues/270)) ([ae0b0e5](https://github.com/camunda/orchestration-cluster-api-rust/commit/ae0b0e5947a77e39282e4becf9952b5b90be4bdc)), closes [#269](https://github.com/camunda/orchestration-cluster-api-rust/issues/269)

# [11.0.0-alpha.14](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.13...v11.0.0-alpha.14) (2026-12-07)


### Bug Fixes

* **worker:** settle Falcon job commands on their commandResult ack ([#255](https://github.com/camunda/orchestration-cluster-api-rust/issues/255)) ([1b32577](https://github.com/camunda/orchestration-cluster-api-rust/commit/1b32577a2cc15b38e455df3ee9fa1cf4e6508932)), closes [#254](https://github.com/camunda/orchestration-cluster-api-rust/issues/254)


### Features

* **auth:** static bearer token strategy (CAMUNDA_AUTH_STRATEGY=BEARER) ([#253](https://github.com/camunda/orchestration-cluster-api-rust/issues/253)) ([32822f8](https://github.com/camunda/orchestration-cluster-api-rust/commit/32822f89bc9f8309d2c327f5d8c5c465988f8ca9)), closes [#252](https://github.com/camunda/orchestration-cluster-api-rust/issues/252)
* **tls:** CNSA 1.0 guidance, weak mTLS key warning and P-256/P-384 TLS tests ([#264](https://github.com/camunda/orchestration-cluster-api-rust/issues/264)) ([0b486fe](https://github.com/camunda/orchestration-cluster-api-rust/commit/0b486fe038b7358b6bcf10a309e374760edb72c1)), closes [#263](https://github.com/camunda/orchestration-cluster-api-rust/issues/263)
* **tls:** make rustls (aws-lc-rs) the default TLS backend for post-quantum key exchange ([#251](https://github.com/camunda/orchestration-cluster-api-rust/issues/251)) ([04df745](https://github.com/camunda/orchestration-cluster-api-rust/commit/04df74501a5eb4c6ef198e8d187c9dc404915e3a)), closes [#250](https://github.com/camunda/orchestration-cluster-api-rust/issues/250)

# [11.0.0-alpha.13](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.12...v11.0.0-alpha.13) (2026-11-30)


### Features

* add example coverage for getVariableHistoryItem ([#238](https://github.com/camunda/orchestration-cluster-api-rust/issues/238)) ([a155ae9](https://github.com/camunda/orchestration-cluster-api-rust/commit/a155ae966accb978ca8c79c4e2b5c1eebd7b045f))

# [11.0.0-alpha.12](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.11...v11.0.0-alpha.12) (2026-11-30)


### Bug Fixes

* **worker:** key handler command tracking by lease token and record pre-dispatch failures as not sent ([#234](https://github.com/camunda/orchestration-cluster-api-rust/issues/234)) ([8d95770](https://github.com/camunda/orchestration-cluster-api-rust/commit/8d9577063ef688a16bea72aa888518dc12e18c87)), closes [#232](https://github.com/camunda/orchestration-cluster-api-rust/issues/232)

# [11.0.0-alpha.11](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.10...v11.0.0-alpha.11) (2026-11-30)


### Bug Fixes

* **worker:** skip the automatic job command when the handler sent a terminal one ([#231](https://github.com/camunda/orchestration-cluster-api-rust/issues/231)) ([55e657e](https://github.com/camunda/orchestration-cluster-api-rust/commit/55e657e5a53235ae3bfd96447ff92972593dfadf)), closes [#228](https://github.com/camunda/orchestration-cluster-api-rust/issues/228)

# [11.0.0-alpha.10](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.9...v11.0.0-alpha.10) (2026-11-29)


### Features

* retry job commands by lease-token fencing ([#222](https://github.com/camunda/orchestration-cluster-api-rust/issues/222)) ([9ed4e67](https://github.com/camunda/orchestration-cluster-api-rust/commit/9ed4e671cc89c5b6ff11b21589abaca4e5b9ddcb)), closes [#221](https://github.com/camunda/orchestration-cluster-api-rust/issues/221)

# [11.0.0-alpha.9](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.8...v11.0.0-alpha.9) (2026-11-28)


### Bug Fixes

* retry job commands only when not applied (429/503) ([#219](https://github.com/camunda/orchestration-cluster-api-rust/issues/219)) ([9900e5f](https://github.com/camunda/orchestration-cluster-api-rust/commit/9900e5f72342f5055b8f7ee23fb540f4a21b81c0)), closes [#218](https://github.com/camunda/orchestration-cluster-api-rust/issues/218)

# [11.0.0-alpha.8](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.7...v11.0.0-alpha.8) (2026-11-25)


### Features

* add example coverage for createProbe, activateProbes, answerProbe ([#215](https://github.com/camunda/orchestration-cluster-api-rust/issues/215)) ([bc88f9e](https://github.com/camunda/orchestration-cluster-api-rust/commit/bc88f9e695bb628066a5dcbc0ac356f42758e22e)), closes [#214](https://github.com/camunda/orchestration-cluster-api-rust/issues/214)

# [11.0.0-alpha.7](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.6...v11.0.0-alpha.7) (2026-11-24)


### Bug Fixes

* **worker:** wait for an activation threshold of free credits before polling ([#213](https://github.com/camunda/orchestration-cluster-api-rust/issues/213)) ([40008cb](https://github.com/camunda/orchestration-cluster-api-rust/commit/40008cb6147ff81fceabdde91828a9a1da1ccda1)), closes [#212](https://github.com/camunda/orchestration-cluster-api-rust/issues/212)

# [11.0.0-alpha.6](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.5...v11.0.0-alpha.6) (2026-11-24)


### Features

* add example coverage for searchVariableHistory ([#211](https://github.com/camunda/orchestration-cluster-api-rust/issues/211)) ([7257a50](https://github.com/camunda/orchestration-cluster-api-rust/commit/7257a501b5ab7b464735d1d052b1f659706f3ba6))

# [11.0.0-alpha.5](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.4...v11.0.0-alpha.5) (2026-11-23)


### Bug Fixes

* **backpressure:** recover BALANCED gate under a steady trickle of 503s ([#204](https://github.com/camunda/orchestration-cluster-api-rust/issues/204)) ([8f97c1d](https://github.com/camunda/orchestration-cluster-api-rust/commit/8f97c1d13317d8a3fdee3a4a977d8a8447f4893d)), closes [#203](https://github.com/camunda/orchestration-cluster-api-rust/issues/203) [#203](https://github.com/camunda/orchestration-cluster-api-rust/issues/203) [quiet-and-hi#ratio](https://github.com/quiet-and-hi/issues/ratio)

# [11.0.0-alpha.4](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.3...v11.0.0-alpha.4) (2026-11-22)


### Bug Fixes

* **worker:** keep polling with back-off after a failed job activation ([#201](https://github.com/camunda/orchestration-cluster-api-rust/issues/201)) ([1a3fcd2](https://github.com/camunda/orchestration-cluster-api-rust/commit/1a3fcd26d933cd82707ef4eabfa7fa983939eccc)), closes [#200](https://github.com/camunda/orchestration-cluster-api-rust/issues/200)

# [11.0.0-alpha.3](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.2...v11.0.0-alpha.3) (2026-11-21)


### Bug Fixes

* inject default tenant on suspend/resumeProcessDefinitions by id ([#189](https://github.com/camunda/orchestration-cluster-api-rust/issues/189)) ([ee6fb30](https://github.com/camunda/orchestration-cluster-api-rust/commit/ee6fb309fe6e170632274520a0dd0fa9ddcb2b37)), closes [#188](https://github.com/camunda/orchestration-cluster-api-rust/issues/188)

# [11.0.0-alpha.2](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.1...v11.0.0-alpha.2) (2026-11-20)


### Continuous Integration

* count only spec-form BREAKING CHANGE notes as breaking in releases ([#186](https://github.com/camunda/orchestration-cluster-api-rust/issues/186)) ([3265c22](https://github.com/camunda/orchestration-cluster-api-rust/commit/3265c22453e811cb44ed64b7f654fc395a2b7295)), closes [#184](https://github.com/camunda/orchestration-cluster-api-rust/issues/184)


### BREAKING CHANGES

* , upper case, with the colon.

A dry run on stable/10 now computes 10.0.1.

# [11.0.0-alpha.1](https://github.com/camunda/orchestration-cluster-api-rust/compare/v11.0.0-alpha.0...v11.0.0-alpha.1) (2026-11-20)


### Bug Fixes

* **deps:** update rust crate tokio to v1.53.3 [security] ([#95](https://github.com/camunda/orchestration-cluster-api-rust/issues/95)) ([2c14af9](https://github.com/camunda/orchestration-cluster-api-rust/commit/2c14af938709b663babd8aaf2a28aafa8293fa75))
* **gen:** regenerate for nullable legacy result fields and batch filter docs ([#67](https://github.com/camunda/orchestration-cluster-api-rust/issues/67)) ([0d55572](https://github.com/camunda/orchestration-cluster-api-rust/commit/0d555725b026fbe9d637bbc7940b0b8304eabced))
* handle ProcessInstanceCreationInstructionByVersionTag; regenerate client for spec main ([#75](https://github.com/camunda/orchestration-cluster-api-rust/issues/75)) ([864b666](https://github.com/camunda/orchestration-cluster-api-rust/commit/864b666a210467cf141bcabc1cf8b188afd0a729)), closes [#71](https://github.com/camunda/orchestration-cluster-api-rust/issues/71) [#71](https://github.com/camunda/orchestration-cluster-api-rust/issues/71)
* redact credentials from config and token debug output ([#140](https://github.com/camunda/orchestration-cluster-api-rust/issues/140)) ([3e97f2b](https://github.com/camunda/orchestration-cluster-api-rust/commit/3e97f2bddace7b6492dc919cfed0c7200dd7f4a9)), closes [hi#severity](https://github.com/hi/issues/severity)
* send cluster-admin operations to the server root, not under /v2 ([#78](https://github.com/camunda/orchestration-cluster-api-rust/issues/78)) ([88910db](https://github.com/camunda/orchestration-cluster-api-rust/commit/88910db1c12b7ac96dcbc12e4796007abc997fb6)), closes [#72](https://github.com/camunda/orchestration-cluster-api-rust/issues/72) [#76](https://github.com/camunda/orchestration-cluster-api-rust/issues/76)
* send truncateValues on search_variables and inject the default tenant into generated operations ([#77](https://github.com/camunda/orchestration-cluster-api-rust/issues/77)) ([bada1d4](https://github.com/camunda/orchestration-cluster-api-rust/commit/bada1d468e796ff84fb64e0f2c806975f3bdf98e)), closes [#74](https://github.com/camunda/orchestration-cluster-api-rust/issues/74)
* serialize date-time query params as RFC 3339 ([#76](https://github.com/camunda/orchestration-cluster-api-rust/issues/76)) ([3b74e4f](https://github.com/camunda/orchestration-cluster-api-rust/commit/3b74e4f6748e07012e2e5fa38e4d90fd2f716cd0)), closes [#73](https://github.com/camunda/orchestration-cluster-api-rust/issues/73)
* stop echoing the token-endpoint response body into auth errors ([#139](https://github.com/camunda/orchestration-cluster-api-rust/issues/139)) ([b4b2ab5](https://github.com/camunda/orchestration-cluster-api-rust/commit/b4b2ab50abf9902f5e0c77aca85673367c2d2e94))
* write the oauth token cache owner-only ([#142](https://github.com/camunda/orchestration-cluster-api-rust/issues/142)) ([dce90dc](https://github.com/camunda/orchestration-cluster-api-rust/commit/dce90dc36e3a472129abae64bc0d78eaacfa22ec)), closes [#138](https://github.com/camunda/orchestration-cluster-api-rust/issues/138)


### Continuous Integration

* cut releases with sdk-infra's shared semantic-release config ([#184](https://github.com/camunda/orchestration-cluster-api-rust/issues/184)) ([300ca6a](https://github.com/camunda/orchestration-cluster-api-rust/commit/300ca6a3b5176b7c0af74a8c3590002b937101b5)), closes [#180](https://github.com/camunda/orchestration-cluster-api-rust/issues/180)


### Features

* add example coverage for getClock ([#69](https://github.com/camunda/orchestration-cluster-api-rust/issues/69)) ([9db5a39](https://github.com/camunda/orchestration-cluster-api-rust/commit/9db5a39c12b174505a511e414e1b37b7cc6126a9))
* send job results from job workers ([#122](https://github.com/camunda/orchestration-cluster-api-rust/issues/122)) ([7b93645](https://github.com/camunda/orchestration-cluster-api-rust/commit/7b93645c11427741419c1d3d648631ceda38bbda))
* send the default tenant on tenant-scoped commands ([#160](https://github.com/camunda/orchestration-cluster-api-rust/issues/160)) ([a5e4d5b](https://github.com/camunda/orchestration-cluster-api-rust/commit/a5e4d5b5121c87d73965ec017d2e932c52ce7935)), closes [#159](https://github.com/camunda/orchestration-cluster-api-rust/issues/159)
* support clearing user task due and follow-up dates ([#125](https://github.com/camunda/orchestration-cluster-api-rust/issues/125)) ([80e6609](https://github.com/camunda/orchestration-cluster-api-rust/commit/80e660938b530c45eb4fccfd5299c9b0cc9fead7)), closes [camunda/camunda#68710](https://github.com/camunda/camunda/issues/68710)
* support lookupUserTask and typed expression tenantId ([#119](https://github.com/camunda/orchestration-cluster-api-rust/issues/119)) ([fa41e02](https://github.com/camunda/orchestration-cluster-api-rust/commit/fa41e0288182c72bb8b53fdc9a7fa9f11aef780d)), closes [camunda/camunda#67949](https://github.com/camunda/camunda/issues/67949)


### BREAKING CHANGES

* on stable/N stops the release instead of bumping the major.
