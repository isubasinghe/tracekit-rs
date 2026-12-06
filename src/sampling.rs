use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::c_void;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::perf::{
    ATTR_SIZE_VER5, FLAG_DISABLED, FLAG_EXCLUDE_HV, FLAG_EXCLUDE_KERNEL, FLAG_INHERIT, IOC_DISABLE,
    IOC_ENABLE, PerfEventAttr, perf_event_open, process_tids,
};
use crate::{CollectError, Collector, CollectorInfo, Kind, Output, Scope};

const TYPE_SOFTWARE: u32 = 1;
const SOFTWARE_CPU_CLOCK: u64 = 0;
const TYPE_HARDWARE: u32 = 0;
const HARDWARE_CPU_CYCLES: u64 = 0;
const RECORD_MISC_CPUMODE_MASK: u16 = 7;
const RECORD_MISC_GUEST_KERNEL: u16 = 4;
const RECORD_MISC_GUEST_USER: u16 = 5;
const GUEST_ROOT: &str = "[guest]";
const SAMPLE_IP_TID_TIME_CALLCHAIN: u64 = 1 | 2 | 4 | 0x20;
const FLAG_USE_CLOCKID: u64 = 1 << 25;
const KERNEL_ADDRESSES_START: u64 = 0xffff_8000_0000_0000;
const SLICE: Duration = Duration::from_millis(100);
const FLAG_FREQUENCY: u64 = 1 << 10;
const FLAG_EXCLUDE_CALLCHAIN_KERNEL: u64 = 1 << 21;
const IOC_SET_OUTPUT: libc::c_ulong = 0x2405;
const RECORD_LOST: u32 = 2;
const RECORD_SAMPLE: u32 = 9;
const CALLCHAIN_CONTEXT_MARKERS_START: u64 = -4095i64 as u64;
const METADATA_HEAD_OFFSET: usize = 1024;
const METADATA_TAIL_OFFSET: usize = 1032;
const RECORD_HEADER_BYTES: usize = 8;
const RING_DATA_PAGES: usize = 64;
const DRAIN_INTERVAL: Duration = Duration::from_millis(100);
// theory-debt: chunk = sampled lines of one function separated by at most this many unsampled lines; value unratified
const LARGEST_UNSAMPLED_GAP_INSIDE_CHUNK_LINES: u32 = 3;

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct LineCost {
    pub line: u32,
    pub self_samples: u64,
    pub total_samples: u64,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkCost {
    pub first_line: u32,
    pub last_line: u32,
    pub self_samples: u64,
    pub total_samples: u64,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionCost {
    pub name: String,
    pub source_file: Option<String>,
    pub in_kernel: bool,
    #[cfg_attr(feature = "json", serde(default))]
    pub in_guest: bool,
    pub self_samples: u64,
    pub total_samples: u64,
    pub lines: Vec<LineCost>,
    pub chunks: Vec<ChunkCost>,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct SliceCost {
    pub function_index: usize,
    pub self_samples: u64,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct SampledStack {
    pub function_indices_root_first: Vec<usize>,
    pub samples: u64,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SampleTrigger {
    #[default]
    CpuClock,
    CpuCycles,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GuestImage {
    pub(crate) elf_path: PathBuf,
    pub(crate) load_bias: u64,
}

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub requested_samples_per_second: u64,
    #[cfg_attr(feature = "json", serde(default))]
    pub trigger: SampleTrigger,
    #[cfg_attr(feature = "json", serde(default))]
    pub guest_samples: u64,
    pub samples: u64,
    pub lost_samples: u64,
    pub kernel_included: bool,
    pub functions: Vec<FunctionCost>,
    pub stacks: Vec<SampledStack>,
    pub slice_duration: Duration,
    pub self_samples_by_slice: Vec<Vec<SliceCost>>,
}

struct Ring {
    base: *mut u8,
    mapped_bytes: usize,
    data_bytes: usize,
}

unsafe impl Send for Ring {}

impl Ring {
    fn map(event: &OwnedFd) -> io::Result<Self> {
        let page_bytes = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let mapped_bytes = (1 + RING_DATA_PAGES) * page_bytes;
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                mapped_bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                event.as_raw_fd(),
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            base: base.cast(),
            mapped_bytes,
            data_bytes: mapped_bytes - page_bytes,
        })
    }

    fn metadata(&self, offset: usize) -> &AtomicU64 {
        unsafe { &*self.base.add(offset).cast::<AtomicU64>() }
    }

    fn copy_out(&self, position: u64, out: &mut [u8]) {
        let data = unsafe { self.base.add(self.mapped_bytes - self.data_bytes) };
        let start = position as usize % self.data_bytes;
        let until_wrap = out.len().min(self.data_bytes - start);
        unsafe {
            std::ptr::copy_nonoverlapping(data.add(start), out.as_mut_ptr(), until_wrap);
            std::ptr::copy_nonoverlapping(
                data,
                out.as_mut_ptr().add(until_wrap),
                out.len() - until_wrap,
            );
        }
    }

    fn drain(&self, mut on_record: impl FnMut(u32, u16, &[u8])) {
        let head = self.metadata(METADATA_HEAD_OFFSET).load(Ordering::Acquire);
        let mut tail = self.metadata(METADATA_TAIL_OFFSET).load(Ordering::Relaxed);
        let mut record = Vec::new();
        while tail < head {
            let mut header = [0u8; RECORD_HEADER_BYTES];
            self.copy_out(tail, &mut header);
            let kind = u32::from_ne_bytes([header[0], header[1], header[2], header[3]]);
            let misc = u16::from_ne_bytes([header[4], header[5]]);
            let record_bytes = u16::from_ne_bytes([header[6], header[7]]) as usize;
            if record_bytes < RECORD_HEADER_BYTES {
                break;
            }
            record.resize(record_bytes - RECORD_HEADER_BYTES, 0);
            self.copy_out(tail + RECORD_HEADER_BYTES as u64, &mut record);
            on_record(kind, misc, &record);
            tail += record_bytes as u64;
        }
        self.metadata(METADATA_TAIL_OFFSET)
            .store(head, Ordering::Release);
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base.cast(), self.mapped_bytes) };
    }
}

#[derive(Default)]
struct RawProfile {
    samples_by_leaf_first_addresses: HashMap<Vec<u64>, u64>,
    samples_by_slice_and_leaf_address: HashMap<(u64, u64), u64>,
    guest_samples_by_slice_and_address: HashMap<(u64, u64), u64>,
    lost_samples: u64,
}

impl RawProfile {
    fn record(
        &mut self,
        kind: u32,
        misc: u16,
        body: &[u8],
        ignored_tid: u32,
        started_monotonic_ns: u64,
    ) {
        let words: Vec<u64> = body
            .as_chunks::<8>()
            .0
            .iter()
            .map(|word| u64::from_ne_bytes(*word))
            .collect();
        match (kind, words.as_slice()) {
            (RECORD_LOST, [_event_id, lost, ..]) => self.lost_samples += lost,
            (RECORD_SAMPLE, [ip, pid_and_tid, monotonic_ns, frame_count, frames @ ..]) => {
                if (pid_and_tid >> 32) as u32 == ignored_tid {
                    return;
                }
                let slice =
                    monotonic_ns.saturating_sub(started_monotonic_ns) / SLICE.as_nanos() as u64;
                if matches!(
                    misc & RECORD_MISC_CPUMODE_MASK,
                    RECORD_MISC_GUEST_KERNEL | RECORD_MISC_GUEST_USER
                ) {
                    *self
                        .guest_samples_by_slice_and_address
                        .entry((slice, *ip))
                        .or_default() += 1;
                    return;
                }
                let mut addresses: Vec<u64> = frames
                    .iter()
                    .take(*frame_count as usize)
                    .copied()
                    .filter(|address| *address < CALLCHAIN_CONTEXT_MARKERS_START)
                    .collect();
                if addresses.is_empty() {
                    addresses.push(*ip);
                }
                *self
                    .samples_by_slice_and_leaf_address
                    .entry((slice, addresses[0]))
                    .or_default() += 1;
                *self
                    .samples_by_leaf_first_addresses
                    .entry(addresses)
                    .or_default() += 1;
            }
            _ => {}
        }
    }
}

struct Sampler {
    events: Vec<OwnedFd>,
    rings: Vec<Ring>,
}

impl Sampler {
    fn ioctl_all(&self, request: libc::c_ulong) {
        for event in &self.events {
            unsafe { libc::ioctl(event.as_raw_fd(), request, 0) };
        }
    }

    fn drain_until_stopped(self, stop: Arc<AtomicBool>, started_monotonic_ns: u64) -> RawProfile {
        let own_tid = unsafe { libc::gettid() } as u32;
        let mut raw = RawProfile::default();
        loop {
            let stopping = stop.load(Ordering::Acquire);
            if stopping {
                self.ioctl_all(IOC_DISABLE);
            }
            for ring in &self.rings {
                ring.drain(|kind, misc, body| {
                    raw.record(kind, misc, body, own_tid, started_monotonic_ns)
                });
            }
            if stopping {
                return raw;
            }
            thread::park_timeout(DRAIN_INTERVAL);
        }
    }
}

// ponytail: attributes to the compiled function; code inlined into it is not listed separately
struct CompiledFrame {
    function: String,
    in_kernel: bool,
    in_guest: bool,
    source_file: Option<String>,
    line_in_function: Option<u32>,
}

fn monotonic_ns() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

fn parse_kallsyms(text: &str) -> Vec<(u64, String)> {
    let mut symbols: Vec<(u64, String)> = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let address = u64::from_str_radix(fields.next()?, 16).ok()?;
            let name = fields.nth(1)?;
            (address != 0).then(|| (address, name.to_string()))
        })
        .collect();
    symbols.sort();
    symbols
}

