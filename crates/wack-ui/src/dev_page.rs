//! Settings › Developer: live memory, process tree, disk usage & I/O calls, frame timing,
//! GPU texture caches, live subsystems, and privacy-redacted bug-report export.
//!
//! Hidden until the user clicks the WackCode duck + version footer in Settings five times
//! ([`VersionClicks`]), persisted in `v3/state.json` until re-hidden from the bottom of this page.
//! Every colour comes from [`Theme`], and time-series graphs use cached CPU-rasterized bitmaps
//! (`chart.rs`) with zero GPUI `Path` passes.

use std::time::{Duration, Instant};

use gpui::{Hsla, SharedString, div, prelude::*, px, relative};
use wack_core::{
    DeveloperConfig, OverlayCorner,
    diagnostics::{
        DiskCategoryStats, DiskEvent, DiskIoSnapshot, MemoryPressure, ProcessMetrics, ProcessSnapshot, StorageBreakdown, SystemInfo,
        UiDiagnosticsSnapshot, format_bytes, format_rate, format_uptime,
    },
};

use crate::{
    actions::{
        ClearGpuCaches, CopyDiagnosticsReport, HideDeveloperSection, RescanDevStorage, RevealDataFolder, SaveDiagnosticsReport,
        SetDevOverlayCorner, SetDevSampleInterval, ToggleDevOverlay, ToggleDevOverlayExpanded,
    },
    chart::{ChartSpec, ReferenceLine, Series, line_chart},
    icon::Icon,
    settings::Section,
    settings_kit::{card, dispatch, pill, row, segmented, staged_head},
    tags::Tag,
    theme::Theme,
    tools_page::switch,
    typography::{Type, Typography},
};

/// Required clicks on the Settings sidebar duck + version footer to unlock Developer tools.
pub const UNLOCK_CLICKS: u8 = 5;
/// Consecutive clicks further apart than this reset the unlock tap counter.
pub const UNLOCK_WINDOW: Duration = Duration::from_millis(2500);

/// Android-style 5-click unlock state machine for the Settings sidebar version footer.
#[derive(Clone, Debug, Default)]
pub struct VersionClicks {
    count: u8,
    last: Option<Instant>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnlockStep {
    /// First click while locked: silent so accidental taps stay unobtrusive.
    Silent,
    /// Clicks 2..4 while locked: show how many clicks remain.
    Remaining(u8),
    /// Fifth click: unlock Developer tools and navigate to `Settings › Developer`.
    Unlocked,
}

impl VersionClicks {
    /// Registers a click at `now`, returning what the UI should do.
    pub fn tap(&mut self, now: Instant) -> UnlockStep {
        let expired = self.last.is_some_and(|last| now.saturating_duration_since(last) > UNLOCK_WINDOW);
        if expired {
            self.count = 0;
        }
        self.last = Some(now);
        self.count = self.count.saturating_add(1);
        if self.count >= UNLOCK_CLICKS {
            self.count = 0;
            self.last = None;
            UnlockStep::Unlocked
        } else if self.count == 1 {
            UnlockStep::Silent
        } else {
            UnlockStep::Remaining(UNLOCK_CLICKS - self.count)
        }
    }

    pub fn reset(&mut self) {
        self.count = 0;
        self.last = None;
    }

    pub fn hint_text(remaining: u8) -> SharedString {
        if remaining == 1 {
            "1 more click to unlock Developer".into()
        } else {
            format!("{remaining} more clicks to unlock Developer").into()
        }
    }
}

/// One historical telemetry sample for the live time-series graphs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HistoryPoint {
    pub footprint_bytes: u64,
    pub main_footprint: u64,
    pub browser_footprint: u64,
    pub cpu_percent: f32,
    pub disk_read_bps: u64,
    pub disk_write_bps: u64,
}

/// Complete plain data snapshot rendered by Settings › Developer (and shared with the overlay).
#[derive(Clone, Debug)]
pub struct DeveloperData {
    pub config: DeveloperConfig,
    pub version: SharedString,
    pub build_label: SharedString,
    pub uptime_secs: u64,
    pub data_folder: SharedString,
    pub system: SystemInfo,
    pub process: ProcessSnapshot,
    pub history: Vec<HistoryPoint>,
    pub frame_history_ms: Vec<f32>,
    pub disk_io: DiskIoSnapshot,
    pub storage: Option<StorageBreakdown>,
    pub storage_scanning: bool,
    pub ui: UiDiagnosticsSnapshot,
    pub notice: Option<SharedString>,
    pub error: Option<SharedString>,
}

