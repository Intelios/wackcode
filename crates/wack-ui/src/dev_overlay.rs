//! Always-on-top floating Developer HUD pill and expandable 4-tab inspector.
//!
//! Painted on GPUI's overlay plane via `gpui::deferred(gpui::anchored()...)` with priority 5 so it
//! stays visible above every pane—including live native CEF Browser panes—while letting all mouse
//! and scroll input outside its own bounds pass straight through to the app.
//!
//! Draws strictly from [`Theme`] tokens and plain GPUI quads (zero `Path`s, zero raw colours).

use gpui::{
    Anchor, AnchoredPositionMode, AnyElement, Hsla, MouseButton, Pixels, SharedString, Size, anchored, deferred, div, point,
    prelude::*, px, relative,
};
use wack_core::{
    OverlayCorner, OverlayTab,
    diagnostics::{format_bytes, format_rate},
};

use crate::{
    actions::{
        ClearGpuCaches, CopyDiagnosticsReport, CycleDevOverlayCorner, OpenSettingsSection, RescanDevStorage, RevealDataFolder,
        SetDevOverlayTab, ToggleDevOverlay, ToggleDevOverlayExpanded,
    },
    dev_page::{DeveloperData, pressure_ink, quad_sparkline, recent_disk_event_row},
    icon::Icon,
    settings::Section,
    settings_kit::dispatch,
    shell::TITLE_STRIP_HEIGHT,
    tags::Tag,
    theme::Theme,
    tooltip::tip,
    typography::{Type, Typography},
};

const OVERLAY_WIDTH: f32 = 368.;
const EDGE_MARGIN: f32 = 14.;

/// Renders the floating Developer overlay anchored to the configured corner of `viewport`.
pub fn view(data: DeveloperData, viewport: Size<Pixels>, theme: &Theme) -> AnyElement {
    let top_y = TITLE_STRIP_HEIGHT + px(6.);
    let (anchor, pos) = match data.config.overlay_corner {
        OverlayCorner::TopRight => (Anchor::TopRight, point(viewport.width - px(EDGE_MARGIN), top_y)),
        OverlayCorner::BottomRight => (Anchor::BottomRight, point(viewport.width - px(EDGE_MARGIN), viewport.height - px(EDGE_MARGIN))),
        OverlayCorner::BottomLeft => (Anchor::BottomLeft, point(px(EDGE_MARGIN), viewport.height - px(EDGE_MARGIN))),
        OverlayCorner::TopLeft => (Anchor::TopLeft, point(px(EDGE_MARGIN), top_y)),
    };

    let content: AnyElement = if data.config.overlay_expanded {
        expanded_card(&data, theme).into_any_element()
    } else {
        compact_hud(&data, theme).into_any_element()
    };

    deferred(
        anchored()
            .position_mode(AnchoredPositionMode::Window)
            .anchor(anchor)
            .position(pos)
            .snap_to_window_with_margin(px(8.))
            .child(content),
    )
    .with_priority(5)
    .into_any_element()
}

