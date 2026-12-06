use std::fs;
use std::time::{Duration, Instant};

use crate::{CollectError, Collector, CollectorInfo, Kind, Output, Scope, delta};

const SECTOR_BYTES: u64 = 512;

#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceMetrics {
    pub device: String,
    pub window: Duration,
    pub read_ops: u64,
    pub write_ops: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub read_iops: f64,
    pub write_iops: f64,
    pub read_latency_avg: Option<Duration>,
    pub write_latency_avg: Option<Duration>,
    pub outstanding_requests_avg: f64,
    pub busy_fraction: f64,
}

#[derive(Debug, PartialEq)]
pub(crate) struct DeviceStat {
    read_ops: u64,
    read_sectors: u64,
    read_ms: u64,
    write_ops: u64,
    write_sectors: u64,
    write_ms: u64,
    busy_ms: u64,
    weighted_outstanding_ms: u64,
}

fn parse_stat(text: &str) -> Option<DeviceStat> {
    let fields: Vec<u64> = text
        .split_whitespace()
        .map(|v| v.parse().ok())
        .collect::<Option<_>>()?;
    (fields.len() >= 11).then(|| DeviceStat {
        read_ops: fields[0],
        read_sectors: fields[2],
        read_ms: fields[3],
        write_ops: fields[4],
        write_sectors: fields[6],
        write_ms: fields[7],
        busy_ms: fields[9],
        weighted_outstanding_ms: fields[10],
    })
}

fn latency_avg(total_ms: u64, ops: u64) -> Option<Duration> {
    (ops > 0).then(|| Duration::from_secs_f64(total_ms as f64 / 1000.0 / ops as f64))
}

pub(crate) fn metrics(
    device: &str,
    start: &DeviceStat,
    end: &DeviceStat,
    window: Duration,
) -> Result<DeviceMetrics, CollectError> {
    let d = |end: u64, start: u64| delta(end, start, device);
    let read_ops = d(end.read_ops, start.read_ops)?;
    let write_ops = d(end.write_ops, start.write_ops)?;
    let window_ms = window.as_secs_f64() * 1000.0;
    Ok(DeviceMetrics {
        device: device.to_string(),
        window,
        read_ops,
        write_ops,
        read_bytes: d(end.read_sectors, start.read_sectors)? * SECTOR_BYTES,
        write_bytes: d(end.write_sectors, start.write_sectors)? * SECTOR_BYTES,
        read_iops: read_ops as f64 / window.as_secs_f64(),
        write_iops: write_ops as f64 / window.as_secs_f64(),
        read_latency_avg: latency_avg(d(end.read_ms, start.read_ms)?, read_ops),
        write_latency_avg: latency_avg(d(end.write_ms, start.write_ms)?, write_ops),
        outstanding_requests_avg: d(end.weighted_outstanding_ms, start.weighted_outstanding_ms)?
            as f64
            / window_ms,
        busy_fraction: d(end.busy_ms, start.busy_ms)? as f64 / window_ms,
    })
}

pub(crate) struct DeviceCollector {
    name: String,
    start: Option<(Instant, DeviceStat)>,
}

impl DeviceCollector {
    pub(crate) fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            start: None,
        }
    }

    fn snapshot(&self) -> Result<(Instant, DeviceStat), CollectError> {
        Ok((Instant::now(), read_stat(&self.name)?))
    }
}

pub(crate) fn read_stat(device: &str) -> Result<DeviceStat, CollectError> {
    let text = fs::read_to_string(format!("/sys/class/block/{device}/stat"))
        .map_err(|e| CollectError::Failed(format!("device {device}: {e}")))?;
    parse_stat(&text).ok_or_else(|| {
        CollectError::Unsupported(format!("device {device}: unexpected stat format"))
    })
}

impl Collector for DeviceCollector {
    fn info(&self) -> CollectorInfo {
        CollectorInfo {
            name: format!("device:{}", self.name),
            scope: Scope::Device(self.name.clone()),
            kind: Kind::EndpointDelta,
            overhead: "one sysfs read at each boundary, nothing in between".into(),
        }
    }

    fn prepare(&mut self) -> Result<(), CollectError> {
        self.snapshot().map(drop)
    }

    fn start(&mut self) -> Result<(), CollectError> {
        self.start = Some(self.snapshot()?);
        Ok(())
    }

    fn stop(&mut self) -> Result<Output, CollectError> {
        let (ended, end) = self.snapshot()?;
        let (started, start) = self.start.take().ok_or_else(|| {
            CollectError::Failed("collector stopped before it was started".into())
        })?;
        metrics(&self.name, &start, &end, ended - started).map(Output::Device)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = "100 0 8000 500 200 0 16000 4000 0 3000 4500 0 0 0 0 0 0";
    const END: &str = "200 0 16000 700 200 0 16000 4000 3 3500 6500 0 0 0 0 0 0";

    #[test]
    fn deltas_become_rates_and_idle_direction_has_no_latency() {
        let (start, end) = (parse_stat(START).unwrap(), parse_stat(END).unwrap());
        let m = metrics("d", &start, &end, Duration::from_secs(1)).unwrap();
        assert_eq!(
            (m.read_ops, m.read_bytes, m.write_ops),
            (100, 8000 * 512, 0)
        );
        assert_eq!(m.read_latency_avg, Some(Duration::from_millis(2)));
        assert_eq!(m.write_latency_avg, None);
        assert_eq!(
            (m.read_iops, m.outstanding_requests_avg, m.busy_fraction),
            (100.0, 2.0, 0.5)
        );
    }

    #[test]
    fn counter_going_backwards_is_a_reset_not_a_number() {
        let (start, end) = (parse_stat(END).unwrap(), parse_stat(START).unwrap());
        let result = metrics("d", &start, &end, Duration::from_secs(1));
        assert!(matches!(result, Err(CollectError::CounterReset(_))));
    }
}
