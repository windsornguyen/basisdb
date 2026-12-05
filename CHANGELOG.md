# Changelog

All notable changes to BasisDB will be documented in this file (or folder, in the future).

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0-alpha.5](https://github.com/dedalus-labs/basisdb/compare/v0.1.0-alpha.4...v0.1.0-alpha.5) (2026-12-05)


### Features

* **go:** support configured HTTP clients ([#131](https://github.com/dedalus-labs/basisdb/issues/131)) ([aa82197](https://github.com/dedalus-labs/basisdb/commit/aa821978323e1e394fdc1d4338119c0b9e97405f))
* **mvcc:** compare nested fields in transactions ([#119](https://github.com/dedalus-labs/basisdb/issues/119)) ([6b9118e](https://github.com/dedalus-labs/basisdb/commit/6b9118ee72028cce76d441889aa4fff3f989cfa9))
* **mvcc:** compute guarded JSON scalar updates ([#155](https://github.com/dedalus-labs/basisdb/issues/155)) ([039c9c3](https://github.com/dedalus-labs/basisdb/commit/039c9c3dd7d30f2330b50c079e874cb30acf7726))
* **mvcc:** resolve transaction keys before writing ([#144](https://github.com/dedalus-labs/basisdb/issues/144)) ([591c8a2](https://github.com/dedalus-labs/basisdb/commit/591c8a2af90c12468c6263c6e6108b9b354969f4))
* **node:** accept counter-derived keys in transactions ([#146](https://github.com/dedalus-labs/basisdb/issues/146)) ([83d8c74](https://github.com/dedalus-labs/basisdb/commit/83d8c74567a271a541c8a0044a46a791b81f539e))
* **node:** accept guarded JSON update transactions ([#157](https://github.com/dedalus-labs/basisdb/issues/157)) ([0554a6b](https://github.com/dedalus-labs/basisdb/commit/0554a6b15f27e4cd9654e462c8b5ba48d1fb96df))
* **node:** apply replicated commands to sorted runs ([#98](https://github.com/dedalus-labs/basisdb/issues/98)) ([3607c17](https://github.com/dedalus-labs/basisdb/commit/3607c17c6775488bdef4b9f8bed4f9f3f4638303))
* **node:** authenticate and encrypt peer and client connections ([#133](https://github.com/dedalus-labs/basisdb/issues/133)) ([73092b1](https://github.com/dedalus-labs/basisdb/commit/73092b14892b90c338c0c129d51ff9897d552139))
* **node:** collect shared runs behind protected snapshots ([#114](https://github.com/dedalus-labs/basisdb/issues/114)) ([a67ba5d](https://github.com/dedalus-labs/basisdb/commit/a67ba5d2c9e23347b34d4478cf6faf77c575825b))
* **node:** configure mutual TLS identities and trust bundles ([#134](https://github.com/dedalus-labs/basisdb/issues/134)) ([3691663](https://github.com/dedalus-labs/basisdb/commit/3691663f2af6f312eda25284016a4703b60672d3))
* **node:** encode sorted-run snapshot references ([#99](https://github.com/dedalus-labs/basisdb/issues/99)) ([56281c8](https://github.com/dedalus-labs/basisdb/commit/56281c820f93f89050a726c20f18d7134e693980))
* **node:** recover sorted runs and replay the WAL ([#100](https://github.com/dedalus-labs/basisdb/issues/100)) ([fa3047d](https://github.com/dedalus-labs/basisdb/commit/fa3047dd006504864baf9f3a08a57c51d99785e8))
* **node:** route reads through the sorted-run store ([#97](https://github.com/dedalus-labs/basisdb/issues/97)) ([5b27294](https://github.com/dedalus-labs/basisdb/commit/5b2729422c0d3807a97457ae8483abf6b3d0720b))
* **node:** schedule expiration for time-ordered prefixes ([#112](https://github.com/dedalus-labs/basisdb/issues/112)) ([8f862aa](https://github.com/dedalus-labs/basisdb/commit/8f862aa42d81e206a7bd259a278d13fd14ca9bcd))
* **node:** serve typed transaction values ([#125](https://github.com/dedalus-labs/basisdb/issues/125)) ([63e52bb](https://github.com/dedalus-labs/basisdb/commit/63e52bbabd7cc294ddc909362ec20af9de02993f))
* **proto:** add numeric and byte typed values ([#122](https://github.com/dedalus-labs/basisdb/issues/122)) ([01899a2](https://github.com/dedalus-labs/basisdb/commit/01899a202b6c8ab9ce9a719a43a0437264914d57))
* **proto:** add typed lists and maps ([#123](https://github.com/dedalus-labs/basisdb/issues/123)) ([0c736b2](https://github.com/dedalus-labs/basisdb/commit/0c736b2731e525e116776c5c012b83e9c93853ea))
* **proto:** define checked counters and transaction key references ([#143](https://github.com/dedalus-labs/basisdb/issues/143)) ([3a63c58](https://github.com/dedalus-labs/basisdb/commit/3a63c58b7ddbcf13b8a84878061f6a64aed5e9aa))
* **proto:** define document path segments ([#120](https://github.com/dedalus-labs/basisdb/issues/120)) ([49f4fe7](https://github.com/dedalus-labs/basisdb/commit/49f4fe79936ec21fdd30841ba8611cf874056ba4))
* **proto:** define guarded JSON updates ([#152](https://github.com/dedalus-labs/basisdb/issues/152)) ([438e192](https://github.com/dedalus-labs/basisdb/commit/438e1921601649da0515c69aa453d50b0571350d))
* **proto:** define null and boolean typed values ([#121](https://github.com/dedalus-labs/basisdb/issues/121)) ([5d46ed7](https://github.com/dedalus-labs/basisdb/commit/5d46ed7c3dd455d0cc092ac6bffacb905b03d5d0))
* **proto:** define scalar JSON guard checks ([#151](https://github.com/dedalus-labs/basisdb/issues/151)) ([a3380a1](https://github.com/dedalus-labs/basisdb/commit/a3380a19c112922abc47ffcf5f6e2cb90d0cb379))
* **proto:** define transaction value patches ([#153](https://github.com/dedalus-labs/basisdb/issues/153)) ([13a301a](https://github.com/dedalus-labs/basisdb/commit/13a301a9dd088d249fff5e21053fd95388a1f8c5))
* **proto:** expose JSON update request fields ([#154](https://github.com/dedalus-labs/basisdb/issues/154)) ([cee619e](https://github.com/dedalus-labs/basisdb/commit/cee619e68b921f738c105b65ac6bc5bdd9eaef09))
* **proto:** expose typed transaction fields ([#124](https://github.com/dedalus-labs/basisdb/issues/124)) ([7822f6e](https://github.com/dedalus-labs/basisdb/commit/7822f6e4a6c438c0635a2bc9b7547cd74628353c))
* **sql:** measure conformance on the sqllogictest corpus ([#90](https://github.com/dedalus-labs/basisdb/issues/90)) ([0a32104](https://github.com/dedalus-labs/basisdb/commit/0a321047116940eecf65b5b7effcaa89bac82566))
* **sql:** run typed SQL tables on the KV store ([#88](https://github.com/dedalus-labs/basisdb/issues/88)) ([c54c53d](https://github.com/dedalus-labs/basisdb/commit/c54c53d55cbeccc59e67916b931eabb87adb5b22))
* **sql:** store rows and descriptions as typed maps ([#158](https://github.com/dedalus-labs/basisdb/issues/158)) ([0758bf9](https://github.com/dedalus-labs/basisdb/commit/0758bf959173a82e6b84605675becba0ee044cae))
* **storage:** apply range tombstones without scanning values ([#111](https://github.com/dedalus-labs/basisdb/issues/111)) ([7269c3e](https://github.com/dedalus-labs/basisdb/commit/7269c3ea9a73432ec4b80236ae5081824ae029ba))
* **storage:** commit checkpoint state with sorted runs ([#93](https://github.com/dedalus-labs/basisdb/issues/93)) ([94b971c](https://github.com/dedalus-labs/basisdb/commit/94b971c02335e72b4a485b92da469c7cc2518bb8))
* **storage:** publish and restore shared run checkpoints ([#95](https://github.com/dedalus-labs/basisdb/issues/95)) ([f786ccc](https://github.com/dedalus-labs/basisdb/commit/f786ccc58bab3a1288035cfb40efadca91ef8d95))
* **storage:** resolve JSON updates before committing writes ([#156](https://github.com/dedalus-labs/basisdb/issues/156)) ([208c8a6](https://github.com/dedalus-labs/basisdb/commit/208c8a66dc80c89ac78fddaad37c680bc9283e60))
* **storage:** split flush into freeze, write and install ([#92](https://github.com/dedalus-labs/basisdb/issues/92)) ([a84250a](https://github.com/dedalus-labs/basisdb/commit/a84250a8d8bd0916ab653ee9ce86ffbfc6ee3021))


### Bug Fixes

* **ci:** require a test to name the whole property ([#207](https://github.com/dedalus-labs/basisdb/issues/207)) ([d2a3cfc](https://github.com/dedalus-labs/basisdb/commit/d2a3cfc94178fedcbe44d9f3acdef569d3697c40))
* **docs:** bound local-mode closes for admitted transactions and Status ([#253](https://github.com/dedalus-labs/basisdb/issues/253)) ([ed3e0ed](https://github.com/dedalus-labs/basisdb/commit/ed3e0ed12f008f45144a69ee77ecdf3452c9b96c))
* **mvcc:** compare floats against floats as numbers ([#150](https://github.com/dedalus-labs/basisdb/issues/150)) ([fa2d56f](https://github.com/dedalus-labs/basisdb/commit/fa2d56f4874faa80415f3265693c497a84e646f8))
* **mvcc:** compare numeric fields by value ([#104](https://github.com/dedalus-labs/basisdb/issues/104)) ([5939709](https://github.com/dedalus-labs/basisdb/commit/5939709bbabd3d592f16f0e48b56e38f3a59dbdc))
* **node:** admit deletes when ranges are over capacity ([9b4ebdd](https://github.com/dedalus-labs/basisdb/commit/9b4ebdd88b260d03b1a515ffff1fd9414b18fcb0))
* **node:** admit deletes when ranges are over capacity ([97c2827](https://github.com/dedalus-labs/basisdb/commit/97c282791a86b6f9ca43856752961d3078a30993))
* **node:** keep a catch-up tail of the log after each snapshot ([#128](https://github.com/dedalus-labs/basisdb/issues/128)) ([dbfad31](https://github.com/dedalus-labs/basisdb/commit/dbfad31bbdeb1dd96d629953b51733b4891bdb5d))
* **node:** refuse field compares in SQL transactions ([#118](https://github.com/dedalus-labs/basisdb/issues/118)) ([e0731c7](https://github.com/dedalus-labs/basisdb/commit/e0731c7ef22b0e441f4f0e2193635828cc14a823))
* **node:** refuse with unavailable once a disk error stops a range ([#250](https://github.com/dedalus-labs/basisdb/issues/250)) ([1e37ac0](https://github.com/dedalus-labs/basisdb/commit/1e37ac0869000c51406ae7d2d1b2bc031104155e))
* **tests:** bound membership recovery reads ([#130](https://github.com/dedalus-labs/basisdb/issues/130)) ([d6b042a](https://github.com/dedalus-labs/basisdb/commit/d6b042a39d4eb5a20b0e6b924e809ce514ff6748))
* **tests:** give Jepsen append warm-up a separate phase ([#159](https://github.com/dedalus-labs/basisdb/issues/159)) ([c5d9274](https://github.com/dedalus-labs/basisdb/commit/c5d92742d277a244975f0d1a8d4ae02c628b474b))
* **tests:** route Jepsen calls to the owning range leader ([#139](https://github.com/dedalus-labs/basisdb/issues/139)) ([6751b47](https://github.com/dedalus-labs/basisdb/commit/6751b47f1ad5eabfa571a6016b78adb8b426306a))
* **tests:** watch from the acknowledged liveness revision ([#101](https://github.com/dedalus-labs/basisdb/issues/101)) ([534f10f](https://github.com/dedalus-labs/basisdb/commit/534f10fc21ba9b408a1b2fc4afcc39f229e2b11c))


### Performance

* **columnar:** copy raw integers in fixed-width chunks ([#109](https://github.com/dedalus-labs/basisdb/issues/109)) ([33b4265](https://github.com/dedalus-labs/basisdb/commit/33b4265e67b3ecab3c2b108d6e6a5f8eeeb72ab8))
* **columnar:** decode hot integer buffers without zstd ([#107](https://github.com/dedalus-labs/basisdb/issues/107)) ([1a07355](https://github.com/dedalus-labs/basisdb/commit/1a073554528582b19e877db9c11fbabfa80df12f))

## [0.1.0-alpha.4](https://github.com/dedalus-labs/basisdb/compare/v0.1.0-alpha.3...v0.1.0-alpha.4) (2026-12-01)


### Performance

* **node:** run each range on one Ready loop ([#76](https://github.com/dedalus-labs/basisdb/issues/76)) ([191c8f9](https://github.com/dedalus-labs/basisdb/commit/191c8f98c151c0812b1d4e4de91cda47fb9133c2))
* **node:** take compaction off the paths writes wait on ([#80](https://github.com/dedalus-labs/basisdb/issues/80)) ([f309f04](https://github.com/dedalus-labs/basisdb/commit/f309f043eeeecb0627c6b6830537691c38230391))

## [0.1.0-alpha.3](https://github.com/dedalus-labs/basisdb/compare/v0.1.0-alpha.2...v0.1.0-alpha.3) (2026-11-30)


### Features

* **node:** add atomic mutations to transactions ([#33](https://github.com/dedalus-labs/basisdb/issues/33)) ([1e3ade1](https://github.com/dedalus-labs/basisdb/commit/1e3ade197ad4023722eab2f3774047fbaa2288a9))
* **storage:** add the sorted-run engine ([#58](https://github.com/dedalus-labs/basisdb/issues/58)) ([e2021d8](https://github.com/dedalus-labs/basisdb/commit/e2021d822fd014154c146c570a818d55f423a86c))


### Bug Fixes

* **node:** answer peers at the address their messages advertise ([#39](https://github.com/dedalus-labs/basisdb/issues/39)) ([ed8ecf6](https://github.com/dedalus-labs/basisdb/commit/ed8ecf617fdf0509dc6883230c093ff8b79ca2f3))
* **node:** hold no async lock across an await ([872e85f](https://github.com/dedalus-labs/basisdb/commit/872e85fa1ce6b3f71e06679e2a087e53d3cca3b5))
* **node:** hold no async lock across an await ([#68](https://github.com/dedalus-labs/basisdb/issues/68)) ([872e85f](https://github.com/dedalus-labs/basisdb/commit/872e85fa1ce6b3f71e06679e2a087e53d3cca3b5))
* **node:** keep descriptors for storage under a client flood ([#36](https://github.com/dedalus-labs/basisdb/issues/36)) ([8e2719d](https://github.com/dedalus-labs/basisdb/commit/8e2719d8a9cbdd85aeb68be61456c046531d7446))
* **node:** write a compacted WAL in records that fit a segment ([#50](https://github.com/dedalus-labs/basisdb/issues/50)) ([4699b69](https://github.com/dedalus-labs/basisdb/commit/4699b69c2ed2b2bf8573aca42f329a62d854f5f8))
* **storage:** cut a sealed WAL segment to its records ([#74](https://github.com/dedalus-labs/basisdb/issues/74)) ([1bb3bce](https://github.com/dedalus-labs/basisdb/commit/1bb3bced3e0bc9f0d2ae98c88510fb005544ba83))
* **storage:** refuse a WAL whose synced records are damaged ([868d308](https://github.com/dedalus-labs/basisdb/commit/868d3081ff4ea9faff9e7d47fdde3192af2782cc))
* **storage:** refuse a WAL whose synced records are damaged ([#65](https://github.com/dedalus-labs/basisdb/issues/65)) ([868d308](https://github.com/dedalus-labs/basisdb/commit/868d3081ff4ea9faff9e7d47fdde3192af2782cc))


### Performance

* **columnar:** compare one dictionary key without a loop per row ([#48](https://github.com/dedalus-labs/basisdb/issues/48)) ([4d402d4](https://github.com/dedalus-labs/basisdb/commit/4d402d46ede5dcadce301beda8570db5bffed2c5))
* **columnar:** decode each record batch on the thread that aggregates it ([#43](https://github.com/dedalus-labs/basisdb/issues/43)) ([5ee3bad](https://github.com/dedalus-labs/basisdb/commit/5ee3badcb103cfcd1311dd1edfa2ddf17fd65aa8))
* **columnar:** dictionary-encode strings when the dictionary is smaller ([#45](https://github.com/dedalus-labs/basisdb/issues/45)) ([53e56d0](https://github.com/dedalus-labs/basisdb/commit/53e56d0a5d4c66c3c49ae2015da5c59521432cc2))
* **columnar:** move partitioned states without a vector per group ([#46](https://github.com/dedalus-labs/basisdb/issues/46)) ([c7d3dd8](https://github.com/dedalus-labs/basisdb/commit/c7d3dd837428e522b9ecb8f32e50735a0deceadc))
* **columnar:** select the top K within each merge partition ([#41](https://github.com/dedalus-labs/basisdb/issues/41)) ([18096a5](https://github.com/dedalus-labs/basisdb/commit/18096a503298c7bd3299ef63c1668b88ad14d3d9))
* **columnar:** skip batches that cannot reach a min or max top K ([#47](https://github.com/dedalus-labs/basisdb/issues/47)) ([b718ed6](https://github.com/dedalus-labs/basisdb/commit/b718ed60b5043c69cf6d035059bc94e558669aca))
* **columnar:** write segments as record batches of one morsel ([#42](https://github.com/dedalus-labs/basisdb/issues/42)) ([ee2b474](https://github.com/dedalus-labs/basisdb/commit/ee2b474650d63e0eed9cdac00c20f694c23a0b96))
* **mvcc:** check a branch's writes in linear time ([#55](https://github.com/dedalus-labs/basisdb/issues/55)) ([fc68cf2](https://github.com/dedalus-labs/basisdb/commit/fc68cf270efac480e7ca3f5074062bc39688a76e))
* **mvcc:** skip building events when no watcher reads them ([#62](https://github.com/dedalus-labs/basisdb/issues/62)) ([ea5341b](https://github.com/dedalus-labs/basisdb/commit/ea5341b3b9263c152c2ff13f06744cf73a6a9cb7))
* **node:** encode snapshot versions into a buffer before writing them ([#69](https://github.com/dedalus-labs/basisdb/issues/69)) ([087f496](https://github.com/dedalus-labs/basisdb/commit/087f496696e5601af4d7f3450d25d5079ec207dc))
* **node:** store log entries, WAL records and snapshots in binary ([#59](https://github.com/dedalus-labs/basisdb/issues/59)) ([e761501](https://github.com/dedalus-labs/basisdb/commit/e7615011ba67f82f9e68c07e2d4fdeac780ee224))
* **node:** sync every queued WAL record with one fsync ([#30](https://github.com/dedalus-labs/basisdb/issues/30)) ([887acfc](https://github.com/dedalus-labs/basisdb/commit/887acfc53a4f42c1f7b11ed5fca74fdec21008bd))
* **node:** write snapshots while later entries apply ([#51](https://github.com/dedalus-labs/basisdb/issues/51)) ([7ce0c80](https://github.com/dedalus-labs/basisdb/commit/7ce0c80dc46c3cdc26e91106ae7fe4d1ebc0ed9e))
* **storage:** preallocate WAL segments with zeros ([#53](https://github.com/dedalus-labs/basisdb/issues/53)) ([c12cc62](https://github.com/dedalus-labs/basisdb/commit/c12cc62c4bb50a2e0c962db969cc8242fbe558b1))
* **storage:** sync WAL segments with fdatasync ([#54](https://github.com/dedalus-labs/basisdb/issues/54)) ([80edd22](https://github.com/dedalus-labs/basisdb/commit/80edd222d968b844c2b59de269d111c3a419d5f2))

## [0.1.0-alpha.2](https://github.com/dedalus-labs/basisdb/compare/v0.1.0-alpha.1...v0.1.0-alpha.2) (2026-11-30)


### Features

* **go:** add a Go client that routes each call to its range's leader ([381d9e3](https://github.com/dedalus-labs/basisdb/commit/381d9e316f196880d106789f98c73f2e2ef14f23))
* **node:** bind a listen address apart from the advertised host ([08945aa](https://github.com/dedalus-labs/basisdb/commit/08945aa3d7b0294f590e2556089302a3c8968228))
* **node:** run rollback durability across every range ([8f6661e](https://github.com/dedalus-labs/basisdb/commit/8f6661edb7651f163022fe815f757994c5c4c50a))
* **node:** serve each range of the keyspace as its own Raft group ([0375856](https://github.com/dedalus-labs/basisdb/commit/0375856641a8ddd06ddb636c8236c0b29e4226ee))
* **node:** serve readiness and Prometheus metrics ([39249c1](https://github.com/dedalus-labs/basisdb/commit/39249c18078ab13f81218fd23dee9c654317a56d))
* **node:** write a new cluster's configs with bdb init ([25aaa81](https://github.com/dedalus-labs/basisdb/commit/25aaa810740f715deb43035a77a0cfd67dcdf619))


### Bug Fixes

* **node:** exit on SIGTERM instead of waiting on the log writer ([a177046](https://github.com/dedalus-labs/basisdb/commit/a177046eba433fc3a46c86572d46b6a06348c677))
* **node:** send heartbeats on a path that never waits behind appends ([0edea30](https://github.com/dedalus-labs/basisdb/commit/0edea30ff8e96aff92d3fd6751073095788be9c4))


### Performance

* **node:** write the log and apply outside the machine lock ([9b6574e](https://github.com/dedalus-labs/basisdb/commit/9b6574ec5c85a8d0ec1707482fb68719ca01c37f))

## [0.1.0-alpha.1](https://github.com/dedalus-labs/basisdb/compare/v0.0.1...v0.1.0-alpha.1) (2026-11-29)


### ⚠ BREAKING CHANGES

* **core:** rename cloud9 to basisdb

### Features

* **columnar:** define the columnar plan and a reference interpreter ([8b544b4](https://github.com/dedalus-labs/basisdb/commit/8b544b4fcd056754e77d24e54f2796b47323f859))
* **columnar:** execute plans over segments in parallel ([b5e4ba1](https://github.com/dedalus-labs/basisdb/commit/b5e4ba12ab176eaef9b314c6138aeca57a68384c))
* **columnar:** select rows without aggregation ([adea48e](https://github.com/dedalus-labs/basisdb/commit/adea48e7656d82a01a787dcd528b2f7c18ea6157))
* **columnar:** shred NDJSON into typed column segments ([150f6aa](https://github.com/dedalus-labs/basisdb/commit/150f6aaf99479713137283caa50f60ddafb9c73f))
* **consensus:** choose joint consensus for multi-voter changes ([ee092f6](https://github.com/dedalus-labs/basisdb/commit/ee092f66a87dc692509dc67cd3bdf9c7d87567ab))
* **consensus:** compact the log and install snapshots ([86850d5](https://github.com/dedalus-labs/basisdb/commit/86850d5cc33575295a4f8bf2f1f7a3dd1f0afa79))
* **consensus:** guard membership changes, check quorum, commit a no-op per term ([a933d29](https://github.com/dedalus-labs/basisdb/commit/a933d2992be0fa27dc4e9afa84e16ef9da949e1a))
* **consensus:** heartbeat followers that are receiving a snapshot ([73abd66](https://github.com/dedalus-labs/basisdb/commit/73abd66315c1b281437f93d3c75a75e2da4157a2))
* **consensus:** serve lease reads under bounded clock drift ([3baf5b3](https://github.com/dedalus-labs/basisdb/commit/3baf5b36d87a29c94423b5e7cda252ffc800c609))
* **consensus:** track replication progress per follower ([e685a7b](https://github.com/dedalus-labs/basisdb/commit/e685a7bad1883faf6640c5a37028aaa6a8bedb12))
* **consensus:** transfer leadership with a pending target ([c36b8f9](https://github.com/dedalus-labs/basisdb/commit/c36b8f9cf3cfff4036783fe6741dd39ca01efb8a))
* **core:** add the typescript developer console ([6ff8e94](https://github.com/dedalus-labs/basisdb/commit/6ff8e94693589a23da42df139aeacf6eeea20196))
* introduce core and consensus crates ([0de164c](https://github.com/dedalus-labs/basisdb/commit/0de164c299a2cb41cdce846ee56c54bec4955d6a))
* **mvcc:** add the value tree ([7e3e32e](https://github.com/dedalus-labs/basisdb/commit/7e3e32ef6a7d9018e483f63b6555fe78c123af4c))
* **mvcc:** export and import a store snapshot ([708db51](https://github.com/dedalus-labs/basisdb/commit/708db51c3ca77e3937bcb1746ff16f05c2a1518e))
* **mvcc:** order versions in one concurrent keyspace ([01b58b3](https://github.com/dedalus-labs/basisdb/commit/01b58b347db13d6286388b536bf835f78d3e3b1b))
* **mvcc:** report the events a transaction writes ([bfa2ac7](https://github.com/dedalus-labs/basisdb/commit/bfa2ac79bb439b906737737eb0c866febc304c2e))
* **mvcc:** store versioned values with snapshot reads ([574e6d2](https://github.com/dedalus-labs/basisdb/commit/574e6d2c098c0db82e7aa4e56d51e54d0e2b9286))
* **node:** add durable replicated KV foundation ([9eb92df](https://github.com/dedalus-labs/basisdb/commit/9eb92dfc67bd04b4717d0db3cfca48bca564eb08))
* **node:** add paginated kv browsing ([b86aa91](https://github.com/dedalus-labs/basisdb/commit/b86aa91c76cd469a9734319e13be8a2e66fc3881))
* **node:** add replicated KV service ([b566635](https://github.com/dedalus-labs/basisdb/commit/b5666358c845a24a3f7a46ffa698a1634c4938c1))
* **node:** add servers at new addresses ([0630171](https://github.com/dedalus-labs/basisdb/commit/0630171fd2c5dbc817d417acf4c6b2a755225b48))
* **node:** answer SQL over tables on the Postgres wire ([7c41c4b](https://github.com/dedalus-labs/basisdb/commit/7c41c4b247837682da4e51ff7a053e07fd1b0b9e))
* **node:** choose index or lease reads in the configuration ([cc636d5](https://github.com/dedalus-labs/basisdb/commit/cc636d5a2706f891910ec6ca721d83788cd2cbe2))
* **node:** expire client sessions by log time ([833899e](https://github.com/dedalus-labs/basisdb/commit/833899ece1f7d5824c11a1241497064554b3b9e1))
* **node:** fence rolled-back machines with incarnations ([5eb9b9c](https://github.com/dedalus-labs/basisdb/commit/5eb9b9cf2984ba875e07705594bf0ba0af61d1e7))
* **node:** generate man pages and shell completions ([eb5ab00](https://github.com/dedalus-labs/basisdb/commit/eb5ab002699cf5fe0f07bb5dece6a5a0babfc6be))
* **node:** ingest NDJSON into tables without a schema ([bc1ca0b](https://github.com/dedalus-labs/basisdb/commit/bc1ca0b6e2744f646ad1b34a3b9c5df1f4068263))
* **node:** keep keys in the MVCC store ([42935e9](https://github.com/dedalus-labs/basisdb/commit/42935e96995df855202467254e8c3aedb9a5f848))
* **node:** log Raft snapshot sends and installs ([3c89edd](https://github.com/dedalus-labs/basisdb/commit/3c89edd82b605f2421a9f8063949dcfafc197db1))
* **node:** name the leader's client address when refusing a write ([c7591cf](https://github.com/dedalus-labs/basisdb/commit/c7591cf44f9e53dd07966e9a64f950ab3dd5db62))
* **node:** persist Raft state across log compaction ([5d24ab3](https://github.com/dedalus-labs/basisdb/commit/5d24ab3f206890dc68b96a6411e8af28aa7d4cef))
* **node:** recover a cluster from one node's state ([c375cbb](https://github.com/dedalus-labs/basisdb/commit/c375cbb98a204665ed3749073a525d7e2c2bccfa))
* **node:** replace a member that rejoins under a new incarnation ([4b27b57](https://github.com/dedalus-labs/basisdb/commit/4b27b575b1ef886545fdbdae0cef3a86f43611c8))
* **node:** require tokens on the client and admin APIs ([315649b](https://github.com/dedalus-labs/basisdb/commit/315649b86b6350bd09b5f6ec19e61e9c52139e14))
* **node:** serve Range, Txn, Watch and Compact ([d9f38e4](https://github.com/dedalus-labs/basisdb/commit/d9f38e4ef84637fabefd36313c384204c0d9bd01))
* **node:** serve reads by read index and expose membership changes ([39ee010](https://github.com/dedalus-labs/basisdb/commit/39ee0106413b5057da97bf7747ddbf7c25d98452))
* **node:** take, send and install snapshots ([79d7f3f](https://github.com/dedalus-labs/basisdb/commit/79d7f3fca31e3b7502730a76b6948499671b7551))
* **node:** tick by elapsed time ([2aedb65](https://github.com/dedalus-labs/basisdb/commit/2aedb65fd1e02bf0317fbb4b1df1ea94c8eefcd0))
* **node:** transfer leadership and replace members through the admin API ([9de4a90](https://github.com/dedalus-labs/basisdb/commit/9de4a90ec49f98663a19205d184be8d1248a20ed))
* **node:** write the leader log in parallel and batch proposals ([7767480](https://github.com/dedalus-labs/basisdb/commit/7767480398635c2107938b66677c7e63a879cf9e))
* **proto:** add versioned Range, Txn, Watch and Compact to KvService ([4ebaf80](https://github.com/dedalus-labs/basisdb/commit/4ebaf802a6dcb9aa1f82eee8959142214c6c66c5))
* **sql:** lower Postgres JSON queries to columnar plans ([d567c41](https://github.com/dedalus-labs/basisdb/commit/d567c41232104a0343dfbe2d43a5a619cff8065d))
* **sql:** lower SELECT with projection, order and limit ([07084d1](https://github.com/dedalus-labs/basisdb/commit/07084d1c9d6183b6f8c54a6be12335247512a1fc))
* **sql:** serve queries over the Postgres wire protocol ([b9fb09e](https://github.com/dedalus-labs/basisdb/commit/b9fb09e61906e8bc6785f76acfe72ed72a24713d))
* **storage:** add segmented write-ahead log ([b2200d0](https://github.com/dedalus-labs/basisdb/commit/b2200d05efa619c46cdbdba0e343143d81bd0b76))


### Bug Fixes

* **ci:** align dependency audit configuration ([1166945](https://github.com/dedalus-labs/basisdb/commit/11669458c3f57f1846260bc8f3072ab5c9fe1b44))
* **ci:** install protobuf compiler ([b7e3adf](https://github.com/dedalus-labs/basisdb/commit/b7e3adf1eac4a9a67e7b460e3d04d64cb81072c2))
* **ci:** reject false-green Jepsen recovery ([f4855fe](https://github.com/dedalus-labs/basisdb/commit/f4855fef117919f89a20cca6f8c4ea0a22582b02))
* **consensus:** acknowledge only the entries an append covers ([449e7c8](https://github.com/dedalus-labs/basisdb/commit/449e7c809512fe4c4256e94d3ae0f59fd0f3d45a))
* **consensus:** answer an append below the commit index with the commit ([9356013](https://github.com/dedalus-labs/basisdb/commit/9356013809744bd543083d201ee339977dd02803))
* **consensus:** answer the vote request a step-down was caused by ([fe67b1a](https://github.com/dedalus-labs/basisdb/commit/fe67b1a05142c8ae22f743b36a1bb8ff3e7ad9dc))
* **consensus:** bound uncommitted proposals ([4eae80f](https://github.com/dedalus-labs/basisdb/commit/4eae80f17eeec603a89a73efeb4d35f52d17e74f))
* **consensus:** confirm each read index with its own quorum round ([da8e5b9](https://github.com/dedalus-labs/basisdb/commit/da8e5b9b52801048ac60b63c83e2559caecfa2d2))
* **consensus:** fence lease reads after a leadership transfer ([0f32095](https://github.com/dedalus-labs/basisdb/commit/0f32095368bb7cf701833c9e7bc89e01ac44fecc))
* **consensus:** fence read indexes ([094b8bb](https://github.com/dedalus-labs/basisdb/commit/094b8bbc98e8a5b1d078d1aa7ea06cb6a2a3d656))
* **consensus:** grant votes without consulting the receiver's configuration ([07fe4f1](https://github.com/dedalus-labs/basisdb/commit/07fe4f19b433e48912ca69f92902b81908a6d595))
* **consensus:** handle a leader's message on the step down it causes ([79e1f85](https://github.com/dedalus-labs/basisdb/commit/79e1f85b0fcfaa762e5add3e9ed1d4d1f253bc7c))
* **consensus:** harden election transitions ([c64e06b](https://github.com/dedalus-labs/basisdb/commit/c64e06b2059cfda7394146b17fc0ca1903713bf4))
* **consensus:** ignore disruptive vote requests while a leader holds a quorum ([16f27c3](https://github.com/dedalus-labs/basisdb/commit/16f27c3d08b3b31521335736ae25b4edb12ba249))
* **consensus:** keep a restarted follower from voting inside a lease ([568ef2e](https://github.com/dedalus-labs/basisdb/commit/568ef2e50e324a5589d9fa643221cb3fc6a404ce))
* **consensus:** leave snapshot state only on a reported outcome ([befeff9](https://github.com/dedalus-labs/basisdb/commit/befeff943e0611f507a7f00c1d696b7106bda465))
* **consensus:** never lower a follower's commit index ([8d57bda](https://github.com/dedalus-labs/basisdb/commit/8d57bdaead5b4dbf8ab6a4677a6e102e481d03ef))
* **consensus:** repair snapshot compaction ([941e903](https://github.com/dedalus-labs/basisdb/commit/941e9039c57538eb829242c7644a68f0ecd6df80))
* **consensus:** send a snapshot to a follower whose window filled ([244b3fb](https://github.com/dedalus-labs/basisdb/commit/244b3fbcda397d9286af727eeffc35df11ce37e0))
* **deps:** update dependencies flagged by rustsec ([6a3318d](https://github.com/dedalus-labs/basisdb/commit/6a3318d24b7d617631ad2478c3f4373e38bc71fc))
* **node:** apply a retried ingest once through its client session ([9fbcfb0](https://github.com/dedalus-labs/basisdb/commit/9fbcfb083475cd7f4f0803431dcbae7220c3ec06))
* **node:** catch lagging watchers up from history instead of ending them ([8eb865e](https://github.com/dedalus-labs/basisdb/commit/8eb865e95bfc53d56e740159010fb85f896fe2fb))
* **node:** fail a deposed leader's proposals at once ([13f4160](https://github.com/dedalus-labs/basisdb/commit/13f4160a65f2ab71b47a2b5f41ef1a24c0369f01))
* **node:** harden replicated request handling ([49d76bc](https://github.com/dedalus-labs/basisdb/commit/49d76bc8d46aa5271bc871647e704eb4b4b454bf))
* **node:** harden runtime invariants ([8111779](https://github.com/dedalus-labs/basisdb/commit/811177956460ca7cdda91ddd50cb791bb4c5dc7a))
* **node:** persist Raft runtime state ([9773f47](https://github.com/dedalus-labs/basisdb/commit/9773f47ac6877c2fb2d5e47bbafb4ba0b47b5810))
* **node:** reject duplicate peer addresses ([047f7b1](https://github.com/dedalus-labs/basisdb/commit/047f7b1bf53d25c8647a9397ea52a3ac15ddd556))
* **node:** save Raft state without cloning the log ([eec89c9](https://github.com/dedalus-labs/basisdb/commit/eec89c9ab43fb52d8c21e4da87ba70bfbf5167f3))
* **node:** stream snapshots without a whole-transfer deadline ([2d0d1d1](https://github.com/dedalus-labs/basisdb/commit/2d0d1d18f8a8014664b61b63a25ba8d580615474))
* **node:** wait for a new leader's no-op before a read ([583b4da](https://github.com/dedalus-labs/basisdb/commit/583b4dabb99f6a1806696d23f1b7d64f3b98f3d8))
* **raft:** fence read indexes ([450619e](https://github.com/dedalus-labs/basisdb/commit/450619e1ca829596133debf95df579eaa4b72460))
* **raft:** harden election transitions ([0c0ed13](https://github.com/dedalus-labs/basisdb/commit/0c0ed13d5356121324badd96b3fe85fcae911fc1))
* **raft:** repair snapshot compaction ([484b1f2](https://github.com/dedalus-labs/basisdb/commit/484b1f270985b8acac7639292a97ed8a4a95163a))
* rename cloud9 consensus dependencies ([8e65f4e](https://github.com/dedalus-labs/basisdb/commit/8e65f4e945d37d3c626a95dafb334bcc10bac683))
* rename cloud9-consensus to cloud9-raft ([e51a298](https://github.com/dedalus-labs/basisdb/commit/e51a29859c6be51227fa657ce265a50d4aca1781))
* **tests:** build cluster images without a shared target cache ([e6f3713](https://github.com/dedalus-labs/basisdb/commit/e6f37130d793c54b30c052d5e26da2db062f4dab))
* **tests:** declare durability in every shipped configuration ([a0f5c6c](https://github.com/dedalus-labs/basisdb/commit/a0f5c6cc7c41ab2ee6a4f98811dddc4381b7d26c))
* **tests:** keep the cluster off address ranges and names other stacks use ([52dbb9f](https://github.com/dedalus-labs/basisdb/commit/52dbb9f8965f9805b51cd341b3101077aad4fcf2))
* **tests:** let each tree build cluster images under its own tag ([935a989](https://github.com/dedalus-labs/basisdb/commit/935a989e110dff40e21363674275a06c4055b4d9))
* **tests:** name nodes by member id at the admin API ([2ffce76](https://github.com/dedalus-labs/basisdb/commit/2ffce7695a9967e9040d21ac7e5a70c4e88a0ae7))
* **tests:** report unexpected API errors instead of crashing the driver ([38f5e8a](https://github.com/dedalus-labs/basisdb/commit/38f5e8a104802d9ab5e9d6ae76be2748dff59f66))


### Performance

* **columnar:** keep group keys as bytes in one arena per table ([816c743](https://github.com/dedalus-labs/basisdb/commit/816c743ffeb8c07ac188ea05a7f9d332761e5838))
* **columnar:** merge groups in hash partitions and select the top K ([a7fb6e5](https://github.com/dedalus-labs/basisdb/commit/a7fb6e5cf10d4442594f3e34615461a45d0549b4))
* **columnar:** parse NDJSON with sonic-rs and split lines with memchr ([603b6bd](https://github.com/dedalus-labs/basisdb/commit/603b6bd4d680379965e6db47b45eb882eec8a603))
* **columnar:** read only the projected columns of each segment ([433fdc7](https://github.com/dedalus-labs/basisdb/commit/433fdc7a873f82837d074687c54a8a2fbd468919))


### Refactoring

* **core:** rename cloud9 to basisdb ([7ad1da8](https://github.com/dedalus-labs/basisdb/commit/7ad1da85abee2447591d5b186de7138022ff0b98))


### CI

* **ci:** open release PRs as cind-bot and version alphas ([4b5d3c8](https://github.com/dedalus-labs/basisdb/commit/4b5d3c8876b1dd1ad43067692cd8948fc7dbeb91))

## [Unreleased]

### Added
- Initial project structure
- Workspace-based Cargo configuration
- Comprehensive linting with Clippy pedantic mode
- Security audit workflows
- Documentation (README, CONTRIBUTING, SECURITY, CODE_OF_CONDUCT)

## [0.0.1] - YYYY-MM-DD

*Initial release - Coming soon*
