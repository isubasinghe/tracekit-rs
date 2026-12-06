use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

use io_uring::{IoUring, opcode, squeue, types};
use tracekit::{CounterScope, EventScope, Session};

const CHUNK_BYTES: usize = 1 << 20;
const CHUNKS: u64 = 2048;
const QUEUE_DEPTH: u64 = 32;
const DIRECT_IO_ALIGNMENT: usize = 4096;

struct AlignedBuffers {
    start: *mut u8,
    layout: Layout,
}

impl AlignedBuffers {
    fn one_chunk_per_queue_slot() -> Self {
        let layout =
            Layout::from_size_align(CHUNK_BYTES * QUEUE_DEPTH as usize, DIRECT_IO_ALIGNMENT)
                .expect("valid layout");
        let start = unsafe { alloc_zeroed(layout) };
        assert!(!start.is_null(), "buffer allocation failed");
        Self { start, layout }
    }

    fn slot(&self, slot: u64) -> *mut u8 {
        unsafe { self.start.add(slot as usize * CHUNK_BYTES) }
    }
}

impl Drop for AlignedBuffers {
    fn drop(&mut self) {
        unsafe { dealloc(self.start, self.layout) };
    }
}

fn submit_batch_and_wait(ring: &mut IoUring, entries: Vec<squeue::Entry>) -> std::io::Result<()> {
    let submitted = entries.len();
    for entry in &entries {
        unsafe { ring.submission().push(entry).expect("batch fits the queue") };
    }
    ring.submit_and_wait(submitted)?;
    for completion in ring.completion() {
        if completion.result() < 0 {
            return Err(std::io::Error::from_raw_os_error(-completion.result()));
        }
    }
    Ok(())
}

fn run_batches(
    ring: &mut IoUring,
    completed: &tracekit::Counter,
    batch_latency: &tracekit::Histogram,
    request: impl Fn(u64, u64) -> squeue::Entry,
) -> std::io::Result<()> {
    for batch_start in (0..CHUNKS).step_by(QUEUE_DEPTH as usize) {
        let batch = (0..QUEUE_DEPTH)
            .map(|slot| request(slot, (batch_start + slot) * CHUNK_BYTES as u64))
            .collect();
        let submitted = Instant::now();
        submit_batch_and_wait(ring, batch)?;
        batch_latency.record(submitted.elapsed());
        completed.add(QUEUE_DEPTH);
    }
    Ok(())
}

#[cfg(feature = "json")]
fn write_html_against_previous_run(
    report: &tracekit::Report,
) -> Result<(), Box<dyn std::error::Error>> {
    const PREVIOUS_RUN: &str = "tracekit-report.json";
    let html = match std::fs::read_to_string(PREVIOUS_RUN)
        .ok()
        .and_then(|json| tracekit::Report::from_json(&json).ok())
    {
        Some(baseline) => report.to_html_compared_with(&baseline),
        None => report.to_html(),
    };
    std::fs::write("tracekit-report.html", html)?;
    std::fs::write(PREVIOUS_RUN, report.to_json())?;
    Ok(())
}

#[cfg(not(feature = "json"))]
fn write_html_against_previous_run(
    report: &tracekit::Report,
) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::write("tracekit-report.html", report.to_html())?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let device = args
        .next()
        .ok_or("usage: io_uring <block-device, e.g. nvme0n1> [scratch-file-path]")?;
    let path = args
        .next()
        .unwrap_or_else(|| "tracekit-io-uring-example.tmp".into());

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_DIRECT)
        .open(&path)?;
    let fd = types::Fd(file.as_raw_fd());
    let mut ring = IoUring::new(QUEUE_DEPTH as u32)?;
    let buffers = AlignedBuffers::one_chunk_per_queue_slot();

    let mut session = Session::builder()
        .process_metrics()
        .thread_metrics()
        .cpu_counters(CounterScope::Process)
        .device(&device)
        .timeline(Duration::from_millis(50))
        .sample_stacks(997)
        .syscall_counts()
        .kernel_events(
            EventScope::Process,
            &[
                "sched:sched_switch",
                "sched:sched_wakeup",
                "io_uring:*",
                "block:block_rq_issue",
                "block:block_rq_complete",
                "filemap:*",
            ],
        )
        .start()?;
    let completed = session.counter("completed_requests");
    let write_batch_latency = session.histogram("write batch of 32 requests");
    let read_batch_latency = session.histogram("read batch of 32 requests");

    run_batches(
        &mut ring,
        &completed,
        &write_batch_latency,
        |slot, offset| {
            opcode::Write::new(fd, buffers.slot(slot), CHUNK_BYTES as u32)
                .offset(offset)
                .build()
                .flags(squeue::Flags::ASYNC)
        },
    )?;
    submit_batch_and_wait(&mut ring, vec![opcode::Fsync::new(fd).build()])?;
    session.mark("writes done");
    run_batches(
        &mut ring,
        &completed,
        &read_batch_latency,
        |slot, offset| {
            opcode::Read::new(fd, buffers.slot(slot), CHUNK_BYTES as u32)
                .offset(offset)
                .build()
                .flags(squeue::Flags::ASYNC)
        },
    )?;

    let report = session.finish()?;
    std::fs::remove_file(&path)?;

    let process = report.process().ok_or("process metrics missing")?;
    let thread = report.thread().ok_or("thread metrics missing")?;
    println!("wall                         {:?}", report.wall);
    println!(
        "completed requests           {}",
        report.counters["completed_requests"]
    );
    println!("submitting thread CPU        {:?}", thread.cpu_time);
    println!(
        "whole process CPU            {:?} user, {:?} system",
        process.user_cpu, process.system_cpu
    );
    if let Some(io) = &process.io {
        println!(
            "storage bytes read / written {} / {}",
            io.storage_read_bytes, io.storage_write_bytes
        );
    }
    if let Some(dev) = report.device(&device) {
        println!("device {device} (machine-wide)");
        println!(
            "  read / written             {} / {} bytes",
            dev.read_bytes, dev.write_bytes
        );
        println!(
            "  avg read / write latency   {:?} / {:?}",
            dev.read_latency_avg, dev.write_latency_avg
        );
        println!(
            "  avg outstanding requests   {:.2}",
            dev.outstanding_requests_avg
        );
        println!(
            "  time with request in flight {:.1}%",
            dev.busy_fraction * 100.0
        );
    }
    if let Some(syscalls) = report.syscalls() {
        println!("syscalls                     {} total", syscalls.total());
        for event in syscalls
            .events
            .iter()
            .filter(|event| event.count > 0)
            .take(5)
        {
            println!("  {:>8}  {}", event.count, event.name);
        }
    }
    if let Some(events) = report.kernel_events() {
        for event in events.events.iter().filter(|event| event.count > 0).take(8) {
            println!("  {:>8}  {}", event.count, event.name);
        }
    }
    if let Some(timeline) = report.timeline() {
        println!("timeline intervals           {}", timeline.samples.len());
    }
    if let Some(profile) = report.profile() {
        println!(
            "CPU samples                  {} ({} lost)",
            profile.samples, profile.lost_samples
        );
    }
    for collector in &report.collectors {
        if let Err(error) = &collector.result {
            println!("{} did not measure: {error}", collector.info.name);
        }
    }
    for phase in report.phases() {
        println!("{}: {}", phase.name, phase.limit.sentence());
    }
    write_html_against_previous_run(&report)?;
    println!("wrote tracekit-report.html");
    Ok(())
}
