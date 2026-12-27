//! Switching a new chat's project: the line of names under the composer, and typing in the
//! project's own name.
//!
//! At rest the New Chat screen shows a few plain names ([`SHOWN`]) under the composer, one click
//! each, with a dot on a project that waits for the user. The owner found boxes, letters and ages
//! there messy, so a name carries nothing else, and there are never more than a few until the
//! rest are asked for: at most five, and fewer when long names would need a second row
//! ([`shown_in`]).
//!
//! ⌘P (or a click on the name) turns the big name into the field: it shows what ↩ would pick,
//! with the typed letters lit, while the line narrows to the names that fit. The words are typed
//! into an ordinary [`TextField`] laid unseen over the name, so input methods work as anywhere.
//!
//! The order is the user's, not the disk's: pinned projects first, in the sidebar's order, so
//! ⌘1–9 keep meaning the same projects; then the most recently used ([`shelved`]). Typing ranks
//! by how well a name fits ([`fit`]), then by use, with the project already on screen last.
//!
//! Ordering, matching and moving ([`Walk`]) are pure and tested here. `app/switching.rs` holds the
//! state and does the switching; this module only draws it.

use std::ops::Range;

use gpui::{AnyElement, Entity, Font, FontWeight, HighlightStyle, Hsla, ScrollHandle, SharedString, StyledText, TextRun, Window, div, fill, point, prelude::*, px, size};

use crate::{
    actions::{AddFolder, ChooseNewChatProject, UnfoldProjects},
    glass::{GLASS_BLUR, glass},
    tags::Tag,
    text_field::TextField,
    theme::Theme,
    tooltip::tip,
    typography::{Type, Typography},
};

/// The most names the line shows before the rest are asked for.
pub const SHOWN: usize = 5;
/// The key context around the name while it is a field: its keys move between projects.
pub const CONTEXT: &str = "ProjectPicker";

/// A project as the picker orders it.
#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub id: String,
    pub name: String,
    pub pinned: bool,
    /// When a chat in it last ran, in milliseconds; 0 for one without chats.
    pub used: u64,
}

/// A project on the line, with the letters of its name that were typed, as byte ranges.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub id: String,
    pub name: String,
    pub lit: Vec<Range<usize>>,
}

impl Found {
    fn plain(place: &Place) -> Self {
        Self { id: place.id.clone(), name: place.name.clone(), lit: Vec::new() }
    }
}

/// How well typed letters fit a name, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    /// The name starts with them.
    Start,
    /// They are the first letters of its words: "tt" for TokenTrail.
    Initials,
    /// A later word starts with them.
    Word,
    /// They are somewhere inside it.
    Inside,
    /// They are all there, in order.
    Scattered,
}

/// How `typed` fits `name`, and which of its letters that lights. Case, spaces and punctuation
/// are ignored on both sides. `None` when it does not fit, or nothing was typed.
pub fn fit(name: &str, typed: &str) -> Option<(Rank, Vec<Range<usize>>)> {
    let lower = |letter: char| letter.to_lowercase().next().unwrap_or(letter);
    let want: Vec<char> = typed.chars().filter(|letter| letter.is_alphanumeric()).map(lower).collect();
    if want.is_empty() {
        return None;
    }
    // The name's letters, where each is, and whether it starts a word: the first one, one after
    // punctuation, or a capital after a small letter.
    let mut letters: Vec<(char, Range<usize>, bool)> = Vec::new();
    let mut before: Option<char> = None;
    for (at, letter) in name.char_indices() {
        if letter.is_alphanumeric() {
            let starts = before.is_none_or(|before| !before.is_alphanumeric() || (letter.is_uppercase() && before.is_lowercase()));
            letters.push((lower(letter), at..at + letter.len_utf8(), starts));
        }
        before = Some(letter);
    }
    let spans = |picked: &[usize]| {
        let mut out: Vec<Range<usize>> = Vec::new();
        for &index in picked {
            let range = letters[index].1.clone();
            match out.last_mut() {
                Some(last) if last.end == range.start => last.end = range.end,
                _ => out.push(range),
            }
        }
        out
    };
    let runs_at = |from: usize| letters.len() >= from + want.len() && want.iter().enumerate().all(|(i, letter)| letters[from + i].0 == *letter);
    let run = |from: usize| spans(&(from..from + want.len()).collect::<Vec<_>>());
    if runs_at(0) {
        return Some((Rank::Start, run(0)));
    }
    let starts: Vec<usize> = (0..letters.len()).filter(|index| letters[*index].2).collect();
    if want.len() > 1 && starts.len() >= want.len() && want.iter().zip(&starts).all(|(letter, index)| letters[*index].0 == *letter) {
        return Some((Rank::Initials, spans(&starts[..want.len()])));
    }
    if let Some(from) = starts.iter().copied().find(|from| runs_at(*from)) {
        return Some((Rank::Word, run(from)));
    }
    if let Some(from) = (0..letters.len()).find(|from| runs_at(*from)) {
        return Some((Rank::Inside, run(from)));
    }
    let mut picked = Vec::new();
    let mut from = 0;
    for letter in &want {
        let index = (from..letters.len()).find(|index| letters[*index].0 == *letter)?;
        picked.push(index);
        from = index + 1;
    }
    Some((Rank::Scattered, spans(&picked)))
}

