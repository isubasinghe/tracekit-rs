use std::time::Duration;

use tracekit::TestProfile;

#[tracekit::profile]
fn workload(rounds: u64) -> Result<u64, String> {
    let mixed = (0..rounds).fold(0u64, |mixed, round| {
        std::hint::black_box(mixed.wrapping_mul(31).wrapping_add(round))
    });
    Ok::<u64, String>(mixed)?
        .checked_add(1)
        .ok_or("overflow".to_string())
}

#[tracekit::profile]
fn panicking_workload() {
    panic!("deliberate");
}

#[test]
fn a_profiled_function_keeps_its_result_and_leaves_a_report() {
    let path = TestProfile::report_path("profile_macro::workload");
    let _ = std::fs::remove_file(&path);
    assert!(workload(50_000_000).is_ok());
    let html = std::fs::read_to_string(path).unwrap();
    assert!(html.contains("<html"));
}

#[test]
fn a_panicking_function_still_leaves_a_report() {
    let path = TestProfile::report_path("profile_macro::panicking_workload");
    let _ = std::fs::remove_file(&path);
    assert!(std::panic::catch_unwind(panicking_workload).is_err());
    assert!(path.exists());
}

#[tracekit::profile(process_metrics, timeline(Duration::from_millis(10)), syscall_counts)]
fn configured_workload() {
    std::thread::sleep(Duration::from_millis(50));
}

#[test]
fn attribute_arguments_choose_the_collectors() {
    let path = TestProfile::report_path("profile_macro::configured_workload");
    let _ = std::fs::remove_file(&path);
    configured_workload();
    let html = std::fs::read_to_string(path).unwrap();
    assert!(html.contains("Timeline"));
    assert!(!html.contains("Flame graph"));
}

#[tracekit::profile(report = directory.join("chosen.html"))]
fn workload_reporting_into(directory: &std::path::Path) {
    std::hint::black_box(1);
}

#[test]
fn the_report_argument_chooses_the_file() {
    let directory = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("profile_macro");
    let _ = std::fs::remove_dir_all(&directory);
    workload_reporting_into(&directory);
    assert!(directory.join("chosen.html").exists());
}
