//! Storage layer: locating the data directory, atomic JSON writes, and the
//! on-disk formats (tools registry, aggregated stats, event log, capture state).
//!
//! Everything takes an explicit base path so tests can point at temp dirs.
//! The environment variable `ZUSAGE_DATA_DIR` overrides the default location.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// Resolved runtime paths. All user-facing directories derive from `HOME`
/// (and `ZUSAGE_DATA_DIR`), so tests can redirect everything with temp dirs.
#[derive(Debug, Clone)]
pub struct Paths {
    pub data_dir: PathBuf,
    pub home: PathBuf,
    /// Resolved discovery directories (None = source absent). Resolution
    /// happens once in `detect`, so tests can build an isolated `sandbox`
    /// without touching the real machine or global env.
    cargo_bin_dir: Option<PathBuf>,
    brew_bin_dir: Option<PathBuf>,
    go_bin_dir: Option<PathBuf>,
}

impl Default for Paths {
    fn default() -> Self {
        Self::detect()
    }
}

impl Paths {
    /// Detect paths from the environment. `ZUSAGE_DATA_DIR` wins; otherwise the
    /// platform default data dir is used. `HOME` is read via `dirs`.
    pub fn detect() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let data_dir = match std::env::var_os("ZUSAGE_DATA_DIR") {
            Some(d) => PathBuf::from(d),
            None => default_data_dir(&home),
        };
        Self {
            data_dir,
            home: home.clone(),
            cargo_bin_dir: resolve_cargo_bin(&home),
            brew_bin_dir: resolve_brew_bin(),
            go_bin_dir: resolve_go_bin(&home),
        }
    }

    /// Test constructor: isolated dirs with discovery disabled, so unit tests
    /// never see the real machine's binaries.
    #[cfg(test)]
    pub fn sandbox(data_dir: PathBuf, home: PathBuf) -> Self {
        Self {
            data_dir,
            home,
            cargo_bin_dir: None,
            brew_bin_dir: None,
            go_bin_dir: None,
        }
    }

    // -- files --------------------------------------------------------------

    pub fn tools_file(&self) -> PathBuf {
        self.data_dir.join("tools.json")
    }
    pub fn stats_file(&self) -> PathBuf {
        self.data_dir.join("stats.json")
    }
    pub fn events_file(&self) -> PathBuf {
        self.data_dir.join("events.log")
    }
    pub fn local_dir(&self) -> PathBuf {
        self.data_dir.join("local")
    }
    pub fn history_state_file(&self) -> PathBuf {
        self.local_dir().join("history_state.json")
    }
    pub fn state_file(&self) -> PathBuf {
        self.local_dir().join("state.json")
    }

    /// Hook inbox log (written by the shell hook, consumed by capture).
    pub fn usage_log(&self) -> PathBuf {
        match std::env::var_os("ZUSAGE_LOG") {
            Some(p) => PathBuf::from(p),
            None => self
                .home
                .join(".local")
                .join("share")
                .join("zusage")
                .join("usage.log"),
        }
    }

    // -- discovery dirs (resolved in `detect`, overridable via env) ----------

    pub fn cargo_bin(&self) -> Option<PathBuf> {
        self.cargo_bin_dir.clone()
    }

    pub fn brew_bin(&self) -> Option<PathBuf> {
        self.brew_bin_dir.clone()
    }

    pub fn go_bin(&self) -> Option<PathBuf> {
        self.go_bin_dir.clone()
    }

    /// History files for the local shells, if they exist.
    pub fn history_files(&self) -> Vec<(String, PathBuf)> {
        let mut v = Vec::new();
        let zsh = self.home.join(".zsh_history");
        if zsh.exists() {
            v.push(("zsh".to_string(), zsh));
        }
        let bash = self.home.join(".bash_history");
        if bash.exists() {
            v.push(("bash".to_string(), bash));
        }
        let fish = self
            .home
            .join(".local")
            .join("share")
            .join("fish")
            .join("fish_history");
        if fish.exists() {
            v.push(("fish".to_string(), fish));
        }
        v
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        fs::create_dir_all(&self.data_dir)
            .with_context(|| format!("create {}", self.data_dir.display()))?;
        fs::create_dir_all(self.local_dir())
            .with_context(|| format!("create {}", self.local_dir().display()))?;
        if let Some(parent) = self.usage_log().parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        Ok(())
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Resolve the cargo bin dir: `ZUSAGE_CARGO_BIN`, `CARGO_HOME`, else `~/.cargo`.
fn resolve_cargo_bin(home: &Path) -> Option<PathBuf> {
    env_path("ZUSAGE_CARGO_BIN").or_else(|| {
        std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(home.join(".cargo")))
            .map(|p| p.join("bin"))
    })
}

