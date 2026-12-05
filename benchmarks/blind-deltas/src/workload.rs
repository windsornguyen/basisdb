//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The two datasets, their values, their merge operators and the model the
//! correctness check compares against.
//!
//! An operation is a key id and an argument. A counter's argument is the
//! amount to add. A posting's argument is the document id to add to the
//! term's list. Either way the blind operand is the argument as 8
//! little-endian bytes, and a posting operand is a list of one id.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use rand::rngs::SmallRng;
use rand::{RngExt, SeedableRng};
use rand_distr::{Distribution, Zipf};
use rocksdb::MergeOperands;
use serde::{Deserialize, Serialize};

const WORD: usize = 8;

/// The Zipf exponent of both skewed workloads, the usual benchmark default.
const ZIPF_EXPONENT: f64 = 0.99;

/// The ids each term's posting list holds after the load. 64 ids of 8 bytes
/// make a 512-byte value.
const BASE_POSTINGS: usize = 64;

/// Loaded document ids lie below this bound and new ones above it, so a new
/// id lands at the end of its list, as an indexer's increasing ids do.
pub const FIRST_NEW_DOCUMENT: u64 = 1 << 40;

/// One key in this many is in the model the check compares against.
const SAMPLE_ONE_IN: u64 = 64;

/// A prime larger than any shard's key count, so multiplying by it modulo
/// the count is a bijection. It scatters the hot ranks of a Zipf shard
/// across the key space instead of packing them into adjacent blocks.
const SCRAMBLE: u128 = 2_654_435_761;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dataset {
    Counters,
    Postings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyChoice {
    Uniform,
    Zipf,
}

pub fn key_bytes(id: u64) -> [u8; WORD] {
    id.to_be_bytes()
}

pub fn operand(arg: u64) -> [u8; WORD] {
    arg.to_le_bytes()
}

/// The value the load writes for key `id`.
pub fn base_value(dataset: Dataset, id: u64) -> Vec<u8> {
    match dataset {
        Dataset::Counters => 0u64.to_le_bytes().to_vec(),
        Dataset::Postings => {
            let mut rng = SmallRng::seed_from_u64(id);
            let mut ids: Vec<u64> =
                (0..BASE_POSTINGS).map(|_| rng.random_range(0..FIRST_NEW_DOCUMENT)).collect();
            ids.sort_unstable();
            ids.dedup();
            encode(&ids)
        }
    }
}

/// The read-modify-write step: the value after applying `arg` to `current`.
pub fn apply(dataset: Dataset, current: &[u8], arg: u64) -> Result<Vec<u8>> {
    match dataset {
        Dataset::Counters => Ok(word(current)?.wrapping_add(arg).to_le_bytes().to_vec()),
        Dataset::Postings => {
            let mut ids = words(current)?;
            if let Err(at) = ids.binary_search(&arg) {
                ids.insert(at, arg);
            }
            Ok(encode(&ids))
        }
    }
}

/// The merge operator the store runs for both full and partial merges. Both
/// operators are associative, so folding a run of operands without the base
/// gives an operand that folds onto the base to the same result. A malformed
/// value returns `None`, which the store reports as corruption. The name is
/// the one the store records in the database's options file.
pub fn merge(dataset: Dataset) -> (&'static str, MergeFn) {
    match dataset {
        Dataset::Counters => ("counter-add", merge_counters),
        Dataset::Postings => ("posting-union", merge_postings),
    }
}

type MergeFn = fn(&[u8], Option<&[u8]>, &MergeOperands) -> Option<Vec<u8>>;

fn merge_counters(_key: &[u8], base: Option<&[u8]>, operands: &MergeOperands) -> Option<Vec<u8>> {
    let mut sum = match base {
        Some(value) => word(value).ok()?,
        None => 0,
    };
    for operand in operands {
        sum = sum.wrapping_add(word(operand).ok()?);
    }
    Some(sum.to_le_bytes().to_vec())
}

fn merge_postings(_key: &[u8], base: Option<&[u8]>, operands: &MergeOperands) -> Option<Vec<u8>> {
    let mut added = Vec::new();
    for operand in operands {
        added.extend(words(operand).ok()?);
    }
    added.sort_unstable();
    added.dedup();
    let base = match base {
        Some(value) => words(value).ok()?,
        None => Vec::new(),
    };
    Some(encode(&union_sorted(&base, &added)))
}

fn union_sorted(left: &[u64], right: &[u64]) -> Vec<u64> {
    let mut out = Vec::with_capacity(left.len() + right.len());
    let (mut i, mut j) = (0, 0);
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Less => {
                out.push(left[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(right[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                out.push(left[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&left[i..]);
    out.extend_from_slice(&right[j..]);
    out
}

/// The value key `id` must hold after the load and then every argument in
/// `args`, computed without the merge operator or `apply`, so the check
/// tests them rather than repeating them.
pub fn expected(dataset: Dataset, id: u64, args: &[u64]) -> Result<Vec<u8>> {
    let base = base_value(dataset, id);
    match dataset {
        Dataset::Counters => {
            let sum = args.iter().fold(word(&base)?, |sum, arg| sum.wrapping_add(*arg));
            Ok(sum.to_le_bytes().to_vec())
        }
        Dataset::Postings => {
            let mut set: BTreeSet<u64> = words(&base)?.into_iter().collect();
            set.extend(args);
            Ok(set.into_iter().flat_map(u64::to_le_bytes).collect())
        }
    }
}

/// Whether key `id` is in the model. The hash spreads the sample over every
/// shard and every rank.
pub fn is_sampled(id: u64) -> bool {
    mix(id).is_multiple_of(SAMPLE_ONE_IN)
}

/// A 64-bit finalizer that spreads nearby ids across the whole range.
fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn word(value: &[u8]) -> Result<u64> {
    let bytes: [u8; WORD] = value
        .try_into()
        .with_context(|| format!("a counter is {WORD} bytes, found {}", value.len()))?;
    Ok(u64::from_le_bytes(bytes))
}

fn words(value: &[u8]) -> Result<Vec<u64>> {
    if !value.len().is_multiple_of(WORD) {
        bail!("a posting list is a multiple of {WORD} bytes, found {}", value.len());
    }
    Ok(value.as_chunks::<WORD>().0.iter().map(|chunk| u64::from_le_bytes(*chunk)).collect())
}

fn encode(ids: &[u64]) -> Vec<u8> {
    ids.iter().flat_map(|id| id.to_le_bytes()).collect()
}

/// Picks the keys of one writer's shard. Writer `shard` of `shards` owns the
/// ids congruent to `shard` modulo `shards`, so no two writers touch a key
/// and the read-modify-write needs no lock.
pub struct Keys {
    sampler: Sampler,
    shard: u64,
    shards: u64,
    shard_keys: u64,
}

enum Sampler {
    Uniform,
    Zipf(Zipf<f64>),
}

impl Keys {
    pub fn new(choice: KeyChoice, keys: u64, shard: u64, shards: u64) -> Result<Self> {
        if !keys.is_multiple_of(shards) {
            bail!("{keys} keys do not split evenly over {shards} writers");
        }
        let shard_keys = keys / shards;
        if u128::from(shard_keys) >= SCRAMBLE {
            bail!("{shard_keys} keys per writer exceeds the scramble prime {SCRAMBLE}");
        }
        #[allow(clippy::cast_precision_loss)]
        let sampler = match choice {
            KeyChoice::Uniform => Sampler::Uniform,
            KeyChoice::Zipf => Sampler::Zipf(Zipf::new(shard_keys as f64, ZIPF_EXPONENT)?),
        };
        Ok(Self { sampler, shard, shards, shard_keys })
    }

    pub fn next(&self, rng: &mut SmallRng) -> u64 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let rank = match &self.sampler {
            Sampler::Uniform => rng.random_range(0..self.shard_keys),
            Sampler::Zipf(zipf) => zipf.sample(rng) as u64 - 1,
        };
        #[allow(clippy::cast_possible_truncation)]
        let local = (u128::from(rank) * SCRAMBLE % u128::from(self.shard_keys)) as u64;
        local * self.shards + self.shard
    }
}
