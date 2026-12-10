//! How many frames the window keeps in flight.
//!
//! zui gives a window's Metal layer two drawables: one on screen and one being drawn. With two, a
//! frame can only start once the one before it is on screen, so when the CPU's draw and the GPU's
//! work together run past one refresh, the next frame waits a whole refresh and motion drops to
//! half rate in bursts. A third lets the CPU draw the next frame while the GPU and the window
//! server finish the last, as Zed does, for one more window-sized surface (about 28 MB at
//! 1680×1050, 2x). On an M1 it cut late frames while scrolling by about a quarter (2026-11-27);
//! the rest was the GPU's own cost (docs/gpui.md, Costs worth knowing).
//!
//! Invariants:
//! - Call [`keep_three`] once the window has its view. GPUI sets the count only when it makes
//!   the layer, so nothing later puts it back.
//! - Only the main window's layer is changed; the browser's overlay plane keeps its own.

use std::{
    cell::RefCell,
    collections::VecDeque,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use gpui::Window;
use objc2::runtime::AnyObject;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use wack_core::diagnostics::FrameSnapshot;

/// Lets the window's Metal layer hold three drawables instead of GPUI's two.
pub fn keep_three(window: &Window) {
    // SAFETY: `layer` is the window's live CAMetalLayer, and the count is an NSUInteger in 2...3.
    with_layer(window, |layer| unsafe {
        let _: () = objc2::msg_send![layer, setMaximumDrawableCount: 3usize];
    });
}

/// How many drawables the window's Metal layer holds, for the automation socket and Developer
/// diagnostics.
pub fn drawables(window: &Window) -> Option<usize> {
    // SAFETY: `layer` is the window's live CAMetalLayer.
    with_layer(window, |layer| unsafe { objc2::msg_send![layer, maximumDrawableCount] })
}

// ---------------------------------------------------------------------------
// On-demand release-safe frame monitor (zero idle overhead when inactive)
// ---------------------------------------------------------------------------

const MAX_SAMPLES: usize = 120;

static MONITORING: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct Monitor {
    started: Option<Instant>,
    samples: VecDeque<(Instant, Duration)>,
    total_frames: u64,
    slow_16ms: u32,
    late_25ms: u32,
}

thread_local! {
    static MONITOR: RefCell<Monitor> = RefCell::new(Monitor::default());
}

/// Turns the on-demand frame monitor on or off. Off means `begin_frame` / `end_frame` do a single
/// relaxed atomic check and return immediately.
pub fn set_monitoring(active: bool) {
    let was = MONITORING.swap(active, Ordering::Relaxed);
    if !was && active {
        MONITOR.with(|monitor| *monitor.borrow_mut() = Monitor::default());
    }
}

/// Called at the top of `Shell::render`.
pub fn begin_frame() {
    if !MONITORING.load(Ordering::Relaxed) {
        return;
    }
    MONITOR.with(|monitor| {
        monitor.borrow_mut().started = Some(Instant::now());
    });
}

/// Called from the root's paint pass at the end of `Shell::render`.
pub fn end_frame(_window: &mut Window) {
    if !MONITORING.load(Ordering::Relaxed) {
        return;
    }
    let now = Instant::now();
    MONITOR.with(|monitor| {
        let mut m = monitor.borrow_mut();
        let Some(started) = m.started.take() else { return };
        let dur = now.saturating_duration_since(started);
        m.record(now, dur);
    });
}

impl Monitor {
    fn record(&mut self, at: Instant, duration: Duration) {
        if self.samples.len() >= MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((at, duration));
        self.total_frames = self.total_frames.saturating_add(1);
        let ms = duration.as_secs_f32() * 1000.0;
        if ms > 16.7 {
            self.slow_16ms = self.slow_16ms.saturating_add(1);
        }
        if ms > 25.0 {
            self.late_25ms = self.late_25ms.saturating_add(1);
        }
    }

    fn snapshot(&self, now: Instant, drawables: Option<usize>) -> FrameSnapshot {
        let cutoff = now.checked_sub(Duration::from_secs(1));
        let fps_1s = self
            .samples
            .iter()
            .filter(|(at, _)| cutoff.is_none_or(|c| *at >= c))
            .count() as u32;
        let mut ms_list: Vec<f32> = self.samples.iter().map(|(_, d)| d.as_secs_f32() * 1000.0).collect();
        let last_draw_ms = ms_list.last().copied().unwrap_or(0.0);
        let avg_draw_ms = if ms_list.is_empty() { 0.0 } else { ms_list.iter().sum::<f32>() / ms_list.len() as f32 };
        let max_draw_ms = ms_list.iter().copied().fold(0.0f32, f32::max);
        ms_list.sort_by(f32::total_cmp);
        let p95_draw_ms = if ms_list.is_empty() {
            0.0
        } else {
            let idx = ((ms_list.len() as f32 * 0.95).ceil() as usize).saturating_sub(1).min(ms_list.len() - 1);
            ms_list[idx]
        };
        FrameSnapshot {
            fps_1s,
            // GPUI draws on demand; at most 2 frames/s is just the overlay's own calm refresh tick.
            idle: fps_1s <= 2,
            last_draw_ms,
            avg_draw_ms,
            p95_draw_ms,
            max_draw_ms,
            slow_16ms: self.slow_16ms,
            late_25ms: self.late_25ms,
            total_frames: self.total_frames,
            drawables,
        }
    }
}

/// Live frame timing & Metal drawable snapshot for Developer diagnostics.
pub fn snapshot(window: Option<&Window>) -> FrameSnapshot {
    let drawables = window.and_then(drawables);
    let now = Instant::now();
    MONITOR.with(|monitor| monitor.borrow().snapshot(now, drawables))
}

/// Recent per-frame CPU draw times in milliseconds (oldest first), for Developer frame graphs.
pub fn recent_draw_ms(limit: usize) -> Vec<f32> {
    MONITOR.with(|monitor| {
        let samples = &monitor.borrow().samples;
        let skip = samples.len().saturating_sub(limit);
        samples.iter().skip(skip).map(|(_, d)| d.as_secs_f32() * 1000.0).collect()
    })
}

fn with_layer<R>(window: &Window, act: impl FnOnce(&AnyObject) -> R) -> Option<R> {
    let RawWindowHandle::AppKit(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw() else { return None };
    // SAFETY: `ns_view` is the window's live content view, whose backing layer GPUI sets to its
    // CAMetalLayer (`setLayer:` in gpui_macos); `layer` is an NSView selector. The layer is asked
    // whether it takes CAMetalLayer's selectors before the caller sends them (the Metal HUD, for
    // one, puts a layer of its own class there).
    unsafe {
        let view = &*(handle.ns_view.as_ptr() as *const AnyObject);
        let layer: *const AnyObject = objc2::msg_send![view, layer];
        let layer = layer.as_ref()?;
        let metal: bool = objc2::msg_send![layer, respondsToSelector: objc2::sel!(setMaximumDrawableCount:)];
        metal.then(|| act(layer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_monitor_computes_fps_p95_slow_late_and_idle() {
        let mut monitor = Monitor::default();
        let base = Instant::now();
        // 10 frames within the last second, including one slow (18 ms) and one late (30 ms).
        for i in 0..8 {
            monitor.record(base + Duration::from_millis(i * 50), Duration::from_millis(2));
        }
        monitor.record(base + Duration::from_millis(450), Duration::from_millis(18));
        monitor.record(base + Duration::from_millis(500), Duration::from_millis(30));

        let snap = monitor.snapshot(base + Duration::from_millis(600), Some(3));
        assert_eq!(snap.fps_1s, 10);
        assert!(!snap.idle);
        assert_eq!(snap.total_frames, 10);
        assert_eq!(snap.slow_16ms, 2);
        assert_eq!(snap.late_25ms, 1);
        assert_eq!(snap.drawables, Some(3));
        assert!((snap.last_draw_ms - 30.0).abs() < 0.01);
        assert!((snap.max_draw_ms - 30.0).abs() < 0.01);
        assert!(snap.p95_draw_ms >= 18.0);

        // Two seconds later with no new frames: reported as idle.
        let idle = monitor.snapshot(base + Duration::from_secs(3), Some(3));
        assert_eq!(idle.fps_1s, 0);
        assert!(idle.idle);
    }
}

