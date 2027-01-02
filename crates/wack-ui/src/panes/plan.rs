//! The Plan pane: a live, multi-document workspace in the right dock for reading, commenting on,
//! and following along with a chat's living plan (`PLAN.md` + supporting Markdown docs).
//!
//! - **Live multi-doc workspace:** backed by a chat's [`Plans`] store (`v3/plans/<chat>/<slug>/`),
//!   with a graceful fallback to legacy session-state [`PlanDoc`] snapshots for older chats.
//! - **Document tabs & links:** `PLAN.md` always comes first, followed by supporting docs
//!   (`research.md`, `limitations.md`, `decisions.md`, …). Clicking a relative `.md` link inside
//!   the brief switches tabs directly; clicking `canvas:<id>` opens the Canvas pane; clicking a
//!   local image or `img:<id>` link opens the Lightbox.
//! - **Linked images:** standard Markdown images (`![HUD](mockups/hud.png "Caption")`,
//!   `![Shot](img:…)`, `![Board](canvas:…)`) resolve off the main thread without embedding binary
//!   data in the Markdown, render inline as responsive figures with click-to-zoom Lightbox, Reveal
//!   in Finder / Open in Canvas actions, inline block comments, and live refresh when overwritten
//!   on disk. Remote `http(s)://` and `data:` images are never fetched or decoded.
//! - **Inline block comments:** hovering any Markdown block (or toggling Comment mode) reveals a
//!   comment button that opens a compact inline editor right beneath that block. Drafts persist in
//!   `comments.json` and feed into the composer's "N comments on the plan" chip; resolved comments
//!   show the agent's optional reply and can be toggled on/off.
//! - **External-edit sync:** a lightweight background poll (while open) plus window-activation
//!   sync detects edits made after clicking Reveal in Finder (and overwritten linked images) and
//!   reloads seamlessly.
//! - **Refined prism jazz:** lit prism header gradient while Drafting / Revising / Awaiting review,
//!   live-update indicator when the brief changes, and `Icon::Brain` as Plan's signature mark.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant, UNIX_EPOCH},
};

use gpui::{
    AnyElement, AppContext, Context, Entity, FocusHandle, Focusable, Hsla, ObjectFit, ScrollHandle, SharedString, Subscription, Task,
    Window, canvas, div, img, prelude::*, px,
};
use wack_core::plan::{CommentAnchor, CommentState, MAIN_DOC, PlanComment, PlanFolder, PlanStatus, Plans};

use crate::{
    actions::{ExportPlanFolder, OpenPicture, RevealPlanFolder, SavePlan, SavePlanDoc, ShowCanvas},
    button::{Button, Kind as ButtonKind},
    conversation::{PlanDoc, PlanDocId, ProposalStatus},
    copy::CopyButton,
    icon::Icon,
    markdown::{self, Block, PictureRef},
    pictures::{self, Picture, ReplyImage},
    select::{Join, Scope, SelectScope, Selection},
    tags::Tag,
    text_field::{TextField, TextFieldEvent},
    theme::Theme,
    tooltip::tip,
    transcript::{self, Follows, Handlers, Prose},
    typography::{Type, Typography},
};

/// Max height of the legacy revision pill strip when a chat has many legacy revisions.
const REVISION_STRIP_MAX: f32 = 72.;
/// Comfortable reading measure inside a wide Plan pane, while keeping generous width for tables.
const READING_MAX_WIDTH: f32 = 780.;
/// How often an open Plan pane checks the active plan folder and linked local images on disk.
const EXTERNAL_POLL: Duration = Duration::from_millis(1500);
/// How long the subtle "Updated" live-edit badge stays lit after an agent update.
const UPDATED_FLASH: Duration = Duration::from_secs(6);
/// Largest local image file the Plan pane will open (matches `wack-tools/src/read.rs`).
const MAX_PLAN_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
/// Sizing bounds for inline figures in the Plan pane.
const MAX_PLAN_FIGURE_WIDTH: f32 = 560.;
const MAX_PLAN_FIGURE_HEIGHT: f32 = 320.;
const MIN_PLAN_FIGURE_WIDTH: f32 = 120.;
const DEFAULT_COLUMN_WIDTH: f32 = 520.;

/// External context the Plan pane uses to resolve linked images in `PLAN.md` and supporting docs.
#[derive(Clone, Default)]
pub struct PlanImageContext {
    /// Chat working folder (`cwd` — project root or scratch workspace).
    pub folder: Option<PathBuf>,
    /// Chat's saved picture store (`v3/sessions/<chat>/images/`), for `img:<id>` references.
    pub images: Option<wack_core::images::Images>,
    /// Pictures already seen in the conversation (attachments, `read`, screenshots).
    pub chat_pictures: Arc<Vec<Picture>>,
    /// Chat's canvases, for `![alt](canvas:<id>)` previews.
    pub canvases: Option<wack_canvas::Canvases>,
    /// When true, confine local disk image paths strictly inside `folder` and the active plan dir.
    pub confine_to_cwd: bool,
}

type FileStamp = (u64, u64);
type ImageCacheKey = (String, String, String);

struct PollableImages {
    plan_dir: Option<PathBuf>,
    ctx: PlanImageContext,
    entries: Vec<(ImageCacheKey, String, PlanImageState)>,
}

#[derive(Clone, Debug, PartialEq)]
enum PlanImageState {
    Ready {
        picture: Picture,
        /// Canonical local path on disk when backed by a user/project/plan file (for Reveal in
        /// Finder and live refresh on disk edits).
        local_path: Option<PathBuf>,
        /// Canvas target `(canvas_id, artboards)` when backed by `canvas:<id>`.
        canvas_target: Option<(String, Vec<String>)>,
        /// Last observed `(modified_nanos, byte_len)` for live refresh checks.
        stamp: Option<FileStamp>,
        /// Concise display label for the figure footer (e.g. `mockups/hud.png`).
        source_label: SharedString,
    },
    Unavailable {
        reason: SharedString,
        /// True for local paths / pending canvases that may appear on disk on a later poll.
        retry_on_poll: bool,
    },
}

struct InlineEditor {
    plan: String,
    comment_id: Option<String>,
    anchor: CommentAnchor,
    field: Entity<TextField>,
    error: Option<SharedString>,
    _sub: Subscription,
}

struct BlockMeta {
    section: Option<String>,
    excerpt: String,
}

type ParsedDocs = HashMap<(String, String), (String, Rc<Vec<Block>>)>;

pub struct PlanPane {
    live: Option<Plans>,
    folders: Vec<PlanFolder>,
    /// Slug of the selected live plan folder (defaults to latest).
    selected_plan: Option<String>,
    /// Relative path of the selected Markdown document inside the active folder.
    selected_doc: String,
    /// Legacy session-state plan revisions (used when no live plan folder exists).
    legacy: Vec<PlanDoc>,
    pub selected: Option<PlanDocId>,
    /// Cached parsed Markdown keyed by `(plan_key, doc_path)` and raw content.
    parsed: ParsedDocs,
    /// Context for resolving local file paths, `img:<id>`, and `canvas:<id>` images.
    image_ctx: PlanImageContext,
    /// Cached resolved images for Markdown `Block::Pictures`, populated off the main thread.
    resolved_images: HashMap<ImageCacheKey, PlanImageState>,
    /// Image cache keys currently being resolved on a background thread.
    resolving_images: HashSet<ImageCacheKey>,
    /// Last measured reading column width (points) so inline figures never clip narrow panes.
    column_width: Rc<Cell<f32>>,
    /// Shows comment buttons beside every block (even without hover).
    comment_mode: bool,
    /// Shows resolved inline comments inline beneath their blocks.
    show_resolved: bool,
    /// Open inline comment editor (new comment or editing a draft).
    editing: Option<InlineEditor>,
    /// Export dropdown open (for multi-doc plans).
    export_menu: bool,
    /// Plan-folder switcher dropdown open (when chat has multiple plan folders).
    plan_menu: bool,
    /// When the active plan was last updated live by the agent (for the subtle "Updated" badge).
    last_updated: Option<Instant>,
    /// Transient status notice shown beneath the header bar.
    notice: Option<SharedString>,
    scroll: ScrollHandle,
    follows: Follows,
    pub focus: FocusHandle,
    _poll: Option<Task<()>>,
}

impl PlanPane {
    pub fn new(
        live: Option<Plans>,
        legacy: Vec<PlanDoc>,
        selected: Option<PlanDocId>,
        image_ctx: PlanImageContext,
        cx: &mut Context<Self>,
    ) -> Self {
        let folders = live.as_ref().map(Plans::list).unwrap_or_default();
        let selected_plan = folders.last().map(|f| f.index.id.clone());
        let live_for_poll = live.clone();
        let poll = Some(cx.spawn(async move |pane, cx| {
            loop {
                cx.background_executor().timer(EXTERNAL_POLL).await;

                // 1. Check active live plan folder for external Markdown edits.
                if let Some(plans) = &live_for_poll {
                    let preferred = match pane.read_with(cx, |pane, _| pane.picked_plan_id()) {
                        Ok(id) => id,
                        Err(_) => return,
                    };
                    let plans_bg = plans.clone();
                    let changed = cx.background_spawn(async move { plans_bg.sync_from_disk(preferred.as_deref()) }).await;
                    if let Some((slug, ext)) = changed {
                        let keep = pane.update(cx, |pane, cx| {
                            pane.reload_live(false, cx);
                            if pane.picked_plan_id().as_deref() == Some(slug.as_str()) {
                                let count = ext.all_paths().len();
                                let msg = if count == 1 {
                                    format!("Reloaded {} from disk — changes will be shared on your next message", ext.all_paths()[0])
                                } else {
                                    format!("Reloaded {count} plan files from disk — changes will be shared on your next message")
                                };
                                pane.notice = Some(msg.into());
                                cx.notify();
                            }
                        });
                        if keep.is_err() {
                            return;
                        }
                    }
                }

                // 2. Live-refresh any linked local images whose file on disk appeared, changed, or vanished.
                let image_snapshot = match pane.read_with(cx, |pane, _| pane.pollable_images()) {
                    Ok(snapshot) => snapshot,
                    Err(_) => return,
                };
                if let Some(PollableImages { plan_dir, ctx, entries }) = image_snapshot
                    && !entries.is_empty()
                {
                    let updates = cx
                        .background_spawn(async move {
                            let mut changed = Vec::new();
                            for (key, alt, existing) in entries {
                                let needs_refresh = match &existing {
                                    PlanImageState::Ready { local_path: Some(path), stamp: Some(old_stamp), .. } => {
                                        file_stamp(path).as_ref() != Some(old_stamp)
                                    }
                                    PlanImageState::Unavailable { retry_on_poll: true, .. } => true,
                                    _ => false,
                                };
                                if !needs_refresh {
                                    continue;
                                }
                                let fresh = resolve_plan_image(&key.2, &alt, plan_dir.as_deref(), &key.1, &ctx);
                                if fresh != existing {
                                    changed.push((key, fresh));
                                }
                            }
                            changed
                        })
                        .await;
                    if !updates.is_empty() {
                        let keep = pane.update(cx, |pane, cx| {
                            for (key, state) in updates {
                                pane.resolved_images.insert(key, state);
                            }
                            cx.notify();
                        });
                        if keep.is_err() {
                            return;
                        }
                    }
                }
            }
        }));
        let mut pane = Self {
            live,
            folders,
            selected_plan,
            selected_doc: MAIN_DOC.to_string(),
            legacy,
            selected,
            parsed: HashMap::new(),
            image_ctx,
            resolved_images: HashMap::new(),
            resolving_images: HashSet::new(),
            column_width: Rc::new(Cell::new(DEFAULT_COLUMN_WIDTH)),
            comment_mode: false,
            show_resolved: false,
            editing: None,
            export_menu: false,
            plan_menu: false,
            last_updated: None,
            notice: None,
            scroll: ScrollHandle::new(),
            follows: Follows::default(),
            focus: cx.focus_handle(),
            _poll: poll,
        };
        pane.ensure_active_images_resolved(cx);
        pane
    }

    /// A pane populated with fixed legacy plans, for gallery scenes.
    pub fn fixture(plans: Vec<PlanDoc>, selected: Option<PlanDocId>, cx: &mut Context<Self>) -> Self {
        Self::new(None, plans, selected, PlanImageContext::default(), cx)
    }

