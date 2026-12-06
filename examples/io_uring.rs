use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

use io_uring::{IoUring, opcode, squeue, types};
use tracekit::{CounterScope, EventScope};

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
    request: impl Fn(u64, u64) -> squeue::Entry,
) -> std::io::Result<()> {
    for batch_start in (0..CHUNKS).step_by(QUEUE_DEPTH as usize) {
        let batch = (0..QUEUE_DEPTH)
            .map(|slot| request(slot, (batch_start + slot) * CHUNK_BYTES as u64))
            .collect();
        submit_batch_and_wait(ring, batch)?;
    }
    Ok(())
}

#[tracekit::profile(
    process_metrics,
    thread_metrics,
    cpu_counters(CounterScope::Process),
    device(device),
    timeline(Duration::from_millis(50)),
    sample_stacks(997),
    syscall_counts,
    drive_latency(device),
    io_uring_latency,
    probes(tracekit::probes! {
        tracepoint block:block_rq_issue {
            @request_bytes = hist(bytes);
            @requests_by_operation[rwbs] = count();
            @bytes_by_operation[rwbs] = sum(bytes);
        }
        tracepoint syscalls:sys_enter_io_uring_enter / own_process / {
            @enters_by_requests_submitted[to_submit] = count();
        }
    }),
    kernel_events(
        EventScope::Process,
        &[
            "sched:sched_switch",
            "sched:sched_wakeup",
            "io_uring:*",
            "block:block_rq_issue",
            "block:block_rq_complete",
            "filemap:*",
        ],
    ),
    report = "tracekit-report.html",
)]
fn write_then_read(
    device: &str,
    ring: &mut IoUring,
    fd: types::Fd,
    buffers: &AlignedBuffers,
) -> std::io::Result<()> {
    run_batches(ring, |slot, offset| {
        opcode::Write::new(fd, buffers.slot(slot), CHUNK_BYTES as u32)
            .offset(offset)
            .build()
            .flags(squeue::Flags::ASYNC)
    })?;
    submit_batch_and_wait(ring, vec![opcode::Fsync::new(fd).build()])?;
    run_batches(ring, |slot, offset| {
        opcode::Read::new(fd, buffers.slot(slot), CHUNK_BYTES as u32)
            .offset(offset)
            .build()
            .flags(squeue::Flags::ASYNC)
    })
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
    let mut ring = IoUring::new(QUEUE_DEPTH as u32)?;
    let buffers = AlignedBuffers::one_chunk_per_queue_slot();

    write_then_read(&device, &mut ring, types::Fd(file.as_raw_fd()), &buffers)?;
    std::fs::remove_file(&path)?;

    println!("wrote tracekit-report.html");
    Ok(())
}