fn kernel_function(symbols_by_address: &[(u64, String)], address: u64) -> Option<&str> {
    let after = symbols_by_address.partition_point(|(start, _)| *start <= address);
    Some(symbols_by_address.get(after.checked_sub(1)?)?.1.as_str())
}

fn kernel_frame(symbols_by_address: &[(u64, String)], address: u64) -> CompiledFrame {
    CompiledFrame {
        function: kernel_function(symbols_by_address, address).map_or_else(
            || "[kernel] (symbols hidden by kptr_restrict)".to_string(),
            |name| format!("[kernel] {name}"),
        ),
        in_kernel: true,
        in_guest: false,
        source_file: None,
        line_in_function: None,
    }
}

fn compiled_frame(address: u64, is_leaf: bool) -> CompiledFrame {
    let inside_the_call_instruction = if is_leaf { address } else { address - 1 };
    let mut outermost = CompiledFrame {
        function: "[unknown]".to_string(),
        in_kernel: false,
        in_guest: false,
        source_file: None,
        line_in_function: None,
    };
    backtrace::resolve(inside_the_call_instruction as *mut c_void, |symbol| {
        outermost = CompiledFrame {
            in_kernel: false,
            in_guest: false,
            function: symbol
                .name()
                .map_or_else(|| "[unknown]".to_string(), |name| format!("{name:#}")),
            source_file: symbol.filename().map(|path| path.display().to_string()),
            line_in_function: symbol.lineno(),
        };
    });
    outermost
}

