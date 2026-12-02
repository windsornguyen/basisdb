//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Transfers as commutative operations, which never conflict and never retry.

use crate::strategy::{pause, Outcome, Run, Shared, Worker};
use crate::workload::Txn;

/// Adds the amount to one side and subtracts it from the other without reading,
/// so nothing keeps the source nonnegative.
pub fn add(shared: &Shared, worker: &mut Worker, txn: &Txn, run: &Run) -> Outcome {
    worker.stats.attempts += 1;
    pause(run.window);
    let (source, destination) = (txn.reads[0], txn.reads[1]);
    let mut locked = shared.store.lock(&txn.keys);
    locked.cell(source).balance -= txn.amount;
    locked.cell(destination).balance += txn.amount;
    Outcome::Committed
}

/// Reserves the amount from the source's unheld balance, waits one commit
/// window, then moves it. A source that cannot cover it commits a no-op.
pub fn escrow(shared: &Shared, worker: &mut Worker, txn: &Txn, run: &Run) -> Outcome {
    worker.stats.attempts += 1;
    let (source, destination) = (txn.reads[0], txn.reads[1]);
    let only_source = [source];
    let reserved = {
        let mut locked = shared.store.lock(&only_source);
        let cell = locked.cell(source);
        let covered = cell.balance - cell.held >= txn.amount;
        if covered {
            cell.held += txn.amount;
        }
        covered
    };
    pause(run.window);
    if reserved {
        let mut locked = shared.store.lock(&txn.keys);
        let from = locked.cell(source);
        from.balance -= txn.amount;
        from.held -= txn.amount;
        locked.cell(destination).balance += txn.amount;
    }
    Outcome::Committed
}