    /// A pane populated with a live `Plans` store, for gallery scenes (no background polling).
    pub fn fixture_live(
        plans: Plans,
        selected_plan: Option<String>,
        selected_doc: Option<String>,
        show_resolved: bool,
        comment_mode: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::fixture_live_with_images(plans, selected_plan, selected_doc, show_resolved, comment_mode, PlanImageContext::default(), cx)
    }

    /// Like [`fixture_live`], supplying image resolution context (project folder, chat pictures,
    /// canvases) and synchronously resolving active-doc image metadata so 2-pass gallery renders
    /// decode every fixture PNG by pass 2.
    pub fn fixture_live_with_images(
        plans: Plans,
        selected_plan: Option<String>,
        selected_doc: Option<String>,
        show_resolved: bool,
        comment_mode: bool,
        image_ctx: PlanImageContext,
        cx: &mut Context<Self>,
    ) -> Self {
        let folders = plans.list();
        let picked = selected_plan.or_else(|| folders.last().map(|f| f.index.id.clone()));
        let mut pane = Self {
            live: Some(plans),
            folders,
            selected_plan: picked,
            selected_doc: selected_doc.unwrap_or_else(|| MAIN_DOC.to_string()),
            legacy: Vec::new(),
            selected: None,
            parsed: HashMap::new(),
            image_ctx,
            resolved_images: HashMap::new(),
            resolving_images: HashSet::new(),
            column_width: Rc::new(Cell::new(DEFAULT_COLUMN_WIDTH)),
            comment_mode,
            show_resolved,
            editing: None,
            export_menu: false,
            plan_menu: false,
            last_updated: None,
            notice: None,
            scroll: ScrollHandle::new(),
            follows: Follows::default(),
            focus: cx.focus_handle(),
            _poll: None,
        };
        pane.resolve_active_images_sync();
        pane
    }