impl Default for DeveloperData {
    fn default() -> Self {
        Self {
            config: DeveloperConfig::default(),
            version: env!("CARGO_PKG_VERSION").into(),
            build_label: if cfg!(debug_assertions) { "dev".into() } else { "release".into() },
            uptime_secs: 0,
            data_folder: "~/Library/Application Support/com.wackcode.desktop/v3".into(),
            system: SystemInfo::current().clone(),
            process: ProcessSnapshot::default(),
            history: Vec::new(),
            frame_history_ms: Vec::new(),
            disk_io: DiskIoSnapshot::default(),
            storage: None,
            storage_scanning: false,
            ui: UiDiagnosticsSnapshot::default(),
            notice: None,
            error: None,
        }
    }
}

/// The version string shown beside the duck in Settings' sidebar footer.
pub fn app_version_badge() -> SharedString {
    if cfg!(debug_assertions) {
        format!("v{} · dev", env!("CARGO_PKG_VERSION")).into()
    } else {
        format!("v{}", env!("CARGO_PKG_VERSION")).into()
    }
}

const CORNERS: [(OverlayCorner, &str); 4] = [
    (OverlayCorner::TopRight, "Top right"),
    (OverlayCorner::BottomRight, "Bottom right"),
    (OverlayCorner::BottomLeft, "Bottom left"),
    (OverlayCorner::TopLeft, "Top left"),
];

const INTERVALS: [(u32, &str); 3] = [(500, "0.5s"), (1000, "1s"), (2000, "2s")];

const REPORT_INCLUDED: [&str; 4] = [
    "App version, build type, macOS & hardware info",
    "Process-tree RAM footprint, CPU %, threads, FDs & OS disk I/O",
    "Data folder sizes, file counts & redacted app I/O call counts",
    "Frame timing, GPU cache occupancy & live subsystem counts",
];

const REPORT_EXCLUDED: [&str; 4] = [
    "API keys, tokens, MCP headers/env & secrets.json contents",
    "Chat prompts, model replies, system prompts & chat titles",
    "Browser URLs, page contents, cookies & site storage",
    "Tool arguments, file contents & raw home-directory username",
];

pub fn page(data: DeveloperData, theme: &Theme) -> impl IntoElement {
    let about = format!(
        "WackCode v{} ({}) · macOS {} · {} · {} · uptime {}",
        data.version,
        data.build_label,
        data.system.os_version,
        data.system.chip,
        format_bytes(data.system.total_ram_bytes),
        format_uptime(data.uptime_secs),
    );
    let head = staged_head(
        Section::Developer,
        "Developer",
        "Live process memory, disk usage, frame timing and engine internals. Nothing leaves your Mac.",
        None,
        theme,
    );
    div()
        .flex()
        .flex_col()
        .gap(px(18.))
        .child(
            div()
                .flex()
                .flex_col()
                .child(head)
                .child(div().mt(px(-12.)).typography(Type::Mono).text_color(theme.text_dim).child(about)),
        )
        .when_some(data.notice.clone(), |col, notice| {
            col.child(
                div()
                    .px(px(14.))
                    .py(px(10.))
                    .rounded(px(12.))
                    .bg(theme.accent_wash)
                    .border_1()
                    .border_color(theme.accent_line)
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(Icon::Check.view(px(13.), theme.accent_text))
                    .child(div().typography(Type::Small).text_color(theme.text).child(notice))
                    .tag("dev-notice"),
            )
        })
        .when_some(data.error.clone(), |col, error| {
            col.child(div().typography(Type::Ui).text_color(theme.danger).child(error))
        })
        .child(overlay_card(&data.config, theme))
        .child(memory_card(&data, theme))
        .child(disk_card(&data, theme))
        .child(render_and_subsystems_card(&data, theme))
        .child(report_card(theme))
        .child(access_card(theme))
}

fn overlay_card(config: &DeveloperConfig, theme: &Theme) -> impl IntoElement {
    let show_switch = div()
        .id("dev-overlay-switch")
        .cursor_pointer()
        .on_click(dispatch(ToggleDevOverlay))
        .child(switch(config.overlay_visible, theme))
        .tag("dev-overlay-switch");
    let expand_switch = div()
        .id("dev-overlay-expand-switch")
        .cursor_pointer()
        .on_click(dispatch(ToggleDevOverlayExpanded))
        .child(switch(config.overlay_expanded, theme))
        .tag("dev-overlay-expand-switch");
    let corner_picker = segmented(
        "dev-corner",
        &CORNERS,
        config.overlay_corner,
        |corner| Box::new(SetDevOverlayCorner { corner }),
        theme,
    );
    let rate_picker = segmented(
        "dev-sample-rate",
        &INTERVALS,
        config.clamped_sample_ms(),
        |ms| Box::new(SetDevSampleInterval { ms }),
        theme,
    );
    card(Some("Floating overlay"), Some("⌥⌘I".into()), Some("Stays above every pane, including Browser"), theme)
        .child(
            row(
                "Show floating overlay",
                Some("A compact HUD pill in the corner that expands into a live tabbed inspector anywhere in WackCode."),
            )
            .control(show_switch)
            .view(theme),
        )
        .child(
            row("Expanded inspector", Some("Open straight to the 4-tab inspector instead of the single-line HUD pill."))
                .control(expand_switch)
                .view(theme),
        )
        .child(row("Overlay position", None).control(corner_picker).stacked().view(theme))
        .child(
            row("Refresh rate", Some("Sampling stops completely whenever the overlay and this page are both closed."))
                .control(rate_picker)
                .view(theme),
        )
}

