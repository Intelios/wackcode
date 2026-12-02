//! The transcript's rail: version 2's timeline, down the chat's right edge, outside the column.
//!
//! - A hairline track whose lit part runs from the top to where the reader is, a tick for each of
//!   the user's messages (its words on hover, a click goes there), and at its foot a small node
//!   that takes the chat to its end, lit in the accent while the reader is away from it.
//! - Pressing anywhere on the rail and dragging scrubs through the chat.
//! - It rests faint and wakes under the pointer. It shows only once the chat is longer than the
//!   window.
//!
//! The rail measures the chat in items, not points. GPUI's list knows the height only of what it
//! has drawn, so a chat opened at its end knows nothing of the turns above; counted in points the
//! rail would lurch as they were measured. Counted in items, with the position inside the item at
//! the top of the view in points, it moves steadily and its ticks hold still. Where the chat ends
//! is remembered from the last time the reader was there ([`Memory`]), since the top of the view
//! at the end is only known from there.

use std::{cell::Cell, rc::Rc};

use gpui::{
    AnyElement, Bounds, Hsla, ListOffset, ListState, MouseButton, MouseMoveEvent, MouseUpEvent, Pixels, SharedString, div, prelude::*, px, relative,
};

use crate::{tags::Tag, theme::Theme, transcript::Item};

/// The rail's width, its track's inset from its left, and the room its end node keeps.
pub const WIDTH: f32 = 16.;
const TRACK_X: f32 = 7.;
const END: f32 = 16.;

/// What a chat's rail remembers between frames: where its end was, in items, and how many items
/// there were then; whether it is being scrubbed; and where its track was drawn.
#[derive(Default)]
pub struct Memory {
    end: Cell<Option<(f32, usize)>>,
    scrubbing: Cell<bool>,
    track: Cell<Option<Bounds<Pixels>>>,
}

/// Where the reader is, and the user's messages along the way.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    /// How far through the chat the top of the view is, 0 to 1.
    pub fraction: f32,
    pub at_end: bool,
    pub ticks: Vec<Tick>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tick {
    /// Where along the rail, 0 to 1.
    pub at: f32,
    /// The item it stands for.
    pub index: usize,
    pub words: SharedString,
    /// The message the reader is under now.
    pub current: bool,
}

/// The user's messages among `items`: where each is and its first words.
pub fn prompts(items: &[Item]) -> Vec<(usize, SharedString)> {
    items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            Item::Prompt { text, command, .. } => {
                let words = match command {
                    Some(command) => format!("{} {}", command.name, command.args),
                    None => text.to_string(),
                };
                let line = words.lines().find(|line| !line.trim().is_empty()).unwrap_or("").trim().to_string();
                let line = if line.chars().count() > 72 { format!("{}…", line.chars().take(71).collect::<String>().trim_end()) } else { line };
                Some((index, SharedString::from(if line.is_empty() { "A picture".to_string() } else { line })))
            }
            _ => None,
        })
        .collect()
}

/// The reading for a chat at `top` items from its start (whole items plus the part of the one at
/// the top of the view), whose end is at `end` items; `None` once it is at its end.
pub fn reading_at(top: Option<f32>, end: f32, prompts: &[(usize, SharedString)]) -> Reading {
    let end = end.max(1.);
    let fraction = top.map_or(1., |top| (top / end).clamp(0., 1.));
    let at_end = top.is_none();
    // The message the reader is under: the last one at or above the top of the view.
    let reached = top.unwrap_or(f32::MAX);
    let current = prompts.iter().rposition(|(index, _)| *index as f32 <= reached + 0.001);
    let ticks = prompts
        .iter()
        .enumerate()
        .map(|(place, (index, words))| Tick { at: (*index as f32 / end).clamp(0., 1.), index: *index, words: words.clone(), current: Some(place) == current })
        .collect();
    Reading { fraction, at_end, ticks }
}