    /// Updates the project/working folder used to resolve relative image paths (e.g. after project
    /// adoption) and re-resolves the active document's images.
    pub fn set_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        if self.image_ctx.folder.as_ref() == Some(&folder) {
            return;
        }
        self.image_ctx.folder = Some(folder);
        self.resolved_images.clear();
        self.resolving_images.clear();
        self.ensure_active_images_resolved(cx);
        cx.notify();
    }

    /// Updates the chat's conversation pictures (attachments, `read`, screenshots) and re-resolves
    /// any `img:` or unresolved image references in the active document.
    pub fn set_chat_pictures(&mut self, pictures: Arc<Vec<Picture>>, cx: &mut Context<Self>) {
        if Arc::ptr_eq(&self.image_ctx.chat_pictures, &pictures) || self.image_ctx.chat_pictures == pictures {
            return;
        }
        self.image_ctx.chat_pictures = pictures;
        self.resolved_images.retain(|(_, _, raw), state| {
            !raw.trim().starts_with("img:") && !matches!(state, PlanImageState::Unavailable { .. })
        });
        self.resolving_images.clear();
        self.ensure_active_images_resolved(cx);
        cx.notify();
    }

    /// Invalidates cached `canvas:` previews after a canvas artboard finishes rendering.
    pub fn refresh_canvas_images(&mut self, cx: &mut Context<Self>) {
        let had_canvas = self.resolved_images.keys().any(|(_, _, raw)| raw.trim().starts_with("canvas:"));
        self.resolved_images.retain(|(_, _, raw), _| !raw.trim().starts_with("canvas:"));
        if had_canvas {
            self.ensure_active_images_resolved(cx);
            cx.notify();
        }
    }

    /// Refreshes the cached list of live plan folders from the chat's `Plans` store.
    pub fn reload_live(&mut self, mark_updated: bool, cx: &mut Context<Self>) {
        let Some(live) = &self.live else {
            return;
        };
        let prev_count = self.folders.len();
        self.folders = live.list();
        if self.folders.len() > prev_count {
            if let Some(latest) = self.folders.last() {
                self.selected_plan = Some(latest.index.id.clone());
                self.selected_doc = MAIN_DOC.to_string();
                self.scroll.set_offset(gpui::point(px(0.), px(0.)));
            }
        } else if let Some(id) = &self.selected_plan
            && !self.folders.iter().any(|f| &f.index.id == id)
        {
            self.selected_plan = self.folders.last().map(|f| f.index.id.clone());
            self.selected_doc = MAIN_DOC.to_string();
        }
        if let Some(folder) = self.selected_folder()
            && folder.doc(&self.selected_doc).is_none()
        {
            self.selected_doc = MAIN_DOC.to_string();
        }
        if mark_updated {
            self.last_updated = Some(Instant::now());
        }
        self.export_menu = false;
        self.plan_menu = false;
        self.ensure_active_images_resolved(cx);
        cx.notify();
    }

    /// Replaces the chat's legacy plan snapshots.
    pub fn sync(&mut self, plans: Vec<PlanDoc>, select_latest: bool, cx: &mut Context<Self>) {
        let before_id = self.picked_legacy_id();
        self.legacy = plans;
        if select_latest {
            self.selected = self.legacy.last().map(|doc| doc.id);
            self.notice = None;
        } else if let Some(id) = self.selected
            && !self.legacy.iter().any(|doc| doc.id == id)
        {
            self.selected = self.legacy.last().map(|doc| doc.id);
        }
        if self.picked_legacy_id() != before_id {
            self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        }
        self.ensure_active_images_resolved(cx);
        cx.notify();
    }

    /// Selects a specific legacy plan revision, scrolling back to the top if switching documents.
    pub fn select(&mut self, id: PlanDocId, cx: &mut Context<Self>) {
        if self.picked_legacy_id() != Some(id) {
            self.selected = Some(id);
            self.notice = None;
            self.scroll.set_offset(gpui::point(px(0.), px(0.)));
            self.ensure_active_images_resolved(cx);
            cx.notify();
        }
    }

    /// Selects a specific live plan folder and document (`PLAN.md`, `research.md`, etc.).
    pub fn select_doc(&mut self, plan: &str, doc: &str, cx: &mut Context<Self>) {
        if let Some(live) = &self.live {
            self.folders = live.list();
        }
        let changed = self.selected_plan.as_deref() != Some(plan) || self.selected_doc != doc;
        self.selected_plan = Some(plan.to_string());
        self.selected_doc = doc.to_string();
        self.export_menu = false;
        self.plan_menu = false;
        if changed {
            self.editing = None;
            self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        }
        self.ensure_active_images_resolved(cx);
        cx.notify();
    }

    pub fn set_notice(&mut self, notice: Option<SharedString>, cx: &mut Context<Self>) {
        self.notice = notice;
        cx.notify();
    }

    fn picked_plan_id(&self) -> Option<String> {
        self.selected_plan
            .as_ref()
            .filter(|id| self.folders.iter().any(|f| &f.index.id == *id))
            .cloned()
            .or_else(|| self.folders.last().map(|f| f.index.id.clone()))
    }

    fn selected_folder(&self) -> Option<&PlanFolder> {
        let id = self.picked_plan_id()?;
        self.folders.iter().find(|f| f.index.id == id)
    }

    fn picked_legacy_id(&self) -> Option<PlanDocId> {
        self.selected
            .filter(|id| self.legacy.iter().any(|doc| doc.id == *id))
            .or_else(|| self.legacy.last().map(|doc| doc.id))
    }

    pub fn selected_doc(&self) -> Option<&PlanDoc> {
        let id = self.picked_legacy_id()?;
        self.legacy.iter().find(|doc| doc.id == id)
    }

    fn blocks_for(&mut self, plan_key: &str, doc_path: &str, markdown_text: &str) -> Rc<Vec<Block>> {
        let key = (plan_key.to_string(), doc_path.to_string());
        match self.parsed.get(&key) {
            Some((cached, blocks)) if cached == markdown_text => blocks.clone(),
            _ => {
                let blocks = Rc::new(markdown::parse(markdown_text));
                self.parsed.insert(key, (markdown_text.to_string(), blocks.clone()));
                blocks
            }
        }
    }

    /// Active `(plan_key, doc_path, markdown_text, plan_dir)` currently displayed in the pane.
    fn active_doc_info(&self) -> Option<(String, String, String, Option<PathBuf>)> {
        if let Some(folder) = self.selected_folder() {
            let active_doc = folder
                .doc(&self.selected_doc)
                .or_else(|| folder.main_doc())
                .or_else(|| folder.docs.first())?;
            let plan_dir = self.live.as_ref().map(|live| live.plan_dir(&folder.index.id));
            return Some((folder.index.id.clone(), active_doc.path.clone(), active_doc.content.clone(), plan_dir));
        }
        let doc = self.selected_doc()?;
        Some(("legacy".to_string(), format!("v{}", doc.version), doc.markdown.clone(), None))
    }

    /// Spawns one batched background task to resolve any unresolved Markdown image references in
    /// the active document. Never performs disk I/O on the UI thread.
    fn ensure_active_images_resolved(&mut self, cx: &mut Context<Self>) {
        let Some((plan_key, doc_path, markdown_text, plan_dir)) = self.active_doc_info() else {
            return;
        };
        let blocks = self.blocks_for(&plan_key, &doc_path, &markdown_text);
        let refs = pictures::referenced(&blocks);
        if refs.is_empty() {
            return;
        }
        let mut pending: Vec<(ImageCacheKey, String)> = Vec::new();
        let mut seen = HashSet::new();
        for pic in refs {
            let key = (plan_key.clone(), doc_path.clone(), pic.reference.clone());
            if !seen.insert(key.clone()) || self.resolved_images.contains_key(&key) || self.resolving_images.contains(&key) {
                continue;
            }
            self.resolving_images.insert(key.clone());
            pending.push((key, pic.alt));
        }
        if pending.is_empty() {
            return;
        }
        let ctx = self.image_ctx.clone();
        cx.spawn(async move |pane, cx| {
            let results = cx
                .background_spawn(async move {
                    pending
                        .into_iter()
                        .map(|(key, alt)| {
                            let state = resolve_plan_image(&key.2, &alt, plan_dir.as_deref(), &key.1, &ctx);
                            (key, state)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = pane.update(cx, |pane, cx| {
                for (key, state) in results {
                    pane.resolving_images.remove(&key);
                    pane.resolved_images.insert(key, state);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Synchronously resolves active-document image metadata (used only by headless gallery
    /// fixtures so images are ready for GPU decoding on pass 1).
    fn resolve_active_images_sync(&mut self) {
        let Some((plan_key, doc_path, markdown_text, plan_dir)) = self.active_doc_info() else {
            return;
        };
        let blocks = self.blocks_for(&plan_key, &doc_path, &markdown_text);
        for pic in pictures::referenced(&blocks) {
            let key = (plan_key.clone(), doc_path.clone(), pic.reference.clone());
            if !self.resolved_images.contains_key(&key) {
                let state = resolve_plan_image(&pic.reference, &pic.alt, plan_dir.as_deref(), &doc_path, &self.image_ctx);
                self.resolved_images.insert(key, state);
            }
        }
    }

    /// Snapshot of currently displayed local/retryable image entries for the background poll loop.
    fn pollable_images(&self) -> Option<PollableImages> {
        let (plan_key, doc_path, _, plan_dir) = self.active_doc_info()?;
        let blocks = self.parsed.get(&(plan_key.clone(), doc_path.clone())).map(|(_, b)| b.clone())?;
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        for pic in pictures::referenced(&blocks) {
            let key = (plan_key.clone(), doc_path.clone(), pic.reference.clone());
            if !seen.insert(key.clone()) {
                continue;
            }
            if let Some(state) = self.resolved_images.get(&key) {
                let pollable = matches!(
                    state,
                    PlanImageState::Ready { local_path: Some(_), stamp: Some(_), .. }
                        | PlanImageState::Unavailable { retry_on_poll: true, .. }
                );
                if pollable {
                    entries.push((key, pic.alt, state.clone()));
                }
            }
        }
        Some(PollableImages { plan_dir, ctx: self.image_ctx.clone(), entries })
    }

    /// Builds `ReplyImage` entries for every `PictureRef` in `blocks` from `resolved_images`.
    fn doc_reply_images(&self, plan_key: &str, doc_path: &str, blocks: &[Block]) -> Vec<ReplyImage> {
        pictures::referenced(blocks)
            .into_iter()
            .map(|pic| {
                let key = (plan_key.to_string(), doc_path.to_string(), pic.reference.clone());
                match self.resolved_images.get(&key) {
                    Some(PlanImageState::Ready { picture, .. }) => ReplyImage {
                        reference: pic.reference,
                        alt: pic.alt,
                        caption: pic.caption,
                        picture: Some(picture.clone()),
                        unavailable: None,
                    },
                    Some(PlanImageState::Unavailable { reason, .. }) => ReplyImage {
                        reference: pic.reference,
                        alt: pic.alt,
                        caption: pic.caption,
                        picture: None,
                        unavailable: Some(reason.clone()),
                    },
                    None => ReplyImage {
                        reference: pic.reference,
                        alt: pic.alt,
                        caption: pic.caption,
                        picture: None,
                        unavailable: Some("Loading image…".into()),
                    },
                }
            })
            .collect()
    }

    /// Handles clicking a regular Markdown link that points to a local image or `img:<id>`.
    fn open_image_link(&mut self, raw_url: &str, plan_key: &str, doc_path: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() || trimmed.starts_with("http://") || trimmed.starts_with("https://") || trimmed.starts_with("data:") {
            return false;
        }
        if !looks_like_image_link(trimmed) {
            return false;
        }
        let cache_key = (plan_key.to_string(), doc_path.to_string(), trimmed.to_string());
        if let Some(PlanImageState::Ready { picture, .. }) = self.resolved_images.get(&cache_key) {
            window.dispatch_action(Box::new(OpenPicture { pictures: Arc::new(vec![picture.clone()]), index: 0 }), cx);
            return true;
        }
        let plan_dir = if plan_key == "legacy" { None } else { self.live.as_ref().map(|live| live.plan_dir(plan_key)) };
        let ctx = self.image_ctx.clone();
        let url_owned = trimmed.to_string();
        let doc_owned = doc_path.to_string();
        let pane = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let state = cx
                    .background_spawn(async move { resolve_plan_image(&url_owned, "", plan_dir.as_deref(), &doc_owned, &ctx) })
                    .await;
                let _ = cx.update(|window, cx| match state {
                    PlanImageState::Ready { picture, .. } => {
                        window.dispatch_action(Box::new(OpenPicture { pictures: Arc::new(vec![picture]), index: 0 }), cx);
                    }
                    PlanImageState::Unavailable { reason, .. } => {
                        if let Some(pane) = pane.upgrade() {
                            pane.update(cx, |pane, cx| pane.set_notice(Some(reason), cx));
                        }
                    }
                });
            })
            .detach();
        true
    }

    fn open_comment_editor(
        &mut self,
        plan: String,
        anchor: CommentAnchor,
        comment_id: Option<String>,
        initial: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let field = cx.new(|cx| {
            let mut f = TextField::new(Type::Ui, "Add a note for the agent… (⌘↩ to save)", cx).multiline(4);
            if !initial.is_empty() {
                f.set_text_at_start(initial, cx);
            }
            f
        });
        let handle = field.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        let sub = cx.subscribe(&field, |pane, _, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::SendNow) {
                pane.save_comment(cx);
            }
        });
        self.editing = Some(InlineEditor { plan, comment_id, anchor, field, error: None, _sub: sub });
        cx.notify();
    }

    fn save_comment(&mut self, cx: &mut Context<Self>) {
        let Some(live) = self.live.clone() else {
            return;
        };
        let Some(editor) = &mut self.editing else {
            return;
        };
        let body = editor.field.read(cx).text().trim().to_string();
        let result = match &editor.comment_id {
            Some(id) => live.edit_comment(&editor.plan, id, Some(&body)),
            None => live.add_comment(&editor.plan, editor.anchor.clone(), &body).map(|_| ()),
        };
        match result {
            Ok(()) => {
                self.editing = None;
                cx.notify();
            }
            Err(message) => {
                editor.error = Some(message.into());
                cx.notify();
            }
        }
    }

    fn delete_comment(&mut self, plan: &str, id: &str, cx: &mut Context<Self>) {
        if let Some(live) = &self.live {
            let _ = live.edit_comment(plan, id, None);
            if self.editing.as_ref().and_then(|e| e.comment_id.as_deref()) == Some(id) {
                self.editing = None;
            }
            cx.notify();
        }
    }

    fn cancel_comment(&mut self, cx: &mut Context<Self>) {
        self.editing = None;
        cx.notify();
    }
}

/// Colour and short label for a live plan folder's lifecycle status.
fn live_status_style(status: PlanStatus, theme: &Theme) -> (&'static str, Hsla, Hsla, bool) {
    match status {
        PlanStatus::Drafting => ("Drafting", theme.ultra, theme.ultra, true),
        PlanStatus::AwaitingReview => ("Awaiting review", theme.ultra, theme.ultra, true),
        PlanStatus::Approved => ("Approved", theme.success, theme.success, false),
        PlanStatus::Revising => ("Revising", theme.ultra, theme.ultra, true),
        PlanStatus::Superseded => ("Superseded", theme.text_faint, theme.text_dim, false),
        PlanStatus::Discarded => ("Discarded", theme.text_faint, theme.text_faint, false),
    }
}

/// Colour and short label for a legacy plan's lifecycle status.
fn legacy_status_style(status: ProposalStatus, theme: &Theme) -> (&'static str, Hsla, Hsla, bool) {
    match status {
        ProposalStatus::AwaitingReview => ("Awaiting review", theme.ultra, theme.ultra, true),
        ProposalStatus::Approved => ("Approved", theme.success, theme.success, false),
        ProposalStatus::Revising => ("Revising", theme.ultra, theme.ultra, true),
        ProposalStatus::Revised => ("Revised", theme.text_faint, theme.text_dim, false),
        ProposalStatus::Discarded => ("Discarded", theme.text_faint, theme.text_faint, false),
    }
}

fn block_meta(blocks: &[Block]) -> Vec<BlockMeta> {
    let mut section: Option<String> = None;
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        if let Block::Heading(_, spans) = block {
            let heading = collapse_ws(&markdown::plain_text(spans));
            if !heading.is_empty() {
                section = Some(heading);
            }
        }
        out.push(BlockMeta { section: section.clone(), excerpt: block_excerpt(block) });
    }
    out
}

fn block_excerpt(block: &Block) -> String {
    let raw = match block {
        Block::Paragraph(spans) | Block::Heading(_, spans) => markdown::plain_text(spans),
        Block::Quote(inner) => inner.iter().map(block_excerpt).collect::<Vec<_>>().join(" "),
        Block::List { items, .. } => items
            .iter()
            .take(2)
            .map(|item| item.blocks.iter().map(block_excerpt).collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join(" · "),
        Block::Code { language, text } => {
            let first = text.lines().next().unwrap_or_default().trim();
            if language.is_empty() { first.to_string() } else { format!("{language}: {first}") }
        }
        Block::Table { header, .. } => header.iter().map(|cell| markdown::plain_text(cell)).collect::<Vec<_>>().join(" | "),
        Block::Rule => "---".to_string(),
        Block::Pictures(pics) => pics
            .iter()
            .take(2)
            .map(|p| {
                let alt = p.alt.trim();
                let reference = p.reference.trim();
                if alt.is_empty() {
                    format!("[Image: {reference}]")
                } else {
                    format!("[Image: {alt} ({reference})]")
                }
            })
            .collect::<Vec<_>>()
            .join(" · "),
    };
    let clean = collapse_ws(&raw);
    let short: String = clean.chars().take(140).collect();
    if short.len() < clean.len() { format!("{short}…") } else { short }
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_key(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_alphanumeric() { c.to_ascii_lowercase() } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Maps a comment onto its best matching block index in `meta`, or `None` when detached.
fn match_comment_block(comment: &PlanComment, meta: &[BlockMeta]) -> Option<usize> {
    if meta.is_empty() {
        return None;
    }
    let needle = normalize_key(&comment.anchor.excerpt);
    let needle_prefix: String = needle.chars().take(40).collect();
    // 1. Same index still matches excerpt prefix or section.
    if let Some(m) = meta.get(comment.anchor.block_index) {
        let hay = normalize_key(&m.excerpt);
        if !needle_prefix.is_empty() && (hay.contains(&needle_prefix) || needle.contains(&hay) && !hay.is_empty()) {
            return Some(comment.anchor.block_index);
        }
    }
    // 2. Excerpt match anywhere in the doc.
    if !needle_prefix.is_empty()
        && let Some(idx) = meta.iter().position(|m| normalize_key(&m.excerpt).contains(&needle_prefix))
    {
        return Some(idx);
    }
    // 3. Fallback to enclosing section heading.
    if let Some(sec) = &comment.anchor.section {
        let sec_key = normalize_key(sec);
        if !sec_key.is_empty()
            && let Some(idx) = meta.iter().position(|m| m.section.as_deref().map(normalize_key).as_deref() == Some(sec_key.as_str()))
        {
            return Some(idx);
        }
    }
    None
}

fn doc_tab_label(path: &str) -> String {
    if path == MAIN_DOC {
        "Plan".to_string()
    } else {
        path.strip_suffix(".md").unwrap_or(path).to_string()
    }
}

impl Render for PlanPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let still = cx.reduce_motion();

        if let Some(folder) = self.selected_folder().cloned() {
            return self.render_live(folder, &theme, still, window, cx).into_any_element();
        }
        if let Some(doc) = self.selected_doc().cloned() {
            return self.render_legacy(doc, &theme, still, cx).into_any_element();
        }
        div()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .px(px(28.))
            .child(Icon::Brain.view(px(18.), theme.text_faint))
            .child(div().typography(Type::Ui).text_color(theme.text_dim).child("No plan yet"))
            .child(
                div()
                    .max_w(px(280.))
                    .text_center()
                    .typography(Type::Small)
                    .text_color(theme.text_faint)
                    .child("Switch to Plan mode (⇧Tab) — the living plan and supporting docs open here automatically."),
            )
            .tag("plan-pane")
            .into_any_element()
    }
}

impl PlanPane {
    fn render_live(
        &mut self,
        folder: PlanFolder,
        theme: &Theme,
        still: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let plan_id = folder.index.id.clone();
        let active_doc = folder
            .doc(&self.selected_doc)
            .or_else(|| folder.main_doc())
            .or_else(|| folder.docs.first())
            .cloned();
        let (doc_path, doc_markdown) = match &active_doc {
            Some(file) => (file.path.clone(), file.content.clone()),
            None => (MAIN_DOC.to_string(), String::new()),
        };

        let blocks = self.blocks_for(&plan_id, &doc_path, &doc_markdown);
        let meta = block_meta(&blocks);
        let starts_with_h1 = matches!(blocks.first(), Some(Block::Heading(1, _)));
        let (status_label, status_tone, status_text, prism_wash) = live_status_style(folder.index.status, theme);

        let all_comments = self.live.as_ref().map(|live| live.comments(&plan_id)).unwrap_or_default();
        let open_total = all_comments.iter().filter(|c| c.state != CommentState::Resolved).count();
        let resolved_total = all_comments.iter().filter(|c| c.state == CommentState::Resolved).count();
        let doc_comments: Vec<PlanComment> = all_comments
            .iter()
            .filter(|c| c.anchor.doc == doc_path && (self.show_resolved || c.state != CommentState::Resolved))
            .cloned()
            .collect();

        // Map comments onto block indices (or detached tray).
        let mut anchored: HashMap<usize, Vec<PlanComment>> = HashMap::new();
        let mut detached: Vec<PlanComment> = Vec::new();
        for comment in doc_comments {
            if comment.detached {
                detached.push(comment);
            } else if let Some(idx) = match_comment_block(&comment, &meta) {
                anchored.entry(idx).or_default().push(comment);
            } else {
                detached.push(comment);
            }
        }

        // Status pill
        let pill_bg = match folder.index.status {
            PlanStatus::Drafting | PlanStatus::AwaitingReview | PlanStatus::Approved | PlanStatus::Revising => {
                Hsla { a: 0.13, ..status_tone }
            }
            PlanStatus::Superseded | PlanStatus::Discarded => theme.hover,
        };
        let status_pill = div()
            .flex_none()
            .h(px(22.))
            .px(px(9.))
            .rounded_full()
            .bg(pill_bg)
            .flex()
            .items_center()
            .gap(px(6.))
            .child(match folder.index.status {
                PlanStatus::Approved => Icon::Check.view(px(11.), status_text).into_any_element(),
                PlanStatus::AwaitingReview => Icon::Brain.view(px(11.), status_text).into_any_element(),
                _ => div().size(px(6.)).rounded_full().bg(status_tone).into_any_element(),
            })
            .child(div().typography(Type::Small).text_color(status_text).child(status_label));

        // Live-update indicator ("Updated" badge shortly after an agent edit).
        let recently_updated = self.last_updated.is_some_and(|at| at.elapsed() < UPDATED_FLASH);
        let updated_badge = recently_updated.then(|| {
            div()
                .flex_none()
                .h(px(20.))
                .px(px(7.))
                .rounded_full()
                .bg(Hsla { a: 0.12, ..theme.ultra })
                .flex()
                .items_center()
                .gap(px(5.))
                .child(div().size(px(5.)).rounded_full().bg(theme.ultra))
                .child(div().typography(Type::Small).text_color(theme.ultra).child("Updated"))
                .tag("plan-pane-updated")
        });

        // Plan folder switcher pill when a chat has multiple named plan folders.
        let plan_switcher = (self.folders.len() > 1).then(|| {
            let pane = cx.entity();
            div()
                .id("plan-folder-switcher")
                .flex_none()
                .h(px(22.))
                .px(px(8.))
                .rounded_full()
                .border_1()
                .border_color(if self.plan_menu { theme.border_strong } else { theme.border })
                .flex()
                .items_center()
                .gap(px(5.))
                .cursor_pointer()
                .hover(|b| b.bg(theme.hover))
                .tooltip(tip("Switch between plan folders in this chat"))
                .on_click(move |_, _, cx| {
                    pane.update(cx, |pane, cx| {
                        pane.plan_menu = !pane.plan_menu;
                        pane.export_menu = false;
                        cx.notify();
                    })
                })
                .child(
                    div()
                        .max_w(px(140.))
                        .truncate()
                        .typography(Type::Small)
                        .text_color(theme.text_soft)
                        .child(folder.index.title.clone()),
                )
                .child(Icon::ChevronDown.view(px(10.), theme.text_dim))
                .tag("plan-folder-switcher")
        });

        // Comment mode / count toggle
        let pane_cm = cx.entity();
        let comment_button = div()
            .id("plan-pane-comment-toggle")
            .flex_none()
            .h(px(22.))
            .px(px(8.))
            .rounded_full()
            .flex()
            .items_center()
            .gap(px(5.))
            .cursor_pointer()
            .when(self.comment_mode, |b| {
                b.bg(Hsla { a: 0.14, ..theme.ultra })
                    .border_1()
                    .border_color(Hsla { a: 0.34, ..theme.ultra })
            })
            .when(!self.comment_mode, |b| b.hover(|b| b.bg(theme.hover)))
            .tooltip(tip(if self.comment_mode {
                "Hide always-visible comment buttons"
            } else {
                "Comment on sections (or hover any block)"
            }))
            .on_click(move |_, _, cx| {
                pane_cm.update(cx, |pane, cx| {
                    pane.comment_mode = !pane.comment_mode;
                    cx.notify();
                })
            })
            .child(Icon::Comment.view(px(12.), if self.comment_mode || open_total > 0 { theme.ultra } else { theme.text_dim }))
            .when(open_total > 0, |b| {
                b.child(div().typography(Type::Small).text_color(theme.ultra).child(open_total.to_string()))
            })
            .tag("plan-pane-comment-toggle");

        // Resolved comments visibility toggle when resolved comments exist.
        let resolved_toggle = (resolved_total > 0).then(|| {
            let pane_res = cx.entity();
            div()
                .id("plan-pane-resolved-toggle")
                .flex_none()
                .h(px(22.))
                .px(px(7.))
                .rounded_full()
                .flex()
                .items_center()
                .gap(px(4.))
                .cursor_pointer()
                .when(self.show_resolved, |b| b.bg(theme.hover))
                .hover(|b| b.bg(theme.hover))
                .tooltip(tip(if self.show_resolved { "Hide resolved comments" } else { "Show resolved comments" }))
                .on_click(move |_, _, cx| {
                    pane_res.update(cx, |pane, cx| {
                        pane.show_resolved = !pane.show_resolved;
                        cx.notify();
                    })
                })
                .child(Icon::Check.view(px(11.), theme.success))
                .child(div().typography(Type::Small).text_color(theme.text_dim).child(resolved_total.to_string()))
                .tag("plan-pane-resolved-toggle")
        });

        // Reveal plan folder in Finder
        let reveal_slug = plan_id.clone();
        let reveal_button = div()
            .id("plan-pane-reveal")
            .flex_none()
            .h(px(22.))
            .px(px(7.))
            .rounded_full()
            .flex()
            .items_center()
            .gap(px(4.))
            .cursor_pointer()
            .hover(|b| b.bg(theme.hover))
            .tooltip(tip("Open plan folder in Finder — external edits sync automatically"))
            .on_click(move |_, window, cx| window.dispatch_action(Box::new(RevealPlanFolder { plan: reveal_slug.clone() }), cx))
            .child(Icon::Folder.view(px(12.), theme.text_dim))
            .tag("plan-pane-reveal");

        let copy_button = CopyButton::new(
            format!("plan-pane-copy-{plan_id}-{doc_path}"),
            doc_markdown.clone(),
            "Copy",
            "plan-pane-copy",
        );

        let multi_doc = folder.docs.len() > 1;
        let export_control = if multi_doc {
            let pane_exp = cx.entity();
            div()
                .id("plan-pane-export")
                .flex_none()
                .h(px(22.))
                .px(px(8.))
                .rounded_full()
                .flex()
                .items_center()
                .gap(px(4.))
                .typography(Type::Small)
                .text_color(theme.text_dim)
                .cursor_pointer()
                .when(self.export_menu, |b| b.bg(theme.hover).text_color(theme.text))
                .hover(|b| b.bg(theme.hover).text_color(theme.text))
                .tooltip(tip("Save PLAN.md or export the full plan folder to the project"))
                .on_click(move |_, _, cx| {
                    pane_exp.update(cx, |pane, cx| {
                        pane.export_menu = !pane.export_menu;
                        pane.plan_menu = false;
                        cx.notify();
                    })
                })
                .child(Icon::Download.view(px(12.), theme.text_dim))
                .child("Export")
                .child(Icon::ChevronDown.view(px(10.), theme.text_dim))
                .tag("plan-pane-save")
                .into_any_element()
        } else {
            div()
                .id("plan-pane-save")
                .flex_none()
                .h(px(22.))
                .px(px(8.))
                .rounded_full()
                .flex()
                .items_center()
                .gap(px(5.))
                .typography(Type::Small)
                .text_color(theme.text_dim)
                .cursor_pointer()
                .hover(|button| button.bg(theme.hover).text_color(theme.text))
                .tooltip(tip("Write PLAN.md to the project folder"))
                .on_click(|_, window, cx| window.dispatch_action(Box::new(SavePlan), cx))
                .child(Icon::Download.view(px(12.), theme.text_dim))
                .child("Save PLAN.md")
                .tag("plan-pane-save")
                .into_any_element()
        };

        let top_row = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(14.))
            .py(px(9.))
            .when(prism_wash, |row| {
                row.bg(gpui::linear_gradient(
                    115.,
                    gpui::linear_color_stop(Hsla { a: 0.12, ..status_tone }, 0.),
                    gpui::linear_color_stop(Hsla { a: 0., ..status_tone }, 0.65),
                ))
            })
            .when(folder.index.status == PlanStatus::Approved, |row| {
                row.bg(gpui::linear_gradient(
                    115.,
                    gpui::linear_color_stop(Hsla { a: 0.08, ..theme.success }, 0.),
                    gpui::linear_color_stop(Hsla { a: 0., ..theme.success }, 0.55),
                ))
            })
            .child(status_pill)
            .children(updated_badge)
            .children(plan_switcher)
            .child(div().flex_1())
            .child(comment_button)
            .children(resolved_toggle)
            .child(reveal_button)
            .child(copy_button)
            .child(export_control);

        // Multi-document tab strip (shown whenever supporting docs exist).
        let doc_strip = multi_doc.then(|| {
            let mut strip = div()
                .id("plan-doc-tabs")
                .flex_none()
                .px(px(14.))
                .py(px(6.))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.));
            for (idx, file) in folder.docs.iter().enumerate() {
                let picked = file.path == doc_path;
                let is_main = file.path == MAIN_DOC;
                let open_here = all_comments
                    .iter()
                    .filter(|c| c.anchor.doc == file.path && c.state != CommentState::Resolved)
                    .count();
                let target_plan = plan_id.clone();
                let target_doc = file.path.clone();
                let pane = cx.entity();
                strip = strip.child(
                    div()
                        .id(("plan-doc-tab", idx))
                        .h(px(24.))
                        .px(px(9.))
                        .rounded_full()
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .border_1()
                        .border_color(if picked {
                            if is_main { Hsla { a: 0.36, ..theme.ultra } } else { theme.border_strong }
                        } else {
                            theme.border
                        })
                        .when(picked, |tab| {
                            tab.bg(if is_main { Hsla { a: 0.12, ..theme.ultra } } else { theme.hover })
                        })
                        .hover(|tab| tab.bg(theme.hover))
                        .tooltip(tip(file.path.clone()))
                        .on_click(move |_, _, cx| {
                            let p = target_plan.clone();
                            let d = target_doc.clone();
                            pane.update(cx, |pane, cx| pane.select_doc(&p, &d, cx));
                        })
                        .when(is_main, |tab| {
                            tab.child(Icon::Brain.view(px(11.), if picked { theme.ultra } else { theme.text_dim }))
                        })
                        .when(!is_main, |tab| {
                            tab.child(Icon::File.view(px(11.), if picked { theme.text } else { theme.text_dim }))
                        })
                        .child(
                            div()
                                .typography(Type::Small)
                                .text_color(if picked {
                                    if is_main { theme.ultra } else { theme.text }
                                } else {
                                    theme.text_soft
                                })
                                .child(doc_tab_label(&file.path)),
                        )
                        .when(open_here > 0, |tab| {
                            tab.child(
                                div()
                                    .min_w(px(15.))
                                    .h(px(15.))
                                    .px(px(4.))
                                    .rounded_full()
                                    .bg(Hsla { a: 0.16, ..theme.ultra })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .typography(Type::Small)
                                    .text_color(theme.ultra)
                                    .child(open_here.to_string()),
                            )
                        })
                        .tag("plan-doc-tab"),
                );
            }
            strip
        });

        // Optional inline dropdown bar for switching plan folders or exporting.
        let plan_dropdown = self.plan_menu.then(|| {
            let mut list = div()
                .px(px(14.))
                .py(px(8.))
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.raised)
                .flex()
                .flex_col()
                .gap(px(4.));
            for (idx, item) in self.folders.iter().rev().enumerate() {
                let picked = item.index.id == plan_id;
                let slug = item.index.id.clone();
                let (_, dot, _, _) = live_status_style(item.index.status, theme);
                let pane = cx.entity();
                list = list.child(
                    div()
                        .id(("plan-folder-item", idx))
                        .px(px(9.))
                        .py(px(5.))
                        .rounded(px(8.))
                        .cursor_pointer()
                        .when(picked, |r| r.bg(theme.hover))
                        .hover(|r| r.bg(theme.hover))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .on_click(move |_, _, cx| {
                            let s = slug.clone();
                            pane.update(cx, |pane, cx| pane.select_doc(&s, MAIN_DOC, cx));
                        })
                        .child(div().size(px(6.)).rounded_full().bg(dot))
                        .child(div().flex_1().min_w_0().truncate().typography(Type::Small).text_color(theme.text).child(item.index.title.clone()))
                        .child(
                            div()
                                .flex_none()
                                .typography(Type::Small)
                                .text_color(theme.text_dim)
                                .child(format!("{} · {} doc{}", item.index.status.label(), item.docs.len(), if item.docs.len() == 1 { "" } else { "s" })),
                        ),
                );
            }
            list
        });

        let export_dropdown = self.export_menu.then(|| {
            let export_slug = plan_id.clone();
            let pane_close = cx.entity();
            let pane_close2 = cx.entity();
            div()
                .px(px(14.))
                .py(px(8.))
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.raised)
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.))
                .child(
                    div()
                        .id("plan-export-main")
                        .h(px(26.))
                        .px(px(10.))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border)
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .cursor_pointer()
                        .hover(|b| b.bg(theme.hover))
                        .typography(Type::Small)
                        .text_color(theme.text_soft)
                        .on_click(move |_, window, cx| {
                            pane_close.update(cx, |p, cx| {
                                p.export_menu = false;
                                cx.notify();
                            });
                            window.dispatch_action(Box::new(SavePlan), cx);
                        })
                        .child(Icon::File.view(px(12.), theme.text_dim))
                        .child("Save PLAN.md only"),
                )
                .child(
                    div()
                        .id("plan-export-folder")
                        .h(px(26.))
                        .px(px(10.))
                        .rounded_full()
                        .bg(Hsla { a: 0.14, ..theme.ultra })
                        .border_1()
                        .border_color(Hsla { a: 0.32, ..theme.ultra })
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .cursor_pointer()
                        .hover(|b| b.bg(Hsla { a: 0.22, ..theme.ultra }))
                        .typography(Type::Small)
                        .text_color(theme.ultra)
                        .on_click(move |_, window, cx| {
                            pane_close2.update(cx, |p, cx| {
                                p.export_menu = false;
                                cx.notify();
                            });
                            window.dispatch_action(Box::new(ExportPlanFolder { plan: export_slug.clone() }), cx);
                        })
                        .child(Icon::Folder.view(px(12.), theme.ultra))
                        .child(format!("Export all {} docs to plans/{}/", folder.docs.len(), folder.index.id)),
                )
        });

        let notice = self.notice.clone().map(|text| {
            let pane = cx.entity();
            div()
                .px(px(14.))
                .py(px(6.))
                .border_t_1()
                .border_color(theme.border)
                .bg(Hsla { a: 0.45, ..theme.hover })
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().flex_1().min_w_0().truncate().typography(Type::Small).text_color(theme.text_soft).child(text))
                .child(
                    div()
                        .id("plan-pane-notice-dismiss")
                        .flex_none()
                        .size(px(18.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|btn| btn.bg(theme.hover))
                        .on_click(move |_, _, cx| pane.update(cx, |pane, cx| pane.set_notice(None, cx)))
                        .child(Icon::Close.view(px(10.), theme.text_dim)),
                )
        });

        let header = div()
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .child(top_row)
            .children(doc_strip)
            .children(plan_dropdown)
            .children(export_dropdown)
            .children(notice);

        // Link handler: `canvas:<id>` opens Canvas; http(s) opens browser; relative `.md` switches
        // tabs; local image paths and `img:<id>` links open the Lightbox.
        let link_pane = cx.entity().downgrade();
        let link_plan = plan_id.clone();
        let link_doc = doc_path.clone();
        let link_docs: Vec<String> = folder.docs.iter().map(|d| d.path.clone()).collect();
        let selection = Selection::of(cx);
        let handlers = Handlers {
            open_link: Rc::new(move |url, window, cx| {
                if let Some((canvas_id, artboards)) = parse_canvas_ref(&url) {
                    window.dispatch_action(Box::new(ShowCanvas { canvas: canvas_id, artboards }), cx);
                    return;
                }
                if url.starts_with("https://") || url.starts_with("http://") {
                    cx.open_url(&url);
                    return;
                }
                // Relative Markdown link to another document in the plan folder.
                let stripped = url.split('#').next().unwrap_or(&url).trim().strip_prefix("./").unwrap_or(url.trim());
                if let Some(matched) = link_docs.iter().find(|d| d.eq_ignore_ascii_case(stripped)).cloned()
                    && let Some(pane) = link_pane.upgrade()
                {
                    let p = link_plan.clone();
                    pane.update(cx, |pane, cx| pane.select_doc(&p, &matched, cx));
                    return;
                }
                // Plain Markdown link pointing to an image file or `img:<id>` opens the Lightbox.
                if let Some(pane) = link_pane.upgrade() {
                    let p = link_plan.clone();
                    let d = link_doc.clone();
                    pane.update(cx, |pane, cx| {
                        pane.open_image_link(&url, &p, &d, window, cx);
                    });
                }
            }),
            still,
            follows: self.follows.clone(),
            ..Handlers::inert()
        }
        .with_selection(selection.clone(), Scope::Plan)
        .for_item(1);

        self.ensure_active_images_resolved(cx);
        let reply_images = self.doc_reply_images(&plan_id, &doc_path, &blocks);
        let lightbox_set = Arc::new(transcript::lightbox_set(&reply_images));

        let prose = Prose::reply(theme);
        let prose_key = format!("plan-live-{plan_id}-{doc_path}");
        let measured_col = self.column_width.clone();
        let width_probe = canvas(
            move |bounds, _, _| {
                let avail = (f32::from(bounds.size.width) - 28.).max(MIN_PLAN_FIGURE_WIDTH);
                measured_col.set(avail);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .w_full()
        .h(px(1.));
        let mut column = div().relative().flex().flex_col().gap(px(prose.gap)).child(width_probe);

        // Detached comments banner at top of the document, if any.
        if !detached.is_empty() {
            let mut tray = div()
                .mb(px(6.))
                .p(px(10.))
                .rounded(px(12.))
                .bg(Hsla { a: 0.08, ..theme.ultra })
                .border_1()
                .border_color(Hsla { a: 0.25, ..theme.ultra })
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .typography(Type::Small)
                        .text_color(theme.ultra)
                        .child(Icon::Comment.view(px(11.), theme.ultra))
                        .child("Comments on edited sections"),
                );
            for comment in &detached {
                tray = tray.child(self.render_comment_card(&plan_id, comment, theme, cx));
            }
            column = column.child(tray);
        }

        // Render each block with hover comment trigger + inline comment cards / editor.
        for (idx, block) in blocks.iter().enumerate() {
            let block_key = format!("{prose_key}-b{idx}");
            let rendered = match block {
                Block::Pictures(pics) => self.render_plan_pictures(&plan_id, &doc_path, pics, &block_key, &lightbox_set, theme, cx),
                _ => transcript::block_view(block, &block_key, 0., &reply_images, &lightbox_set, prose, theme, &handlers),
            };
            let group_name = SharedString::from(format!("plan-block-{idx}"));
            let anchor_section = meta[idx].section.clone();
            let anchor_excerpt = meta[idx].excerpt.clone();
            let trigger_plan = plan_id.clone();
            let trigger_doc = doc_path.clone();
            let pane_add = cx.entity();
            let show_always = self.comment_mode;

            let trigger = div()
                .id(("plan-block-comment", idx))
                .flex_none()
                .size(px(22.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .bg(theme.surface)
                .border_1()
                .border_color(theme.border)
                .hover(|btn| btn.border_color(Hsla { a: 0.45, ..theme.ultra }).bg(Hsla { a: 0.12, ..theme.ultra }))
                .tooltip(tip("Comment on this section"))
                .when(!show_always, |btn| btn.invisible().group_hover(group_name.clone(), |btn| btn.visible()))
                .on_click(move |_, window, cx| {
                    let anchor = CommentAnchor {
                        doc: trigger_doc.clone(),
                        section: anchor_section.clone(),
                        block_index: idx,
                        excerpt: anchor_excerpt.clone(),
                    };
                    let p = trigger_plan.clone();
                    pane_add.update(cx, |pane, cx| pane.open_comment_editor(p, anchor, None, "", window, cx));
                })
                .child(Icon::Comment.view(px(11.), theme.ultra))
                .tag("plan-block-comment");

            let block_row = div()
                .group(group_name)
                .flex()
                .items_start()
                .gap(px(6.))
                .child(div().flex_1().min_w_0().child(rendered))
                .child(trigger);

            let mut wrapper = div().flex().flex_col().gap(px(6.)).child(block_row);

            if let Some(list) = anchored.get(&idx) {
                for comment in list {
                    wrapper = wrapper.child(div().mr(px(28.)).child(self.render_comment_card(&plan_id, comment, theme, cx)));
                }
            }
            if let Some(editor) = &self.editing
                && editor.plan == plan_id
                && editor.anchor.doc == doc_path
                && editor.anchor.block_index == idx
            {
                wrapper = wrapper.child(div().mr(px(28.)).child(self.render_comment_editor(editor, theme, cx)));
            }
            column = column.child(wrapper);
        }

        let document = div()
            .w_full()
            .max_w(px(READING_MAX_WIDTH))
            .mx_auto()
            .pl(px(20.))
            .pr(px(8.))
            .pt(px(18.))
            .pb(px(40.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .when(!starts_with_h1, |col| {
                let title_text = if doc_path == MAIN_DOC { folder.index.title.clone() } else { doc_tab_label(&doc_path) };
                col.child(
                    div()
                        .typography(Type::ReplyTitle)
                        .text_color(theme.text)
                        .child(handlers.selectable_plain(title_text, Join::Paragraph, theme)),
                )
            })
            .child(column);

        let body = SelectScope::new(Scope::Plan, selection, document);

        div()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id("plan-pane-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(body)
                    .tag("plan-pane-body"),
            )
            .tag("plan-pane")
    }

    fn render_comment_card(
        &self,
        plan_id: &str,
        comment: &PlanComment,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_draft = comment.state == CommentState::Draft;
        let is_resolved = comment.state == CommentState::Resolved;
        let (bg, border, pill_label, pill_colour) = match comment.state {
            CommentState::Draft => (Hsla { a: 0.08, ..theme.ultra }, Hsla { a: 0.34, ..theme.ultra }, "Draft", theme.ultra),
            CommentState::Sent => (theme.surface, theme.border_strong, "Waiting on agent", theme.text_dim),
            CommentState::Resolved => (Hsla { a: 0.06, ..theme.success }, Hsla { a: 0.28, ..theme.success }, "Resolved", theme.success),
        };
        let pane_edit = cx.entity();
        let pane_del = cx.entity();
        let plan_for_edit = plan_id.to_string();
        let plan_for_del = plan_id.to_string();
        let id_for_edit = comment.id.clone();
        let id_for_del = comment.id.clone();
        let anchor_for_edit = comment.anchor.clone();
        let body_for_edit = comment.body.clone();

        div()
            .ml(px(4.))
            .mr(px(28.))
            .px(px(12.))
            .py(px(9.))
            .rounded(px(11.))
            .bg(bg)
            .border_1()
            .border_color(border)
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(if is_resolved {
                        Icon::Check.view(px(11.), theme.success).into_any_element()
                    } else {
                        Icon::Comment.view(px(11.), pill_colour).into_any_element()
                    })
                    .child(div().typography(Type::Small).text_color(pill_colour).child(pill_label))
                    .child(div().typography(Type::Small).text_color(theme.text_faint).child(comment.id.clone()))
                    .child(div().flex_1())
                    .when(is_draft, |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!("plan-comment-edit-{}", comment.id)))
                                .px(px(6.))
                                .h(px(20.))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .cursor_pointer()
                                .hover(|b| b.bg(theme.hover))
                                .typography(Type::Small)
                                .text_color(theme.text_dim)
                                .on_click(move |_, window, cx| {
                                    pane_edit.update(cx, |pane, cx| {
                                        pane.open_comment_editor(
                                            plan_for_edit.clone(),
                                            anchor_for_edit.clone(),
                                            Some(id_for_edit.clone()),
                                            &body_for_edit,
                                            window,
                                            cx,
                                        )
                                    });
                                })
                                .child("Edit"),
                        )
                    })
                    .when(!is_resolved, |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!("plan-comment-delete-{}", comment.id)))
                                .size(px(20.))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|b| b.bg(theme.hover))
                                .tooltip(tip("Delete comment"))
                                .on_click(move |_, _, cx| {
                                    pane_del.update(cx, |pane, cx| pane.delete_comment(&plan_for_del, &id_for_del, cx));
                                })
                                .child(Icon::Close.view(px(10.), theme.text_dim)),
                        )
                    }),
            )
            .child(
                div()
                    .typography(Type::Step)
                    .text_color(if is_resolved { theme.text_dim } else { theme.text })
                    .child(comment.body.clone()),
            )
            .when_some(comment.reply.clone(), |card, reply| {
                card.child(
                    div()
                        .pt(px(4.))
                        .border_t_1()
                        .border_color(theme.border)
                        .typography(Type::Small)
                        .text_color(theme.text_soft)
                        .child(format!("Agent: {reply}")),
                )
            })
            .tag("plan-comment-card")
            .into_any_element()
    }

    fn render_comment_editor(&self, editor: &InlineEditor, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let pane_cancel = cx.entity();
        let pane_save = cx.entity();
        let save_label = if editor.comment_id.is_some() { "Save" } else { "Comment" };
        div()
            .id("plan-comment-editor")
            .ml(px(4.))
            .mr(px(28.))
            .p(px(11.))
            .rounded(px(12.))
            .bg(theme.raised)
            .border_1()
            .border_color(Hsla { a: 0.45, ..theme.ultra })
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(div().typography(Type::Ui).text_color(theme.text).child(editor.field.clone()))
            .when_some(editor.error.clone(), |col, err| {
                col.child(div().typography(Type::Small).text_color(theme.danger).child(err))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .typography(Type::Small)
                            .text_color(theme.text_faint)
                            .child("Goes with your next message · ⌘↩ to save"),
                    )
                    .child(
                        div()
                            .id("plan-comment-cancel")
                            .cursor_pointer()
                            .on_click(move |_, _, cx| pane_cancel.update(cx, |pane, cx| pane.cancel_comment(cx)))
                            .child(Button::new("plan-comment-cancel-btn", "Cancel", ButtonKind::Secondary)),
                    )
                    .child(
                        div()
                            .id("plan-comment-save")
                            .cursor_pointer()
                            .on_click(move |_, _, cx| pane_save.update(cx, |pane, cx| pane.save_comment(cx)))
                            .child(Button::new("plan-comment-save-btn", save_label, ButtonKind::Ultra)),
                    ),
            )
            .tag("plan-comment-editor")
            .into_any_element()
    }

    /// Fallback rendering for legacy v3.x chats whose plans live only in session state.
    fn render_legacy(&mut self, doc: PlanDoc, theme: &Theme, still: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let blocks = self.blocks_for("legacy", &format!("v{}", doc.version), &doc.markdown);
        let starts_with_h1 = matches!(blocks.first(), Some(Block::Heading(1, _)));
        let (status_label, status_tone, status_text, prism_wash) = legacy_status_style(doc.status, theme);

        let pill_bg = match doc.status {
            ProposalStatus::AwaitingReview | ProposalStatus::Approved | ProposalStatus::Revising => {
                Hsla { a: 0.13, ..status_tone }
            }
            ProposalStatus::Revised | ProposalStatus::Discarded => theme.hover,
        };
        let status_pill = div()
            .flex_none()
            .h(px(22.))
            .px(px(9.))
            .rounded_full()
            .bg(pill_bg)
            .flex()
            .items_center()
            .gap(px(6.))
            .child(match doc.status {
                ProposalStatus::Approved => Icon::Check.view(px(11.), status_text).into_any_element(),
                ProposalStatus::AwaitingReview => Icon::Brain.view(px(11.), status_text).into_any_element(),
                _ => div().size(px(6.)).rounded_full().bg(status_tone).into_any_element(),
            })
            .child(div().typography(Type::Small).text_color(status_text).child(status_label));

        let version_badge = (self.legacy.len() > 1).then(|| {
            div()
                .flex_none()
                .typography(Type::Small)
                .text_color(theme.text_faint)
                .child(format!("v{} of {}", doc.version, self.legacy.len()))
        });

        let copy_button = CopyButton::new(
            format!("plan-pane-copy-{}", doc.version),
            doc.markdown.clone(),
            "Copy",
            "plan-pane-copy",
        );

        let save_id = doc.id;
        let save_button = div()
            .id("plan-pane-save")
            .flex_none()
            .h(px(22.))
            .px(px(8.))
            .rounded_full()
            .flex()
            .items_center()
            .gap(px(5.))
            .typography(Type::Small)
            .text_color(theme.text_dim)
            .cursor_pointer()
            .hover(|button| button.bg(theme.hover).text_color(theme.text))
            .tooltip(tip("Write this plan to PLAN.md in the project folder"))
            .on_click(move |_, window, cx| window.dispatch_action(Box::new(SavePlanDoc { id: save_id }), cx))
            .child(Icon::Download.view(px(12.), theme.text_dim))
            .child("Save PLAN.md")
            .tag("plan-pane-save");

        let top_row = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(16.))
            .py(px(10.))
            .when(prism_wash, |row| {
                row.bg(gpui::linear_gradient(
                    115.,
                    gpui::linear_color_stop(Hsla { a: 0.11, ..status_tone }, 0.),
                    gpui::linear_color_stop(Hsla { a: 0., ..status_tone }, 0.65),
                ))
            })
            .child(status_pill)
            .children(version_badge)
            .child(div().flex_1())
            .child(copy_button)
            .child(save_button);

        let revisions = (self.legacy.len() > 1).then(|| {
            let mut strip = div()
                .id("plan-revisions")
                .flex_none()
                .max_h(px(REVISION_STRIP_MAX))
                .overflow_y_scroll()
                .px(px(14.))
                .py(px(7.))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .flex_wrap()
                .gap(px(6.));
            for plan in &self.legacy {
                let picked = plan.id == doc.id;
                let (word, dot, _, _) = legacy_status_style(plan.status, theme);
                let id = plan.id;
                let pane = cx.entity();
                strip = strip.child(
                    div()
                        .id(("plan-revision", plan.version))
                        .h(px(24.))
                        .px(px(9.))
                        .rounded_full()
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .border_1()
                        .border_color(if picked { theme.border_strong } else { theme.border })
                        .when(picked, |pill| pill.bg(theme.hover))
                        .hover(|pill| pill.bg(theme.hover))
                        .tooltip(tip(format!("v{} · {} — {}", plan.version, word, plan.title)))
                        .on_click(move |_, _, cx| pane.update(cx, |pane, cx| pane.select(id, cx)))
                        .child(div().flex_none().size(px(6.)).rounded_full().bg(dot))
                        .child(
                            div()
                                .flex_none()
                                .typography(Type::Small)
                                .text_color(if picked { theme.text } else { theme.text_soft })
                                .child(format!("v{}", plan.version)),
                        )
                        .child(div().flex_none().typography(Type::Small).text_color(theme.text_dim).child(word))
                        .tag("plan-revision-pill"),
                );
            }
            strip
        });

        let notice = self.notice.clone().map(|text| {
            let pane = cx.entity();
            div()
                .px(px(16.))
                .py(px(6.))
                .border_t_1()
                .border_color(theme.border)
                .bg(Hsla { a: 0.45, ..theme.hover })
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().flex_1().min_w_0().truncate().typography(Type::Small).text_color(theme.text_soft).child(text))
                .child(
                    div()
                        .id("plan-pane-notice-dismiss")
                        .flex_none()
                        .size(px(18.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|btn| btn.bg(theme.hover))
                        .on_click(move |_, _, cx| pane.update(cx, |pane, cx| pane.set_notice(None, cx)))
                        .child(Icon::Close.view(px(10.), theme.text_dim)),
                )
        });

        let header = div()
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .child(top_row)
            .children(revisions)
            .children(notice);

        let legacy_doc_key = format!("v{}", doc.version);
        self.ensure_active_images_resolved(cx);
        let reply_images = self.doc_reply_images("legacy", &legacy_doc_key, &blocks);

        let link_pane = cx.entity().downgrade();
        let link_doc = legacy_doc_key.clone();
        let selection = Selection::of(cx);
        let handlers = Handlers {
            open_link: Rc::new(move |url, window, cx| {
                if let Some((canvas_id, artboards)) = parse_canvas_ref(&url) {
                    window.dispatch_action(Box::new(ShowCanvas { canvas: canvas_id, artboards }), cx);
                    return;
                }
                if url.starts_with("https://") || url.starts_with("http://") {
                    cx.open_url(&url);
                    return;
                }
                if let Some(pane) = link_pane.upgrade() {
                    let d = link_doc.clone();
                    pane.update(cx, |pane, cx| {
                        pane.open_image_link(&url, "legacy", &d, window, cx);
                    });
                }
            }),
            still,
            follows: self.follows.clone(),
            ..Handlers::inert()
        }
        .with_selection(selection.clone(), Scope::Plan)
        .for_item(doc.version);

        let prose_key = format!("plan-doc-v{}", doc.version);
        let document = div()
            .w_full()
            .max_w(px(READING_MAX_WIDTH))
            .mx_auto()
            .px(px(24.))
            .pt(px(20.))
            .pb(px(40.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .when(!starts_with_h1, |col| {
                col.child(
                    div()
                        .typography(Type::ReplyTitle)
                        .text_color(theme.text)
                        .child(handlers.selectable_plain(doc.title.clone(), Join::Paragraph, theme)),
                )
            })
            .child(transcript::prose_column(&prose_key, &blocks, &reply_images, 0., Prose::reply(theme), theme, &handlers));

        let body = SelectScope::new(Scope::Plan, selection, document);

        div()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id("plan-pane-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(body)
                    .tag("plan-pane-body"),
            )
            .tag("plan-pane")
    }

    /// Renders a top-level `Block::Pictures` inside a live plan document: a responsive framed
    /// figure with caption, source chip, Reveal / Canvas actions, and click-to-zoom Lightbox for
    /// a single picture, or a thumbnail strip for multiple adjacent pictures.
    #[allow(clippy::too_many_arguments)]
    fn render_plan_pictures(
        &self,
        plan_id: &str,
        doc_path: &str,
        pics: &[PictureRef],
        block_key: &str,
        lightbox_set: &Arc<Vec<Picture>>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if pics.len() == 1 {
            let pic = &pics[0];
            let cache_key = (plan_id.to_string(), doc_path.to_string(), pic.reference.clone());
            return match self.resolved_images.get(&cache_key) {
                Some(PlanImageState::Ready { picture, local_path, canvas_target, source_label, .. }) => {
                    let index = lightbox_set.iter().position(|p| p.key == picture.key).unwrap_or(0);
                    let decoded = pictures::full(picture, cx).or_else(|| pictures::thumb(picture, cx));
                    let aspect = decoded
                        .as_ref()
                        .map(|d| {
                            let sz = d.size(0);
                            sz.width.0 as f32 / sz.height.0.max(1) as f32
                        })
                        .or_else(|| picture.dimensions.map(|(w, h)| w as f32 / h.max(1) as f32))
                        .unwrap_or(1.6);
                    let max_w = self.column_width.get().clamp(MIN_PLAN_FIGURE_WIDTH, MAX_PLAN_FIGURE_WIDTH);
                    let mut width = (MAX_PLAN_FIGURE_HEIGHT * aspect).clamp(MIN_PLAN_FIGURE_WIDTH, max_w);
                    let mut height = width / aspect;
                    if height > MAX_PLAN_FIGURE_HEIGHT {
                        height = MAX_PLAN_FIGURE_HEIGHT;
                        width = (height * aspect).clamp(MIN_PLAN_FIGURE_WIDTH, max_w);
                    }
                    let tip_label = if !pic.alt.trim().is_empty() {
                        format!("{} — click to zoom", pic.alt.trim())
                    } else {
                        format!("{source_label} — click to zoom")
                    };
                    let accent = theme.accent_line;
                    let all_pics = lightbox_set.clone();
                    let mut frame = div()
                        .id(SharedString::from(format!("{block_key}-plan-figure")))
                        .flex_none()
                        .w(px(width))
                        .max_w_full()
                        .h(px(height))
                        .rounded(px(12.))
                        .overflow_hidden()
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.raised)
                        .cursor_pointer()
                        .hover(move |f| f.border_color(accent))
                        .tooltip(tip(tip_label))
                        .on_click(move |_, window, cx| {
                            window.dispatch_action(Box::new(OpenPicture { pictures: all_pics.clone(), index }), cx);
                        });
                    if let Some(decoded) = decoded {
                        frame = frame.child(img(decoded).size_full().rounded(px(12.)).object_fit(ObjectFit::Contain));
                    }

                    let caption_text = pic
                        .caption
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            let alt = pic.alt.trim();
                            (!alt.is_empty()).then_some(alt)
                        })
                        .map(str::to_string);

                    let reveal_btn = local_path.clone().map(|path| {
                        div()
                            .id(SharedString::from(format!("{block_key}-reveal")))
                            .flex_none()
                            .h(px(20.))
                            .px(px(7.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .cursor_pointer()
                            .typography(Type::Small)
                            .text_color(theme.text_dim)
                            .hover(|btn| btn.bg(theme.hover).text_color(theme.text))
                            .tooltip(tip("Reveal image in Finder"))
                            .on_click(move |_, _, _| crate::memory_page::reveal(&path))
                            .child(Icon::Folder.view(px(11.), theme.text_dim))
                            .child("Reveal")
                    });

                    let canvas_btn = canvas_target.clone().map(|(canvas_id, artboards)| {
                        div()
                            .id(SharedString::from(format!("{block_key}-canvas")))
                            .flex_none()
                            .h(px(20.))
                            .px(px(7.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .cursor_pointer()
                            .typography(Type::Small)
                            .text_color(theme.text_dim)
                            .hover(|btn| btn.bg(theme.hover).text_color(theme.text))
                            .tooltip(tip("Open in Canvas pane"))
                            .on_click(move |_, window, cx| {
                                window.dispatch_action(Box::new(ShowCanvas { canvas: canvas_id.clone(), artboards: artboards.clone() }), cx);
                            })
                            .child(Icon::Board.view(px(11.), theme.text_dim))
                            .child("Canvas")
                    });

                    let meta_row = div()
                        .w(px(width))
                        .max_w_full()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .typography(Type::Small)
                                .text_color(theme.text_faint)
                                .child(source_label.clone()),
                        )
                        .children(reveal_btn)
                        .children(canvas_btn);

                    div()
                        .max_w_full()
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(px(5.))
                        .child(frame)
                        .when_some(caption_text, |col, caption| {
                            col.child(
                                div()
                                    .w(px(width))
                                    .max_w_full()
                                    .typography(Type::Small)
                                    .text_color(theme.text_soft)
                                    .child(caption),
                            )
                        })
                        .child(meta_row)
                        .tag("plan-figure")
                        .into_any_element()
                }
                Some(PlanImageState::Unavailable { reason, .. }) => unavailable_figure(reason.clone(), theme),
                None => div()
                    .w(px(260.))
                    .max_w_full()
                    .h(px(150.))
                    .rounded(px(12.))
                    .bg(theme.raised)
                    .border_1()
                    .border_color(theme.border)
                    .into_any_element(),
            };
        }

        // Multiple adjacent images: thumbnail strip + quiet fallback rows for any missing ones.
        let mut ready_pics: Vec<Picture> = Vec::new();
        let mut missing: Vec<SharedString> = Vec::new();
        for pic in pics {
            let cache_key = (plan_id.to_string(), doc_path.to_string(), pic.reference.clone());
            match self.resolved_images.get(&cache_key) {
                Some(PlanImageState::Ready { picture, .. }) => ready_pics.push(picture.clone()),
                Some(PlanImageState::Unavailable { reason, .. }) => missing.push(reason.clone()),
                None => {}
            }
        }
        let mut col = div().max_w_full().flex().flex_col().gap(px(6.));
        if !ready_pics.is_empty() {
            col = col.child(pictures::Strip {
                pictures: ready_pics,
                key: format!("{block_key}-plan-strip").into(),
                align_end: false,
            });
        }
        for reason in missing {
            col = col.child(unavailable_figure(reason, theme));
        }
        col.tag("plan-figure-strip").into_any_element()
    }
}

