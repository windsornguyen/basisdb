//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Isolated integer decode workloads with deterministic inputs and one thread.
//!
//! Run `cargo test --release -p basisdb-columnar isolated_decode -- --ignored
//! --nocapture`. Each column has 1,048,576 values. Measurements reuse warm
//! input and output buffers, exclude encoding and equality checks, and use
//! decoded logical bytes in decimal GB/s. The current allocating segment
//! decoder is also measured separately from the preallocated SIMD kernel.

#![allow(
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::disallowed_types,
    reason = "benchmark assertions, measurements and reports"
)]

use std::hint::black_box;
use std::time::{Duration, Instant};

use bitpacking::{BitPacker, BitPacker4x};
use serde::Serialize;

use crate::packing;

const ROWS: usize = 1 << 20;
const BLOCK: usize = BitPacker4x::BLOCK_LEN;
const ROUNDS: usize = 7;
const TARGET: Duration = Duration::from_millis(100);
const SEED: u64 = 0x9e37_79b9_7f4a_7c15;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

struct Column {
    name: &'static str,
    values: Vec<u64>,
    width: usize,
    delta: bool,
    control: bool,
}

impl Column {
    fn bytes(&self) -> Vec<u8> {
        self.values
            .iter()
            .flat_map(|value| value.to_le_bytes().into_iter().take(self.width))
            .collect()
    }
}

fn columns() -> Vec<Column> {
    let mut rng = Rng(SEED);
    let mut columns = Vec::new();
    for keys in [40, 300_000] {
        columns.push(Column {
            name: if keys == 40 { "dictionary_40" } else { "dictionary_300000" },
            values: (0..ROWS).map(|_| rng.next() % keys).collect(),
            width: 4,
            delta: false,
            control: false,
        });
    }
    let mut timestamp = 1_732_206_349_000_000_u64;
    columns.push(Column {
        name: "timestamp_delta",
        values: (0..ROWS)
            .map(|_| {
                timestamp += rng.next() % 1_000;
                timestamp
            })
            .collect(),
        width: 8,
        delta: true,
        control: false,
    });
    columns.push(Column {
        name: "random_u64",
        values: (0..ROWS).map(|_| rng.next()).collect(),
        width: 8,
        delta: false,
        control: true,
    });
    let wide: Vec<_> = columns[..2]
        .iter()
        .map(|column| Column {
            name: if column.name == "dictionary_40" {
                "dictionary_40_u64"
            } else {
                "dictionary_300000_u64"
            },
            values: column.values.clone(),
            width: 8,
            delta: false,
            control: false,
        })
        .collect();
    columns.extend(wide);
    columns
}

struct Block {
    offset: usize,
    bits: u8,
    base: u64,
}

struct Packed {
    bytes: Vec<u8>,
    blocks: Vec<Block>,
    delta: bool,
}

impl Packed {
    fn encode(column: &Column) -> Self {
        let packer = BitPacker4x::new();
        let mut bytes = Vec::new();
        let mut blocks = Vec::new();
        for values in column.values.as_chunks::<BLOCK>().0 {
            let base = if column.delta { values[0] } else { 0 };
            let values: Vec<_> =
                values.iter().map(|&value| u32::try_from(value - base).unwrap()).collect();
            let bits = if column.delta {
                packer.num_bits_sorted(0, &values)
            } else {
                packer.num_bits(&values)
            };
            let offset = bytes.len();
            bytes.resize(offset + BitPacker4x::compressed_block_size(bits), 0);
            if column.delta {
                packer.compress_sorted(0, &values, &mut bytes[offset..], bits);
            } else {
                packer.compress(&values, &mut bytes[offset..], bits);
            }
            blocks.push(Block { offset, bits, base });
        }
        Self { bytes, blocks, delta: column.delta }
    }

    fn size(&self) -> usize {
        self.bytes.len() + self.blocks.len() * if self.delta { 9 } else { 1 }
    }

    fn decode_keys(&self, output: &mut [u32]) {
        let packer = BitPacker4x::new();
        for (block, output) in self.blocks.iter().zip(output.as_chunks_mut::<BLOCK>().0.iter_mut())
        {
            packer.decompress(&self.bytes[block.offset..], output, block.bits);
        }
    }

