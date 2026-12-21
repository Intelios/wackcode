//! The Cargo Cleaner pane: scans saved directories for Rust projects with `target/` folders,
//! shows reclaimable disk space grouped by root folder, and runs `cargo clean` (with a direct
//! removal fallback) on selected projects.
//!
//! State lives in one shared [`CargoCleanerState`] entity owned by `AppState` (not per chat),
//! so closing the pane, switching tabs, or moving from New Chat into a started chat never loses
//! scan results, selections, or an in-progress clean. Every [`CargoCleanerPane`] view observes
//! that shared state and renders from theme tokens alone.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use futures::{StreamExt, channel::mpsc};
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Hsla, ScrollHandle, SharedString, Subscription, Task, Window, div,
    prelude::*, px,
};
use wack_core::{
    cargo_cleaner::{
        self, CargoProject, CleanerEvent, ScanReport, format_count, format_mtime, pretty_path,
    },
    diagnostics::format_bytes,
};

use crate::{
    actions::{
        CargoCleanerAddFolder, CargoCleanerAddWorkspaceProjects, CargoCleanerClearFolders, CargoCleanerRemoveFolder,
        CargoCleanerRescan, CargoCleanerRevealTarget, CargoCleanerStop,
    },
    button::{Button, Kind},
    icon::Icon,
    tags::Tag,
    theme::Theme,
    tooltip::tip,
    typography::{Type, Typography},
};

/// Maximum activity log lines retained in memory.
const MAX_LOG_LINES: usize = 500;
/// Height of the expanded monospace activity log drawer.
const LOG_HEIGHT: f32 = 132.;
/// Max height of the saved-folders chip tray before scrolling.
const FOLDERS_MAX_HEIGHT: f32 = 96.;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Scanning { progress: SharedString },
    Cleaning { progress: SharedString },
}

