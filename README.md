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