fn unavailable_figure(reason: SharedString, theme: &Theme) -> AnyElement {
    div()
        .max_w_full()
        .px(px(11.))
        .py(px(8.))
        .rounded(px(10.))
        .bg(theme.raised)
        .border_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .gap(px(7.))
        .child(Icon::Alert.view(px(12.), theme.text_dim))
        .child(div().flex_1().min_w_0().typography(Type::Small).text_color(theme.text_dim).child(reason))
        .tag("plan-figure-missing")
        .into_any_element()
}

// ── Image resolution & security checks (background thread only) ───────────────────────────────

/// Spaces macOS screenshot names and editors write that models often retype as plain ASCII spaces.
const UNICODE_SPACES: [char; 15] = [
    '\u{00A0}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}',
    '\u{2009}', '\u{200A}', '\u{202F}', '\u{205F}', '\u{3000}',
];

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64);
    Some((modified, meta.len()))
}

fn parse_canvas_ref(raw: &str) -> Option<(String, Vec<String>)> {
    let rest = raw.trim().strip_prefix("canvas:")?.trim();
    let rest = rest.split('#').next().unwrap_or(rest).trim();
    if rest.is_empty() {
        return None;
    }
    if let Some((canvas_id, artboard)) = rest.split_once('/') {
        let canvas_id = canvas_id.trim();
        let artboard = artboard.trim();
        if canvas_id.is_empty() {
            return None;
        }
        let artboards = if artboard.is_empty() { Vec::new() } else { vec![artboard.to_string()] };
        Some((canvas_id.to_string(), artboards))
    } else {
        Some((rest.to_string(), Vec::new()))
    }
}

