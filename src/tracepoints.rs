use std::fs;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use crate::perf::{
    ANY_CPU, ATTR_SIZE_VER0, FLAG_DISABLED, FLAG_INHERIT, IOC_DISABLE, IOC_ENABLE, IOC_RESET,
    PerfEventAttr, attach_to_every_thread, perf_event_open,
};
use crate::{CollectError, Collector, CollectorInfo, Kind, Output, Scope};

const TYPE_TRACEPOINT: u32 = 2;
const EVERY_TASK: i32 = -1;
const TRACEFS_MOUNTS: [&str; 2] = ["/sys/kernel/tracing", "/sys/kernel/debug/tracing"];
const SYSCALL_ENTRY_EVENTS: &str = "syscalls:sys_enter_*";
const SYSCALL_ENTRY_PREFIX: &str = "syscalls:sys_enter_";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EventScope {
    Process,
    System,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct EventCount {
    pub name: String,
    pub count: u64,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct EventCounts {
    pub scope: Scope,
    pub events: Vec<EventCount>,
    pub unavailable: Vec<String>,
}

impl EventCounts {
    pub fn count(&self, name: &str) -> Option<u64> {
        self.events
            .iter()
            .find(|event| event.name == name)
            .map(|event| event.count)
    }

    pub fn total(&self) -> u64 {
        self.events.iter().map(|event| event.count).sum()
    }
}

struct ResolvedEvent {
    name: String,
    id: u64,
}

pub(crate) fn readable_tracefs_events() -> Result<PathBuf, CollectError> {
    TRACEFS_MOUNTS
        .iter()
        .map(|mount| Path::new(mount).join("events"))
        .find(|events| fs::read_dir(events).is_ok())
        .ok_or_else(|| {
            CollectError::PermissionDenied(
                "tracepoint ids under /sys/kernel/tracing/events are not readable by this process; run with CAP_DAC_READ_SEARCH or as root, or have an administrator remount tracefs with mode=755".into(),
            )
        })
}

fn resolve(events_directory: &Path, pattern: &str) -> Vec<ResolvedEvent> {
    let Some((group, name_pattern)) = pattern.split_once(':') else {
        return Vec::new();
    };
    let names: Vec<String> = match name_pattern.strip_suffix('*') {
        None => vec![name_pattern.to_string()],
        Some(prefix) => {
            let mut matching: Vec<String> = fs::read_dir(events_directory.join(group))
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .filter(|name| name.starts_with(prefix))
                .collect();
            matching.sort();
            matching
        }
    };
    names
        .into_iter()
        .filter_map(|name| {
            let id =
                fs::read_to_string(events_directory.join(group).join(&name).join("id")).ok()?;
            Some(ResolvedEvent {
                name: format!("{group}:{name}"),
                id: id.trim().parse().ok()?,
            })
        })
        .collect()
}

struct OpenEvent {
    name: String,
    id: u64,
    counters: Vec<OwnedFd>,
}

fn counter_ioctl(counter: &OwnedFd, request: libc::c_ulong) {
    unsafe { libc::ioctl(counter.as_raw_fd(), request, 0) };
}

fn read_count(counter: &OwnedFd) -> io::Result<u64> {
    let mut count = 0u64;
    let read = unsafe {
        libc::read(
            counter.as_raw_fd(),
            (&raw mut count).cast(),
            size_of::<u64>(),
        )
    };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(count)
}

pub(crate) struct TracepointCollector {
    collector_name: &'static str,
    patterns: Vec<String>,
    scope: EventScope,
    as_output: fn(EventCounts) -> Output,
    events: Vec<OpenEvent>,
    unavailable: Vec<String>,
}

impl TracepointCollector {
    pub(crate) fn syscalls() -> Self {
        Self::new(
            "syscalls",
            vec![SYSCALL_ENTRY_EVENTS.to_string()],
            EventScope::Process,
            Output::Syscalls,
        )
    }

    pub(crate) fn kernel_events(scope: EventScope, patterns: &[&str]) -> Self {
        Self::new(
            "kernel_events",
            patterns.iter().map(|p| p.to_string()).collect(),
            scope,
            Output::KernelEvents,
        )
    }

    fn new(
        collector_name: &'static str,
        patterns: Vec<String>,
        scope: EventScope,
        as_output: fn(EventCounts) -> Output,
    ) -> Self {
        Self {
            collector_name,
            patterns,
            scope,
            as_output,
            events: Vec::new(),
            unavailable: Vec::new(),
        }
    }

    fn open(&self, id: u64, task: i32, cpu: i32) -> io::Result<OwnedFd> {
        let attr = PerfEventAttr {
            type_: TYPE_TRACEPOINT,
            size: ATTR_SIZE_VER0,
            config: id,
            flags: FLAG_DISABLED
                | if self.scope == EventScope::Process {
                    FLAG_INHERIT
                } else {
                    0
                },
            ..Default::default()
        };
        perf_event_open(&attr, task, cpu, None)
    }

    fn open_on(&mut self, task: i32, cpu: i32) -> Result<(), CollectError> {
        for index in 0..self.events.len() {
            match self.open(self.events[index].id, task, cpu) {
                Ok(counter) => self.events[index].counters.push(counter),
                Err(e) => match e.raw_os_error() {
                    Some(libc::ESRCH | libc::ENODEV) => return Ok(()),
                    Some(libc::ENOENT | libc::EOPNOTSUPP | libc::EINVAL) => {}
                    Some(libc::EMFILE | libc::ENFILE) => {
                        return Err(CollectError::Unsupported(format!(
                            "ran out of file descriptors: {} needs one per event per thread ({} events); raise the open-file limit",
                            self.collector_name,
                            self.events.len(),
                        )));
                    }
                    _ => return Err(e.into()),
                },
            }
        }
        Ok(())
    }

    fn shown_name(&self, event: &str) -> String {
        event
            .strip_prefix(SYSCALL_ENTRY_PREFIX)
            .filter(|_| self.collector_name == "syscalls")
            .unwrap_or(event)
            .to_string()
    }
}

impl Collector for TracepointCollector {
    fn info(&self) -> CollectorInfo {
        CollectorInfo {
            name: self.collector_name.into(),
            scope: match self.scope {
                EventScope::Process => Scope::Process,
                EventScope::System => Scope::System,
            },
            kind: Kind::Tracing,
            overhead: "one kernel counter per event per thread (or per CPU when system-wide), incremented in the kernel each time the event fires; while any syscall event is enabled every syscall on the machine takes the kernel's slower traced entry path".into(),
        }
    }

    fn prepare(&mut self) -> Result<(), CollectError> {
        let events_directory = readable_tracefs_events()?;
        for pattern in &self.patterns {
            let resolved = resolve(&events_directory, pattern);
            if resolved.is_empty() {
                self.unavailable.push(pattern.clone());
            }
            self.events
                .extend(resolved.into_iter().map(|event| OpenEvent {
                    name: event.name,
                    id: event.id,
                    counters: Vec::new(),
                }));
        }
        match self.scope {
            EventScope::Process => attach_to_every_thread(|tid| self.open_on(tid, ANY_CPU))?,
            EventScope::System => {
                for cpu in 0..unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) } as i32 {
                    self.open_on(EVERY_TASK, cpu)?;
                }
            }
        }
        let (opened, unopened): (Vec<OpenEvent>, Vec<OpenEvent>) = std::mem::take(&mut self.events)
            .into_iter()
            .partition(|event| !event.counters.is_empty());
        self.unavailable
            .extend(unopened.into_iter().map(|event| event.name));
        self.events = opened;
        if self.events.is_empty() {
            return Err(CollectError::Unsupported(format!(
                "none of the requested events exist on this kernel: {}",
                self.patterns.join(", ")
            )));
        }
        Ok(())
    }

    fn start(&mut self) -> Result<(), CollectError> {
        let counters = || self.events.iter().flat_map(|event| &event.counters);
        counters().for_each(|counter| counter_ioctl(counter, IOC_RESET));
        counters().for_each(|counter| counter_ioctl(counter, IOC_ENABLE));
        Ok(())
    }

    fn stop(&mut self) -> Result<Output, CollectError> {
        self.events
            .iter()
            .flat_map(|event| &event.counters)
            .for_each(|counter| counter_ioctl(counter, IOC_DISABLE));
        let mut events = Vec::new();
        for event in &self.events {
            let mut count = 0;
            for counter in &event.counters {
                count += read_count(counter)?;
            }
            events.push(EventCount {
                name: self.shown_name(&event.name),
                count,
            });
        }
        self.events.clear();
        events.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
        Ok((self.as_output)(EventCounts {
            scope: self.info().scope,
            events,
            unavailable: std::mem::take(&mut self.unavailable),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_resolve_exact_names_and_prefix_wildcards_and_skip_unknown_events() {
        let events = std::env::temp_dir().join(format!("tracekit-tracefs-{}", std::process::id()));
        for (event, id) in [
            ("filemap/mm_filemap_add_to_page_cache", "101"),
            ("filemap/mm_filemap_delete_from_page_cache", "102"),
            ("block/block_rq_issue", "7"),
        ] {
            fs::create_dir_all(events.join(event)).unwrap();
            fs::write(events.join(event).join("id"), format!("{id}\n")).unwrap();
        }
        let ids = |pattern: &str| {
            resolve(&events, pattern)
                .into_iter()
                .map(|e| (e.name, e.id))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids("block:block_rq_issue"),
            vec![("block:block_rq_issue".to_string(), 7)]
        );
        assert_eq!(ids("filemap:*").len(), 2);
        assert_eq!(ids("filemap:mm_filemap_add*")[0].1, 101);
        assert!(ids("sched:sched_switch").is_empty());
        assert!(ids("no-colon").is_empty());
        fs::remove_dir_all(events).unwrap();
    }
}
