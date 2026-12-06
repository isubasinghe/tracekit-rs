use std::fmt::Display;
use std::time::Duration;

use maud::{DOCTYPE, Markup, PreEscaped, Render, html};

use crate::{Count, Report};

mod collectors;
#[cfg(feature = "sampling")]
mod profile;
mod summary;
mod timeline_charts;

const STYLE: &str = "
:root { color-scheme: light dark; font: 14px/1.45 system-ui, sans-serif; --surface-1: #ffffff; --text-primary: #191919; --text-secondary: #666666; --grid: #e6e6e6; --series-1: #257de0; --series-2: #f47230; --series-3: #00b894; }
@media (prefers-color-scheme: dark) { :root { --surface-1: #191919; --text-primary: #efefef; --text-secondary: #9c9c9c; --grid: #383838; --series-1: #338ced; --series-2: #e76624; --series-3: #00a888; } }
body { max-width: 72rem; margin: 0 auto; padding: 0 1rem 4rem; background: var(--surface-1); color: var(--text-primary); }
.chart { margin: 1.2rem 0 0; }
.chart figcaption small { margin-left: .4rem; }
.chart svg { display: block; width: 100%; height: auto; }
.key { margin-left: 1.2rem; white-space: nowrap; }
.key svg { display: inline-block; width: 26px; height: 8px; vertical-align: middle; }
.s { fill: none; stroke-width: 2; vector-effect: non-scaling-stroke; stroke-linejoin: round; }
.s1 { stroke: var(--series-1); }
.s2 { stroke: var(--series-2); stroke-dasharray: 7 4; }
.s3 { stroke: var(--series-3); stroke-dasharray: 2 3; }
.grid { stroke: var(--grid); stroke-width: 1; vector-effect: non-scaling-stroke; }
.mark { stroke: var(--text-secondary); stroke-width: 1; stroke-dasharray: 3 3; vector-effect: non-scaling-stroke; }
.cross { stroke: var(--text-primary); stroke-width: 1; vector-effect: non-scaling-stroke; visibility: hidden; }
.tick { font-size: 10px; fill: var(--text-secondary); }
.readout { margin: 0; min-height: 1.5em; font-family: ui-monospace, monospace; font-size: 12px; color: var(--text-secondary); }
nav { position: sticky; top: 0; background: var(--surface-1); padding: .6rem 0; border-bottom: 1px solid GrayText; }
nav a { margin-right: 1rem; }
table { border-collapse: collapse; margin: .5rem 0 1rem; }
td, th { padding: .15rem .8rem .15rem 0; text-align: left; vertical-align: top; }
td.number, th.number { text-align: right; font-variant-numeric: tabular-nums; }
.missing { color: GrayText; font-style: italic; }
.note { color: GrayText; max-width: 60rem; }
.tree, .tree details { font-family: ui-monospace, monospace; font-size: 12.5px; }
.tree details, .tree .leaf { margin-left: 1.1rem; }
.tree summary, .tree .leaf { white-space: nowrap; }
.tree .leaf { padding-left: 1rem; }
.share { display: inline-block; width: 3.6rem; text-align: right; }
.bar { display: inline-block; width: 6rem; height: .6rem; margin: 0 .5rem; background: color-mix(in srgb, GrayText 25%, transparent); }
.bar i { display: block; height: 100%; background: #4a7dbd; }
small { color: GrayText; }
.tiles { display: flex; flex-wrap: wrap; gap: .8rem 2rem; margin: 1rem 0; }
.tile b { font-size: 1.6rem; font-variant-numeric: tabular-nums; }
.tile span { display: block; font-size: 12px; color: var(--text-secondary); }
.verdict { font-size: 1.15rem; margin: .2rem 0; }
h3 small { font-weight: normal; margin-left: .5rem; }
.dist td { padding-top: 0; padding-bottom: 0; }
.distbar { display: inline-block; height: .7rem; min-width: 1px; background: var(--series-1); vertical-align: middle; }
.dist td:last-child { width: 24rem; }
dt { font-weight: 600; margin-top: .6rem; }
dd { margin: 0; color: var(--text-secondary); max-width: 60rem; }
details > summary { cursor: pointer; }
.flame, .kids { display: flex; align-items: flex-start; }
.f { flex: none; min-width: 0; }
.f.zoomed { width: 100% !important; }
.f.hidden { display: none; }
.f > b { display: block; height: 18px; padding: 0 4px; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; cursor: pointer; font: 11px/18px ui-monospace, monospace; color: var(--text-primary); background: color-mix(in oklab, #2f6fd0 var(--heat), var(--surface-1)); border-right: 2px solid var(--surface-1); border-bottom: 2px solid var(--surface-1); }
.f > b:hover { outline: 2px solid var(--surface-1)Text; outline-offset: -3px; }
.legend span { display: inline-block; width: 1.6rem; height: .8rem; margin: 0 .3rem 0 1rem; vertical-align: middle; background: color-mix(in oklab, #2f6fd0 var(--heat), var(--surface-1)); }
.src { font-size: 12.5px; }
.src td { padding-top: 0; padding-bottom: 0; }
.src pre { margin: 0; padding: 0 .4rem; font: 12.5px/1.5 ui-monospace, monospace; background: color-mix(in oklab, #2f6fd0 var(--heat), var(--surface-1)); }
#flame-readout { min-height: 1.5em; font-family: ui-monospace, monospace; font-size: 12px; }
";

fn bytes(value: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut scaled = value as f64;
    let mut unit = 0;
    while scaled >= 1024.0 && unit < UNITS.len() - 1 {
        scaled /= 1024.0;
        unit += 1;
    }
    format!("{scaled:.1} {} ({value} bytes)", UNITS[unit])
}

fn missing() -> Markup {
    html! { span.missing { "not measured" } }
}

fn or_missing<T, R: Render>(value: Option<T>, show: impl Fn(T) -> R) -> Markup {
    match value {
        Some(value) => html! { (show(value)) },
        None => missing(),
    }
}

fn count(count: &Option<Count>) -> Markup {
    or_missing(count.as_ref(), |c| {
        html! {
            (c.scaled) " "
            small { "scaled from " (c.raw) " raw, PMU coverage " (format!("{:.1}%", c.coverage() * 100.0)) }
        }
    })
}

fn ratio(value: Option<f64>) -> Markup {
    or_missing(value, |v| format!("{v:.4}"))
}

fn duration(value: Duration) -> String {
    format!("{value:.3?}")
}

type Rows = Vec<(String, Markup)>;

fn row(label: &str, value: impl Display) -> (String, Markup) {
    (label.to_string(), html! { (value) })
}

fn markup_row(label: &str, value: Markup) -> (String, Markup) {
    (label.to_string(), value)
}

fn rows_table(rows: &Rows) -> Markup {
    html! {
        table {
            @for (label, value) in rows {
                tr { th { (label) } td { (value) } }
            }
        }
    }
}

impl Report {
    pub fn to_html(&self) -> String {
        self.render_html(None)
    }

    pub fn to_html_compared_with(&self, baseline: &Report) -> String {
        self.render_html(Some(baseline))
    }

    #[cfg(feature = "sampling")]
    fn profile_sections(&self) -> Option<Markup> {
        self.profile().map(profile::profile_sections)
    }

    #[cfg(not(feature = "sampling"))]
    fn profile_sections(&self) -> Option<Markup> {
        None
    }

    fn marks_and_counters(&self) -> Rows {
        let marks = self.marks.iter().map(|mark| {
            let since_wall_start = mark.offset.saturating_sub(self.wall_window.start_offset);
            row(
                &format!("mark: {}", mark.name),
                format!("{} after start", duration(since_wall_start)),
            )
        });
        let counters = self
            .counters
            .iter()
            .map(|(name, value)| row(&format!("counter: {name}"), value));
        marks.chain(counters).collect()
    }

    fn render_html(&self, baseline: Option<&Report>) -> String {
        let profile_sections = self.profile_sections();
        let has_timeline = self
            .timeline()
            .is_some_and(|timeline| !timeline.samples.is_empty());
        let page = html! {
            (DOCTYPE)
            html lang="en" {
                head {
                    meta charset="utf-8";
                    title { "tracekit report" }
                    style { (PreEscaped(STYLE)) }
                }
                body {
                    nav {
                        a href="#verdict" { "Verdict" }
                        @if baseline.is_some() { a href="#baseline" { "Baseline" } }
                        a href="#timeline" { "Timeline" }
                        @if !self.all_distributions().is_empty() { a href="#distributions" { "Latency" } }
                        @if profile_sections.is_some() {
                            a href="#flame-graph" { "Flame graph" }
                            a href="#functions" { "Functions" }
                            a href="#hot-chunks" { "Hot chunks" }
                            a href="#calltree" { "Call tree" }
                        }
                        a href="#collectors" { "Raw measurements" }
                        a href="#glossary" { "Glossary" }
                    }
                    h1 { "tracekit report" }
                    (summary::tiles(self))
                    (rows_table(&self.marks_and_counters()))
                    (summary::verdicts(self))
                    @if let Some(baseline) = baseline { (summary::baseline_comparison(self, baseline)) }
                    @if has_timeline {
                        (timeline_charts::timeline_section(self))
                    } @else {
                        h2 id="timeline" { "Timeline" }
                        p.missing {
                            "No timeline was recorded. Add " code { ".timeline(interval)" }
                            " to the session to chart CPU and device activity over time."
                        }
                    }
                    (summary::distributions(self))
                    (summary::kernel_activity(self))
                    (summary::probe_results(self))
                    @if let Some(sections) = profile_sections { (sections) }
                    h2 id="collectors" { "Raw measurements" }
                    p.note {
                        "Everything each collector returned, with its scope and the exact window it measured "
                        "(offsets from the moment the first collector started). Click a collector to expand it."
                    }
                    @for collector in &self.collectors { (collectors::collector(collector)) }
                    (summary::glossary())
                }
            }
        };
        page.into_string()
    }
}
