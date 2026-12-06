use std::fmt::Write;

use maud::{Markup, PreEscaped, html};

use crate::{DeviceMetrics, Output, Report, Timeline, TimelineSample};

const VIEW_WIDTH: f64 = 1000.0;
const VIEW_HEIGHT: f64 = 150.0;
const PLOT_LEFT: f64 = 56.0;
const PLOT_RIGHT: f64 = 990.0;
const PLOT_TOP: f64 = 14.0;
const PLOT_BOTTOM: f64 = 128.0;
const TIME_TICKS: u32 = 6;
const BYTES_PER_MIB: f64 = 1_048_576.0;
const AXIS_OVERSHOOT_TOLERATED: f64 = 1.02;

const HOVER_SCRIPT: &str = "
const charts = [...document.querySelectorAll('svg[data-chart]')];
function showInterval(i) {
  const x = TL.left + TL.times[i] / TL.xmax * (TL.right - TL.left);
  charts.forEach((svg, c) => {
const cross = svg.querySelector('.cross');
cross.setAttribute('x1', x); cross.setAttribute('x2', x); cross.style.visibility = 'visible';
const chart = TL.charts[c];
document.getElementById('readout-' + c).textContent = 'at ' + TL.times[i].toFixed(2) + ' s:  ' + chart.series
  .map(s => s.label + ' ' + (s.values[i] == null ? 'not measured' : Number(s.values[i].toPrecision(4)) + ' ' + chart.unit))
  .join('   |   ');
  });
}
charts.forEach(svg => svg.addEventListener('mousemove', event => {
  const box = svg.getBoundingClientRect();
  const viewX = (event.clientX - box.left) / box.width * TL.width;
  const t = (viewX - TL.left) / (TL.right - TL.left) * TL.xmax;
  let nearest = 0;
  TL.times.forEach((time, i) => { if (Math.abs(time - t) < Math.abs(TL.times[nearest] - t)) nearest = i; });
  showInterval(nearest);
}));
";

struct Series {
    label: String,
    values: Vec<Option<f64>>,
}

struct Chart {
    title: String,
    unit: &'static str,
    caveat: &'static str,
    series: Vec<Series>,
}

fn series(
    label: &str,
    timeline: &Timeline,
    value: impl Fn(&TimelineSample) -> Option<f64>,
) -> Series {
    Series {
        label: label.to_string(),
        values: timeline.samples.iter().map(value).collect(),
    }
}

fn device_series(
    label: &str,
    timeline: &Timeline,
    device: &str,
    value: impl Fn(&DeviceMetrics) -> Option<f64>,
) -> Series {
    series(label, timeline, |sample| {
        sample
            .devices
            .iter()
            .find(|metrics| metrics.device == device)
            .and_then(&value)
    })
}