fn load_guest_images(images: &[GuestImage]) -> Result<Vec<(addr2line::Loader, u64)>, CollectError> {
    images
        .iter()
        .map(|image| {
            addr2line::Loader::new(&image.elf_path)
                .map(|loader| (loader, image.load_bias))
                .map_err(|e| {
                    CollectError::Failed(format!("guest symbols {}: {e}", image.elf_path.display()))
                })
        })
        .collect()
}

fn frame_in_image(loader: &addr2line::Loader, address_in_image: u64) -> Option<CompiledFrame> {
    let mut outermost = None;
    if let Ok(mut frames) = loader.find_frames(address_in_image) {
        while let Ok(Some(frame)) = frames.next() {
            outermost = Some(frame);
        }
    }
    let debug_name = outermost
        .as_ref()
        .and_then(|frame| frame.function.as_ref()?.demangle().ok())
        .map(|name| name.into_owned());
    let symbol_name = || {
        let mangled = loader.find_symbol(address_in_image)?;
        Some(addr2line::demangle_auto(mangled.into(), None).into_owned())
    };
    let location = outermost.and_then(|frame| frame.location);
    Some(CompiledFrame {
        function: format!("{GUEST_ROOT} {}", debug_name.or_else(symbol_name)?),
        in_kernel: false,
        in_guest: true,
        source_file: location.as_ref().and_then(|l| l.file).map(str::to_string),
        line_in_function: location.and_then(|l| l.line),
    })
}

