//! Containerized Linux CI runner (`cargo xtask ci --linux`).

use std::fs;
use std::path::Path;

use crate::cmd;
use crate::error::Error;

/// Docker image matching the toolchain channel pinned in `rust-toolchain.toml`.
/// Rustup installs `rustfmt` and `clippy` on the first Cargo invocation.
const IMAGE: &str = "rust:1.100";
/// Container memory budget allocated per parallel Cargo build job.
///
/// Cargo defaults to one job per CPU core, which can trigger OOM kills during
/// test-binary linking on memory-constrained Docker VMs (for example, 16 CPUs
/// with 8.3 GB RAM). Capping at 2 GB per job keeps linking within memory.
const MEMORY_PER_JOB: u64 = 2_000_000_000;

/// Runs `cargo xtask ci` inside a Linux container with `root` mounted at
/// `/work`.
///
/// Build artifacts, tools, and the Cargo registry cache live under
/// `target/linux/` to stay separate from host builds. `docker run` forwards
/// only explicit `--env` variables, preventing host proxy settings from
/// leaking into the container.
pub fn run(root: &Path) -> Result<(), Error> {
    let (memory, cpus) = daemon_resources()?;
    let jobs = build_jobs(memory, cpus);
    let linux = root.join("target").join("linux");
    let registry = linux.join("cargo-registry");
    fs::create_dir_all(&registry).map_err(Error::io(&registry))?;
    println!("ci --linux: running `cargo xtask ci` in {IMAGE} with {jobs} build jobs");
    cmd::loud(
        cmd::command("docker")
            .args(["run", "--rm", "--workdir", "/work"])
            .arg("--volume")
            .arg(format!("{}:/work", root.display()))
            // Keeps downloaded crates between runs.
            .arg("--volume")
            .arg(format!("{}:/usr/local/cargo/registry", registry.display()))
            .args(["--env", "CARGO_TARGET_DIR=/work/target/linux"])
            .arg("--env")
            .arg(format!("CARGO_BUILD_JOBS={jobs}"))
            .args([IMAGE, "cargo", "xtask", "ci"]),
    )?;
    println!("ci --linux: passed");
    Ok(())
}

/// The memory, in bytes, and the CPUs the Docker daemon has.
fn daemon_resources() -> Result<(u64, u64), Error> {
    let output = cmd::command("docker")
        .args(["info", "--format", "{{.MemTotal}} {{.NCPU}}"])
        .output()
        .map_err(|source| Error::Start {
            program: "docker".to_owned(),
            source,
        })?;
    if !output.status.success() {
        return Err(Error::Failed(
            "Docker is not running: `docker info` could not reach the Docker daemon. \
             Start Docker and run `cargo xtask ci --linux` again"
                .to_owned(),
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    resources(&text).ok_or_else(|| {
        Error::Failed(format!(
            "`docker info` did not give the daemon's memory and CPUs: {:?}",
            text.trim()
        ))
    })
}

/// The memory and the CPUs in `docker info --format '{{.MemTotal}} {{.NCPU}}'`.
fn resources(text: &str) -> Option<(u64, u64)> {
    let mut words = text.split_whitespace();
    let memory = words.next()?.parse().ok()?;
    let cpus = words.next()?.parse().ok()?;
    words.next().is_none().then_some((memory, cpus))
}

/// How many build jobs a daemon with `memory` bytes and `cpus` CPUs runs:
/// one for each [`MEMORY_PER_JOB`], no more than its CPUs, and at least one.
fn build_jobs(memory: u64, cpus: u64) -> u64 {
    (memory / MEMORY_PER_JOB).min(cpus).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_runs_one_build_job_for_each_2_gb_up_to_its_cpus() {
        // The Docker Desktop on which sixteen jobs ran out of memory.
        assert_eq!(build_jobs(8_318_709_760, 16), 4);
        assert_eq!(build_jobs(64_000_000_000, 8), 8);
        assert_eq!(build_jobs(1_000_000_000, 16), 1);
        assert_eq!(build_jobs(8_318_709_760, 0), 1);
    }

    #[test]
    fn the_daemons_memory_and_cpus_are_read_from_docker_info() {
        assert_eq!(resources("8318709760 16\n"), Some((8_318_709_760, 16)));
        assert_eq!(resources(""), None);
        assert_eq!(resources("8318709760"), None);
        assert_eq!(resources("<no value> 16"), None);
        assert_eq!(resources("1 2 3"), None);
    }
}