fn looks_like_image_link(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.starts_with("img:") {
        return true;
    }
    let stripped = trimmed.split(['#', '?']).next().unwrap_or(trimmed).to_ascii_lowercase();
    matches!(
        Path::new(&stripped).extension().and_then(|e| e.to_str()),
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tif" | "tiff")
    )
}

fn local_path_spellings(raw: &str) -> Vec<String> {
    let written = raw.trim();
    let mut bases = Vec::new();
    if let Some(rest) = written.strip_prefix("file://") {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        if rest.starts_with('/') {
            if let Some(decoded) = pictures::percent_decode(rest) {
                bases.push(decoded);
            }
            bases.push(rest.to_string());
        }
    } else {
        bases.push(written.to_string());
        if let Some(decoded) = pictures::percent_decode(written)
            && decoded != written
        {
            bases.push(decoded);
        }
    }
    let mut out = Vec::new();
    let mut add = |spelling: String| {
        if !spelling.is_empty() && !out.contains(&spelling) {
            out.push(spelling);
        }
    };
    for base in bases {
        add(base.clone());
        let plain: String = base.chars().map(|ch| if UNICODE_SPACES.contains(&ch) { ' ' } else { ch }).collect();
        let screenshot = plain.replace(" AM.", "\u{202F}AM.").replace(" PM.", "\u{202F}PM.");
        let curly = plain.replace('\'', "\u{2019}");
        let both = screenshot.replace('\'', "\u{2019}");
        for variant in [plain, screenshot, curly, both] {
            add(variant);
        }
    }
    out
}

