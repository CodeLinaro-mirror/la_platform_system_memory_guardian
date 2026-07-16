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

use atrace::AtraceTag;
use inotify::{EventMask, WatchDescriptor};
use log::{LevelFilter, error, info, warn};
use nix::poll::PollTimeout;
use nix::sys::epoll::EpollEvent;
use rand::prelude::*;
use std::error::Error;
use std::fmt;
use std::io;
use std::io::Write;
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use thiserror::Error;

mod config;
use config::Configuration;
use config::Specification;

use rustutils::android::system_properties;

mod os_api;
use os_api::{
    PauseApi, PauseApiImpl, ProcessGroupApi, ProcessGroupApiImpl, SystemPropertiesApi,
    SystemPropertiesApiImpl,
};
mod on_disk_utils;
use crate::on_disk_utils::get_kill_history;

#[cfg(test)]
mod integration_tests;

mod monitored_processes;
use monitored_processes::MonitoredProcess;
use monitored_processes::MonitoredProcesses;

mod memcg_proc_memory_util;
use memcg_proc_memory_util::{
    CgroupMemStat, read_cgroup_memory_current_kb, read_cgroup_memory_high_kb,
    read_cgroup_memory_stat, read_cgroup_memory_swap_kb, read_memory_high, reset_memory_high_limit,
};

mod logging;
use logging::{log_anon_memory_breach, log_threshold_exceeded, log_total_memory_breach};

use statslog_rust::memcg_memory_process_kill_event::KillReason;

mod utils;
use utils::{FIRST_APPLICATION_UID, Process};

mod watcher;
use watcher::Watcher;

#[cfg(not(test))]
const HOLD_BACK_AFTER_SUCCESSFUL_RECLAIM_IN_SECONDS: u32 = 300;
#[cfg(test)]
const HOLD_BACK_AFTER_SUCCESSFUL_RECLAIM_IN_SECONDS: u32 = 1;

const WAIT_FOR_PERFETTO_INVOCATION_IN_SECONDS: u32 = 10;

const KILL_SWITCH_PROPERTY: &str =
    "persist.device_config.memory_management_native_boot.memory_guardian_kill_switch";

fn is_kill_switch_on<SP: SystemPropertiesApi>() -> bool {
    match SP::read(KILL_SWITCH_PROPERTY) {
        Ok(Some(value)) => value.trim().to_lowercase() == "true",
        _ => false,
    }
}

fn check_startup_kill_switch<SP: SystemPropertiesApi, S: PauseApi>() -> bool {
    if is_kill_switch_on::<SP>() {
        warn!("kill switch is on at startup, pmgd will sleep until next boot");
        S::pause();
        true
    } else {
        false
    }
}