fn charts(timeline: &Timeline) -> Vec<Chart> {
    let mut charts = vec![Chart {
        title: "Process CPU".into(),
        unit: "cores",
        caveat: "All threads of this process, including io_uring workers. \"Waiting for a CPU\" is time threads were runnable but not running; it is missing for intervals in which a thread exited.",
        series: vec![
            series("user code", timeline, |s| s.process_user_cores),
            series("kernel on our behalf", timeline, |s| s.process_system_cores),
            series("waiting for a CPU", timeline, |s| {
                s.process_runqueue_wait_cores
            }),
        ],
    }];
    let process_read = |s: &TimelineSample| {
        s.process_storage_read_bytes_per_second
            .map(|v| v / BYTES_PER_MIB)
    };
    let process_written = |s: &TimelineSample| {
        s.process_storage_write_bytes_per_second
            .map(|v| v / BYTES_PER_MIB)
    };
    let mut devices: Vec<&str> = timeline
        .samples
        .iter()
        .flat_map(|s| s.devices.iter().map(|d| d.device.as_str()))
        .collect();
    devices.sort_unstable();
    devices.dedup();
    if devices.is_empty() {
        charts.push(Chart {
            title: "Process storage traffic".into(),
            unit: "MiB/s",
            caveat: "What this process caused: bytes fetched from storage and bytes dirtied for storage. Buffered writes count when dirtied, not when they reach the device.",
            series: vec![series("read", timeline, process_read), series("written", timeline, process_written)],
        });
    }
    for device in devices {
        let per_second =
            |bytes: u64, m: &DeviceMetrics| bytes as f64 / BYTES_PER_MIB / m.window.as_secs_f64();
        charts.extend([
            Chart {
                title: format!("{device} read throughput"),
                unit: "MiB/s",
                caveat: "Where the two lines overlap, this process is the only reader. A gap is other processes on the same drive.",
                series: vec![
                    device_series("whole drive", timeline, device, |m| Some(per_second(m.read_bytes, m))),
                    series("this process", timeline, process_read),
                ],
            },
            Chart {
                title: format!("{device} write throughput"),
                unit: "MiB/s",
                caveat: "The process line counts bytes when they are dirtied, so with buffered writes it can lead the drive line; with direct I/O they move together. A gap is other processes or filesystem bookkeeping.",
                series: vec![
                    device_series("whole drive", timeline, device, |m| Some(per_second(m.write_bytes, m))),
                    series("this process", timeline, process_written),
                ],
            },
            Chart {
                title: format!("{device} requests completed"),
                unit: "per second",
                caveat: "",
                series: vec![
                    device_series("reads", timeline, device, |m| Some(m.read_iops)),
                    device_series("writes", timeline, device, |m| Some(m.write_iops)),
                ],
            },
            Chart {
                title: format!("{device} average request latency"),
                unit: "ms",
                caveat: "Missing where no request of that kind completed in the interval. The kernel counts in whole milliseconds, so short intervals are coarse.",
                series: vec![
                    device_series("reads", timeline, device, |m| m.read_latency_avg.map(|d| d.as_secs_f64() * 1000.0)),
                    device_series("writes", timeline, device, |m| m.write_latency_avg.map(|d| d.as_secs_f64() * 1000.0)),
                ],
            },
            Chart {
                title: format!("{device} outstanding requests"),
                unit: "requests in flight, average",
                caveat: "",
                series: vec![device_series("outstanding", timeline, device, |m| Some(m.outstanding_requests_avg))],
            },
            Chart {
                title: format!("{device} time with a request in flight"),
                unit: "% of interval",
                caveat: "100% only means the device was never idle. A drive that serves requests in parallel can sit at 100% with capacity to spare, so judge saturation from latency and outstanding requests.",
                series: vec![device_series("busy", timeline, device, |m| Some(m.busy_fraction * 100.0))],
            },
        ]);
    }
    charts.push(Chart {
        title: "Machine-wide stall pressure".into(),
        unit: "% of interval",
        caveat: "Share of time at least one task anywhere on the machine was stalled waiting for I/O or for a CPU (kernel pressure-stall information). Not limited to this process.",
        series: vec![
            series("stalled on I/O", timeline, |s| s.system_io_stall_fraction.map(|v| v * 100.0)),
            series("stalled on CPU", timeline, |s| s.system_cpu_stall_fraction.map(|v| v * 100.0)),
        ],
    });
    charts
}

fn round_axis_maximum(largest: f64) -> f64 {
    if largest <= 0.0 {
        return 1.0;
    }
    let magnitude = 10f64.powf(largest.log10().floor());
    [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|step| step * magnitude)
        .find(|candidate| largest <= *candidate * AXIS_OVERSHOOT_TOLERATED)
        .unwrap_or(largest)
}

fn compact(value: f64) -> String {
    match value {
        0.0 => "0".to_string(),
        v if v >= 100.0 => format!("{v:.0}"),
        v if v >= 10.0 => format!("{v:.1}"),
        v => format!("{v:.2}"),
    }
}

fn line_path(
    times: &[f64],
    values: &[Option<f64>],
    x: impl Fn(f64) -> f64,
    y: impl Fn(f64) -> f64,
) -> String {
    let mut path = String::new();
    let mut pen_down = false;
    for (time, value) in times.iter().zip(values) {
        match value {
            Some(value) => {
                let _ = write!(
                    path,
                    "{}{:.1} {:.1} ",
                    if pen_down { "L" } else { "M" },
                    x(*time),
                    y(*value)
                );
                pen_down = true;
            }
            None => pen_down = false,
        }
    }
    path
}