fn memory_card(data: &DeveloperData, theme: &Theme) -> impl IntoElement {
    let proc = &data.process;
    let pressure_colour = pressure_ink(proc.pressure, theme);
    let badge: SharedString = format!("{} proc{}", proc.totals.process_count, if proc.totals.process_count == 1 { "" } else { "s" }).into();
    let header_stats = div()
        .px(px(18.))
        .py(px(14.))
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .flex_wrap()
        .gap(px(12.))
        .child(stat_tile(
            "Total footprint",
            format_bytes(proc.totals.phys_footprint),
            format!("peak {} · RSS {}", format_bytes(proc.totals.peak_footprint), format_bytes(proc.totals.resident_size)),
            pressure_colour,
            theme,
        ))
        .child(stat_tile(
            "CPU (tree)",
            format!("{:.1}%", proc.totals.cpu_percent),
            format!("{} threads · {} FDs", proc.totals.threads, proc.totals.open_fds),
            theme.text,
            theme,
        ))
        .child(stat_tile(
            "Main app",
            format_bytes(proc.groups.main_footprint),
            format!("pid {} · {:.1}% CPU", proc.main.pid, proc.groups.main_cpu),
            theme.accent_text,
            theme,
        ))
        .child(stat_tile(
            "Browser (CEF)",
            if proc.groups.browser_count > 0 { format_bytes(proc.groups.browser_footprint) } else { "Idle".into() },
            if proc.groups.browser_count > 0 {
                format!("{} helper{} · {:.1}% CPU", proc.groups.browser_count, if proc.groups.browser_count == 1 { "" } else { "s" }, proc.groups.browser_cpu)
            } else {
                "Not started".into()
            },
            theme.text,
            theme,
        ))
        .child(stat_tile(
            "Child processes",
            if proc.groups.children_count > 0 { format_bytes(proc.groups.children_footprint) } else { "None".into() },
            if proc.groups.children_count > 0 {
                format!("{} running · {:.1}% CPU", proc.groups.children_count, proc.groups.children_cpu)
            } else {
                "PTYs, tasks, MCP".into()
            },
            theme.text,
            theme,
        ))
        .child(stat_tile(
            "macOS pressure",
            proc.pressure.label().into(),
            format!("{:.0} wakeups/s · {} page-ins", proc.totals.wakeups_per_sec, proc.main.pageins),
            pressure_colour,
            theme,
        ));

    let graphs_row = div()
        .px(px(18.))
        .py(px(12.))
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .gap(px(16.))
        .child(div().flex_1().min_w_0().child(memory_chart(data, 96., true, theme)))
        .child(div().flex_1().min_w_0().child(cpu_chart(data, 96., theme)));

    let mut proc_table = div().px(px(18.)).py(px(12.)).border_t_1().border_color(theme.border).flex().flex_col().gap(px(6.)).child(
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .typography(Type::Small)
            .text_color(theme.text_faint)
            .child(div().flex_1().child("Process"))
            .child(div().w(px(64.)).text_right().child("PID"))
            .child(div().w(px(82.)).text_right().child("Footprint"))
            .child(div().w(px(62.)).text_right().child("CPU"))
            .child(div().w(px(74.)).text_right().child("Threads / FD")),
    );
    proc_table = proc_table.child(process_row(&proc.main, true, theme));
    for child in proc.children.iter().take(10) {
        proc_table = proc_table.child(process_row(child, false, theme));
    }
    if proc.children.len() > 10 {
        proc_table = proc_table.child(
            div()
                .pt(px(2.))
                .typography(Type::Small)
                .text_color(theme.text_faint)
                .child(format!("+{} more child processes", proc.children.len() - 10)),
        );
    }

    card(Some("Memory & processes"), Some(badge), Some("Activity Monitor physical footprint"), theme)
        .child(header_stats)
        .child(graphs_row)
        .child(proc_table)
}

