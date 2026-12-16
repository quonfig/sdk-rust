//! Test-only capture of the SDK's `log` output.
//!
//! The `log` facade allows one global logger per process, and unit tests run
//! on many threads at once, so the logger records into a thread-local buffer
//! that only the capturing test thread reads.

use std::cell::RefCell;
use std::sync::Once;

/// One captured log line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) level: log::Level,
    pub(crate) target: String,
    pub(crate) message: String,
}

thread_local! {
    static LINES: RefCell<Option<Vec<Line>>> = const { RefCell::new(None) };
}

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        LINES.with(|l| {
            if let Some(lines) = l.borrow_mut().as_mut() {
                lines.push(Line {
                    level: record.level(),
                    target: record.target().to_owned(),
                    message: record.args().to_string(),
                });
            }
        });
    }

    fn flush(&self) {}
}

static INIT: Once = Once::new();

/// Runs `f` and returns what it logged on this thread.
pub(crate) fn capture<R>(f: impl FnOnce() -> R) -> (R, Vec<Line>) {
    INIT.call_once(|| {
        let _ = log::set_logger(&Capture);
        log::set_max_level(log::LevelFilter::Trace);
    });
    LINES.with(|l| *l.borrow_mut() = Some(Vec::new()));
    let r = f();
    let lines = LINES.with(|l| l.borrow_mut().take()).unwrap_or_default();
    (r, lines)
}
