//! Host machine metadata captured before a benchmark run.
//!
//! Reads hardware, OS, Git, compiler, and load-average details from local
//! system tools and files, falling back to `"unknown"` when unavailable. Avoids
//! commands such as `uname -a` that expose hostnames, usernames, or paths.

use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

const UNKNOWN: &str = "unknown";

/// Snapshot of the host machine and repository state when a run starts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Machine {
    /// Processor model string, such as `Apple M4 Max`.
    pub cpu: String,
    /// Available hardware parallelism for this process.
    pub cores: usize,
    /// Operating system name and version, such as `macOS 27.2 (25C56)`.
    pub system: String,
    /// Git commit SHA checked out in the repository.
    pub commit: String,
    /// Whether the working tree had uncommitted changes.
    pub dirty: bool,
    /// Output of `rustc --version` in the repository directory.
    pub compiler: String,
    /// One-minute load average before the run, rounded to two decimal places
    /// for exact JSON round-trips.
    pub load_average: Option<f64>,
}

impl Machine {
    /// Reads machine and repository metadata for the workspace at `repository`.
    pub fn read(repository: &Path) -> Machine {
        let status = text(
            Command::new("git")
                .arg("-C")
                .arg(repository)
                .args(["status", "--porcelain"]),
        );
        Machine {
            cpu: cpu(),
            cores: std::thread::available_parallelism().map_or(1, usize::from),
            system: system(),
            commit: text(
                Command::new("git")
                    .arg("-C")
                    .arg(repository)
                    .args(["rev-parse", "HEAD"]),
            )
            .unwrap_or_else(|| UNKNOWN.to_owned()),
            dirty: status.is_some(),
            compiler: text(
                Command::new("rustc")
                    .arg("--version")
                    .current_dir(repository),
            )
            .unwrap_or_else(|| UNKNOWN.to_owned()),
            load_average: load_average(),
        }
    }
}

/// What `command` printed, trimmed, when it ran, succeeded and printed
/// something.
fn text(command: &mut Command) -> Option<String> {
    let output = command.output().ok()?;
    let printed = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !printed.is_empty()).then_some(printed)
}

/// macOS names its processor in `sysctl`, Linux in `/proc/cpuinfo`.
fn cpu() -> String {
    text(Command::new("sysctl").args(["-n", "machdep.cpu.brand_string"]))
        .or_else(|| {
            let info = std::fs::read_to_string("/proc/cpuinfo").ok()?;
            info.lines()
                .find_map(|line| line.strip_prefix("model name"))
                .and_then(|rest| rest.split_once(':'))
                .map(|(_, name)| name.trim().to_owned())
        })
        .unwrap_or_else(|| UNKNOWN.to_owned())
}

/// `sw_vers` on macOS, and the kernel's release elsewhere.
fn system() -> String {
    let field = |name: &str| text(Command::new("sw_vers").arg(name));
    if let (Some(name), Some(version)) = (field("-productName"), field("-productVersion")) {
        return match field("-buildVersion") {
            Some(build) => format!("{name} {version} ({build})"),
            None => format!("{name} {version}"),
        };
    }
    text(Command::new("uname").args(["-s", "-r"])).unwrap_or_else(|| UNKNOWN.to_owned())
}

/// The first of the three load averages: `{ 1.92 2.10 2.31 }` from macOS's
/// `sysctl`, or `1.92 2.10 2.31 2/400 12345` from Linux's `/proc/loadavg`.
fn load_average() -> Option<f64> {
    let printed = text(Command::new("sysctl").args(["-n", "vm.loadavg"]))
        .or_else(|| std::fs::read_to_string("/proc/loadavg").ok())?;
    first_number(&printed).map(two_decimals)
}

/// `number` to two decimals: a whole number of hundredths over 100, which
/// `serde_json` reads back to the same bits.
fn two_decimals(number: f64) -> f64 {
    (number * 100.0).round() / 100.0
}

fn first_number(text: &str) -> Option<f64> {
    text.split_whitespace()
        .find_map(|word| word.parse::<f64>().ok())
        .filter(|number| number.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_load_average_is_the_first_number_of_either_system() {
        assert_eq!(first_number("{ 19.11 14.89 11.19 }"), Some(19.11));
        assert_eq!(first_number("1.92 2.10 2.31 2/400 12345\n"), Some(1.92));
        assert_eq!(first_number("{ }"), None);
        assert_eq!(
            first_number("{ 7.738458 1 1 }").map(two_decimals),
            Some(7.74)
        );
        assert_eq!(two_decimals(18.8649), 18.86);
        assert_eq!(two_decimals(18.866), 18.87);
    }
}