fn process_row(proc: &ProcessMetrics, highlight: bool, theme: &Theme) -> impl IntoElement {
    div()
        .py(px(3.))
        .flex()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_none()
                        .size(px(6.))
                        .rounded_full()
                        .bg(if highlight {
                            theme.accent
                        } else if proc.role.is_browser() {
                            theme.code_keyword
                        } else {
                            theme.text_faint
                        }),
                )
                .child(div().min_w_0().truncate().typography(if highlight { Type::UiStrong } else { Type::Small }).text_color(theme.text).child(proc.name.clone()))
                .child(div().flex_none().typography(Type::Small).text_color(theme.text_faint).child(proc.role.label())),
        )
        .child(div().w(px(64.)).text_right().typography(Type::Mono).text_color(theme.text_dim).child(proc.pid.to_string()))
        .child(div().w(px(82.)).text_right().typography(Type::Mono).text_color(theme.text_soft).child(format_bytes(proc.phys_footprint)))
        .child(div().w(px(62.)).text_right().typography(Type::Mono).text_color(theme.text_dim).child(format!("{:.1}%", proc.cpu_percent)))
        .child(
            div()
                .w(px(74.))
                .text_right()
                .typography(Type::Mono)
                .text_color(theme.text_faint)
                .child(format!("{}/{}", proc.threads, proc.open_fds)),
        )
}

fn disk_card(data: &DeveloperData, theme: &Theme) -> impl IntoElement {
    let totals = &data.process.totals;
    let badge: Option<SharedString> = data.storage.as_ref().map(|s| format_bytes(s.total_bytes).into());
    let controls = div()
        .px(px(18.))
        .py(px(12.))
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .gap(px(10.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(div().typography(Type::Mono).text_color(theme.text_soft).truncate().child(data.data_folder.clone()))
                .child(div().typography(Type::Small).text_color(theme.text_dim).child(match (&data.storage, data.storage_scanning) {
                    (_, true) => "Scanning data folder…".to_string(),
                    (Some(storage), false) => format!(
                        "{} across {} files · scanned in {} ms",
                        format_bytes(storage.total_bytes),
                        storage.total_files,
                        storage.scan_ms
                    ),
                    (None, false) => "Press Rescan to measure folder sizes on disk.".to_string(),
                })),
        )
        .child(
            pill("dev-rescan-storage", if data.storage_scanning { "Scanning…" } else { "Rescan" }, Some(Icon::Reload), false, theme)
                .on_click(dispatch(RescanDevStorage))
                .tag("dev-rescan-storage"),
        )
        .child(
            pill("dev-reveal-folder", "Reveal folder", Some(Icon::Folder), false, theme)
                .on_click(dispatch(RevealDataFolder))
                .tag("dev-reveal-folder"),
        );

    let os_io = div()
        .px(px(18.))
        .py(px(12.))
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .flex_wrap()
        .gap(px(12.))
        .child(stat_tile(
            "OS disk read",
            format_bytes(totals.disk_read_bytes),
            format!("now {}", format_rate(totals.disk_read_bps)),
            theme.text,
            theme,
        ))
        .child(stat_tile(
            "OS disk written",
            format_bytes(totals.disk_write_bytes),
            format!("now {}", format_rate(totals.disk_write_bps)),
            theme.text,
            theme,
        ))
        .child(stat_tile(
            "Logical writes",
            format_bytes(totals.logical_write_bytes),
            format!("now {}", format_rate(totals.logical_write_bps)),
            theme.text_soft,
            theme,
        ))
        .child(stat_tile(
            "App I/O calls",
            data.disk_io.total_calls.to_string(),
            format!("{} · {} err", format_bytes(data.disk_io.total_bytes), data.disk_io.total_errors),
            theme.accent_text,
            theme,
        ));

    let storage_section = data.storage.as_ref().filter(|s| !s.areas.is_empty()).map(|storage| {
        let max_bytes = storage.areas.first().map_or(1, |a| a.bytes.max(1));
        let mut col = div().px(px(18.)).py(px(12.)).border_t_1().border_color(theme.border).flex().flex_col().gap(px(7.));
        for (index, area) in storage.areas.iter().enumerate() {
            let share = (area.bytes as f32 / max_bytes as f32).clamp(0.02, 1.0);
            let fill = if index == 0 {
                theme.accent
            } else if index == 1 {
                theme.code_keyword
            } else {
                theme.border_strong
            };
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(div().w(px(148.)).flex_none().typography(Type::Small).text_color(theme.text_soft).truncate().child(area.label.clone()))
                    .child(
                        div()
                            .flex_1()
                            .h(px(6.))
                            .rounded_full()
                            .bg(theme.hover)
                            .overflow_hidden()
                            .child(div().h_full().w(relative(share)).rounded_full().bg(fill)),
                    )
                    .child(div().w(px(76.)).text_right().typography(Type::Mono).text_color(theme.text).child(format_bytes(area.bytes)))
                    .child(div().w(px(64.)).text_right().typography(Type::Small).text_color(theme.text_faint).child(format!("{} files", area.files))),
            );
        }
        col
    });

    let io_graph = div()
        .px(px(18.))
        .py(px(12.))
        .border_t_1()
        .border_color(theme.border)
        .child(disk_io_chart(data, 82., theme));

    let calls_section = disk_calls_block(&data.disk_io, theme);

    card(Some("Disk usage & app I/O calls"), badge, Some("v3/ data folder & instrumented writes"), theme)
        .child(controls)
        .child(os_io)
        .child(io_graph)
        .children(storage_section)
        .child(calls_section)
}

