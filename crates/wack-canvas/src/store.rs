//! Where a chat's canvases live on disk, and the site that serves their pages to Chromium.
//!
//! ```text
//! v3/canvases/<chat>/<canvas-id>/
//!   canvas.json            the index: title, artboards (sizes, groups, variants, tweaks), order
//!   <artboard>.html        an artboard's markup (a base, or a plain artboard)
//!   <artboard>.css         a variant's css
//!   assets/<sha256>.<ext>  local images the agent named, copied in
//!   comments.json          the user's comments (comments.rs)
//!   view.json              where the board's camera was left: x, y and zoom (the pane's own)
//!   renders/<id>@<rev>.png the latest picture of each artboard, and .json its report and map
//! ```
//!
//! Invariants:
//! - Every write is atomic (a temporary file, then a rename) and private (files 0600, folders
//!   0700). A crash leaves the old file or the new one, never half of one.
//! - The folder belongs to its chat and goes with it (`remove_all`).
//! - A canvas's pages are served only from its own folder, through `CanvasSite`: the document an
//!   artboard shows (`model::resolve_html`) with the runtime and the artboard's tweaks first, the
//!   copied assets, nothing else. The CSP it sends is the second layer; the engine's native rule
//!   (`wack_browser::site`) is the first.
//! - Local images are copied in when a call is accepted, so an artboard keeps working after the
//!   file moves. Their bytes decide their type; a name only finds them.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wack_browser::site::{self, Served, Site};

use crate::model::{self, Artboard, Canvas};

const INDEX: &str = "canvas.json";
const SNAPSHOTS: &str = ".snapshots";
const COMMENTS: &str = "comments.json";
/// Snapshot id for a chat with no canvases yet.
pub const EMPTY_SNAPSHOT: &str = "empty";
/// A thumbnail's long edge, in pixels.
pub const THUMB_EDGE: u32 = 640;
const RUNTIME: &str = include_str!("runtime.js");
pub const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ASSETS_BYTES: u64 = 64 * 1024 * 1024;

/// What the site sends with every page and file. Nothing leaves the page: the engine refuses
/// every other origin before this is read, and this says the same to Chromium.
pub const CSP: &str = "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; media-src 'self' data: blob:; connect-src 'self'; form-action 'none'; base-uri 'none'; frame-src 'none'; worker-src 'none'; object-src 'none'; manifest-src 'none'";

/// One chat's canvases.
#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    /// The only folders local images may be copied in from, for a Chat chat (its scratchpad and
    /// its saved pictures); `None` lets a Code chat's agent name any file it could read anyway.
    images_from: Option<Arc<Vec<PathBuf>>>,
    /// What each canvas's site serves, kept in memory so Chromium's IO thread never reads the
    /// index. Shared with the sites; replaced whenever a canvas is saved.
    live: Arc<RwLock<HashMap<String, Arc<Canvas>>>>,
}