fn expand_home(spelling: &str) -> Option<PathBuf> {
    let rest = spelling.strip_prefix('~').filter(|r| r.is_empty() || r.starts_with('/'))?;
    let home = std::env::var_os("HOME")?;
    Some(Path::new(&home).join(rest.trim_start_matches('/')))
}

/// Refuses paths inside WackCode's own application data folders (`com.wackcode.desktop` and
/// `com.wackcode.desktop.dev`) except inside this chat's own allowed folders (its active plan
/// folder, its saved images folder, or its workspace/scratchpad `cwd`).
fn is_blocked_app_data_path(canonical: &Path, allowed_roots: &[PathBuf]) -> bool {
    let Some(home) = std::env::var_os("HOME") else {
        return false;
    };
    let app_support = Path::new(&home).join("Library/Application Support");
    let protected = [
        app_support.join("com.wackcode.desktop"),
        app_support.join("com.wackcode.desktop.dev"),
    ];
    let in_protected = protected.iter().any(|root| {
        let root_real = root.canonicalize().unwrap_or_else(|_| root.clone());
        canonical.starts_with(&root_real)
    });
    if !in_protected {
        return false;
    }
    !allowed_roots.iter().any(|root| {
        root.canonicalize().is_ok_and(|root_real| canonical.starts_with(&root_real))
    })
}