fn chart_figure(
    index: usize,
    chart: &Chart,
    times: &[f64],
    time_axis_end: f64,
    marks: &[(f64, &str)],
) -> Markup {
    let largest = chart
        .series
        .iter()
        .flat_map(|s| s.values.iter().flatten())
        .fold(0.0, |a: f64, b| a.max(*b));
    let axis_maximum = round_axis_maximum(largest);
    let x = |time: f64| PLOT_LEFT + time / time_axis_end * (PLOT_RIGHT - PLOT_LEFT);
    let y = |value: f64| PLOT_BOTTOM - value / axis_maximum * (PLOT_BOTTOM - PLOT_TOP);
    let at = |position: f64| format!("{position:.1}");
    let series_class = |slot: usize| format!("s s{}", slot + 1);
    html! {
        figure.chart {
            figcaption {
                b { (chart.title) }
                small { (chart.unit) }
                @if chart.series.len() > 1 {
                    @for (slot, series) in chart.series.iter().enumerate() {
                        span.key {
                            svg viewBox="0 0 26 8" { line class=(series_class(slot)) x1="0" y1="4" x2="26" y2="4" {} }
                            " " (series.label)
                        }
                    }
                }
            }
            svg viewBox=(format!("0 0 {VIEW_WIDTH} {VIEW_HEIGHT}")) data-chart=(index) role="img" aria-label=(chart.title) {
                @for fraction in [0.0, 0.5, 1.0] {
                    @let value = axis_maximum * fraction;
                    line.grid x1=(PLOT_LEFT) x2=(PLOT_RIGHT) y1=(at(y(value))) y2=(at(y(value))) {}
                    text.tick x=(PLOT_LEFT - 6.0) y=(at(y(value) + 3.5)) text-anchor="end" { (compact(value)) }
                }
                @for tick in 0..=TIME_TICKS {
                    @let time = time_axis_end * tick as f64 / TIME_TICKS as f64;
                    @let anchor = match tick {
                        0 => "start",
                        TIME_TICKS => "end",
                        _ => "middle",
                    };
                    text.tick x=(at(x(time))) y=(PLOT_BOTTOM + 14.0) text-anchor=(anchor) { (format!("{time:.2} s")) }
                }
                @for (time, name) in marks {
                    line.mark x1=(at(x(*time))) x2=(at(x(*time))) y1=(PLOT_TOP) y2=(PLOT_BOTTOM) {}
                    text.tick x=(at(x(*time) - 4.0)) y=(PLOT_TOP - 3.0) text-anchor="end" { (name) }
                }
                @for (slot, series) in chart.series.iter().enumerate() {
                    path class=(series_class(slot)) d=(line_path(times, &series.values, x, y)) {}
                }
                line.cross x1="0" x2="0" y1=(PLOT_TOP) y2=(PLOT_BOTTOM) {}
            }
            p.readout id=(format!("readout-{index}")) { "Hover the chart to read values." }
            @if !chart.caveat.is_empty() { p.note { (chart.caveat) } }
        }
    }
}

fn json_number(value: Option<f64>) -> String {
    value
        .filter(|v| v.is_finite())
        .map_or_else(|| "null".to_string(), |v| format!("{v:.6}"))
}

fn hover_script(charts: &[Chart], times: &[f64], time_axis_end: f64) -> Markup {
    let list = |values: &mut dyn Iterator<Item = String>| values.collect::<Vec<_>>().join(",");
    let mut script = format!(
        "const TL = {{width:{VIEW_WIDTH},left:{PLOT_LEFT},right:{PLOT_RIGHT},xmax:{time_axis_end:.6},times:[{}],charts:[",
        list(&mut times.iter().map(|time| json_number(Some(*time)))),
    );
    for chart in charts {
        let _ = write!(script, "{{unit:\"{}\",series:[", chart.unit);
        for series in &chart.series {
            let label = series.label.replace(['\\', '"', '<'], "");
            let _ = write!(
                script,
                "{{label:\"{label}\",values:[{}]}},",
                list(&mut series.values.iter().map(|value| json_number(*value)))
            );
        }
        script.push_str("]},");
    }
    script.push_str("]};");
    script.push_str(HOVER_SCRIPT);
    html! { script { (PreEscaped(script)) } }
}