fn guest_frame(images: &[(addr2line::Loader, u64)], address: u64) -> CompiledFrame {
    images
        .iter()
        .find_map(|(loader, load_bias)| frame_in_image(loader, address.checked_sub(*load_bias)?))
        .unwrap_or_else(|| CompiledFrame {
            function: format!("{GUEST_ROOT} (address outside the supplied images)"),
            in_kernel: false,
            in_guest: true,
            source_file: None,
            line_in_function: None,
        })
}

fn function_index(
    index_by_name: &mut HashMap<String, usize>,
    functions: &mut Vec<FunctionCost>,
    frame: &CompiledFrame,
) -> usize {
    *index_by_name
        .entry(frame.function.clone())
        .or_insert_with(|| {
            functions.push(FunctionCost {
                name: frame.function.clone(),
                source_file: frame.source_file.clone(),
                in_kernel: frame.in_kernel,
                in_guest: frame.in_guest,
                self_samples: 0,
                total_samples: 0,
                lines: Vec::new(),
                chunks: Vec::new(),
            });
            functions.len() - 1
        })
}

fn chunk_ranges(sampled_lines_ascending: impl Iterator<Item = u32>) -> Vec<(u32, u32)> {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for line in sampled_lines_ascending {
        match ranges.last_mut() {
            Some((_, last)) if line - *last <= LARGEST_UNSAMPLED_GAP_INSIDE_CHUNK_LINES + 1 => {
                *last = line
            }
            _ => ranges.push((line, line)),
        }
    }
    ranges
}

fn chunk_containing(chunks: &[ChunkCost], line: u32) -> Option<usize> {
    chunks
        .iter()
        .position(|chunk| chunk.first_line <= line && line <= chunk.last_line)
}

struct ResolvedStack {
    function_and_line_root_first: Vec<(usize, Option<u32>)>,
    samples: u64,
}

