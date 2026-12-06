# tracekit

A Linux profiler that you compile into a Rust program or test.
It measures one workload and gives you typed data and an HTML report.

```rust
#[test]
#[tracekit::profile]
fn compaction_is_fast() {
    run_compaction();
}
```

The report goes to `target/<profile>/tracekit/<module>.<function>.html`.

## Use it from code

```rust
use tracekit::{CounterScope, Session};

let mut session = Session::builder()
    .process_metrics()
    .cpu_counters(CounterScope::Process)
    .device("nvme0n1")
    .sample_stacks(997)
    .start()?;

run_workload();
session.mark("warm");

let report = session.finish()?;
std::fs::write("report.html", report.to_html())?;
```

A collector that cannot measure returns an error in the report. It never returns zero.

## Collectors

| Builder method | Scope | What you get |
|---|---|---|
| `process_metrics` | process | CPU time, faults, context switches, memory, storage bytes |
| `thread_metrics` | calling thread | CPU time, run-queue wait, faults, switches |
| `cpu_counters(scope)` | thread or process | cycles, instructions, cache and branch misses |
| `device(name)` | drive, all processes | throughput, IOPS, average latency, queue depth |
| `timeline(interval)` | process, drive, machine | the above as a time series, with charts |
| `sample_stacks(hz)` | process | cost per function and per line, flame graph |
| `syscall_counts` | process | calls per syscall |
| `kernel_events(scope, patterns)` | process or machine | hits per tracepoint |
| `drive_latency(name)` | drive, all processes | latency histogram per drive request |
| `io_uring_latency` | process | latency histogram per io_uring request |
| `event_latency(...)` | process or machine | latency between two tracepoints |
| `probes(...)` | machine | your own kernel probes |
| `collector(...)` | yours | any type that implements `Collector` |

The last four rows before `collector` use eBPF. They need `--features ebpf`.

The session also has `counter(name)`, `histogram(name)` and `mark(name)`.
Marks divide the report into phases.

## The attribute

Each argument is a builder method without the dot.
With no arguments, you get a default set.

```rust
#[tracekit::profile(
    process_metrics,
    device("nvme0n1"),
    sample_stacks(997),
    report = "compaction.html",
)]
```

- The attribute works on any function with a body.
- A panic still writes the report.
- A session that cannot start does not fail the test.
- The attribute does not support `async fn`.
- `cargo test` runs tests in parallel. Run one test alone to get a clean report.

## Kernel probes

`tracekit::probes!` is a small language in the style of DTrace.
The aggregation runs in the kernel.

```rust
probes(tracekit::probes! {
    tracepoint block:block_rq_issue / bytes >= 4096 / {
        @sizes = hist(bytes);
        @by_op[rwbs] = count();
        @bytes_by_op[rwbs] = sum(bytes);
    }
    tracepoint syscalls:sys_enter_io_uring_enter / own_process / {
        @enters[to_submit] = count();
    }
})
```

- A filter is `field <comparison> number` or `own_process`. Join filters with `&&`.
- `count` and `sum` accept a key of one or two fields. `hist` accepts no key.
- A field must be 1, 2, 4 or 8 bytes. Find field names in `/sys/kernel/tracing/events/<group>/<name>/format`.
- A probe without `own_process` sees all processes.
- Probes attach only to tracepoints.

A crate that writes probes needs a build script:

```rust
// build.rs
fn main() {
    tracekit_build::compile_probes();
}
```

The build script needs `bpf-linker` and a nightly toolchain with `rust-src`.
Set `TRACEKIT_PROBE_TOOLCHAIN` to a rustup toolchain, or `TRACEKIT_PROBE_CARGO` to a cargo binary.
If the toolchain is missing, the build passes with a warning and the probes report `Unsupported`.

## Permissions

The library never changes kernel settings. Grant capabilities to the binary:

```
sudo setcap cap_perfmon,cap_bpf,cap_dac_read_search,cap_syslog+ep <binary>
```

| Capability | Needed for |
|---|---|
| `cap_perfmon` | kernel stacks, kernel time in counters, machine-wide events |
| `cap_dac_read_search` | syscall counts, kernel events, all eBPF collectors |
| `cap_bpf` | all eBPF collectors |
| `cap_syslog` | kernel function names |

A rebuild removes the capabilities. Run the binary directly, not through `cargo run`.

## Read the numbers correctly

- Drive numbers include I/O from all processes.
- `busy_fraction` of 1.0 does not mean an NVMe drive is full. NVMe drives serve requests in parallel.
- io_uring I/O does not appear in `read_syscall_bytes` or `write_syscall_bytes`. It does appear in `storage_*_bytes`.
- `storage_write_bytes` counts pages made dirty, not writes that the drive completed.
- `peak_rss_lifetime_bytes` is the peak since the process started, not since the session started.
- `Count::coverage()` below 1.0 means the counter did not run the full time. The `scaled` value is then an estimate.
- Work that kernel threads do for the process is not counted for the process.
- Stack samples show time on a CPU. They do not show time blocked.
- Call trees need frame pointers: `-C force-frame-pointers=yes`.
- Line numbers need debug info: `debug = "limited"` or more.
- The verdict on each phase comes from fixed rules of thumb. The report prints the rules.

## Build

- `nix develop` gives all tools. With direnv, run `direnv allow` one time.
- `cargo build` needs only stable Rust.
- `cargo build --no-default-features` depends only on `libc`.
- Features: `sampling`, `html`, `test-macro` (all default), `json`, `ebpf`.

Examples: `cpu`, `io`, `io_uring`.

```
cargo run --release --example cpu
cargo run --release --example io_uring -- nvme0n1
```

## Status

- Tested on one machine with kernel 6.9.
- `guest_symbols` (symbols for code in a KVM guest) has tests only with synthetic samples.
- The compiled latency probes are in `src/ebpf_probes.o`. Their source is in `ebpf-probes/`.
- eBPF programs carry a `Dual MIT/GPL` tag. The kernel requires a GPL-compatible tag.