/// Resolve the brew bin dir: `ZUSAGE_BREW_BIN`, `brew --prefix`, else the
/// common macOS prefixes when they exist.
fn resolve_brew_bin() -> Option<PathBuf> {
    env_path("ZUSAGE_BREW_BIN").or_else(|| {
        if let Ok(prefix) = std::process::Command::new("brew").arg("--prefix").output() {
            if prefix.status.success() {
                let p = String::from_utf8_lossy(&prefix.stdout);
                let p = p.trim();
                if !p.is_empty() {
                    return Some(PathBuf::from(p).join("bin"));
                }
            }
        }
        // Common fallbacks when `brew` is not on PATH.
        ["/opt/homebrew/bin", "/usr/local/bin"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.exists())
    })
}

/// Resolve the go bin dir: `ZUSAGE_GO_BIN`, `go env GOPATH`, `GOPATH`, else
/// `~/go`.
fn resolve_go_bin(home: &Path) -> Option<PathBuf> {
    env_path("ZUSAGE_GO_BIN").or_else(|| {
        if let Ok(out) = std::process::Command::new("go")
            .arg("env")
            .arg("GOPATH")
            .output()
        {
            if out.status.success() {
                let g = String::from_utf8_lossy(&out.stdout);
                let g = g.trim();
                if !g.is_empty() {
                    return Some(PathBuf::from(g).join("bin"));
                }
            }
        }
        let gopath = std::env::var_os("GOPATH").map(PathBuf::from);
        gopath
            .or_else(|| Some(home.join("go")))
            .map(|p| p.join("bin"))
    })
}

/// Default per-platform data directory (mirrors basilk's dirs convention).
pub fn default_data_dir(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library")
            .join("Application Support")
            .join("zusage")
    } else {
        match std::env::var_os("XDG_DATA_HOME") {
            Some(x) if !x.is_empty() => PathBuf::from(x).join("zusage"),
            _ => home.join(".local").join("share").join("zusage"),
        }
    }
}

// ---------------------------------------------------------------------------
// Atomic IO helpers
// ---------------------------------------------------------------------------

/// Write `bytes` to `path` atomically (temp file + rename) and fsync.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let tmp = parent.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        path.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    ));
    {
        let mut f = fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(bytes)
            .with_context(|| format!("write {}", tmp.display()))?;
        f.sync_all().ok();
    }
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

/// Read a JSON document, returning `Ok(None)` when the file does not exist.
/// Corrupt files are backed up and reported, and the caller falls back to
/// defaults, so a single bad file never bricks the tool.
pub fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    match serde_json::from_slice(&bytes) {
        Ok(v) => Ok(Some(v)),
        Err(e) => {
            let backup = path.with_extension(format!("corrupt.{}", std::process::id()));
            let _ = fs::rename(path, &backup);
            eprintln!(
                "zusage: corrupt {}: {e} — backed up to {} and reset to defaults",
                path.display(),
                backup.display()
            );
            Ok(None)
        }
    }
}

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    atomic_write(path, &bytes)
}

// ---------------------------------------------------------------------------
// Tool registry (tools.json)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Cargo,
    Brew,
    Go,
    Manual,
}

impl Source {
    /// All known sources, in filter-cycle order (extend here for new ones).
    pub const ALL: [Source; 4] = [Source::Cargo, Source::Brew, Source::Go, Source::Manual];