/// Every project as the line lists them: pinned first, in the order given (the sidebar's), then
/// the most recently used.
pub fn shelved(places: &[Place]) -> Vec<Place> {
    let (mut shelf, mut rest): (Vec<Place>, Vec<Place>) = places.iter().cloned().partition(|place| place.pinned);
    rest.sort_by_key(|place| std::cmp::Reverse(place.used));
    shelf.append(&mut rest);
    shelf
}

/// What `typed` finds, best first: by fit, then by use, the project the new chat is already in
/// (`here`) after its equals. With nothing typed, the whole shelf.
pub fn found(places: &[Place], typed: &str, here: Option<&str>) -> Vec<Found> {
    if typed.trim().is_empty() {
        return shelved(places).iter().map(Found::plain).collect();
    }
    let mut fits: Vec<(Rank, bool, std::cmp::Reverse<u64>, Found)> = places
        .iter()
        .filter_map(|place| {
            let (rank, lit) = fit(&place.name, typed)?;
            Some((rank, here == Some(place.id.as_str()), std::cmp::Reverse(place.used), Found { lit, ..Found::plain(place) }))
        })
        .collect();
    fits.sort_by_key(|(rank, here, used, _)| (*rank, *here, *used));
    fits.into_iter().map(|(_, _, _, found)| found).collect()
}

/// The first `shown` of `list`, in which every project of `keep` it holds has a place: one from
/// further down takes the last.
pub fn few(list: &[Found], shown: usize, keep: &[Option<&str>]) -> Vec<Found> {
    let mut line: Vec<Found> = list.iter().take(shown).cloned().collect();
    let mut last = line.len();
    for id in keep.iter().flatten() {
        if line.iter().any(|found| found.id == *id) {
            continue;
        }
        if let Some(found) = list.iter().find(|found| found.id == *id)
            && last > 0
        {
            last -= 1;
            line[last] = found.clone();
        }
    }
    line
}

/// How many of `count` names fit one row `room` points wide, with "9 more" after them when some
/// are left out. `line` gives the names shown at each count, `width` a name's own width.
pub fn shown_in(room: f32, count: usize, line: impl Fn(usize) -> Vec<Found>, width: impl Fn(&str) -> f32) -> usize {
    let most = SHOWN.min(count).max(1);
    (1..=most)
        .rev()
        .find(|shown| {
            let names: f32 = line(*shown).iter().map(|found| width(&found.name).min(WIDEST) + 2. * PAD + GAP).sum();
            let more = if count > *shown { width("99 more") + 2. * PAD } else { -GAP };
            names + more <= room
        })
        .unwrap_or(1)
}

/// Where the picker is while it is open: the project ↩ would pick, and whether every name shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Walk {
    pub at: Option<String>,
    pub all: bool,
    /// ⌘P presses since ⌘ went down: a second one steps on, and letting go of ⌘ then picks.
    pub taps: usize,
}

impl Walk {
    /// The names on the line: a few, always with the project on screen (unless typing narrowed
    /// the list) and the one aimed at, or all of `list` once unfolded.
    pub fn line(&self, list: &[Found], shown: usize, typed: bool, here: Option<&str>) -> Vec<Found> {
        if self.all {
            return list.to_vec();
        }
        few(list, shown, &[here.filter(|_| !typed), self.at.as_deref()])
    }

