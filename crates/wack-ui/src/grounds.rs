//! Rounded grounds under stretches of running text: inline code in a reply, an `@` mention in a
//! message. GPUI's own run background is a hard rectangle the full height of the line; these are
//! a soft pill a little taller than the letters, a little wider than the word, broken where the
//! text wraps.
//!
//! The grounds are painted by a canvas laid under the text, after the text has been laid out, from
//! the text's own layout ([`StyledText::layout`]), so they follow wrapping exactly. Pure geometry
//! ([`rows`]) is tested here.

use std::ops::Range;

use gpui::{AnyElement, Bounds, Hsla, IntoElement, StyledText, TextLayout, div, point, prelude::*, px, size};

/// How far a ground reaches past its words on each side, and how much of the line it leaves
/// above and below the letters.
pub const PAD_X: f32 = 1.;
/// The padding a drawn stretch carries inside its ground: a thin space at each end, so the ground
/// never runs into the words beside it. Text that can't take it (an editable field) widens its
/// grounds by [`FIELD_PAD_X`] instead.
pub const PAD: &str = "\u{2009}";
pub const FIELD_PAD_X: f32 = 2.5;
pub const RADIUS: f32 = 4.;

/// A stretch of text and the ground it sits on.
#[derive(Clone, Debug)]
pub struct Ground {
    pub range: Range<usize>,
    pub colour: Hsla,
    /// A hairline round it, as a mention has.
    pub edge: Option<Hsla>,
}

/// `text` (a laid-out run of text, or an interactive one wrapping it) over the grounds of `layout`'s
/// `grounds`, at `font_size` within its lines.
pub fn grounded(text: impl IntoElement, layout: TextLayout, grounds: Vec<Ground>, font_size: f32) -> AnyElement {
    if grounds.is_empty() {
        return text.into_any_element();
    }
    let under = gpui::canvas(
        |_, _, _| (),
        move |_, (), window, _| {
            let line_height = f32::from(layout.line_height());
            let left = layout.bounds().left();
            let high = (font_size * 1.32).min(line_height);
            let inset = (line_height - high) / 2.;
            for ground in &grounds {
                let at = |index: usize| layout.position_for_index(index).map(|position| (f32::from(position.x), f32::from(position.y)));
                for (y, from, to) in rows(&ground.range, layout.len(), at, f32::from(left)) {
                    let bounds = Bounds::new(
                        point(px(from - PAD_X), px(y + inset)),
                        size(px((to - from) + 2. * PAD_X), px(high)),
                    );
                    let mut quad = gpui::fill(bounds, ground.colour).corner_radii(px(RADIUS));
                    if let Some(edge) = ground.edge {
                        quad = quad.border_widths(px(1.)).border_color(edge);
                    }
                    window.paint_quad(quad);
                }
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full();
    div().relative().child(under).child(text).into_any_element()
}

/// Where `range` sits, row by row: each row's top and its left and right edges. `at` gives a byte
/// index's position (its row's top and its x), as GPUI's layout does: an index where a line wraps
/// belongs to the end of the row before. `left` is where every row starts.
pub fn rows(range: &Range<usize>, len: usize, at: impl Fn(usize) -> Option<(f32, f32)>, left: f32) -> Vec<(f32, f32, f32)> {
    let mut out: Vec<(f32, f32, f32)> = Vec::new();
    let end = range.end.min(len);
    if range.start >= end {
        return out;
    }
    let mut extend = |y: f32, from: f32, to: f32| match out.last_mut() {
        Some(last) if last.0 == y => {
            last.1 = last.1.min(from);
            last.2 = last.2.max(to);
        }
        _ => out.push((y, from, to)),
    };
    let Some(mut before) = at(range.start) else { return out };
    for index in range.start + 1..=end {
        let Some(after) = at(index) else { continue };
        if after.1 == before.1 {
            extend(after.1, before.0, after.0);
        } else if after.1 > before.1 {
            // The letter wrapped: it starts the next row.
            extend(after.1, left, after.0);
        }
        before = after;
    }
    // A stretch that ended right where a line wraps leaves a row with nothing in it.
    out.retain(|(_, from, to)| to - from > 0.5);
    out
}

/// A `StyledText` with its layout, ready for [`grounded`].
pub fn with_layout(text: StyledText) -> (StyledText, TextLayout) {
    let layout = text.layout().clone();
    (text, layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Letters 10 wide, rows of `per_row` letters, 20 tall, as GPUI reports them.
    fn grid(per_row: usize) -> impl Fn(usize) -> Option<(f32, f32)> {
        move |index: usize| {
            if index == 0 {
                return Some((0., 0.));
            }
            // An index at a row's end belongs to that row.
            let row = (index - 1) / per_row;
            let column = index - row * per_row;
            Some((column as f32 * 10., row as f32 * 20.))
        }
    }

    #[test]
    fn a_stretch_on_one_row_is_one_ground() {
        assert_eq!(rows(&(2..5), 40, grid(10), 0.), vec![(0., 20., 50.)]);
    }

    #[test]
    fn a_stretch_that_wraps_breaks_at_the_row_end() {
        assert_eq!(rows(&(7..13), 40, grid(10), 0.), vec![(0., 70., 100.), (20., 0., 30.)]);
    }

    #[test]
    fn nothing_for_an_empty_or_out_of_range_stretch() {
        assert!(rows(&(5..5), 40, grid(10), 0.).is_empty());
        assert!(rows(&(50..60), 40, grid(10), 0.).is_empty());
    }
}