fn disk_calls_block(disk_io: &DiskIoSnapshot, theme: &Theme) -> impl IntoElement {
    let active: Vec<&DiskCategoryStats> = disk_io.categories.iter().filter(|c| c.calls > 0).collect();
    let mut block = div().px(px(18.)).py(px(12.)).border_t_1().border_color(theme.border).flex().flex_col().gap(px(6.));
    if active.is_empty() {
        block = block.child(div().typography(Type::Small).text_color(theme.text_dim).child("No app disk calls recorded yet in this session."));
        return block;
    }
    block = block.child(
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .typography(Type::Small)
            .text_color(theme.text_faint)
            .child(div().flex_1().child("Instrumented call"))
            .child(div().w(px(58.)).text_right().child("Calls"))
            .child(div().w(px(78.)).text_right().child("Bytes"))
            .child(div().w(px(68.)).text_right().child("Max ms"))
            .child(div().w(px(48.)).text_right().child("Errors")),
    );
    for cat in active {
        block = block.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().flex_1().typography(Type::Small).text_color(theme.text_soft).child(cat.category.label()))
                .child(div().w(px(58.)).text_right().typography(Type::Mono).text_color(theme.text).child(cat.calls.to_string()))
                .child(div().w(px(78.)).text_right().typography(Type::Mono).text_color(theme.text_dim).child(format_bytes(cat.bytes)))
                .child(div().w(px(68.)).text_right().typography(Type::Mono).text_color(theme.text_dim).child(format!("{:.2}", cat.max_us as f64 / 1000.0)))
                .child(
                    div()
                        .w(px(48.))
                        .text_right()
                        .typography(Type::Mono)
                        .text_color(if cat.errors > 0 { theme.danger } else { theme.text_faint })
                        .child(cat.errors.to_string()),
                ),
        );
    }
    if !disk_io.recent.is_empty() {
        block = block.child(div().pt(px(8.)).typography(Type::Label).text_color(theme.text_dim).child("Recent calls"));
        for event in disk_io.recent.iter().take(6) {
            block = block.child(recent_disk_event_row(event, theme));
        }
    }
    block
}

pub(crate) fn recent_disk_event_row(event: &DiskEvent, theme: &Theme) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(div().flex_none().size(px(6.)).rounded_full().bg(if event.ok { theme.success } else { theme.danger }))
        .child(div().flex_1().min_w_0().truncate().typography(Type::Mono).text_color(theme.text_soft).child(event.label.clone()))
        .child(div().flex_none().typography(Type::Mono).text_color(theme.text_dim).child(format_bytes(event.bytes)))
        .child(
            div()
                .w(px(62.))
                .text_right()
                .typography(Type::Mono)
                .text_color(theme.text_faint)
                .child(format!("{:.1} ms", event.duration_us as f64 / 1000.0)),
        )
}