fn table_view(charts: &[Chart], times: &[f64]) -> Markup {
    html! {
        details {
            summary { "Timeline as a table" }
            table {
                tr {
                    th.number { "interval midpoint" }
                    @for chart in charts {
                        @for series in &chart.series {
                            th.number { (chart.title) ": " (series.label) " " small { (chart.unit) } }
                        }
                    }
                }
                @for (row, time) in times.iter().enumerate() {
                    tr {
                        td.number { (format!("{time:.3} s")) }
                        @for series in charts.iter().flat_map(|chart| &chart.series) {
                            @match series.values[row] {
                                Some(value) => td.number { (compact(value)) },
                                None => td.number.missing { "not measured" },
                            }
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn timeline_section(report: &Report) -> Markup {
    let Some((timeline, window)) = report.collectors.iter().find_map(|collector| {
        match (&collector.result, collector.window) {
            (Ok(Output::Timeline(timeline)), Some(window)) => Some((timeline, window)),
            _ => None,
        }
    }) else {
        return html! {};
    };
    let wall_start = report.wall_window.start_offset.as_secs_f64();
    let timeline_start_after_wall_start = window.start_offset.as_secs_f64() - wall_start;
    let times: Vec<f64> = timeline
        .samples
        .iter()
        .map(|sample| {
            ((sample.start_offset + sample.end_offset).as_secs_f64() / 2.0
                + timeline_start_after_wall_start)
                .max(0.0)
        })
        .collect();
    let time_axis_end = times
        .iter()
        .fold(report.wall.as_secs_f64(), |a, b| a.max(*b))
        .max(f64::MIN_POSITIVE);
    let marks: Vec<(f64, &str)> = report
        .marks
        .iter()
        .map(|mark| {
            (
                (mark.offset.as_secs_f64() - wall_start).max(0.0),
                mark.name.as_str(),
            )
        })
        .collect();
    let charts = charts(timeline);
    html! {
        h2 id="timeline" { "Timeline" }
        p.note {
            "Every chart shares one time axis, in seconds since the workload started; hovering any chart reads the same instant "
            "on all of them. Each point is the average over one sampling interval. Dashed vertical lines are the session's marks."
        }
        p.note { "What limits the workload shows up as a pattern across charts:" }
        ul.note {
            li { b { "The drive" } ": request latency and outstanding requests climb while throughput stops rising." }
            li {
                b { "CPU" } ": user-code cores sit at the number of busy threads and \"waiting for a CPU\" rises above zero, "
                "while the device has few outstanding requests."
            }
            li {
                b { "The kernel I/O path" } ": \"kernel on our behalf\" dominates the CPU chart while the device still shows "
                "low latency and few outstanding requests."
            }
        }
        @for (index, chart) in charts.iter().enumerate() {
            (chart_figure(index, chart, &times, time_axis_end, &marks))
        }
        (hover_script(&charts, &times, time_axis_end))
        (table_view(&charts, &times))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_shapes_are_closed_so_later_shapes_do_not_nest_inside_them() {
        let chart = Chart {
            title: "t".into(),
            unit: "u",
            caveat: "",
            series: vec![Series {
                label: "a".into(),
                values: vec![Some(1.0), Some(2.0)],
            }],
        };
        let svg = chart_figure(0, &chart, &[0.0, 1.0], 1.0, &[(0.5, "mark")]).into_string();
        assert_eq!(svg.matches("<line").count(), svg.matches("</line>").count());
        assert_eq!(svg.matches("<path").count(), svg.matches("</path>").count());
    }

    #[test]
    fn axis_maximum_rounds_up_and_lines_break_at_missing_values() {
        assert_eq!(round_axis_maximum(0.0), 1.0);
        assert_eq!(round_axis_maximum(3.2), 5.0);
        assert_eq!(round_axis_maximum(130.0), 200.0);
        let path = line_path(
            &[0.0, 1.0, 2.0, 3.0],
            &[Some(1.0), None, Some(2.0), Some(3.0)],
            |t| t,
            |v| v,
        );
        assert_eq!(path, "M0.0 1.0 M2.0 2.0 L3.0 3.0 ");
    }
}
