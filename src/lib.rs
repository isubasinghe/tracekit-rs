mod analysis;
mod latency_buckets;
use latency_buckets::{HISTOGRAM_BUCKETS, HISTOGRAM_SUB_BUCKETS_PER_DOUBLING, histogram_bucket};
mod blockdev;
#[cfg(feature = "ebpf")]
mod ebpf;
#[cfg(feature = "ebpf")]
pub use ebpf::EventLatency;
#[cfg(feature = "html")]
mod html;
mod perf;
mod probes;
mod process;
pub use probes::{
    AggregationKind, ProbeAggregate, ProbeAggregation, ProbeBucket, ProbeClause, ProbeRow, ProbeSet,
};
#[cfg(feature = "test-macro")]
pub use tracekit_macros::probes;
#[cfg(feature = "sampling")]
mod sampling;
mod timeline;
mod tracepoints;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub use analysis::{Change, HotFunction, Limit, PhaseDevice, PhaseSummary, VERDICT_RULES};
pub use blockdev::DeviceMetrics;
pub use perf::{Count, CounterScope, CpuCounters};
pub use process::{Memory, ProcessIo, ProcessMetrics, ThreadMetrics};
#[cfg(feature = "test-macro")]
mod test_profile;
#[cfg(feature = "sampling")]
pub use sampling::{
    ChunkCost, FunctionCost, LineCost, Profile, SampleTrigger, SampledStack, SliceCost,
};
#[cfg(feature = "test-macro")]
pub use test_profile::TestProfile;
pub use timeline::{Timeline, TimelineSample};
#[cfg(feature = "test-macro")]
pub use tracekit_macros::profile;
pub use tracepoints::{EventCount, EventCounts, EventScope};

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub enum Scope {
    Thread(i32),
    Process,
    Cpu(u32),
    Device(String),
    System,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    EndpointDelta,
    Sampling,
    Tracing,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub enum CollectError {
    Unsupported(String),
    PermissionDenied(String),
    CounterReset(String),
    Failed(String),
}

impl fmt::Display for CollectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::PermissionDenied(what) => write!(f, "permission denied: {what}"),
            Self::CounterReset(what) => write!(f, "counter went backwards: {what}"),
            Self::Failed(what) => write!(f, "failed: {what}"),
        }
    }
}

impl std::error::Error for CollectError {}

impl From<std::io::Error> for CollectError {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied(error.to_string()),
            _ => Self::Failed(error.to_string()),
        }
    }
}

