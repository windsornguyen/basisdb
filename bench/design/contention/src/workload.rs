//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use crate::store::{Cell, KEYS};
use rand::rngs::SmallRng;
use rand::Rng;
use rand_distr::{Distribution, Zipf, ZipfError};

const READ_MOSTLY_READS: usize = 8;
const AMOUNT_MAX: i64 = 100;
const HOT_KEY: usize = 0;

#[derive(Clone, Copy)]
pub enum Skew {
    Zipf(f64),
    Hot,
}

impl Skew {
    pub fn label(self) -> String {
        match self {
            Skew::Zipf(theta) => theta.to_string(),
            Skew::Hot => "hot".to_string(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Workload {
    Transfer,
    ReadMostly,
}

impl Workload {
    pub fn label(self) -> &'static str {
        match self {
            Workload::Transfer => "transfer",
            Workload::ReadMostly => "read-mostly",
        }
    }
}

pub struct Txn {
    pub workload: Workload,
    /// Keys in program order. A transfer reads `[source, destination]`.
    pub reads: Vec<usize>,
    pub writes: Vec<usize>,
    /// Every key touched, sorted and distinct, which is the lock order.
    pub keys: Vec<usize>,
    pub amount: i64,
}

impl Txn {
    pub fn writes_key(&self, key: usize) -> bool {
        self.writes.contains(&key)
    }

    /// New balances for `writes`, from the cells seen for `reads`.
    pub fn compute(&self, seen: &[Cell]) -> Vec<i64> {
        match self.workload {
            Workload::Transfer => {
                let (source, destination) = (seen[0].balance, seen[1].balance);
                if source >= self.amount {
                    vec![source - self.amount, destination + self.amount]
                } else {
                    vec![source, destination]
                }
            }
            Workload::ReadMostly => vec![seen[0].balance],
        }
    }
}

#[derive(Clone)]
pub struct Picker {
    zipf: Zipf<f64>,
    hot: bool,
}

impl Picker {
    pub fn new(skew: Skew) -> Result<Self, ZipfError> {
        let (theta, hot) = match skew {
            Skew::Zipf(theta) => (theta, false),
            Skew::Hot => (0.0, true),
        };
        Ok(Self { zipf: Zipf::new(KEYS as u64, theta)?, hot })
    }

    /// Draws `count` distinct keys. With a hot key it comes first and the rest are uniform.
    fn draw(&self, rng: &mut SmallRng, count: usize) -> Vec<usize> {
        let mut keys = Vec::with_capacity(count);
        if self.hot {
            keys.push(HOT_KEY);
        }
        while keys.len() < count {
            let key = self.zipf.sample(rng) as usize - 1;
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys
    }

    pub fn txn(&self, workload: Workload, rng: &mut SmallRng) -> Txn {
        let (reads, writes) = match workload {
            Workload::Transfer => {
                let mut pair = self.draw(rng, 2);
                if rng.gen::<bool>() {
                    pair.swap(0, 1);
                }
                (pair.clone(), pair)
            }
            Workload::ReadMostly => {
                // The written key is not read, and its value comes from the first read alone.
                let drawn = self.draw(rng, READ_MOSTLY_READS + 1);
                (drawn[1..].to_vec(), vec![drawn[0]])
            }
        };
        let mut keys: Vec<usize> = reads.iter().chain(&writes).copied().collect();
        keys.sort_unstable();
        keys.dedup();
        Txn { workload, reads, writes, keys, amount: rng.gen_range(1..=AMOUNT_MAX) }
    }
}
