//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The RocksDB configuration every command shares, the bulk load, and the
//! per-run copy of a loaded database.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use rocksdb::checkpoint::Checkpoint;
use rocksdb::{
    BlockBasedOptions, Cache, DB, DBCompressionType, IngestExternalFileOptions, Options,
    SstFileWriter,
};
use serde::Serialize;

use crate::workload::{self, Dataset};

/// The block cache, a quarter of the 2 GiB memory cap.
const BLOCK_CACHE_BYTES: usize = 512 << 20;

const BLOOM_BITS_PER_KEY: f64 = 10.0;

/// Flushes and compactions. The other four of the host's eight vCPUs run the
/// writers.
const BACKGROUND_JOBS: i32 = 4;

/// Compression is off so a size on disk is a size in memory, and the
/// datasets' 10x ratio to the cap holds byte for byte. Index and filter
/// blocks live in the block cache, so the cap bounds them too; the bottom
/// level carries no filter, since every read looks up a key that exists.
pub fn options(dataset: Dataset, cache: &Cache) -> Options {
    let mut table = BlockBasedOptions::default();
    table.set_block_cache(cache);
    table.set_cache_index_and_filter_blocks(true);
    table.set_pin_l0_filter_and_index_blocks_in_cache(true);
    table.set_bloom_filter(BLOOM_BITS_PER_KEY, false);

    let mut options = Options::default();
    options.create_if_missing(true);
    options.set_block_based_table_factory(&table);
    options.set_compression_type(DBCompressionType::None);
    options.set_max_background_jobs(BACKGROUND_JOBS);
    options.set_optimize_filters_for_hits(true);
    options.set_keep_log_file_num(1);
    let (name, merge) = workload::merge(dataset);
    options.set_merge_operator_associative(name, merge);
    options
}

pub fn cache() -> Cache {
    Cache::new_lru_cache(BLOCK_CACHE_BYTES)
}

#[derive(Serialize)]
struct Loaded {
    dataset: Dataset,
    keys: u64,
    files: u64,
    seconds: f64,
    live_sst_bytes: Option<u64>,
}

/// Writes keys `0..keys` with their base values into `files` sorted SST
/// files, `threads` at a time, and ingests them into a new database at `dir`.
/// Ingested files go straight to the bottom level, so the load leaves the
/// database fully compacted, the same state for every run.
pub fn load(dir: &Path, dataset: Dataset, keys: u64, files: u64, threads: u64) -> Result<String> {
    let started = Instant::now();
    let staging = dir.join("staging");
    fs::create_dir_all(&staging)?;
    let paths: Vec<PathBuf> =
        (0..files).map(|file| staging.join(format!("{file:05}.sst"))).collect();
    std::thread::scope(|scope| {
        let writers: Vec<_> = (0..threads)
            .map(|thread| {
                let paths = &paths;
                scope.spawn(move || -> Result<()> {
                    let cache = cache();
                    let options = options(dataset, &cache);
                    for file in (thread..files).step_by(usize::try_from(threads)?) {
                        let index = usize::try_from(file)?;
                        write_range(
                            &options,
                            dataset,
                            &paths[index],
                            file * keys / files,
                            (file + 1) * keys / files,
                        )?;
                    }
                    Ok(())
                })
            })
            .collect();
        writers.into_iter().try_for_each(|writer| {
            writer.join().map_err(|_| anyhow::anyhow!("a load writer panicked"))?
        })
    })?;

    let cache = cache();
    let db = DB::open(&options(dataset, &cache), dir)?;
    let mut ingest = IngestExternalFileOptions::default();
    ingest.set_move_files(true);
    db.ingest_external_file_opts(&ingest, paths)?;
    fs::remove_dir(&staging)?;
    let loaded = Loaded {
        dataset,
        keys,
        files,
        seconds: started.elapsed().as_secs_f64(),
        live_sst_bytes: db.property_int_value("rocksdb.live-sst-files-size")?,
    };
    Ok(serde_json::to_string(&loaded)?)
}

fn write_range(
    options: &Options,
    dataset: Dataset,
    path: &Path,
    first: u64,
    end: u64,
) -> Result<()> {
    let mut writer = SstFileWriter::create(options);
    writer.open(path)?;
    for id in first..end {
        writer.put(workload::key_bytes(id), workload::base_value(dataset, id))?;
    }
    writer.finish().with_context(|| format!("finish {}", path.display()))?;
    Ok(())
}

/// Makes `dir` a copy of the loaded database at `pristine`. A checkpoint
/// hard-links the immutable SST files, so the copy is instant and the run's
/// compactions never touch the pristine files.
pub fn copy(pristine: &Path, dir: &Path, dataset: Dataset) -> Result<()> {
    let cache = cache();
    let mut options = options(dataset, &cache);
    options.create_if_missing(false);
    options.set_disable_auto_compactions(true);
    let db =
        DB::open(&options, pristine).with_context(|| format!("open {}", pristine.display()))?;
    Checkpoint::new(&db)?.create_checkpoint(dir)?;
    Ok(())
}

/// Reads every SST file in `dir` once, so the run starts with the whole
/// database in the page cache.
pub fn prewarm(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "sst") {
            io::copy(&mut fs::File::open(&path)?, &mut io::sink())?;
        }
    }
    Ok(())
}
