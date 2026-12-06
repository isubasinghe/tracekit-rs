use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use crate::{CounterScope, Session, SessionBuilder};

// theory-debt: collector set, 997 Hz, 50 ms timeline and report location are unratified defaults
const SAMPLES_PER_SECOND: u64 = 997;
const TIMELINE_INTERVAL: Duration = Duration::from_millis(50);
const REPORT_DIRECTORY_VARIABLE: &str = "TRACEKIT_REPORT_DIR";

pub struct TestProfile {
    name: String,
    report_path: PathBuf,
    session: Option<Session>,
}

impl TestProfile {
    pub fn start(name: &str) -> Self {
        Self::start_with(
            name,
            Session::builder()
                .process_metrics()
                .thread_metrics()
                .cpu_counters(CounterScope::Process)
                .timeline(TIMELINE_INTERVAL)
                .sample_stacks(SAMPLES_PER_SECOND),
        )
    }

    pub fn start_with(name: &str, builder: SessionBuilder) -> Self {
        let session = builder
            .start()
            .inspect_err(|e| eprintln!("tracekit: {name} runs unprofiled: {e:?}"))
            .ok();
        Self {
            name: name.to_string(),
            report_path: Self::report_path(name),
            session,
        }
    }

    pub fn report_at(mut self, path: impl Into<PathBuf>) -> Self {
        self.report_path = path.into();
        self
    }

    pub fn report_path(name: &str) -> PathBuf {
        let directory = std::env::var_os(REPORT_DIRECTORY_VARIABLE)
            .map(PathBuf::from)
            .or_else(|| {
                Some(
                    std::env::current_exe()
                        .ok()?
                        .parent()?
                        .parent()?
                        .join("tracekit"),
                )
            })
            .unwrap_or_else(|| PathBuf::from("tracekit"));
        directory.join(format!("{}.html", name.replace("::", ".")))
    }
}

impl Drop for TestProfile {
    fn drop(&mut self) {
        let Some(Ok(report)) = self.session.take().map(Session::finish) else {
            return;
        };
        let path = &self.report_path;
        let written = path
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(path, report.to_html()));
        match written {
            Ok(()) => eprintln!("tracekit: {} report at {}", self.name, path.display()),
            Err(e) => eprintln!("tracekit: {} report not written: {e}", self.name),
        }
    }
}