/// Collapsed single-line HUD pill: RAM footprint, CPU %, Disk I/O rate, and draw rate / idle.
fn compact_hud(data: &DeveloperData, theme: &Theme) -> impl IntoElement {
    let totals = &data.process.totals;
    let io_bps = totals.disk_read_bps.saturating_add(totals.disk_write_bps);
    let ram_ink = pressure_ink(data.process.pressure, theme);
    let frame_text: SharedString = if data.ui.frames.idle {
        "Idle".into()
    } else {
        format!("{} fps", data.ui.frames.fps_1s).into()
    };
    let frame_ink = if data.ui.frames.idle {
        theme.success
    } else if data.ui.frames.p95_draw_ms > 16.7 {
        theme.warning
    } else {
        theme.accent_text
    };

    let sep = || div().typography(Type::Small).text_color(theme.text_faint).child("·");

    div()
        .id("dev-overlay")
        .occlude()
        .h(px(30.))
        .pl(px(10.))
        .pr(px(5.))
        .rounded_full()
        .bg(theme.raised)
        .border_1()
        .border_color(theme.border_strong)
        .shadow_md()
        .flex()
        .items_center()
        .gap(px(6.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .id("dev-overlay-expand")
                .flex()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .tooltip(tip("Expand Developer inspector"))
                .on_click(dispatch(ToggleDevOverlayExpanded))
                .child(Icon::Activity.view(px(13.), theme.accent_text))
                .child(hud_pair("RAM", format_bytes(totals.phys_footprint), ram_ink, theme))
                .child(sep())
                .child(hud_pair("CPU", format!("{:.1}%", totals.cpu_percent), theme.text, theme))
                .child(sep())
                .child(hud_pair("IO", format_rate(io_bps), theme.text_soft, theme))
                .child(sep())
                .child(div().typography(Type::Mono).text_color(frame_ink).child(frame_text))
                .child(div().pl(px(2.)).child(Icon::ChevronDown.view(px(12.), theme.text_dim)))
                .tag("dev-overlay-expand"),
        )
        .child(icon_btn("dev-overlay-close", Icon::Close, "Hide overlay (⌥⌘I)", ToggleDevOverlay, theme))
        .tag("dev-overlay")
}

fn hud_pair(label: &'static str, value: String, colour: Hsla, theme: &Theme) -> impl IntoElement {
    div()
        .flex()
        .items_baseline()
        .gap(px(4.))
        .child(div().typography(Type::Small).text_color(theme.text_faint).child(label))
        .child(div().typography(Type::Mono).text_color(colour).child(value))
}

/// Expanded 4-tab floating inspector card.
fn expanded_card(data: &DeveloperData, theme: &Theme) -> impl IntoElement {
    let tab = data.config.overlay_tab;
    let body: AnyElement = match tab {
        OverlayTab::Overview => tab_overview(data, theme).into_any_element(),
        OverlayTab::Memory => tab_memory(data, theme).into_any_element(),
        OverlayTab::Disk => tab_disk(data, theme).into_any_element(),
        OverlayTab::App => tab_app(data, theme).into_any_element(),
    };

    let version_pill = div()
        .h(px(18.))
        .px(px(6.))
        .rounded_full()
        .bg(theme.hover)
        .flex()
        .items_center()
        .typography(Type::Small)
        .text_color(theme.text_dim)
        .child(format!("v{} {}", data.version, data.build_label));

    let header = div()
        .px(px(12.))
        .py(px(8.))
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .gap(px(6.))
        .child(Icon::Activity.view(px(14.), theme.accent_text))
        .child(div().typography(Type::UiStrong).text_color(theme.text).child("Developer"))
        .child(version_pill)
        .child(div().flex_1())
        .child(icon_btn("dev-overlay-copy", Icon::Copy, "Copy redacted diagnostic report", CopyDiagnosticsReport, theme))
        .child(icon_btn("dev-overlay-corner", Icon::Window, "Move to next corner", CycleDevOverlayCorner, theme))
        .child(icon_btn(
            "dev-overlay-settings",
            Icon::Settings,
            "Open Settings › Developer",
            OpenSettingsSection { section: Section::Developer },
            theme,
        ))
        .child(icon_btn("dev-overlay-collapse", Icon::Minus, "Collapse to HUD pill", ToggleDevOverlayExpanded, theme))
        .child(icon_btn("dev-overlay-close", Icon::Close, "Hide overlay (⌥⌘I)", ToggleDevOverlay, theme));

    let tabs = div()
        .px(px(10.))
        .pt(px(8.))
        .pb(px(6.))
        .child(
            div()
                .w_full()
                .p(px(3.))
                .rounded_full()
                .bg(theme.hover)
                .flex()
                .gap(px(2.))
                .children(OverlayTab::ALL.into_iter().map(|item| {
                    let on = item == tab;
                    let tag = match item {
                        OverlayTab::Overview => "dev-tab-overview",
                        OverlayTab::Memory => "dev-tab-memory",
                        OverlayTab::Disk => "dev-tab-disk",
                        OverlayTab::App => "dev-tab-app",
                    };
                    div()
                        .id(tag)
                        .flex_1()
                        .h(px(24.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .typography(Type::Small)
                        .text_color(if on { theme.text } else { theme.text_dim })
                        .when(on, |pill| pill.font_weight(gpui::FontWeight::MEDIUM).bg(theme.raised).border_1().border_color(theme.border).shadow_sm())
                        .when(!on, |pill| pill.hover(|pill| pill.text_color(theme.text)))
                        .on_click(dispatch(SetDevOverlayTab { tab: item }))
                        .child(item.label())
                        .tag(tag)
                })),
        );

    div()
        .id("dev-overlay")
        .occlude()
        .w(px(OVERLAY_WIDTH))
        .rounded(px(14.))
        .bg(theme.raised)
        .border_1()
        .border_color(theme.border_strong)
        .shadow_lg()
        .overflow_hidden()
        .flex()
        .flex_col()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(header)
        .when_some(data.notice.clone(), |card, notice| {
            card.child(
                div()
                    .px(px(12.))
                    .py(px(5.))
                    .bg(theme.accent_wash)
                    .border_b_1()
                    .border_color(theme.accent_line)
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(Icon::Check.view(px(11.), theme.accent_text))
                    .child(div().typography(Type::Small).text_color(theme.text).child(notice)),
            )
        })
        .child(tabs)
        .child(
            div()
                .id("dev-overlay-body")
                .max_h(px(430.))
                .overflow_y_scroll()
                .px(px(12.))
                .pb(px(12.))
                .pt(px(4.))
                .child(body),
        )
        .tag("dev-overlay")
}

fn tab_overview(data: &DeveloperData, theme: &Theme) -> impl IntoElement {
    let totals = &data.process.totals;
    let f = &data.ui.frames;
    let s = &data.ui.subsystems;
    let io_bps = totals.disk_read_bps.saturating_add(totals.disk_write_bps);
    let mem_vals: Vec<f32> = data.history.iter().map(|p| p.footprint_bytes as f32).collect();
    let cpu_vals: Vec<f32> = data.history.iter().map(|p| p.cpu_percent).collect();

    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .gap(px(8.))
                .child(mini_tile(
                    "Footprint",
                    format_bytes(totals.phys_footprint),
                    format!("peak {}", format_bytes(totals.peak_footprint)),
                    pressure_ink(data.process.pressure, theme),
                    theme,
                ))
                .child(mini_tile(
                    "CPU (tree)",
                    format!("{:.1}%", totals.cpu_percent),
                    format!("{} thr · {} FD", totals.threads, totals.open_fds),
                    theme.text,
                    theme,
                )),
        )
        .child(
            div()
                .flex()
                .gap(px(8.))
                .child(mini_tile(
                    "Disk I/O",
                    format_rate(io_bps),
                    format!("R {} · W {}", format_bytes(totals.disk_read_bytes), format_bytes(totals.disk_write_bytes)),
                    theme.text,
                    theme,
                ))
                .child(mini_tile(
                    "Render",
                    if f.idle { format!("Idle ({} fps)", f.fps_1s) } else { format!("{} fps", f.fps_1s) },
                    format!("{:.1} ms · p95 {:.1} ms", f.last_draw_ms, f.p95_draw_ms),
                    if f.idle { theme.success } else { theme.accent_text },
                    theme,
                )),
        )
        .when(!mem_vals.is_empty(), |col| {
            col.child(
                div()
                    .w_full()
                    .flex()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(div().typography(Type::Small).text_color(theme.text_faint).child("RAM trend"))
                            .child(quad_sparkline(&mem_vals, 20, 24., true, theme.accent, theme)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(div().typography(Type::Small).text_color(theme.text_faint).child("CPU trend"))
                            .child(quad_sparkline(&cpu_vals, 20, 24., false, theme.code_keyword, theme)),
                    ),
            )
        })
        .child(
            div()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(9.))
                .bg(theme.window)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(kv_row("macOS pressure", data.process.pressure.label().into(), pressure_ink(data.process.pressure, theme), theme))
                .child(kv_row(
                    "Processes",
                    format!(
                        "{} total (CEF {}, child {})",
                        totals.process_count, data.process.groups.browser_count, data.process.groups.children_count
                    ),
                    theme.text_soft,
                    theme,
                ))
                .child(kv_row(
                    "Subsystems",
                    format!(
                        "{} sess · {} tabs · {} MCP · {} tex",
                        s.open_sessions,
                        s.browser_tabs,
                        s.mcp_connected,
                        data.ui.gpu_caches.total_textures()
                    ),
                    theme.text_soft,
                    theme,
                )),
        )
}

fn tab_memory(data: &DeveloperData, theme: &Theme) -> impl IntoElement {
    let p = &data.process;
    let total = p.totals.phys_footprint.max(1) as f32;
    let main_share = (p.groups.main_footprint as f32 / total).clamp(0.0, 1.0);
    let cef_share = (p.groups.browser_footprint as f32 / total).clamp(0.0, 1.0);
    let child_share = (p.groups.children_footprint as f32 / total).clamp(0.0, 1.0);

    let bar = div()
        .w_full()
        .h(px(7.))
        .rounded_full()
        .bg(theme.hover)
        .overflow_hidden()
        .flex()
        .when(main_share > 0.005, |b| b.child(div().h_full().w(relative(main_share)).bg(theme.accent)))
        .when(cef_share > 0.005, |b| b.child(div().h_full().w(relative(cef_share)).bg(theme.code_keyword)))
        .when(child_share > 0.005, |b| b.child(div().h_full().w(relative(child_share)).bg(theme.warning)));

    let mut list = div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(div().typography(Type::Small).text_color(theme.text_faint).child("Live process tree"));

    let mut all_procs = vec![(&p.main, true)];
    for child in p.children.iter().take(9) {
        all_procs.push((child, false));
    }
    for (proc, is_main) in all_procs {
        list = list.child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().flex_none().size(px(6.)).rounded_full().bg(if is_main {
                    theme.accent
                } else if proc.role.is_browser() {
                    theme.code_keyword
                } else {
                    theme.warning
                }))
                .child(div().flex_1().min_w_0().truncate().typography(Type::Small).text_color(theme.text_soft).child(proc.name.clone()))
                .child(div().typography(Type::Mono).text_color(theme.text_faint).child(format!("#{}", proc.pid)))
                .child(div().w(px(64.)).text_right().typography(Type::Mono).text_color(theme.text).child(format_bytes(proc.phys_footprint)))
                .child(div().w(px(44.)).text_right().typography(Type::Mono).text_color(theme.text_dim).child(format!("{:.1}%", proc.cpu_percent))),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(bar)
        .child(
            div()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(9.))
                .bg(theme.window)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(kv_row("Main app", format!("{} ({:.1}%)", format_bytes(p.groups.main_footprint), p.groups.main_cpu), theme.accent_text, theme))
                .child(kv_row(
                    "Browser (CEF)",
                    format!("{} · {} proc", format_bytes(p.groups.browser_footprint), p.groups.browser_count),
                    theme.text_soft,
                    theme,
                ))
                .child(kv_row(
                    "Children",
                    format!("{} · {} proc", format_bytes(p.groups.children_footprint), p.groups.children_count),
                    theme.text_soft,
                    theme,
                ))
                .child(kv_row(
                    "RSS / Peak",
                    format!("{} / {}", format_bytes(p.totals.resident_size), format_bytes(p.totals.peak_footprint)),
                    theme.text_dim,
                    theme,
                ))
                .child(kv_row(
                    "Threads / FDs / Wake",
                    format!("{} / {} / {:.0}/s", p.totals.threads, p.totals.open_fds, p.totals.wakeups_per_sec),
                    theme.text_dim,
                    theme,
                )),
        )
        .child(list)
}

