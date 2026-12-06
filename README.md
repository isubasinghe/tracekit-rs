# tracekit

Embeddable Linux profiling for Rust programs and benchmarks. A session brackets a workload and returns typed data.

```rust
use tracekit::{CounterScope, Session};

let mut session = Session::builder()
    .process_metrics()
    .thread_metrics()
    .cpu_counters(CounterScope::Process)
    .device("nvme0n1")
    .start()?;
let ops = session.counter("ops");

run_workload();
session.mark("warm");

let report = session.finish()?;
assert!(report.cpu().unwrap().instructions_per_cycle().unwrap() > 1.0);
```

`nix develop` gives a shell with everything needed to build and test every feature: a stable Rust toolchain, the pinned nightly with `rust-src` used to compile probes (exported as `TRACEKIT_PROBE_CARGO`), `bpf-linker`, and `setcap`/`getcap`. Nothing in the default build needs it; it matters for `--features ebpf`.

`cargo run --release --example cpu` writes `tracekit-report.html`; `cargo run --release --example io -- nvme0n1` prints a full report.
`Report::to_html()` returns one self-contained page (default `html` feature, rendered with `maud`). The `json` feature adds `Report::to_json()` and `Report::from_json()`. With `--no-default-features` the library depends only on `libc`.

## Reading a report

`report.collectors` has one entry per requested collector: its scope, kind, overhead, time window and a `Result`.
A collector that could not measure carries `Err(Unsupported | PermissionDenied | CounterReset | Failed)`; it never reports zero.
`report.process()`, `.thread()`, `.cpu()` and `.device(name)` return `None` when the collector was not requested or did not succeed.

All offsets (`Window`, `Mark`) are measured from one origin taken just before the first collector starts.
`wall` is the innermost window; every collector window is slightly wider, and each one's exact extent is in the report.

## What each collector covers

| Collector | Scope | Source | Covers | Does not cover |
|---|---|---|---|---|
| `process_metrics` | process | `getrusage(RUSAGE_SELF)`, `/proc/self/status`, `/proc/self/io` | every thread, existing or created later, including io_uring worker threads | kernel workers (kworkers, writeback), child processes |
| `thread_metrics` | the thread that called `start()` | `/proc/self/task/<tid>/{schedstat,stat,status}` | that thread only | anything it spawns |
| `cpu_counters(CallingThread)` | the thread that called `start()` | `perf_event_open` | that thread only | anything it spawns |
| `cpu_counters(Process)` | process | `perf_event_open` with `inherit` on every thread alive at `start()` | those threads and all their descendants | a thread spawned by an unattached thread in the instant between enumeration and attach; kernel workers |
| `device(name)` | block device, machine-wide | `/sys/class/block/<name>/stat` | all I/O on the device from every process | attribution to this process |

### Memory

- `rss_start_bytes`, `rss_end_bytes`: resident set size at the two boundaries.
- `peak_rss_lifetime_bytes`: the kernel's high-water mark since process start, not since session start.
- `peak_rss_in_window_bytes`: `Some` only when the high-water mark rose during the session, which is the only case where the interval peak is known.

### Three different caches

- **CPU cache**: `llc_references` and `llc_misses` in `CpuCounters`. These are the kernel's generic last-level-cache events; the exact definition is CPU-specific.
- **Filesystem page cache**: compare `ProcessIo::read_syscall_bytes` (bytes returned by read syscalls, including page-cache hits) with `storage_read_bytes` (bytes the process caused to be fetched from storage). `storage_write_bytes` counts pages dirtied, not completed device writes. The two `*_syscall_bytes` fields and the syscall counts only see `read`/`write`-family syscalls: I/O submitted through io_uring does not appear in them, while `storage_*_bytes` still does.
- **Application caches**: only visible through `session.counter(...)`.

### Hardware counters

- Events are opened in three groups (cycles+instructions, LLC references+misses, branches+misses) so both sides of each ratio are counted over the same scheduled time.
- Each `Count` carries `raw`, `scaled`, `time_enabled` and `time_running`. `coverage() < 1.0` means the PMU was multiplexed and `scaled` is an estimate.
- An event the CPU or hypervisor does not offer is `None`.
- `kernel_included` says whether kernel-mode execution was counted. With `perf_event_paranoid >= 2` and no `CAP_PERFMON` it is `false`. The library never changes that setting; grant it yourself with `sudo setcap cap_perfmon+ep <binary>`.
- Work done on the process's behalf in kernel worker threads is never attributed to the process.

