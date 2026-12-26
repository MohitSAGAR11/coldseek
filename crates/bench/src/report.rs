//! Result files. Each one says where, when and how its numbers were measured.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use chrono::Utc;
use serde::Serialize;
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

/// Bump when the meaning or name of a field changes.
const SCHEMA: u32 = 1;
pub const RESULTS_DIR: &str = "bench/results";

#[derive(Debug, Serialize)]
pub struct Machine {
    pub os: String,
    pub cpu: String,
    pub logical_cores: usize,
    pub memory_bytes: u64,
}

impl Machine {
    pub fn this() -> Result<Self> {
        let what = RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::nothing())
            .with_memory(MemoryRefreshKind::nothing().with_ram());
        let system = System::new_with_specifics(what)?;
        Ok(Self {
            os: System::long_os_version()?,
            cpu: system.cpus().first().map(|c| c.brand().trim().to_string()).context("no CPU found")?,
            logical_cores: system.cpus().len(),
            memory_bytes: system.total_memory(),
        })
    }
}

/// `dirty` means the code was changed after `sha`, so `sha` doesn't fully
/// describe what ran.
#[derive(Debug, Serialize)]
pub struct Commit {
    pub sha: String,
    pub dirty: bool,
}

impl Commit {
    pub fn current() -> Result<Self> {
        let git = |args: &[&str]| -> Result<String> {
            let out = Command::new("git").args(args).output().context("running git")?;
            ensure!(out.status.success(), "git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
            Ok(String::from_utf8(out.stdout)?.trim().to_string())
        };
        Ok(Self {
            sha: git(&["rev-parse", "HEAD"])?,
            // Result files themselves are untracked until committed.
            dirty: !git(&["status", "--porcelain", "--untracked-files=no"])?.is_empty(),
        })
    }
}

/// Captured before measuring. The checkout can change during a long run, and a
/// problem here should show up before the work is done, not after.
#[derive(Debug, Serialize)]
pub struct Origin {
    pub started_at_utc: String,
    pub commit: Commit,
    pub machine: Machine,
}

impl Origin {
    pub fn capture() -> Result<Self> {
        Ok(Self { started_at_utc: now_utc(), commit: Commit::current()?, machine: Machine::this()? })
    }
}

#[derive(Debug, Serialize)]
pub struct Report<P, R> {
    pub schema: u32,
    pub benchmark: &'static str,
    #[serde(flatten)]
    pub origin: Origin,
    pub parameters: P,
    /// What a reader needs to know to not misread the numbers.
    pub notes: Vec<String>,
    pub results: R,
}

impl<P: Serialize, R: Serialize> Report<P, R> {
    pub fn new(origin: Origin, benchmark: &'static str, parameters: P, notes: Vec<String>, results: R) -> Self {
        Self { schema: SCHEMA, benchmark, origin, parameters, notes, results }
    }

    /// Never overwrites an earlier result.
    pub fn write(&self, dir: &Path) -> Result<PathBuf> {
        std::fs::create_dir_all(dir)?;
        let time: String = self.origin.started_at_utc.chars().filter(char::is_ascii_alphanumeric).collect();
        let short = self.origin.commit.sha.get(..7).unwrap_or(&self.origin.commit.sha);
        let path = dir.join(format!("{}-{time}-{short}.json", self.benchmark));
        let mut file = std::fs::File::create_new(&path).with_context(|| format!("creating {}", path.display()))?;
        serde_json::to_writer_pretty(&mut file, self)?;
        eprintln!("wrote {}", path.display());
        Ok(path)
    }
}

pub fn now_utc() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn report() -> Report<Value, Value> {
        Report::new(Origin::capture().unwrap(), "recall", json!({"k": 10}), vec!["a note".into()], json!([1, 2]))
    }

    #[test]
    fn a_result_file_records_where_and_how_it_was_measured() {
        let dir = tempfile::tempdir().unwrap();
        let path = report().write(dir.path()).unwrap();
        let file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();

        assert_eq!(file["schema"], 1);
        assert_eq!(file["benchmark"], "recall");
        assert_eq!(file["commit"]["sha"].as_str().unwrap().len(), 40);
        assert!(file["commit"]["dirty"].is_boolean());
        assert!(file["machine"]["logical_cores"].as_u64().unwrap() > 0);
        assert!(file["machine"]["memory_bytes"].as_u64().unwrap() > 1 << 30);
        assert!(!file["machine"]["cpu"].as_str().unwrap().is_empty());
        assert_eq!(file["parameters"]["k"], 10);
        assert_eq!(file["notes"][0], "a note");
        assert_eq!(file["results"], json!([1, 2]));
        let started = file["started_at_utc"].as_str().unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(started).is_ok(), "{started}");
    }

    #[test]
    fn an_existing_result_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let one = report();
        one.write(dir.path()).unwrap();
        assert!(one.write(dir.path()).is_err());
    }

    #[test]
    fn hex_is_lowercase_and_padded() {
        assert_eq!(hex(&[0, 10, 255]), "000aff");
    }
}