fn tab_disk(data: &DeveloperData, theme: &Theme) -> impl IntoElement {
    let totals = &data.process.totals;
    let storage_card = {
        let mut box_el = div()
            .px(px(10.))
            .py(px(8.))
            .rounded(px(9.))
            .bg(theme.window)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().flex_1().typography(Type::Small).text_color(theme.text_soft).child(match &data.storage {
                        Some(s) => format!("v3/ storage · {}", format_bytes(s.total_bytes)),
                        None => "v3/ storage".into(),
                    }))
                    .child(small_action("dev-overlay-rescan", if data.storage_scanning { "…" } else { "Rescan" }, RescanDevStorage, theme))
                    .child(small_action("dev-overlay-reveal", "Reveal", RevealDataFolder, theme)),
            );
        if let Some(storage) = &data.storage {
            for area in storage.areas.iter().take(5) {
                box_el = box_el.child(kv_row_str(&area.label, format!("{} ({})", format_bytes(area.bytes), area.files), theme.text_dim, theme));
            }
        }
        box_el
    };

    let active_cats: Vec<_> = data.disk_io.categories.iter().filter(|c| c.calls > 0).collect();
    let mut calls_box = div()
        .px(px(10.))
        .py(px(8.))
        .rounded(px(9.))
        .bg(theme.window)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(div().typography(Type::Small).text_color(theme.text_faint).child(format!("App disk calls ({} total)", data.disk_io.total_calls)));

    if active_cats.is_empty() {
        calls_box = calls_box.child(div().typography(Type::Small).text_color(theme.text_dim).child("None recorded yet."));
    } else {
        for cat in active_cats.into_iter().take(6) {
            calls_box = calls_box.child(kv_row_str(
                cat.category.label(),
                format!("{}× · {} · {:.1}ms", cat.calls, format_bytes(cat.bytes), cat.max_us as f64 / 1000.0),
                theme.text_soft,
                theme,
            ));
        }
    }

    let recent_box = (!data.disk_io.recent.is_empty()).then(|| {
        let mut col = div().flex().flex_col().gap(px(3.)).child(div().typography(Type::Small).text_color(theme.text_faint).child("Recent calls"));
        for event in data.disk_io.recent.iter().take(5) {
            col = col.child(recent_disk_event_row(event, theme));
        }
        col
    });

    div()
        .flex()
        .flex_col()
        .gap(px(9.))
        .child(
            div()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(9.))
                .bg(theme.window)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(kv_row("OS Read", format!("{} ({})", format_bytes(totals.disk_read_bytes), format_rate(totals.disk_read_bps)), theme.text, theme))
                .child(kv_row("OS Written", format!("{} ({})", format_bytes(totals.disk_write_bytes), format_rate(totals.disk_write_bps)), theme.text, theme))
                .child(kv_row(
                    "Logical writes",
                    format!("{} ({})", format_bytes(totals.logical_write_bytes), format_rate(totals.logical_write_bps)),
                    theme.text_dim,
                    theme,
                )),
        )
        .child(storage_card)
        .child(calls_box)
        .children(recent_box)
}

