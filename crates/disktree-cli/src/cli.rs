//! Command-line argument parsing and human duration parsing for
//! `disktree-cli`.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use disktree_scanner::{
    CachePolicy, Metric, ScanOptions, SpillBudget, SpillPolicy, StorageMode,
    default_cache_db_path,
};

/// Fast disk usage explorer with a 15-minute Protobuf cache, SWR, and JSON.
#[derive(Clone, Debug, Parser)]
#[command(name = "disktree-cli", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Directory to inspect (defaults to current working directory).
    pub path: Option<PathBuf>,

    /// Maximum cache age before revalidation (default: 15m). Examples: 0, 30s,
    /// 15m, 1h, 2h30m.
    #[arg(long, default_value = "15m", value_parser = parse_duration)]
    pub max_age: Duration,

    /// Ignore cached freshness and force a live scan (still updates cache).
    #[arg(long, alias = "no-cache")]
    pub fresh: bool,

    /// Return stale cached data immediately without waiting for revalidation
    /// (in `--json` / non-TTY mode).
    #[arg(long)]
    pub stale_ok: bool,

    /// Force revalidation of specific subtrees before/during the scan.
    #[arg(long = "revalidate", value_name = "PATH")]
    pub revalidate_paths: Vec<PathBuf>,

    /// Storage backend mode (auto falls back to in-memory on full/RO disks).
    #[arg(long, value_enum, default_value_t = ModeArg::Auto)]
    pub mode: ModeArg,

    /// Override the cache DB directory (stores `scan-cache.redb` or
    /// `scan-snapshot.dtsnap` inside it).
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    /// Path to a flat mmap-able compact snapshot file (`.dtsnap`; implies
    /// `--mode snapshot`).
    #[arg(long, value_name = "FILE")]
    pub snapshot: Option<PathBuf>,

    /// Spill cold tree buffers to unlinked ephemeral disk files during the
    /// scan to lower peak RAM on multi-million-file trees.
    #[arg(long)]
    pub spill: bool,

    /// Directory for ephemeral spill files (implies `--spill`).
    #[arg(long, value_name = "DIR")]
    pub spill_dir: Option<PathBuf>,

    /// Cap total ephemeral spill bytes written (e.g. `2GiB`, `512MiB`, `0`;
    /// implies `--spill`).
    #[arg(long, value_name = "BYTES", value_parser = parse_byte_size)]
    pub spill_max_bytes: Option<u64>,

    /// Output a single structured JSON document (`schema_version: 1`).
    #[arg(long)]
    pub json: bool,

    /// Output newline-delimited JSON (streaming records or SWR snapshots).
    #[arg(long)]
    pub ndjson: bool,

    /// Run in bounded-memory O(depth) streaming mode (implies `--ndjson`).
    #[arg(long)]
    pub stream: bool,

    /// With `--ndjson`, emit stale cached snapshot first then live snapshot.
    #[arg(long)]
    pub swr: bool,

    /// Maximum depth emitted in JSON/text output (unlimited if omitted).
    #[arg(long)]
    pub depth: Option<usize>,

    /// Maximum number of children emitted per directory in JSON/text output.
    #[arg(long)]
    pub top: Option<usize>,

    /// Measure and rank by apparent file length instead of allocated blocks.
    #[arg(short = 'a', long)]
    pub apparent_size: bool,

    /// Exclude hidden dotfiles/dot-directories from totals and display.
    #[arg(short = 'H', long)]
    pub no_hidden: bool,

    /// Follow symbolic links while walking.
    #[arg(short = 'l', long)]
    pub follow_links: bool,

    /// Cross filesystem mount boundaries while walking.
    #[arg(short = 'X', long)]
    pub cross_filesystems: bool,

    /// Ranking metric for children.
    #[arg(long, value_enum, default_value_t = MetricArg::Bytes)]
    pub metric: MetricArg,

    /// Fixed worker threads for scanning (defaults to CPU count).
    #[arg(long)]
    pub scan_threads: Option<usize>,

    /// Directory enumeration / metadata strategy (auto, statx, uring, portable).
    #[arg(long, value_enum, default_value_t = BackendArg::Auto)]
    pub backend: BackendArg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum BackendArg {
    Auto,
    Statx,
    Uring,
    Portable,
}

