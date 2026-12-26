//! Starts and removes the systems under comparison, and reads their memory use.

use std::{
    path::PathBuf,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

/// Containers of one benchmark run. Dropping this removes them and their data.
pub struct Compose {
    file: PathBuf,
    project: String,
}

impl Compose {
    pub fn new(file: PathBuf, project: String) -> Self {
        Self { file, project }
    }

    pub fn up(&self, service: &str) -> Result<()> {
        self.compose(&["up", "--detach", service]).map(drop)
    }

    /// Clears what building an index left in memory, so that the reading
    /// afterwards shows what serving queries needs.
    pub fn restart(&self, service: &str) -> Result<()> {
        self.compose(&["restart", service]).map(drop)
    }

    pub fn down(&self) -> Result<()> {
        self.compose(&["down", "--volumes", "--remove-orphans"]).map(drop)
    }

    /// The exact image that ran, since tags move.
    pub fn image(&self, service: &str) -> Result<String> {
        let container = self.container(service)?;
        let image = docker(&["inspect", "--format", "{{.Image}}", &container])?;
        docker(&["image", "inspect", "--format", "{{index .RepoTags 0}} {{index .RepoDigests 0}}", &image])
    }

    pub fn memory(&self, service: &str) -> Result<MemoryUse> {
        container_memory(&self.container(service)?)
    }

    /// Space really taken on disk. Log files are often reserved in advance, and
    /// their nominal size would make a system look far bigger than it is.
    pub fn disk_bytes(&self, service: &str, path: &str) -> Result<u64> {
        let out = docker(&["exec", &self.container(service)?, "du", "-s", "--block-size=1", path])?;
        out.split_whitespace().next().and_then(|n| n.parse().ok()).with_context(|| format!("reading {out:?}"))
    }

    fn container(&self, service: &str) -> Result<String> {
        let id = self.compose(&["ps", "--quiet", service])?;
        ensure!(!id.is_empty(), "{service} is not running");
        Ok(id)
    }

    fn compose(&self, args: &[&str]) -> Result<String> {
        let file = self.file.to_string_lossy();
        let mut all = vec!["compose", "--file", &file, "--project-name", &self.project];
        all.extend(args);
        docker(&all)
    }
}

impl Drop for Compose {
    fn drop(&mut self) {
        if let Err(e) = self.down() {
            eprintln!("could not remove the containers of project {}: {e:#}", self.project);
        }
    }
}

fn docker(args: &[&str]) -> Result<String> {
    let out = Command::new("docker").args(args).stdin(Stdio::null()).output().context("running docker")?;
    ensure!(out.status.success(), "docker {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// From the container's cgroup. `docker stats` shows one number, which hides
/// that the kernel can take page cache back at any time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryUse {
    /// Private memory plus shared memory: what the system can't run without.
    pub held_bytes: u64,
    pub anonymous_bytes: u64,
    /// For Postgres this is mostly shared_buffers.
    pub shared_bytes: u64,
    /// File contents kept by the kernel. Reclaimable, but helps speed.
    pub page_cache_bytes: u64,
}

impl MemoryUse {
    fn parse(memory_stat: &str) -> Result<Self> {
        let field = |name: &str| -> Result<u64> {
            let value = memory_stat.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' '));
            value.and_then(|v| v.trim().parse().ok()).with_context(|| format!("no {name} in memory.stat"))
        };
        let (anonymous, file, shared) = (field("anon")?, field("file")?, field("shmem")?);
        Ok(Self {
            held_bytes: anonymous + shared,
            anonymous_bytes: anonymous,
            shared_bytes: shared,
            // The kernel counts shared memory as file memory too.
            page_cache_bytes: file.saturating_sub(shared),
        })
    }
}

pub fn container_memory(container: &str) -> Result<MemoryUse> {
    MemoryUse::parse(&docker(&["exec", container, "cat", "/sys/fs/cgroup/memory.stat"])?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_memory_is_not_counted_twice() {
        let stat = "anon 1000\nfile 700\nkernel 5\nanon_thp 9\nfile_mapped 3\nshmem 200\n";
        let expected = MemoryUse { held_bytes: 1200, anonymous_bytes: 1000, shared_bytes: 200, page_cache_bytes: 500 };
        assert_eq!(MemoryUse::parse(stat).unwrap(), expected);
    }

    #[test]
    fn a_missing_field_is_an_error_not_a_zero() {
        assert!(MemoryUse::parse("anon 1000\nfile 700\n").unwrap_err().to_string().contains("shmem"));
    }
}