    pub fn label(self) -> &'static str {
        match self {
            Source::Cargo => "cargo",
            Source::Brew => "brew",
            Source::Go => "go",
            Source::Manual => "manual",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    #[serde(default)]
    pub source: Option<Source>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub added_at: Option<String>,
    /// When set, this entry is an alias; usage is attributed to `alias_of`.
    #[serde(default)]
    pub alias_of: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolsFile {
    pub version: u32,
    #[serde(default)]
    pub tools: Vec<Tool>,
}

impl ToolsFile {
    pub fn new() -> Self {
        Self {
            version: 1,
            tools: Vec::new(),
        }
    }
    pub fn load(path: &Path) -> Result<Self> {
        Ok(read_json(path)?.unwrap_or_else(Self::new))
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        write_json(path, self)
    }
}

// ---------------------------------------------------------------------------
// Aggregated stats (stats.json)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolStats {
    /// Per-day counts, keyed by `YYYY-MM-DD` (local time).
    #[serde(default)]
    pub days: BTreeMap<String, u32>,
    /// Hour-of-day distribution, 24 buckets.
    #[serde(default)]
    pub hours: Vec<u32>,
    /// Day-of-week distribution, 7 buckets (Mon..Sun).
    #[serde(default)]
    pub weekdays: Vec<u32>,
    /// Count of captured events without a timestamp (raw history lines).
    #[serde(default)]
    pub raw_count: u32,
    /// Untimestamped command multiset, also used for deduplication.
    #[serde(default)]
    pub raw_cmds: BTreeMap<String, u32>,
    #[serde(default)]
    pub first_seen: Option<String>,
    #[serde(default)]
    pub last_used: Option<String>,
    #[serde(default)]
    pub last_command: Option<String>,
    /// Highest event timestamp already merged (inclusive skip: ts <= watermark
    /// is ignored). Prevents double counting on full re-reads / re-imports.
    #[serde(default)]
    pub watermark: Option<i64>,
}

impl Default for ToolStats {
    fn default() -> Self {
        Self {
            days: BTreeMap::new(),
            hours: vec![0; 24],
            weekdays: vec![0; 7],
            raw_count: 0,
            raw_cmds: BTreeMap::new(),
            first_seen: None,
            last_used: None,
            last_command: None,
            watermark: None,
        }
    }
}

impl ToolStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn total(&self) -> u64 {
        self.days.values().map(|&v| v as u64).sum::<u64>() + self.raw_count as u64
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostStats {
    /// Human-readable display name (hostname at last write).
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub tools: BTreeMap<String, ToolStats>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatsDb {
    pub version: u32,
    #[serde(default)]
    pub hosts: BTreeMap<String, HostStats>,
}

impl StatsDb {
    pub fn new() -> Self {
        Self {
            version: 1,
            hosts: BTreeMap::new(),
        }
    }
    pub fn load(path: &Path) -> Result<Self> {
        Ok(read_json(path)?.unwrap_or_else(Self::new))
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        write_json(path, self)
    }

    /// Mutable access to one host's tool stats, creating the host if needed.
    pub fn tool_mut(&mut self, host: &str, hostname: &str, tool: &str) -> &mut ToolStats {
        let h = self
            .hosts
            .entry(host.to_string())
            .or_insert_with(|| HostStats {
                hostname: hostname.to_string(),
                tools: BTreeMap::new(),
            });
        if h.hostname.is_empty() {
            h.hostname = hostname.to_string();
        }
        h.tools.entry(tool.to_string()).or_default()
    }

    /// Sum of a tool's usage across (optionally filtered) hosts.
    pub fn tool_total(&self, hosts: &[String], tool: &str) -> u64 {
        let mut sum = 0u64;
        for (hid, h) in &self.hosts {
            if !hosts.is_empty() && !hosts.iter().any(|f| f == hid) {
                continue;
            }
            if let Some(t) = h.tools.get(tool) {
                sum += t.total();
            }
        }
        sum
    }

    pub fn host_ids(&self) -> Vec<String> {
        self.hosts.keys().cloned().collect()
    }

    pub fn host_label(&self, id: &str) -> String {
        self.hosts
            .get(id)
            .map(|h| {
                if h.hostname.is_empty() {
                    id.to_string()
                } else {
                    h.hostname.clone()
                }
            })
            .unwrap_or_else(|| id.to_string())
    }
}

// ---------------------------------------------------------------------------
// Event log (events.log, jsonl)
// ---------------------------------------------------------------------------

/// A captured command event. `ts` is None for raw (untimestamped) history lines.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub ts: Option<i64>,
    /// Source tag: zsh | bash | fish | hook | import.
    #[serde(default)]
    pub src: String,
    /// Host id that produced the event; travels with the event across machines.
    #[serde(default)]
    pub host: String,
    pub cmd: String,
}

impl Event {
    pub fn new(ts: Option<i64>, src: &str, host: &str, cmd: impl Into<String>) -> Self {
        Self {
            ts,
            src: src.to_string(),
            host: host.to_string(),
            cmd: cmd.into(),
        }
    }
}

pub fn append_events(path: &Path, events: &[Event]) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    for e in events {
        let line = serde_json::to_string(e)?;
        f.write_all(line.as_bytes())?;
        f.write_all(b"\n")?;
    }
    f.sync_all().ok();
    Ok(())
}

pub fn read_events(path: &Path) -> Result<Vec<Event>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let bytes = fs::read(path)?;
    let mut out = Vec::new();
    for (i, line) in bytes.split(|&b| b == b'\n').enumerate() {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice::<Event>(line) {
            Ok(e) => out.push(e),
            Err(e) => {
                // Skip (and drop) corrupt lines; never fail the whole log.
                eprintln!("zusage: skipping corrupt event log line {}: {e}", i + 1);
            }
        }
    }
    Ok(out)
}