#[derive(Clone, Debug, Subcommand)]
pub enum Command {
    /// Mark one or more paths dirty in the cache DB (e.g. after deleting files)
    /// so subsequent runs revalidate them immediately.
    Invalidate {
        /// Paths to invalidate (may already be deleted).
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Emit JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Inspect or maintain the scan cache database.
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
}

#[derive(Clone, Debug, Subcommand)]
pub enum CacheAction {
    /// Print cache DB location, size, indexed directories, and chunk count.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Delete all cached entries.
    Clear {
        #[arg(long)]
        json: bool,
    },
    /// Remove cached chunks older than `--older-than` (default: 24h).
    Prune {
        #[arg(long, default_value = "24h", value_parser = parse_duration)]
        older_than: Duration,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ModeArg {
    Auto,
    Memory,
    Snapshot,
    Stream,
    TempDb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum MetricArg {
    Bytes,
    Apparent,
    Files,
}

impl Cli {
    pub fn storage_mode(&self) -> StorageMode {
        if self.stream || self.mode == ModeArg::Stream {
            return StorageMode::Streaming;
        }
        if let Some(path) = &self.snapshot {
            return StorageMode::Snapshot {
                path: path.clone(),
                strict: false,
            };
        }
        if self.mode == ModeArg::Snapshot {
            let path = self
                .cache_dir
                .as_ref()
                .map_or_else(default_snapshot_path, |dir| {
                    dir.join("scan-snapshot.dtsnap")
                });
            return StorageMode::Snapshot {
                path,
                strict: false,
            };
        }
        if let Some(dir) = &self.cache_dir {
            return StorageMode::Persistent {
                path: dir.join("scan-cache.redb"),
                strict: false,
            };
        }
        match self.mode {
            ModeArg::Auto => StorageMode::Auto,
            ModeArg::Memory => StorageMode::InMemory,
            ModeArg::Snapshot => StorageMode::Snapshot {
                path: default_snapshot_path(),
                strict: false,
            },
            ModeArg::Stream => StorageMode::Streaming,
            ModeArg::TempDb => StorageMode::TempDb,
        }
    }

    pub fn scan_options(&self) -> ScanOptions {
        let spill_enabled = self.spill
            || self.spill_dir.is_some()
            || self.spill_max_bytes.is_some();
        ScanOptions {
            apparent_size: self.apparent_size
                || self.metric == MetricArg::Apparent,
            follow_links: self.follow_links,
            include_hidden: !self.no_hidden,
            one_filesystem: !self.cross_filesystems,
            max_depth: None,
            dedup_hardlinks: true,
            threads: self.scan_threads,
            backend: match self.backend {
                BackendArg::Auto => disktree_scanner::ScanBackend::Auto,
                BackendArg::Portable => disktree_scanner::ScanBackend::Portable,
                BackendArg::Statx => {
                    disktree_scanner::ScanBackend::parse("statx")
                        .unwrap_or(disktree_scanner::ScanBackend::Auto)
                }
                BackendArg::Uring => {
                    disktree_scanner::ScanBackend::parse("uring")
                        .unwrap_or(disktree_scanner::ScanBackend::Auto)
                }
            },
            spill: if spill_enabled {
                SpillPolicy::Bounded(SpillBudget {
                    dir: self.spill_dir.clone(),
                    max_write_bytes: self.spill_max_bytes.unwrap_or_else(
                        || SpillBudget::default().max_write_bytes,
                    ),
                    ..SpillBudget::default()
                })
            } else {
                SpillPolicy::Off
            },
        }
    }

    pub const fn metric(&self) -> Metric {
        if self.apparent_size {
            return Metric::ApparentBytes;
        }
        match self.metric {
            MetricArg::Bytes => Metric::Bytes,
            MetricArg::Apparent => Metric::ApparentBytes,
            MetricArg::Files => Metric::Files,
        }
    }

    pub fn cache_policy(&self) -> CachePolicy {
        CachePolicy {
            ttl: self.max_age,
            stale_while_revalidate: true,
            force_refresh: self.fresh,
            reuse_fresh_subtrees: !self.fresh,
            ..CachePolicy::default()
        }
    }
}

fn default_snapshot_path() -> PathBuf {
    default_cache_db_path().map_or_else(
        || std::env::temp_dir().join("disktree-scan-snapshot.dtsnap"),
        |p| p.with_file_name("scan-snapshot.dtsnap"),
    )
}

/// Parse a compact human duration such as `0`, `45s`, `15m`, `1h`, `1h30m`,
/// or `2d`.
pub fn parse_duration(input: &str) -> Result<Duration, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("duration cannot be empty".to_owned());
    }
    if trimmed == "0" {
        return Ok(Duration::ZERO);
    }
    if let Ok(plain_secs) = trimmed.parse::<u64>() {
        return Ok(Duration::from_secs(plain_secs));
    }

    let mut total_secs = 0u64;
    let mut num_buf = String::new();
    let mut matched_unit = false;

    for ch in trimmed.chars() {
        if ch.is_ascii_digit() {
            num_buf.push(ch);
            continue;
        }
        if num_buf.is_empty() {
            return Err(format!(
                "invalid duration '{input}': unexpected '{ch}'"
            ));
        }
        let val: u64 = num_buf.parse().map_err(|e| {
            format!("invalid number in duration '{input}': {e}")
        })?;
        num_buf.clear();

        let mult = match ch {
            's' | 'S' => 1u64,
            'm' | 'M' => 60,
            'h' | 'H' => 3_600,
            'd' | 'D' => 86_400,
            _ => {
                return Err(format!(
                    "unknown unit '{ch}' in duration '{input}' (use s, m, h, d)"
                ));
            }
        };
        total_secs = total_secs.saturating_add(val.saturating_mul(mult));
        matched_unit = true;
    }

    if !num_buf.is_empty() || !matched_unit {
        return Err(format!(
            "invalid duration '{input}' (example: 15m, 1h30m)"
        ));
    }

    Ok(Duration::from_secs(total_secs))
}

/// Parse a byte size such as `0`, `1048576`, `512MiB`, `2GiB`, or `1GB`.
pub fn parse_byte_size(input: &str) -> Result<u64, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("byte size cannot be empty".to_owned());
    }
    let split = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (num_str, unit) = trimmed.split_at(split);
    let value: u64 = num_str
        .parse()
        .map_err(|e| format!("invalid byte size '{input}': {e}"))?;
    let mult: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kib" => 1 << 10,
        "kb" => 1_000,
        "m" | "mib" => 1 << 20,
        "mb" => 1_000_000,
        "g" | "gib" => 1 << 30,
        "gb" => 1_000_000_000,
        "t" | "tib" => 1 << 40,
        "tb" => 1_000_000_000_000,
        other => {
            return Err(format!(
                "unknown byte unit '{other}' in '{input}' (use B, KiB, MiB, GiB, KB, MB, GB)"
            ));
        }
    };
    value
        .checked_mul(mult)
        .ok_or_else(|| format!("byte size '{input}' overflows u64"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_duration_handles_units_and_compounds() {
        assert_eq!(parse_duration("0").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("15m").unwrap(), Duration::from_mins(15));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_mins(90));
        assert_eq!(parse_duration("2d").unwrap(), Duration::from_hours(48));
        assert!(parse_duration("abc").is_err());
    }

    #[test]
    fn parse_byte_size_handles_binary_and_decimal_units() {
        assert_eq!(parse_byte_size("0").unwrap(), 0);
        assert_eq!(parse_byte_size("1024").unwrap(), 1024);
        assert_eq!(parse_byte_size("512MiB").unwrap(), 512 * 1024 * 1024);
        assert_eq!(parse_byte_size("2GiB").unwrap(), 2 * 1024 * 1024 * 1024);
        assert_eq!(parse_byte_size("1GB").unwrap(), 1_000_000_000);
        assert!(parse_byte_size("10XB").is_err());
    }
}