    fn decode_wide(&self, output: &mut [u64]) {
        let packer = BitPacker4x::new();
        let mut scratch = [0; BLOCK];
        for (block, output) in self.blocks.iter().zip(output.as_chunks_mut::<BLOCK>().0.iter_mut())
        {
            if self.delta {
                packer.decompress_sorted(0, &self.bytes[block.offset..], &mut scratch, block.bits);
            } else {
                packer.decompress(&self.bytes[block.offset..], &mut scratch, block.bits);
            }
            for (out, &value) in output.iter_mut().zip(&scratch) {
                *out = block.base + u64::from(value);
            }
        }
    }
}

#[derive(Serialize)]
struct Measurement {
    method: &'static str,
    encoded_bytes: usize,
    iterations_per_round: usize,
    nanoseconds_per_decode: Vec<f64>,
    median_gbps: f64,
    best_gbps: f64,
}

struct Method<'a> {
    name: &'static str,
    encoded_bytes: usize,
    decode: Box<dyn FnMut() + 'a>,
}

fn elapsed(iterations: usize, decode: &mut dyn FnMut()) -> Duration {
    let start = Instant::now();
    for _ in 0..iterations {
        decode();
    }
    start.elapsed()
}

fn measure(bytes: usize, mut methods: Vec<Method<'_>>) -> Vec<Measurement> {
    let iterations: Vec<_> = methods
        .iter_mut()
        .map(|method| {
            let mut count = 1;
            while elapsed(count, method.decode.as_mut()) < TARGET {
                count *= 2;
            }
            count
        })
        .collect();
    let mut samples = vec![Vec::new(); methods.len()];
    // Rotating the order spreads scheduler and temperature changes across methods.
    for round in 0..ROUNDS {
        for step in 0..methods.len() {
            let index = (round + step) % methods.len();
            let nanos =
                elapsed(iterations[index], methods[index].decode.as_mut()).as_secs_f64() * 1e9;
            samples[index].push(nanos / f64::from(u32::try_from(iterations[index]).unwrap()));
        }
    }
    methods
        .into_iter()
        .enumerate()
        .map(|(index, method)| {
            let mut sorted = samples[index].clone();
            sorted.sort_by(f64::total_cmp);
            Measurement {
                method: method.name,
                encoded_bytes: method.encoded_bytes,
                iterations_per_round: iterations[index],
                median_gbps: f64::from(u32::try_from(bytes).unwrap()) / sorted[ROUNDS / 2],
                best_gbps: f64::from(u32::try_from(bytes).unwrap()) / sorted[0],
                nanoseconds_per_decode: std::mem::take(&mut samples[index]),
            }
        })
        .collect()
}

#[derive(Serialize)]
struct ResultRow {
    column: &'static str,
    rows: usize,
    logical_width: usize,
    zstd_stored_raw: bool,
    segment_encoding: String,
    measurements: Vec<Measurement>,
}