/// Where a top-aligned, tail-following transcript list stands relative to its viewport, accounting
/// for vertical list padding (`pt + pb`) that GPUI's `max_offset_for_scrollbar` omits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollStatus {
    /// Maximum scroll offset in points (`> 1.0` when the list overflows).
    pub max: f32,
    /// Current scroll offset in points, clamped to `0.0..=max`.
    pub scrolled: f32,
    /// Whether the list is at its end (or fits entirely in the viewport).
    pub at_end: bool,
}

/// Computes scroll status for a transcript list with total vertical `padding` (`pt + pb`).
pub fn scroll_status(list: &ListState, count: usize, padding: Pixels) -> ScrollStatus {
    let viewport = f32::from(list.viewport_bounds().size.height);
    let content = f32::from(list.offset_for_item(count));
    let raw_scrolled = -f32::from(list.scroll_px_offset_for_scrollbar().y);
    let item_ix = list.logical_scroll_top().item_ix;
    scroll_status_from(count, viewport, content, f32::from(padding), raw_scrolled, item_ix, list.is_following_tail())
}

fn scroll_status_from(
    count: usize,
    viewport: f32,
    content: f32,
    padding: f32,
    raw_scrolled: f32,
    item_ix: usize,
    following_tail: bool,
) -> ScrollStatus {
    if count == 0 || viewport <= 0. {
        return ScrollStatus { max: 0., scrolled: 0., at_end: true };
    }
    let max = (content + padding - viewport).max(0.);
    if max <= 1. {
        return ScrollStatus { max: 0., scrolled: 0., at_end: true };
    }
    // Staying within 1pt of `max` handles the single frame after a wheel scroll lands on the foot
    // before `layout_items` re-engages `FollowMode::Tail`, while rejecting `raw_scrolled > max + 1`
    // avoids a false positive if a trailing splice temporarily shrank measured content height.
    let reached_end = raw_scrolled >= max - 1. && raw_scrolled <= max + 1.;
    let at_end = following_tail || item_ix >= count || reached_end;
    let scrolled = if at_end { max } else { raw_scrolled.clamp(0., max) };
    ScrollStatus { max, scrolled, at_end }
}

/// The reading of a live chat from its list, or `None` while the whole chat fits the window.
/// `padding` is the list's total vertical padding (`pt + pb`).
pub fn read(list: &ListState, items: &[Item], padding: Pixels, memory: &Memory) -> Option<Reading> {
    let count = items.len();
    let status = scroll_status(list, count, padding);
    if status.max <= 1. {
        return None;
    }
    let top = top_in_items(list, count, status.scrolled);
    if status.at_end && (list.is_following_tail() || list.logical_scroll_top().item_ix < count) {
        memory.end.set(Some((top, count)));
    }
    // Away from the end, the end has moved on by however many items came since.
    let end = match memory.end.get() {
        Some((end, then)) => end + count.saturating_sub(then) as f32,
        None => (count.saturating_sub(1)) as f32,
    };
    Some(reading_at((!status.at_end).then_some(top), end, &prompts(items)))
}

/// Where `scrolled` points down the list's measured content falls, in items.
fn top_in_items(list: &ListState, count: usize, scrolled: f32) -> f32 {
    let offset = |index: usize| f32::from(list.offset_for_item(index));
    // The last item starting at or above the point.
    let (mut low, mut high) = (0usize, count);
    while low + 1 < high {
        let middle = (low + high) / 2;
        if offset(middle) <= scrolled {
            low = middle;
        } else {
            high = middle;
        }
    }
    let height = offset(low + 1) - offset(low);
    let within = if height > 0. { ((scrolled - offset(low)) / height).clamp(0., 1.) } else { 0. };
    low as f32 + within
}

/// Takes the chat to `fraction` of the way through it.
fn scrub_to(list: &ListState, memory: &Memory, count: usize, fraction: f32) {
    if fraction >= 0.995 {
        crate::chat::follow_tail(list);
        return;
    }
    let end = match memory.end.get() {
        Some((end, then)) => end + count.saturating_sub(then) as f32,
        None => count.saturating_sub(1) as f32,
    };
    let target = (fraction.max(0.) * end).max(0.);
    let index = (target.floor() as usize).min(count.saturating_sub(1));
    let height = f32::from(list.offset_for_item(index + 1)) - f32::from(list.offset_for_item(index));
    list.scroll_to(ListOffset { item_ix: index, offset_in_item: px((target - index as f32) * height.max(0.)) });
}