/// Bound the event log: keep the last `keep` lines, dropping older detail
/// (aggregates already live in stats.json, so this is safe).
pub fn compact_events(path: &Path, keep: usize) -> Result<usize> {
    if !path.exists() {
        return Ok(0);
    }
    let bytes = fs::read(path)?;
    let lines = bytes
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .count();
    if lines <= keep {
        return Ok(lines);
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?;
    let skip = lines - keep;
    let mut seen = 0usize;
    for line in bytes.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        if seen < skip {
            seen += 1;
            continue;
        }
        f.write_all(line)?;
        f.write_all(b"\n")?;
    }
    f.sync_all().ok();
    Ok(keep)
}

// ---------------------------------------------------------------------------
// Capture state (local/history_state.json)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FileCursor {
    pub size: u64,
    pub offset: u64,
    pub mtime_ns: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CaptureState {
    pub version: u32,
    #[serde(default)]
    pub files: BTreeMap<String, FileCursor>,
}

impl CaptureState {
    pub fn new() -> Self {
        Self {
            version: 1,
            files: BTreeMap::new(),
        }
    }
    pub fn load(path: &Path) -> Result<Self> {
        Ok(read_json(path)?.unwrap_or_else(Self::new))
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        write_json(path, self)
    }
}

// ---------------------------------------------------------------------------
// Local state (local/state.json)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalState {
    pub version: u32,
    #[serde(default)]
    pub host_id: String,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub last_capture_ts: Option<i64>,
    /// Epoch of the first hook-log entry; history older than this is backfilled.
    #[serde(default)]
    pub hook_installed_ts: Option<i64>,
}

impl LocalState {
    pub fn new() -> Self {
        Self {
            version: 1,
            ..Default::default()
        }
    }
    pub fn load(path: &Path) -> Result<Self> {
        Ok(read_json(path)?.unwrap_or_else(Self::new))
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        write_json(path, self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn temp() -> tempfile::TempDir {
        tempfile::TempDir::new().unwrap()
    }

    #[test]
    fn default_data_dir_platforms() {
        let home = Path::new("/home/x");
        let d = default_data_dir(home);
        assert!(d.ends_with("zusage"));
        if cfg!(target_os = "macos") {
            assert_eq!(d, home.join("Library/Application Support/zusage"));
        } else {
            assert!(d.ends_with(".local/share/zusage") || d.starts_with("/"));
        }
    }

    #[test]
    fn atomic_write_creates_parents_and_roundtrips() {
        let t = temp();
        let p = t.path().join("a/b/c.json");
        atomic_write(&p, b"{\"x\":1}").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"x\":1}");
        // overwrite works
        atomic_write(&p, b"y").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "y");
    }

    #[test]
    fn paths_detect_respects_env_overrides() {
        let _g = crate::testutil::env_lock();
        let t = tempfile::TempDir::new().unwrap();
        let old_data = std::env::var_os("ZUSAGE_DATA_DIR");
        std::env::set_var("ZUSAGE_DATA_DIR", t.path().join("custom"));
        let p = Paths::detect();
        assert_eq!(p.data_dir, t.path().join("custom"));
        assert!(p.data_dir.is_absolute());
        assert!(!p.home.as_os_str().is_empty());
        if let Some(d) = old_data {
            std::env::set_var("ZUSAGE_DATA_DIR", d);
        } else {
            std::env::remove_var("ZUSAGE_DATA_DIR");
        }
        // default detection still works
        let _ = Paths::default();
    }