fn symbolize(
    raw: RawProfile,
    requested_samples_per_second: u64,
    kernel_included: bool,
    trigger: SampleTrigger,
    guest_images: &[(addr2line::Loader, u64)],
) -> Profile {
    let mut kernel_symbols: Option<Vec<(u64, String)>> = None;
    let mut frames_by_address: HashMap<(u64, bool), CompiledFrame> = HashMap::new();
    let mut index_by_name: HashMap<String, usize> = HashMap::new();
    let mut functions: Vec<FunctionCost> = Vec::new();
    let mut resolved_stacks: Vec<ResolvedStack> = Vec::new();

    for (leaf_first_addresses, samples) in raw.samples_by_leaf_first_addresses {
        let mut function_and_line_root_first = Vec::new();
        for (depth_from_leaf, address) in leaf_first_addresses.iter().enumerate().rev() {
            let is_leaf = depth_from_leaf == 0;
            let frame = frames_by_address
                .entry((*address, is_leaf))
                .or_insert_with(|| {
                    if *address < KERNEL_ADDRESSES_START {
                        return compiled_frame(*address, is_leaf);
                    }
                    let symbols = kernel_symbols.get_or_insert_with(|| {
                        fs::read_to_string("/proc/kallsyms")
                            .map(|text| parse_kallsyms(&text))
                            .unwrap_or_default()
                    });
                    kernel_frame(symbols, *address)
                });
            let index = function_index(&mut index_by_name, &mut functions, frame);
            function_and_line_root_first.push((index, frame.line_in_function));
        }
        resolved_stacks.push(ResolvedStack {
            function_and_line_root_first,
            samples,
        });
    }

    let mut function_slice_and_samples: Vec<(usize, u64, u64)> = Vec::new();
    let mut guest_samples_by_function_and_line: BTreeMap<(usize, Option<u32>), u64> =
        BTreeMap::new();
    let mut guest_frames_by_address: HashMap<u64, (usize, Option<u32>)> = HashMap::new();
    for ((slice, address), samples) in &raw.guest_samples_by_slice_and_address {
        let function_and_line = *guest_frames_by_address.entry(*address).or_insert_with(|| {
            let frame = guest_frame(guest_images, *address);
            (
                function_index(&mut index_by_name, &mut functions, &frame),
                frame.line_in_function,
            )
        });
        *guest_samples_by_function_and_line
            .entry(function_and_line)
            .or_default() += samples;
        function_slice_and_samples.push((function_and_line.0, *slice, *samples));
    }
    let guest_samples: u64 = guest_samples_by_function_and_line.values().sum();
    if guest_samples > 0 {
        let root = function_index(
            &mut index_by_name,
            &mut functions,
            &CompiledFrame {
                function: GUEST_ROOT.to_string(),
                in_kernel: false,
                in_guest: true,
                source_file: None,
                line_in_function: None,
            },
        );
        resolved_stacks.extend(guest_samples_by_function_and_line.into_iter().map(
            |(function_and_line, samples)| ResolvedStack {
                function_and_line_root_first: vec![(root, None), function_and_line],
                samples,
            },
        ));
    }

    let mut self_and_total_by_line: Vec<BTreeMap<u32, (u64, u64)>> =
        vec![BTreeMap::new(); functions.len()];
    for stack in &resolved_stacks {
        let frames = &stack.function_and_line_root_first;
        if let Some((leaf, leaf_line)) = frames.last() {
            functions[*leaf].self_samples += stack.samples;
            if let Some(line) = leaf_line {
                self_and_total_by_line[*leaf].entry(*line).or_default().0 += stack.samples;
            }
        }
        for index in frames
            .iter()
            .map(|(index, _)| *index)
            .collect::<BTreeSet<_>>()
        {
            functions[index].total_samples += stack.samples;
        }
        for (index, line) in frames
            .iter()
            .filter_map(|(index, line)| Some((*index, (*line)?)))
            .collect::<BTreeSet<_>>()
        {
            self_and_total_by_line[index].entry(line).or_default().1 += stack.samples;
        }
    }
    for (function, lines) in functions.iter_mut().zip(self_and_total_by_line) {
        function.chunks = chunk_ranges(lines.keys().copied())
            .into_iter()
            .map(|(first_line, last_line)| ChunkCost {
                first_line,
                last_line,
                self_samples: 0,
                total_samples: 0,
            })
            .collect();
        function.lines = lines
            .into_iter()
            .map(|(line, (self_samples, total_samples))| LineCost {
                line,
                self_samples,
                total_samples,
            })
            .collect();
    }
    for stack in &resolved_stacks {
        let chunks_on_stack: Vec<(usize, usize)> = stack
            .function_and_line_root_first
            .iter()
            .filter_map(|(index, line)| {
                Some((
                    *index,
                    chunk_containing(&functions[*index].chunks, (*line)?)?,
                ))
            })
            .collect();
        let leaf_has_line = stack
            .function_and_line_root_first
            .last()
            .is_some_and(|(_, line)| line.is_some());
        if let (true, Some((leaf, chunk))) = (leaf_has_line, chunks_on_stack.last()) {
            functions[*leaf].chunks[*chunk].self_samples += stack.samples;
        }
        for (index, chunk) in chunks_on_stack.into_iter().collect::<BTreeSet<_>>() {
            functions[index].chunks[chunk].total_samples += stack.samples;
        }
    }

    let mut self_samples_by_slice: Vec<BTreeMap<usize, u64>> = Vec::new();
    for ((slice, leaf_address), samples) in raw.samples_by_slice_and_leaf_address {
        let Some(function) = frames_by_address
            .get(&(leaf_address, true))
            .and_then(|frame| index_by_name.get(&frame.function))
        else {
            continue;
        };
        function_slice_and_samples.push((*function, slice, samples));
    }
    for (function, slice, samples) in function_slice_and_samples {
        if self_samples_by_slice.len() <= slice as usize {
            self_samples_by_slice.resize(slice as usize + 1, BTreeMap::new());
        }
        *self_samples_by_slice[slice as usize]
            .entry(function)
            .or_default() += samples;
    }

    let mut samples_by_stack: HashMap<Vec<usize>, u64> = HashMap::new();
    for stack in resolved_stacks {
        let indices = stack
            .function_and_line_root_first
            .into_iter()
            .map(|(index, _)| index)
            .collect();
        *samples_by_stack.entry(indices).or_default() += stack.samples;
    }
    let mut stacks: Vec<SampledStack> = samples_by_stack
        .into_iter()
        .map(|(function_indices_root_first, samples)| SampledStack {
            function_indices_root_first,
            samples,
        })
        .collect();
    stacks.sort_by(|a, b| {
        b.samples.cmp(&a.samples).then_with(|| {
            a.function_indices_root_first
                .cmp(&b.function_indices_root_first)
        })
    });
    Profile {
        requested_samples_per_second,
        trigger,
        guest_samples,
        samples: stacks.iter().map(|stack| stack.samples).sum(),
        lost_samples: raw.lost_samples,
        kernel_included,
        functions,
        stacks,
        slice_duration: SLICE,
        self_samples_by_slice: self_samples_by_slice
            .into_iter()
            .map(|slice| {
                slice
                    .into_iter()
                    .map(|(function_index, self_samples)| SliceCost {
                        function_index,
                        self_samples,
                    })
                    .collect()
            })
            .collect(),
    }
}

