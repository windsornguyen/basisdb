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

## Declare facts, decide errors where they happen

A function states what is true and returns it. The caller decides what that
means. No `ensure_*` that checks and throws as a side effect.

```rust
// Bad
ensure_unsynced(dir, segment_id, len, physical_len)?;

// Good
let synced = synced_past(dir, segment_id, len, physical_len)?;
if synced > len {
    return Err(WalError::CorruptRecord { lsn, reason: Corruption::SyncedDamage { synced } });
}
```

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

Work that must stay exclusive past a blocking call takes a std lock on the
blocking thread. Cancelling the waiting future then cannot release the lock
while the write continues.

```rust
// Bad: a cancelled caller drops the guard while the thread still writes the file.
let _file = self.snapshot_file.lock().await;
spawn_blocking(move || snapshot::write(&dir, &image)).await?;

// Good: the lock lives exactly as long as the write.
let file = self.snapshot_file.clone();
spawn_blocking(move || {
    let mut on_disk = lock_std(&file);
    snapshot::write(&dir, &image)?;
    *on_disk = image.meta.index;
    Ok(())
})
.await?;
```

## Wait on events, never poll

A task sleeps until the thing it waits for happens. A `Notify` permit or a
channel wakes it. A sleep loop that re-checks state is a bug: it adds the
sleep to every wait and burns CPU while idle.

```rust
// Bad
while lock_std(&self.jobs).is_empty() {
    sleep(Duration::from_millis(1)).await;
}

// Good: a job queued after the drain leaves a permit, so the wake is never lost.
let group: Vec<Job> = lock_std(&self.jobs).drain(..).collect();
if group.is_empty() {
    self.job_wake.notified().await;
}
```

To wait for a condition under a lock, arm the `Notify` before reading the
state, then check, then await.

## Hold a lock only to swap a pointer

A lock guards a pointer swap or a counter bump, never I/O, an await or a loop
over data. Work happens on state one thread owns, and other threads see it
through a published reference.

```rust
// Bad: every write waits while the run file is written.
let mut writer = self.writer.lock().await;
let run = write_run(&writer.memtable).await?;
writer.manifest = install(run);

// Good: freeze under a brief borrow, write with no lock, install under a brief borrow.
let frozen = self.freeze();
let run = write_run(&frozen).await?;
self.install(run);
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
