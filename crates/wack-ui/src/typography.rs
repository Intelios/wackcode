//! The type scale: every text style a view may use.
//!
//! Four system faces, no bundled fonts:
//!
//! - **New York** (the system serif) for display: screen titles and section labels. It is what
//!   makes a page read as WackCode at a glance. Not for the user's messages: the owner tried the
//!   prompt in the serif and rejected it.
//! - **SF Pro Rounded** for the agent's words in the transcript: replies, thoughts, notes, a plan.
//!   The owner's pick, a softer voice than the controls around it.
//! - **SF Pro** (the system UI font) for everything you operate, and the user's own messages.
//! - **SF Mono** for paths, commands and code.
//!
//! The serif, rounded and mono faces are hidden system families: CoreText resolves the dotted
//! names below, and the plain names ("New York", "SF Mono") are not installed and silently fall
//! back.
//!
//! The transcript has its own styles (`Prompt`, `Reply`, `ReplyTitle`, `ReplyHeading`, `ReplySubheading`, `WorkLine`, `Step`,
//! `StepStrong`, `StepMono`, `Meta`, `Code`), a step larger than the app's chrome (the owner's pick,
//! 2026-11-30), so reading a chat can grow without the sidebar, settings and menus growing with it.
//! A group of steps' own line (`WorkLine`) is the reply's size, as Claude Desktop draws its
//! activity lines at its prose size (the owner's pick, 2026-12-05): the work reads as part of the
//! document, only greyer, and its rows sit a step smaller under it. Its ink is `text_dim`, two
//! steps under the reply's `text_body`, so a work line never passes for prose (in Mono, where no
//! hue tells them apart, `text_soft` did; the owner's pick, 2026-12-06). Version 2's
//! replies were SF Pro at 14 points: its stylesheet named Inter first, but Inter was never
//! installed or bundled. What read small in version 3 was the work log, its clocks and the
//! working mark (`flock`), which now grow with the replies.
//!
//! Views pick a [`Type`] rather than setting sizes, so the hierarchy stays consistent.

use gpui::{FontWeight, Styled, px};

pub const UI_FONT: &str = ".SystemUIFont";
pub const REPLY_FONT: &str = ".AppleSystemUIFontRounded";
pub const DISPLAY_FONT: &str = ".AppleSystemUIFontSerif";
pub const MONO_FONT: &str = ".AppleSystemUIFontMonospaced";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Type {
    /// The one big line on a screen: the project on the new-chat screen.
    Display,
    /// A screen or section title.
    Title,
    /// The user's message in the transcript: the reply's size, in the UI face.
    Prompt,
    /// Section names in lists: "Pinned", "Projects".
    Label,
    /// A card's or a sheet's title: a proposed plan, a question, an empty pane.
    Heading,
    /// A chat's title in its header: version 2's 15 points, so the header stays a slim bar.
    ChatTitle,
    /// Running text outside the transcript: descriptions, the composer's field, settings.
    Body,
    /// The agent's words in the transcript: replies, thoughts, notes, a plan's body.
    Reply,
    /// Top-level document heading (`#`) inside a reply or plan.
    ReplyTitle,
    /// Major section heading (`##`) inside a reply or plan.
    ReplyHeading,
    /// Subsection heading (`###`) inside a reply or plan.
    ReplySubheading,
    /// A group of steps' line in the transcript: what it did ("Read 3 files and ran the tests"),
    /// what it is doing now, a thought's "Thought for 12s", an earlier turn's "Worked for 1m".
    /// The reply's size, in the face of what you operate.
    WorkLine,
    /// A step in the transcript's work log, and the rows and cards among the steps.
    Step,
    /// What matters in a step: a file's name, a group's line, a card's title.
    StepStrong,
    /// Paths and commands in steps.
    StepMono,
    /// The transcript's small print: the thinking clock, counts, the composer's Working chip.
    Meta,
    /// Rows, buttons, fields.
    Ui,
    /// A row's name, a button that matters.
    UiStrong,
    /// Metadata: times, counts, hints.
    Small,
    /// Paths and commands in rows.
    Mono,
    /// Code blocks, diffs and files read, in the transcript.
    Code,
    /// The terminal's grid: tighter lines than code, so box drawing joins up.
    Terminal,
}

pub struct TypeStyle {
    pub family: &'static str,
    pub size: f32,
    pub line_height: f32,
    pub weight: FontWeight,
    pub italic: bool,
}

impl Type {
    pub fn style(self) -> TypeStyle {
        let style = |family, size, line_height, weight| TypeStyle {
            family,
            size,
            line_height,
            weight,
            italic: false,
        };
        match self {
            Type::Display => style(DISPLAY_FONT, 44., 50., FontWeight::MEDIUM),
            Type::Title => style(DISPLAY_FONT, 24., 30., FontWeight::MEDIUM),
            Type::Prompt => style(UI_FONT, 16., 26., FontWeight::NORMAL),
            Type::Label => TypeStyle {
                italic: true,
                ..style(DISPLAY_FONT, 13.5, 18., FontWeight::NORMAL)
            },
            Type::Heading => style(UI_FONT, 17., 24., FontWeight::SEMIBOLD),
            Type::ChatTitle => style(UI_FONT, 15., 20., FontWeight::SEMIBOLD),
            Type::Body => style(UI_FONT, 15., 24., FontWeight::NORMAL),
            // The transcript: each a step above the chrome's matching style below.
            Type::Reply => style(REPLY_FONT, 16., 26., FontWeight::NORMAL),
            Type::ReplyTitle => style(REPLY_FONT, 22., 30., FontWeight::SEMIBOLD),
            Type::ReplyHeading => style(REPLY_FONT, 18., 26., FontWeight::SEMIBOLD),
            Type::ReplySubheading => style(REPLY_FONT, 16., 24., FontWeight::SEMIBOLD),
            Type::WorkLine => style(UI_FONT, 16., 24., FontWeight::NORMAL),
            Type::Step => style(UI_FONT, 14., 20., FontWeight::NORMAL),
            Type::StepStrong => style(UI_FONT, 14., 20., FontWeight::MEDIUM),
            Type::StepMono => style(MONO_FONT, 13., 19., FontWeight::NORMAL),
            Type::Meta => style(UI_FONT, 12.5, 16., FontWeight::NORMAL),
            Type::Ui => style(UI_FONT, 13., 18., FontWeight::NORMAL),
            Type::UiStrong => style(UI_FONT, 13., 18., FontWeight::MEDIUM),
            Type::Small => style(UI_FONT, 11.5, 15., FontWeight::NORMAL),
            Type::Mono => style(MONO_FONT, 12., 18., FontWeight::NORMAL),
            Type::Code => style(MONO_FONT, 13.5, 21., FontWeight::NORMAL),
            Type::Terminal => style(MONO_FONT, 12., 16., FontWeight::NORMAL),
        }
    }
}

/// `.typography(Type::Body)` on any styled element.
pub trait Typography: Styled + Sized {
    fn typography(self, kind: Type) -> Self {
        let style = kind.style();
        let element = self
            .font_family(style.family)
            .text_size(px(style.size))
            .line_height(px(style.line_height))
            .font_weight(style.weight);
        if style.italic { element.italic() } else { element }
    }
}

impl<T: Styled> Typography for T {}
