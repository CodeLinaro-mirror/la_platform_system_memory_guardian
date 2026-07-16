// Copyright 2025, The Android Open Source Project
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! pmgd (process memory guardian) is a native daemon monitoring memcg memory for a process.
//! This module contains the utilities to read MemcgV2 memory values for a process

use anyhow::{Context, Result, anyhow};
use atrace::AtraceTag;
use log::{error, info, warn};
use regex::Regex;
use std::path::Path;
use std::path::PathBuf;

use crate::utils::Process;

#[cfg(not(test))]
use crate::os_api::FsApiImpl as FsApi;
#[cfg(test)]
use crate::os_api::MockFsApi as FsApi;

use crate::os_api::FsApi as _;

pub struct CgroupMemStat {
    pub anon_kilobytes: u32,
    pub file_kilobytes: u32,
}

use crate::utils::FIRST_APPLICATION_UID;

fn read_cgroup_base_path(uid: u32, pid: u32) -> PathBuf {
    let group = if uid < FIRST_APPLICATION_UID { "system" } else { "apps" };
    let cgroup_base = format!("/sys/fs/cgroup/{}/uid_{}/pid_{}/", group, uid, pid);
    PathBuf::from(&cgroup_base)
}

pub fn read_cgroup_memory_stat_path(uid: u32, pid: u32) -> PathBuf {
    let mut base_path_buf = read_cgroup_base_path(uid, pid);
    base_path_buf.push("memory.stat");
    base_path_buf
}

fn read_cgroup_file_as_u64(path: &Path) -> Option<u64> {
    FsApi::read_to_string(path.to_str().unwrap_or(""))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
}

// Read the memory high count from the events file.
pub fn read_memory_high(path: &str) -> Result<u64> {
    atrace::trace_method!(AtraceTag::ActivityManager);
    let stats = FsApi::read_to_string(path).map_err(|e| anyhow::anyhow!(e))?;
    let high_re = Regex::new(r"high\s+(\d+)").context("Failed to compile memory.high regex")?;

    if let Some(captures) = high_re.captures(&stats) {
        let value =
            captures[1].parse::<u64>().context("Found memory.high but failed to parse integer")?;

        Ok(value)
    } else {
        Err(anyhow!("'high' key not found in memory.events file"))
    }
}

pub fn read_cgroup_memory_swap_kb(uid: u32, pid: u32) -> u32 {
    let mut path = read_cgroup_base_path(uid, pid);
    path.push("memory.swap.current");

    match read_cgroup_file_as_u64(&path) {
        Some(bytes) => (bytes / 1024) as u32,
        None => {
            error!("Failed to read swap path");
            0
        }
    }
}

pub fn read_cgroup_memory_high_kb(uid: u32, pid: u32) -> Option<u32> {
    let mut path = read_cgroup_base_path(uid, pid);
    path.push("memory.high");

    read_cgroup_file_as_u64(&path).map(|bytes| (bytes / 1024) as u32)
}

pub fn read_cgroup_memory_current_kb(uid: u32, pid: u32) -> Option<u32> {
    let mut path = read_cgroup_base_path(uid, pid);
    path.push("memory.current");

    read_cgroup_file_as_u64(&path).map(|bytes| (bytes / 1024) as u32)
}

pub fn read_cgroup_memory_stat(uid: u32, pid: u32) -> CgroupMemStat {
    let path = read_cgroup_memory_stat_path(uid, pid);

    let mut stats = CgroupMemStat { anon_kilobytes: 0, file_kilobytes: 0 };

    if let Ok(content) = FsApi::read_to_string(path.to_str().unwrap_or("")) {
        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();

            if parts.len() >= 2 {
                let key = parts[0];
                let value = parts[1].parse::<u64>().unwrap_or(0);
                match key {
                    "anon" => stats.anon_kilobytes = (value / 1024) as u32,
                    "file" => stats.file_kilobytes = (value / 1024) as u32,
                    _ => {}
                }
            }
        }
    }
    stats
}

// Reset the memory.high limit on a process's cgroup to "max" (unlimited).
pub fn reset_memory_high_limit(process: &Process) {
    let path = process.memory_high_path();
    if let Err(e) = FsApi::write(&path, b"max\n") {
        warn!("failed to reset {} for pid_{}: {}", path, process.pid, e);
    } else {
        info!("reset {} to max for pid_{}", path, process.pid);
    }
}
