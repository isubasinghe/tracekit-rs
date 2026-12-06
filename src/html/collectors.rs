use maud::{Markup, html};

use super::{Rows, bytes, count, duration, markup_row, or_missing, ratio, row, rows_table};
use crate::{CollectorReport, Output};

fn output_rows(output: &Output) -> Rows {
    match output {
        Output::Process(p) => {
            let memory = p.memory.as_ref();
            let io = p.io.as_ref();
            vec![
                row("user CPU time, all threads", duration(p.user_cpu)),
                row("system CPU time, all threads", duration(p.system_cpu)),
                row("minor page faults", p.minor_faults),
                row("major page faults", p.major_faults),
                row("voluntary context switches", p.voluntary_context_switches),
                row(
                    "involuntary context switches",
                    p.involuntary_context_switches,
                ),
                markup_row(
                    "resident memory at start",
                    or_missing(memory, |m| bytes(m.rss_start_bytes)),
                ),
                markup_row(
                    "resident memory at end",
                    or_missing(memory, |m| bytes(m.rss_end_bytes)),
                ),
                markup_row(
                    "peak resident memory since process start",
                    or_missing(memory, |m| bytes(m.peak_rss_lifetime_bytes)),
                ),
                markup_row(
                    "peak resident memory inside this session",
                    match memory.and_then(|m| m.peak_rss_in_window_bytes) {
                        Some(peak) => html! { (bytes(peak)) },
                        None => {
                            html! { span.missing { "not known: the lifetime peak did not rise during the session" } }
                        }
                    },
                ),
                markup_row("read syscalls", or_missing(io, |io| io.read_syscalls)),
                markup_row("write syscalls", or_missing(io, |io| io.write_syscalls)),
                markup_row(
                    "bytes returned by read syscalls (page cache included)",
                    or_missing(io, |io| bytes(io.read_syscall_bytes)),
                ),
                markup_row(
                    "bytes passed to write syscalls",
                    or_missing(io, |io| bytes(io.write_syscall_bytes)),
                ),
                markup_row(
                    "bytes fetched from storage",
                    or_missing(io, |io| bytes(io.storage_read_bytes)),
                ),
                markup_row(
                    "bytes dirtied for storage",
                    or_missing(io, |io| bytes(io.storage_write_bytes)),
                ),
            ]
        }
        Output::Thread(t) => vec![
            row("thread id", t.tid),
            row("CPU time", duration(t.cpu_time)),
            row("time waiting on the run queue", duration(t.runqueue_wait)),
            row("minor page faults", t.minor_faults),
            row("major page faults", t.major_faults),
            row("voluntary context switches", t.voluntary_context_switches),
            row(
                "involuntary context switches",
                t.involuntary_context_switches,
            ),
        ],
        Output::Cpu(c) => vec![
            row(
                "kernel-mode execution counted",
                if c.kernel_included {
                    "yes"
                } else {
                    "no, user mode only"
                },
            ),
            row("threads attached at start", c.threads_attached_at_start),
            markup_row("cycles", count(&c.cycles)),
            markup_row("instructions", count(&c.instructions)),
            markup_row("instructions per cycle", ratio(c.instructions_per_cycle())),
            markup_row("last-level CPU cache references", count(&c.llc_references)),
            markup_row("last-level CPU cache misses", count(&c.llc_misses)),
            markup_row("last-level CPU cache miss ratio", ratio(c.llc_miss_ratio())),
            markup_row("branches", count(&c.branches)),
            markup_row("branch misses", count(&c.branch_misses)),
            markup_row("branch miss ratio", ratio(c.branch_miss_ratio())),
        ],
        Output::Device(d) => vec![
            row("device (all processes on the machine)", &d.device),
            row("window", duration(d.window)),
            markup_row(
                "read requests",
                html! { (d.read_ops) " " small { (format!("{:.1} per second", d.read_iops)) } },
            ),
            markup_row(
                "write requests",
                html! { (d.write_ops) " " small { (format!("{:.1} per second", d.write_iops)) } },
            ),
            row("bytes read", bytes(d.read_bytes)),
            row("bytes written", bytes(d.write_bytes)),
            markup_row(
                "average read request latency",
                or_missing(d.read_latency_avg, duration),
            ),
            markup_row(
                "average write request latency",
                or_missing(d.write_latency_avg, duration),
            ),
            row(
                "average outstanding requests",
                format!("{:.2}", d.outstanding_requests_avg),
            ),
            row(
                "share of time with a request in flight (not saturation)",
                format!("{:.1}%", d.busy_fraction * 100.0),
            ),
        ],
        #[cfg(feature = "sampling")]
        Output::Profile(p) => vec![
            row(
                "requested samples per second",
                p.requested_samples_per_second,
            ),
            row(
                "sampled on",
                match p.trigger {
                    crate::SampleTrigger::CpuClock => "software CPU clock",
                    crate::SampleTrigger::CpuCycles => "hardware CPU cycles",
                },
            ),
            row("samples kept", p.samples),
            row("samples taken inside a KVM guest", p.guest_samples),
            row("samples lost to buffer overflow", p.lost_samples),
            row(
                "kernel frames included",
                if p.kernel_included {
                    "yes"
                } else {
                    "no, user mode only"
                },
            ),
            row("distinct functions", p.functions.len()),
        ],
        Output::Timeline(t) => vec![
            row("requested interval", duration(t.requested_interval)),
            row("intervals recorded", t.samples.len()),
        ],
        Output::Syscalls(counts) | Output::KernelEvents(counts) => vec![
            row("distinct events counted", counts.events.len()),
            row(
                "events that fired at least once",
                counts.events.iter().filter(|event| event.count > 0).count(),
            ),
            row("total occurrences", counts.total()),
            row(
                "requested but not available",
                if counts.unavailable.is_empty() {
                    "none".to_string()
                } else {
                    counts.unavailable.join(", ")
                },
            ),
        ],
        #[cfg(feature = "ebpf")]
        Output::Latency(latency) => vec![
            row("starts at", &latency.start_event),
            row("ends at", &latency.end_event),
            row("matched by", latency.key_fields.join(", ")),
            row("intervals measured", latency.distribution.count),
            markup_row(
                "half at or below",
                or_missing(latency.distribution.p50, duration),
            ),
            markup_row(
                "99% at or below",
                or_missing(latency.distribution.p99, duration),
            ),
            row(
                "starts the kernel table could not hold",
                latency.intervals_not_tracked,
            ),
        ],
        Output::Probes(aggregates) => aggregates
            .iter()
            .map(|a| {
                row(
                    &format!("@{} on {}", a.name, a.event),
                    format!("{} rows", a.rows.len() + a.buckets.len()),
                )
            })
            .collect(),
        Output::Custom(metrics) => metrics
            .iter()
            .map(|m| row(&m.name, format!("{} {}", m.value, m.unit)))
            .collect(),
    }
}

pub(super) fn collector(collector: &CollectorReport) -> Markup {
    let info = &collector.info;
    html! {
        details {
            summary {
                b { (info.name) }
                @if collector.result.is_err() { " " small { "no measurement" } }
            }
            p.note {
                "scope " (format!("{:?}", info.scope)) ", " (format!("{:?}", info.kind))
                @if let Some(window) = collector.window {
                    ", window " (duration(window.start_offset)) " to " (duration(window.end_offset))
                }
                br;
                "overhead: " (info.overhead)
            }
            @match &collector.result {
                Ok(output) => (rows_table(&output_rows(output))),
                Err(error) => p.missing { "No measurement: " (error) },
            }
        }
    }
}
