//! Cargo Cleaner engine: scans saved folders for Rust projects with `target/` directories,
//! measures their on-disk footprint, and reclaims space via `cargo clean` (with a direct
//! `target/` removal fallback).
//!
//! Nothing here depends on GPUI (`docs/architecture.md`), contacts the network, or touches
//! credentials (`docs/security.md`). Scanning and cleaning run synchronously on caller-chosen
//! background threads and stream progress and log lines through a callback, honouring an
//! [`AtomicBool`] cancel flag so a long walk or clean can stop cleanly at any time.
//!
//! Invariants:
//! - Symlinks are never followed during project discovery or disk-usage measurement, preventing
//!   infinite loops and escaping outside the chosen directories.
//! - Disk usage uses Unix `st_blocks * 512` (matching `du` and the original script) rather than
//!   apparent file length, so sparse files and filesystem block allocation match real disk usage.
//! - When saved folders overlap (for example `~/Code` and `~/Code/rust`), each `target/` is
//!   counted once under its most specific matching root folder.
//! - `cargo` is located through the warmed login-shell `PATH` (`shell_env::resolved`) before
//!   falling back to the process `PATH` and `~/.cargo/bin/cargo`, so cleaning works when the app
//!   is launched from the macOS Dock.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs,
    io::{ErrorKind, Read},
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{clock, diagnostics::format_bytes, shell_env};

/// Directory names never descended into while searching for `Cargo.toml` files.
const SKIP_DIRS: &[&str] = &["target", "node_modules", ".git"];
/// Minimum interval between progress updates while measuring one `target/` directory.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// Maximum time allowed for one `cargo clean` invocation before falling back.
const CARGO_CLEAN_TIMEOUT: Duration = Duration::from_secs(600);
/// Maximum characters of `cargo clean` stderr included in the activity log.
const MAX_STDERR_CHARS: usize = 300;

/// Persisted Cargo Cleaner preferences, stored under `cargo_cleaner` in `v3/state.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CargoCleanerConfig {
    /// Settings › Tools: whether the optional Cargo Cleaner side panel is enabled.
    pub enabled: bool,
    /// Saved root directories to scan for Rust projects with `target/` folders.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<PathBuf>,
}

impl CargoCleanerConfig {
    pub fn is_default(&self) -> bool {
        !self.enabled && self.folders.is_empty()
    }
}

/// One discovered Cargo project that currently has a `target/` directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CargoProject {
    /// The saved root folder this project was grouped under.
    pub root: PathBuf,
    /// The project directory containing `Cargo.toml`.
    pub dir: PathBuf,
    /// The `<dir>/target` directory holding build artifacts.
    pub target: PathBuf,
    /// On-disk size of `target/` in bytes (`st_blocks * 512`).
    pub size: u64,
    /// Number of non-directory entries inside `target/`.
    pub files: u64,
    /// Last modification time of `target/` in milliseconds since the Unix epoch.
    pub mtime_ms: u64,
}

impl CargoProject {
    /// Display path relative to `self.root` (falling back to the directory name or shortened path).
    pub fn relative_label(&self) -> String {
        match self.dir.strip_prefix(&self.root) {
            Ok(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().into_owned(),
            _ => self
                .dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| pretty_path(&self.dir)),
        }
    }

    /// Short project folder name (e.g. `WackCode`).
    pub fn name(&self) -> String {
        self.dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| pretty_path(&self.dir))
    }
}

/// Results for one saved root folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderScan {
    pub folder: PathBuf,
    pub projects: Vec<CargoProject>,
    pub total_size: u64,
    pub total_files: u64,
    pub newest_mtime_ms: u64,
    /// Fatal error reading this root folder (e.g. missing directory or macOS permission denied).
    pub error: Option<String>,
    /// Number of nested subdirectories skipped due to permission errors.
    pub denied_dirs: usize,
}

impl FolderScan {
    fn recompute_totals(&mut self) {
        self.projects.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.dir.cmp(&b.dir)));
        self.total_size = self.projects.iter().map(|p| p.size).sum();
        self.total_files = self.projects.iter().map(|p| p.files).sum();
        self.newest_mtime_ms = self.projects.iter().map(|p| p.mtime_ms).max().unwrap_or(0);
    }
}

