use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::blockdev::{self, DeviceMetrics, DeviceStat};
use crate::process::{
    STORAGE_READ_BYTES, STORAGE_WRITE_BYTES, io_snapshot, user_and_system_cpu_micros,
};
use crate::{CollectError, Collector, CollectorInfo, Kind, Output, Scope};

const MICROS_PER_SECOND: f64 = 1e6;
const NANOS_PER_SECOND: f64 = 1e9;

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineSample {
    pub start_offset: Duration,
    pub end_offset: Duration,
    pub process_user_cores: Option<f64>,
    pub process_system_cores: Option<f64>,
    pub process_runqueue_wait_cores: Option<f64>,
    pub process_storage_read_bytes_per_second: Option<f64>,
    pub process_storage_write_bytes_per_second: Option<f64>,
    pub system_io_stall_fraction: Option<f64>,
    pub system_cpu_stall_fraction: Option<f64>,
    pub devices: Vec<DeviceMetrics>,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct Timeline {
    pub requested_interval: Duration,
    pub samples: Vec<TimelineSample>,
}

struct Snapshot {
    at: Instant,
    user_and_system_cpu_micros: Option<(u64, u64)>,
    runqueue_wait_ns: Option<u64>,
    process_io: Option<[u64; 6]>,
    io_stall_micros: Option<u64>,
    cpu_stall_micros: Option<u64>,
    devices: Vec<Option<DeviceStat>>,
}

fn runqueue_wait_ns_of_live_threads() -> Option<u64> {
    let waits = fs::read_dir("/proc/self/task").ok()?.filter_map(|entry| {
        let schedstat = fs::read_to_string(entry.ok()?.path().join("schedstat")).ok()?;
        schedstat.split_whitespace().nth(1)?.parse::<u64>().ok()
    });
    Some(waits.sum())
}

fn some_task_stalled_micros(resource: &str) -> Option<u64> {
    let pressure = fs::read_to_string(format!("/proc/pressure/{resource}")).ok()?;
    pressure
        .lines()
        .find(|line| line.starts_with("some"))?
        .split_whitespace()
        .find_map(|token| token.strip_prefix("total="))?
        .parse()
        .ok()
}

fn snapshot(devices: &[String]) -> Snapshot {
    Snapshot {
        at: Instant::now(),
        user_and_system_cpu_micros: user_and_system_cpu_micros(),
        runqueue_wait_ns: runqueue_wait_ns_of_live_threads(),
        process_io: io_snapshot(),
        io_stall_micros: some_task_stalled_micros("io"),
        cpu_stall_micros: some_task_stalled_micros("cpu"),
        devices: devices
            .iter()
            .map(|device| blockdev::read_stat(device).ok())
            .collect(),
    }
}

fn per_second(
    end: Option<u64>,
    start: Option<u64>,
    units_per_one: f64,
    span: Duration,
) -> Option<f64> {
    Some(end?.checked_sub(start?)? as f64 / units_per_one / span.as_secs_f64())
}

fn sample_between(
    start: &Snapshot,
    end: &Snapshot,
    began: Instant,
    devices: &[String],
) -> TimelineSample {
    let span = end.at - start.at;
    let cpu = |pick: fn((u64, u64)) -> u64| {
        per_second(
            end.user_and_system_cpu_micros.map(pick),
            start.user_and_system_cpu_micros.map(pick),
            MICROS_PER_SECOND,
            span,
        )
    };
    let storage = |field: usize| {
        per_second(
            end.process_io.map(|io| io[field]),
            start.process_io.map(|io| io[field]),
            1.0,
            span,
        )
    };
    TimelineSample {
        start_offset: start.at - began,
        end_offset: end.at - began,
        process_user_cores: cpu(|(user, _)| user),
        process_system_cores: cpu(|(_, system)| system),
        process_runqueue_wait_cores: per_second(
            end.runqueue_wait_ns,
            start.runqueue_wait_ns,
            NANOS_PER_SECOND,
            span,
        ),
        process_storage_read_bytes_per_second: storage(STORAGE_READ_BYTES),
        process_storage_write_bytes_per_second: storage(STORAGE_WRITE_BYTES),
        system_io_stall_fraction: per_second(
            end.io_stall_micros,
            start.io_stall_micros,
            MICROS_PER_SECOND,
            span,
        ),
        system_cpu_stall_fraction: per_second(
            end.cpu_stall_micros,
            start.cpu_stall_micros,
            MICROS_PER_SECOND,
            span,
        ),
        devices: devices
            .iter()
            .zip(start.devices.iter().zip(&end.devices))
            .filter_map(|(device, (start, end))| {
                blockdev::metrics(device, start.as_ref()?, end.as_ref()?, span).ok()
            })
            .collect(),
    }
}

fn sample_until_stopped(
    interval: Duration,
    devices: Vec<String>,
    first: Snapshot,
    stop: Arc<AtomicBool>,
) -> Vec<TimelineSample> {
    let began = first.at;
    let mut previous = first;
    let mut samples = Vec::new();
    loop {
        thread::park_timeout(interval);
        let stopping = stop.load(Ordering::Acquire);
        let current = snapshot(&devices);
        if current.at > previous.at {
            samples.push(sample_between(&previous, &current, began, &devices));
        }
        previous = current;
        if stopping {
            return samples;
        }
    }
}

pub(crate) struct TimelineCollector {
    interval: Duration,
    devices: Vec<String>,
    stop: Arc<AtomicBool>,
    sampler: Option<JoinHandle<Vec<TimelineSample>>>,
}

impl TimelineCollector {
    pub(crate) fn new(interval: Duration, devices: Vec<String>) -> Self {
        Self {
            interval,
            devices,
            stop: Arc::default(),
            sampler: None,
        }
    }

    fn stop_sampler(&mut self) -> Option<Vec<TimelineSample>> {
        let sampler = self.sampler.take()?;
        self.stop.store(true, Ordering::Release);
        sampler.thread().unpark();
        sampler.join().ok()
    }
}

impl Collector for TimelineCollector {
    fn info(&self) -> CollectorInfo {
        CollectorInfo {
            name: "timeline".into(),
            scope: Scope::System,
            kind: Kind::Sampling,
            overhead: "a thread inside the process that wakes every interval to read getrusage, one procfs file per live thread, three other procfs files and one sysfs file per device; its fields are process-, device- or machine-scoped as their names say".into(),
        }
    }

    fn start(&mut self) -> Result<(), CollectError> {
        let (interval, devices, stop) = (self.interval, self.devices.clone(), self.stop.clone());
        let first = snapshot(&devices);
        self.sampler = Some(
            thread::Builder::new()
                .name("tracekit-timeline".into())
                .spawn(move || sample_until_stopped(interval, devices, first, stop))?,
        );
        Ok(())
    }

    fn stop(&mut self) -> Result<Output, CollectError> {
        let samples = self
            .stop_sampler()
            .ok_or_else(|| CollectError::Failed("timeline thread did not finish".into()))?;
        Ok(Output::Timeline(Timeline {
            requested_interval: self.interval,
            samples,
        }))
    }
}

impl Drop for TimelineCollector {
    fn drop(&mut self) {
        self.stop_sampler();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_are_missing_when_either_endpoint_is_missing_or_the_counter_went_backwards() {
        let second = Duration::from_secs(1);
        assert_eq!(
            per_second(Some(3_000_000), Some(1_000_000), MICROS_PER_SECOND, second),
            Some(2.0)
        );
        assert_eq!(per_second(None, Some(1), 1.0, second), None);
        assert_eq!(per_second(Some(1), Some(2), 1.0, second), None);
    }
}
