pub const ANY_TASK: u32 = 0;
pub const UNUSED_FIELD: u32 = 0;
pub const INTERVALS_NOT_TRACKED_SLOT: u32 = 496;
pub const LATENCY_SLOTS: u32 = INTERVALS_NOT_TRACKED_SLOT + 1;
pub const LARGEST_FIELD_OFFSET: u32 = 0xfff;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct IntervalConfig {
    pub start_filter_value: u64,
    pub starting_tgid: u32,
    pub start_key_offsets: [u32; 2],
    pub end_key_offsets: [u32; 2],
    pub key_sizes: [u32; 2],
    pub start_filter_offset: u32,
    pub start_filter_size: u32,
    pub padding_to_eight_bytes: u32,
}