/// Complete scan report across all saved root folders.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub groups: Vec<FolderScan>,
    pub total_size: u64,
    pub total_files: u64,
    pub total_projects: usize,
    pub warnings: Vec<String>,
    pub cancelled: bool,
}

/// Summary returned after cleaning a batch of projects.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanSummary {
    pub reclaimed: u64,
    pub cleaned: usize,
    pub failed: usize,
    pub cancelled: bool,
}

/// Transient progress and log updates streamed while scanning or cleaning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CleanerEvent {
    Progress(String),
    Log(String),
}

/// Outcome of cleaning a single project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CleanOutcome {
    AlreadyClean,
    CargoCleanOk,
    RemovedDirectly,
    Cancelled,
    Failed(String),
}

/// Expands leading `~` and deduplicates saved folder paths while preserving order.
pub fn normalize_folders(folders: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in folders {
        if raw.as_os_str().is_empty() {
            continue;
        }
        let expanded = expand_tilde(&raw);
        if seen.insert(expanded.clone()) {
            out.push(expanded);
        }
    }
    out
}

/// Replaces `$HOME` at the front of `path` with `~` for compact display.
pub fn pretty_path(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && !home.as_os_str().is_empty()
    {
        if path == home {
            return "~".to_string();
        }
        if let Ok(rest) = path.strip_prefix(&home) {
            return format!("~/{}", rest.to_string_lossy());
        }
    }
    path.to_string_lossy().into_owned()
}

/// Formats a Unix-epoch millisecond timestamp on the user's local clock (`YYYY-MM-DD HH:MM`).
pub fn format_mtime(mtime_ms: u64) -> String {
    if mtime_ms == 0 {
        return "—".to_string();
    }
    let t = clock::local(mtime_ms);
    format!("{:04}-{:02}-{:02} {:02}:{:02}", t.year, t.month, t.day, t.hour, t.minute)
}

/// Formats a file count with comma grouping (`42180` -> `"42,180"`).
pub fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn expand_tilde(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return path.to_path_buf();
    };
    if text == "~" {
        return home;
    }
    if let Some(rest) = text.strip_prefix("~/") {
        return home.join(rest);
    }
    path.to_path_buf()
}

/// Computes `(bytes_on_disk, file_count)` under `path` without following symlinks, using
/// `st_blocks * 512` to match `du`. Calls `progress(bytes, files)` at most every
/// [`PROGRESS_INTERVAL`].
pub fn dir_disk_usage(path: &Path, cancel: &AtomicBool, mut progress: impl FnMut(u64, u64)) -> (u64, u64) {
    let mut total: u64 = 0;
    let mut files: u64 = 0;
    let mut last_report = Instant::now() - PROGRESS_INTERVAL;
    let mut stack = vec![path.to_path_buf()];

    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let entry_path = entry.path();
            if ft.is_dir() {
                stack.push(entry_path);
            } else if let Ok(meta) = fs::symlink_metadata(&entry_path) {
                total = total.saturating_add(meta.blocks().saturating_mul(512));
                files = files.saturating_add(1);
            }
            let now = Instant::now();
            if now.duration_since(last_report) >= PROGRESS_INTERVAL {
                last_report = now;
                progress(total, files);
            }
        }
    }

    (total, files)
}