fn run(column: &Column) -> ResultRow {
    let raw = column.bytes();
    let compressed = zstd::bulk::compress(&raw, 1).unwrap();
    let stored_raw = compressed.len() >= raw.len();
    if stored_raw {
        assert!(column.control, "a compressible column must use zstd");
    }
    let baseline = if stored_raw { &raw } else { &compressed };
    let mut decompressor = zstd::bulk::Decompressor::new().unwrap();
    let mut allocating_decompressor = zstd::bulk::Decompressor::new().unwrap();
    let mut decoded = vec![0_u8; raw.len()];
    let packed = (!column.control).then(|| Packed::encode(column));
    let mut keys = vec![0; if column.width == 4 { ROWS } else { 0 }];
    let mut wide = vec![0; if column.width == 8 && !column.control { ROWS } else { 0 }];
    let mut copied = vec![0; if column.control { raw.len() } else { 0 }];
    let encoding = packing::choose(&column.values.chunks(crate::store::BATCH_ROWS), column.width);
    let segment = packing::encode(&column.values, column.width, encoding);
    assert_eq!(packing::decode(&segment, ROWS, column.width, encoding).unwrap(), column.values);
    let kernel_name = if column.control {
        "raw_copy_preallocated"
    } else if column.delta {
        "delta_simd_preallocated"
    } else if column.width == 8 {
        "simd_expand_u64_preallocated"
    } else {
        "simd_preallocated"
    };
    let kernel_bytes = packed.as_ref().map_or(raw.len(), Packed::size);
    let measurements = measure(
        raw.len(),
        vec![
            Method {
                name: "zstd_1_preallocated",
                encoded_bytes: baseline.len(),
                decode: Box::new(|| {
                    if stored_raw {
                        decoded.copy_from_slice(black_box(baseline));
                    } else {
                        let written = decompressor
                            .decompress_to_buffer(black_box(baseline), decoded.as_mut_slice())
                            .unwrap();
                        assert_eq!(written, raw.len());
                    }
                    black_box(&decoded);
                }),
            },
            Method {
                name: kernel_name,
                encoded_bytes: kernel_bytes,
                decode: Box::new(|| {
                    if let Some(packed) = &packed {
                        if column.width == 8 {
                            black_box(packed).decode_wide(&mut wide);
                            black_box(&wide);
                        } else {
                            black_box(packed).decode_keys(&mut keys);
                            black_box(&keys);
                        }
                    } else {
                        copied.copy_from_slice(black_box(&raw));
                        black_box(&copied);
                    }
                }),
            },
            Method {
                name: "segment_decoder_allocating_u64",
                encoded_bytes: segment.len(),
                decode: Box::new(|| {
                    black_box(
                        packing::decode(black_box(&segment), ROWS, column.width, encoding).unwrap(),
                    );
                }),
            },
            Method {
                name: "zstd_1_allocating",
                encoded_bytes: baseline.len(),
                decode: Box::new(|| {
                    if stored_raw {
                        black_box(black_box(&raw).clone());
                    } else {
                        black_box(
                            allocating_decompressor
                                .decompress(black_box(baseline), raw.len())
                                .unwrap(),
                        );
                    }
                }),
            },
        ],
    );
    assert_eq!(decoded, raw);
    if column.control {
        assert_eq!(copied, raw);
    } else if column.width == 8 {
        assert_eq!(wide, column.values);
    } else {
        assert!(keys.iter().zip(&column.values).all(|(&a, &b)| u64::from(a) == b));
    }
    assert_eq!(packing::decode(&segment, ROWS, column.width, encoding).unwrap(), column.values);
    assert_eq!(zstd::bulk::decompress(&compressed, raw.len()).unwrap(), raw);
    ResultRow {
        column: column.name,
        rows: ROWS,
        logical_width: column.width,
        zstd_stored_raw: stored_raw,
        segment_encoding: format!("{encoding:?}"),
        measurements,
    }
}

#[derive(Serialize)]
struct Report {
    arch: &'static str,
    os: &'static str,
    threads: usize,
    rounds: usize,
    seed: u64,
    zstd_version: &'static str,
    bitpacking_version: &'static str,
    results: Vec<ResultRow>,
}

#[test]
#[ignore = "single-thread release benchmark of 1M-value decode kernels"]
fn isolated_decode() {
    assert!(black_box(!cfg!(debug_assertions)), "run the decode benchmark with --release");
    let report = Report {
        arch: std::env::consts::ARCH,
        os: std::env::consts::OS,
        threads: 1,
        rounds: ROUNDS,
        seed: SEED,
        zstd_version: zstd::zstd_safe::version_string(),
        bitpacking_version: "0.9.3",
        results: columns().iter().map(run).collect(),
    };
    println!("DECODE_JSON\t{}", serde_json::to_string(&report).unwrap());
    for result in &report.results {
        println!(
            "{}: zstd={:.2} GB/s kernel={:.2} GB/s ({:.1}x) current={:.2} GB/s size={:+.1}%",
            result.column,
            result.measurements[0].median_gbps,
            result.measurements[1].median_gbps,
            result.measurements[1].median_gbps / result.measurements[0].median_gbps,
            result.measurements[2].median_gbps,
            (f64::from(u32::try_from(result.measurements[1].encoded_bytes).unwrap())
                / f64::from(u32::try_from(result.measurements[0].encoded_bytes).unwrap())
                - 1.0)
                * 100.0
        );
    }
}

#[test]
#[ignore = "remeasure the raw control after changing the decoder"]
fn isolated_raw_decode() {
    assert!(black_box(!cfg!(debug_assertions)), "run the decode benchmark with --release");
    let column = columns().into_iter().find(|column| column.control).unwrap();
    println!("RAW_DECODE_JSON\t{}", serde_json::to_string(&run(&column)).unwrap());
}
