use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

use crate::{CollectError, Collector, CollectorInfo, Kind, Output, Scope};

const CYCLES: usize = 0;
const INSTRUCTIONS: usize = 1;
const LLC_REFERENCES: usize = 2;
const LLC_MISSES: usize = 3;
const BRANCHES: usize = 4;
const BRANCH_MISSES: usize = 5;
const RATIO_GROUPS: [[usize; 2]; 3] = [
    [CYCLES, INSTRUCTIONS],
    [LLC_REFERENCES, LLC_MISSES],
    [BRANCHES, BRANCH_MISSES],
];

const TYPE_HARDWARE: u32 = 0;
pub(crate) const ATTR_SIZE_VER0: u32 = 64;
#[cfg(feature = "sampling")]
pub(crate) const ATTR_SIZE_VER5: u32 = 112;
const READ_TIME_ENABLED_RUNNING_GROUP: u64 = 1 | 2 | 8;
pub(crate) const FLAG_DISABLED: u64 = 1;
pub(crate) const FLAG_INHERIT: u64 = 1 << 1;
pub(crate) const FLAG_EXCLUDE_KERNEL: u64 = 1 << 5;
pub(crate) const FLAG_EXCLUDE_HV: u64 = 1 << 6;
const OPEN_CLOEXEC: libc::c_ulong = 8;
pub(crate) const IOC_ENABLE: libc::c_ulong = 0x2400;
pub(crate) const IOC_DISABLE: libc::c_ulong = 0x2401;
pub(crate) const IOC_RESET: libc::c_ulong = 0x2403;
const IOC_WHOLE_GROUP: libc::c_int = 1;

