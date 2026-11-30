# Rust style

Each rule exists because breaking it cost BasisDB a bug or a measurement.
Clippy enforces what it can, and review checks the rest. Add a rule here only
with an example of the failure it prevents.

## Fail closed with a typed error

An operation whose primary path is unavailable fails, and its error names
what is missing. It never falls back to a second implementation.

```rust
// Bad: two modes, and tests cover one of them.
let clock = shared_memory().unwrap_or_else(|_| assumed(Duration::from_millis(1)));

// Good
let clock = shared_memory().map_err(|source| TimeError::Unavailable { provider, source })?;
```

Outside tests there is no `unwrap`, `expect` or `panic!`. Clippy denies all
three.

## Never cut acknowledged data quietly

Recovery that finds damage either proves the damaged bytes were never
acknowledged or refuses to start.

```rust
// Bad: zeros mid-log read as the end, and every synced record after them is gone.
Ok(ReadOne::Zero) => Scan::End(offset),

// Good: a later record says a sync already covered the break, so refuse.
Some(synced) if synced > cut => Err(Corruption::SyncedDamage { synced }.at(cut)),
```

## Hold no async lock across an await

A tokio guard held across an `.await` leaves its state half-changed when the
future is cancelled, and it blocks every other waiter until the holder is
polled again. Clippy rejects it.

```rust
// Bad: the lock is held for the life of the loop.
let mut applies = self.pending_applies.lock().await;
while let Some(applying) = applies.recv().await { ... }

// Good: the loop owns its rx end, and a second taker gets an error.
let mut applies = take_rx(&self.pending_applies)?;
while let Some(applying) = applies.recv().await { ... }
```

Work that must stay exclusive past a blocking call takes the guard with it.
Then cancelling the waiting future cannot release the lock while the write
continues.

```rust
// Bad: a cancelled caller drops the guard while the thread still writes the file.
let _file = self.snapshot_file.lock().await;
spawn_blocking(move || snapshot::write(&dir, &image)).await?;

// Good
let file = self.snapshot_file.clone().lock_owned().await;
spawn_blocking(move || {
    let _file = file;
    snapshot::write(&dir, &image)
})
.await?;
```

## Keep polling what a select started

A `select!` over `&mut future` must keep polling that future until it
finishes. An arm that awaits something the future holds a lock for
deadlocks. Spawn the future and select on its `JoinHandle` instead.

```rust
// Bad: `apply` may hold the state lock while this arm waits for it.
tokio::select! {
    _ = &mut apply => {}
    _ = sleep(LIMIT) => self.state.write().await.mark_slow(),
}

// Good
let apply = tokio::spawn(apply);
tokio::select! {
    _ = apply => {}
    _ = sleep(LIMIT) => self.state.write().await.mark_slow(),
}
```

Inside `select!`, send on a bounded channel with `reserve` and then the
permit, so a cancelled send never drops its message. Stop a task with an
explicit signal, never `JoinHandle::abort`.

## Store bytes as bytes

Logs, WAL records and snapshots use a binary encoding. JSON writes a
`Vec<u8>` as one decimal number per byte, which costs a digit-table lookup
and a call to `memcpy` for every byte.

```rust
// Bad: a 3 KB transaction becomes a 27 KB WAL record.
let record = serde_json::to_vec(&entry)?;

// Good
let record = postcard::to_stdvec(&entry)?;
```

## Version with releases, not fields

BasisDB is prerelease. Formats carry no version field and no code sniffs for
old formats. A decode failure is the error. A format that might need one
later reserves a zero byte at its start. release-please versions the crates.

```rust
// Bad
if read_u16(header, 4) != VERSION { return Err(UnsupportedVersion { found }) }

// Good: bytes 4 and 5 stay zero, room for a version if one is ever needed.
```

## Branch on data, not on cases

```rust
// Bad
let timeout = match env { "dev" => 60, "preview" => 300, "prod" => 600, _ => bail!("unknown") };

// Good
const TIMEOUTS: [(&str, u64); 3] = [("dev", 60), ("preview", 300), ("prod", 600)];
```

Functions start with a verb and never contain `_if_` or `_and_`. A small
type hides a condition, and its methods name the action. Names read like
systems code: `rx`, `tx`, `wake`, `claim`, `busy`, `on_disk`.

```rust
// Bad
let _receiving = runtime.begin_receive();

// Good
let _rx = runtime.claim_rx().ok_or(IncomingError::Busy { range })?;
```

## Use no unsafe code

Reach for `rustix`, then `nix`. Code that still needs a syscall they lack
gets it upstream first.

## Measure in syscalls and time

A performance change reports W3 transactions per second and syscalls per
committed transaction, counted with a syscall tracepoint rather than strace,
on 1 and 3 nodes, before and after. The C server in `benchmarks/baseline/`
sets the floor: about five syscalls per transaction.

## Comment the why, in one line

A comment states the reason the code cannot. It is one plain sentence in the
present tense, with no semicolons and no names of other systems. A test
states its invariant and its witness.

```rust
// Bad: Not every host loads legacy iptables; nft works on all of them.
// Good: Hosts may not load legacy iptables, so use nft.
```
