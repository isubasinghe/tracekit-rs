#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregationKind {
    Count,
    Sum,
    Histogram,
}

#[doc(hidden)]
pub struct ProbeAggregation {
    pub name: &'static str,
    pub map: &'static str,
    pub kind: AggregationKind,
    pub keys: &'static [&'static str],
    pub value: Option<&'static str>,
}

#[doc(hidden)]
pub struct ProbeClause {
    pub program: &'static str,
    pub layout_map: &'static str,
    pub group: &'static str,
    pub event: &'static str,
    pub fields: &'static [&'static str],
    pub aggregations: &'static [ProbeAggregation],
}

pub struct ProbeSet {
    #[cfg_attr(not(feature = "ebpf"), allow(dead_code))]
    pub(crate) object: Option<&'static [u8]>,
    #[cfg_attr(not(feature = "ebpf"), allow(dead_code))]
    pub(crate) clauses: &'static [ProbeClause],
}

impl ProbeSet {
    #[doc(hidden)]
    pub fn compiled(object: &'static [u8], clauses: &'static [ProbeClause]) -> Self {
        Self {
            object: Some(object),
            clauses,
        }
    }

    #[doc(hidden)]
    pub fn built_without_ebpf(clauses: &'static [ProbeClause]) -> Self {
        Self {
            object: None,
            clauses,
        }
    }
}

#[cfg(feature = "ebpf")]
#[doc(hidden)]
#[macro_export]
macro_rules! __probe_set {
    ($object:literal, $clauses:expr) => {{
        #[repr(C, align(8))]
        struct Aligned<T: ?Sized>(T);
        static OBJECT: &Aligned<[u8]> =
            &Aligned(*include_bytes!(concat!(env!("OUT_DIR"), $object)));
        $crate::ProbeSet::compiled(&OBJECT.0, $clauses)
    }};
}