/// Scans a single root folder for directories containing both `Cargo.toml` and `target/`.
fn find_cargo_projects(root: &Path, cancel: &AtomicBool, emit: &(dyn Fn(CleanerEvent) + Sync)) -> FolderScan {
    let mut scan = FolderScan {
        folder: root.to_path_buf(),
        projects: Vec::new(),
        total_size: 0,
        total_files: 0,
        newest_mtime_ms: 0,
        error: None,
        denied_dirs: 0,
    };

    if let Err(err) = fs::read_dir(root) {
        let pretty = pretty_path(root);
        scan.error = Some(match err.kind() {
            ErrorKind::PermissionDenied => format!(
                "Cannot read {pretty} — macOS blocked access. Open System Settings › Privacy & Security › Full Disk Access and enable WackCode, then click Rescan."
            ),
            ErrorKind::NotFound => format!("Folder no longer exists: {pretty}"),
            _ => format!("Cannot read {pretty}: {err}"),
        });
        return scan;
    }

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => {
                if err.kind() == ErrorKind::PermissionDenied {
                    scan.denied_dirs += 1;
                }
                continue;
            }
        };

        let mut has_cargo_toml = false;
        let mut target_dir: Option<PathBuf> = None;
        let mut child_dirs = Vec::new();

        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let file_name = entry.file_name();
            if ft.is_dir() {
                if file_name == OsStr::new("target") {
                    target_dir = Some(entry.path());
                } else if !file_name.to_str().is_some_and(|name| SKIP_DIRS.contains(&name)) {
                    child_dirs.push(entry.path());
                }
            } else if ft.is_file() && file_name == OsStr::new("Cargo.toml") {
                has_cargo_toml = true;
            }
        }

        if has_cargo_toml && let Some(target) = target_dir {
            let display_name = dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| pretty_path(&dir));
            emit(CleanerEvent::Progress(format!("Measuring {display_name}…")));
            let (size, files) = dir_disk_usage(&target, cancel, |bytes, _| {
                emit(CleanerEvent::Progress(format!("Measuring {display_name}… {}", format_bytes(bytes))));
            });
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let mtime_ms = fs::symlink_metadata(&target)
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |dur| dur.as_millis() as u64);
            scan.projects.push(CargoProject {
                root: root.to_path_buf(),
                dir,
                target,
                size,
                files,
                mtime_ms,
            });
        }

        // Preserve deterministic traversal order by pushing children in reverse sorted order.
        child_dirs.sort();
        for child in child_dirs.into_iter().rev() {
            stack.push(child);
        }
    }

    if scan.denied_dirs > 0 {
        let noun = if scan.denied_dirs == 1 { "folder" } else { "folders" };
        emit(CleanerEvent::Log(format!(
            "Warning: {} {noun} under {} could not be read (permission denied) — results may be incomplete.",
            scan.denied_dirs,
            pretty_path(root)
        )));
    }

    scan.recompute_totals();
    scan
}

/// Scans all `folders` in parallel, deduplicates overlapping saved folders by canonical `target/`
/// path (assigning each project to its most specific matching root), and sorts results largest
/// first.
pub fn scan_folders(folders: &[PathBuf], cancel: &AtomicBool, emit: &(dyn Fn(CleanerEvent) + Sync)) -> ScanReport {
    if folders.is_empty() {
        return ScanReport::default();
    }

    let raw_scans: Mutex<Vec<(usize, FolderScan)>> = Mutex::new(Vec::with_capacity(folders.len()));
    std::thread::scope(|scope| {
        for (index, folder) in folders.iter().enumerate() {
            let raw_scans = &raw_scans;
            scope.spawn(move || {
                let scan = find_cargo_projects(folder, cancel, emit);
                if let Ok(mut guard) = raw_scans.lock() {
                    guard.push((index, scan));
                }
            });
        }
    });

    let mut indexed = raw_scans.into_inner().unwrap_or_default();
    indexed.sort_by_key(|(idx, _)| *idx);
    let mut groups: Vec<FolderScan> = indexed.into_iter().map(|(_, scan)| scan).collect();

    // Deduplicate projects across overlapping roots: keep each canonical `target/` under the
    // deepest (most specific) root folder path.
    let mut best_owner: HashMap<PathBuf, (usize, usize)> = HashMap::new();
    for (group_idx, group) in groups.iter().enumerate() {
        let depth = group.folder.components().count();
        for project in &group.projects {
            let key = fs::canonicalize(&project.target).unwrap_or_else(|_| project.target.clone());
            match best_owner.get(&key) {
                Some(&(_, best_depth)) if best_depth >= depth => {}
                _ => {
                    best_owner.insert(key, (group_idx, depth));
                }
            }
        }
    }

    let mut warnings = Vec::new();
    for (group_idx, group) in groups.iter_mut().enumerate() {
        if let Some(err) = &group.error {
            emit(CleanerEvent::Log(err.clone()));
            warnings.push(err.clone());
        }
        group.projects.retain(|project| {
            let key = fs::canonicalize(&project.target).unwrap_or_else(|_| project.target.clone());
            best_owner.get(&key).is_none_or(|&(owner, _)| owner == group_idx)
        });
        group.recompute_totals();
    }

    // Order groups by total reclaimable size descending, keeping error groups visible even when
    // they have 0 projects.
    groups.sort_by(|a, b| b.total_size.cmp(&a.total_size).then_with(|| a.folder.cmp(&b.folder)));

    let total_size = groups.iter().map(|g| g.total_size).sum();
    let total_files = groups.iter().map(|g| g.total_files).sum();
    let total_projects = groups.iter().map(|g| g.projects.len()).sum();

    ScanReport {
        groups,
        total_size,
        total_files,
        total_projects,
        warnings,
        cancelled: cancel.load(Ordering::Relaxed),
    }
}