// Local error class that collects the different kinds of errors that might be reported.
#[derive(Error, Debug)]
enum MyError {
    #[error("error: not found")]
    NotFound,
    #[error(transparent)]
    IoError(#[from] std::io::Error),
    #[error(transparent)]
    ParseError(#[from] std::num::ParseIntError),
    #[error(transparent)]
    RegexError(#[from] regex::Error),
    #[error("error: {msg}")]
    Application { msg: String },
    #[error("errno")]
    Errno(#[from] nix::errno::Errno),
}

#[derive(PartialEq, Debug)]
enum HighMemoryEventResult {
    KilledDueToHighAnonMemory,
    KilledDueToInsufficientReclaim,
    NoOpDueToInvalidConfigParsing,
    NoOpDueToFailedCgroupRead,
    ReclaimSuccessful,
}

// Type alias for Result with MyError as the fixed error type
type MyResult<T> = std::result::Result<T, MyError>;

// The information required to monitor a process and respond to memory events.
struct TargetMonitor {
    // The path to the cgroups memory.events entry for the process.
    events_path: String,
    // The watch descriptor for the memory.events entry.
    events_wd: WatchDescriptor,
    // The last-seen value of the high memory events.
    high_events: u64,
}

fn main() -> Result<(), Box<dyn Error>> {
    let cmd = std::env::args().nth(1).unwrap_or_default();
    if cmd == "--set-property" {
        let value = if config::is_configured() { "true" } else { "false" };
        system_properties::write("pmgd.configured", value).expect("set system property");
        return Ok(());
    }

    let _init_success = logger::init(
        logger::Config::default().with_tag_on_device("pmgd").with_max_level(LevelFilter::Trace),
    );

    if check_startup_kill_switch::<SystemPropertiesApiImpl, PauseApiImpl>() {
        return Ok(());
    }

    if !pmgd_flags::memory_guardian_enabled() {
        // This is a safe guard to ensure that pmgd runs only when AConfig flag is enabled.  If
        // the process exits, init will just restart it, so the process sleeps forever if it is
        // disabled.
        warn!("pmgd is disabled");
        nix::unistd::pause();
    }

    let mut vendor_config = Configuration::load_config();
    {
        let mut history = get_kill_history().lock().unwrap();
        filter_valid_config_targets(&mut vendor_config, &mut history);
    }
    if vendor_config.targets.is_empty() {
        warn!("The list of config targets is empty");
        nix::unistd::pause();
    }

    // Actually monitor the system.
    #[cfg(unix)]
    if let Err(e) = monitor_processes(&vendor_config) {
        error!("{}", e)
    }

    // Do not exit, because init will just restart the process. Wait for an external event to kill
    // this process.
    info!("waiting to be restarted");
    nix::unistd::pause();

    // The universally-recognized "everything is okay" status
    Ok(())
}

// Monitor the process list.
fn monitor_processes(config: &Configuration) -> MyResult<()> {
    monitor_processes_impl::<SystemPropertiesApiImpl, PauseApiImpl, ProcessGroupApiImpl>(config)
}

fn monitor_processes_impl<SP: SystemPropertiesApi, S: PauseApi, P: ProcessGroupApi>(
    config: &Configuration,
) -> MyResult<()> {
    let mut monitored_processes = MonitoredProcesses::from(config);
    let mut watcher = Watcher::new()?;

    // Buffer for received epoll events.
    let mut events = vec![EpollEvent::empty(); 10];

    // Update the process list once, before the loop.
    monitored_processes.update_processes(&mut watcher);
    if is_kill_switch_on::<SP>() {
        warn!("kill switch is on, tearing down all monitored processes");
        teardown_all_processes(monitored_processes.get_processes_to_update(), &mut watcher);
        S::pause();
        return Ok(());
    }

    if !monitored_processes.any_active() {
        return Ok(());
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| MyError::Application { msg: e.to_string() })?;

    // Buffer to receive the inotify events, hoisted out of the loop.
    let mut buffer = [0u8; 4096];
    // The monitor loop.  Update processes and then wait for events.
    while let Ok(num_events) = watcher.wait(&mut events, PollTimeout::NONE) {
        if is_kill_switch_on::<SP>() {
            warn!("kill switch is on, tearing down all monitored processes");
            teardown_all_processes(monitored_processes.get_processes_to_update(), &mut watcher);
            S::pause();
            return Ok(());
        }

        if num_events > 0 {
            let processes_to_update = monitored_processes.get_processes_to_update();
            let _ = atrace::begin_scoped_event(AtraceTag::ActivityManager, "memory_events");
            if let Ok(events) = watcher.inotify.read_events(&mut buffer) {
                for e in events {
                    memory_event::<P, SP, S>(e, processes_to_update, &mut watcher, &rt);
                }
            }
        }
        monitored_processes.update_processes(&mut watcher);

        if !monitored_processes.any_active() {
            break;
        }
    }

    Ok(())
}

// Reset memory limits and detach watchers.
fn teardown_all_processes(targets: &mut [MonitoredProcess], watcher: &mut Watcher) {
    for t in targets {
        if let Some(p) = &t.process {
            reset_memory_high_limit(p);
        }
        t.detach_process(watcher);
    }
}

// Process a single inotify event.
fn memory_event<P: ProcessGroupApi, SP: SystemPropertiesApi, S: PauseApi>(
    e: inotify::Event<&std::ffi::OsStr>,
    targets: &mut Vec<MonitoredProcess>,
    watcher: &mut Watcher,
    rt: &tokio::runtime::Runtime,
) {
    atrace::trace_method!(AtraceTag::ActivityManager);
    // High-memory events are trigged by a MODIFY event.  Other events are likely process
    // start/stop events.  If this is not a high-memory event, just return.
    if !e.mask.contains(EventMask::MODIFY) {
        return;
    }

    if is_kill_switch_on::<SP>() {
        warn!("kill switch is on, tearing down all monitored processes");
        teardown_all_processes(targets, watcher);
        S::pause();
        return;
    }
    // TODO: Abstract processes.find_process_with_fired_event(fired)
    let fired = e.wd;
    for t in &mut *targets {
        if let Some(proc) = &mut t.monitor {
            if proc.events_wd == fired {
                info!("memory event on {}", t.spec.target_cmd);
                if let Ok(new_high) = read_memory_high(&proc.events_path) {
                    info!(
                        "memory event on {} high is={} was={}",
                        t.spec.target_cmd, new_high, proc.high_events
                    );
                    if new_high > proc.high_events {
                        // Ensure high events are updated
                        proc.high_events = new_high;
                        match rt.block_on(handle_memory_high_event::<P>(t)) {
                            res if res != HighMemoryEventResult::ReclaimSuccessful => {
                                t.detach_process(watcher);
                            }
                            _ => {
                                info!(
                                    "Not Detaching, throttling for {} seconds",
                                    HOLD_BACK_AFTER_SUCCESSFUL_RECLAIM_IN_SECONDS
                                );
                                thread::sleep(Duration::from_secs(
                                    HOLD_BACK_AFTER_SUCCESSFUL_RECLAIM_IN_SECONDS.into(),
                                ));
                            }
                        }
                    } else {
                        warn!("event on {} but no change in high", t.spec.target_cmd);
                    }
                }
            }
        }
    }
}

// Handle a high-memory event.  A heap dump is triggered and the process is killed.  This method
// does nothing if the process has been handled once already.
async fn handle_memory_high_event<P: ProcessGroupApi>(
    monitored_process: &mut MonitoredProcess,
) -> HighMemoryEventResult {
    atrace::trace_method!(AtraceTag::ActivityManager);
    monitored_process.mark_as_handled();

    if let Some(process) = &monitored_process.process {
        let uid = process.uid;
        let target_pid = process.pid;
        let mem_stats = read_cgroup_memory_stat(uid, target_pid);
        let swap_kb = read_cgroup_memory_swap_kb(uid, target_pid);
        let target_cmd = monitored_process.get_target_cmd();

        log_threshold_exceeded(uid as i32, target_cmd, &mem_stats, swap_kb);

        let Some(anon_limit_in_mb) = monitored_process.get_profile_anon_limit() else {
            return HighMemoryEventResult::NoOpDueToInvalidConfigParsing;
        };

        let anon_memory_in_mb = mem_stats.anon_kilobytes / 1024;
        warn!("pid_{} anon_memory {}/{}mb ", target_pid, anon_memory_in_mb, anon_limit_in_mb);
        if anon_memory_in_mb > anon_limit_in_mb {
            warn!(
                "killing pid_{} anon_memory {}mb > limit {}mb",
                target_pid, anon_memory_in_mb, anon_limit_in_mb
            );

            log_and_kill_process::<P>(
                process,
                target_cmd,
                KillReason::AnonMemoryBreach,
                uid,
                &mem_stats,
                swap_kb,
            );
            return HighMemoryEventResult::KilledDueToHighAnonMemory;
        } else {
            let reclaim_time_secs = monitored_process.get_spec_reclaim_wait_time_secs();
            info!("Waiting for memory reclaim for {} seconds", reclaim_time_secs);
            tokio::time::sleep(Duration::from_secs(reclaim_time_secs.into())).await;

            let mem_high_opt = read_cgroup_memory_high_kb(uid, target_pid);
            let mem_curr_opt = read_cgroup_memory_current_kb(uid, target_pid);

            if mem_high_opt.is_none() || mem_curr_opt.is_none() {
                error!("Failed to read cgroup memory values for pid_{}", target_pid);
                return HighMemoryEventResult::NoOpDueToFailedCgroupRead;
            }
            let mem_high = mem_high_opt.unwrap();
            let mem_curr = mem_curr_opt.unwrap();

            if mem_curr >= mem_high {
                warn!("checking if mem_curr {}mb >= mem_high {}mb", mem_curr, mem_high);

                log_and_kill_process::<P>(
                    process,
                    target_cmd,
                    KillReason::AnonMemoryBreach,
                    uid,
                    &mem_stats,
                    swap_kb,
                );
                return HighMemoryEventResult::KilledDueToHighAnonMemory;
            } else {
                info!("Waiting for memory reclaim for {} seconds", reclaim_time_secs);
                tokio::time::sleep(Duration::from_secs(reclaim_time_secs.into())).await;

                let mem_high_opt = read_cgroup_memory_high_kb(uid, target_pid);
                let mem_curr_opt = read_cgroup_memory_current_kb(uid, target_pid);

                if mem_high_opt.is_none() || mem_curr_opt.is_none() {
                    error!("Failed to read cgroup memory values for pid_{}", target_pid);
                    return HighMemoryEventResult::NoOpDueToFailedCgroupRead;
                }
                let mem_high = mem_high_opt.unwrap();
                let mem_curr = mem_curr_opt.unwrap();

                info!("checking if mem_curr {}mb > mem_high {}mb", mem_curr, mem_high);
                if mem_curr >= mem_high {
                    warn!(
                        "killing pid_{} mem_curr {}mb >= mem_high {}mb",
                        target_pid, mem_curr, mem_high
                    );
                    let mem_stats = read_cgroup_memory_stat(uid, target_pid);
                    let swap_kb = read_cgroup_memory_swap_kb(uid, target_pid);

                    log_and_kill_process::<P>(
                        process,
                        target_cmd,
                        KillReason::TotalMemcgMemoryBreach,
                        uid,
                        &mem_stats,
                        swap_kb,
                    );
                    return HighMemoryEventResult::KilledDueToInsufficientReclaim;
                }
            }
        }
    } else {
        return HighMemoryEventResult::NoOpDueToInvalidConfigParsing;
    }
    HighMemoryEventResult::ReclaimSuccessful
}

impl fmt::Display for MonitoredProcess {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if let Some(p) = &self.process { p.fmt(f) } else { self.spec.fmt(f) }
    }
}

// Filter invalid targets:
// - Log a warning for targets with non-system application UIDs (UID >= 10000).
//   Permissions for pmgd are by default for system processes (refer to SELinux pmgd.te for details).
// - Remove targets that have been killed since a device reboot
fn filter_valid_config_targets(
    config: &mut Configuration,
    history: &mut crate::on_disk_utils::MemcgKillHistory,
) {
    config.targets.retain(|target_process| {
        if let Some(uid) = target_process.uid {
            if uid >= FIRST_APPLICATION_UID {
                warn!(
                    "Target {}: UID {} is a non-system application process UID (>= {}). Proceeding with vendor-configured target (refer to SELinux pmgd.te for permissions).",
                    target_process.target_cmd, uid, FIRST_APPLICATION_UID
                );
            }
        }

        let was_killed_since_reboot = history.was_killed_since_reboot(&target_process.target_cmd);

        if was_killed_since_reboot {
            info!("Target {} was killed since reboot, filtering out.", target_process.target_cmd);
        }
        !was_killed_since_reboot
    });
}

// Log memory breach and kill the process
fn log_and_kill_process<P: ProcessGroupApi>(
    process: &Process,
    target_cmd: &str,
    kill_reason: KillReason,
    uid: u32,
    mem_stats: &CgroupMemStat,
    swap_kb: u32,
) {
    match kill_reason {
        KillReason::AnonMemoryBreach => {
            log_anon_memory_breach(uid as i32, target_cmd, mem_stats, swap_kb)
        }
        KillReason::TotalMemcgMemoryBreach => {
            log_total_memory_breach(uid as i32, target_cmd, mem_stats, swap_kb)
        }
        unknown_reason => {
            warn!("unsupported kill reason provided: {}", unknown_reason as i32);
        }
    }
    if let Err(e) = create_perfetto_trace(target_cmd) {
        error!("Failed to create Perfetto trace: {}", e);
    }
    process.kill::<P>();
    record_kill_event(target_cmd);
}

fn create_perfetto_trace(target_cmd: &str) -> io::Result<()> {
    if target_cmd == "system_server" {
        // For system_server, heap dumps are captured asynchronously by Perfetto via telemetry
        // triggered by the kill atom, without guarantee on its end, we wait a generous amount
        // of time. See internal bug b/496121052#comment5.
        thread::sleep(Duration::from_secs(WAIT_FOR_PERFETTO_INVOCATION_IN_SECONDS.into()));
        return Ok(());
    }

    if !pmgd_flags::heap_dump_enabled() {
        return Ok(());
    }

    let trace_template = include_str!("../heap_dump.cfg");

    let random_msb: u32 = rand::rng().random();
    let trace_config = trace_template
        .replace("TARGET_MSB", &random_msb.to_string())
        .replace("TARGET_CMDLINE", target_cmd);

    let args = ["-c", "-", "--txt", "--upload"];

    let mut child = Command::new("/system/bin/perfetto")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write(trace_config.as_bytes()) {
            info!("Failed to write to stdin: {}", e);
        }
        drop(stdin);
    }

    info!("Waiting for perfetto to finish and collecting output...");
    let output = child.wait_with_output()?;

    if output.status.success() {
        let stdout_str = String::from_utf8_lossy(&output.stdout);
        info!("Perfetto command succeeded!");
        info!("--- Perfetto stdout ---\n{}", stdout_str);
    } else {
        let stderr_str = String::from_utf8_lossy(&output.stderr);
        error!("Perfetto command failed with status: {}", output.status);
        error!("--- Perfetto stderr ---\n{}", stderr_str);
    }
    Ok(())
}

fn record_kill_event(process_name: &str) {
    let mut history = get_kill_history().lock().unwrap();
    history.record_kill_event(process_name);
    if let Err(e) = history.save() {
        error!("Failed to persist kill history: {}", e);
    }
}
