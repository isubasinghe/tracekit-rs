pub(crate) const HISTOGRAM_SUB_BUCKETS_PER_DOUBLING: u64 = 8;
pub(crate) const HISTOGRAM_BUCKETS: usize = 496;

pub(crate) fn histogram_bucket(nanos: u64) -> usize {
    if nanos < HISTOGRAM_SUB_BUCKETS_PER_DOUBLING {
        return nanos as usize;
    }
    let exponent = 63 - nanos.leading_zeros() as u64;
    let sub_bucket = (nanos >> (exponent - 3)) & (HISTOGRAM_SUB_BUCKETS_PER_DOUBLING - 1);
    ((exponent - 2) * HISTOGRAM_SUB_BUCKETS_PER_DOUBLING + sub_bucket) as usize
}
