//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Counters the kernel keeps for the device and the process, read at the
//! edges of the measured window.

use std::fs;
use std::time::Duration;

use anyhow::{Context, Result};
use nix::sys::resource::{UsageWho, getrusage};

/// The cumulative I/O counters of one block device. Sectors are 512 bytes
/// whatever the device's own sector size.
pub struct Disk {
    pub reads: u64,
    pub read_sectors: u64,
    pub writes: u64,
    pub write_sectors: u64,
}

impl Disk {
    /// Reads `device`'s line of /proc/diskstats. Fields 4, 6, 8 and 10 are
    /// reads completed, sectors read, writes completed and sectors written.
    pub fn read(device: &str) -> Result<Self> {
        let stats = fs::read_to_string("/proc/diskstats")?;
        let fields: Vec<&str> = stats
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>())
            .find(|fields| fields.get(2) == Some(&device))
            .with_context(|| format!("/proc/diskstats has no device {device}"))?;
        let field = |index: usize| -> Result<u64> {
            let text = fields
                .get(index)
                .with_context(|| format!("{device} has no field {}", index + 1))?;
            Ok(text.parse()?)
        };
        Ok(Self {
            reads: field(3)?,
            read_sectors: field(5)?,
            writes: field(7)?,
            write_sectors: field(9)?,
        })
    }
}

/// The CPU time this process has used, user and system, all threads.
pub struct Cpu {
    pub busy: Duration,
}

impl Cpu {
    pub fn read() -> Result<Self> {
        let usage = getrusage(UsageWho::RUSAGE_SELF)?;
        let seconds = |time: nix::sys::time::TimeVal| -> Result<Duration> {
            Ok(Duration::new(u64::try_from(time.tv_sec())?, u32::try_from(time.tv_usec())? * 1000))
        };
        Ok(Self { busy: seconds(usage.user_time())? + seconds(usage.system_time())? })
    }
}
