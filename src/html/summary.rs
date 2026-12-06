use maud::{Markup, html};

use super::{duration, or_missing};
use crate::{EventCounts, Report, Scope};

const BYTES_PER_MIB: f64 = 1_048_576.0;

const GLOSSARY: [(&str, &str); 11] = [
    (
        "cores",
        "CPU time divided by wall-clock time. 1.0 means one CPU fully busy for the whole interval; 0.25 means a quarter of one.",
    ),
    (
        "own code / user code",
        "Time the CPU spent executing the program's instructions, as opposed to the kernel's.",
    ),
    (
        "kernel on our behalf",
        "Time the CPU spent inside the kernel doing work this process asked for: syscalls, page faults, and io_uring worker threads.",
    ),
    (
        "waiting for a CPU",
        "Time threads were ready to run but no CPU was running them. Above zero means more runnable threads than available cores.",
    ),
    (
        "request latency",
        "Time from a request being handed to the drive's queue until it completed, averaged over the requests that completed in the interval.",
    ),
    (
        "outstanding requests",
        "How many requests were queued at or in progress on the drive, averaged over time. A number that keeps growing means requests arrive faster than the drive finishes them.",
    ),
    (
        "time with a request in flight",
        "Share of time the drive had at least one request to do. Often labelled utilisation elsewhere; on drives that work on many requests at once it does not show how close the drive is to its limit.",
    ),
    (
        "stall pressure",
        "Share of time at least one task anywhere on the machine could not make progress because it was waiting for I/O or for a CPU.",
    ),
    (
        "own code vs with callees",
        "In the profile, own code is CPU spent in a function's own instructions; with callees adds everything it called.",
    ),
    (
        "chunk",
        "A run of nearby source lines in one function that were all seen executing, treated as one unit of cost.",
    ),
    (
        "PMU coverage",
        "Share of the run during which the CPU's hardware counters were actually counting this event. Below 100% the count is an estimate scaled up from the part that was measured.",
    ),
];

fn headline_number(value: f64) -> String {
    match value.abs() {
        v if v >= 100.0 => format!("{value:.0}"),
        v if v >= 10.0 => format!("{value:.1}"),
        _ => format!("{value:.2}"),
    }
}

pub(super) fn tiles(report: &Report) -> Markup {
    html! {
        div.tiles {
            @for metric in report.headline() {
                div.tile {
                    b { (headline_number(metric.value)) }
                    small { " " (metric.unit) }
                    span { (metric.name) }
                }
            }
        }
    }
}

