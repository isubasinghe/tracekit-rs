use std::collections::BTreeMap;

use maud::{Markup, PreEscaped, html};

use crate::{ChunkCost, FunctionCost, Profile};

const OPEN_BY_DEFAULT_ABOVE_SHARE: f64 = 0.05;
const SMALLEST_FLAME_FRAME_SHARE: f64 = 0.002;
const SMALLEST_CHUNK_LISTING_SHARE: f64 = 0.005;
const CHUNK_LISTINGS: usize = 20;
const SOURCE_CONTEXT_LINES: u32 = 3;
const LIGHTEST_HEAT_PERCENT: f64 = 10.0;
const DARKEST_HEAT_PERCENT: f64 = 62.0;

const FLAME_SCRIPT: &str = "
const flame = document.getElementById('flame'), readout = document.getElementById('flame-readout');
const reset = () => flame.querySelectorAll('.zoomed,.hidden').forEach(e => e.classList.remove('zoomed', 'hidden'));
flame.addEventListener('click', event => {
  const label = event.target.closest('b');
  if (!label) return;
  reset();
  for (let frame = label.parentElement; ; frame = frame.parentElement.parentElement) {
frame.classList.add('zoomed');
for (const sibling of frame.parentElement.children) if (sibling !== frame) sibling.classList.add('hidden');
if (frame.parentElement === flame) break;
  }
});
flame.addEventListener('mouseover', event => {
  const label = event.target.closest('b');
  if (label) readout.textContent = label.title;
});
document.getElementById('flame-reset').addEventListener('click', reset);
";

#[derive(Default)]
struct CallNode {
    samples: u64,
    callees: BTreeMap<usize, CallNode>,
}

impl CallNode {
    fn self_samples(&self) -> u64 {
        self.samples
            - self
                .callees
                .values()
                .map(|callee| callee.samples)
                .sum::<u64>()
    }

    fn callees_hottest_first(&self) -> Vec<(&usize, &CallNode)> {
        let mut callees: Vec<_> = self.callees.iter().collect();
        callees.sort_by_key(|(_, node)| std::cmp::Reverse(node.samples));
        callees
    }
}

fn call_tree(profile: &Profile) -> CallNode {
    let mut root = CallNode::default();
    for stack in &profile.stacks {
        root.samples += stack.samples;
        let mut node = &mut root;
        for function in &stack.function_indices_root_first {
            node = node.callees.entry(*function).or_default();
            node.samples += stack.samples;
        }
    }
    root
}

fn share(samples: u64, all: u64) -> f64 {
    samples as f64 / all.max(1) as f64
}

fn heat_percent(intensity: f64) -> f64 {
    LIGHTEST_HEAT_PERCENT + intensity * (DARKEST_HEAT_PERCENT - LIGHTEST_HEAT_PERCENT)
}

fn flame_frames(profile: &Profile, caller: &CallNode, all: u64) -> Markup {
    html! {
        @for (function, node) in caller.callees_hottest_first() {
            @if share(node.samples, all) >= SMALLEST_FLAME_FRAME_SHARE {
                @let name = &profile.functions[*function].name;
                @let own_share = share(node.self_samples(), node.samples);
                @let hover = format!(
                    "{name} | {} samples, {:.1}% of all | {:.0}% of that in its own code",
                    node.samples,
                    share(node.samples, all) * 100.0,
                    own_share * 100.0,
                );
                div.f style=(format!("width:{:.3}%", share(node.samples, caller.samples) * 100.0)) {
                    b style=(format!("--heat:{:.0}%", heat_percent(own_share))) title=(hover) { (name) }
                    div.kids { (flame_frames(profile, node, all)) }
                }
            }
        }
    }
}

fn call_tree_rows(profile: &Profile, caller: &CallNode, all: u64) -> Markup {
    html! {
        @for (function, node) in caller.callees_hottest_first() {
            @let percent = share(node.samples, all) * 100.0;
            @let line = html! {
                span.share { (format!("{percent:.1}%")) }
                span.bar { i style=(format!("width:{percent:.1}%")) {} }
                (profile.functions[*function].name) " "
                small { (node.samples) " samples, " (node.self_samples()) " in its own code" }
            };
            @if node.callees.is_empty() {
                div.leaf { (line) }
            } @else {
                details open[share(node.samples, all) >= OPEN_BY_DEFAULT_ABOVE_SHARE] {
                    summary { (line) }
                    (call_tree_rows(profile, node, all))
                }
            }
        }
    }
}

