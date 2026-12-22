//! The Plan pane: a live, multi-document workspace in the right dock for reading, commenting on,
//! and following along with a chat's living plan (`PLAN.md` + supporting Markdown docs).
//!
//! - **Live multi-doc workspace:** backed by a chat's [`Plans`] store (`v3/plans/<chat>/<slug>/`),
//!   with a graceful fallback to legacy session-state [`PlanDoc`] snapshots for older chats.
//! - **Document tabs & links:** `PLAN.md` always comes first, followed by supporting docs
//!   (`research.md`, `limitations.md`, `decisions.md`, …). Clicking a relative `.md` link inside
//!   the brief switches tabs directly; clicking `canvas:<id>` opens the Canvas pane.
//! - **Inline block comments:** hovering any Markdown block (or toggling Comment mode) reveals a
//!   comment button that opens a compact inline editor right beneath that block. Drafts persist in
//!   `comments.json` and feed into the composer's "N comments on the plan" chip; resolved comments
//!   show the agent's optional reply and can be toggled on/off.
//! - **External-edit sync:** a lightweight background poll (while open) plus window-activation
//!   sync detects edits made after clicking Reveal in Finder and reloads seamlessly.
//! - **Refined prism jazz:** lit prism header gradient while Drafting / Revising / Awaiting review,
//!   live-update indicator when the brief changes, and `Icon::Brain` as Plan's signature mark.

use std::{
    collections::HashMap,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, AppContext, Context, Entity, FocusHandle, Focusable, Hsla, ScrollHandle, SharedString, Subscription, Task, Window, div,
    prelude::*, px,
};
use wack_core::plan::{CommentAnchor, CommentState, MAIN_DOC, PlanComment, PlanFolder, PlanStatus, Plans};

use crate::{
    actions::{ExportPlanFolder, RevealPlanFolder, SavePlan, SavePlanDoc, ShowCanvas},
    button::{Button, Kind as ButtonKind},
    conversation::{PlanDoc, PlanDocId, ProposalStatus},
    copy::CopyButton,
    icon::Icon,
    markdown::{self, Block},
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
/// How often an open Plan pane checks the active plan folder for external disk edits.
const EXTERNAL_POLL: Duration = Duration::from_millis(1500);
/// How long the subtle "Updated" live-edit badge stays lit after an agent update.
const UPDATED_FLASH: Duration = Duration::from_secs(6);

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
        cx: &mut Context<Self>,
    ) -> Self {
        let folders = live.as_ref().map(Plans::list).unwrap_or_default();
        let selected_plan = folders.last().map(|f| f.index.id.clone());
        let poll = live.clone().map(|plans| {
            cx.spawn(async move |pane, cx| {
                loop {
                    cx.background_executor().timer(EXTERNAL_POLL).await;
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
            })
        });
        Self {
            live,
            folders,
            selected_plan,
            selected_doc: MAIN_DOC.to_string(),
            legacy,
            selected,
            parsed: HashMap::new(),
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
        }
    }

    /// A pane populated with fixed legacy plans, for gallery scenes.
    pub fn fixture(plans: Vec<PlanDoc>, selected: Option<PlanDocId>, cx: &mut Context<Self>) -> Self {
        Self::new(None, plans, selected, cx)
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
        let folders = plans.list();
        let picked = selected_plan.or_else(|| folders.last().map(|f| f.index.id.clone()));
        Self {
            live: Some(plans),
            folders,
            selected_plan: picked,
            selected_doc: selected_doc.unwrap_or_else(|| MAIN_DOC.to_string()),
            legacy: Vec::new(),
            selected: None,
            parsed: HashMap::new(),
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
        cx.notify();
    }

    /// Selects a specific legacy plan revision, scrolling back to the top if switching documents.
    pub fn select(&mut self, id: PlanDocId, cx: &mut Context<Self>) {
        if self.picked_legacy_id() != Some(id) {
            self.selected = Some(id);
            self.notice = None;
            self.scroll.set_offset(gpui::point(px(0.), px(0.)));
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
        Block::Pictures(pics) => pics.first().map(|p| p.alt.clone()).unwrap_or_default(),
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

        // Link handler: relative `.md` links switch tabs; `canvas:<id>` opens Canvas; http(s) opens browser.
        let link_pane = cx.entity().downgrade();
        let link_plan = plan_id.clone();
        let link_docs: Vec<String> = folder.docs.iter().map(|d| d.path.clone()).collect();
        let selection = Selection::of(cx);
        let handlers = Handlers {
            open_link: Rc::new(move |url, window, cx| {
                if let Some(canvas_id) = url.strip_prefix("canvas:") {
                    let id = canvas_id.trim();
                    if !id.is_empty() {
                        window.dispatch_action(Box::new(ShowCanvas { canvas: id.to_string(), artboards: Vec::new() }), cx);
                    }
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
                }
            }),
            still,
            follows: self.follows.clone(),
            ..Handlers::inert()
        }
        .with_selection(selection.clone(), Scope::Plan)
        .for_item(1);

        let prose = Prose::reply(theme);
        let empty_set: Arc<Vec<crate::pictures::Picture>> = Arc::default();
        let prose_key = format!("plan-live-{plan_id}-{doc_path}");
        let mut column = div().flex().flex_col().gap(px(prose.gap));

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
            let rendered = transcript::block_view(block, &block_key, 0., &[], &empty_set, prose, theme, &handlers);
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

        let selection = Selection::of(cx);
        let handlers = Handlers {
            open_link: Rc::new(|url, _, cx| {
                if url.starts_with("https://") || url.starts_with("http://") {
                    cx.open_url(&url);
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
            .child(transcript::prose_column(&prose_key, &blocks, &[], 0., Prose::reply(theme), theme, &handlers));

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
}
