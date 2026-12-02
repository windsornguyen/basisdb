//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! A portable comparison against the previous all-zstd segment writer.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::disallowed_types,
    reason = "benchmark assertions and measurements"
)]

#[path = "../tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow_array::RecordBatch;
use arrow_ipc::CompressionType;
use arrow_ipc::reader::FileReader;
use arrow_ipc::writer::{FileWriter, IpcWriteOptions};
use arrow_schema::Schema;

use crate::segment::{Column, InvalidLines, Segment, parse_column_name};
use crate::store::BATCH_ROWS;
use crate::{exec, ipc, jsonbench};

#[test]
#[ignore = "release-mode storage size and warm Q5 comparison"]
fn compare_zstd_q5() {
    let lines = common::corpus();
    let segment = Segment::build(&lines, 1, InvalidLines::Reject).unwrap().segment;
    let dir = tempfile::tempdir().unwrap();
    let packed = dir.path().join("packed.bdb");
    let legacy = dir.path().join("zstd.arrow");
    let packed_bytes = ipc::write_segment(&segment, &packed, None).unwrap();
    let fields: Vec<_> = segment
        .columns()
        .iter()
        .map(|column| {
            arrow_schema::Field::new(column.name(), column.array.data_type().clone(), true)
        })
        .collect();
    let schema = Arc::new(Schema::new(fields));
    let arrays = segment.columns().iter().map(|column| Arc::clone(&column.array)).collect();
    let batch = RecordBatch::try_new(Arc::clone(&schema), arrays).unwrap();
    let options =
        IpcWriteOptions::default().try_with_compression(Some(CompressionType::ZSTD)).unwrap();
    let mut writer =
        FileWriter::try_new_with_options(fs_err::File::create(&legacy).unwrap(), &schema, options)
            .unwrap();
    for start in (0..segment.rows()).step_by(BATCH_ROWS) {
        writer.write(&batch.slice(start, BATCH_ROWS.min(segment.rows() - start))).unwrap();
    }
    writer.finish().unwrap();
    drop(writer);
    let zstd_bytes = fs_err::metadata(&legacy).unwrap().len();
    let plan = jsonbench::jsonbench_plans().pop().unwrap();
    let paths = plan.paths().unwrap();
    let projection: Vec<_> = schema
        .fields()
        .iter()
        .enumerate()
        .filter_map(|(index, field)| {
            let (path, _) = parse_column_name(field.name()).unwrap();
            paths.contains(&path).then_some(index)
        })
        .collect();
    let load_zstd = || {
        let reader =
            FileReader::try_new(fs_err::File::open(&legacy).unwrap(), Some(projection.clone()))
                .unwrap();
        reader
            .map(|batch| {
                let batch = batch.unwrap();
                let columns = batch
                    .schema()
                    .fields()
                    .iter()
                    .zip(batch.columns())
                    .map(|(field, array)| {
                        let (path, ty) = parse_column_name(field.name()).unwrap();
                        Column { path, ty, array: Arc::clone(array) }
                    })
                    .collect();
                Segment::from_columns(batch.num_rows(), columns)
            })
            .collect::<Vec<_>>()
    };
    let load_packed = || {
        let reader = ipc::BatchReader::open(&packed, |field| {
            let (path, _) = parse_column_name(field.name()).unwrap();
            paths.contains(&path)
        })
        .unwrap();
        (0..reader.batches())
            .map(|index| {
                let batch = reader.read(index).unwrap();
                let columns = batch
                    .schema()
                    .fields()
                    .iter()
                    .zip(batch.columns())
                    .map(|(field, array)| {
                        let (path, ty) = parse_column_name(field.name()).unwrap();
                        Column { path, ty, array: Arc::clone(array) }
                    })
                    .collect();
                Segment::from_columns(batch.num_rows(), columns)
            })
            .collect::<Vec<_>>()
    };
    let expected = exec::execute(&plan, &load_zstd()).unwrap();
    let mut zstd_time = Duration::MAX;
    let mut packed_time = Duration::MAX;
    for _ in 0..6 {
        let start = Instant::now();
        assert_eq!(exec::execute(&plan, &load_zstd()).unwrap(), expected);
        zstd_time = zstd_time.min(start.elapsed());
        let start = Instant::now();
        assert_eq!(exec::execute(&plan, &load_packed()).unwrap(), expected);
        packed_time = packed_time.min(start.elapsed());
    }
    println!(
        "rows={} zstd_bytes={zstd_bytes} packed_bytes={packed_bytes} zstd_q5={zstd_time:?} packed_q5={packed_time:?}",
        lines.len()
    );
}