fn render_and_subsystems_card(data: &DeveloperData, theme: &Theme) -> impl IntoElement {
    let ui = &data.ui;
    let f = &ui.frames;
    let g = &ui.gpu_caches;
    let s = &ui.subsystems;

    let frame_rate_label = if f.idle { format!("Idle ({} fps)", f.fps_1s) } else { format!("{} fps", f.fps_1s) };
    let drawables_label = f.drawables.map_or_else(|| "n/a".into(), |n| format!("{n} Metal drawables"));
    let render_stats = div()
        .px(px(18.))
        .py(px(12.))
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .flex_wrap()
        .gap(px(12.))
        .child(stat_tile(
            "Draw rate",
            frame_rate_label,
            format!("{} · {} frames", drawables_label, f.total_frames),
            if f.idle { theme.success } else { theme.accent_text },
            theme,
        ))
        .child(stat_tile(
            "CPU draw time",
            format!("{:.2} ms", f.last_draw_ms),
            format!("avg {:.2} · p95 {:.2} · max {:.2} ms", f.avg_draw_ms, f.p95_draw_ms, f.max_draw_ms),
            if f.p95_draw_ms > 16.7 { theme.warning } else { theme.text },
            theme,
        ))
        .child(stat_tile(
            "Slow / late",
            format!("{} / {}", f.slow_16ms, f.late_25ms),
            ">16.7 ms / >25 ms frames".into(),
            if f.late_25ms > 0 { theme.warning } else { theme.text_soft },
            theme,
        ))
        .child(stat_tile(
            "Window",
            format!("{}×{} @{:.1}x", ui.window_width, ui.window_height, ui.scale_factor),
            format!("{} · {}{}", ui.theme, ui.appearance, if ui.reduce_motion { " · Reduce Motion" } else { "" }),
            theme.text,
            theme,
        ));

    let gpu_summary = format!(
        "Canvas {}/{} · Backdrops {}/{} · Pictures {} thumb / {} full (cap {}) · Baked {} · Vibrant {} · Rings {}/{}",
        g.canvas_images,
        g.canvas_capacity,
        g.backdrop_images,
        g.backdrop_capacity,
        g.picture_thumbs,
        g.picture_full,
        g.picture_capacity,
        g.backdrop_baked,
        g.backdrop_vibrant,
        g.rings,
        g.rings_capacity,
    );
    let clear_gpu = pill("dev-clear-gpu", "Clear GPU caches", Some(Icon::Erase), false, theme)
        .on_click(dispatch(ClearGpuCaches))
        .tag("dev-clear-gpu");

    let subsystems = div()
        .px(px(18.))
        .py(px(12.))
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .flex_wrap()
        .gap(px(12.))
        .child(stat_tile(
            "Chats & sessions",
            format!("{} open", s.open_sessions),
            format!("{} chats / {} projects · {} items · {} running", s.total_chats, s.total_projects, s.transcript_items, s.active_runs),
            theme.text,
            theme,
        ))
        .child(stat_tile(
            "Browser (CEF)",
            s.browser_phase.clone(),
            format!("{} tabs ({} pages) · {}", s.browser_tabs, s.browser_pages, s.browser_version),
            if s.browser_phase == "failed" { theme.danger } else { theme.text },
            theme,
        ))
        .child(stat_tile(
            "MCP Hub",
            format!("{} connected", s.mcp_connected),
            format!("{} connecting · {} failed · {} idle", s.mcp_connecting, s.mcp_failed, s.mcp_idle),
            if s.mcp_failed > 0 { theme.warning } else { theme.text },
            theme,
        ))
        .child(stat_tile(
            "PTYs & background",
            format!("{} term · {} cmd", s.terminals, s.active_commands),
            format!("{} / {} tasks · {} / {} sub-agents · {} canvases", s.running_tasks, s.total_tasks, s.active_subagents, s.total_subagents, s.canvases),
            theme.text,
            theme,
        ));

    let frame_graph = div()
        .px(px(18.))
        .py(px(12.))
        .border_t_1()
        .border_color(theme.border)
        .child(frame_time_chart(data, 82., theme));

    card(Some("Render, GPU caches & subsystems"), Some(format!("{} textures", g.total_textures()).into()), None, theme)
        .child(render_stats)
        .child(frame_graph)
        .child(row("GPU texture caches", None).about(gpu_summary).control(clear_gpu).view(theme))
        .child(subsystems)
}

fn report_card(theme: &Theme) -> impl IntoElement {
    let actions = div()
        .px(px(18.))
        .py(px(14.))
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(10.))
        .child(
            pill("dev-copy-report", "Copy diagnostic report", Some(Icon::Copy), true, theme)
                .on_click(dispatch(CopyDiagnosticsReport))
                .tag("dev-copy-report"),
        )
        .child(
            pill("dev-save-report", "Save JSON report…", Some(Icon::Download), false, theme)
                .on_click(dispatch(SaveDiagnosticsReport))
                .tag("dev-save-report"),
        );

    card(Some("Bug-report diagnostics"), Some("redacted".into()), Some("Safe to paste into an issue or share"), theme)
        .child(actions)
        .child(scope_group("Included in reports", &REPORT_INCLUDED, true, theme))
        .child(scope_group("Never included", &REPORT_EXCLUDED, false, theme))
}