    #[test]
    fn usage_log_env_override() {
        let _g = crate::testutil::env_lock();
        let t = tempfile::TempDir::new().unwrap();
        let paths = Paths::sandbox(t.path().join("d"), t.path().join("h"));
        let old = std::env::var_os("ZUSAGE_LOG");
        std::env::set_var("ZUSAGE_LOG", t.path().join("custom-usage.log"));
        assert_eq!(paths.usage_log(), t.path().join("custom-usage.log"));
        std::env::remove_var("ZUSAGE_LOG");
        assert_eq!(
            paths.usage_log(),
            paths.home.join(".local/share/zusage/usage.log")
        );
        if let Some(l) = old {
            std::env::set_var("ZUSAGE_LOG", l);
        }
    }

    #[test]
    fn brew_bin_with_fake_brew_on_path() {
        let _g = crate::testutil::env_lock();
        let t = tempfile::TempDir::new().unwrap();
        let bin = t.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let brew = bin.join("brew");
        fs::write(&brew, "#!/bin/sh\necho /fake/prefix\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&brew, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old_path = std::env::var_os("PATH");
        let old_path_str = old_path
            .clone()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let old_bb = std::env::var_os("ZUSAGE_BREW_BIN");
        std::env::remove_var("ZUSAGE_BREW_BIN");
        std::env::set_var("PATH", format!("{}:{}", bin.display(), old_path_str));
        // Paths::detect resolves the brew prefix from PATH at construction.
        let p = Paths::detect();
        assert_eq!(p.brew_bin().unwrap(), PathBuf::from("/fake/prefix/bin"));
        if let Some(p) = old_path {
            std::env::set_var("PATH", p);
        } else {
            std::env::remove_var("PATH");
        }
        if let Some(b) = old_bb {
            std::env::set_var("ZUSAGE_BREW_BIN", b);
        }
    }

    #[test]
    fn source_label_all_variants() {
        assert_eq!(Source::Cargo.label(), "cargo");
        assert_eq!(Source::Brew.label(), "brew");
        assert_eq!(Source::Go.label(), "go");
        assert_eq!(Source::Manual.label(), "manual");
    }

    #[test]
    fn read_json_missing_and_corrupt() {
        let t = temp();
        let p = t.path().join("nope.json");
        assert!(read_json::<StatsDb>(&p).unwrap().is_none());
        let p2 = t.path().join("bad.json");
        fs::write(&p2, b"not json").unwrap();
        // corrupt files recover to defaults (backed up, never fatal)
        assert!(read_json::<StatsDb>(&p2).unwrap().is_none());
        assert!(!p2.exists());
        let names: Vec<String> = fs::read_dir(t.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        let n = names
            .iter()
            .filter(|n| n.starts_with("bad.corrupt"))
            .count();
        assert_eq!(n, 1, "files: {names:?}");
        // a read failure that is not JSON (e.g. permission) still errors
        let p3 = t.path().join("dir.json");
        fs::create_dir(&p3).unwrap();
        assert!(read_json::<StatsDb>(&p3).is_err());
    }

    #[test]
    fn tools_file_roundtrip() {
        let t = temp();
        let p = t.path().join("tools.json");
        let mut tf = ToolsFile::new();
        tf.tools.push(Tool {
            name: "rg".into(),
            source: Some(Source::Brew),
            path: Some("/opt/homebrew/bin/rg".into()),
            added_at: Some("2025-01-01".into()),
            alias_of: None,
        });
        tf.tools.push(Tool {
            name: "ll".into(),
            source: Some(Source::Manual),
            path: None,
            added_at: None,
            alias_of: Some("ls".into()),
        });
        tf.save(&p).unwrap();
        let loaded = ToolsFile::load(&p).unwrap();
        assert_eq!(loaded.tools.len(), 2);
        assert_eq!(loaded.tools[0].name, "rg");
        assert_eq!(loaded.tools[0].source, Some(Source::Brew));
        assert_eq!(loaded.tools[1].alias_of.as_deref(), Some("ls"));
        // missing file -> empty
        assert_eq!(
            ToolsFile::load(&t.path().join("x.json"))
                .unwrap()
                .tools
                .len(),
            0
        );
        // version preserved
        assert_eq!(loaded.version, 1);
    }

    #[test]
    fn tool_stats_total_and_new() {
        let mut s = ToolStats::new();
        assert_eq!(s.total(), 0);
        s.days.insert("2025-07-01".into(), 3);
        s.raw_count = 2;
        assert_eq!(s.total(), 5);
        assert_eq!(s.hours.len(), 24);
        assert_eq!(s.weekdays.len(), 7);
    }

    #[test]
    fn stats_db_hosts_and_totals() {
        let mut db = StatsDb::new();
        db.tool_mut("h-a", "alpha", "rg")
            .days
            .insert("2025-07-01".into(), 3);
        db.tool_mut("h-a", "alpha", "rg").raw_count = 1;
        db.tool_mut("h-b", "beta", "rg")
            .days
            .insert("2025-07-02".into(), 4);
        db.tool_mut("h-b", "beta", "git")
            .days
            .insert("2025-07-02".into(), 9);

        assert_eq!(db.tool_total(&[], "rg"), 8);
        assert_eq!(db.tool_total(&["h-a".to_string()], "rg"), 4);
        assert_eq!(db.tool_total(&["h-b".to_string()], "rg"), 4);
        assert_eq!(
            db.tool_total(&["h-a".to_string(), "h-b".to_string()], "rg"),
            8
        );
        assert_eq!(db.tool_total(&[], "missing"), 0);
        assert_eq!(db.host_ids(), vec!["h-a".to_string(), "h-b".to_string()]);
        assert_eq!(db.host_label("h-a"), "alpha");
        assert_eq!(db.host_label("nope"), "nope");
        // hostname stays with first write; empty hostname falls back to id
        let mut db2 = StatsDb::new();
        db2.tool_mut("h-x", "", "x");
        assert_eq!(db2.host_label("h-x"), "h-x");
    }

    #[test]
    fn stats_db_roundtrip() {
        let t = temp();
        let p = t.path().join("stats.json");
        let mut db = StatsDb::new();
        db.tool_mut("h-a", "alpha", "rg")
            .days
            .insert("2025-07-01".into(), 3);
        db.tool_mut("h-a", "alpha", "rg").hours = vec![0; 24];
        db.save(&p).unwrap();
        let loaded = StatsDb::load(&p).unwrap();
        assert_eq!(
            loaded.hosts["h-a"].tools["rg"].days.get("2025-07-01"),
            Some(&3)
        );
        assert_eq!(
            StatsDb::load(&t.path().join("miss.json"))
                .unwrap()
                .hosts
                .len(),
            0
        );
    }

    #[test]
    fn events_log_roundtrip_and_corrupt_skip() {
        let t = temp();
        let p = t.path().join("events.log");
        let evs = vec![
            Event::new(Some(1000), "zsh", "h-a", "git status"),
            Event::new(None, "bash", "h-b", "ls -la\nsecond line"),
        ];
        append_events(&p, &evs).unwrap();
        append_events(&p, &[]).unwrap(); // no-op
        let loaded = read_events(&p).unwrap();
        assert_eq!(loaded, evs);
        // corrupt line is skipped, valid lines survive
        fs::write(&p, b"{\"ts\":1,\"src\":\"zsh\",\"host\":\"h\",\"cmd\":\"ok\"}\ngarbage\n{\"ts\":2,\"src\":\"zsh\",\"host\":\"h\",\"cmd\":\"two\"}\n").unwrap();
        let loaded = read_events(&p).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].cmd, "ok");
        assert_eq!(loaded[1].cmd, "two");
        // missing file
        assert_eq!(read_events(&t.path().join("nope.log")).unwrap().len(), 0);
    }