impl Store {
    /// The chat's folder, `v3/canvases/<chat>`. Nothing is created until a canvas is saved.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into(), images_from: None, live: Arc::default() }
    }

    /// Copies local images in only from inside these folders (a Chat chat's scratchpad and its
    /// saved pictures): the agent of a Chat chat must not reach other files through a canvas.
    pub fn confine_images(mut self, folders: Vec<PathBuf>) -> Self {
        self.images_from = Some(Arc::new(folders));
        self
    }

    /// Whether `path` is somewhere local images may be copied from, judged on real paths.
    fn may_copy(&self, path: &Path) -> bool {
        let Some(folders) = &self.images_from else { return true };
        let Ok(real) = path.canonicalize() else { return false };
        folders.iter().filter_map(|folder| folder.canonicalize().ok()).any(|folder| real.starts_with(folder))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn dir(&self, canvas: &str) -> PathBuf {
        self.root.join(canvas)
    }

    /// Every canvas the chat has, oldest first, with its markup loaded. A canvas whose index
    /// can't be read is skipped (its folder stays for a later look).
    pub fn load_all(&self) -> Vec<Canvas> {
        let Ok(entries) = std::fs::read_dir(&self.root) else { return Vec::new() };
        let mut found: Vec<(std::time::SystemTime, Canvas)> = Vec::new();
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let dir = entry.path();
            let Ok(text) = std::fs::read_to_string(dir.join(INDEX)) else { continue };
            let Ok(mut canvas) = serde_json::from_str::<Canvas>(&text) else { continue };
            if canvas.id != entry.file_name().to_string_lossy() {
                continue;
            }
            for artboard in &mut canvas.artboards {
                artboard.html = std::fs::read_to_string(dir.join(format!("{}.html", artboard.id))).ok();
                artboard.css = std::fs::read_to_string(dir.join(format!("{}.css", artboard.id))).ok();
            }
            let created = std::fs::metadata(dir.join(INDEX)).and_then(|m| m.created()).unwrap_or(std::time::UNIX_EPOCH);
            found.push((created, canvas));
        }
        found.sort_by_key(|(created, _)| *created);
        let canvases: Vec<Canvas> = found.into_iter().map(|(_, canvas)| canvas).collect();
        let mut live = self.live.write().unwrap_or_else(|e| e.into_inner());
        for canvas in &canvases {
            live.insert(canvas.id.clone(), Arc::new(canvas.clone()));
        }
        canvases
    }

    /// Saves a canvas a call changed: the markup of `changed` artboards, the index, and away
    /// with the files of `removed` ones.
    pub fn save(&self, canvas: &Canvas, changed: &[String], removed: &[String]) -> Result<(), String> {
        let dir = self.dir(&canvas.id);
        private_dir(&self.root)?;
        private_dir(&dir)?;
        for artboard in canvas.artboards.iter().filter(|a| changed.contains(&a.id)) {
            write_or_remove(&dir.join(format!("{}.html", artboard.id)), artboard.html.as_deref())?;
            write_or_remove(&dir.join(format!("{}.css", artboard.id)), artboard.css.as_deref())?;
        }
        for id in removed {
            let _ = std::fs::remove_file(dir.join(format!("{id}.html")));
            let _ = std::fs::remove_file(dir.join(format!("{id}.css")));
            self.drop_renders(&canvas.id, id);
        }
        let index = serde_json::to_vec_pretty(canvas).map_err(|_| "Could not write the canvas's index.".to_string())?;
        write_atomic(&dir.join(INDEX), &index)?;
        self.live.write().unwrap_or_else(|e| e.into_inner()).insert(canvas.id.clone(), Arc::new(canvas.clone()));
        Ok(())
    }

    /// Saves only the index (a tweak the user set, say), leaving every artboard's markup alone.
    pub fn save_index(&self, canvas: &Canvas) -> Result<(), String> {
        self.save(canvas, &[], &[])
    }

    /// Removes every canvas of the chat: its folder and all in it.
    pub fn remove_all(&self) {
        let _ = std::fs::remove_dir_all(&self.root);
        self.live.write().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// The content-addressed id of the chat's current canvases and comments, without writing to
    /// disk. Returns `EMPTY_SNAPSHOT` when the chat has no canvases.
    pub fn snapshot_id(&self, canvases: &[Canvas]) -> Result<String, String> {
        Ok(self.encode_snapshot(canvases)?.0)
    }

    /// Saves a content-addressed snapshot of the chat's canvases and comments under
    /// `.snapshots/`, returning its id (`EMPTY_SNAPSHOT` when empty). Idempotent: identical state
    /// hashes to the same id and writes nothing twice.
    pub fn snapshot(&self, canvases: &[Canvas]) -> Result<String, String> {
        let (id, bytes) = self.encode_snapshot(canvases)?;
        if id == EMPTY_SNAPSHOT {
            return Ok(id);
        }
        let folder = self.root.join(SNAPSHOTS);
        let path = folder.join(format!("{id}.json"));
        if !path.exists() {
            private_dir(&self.root)?;
            private_dir(&folder)?;
            write_atomic(&path, &bytes)?;
        }
        Ok(id)
    }

    /// Restores the chat's canvases and comments to snapshot `id`, replacing the live map and
    /// returning the restored canvases. Leaves `assets/` directories intact on disk so Undo
    /// Rewind brings local images back cleanly (`remove_all` still wipes everything on delete).
    pub fn restore_snapshot(&self, id: &str) -> Result<Vec<Canvas>, String> {
        if !valid_snapshot_id(id) {
            return Err("That canvas snapshot is no longer valid.".to_string());
        }
        let snapshot = if id == EMPTY_SNAPSHOT {
            Snapshot { canvases: Vec::new() }
        } else {
            let path = self.root.join(SNAPSHOTS).join(format!("{id}.json"));
            let bytes = std::fs::read(&path).map_err(|_| "The canvas snapshot for that message could not be read.".to_string())?;
            serde_json::from_slice::<Snapshot>(&bytes).map_err(|_| "The canvas snapshot for that message is damaged.".to_string())?
        };

        let kept: HashSet<&str> = snapshot.canvases.iter().map(|entry| entry.canvas.id.as_str()).collect();
        if let Ok(entries) = std::fs::read_dir(&self.root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || kept.contains(name.as_str()) {
                    continue;
                }
                let dir = entry.path();
                if dir.is_dir() {
                    clear_canvas_except_assets(&dir);
                }
            }
        }

        let mut restored = Vec::with_capacity(snapshot.canvases.len());
        for mut entry in snapshot.canvases {
            let dir = self.dir(&entry.canvas.id);
            private_dir(&self.root)?;
            private_dir(&dir)?;

            let mut expected_files: HashSet<String> = HashSet::new();
            let mut valid_renders: HashSet<(String, u64)> = HashSet::new();
            for artboard in &mut entry.canvas.artboards {
                artboard.html = entry.html.get(&artboard.id).cloned();
                artboard.css = entry.css.get(&artboard.id).cloned();
                if let Some(html) = artboard.html.as_deref() {
                    let name = format!("{}.html", artboard.id);
                    write_atomic(&dir.join(&name), html.as_bytes())?;
                    expected_files.insert(name);
                }
                if let Some(css) = artboard.css.as_deref() {
                    let name = format!("{}.css", artboard.id);
                    write_atomic(&dir.join(&name), css.as_bytes())?;
                    expected_files.insert(name);
                }
                valid_renders.insert((artboard.id.clone(), artboard.rev));
            }

            if let Ok(files) = std::fs::read_dir(&dir) {
                for file in files.flatten() {
                    let name = file.file_name().to_string_lossy().to_string();
                    if (name.ends_with(".html") || name.ends_with(".css")) && !expected_files.contains(&name) {
                        let _ = std::fs::remove_file(file.path());
                    }
                }
            }

            match entry.comments.as_deref() {
                Some(bytes) => write_atomic(&dir.join(COMMENTS), bytes)?,
                None => {
                    let _ = std::fs::remove_file(dir.join(COMMENTS));
                }
            }

            if let Ok(renders) = std::fs::read_dir(self.renders(&entry.canvas.id)) {
                for render in renders.flatten() {
                    let name = render.file_name().to_string_lossy().to_string();
                    let keep = render_key(&name).is_some_and(|(artboard, rev)| valid_renders.contains(&(artboard.to_string(), rev)));
                    if !keep {
                        let _ = std::fs::remove_file(render.path());
                    }
                }
            }

            let index = serde_json::to_vec_pretty(&entry.canvas).map_err(|_| "Could not write the canvas's index.".to_string())?;
            write_atomic(&dir.join(INDEX), &index)?;
            restored.push(entry.canvas);
        }

        let mut live = self.live.write().unwrap_or_else(|e| e.into_inner());
        live.clear();
        for canvas in &restored {
            live.insert(canvas.id.clone(), Arc::new(canvas.clone()));
        }
        Ok(restored)
    }

    fn encode_snapshot(&self, canvases: &[Canvas]) -> Result<(String, Vec<u8>), String> {
        if canvases.is_empty() {
            return Ok((EMPTY_SNAPSHOT.to_string(), Vec::new()));
        }
        let mut entries = Vec::with_capacity(canvases.len());
        for canvas in canvases {
            let mut html = BTreeMap::new();
            let mut css = BTreeMap::new();
            for artboard in &canvas.artboards {
                if let Some(text) = &artboard.html {
                    html.insert(artboard.id.clone(), text.clone());
                }
                if let Some(text) = &artboard.css {
                    css.insert(artboard.id.clone(), text.clone());
                }
            }
            let comments = std::fs::read(self.dir(&canvas.id).join(COMMENTS)).ok();
            entries.push(SnapshotCanvas { canvas: canvas.clone(), html, css, comments });
        }
        let bytes = serde_json::to_vec(&Snapshot { canvases: entries }).map_err(|_| "Could not snapshot the chat's canvases.".to_string())?;
        let digest = Sha256::digest(&bytes);
        let id: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
        Ok((id, bytes))
    }

    /// The site a canvas's pages load from.
    pub fn site(&self, canvas: &str) -> Arc<dyn Site> {
        Arc::new(CanvasSite { name: site_name(&self.root, canvas), canvas: canvas.to_string(), dir: self.dir(canvas), live: self.live.clone() })
    }

    /// The address of an artboard's page; `rev` keeps a stale page from being reused.
    pub fn address(&self, canvas: &str, artboard: &Artboard) -> String {
        site::address(&site_name(&self.root, canvas), &format!("{}.html?rev={}", artboard.id, artboard.rev))
    }

    pub fn renders(&self, canvas: &str) -> PathBuf {
        self.dir(canvas).join("renders")
    }

    /// Where an artboard's picture of revision `rev` lives (`.png`, and `.json` its report).
    pub fn render_path(&self, canvas: &str, id: &str, rev: u64, extension: &str) -> PathBuf {
        self.renders(canvas).join(format!("{id}@{rev}.{extension}"))
    }

    /// Keeps a picture and its report, dropping the artboard's older ones.
    pub fn save_render(&self, canvas: &str, id: &str, rev: u64, png: &[u8], report: &Value) -> Result<(), String> {
        let renders = self.renders(canvas);
        private_dir(&self.dir(canvas))?;
        private_dir(&renders)?;
        self.drop_renders(canvas, id);
        write_atomic(&self.render_path(canvas, id, rev, "png"), png)?;
        let report = serde_json::to_vec(report).map_err(|_| "Could not write a canvas report.".to_string())?;
        write_atomic(&self.render_path(canvas, id, rev, "json"), &report)
    }

    /// A small copy of a picture, for the board at a distance and the transcript's card: drawn
    /// from the full one, its long edge `THUMB_EDGE`.
    pub fn save_thumbnail(&self, canvas: &str, id: &str, rev: u64, png: &[u8]) -> Result<(), String> {
        let picture = image::load_from_memory(png).map_err(|_| "Could not read a canvas picture.".to_string())?;
        let small = picture.thumbnail(THUMB_EDGE, THUMB_EDGE);
        let mut bytes = Vec::new();
        small.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).map_err(|_| "Could not make a canvas thumbnail.".to_string())?;
        write_atomic(&self.render_path(canvas, id, rev, "thumb.png"), &bytes)
    }

    fn drop_renders(&self, canvas: &str, id: &str) {
        let Ok(entries) = std::fs::read_dir(self.renders(canvas)) else { return };
        let prefix = format!("{id}@");
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// The saved report of an artboard's revision `rev`, if it has been drawn.
    pub fn render_report(&self, canvas: &str, id: &str, rev: u64) -> Option<Value> {
        let text = std::fs::read(self.render_path(canvas, id, rev, "json")).ok()?;
        serde_json::from_slice(&text).ok()
    }

    /// Copies the local images an artboard's markup or css names by absolute path into the
    /// canvas's `assets/`, and points the markup at the copies. A missing, oversized or
    /// non-image file refuses the call, naming the path.
    pub fn localize_images(&self, canvas: &str, artboard: &mut Artboard) -> Result<(), String> {
        let assets = self.dir(canvas).join("assets");
        let mut failures = Vec::new();
        for field in [&mut artboard.html, &mut artboard.css] {
            let Some(text) = field.as_ref() else { continue };
            let references = image_references(text);
            if references.is_empty() {
                continue;
            }
            let mut copies: HashMap<String, String> = HashMap::new();
            for path in references.iter().map(|r| r.2.clone()).collect::<std::collections::BTreeSet<_>>() {
                if !self.may_copy(Path::new(&path)) {
                    failures.push(format!("{path}: is outside this chat's scratchpad"));
                    continue;
                }
                match copy_image(&assets, Path::new(&path)) {
                    Ok(name) => {
                        copies.insert(path, format!("assets/{name}"));
                    }
                    Err(reason) => failures.push(format!("{path}: {reason}")),
                }
            }
            if !failures.is_empty() {
                continue;
            }
            let mut out = String::with_capacity(text.len());
            let mut offset = 0;
            for (start, end, path) in &references {
                out.push_str(&text[offset..*start]);
                out.push_str(&copies[path]);
                offset = *end;
            }
            out.push_str(&text[offset..]);
            *field = Some(out);
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(format!("Could not include local images. Fix or remove these paths:\n{}", failures.join("\n")))
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    canvases: Vec<SnapshotCanvas>,
}

#[derive(Serialize, Deserialize)]
struct SnapshotCanvas {
    canvas: Canvas,
    html: BTreeMap<String, String>,
    css: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    comments: Option<Vec<u8>>,
}

fn valid_snapshot_id(id: &str) -> bool {
    id == EMPTY_SNAPSHOT || (id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

fn render_key(name: &str) -> Option<(&str, u64)> {
    let (id, rest) = name.split_once('@')?;
    let rev = rest.split('.').next()?.parse::<u64>().ok()?;
    Some((id, rev))
}

fn clear_canvas_except_assets(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(INDEX));
    let _ = std::fs::remove_file(dir.join(COMMENTS));
    let _ = std::fs::remove_dir_all(dir.join("renders"));
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".html") || name.ends_with(".css") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// The canvas's origin name: one DNS label, unique to the chat and canvas, so no two canvases
/// share storage.
fn site_name(root: &Path, canvas: &str) -> String {
    let digest = Sha256::digest(format!("{}\0{canvas}", root.display()).as_bytes());
    let hex: String = digest.iter().take(10).map(|b| format!("{b:02x}")).collect();
    format!("c{hex}")
}

struct CanvasSite {
    name: String,
    canvas: String,
    dir: PathBuf,
    live: Arc<RwLock<HashMap<String, Arc<Canvas>>>>,
}

impl Site for CanvasSite {
    fn name(&self) -> &str {
        &self.name
    }

    fn serve(&self, path: &str) -> Served {
        let served = self.answer(path);
        served.with_header("Content-Security-Policy", CSP).with_header("Cache-Control", "no-store").with_header("X-Content-Type-Options", "nosniff")
    }
}

impl CanvasSite {
    fn answer(&self, path: &str) -> Served {
        if let Some(name) = path.strip_prefix("assets/") {
            if name.contains('/') || name.starts_with('.') {
                return Served::not_found();
            }
            return match std::fs::read(self.dir.join("assets").join(name)) {
                Ok(bytes) => Served::ok(site::mime_of(name), bytes),
                Err(_) => Served::not_found(),
            };
        }
        let Some(id) = path.strip_suffix(".html") else { return Served::not_found() };
        let canvas = self.live.read().unwrap_or_else(|e| e.into_inner()).get(&self.canvas).cloned();
        let Some(canvas) = canvas else { return Served::not_found() };
        let Some(artboard) = canvas.artboards.iter().find(|a| a.id == id) else { return Served::not_found() };
        Served::ok("text/html", page(&canvas, artboard).into_bytes())
    }
}

/// The page an artboard's site serves: its document with the runtime first.
pub fn page(canvas: &Canvas, artboard: &Artboard) -> String {
    let html = model::resolve_html(canvas, artboard);
    let tweaks: Vec<Value> = artboard
        .tweaks
        .iter()
        .map(|t| json!({ "var": t.var, "attr": t.attr, "value": t.css_value(t.value(&artboard.tweak_values)) }))
        .collect();
    let config = json!({ "tweaks": tweaks }).to_string().replace("</", "<\\/");
    let head = format!("<script>window.__wackCanvas={config};\n{RUNTIME}</script>");
    let (doctype, rest) = split_doctype(&html);
    match doctype {
        Some(doctype) => format!("{doctype}{head}{rest}"),
        // A fragment gets a standards-mode document, as version 2's frame gave it.
        None => format!("<!doctype html><meta charset=\"utf-8\">{head}{rest}"),
    }
}

/// The page's `<!doctype …>` (with anything before it) and the rest.
fn split_doctype(html: &str) -> (Option<&str>, &str) {
    let trimmed = html.trim_start_matches(['\u{feff}', ' ', '\n', '\r', '\t']);
    let lead = html.len() - trimmed.len();
    if trimmed.len() >= 9 && trimmed[..9].eq_ignore_ascii_case("<!doctype")
        && let Some(end) = trimmed.find('>')
    {
        let cut = lead + end + 1;
        return (Some(&html[..cut]), &html[cut..]);
    }
    (None, html)
}

/// Absolute image paths in quoted attributes and CSS `url(…)`: `(start, end, path)`.
fn image_references(text: &str) -> Vec<(usize, usize, String)> {
    static PATTERNS: std::sync::OnceLock<[Regex; 2]> = std::sync::OnceLock::new();
    let [attributes, urls] = PATTERNS.get_or_init(|| {
        let ext = r"(?:png|jpe?g|gif|webp|avif|bmp|ico|svg)";
        let dq = format!(r#""(/[^/"\r\n][^"\r\n]*?\.{ext})""#);
        let sq = format!(r"'(/[^/'\r\n][^'\r\n]*?\.{ext})'");
        [
            Regex::new(&format!(r"(?i)\b[\w:-]+\s*=\s*(?:{dq}|{sq})")).expect("attribute pattern"),
            Regex::new(&format!(r#"(?i)url\(\s*(?:{dq}|{sq}|(/[^/"'()\r\n][^"'()\r\n]*?\.{ext}))\s*\)"#)).expect("url pattern"),
        ]
    });
    let mut found: Vec<(usize, usize, String)> = Vec::new();
    for pattern in [attributes, urls] {
        for captures in pattern.captures_iter(text) {
            if let Some(m) = (1..=3).filter_map(|i| captures.get(i)).next()
                && !found.iter().any(|f| f.0 == m.start())
            {
                found.push((m.start(), m.end(), m.as_str().to_string()));
            }
        }
    }
    found.sort_by_key(|f| f.0);
    found
}

/// The type of an image from its bytes; `None` for anything that isn't one.
pub fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
        return Some("png");
    }
    if bytes.starts_with(&[255, 216, 255]) {
        return Some("jpg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis") {
        return Some("avif");
    }
    if bytes.starts_with(b"BM") && bytes.len() >= 14 {
        return Some("bmp");
    }
    if bytes.len() >= 6 && bytes[..4] == [0, 0, 1, 0] {
        return Some("ico");
    }
    let text = std::str::from_utf8(&bytes[..bytes.len().min(4096)]).unwrap_or("").trim_start_matches('\u{feff}').trim_start();
    let text = text.strip_prefix("<?xml").map(|rest| rest.split_once("?>").map_or("", |(_, after)| after).trim_start()).unwrap_or(text);
    let mut text = text;
    while let Some(rest) = text.strip_prefix("<!--") {
        text = rest.split_once("-->").map_or("", |(_, after)| after).trim_start();
    }
    let text = text.strip_prefix("<!DOCTYPE svg").or_else(|| text.strip_prefix("<!doctype svg")).map(|rest| rest.split_once('>').map_or("", |(_, a)| a).trim_start()).unwrap_or(text);
    (text.starts_with("<svg") && text[4..].starts_with([' ', '>', '\n', '\t', '\r', '/'])).then_some("svg")
}

fn copy_image(assets: &Path, path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|_| "no such file".to_string())?;
    if !meta.is_file() {
        return Err("is not a regular image file".into());
    }
    if meta.len() > MAX_IMAGE_BYTES {
        return Err(format!("is over the {} image limit", model::size_of(MAX_IMAGE_BYTES as usize)));
    }
    let bytes = std::fs::read(path).map_err(|_| "could not be read".to_string())?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err("changed while reading; try again".into());
    }
    let kind = image_type(&bytes).ok_or("is not a supported image (PNG, JPEG, GIF, WebP, AVIF, BMP, ICO or SVG)")?;
    let digest = Sha256::digest(&bytes);
    let name = format!("{}.{kind}", digest.iter().take(16).map(|b| format!("{b:02x}")).collect::<String>());
    let target = assets.join(&name);
    if !target.exists() {
        let used: u64 = std::fs::read_dir(assets).map(|d| d.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum()).unwrap_or(0);
        if used + bytes.len() as u64 > MAX_ASSETS_BYTES {
            return Err(format!("the canvas already holds {} of images", model::size_of(used as usize)));
        }
        if let Some(parent) = assets.parent() {
            private_dir(parent)?;
        }
        private_dir(assets)?;
        write_atomic(&target, &bytes)?;
    }
    Ok(name)
}

fn private_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|_| format!("Could not create {}.", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|_| format!("Could not protect {}.", path.display()))
}

fn write_or_remove(path: &Path, text: Option<&str>) -> Result<(), String> {
    match text {
        Some(text) => write_atomic(path, text.as_bytes()),
        None => {
            let _ = std::fs::remove_file(path);
            Ok(())
        }
    }
}

/// Writes a private file whole or not at all.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let failed = || format!("Could not save {}.", path.display());
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).ok_or_else(failed)?;
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temporary).map_err(|_| failed())?;
    file.write_all(bytes).and_then(|_| file.sync_all()).map_err(|_| failed())?;
    drop(file);
    std::fs::rename(&temporary, path).map_err(|_| {
        let _ = std::fs::remove_file(&temporary);
        failed()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::plan;

    fn canvas() -> Canvas {
        plan(&[], &json!({ "title": "T", "artboards": [
            { "name": "A", "width": 400, "html": "<!DOCTYPE html><html><body><p>a</p></body></html>",
              "tweaks": [{ "id": "accent", "label": "Accent", "kind": "color", "default": "#123456", "var": "--accent" }] },
            { "name": "B", "basedOn": "a", "css": "p{color:red}" },
            { "name": "C", "width": 300, "html": "<p>fragment</p>" }
        ] }))
        .unwrap()
        .canvas
    }

    #[test]
    fn a_saved_canvas_loads_back_whole_and_privately() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("chat"));
        let canvas = canvas();
        let ids: Vec<String> = canvas.artboards.iter().map(|a| a.id.clone()).collect();
        store.save(&canvas, &ids, &[]).unwrap();
        assert_eq!(store.load_all(), vec![canvas.clone()]);
        let mode = std::fs::metadata(store.dir("t").join("a.html")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!store.dir("t").join("b.html").exists(), "a variant has only its css");

        let mut next = canvas.clone();
        next.artboards.retain(|a| a.id != "c");
        store.save(&next, &[], &["c".into()]).unwrap();
        assert!(!store.dir("t").join("c.html").exists());
        store.remove_all();
        assert!(!dir.path().join("chat").exists());
    }

    #[test]
    fn pages_get_the_runtime_first_and_keep_their_doctype() {
        let canvas = canvas();
        let full = page(&canvas, &canvas.artboards[0]);
        // Key order depends on serde_json's features in the build, so the keys are checked apart.
        assert!(full.starts_with("<!DOCTYPE html><script>window.__wackCanvas={\"tweaks\":[{"), "{}", &full[..120]);
        let config = &full[..full.find("};").unwrap()];
        assert!(config.contains("\"var\":\"--accent\"") && config.contains("\"value\":\"#123456\""), "{config}");
        assert!(full.ends_with("<html><body><p>a</p></body></html>"));
        let variant = page(&canvas, &canvas.artboards[1]);
        assert!(variant.ends_with("</html>\n<style>p{color:red}</style>"));
        let fragment = page(&canvas, &canvas.artboards[2]);
        assert!(fragment.starts_with("<!doctype html><meta charset=\"utf-8\"><script>"));
        assert!(fragment.ends_with("</script><p>fragment</p>"));
    }

    #[test]
    fn tweak_values_cannot_close_the_script() {
        let mut canvas = canvas();
        canvas.artboards[0].tweaks[0].kind = crate::model::TweakKind::Choice;
        canvas.artboards[0].tweak_values.insert("accent".into(), json!("</script><script>alert(1)</script>"));
        let page = page(&canvas, &canvas.artboards[0]);
        assert_eq!(page.matches("</script>").count(), 1);
    }

    #[test]
    fn the_site_serves_only_its_canvas() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("chat"));
        let canvas = canvas();
        store.save(&canvas, &["a".into()], &[]).unwrap();
        let site = store.site("t");
        assert!(site::valid_name(site.name()));
        assert_ne!(site.name(), Store::new(dir.path().join("other")).site("t").name(), "another chat's canvas has its own origin");
        let served = site.serve("a.html");
        assert_eq!((served.status, served.mime.as_str()), (200, "text/html"));
        assert!(served.headers.iter().any(|(n, v)| n == "Content-Security-Policy" && v == CSP));
        for missing in ["nope.html", "canvas.json", "a.css", "assets/../canvas.json", "renders/a@1.png", ""] {
            assert_eq!(site.serve(missing).status, 404, "{missing}");
        }
        assert!(store.address("t", &canvas.artboards[0]).starts_with(&format!("https://{}.canvas.invalid/a.html?rev=1", site.name())));
    }

    #[test]
    fn local_images_are_copied_in_and_named_by_their_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("shot.png");
        std::fs::write(&png, [137, 80, 78, 71, 13, 10, 26, 10, 0, 0]).unwrap();
        let text_file = dir.path().join("notes.png");
        std::fs::write(&text_file, "not an image").unwrap();
        let store = Store::new(dir.path().join("chat"));
        let mut artboard = Artboard {
            html: Some(format!("<img src=\"{0}\"><div style=\"background:url('{0}')\"></div><a href=\"https://x/y.png\">", png.display())),
            css: Some(format!("body{{background:url({})}}", png.display())),
            ..Artboard::default()
        };
        store.localize_images("t", &mut artboard).unwrap();
        let html = artboard.html.unwrap();
        assert_eq!(html.matches("assets/").count(), 2, "{html}");
        assert!(html.contains("https://x/y.png"), "only absolute paths are local");
        assert!(artboard.css.unwrap().starts_with("body{background:url(assets/"));
        let assets: Vec<_> = std::fs::read_dir(store.dir("t").join("assets")).unwrap().collect();
        assert_eq!(assets.len(), 1, "the same bytes are copied once");

        let mut bad = Artboard { html: Some(format!("<img src=\"{}\"><img src=\"/no/such.png\">", text_file.display())), ..Artboard::default() };
        let error = store.localize_images("t", &mut bad).unwrap_err();
        assert!(error.contains("notes.png: is not a supported image") && error.contains("/no/such.png: no such file"), "{error}");
    }

    #[test]
    fn a_chat_chats_canvas_copies_images_only_from_its_own_folders() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = dir.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let png = [137, 80, 78, 71, 13, 10, 26, 10, 0, 0];
        let (inside, outside) = (scratch.join("in.png"), dir.path().join("out.png"));
        std::fs::write(&inside, png).unwrap();
        std::fs::write(&outside, png).unwrap();
        std::os::unix::fs::symlink(&outside, scratch.join("link.png")).unwrap();
        let store = Store::new(dir.path().join("chat")).confine_images(vec![scratch.clone()]);
        let mut good = Artboard { html: Some(format!("<img src=\"{}\">", inside.display())), ..Artboard::default() };
        store.localize_images("t", &mut good).unwrap();
        assert!(good.html.unwrap().contains("assets/"));
        for path in [outside.clone(), scratch.join("link.png"), scratch.join("../out.png")] {
            let mut bad = Artboard { html: Some(format!("<img src=\"{}\">", path.display())), ..Artboard::default() };
            let error = store.localize_images("t", &mut bad).unwrap_err();
            assert!(error.contains("outside this chat's scratchpad"), "{}: {error}", path.display());
        }
    }

    #[test]
    fn svg_is_known_by_its_root_element() {
        assert_eq!(image_type(b"<?xml version=\"1.0\"?>\n<!-- x --><svg xmlns=\"\"></svg>"), Some("svg"));
        assert_eq!(image_type(b"<html><svg></svg></html>"), None);
        assert_eq!(image_type(b"<svgfoo>"), None);
    }

    #[test]
    fn renders_keep_only_the_latest_revision() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("chat"));
        store.save_render("t", "a", 1, b"one", &json!({"content": 1})).unwrap();
        store.save_render("t", "a", 2, b"two", &json!({"content": 2})).unwrap();
        assert!(!store.render_path("t", "a", 1, "png").exists());
        assert_eq!(store.render_report("t", "a", 2), Some(json!({"content": 2})));
        assert_eq!(store.render_report("t", "a", 1), None);
    }

    #[test]
    fn snapshots_restore_canvases_comments_and_keep_assets_and_matching_renders() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("chat"));

        // Empty snapshot writes nothing on disk.
        let empty = store.snapshot(&[]).unwrap();
        assert_eq!(empty, EMPTY_SNAPSHOT);
        assert!(!store.root().exists());

        // Turn 1: create canvas T with a local image, a render for A and C, and a draft comment.
        let png = dir.path().join("hero.png");
        std::fs::write(&png, [137, 80, 78, 71, 13, 10, 26, 10, 0, 0]).unwrap();
        let mut t1 = canvas();
        t1.artboards[0].html = Some(format!("<img src=\"{}\"><p>v1</p>", png.display()));
        store.localize_images("t", &mut t1.artboards[0]).unwrap();
        let asset_html = t1.artboards[0].html.clone().unwrap();
        let ids: Vec<String> = t1.artboards.iter().map(|a| a.id.clone()).collect();
        store.save(&t1, &ids, &[]).unwrap();
        store.save_render("t", "a", 1, b"a-v1", &json!({"rev": 1})).unwrap();
        store.save_render("t", "c", 1, b"c-v1", &json!({"rev": 1})).unwrap();
        crate::comments::add(&store, "t", "a", 1, crate::comments::Anchor::default(), "draft note").unwrap();

        let snap_before_t2 = store.snapshot(&[t1.clone()]).unwrap();
        assert_eq!(snap_before_t2, store.snapshot_id(&[t1.clone()]).unwrap());
        // Calling snapshot twice is idempotent and private.
        assert_eq!(store.snapshot(&[t1.clone()]).unwrap(), snap_before_t2);
        let mode = std::fs::metadata(store.root().join(SNAPSHOTS).join(format!("{snap_before_t2}.json"))).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // `.snapshots` is never loaded as a canvas.
        assert_eq!(store.load_all().len(), 1);

        // Turn 2: arm the draft comment, revise A to rev 2, add artboard D, and add a second canvas U.
        crate::comments::arm_drafts(&store, "t").unwrap();
        let mut t2 = t1.clone();
        t2.artboards[0].rev = 2;
        t2.artboards[0].html = Some("<p>v2</p>".into());
        t2.artboards.push(Artboard { id: "d".into(), name: "D".into(), width: 400, rev: 1, html: Some("<p>d</p>".into()), ..Artboard::default() });
        store.save(&t2, &["a".into(), "d".into()], &[]).unwrap();
        store.save_render("t", "a", 2, b"a-v2", &json!({"rev": 2})).unwrap();

        let u = plan(&[t2.clone()], &json!({ "title": "Second", "artboards": [{ "name": "S", "width": 320, "html": "<p>s</p>" }] })).unwrap().canvas;
        store.save(&u, &["s".into()], &[]).unwrap();
        let snap_after_t2 = store.snapshot(&[t2.clone(), u.clone()]).unwrap();
        assert_ne!(snap_after_t2, snap_before_t2);

        // Rewind to before Turn 2: U vanishes, D vanishes, A reverts to v1, C keeps its cached render,
        // and the comment returns as Draft!
        let restored = store.restore_snapshot(&snap_before_t2).unwrap();
        assert_eq!(restored, vec![t1.clone()]);
        assert_eq!(store.load_all(), vec![t1.clone()]);
        assert!(!store.dir("t").join("d.html").exists());
        assert!(!store.render_path("t", "a", 2, "png").exists(), "stale rev 2 render is dropped");
        assert!(store.render_path("t", "c", 1, "png").exists(), "unchanged artboard keeps its cached render");
        let comments = crate::comments::load(&store, "t");
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].state, crate::comments::State::Draft);
        assert!(store.dir("t").join("a.html").exists());
        assert_eq!(std::fs::read_to_string(store.dir("t").join("a.html")).unwrap(), asset_html);

        // Rewind all the way to empty: canvas T disappears, but its assets/ stays for Undo.
        let restored_empty = store.restore_snapshot(EMPTY_SNAPSHOT).unwrap();
        assert!(restored_empty.is_empty());
        assert!(store.load_all().is_empty());
        assert!(store.dir("t").join("assets").exists(), "assets survive rewind so Undo restores images");

        // Undo back to Turn 2: both canvases, comments, and assets are served intact.
        let undone = store.restore_snapshot(&snap_after_t2).unwrap();
        assert_eq!(undone, vec![t2.clone(), u.clone()]);
        assert_eq!(store.load_all().len(), 2);
        let comments = crate::comments::load(&store, "t");
        assert_eq!(comments[0].state, crate::comments::State::Sent);

        // Undo back to Turn 1: the site serves T's asset and v1 markup from live memory.
        store.restore_snapshot(&snap_before_t2).unwrap();
        let site = store.site("t");
        let served = site.serve("a.html");
        assert_eq!(served.status, 200);
        assert!(String::from_utf8_lossy(&served.body).contains("<p>v1</p>"));

        // Invalid snapshot ids are rejected cleanly.
        assert!(store.restore_snapshot("../escape").is_err());
        assert!(store.restore_snapshot("not-a-valid-hex-id").is_err());
    }
}