fn scope_group(title: &'static str, entries: &[&'static str], included: bool, theme: &Theme) -> gpui::Div {
    let mut block = div()
        .px(px(18.))
        .py(px(12.))
        .flex()
        .flex_col()
        .gap(px(6.))
        .border_t_1()
        .border_color(theme.border)
        .child(div().typography(Type::Label).text_color(theme.text_dim).child(title));
    for entry in entries {
        let (icon, colour) = if included { (Icon::Check, theme.text_dim) } else { (Icon::Close, theme.text_faint) };
        block = block.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(icon.view(px(11.), colour))
                .child(div().typography(Type::Small).text_color(theme.text_soft).child(*entry)),
        );
    }
    block
}

fn access_card(theme: &Theme) -> impl IntoElement {
    let hide = pill("dev-hide-section", "Hide", Some(Icon::EyeOff), false, theme)
        .on_click(dispatch(HideDeveloperSection))
        .tag("dev-hide-section");
    card(Some("Developer access"), None, None, theme).child(
        row(
            "Hide Developer section",
            Some("Closes the floating overlay and hides this page from Settings. Click the WackCode duck and version 5 times to unlock it again."),
        )
        .control(hide)
        .view(theme),
    )
}

fn stat_tile(label: &'static str, value: String, sub: String, value_colour: Hsla, theme: &Theme) -> impl IntoElement {
    div()
        .flex_1()
        .min_w(px(196.))
        .px(px(12.))
        .py(px(10.))
        .rounded(px(11.))
        .bg(theme.window)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap(px(3.))
        .child(div().typography(Type::Small).text_color(theme.text_dim).child(label))
        .child(div().typography(Type::Mono).text_color(value_colour).child(value))
        .child(div().typography(Type::Small).text_color(theme.text_faint).truncate().child(sub))
}

/// Memory footprint over time; optionally overlays Browser (CEF) or Main app alongside Total.
pub(crate) fn memory_chart(data: &DeveloperData, height: f32, show_breakdown: bool, theme: &Theme) -> impl IntoElement {
    let total: Vec<f32> = data.history.iter().map(|p| p.footprint_bytes as f32).collect();
    let now = data.history.last().map_or(data.process.totals.phys_footprint, |p| p.footprint_bytes);
    let peak = data.history.iter().map(|p| p.footprint_bytes).max().unwrap_or(now).max(now);
    let mut series = vec![Series { label: "Total", values: total, colour: theme.accent, fill_alpha: 0.22 }];
    let mut has_breakdown = false;
    if show_breakdown {
        if data.history.iter().any(|p| p.browser_footprint > 0) {
            let browser: Vec<f32> = data.history.iter().map(|p| p.browser_footprint as f32).collect();
            series.push(Series { label: "Browser (CEF)", values: browser, colour: theme.code_keyword, fill_alpha: 0.14 });
            has_breakdown = true;
        } else if data.history.iter().any(|p| p.main_footprint > 0 && p.main_footprint < p.footprint_bytes) {
            let main: Vec<f32> = data.history.iter().map(|p| p.main_footprint as f32).collect();
            series.push(Series { label: "Main app", values: main, colour: theme.code_keyword, fill_alpha: 0.14 });
            has_breakdown = true;
        }
    }
    line_chart(
        ChartSpec {
            title: "Memory over time",
            summary: format!("{} · peak {}", format_bytes(now), format_bytes(peak)).into(),
            series,
            y_max: None,
            zoom_floor: !has_breakdown,
            binary_scale: true,
            min_ceiling: 64.0 * 1024.0 * 1024.0,
            format_y: format_bytes_f32,
            x_start: history_window_label(data.history.len(), data.config.clamped_sample_ms()),
            x_end: "now".into(),
            reference: None,
            height,
        },
        theme,
    )
}

/// Process-tree CPU activity over time.
pub(crate) fn cpu_chart(data: &DeveloperData, height: f32, theme: &Theme) -> impl IntoElement {
    let values: Vec<f32> = data.history.iter().map(|p| p.cpu_percent).collect();
    let now = data.history.last().map_or(data.process.totals.cpu_percent, |p| p.cpu_percent);
    let peak = values.iter().copied().fold(0.0f32, f32::max).max(now);
    line_chart(
        ChartSpec {
            title: "CPU over time",
            summary: format!("{now:.1}% · peak {peak:.1}%").into(),
            series: vec![Series { label: "CPU", values, colour: theme.code_keyword, fill_alpha: 0.22 }],
            y_max: None,
            zoom_floor: false,
            binary_scale: false,
            min_ceiling: 20.0,
            format_y: format_percent_f32,
            x_start: history_window_label(data.history.len(), data.config.clamped_sample_ms()),
            x_end: "now".into(),
            reference: None,
            height,
        },
        theme,
    )
}