    /// One name along the line, round its ends; past the last of the few, the rest unfold.
    pub fn step(&mut self, by: isize, list: &[Found], shown: usize, typed: bool, here: Option<&str>) {
        let line = self.line(list, shown, typed, here);
        if line.is_empty() {
            return;
        }
        let from = line.iter().position(|found| Some(&found.id) == self.at.as_ref()).map_or(-1, |at| at as isize);
        let to = from + by;
        if to >= line.len() as isize && line.len() < list.len() {
            self.at = list.iter().find(|found| line.iter().all(|shown| shown.id != found.id)).map(|found| found.id.clone());
            self.all = true;
        } else {
            self.at = Some(line[to.rem_euclid(line.len() as isize) as usize].id.clone());
        }
    }
}

/// The New Chat screen's line of names, and the name as a field while the picker is open.
#[derive(Clone, Default)]
pub struct ProjectLine {
    pub words: Vec<Word>,
    /// How many names show before the rest unfold, and how many projects the line leaves out.
    pub shown: usize,
    pub more: usize,
    pub field: Option<NameField>,
    /// Follows the unfolded names, whose places ↑ and ↓ go by.
    pub scroll: ScrollHandle,
}

/// One name on the line.
#[derive(Clone, Debug, Default)]
pub struct Word {
    pub id: SharedString,
    pub name: SharedString,
    pub lit: Vec<Range<usize>>,
    /// The project on screen, or the one ↩ would pick.
    pub here: bool,
    /// One of its chats finished or asked something while the user was elsewhere.
    pub waits: bool,
    /// Its number, while ⌘ is held.
    pub number: Option<usize>,
    /// The project's folder, for the tooltip.
    pub path: SharedString,
}

/// The project's name while it is being typed.
#[derive(Clone)]
pub struct NameField {
    /// The field the letters are typed into; a scene has none.
    pub input: Option<Entity<TextField>>,
    /// What ↩ would pick, or the typed words when nothing fits them.
    pub name: SharedString,
    pub lit: Vec<Range<usize>>,
    /// The project ↩ would pick: its folder and branch. `None` when nothing fits.
    pub place: Option<(SharedString, Option<SharedString>)>,
}

impl NameField {
    /// Where the caret stands: after the last typed letter.
    fn caret(&self) -> usize {
        if self.place.is_none() { self.name.len() } else { self.lit.last().map_or(0, |range| range.end) }
    }
}

