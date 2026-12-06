use std::error::Error;
use std::fs;
use std::io;
use std::path::Path;

use aya::maps::{Array, PerCpuArray};
use aya::programs::TracePoint;
use aya::{Ebpf, include_bytes_aligned};

use crate::latency_buckets::HISTOGRAM_BUCKETS;
use crate::tracepoints::readable_tracefs_events;
use crate::{CollectError, Collector, CollectorInfo, Distribution, Kind, Output, Scope};

#[path = "../ebpf-probes/src/config.rs"]
mod config;
use config::{
    ANY_TASK, INTERVALS_NOT_TRACKED_SLOT, IntervalConfig, LARGEST_FIELD_OFFSET, LATENCY_SLOTS,
    UNUSED_FIELD,
};

static PROBES: &[u8] =
    include_bytes_aligned!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/ebpf_probes.o"));
const KERNEL_DEVICE_NUMBER_MINOR_BITS: u32 = 20;

unsafe impl aya::Pod for IntervalConfig {}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct EventLatency {
    pub name: String,
    pub scope: Scope,
    pub start_event: String,
    pub end_event: String,
    pub key_fields: Vec<String>,
    pub distribution: Distribution,
    pub intervals_not_tracked: u64,
}

pub(crate) struct FieldLayout {
    pub(crate) offset: u32,
    pub(crate) size: u32,
    pub(crate) is_text: bool,
}

pub(crate) fn field_layout(event_format: &str, field: &str) -> Option<FieldLayout> {
    event_format.lines().find_map(|line| {
        let mut parts = line.trim().split(';').map(str::trim);
        let declaration = parts.next()?.strip_prefix("field:")?;
        let name = declaration.rsplit([' ', '*']).next()?;
        if name.split('[').next()? != field {
            return None;
        }
        Some(FieldLayout {
            is_text: declaration.starts_with("char ") && declaration.contains('['),
            offset: parts.next()?.strip_prefix("offset:")?.parse().ok()?,
            size: parts.next()?.strip_prefix("size:")?.parse().ok()?,
        })
    })
}

fn kernel_device_number(major_and_minor: &str) -> Option<u64> {
    let (major, minor) = major_and_minor.trim().split_once(':')?;
    Some(
        major.parse::<u64>().ok()? << KERNEL_DEVICE_NUMBER_MINOR_BITS
            | minor.parse::<u64>().ok()?,
    )
}

fn group_and_name(event: &str) -> Result<(&str, &str), CollectError> {
    event
        .split_once(':')
        .ok_or_else(|| CollectError::Failed(format!("{event} is not written as group:name")))
}

pub(crate) fn event_format(events_directory: &Path, event: &str) -> Result<String, CollectError> {
    let (group, name) = group_and_name(event)?;
    fs::read_to_string(events_directory.join(group).join(name).join("format")).map_err(|e| match e
        .kind()
    {
        io::ErrorKind::NotFound => {
            CollectError::Unsupported(format!("this kernel has no tracepoint {event}"))
        }
        _ => e.into(),
    })
}

fn layout(format: &str, event: &str, field: &str) -> Result<FieldLayout, CollectError> {
    match field_layout(format, field) {
        Some(layout) if layout.offset > LARGEST_FIELD_OFFSET => {
            Err(CollectError::Unsupported(format!(
                "{event} field {field} sits at byte {}, beyond what the probe reads",
                layout.offset
            )))
        }
        Some(layout) if matches!(layout.size, 4 | 8) => Ok(layout),
        Some(layout) => Err(CollectError::Unsupported(format!(
            "{event} field {field} is {} bytes; only 4- and 8-byte fields can be keys",
            layout.size
        ))),
        None => Err(CollectError::Unsupported(format!(
            "{event} has no field {field} on this kernel"
        ))),
    }
}

fn with_causes(error: &dyn Error) -> String {
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(inner) = cause {
        message.push_str(": ");
        message.push_str(&inner.to_string());
        cause = inner.source();
    }
    message
}