pub(crate) fn delta(end: u64, start: u64, what: &str) -> Result<u64, CollectError> {
    end.checked_sub(start)
        .ok_or_else(|| CollectError::CounterReset(what.to_string()))
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct CollectorInfo {
    pub name: String,
    pub scope: Scope,
    pub kind: Kind,
    pub overhead: String,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct Metric {
    pub name: String,
    pub value: f64,
    pub unit: String,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    Process(ProcessMetrics),
    Thread(ThreadMetrics),
    Cpu(CpuCounters),
    Device(DeviceMetrics),
    #[cfg(feature = "sampling")]
    Profile(Profile),
    Timeline(Timeline),
    Syscalls(EventCounts),
    KernelEvents(EventCounts),
    #[cfg(feature = "ebpf")]
    Latency(EventLatency),
    Probes(Vec<ProbeAggregate>),
    Custom(Vec<Metric>),
}

pub trait Collector: Send {
    fn info(&self) -> CollectorInfo;
    fn prepare(&mut self) -> Result<(), CollectError> {
        Ok(())
    }
    fn start(&mut self) -> Result<(), CollectError>;
    fn stop(&mut self) -> Result<Output, CollectError>;
}

#[derive(Clone)]
pub struct Counter(Arc<AtomicU64>);

#[derive(Clone)]
pub struct Histogram(Arc<[AtomicU64; HISTOGRAM_BUCKETS]>);

pub(crate) fn histogram_bucket_upper_bound_nanos(bucket: usize) -> u64 {
    let next = bucket as u64 + 1;
    if next < HISTOGRAM_SUB_BUCKETS_PER_DOUBLING {
        return next;
    }
    let exponent = next / HISTOGRAM_SUB_BUCKETS_PER_DOUBLING + 2;
    let sub_bucket = next % HISTOGRAM_SUB_BUCKETS_PER_DOUBLING;
    u64::try_from(u128::from(HISTOGRAM_SUB_BUCKETS_PER_DOUBLING + sub_bucket) << (exponent - 3))
        .unwrap_or(u64::MAX)
}

impl Histogram {
    pub fn record(&self, value: Duration) {
        let nanos = u64::try_from(value.as_nanos()).unwrap_or(u64::MAX);
        self.0[histogram_bucket(nanos)].fetch_add(1, Ordering::Relaxed);
    }

    fn distribution(&self) -> Distribution {
        Distribution::from_bucket_counts(self.0.iter().map(|count| count.load(Ordering::Relaxed)))
    }
}

impl Distribution {
    pub(crate) fn from_bucket_counts(counts: impl Iterator<Item = u64>) -> Self {
        let buckets: Vec<DistributionBucket> = counts
            .enumerate()
            .filter(|(_, count)| *count > 0)
            .map(|(bucket, count)| DistributionBucket {
                at_most: Duration::from_nanos(histogram_bucket_upper_bound_nanos(bucket)),
                count,
            })
            .collect();
        let count: u64 = buckets.iter().map(|bucket| bucket.count).sum();
        let at_most_for_share = |share: f64| {
            let rank = (count as f64 * share).ceil().max(1.0) as u64;
            let mut seen = 0;
            buckets.iter().find_map(|bucket| {
                seen += bucket.count;
                (seen >= rank).then_some(bucket.at_most)
            })
        };
        Distribution {
            count,
            p50: at_most_for_share(0.50),
            p90: at_most_for_share(0.90),
            p99: at_most_for_share(0.99),
            max: buckets.last().map(|bucket| bucket.at_most),
            buckets,
        }
    }
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct DistributionBucket {
    pub at_most: Duration,
    pub count: u64,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct Distribution {
    pub count: u64,
    pub p50: Option<Duration>,
    pub p90: Option<Duration>,
    pub p99: Option<Duration>,
    pub max: Option<Duration>,
    pub buckets: Vec<DistributionBucket>,
}

impl Counter {
    pub fn add(&self, amount: u64) {
        self.0.fetch_add(amount, Ordering::Relaxed);
    }
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub start_offset: Duration,
    pub end_offset: Duration,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    pub name: String,
    pub offset: Duration,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct CollectorReport {
    pub info: CollectorInfo,
    pub window: Option<Window>,
    pub result: Result<Output, CollectError>,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub wall: Duration,
    pub wall_window: Window,
    pub collectors: Vec<CollectorReport>,
    pub marks: Vec<Mark>,
    pub counters: BTreeMap<String, u64>,
    pub distributions: BTreeMap<String, Distribution>,
}

impl Report {
    fn outputs(&self) -> impl Iterator<Item = &Output> {
        self.collectors
            .iter()
            .filter_map(|c| c.result.as_ref().ok())
    }

    pub fn process(&self) -> Option<&ProcessMetrics> {
        self.outputs().find_map(|o| match o {
            Output::Process(metrics) => Some(metrics),
            _ => None,
        })
    }

    pub fn thread(&self) -> Option<&ThreadMetrics> {
        self.outputs().find_map(|o| match o {
            Output::Thread(metrics) => Some(metrics),
            _ => None,
        })
    }

    pub fn cpu(&self) -> Option<&CpuCounters> {
        self.outputs().find_map(|o| match o {
            Output::Cpu(counters) => Some(counters),
            _ => None,
        })
    }

    pub fn device(&self, name: &str) -> Option<&DeviceMetrics> {
        self.outputs().find_map(|o| match o {
            Output::Device(metrics) if metrics.device == name => Some(metrics),
            _ => None,
        })
    }

    #[cfg(feature = "sampling")]
    pub fn profile(&self) -> Option<&Profile> {
        self.outputs().find_map(|o| match o {
            Output::Profile(profile) => Some(profile),
            _ => None,
        })
    }

    pub fn syscalls(&self) -> Option<&EventCounts> {
        self.outputs().find_map(|o| match o {
            Output::Syscalls(counts) => Some(counts),
            _ => None,
        })
    }

    #[cfg(feature = "ebpf")]
    pub fn latencies(&self) -> impl Iterator<Item = &EventLatency> {
        self.outputs().filter_map(|o| match o {
            Output::Latency(latency) => Some(latency),
            _ => None,
        })
    }

    pub fn all_distributions(&self) -> Vec<(&str, &Distribution)> {
        let recorded_by_the_program = self
            .distributions
            .iter()
            .map(|(name, distribution)| (name.as_str(), distribution));
        #[cfg(feature = "ebpf")]
        let recorded_by_the_program = recorded_by_the_program.chain(
            self.latencies()
                .map(|latency| (latency.name.as_str(), &latency.distribution)),
        );
        recorded_by_the_program.collect()
    }

    pub fn probe_results(&self) -> impl Iterator<Item = &ProbeAggregate> {
        self.outputs()
            .filter_map(|o| match o {
                Output::Probes(aggregates) => Some(aggregates),
                _ => None,
            })
            .flatten()
    }

    pub fn kernel_events(&self) -> Option<&EventCounts> {
        self.outputs().find_map(|o| match o {
            Output::KernelEvents(counts) => Some(counts),
            _ => None,
        })
    }

    pub fn timeline(&self) -> Option<&Timeline> {
        self.outputs().find_map(|o| match o {
            Output::Timeline(timeline) => Some(timeline),
            _ => None,
        })
    }

    #[cfg(feature = "json")]
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("report serializes")
    }

    #[cfg(feature = "json")]
    pub fn from_json(text: &str) -> Result<Self, CollectError> {
        serde_json::from_str(text).map_err(|e| CollectError::Failed(format!("report json: {e}")))
    }
}

struct Slot {
    collector: Box<dyn Collector>,
    started: Option<Duration>,
    error: Option<CollectError>,
}

const CUSTOM_FIRST: u8 = 0;
const DEVICE: u8 = 1;
const PROCESS: u8 = 2;
const THREAD: u8 = 3;
#[cfg(feature = "sampling")]
const STACK_SAMPLER: u8 = 4;
const CPU_COUNTERS_LAST: u8 = 5;

#[cfg(not(feature = "ebpf"))]
struct NeedsEbpfFeature {
    name: String,
    scope: Scope,
}

#[cfg(not(feature = "ebpf"))]
impl Collector for NeedsEbpfFeature {
    fn info(&self) -> CollectorInfo {
        CollectorInfo {
            name: format!("latency: {}", self.name),
            scope: self.scope.clone(),
            kind: Kind::Tracing,
            overhead: "none; not measured".into(),
        }
    }

    fn prepare(&mut self) -> Result<(), CollectError> {
        Err(CollectError::Unsupported(
            "tracekit was built without its `ebpf` feature".into(),
        ))
    }

    fn start(&mut self) -> Result<(), CollectError> {
        self.prepare()
    }

    fn stop(&mut self) -> Result<Output, CollectError> {
        self.prepare().map(|()| Output::Custom(Vec::new()))
    }
}

#[derive(Default)]
pub struct SessionBuilder {
    collectors: Vec<(u8, Box<dyn Collector>)>,
    devices: Vec<String>,
    timeline_interval: Option<Duration>,
    #[cfg(feature = "sampling")]
    stack_samples_per_second: Option<u64>,
    #[cfg(feature = "sampling")]
    guest_images: Vec<sampling::GuestImage>,
}

impl SessionBuilder {
    fn with(mut self, start_order: u8, collector: impl Collector + 'static) -> Self {
        self.collectors.push((start_order, Box::new(collector)));
        self
    }

    pub fn process_metrics(self) -> Self {
        self.with(PROCESS, process::ProcessCollector::default())
    }

    pub fn thread_metrics(self) -> Self {
        self.with(THREAD, process::ThreadCollector::default())
    }

    pub fn cpu_counters(self, scope: CounterScope) -> Self {
        self.with(CPU_COUNTERS_LAST, perf::PerfCollector::new(scope))
    }

    pub fn device(mut self, name: &str) -> Self {
        self.devices.push(name.to_string());
        self.with(DEVICE, blockdev::DeviceCollector::new(name))
    }

    pub fn syscall_counts(self) -> Self {
        self.with(CUSTOM_FIRST, tracepoints::TracepointCollector::syscalls())
    }

    pub fn kernel_events(self, scope: EventScope, events: &[&str]) -> Self {
        self.with(
            CUSTOM_FIRST,
            tracepoints::TracepointCollector::kernel_events(scope, events),
        )
    }

    pub fn page_cache_events(self) -> Self {
        self.kernel_events(EventScope::Process, &["filemap:*"])
    }

    pub fn timeline(mut self, interval: Duration) -> Self {
        self.timeline_interval = Some(interval);
        self
    }

    #[cfg(feature = "sampling")]
    pub fn sample_stacks(mut self, samples_per_second: u64) -> Self {
        self.stack_samples_per_second = Some(samples_per_second);
        self
    }

    // theory-debt: API shape (ELF path + load bias, guest-only, switches sampling to CPU cycles) unratified
    #[cfg(feature = "sampling")]
    pub fn guest_symbols(
        mut self,
        elf_path: impl Into<std::path::PathBuf>,
        load_bias: u64,
    ) -> Self {
        self.guest_images.push(sampling::GuestImage {
            elf_path: elf_path.into(),
            load_bias,
        });
        self
    }

    pub fn event_latency(
        self,
        name: &str,
        scope: EventScope,
        start_event: &str,
        end_event: &str,
        key_fields: &[&str],
    ) -> Self {
        #[cfg(feature = "ebpf")]
        let collector = ebpf::IntervalCollector::between_events(
            name,
            scope,
            start_event,
            end_event,
            key_fields,
        );
        #[cfg(not(feature = "ebpf"))]
        let collector = {
            let _ = (start_event, end_event, key_fields);
            NeedsEbpfFeature {
                name: name.to_string(),
                scope: match scope {
                    EventScope::Process => Scope::Process,
                    EventScope::System => Scope::System,
                },
            }
        };
        self.with(CUSTOM_FIRST, collector)
    }

    pub fn probes(self, set: ProbeSet) -> Self {
        #[cfg(feature = "ebpf")]
        let collector = probes::ProbeCollector::new(set);
        #[cfg(not(feature = "ebpf"))]
        let collector = {
            let _ = set;
            NeedsEbpfFeature {
                name: "probes".to_string(),
                scope: Scope::System,
            }
        };
        self.with(CUSTOM_FIRST, collector)
    }

    pub fn drive_latency(self, device: &str) -> Self {
        #[cfg(feature = "ebpf")]
        let collector = ebpf::IntervalCollector::drive(device);
        #[cfg(not(feature = "ebpf"))]
        let collector = NeedsEbpfFeature {
            name: format!("{device} request"),
            scope: Scope::Device(device.to_string()),
        };
        self.with(CUSTOM_FIRST, collector)
    }

    pub fn io_uring_latency(self) -> Self {
        #[cfg(feature = "ebpf")]
        let collector = ebpf::IntervalCollector::io_uring();
        #[cfg(not(feature = "ebpf"))]
        let collector = NeedsEbpfFeature {
            name: "io_uring request".to_string(),
            scope: Scope::Process,
        };
        self.with(CUSTOM_FIRST, collector)
    }

    pub fn collector(self, collector: impl Collector + 'static) -> Self {
        self.with(CUSTOM_FIRST, collector)
    }

    pub fn start(mut self) -> Result<Session, CollectError> {
        if let Some(interval) = self.timeline_interval {
            let timeline = timeline::TimelineCollector::new(interval, self.devices.clone());
            self.collectors.push((CUSTOM_FIRST, Box::new(timeline)));
        }
        #[cfg(feature = "sampling")]
        if let Some(samples_per_second) = self.stack_samples_per_second {
            let sampler = sampling::SamplingCollector::new(samples_per_second, self.guest_images);
            self.collectors.push((STACK_SAMPLER, Box::new(sampler)));
        }
        self.collectors.sort_by_key(|(start_order, _)| *start_order);
        let mut slots = Vec::new();
        for (_, mut collector) in self.collectors {
            let error = match collector.prepare() {
                Err(fatal @ CollectError::Failed(_)) => return Err(fatal),
                outcome => outcome.err(),
            };
            slots.push(Slot {
                collector,
                started: None,
                error,
            });
        }
        let origin = Instant::now();
        for slot in slots.iter_mut().filter(|slot| slot.error.is_none()) {
            match slot.collector.start() {
                Ok(()) => slot.started = Some(origin.elapsed()),
                Err(error) => slot.error = Some(error),
            }
        }
        Ok(Session {
            origin,
            wall_start: Instant::now(),
            slots,
            marks: Vec::new(),
            counters: BTreeMap::new(),
            histograms: BTreeMap::new(),
        })
    }
}

pub struct Session {
    origin: Instant,
    wall_start: Instant,
    slots: Vec<Slot>,
    marks: Vec<Mark>,
    counters: BTreeMap<String, Counter>,
    histograms: BTreeMap<String, Histogram>,
}

impl Session {
    pub fn builder() -> SessionBuilder {
        SessionBuilder::default()
    }

    pub fn counter(&mut self, name: &str) -> Counter {
        self.counters
            .entry(name.to_string())
            .or_insert_with(|| Counter(Arc::new(AtomicU64::new(0))))
            .clone()
    }

    pub fn histogram(&mut self, name: &str) -> Histogram {
        self.histograms
            .entry(name.to_string())
            .or_insert_with(|| Histogram(Arc::new(std::array::from_fn(|_| AtomicU64::new(0)))))
            .clone()
    }

    pub fn mark(&mut self, name: &str) {
        self.marks.push(Mark {
            name: name.to_string(),
            offset: self.origin.elapsed(),
        });
    }

    pub fn finish(mut self) -> Result<Report, CollectError> {
        let wall_end = Instant::now();
        let origin = self.origin;
        let mut collectors: Vec<CollectorReport> = self
            .slots
            .iter_mut()
            .rev()
            .map(|slot| {
                let result = match slot.error.take() {
                    Some(error) => Err(error),
                    None => slot.collector.stop(),
                };
                CollectorReport {
                    info: slot.collector.info(),
                    window: slot.started.map(|start_offset| Window {
                        start_offset,
                        end_offset: origin.elapsed(),
                    }),
                    result,
                }
            })
            .collect();
        collectors.reverse();
        Ok(Report {
            wall: wall_end - self.wall_start,
            wall_window: Window {
                start_offset: self.wall_start - origin,
                end_offset: wall_end - origin,
            },
            collectors,
            marks: self.marks,
            counters: self
                .counters
                .iter()
                .map(|(name, counter)| (name.clone(), counter.0.load(Ordering::Relaxed)))
                .collect(),
            distributions: self
                .histograms
                .iter()
                .map(|(name, histogram)| (name.clone(), histogram.distribution()))
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_reports_requested_collectors_and_never_fakes_missing_ones() {
        let mut session = Session::builder()
            .process_metrics()
            .thread_metrics()
            .cpu_counters(CounterScope::Process)
            .start()
            .unwrap();
        let ops = session.counter("ops");
        let worker = std::thread::spawn(move || {
            let mut x = 1u64;
            for i in 0..50_000_000u64 {
                x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(i));
            }
            ops.add(1);
        });
        worker.join().unwrap();
        session.mark("joined");
        let report = session.finish().unwrap();

        assert_eq!(report.collectors.len(), 3);
        assert_eq!(report.counters["ops"], 1);
        assert_eq!(report.marks[0].name, "joined");
        assert!(report.device("nvme0n1").is_none());
        let process = report.process().unwrap();
        let thread = report.thread().unwrap();
        assert!(process.user_cpu > thread.cpu_time);
        if let Some(cpu) = report.cpu() {
            assert!(cpu.instructions.as_ref().unwrap().scaled > 50_000_000);
        }
    }

    #[cfg(feature = "sampling")]
    #[inline(never)]
    fn burn_for_sampling_test() -> u64 {
        (0..300_000_000u64).fold(1, |x, i| {
            std::hint::black_box(x.wrapping_mul(31).wrapping_add(i))
        })
    }

    #[cfg(feature = "sampling")]
    #[test]
    fn sampled_profile_attributes_cpu_to_the_function_that_burned_it() {
        let session = Session::builder().sample_stacks(997).start().unwrap();
        burn_for_sampling_test();
        let report = session.finish().unwrap();
        let Some(profile) = report.profile() else {
            return;
        };
        let burner = profile
            .functions
            .iter()
            .find(|f| f.name.contains("burn_for_sampling_test"))
            .expect("burn function sampled");
        assert!(burner.total_samples * 2 > profile.samples);
        #[cfg(feature = "html")]
        assert!(report.to_html().contains("burn_for_sampling_test"));
    }

    #[test]
    fn timeline_samples_process_cpu_while_the_workload_runs() {
        let session = Session::builder()
            .timeline(Duration::from_millis(20))
            .start()
            .unwrap();
        let mut x = 1u64;
        for i in 0..200_000_000u64 {
            x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(i));
        }
        let report = session.finish().unwrap();
        let timeline = report.timeline().unwrap();
        assert!(timeline.samples.len() >= 2);
        let busiest = timeline
            .samples
            .iter()
            .filter_map(|s| s.process_user_cores)
            .fold(0.0, f64::max);
        assert!(busiest > 0.5, "busiest interval used {busiest} cores");
    }

    #[test]
    fn histogram_percentiles_are_bucket_upper_bounds_within_an_eighth_of_the_value() {
        let mut session = Session::builder().start().unwrap();
        let latency = session.histogram("request");
        for millis in 1..=100 {
            latency.record(Duration::from_millis(millis));
        }
        let report = session.finish().unwrap();
        let distribution = &report.distributions["request"];
        assert_eq!(distribution.count, 100);
        let within_an_eighth_above = |measured: Option<Duration>, exact_ms: u64| {
            let (measured, exact) = (measured.unwrap(), Duration::from_millis(exact_ms));
            measured >= exact && measured <= exact + exact / 8
        };
        assert!(within_an_eighth_above(distribution.p50, 50));
        assert!(within_an_eighth_above(distribution.p99, 99));
        assert!(within_an_eighth_above(distribution.max, 100));
        for nanos in [0, 1, 7, 8, 9, 1000, u64::MAX] {
            assert!(histogram_bucket_upper_bound_nanos(histogram_bucket(nanos)) >= nanos);
        }
    }

    #[test]
    fn syscall_counts_are_real_or_explicitly_denied_never_silently_empty() {
        let session = Session::builder()
            .syscall_counts()
            .page_cache_events()
            .start()
            .unwrap();
        let _ = std::fs::read_to_string("/proc/self/status");
        let report = session.finish().unwrap();
        for collector in &report.collectors {
            match &collector.result {
                Ok(Output::Syscalls(counts)) => assert!(counts.count("read").unwrap() >= 1),
                Ok(Output::KernelEvents(counts)) => assert!(!counts.events.is_empty()),
                Err(CollectError::PermissionDenied(_) | CollectError::Unsupported(_)) => {}
                other => panic!("unexpected outcome: {other:?}"),
            }
        }
        assert_eq!(
            report.syscalls().is_some(),
            report
                .collectors
                .iter()
                .any(|c| matches!(c.result, Ok(Output::Syscalls(_))))
        );
    }

    #[test]
    fn missing_device_fails_at_start() {
        assert!(Session::builder().device("no-such-device").start().is_err());
    }
}