pub(crate) struct SamplingCollector {
    samples_per_second: u64,
    guest_images: Vec<GuestImage>,
    exclude_kernel: bool,
    sampler: Option<Sampler>,
    stop: Arc<AtomicBool>,
    drainer: Option<JoinHandle<RawProfile>>,
}

impl SamplingCollector {
    pub(crate) fn new(samples_per_second: u64, guest_images: Vec<GuestImage>) -> Self {
        Self {
            samples_per_second,
            guest_images,
            exclude_kernel: false,
            sampler: None,
            stop: Arc::default(),
            drainer: None,
        }
    }

    // guest-mode samples carry the guest instruction pointer only when the sampling interrupt is an NMI, which the software clock is not
    fn trigger(&self) -> SampleTrigger {
        if self.guest_images.is_empty() {
            SampleTrigger::CpuClock
        } else {
            SampleTrigger::CpuCycles
        }
    }

    fn open(&mut self, tid: i32, cpu: i32) -> io::Result<OwnedFd> {
        let samples_per_second = self.samples_per_second;
        let (type_, config) = match self.trigger() {
            SampleTrigger::CpuClock => (TYPE_SOFTWARE, SOFTWARE_CPU_CLOCK),
            SampleTrigger::CpuCycles => (TYPE_HARDWARE, HARDWARE_CPU_CYCLES),
        };
        let attr = |exclude_kernel: bool| PerfEventAttr {
            type_,
            size: ATTR_SIZE_VER5,
            config,
            sample_period_or_freq: samples_per_second,
            sample_type: SAMPLE_IP_TID_TIME_CALLCHAIN,
            clockid: libc::CLOCK_MONOTONIC,
            flags: FLAG_DISABLED
                | FLAG_INHERIT
                | FLAG_EXCLUDE_HV
                | FLAG_FREQUENCY
                | FLAG_USE_CLOCKID
                | if exclude_kernel {
                    FLAG_EXCLUDE_KERNEL | FLAG_EXCLUDE_CALLCHAIN_KERNEL
                } else {
                    0
                },
            ..Default::default()
        };
        match perf_event_open(&attr(self.exclude_kernel), tid, cpu, None) {
            Err(e) if !self.exclude_kernel && e.kind() == io::ErrorKind::PermissionDenied => {
                let user_only = perf_event_open(&attr(true), tid, cpu, None)?;
                self.exclude_kernel = true;
                Ok(user_only)
            }
            outcome => outcome,
        }
    }