impl Phase {
    pub fn busy(&self) -> bool {
        !matches!(self, Phase::Idle)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckState {
    Checked,
    Partial,
    Unchecked,
}

/// Shared app-wide model for Cargo Cleaner: saved folders, last scan report, selection, live
/// background scan/clean task, and activity log.
pub struct CargoCleanerState {
    pub folders: Vec<PathBuf>,
    pub workspace_projects: Vec<PathBuf>,
    pub report: Option<ScanReport>,
    pub selected: HashSet<PathBuf>,
    pub collapsed: HashSet<PathBuf>,
    pub phase: Phase,
    pub confirming_clean: bool,
    pub log: Vec<String>,
    pub log_open: bool,
    pub has_scanned: bool,
    cancel: Option<Arc<AtomicBool>>,
    _task: Option<Task<()>>,
}

impl CargoCleanerState {
    pub fn new(folders: Vec<PathBuf>, workspace_projects: Vec<PathBuf>) -> Self {
        Self {
            folders,
            workspace_projects,
            report: None,
            selected: HashSet::new(),
            collapsed: HashSet::new(),
            phase: Phase::Idle,
            confirming_clean: false,
            log: Vec::new(),
            log_open: false,
            has_scanned: false,
            cancel: None,
            _task: None,
        }
    }

    /// Pre-populated state for headless gallery scenes (never runs disk I/O).
    #[allow(clippy::too_many_arguments)]
    pub fn fixture(
        folders: Vec<PathBuf>,
        workspace_projects: Vec<PathBuf>,
        report: Option<ScanReport>,
        selected: HashSet<PathBuf>,
        phase: Phase,
        confirming_clean: bool,
        log: Vec<String>,
        log_open: bool,
    ) -> Self {
        Self {
            folders,
            workspace_projects,
            report,
            selected,
            collapsed: HashSet::new(),
            phase,
            confirming_clean,
            log,
            log_open,
            has_scanned: true,
            cancel: None,
            _task: None,
        }
    }

    pub fn busy(&self) -> bool {
        self.phase.busy()
    }

    /// Mirrors persisted folders and current WackCode projects into the live state.
    pub fn sync_config(&mut self, folders: Vec<PathBuf>, workspace_projects: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.folders = folders;
        self.workspace_projects = workspace_projects;
        if self.folders.is_empty() && !self.busy() {
            self.report = None;
            self.selected.clear();
            self.confirming_clean = false;
        }
        cx.notify();
    }

    /// WackCode project paths not already in `self.folders`.
    pub fn unadded_workspace_projects(&self) -> Vec<PathBuf> {
        self.workspace_projects
            .iter()
            .filter(|path| !self.folders.iter().any(|existing| existing == *path))
            .cloned()
            .collect()
    }

    /// Triggers an initial scan automatically the first time a pane opens with saved folders.
    pub fn ensure_initial_scan(&mut self, cx: &mut Context<Self>) {
        if !self.has_scanned && !self.busy() && !self.folders.is_empty() {
            self.log_line("Looking for Rust projects with build artifacts…");
            self.start_scan(cx);
        }
    }

    pub fn log_line(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
        if self.log.len() > MAX_LOG_LINES {
            let excess = self.log.len() - MAX_LOG_LINES;
            self.log.drain(0..excess);
        }
    }

    pub fn clear_log(&mut self, cx: &mut Context<Self>) {
        self.log.clear();
        cx.notify();
    }

    pub fn toggle_log(&mut self, cx: &mut Context<Self>) {
        self.log_open = !self.log_open;
        cx.notify();
    }

    /// Starts a fresh parallel scan of `self.folders` off the UI thread.
    pub fn start_scan(&mut self, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.confirming_clean = false;
        self.selected.clear();
        self.has_scanned = true;
        if self.folders.is_empty() {
            self.report = None;
            cx.notify();
            return;
        }

        let folders = self.folders.clone();
        let noun = if folders.len() == 1 { "folder" } else { "folders" };
        self.phase = Phase::Scanning { progress: format!("Scanning {} {noun}…", folders.len()).into() };
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());

        let (tx, mut rx) = mpsc::unbounded::<CleanerEvent>();
        let scan_task = cx.background_spawn(async move {
            cargo_cleaner::scan_folders(&folders, &cancel, &move |event| {
                let _ = tx.unbounded_send(event);
            })
        });

        self._task = Some(cx.spawn(async move |state, cx| {
            while let Some(event) = rx.next().await {
                let keep = state.update(cx, |state, cx| {
                    match event {
                        CleanerEvent::Progress(text) => {
                            state.phase = Phase::Scanning { progress: text.into() };
                        }
                        CleanerEvent::Log(line) => {
                            state.log_line(line);
                        }
                    }
                    cx.notify();
                });
                if keep.is_err() {
                    return;
                }
            }
            let report = scan_task.await;
            let _ = state.update(cx, |state, cx| {
                state.phase = Phase::Idle;
                state.cancel = None;
                state._task = None;
                if report.cancelled {
                    state.log_line("Scan stopped.");
                    cx.notify();
                    return;
                }
                state.selected.clear();
                for group in &report.groups {
                    for project in &group.projects {
                        state.selected.insert(project.target.clone());
                    }
                }
                if !report.warnings.is_empty() {
                    state.log_open = true;
                }
                state.report = Some(report);
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Requests cancellation of the currently running scan or clean task.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
            match &mut self.phase {
                Phase::Scanning { progress } => *progress = "Stopping scan…".into(),
                Phase::Cleaning { progress } => *progress = "Stopping clean…".into(),
                Phase::Idle => {}
            }
            cx.notify();
        }
    }

    pub fn toggle_project(&mut self, target: &Path, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        if !self.selected.remove(target) {
            self.selected.insert(target.to_path_buf());
        }
        self.confirming_clean = false;
        cx.notify();
    }

    pub fn toggle_group(&mut self, folder: &Path, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let targets: Vec<PathBuf> = self
            .report
            .as_ref()
            .and_then(|report| report.groups.iter().find(|group| group.folder == folder))
            .map(|group| group.projects.iter().map(|project| project.target.clone()).collect())
            .unwrap_or_default();
        if targets.is_empty() {
            return;
        }
        let all_selected = targets.iter().all(|target| self.selected.contains(target));
        if all_selected {
            for target in targets {
                self.selected.remove(&target);
            }
        } else {
            for target in targets {
                self.selected.insert(target);
            }
        }
        self.confirming_clean = false;
        cx.notify();
    }

    pub fn select_all(&mut self, all: bool, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.selected.clear();
        if all && let Some(report) = &self.report {
            for group in &report.groups {
                for project in &group.projects {
                    self.selected.insert(project.target.clone());
                }
            }
        }
        self.confirming_clean = false;
        cx.notify();
    }

    pub fn toggle_group_collapsed(&mut self, folder: &Path, cx: &mut Context<Self>) {
        if !self.collapsed.remove(folder) {
            self.collapsed.insert(folder.to_path_buf());
        }
        cx.notify();
    }

    pub fn selected_projects(&self) -> Vec<CargoProject> {
        let Some(report) = &self.report else {
            return Vec::new();
        };
        report
            .groups
            .iter()
            .flat_map(|group| group.projects.iter())
            .filter(|project| self.selected.contains(&project.target))
            .cloned()
            .collect()
    }

    pub fn selected_summary(&self) -> (usize, usize, u64) {
        let chosen = self.selected_projects();
        let count = chosen.len();
        let folders: HashSet<&Path> = chosen.iter().map(|p| p.root.as_path()).collect();
        let bytes: u64 = chosen.iter().map(|p| p.size).sum();
        (count, folders.len(), bytes)
    }

    pub fn ask_clean(&mut self, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        if self.selected_projects().is_empty() {
            self.log_line("Nothing selected — tick the projects you want to clean.");
            self.log_open = true;
            cx.notify();
            return;
        }
        self.confirming_clean = true;
        cx.notify();
    }

    pub fn cancel_clean(&mut self, cx: &mut Context<Self>) {
        self.confirming_clean = false;
        cx.notify();
    }

    pub fn confirm_clean(&mut self, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let chosen = self.selected_projects();
        if chosen.is_empty() {
            self.confirming_clean = false;
            cx.notify();
            return;
        }

        let total_bytes: u64 = chosen.iter().map(|p| p.size).sum();
        let total = chosen.len();
        let noun = if total == 1 { "project" } else { "projects" };
        self.confirming_clean = false;
        self.log_open = true;
        self.log_line(format!("Cleaning {total} {noun}, ~{}…", format_bytes(total_bytes)));
        self.phase = Phase::Cleaning { progress: format!("Cleaning 1/{total}…").into() };

        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        let (tx, mut rx) = mpsc::unbounded::<CleanerEvent>();
        let clean_task = cx.background_spawn(async move {
            cargo_cleaner::clean_projects(&chosen, &cancel, &move |event| {
                let _ = tx.unbounded_send(event);
            })
        });

        self._task = Some(cx.spawn(async move |state, cx| {
            while let Some(event) = rx.next().await {
                let keep = state.update(cx, |state, cx| {
                    match event {
                        CleanerEvent::Progress(text) => {
                            state.phase = Phase::Cleaning { progress: text.into() };
                        }
                        CleanerEvent::Log(line) => {
                            state.log_line(line);
                        }
                    }
                    cx.notify();
                });
                if keep.is_err() {
                    return;
                }
            }
            let summary = clean_task.await;
            let _ = state.update(cx, |state, cx| {
                state.phase = Phase::Idle;
                state.cancel = None;
                state._task = None;
                if !summary.cancelled {
                    state.start_scan(cx);
                } else {
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    /// Small tab badge: total reclaimable size once scanned, or `"…"` while busy.
    pub fn badge(&self) -> Option<SharedString> {
        if self.busy() {
            return Some("…".into());
        }
        let total = self.report.as_ref().map(|r| r.total_size).unwrap_or(0);
        (total > 0).then(|| format_bytes(total).into())
    }
}

/// The Cargo Cleaner side panel view: observes the shared [`CargoCleanerState`].
pub struct CargoCleanerPane {
    state: Entity<CargoCleanerState>,
    results_scroll: ScrollHandle,
    log_scroll: ScrollHandle,
    pub focus: FocusHandle,
    _watch: Subscription,
}

impl CargoCleanerPane {
    pub fn new(state: Entity<CargoCleanerState>, cx: &mut Context<Self>) -> Self {
        let watch = cx.observe(&state, |_, _, cx| cx.notify());
        state.update(cx, |state, cx| state.ensure_initial_scan(cx));
        Self {
            state,
            results_scroll: ScrollHandle::new(),
            log_scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _watch: watch,
        }
    }

    /// Standalone pane populated with fixed state, for headless gallery scenes.
    pub fn fixture(state: CargoCleanerState, cx: &mut Context<Self>) -> Self {
        let entity = cx.new(|_| state);
        let watch = cx.observe(&entity, |_, _, cx| cx.notify());
        Self {
            state: entity,
            results_scroll: ScrollHandle::new(),
            log_scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _watch: watch,
        }
    }

    pub fn badge(&self, cx: &App) -> Option<SharedString> {
        self.state.read(cx).badge()
    }
}

fn checkbox(state: CheckState, disabled: bool, theme: &Theme) -> impl IntoElement {
    div()
        .flex_none()
        .size(px(15.))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .when(disabled, |box_el| box_el.opacity(0.45))
        .map(|box_el| match state {
            CheckState::Checked => box_el.bg(theme.accent_fill()).child(Icon::Check.view(px(10.), theme.on_accent)),
            CheckState::Partial => box_el.bg(theme.accent_fill()).child(Icon::Minus.view(px(10.), theme.on_accent)),
            CheckState::Unchecked => box_el.border_1().border_color(theme.border_strong).bg(theme.surface),
        })
}

fn mini_pill(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    icon: Option<Icon>,
    enabled: bool,
    tooltip_text: Option<&'static str>,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let label: SharedString = label.into();
    div()
        .id(id.into())
        .flex_none()
        .h(px(24.))
        .px(px(9.))
        .rounded_full()
        .flex()
        .items_center()
        .gap(px(5.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .when(enabled, |btn| btn.cursor_pointer().hover(|btn| btn.bg(theme.hover).border_color(theme.border_strong)))
        .when(!enabled, |btn| btn.opacity(0.45))
        .when_some(tooltip_text, |btn, text| btn.tooltip(tip(text)))
        .when_some(icon, |btn, icon| btn.child(icon.view(px(12.), theme.text_dim)))
        .child(div().typography(Type::Small).text_color(theme.text_soft).child(label))
}

impl Render for CargoCleanerPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let state_entity = self.state.clone();
        let state = self.state.read(cx);
        let busy = state.busy();
        let has_folders = !state.folders.is_empty();
        let unadded_projects = state.unadded_workspace_projects();
        let (sel_count, sel_folders, sel_bytes) = state.selected_summary();

        let status_line: SharedString = match &state.phase {
            Phase::Scanning { progress } | Phase::Cleaning { progress } => progress.clone(),
            Phase::Idle if !has_folders => "No folders saved yet".into(),
            Phase::Idle => match &state.report {
                Some(report) if report.total_projects > 0 => {
                    let groups_with_hits = report.groups.iter().filter(|g| !g.projects.is_empty()).count();
                    let p_noun = if report.total_projects == 1 { "project" } else { "projects" };
                    let f_noun = if groups_with_hits == 1 { "folder" } else { "folders" };
                    format!(
                        "{} {p_noun} in {groups_with_hits} {f_noun} · {} reclaimable",
                        report.total_projects,
                        format_bytes(report.total_size)
                    )
                    .into()
                }
                Some(_) => "All clean — no target/ directories found".into(),
                None => "Ready to scan".into(),
            },
        };

        // 1. Top status & rescan/stop bar.
        let top_action: AnyElement = if busy {
            mini_pill("cargo-cleaner-stop", "Stop", Some(Icon::Stop), true, Some("Stop current operation"), &theme)
                .on_click(|_, window, cx| window.dispatch_action(Box::new(CargoCleanerStop), cx))
                .tag("cargo-cleaner-stop")
                .into_any_element()
        } else {
            mini_pill("cargo-cleaner-rescan", "Rescan", Some(Icon::Reload), has_folders, Some("Rescan saved folders"), &theme)
                .when(has_folders, |btn| {
                    btn.on_click(|_, window, cx| window.dispatch_action(Box::new(CargoCleanerRescan), cx))
                })
                .tag("cargo-cleaner-rescan")
                .into_any_element()
        };

        let status_bar = div()
            .flex_none()
            .px(px(14.))
            .py(px(9.))
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .gap(px(8.))
            .when(busy, |bar| {
                bar.child(div().flex_none().size(px(6.)).rounded_full().bg(theme.accent_text))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .typography(Type::Small)
                    .text_color(if busy { theme.text_soft } else { theme.text_dim })
                    .child(status_line),
            )
            .child(top_action);

        // 2. Saved folders header + chip tray (shown when folders exist; empty state takes over when none).
        let folders_section = has_folders.then(|| {
            let folder_errors: HashSet<&Path> = state
                .report
                .as_ref()
                .map(|r| r.groups.iter().filter(|g| g.error.is_some()).map(|g| g.folder.as_path()).collect())
                .unwrap_or_default();

            let chips = state.folders.iter().enumerate().map(|(index, folder)| {
                let short = pretty_path(folder);
                let full: SharedString = folder.to_string_lossy().into_owned().into();
                let errored = folder_errors.contains(folder.as_path());
                let remove_path = folder.clone();
                div()
                    .id(("cargo-folder-chip", index))
                    .max_w_full()
                    .h(px(24.))
                    .pl(px(8.))
                    .pr(px(4.))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .bg(theme.surface)
                    .border_1()
                    .border_color(if errored { theme.danger } else { theme.border })
                    .tooltip(tip(full))
                    .child(Icon::Folder.view(px(11.), if errored { theme.danger } else { theme.text_faint }))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .typography(Type::Small)
                            .text_color(if errored { theme.danger } else { theme.text_soft })
                            .child(short),
                    )
                    .child(
                        div()
                            .id(("cargo-folder-remove", index))
                            .flex_none()
                            .size(px(16.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(!busy, |x| {
                                x.cursor_pointer()
                                    .hover(|x| x.bg(theme.hover))
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        window.dispatch_action(Box::new(CargoCleanerRemoveFolder { path: remove_path.clone() }), cx);
                                    })
                            })
                            .when(busy, |x| x.opacity(0.35))
                            .child(Icon::Close.view(px(10.), theme.text_dim)),
                    )
            });

            div()
                .flex_none()
                .px(px(14.))
                .py(px(10.))
                .border_b_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(div().typography(Type::Label).text_color(theme.text_dim).child("Folders"))
                        .child(
                            div()
                                .typography(Type::Small)
                                .text_color(theme.text_faint)
                                .child(state.folders.len().to_string()),
                        )
                        .child(div().flex_1())
                        .when(!unadded_projects.is_empty(), |row| {
                            row.child(
                                mini_pill(
                                    "cargo-cleaner-add-projects",
                                    "Add projects",
                                    Some(Icon::Plus),
                                    !busy,
                                    Some("Add your WackCode project folders"),
                                    &theme,
                                )
                                .when(!busy, |btn| {
                                    btn.on_click(|_, window, cx| {
                                        window.dispatch_action(Box::new(CargoCleanerAddWorkspaceProjects), cx);
                                    })
                                })
                                .tag("cargo-cleaner-add-projects"),
                            )
                        })
                        .child(
                            mini_pill(
                                "cargo-cleaner-add-folder",
                                "Add folder…",
                                Some(Icon::Folder),
                                !busy,
                                Some("Choose one or more folders to scan"),
                                &theme,
                            )
                            .when(!busy, |btn| {
                                btn.on_click(|_, window, cx| window.dispatch_action(Box::new(CargoCleanerAddFolder), cx))
                            })
                            .tag("cargo-cleaner-add-folder"),
                        )
                        .child(
                            div()
                                .id("cargo-cleaner-clear-folders")
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(6.))
                                .typography(Type::Small)
                                .text_color(theme.text_faint)
                                .when(!busy, |btn| {
                                    btn.cursor_pointer()
                                        .hover(|btn| btn.bg(theme.hover).text_color(theme.text_soft))
                                        .on_click(|_, window, cx| {
                                            window.dispatch_action(Box::new(CargoCleanerClearFolders), cx);
                                        })
                                })
                                .when(busy, |btn| btn.opacity(0.4))
                                .child("Clear")
                                .tag("cargo-cleaner-clear-folders"),
                        ),
                )
                .child(
                    div()
                        .id("cargo-cleaner-folders-scroll")
                        .max_h(px(FOLDERS_MAX_HEIGHT))
                        .overflow_y_scroll()
                        .flex()
                        .flex_wrap()
                        .gap(px(5.))
                        .children(chips),
                )
        });

        // 3. Main body: onboarding empty state, scanning state, all-clean state, or grouped results.
        let body: AnyElement = if !has_folders {
            div()
                .flex_1()
                .min_h_0()
                .px(px(24.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .child(Icon::Cargo.view(px(22.), theme.text_faint))
                .child(div().typography(Type::UiStrong).text_color(theme.text_soft).child("No folders configured"))
                .child(
                    div()
                        .max_w(px(300.))
                        .text_center()
                        .typography(Type::Small)
                        .text_color(theme.text_dim)
                        .child("Add folders to scan for Rust Cargo.toml projects with target/ directories. Saved folders are remembered across launches."),
                )
                .child(
                    div()
                        .pt(px(8.))
                        .flex()
                        .flex_wrap()
                        .justify_center()
                        .gap(px(8.))
                        .child(
                            Button::new("cargo-empty-add-folder", "Add folder…", Kind::Primary)
                                .action(CargoCleanerAddFolder)
                                .tag("cargo-cleaner-add-folder"),
                        )
                        .when(!unadded_projects.is_empty(), |row| {
                            row.child(
                                Button::new("cargo-empty-add-projects", "Add WackCode projects", Kind::Secondary)
                                    .action(CargoCleanerAddWorkspaceProjects)
                                    .tag("cargo-cleaner-add-projects"),
                            )
                        }),
                )
                .into_any_element()
        } else if let Some(report) = &state.report {
            let visible_groups: Vec<_> = report.groups.iter().filter(|g| !g.projects.is_empty() || g.error.is_some()).collect();
            if visible_groups.is_empty() && !busy {
                div()
                    .flex_1()
                    .min_h_0()
                    .px(px(24.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(6.))
                    .child(Icon::Check.view(px(20.), theme.success))
                    .child(div().typography(Type::UiStrong).text_color(theme.text_soft).child("All clean"))
                    .child(
                        div()
                            .max_w(px(280.))
                            .text_center()
                            .typography(Type::Small)
                            .text_color(theme.text_dim)
                            .child("No Rust build artifacts (target/ directories) were found in your saved folders."),
                    )
                    .into_any_element()
            } else {
                let mut list = div()
                    .id("cargo-cleaner-results")
                    .track_scroll(&self.results_scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(8.))
                    .py(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(6.));

                for (group_idx, group) in visible_groups.iter().enumerate() {
                    let collapsed = state.collapsed.contains(&group.folder);
                    let chosen_in_group = group.projects.iter().filter(|p| state.selected.contains(&p.target)).count();
                    let check_state = if group.projects.is_empty() || chosen_in_group == 0 {
                        CheckState::Unchecked
                    } else if chosen_in_group == group.projects.len() {
                        CheckState::Checked
                    } else {
                        CheckState::Partial
                    };

                    let folder_for_collapse = group.folder.clone();
                    let folder_for_check = group.folder.clone();
                    let state_collapse = state_entity.clone();
                    let state_check = state_entity.clone();
                    let chevron = if collapsed { Icon::ChevronRight } else { Icon::ChevronDown };

                    let mut section = div().flex().flex_col().gap(px(1.));

                    // Group header row.
                    section = section.child(
                        div()
                            .id(("cargo-group", group_idx))
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .flex()
                            .items_center()
                            .gap(px(7.))
                            .bg(Hsla { a: 0.45, ..theme.surface })
                            .border_1()
                            .border_color(if group.error.is_some() { theme.danger } else { theme.border })
                            .child(
                                div()
                                    .id(("cargo-group-fold", group_idx))
                                    .flex_none()
                                    .size(px(18.))
                                    .rounded(px(4.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(|el| el.bg(theme.hover))
                                    .on_click(move |_, _, cx| {
                                        state_collapse.update(cx, |s, cx| s.toggle_group_collapsed(&folder_for_collapse, cx));
                                    })
                                    .child(chevron.view(px(12.), theme.text_dim)),
                            )
                            .when(!group.projects.is_empty(), |row| {
                                row.child(
                                    div()
                                        .id(("cargo-group-check", group_idx))
                                        .flex_none()
                                        .when(!busy, |el| {
                                            el.cursor_pointer().on_click(move |_, _, cx| {
                                                state_check.update(cx, |s, cx| s.toggle_group(&folder_for_check, cx));
                                            })
                                        })
                                        .child(checkbox(check_state, busy, &theme)),
                                )
                            })
                            .child(
                                div()
                                    .id(("cargo-group-label", group_idx))
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .typography(Type::UiStrong)
                                    .text_color(theme.text)
                                    .tooltip(tip(group.folder.to_string_lossy().into_owned()))
                                    .child(pretty_path(&group.folder)),
                            )
                            .when(!group.projects.is_empty(), |row| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .typography(Type::Small)
                                        .text_color(theme.text_faint)
                                        .child(format!("{}", group.projects.len())),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .typography(Type::Mono)
                                        .text_color(theme.text_soft)
                                        .child(format_bytes(group.total_size)),
                                )
                            }),
                    );

                    // Group error banner (missing folder or macOS permission denied).
                    if let Some(error) = &group.error {
                        section = section.child(
                            div()
                                .mt(px(4.))
                                .mx(px(4.))
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(8.))
                                .bg(theme.surface)
                                .border_1()
                                .border_color(theme.danger)
                                .flex()
                                .items_start()
                                .gap(px(8.))
                                .child(div().pt(px(2.)).child(Icon::Alert.view(px(13.), theme.danger)))
                                .child(div().flex_1().min_w_0().typography(Type::Small).text_color(theme.text_soft).child(error.clone())),
                        );
                    }

                    // Project leaf rows.
                    if !collapsed {
                        for (proj_idx, project) in group.projects.iter().enumerate() {
                            let is_checked = state.selected.contains(&project.target);
                            let check = if is_checked { CheckState::Checked } else { CheckState::Unchecked };
                            let row_group: SharedString = format!("cargo-proj-{group_idx}-{proj_idx}").into();
                            let target_for_toggle = project.target.clone();
                            let target_for_double = project.target.clone();
                            let target_for_reveal = project.target.clone();
                            let state_toggle = state_entity.clone();
                            let label = project.relative_label();
                            let full_dir: SharedString = project.dir.to_string_lossy().into_owned().into();
                            let files_noun = if project.files == 1 { "file" } else { "files" };
                            let meta = format!(
                                "{} {files_noun} · {}",
                                format_count(project.files),
                                format_mtime(project.mtime_ms)
                            );

                            section = section.child(
                                div()
                                    .id(SharedString::from(format!("cargo-proj-row-{group_idx}-{proj_idx}")))
                                    .group(row_group.clone())
                                    .pl(px(26.))
                                    .pr(px(8.))
                                    .py(px(6.))
                                    .rounded(px(8.))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .when(!busy, |row| {
                                        row.cursor_pointer().hover(|row| row.bg(theme.hover)).on_click(move |event, window, cx| {
                                            if event.click_count() >= 2 {
                                                window.dispatch_action(
                                                    Box::new(CargoCleanerRevealTarget { path: target_for_double.clone() }),
                                                    cx,
                                                );
                                            } else {
                                                state_toggle.update(cx, |s, cx| s.toggle_project(&target_for_toggle, cx));
                                            }
                                        })
                                    })
                                    .child(checkbox(check, busy, &theme))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(1.))
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!("cargo-proj-label-{group_idx}-{proj_idx}")))
                                                    .min_w_0()
                                                    .truncate()
                                                    .typography(Type::Ui)
                                                    .text_color(if is_checked { theme.text } else { theme.text_soft })
                                                    .tooltip(tip(full_dir))
                                                    .child(label),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .typography(Type::Small)
                                                    .text_color(theme.text_faint)
                                                    .child(meta),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("cargo-reveal-{group_idx}-{proj_idx}")))
                                            .flex_none()
                                            .size(px(22.))
                                            .rounded_full()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .invisible()
                                            .group_hover(row_group, |btn| btn.visible())
                                            .hover(|btn| btn.bg(theme.raised))
                                            .cursor_pointer()
                                            .tooltip(tip("Reveal target/ in Finder"))
                                            .on_click(move |_, window, cx| {
                                                cx.stop_propagation();
                                                window.dispatch_action(
                                                    Box::new(CargoCleanerRevealTarget { path: target_for_reveal.clone() }),
                                                    cx,
                                                );
                                            })
                                            .child(Icon::Folder.view(px(12.), theme.text_dim)),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .typography(Type::Mono)
                                            .text_color(if is_checked { theme.text } else { theme.text_dim })
                                            .child(format_bytes(project.size)),
                                    ),
                            );
                        }
                    }

                    list = list.child(section);
                }

                list.into_any_element()
            }
        } else {
            // Scanning for the very first time (no previous report yet).
            div()
                .flex_1()
                .min_h_0()
                .px(px(24.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .child(Icon::Cargo.view(px(20.), theme.accent_text))
                .child(div().typography(Type::Ui).text_color(theme.text_soft).child("Scanning for Cargo projects…"))
                .into_any_element()
        };

        // 4. Inline clean confirmation card (replaces the bottom action bar while open).
        let confirm_card = state.confirming_clean.then(|| {
            let p_noun = if sel_count == 1 { "project" } else { "projects" };
            let f_noun = if sel_folders == 1 { "folder" } else { "folders" };
            let state_cancel = state_entity.clone();
            let state_confirm = state_entity.clone();
            div()
                .flex_none()
                .px(px(10.))
                .py(px(8.))
                .border_t_1()
                .border_color(theme.border)
                .child(
                    div()
                        .p(px(12.))
                        .rounded(px(10.))
                        .bg(theme.surface)
                        .border_1()
                        .border_color(theme.border_strong)
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .typography(Type::UiStrong)
                                        .text_color(theme.text)
                                        .child(format!("Clean {sel_count} {p_noun} across {sel_folders} {f_noun}?")),
                                )
                                .child(
                                    div()
                                        .typography(Type::Small)
                                        .text_color(theme.text_dim)
                                        .child(format!(
                                            "Frees about {} using cargo clean (or removing target/ directly). The next build of each project will recompile from scratch.",
                                            format_bytes(sel_bytes)
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id("cargo-confirm-cancel")
                                        .h(px(28.))
                                        .px(px(12.))
                                        .rounded(px(8.))
                                        .border_1()
                                        .border_color(theme.border_strong)
                                        .flex()
                                        .items_center()
                                        .cursor_pointer()
                                        .hover(|btn| btn.bg(theme.hover))
                                        .on_click(move |_, _, cx| state_cancel.update(cx, |s, cx| s.cancel_clean(cx)))
                                        .child(div().typography(Type::Ui).text_color(theme.text_soft).child("Cancel"))
                                        .tag("cargo-confirm-cancel"),
                                )
                                .child(
                                    div()
                                        .id("cargo-confirm-clean")
                                        .h(px(28.))
                                        .px(px(12.))
                                        .rounded(px(8.))
                                        .border_1()
                                        .border_color(theme.danger)
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .cursor_pointer()
                                        .hover(|btn| btn.bg(theme.hover))
                                        .on_click(move |_, _, cx| state_confirm.update(cx, |s, cx| s.confirm_clean(cx)))
                                        .child(Icon::Trash.view(px(12.), theme.danger))
                                        .child(
                                            div()
                                                .typography(Type::UiStrong)
                                                .text_color(theme.danger)
                                                .child(format!("Clean {}", format_bytes(sel_bytes))),
                                        )
                                        .tag("cargo-cleaner-confirm"),
                                ),
                        ),
                )
                .tag("cargo-cleaner-confirm-card")
        });

        // 5. Footer action bar (shown when there are discovered projects and confirmation is closed).
        let has_projects = state.report.as_ref().is_some_and(|r| r.total_projects > 0);
        let action_bar = (has_projects && !state.confirming_clean).then(|| {
            let state_all = state_entity.clone();
            let state_none = state_entity.clone();
            let state_clean = state_entity.clone();
            let clean_enabled = !busy && sel_count > 0;
            let clean_label: SharedString = if sel_count > 0 {
                format!("Clean {} ({})", sel_count, format_bytes(sel_bytes)).into()
            } else {
                "Clean selected".into()
            };

            div()
                .flex_none()
                .px(px(12.))
                .py(px(8.))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .id("cargo-select-all")
                        .px(px(7.))
                        .py(px(3.))
                        .rounded(px(6.))
                        .typography(Type::Small)
                        .text_color(theme.text_dim)
                        .when(!busy, |el| {
                            el.cursor_pointer()
                                .hover(|el| el.bg(theme.hover).text_color(theme.text))
                                .on_click(move |_, _, cx| state_all.update(cx, |s, cx| s.select_all(true, cx)))
                        })
                        .when(busy, |el| el.opacity(0.4))
                        .child("Select all")
                        .tag("cargo-select-all"),
                )
                .child(
                    div()
                        .id("cargo-select-none")
                        .px(px(7.))
                        .py(px(3.))
                        .rounded(px(6.))
                        .typography(Type::Small)
                        .text_color(theme.text_dim)
                        .when(!busy, |el| {
                            el.cursor_pointer()
                                .hover(|el| el.bg(theme.hover).text_color(theme.text))
                                .on_click(move |_, _, cx| state_none.update(cx, |s, cx| s.select_all(false, cx)))
                        })
                        .when(busy, |el| el.opacity(0.4))
                        .child("None")
                        .tag("cargo-select-none"),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .id("cargo-cleaner-clean")
                        .flex_none()
                        .h(px(28.))
                        .px(px(12.))
                        .rounded(px(8.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .bg(theme.accent_fill())
                        .when(clean_enabled, |btn| {
                            btn.cursor_pointer()
                                .hover(|btn| btn.bg(theme.accent_fill_hover()))
                                .on_click(move |_, _, cx| state_clean.update(cx, |s, cx| s.ask_clean(cx)))
                        })
                        .when(!clean_enabled, |btn| btn.opacity(0.45))
                        .child(Icon::Trash.view(px(12.), theme.on_accent))
                        .child(div().typography(Type::UiStrong).text_color(theme.on_accent).child(clean_label))
                        .tag("cargo-cleaner-clean"),
                )
        });

        // 6. Collapsible activity log drawer.
        let log_count = state.log.len();
        let log_drawer = (log_count > 0 || state.log_open).then(|| {
            let state_toggle = state_entity.clone();
            let state_clear = state_entity.clone();
            let last_preview = state.log.last().cloned();
            let chevron = if state.log_open { Icon::ChevronDown } else { Icon::ChevronRight };
            let log_lines = state.log.clone();

            div()
                .flex_none()
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .child(
                    div()
                        .id("cargo-log-toggle")
                        .h(px(28.))
                        .px(px(12.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .cursor_pointer()
                        .hover(|row| row.bg(theme.hover))
                        .on_click(move |_, _, cx| state_toggle.update(cx, |s, cx| s.toggle_log(cx)))
                        .child(chevron.view(px(11.), theme.text_dim))
                        .child(div().typography(Type::Small).text_color(theme.text_dim).child("Activity log"))
                        .when(log_count > 0, |row| {
                            row.child(div().typography(Type::Small).text_color(theme.text_faint).child(log_count.to_string()))
                        })
                        .when(!state.log_open, |row| {
                            row.when_some(last_preview, |row, preview| {
                                row.child(div().typography(Type::Small).text_color(theme.text_faint).child("·"))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .typography(Type::Mono)
                                            .text_color(theme.text_faint)
                                            .child(preview),
                                    )
                            })
                        })
                        .when(state.log_open, |row| row.child(div().flex_1()))
                        .when(state.log_open && log_count > 0, |row| {
                            row.child(
                                div()
                                    .id("cargo-log-clear")
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .typography(Type::Small)
                                    .text_color(theme.text_faint)
                                    .hover(|el| el.bg(theme.hover).text_color(theme.text_soft))
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        state_clear.update(cx, |s, cx| s.clear_log(cx));
                                    })
                                    .child("Clear"),
                            )
                        })
                        .tag("cargo-log-toggle"),
                )
                .when(state.log_open, |drawer| {
                    drawer.child(
                        div()
                            .id("cargo-log-body")
                            .track_scroll(&self.log_scroll)
                            .h(px(LOG_HEIGHT))
                            .overflow_y_scroll()
                            .px(px(12.))
                            .py(px(6.))
                            .bg(Hsla { a: 0.45, ..theme.surface })
                            .border_t_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(log_lines.into_iter().map(|line| {
                                let colour = if line.contains("FAILED") || line.starts_with("Cannot read") || line.starts_with("Folder no longer") {
                                    theme.danger
                                } else if line.starts_with("Warning:") {
                                    theme.warning
                                } else if line.starts_with("→") || line.starts_with("Reclaimed") {
                                    theme.text_soft
                                } else {
                                    theme.text_dim
                                };
                                div().typography(Type::Mono).text_color(colour).child(line)
                            })),
                    )
                })
        });

        div()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .child(status_bar)
            .children(folders_section)
            .child(body)
            .children(confirm_card)
            .children(action_bar)
            .children(log_drawer)
            .tag("cargo-cleaner-pane")
    }
}
