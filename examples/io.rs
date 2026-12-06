use std::fs::File;
use std::io::{Read, Write};

use tracekit::Session;

const CHUNK_BYTES: usize = 1 << 20;
const CHUNKS: usize = 256;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let device = args
        .next()
        .ok_or("usage: io <block-device, e.g. nvme0n1> [scratch-file-path]")?;
    let path = args
        .next()
        .unwrap_or_else(|| "tracekit-io-example.tmp".into());

    let mut session = Session::builder()
        .process_metrics()
        .device(&device)
        .start()?;

    let chunk = vec![0xA5u8; CHUNK_BYTES];
    let mut file = File::create(&path)?;
    for _ in 0..CHUNKS {
        file.write_all(&chunk)?;
    }
    file.sync_all()?;
    session.mark("written_and_synced");
    let mut read_back = Vec::new();
    File::open(&path)?.read_to_end(&mut read_back)?;

    let report = session.finish()?;
    std::fs::remove_file(&path)?;

    println!("{report:#?}");
    if let (Some(io), Some(dev)) = (
        report.process().and_then(|p| p.io.as_ref()),
        report.device(&device),
    ) {
        println!(
            "process asked to read {} bytes; {} reached storage",
            io.read_syscall_bytes, io.storage_read_bytes
        );
        println!(
            "device (all processes) wrote {} bytes, avg write latency {:?}",
            dev.write_bytes, dev.write_latency_avg
        );
    }
    Ok(())
}