    // ponytail: one fd per thread per CPU; raise RLIMIT_NOFILE or switch to cgroup/CPU-wide events for big processes
    fn attach(
        &mut self,
        tid: i32,
        sampler: &mut Sampler,
        ring_event_by_cpu: &mut [Option<RawFd>],
    ) -> Result<(), CollectError> {
        for (cpu, ring_event) in ring_event_by_cpu.iter_mut().enumerate() {
            let event = match self.open(tid, cpu as i32) {
                Ok(event) => event,
                Err(e) => match e.raw_os_error() {
                    Some(libc::ESRCH) => return Ok(()),
                    Some(libc::ENODEV | libc::EINVAL) if cpu > 0 => continue,
                    Some(libc::ENOENT | libc::EOPNOTSUPP) => {
                        return Err(CollectError::Unsupported(e.to_string()));
                    }
                    _ => return Err(e.into()),
                },
            };
            match ring_event {
                Some(ring_event) => {
                    if unsafe { libc::ioctl(event.as_raw_fd(), IOC_SET_OUTPUT, *ring_event) } != 0 {
                        return Err(io::Error::last_os_error().into());
                    }
                }
                None => {
                    sampler.rings.push(Ring::map(&event)?);
                    *ring_event = Some(event.as_raw_fd());
                }
            }
            sampler.events.push(event);
        }
        Ok(())
    }

    fn stop_drainer(&mut self) -> Option<RawProfile> {
        let drainer = self.drainer.take()?;
        self.stop.store(true, Ordering::Release);
        drainer.thread().unpark();
        drainer.join().ok()
    }
}

impl Collector for SamplingCollector {
    fn info(&self) -> CollectorInfo {
        CollectorInfo {
            name: "stack_sampling".into(),
            scope: Scope::Process,
            kind: Kind::Sampling,
            overhead: "an interrupt and stack walk per sample on every running thread, plus a drain thread inside the process waking every 100 ms; the drain thread's CPU time and counters are part of process-scope results".into(),
        }
    }

    fn prepare(&mut self) -> Result<(), CollectError> {
        load_guest_images(&self.guest_images)?;
        let configured_cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) } as usize;
        let mut ring_event_by_cpu = vec![None; configured_cpus];
        let mut sampler = Sampler {
            events: Vec::new(),
            rings: Vec::new(),
        };
        let mut seen = BTreeSet::new();
        loop {
            let unseen: Vec<i32> = process_tids()?
                .into_iter()
                .filter(|tid| !seen.contains(tid))
                .collect();
            if unseen.is_empty() {
                break;
            }
            for tid in unseen {
                seen.insert(tid);
                self.attach(tid, &mut sampler, &mut ring_event_by_cpu)?;
            }
        }
        self.sampler = Some(sampler);
        Ok(())
    }

    fn start(&mut self) -> Result<(), CollectError> {
        let sampler = self
            .sampler
            .take()
            .ok_or_else(|| CollectError::Failed("sampler started before it was prepared".into()))?;
        let started_monotonic_ns = monotonic_ns();
        sampler.ioctl_all(IOC_ENABLE);
        let stop = self.stop.clone();
        self.drainer = Some(
            thread::Builder::new()
                .name("tracekit-sampler".into())
                .spawn(move || sampler.drain_until_stopped(stop, started_monotonic_ns))?,
        );
        Ok(())
    }

    fn stop(&mut self) -> Result<Output, CollectError> {
        let raw = self
            .stop_drainer()
            .ok_or_else(|| CollectError::Failed("sampler drain thread did not finish".into()))?;
        Ok(Output::Profile(symbolize(
            raw,
            self.samples_per_second,
            !self.exclude_kernel,
            self.trigger(),
            &load_guest_images(&self.guest_images)?,
        )))
    }
}

