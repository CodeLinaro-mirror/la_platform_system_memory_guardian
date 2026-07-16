// Copyright 2026, The Android Open Source Project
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

#[cfg(test)]
mod tests {
    use crate::config::Specification;
    use crate::os_api::{
        FsApi, FsApiImpl, MockFsApi, MockPauseApi, MockProcessGroupApi, MockSystemPropertiesApi,
        SystemPropertiesApi, SystemPropertiesApiImpl,
    };
    use crate::utils::Process;
    use std::ffi::OsString;
    use std::io;

    #[test]
    fn test_process_discovery_mocked() {
        let read_dir_ctx = MockFsApi::read_dir_context();
        read_dir_ctx.expect().returning(|path| {
            if path == "/proc" {
                let vec = vec![OsString::from("1234"), OsString::from("5678")];
                Ok(Box::new(vec.into_iter().map(Ok))
                    as Box<dyn Iterator<Item = io::Result<OsString>>>)
            } else {
                let vec: Vec<OsString> = vec![];
                Ok(Box::new(vec.into_iter().map(Ok))
                    as Box<dyn Iterator<Item = io::Result<OsString>>>)
            }
        });

        let get_uid_ctx = MockFsApi::get_uid_context();
        get_uid_ctx.expect().returning(|path| {
            if path == "/proc/1234" {
                Ok(1000)
            } else if path == "/proc/5678" {
                Ok(2000)
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "not found"))
            }
        });

        let read_into_string_ctx = MockFsApi::read_into_string_context();
        read_into_string_ctx.expect().returning(|path, buf| {
            if path == "/proc/1234/cmdline" {
                buf.clear();
                buf.push_str("system_server\0");
                Ok(())
            } else if path == "/proc/5678/cmdline" {
                buf.clear();
                buf.push_str("com.android.systemui\0");
                Ok(())
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "not found"))
            }
        });

        let spec = Specification {
            target_cmd: "system_server".to_string(),
            uid: Some(1000),
            reclaim_wait_time_secs: 5,
            profile_info: crate::config::ProfileConfig::Both {
                mem_limit_profile: "SystemServerMemoryHighLimit".to_string(),
                additional_task_profiles: None,
                anon_limit_in_mb: 500,
            },
        };

        let process = Process::from(&spec).unwrap();
        assert_eq!(process.pid, 1234);
        assert_eq!(process.uid, 1000);
    }

    #[tokio::test]
    async fn test_handle_memory_high_event_kill_success_kill_due_to_high_anon_memory() {
        let read_into_string_ctx = MockFsApi::read_into_string_context();
        read_into_string_ctx.expect().returning(|path, buf| {
            if path.contains("cmdline") {
                buf.clear();
                buf.push_str("test_process");
                Ok(())
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "not found"))
            }
        });

        let read_to_string_ctx = MockFsApi::read_to_string_context();
        read_to_string_ctx.expect().returning(|path| {
            if path.contains("memory.stat") {
                Ok("anon 104857600\nfile 0\n".to_string()) // 100MB
            } else if path.contains("memory.swap.current") {
                Ok("0\n".to_string())
            } else if path.contains("memory.high") {
                Ok("52428800\n".to_string()) // 50MB
            } else if path.contains("memory.current") {
                Ok("104857600\n".to_string()) // 100MB
            } else {
                Ok("0\n".to_string())
            }
        });

        let read_dir_ctx = MockFsApi::read_dir_context();
        read_dir_ctx.expect().returning(|path| {
            if path == "/proc" {
                let vec = vec![OsString::from("1234")];
                Ok(Box::new(vec.into_iter().map(Ok))
                    as Box<dyn Iterator<Item = io::Result<OsString>>>)
            } else {
                let vec: Vec<OsString> = vec![];
                Ok(Box::new(vec.into_iter().map(Ok))
                    as Box<dyn Iterator<Item = io::Result<OsString>>>)
            }
        });

        let get_uid_ctx = MockFsApi::get_uid_context();
        get_uid_ctx.expect().returning(|_path| Ok(1000));

        // Setup mock for process group operations
        let kill_ctx = MockProcessGroupApi::kill_process_group_context();
        kill_ctx.expect().times(1).returning(|_uid, _pid, _signal| Ok(()));

        // Create Specification
        let spec = Specification {
            target_cmd: "test_process".to_string(),
            uid: Some(1000),
            reclaim_wait_time_secs: 1,
            profile_info: crate::config::ProfileConfig::Both {
                mem_limit_profile: "TestProfile".to_string(),
                additional_task_profiles: None,
                anon_limit_in_mb: 50,
            },
        };

        let process = Process::from(&spec).unwrap();
        let mut monitored_process = crate::MonitoredProcess {
            spec,
            process: Some(process),
            monitor: None,
            found: true,
            handled: false,
            ignore: false,
        };

        let result =
            crate::handle_memory_high_event::<MockProcessGroupApi>(&mut monitored_process).await;

        assert_eq!(result, crate::HighMemoryEventResult::KilledDueToHighAnonMemory);
    }

    #[test]
    fn test_assign_profile_with_additional_task_profiles() {
        let read_dir_ctx = MockFsApi::read_dir_context();
        read_dir_ctx.expect().returning(|path| {
            if path == "/proc" {
                let vec = vec![OsString::from("1234")];
                Ok(Box::new(vec.into_iter().map(Ok))
                    as Box<dyn Iterator<Item = io::Result<OsString>>>)
            } else {
                let vec: Vec<OsString> = vec![];
                Ok(Box::new(vec.into_iter().map(Ok))
                    as Box<dyn Iterator<Item = io::Result<OsString>>>)
            }
        });

        let get_uid_ctx = MockFsApi::get_uid_context();
        get_uid_ctx.expect().returning(|_path| Ok(1000));

        let read_into_string_ctx = MockFsApi::read_into_string_context();
        read_into_string_ctx.expect().returning(|path, buf| {
            if path == "/proc/1234/cmdline" {
                buf.clear();
                buf.push_str("test_process\0");
                Ok(())
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "not found"))
            }
        });

        let set_profiles_ctx = MockProcessGroupApi::set_process_profiles_context();
        let call_count = std::sync::atomic::AtomicUsize::new(0);
        set_profiles_ctx.expect().times(3).returning(move |uid, pid, profiles| {
            let count = call_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(uid, 1000);
            assert_eq!(pid, 1234);
            match count {
                0 => assert_eq!(profiles, vec!["TestProfile".to_string()]),
                1 => assert_eq!(profiles, vec!["TaskA".to_string()]),
                2 => assert_eq!(profiles, vec!["TaskB".to_string()]),
                _ => panic!("Unexpected call"),
            }
            Ok(())
        });

        let spec = Specification {
            target_cmd: "test_process".to_string(),
            uid: Some(1000),
            reclaim_wait_time_secs: 5,
            profile_info: crate::config::ProfileConfig::Both {
                mem_limit_profile: "TestProfile".to_string(),
                additional_task_profiles: Some(vec!["TaskA".to_string(), "TaskB".to_string()]),
                anon_limit_in_mb: 50,
            },
        };

        let process = Process::from(&spec).unwrap();
        let success = process.assign_profile::<MockProcessGroupApi>(&spec);
        assert!(success);
    }

    #[test]
    fn test_filter_valid_config_targets() {
        use crate::config::Configuration;
        use crate::config::ProfileConfig;
        use crate::on_disk_utils::MemcgKillHistory;

        let system_process = Specification {
            target_cmd: "system_server".to_string(),
            uid: Some(1000),
            reclaim_wait_time_secs: 5,
            profile_info: ProfileConfig::Both {
                mem_limit_profile: "SystemServerMemoryHighLimit".to_string(),
                additional_task_profiles: None,
                anon_limit_in_mb: 500,
            },
        };

        let dynamic_app_process = Specification {
            target_cmd: "com.android.systemui".to_string(),
            uid: None,
            reclaim_wait_time_secs: 5,
            profile_info: ProfileConfig::Both {
                mem_limit_profile: "SystemUIMemoryHighLimit".to_string(),
                additional_task_profiles: None,
                anon_limit_in_mb: 288,
            },
        };

        let non_system_process = Specification {
            target_cmd: "com.android.untrusted_app".to_string(),
            uid: Some(10000),
            reclaim_wait_time_secs: 5,
            profile_info: ProfileConfig::Both {
                mem_limit_profile: "UntrustedAppMemoryLimit".to_string(),
                additional_task_profiles: None,
                anon_limit_in_mb: 200,
            },
        };

        let global_system_process = Specification {
            target_cmd: "global_system_daemon".to_string(),
            uid: None,
            reclaim_wait_time_secs: 5,
            profile_info: ProfileConfig::Both {
                mem_limit_profile: "GlobalSystemDaemonLimit".to_string(),
                additional_task_profiles: None,
                anon_limit_in_mb: 100,
            },
        };

        let killed_system_process = Specification {
            target_cmd: "killed_system_server".to_string(),
            uid: Some(1000),
            reclaim_wait_time_secs: 5,
            profile_info: ProfileConfig::Both {
                mem_limit_profile: "KilledSystemServerLimit".to_string(),
                additional_task_profiles: None,
                anon_limit_in_mb: 300,
            },
        };

        let mut config = Configuration {
            targets: vec![
                system_process.clone(),
                dynamic_app_process.clone(),
                non_system_process.clone(),
                global_system_process.clone(),
                killed_system_process.clone(),
            ],
        };

        let mut history = MemcgKillHistory::new();
        history.record_kill_event("killed_system_server");

        crate::filter_valid_config_targets(&mut config, &mut history);

        assert_eq!(config.targets.len(), 4);
        assert!(config.targets.contains(&system_process));
        assert!(config.targets.contains(&dynamic_app_process));
        assert!(config.targets.contains(&non_system_process));
        assert!(config.targets.contains(&global_system_process));
        assert!(!config.targets.contains(&killed_system_process));
    }

    #[test]
    fn test_memory_event_throttling_does_not_panic_outside_runtime() {
        let sys_props_ctx = MockSystemPropertiesApi::read_context();
        sys_props_ctx.expect().returning(|_| Ok(Some("false".to_string())));

        let read_to_string_ctx = MockFsApi::read_to_string_context();
        read_to_string_ctx.expect().returning(|path| {
            if path.contains("memory.events") {
                Ok("high 10\n".to_string())
            } else if path.contains("memory.stat") {
                Ok("anon 104857600\nfile 0\n".to_string())
            } else if path.contains("memory.swap.current") {
                Ok("0\n".to_string())
            } else if path.contains("memory.high") {
                Ok("209715200\n".to_string())
            } else if path.contains("memory.current") {
                Ok("104857600\n".to_string())
            } else {
                Ok("0\n".to_string())
            }
        });

        let read_into_string_ctx = MockFsApi::read_into_string_context();
        read_into_string_ctx.expect().returning(|path, buf| {
            if path.contains("cmdline") {
                buf.clear();
                buf.push_str("test_process");
                Ok(())
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "not found"))
            }
        });

        let read_dir_ctx = MockFsApi::read_dir_context();
        read_dir_ctx.expect().returning(|path| {
            if path == "/proc" {
                let vec = vec![OsString::from("1234")];
                Ok(Box::new(vec.into_iter().map(Ok))
                    as Box<dyn Iterator<Item = io::Result<OsString>>>)
            } else {
                let vec: Vec<OsString> = vec![];
                Ok(Box::new(vec.into_iter().map(Ok))
                    as Box<dyn Iterator<Item = io::Result<OsString>>>)
            }
        });

        let get_uid_ctx = MockFsApi::get_uid_context();
        get_uid_ctx.expect().returning(|_path| Ok(1000));

        let kill_ctx = MockProcessGroupApi::kill_process_group_context();
        kill_ctx.expect().times(0);

        let inotify = inotify::Inotify::init().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let temp_file = temp_dir.path().join("memory.events");
        std::fs::write(&temp_file, "high 10\n").unwrap();
        let wd = inotify.watches().add(&temp_file, inotify::WatchMask::MODIFY).unwrap();

        let event = inotify::Event {
            wd: wd.clone(),
            mask: inotify::EventMask::MODIFY,
            cookie: 0,
            name: None,
        };

        let spec = Specification {
            target_cmd: "test_process".to_string(),
            uid: Some(1000),
            reclaim_wait_time_secs: 1,
            profile_info: crate::config::ProfileConfig::Both {
                mem_limit_profile: "TestProfile".to_string(),
                additional_task_profiles: None,
                anon_limit_in_mb: 200,
            },
        };

        let process = Process::from(&spec).unwrap();
        let monitored_process = crate::MonitoredProcess {
            spec,
            process: Some(process),
            monitor: Some(crate::TargetMonitor {
                events_path: temp_file.to_str().unwrap().to_string(),
                events_wd: wd,
                high_events: 5,
            }),
            found: true,
            handled: false,
            ignore: false,
        };

        let mut targets = vec![monitored_process];
        let mut watcher = crate::Watcher::new().unwrap();

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::memory_event::<MockProcessGroupApi, MockSystemPropertiesApi, MockPauseApi>(
                event,
                &mut targets,
                &mut watcher,
                &rt,
            );
        }));

        assert!(
            result.is_ok(),
            "memory_event panicked! Probably because tokio::time::sleep was invoked outside a runtime context."
        );
    }

    #[test]
    fn test_process_memory_high_path() {
        let process =
            Process { pid: 1234, uid: 1000, cmd_path: "/proc/1234/cmdline".to_string(), pfd: None };
        assert_eq!(
            process.memory_high_path(),
            "/sys/fs/cgroup/system/uid_1000/pid_1234/memory.high"
        );
    }

    #[test]
    fn test_reset_memory_high_limit_success() {
        let write_ctx = MockFsApi::write_context();
        write_ctx.expect().times(1).returning(|path, contents| {
            assert_eq!(path, "/sys/fs/cgroup/system/uid_1000/pid_1234/memory.high");
            assert_eq!(contents, b"max\n");
            Ok(())
        });

        let process =
            Process { pid: 1234, uid: 1000, cmd_path: "/proc/1234/cmdline".to_string(), pfd: None };

        crate::memcg_proc_memory_util::reset_memory_high_limit(&process);
    }

    #[test]
    fn test_reset_memory_high_limit_failure() {
        let write_ctx = MockFsApi::write_context();
        write_ctx.expect().times(1).returning(|_path, _contents| {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied"))
        });

        let process =
            Process { pid: 1234, uid: 1000, cmd_path: "/proc/1234/cmdline".to_string(), pfd: None };

        crate::memcg_proc_memory_util::reset_memory_high_limit(&process);
    }

    #[test]
    fn test_teardown_all_processes() {
        let write_ctx = MockFsApi::write_context();
        write_ctx.expect().times(1).returning(|_path, _contents| Ok(()));

        let spec = Specification {
            target_cmd: "test_process".to_string(),
            uid: Some(1000),
            reclaim_wait_time_secs: 1,
            profile_info: crate::config::ProfileConfig::Both {
                mem_limit_profile: "TestProfile".to_string(),
                additional_task_profiles: None,
                anon_limit_in_mb: 50,
            },
        };

        let process =
            Process { pid: 1234, uid: 1000, cmd_path: "/proc/1234/cmdline".to_string(), pfd: None };

        let monitored_process = crate::MonitoredProcess {
            spec,
            process: Some(process),
            monitor: None,
            found: true,
            handled: false,
            ignore: false,
        };

        let mut targets = vec![monitored_process];
        let mut watcher = crate::Watcher::new().unwrap();

        crate::teardown_all_processes(&mut targets, &mut watcher);

        assert!(targets[0].monitor.is_none());
    }

    #[test]
    fn test_is_kill_switch_on_branches() {
        let sys_props_ctx = MockSystemPropertiesApi::read_context();
        let call_count = std::sync::atomic::AtomicUsize::new(0);
        sys_props_ctx.expect().times(4).returning(move |_key| {
            let count = call_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match count {
                0 => Ok(Some("true".to_string())),
                1 => Ok(Some("  TrUe \n".to_string())),
                2 => Ok(Some("false".to_string())),
                3 => Ok(Some("other_val".to_string())),
                _ => Ok(None),
            }
        });

        assert!(crate::is_kill_switch_on::<MockSystemPropertiesApi>());
        assert!(crate::is_kill_switch_on::<MockSystemPropertiesApi>());
        assert!(!crate::is_kill_switch_on::<MockSystemPropertiesApi>());
        assert!(!crate::is_kill_switch_on::<MockSystemPropertiesApi>());
    }

    #[test]
    fn test_check_startup_kill_switch_on() {
        let sys_props_ctx = MockSystemPropertiesApi::read_context();
        sys_props_ctx.expect().times(1).returning(|_| Ok(Some("true".to_string())));

        let pause_ctx = MockPauseApi::pause_context();
        pause_ctx.expect().times(1).returning(|| ());

        let is_on = crate::check_startup_kill_switch::<MockSystemPropertiesApi, MockPauseApi>();
        assert!(is_on);
    }

    #[test]
    fn test_check_startup_kill_switch_off() {
        let sys_props_ctx = MockSystemPropertiesApi::read_context();
        sys_props_ctx.expect().times(1).returning(|_| Ok(Some("false".to_string())));

        let pause_ctx = MockPauseApi::pause_context();
        pause_ctx.expect().times(0);

        let is_on = crate::check_startup_kill_switch::<MockSystemPropertiesApi, MockPauseApi>();
        assert!(!is_on);
    }

    #[test]
    fn test_monitor_processes_kill_switch_on() {
        let sys_props_ctx = MockSystemPropertiesApi::read_context();
        sys_props_ctx.expect().returning(|_| Ok(Some("true".to_string())));

        let pause_ctx = MockPauseApi::pause_context();
        pause_ctx.expect().times(1).returning(|| ());

        let read_dir_ctx = MockFsApi::read_dir_context();
        read_dir_ctx.expect().returning(|path| {
            if path == "/proc" {
                let vec = vec![OsString::from("1234")];
                Ok(Box::new(vec.into_iter().map(Ok))
                    as Box<dyn Iterator<Item = io::Result<OsString>>>)
            } else {
                let vec: Vec<OsString> = vec![];
                Ok(Box::new(vec.into_iter().map(Ok))
                    as Box<dyn Iterator<Item = io::Result<OsString>>>)
            }
        });

        let get_uid_ctx = MockFsApi::get_uid_context();
        get_uid_ctx.expect().returning(|_| Ok(1000));

        let read_into_string_ctx = MockFsApi::read_into_string_context();
        read_into_string_ctx.expect().returning(|path, buf| {
            if path == "/proc/1234/cmdline" {
                buf.clear();
                buf.push_str("test_process\0");
                Ok(())
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "not found"))
            }
        });

        let write_ctx = MockFsApi::write_context();
        write_ctx.expect().returning(|_, _| Ok(()));

        let spec = Specification {
            target_cmd: "test_process".to_string(),
            uid: Some(1000),
            reclaim_wait_time_secs: 1,
            profile_info: crate::config::ProfileConfig::Both {
                mem_limit_profile: "TestProfile".to_string(),
                additional_task_profiles: None,
                anon_limit_in_mb: 50,
            },
        };

        let config = crate::Configuration { targets: vec![spec] };

        let res = crate::monitor_processes_impl::<
            MockSystemPropertiesApi,
            MockPauseApi,
            MockProcessGroupApi,
        >(&config);

        assert!(res.is_ok());
    }

    #[test]
    fn test_system_properties_api_impl() {
        let res = SystemPropertiesApiImpl::read("test.key");
        assert!(res.is_ok());
    }

    #[test]
    fn test_fs_api_impl_write() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("test_write.txt");
        let res = FsApiImpl::write(file_path.to_str().unwrap(), b"test content");
        assert!(res.is_ok());
        assert_eq!(std::fs::read_to_string(file_path).unwrap(), "test content");
    }
}