#[cfg(not(feature = "ebpf"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __probe_set {
    ($object:literal, $clauses:expr) => {
        $crate::ProbeSet::built_without_ebpf($clauses)
    };
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeRow {
    pub key: Vec<String>,
    pub value: u64,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeBucket {
    pub at_most: u64,
    pub count: u64,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeAggregate {
    pub name: String,
    pub event: String,
    pub kind: AggregationKind,
    pub key_fields: Vec<String>,
    pub value_field: Option<String>,
    pub rows: Vec<ProbeRow>,
    pub buckets: Vec<ProbeBucket>,
}

#[cfg(feature = "ebpf")]
pub(crate) use loaded::ProbeCollector;

#[cfg(feature = "ebpf")]
mod loaded {
    use aya::Ebpf;
    use aya::maps::{Array, PerCpuArray, PerCpuHashMap};
    use aya::programs::TracePoint;

    use super::{
        AggregationKind, ProbeAggregate, ProbeAggregation, ProbeBucket, ProbeClause, ProbeRow,
        ProbeSet,
    };
    use crate::ebpf::{FieldLayout, event_format, field_layout, loading_error};
    use crate::tracepoints::readable_tracefs_events;
    use crate::{CollectError, Collector, CollectorInfo, Kind, Output, Scope};

    mod probe_marker {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/macros/src/probe_marker.rs"
        ));
    }

    const LARGEST_FIELD_OFFSET: u32 = 0xfff;

    pub(crate) struct ProbeCollector {
        set: ProbeSet,
        layouts: Vec<Vec<FieldLayout>>,
        probes: Option<Ebpf>,
    }

    fn missing(what: &str, name: &str) -> CollectError {
        CollectError::Failed(format!("compiled probes have no {what} {name}"))
    }

    fn layouts(clause: &ProbeClause, format: &str) -> Result<Vec<FieldLayout>, CollectError> {
        clause
            .fields
            .iter()
            .map(|field| {
                let event = format!("{}:{}", clause.group, clause.event);
                match field_layout(format, field) {
                    None => Err(CollectError::Unsupported(format!(
                        "{event} has no field {field} on this kernel"
                    ))),
                    Some(layout)
                        if !matches!(layout.size, 1 | 2 | 4 | 8)
                            || layout.offset > LARGEST_FIELD_OFFSET =>
                    {
                        Err(CollectError::Unsupported(format!(
                            "{event} field {field} is {} bytes at byte {}; probes read 1-, 2-, 4- and 8-byte fields",
                            layout.size, layout.offset
                        )))
                    }
                    Some(layout) => Ok(layout),
                }
            })
            .collect()
    }

    fn shown(part: u64, layout: &FieldLayout) -> String {
        if !layout.is_text {
            return part.to_string();
        }
        let bytes = part.to_le_bytes();
        let text = bytes.split(|byte| *byte == 0).next().unwrap_or_default();
        String::from_utf8_lossy(text).into_owned()
    }

    impl ProbeCollector {
        pub(crate) fn new(set: ProbeSet) -> Self {
            Self {
                set,
                layouts: Vec::new(),
                probes: None,
            }
        }

        fn object(&self) -> Result<&'static [u8], CollectError> {
            let object = self.set.object.ok_or_else(|| {
                CollectError::Unsupported("tracekit was built without its `ebpf` feature".into())
            })?;
            match std::str::from_utf8(object) {
                Ok(text) if text.starts_with(probe_marker::NOT_COMPILED_MARKER) => {
                    Err(CollectError::Unsupported(text.to_string()))
                }
                _ => Ok(object),
            }
        }

        fn rows(
            &self,
            probes: &Ebpf,
            clause_index: usize,
            aggregation: &ProbeAggregation,
        ) -> Result<Vec<ProbeRow>, CollectError> {
            let clause = &self.set.clauses[clause_index];
            let map = probes
                .map(aggregation.map)
                .ok_or_else(|| missing("map", aggregation.map))?;
            let totals = PerCpuHashMap::<_, [u64; 2], u64>::try_from(map).map_err(loading_error)?;
            let mut rows = Vec::new();
            for entry in totals.iter() {
                let (key, per_cpu) = entry.map_err(loading_error)?;
                rows.push(ProbeRow {
                    key: aggregation
                        .keys
                        .iter()
                        .zip(key)
                        .map(|(field, part)| {
                            let index = clause
                                .fields
                                .iter()
                                .position(|known| known == field)
                                .unwrap_or_default();
                            shown(part, &self.layouts[clause_index][index])
                        })
                        .collect(),
                    value: per_cpu.iter().sum(),
                });
            }
            rows.sort_by(|a, b| b.value.cmp(&a.value).then_with(|| a.key.cmp(&b.key)));
            Ok(rows)
        }
    }

    fn buckets(
        probes: &Ebpf,
        aggregation: &ProbeAggregation,
    ) -> Result<Vec<ProbeBucket>, CollectError> {
        let map = probes
            .map(aggregation.map)
            .ok_or_else(|| missing("map", aggregation.map))?;
        let counts = PerCpuArray::<_, u64>::try_from(map).map_err(loading_error)?;
        let mut buckets = Vec::new();
        for slot in 0..counts.len() {
            let count: u64 = counts.get(&slot, 0).map_err(loading_error)?.iter().sum();
            if count > 0 {
                buckets.push(ProbeBucket {
                    at_most: crate::histogram_bucket_upper_bound_nanos(slot as usize),
                    count,
                });
            }
        }
        Ok(buckets)
    }

    fn tracepoint<'a>(
        probes: &'a mut Ebpf,
        program: &str,
    ) -> Result<&'a mut TracePoint, CollectError> {
        probes
            .program_mut(program)
            .ok_or_else(|| missing("program", program))?
            .try_into()
            .map_err(loading_error)
    }

    impl Collector for ProbeCollector {
        fn info(&self) -> CollectorInfo {
            let events: Vec<String> = self
                .set
                .clauses
                .iter()
                .map(|clause| format!("{}:{}", clause.group, clause.event))
                .collect();
            CollectorInfo {
                name: format!("probes on {}", events.join(", ")),
                scope: Scope::System,
                kind: Kind::Tracing,
                overhead: "one eBPF program per probed event, run inside the kernel every time the event fires anywhere on the machine: a few field reads and one table update per aggregation, no copy to user space".into(),
            }
        }

        fn prepare(&mut self) -> Result<(), CollectError> {
            let object = self.object()?;
            let events_directory = readable_tracefs_events()?;
            let mut all_layouts = Vec::new();
            for clause in self.set.clauses {
                let event = format!("{}:{}", clause.group, clause.event);
                all_layouts.push(layouts(clause, &event_format(&events_directory, &event)?)?);
            }
            let mut probes = Ebpf::load(object).map_err(loading_error)?;
            for (clause, clause_layouts) in self.set.clauses.iter().zip(&all_layouts) {
                let map = probes
                    .map_mut(clause.layout_map)
                    .ok_or_else(|| missing("map", clause.layout_map))?;
                let mut layout = Array::<_, u32>::try_from(map).map_err(loading_error)?;
                layout
                    .set(0, std::process::id(), 0)
                    .map_err(loading_error)?;
                for (index, field) in clause_layouts.iter().enumerate() {
                    let slot = 1 + 2 * index as u32;
                    layout.set(slot, field.offset, 0).map_err(loading_error)?;
                    layout.set(slot + 1, field.size, 0).map_err(loading_error)?;
                }
                tracepoint(&mut probes, clause.program)?
                    .load()
                    .map_err(loading_error)?;
            }
            self.layouts = all_layouts;
            self.probes = Some(probes);
            Ok(())
        }

        fn start(&mut self) -> Result<(), CollectError> {
            let probes = self.probes.as_mut().ok_or_else(|| {
                CollectError::Failed("probes started before they were loaded".into())
            })?;
            for clause in self.set.clauses {
                tracepoint(probes, clause.program)?
                    .attach(clause.group, clause.event)
                    .map_err(loading_error)?;
            }
            Ok(())
        }

        fn stop(&mut self) -> Result<Output, CollectError> {
            let probes = self.probes.take().ok_or_else(|| {
                CollectError::Failed("probes stopped before they were loaded".into())
            })?;
            let mut aggregates = Vec::new();
            for (clause_index, clause) in self.set.clauses.iter().enumerate() {
                for aggregation in clause.aggregations {
                    let is_histogram = aggregation.kind == AggregationKind::Histogram;
                    aggregates.push(ProbeAggregate {
                        name: aggregation.name.to_string(),
                        event: format!("{}:{}", clause.group, clause.event),
                        kind: aggregation.kind,
                        key_fields: aggregation.keys.iter().map(|key| key.to_string()).collect(),
                        value_field: aggregation.value.map(str::to_string),
                        rows: if is_histogram {
                            Vec::new()
                        } else {
                            self.rows(&probes, clause_index, aggregation)?
                        },
                        buckets: if is_histogram {
                            buckets(&probes, aggregation)?
                        } else {
                            Vec::new()
                        },
                    });
                }
            }
            Ok(Output::Probes(aggregates))
        }
    }
}