fn short_source_label(raw: &str, canonical: &Path, cwd: Option<&Path>, plan_dir: Option<&Path>) -> String {
    if let Some(dir) = plan_dir
        && let Ok(dir_real) = dir.canonicalize()
        && let Ok(rel) = canonical.strip_prefix(&dir_real)
    {
        return rel.display().to_string();
    }
    if let Some(folder) = cwd
        && let Ok(folder_real) = folder.canonicalize()
        && let Ok(rel) = canonical.strip_prefix(&folder_real)
    {
        return rel.display().to_string();
    }
    if let Some(home) = std::env::var_os("HOME")
        && let Ok(home_real) = Path::new(&home).canonicalize()
        && let Ok(rel) = canonical.strip_prefix(&home_real)
    {
        return format!("~/{}", rel.display());
    }
    raw.trim().to_string()
}

fn resolve_plan_image(
    reference: &str,
    alt: &str,
    plan_dir: Option<&Path>,
    doc_path: &str,
    ctx: &PlanImageContext,
) -> PlanImageState {
    let raw = reference.trim();
    if raw.is_empty() {
        return PlanImageState::Unavailable { reason: "Empty image reference.".into(), retry_on_poll: false };
    }
    if raw.starts_with("http://") || raw.starts_with("https://") || raw.starts_with("data:") {
        return PlanImageState::Unavailable {
            reason: format!("Remote or inline-data images aren't loaded: {raw}").into(),
            retry_on_poll: false,
        };
    }

    // 1. Chat-stored picture reference (`img:<hex>`).
    if let Some(id_prefix) = raw.strip_prefix("img:") {
        if let Some(mut found) = ctx.chat_pictures.iter().rev().find(|p| p.answers_to(raw)).cloned() {
            if found.original.is_none()
                && let Some(id) = found.id.clone()
                && let Some(store) = &ctx.images
                && let Ok(path) = store.find(&id)
            {
                if found.dimensions.is_none() {
                    found.dimensions = wack_core::images::dimensions_of(&path);
                }
                found.original = Some(path);
            }
            return PlanImageState::Ready {
                picture: found,
                local_path: None,
                canvas_target: None,
                stamp: None,
                source_label: raw.to_string().into(),
            };
        }
        if let Some(store) = &ctx.images
            && let Ok(path) = store.find(raw)
        {
            let dims = wack_core::images::dimensions_of(&path);
            let label = if alt.trim().is_empty() { Some(raw) } else { Some(alt.trim()) };
            return PlanImageState::Ready {
                picture: Picture::of_file(id_prefix.trim(), &path, dims, label),
                local_path: None,
                canvas_target: None,
                stamp: None,
                source_label: raw.to_string().into(),
            };
        }
        return PlanImageState::Unavailable {
            reason: format!("Picture {raw} isn't in this chat.").into(),
            retry_on_poll: false,
        };
    }

    // 2. Canvas artboard preview (`canvas:<id>` or `canvas:<id>/<artboard>`).
    if let Some((canvas_id, wanted_boards)) = parse_canvas_ref(raw) {
        let Some(canvases) = &ctx.canvases else {
            return PlanImageState::Unavailable {
                reason: format!("Canvas \"{canvas_id}\" isn't available here.").into(),
                retry_on_poll: false,
            };
        };
        let Some(canvas) = canvases.get(&canvas_id) else {
            return PlanImageState::Unavailable {
                reason: format!("Canvas \"{canvas_id}\" wasn't found in this chat.").into(),
                retry_on_poll: true,
            };
        };
        let artboard = if let Some(wanted) = wanted_boards.first() {
            canvas.artboards.iter().find(|a| &a.id == wanted)
        } else {
            canvas.artboards.first()
        };
        let Some(artboard) = artboard else {
            return PlanImageState::Unavailable {
                reason: format!("Canvas \"{canvas_id}\" has no matching artboard.").into(),
                retry_on_poll: true,
            };
        };
        let rendered = canvases
            .picture(&canvas_id, &artboard.id)
            .map(|(path, _)| path)
            .or_else(|| canvases.thumbnail(&canvas_id, &artboard.id));
        let Some(path) = rendered else {
            return PlanImageState::Unavailable {
                reason: format!("Canvas \"{canvas_id}\" hasn't rendered yet.").into(),
                retry_on_poll: true,
            };
        };
        let Some(stamp) = file_stamp(&path) else {
            return PlanImageState::Unavailable {
                reason: format!("Canvas \"{canvas_id}\" render could not be read.").into(),
                retry_on_poll: true,
            };
        };
        let dims = wack_core::images::dimensions_of(&path);
        let label = if alt.trim().is_empty() { format!("{} · {}", canvas.title, artboard.name) } else { alt.trim().to_string() };
        return PlanImageState::Ready {
            picture: Picture::of_local_file(&path, stamp, dims, Some(&label)),
            local_path: None,
            canvas_target: Some((canvas_id.clone(), vec![artboard.id.clone()])),
            stamp: Some(stamp),
            source_label: format!("canvas:{canvas_id}").into(),
        };
    }

    // 3. Local file path (relative to plan folder, relative to project `cwd`, or absolute/`~`/`file://`).
    let mut allowed_app_roots: Vec<PathBuf> = Vec::new();
    if let Some(dir) = plan_dir {
        allowed_app_roots.push(dir.to_path_buf());
    }
    if let Some(folder) = &ctx.folder {
        allowed_app_roots.push(folder.clone());
    }
    if let Some(img_dir) = ctx.images.as_ref().and_then(|store| store.folder()) {
        allowed_app_roots.push(img_dir.to_path_buf());
    }

    let doc_subdir = Path::new(doc_path).parent().filter(|p| !p.as_os_str().is_empty());
    let plan_root_real = plan_dir.and_then(|d| d.canonicalize().ok());
    let cwd_real = ctx.folder.as_ref().and_then(|f| f.canonicalize().ok());

    let mut found_path: Option<PathBuf> = None;
    let mut blocked_reason: Option<String> = None;

    'search: for spelling in local_path_spellings(raw) {
        let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
        if let Some(home_path) = expand_home(&spelling) {
            candidates.push((home_path, false));
        } else if Path::new(&spelling).is_absolute() {
            candidates.push((PathBuf::from(&spelling), false));
        } else {
            // Relative: (a) active doc's directory inside the plan folder (strictly confined to plan_dir).
            if let Some(dir) = plan_dir {
                let base = match doc_subdir {
                    Some(sub) => dir.join(sub),
                    None => dir.to_path_buf(),
                };
                candidates.push((base.join(&spelling), true));
            }
            // (b) Chat working directory (`cwd`).
            if let Some(folder) = &ctx.folder {
                candidates.push((folder.join(&spelling), false));
            }
        }

        for (candidate, must_stay_in_plan_dir) in candidates {
            let Ok(canonical) = candidate.canonicalize() else {
                continue;
            };
            if must_stay_in_plan_dir {
                let inside_plan = plan_root_real.as_ref().is_some_and(|root| canonical.starts_with(root));
                if !inside_plan {
                    continue;
                }
            }
            if ctx.confine_to_cwd {
                let inside_cwd = cwd_real.as_ref().is_some_and(|root| canonical.starts_with(root));
                let inside_plan = plan_root_real.as_ref().is_some_and(|root| canonical.starts_with(root));
                if !inside_cwd && !inside_plan {
                    blocked_reason = Some(format!("Image path is outside this workspace: {raw}"));
                    continue;
                }
            }
            if is_blocked_app_data_path(&canonical, &allowed_app_roots) {
                blocked_reason = Some(format!("Image path cannot be loaded: {raw}"));
                continue;
            }
            found_path = Some(canonical);
            break 'search;
        }
    }

    let Some(canonical) = found_path else {
        // Fallback: if the reference matches a picture already read in the chat by filename/label.
        if let Some(mut matched) = ctx.chat_pictures.iter().rev().find(|p| p.answers_to(raw)).cloned() {
            if matched.original.is_none()
                && let Some(id) = matched.id.clone()
                && let Some(store) = &ctx.images
                && let Ok(path) = store.find(&id)
            {
                if matched.dimensions.is_none() {
                    matched.dimensions = wack_core::images::dimensions_of(&path);
                }
                matched.original = Some(path);
            }
            return PlanImageState::Ready {
                picture: matched,
                local_path: None,
                canvas_target: None,
                stamp: None,
                source_label: raw.to_string().into(),
            };
        }
        if let Some(reason) = blocked_reason {
            return PlanImageState::Unavailable { reason: reason.into(), retry_on_poll: false };
        }
        return PlanImageState::Unavailable {
            reason: format!("Image not found: {raw}").into(),
            retry_on_poll: true,
        };
    };

    let Ok(meta) = std::fs::metadata(&canonical) else {
        return PlanImageState::Unavailable {
            reason: format!("Image could not be read: {raw}").into(),
            retry_on_poll: true,
        };
    };
    if !meta.is_file() {
        return PlanImageState::Unavailable {
            reason: format!("Image path is not a file: {raw}").into(),
            retry_on_poll: false,
        };
    }
    if meta.len() > MAX_PLAN_IMAGE_BYTES {
        return PlanImageState::Unavailable {
            reason: format!("Image is too large to preview (> 20 MB): {raw}").into(),
            retry_on_poll: false,
        };
    }
    let Some(dims) = wack_core::images::dimensions_of(&canonical) else {
        return PlanImageState::Unavailable {
            reason: format!("Could not display image {raw} (supported: PNG, JPEG, WebP, GIF, BMP, TIFF).").into(),
            retry_on_poll: true,
        };
    };
    let stamp = file_stamp(&canonical).unwrap_or((0, meta.len()));
    let source_label = short_source_label(raw, &canonical, ctx.folder.as_deref(), plan_dir);
    let label = if alt.trim().is_empty() { source_label.clone() } else { alt.trim().to_string() };
    PlanImageState::Ready {
        picture: Picture::of_local_file(&canonical, stamp, Some(dims), Some(&label)),
        local_path: Some(canonical),
        canvas_target: None,
        stamp: Some(stamp),
        source_label: source_label.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_tiny_png(path: &Path, width: u32, height: u32) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba([40, 120, 220, 255]));
        img.save_with_format(path, image::ImageFormat::Png).unwrap();
    }

    #[test]
    fn resolves_project_relative_spaced_and_file_url_images() {
        let project = tempfile::tempdir().unwrap();
        let hud = project.path().join("mockups/hud.png");
        let spaced = project.path().join("docs/UI Mockups/inventory.png");
        write_tiny_png(&hud, 320, 180);
        write_tiny_png(&spaced, 200, 120);

        let ctx = PlanImageContext { folder: Some(project.path().to_path_buf()), ..Default::default() };

        let state = resolve_plan_image("mockups/hud.png", "HUD mockup", None, MAIN_DOC, &ctx);
        match state {
            PlanImageState::Ready { picture, local_path, source_label, .. } => {
                assert_eq!(picture.dimensions, Some((320, 180)));
                assert_eq!(local_path, Some(hud.canonicalize().unwrap()));
                assert_eq!(source_label.as_ref(), "mockups/hud.png");
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        // Percent-encoded relative path
        let state = resolve_plan_image("docs/UI%20Mockups/inventory.png", "", None, MAIN_DOC, &ctx);
        assert!(matches!(state, PlanImageState::Ready { picture, .. } if picture.dimensions == Some((200, 120))));

        // file:// URL with spaces
        let file_url = format!("file://{}", spaced.display().to_string().replace(' ', "%20"));
        let state = resolve_plan_image(&file_url, "Inventory", None, MAIN_DOC, &ctx);
        assert!(matches!(state, PlanImageState::Ready { picture, .. } if picture.dimensions == Some((200, 120))));
    }

    #[test]
    fn resolves_plan_folder_relative_image_and_blocks_plan_dir_escape() {
        let root = tempfile::tempdir().unwrap();
        let plan_dir = root.path().join("my-plan");
        let sibling_secret = root.path().join("other-plan/secret.png");
        let sketch = plan_dir.join("sketch.png");
        write_tiny_png(&sketch, 160, 90);
        write_tiny_png(&sibling_secret, 100, 100);

        let project = tempfile::tempdir().unwrap();
        let ctx = PlanImageContext { folder: Some(project.path().to_path_buf()), ..Default::default() };

        let ok = resolve_plan_image("./sketch.png", "Sketch", Some(&plan_dir), MAIN_DOC, &ctx);
        assert!(matches!(ok, PlanImageState::Ready { picture, .. } if picture.dimensions == Some((160, 90))));

        // Trying to traverse out of `plan_dir` via relative `../other-plan/secret.png` does not
        // resolve inside `plan_dir` (and does not exist relative to `project`).
        let escaped = resolve_plan_image("../other-plan/secret.png", "", Some(&plan_dir), MAIN_DOC, &ctx);
        assert!(matches!(escaped, PlanImageState::Unavailable { .. }));
    }

    #[test]
    fn resolves_absolute_external_path_unless_confined_and_rejects_invalid_or_missing_files() {
        let project = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let render = external.path().join("godot_viewport.png");
        let text_file = project.path().join("notes.txt");
        write_tiny_png(&render, 640, 360);
        std::fs::write(&text_file, "not an image").unwrap();

        let open_ctx = PlanImageContext { folder: Some(project.path().to_path_buf()), confine_to_cwd: false, ..Default::default() };
        let ok = resolve_plan_image(&render.display().to_string(), "Godot", None, MAIN_DOC, &open_ctx);
        assert!(matches!(ok, PlanImageState::Ready { picture, .. } if picture.dimensions == Some((640, 360))));

        let confined_ctx = PlanImageContext { confine_to_cwd: true, ..open_ctx.clone() };
        let blocked = resolve_plan_image(&render.display().to_string(), "Godot", None, MAIN_DOC, &confined_ctx);
        assert!(matches!(blocked, PlanImageState::Unavailable { retry_on_poll: false, .. }));

        let bad_fmt = resolve_plan_image("notes.txt", "", None, MAIN_DOC, &open_ctx);
        assert!(matches!(bad_fmt, PlanImageState::Unavailable { reason, .. } if reason.contains("PNG, JPEG")));

        let missing = resolve_plan_image("mockups/does-not-exist.png", "", None, MAIN_DOC, &open_ctx);
        assert!(matches!(missing, PlanImageState::Unavailable { retry_on_poll: true, reason } if reason.contains("Image not found")));

        let web = resolve_plan_image("https://example.com/a.png", "", None, MAIN_DOC, &open_ctx);
        assert!(matches!(web, PlanImageState::Unavailable { retry_on_poll: false, .. }));
    }

    #[test]
    fn resolves_img_references_from_chat_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = wack_core::images::Images::at(dir.path().join("images"));
        let mut png_bytes = Vec::new();
        image::RgbaImage::from_pixel(64, 48, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        let id = store.save(&png_bytes, "image/png").unwrap();
        let reference = wack_core::images::reference(&id);

        let ctx = PlanImageContext { images: Some(store), ..Default::default() };
        let state = resolve_plan_image(&reference, "Captured viewport", None, MAIN_DOC, &ctx);
        match state {
            PlanImageState::Ready { picture, local_path, .. } => {
                assert_eq!(picture.dimensions, Some((64, 48)));
                assert!(local_path.is_none());
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    #[test]
    fn blocks_wackcode_app_data_outside_chats_own_folders() {
        let Some(home) = std::env::var_os("HOME") else { return };
        let fake_installed = Path::new(&home).join("Library/Application Support/com.wackcode.desktop/v3/sessions/other/images/x.png");
        let own_plan = Path::new(&home).join("Library/Application Support/com.wackcode.desktop.dev/v3/plans/chat-1/hud");
        assert!(is_blocked_app_data_path(&fake_installed, &[own_plan]));
    }

    #[test]
    fn block_excerpt_describes_image_blocks_for_inline_comments() {
        let with_alt = Block::Pictures(vec![PictureRef {
            reference: "mockups/hud.png".into(),
            alt: "Main HUD mockup".into(),
            caption: None,
        }]);
        assert_eq!(block_excerpt(&with_alt), "[Image: Main HUD mockup (mockups/hud.png)]");

        let without_alt = Block::Pictures(vec![PictureRef {
            reference: "mockups/hud.png".into(),
            alt: String::new(),
            caption: None,
        }]);
        assert_eq!(block_excerpt(&without_alt), "[Image: mockups/hud.png]");
    }
}