/// OS disk write and read throughput over time.
pub(crate) fn disk_io_chart(data: &DeveloperData, height: f32, theme: &Theme) -> impl IntoElement {
    let writes: Vec<f32> = data.history.iter().map(|p| p.disk_write_bps as f32).collect();
    let reads: Vec<f32> = data.history.iter().map(|p| p.disk_read_bps as f32).collect();
    let now_w = data.history.last().map_or(data.process.totals.disk_write_bps, |p| p.disk_write_bps);
    let now_r = data.history.last().map_or(data.process.totals.disk_read_bps, |p| p.disk_read_bps);
    line_chart(
        ChartSpec {
            title: "Disk throughput",
            summary: format!("W {} · R {}", format_rate(now_w), format_rate(now_r)).into(),
            series: vec![
                Series { label: "Write", values: writes, colour: theme.accent, fill_alpha: 0.20 },
                Series { label: "Read", values: reads, colour: theme.code_keyword, fill_alpha: 0.14 },
            ],
            y_max: None,
            zoom_floor: false,
            binary_scale: true,
            min_ceiling: 4096.0,
            format_y: format_rate_f32,
            x_start: history_window_label(data.history.len(), data.config.clamped_sample_ms()),
            x_end: "now".into(),
            reference: None,
            height,
        },
        theme,
    )
}

/// Recent per-frame CPU draw times with a dashed 16.7 ms (60 Hz) frame-budget reference line.
pub(crate) fn frame_time_chart(data: &DeveloperData, height: f32, theme: &Theme) -> impl IntoElement {
    let values = data.frame_history_ms.clone();
    let now = values.last().copied().unwrap_or(data.ui.frames.last_draw_ms);
    let peak = values.iter().copied().fold(0.0f32, f32::max).max(now);
    let count = values.len();
    line_chart(
        ChartSpec {
            title: "Frame draw time",
            summary: format!("{now:.1} ms · max {peak:.1} ms").into(),
            series: vec![Series { label: "CPU draw", values, colour: theme.accent, fill_alpha: 0.20 }],
            y_max: None,
            zoom_floor: false,
            binary_scale: false,
            min_ceiling: 20.0,
            format_y: format_ms_f32,
            x_start: if count > 1 { format!("{count} frames") } else { "0 frames".into() }.into(),
            x_end: "latest".into(),
            reference: Some(ReferenceLine { value: 16.7, label: "16.7 ms (60 Hz)", colour: theme.warning }),
            height,
        },
        theme,
    )
}

fn history_window_label(samples: usize, sample_ms: u32) -> SharedString {
    if samples <= 1 {
        return "0s".into();
    }
    let secs = ((samples - 1) as u64 * sample_ms as u64) / 1000;
    if secs >= 60 {
        format!("-{}m {}s", secs / 60, secs % 60).into()
    } else {
        format!("-{secs}s").into()
    }
}

fn format_bytes_f32(value: f32) -> String {
    format_bytes(value.max(0.0).round() as u64)
}

fn format_rate_f32(value: f32) -> String {
    format_rate(value.max(0.0).round() as u64)
}

fn format_percent_f32(value: f32) -> String {
    format!("{:.0}%", value.max(0.0))
}

fn format_ms_f32(value: f32) -> String {
    format!("{:.0} ms", value.max(0.0))
}

pub(crate) fn pressure_ink(pressure: MemoryPressure, theme: &Theme) -> Hsla {
    match pressure {
        MemoryPressure::Normal => theme.text,
        MemoryPressure::Warning => theme.warning,
        MemoryPressure::Critical => theme.danger,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_clicks_within_window_unlock_and_timeout_resets() {
        let mut clicks = VersionClicks::default();
        let t0 = Instant::now();
        assert_eq!(clicks.tap(t0), UnlockStep::Silent);
        assert_eq!(clicks.tap(t0 + Duration::from_millis(200)), UnlockStep::Remaining(3));
        assert_eq!(clicks.tap(t0 + Duration::from_millis(400)), UnlockStep::Remaining(2));
        assert_eq!(clicks.tap(t0 + Duration::from_millis(600)), UnlockStep::Remaining(1));
        assert_eq!(clicks.tap(t0 + Duration::from_millis(800)), UnlockStep::Unlocked);

        // Next cycle after timeout resets to click 1 (silent).
        assert_eq!(clicks.tap(t0 + Duration::from_millis(900)), UnlockStep::Silent);
        assert_eq!(clicks.tap(t0 + Duration::from_millis(1000)), UnlockStep::Remaining(3));
        assert_eq!(clicks.tap(t0 + Duration::from_secs(10)), UnlockStep::Silent, "expired window resets");
    }
}