/// Locates the `cargo` executable using the warmed login-shell `PATH`, the current process `PATH`,
/// and finally `$HOME/.cargo/bin/cargo`.
pub fn resolve_cargo() -> Option<PathBuf> {
    if let Some(env) = shell_env::resolved()
        && let Some(path_var) = env.get("PATH")
        && let Some(found) = find_in_path_str(path_var, "cargo")
    {
        return Some(found);
    }
    if let Some(path_var) = std::env::var_os("PATH")
        && let Some(found) = find_in_path_os(&path_var, "cargo")
    {
        return Some(found);
    }
    let home = shell_env::resolved()
        .and_then(|env| env.get("HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))?;
    let candidate = home.join(".cargo").join("bin").join("cargo");
    candidate.is_file().then_some(candidate)
}

fn find_in_path_str(path_var: &str, binary: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_in_path_os(path_var: &OsStr, binary: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Runs `cargo clean` on one project, falling back to deleting `target/` directly if `cargo` is
/// unavailable, fails, or times out.
pub fn clean_project(
    project: &CargoProject,
    cargo_bin: Option<&Path>,
    cancel: &AtomicBool,
    log: &mut dyn FnMut(String),
) -> CleanOutcome {
    if !project.target.exists() {
        return CleanOutcome::AlreadyClean;
    }

    if let Some(cargo) = cargo_bin {
        match run_cargo_clean(cargo, &project.dir, cancel, CARGO_CLEAN_TIMEOUT) {
            CargoRun::Ok => return CleanOutcome::CargoCleanOk,
            CargoRun::Cancelled => return CleanOutcome::Cancelled,
            CargoRun::Failed(reason) => {
                log(format!("  cargo clean failed ({reason})"));
            }
        }
    } else {
        log("  cargo not found on PATH".to_string());
    }

    if cancel.load(Ordering::Relaxed) {
        return CleanOutcome::Cancelled;
    }

    log("  falling back to deleting target/ directly".to_string());
    match fs::remove_dir_all(&project.target) {
        Ok(()) if !project.target.exists() => CleanOutcome::RemovedDirectly,
        Ok(()) => CleanOutcome::Failed("target/ still exists after removal".to_string()),
        Err(err) => {
            if !project.target.exists() {
                CleanOutcome::RemovedDirectly
            } else {
                CleanOutcome::Failed(format!("could not remove target/: {err}"))
            }
        }
    }
}

enum CargoRun {
    Ok,
    Cancelled,
    Failed(String),
}

fn run_cargo_clean(cargo: &Path, cwd: &Path, cancel: &AtomicBool, timeout: Duration) -> CargoRun {
    let mut cmd = Command::new(cargo);
    cmd.arg("clean")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(env) = shell_env::resolved() {
        cmd.env_clear().envs(env);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return CargoRun::Failed(format!("spawn error: {err}")),
    };
    let pgid = child.id() as libc::pid_t;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            kill_group(pgid);
            let _ = child.wait();
            let _ = out_reader.join();
            let _ = err_reader.join();
            return CargoRun::Cancelled;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                kill_group(pgid);
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return CargoRun::Failed(format!("timed out after {}s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(err) => {
                kill_group(pgid);
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return CargoRun::Failed(format!("wait error: {err}"));
            }
        }
    };

    let _ = out_reader.join();
    let stderr_bytes = err_reader.join().unwrap_or_default();

    if status.success() {
        CargoRun::Ok
    } else {
        let code = status.code().map_or_else(|| "signal".to_string(), |c| format!("exit {c}"));
        let snippet = truncate_chars(String::from_utf8_lossy(&stderr_bytes).trim(), MAX_STDERR_CHARS);
        if snippet.is_empty() {
            CargoRun::Failed(code)
        } else {
            CargoRun::Failed(format!("{code}: {snippet}"))
        }
    }
}

fn kill_group(pgid: libc::pid_t) {
    if pgid > 0 {
        // SAFETY: `pgid` is the process group created by `.process_group(0)` on our own child.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

/// Cleans each selected project sequentially, streaming progress and log events.
pub fn clean_projects(
    projects: &[CargoProject],
    cancel: &AtomicBool,
    emit: &(dyn Fn(CleanerEvent) + Sync),
) -> CleanSummary {
    let cargo = resolve_cargo();
    let total = projects.len();
    let mut summary = CleanSummary::default();

    for (index, project) in projects.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            summary.cancelled = true;
            emit(CleanerEvent::Log("Cleaning stopped.".to_string()));
            break;
        }
        let name = project.name();
        emit(CleanerEvent::Progress(format!("Cleaning {}/{total} — {name}…", index + 1)));
        emit(CleanerEvent::Log(format!("→ {name} ({})", format_bytes(project.size))));

        let outcome = clean_project(project, cargo.as_deref(), cancel, &mut |line| {
            emit(CleanerEvent::Log(line));
        });

        match outcome {
            CleanOutcome::AlreadyClean => {
                emit(CleanerEvent::Log("  already clean".to_string()));
                summary.cleaned += 1;
            }
            CleanOutcome::CargoCleanOk => {
                emit(CleanerEvent::Log("  cargo clean ok".to_string()));
                summary.reclaimed = summary.reclaimed.saturating_add(project.size);
                summary.cleaned += 1;
            }
            CleanOutcome::RemovedDirectly => {
                emit(CleanerEvent::Log("  removed target/".to_string()));
                summary.reclaimed = summary.reclaimed.saturating_add(project.size);
                summary.cleaned += 1;
            }
            CleanOutcome::Cancelled => {
                summary.cancelled = true;
                emit(CleanerEvent::Log("  stopped".to_string()));
                break;
            }
            CleanOutcome::Failed(reason) => {
                emit(CleanerEvent::Log(format!("  FAILED: {reason}")));
                summary.failed += 1;
            }
        }
    }

    if !summary.cancelled {
        emit(CleanerEvent::Log(format!(
            "Reclaimed about {}. Rescanning…",
            format_bytes(summary.reclaimed)
        )));
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn make_crate(root: &Path, rel: &str, payload_bytes: usize) -> PathBuf {
        let dir = root.join(rel);
        fs::create_dir_all(dir.join("target/debug")).unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n").unwrap();
        fs::write(dir.join("target/debug/bin"), vec![0xAB; payload_bytes]).unwrap();
        dir
    }

    #[test]
    fn scans_projects_skips_ignored_dirs_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let alpha = make_crate(root, "alpha", 8_192);
        let beta = make_crate(root, "nested/beta", 65_536);

        // Cargo project without target/ should not appear.
        fs::create_dir_all(root.join("no-target")).unwrap();
        fs::write(root.join("no-target/Cargo.toml"), "[package]\nname = \"clean\"\n").unwrap();

        // Projects inside skipped directories should never be discovered.
        make_crate(root, "node_modules/ignored", 16_384);
        make_crate(root, ".git/ignored", 16_384);
        make_crate(root, "alpha/target/nested-crate", 16_384);

        // Symlinked directory pointing back to root must not loop or duplicate.
        symlink(root, root.join("loop-link")).unwrap();
        // Symlinked file inside target/ should be ignored during disk measurement.
        symlink(beta.join("target/debug/bin"), alpha.join("target/debug/sym")).unwrap();

        let cancel = AtomicBool::new(false);
        let report = scan_folders(&[root.to_path_buf()], &cancel, &|_| {});

        assert!(!report.cancelled);
        assert_eq!(report.total_projects, 2);
        assert_eq!(report.groups.len(), 1);
        let projects = &report.groups[0].projects;
        assert_eq!(projects[0].dir, beta, "largest project sorts first");
        assert_eq!(projects[1].dir, alpha);
        assert_eq!(projects[0].files, 1);
        // `alpha/target` holds `debug/bin` plus the 2 files inside `nested-crate/`, while `debug/sym` is skipped.
        assert_eq!(projects[1].files, 3, "symlink inside target/ is not counted");
        assert!(projects[0].size >= projects[1].size);
        assert!(projects[0].size > 0);
        assert!(projects[0].mtime_ms > 0);
    }

    #[test]
    fn deduplicates_overlapping_saved_roots_to_most_specific_root() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().to_path_buf();
        let child = parent.join("sub");
        let proj = make_crate(&child, "app", 32_768);

        let cancel = AtomicBool::new(false);
        let report = scan_folders(&[parent.clone(), child.clone()], &cancel, &|_| {});

        assert_eq!(report.total_projects, 1, "overlapping roots must not double-count");
        let owner = report.groups.iter().find(|g| g.folder == child).unwrap();
        assert_eq!(owner.projects.len(), 1);
        assert_eq!(owner.projects[0].dir, proj);
        let outer = report.groups.iter().find(|g| g.folder == parent).unwrap();
        assert!(outer.projects.is_empty());
    }

    #[test]
    fn missing_folder_reports_clear_error() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist");
        let cancel = AtomicBool::new(false);
        let report = scan_folders(&[missing], &cancel, &|_| {});

        assert_eq!(report.total_projects, 0);
        assert_eq!(report.groups.len(), 1);
        assert!(report.groups[0].error.as_deref().is_some_and(|e| e.contains("no longer exists")));
    }

    #[test]
    fn clean_falls_back_to_removing_target_when_cargo_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = make_crate(tmp.path(), "app", 16_384);
        let target = dir.join("target");
        let project = CargoProject {
            root: tmp.path().to_path_buf(),
            dir,
            target: target.clone(),
            size: 16_384,
            files: 1,
            mtime_ms: 1,
        };
        let cancel = AtomicBool::new(false);
        let mut logs = Vec::new();
        let outcome = clean_project(&project, None, &cancel, &mut |line| logs.push(line));

        assert_eq!(outcome, CleanOutcome::RemovedDirectly);
        assert!(!target.exists());
        assert!(logs.iter().any(|l| l.contains("falling back")));

        // Second clean reports already clean.
        let second = clean_project(&project, None, &cancel, &mut |_| {});
        assert_eq!(second, CleanOutcome::AlreadyClean);
    }

    #[test]
    fn clean_respects_cancel_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = make_crate(tmp.path(), "app", 4_096);
        let target = dir.join("target");
        let project = CargoProject {
            root: tmp.path().to_path_buf(),
            dir,
            target: target.clone(),
            size: 4_096,
            files: 1,
            mtime_ms: 1,
        };
        let cancel = AtomicBool::new(true);
        let summary = clean_projects(&[project], &cancel, &|_| {});
        assert!(summary.cancelled);
        assert!(target.exists(), "cancelled clean must not delete target/");
    }

    #[test]
    fn normalize_folders_deduplicates_preserving_order() {
        let a = PathBuf::from("/tmp/a");
        let b = PathBuf::from("/tmp/b");
        let res = normalize_folders(vec![a.clone(), PathBuf::new(), b.clone(), a.clone()]);
        assert_eq!(res, vec![a, b]);
    }

    #[test]
    fn format_count_adds_commas() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(1_234_567), "1,234,567");
    }
}
