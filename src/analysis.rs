use std::collections::BTreeMap;
use std::time::Duration;

use crate::{DeviceMetrics, Metric, Output, Report, TimelineSample, Window};

// theory-debt: the four verdict thresholds below are unratified rules of thumb; the report prints them next to every verdict
const A_BUSY_CORE: f64 = 0.8;
const MOSTLY_IDLE_CORES: f64 = 0.5;
const STORAGE_ACTIVE_SHARE: f64 = 0.5;
const NOTABLE_RUNQUEUE_WAIT_CORES: f64 = 0.2;

const BYTES_PER_MIB: f64 = 1_048_576.0;
const NEARLY_ALL: f64 = 0.95;
#[cfg(feature = "sampling")]
const FEWEST_SAMPLES_TO_NAME_A_HOT_FUNCTION: u64 = 20;

pub const VERDICT_RULES: [&str; 5] = [
    "Short of CPUs: threads spent at least 0.2 cores' worth of time runnable but waiting for a core.",
    "CPU-bound in the kernel: kernel time on the program's behalf was at least 0.8 cores and exceeded user-code time.",
    "CPU-bound in the program's own code: user-code time was at least 0.8 cores.",
    "Waiting on storage: the program used under 0.5 cores in total while a watched drive had a request in flight, or some task on the machine was stalled on I/O, at least 50% of the time.",
    "Otherwise no single limit is named. The rules are checked in this order and the first match wins. They cannot tell a saturated drive from one slowed by another process; compare the program's share of the drive's bytes for that.",
];

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Limit {
    ShortOfCpus,
    CpuInKernel,
    CpuInUserCode,
    WaitingOnStorage,
    NotClear,
}