/// The big name as the field: typed letters lit, the rest waiting, the caret after the last lit.
pub fn name_field(field: &NameField, theme: &Theme) -> impl IntoElement {
    let lit = HighlightStyle { color: Some(theme.text), ..Default::default() };
    let text = StyledText::new(field.name.clone()).with_highlights(field.lit.iter().map(|range| (range.clone(), lit)));
    let (layout, caret, colour) = (text.layout().clone(), field.caret(), theme.accent_text);
    // Drawn after the text, from its own layout, so it stands exactly between two letters.
    let caret = gpui::canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let x = if layout.len() == 0 { Some(bounds.left()) } else { layout.position_for_index(caret).map(|at| at.x) };
            if let Some(x) = x {
                window.paint_quad(fill(gpui::Bounds::new(point(x - px(1.), bounds.top() + px(6.)), size(px(2.), px(39.))), colour).corner_radii(px(1.)));
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full();
    div()
        .relative()
        .min_w(px(2.))
        .h(px(50.))
        .whitespace_nowrap()
        .typography(Type::Display)
        .text_color(theme.text_dim)
        .child(text)
        .child(caret)
        .when_some(field.input.clone(), |name, input| {
            name.child(div().absolute().top_0().left_0().size_full().overflow_hidden().opacity(0.).key_context(CONTEXT).child(input))
        })
        .tag("project-name-field")
}

/// The names under the composer, wrapping once unfolded and scrolling past `room` points. Over
/// the clear picture (`ground`) they sit on one frosted strip.
pub fn names(line: &ProjectLine, room: f32, ground: Option<Hsla>, theme: &Theme) -> impl IntoElement {
    let open = line.field.is_some();
    let words = line.words.iter().enumerate().map(|(index, word)| {
        let id = word.id.to_string();
        let lit = HighlightStyle { color: Some(theme.accent_text), ..Default::default() };
        let body = div()
            .id(("project-word", index))
            .relative()
            .flex_none()
            .h(px(WORD))
            .px(px(PAD))
            .rounded_full()
            .flex()
            .items_center()
            .cursor_pointer()
            .map(|body| if word.here { body.bg(theme.accent_wash) } else { body.hover(|body| body.bg(theme.hover)) })
            .tooltip(tip(if word.waits { format!("{}, waiting for you", word.path) } else { word.path.to_string() }))
            .on_click(move |_, window, cx| window.dispatch_action(Box::new(ChooseNewChatProject { project: Some(id.clone()) }), cx))
            .child(
                div()
                    .max_w(px(WIDEST))
                    .truncate()
                    .typography(Type::UiStrong)
                    .text_color(if word.here { theme.text } else { theme.text_soft })
                    .child(StyledText::new(word.name.clone()).with_highlights(word.lit.iter().map(|range| (range.clone(), lit)))),
            )
            // Beside the name, in its padding, so nothing moves when ⌘ goes down.
            .when_some(word.number, |body, number| {
                body.child(
                    div()
                        .absolute()
                        .left(px(3.))
                        .top(px(7.5))
                        .typography(Type::Small)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.accent_text)
                        .child(number.to_string()),
                )
            })
            .when(word.waits, |body| body.child(div().absolute().right(px(5.)).top(px(8.)).size(px(5.)).rounded_full().bg(theme.accent_text)));
        // The ones that unfold arrive; the few that were there stay put.
        if open && index >= line.shown && line.more == 0 {
            crate::motion::enter(SharedString::from(format!("unfold-{}", word.id)), div().child(body)).into_any_element()
        } else {
            body.into_any_element()
        }
    });
    let more = (line.more > 0).then(|| {
        div()
            .id("more-projects")
            .flex_none()
            .h(px(WORD))
            .px(px(PAD))
            .rounded_full()
            .flex()
            .items_center()
            .cursor_pointer()
            .hover(|more| more.bg(theme.hover).text_color(theme.text))
            .typography(Type::Ui)
            .text_color(theme.text_dim)
            .on_click(|_, window, cx| window.dispatch_action(Box::new(UnfoldProjects), cx))
            .child(format!("{} more", line.more))
            .tag("more-projects")
    });
    let list = div()
        .id("project-names")
        .max_w_full()
        .max_h(px(room.max(WORD)))
        .overflow_y_scroll()
        .track_scroll(&line.scroll)
        .flex()
        .flex_wrap()
        .justify_center()
        .gap(px(GAP))
        .children(words)
        .children(more);
    let list: AnyElement = match ground {
        // Nothing fits: the row keeps its height, so what is under it stays put.
        _ if line.words.is_empty() => div().h(px(WORD)).into_any_element(),
        Some(ground) => glass(19., GLASS_BLUR, ground, theme.border, div().p(px(3.)).child(list)).into_any_element(),
        None => list.into_any_element(),
    };
    div().max_w_full().on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(list).tag("project-names")
}

/// A name's height, the padding at each end, the most of it that shows, and the gap between two.
pub const WORD: f32 = 30.;
const PAD: f32 = 14.;
const WIDEST: f32 = 190.;
pub const GAP: f32 = 4.;

thread_local! {
    /// How wide the page's column was when last drawn: the row the names must fit.
    static ROOM: std::cell::Cell<f32> = const { std::cell::Cell::new(680.) };
}

/// The width the names have, less what the frosted strip keeps at its ends.
pub fn room() -> f32 {
    ROOM.get() - 6.
}

/// Fills its parent and notes its width for [`room`].
pub fn noting_room() -> impl IntoElement {
    gpui::canvas(|bounds, _, _| ROOM.set(f32::from(bounds.size.width)), |_, _, _, _| {}).absolute().top_0().left_0().size_full()
}