pub(super) fn baseline_comparison(report: &Report, baseline: &Report) -> Markup {
    html! {
        h2 id="baseline" { "Compared with the baseline run" }
        p.note {
            "The same headline numbers from the baseline report, and how far this run moved from them. "
            "Whether a change is good depends on the number: lower is better for times and latencies, higher for throughput."
        }
        table {
            tr { th { "measure" } th.number { "baseline" } th.number { "this run" } th.number { "change" } }
            @for change in report.compare(baseline) {
                tr {
                    th { (change.name) }
                    td.number { (headline_number(change.baseline)) " " (change.unit) }
                    td.number { (headline_number(change.current)) " " (change.unit) }
                    td.number {
                        @match change.relative() {
                            Some(relative) => {
                                (if relative >= 0.0 { "\u{25b2}" } else { "\u{25bc}" })
                                " " (format!("{:.1}%", relative.abs() * 100.0))
                            },
                            None => span.missing { "baseline was zero" },
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn verdicts(report: &Report) -> Markup {
    let phases = report.phases();
    let cores = |value: Option<f64>| or_missing(value, |v| format!("{v:.2}"));
    html! {
        h2 id="verdict" { "What limited the workload" }
        @if phases.is_empty() {
            p.missing {
                "No verdict: it needs a timeline. Add " code { ".timeline(interval)" } " to the session."
            }
        } @else {
            p.note {
                "One verdict per phase; phases are split at the session's marks. Verdicts follow fixed rules of thumb, "
                "listed below, and the evidence under each is what the rules looked at."
            }
            @for phase in &phases {
                h3 {
                    (phase.name) " "
                    small { (format!("{:.2} s to {:.2} s", phase.start.as_secs_f64(), phase.end.as_secs_f64())) }
                }
                p.verdict { (phase.limit.sentence()) }
                ul.note { @for line in &phase.evidence { li { (line) } } }
            }
            details {
                summary { "How these verdicts are decided" }
                ol.note { @for rule in crate::VERDICT_RULES { li { (rule) } } }
            }
            h3 { "Phases side by side" }
            table {
                tr {
                    th { "phase" } th.number { "seconds" } th.number { "own-code cores" } th.number { "kernel cores" }
                    th { "drive" } th.number { "read MiB/s" } th.number { "write MiB/s" } th.number { "read latency" }
                    th.number { "write latency" } th.number { "outstanding" } th { "hottest function" }
                }
                @for phase in &phases {
                    @let hottest = or_missing(phase.hottest_function.as_ref(), |function| html! {
                        (function.name) " " small { (format!("{:.0}%", function.share_of_phase_samples * 100.0)) }
                    });
                    @let leading = html! {
                        th { (phase.name) }
                        td.number { (format!("{:.2}", (phase.end - phase.start).as_secs_f64())) }
                        td.number { (cores(phase.process_user_cores)) }
                        td.number { (cores(phase.process_system_cores)) }
                    };
                    @if phase.devices.is_empty() {
                        tr { (leading) td.missing colspan="6" { "no drive watched" } td { (hottest) } }
                    }
                    @for device in &phase.devices {
                        tr {
                            (leading)
                            td { (device.device) }
                            td.number { (format!("{:.0}", device.read_bytes_per_second / BYTES_PER_MIB)) }
                            td.number { (format!("{:.0}", device.write_bytes_per_second / BYTES_PER_MIB)) }
                            td.number { (or_missing(device.read_latency_avg, duration)) }
                            td.number { (or_missing(device.write_latency_avg, duration)) }
                            td.number { (format!("{:.1}", device.outstanding_requests_avg)) }
                            td { (hottest) }
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn distributions(report: &Report) -> Markup {
    html! {
        @if !report.all_distributions().is_empty() {
            h2 id="distributions" { "Latency distributions" }
            p.note {
                "Durations the program recorded itself with " code { "session.histogram(...)" }
                ", and time between pairs of kernel events measured inside the kernel by eBPF latency collectors. Each bar is the number of recordings at or below that duration and above the previous row's. "
                "Percentiles are bucket upper bounds, at most one eighth above the true value."
            }
            @for (name, distribution) in report.all_distributions() {
                @let fullest = distribution.buckets.iter().map(|bucket| bucket.count).max().unwrap_or(1);
                h3 { (name) }
                p {
                    (distribution.count) " recordings \u{b7} half at or below " (or_missing(distribution.p50, duration))
                    " \u{b7} 90% at or below " (or_missing(distribution.p90, duration))
                    " \u{b7} 99% at or below " (or_missing(distribution.p99, duration))
                    " \u{b7} slowest " (or_missing(distribution.max, duration))
                }
                table.dist {
                    @for bucket in &distribution.buckets {
                        tr {
                            td.number { "\u{2264} " (duration(bucket.at_most)) }
                            td.number { (bucket.count) }
                            td { span.distbar style=(format!("width:{:.1}%", bucket.count as f64 / fullest as f64 * 100.0)) {} }
                        }
                    }
                }
            }
        }
    }
}

fn event_table(counts: &EventCounts, name_heading: &str) -> Markup {
    let fired: Vec<_> = counts
        .events
        .iter()
        .filter(|event| event.count > 0)
        .collect();
    let most = fired.iter().map(|event| event.count).max().unwrap_or(1);
    html! {
        table.dist {
            tr { th { (name_heading) } th.number { "count" } th {} }
            @for event in &fired {
                tr {
                    td { (event.name) }
                    td.number { (event.count) }
                    td { span.distbar style=(format!("width:{:.1}%", event.count as f64 / most as f64 * 100.0)) {} }
                }
            }
        }
        p.note {
            (counts.events.len() - fired.len()) " other counted events never fired."
            @if !counts.unavailable.is_empty() { " Requested but not available on this kernel: " (counts.unavailable.join(", ")) "." }
        }
    }
}

fn denied(report: &Report, collector_name: &str) -> Option<String> {
    report
        .collectors
        .iter()
        .find(|collector| collector.info.name == collector_name)
        .and_then(|collector| collector.result.as_ref().err())
        .map(|error| error.to_string())
}

pub(super) fn kernel_activity(report: &Report) -> Markup {
    html! {
        @if let Some(syscalls) = report.syscalls() {
            h2 id="syscalls" { "Syscalls" }
            p.note {
                "How many times this process entered the kernel through each syscall, across all its threads, counted in the kernel. "
                (syscalls.total()) " in total."
            }
            (event_table(syscalls, "syscall"))
        } @else if let Some(reason) = denied(report, "syscalls") {
            h2 id="syscalls" { "Syscalls" }
            p.missing { "Not measured: " (reason) }
        }
        @if let Some(events) = report.kernel_events() {
            h2 id="kernel-events" { "Kernel events" }
            p.note {
                "How many times each kernel tracepoint fired, "
                (if events.scope == Scope::System { "on every CPU, for every process on the machine." } else { "while one of this process's threads was running." })
                " " code { "filemap:mm_filemap_add_to_page_cache" }
                " counts pages newly put into the page cache: buffered reads that were not already cached, and newly written pages. It is not a cache hit rate, and direct I/O does not touch it."
            }
            (event_table(events, "event"))
        } @else if let Some(reason) = denied(report, "kernel_events") {
            h2 id="kernel-events" { "Kernel events" }
            p.missing { "Not measured: " (reason) }
        }
    }
}

const MOST_PROBE_ROWS_SHOWN: usize = 40;

pub(super) fn probe_results(report: &Report) -> Markup {
    let aggregates: Vec<&crate::ProbeAggregate> = report.probe_results().collect();
    html! {
        @if !aggregates.is_empty() {
            h2 id="probes" { "Kernel probes" }
            p.note {
                "Aggregations the program asked for with " code { "tracekit::probes!" }
                ", computed inside the kernel each time the event fired, on every CPU and for every process unless the probe filters."
            }
            @for aggregate in aggregates {
                h3 { "@" (aggregate.name) " " small { "on " (aggregate.event) } }
                @match aggregate.kind {
                    crate::AggregationKind::Histogram => {
                        @let fullest = aggregate.buckets.iter().map(|bucket| bucket.count).max().unwrap_or(1);
                        p { "Distribution of " code { (aggregate.value_field.as_deref().unwrap_or("")) } " \u{b7} " (aggregate.buckets.iter().map(|bucket| bucket.count).sum::<u64>()) " events" }
                        table.dist {
                            @for bucket in &aggregate.buckets {
                                tr {
                                    td.number { "\u{2264} " (bucket.at_most) }
                                    td.number { (bucket.count) }
                                    td { span.distbar style=(format!("width:{:.1}%", bucket.count as f64 / fullest as f64 * 100.0)) {} }
                                }
                            }
                        }
                    }
                    kind => {
                        @let largest = aggregate.rows.iter().map(|row| row.value).max().unwrap_or(1).max(1);
                        table.dist {
                            tr {
                                @for field in &aggregate.key_fields { th { (field) } }
                                th.number {
                                    @if kind == crate::AggregationKind::Count { "events" }
                                    @else { "sum of " (aggregate.value_field.as_deref().unwrap_or("")) }
                                }
                                th {}
                            }
                            @for row in aggregate.rows.iter().take(MOST_PROBE_ROWS_SHOWN) {
                                tr {
                                    @for part in &row.key { td { (part) } }
                                    td.number { (row.value) }
                                    td { span.distbar style=(format!("width:{:.1}%", row.value as f64 / largest as f64 * 100.0)) {} }
                                }
                            }
                        }
                        @if aggregate.rows.len() > MOST_PROBE_ROWS_SHOWN {
                            p.note { (aggregate.rows.len() - MOST_PROBE_ROWS_SHOWN) " smaller rows not shown." }
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn glossary() -> Markup {
    html! {
        h2 id="glossary" { "Glossary" }
        dl {
            @for (term, meaning) in GLOSSARY {
                dt { (term) }
                dd { (meaning) }
            }
        }
    }
}
