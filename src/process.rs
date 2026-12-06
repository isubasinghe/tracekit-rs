use std::fs;
use std::mem::MaybeUninit;
use std::time::Duration;

use crate::{CollectError, Collector, CollectorInfo, Kind, Output, Scope, delta};

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct Memory {
    pub rss_start_bytes: u64,
    pub rss_end_bytes: u64,
    pub peak_rss_lifetime_bytes: u64,
    pub peak_rss_in_window_bytes: Option<u64>,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessIo {
    pub read_syscalls: u64,
    pub write_syscalls: u64,
    pub read_syscall_bytes: u64,
    pub write_syscall_bytes: u64,
    pub storage_read_bytes: u64,
    pub storage_write_bytes: u64,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessMetrics {
    pub user_cpu: Duration,
    pub system_cpu: Duration,
    pub minor_faults: u64,
    pub major_faults: u64,
    pub voluntary_context_switches: u64,
    pub involuntary_context_switches: u64,
    pub memory: Option<Memory>,
    pub io: Option<ProcessIo>,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadMetrics {
    pub tid: i32,
    pub cpu_time: Duration,
    pub runqueue_wait: Duration,
    pub minor_faults: u64,
    pub major_faults: u64,
    pub voluntary_context_switches: u64,
    pub involuntary_context_switches: u64,
}

fn field(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        line.strip_prefix(key)?
            .strip_prefix(':')?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })
}

struct RssSnapshot {
    current_bytes: u64,
    peak_bytes: u64,
}

fn rss_snapshot() -> Option<RssSnapshot> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    Some(RssSnapshot {
        current_bytes: field(&status, "VmRSS")? * 1024,
        peak_bytes: field(&status, "VmHWM")? * 1024,
    })
}

pub(crate) const STORAGE_READ_BYTES: usize = 4;
pub(crate) const STORAGE_WRITE_BYTES: usize = 5;

pub(crate) fn io_snapshot() -> Option<[u64; 6]> {
    let io = fs::read_to_string("/proc/self/io").ok()?;
    Some([
        field(&io, "syscr")?,
        field(&io, "syscw")?,
        field(&io, "rchar")?,
        field(&io, "wchar")?,
        field(&io, "read_bytes")?,
        field(&io, "write_bytes")?,
    ])
}

fn rusage() -> Result<libc::rusage, CollectError> {
    let mut usage = MaybeUninit::zeroed();
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { usage.assume_init() })
}

pub(crate) fn user_and_system_cpu_micros() -> Option<(u64, u64)> {
    let usage = rusage().ok()?;
    let micros = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
    Some((micros(usage.ru_utime), micros(usage.ru_stime)))
}

fn cpu_delta(
    end: libc::timeval,
    start: libc::timeval,
    what: &str,
) -> Result<Duration, CollectError> {
    let micros = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
    delta(micros(end), micros(start), what).map(Duration::from_micros)
}

struct ProcessSnapshot {
    usage: libc::rusage,
    rss: Option<RssSnapshot>,
    io: Option<[u64; 6]>,
}

fn process_snapshot() -> Result<ProcessSnapshot, CollectError> {
    Ok(ProcessSnapshot {
        usage: rusage()?,
        rss: rss_snapshot(),
        io: io_snapshot(),
    })
}

#[derive(Default)]
pub(crate) struct ProcessCollector {
    start: Option<ProcessSnapshot>,
}

impl Collector for ProcessCollector {
    fn info(&self) -> CollectorInfo {
        CollectorInfo {
            name: "process".into(),
            scope: Scope::Process,
            kind: Kind::EndpointDelta,
            overhead: "one getrusage and two procfs reads at each boundary, nothing in between"
                .into(),
        }
    }

    fn start(&mut self) -> Result<(), CollectError> {
        self.start = Some(process_snapshot()?);
        Ok(())
    }

    fn stop(&mut self) -> Result<Output, CollectError> {
        let end = process_snapshot()?;
        let start = self.start.take().ok_or_else(not_started)?;
        let count = |end: i64, start: i64, what| delta(end as u64, start as u64, what);
        let memory = start.rss.zip(end.rss).map(|(start, end)| Memory {
            rss_start_bytes: start.current_bytes,
            rss_end_bytes: end.current_bytes,
            peak_rss_lifetime_bytes: end.peak_bytes,
            peak_rss_in_window_bytes: (end.peak_bytes > start.peak_bytes).then_some(end.peak_bytes),
        });
        let io = match start.io.zip(end.io) {
            None => None,
            Some((start, end)) => {
                let d = |i: usize| delta(end[i], start[i], "process io");
                Some(ProcessIo {
                    read_syscalls: d(0)?,
                    write_syscalls: d(1)?,
                    read_syscall_bytes: d(2)?,
                    write_syscall_bytes: d(3)?,
                    storage_read_bytes: d(4)?,
                    storage_write_bytes: d(5)?,
                })
            }
        };
        Ok(Output::Process(ProcessMetrics {
            user_cpu: cpu_delta(end.usage.ru_utime, start.usage.ru_utime, "user cpu")?,
            system_cpu: cpu_delta(end.usage.ru_stime, start.usage.ru_stime, "system cpu")?,
            minor_faults: count(end.usage.ru_minflt, start.usage.ru_minflt, "minor faults")?,
            major_faults: count(end.usage.ru_majflt, start.usage.ru_majflt, "major faults")?,
            voluntary_context_switches: count(
                end.usage.ru_nvcsw,
                start.usage.ru_nvcsw,
                "voluntary switches",
            )?,
            involuntary_context_switches: count(
                end.usage.ru_nivcsw,
                start.usage.ru_nivcsw,
                "involuntary switches",
            )?,
            memory,
            io,
        }))
    }
}

