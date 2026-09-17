# basisdb-raft

`basisdb-raft` is a standalone, deterministic Raft state machine. It performs no
I/O: callers deliver events and execute the resulting network, persistence, and
application effects. BasisDB is one consumer of the crate.

```rust
fn step(&mut self, event: Event) -> Effects
fn propose(&mut self, command: Command) -> Result<(LogIndex, Effects), ProposeError>
```

The implementation target is Diego Ongaro's dissertation, including the
extensions that belong inside a reusable Raft state machine. Coverage claims
must identify the pinned TeX lines, implementation anchors, tests, commits, and
pull requests in [`DISSERTATION_CHECKLIST.md`](DISSERTATION_CHECKLIST.md).

Formal correspondence is incremental. Rust is translated through Charon and
Aeneas; Lean proves properties of that generated program against explicit
thesis predicates. The first kernel-checked theorem covers election log
freshness. It does not constitute a proof of the complete algorithm. See
[`FORMAL_VERIFICATION.md`](FORMAL_VERIFICATION.md).

The public API and ownership boundaries are described in
[`ARCHITECTURE.md`](ARCHITECTURE.md). Open correctness and production-readiness
work remains in [`TODO.md`](TODO.md).