impl Limit {
    pub fn sentence(self) -> &'static str {
        match self {
            Self::ShortOfCpus => {
                "Short of CPUs: threads were ready to run but had to wait for a core."
            }
            Self::CpuInKernel => {
                "CPU-bound inside the kernel, on the syscall and I/O path the program drives."
            }
            Self::CpuInUserCode => "CPU-bound in the program's own code.",
            Self::WaitingOnStorage => {
                "Waiting on storage: the program used little CPU while the drive was busy."
            }
            Self::NotClear => "No single limit stands out by the rules of thumb.",
        }
    }
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct PhaseDevice {
    pub device: String,
    pub read_bytes_per_second: f64,
    pub write_bytes_per_second: f64,
    pub read_latency_avg: Option<Duration>,
    pub write_latency_avg: Option<Duration>,
    pub latency_peak_interval_avg: Option<Duration>,
    pub outstanding_requests_avg: f64,
    pub outstanding_requests_peak_interval_avg: f64,
    pub busy_fraction: f64,
    pub process_share_of_bytes: Option<f64>,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct HotFunction {
    pub name: String,
    pub share_of_phase_samples: f64,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct PhaseSummary {
    pub name: String,
    pub start: Duration,
    pub end: Duration,
    pub process_user_cores: Option<f64>,
    pub process_system_cores: Option<f64>,
    pub process_runqueue_wait_cores: Option<f64>,
    pub system_io_stall_fraction: Option<f64>,
    pub system_cpu_stall_fraction: Option<f64>,
    pub devices: Vec<PhaseDevice>,
    pub hottest_function: Option<HotFunction>,
    pub limit: Limit,
    pub evidence: Vec<String>,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub name: String,
    pub unit: String,
    pub baseline: f64,
    pub current: f64,
}

impl Change {
    pub fn relative(&self) -> Option<f64> {
        (self.baseline != 0.0).then(|| (self.current - self.baseline) / self.baseline)
    }
}

fn span_seconds(sample: &TimelineSample) -> f64 {
    (sample.end_offset - sample.start_offset).as_secs_f64()
}

fn time_weighted_mean(
    samples: &[&TimelineSample],
    value: impl Fn(&TimelineSample) -> Option<f64>,
) -> Option<f64> {
    let (mut weighted_sum, mut seconds) = (0.0, 0.0);
    for sample in samples {
        if let Some(value) = value(sample) {
            weighted_sum += value * span_seconds(sample);
            seconds += span_seconds(sample);
        }
    }
    (seconds > 0.0).then(|| weighted_sum / seconds)
}

fn ops_weighted_latency(
    intervals: &[&DeviceMetrics],
    latency: fn(&DeviceMetrics) -> Option<Duration>,
    ops: fn(&DeviceMetrics) -> u64,
) -> Option<Duration> {
    let total_ops: u64 = intervals.iter().map(|m| ops(m)).sum();
    let total_seconds: f64 = intervals
        .iter()
        .filter_map(|m| Some(latency(m)?.as_secs_f64() * ops(m) as f64))
        .sum();
    (total_ops > 0).then(|| Duration::from_secs_f64(total_seconds / total_ops as f64))
}

fn phase_device(device: &str, samples: &[&TimelineSample]) -> Option<PhaseDevice> {
    let intervals: Vec<&DeviceMetrics> = samples
        .iter()
        .flat_map(|s| s.devices.iter().filter(|m| m.device == device))
        .collect();
    let seconds: f64 = intervals.iter().map(|m| m.window.as_secs_f64()).sum();
    if seconds <= 0.0 {
        return None;
    }
    let read_bytes: u64 = intervals.iter().map(|m| m.read_bytes).sum();
    let write_bytes: u64 = intervals.iter().map(|m| m.write_bytes).sum();
    let process_bytes: Option<f64> = samples
        .iter()
        .map(|s| {
            Some(
                (s.process_storage_read_bytes_per_second?
                    + s.process_storage_write_bytes_per_second?)
                    * span_seconds(s),
            )
        })
        .sum();
    let time_weighted = |value: fn(&DeviceMetrics) -> f64| {
        intervals
            .iter()
            .map(|m| value(m) * m.window.as_secs_f64())
            .sum::<f64>()
            / seconds
    };
    Some(PhaseDevice {
        device: device.to_string(),
        read_bytes_per_second: read_bytes as f64 / seconds,
        write_bytes_per_second: write_bytes as f64 / seconds,
        read_latency_avg: ops_weighted_latency(&intervals, |m| m.read_latency_avg, |m| m.read_ops),
        write_latency_avg: ops_weighted_latency(
            &intervals,
            |m| m.write_latency_avg,
            |m| m.write_ops,
        ),
        latency_peak_interval_avg: intervals
            .iter()
            .flat_map(|m| [m.read_latency_avg, m.write_latency_avg])
            .flatten()
            .max(),
        outstanding_requests_avg: time_weighted(|m| m.outstanding_requests_avg),
        outstanding_requests_peak_interval_avg: intervals
            .iter()
            .map(|m| m.outstanding_requests_avg)
            .fold(0.0, f64::max),
        busy_fraction: time_weighted(|m| m.busy_fraction),
        process_share_of_bytes: process_bytes
            .filter(|_| read_bytes + write_bytes > 0)
            .map(|bytes| bytes / (read_bytes + write_bytes) as f64),
    })
}

fn judge(phase: &PhaseSummary) -> Limit {
    let (Some(user), Some(system)) = (phase.process_user_cores, phase.process_system_cores) else {
        return Limit::NotClear;
    };
    let busiest_drive = phase
        .devices
        .iter()
        .map(|d| d.busy_fraction)
        .fold(0.0, f64::max);
    let storage_active =
        busiest_drive.max(phase.system_io_stall_fraction.unwrap_or(0.0)) >= STORAGE_ACTIVE_SHARE;
    if phase.process_runqueue_wait_cores.unwrap_or(0.0) >= NOTABLE_RUNQUEUE_WAIT_CORES {
        Limit::ShortOfCpus
    } else if system >= A_BUSY_CORE && system > user {
        Limit::CpuInKernel
    } else if user >= A_BUSY_CORE {
        Limit::CpuInUserCode
    } else if user + system < MOSTLY_IDLE_CORES && storage_active {
        Limit::WaitingOnStorage
    } else {
        Limit::NotClear
    }
}

fn milliseconds(latency: Option<Duration>) -> String {
    latency.map_or_else(
        || "not measured".to_string(),
        |d| format!("{:.2} ms", d.as_secs_f64() * 1000.0),
    )
}

fn evidence(phase: &PhaseSummary) -> Vec<String> {
    let mut lines = Vec::new();
    if let (Some(user), Some(system)) = (phase.process_user_cores, phase.process_system_cores) {
        lines.push(format!(
            "The process used {user:.2} cores in its own code and {system:.2} cores in the kernel."
        ));
    }
    if let Some(wait) = phase.process_runqueue_wait_cores {
        lines.push(format!(
            "Its threads spent {wait:.2} cores' worth of time ready to run but waiting for a CPU."
        ));
    }
    for device in &phase.devices {
        lines.push(format!(
            "{} read {:.0} MiB/s and wrote {:.0} MiB/s, was busy {:.0}% of the time, and had {:.1} requests outstanding on average (peak {:.0}). Average latency was {} for reads and {} for writes (worst interval {}).",
            device.device,
            device.read_bytes_per_second / BYTES_PER_MIB,
            device.write_bytes_per_second / BYTES_PER_MIB,
            device.busy_fraction * 100.0,
            device.outstanding_requests_avg,
            device.outstanding_requests_peak_interval_avg,
            milliseconds(device.read_latency_avg),
            milliseconds(device.write_latency_avg),
            milliseconds(device.latency_peak_interval_avg),
        ));
        match device.process_share_of_bytes {
            Some(share) if share >= NEARLY_ALL => {
                lines.push(format!("This process accounted for essentially all of the bytes {} moved.", device.device));
            }
            Some(share) => lines.push(format!(
                "This process accounted for about {:.0}% of the bytes {} moved; the rest came from other processes or the filesystem.",
                share * 100.0,
                device.device,
            )),
            None => {}
        }
    }
    if let Some(stall) = phase.system_io_stall_fraction {
        lines.push(format!(
            "Some task on the machine was stalled waiting for I/O {:.0}% of the time.",
            stall * 100.0
        ));
    }
    if let Some(function) = &phase.hottest_function {
        lines.push(format!(
            "The function using the most CPU was {} ({:.0}% of this phase's samples).",
            function.name,
            function.share_of_phase_samples * 100.0
        ));
    }
    lines
}

fn megabytes_per_second(bytes: u64, window: Duration) -> f64 {
    bytes as f64 / BYTES_PER_MIB / window.as_secs_f64()
}

impl Report {
    fn seconds_after_wall_start(&self, window: Window) -> f64 {
        window.start_offset.as_secs_f64() - self.wall_window.start_offset.as_secs_f64()
    }

    fn collector_start_after_wall_start(&self, wanted: fn(&Output) -> bool) -> Option<f64> {
        self.collectors
            .iter()
            .find_map(|collector| match (&collector.result, collector.window) {
                (Ok(output), Some(window)) if wanted(output) => {
                    Some(self.seconds_after_wall_start(window))
                }
                _ => None,
            })
    }

    fn phase_boundaries(&self) -> Vec<(String, f64, f64)> {
        let wall_start = self.wall_window.start_offset.as_secs_f64();
        let wall = self.wall.as_secs_f64();
        let marks: Vec<(&str, f64)> = self
            .marks
            .iter()
            .map(|m| {
                (
                    m.name.as_str(),
                    (m.offset.as_secs_f64() - wall_start).clamp(0.0, wall),
                )
            })
            .collect();
        let Some(((first_name, first_at), (last_name, last_at))) = marks.first().zip(marks.last())
        else {
            return vec![("whole run".to_string(), 0.0, wall)];
        };
        let mut phases = vec![(
            format!("start to \u{201c}{first_name}\u{201d}"),
            0.0,
            *first_at,
        )];
        phases.extend(marks.windows(2).map(|pair| {
            (
                format!(
                    "\u{201c}{}\u{201d} to \u{201c}{}\u{201d}",
                    pair[0].0, pair[1].0
                ),
                pair[0].1,
                pair[1].1,
            )
        }));
        phases.push((
            format!("\u{201c}{last_name}\u{201d} to end"),
            *last_at,
            wall,
        ));
        phases
    }

    #[cfg(feature = "sampling")]
    fn hottest_function_between(&self, start: f64, end: f64) -> Option<HotFunction> {
        let profile = self.profile()?;
        let profile_start =
            self.collector_start_after_wall_start(|output| matches!(output, Output::Profile(_)))?;
        let slice = profile.slice_duration.as_secs_f64();
        let mut samples_by_function: BTreeMap<usize, u64> = BTreeMap::new();
        for (index, costs) in profile.self_samples_by_slice.iter().enumerate() {
            let midpoint = profile_start + (index as f64 + 0.5) * slice;
            if start <= midpoint && midpoint < end {
                for cost in costs {
                    *samples_by_function.entry(cost.function_index).or_default() +=
                        cost.self_samples;
                }
            }
        }
        let all: u64 = samples_by_function.values().sum();
        if all < FEWEST_SAMPLES_TO_NAME_A_HOT_FUNCTION {
            return None;
        }
        let (function, samples) = samples_by_function
            .into_iter()
            .max_by_key(|(_, samples)| *samples)?;
        Some(HotFunction {
            name: profile.functions[function].name.clone(),
            share_of_phase_samples: samples as f64 / all as f64,
        })
    }

    #[cfg(not(feature = "sampling"))]
    fn hottest_function_between(&self, _start: f64, _end: f64) -> Option<HotFunction> {
        None
    }

    pub fn phases(&self) -> Vec<PhaseSummary> {
        let (Some(timeline), Some(timeline_start)) = (
            self.timeline(),
            self.collector_start_after_wall_start(|output| matches!(output, Output::Timeline(_))),
        ) else {
            return Vec::new();
        };
        let mut devices: Vec<&str> = timeline
            .samples
            .iter()
            .flat_map(|s| s.devices.iter().map(|d| d.device.as_str()))
            .collect();
        devices.sort_unstable();
        devices.dedup();

        self.phase_boundaries()
            .into_iter()
            .filter(|(_, start, end)| end > start)
            .map(|(name, start, end)| {
                let samples: Vec<&TimelineSample> = timeline
                    .samples
                    .iter()
                    .filter(|sample| {
                        let midpoint = timeline_start
                            + (sample.start_offset + sample.end_offset).as_secs_f64() / 2.0;
                        start <= midpoint && midpoint < end
                    })
                    .collect();
                let mut phase = PhaseSummary {
                    name,
                    start: Duration::from_secs_f64(start),
                    end: Duration::from_secs_f64(end),
                    process_user_cores: time_weighted_mean(&samples, |s| s.process_user_cores),
                    process_system_cores: time_weighted_mean(&samples, |s| s.process_system_cores),
                    process_runqueue_wait_cores: time_weighted_mean(&samples, |s| {
                        s.process_runqueue_wait_cores
                    }),
                    system_io_stall_fraction: time_weighted_mean(&samples, |s| {
                        s.system_io_stall_fraction
                    }),
                    system_cpu_stall_fraction: time_weighted_mean(&samples, |s| {
                        s.system_cpu_stall_fraction
                    }),
                    devices: devices
                        .iter()
                        .filter_map(|device| phase_device(device, &samples))
                        .collect(),
                    hottest_function: self.hottest_function_between(start, end),
                    limit: Limit::NotClear,
                    evidence: Vec::new(),
                };
                phase.limit = judge(&phase);
                phase.evidence = evidence(&phase);
                phase
            })
            .collect()
    }

    pub fn headline(&self) -> Vec<Metric> {
        let metric = |name: &str, value: f64, unit: &str| Metric {
            name: name.to_string(),
            value,
            unit: unit.to_string(),
        };
        let mut metrics = vec![metric("wall-clock time", self.wall.as_secs_f64(), "s")];
        if let Some(process) = self.process() {
            metrics.push(metric(
                "CPU in own code",
                process.user_cpu.as_secs_f64(),
                "s",
            ));
            metrics.push(metric(
                "CPU in kernel",
                process.system_cpu.as_secs_f64(),
                "s",
            ));
            if let Some(peak) = process
                .memory
                .as_ref()
                .and_then(|m| m.peak_rss_in_window_bytes)
            {
                metrics.push(metric("peak memory", peak as f64 / BYTES_PER_MIB, "MiB"));
            }
        }
        if let Some(ipc) = self.cpu().and_then(|cpu| cpu.instructions_per_cycle()) {
            metrics.push(metric("instructions per cycle", ipc, ""));
        }
        for device in self.outputs().filter_map(|output| match output {
            Output::Device(device) => Some(device),
            _ => None,
        }) {
            let name = &device.device;
            metrics.push(metric(
                &format!("{name} read"),
                megabytes_per_second(device.read_bytes, device.window),
                "MiB/s",
            ));
            metrics.push(metric(
                &format!("{name} write"),
                megabytes_per_second(device.write_bytes, device.window),
                "MiB/s",
            ));
            if let Some(latency) = device.read_latency_avg {
                metrics.push(metric(
                    &format!("{name} read latency"),
                    latency.as_secs_f64() * 1000.0,
                    "ms",
                ));
            }
            if let Some(latency) = device.write_latency_avg {
                metrics.push(metric(
                    &format!("{name} write latency"),
                    latency.as_secs_f64() * 1000.0,
                    "ms",
                ));
            }
        }
        for (name, distribution) in self.all_distributions() {
            if let Some(p99) = distribution.p99 {
                metrics.push(metric(
                    &format!("{name} p99"),
                    p99.as_secs_f64() * 1000.0,
                    "ms",
                ));
            }
        }
        metrics
    }

    pub fn compare(&self, baseline: &Report) -> Vec<Change> {
        let baseline: BTreeMap<String, f64> = baseline
            .headline()
            .into_iter()
            .map(|m| (m.name, m.value))
            .collect();
        self.headline()
            .into_iter()
            .filter_map(|current| {
                Some(Change {
                    baseline: *baseline.get(&current.name)?,
                    name: current.name,
                    unit: current.unit,
                    current: current.value,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phase(user: f64, system: f64, wait: f64, drive_busy: f64) -> PhaseSummary {
        PhaseSummary {
            name: "p".into(),
            start: Duration::ZERO,
            end: Duration::from_secs(1),
            process_user_cores: Some(user),
            process_system_cores: Some(system),
            process_runqueue_wait_cores: Some(wait),
            system_io_stall_fraction: None,
            system_cpu_stall_fraction: None,
            devices: vec![PhaseDevice {
                device: "d".into(),
                read_bytes_per_second: 0.0,
                write_bytes_per_second: 0.0,
                read_latency_avg: None,
                write_latency_avg: None,
                latency_peak_interval_avg: None,
                outstanding_requests_avg: 0.0,
                outstanding_requests_peak_interval_avg: 0.0,
                busy_fraction: drive_busy,
                process_share_of_bytes: None,
            }],
            hottest_function: None,
            limit: Limit::NotClear,
            evidence: Vec::new(),
        }
    }

    #[test]
    fn verdict_rules_apply_in_their_documented_order() {
        assert_eq!(judge(&phase(3.0, 0.1, 0.5, 0.0)), Limit::ShortOfCpus);
        assert_eq!(judge(&phase(0.1, 0.9, 0.0, 1.0)), Limit::CpuInKernel);
        assert_eq!(judge(&phase(1.0, 0.2, 0.0, 1.0)), Limit::CpuInUserCode);
        assert_eq!(judge(&phase(0.05, 0.1, 0.0, 0.9)), Limit::WaitingOnStorage);
        assert_eq!(judge(&phase(0.05, 0.1, 0.0, 0.1)), Limit::NotClear);
        assert_eq!(judge(&phase(0.3, 0.4, 0.0, 0.9)), Limit::NotClear);
    }

    #[test]
    fn relative_change_is_missing_for_a_zero_baseline() {
        let change = |baseline, current| Change {
            name: "n".into(),
            unit: "u".into(),
            baseline,
            current,
        };
        assert_eq!(change(2.0, 3.0).relative(), Some(0.5));
        assert_eq!(change(0.0, 3.0).relative(), None);
    }
}