fn hottest_chunks(profile: &Profile) -> Vec<(usize, usize)> {
    let mut hottest: Vec<(usize, usize)> = profile
        .functions
        .iter()
        .enumerate()
        .flat_map(|(function, cost)| (0..cost.chunks.len()).map(move |chunk| (function, chunk)))
        .filter(|(function, chunk)| {
            share(
                profile.functions[*function].chunks[*chunk].self_samples,
                profile.samples,
            ) >= SMALLEST_CHUNK_LISTING_SHARE
        })
        .collect();
    hottest.sort_by_key(|(function, chunk)| {
        std::cmp::Reverse(profile.functions[*function].chunks[*chunk].self_samples)
    });
    hottest.truncate(CHUNK_LISTINGS);
    hottest
}

fn chunk_listing(
    function_index: usize,
    function: &FunctionCost,
    chunk: &ChunkCost,
    all: u64,
    open: bool,
) -> Markup {
    let lines_in_chunk = || {
        function
            .lines
            .iter()
            .filter(|line| chunk.first_line <= line.line && line.line <= chunk.last_line)
    };
    let hottest_line_samples = lines_in_chunk()
        .map(|line| line.self_samples)
        .max()
        .unwrap_or(0)
        .max(1);
    let file = function.source_file.as_deref().unwrap_or("[unknown file]");
    let source = std::fs::read_to_string(file).ok();
    let source_lines: Vec<&str> = source
        .as_deref()
        .map(|text| text.lines().collect())
        .unwrap_or_default();
    let first_shown = chunk.first_line.saturating_sub(SOURCE_CONTEXT_LINES).max(1);
    let last_shown = chunk.last_line + SOURCE_CONTEXT_LINES;
    let line_range = if chunk.first_line == chunk.last_line {
        format!("line {}", chunk.first_line)
    } else {
        format!("lines {}\u{2013}{}", chunk.first_line, chunk.last_line)
    };
    let percent = |samples: u64| {
        if samples == 0 {
            String::new()
        } else {
            format!("{:.1}%", share(samples, all) * 100.0)
        }
    };
    html! {
        details id=(format!("chunk-{function_index}-{}", chunk.first_line)) open[open] {
            summary {
                (function.name) " " (line_range) " "
                small {
                    (percent(chunk.self_samples)) " of all samples in its own code, "
                    (percent(chunk.total_samples)) " with callees, " (file)
                }
            }
            @if source.is_none() {
                p.missing { "Source file not readable on this machine; showing sampled line numbers only." }
            }
            table.src {
                tr { th.number { "line" } th.number { "own code" } th.number { "with callees" } th { "source" } }
                @for number in first_shown..=last_shown {
                    @let cost = lines_in_chunk().find(|line| line.line == number);
                    @if source.is_some() || cost.is_some() {
                        @let own = cost.map_or(0, |line| line.self_samples);
                        @let heat = if own == 0 { 0.0 } else { heat_percent(own as f64 / hottest_line_samples as f64) };
                        tr {
                            td.number { (number) }
                            td.number { (percent(own)) }
                            td.number { (percent(cost.map_or(0, |line| line.total_samples))) }
                            td { pre style=(format!("--heat:{heat:.0}%")) { (source_lines.get(number as usize - 1).copied().unwrap_or("")) " " } }
                        }
                    }
                }
            }
        }
    }
}

fn heat_swatch(heat: f64) -> Markup {
    html! { span style=(format!("--heat:{heat:.0}%")) {} }
}

