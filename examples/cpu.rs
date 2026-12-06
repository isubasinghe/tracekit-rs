use tracekit::{CounterScope, Session};

#[inline(never)]
fn mix_rounds(seed: u64, rounds: u64) -> u64 {
    (0..rounds).fold(seed, |x, i| {
        std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(i))
    })
}

#[inline(never)]
fn sort_shuffled(seed: u64, len: usize) -> u64 {
    let mut state = seed | 1;
    let mut values: Vec<u64> = (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        })
        .collect();
    values.sort_unstable();
    values[len / 2]
}

#[inline(never)]
fn worker(seed: u64) -> u64 {
    mix_rounds(seed, 300_000_000) ^ sort_shuffled(seed, 4_000_000)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut session = Session::builder()
        .process_metrics()
        .thread_metrics()
        .cpu_counters(CounterScope::Process)
        .sample_stacks(997)
        .start()?;
    let workers_done = session.counter("workers_done");

    mix_rounds(1, 300_000_000);
    session.mark("single_threaded_done");
    let workers: Vec<_> = (2..6)
        .map(|seed| {
            let workers_done = workers_done.clone();
            std::thread::spawn(move || {
                std::hint::black_box(worker(seed));
                workers_done.add(1);
            })
        })
        .collect();
    workers
        .into_iter()
        .for_each(|worker| worker.join().unwrap());

    let report = session.finish()?;

    if let Some(cpu) = report.cpu() {
        println!("instructions per cycle: {:?}", cpu.instructions_per_cycle());
        println!("branch miss ratio: {:?}", cpu.branch_miss_ratio());
    }
    if let Some(profile) = report.profile() {
        let mut hottest: Vec<_> = profile.functions.iter().collect();
        hottest.sort_by_key(|function| std::cmp::Reverse(function.self_samples));
        println!("{} samples, {} lost", profile.samples, profile.lost_samples);
        for function in hottest.iter().take(8) {
            println!(
                "{:>6} own {:>6} with callees  {}",
                function.self_samples, function.total_samples, function.name
            );
        }
    }
    for collector in &report.collectors {
        if let Err(error) = &collector.result {
            println!("{} did not measure: {error}", collector.info.name);
        }
    }
    std::fs::write("tracekit-report.html", report.to_html())?;
    println!("wrote tracekit-report.html");
    #[cfg(feature = "json")]
    std::fs::write("tracekit-report.json", report.to_json())?;
    Ok(())
}