    #[test]
    fn events_log_compaction_keeps_tail() {
        let t = temp();
        let p = t.path().join("events.log");
        let mut evs = Vec::new();
        for i in 0..10 {
            evs.push(Event::new(Some(i), "zsh", "h", format!("cmd {i}")));
        }
        append_events(&p, &evs).unwrap();
        assert_eq!(compact_events(&p, 3).unwrap(), 3);
        let loaded = read_events(&p).unwrap();
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].cmd, "cmd 7");
        assert_eq!(loaded[2].cmd, "cmd 9");
        // no-op when under limit
        assert_eq!(compact_events(&p, 100).unwrap(), 3);
        // missing file
        assert_eq!(compact_events(&t.path().join("nope.log"), 100).unwrap(), 0);
    }

    #[test]
    fn capture_state_roundtrip() {
        let t = temp();
        let p = t.path().join("hs.json");
        let mut cs = CaptureState::new();
        cs.files.insert(
            "/x/.zsh_history".into(),
            FileCursor {
                size: 100,
                offset: 80,
                mtime_ns: 5,
            },
        );
        cs.save(&p).unwrap();
        let l = CaptureState::load(&p).unwrap();
        assert_eq!(l.files["/x/.zsh_history"].offset, 80);
        assert_eq!(
            CaptureState::load(&t.path().join("n.json"))
                .unwrap()
                .files
                .len(),
            0
        );
    }

    #[test]
    fn local_state_roundtrip() {
        let t = temp();
        let p = t.path().join("state.json");
        let mut s = LocalState::new();
        s.host_id = "m-abc".into();
        s.last_capture_ts = Some(now());
        s.save(&p).unwrap();
        let l = LocalState::load(&p).unwrap();
        assert_eq!(l.host_id, "m-abc");
        assert!(l.last_capture_ts.is_some());
        assert_eq!(
            LocalState::load(&t.path().join("n.json")).unwrap().host_id,
            ""
        );
    }

    #[test]
    fn ensure_dirs_creates_all() {
        let t = temp();
        let paths = Paths::sandbox(t.path().join("data"), t.path().join("home"));
        paths.ensure_dirs().unwrap();
        assert!(paths.data_dir.exists());
        assert!(paths.local_dir().exists());
        assert!(paths.usage_log().parent().unwrap().exists());
    }

    #[test]
    fn history_files_only_existing() {
        let t = temp();
        let home = t.path().join("home");
        fs::create_dir_all(home.join(".local/share/fish")).unwrap();
        fs::write(home.join(".zsh_history"), "x").unwrap();
        fs::write(home.join(".local/share/fish/fish_history"), "y").unwrap();
        let paths = Paths::sandbox(t.path().join("data"), home);
        let files = paths.history_files();
        let kinds: Vec<&str> = files.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(kinds, vec!["zsh", "fish"]);
    }

    #[test]
    fn discovery_override_env() {
        let _g = crate::testutil::env_lock();
        let t = temp();
        let old_cargo = std::env::var_os("ZUSAGE_CARGO_BIN");
        let old_brew = std::env::var_os("ZUSAGE_BREW_BIN");
        let old_go = std::env::var_os("ZUSAGE_GO_BIN");
        std::env::set_var("ZUSAGE_CARGO_BIN", t.path().join("cb").to_str().unwrap());
        std::env::set_var("ZUSAGE_BREW_BIN", t.path().join("bb").to_str().unwrap());
        std::env::set_var("ZUSAGE_GO_BIN", t.path().join("gb").to_str().unwrap());
        let p = Paths::detect();
        assert_eq!(p.cargo_bin().unwrap(), t.path().join("cb"));
        assert_eq!(p.brew_bin().unwrap(), t.path().join("bb"));
        assert_eq!(p.go_bin().unwrap(), t.path().join("gb"));
        // fallbacks: cargo under the real home (CARGO_HOME may be set by the
        // test runner and `go env GOPATH` needs `go` on PATH)
        let real_home = dirs::home_dir().unwrap();
        let old_cargo_home = std::env::var_os("CARGO_HOME");
        std::env::remove_var("ZUSAGE_CARGO_BIN");
        std::env::remove_var("CARGO_HOME");
        let p2 = Paths::detect();
        assert_eq!(p2.cargo_bin().unwrap(), real_home.join(".cargo/bin"));
        // go fallback: honor GOPATH (used by `go env` as well)
        let old_gopath = std::env::var_os("GOPATH");
        let gopath_dir = t.path().join("gopath");
        std::env::remove_var("ZUSAGE_GO_BIN");
        std::env::set_var("GOPATH", &gopath_dir);
        let p3 = Paths::detect();
        assert_eq!(p3.go_bin().unwrap(), gopath_dir.join("bin"));
        // restore everything
        if let Some(c) = old_cargo_home {
            std::env::set_var("CARGO_HOME", c);
        } else {
            std::env::remove_var("CARGO_HOME");
        }
        if let Some(g) = old_gopath {
            std::env::set_var("GOPATH", g);
        } else {
            std::env::remove_var("GOPATH");
        }
        for (k, v) in [
            ("ZUSAGE_CARGO_BIN", old_cargo),
            ("ZUSAGE_BREW_BIN", old_brew),
            ("ZUSAGE_GO_BIN", old_go),
        ] {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}