pub(super) fn profile_sections(profile: &Profile) -> Markup {
    let all = profile.samples;
    let tree = call_tree(profile);
    let listed = hottest_chunks(profile);
    let mut hottest: Vec<(usize, &FunctionCost)> = profile.functions.iter().enumerate().collect();
    hottest.sort_by(|(_, a), (_, b)| {
        b.self_samples
            .cmp(&a.self_samples)
            .then(b.total_samples.cmp(&a.total_samples))
    });
    let percent = |samples: u64| format!("{:.1}%", share(samples, all) * 100.0);
    html! {
        h2 id="flame-graph" { "Flame graph" }
        @if all == 0 {
            p.missing {
                "No CPU samples were taken. Sampling sees only time spent executing, so a workload that is mostly "
                "blocked, or in the kernel when kernel sampling is not permitted, produces none."
            }
        } @else {
            p.note {
                "Each box is a function; its width is its share of CPU samples including everything it calls, and callees sit "
                "below their caller. Darker boxes spend more of their time in their own code rather than in callees. "
                "Click a box to zoom into it. "
                button id="flame-reset" { "Reset zoom" }
            }
            p.legend {
                (heat_swatch(LIGHTEST_HEAT_PERCENT)) " all time in callees "
                (heat_swatch(heat_percent(0.5))) " half "
                (heat_swatch(DARKEST_HEAT_PERCENT)) " all time in own code"
            }
            p.note id="flame-readout" { "Hover a box for details." }
            div.flame id="flame" { (flame_frames(profile, &tree, all)) }
            script { (PreEscaped(FLAME_SCRIPT)) }

            h2 id="functions" { "Functions" }
            p.note {
                "Share of CPU samples. \"Own code\" counts samples taken while the function itself was executing, including "
                "code the compiler inlined into it; \"with callees\" also counts everything it called. Callee attribution needs "
                "frame pointers (" code { "-C force-frame-pointers=yes" } "); own-code attribution does not. "
                "Linked names jump to the function's hottest chunk below."
            }
            table {
                tr { th.number { "own code" } th.number { "with callees" } th.number { "own samples" } th { "function" } }
                @for (index, function) in hottest {
                    tr {
                        td.number { (percent(function.self_samples)) }
                        td.number { (percent(function.total_samples)) }
                        td.number { (function.self_samples) }
                        td {
                            @match listed.iter().find(|(listed_function, _)| *listed_function == index) {
                                Some((_, chunk)) => a href=(format!("#chunk-{index}-{}", function.chunks[*chunk].first_line)) { (function.name) },
                                None => (function.name),
                            }
                        }
                    }
                }
            }

            h2 id="hot-chunks" { "Hot chunks" }
            p.note {
                "The most expensive stretches of code across the whole program, hottest first. A chunk is a run of sampled lines "
                "in one function with at most 3 unsampled lines between neighbours. \"Own code\" is the share of all samples taken "
                "while executing the chunk (or code inlined into it); \"with callees\" adds time spent in functions called from it. "
                "Within a chunk, darker lines took more of its own time. Needs debug info ("
                code { "debug = \"limited\"" } " or more)."
            }
            @if listed.is_empty() {
                p.missing { "No line information was available for the sampled functions." }
            }
            @for (position, (function, chunk)) in listed.iter().enumerate() {
                @let cost = &profile.functions[*function];
                (chunk_listing(*function, cost, &cost.chunks[*chunk], all, position < 5))
            }

            h2 id="calltree" { "Call tree" }
            p.note { "The same data as the flame graph, as an expandable outline. Percentages are of all samples." }
            div.tree { (call_tree_rows(profile, &tree, all)) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LineCost, SampledStack};

    #[test]
    fn call_tree_merges_shared_callers_and_escapes_generic_names() {
        let function = |name: &str, self_samples| FunctionCost {
            name: name.into(),
            source_file: Some("/nonexistent/source.rs".into()),
            in_kernel: false,
            in_guest: false,
            self_samples,
            total_samples: self_samples,
            lines: vec![LineCost {
                line: 7,
                self_samples,
                total_samples: self_samples,
            }],
            chunks: vec![ChunkCost {
                first_line: 7,
                last_line: 7,
                self_samples,
                total_samples: self_samples,
            }],
        };
        let stack = |indices: &[usize], samples| SampledStack {
            function_indices_root_first: indices.to_vec(),
            samples,
        };
        let profile = Profile {
            requested_samples_per_second: 1,
            trigger: Default::default(),
            guest_samples: 0,
            samples: 4,
            lost_samples: 0,
            kernel_included: false,
            functions: vec![
                function("main", 0),
                function("Vec<T>::push", 3),
                function("hash", 1),
            ],
            stacks: vec![stack(&[0, 1], 3), stack(&[0, 2], 1)],
            slice_duration: std::time::Duration::from_millis(100),
            self_samples_by_slice: Vec::new(),
        };
        let tree = call_tree(&profile);
        assert_eq!(tree.callees[&0].samples, 4);
        assert_eq!(tree.callees[&0].self_samples(), 0);
        assert_eq!(tree.callees[&0].callees[&1].samples, 3);
        let html = profile_sections(&profile).into_string();
        assert!(html.contains("Vec&lt;T&gt;::push"));
        assert!(html.contains("<div class=\"f\" style=\"width:75.000%\">"));
        assert!(html.contains("<a href=\"#chunk-1-7\">"));
        assert!(html.contains("<details id=\"chunk-1-7\" open>"));
        assert!(html.contains("<td class=\"number\">7</td><td class=\"number\">75.0%</td>"));
    }
}