### Block devices

- `read_latency_avg`, `write_latency_avg`: total request time divided by completed requests; `None` when no requests completed. Source resolution is 1 ms.
- `outstanding_requests_avg`: time-weighted average number of in-flight requests.
- `busy_fraction`: share of the window with at least one request in flight. On NVMe and other devices that serve requests in parallel this says nothing about remaining capacity; 1.0 is not saturation.
- A counter that goes backwards (device re-added) yields `CounterReset`.

### Verdicts, phases and comparison

- `report.phases()` splits the run at the session's marks and returns one `PhaseSummary` per phase: average process cores (own code, kernel, waiting for a CPU), per-drive throughput, latency and queue depth, the process's share of each drive's bytes, the hottest function, and a `Limit` verdict with the evidence behind it. It needs a timeline.
- The verdict comes from fixed rules of thumb, exported as `VERDICT_RULES` and printed in the HTML next to the verdicts. They are checked in order and the first match wins. They are a starting point, not a measurement: thread counts are not considered, and a drive at its limit cannot be told apart from one slowed by another process except through the share-of-bytes line.
- The hottest function is named only when the phase has at least 20 CPU samples.
- `report.headline()` is the short list of numbers shown as tiles at the top of the page. `report.compare(&baseline)` pairs them with another run's, and `to_html_compared_with(&baseline)` adds that table to the page. `Report::from_json` (feature `json`) loads a saved run.
- `session.histogram(name)` returns a `Histogram` the program records durations into from any thread; the report holds its count, p50/p90/p99/max and buckets as `report.distributions[name]`. Bucket width is one eighth of the value, so percentiles are upper bounds at most 12.5% high. This is latency as the program sees it. Per-request latency distribution inside the block layer is not collected; that needs kernel tracing.

### Syscalls and kernel events

Both count kernel tracepoints through `perf_event_open`; nothing is traced to a buffer, so there are no lost events and no per-event records.

- `.syscall_counts()` counts entries into every syscall, per syscall name, for all threads of the process (existing ones and their descendants). `report.syscalls()` returns them, largest first; `count("io_uring_enter")` looks one up.
- `.kernel_events(scope, &["sched:sched_switch", "io_uring:*", "block:block_rq_issue", "filemap:*"])` counts any tracepoints, by exact `group:name` or with a trailing `*`. `report.kernel_events()` returns them; patterns that matched nothing are listed in `unavailable`.
- `EventScope::Process` counts an event only when it fires while one of this process's threads is running. That covers syscalls, io_uring submission and page-cache insertion, but misses work done in interrupt context or by kernel threads: block-request completion and page-cache eviction are mostly attributed elsewhere. `EventScope::System` counts on every CPU for every process and needs `CAP_PERFMON` (or `perf_event_paranoid` of 0 or lower).
- `.page_cache_events()` is shorthand for the `filemap:*` events at process scope. `filemap:mm_filemap_add_to_page_cache` counts pages newly put into the page cache (buffered reads that missed, and newly written pages). It is not a hit rate, and direct I/O never touches it.
- **Permissions.** Tracepoint ids live under `/sys/kernel/tracing/events`, which most distributions make readable by root only. Without read access both collectors report `PermissionDenied` and the session carries on. Grant it to the binary with `sudo setcap cap_dac_read_search,cap_perfmon+ep <binary>`, or have an administrator remount tracefs with `mode=755`. The library changes neither.
- **Cost.** One kernel counter per event per thread, so `.syscall_counts()` opens a few hundred file descriptors per thread and reports `Unsupported` if the open-file limit is too low. While any syscall event is enabled, every syscall on the machine takes the kernel's slower traced entry path.

### Timeline

`.timeline(interval)` adds a `Kind::Sampling` collector that records one `TimelineSample` per interval, and the HTML report charts them on a shared time axis with the session's marks. It exists to answer "what was the limit": the drive, CPU, or the kernel I/O path.