fn tab_app(data: &DeveloperData, theme: &Theme) -> impl IntoElement {
    let f = &data.ui.frames;
    let g = &data.ui.gpu_caches;
    let s = &data.ui.subsystems;

    div()
        .flex()
        .flex_col()
        .gap(px(9.))
        .child(
            div()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(9.))
                .bg(theme.window)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().typography(Type::Small).text_color(theme.text_faint).child("Render & window"))
                .child(kv_row(
                    "Draw rate",
                    if f.idle { format!("Idle ({} fps)", f.fps_1s) } else { format!("{} fps", f.fps_1s) },
                    if f.idle { theme.success } else { theme.accent_text },
                    theme,
                ))
                .child(kv_row(
                    "CPU draw",
                    format!("{:.2} ms · avg {:.2} · p95 {:.2}", f.last_draw_ms, f.avg_draw_ms, f.p95_draw_ms),
                    theme.text_soft,
                    theme,
                ))
                .child(kv_row(
                    "Slow / late",
                    format!("{} / {} · {} drawables", f.slow_16ms, f.late_25ms, f.drawables.map_or_else(|| "n/a".into(), |n| n.to_string())),
                    if f.late_25ms > 0 { theme.warning } else { theme.text_dim },
                    theme,
                ))
                .child(kv_row(
                    "Window",
                    format!("{}×{} @{:.1}x · {} ({})", data.ui.window_width, data.ui.window_height, data.ui.scale_factor, data.ui.theme, data.ui.appearance),
                    theme.text_dim,
                    theme,
                )),
        )
        .child(
            div()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(9.))
                .bg(theme.window)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .child(div().flex_1().typography(Type::Small).text_color(theme.text_faint).child(format!("GPU caches ({} textures)", g.total_textures())))
                        .child(small_action("dev-overlay-clear-gpu", "Clear", ClearGpuCaches, theme)),
                )
                .child(kv_row("Canvas / Backdrops", format!("{}/{} · {}/{}", g.canvas_images, g.canvas_capacity, g.backdrop_images, g.backdrop_capacity), theme.text_soft, theme))
                .child(kv_row("Pictures (t/f)", format!("{} / {} (cap {})", g.picture_thumbs, g.picture_full, g.picture_capacity), theme.text_soft, theme))
                .child(kv_row("Backdrop baked/vib", format!("{} / {} · rings {}/{}", g.backdrop_baked, g.backdrop_vibrant, g.rings, g.rings_capacity), theme.text_dim, theme)),
        )
        .child(
            div()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(9.))
                .bg(theme.window)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().typography(Type::Small).text_color(theme.text_faint).child("Subsystems"))
                .child(kv_row("Sessions", format!("{} open · {} items · {} active runs", s.open_sessions, s.transcript_items, s.active_runs), theme.text_soft, theme))
                .child(kv_row("Browser (CEF)", format!("{} · {} tabs ({} pages)", s.browser_phase, s.browser_tabs, s.browser_pages), theme.text_soft, theme))
                .child(kv_row("MCP Hub", format!("{} on · {} conn · {} err", s.mcp_connected, s.mcp_connecting, s.mcp_failed), if s.mcp_failed > 0 { theme.warning } else { theme.text_soft }, theme))
                .child(kv_row("Terminals / Cmd", format!("{} term · {} active cmd", s.terminals, s.active_commands), theme.text_dim, theme))
                .child(kv_row("Tasks / Sub-agents", format!("{} / {} tasks · {} / {} sub", s.running_tasks, s.total_tasks, s.active_subagents, s.total_subagents), theme.text_dim, theme))
                .child(kv_row("Canvases / Ledger", format!("{} canvases · usage {}", s.canvases, if s.usage_enabled { "on" } else { "off" }), theme.text_dim, theme)),
        )
}