fn caused_by_missing_permission(error: &(dyn Error + 'static)) -> bool {
    let mut cause = Some(error);
    while let Some(inner) = cause {
        if inner
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
        {
            return true;
        }
        cause = inner.source();
    }
    false
}

pub(crate) fn loading_error(error: impl Error + 'static) -> CollectError {
    if caused_by_missing_permission(&error) {
        CollectError::PermissionDenied(format!(
            "loading eBPF probes needs CAP_BPF and CAP_PERFMON on this binary: {}",
            with_causes(&error)
        ))
    } else {
        CollectError::Unsupported(format!(
            "the kernel did not accept the eBPF probes: {}",
            with_causes(&error)
        ))
    }
}

enum StartFilter {
    None,
    ThisProcess,
    Device(String),
}

pub(crate) struct IntervalCollector {
    name: String,
    start_event: String,
    end_event: String,
    key_fields: Vec<String>,
    filter: StartFilter,
    probes: Option<Ebpf>,
}

impl IntervalCollector {
    pub(crate) fn between_events(
        name: &str,
        scope: crate::EventScope,
        start_event: &str,
        end_event: &str,
        key_fields: &[&str],
    ) -> Self {
        Self {
            name: name.to_string(),
            start_event: start_event.to_string(),
            end_event: end_event.to_string(),
            key_fields: key_fields.iter().map(|field| field.to_string()).collect(),
            filter: match scope {
                crate::EventScope::Process => StartFilter::ThisProcess,
                crate::EventScope::System => StartFilter::None,
            },
            probes: None,
        }
    }

    pub(crate) fn drive(device: &str) -> Self {
        Self {
            filter: StartFilter::Device(device.to_string()),
            ..Self::between_events(
                &format!("{device} request, issued to the drive until completed"),
                crate::EventScope::System,
                "block:block_rq_issue",
                "block:block_rq_complete",
                &["dev", "sector"],
            )
        }
    }

    pub(crate) fn io_uring() -> Self {
        Self::between_events(
            "io_uring request, submitted until completed",
            crate::EventScope::Process,
            "io_uring:io_uring_submit_req",
            "io_uring:io_uring_complete",
            &["req"],
        )
    }

    fn scope(&self) -> Scope {
        match &self.filter {
            StartFilter::None => Scope::System,
            StartFilter::ThisProcess => Scope::Process,
            StartFilter::Device(device) => Scope::Device(device.clone()),
        }
    }

    fn config(&self, events_directory: &Path) -> Result<IntervalConfig, CollectError> {
        if !(1..=2).contains(&self.key_fields.len()) {
            return Err(CollectError::Failed(format!(
                "{} needs one or two key fields, got {}",
                self.name,
                self.key_fields.len()
            )));
        }
        let start_format = event_format(events_directory, &self.start_event)?;
        let end_format = event_format(events_directory, &self.end_event)?;
        let mut config = IntervalConfig::default();
        for (slot, field) in self.key_fields.iter().enumerate() {
            let at_start = layout(&start_format, &self.start_event, field)?;
            let at_end = layout(&end_format, &self.end_event, field)?;
            if at_start.size != at_end.size {
                return Err(CollectError::Unsupported(format!(
                    "{field} is {} bytes in {} but {} bytes in {}",
                    at_start.size, self.start_event, at_end.size, self.end_event
                )));
            }
            config.start_key_offsets[slot] = at_start.offset;
            config.end_key_offsets[slot] = at_end.offset;
            config.key_sizes[slot] = at_start.size;
        }
        match &self.filter {
            StartFilter::None => config.starting_tgid = ANY_TASK,
            StartFilter::ThisProcess => config.starting_tgid = std::process::id(),
            StartFilter::Device(device) => {
                let numbers = fs::read_to_string(format!("/sys/class/block/{device}/dev"))
                    .map_err(|_| {
                        CollectError::Unsupported(format!("no block device named {device}"))
                    })?;
                let device_field = layout(&start_format, &self.start_event, "dev")?;
                config.start_filter_offset = device_field.offset;
                config.start_filter_size = device_field.size;
                config.start_filter_value = kernel_device_number(&numbers).ok_or_else(|| {
                    CollectError::Failed(format!("unreadable device number {numbers:?}"))
                })?;
            }
        }
        debug_assert_ne!(config.key_sizes[0], UNUSED_FIELD);
        Ok(config)
    }

    fn attach(probes: &mut Ebpf, program: &str, event: &str) -> Result<(), CollectError> {
        let (group, name) = group_and_name(event)?;
        let tracepoint: &mut TracePoint = probes
            .program_mut(program)
            .ok_or_else(|| CollectError::Failed(format!("probe object has no program {program}")))?
            .try_into()
            .map_err(loading_error)?;
        tracepoint.attach(group, name).map_err(loading_error)?;
        Ok(())
    }
}

fn load(config: IntervalConfig) -> Result<Ebpf, CollectError> {
    let mut probes = Ebpf::load(PROBES).map_err(loading_error)?;
    let config_map = probes
        .map_mut("CONFIG")
        .ok_or_else(|| CollectError::Failed("probe object has no CONFIG map".into()))?;
    Array::<_, IntervalConfig>::try_from(config_map)
        .map_err(loading_error)?
        .set(0, config, 0)
        .map_err(loading_error)?;
    for program in ["interval_start", "interval_end"] {
        let tracepoint: &mut TracePoint = probes
            .program_mut(program)
            .ok_or_else(|| CollectError::Failed(format!("probe object has no program {program}")))?
            .try_into()
            .map_err(loading_error)?;
        tracepoint.load().map_err(loading_error)?;
    }
    Ok(probes)
}

fn slot_counts(probes: &Ebpf) -> Result<Vec<u64>, CollectError> {
    let latency_map = probes
        .map("LATENCY")
        .ok_or_else(|| CollectError::Failed("probe object has no LATENCY map".into()))?;
    let latency = PerCpuArray::<_, u64>::try_from(latency_map).map_err(loading_error)?;
    (0..LATENCY_SLOTS)
        .map(|slot| {
            let per_cpu = latency.get(&slot, 0).map_err(loading_error)?;
            Ok(per_cpu.iter().sum())
        })
        .collect()
}

impl Collector for IntervalCollector {
    fn info(&self) -> CollectorInfo {
        CollectorInfo {
            name: format!("latency: {}", self.name),
            scope: self.scope(),
            kind: Kind::Tracing,
            overhead: "two eBPF programs run inside the kernel, one on each start event and one on each end event anywhere on the machine: a hash-table insert or lookup and a counter increment per event, no copy to user space".into(),
        }
    }

    fn prepare(&mut self) -> Result<(), CollectError> {
        let config = self.config(&readable_tracefs_events()?)?;
        self.probes = Some(load(config)?);
        Ok(())
    }

    fn start(&mut self) -> Result<(), CollectError> {
        let probes = self
            .probes
            .as_mut()
            .ok_or_else(|| CollectError::Failed("probes started before they were loaded".into()))?;
        Self::attach(probes, "interval_end", &self.end_event)?;
        Self::attach(probes, "interval_start", &self.start_event)
    }

    fn stop(&mut self) -> Result<Output, CollectError> {
        let probes = self
            .probes
            .take()
            .ok_or_else(|| CollectError::Failed("probes stopped before they were loaded".into()))?;
        let counts = slot_counts(&probes)?;
        Ok(Output::Latency(EventLatency {
            name: self.name.clone(),
            scope: self.scope(),
            start_event: self.start_event.clone(),
            end_event: self.end_event.clone(),
            key_fields: self.key_fields.clone(),
            distribution: Distribution::from_bucket_counts(
                counts[..HISTOGRAM_BUCKETS].iter().copied(),
            ),
            intervals_not_tracked: counts[INTERVALS_NOT_TRACKED_SLOT as usize],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK_RQ_ISSUE_FORMAT: &str = "name: block_rq_issue
ID: 1234
format:
\tfield:unsigned short common_type;\toffset:0;\tsize:2;\tsigned:0;
\tfield:int common_pid;\toffset:4;\tsize:4;\tsigned:1;

\tfield:dev_t dev;\toffset:8;\tsize:4;\tsigned:0;
\tfield:sector_t sector;\toffset:16;\tsize:8;\tsigned:0;
\tfield:char rwbs[8];\toffset:36;\tsize:8;\tsigned:0;
\tfield:void * req;\toffset:48;\tsize:8;\tsigned:0;

print fmt: \"%d,%d\", REC->dev
";

    #[test]
    fn field_offsets_and_sizes_come_from_the_tracefs_format() {
        let sector = field_layout(BLOCK_RQ_ISSUE_FORMAT, "sector").unwrap();
        assert_eq!((sector.offset, sector.size), (16, 8));
        let device = field_layout(BLOCK_RQ_ISSUE_FORMAT, "dev").unwrap();
        assert_eq!((device.offset, device.size), (8, 4));
        assert_eq!(
            field_layout(BLOCK_RQ_ISSUE_FORMAT, "req").unwrap().offset,
            48
        );
        assert_eq!(
            field_layout(BLOCK_RQ_ISSUE_FORMAT, "rwbs").unwrap().offset,
            36
        );
        assert!(field_layout(BLOCK_RQ_ISSUE_FORMAT, "sect").is_none());
    }

    #[test]
    fn device_numbers_use_the_kernel_internal_encoding() {
        assert_eq!(kernel_device_number("259:3\n"), Some(259 << 20 | 3));
        assert_eq!(kernel_device_number("nonsense"), None);
    }

    #[test]
    fn the_shipped_probe_object_holds_the_programs_and_maps_the_loader_asks_for() {
        let object = aya_obj::Object::parse(PROBES).unwrap();
        for program in ["interval_start", "interval_end"] {
            assert!(object.programs.contains_key(program), "{program}");
        }
        for map in ["CONFIG", "STARTED_AT_NS", "LATENCY"] {
            assert!(object.maps.contains_key(map), "{map}");
        }
    }

    #[test]
    fn loading_either_works_or_reports_the_missing_permission() {
        let mut collector = IntervalCollector::io_uring();
        match collector.prepare() {
            Ok(()) | Err(CollectError::PermissionDenied(_)) => {}
            Err(other) => panic!("{other:?}"),
        }
    }
}
