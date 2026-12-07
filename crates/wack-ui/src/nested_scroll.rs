//! A scroll area inside the transcript (an opened thought, a file that was read, a command's
//! output) keeps the wheel to itself, as nested scroll views do on macOS.
//!
//! GPUI's scroll areas never stop a wheel event, and the transcript's list handles it before the
//! area under the pointer does, so without this both would scroll at once: reading back through
//! a long thought would send the chat flying. Instead a trackpad gesture belongs to whatever it
//! began over: one that starts over a scrollable area scrolls only that area, to its ends and no
//! further (momentum included), and one that starts over the chat scrolls only the chat, even as
//! an area passes under the pointer. A wheel mouse, which has no gestures, scrolls the area while
//! it can move and the chat once it reaches an end.
//!
//! [`capture`] is laid over the area, sharing its [`ScrollHandle`]; the area itself keeps
//! `overflow_y_scroll` and `track_scroll` for its layout, but its own wheel handling never runs.

use std::{cell::Cell, rc::Rc};

use gpui::{
    DispatchPhase, HitboxBehavior, IntoElement, ScrollDelta, ScrollHandle, ScrollWheelEvent, SharedString, Styled, TouchPhase, point, px,
};

thread_local! {
    /// The area the trackpad gesture under way belongs to, by its key's hash; `None` while it
    /// belongs to the chat.
    static OWNER: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Called after the area scrolled by a wheel: the distance (positive is up, towards its start)
/// and whether it is now at its end.
pub type Scrolled = Rc<dyn Fn(f32, bool)>;

/// The wheel catcher for the scroll area `handle` tracks, called `key`; lay it over the area,
/// filling the same bounds (`absolute` and `size_full` in a `relative` parent that holds both).
pub fn capture(key: &SharedString, handle: ScrollHandle, scrolled: Option<Scrolled>) -> impl IntoElement {
    let id = {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        hasher.finish()
    };
    gpui::canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            let handle = handle.clone();
            let scrolled = scrolled.clone();
            window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, cx| {
                let over = hitbox.should_handle_scroll(window);
                let max = f32::from(handle.max_offset().y).max(0.);
                if phase == DispatchPhase::Bubble {
                    // The chat has had the event; the area under the pointer must not take it too.
                    if over {
                        cx.stop_propagation();
                    }
                    return;
                }
                if event.touch_phase == TouchPhase::Started {
                    OWNER.with(|owner| {
                        if over && max > 0.5 {
                            owner.set(Some(id));
                        } else if owner.get() == Some(id) {
                            owner.set(None);
                        }
                    });
                }
                let owned = OWNER.with(|owner| owner.get() == Some(id));
                let dy = f32::from(event.delta.pixel_delta(px(18.)).y);
                let offset = handle.offset();
                let target = (f32::from(offset.y) + dy).clamp(-max, 0.);
                let moves = (target - f32::from(offset.y)).abs() > 0.01;
                let wheel = matches!(event.delta, ScrollDelta::Lines(_));
                if !(owned || (wheel && over && moves)) {
                    return;
                }
                if moves {
                    handle.set_offset(point(offset.x, px(target)));
                    window.refresh();
                }
                if let Some(scrolled) = &scrolled {
                    scrolled(dy, -target >= max - 4.);
                }
                cx.stop_propagation();
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}
