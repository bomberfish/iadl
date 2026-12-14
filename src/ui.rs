//! Shared terminal styling bits.

use std::time::Duration;

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

pub const BRAILLE: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", " "];

pub fn spinner_style() -> ProgressStyle {
    ProgressStyle::with_template("{spinner:.cyan} {msg}")
        .unwrap()
        .tick_strings(BRAILLE)
}

/// A spinner on stderr, hidden when `quiet`.
pub fn spinner(quiet: bool, msg: impl Into<String>) -> ProgressBar {
    let pb = if quiet {
        ProgressBar::with_draw_target(None, ProgressDrawTarget::hidden())
    } else {
        ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr())
    };
    pb.set_style(spinner_style());
    pb.set_message(msg.into());
    pb.enable_steady_tick(Duration::from_millis(80));
    pb
}

pub fn mib_s(bytes_per_sec: f64) -> String {
    format!("{:.2} MiB/s", bytes_per_sec / 1_048_576.0)
}

/// Print an informational line to stderr unless quiet.
#[macro_export]
macro_rules! info {
    ($quiet:expr, $($arg:tt)*) => {
        if !$quiet { eprintln!($($arg)*); }
    };
}

pub fn hint(msg: &str) -> String {
    format!("{} {msg}", console::style("hint:").cyan().bold())
}

pub fn warn(msg: &str) -> String {
    format!("{} {msg}", console::style("warning:").yellow().bold())
}