impl Drop for SamplingCollector {
    fn drop(&mut self) {
        self.stop_drainer();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_addresses_resolve_to_the_symbol_that_starts_at_or_before_them() {
        let symbols = parse_kallsyms(
            "ffffffff81000100 T second\n0000000000000000 T hidden\nffffffff81000000 T first\n",
        );
        assert_eq!(kernel_function(&symbols, 0xffffffff81000050), Some("first"));
        assert_eq!(
            kernel_function(&symbols, 0xffffffff81000100),
            Some("second")
        );
        assert_eq!(kernel_function(&symbols, 0xffffffff80000000), None);
        assert!(
            kernel_frame(&[], 0xffffffff81000050)
                .function
                .starts_with("[kernel]")
        );
    }

    #[inline(never)]
    fn landmark_function_for_guest_symbol_test() -> u64 {
        std::hint::black_box(7)
    }

    fn own_executable_as_guest_image() -> GuestImage {
        let elf_path = std::env::current_exe().unwrap();
        let maps = fs::read_to_string("/proc/self/maps").unwrap();
        let first_mapping = maps
            .lines()
            .find(|line| line.ends_with(elf_path.to_str().unwrap()))
            .unwrap();
        let start = first_mapping.split('-').next().unwrap();
        GuestImage {
            elf_path,
            load_bias: u64::from_str_radix(start, 16).unwrap(),
        }
    }

    fn sample_record(ip: u64, monotonic_ns: u64) -> Vec<u8> {
        [ip, 1 << 32 | 1, monotonic_ns, 0]
            .iter()
            .flat_map(|word| word.to_ne_bytes())
            .collect()
    }

    #[test]
    fn guest_samples_resolve_against_the_supplied_image_under_a_guest_root() {
        let image = own_executable_as_guest_image();
        let landmark = landmark_function_for_guest_symbol_test as fn() -> u64 as usize as u64;
        let mut raw = RawProfile::default();
        let slice_ns = SLICE.as_nanos() as u64;
        raw.record(
            RECORD_SAMPLE,
            RECORD_MISC_GUEST_KERNEL,
            &sample_record(landmark, 0),
            0,
            0,
        );
        raw.record(
            RECORD_SAMPLE,
            RECORD_MISC_GUEST_KERNEL,
            &sample_record(landmark, slice_ns),
            0,
            0,
        );
        raw.record(
            RECORD_SAMPLE,
            RECORD_MISC_GUEST_USER,
            &sample_record(1, 0),
            0,
            0,
        );

        let profile = symbolize(
            raw,
            99,
            false,
            SampleTrigger::CpuCycles,
            &load_guest_images(&[image]).unwrap(),
        );

        assert_eq!(profile.guest_samples, 3);
        assert_eq!(profile.samples, 3);
        let named = |part: &str| {
            profile
                .functions
                .iter()
                .position(|f| f.name.contains(part))
                .unwrap_or_else(|| panic!("{part} not in {:?}", profile.functions))
        };
        let root = profile
            .functions
            .iter()
            .position(|f| f.name == GUEST_ROOT)
            .unwrap();
        let landmark = named("landmark_function_for_guest_symbol_test");
        let outside = named("outside the supplied images");
        assert_eq!(profile.functions[root].total_samples, 3);
        assert_eq!(profile.functions[landmark].self_samples, 2);
        assert!(profile.functions[landmark].in_guest);
        assert!(profile.functions[landmark].source_file.is_some());
        assert_eq!(profile.functions[outside].self_samples, 1);
        assert!(
            profile
                .stacks
                .iter()
                .all(|s| s.function_indices_root_first[0] == root)
        );
        assert_eq!(profile.self_samples_by_slice.len(), 2);
        assert_eq!(profile.self_samples_by_slice[1][0].function_index, landmark);
    }

    #[test]
    fn a_missing_guest_image_fails_before_the_interval() {
        let missing = GuestImage {
            elf_path: "/nonexistent/firmware.elf".into(),
            load_bias: 0,
        };
        assert!(matches!(
            SamplingCollector::new(99, vec![missing]).prepare(),
            Err(CollectError::Failed(_))
        ));
    }

    #[test]
    fn nearby_sampled_lines_form_one_chunk_and_distant_ones_split() {
        let ranges = chunk_ranges([10, 11, 15, 20, 40, 41].into_iter());
        assert_eq!(ranges, vec![(10, 15), (20, 20), (40, 41)]);
    }
}
