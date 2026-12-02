//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use crossbeam_utils::CachePadded;
use parking_lot::{Mutex, MutexGuard};

pub const KEYS: usize = 10_000;
// Low enough that the hot key often cannot cover a transfer, so the balance check matters.
pub const OPENING_BALANCE: i64 = 1_000;

#[derive(Clone, Copy)]
pub struct Cell {
    pub version: u64,
    pub balance: i64,
    pub held: i64,
}

pub struct Store {
    cells: Vec<CachePadded<Mutex<Cell>>>,
}

pub struct Audit {
    pub total: i64,
    pub lowest: i64,
    pub held: i64,
}

impl Store {
    pub fn new() -> Self {
        let opening = Cell { version: 0, balance: OPENING_BALANCE, held: 0 };
        Self { cells: (0..KEYS).map(|_| CachePadded::new(Mutex::new(opening))).collect() }
    }

    pub fn read(&self, key: usize) -> Cell {
        *self.cells[key].lock()
    }

    /// Takes the cell mutexes of `keys`, which are sorted and distinct so lockers never cross.
    pub fn lock<'a>(&'a self, keys: &'a [usize]) -> Locked<'a> {
        Locked { keys, guards: keys.iter().map(|&key| self.cells[key].lock()).collect() }
    }

    pub fn audit(&self) -> Audit {
        let cells: Vec<Cell> = (0..KEYS).map(|key| self.read(key)).collect();
        Audit {
            total: cells.iter().map(|c| c.balance).sum(),
            lowest: cells.iter().map(|c| c.balance).min().unwrap_or(0),
            held: cells.iter().map(|c| c.held).sum(),
        }
    }
}

pub struct Locked<'a> {
    keys: &'a [usize],
    guards: Vec<MutexGuard<'a, Cell>>,
}

impl Locked<'_> {
    pub fn cell(&mut self, key: usize) -> &mut Cell {
        let at = self.keys.partition_point(|&k| k < key);
        &mut self.guards[at]
    }

    pub fn install(&mut self, writes: &[usize], values: &[i64]) {
        for (&key, &value) in writes.iter().zip(values) {
            let cell = self.cell(key);
            cell.balance = value;
            cell.version += 1;
        }
    }
}