| Field | Scope | Meaning |
|---|---|---|
| `process_user_cores`, `process_system_cores` | process, all threads | CPU time per second of wall time, in user code and in the kernel on the process's behalf |
| `process_runqueue_wait_cores` | process, live threads | time threads were runnable but not running, per second; `None` for an interval in which a thread exited |
| `process_storage_*_bytes_per_second` | process | bytes fetched from, and dirtied for, storage |
| `devices` | device, machine-wide | one `DeviceMetrics` per `.device(...)` for that interval: throughput, IOPS, average latency, outstanding requests, busy fraction |
| `system_io_stall_fraction`, `system_cpu_stall_fraction` | machine | share of the interval in which at least one task anywhere was stalled on I/O or on CPU (`/proc/pressure`); `None` if the kernel lacks it |

- The report states the patterns to look for but does not pick a verdict.
- Device latency comes from millisecond counters, so intervals much shorter than about 50 ms are noisy.
- Cost: a thread inside the process waking every interval to read a handful of procfs/sysfs files plus one per live thread.
- cgroup CPU quota throttling is not measured.

### Profiling a test with one attribute

```rust
#[test]
#[tracekit::profile]
fn compaction_is_fast() {
    run_compaction();
}
```

`#[tracekit::profile]` (default `test-macro` feature) starts a session on the first line of the function and finishes it when the function returns or panics, then writes an HTML report. It works on any function with a body, not only tests.

- With no arguments the session has process metrics, thread metrics, process-scope hardware counters, a 50 ms timeline and 997 Hz stack sampling.
- With arguments, the session has exactly what you list. Each argument is a `SessionBuilder` method, written without the dot; a method that takes nothing needs no parentheses. Any builder method works, including `collector(...)` and `guest_symbols(...)`:

  ```rust
  #[test]
  #[tracekit::profile(
      process_metrics,
      device("nvme0n1"),
      timeline(Duration::from_millis(50)),
      sample_stacks(997),
      syscall_counts,
      kernel_events(tracekit::EventScope::Process, &["block:*"]),
  )]
  fn compaction_is_fast() { run_compaction(); }
  ```
