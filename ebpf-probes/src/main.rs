#![no_std]
#![no_main]

use aya_ebpf::helpers::{bpf_get_current_pid_tgid, bpf_ktime_get_ns};
use aya_ebpf::macros::{map, tracepoint};
use aya_ebpf::maps::{Array, LruHashMap, PerCpuArray};
use aya_ebpf::programs::TracePointContext;

mod config;
#[path = "../../src/latency_buckets.rs"]
mod latency_buckets;

use config::{
    ANY_TASK, INTERVALS_NOT_TRACKED_SLOT, IntervalConfig, LARGEST_FIELD_OFFSET, LATENCY_SLOTS,
    UNUSED_FIELD,
};

const INTERVALS_IN_FLIGHT: u32 = 65536;
const _: () = assert!(INTERVALS_NOT_TRACKED_SLOT as usize == latency_buckets::HISTOGRAM_BUCKETS);

#[map]
static CONFIG: Array<IntervalConfig> = Array::with_max_entries(1, 0);

#[map]
static STARTED_AT_NS: LruHashMap<[u64; 2], u64> =
    LruHashMap::with_max_entries(INTERVALS_IN_FLIGHT, 0);

#[map]
static LATENCY: PerCpuArray<u64> = PerCpuArray::with_max_entries(LATENCY_SLOTS, 0);

fn field(ctx: &TracePointContext, offset: u32, size: u32) -> Option<u64> {
    let offset = offset & LARGEST_FIELD_OFFSET;
    match size {
        UNUSED_FIELD => Some(0),
        4 => unsafe { ctx.read_at::<u32>(offset as usize) }
            .ok()
            .map(u64::from),
        8 => unsafe { ctx.read_at::<u64>(offset as usize) }.ok(),
        _ => None,
    }
}

fn key(ctx: &TracePointContext, offsets: [u32; 2], sizes: [u32; 2]) -> Option<[u64; 2]> {
    Some([
        field(ctx, offsets[0], sizes[0])?,
        field(ctx, offsets[1], sizes[1])?,
    ])
}

fn count(slot: u32) {
    if let Some(counter) = LATENCY.get_ptr_mut(slot) {
        unsafe { *counter += 1 };
    }
}

fn record_start(ctx: &TracePointContext) -> Option<()> {
    let config = CONFIG.get(0)?;
    if config.starting_tgid != ANY_TASK
        && (bpf_get_current_pid_tgid() >> 32) as u32 != config.starting_tgid
    {
        return None;
    }
    if config.start_filter_size != UNUSED_FIELD
        && field(ctx, config.start_filter_offset, config.start_filter_size)?
            != config.start_filter_value
    {
        return None;
    }
    let key = key(ctx, config.start_key_offsets, config.key_sizes)?;
    let now = unsafe { bpf_ktime_get_ns() };
    if STARTED_AT_NS.insert(&key, &now, 0).is_err() {
        count(INTERVALS_NOT_TRACKED_SLOT);
    }
    Some(())
}

fn record_end(ctx: &TracePointContext) -> Option<()> {
    let config = CONFIG.get(0)?;
    let key = key(ctx, config.end_key_offsets, config.key_sizes)?;
    let started = *unsafe { STARTED_AT_NS.get(&key) }?;
    let _ = STARTED_AT_NS.remove(&key);
    let elapsed = unsafe { bpf_ktime_get_ns() }.saturating_sub(started);
    count(latency_buckets::histogram_bucket(elapsed) as u32);
    Some(())
}

#[tracepoint]
pub fn interval_start(ctx: TracePointContext) -> u32 {
    record_start(&ctx);
    0
}

#[tracepoint]
pub fn interval_end(ctx: TracePointContext) -> u32 {
    record_end(&ctx);
    0
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

// the kernel refuses bpf_probe_read_kernel to programs without a GPL-compatible license section
#[unsafe(link_section = "license")]
#[unsafe(no_mangle)]
static LICENSE: [u8; 13] = *b"Dual MIT/GPL\0";