/// How wide a name is drawn.
pub fn name_width(name: &str, window: &Window) -> f32 {
    let style = Type::UiStrong.style();
    let run = TextRun {
        len: name.len(),
        font: Font { family: style.family.into(), features: Default::default(), fallbacks: None, weight: style.weight, style: Default::default() },
        color: Hsla::default(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    f32::from(window.text_system().shape_line(SharedString::from(name.to_string()), px(style.size), &[run], None).width())
}

/// Under the names while the picker is open: a chat with no project, and a folder not here yet.
pub fn ways_out(theme: &Theme) -> gpui::Div {
    let way = |id: &'static str, words: &'static str, keys: &'static str| {
        div()
            .id(id)
            .h(px(24.))
            .px(px(10.))
            .rounded_full()
            .flex()
            .items_center()
            .gap(px(7.))
            .cursor_pointer()
            .hover(|way| way.bg(theme.hover).text_color(theme.text))
            .typography(Type::Small)
            .text_color(theme.text_soft)
            .child(words)
            .child(div().text_color(theme.text_dim).child(keys))
    };
    div()
        .flex()
        .gap(px(8.))
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            way("pick-no-project", "No project", "⌘0")
                .on_click(|_, window, cx| window.dispatch_action(Box::new(ChooseNewChatProject { project: None }), cx))
                .tag("pick-no-project"),
        )
        .child(way("picker-add-project", "Add project…", "⌘O").on_click(|_, window, cx| window.dispatch_action(Box::new(AddFolder), cx)).tag("picker-add-project"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(name: &str, pinned: bool, used: u64) -> Place {
        Place { id: name.into(), name: name.into(), pinned, used }
    }

    /// In the sidebar's order, which is the order the folders were added in.
    fn places() -> Vec<Place> {
        vec![
            place("wackcode", true, 1_400),
            place("wackchatter", true, 1_000),
            place("TokenTrail", true, 1_300),
            place("Media-Logger", false, 800),
            place("Godot-Bench", false, 400),
            place("godot-terraria", false, 700),
            place("cargo-cleaner", false, 600),
            place("WackWebsite", false, 1_100),
            place("tide-pool", false, 300),
            place("empty-one", false, 0),
            place("empty-two", false, 0),
            place("WackCore", false, 1_200),
        ]
    }

    fn ids(list: &[Found]) -> Vec<&str> {
        list.iter().map(|found| found.id.as_str()).collect()
    }

    fn lit(name: &str, typed: &str) -> Option<(Rank, String)> {
        fit(name, typed).map(|(rank, ranges)| (rank, ranges.iter().map(|range| &name[range.clone()]).collect::<Vec<_>>().join("|")))
    }

    #[test]
    fn letters_fit_a_name_from_its_start_to_scattered() {
        assert_eq!(lit("TokenTrail", "to"), Some((Rank::Start, "To".into())));
        assert_eq!(lit("TokenTrail", "tt"), Some((Rank::Initials, "T|T".into())));
        assert_eq!(lit("cargo-cleaner", "cc"), Some((Rank::Initials, "c|c".into())));
        assert_eq!(lit("Godot-Bench", "be"), Some((Rank::Word, "Be".into())));
        assert_eq!(lit("wackchatter", "ch"), Some((Rank::Inside, "ch".into())));
        assert_eq!(lit("tide-pool", "to"), Some((Rank::Scattered, "t|o".into())));
        assert_eq!(lit("wackcode", "x"), None);
        // Punctuation is neither typed nor in the way, and lights only the letters.
        assert_eq!(lit("cargo-cleaner", "cargoc"), Some((Rank::Start, "cargo|c".into())));
        assert_eq!(lit("cargo-cleaner", "Cargo-C"), Some((Rank::Start, "cargo|c".into())));
        assert_eq!(lit("wackcode", "  "), None);
        // Byte ranges, so a name outside ASCII lights whole letters.
        assert_eq!(lit("été-café", "ca"), Some((Rank::Word, "ca".into())));
        assert_eq!(lit("été-café", "ÉT"), Some((Rank::Start, "ét".into())));
    }

    #[test]
    fn the_shelf_is_the_pins_in_order_then_the_most_recent() {
        let shelf: Vec<String> = shelved(&places()).into_iter().map(|place| place.id).collect();
        assert_eq!(shelf[..5], ["wackcode", "wackchatter", "TokenTrail", "WackCore", "WackWebsite"]);
        assert_eq!(shelf[10..], ["empty-one", "empty-two"]);
    }

    #[test]
    fn typing_ranks_by_fit_then_use_with_the_current_project_last_among_equals() {
        assert_eq!(ids(&found(&places(), "wa", Some("wackcode"))), ["WackCore", "WackWebsite", "wackchatter", "wackcode"]);
        assert_eq!(ids(&found(&places(), "wa", None))[0], "wackcode");
        assert_eq!(ids(&found(&places(), "go", None)), ["godot-terraria", "Godot-Bench", "cargo-cleaner"]);
        assert!(found(&places(), "zebra", None).is_empty());
        assert_eq!(found(&places(), " ", None).len(), places().len());
    }

    #[test]
    fn the_line_always_holds_the_project_on_screen() {
        let shelf = found(&places(), "", None);
        assert_eq!(ids(&few(&shelf, SHOWN, &[Some("wackcode")])), ["wackcode", "wackchatter", "TokenTrail", "WackCore", "WackWebsite"]);
        assert_eq!(ids(&few(&shelf, SHOWN, &[Some("tide-pool")])), ["wackcode", "wackchatter", "TokenTrail", "WackCore", "tide-pool"]);
        assert_eq!(ids(&few(&shelf, SHOWN, &[Some("tide-pool"), Some("empty-one")])), ["wackcode", "wackchatter", "TokenTrail", "empty-one", "tide-pool"]);
        assert_eq!(ids(&few(&shelf[..2], SHOWN, &[Some("gone")])), ["wackcode", "wackchatter"]);
        assert!(few(&[], SHOWN, &[Some("wackcode")]).is_empty());
    }

    #[test]
    fn only_as_many_names_show_as_fit_one_row() {
        let shelf = found(&places(), "", None);
        // Seven points a letter: about what the names take.
        let width = |name: &str| name.len() as f32 * 7.;
        let shown = |room: f32, count: usize| shown_in(room, count, |shown| few(&shelf[..count], shown, &[Some("wackcode")]), width);
        assert_eq!(shown(680., 12), 5);
        assert_eq!(shown(400., 12), 3);
        assert_eq!(shown(20., 12), 1);
        // With nothing left out there is no "9 more" to make room for.
        let three = 3. * (2. * PAD + GAP) - GAP + (8. + 11. + 10.) * 7.;
        assert_eq!((shown(three, 3), shown(three, 4)), (3, 2));
        assert_eq!(shown(680., 1), 1);
    }

    #[test]
    fn stepping_past_the_few_unfolds_the_rest_and_wraps_at_the_end() {
        let shelf = found(&places(), "", None);
        let mut walk = Walk { at: Some("WackWebsite".into()), ..Default::default() };
        walk.step(1, &shelf, SHOWN, false, Some("wackcode"));
        assert_eq!((walk.at.as_deref(), walk.all), (Some("Media-Logger"), true));
        walk.step(-1, &shelf, SHOWN, false, Some("wackcode"));
        assert_eq!(walk.at.as_deref(), Some("WackWebsite"));
        walk.at = Some("empty-two".into());
        walk.step(1, &shelf, SHOWN, false, Some("wackcode"));
        assert_eq!(walk.at.as_deref(), Some("wackcode"));

        // Among a handful of matches it only goes round.
        let typed = found(&places(), "go", None);
        let mut walk = Walk { at: Some("godot-terraria".into()), ..Default::default() };
        walk.step(-1, &typed, SHOWN, true, Some("wackcode"));
        assert_eq!((walk.at.as_deref(), walk.all), (Some("cargo-cleaner"), false));
        walk.step(1, &[], SHOWN, true, None);
        assert_eq!(walk.at.as_deref(), Some("cargo-cleaner"));
    }

    #[test]
    fn the_caret_follows_the_typed_letters() {
        let field = |name: &str, lit: Vec<Range<usize>>, place: bool| NameField { input: None, name: name.to_string().into(), lit, place: place.then(|| ("~".into(), None)) };
        assert_eq!(field("TokenTrail", vec![], true).caret(), 0);
        assert_eq!(field("TokenTrail", vec![0..1, 5..6], true).caret(), 6);
        assert_eq!(field("zebra", vec![], false).caret(), 5);
    }
}