fn mini_tile(label: &'static str, value: String, sub: String, colour: Hsla, theme: &Theme) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .px(px(9.))
        .py(px(7.))
        .rounded(px(9.))
        .bg(theme.window)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(div().typography(Type::Small).text_color(theme.text_faint).child(label))
        .child(div().typography(Type::Mono).text_color(colour).truncate().child(value))
        .child(div().typography(Type::Small).text_color(theme.text_dim).truncate().child(sub))
}

fn kv_row(label: &'static str, value: String, value_colour: Hsla, theme: &Theme) -> impl IntoElement {
    kv_row_str(label, value, value_colour, theme)
}

fn kv_row_str(label: &str, value: String, value_colour: Hsla, theme: &Theme) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(div().flex_none().typography(Type::Small).text_color(theme.text_dim).child(label.to_string()))
        .child(div().flex_1().min_w_0().text_right().truncate().typography(Type::Mono).text_color(value_colour).child(value))
}

fn small_action(id: &'static str, label: &'static str, action: impl gpui::Action, theme: &Theme) -> impl IntoElement {
    div()
        .id(id)
        .h(px(20.))
        .px(px(8.))
        .rounded_full()
        .border_1()
        .border_color(theme.border_strong)
        .hover(|btn| btn.bg(theme.hover))
        .cursor_pointer()
        .flex()
        .items_center()
        .typography(Type::Small)
        .text_color(theme.text_soft)
        .on_click(dispatch(action))
        .child(label)
        .tag(id)
}

fn icon_btn(id: &'static str, icon: Icon, label: &'static str, action: impl gpui::Action, theme: &Theme) -> impl IntoElement {
    div()
        .id(id)
        .flex_none()
        .size(px(22.))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|btn| btn.bg(theme.hover))
        .tooltip(tip(label))
        .on_click(dispatch(action))
        .child(icon.view(px(12.), theme.text_dim))
        .tag(id)
}