- `report = <path>` among the arguments names the HTML file, alone or alongside builder methods: `#[tracekit::profile(report = "compaction.html")]`. A relative path is relative to the working directory, which under `cargo test` is the package root. Missing parent directories are created.
- Without it, the report goes to `target/<profile>/tracekit/<module path>.<function>.html` (next to the test binary's `deps` directory), or into `$TRACEKIT_REPORT_DIR` when that is set. `TestProfile::report_path(name)` returns the path. The path is also printed to stderr, which `cargo test` only shows with `--nocapture` or on failure.
- Scope is the process. `cargo test` runs tests of one binary on parallel threads, so a report also contains whatever other tests ran at the same time. Run the profiled test alone (`cargo test compaction_is_fast`) or with `--test-threads=1` for a clean report.
- If the session cannot start, the function runs unprofiled and says so on stderr; it never fails the test.
- Not supported: `async fn` under `#[tokio::test]` and similar.

### Latency between kernel events (eBPF)

Off by default; build with `--features ebpf`. These collectors load two small eBPF programs that time the gap between a start event and an end event inside the kernel and keep a histogram there, so nothing is copied to user space per event.

- `.drive_latency("nvme0n1")`: time from a request being issued to that drive until the drive completes it (`block:block_rq_issue` to `block:block_rq_complete`, matched on device and sector). Scope is the device: requests from every process count.
- `.io_uring_latency()`: time from this process submitting an io_uring request until it completes (`io_uring:io_uring_submit_req` to `io_uring:io_uring_complete`, matched on the request). Scope is the process.
- `.event_latency(name, scope, start_event, end_event, &[key fields])`: the general form, for any two tracepoints that share one or two 4- or 8-byte fields identifying the thing being timed. `EventScope::Process` only starts intervals on this process's threads; the end may fire anywhere.

Read the two together: if io_uring request latency is close to drive latency the drive is the limit; if it is much larger, time is going in the kernel above the block layer or in queueing.

- Results are `report.latencies()` (`EventLatency`: the two events, the key, a `Distribution`, and `intervals_not_tracked`), and they appear in the report's latency section next to the program's own histograms.
- Only intervals that both start and end inside the measured window are counted. A start whose end never comes is forgotten once 65,536 newer ones are in flight.
- Permissions: `CAP_BPF` and `CAP_PERFMON` to load the programs, plus read access to tracefs (`CAP_DAC_READ_SEARCH`): `sudo setcap cap_bpf,cap_perfmon,cap_dac_read_search+ep <binary>`. Without them the collector reports `PermissionDenied`; if the kernel rejects the programs it reports `Unsupported` with the verifier's message. Either way the rest of the session runs.
- Without the `ebpf` feature the three methods still exist and report `Unsupported`, so the same attribute list compiles either way.
- The compiled programs are checked in as `src/ebpf_probes.o`, so building tracekit needs no BPF toolchain. Their source is `ebpf-probes/`; after changing it, rebuild with a nightly compiler and `bpf-linker` on the path: `cd ebpf-probes && cargo +nightly build --release && cp target/bpfel-unknown-none/release/tracekit-probes ../src/ebpf_probes.o`. The programs carry a `Dual MIT/GPL` license tag, which the kernel requires for the helper that reads event fields.
- Not yet run against a live kernel: this was written without `CAP_BPF`, so the kernel's verifier has not seen these programs. Field-layout parsing, the object's contents and the permission path are tested.

### Writing your own kernel probes

With the `ebpf` feature, `tracekit::probes!` is a small probe language in the style of DTrace and bpftrace. Each clause names a tracepoint, an optional filter, and what to aggregate; the aggregation runs inside the kernel.

```rust
#[tracekit::profile(
    probes(tracekit::probes! {
        tracepoint block:block_rq_issue / bytes >= 4096 / {
            @request_bytes = hist(bytes);
            @requests_by_operation[rwbs] = count();
            @bytes_by_operation[rwbs] = sum(bytes);
        }
        tracepoint syscalls:sys_enter_io_uring_enter / own_process / {
            @enters_by_requests_submitted[to_submit] = count();
        }
    }),
)]
fn workload() { /* … */ }
```

- A clause is `tracepoint group:name`, then optionally `/ condition && condition /`, then `{ statements }`.
- A condition is `field <comparison> whole-number` (`== != < > <= >=`) or `own_process`, which keeps only events fired on this process's threads. Without `own_process` a probe sees every process on the machine.
- A statement is `@name = count();`, `@name = sum(field);` or `@name = hist(field);`. `count` and `sum` may be keyed by one or two fields: `@name[field, field] = …`. `hist` cannot be keyed yet.
- Fields are the tracepoint's own, as listed in `/sys/kernel/tracing/events/<group>/<name>/format`. Fields of 1, 2, 4 or 8 bytes work; a `char[8]` field is shown as text. Longer strings and arrays are not supported.
- Results are `report.probe_results()` (`ProbeAggregate`: rows of key and value, or histogram buckets) and a "Kernel probes" section in the HTML.
- `.probes(tracekit::probes! { … })` is the same thing on the builder.

How it is compiled: the macro turns each clause into an `aya-ebpf` program, and a build script compiles those for the kernel. A crate that writes probes needs

```toml
[build-dependencies]
tracekit-build = "…"
```

```rust
// build.rs
fn main() {
    tracekit_build::compile_probes();
}
```

and, at build time, `bpf-linker` on the path plus a nightly toolchain with the `rust-src` component: either a rustup toolchain named by `TRACEKIT_PROBE_TOOLCHAIN` (default `nightly`), or the path of its `cargo` in `TRACEKIT_PROBE_CARGO`. This repo's `nix develop` shell provides both. If either is missing the build still succeeds with a warning, and the probes report `Unsupported` at run time. Run-time permissions are the same as for the latency collectors.

Limits worth knowing:

- The build script finds probe sets by scanning `src`, `tests`, `examples` and `benches` for the macro's text. A block comment or a brace inside a string within a probe set confuses it.
- An event field that does not exist on the running kernel is reported at `start()` as `Unsupported`, not at compile time, because layouts are read from the running kernel.
- Each `count`/`sum` holds at most 10,240 distinct keys; events for further keys are dropped without being counted.
- The generated programs carry a `Dual MIT/GPL` license tag, which the kernel requires.

### Per-function CPU profile

`.sample_stacks(samples_per_second)` adds a `Kind::Sampling` collector (default `sampling` feature). `report.profile()` then holds, per function, `self_samples` (taken while that function's own code ran) and `total_samples` (including everything it called), plus the sampled stacks. Each function also carries `lines` (per source line, the samples taken on that line and the samples spent in calls made from it) and `chunks`: runs of sampled lines with at most 3 unsampled lines between neighbours, each with its own and with-callees samples. A chunk is the unit to read cost by, since one hot loop usually spreads over several adjacent lines.

The HTML report renders this as a flame graph (click a box to zoom), a function table ordered by cost, the hottest chunks across the whole program with their source and per-line shading, and an expandable call tree.

- Scope is the process: every thread alive at `start()` and all their descendants, sampled on the software `cpu-clock`, so sample share is share of on-CPU time. Blocked or sleeping time is not sampled.
- Kernel frames are included when the process may sample the kernel (`CAP_PERFMON`, or `perf_event_paranoid` of 1 or lower); `kernel_included` says which. They are named from `/proc/kallsyms`, prefixed `[kernel]`, and have no source lines. If the kernel hides symbol addresses (`kptr_restrict`), they all collapse into one `[kernel]` entry; `CAP_SYSLOG` lifts that. Without permission the profile is user mode only.
- `.guest_symbols(elf_path, load_bias)` names code that runs inside a KVM guest started by this process (firmware, a unikernel), which has no symbols in the host process. Call it once per ELF; `load_bias` is the guest address at which the ELF's address 0 sits (0 for a firmware image linked at its run address). A file that cannot be read as an ELF fails `start()`.
  - With any guest image, sampling switches from the software clock to the hardware `cpu-cycles` event (`Profile::trigger` says which), because the kernel reports a guest instruction pointer only for NMI-driven samples. It needs a PMU, so it is unsupported inside most VMs.
  - Guest samples carry no call chain (the kernel does not unwind guests), so each appears as `[guest] <function>` directly under one `[guest]` root, with file and line when the ELF has DWARF. `Profile::guest_samples` counts them; `FunctionCost::in_guest` marks them. An address outside every supplied image is charged to `[guest] (address outside the supplied images)`.
  - Guest code running in the guest's ring 0 is only sampled when the process may sample the kernel (`kernel_included`).
  - Not yet run against a real guest: the ELF resolution and the guest-sample path are tested with synthetic samples only.
- `self_samples_by_slice` holds, per 100 ms slice, the samples each function took in its own code; phases use it to name their hottest function.
- Samples are attributed to the compiled function. Code the compiler inlined is charged to the function it was inlined into.
- `self_samples` is always reliable. `total_samples` and the call tree depend on frame pointers: build your program with `RUSTFLAGS="-C force-frame-pointers=yes"` (this repo's `.cargo/config.toml` does). Without them stacks are truncated or wrong.
- `lost_samples` counts samples dropped because the kernel buffer filled before the drain thread emptied it.
- Cost: an interrupt and stack walk per sample per running thread, a drain thread inside the process that wakes every 100 ms (its samples are filtered out of the profile, but its CPU time and hardware counts are part of process-scope results), and one file descriptor per thread per CPU.
- Line attribution and module-qualified function names need debug info: set `debug = "limited"` (or more) in the profile you build with, as this repo does for `release`. Without it `lines` is empty and the report says so.
- Source listings are read from disk when `to_html()` runs, so generate the page on the machine that has the sources; otherwise only line numbers are shown.
- Marks do not split the profile; it covers the whole session.

## Lifecycle

- A `Session` owns everything it opens; there is no global state. Dropping it without `finish()`, including during a panic, closes its perf file descriptors and stops the sampling thread.
- Sessions may overlap and nest. Each is independent; more concurrent hardware-counter sessions means more PMU multiplexing, visible as lower `coverage()`.
- `Session` is `Send`. Thread-scoped collectors stay bound to the thread that called `start()` and can be finished from another thread; if that thread has exited, the thread collector reports `Failed`.
- `Counter` handles are `Clone + Send + Sync`. `mark()` needs `&mut Session`.
- `start()` prepares every collector (opens descriptors, validates devices) before any measurement begins, then starts them most-expensive-first so the cheapest boundary is closest to the workload. `finish()` stops in reverse.
- `start()` returns `Err` only for hard failures such as a nonexistent device. Unsupported or unpermitted collectors start as missing and are reported as such.

## Extending

Implement `Collector` and pass it to `.collector(...)`. `CollectorInfo::kind` states whether it takes endpoint deltas, samples continuously, or traces events, and `overhead` describes its cost; both are copied into the report. All built-in collectors are `EndpointDelta` and do no work between the boundaries.