fn not_started() -> CollectError {
    CollectError::Failed("collector stopped before it was started".into())
}

struct ThreadSnapshot {
    run_ns: u64,
    runqueue_wait_ns: u64,
    minor_faults: u64,
    major_faults: u64,
    voluntary_switches: u64,
    involuntary_switches: u64,
}

fn parse_thread_snapshot(schedstat: &str, stat: &str, status: &str) -> Option<ThreadSnapshot> {
    let mut sched = schedstat.split_whitespace().map(|v| v.parse().ok());
    let after_comm: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    Some(ThreadSnapshot {
        run_ns: sched.next()??,
        runqueue_wait_ns: sched.next()??,
        minor_faults: after_comm.get(7)?.parse().ok()?,
        major_faults: after_comm.get(9)?.parse().ok()?,
        voluntary_switches: field(status, "voluntary_ctxt_switches")?,
        involuntary_switches: field(status, "nonvoluntary_ctxt_switches")?,
    })
}

fn thread_snapshot(tid: i32) -> Result<ThreadSnapshot, CollectError> {
    let read = |file: &str| {
        fs::read_to_string(format!("/proc/self/task/{tid}/{file}"))
            .map_err(|e| CollectError::Failed(format!("thread {tid} {file}: {e}")))
    };
    parse_thread_snapshot(&read("schedstat")?, &read("stat")?, &read("status")?)
        .ok_or_else(|| CollectError::Unsupported(format!("thread {tid}: unexpected procfs format")))
}

#[derive(Default)]
pub(crate) struct ThreadCollector {
    tid: i32,
    start: Option<ThreadSnapshot>,
}

impl Collector for ThreadCollector {
    fn info(&self) -> CollectorInfo {
        CollectorInfo {
            name: "thread".into(),
            scope: Scope::Thread(self.tid),
            kind: Kind::EndpointDelta,
            overhead: "three procfs reads at each boundary, nothing in between".into(),
        }
    }

    fn prepare(&mut self) -> Result<(), CollectError> {
        self.tid = unsafe { libc::gettid() };
        Ok(())
    }

    fn start(&mut self) -> Result<(), CollectError> {
        self.start = Some(thread_snapshot(self.tid)?);
        Ok(())
    }

    fn stop(&mut self) -> Result<Output, CollectError> {
        let end = thread_snapshot(self.tid)?;
        let start = self.start.take().ok_or_else(not_started)?;
        Ok(Output::Thread(ThreadMetrics {
            tid: self.tid,
            cpu_time: Duration::from_nanos(delta(end.run_ns, start.run_ns, "thread cpu")?),
            runqueue_wait: Duration::from_nanos(delta(
                end.runqueue_wait_ns,
                start.runqueue_wait_ns,
                "runqueue wait",
            )?),
            minor_faults: delta(end.minor_faults, start.minor_faults, "thread minor faults")?,
            major_faults: delta(end.major_faults, start.major_faults, "thread major faults")?,
            voluntary_context_switches: delta(
                end.voluntary_switches,
                start.voluntary_switches,
                "thread voluntary switches",
            )?,
            involuntary_context_switches: delta(
                end.involuntary_switches,
                start.involuntary_switches,
                "thread involuntary switches",
            )?,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_stat_parsing_survives_spaces_and_parens_in_comm() {
        let stat = "42 (my (odd) name) S 1 2 3 4 5 6 70 8 90 10 11";
        let status = "voluntary_ctxt_switches:\t5\nnonvoluntary_ctxt_switches:\t6\n";
        let snapshot = parse_thread_snapshot("100 200 3", stat, status).unwrap();
        assert_eq!((snapshot.run_ns, snapshot.runqueue_wait_ns), (100, 200));
        assert_eq!((snapshot.minor_faults, snapshot.major_faults), (70, 90));
        assert_eq!(
            (snapshot.voluntary_switches, snapshot.involuntary_switches),
            (5, 6)
        );
    }
}