#[repr(C)]
#[derive(Default)]
pub(crate) struct PerfEventAttr {
    pub(crate) type_: u32,
    pub(crate) size: u32,
    pub(crate) config: u64,
    pub(crate) sample_period_or_freq: u64,
    pub(crate) sample_type: u64,
    pub(crate) read_format: u64,
    pub(crate) flags: u64,
    pub(crate) wakeup_events: u32,
    pub(crate) bp_type: u32,
    pub(crate) config1: u64,
    pub(crate) config2: u64,
    pub(crate) branch_sample_type: u64,
    pub(crate) sample_regs_user: u64,
    pub(crate) sample_stack_user: u32,
    pub(crate) clockid: i32,
    pub(crate) sample_regs_intr: u64,
    pub(crate) aux_watermark: u32,
    pub(crate) sample_max_stack: u16,
    pub(crate) reserved: u16,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CounterScope {
    CallingThread,
    Process,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Count {
    pub raw: u64,
    pub scaled: u64,
    pub time_enabled: Duration,
    pub time_running: Duration,
}

impl Count {
    fn add(&mut self, raw: u64, enabled_ns: u64, running_ns: u64) {
        self.raw += raw;
        self.scaled += scale(raw, enabled_ns, running_ns);
        self.time_enabled += Duration::from_nanos(enabled_ns);
        self.time_running += Duration::from_nanos(running_ns);
    }

    pub fn coverage(&self) -> f64 {
        if self.time_enabled.is_zero() {
            return 1.0;
        }
        self.time_running.as_secs_f64() / self.time_enabled.as_secs_f64()
    }
}

fn scale(raw: u64, enabled_ns: u64, running_ns: u64) -> u64 {
    if running_ns == 0 {
        return 0;
    }
    (raw as u128 * enabled_ns as u128 / running_ns as u128) as u64
}

fn ratio(numerator: &Option<Count>, denominator: &Option<Count>) -> Option<f64> {
    let (n, d) = (numerator.as_ref()?, denominator.as_ref()?);
    (d.scaled > 0).then(|| n.scaled as f64 / d.scaled as f64)
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct CpuCounters {
    pub scope: Scope,
    pub kernel_included: bool,
    pub threads_attached_at_start: usize,
    pub cycles: Option<Count>,
    pub instructions: Option<Count>,
    pub llc_references: Option<Count>,
    pub llc_misses: Option<Count>,
    pub branches: Option<Count>,
    pub branch_misses: Option<Count>,
}

impl CpuCounters {
    pub fn instructions_per_cycle(&self) -> Option<f64> {
        ratio(&self.instructions, &self.cycles)
    }

    pub fn llc_miss_ratio(&self) -> Option<f64> {
        ratio(&self.llc_misses, &self.llc_references)
    }

    pub fn branch_miss_ratio(&self) -> Option<f64> {
        ratio(&self.branch_misses, &self.branches)
    }
}

struct Group {
    ratio_group: usize,
    leader: OwnedFd,
    _sibling: Option<OwnedFd>,
}

pub(crate) const ANY_CPU: i32 = -1;

pub(crate) fn perf_event_open(
    attr: &PerfEventAttr,
    tid: i32,
    cpu: i32,
    leader: Option<&OwnedFd>,
) -> io::Result<OwnedFd> {
    let group_fd = leader.map_or(-1, |fd| fd.as_raw_fd());
    let fd = unsafe {
        libc::syscall(
            libc::SYS_perf_event_open,
            attr,
            tid,
            cpu,
            group_fd,
            OPEN_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn group_ioctl(group: &Group, request: libc::c_ulong) -> io::Result<()> {
    match unsafe { libc::ioctl(group.leader.as_raw_fd(), request, IOC_WHOLE_GROUP) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub(crate) fn process_tids() -> io::Result<Vec<i32>> {
    Ok(fs::read_dir("/proc/self/task")?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect())
}

pub(crate) fn attach_to_every_thread(
    mut attach: impl FnMut(i32) -> Result<(), CollectError>,
) -> Result<(), CollectError> {
    let mut seen = BTreeSet::new();
    loop {
        let unseen: Vec<i32> = process_tids()?
            .into_iter()
            .filter(|tid| !seen.contains(tid))
            .collect();
        if unseen.is_empty() {
            return Ok(());
        }
        for tid in unseen {
            seen.insert(tid);
            attach(tid)?;
        }
    }
}

pub(crate) struct PerfCollector {
    scope: CounterScope,
    calling_tid: i32,
    exclude_kernel: bool,
    threads_attached: usize,
    groups: Vec<Group>,
}

impl PerfCollector {
    pub(crate) fn new(scope: CounterScope) -> Self {
        Self {
            scope,
            calling_tid: 0,
            exclude_kernel: false,
            threads_attached: 0,
            groups: Vec::new(),
        }
    }

    fn open(&mut self, event: usize, tid: i32, leader: Option<&OwnedFd>) -> io::Result<OwnedFd> {
        let attr = |exclude_kernel: bool| PerfEventAttr {
            type_: TYPE_HARDWARE,
            size: ATTR_SIZE_VER0,
            config: event as u64,
            read_format: READ_TIME_ENABLED_RUNNING_GROUP,
            flags: FLAG_EXCLUDE_HV
                | if leader.is_none() { FLAG_DISABLED } else { 0 }
                | if self.scope == CounterScope::Process {
                    FLAG_INHERIT
                } else {
                    0
                }
                | if exclude_kernel {
                    FLAG_EXCLUDE_KERNEL
                } else {
                    0
                },
            ..Default::default()
        };
        match perf_event_open(&attr(self.exclude_kernel), tid, ANY_CPU, leader) {
            Err(e) if !self.exclude_kernel && e.kind() == io::ErrorKind::PermissionDenied => {
                let user_only = perf_event_open(&attr(true), tid, ANY_CPU, leader)?;
                self.exclude_kernel = true;
                Ok(user_only)
            }
            outcome => outcome,
        }
    }

    fn attach(&mut self, tid: i32) -> Result<bool, CollectError> {
        for (ratio_group, [leader_event, sibling_event]) in RATIO_GROUPS.into_iter().enumerate() {
            let leader = match self.open(leader_event, tid, None) {
                Ok(fd) => fd,
                Err(e) => match e.raw_os_error() {
                    Some(libc::ESRCH) => return Ok(false),
                    Some(libc::ENOENT | libc::EOPNOTSUPP | libc::ENODEV) => continue,
                    _ => return Err(e.into()),
                },
            };
            let sibling = self.open(sibling_event, tid, Some(&leader)).ok();
            self.groups.push(Group {
                ratio_group,
                leader,
                _sibling: sibling,
            });
        }
        Ok(true)
    }

    fn target_tids(&self) -> io::Result<Vec<i32>> {
        match self.scope {
            CounterScope::CallingThread => Ok(vec![self.calling_tid]),
            CounterScope::Process => process_tids(),
        }
    }
}

impl Collector for PerfCollector {
    fn info(&self) -> CollectorInfo {
        CollectorInfo {
            name: "cpu_counters".into(),
            scope: match self.scope {
                CounterScope::CallingThread => Scope::Thread(self.calling_tid),
                CounterScope::Process => Scope::Process,
            },
            kind: Kind::EndpointDelta,
            overhead: "one ioctl per event group per attached thread at each boundary; counting itself is done by the PMU".into(),
        }
    }

    fn prepare(&mut self) -> Result<(), CollectError> {
        self.calling_tid = unsafe { libc::gettid() };
        let mut seen = BTreeSet::new();
        loop {
            let unseen: Vec<i32> = self
                .target_tids()?
                .into_iter()
                .filter(|tid| !seen.contains(tid))
                .collect();
            if unseen.is_empty() {
                break;
            }
            for tid in unseen {
                seen.insert(tid);
                self.threads_attached += self.attach(tid)? as usize;
            }
        }
        if self.groups.is_empty() {
            return Err(CollectError::Unsupported(
                "no hardware events available on this machine".into(),
            ));
        }
        Ok(())
    }

    fn start(&mut self) -> Result<(), CollectError> {
        for group in &self.groups {
            group_ioctl(group, IOC_RESET)?;
        }
        for group in &self.groups {
            group_ioctl(group, IOC_ENABLE)?;
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<Output, CollectError> {
        for group in &self.groups {
            group_ioctl(group, IOC_DISABLE)?;
        }
        let mut totals: [Option<Count>; 6] = Default::default();
        for group in &self.groups {
            let mut reading = [0u64; 5];
            let read = unsafe {
                libc::read(
                    group.leader.as_raw_fd(),
                    reading.as_mut_ptr().cast(),
                    size_of_val(&reading),
                )
            };
            if read < 0 {
                return Err(io::Error::last_os_error().into());
            }
            let [event_count, enabled_ns, running_ns, values @ ..] = reading;
            for (position, raw) in values.into_iter().take(event_count as usize).enumerate() {
                let event = RATIO_GROUPS[group.ratio_group][position];
                totals[event]
                    .get_or_insert_default()
                    .add(raw, enabled_ns, running_ns);
            }
        }
        self.groups.clear();
        let [
            cycles,
            instructions,
            llc_references,
            llc_misses,
            branches,
            branch_misses,
        ] = totals;
        Ok(Output::Cpu(CpuCounters {
            scope: self.info().scope,
            kernel_included: !self.exclude_kernel,
            threads_attached_at_start: self.threads_attached,
            cycles,
            instructions,
            llc_references,
            llc_misses,
            branches,
            branch_misses,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiplexed_counts_scale_up_and_unscheduled_ones_stay_zero() {
        assert_eq!(scale(100, 10, 5), 200);
        assert_eq!(scale(100, 10, 10), 100);
        assert_eq!(scale(0, 10, 0), 0);
        let mut count = Count::default();
        count.add(100, 10, 5);
        assert_eq!(count.coverage(), 0.5);
    }
}