/// The rail for `reading`. `list` is the chat's own, for jumping and scrubbing; without one (a
/// scene) it only shows.
pub fn view(reading: Reading, list: Option<ListState>, count: usize, memory: Rc<Memory>, theme: &Theme) -> AnyElement {
    let lit = Hsla { a: theme.text_dim.a * 0.75, ..theme.text_dim };
    let mut track = div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom(px(END))
        .child(div().absolute().top_0().bottom_0().left(px(TRACK_X)).w(px(2.)).rounded(px(1.)).bg(theme.border))
        .child(div().absolute().top_0().left(px(TRACK_X)).w(px(2.)).h(relative(reading.fraction)).rounded(px(1.)).bg(lit));
    for tick in &reading.ticks {
        let index = tick.index;
        let jump = list.clone();
        let (width, colour) = if tick.current { (9., theme.text_dim) } else { (6., theme.text_faint) };
        track = track.child(
            div()
                .id(SharedString::from(format!("rail-tick-{index}")))
                .absolute()
                .top(relative(tick.at))
                .mt(px(-7.))
                .right_0()
                .w(px(WIDTH))
                .h(px(14.))
                .cursor_pointer()
                .group("rail-tick")
                .tooltip(crate::tooltip::tip(tick.words.clone()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, _| {
                    if let Some(list) = &jump {
                        list.scroll_to(ListOffset { item_ix: index, offset_in_item: px(0.) });
                        window.refresh();
                    }
                })
                .child(
                    div()
                        .absolute()
                        .top(px(6.))
                        .right(px(5.))
                        .h(px(2.))
                        .w(px(width))
                        .rounded(px(1.))
                        .bg(colour)
                        .group_hover("rail-tick", |bar| bar.w(px(9.)).bg(theme.text_soft)),
                ),
        );
    }
    let end_list = list.clone();
    let away = !reading.at_end;
    let end = div()
        .id("rail-end")
        .absolute()
        .bottom_0()
        .left(px(0.))
        .size(px(END))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .tooltip(crate::tooltip::tip("Jump to latest"))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, _| {
            if let Some(list) = &end_list {
                crate::chat::follow_tail(list);
                window.refresh();
            }
        })
        .child(
            div()
                .size(px(9.))
                .rounded_full()
                .border_1()
                .map(|node| if away { node.bg(theme.accent).border_color(theme.accent) } else { node.bg(theme.raised).border_color(theme.border_strong) }),
        )
        .tag("rail-end");

    // Scrubbing: a press on the rail goes there, and dragging follows the pointer until it lets go,
    // wherever the pointer wanders.
    let scrub = {
        let memory = memory.clone();
        let list = list.clone();
        gpui::canvas(
            move |bounds, _, _| bounds,
            move |bounds, _, window, _| {
                memory.track.set(Some(bounds));
                let Some(list) = list.clone() else { return };
                let moved = memory.clone();
                let scrolled = list.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, _, window, _| {
                    if !moved.scrubbing.get() {
                        return;
                    }
                    if event.pressed_button != Some(MouseButton::Left) {
                        moved.scrubbing.set(false);
                        return;
                    }
                    if let Some(track) = moved.track.get() {
                        let fraction = f32::from(event.position.y - track.top()) / f32::from(track.size.height).max(1.);
                        scrub_to(&scrolled, &moved, count, fraction);
                        window.refresh();
                    }
                });
                let released = memory.clone();
                window.on_mouse_event(move |_: &MouseUpEvent, _, _, _| released.scrubbing.set(false));
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom(px(END))
    };
    let pressed = memory.clone();
    let press_list = list.clone();
    let scrubbing = memory.scrubbing.get();
    div()
        .id("rail")
        .absolute()
        .top_0()
        .bottom_0()
        .right_0()
        .w(px(WIDTH))
        .opacity(if scrubbing { 1. } else { 0.55 })
        .hover(|rail| rail.opacity(1.))
        .on_mouse_down(MouseButton::Left, move |event, window, cx| {
            cx.stop_propagation();
            let Some(list) = &press_list else { return };
            pressed.scrubbing.set(true);
            if let Some(track) = pressed.track.get() {
                let fraction = f32::from(event.position.y - track.top()) / f32::from(track.size.height).max(1.);
                scrub_to(list, &pressed, count, fraction);
                window.refresh();
            }
        })
        .child(scrub)
        .child(track)
        .child(end)
        .tag("rail")
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt_at(index: usize) -> (usize, SharedString) {
        (index, format!("message at {index}").into())
    }

    #[test]
    fn the_rail_lights_to_the_reader_and_ticks_mark_each_message() {
        let prompts = [prompt_at(0), prompt_at(10), prompt_at(20)];
        let reading = reading_at(Some(12.5), 25., &prompts);
        assert!((reading.fraction - 0.5).abs() < 1e-4);
        assert!(!reading.at_end);
        assert_eq!(reading.ticks.iter().map(|tick| tick.at).collect::<Vec<_>>(), vec![0., 0.4, 0.8]);
        assert_eq!(reading.ticks.iter().map(|tick| tick.current).collect::<Vec<_>>(), vec![false, true, false], "under the second message");
    }

    #[test]
    fn at_the_end_the_rail_is_lit_whole_and_the_last_message_is_current() {
        let prompts = [prompt_at(0), prompt_at(10)];
        let reading = reading_at(None, 12., &prompts);
        assert_eq!(reading.fraction, 1.);
        assert!(reading.at_end);
        assert!(reading.ticks[1].current);
    }

    #[test]
    fn a_message_in_the_last_screen_stays_on_the_rail() {
        // The end is the top of the last screen, so a message below it pins to the foot.
        let reading = reading_at(Some(0.), 8., &[prompt_at(10)]);
        assert_eq!(reading.ticks[0].at, 1.);
    }

    #[test]
    fn scroll_status_accounts_for_padding_and_tail_follow() {
        // Unmeasured viewport or empty list never overflows.
        assert_eq!(scroll_status_from(0, 600., 0., 60., 0., 0, true), ScrollStatus { max: 0., scrolled: 0., at_end: true });
        assert_eq!(scroll_status_from(3, 0., 200., 60., 0., 0, true), ScrollStatus { max: 0., scrolled: 0., at_end: true });

        // Short chat fitting inside viewport (including padding): top-aligned, no overflow.
        assert_eq!(scroll_status_from(2, 700., 200., 60., 0., 0, true), ScrollStatus { max: 0., scrolled: 0., at_end: true });

        // Barely overflowing because of padding (660 + 60 - 700 = 20): recognized as scrollable.
        let barely = scroll_status_from(4, 700., 660., 60., 20., 0, true);
        assert_eq!(barely, ScrollStatus { max: 20., scrolled: 20., at_end: true });

        // Active tail-following ignores sub-pixel float rounding and clamps pre-layout `item_ix == count`.
        let rounded = scroll_status_from(10, 600., 1000., 60., 459.9, 4, true);
        assert_eq!(rounded, ScrollStatus { max: 460., scrolled: 460., at_end: true });
        let pre_layout = scroll_status_from(10, 600., 1000., 60., 1000., 10, true);
        assert_eq!(pre_layout, ScrollStatus { max: 460., scrolled: 460., at_end: true });

        // Scrolled up 20px (inside the old 60px padding blind spot): detected as away from end.
        let up = scroll_status_from(10, 600., 1000., 60., 440., 4, false);
        assert_eq!(up, ScrollStatus { max: 460., scrolled: 440., at_end: false });

        // Scrolling back down to the exact bottom reports at_end immediately before prepaint re-engages follow.
        let returned = scroll_status_from(10, 600., 1000., 60., 460., 4, false);
        assert_eq!(returned, ScrollStatus { max: 460., scrolled: 460., at_end: true });

        // A trailing splice shrinking measured height while detached does not falsely flip at_end.
        let spliced = scroll_status_from(10, 600., 900., 60., 410., 4, false);
        assert_eq!(spliced, ScrollStatus { max: 360., scrolled: 360., at_end: false });
    }
}
