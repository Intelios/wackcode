//! A terminal: a login shell on a PTY, and the screen it draws, as plain data.
//!
//! `alacritty_terminal` does the emulation (escape sequences, the grid, scrollback) and runs the
//! PTY on its own thread. This module keeps those types to itself: the UI asks for a
//! [`Snapshot`] of what is on screen, in our own types, and sends input as bytes. Nothing here
//! knows how it is drawn, so the drawing stays in `wack-ui` and the emulator could be swapped.
//!
//! Invariants:
//! - Dropping a [`Terminal`] ends it: the event loop shuts down and the shell gets SIGHUP.
//! - The shell is the user's login shell (through `/usr/bin/login` on macOS), started in the
//!   project folder, so it has the PATH and settings the user's own terminal has. It inherits
//!   the app's environment plus `TERM`, `COLORTERM` and `TERM_PROGRAM`; no credential is ever
//!   added to it.
//! - [`Terminal::replay`] builds a terminal with no shell from fixed bytes, for tests and gallery
//!   scenes; everything but input works the same on it.

use std::{
    borrow::Cow,
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
};

use alacritty_terminal::{
    event::{Event as AlacrittyEvent, EventListener, WindowSize},
    event_loop::{EventLoop, EventLoopSender, Msg},
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point, Side},
    selection::{Selection, SelectionType},
    sync::FairMutex,
    term::{Config, Term, TermMode, cell::Flags},
    tty,
    vte::ansi::{ClearMode, Color, CursorShape, Handler, NamedColor, Processor, StdSyncHandler},
};

/// Lines kept above the screen.
const SCROLLBACK: usize = 10_000;

/// What the terminal tells its owner, from the PTY's thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    /// The screen changed.
    Wakeup,
    /// The shell set its title (usually the running command or the folder).
    Title(String),
    ResetTitle,
    Bell,
    /// The shell exited; the terminal shows what it last drew.
    Exited(Option<i32>),
}

/// A colour as the program asked for it. The UI turns it into a theme colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Colour {
    /// The terminal's own text colour.
    Foreground,
    /// The terminal's own ground.
    Background,
    /// One of the 256 indexed colours: 0–15 are the ANSI palette.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    /// Drawn as ground only (concealed text).
    pub hidden: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub character: char,
    /// Combining marks drawn on the same cell.
    pub combining: Option<String>,
    pub foreground: Colour,
    pub background: Colour,
    pub style: Style,
    /// Takes two columns; the next cell is its spacer and draws nothing.
    pub wide: bool,
    pub spacer: bool,
    pub selected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorKind {
    Block,
    Underline,
    Beam,
    HollowBlock,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub row: usize,
    pub column: usize,
    pub kind: CursorKind,
}

/// The screen as plain data: `rows` lines of `columns` cells.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub columns: usize,
    pub rows: usize,
    pub lines: Vec<Vec<Cell>>,
    /// `None` when the program hid it or the view is scrolled up past it.
    pub cursor: Option<Cursor>,
    /// How far the view is scrolled up into the scrollback, in lines.
    pub scrolled: usize,
    /// Viewport `(row, column)` of the selection's end when a non-whitespace selection intersects
    /// the visible screen; `None` when nothing is selected or it scrolled off-screen.
    pub selection_end: Option<(usize, usize)>,
}

/// The modes that change what keys, pastes and the mouse send.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modes {
    /// Arrow keys send `ESC O A` rather than `ESC [ A`.
    pub app_cursor: bool,
    pub bracketed_paste: bool,
    /// A full-screen program (an editor, a pager) is showing; there is no scrollback.
    pub alt_screen: bool,
    /// What the program asked to be told about the mouse.
    pub mouse: MouseReporting,
    /// Mouse reports in SGR form (`ESC [ < b ; x ; y M`), which has no size limit.
    pub mouse_sgr: bool,
    /// Mouse reports with UTF-8 coordinates, for screens wider than 223 cells.
    pub mouse_utf8: bool,
    /// The wheel moves a full-screen program's cursor when it asks for no mouse reports.
    pub alternate_scroll: bool,
}

/// What a program asked to be told about the mouse (xterm's modes 1000, 1002 and 1003).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MouseReporting {
    #[default]
    Off,
    /// Presses, releases and the wheel.
    Clicks,
    /// Those, and moves while a button is held.
    Drags,
    /// Those, and every move.
    Motion,
}

/// A link on screen: where it points and the cells it covers, one `(row, first column, end
/// column)` span per screen row (a URL can wrap onto the next row).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub url: String,
    pub spans: Vec<(usize, usize, usize)>,
}

/// The char range of the web address in `text` that covers char `at`: `http://` or `https://`
/// up to whitespace or a quote or bracket that cannot be part of one, less trailing punctuation
/// and any closing bracket the address did not open.
pub fn url_around(text: &[char], at: usize) -> Option<std::ops::Range<usize>> {
    let ends_url = |c: char| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | '\'' | '`' | '{' | '}' | '|' | '^');
    let mut start = 0;
    while start < text.len() {
        let rest: String = text[start..text.len().min(start + 8)].iter().collect();
        let scheme = if rest.starts_with("https://") {
            8
        } else if rest.starts_with("http://") {
            7
        } else {
            start += 1;
            continue;
        };
        let mut end = start + scheme;
        while end < text.len() && !ends_url(text[end]) {
            end += 1;
        }
        // Trailing punctuation belongs to the sentence, and a closing bracket only to an address
        // that opened one.
        while let Some(&last) = text.get(end.saturating_sub(1)).filter(|_| end > start + scheme) {
            let unopened = |open: char, close: char| {
                last == close && text[start..end].iter().filter(|&&c| c == open).count() < text[start..end].iter().filter(|&&c| c == close).count()
            };
            if matches!(last, '.' | ',' | ';' | ':' | '!' | '?') || unopened('(', ')') || unopened('[', ']') {
                end -= 1;
            } else {
                break;
            }
        }
        if end > start + scheme && (start..end).contains(&at) {
            return Some(start..end);
        }
        start = end.max(start + 1);
    }
    None
}

/// How a selection grows from where it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionKind {
    Characters,
    Words,
    Lines,
}

#[derive(Clone, Copy)]
struct Size {
    columns: usize,
    rows: usize,
    cell_width: u16,
    cell_height: u16,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

impl Size {
    fn window(&self) -> WindowSize {
        WindowSize {
            num_lines: self.rows as u16,
            num_cols: self.columns as u16,
            cell_width: self.cell_width,
            cell_height: self.cell_height,
        }
    }
}

type ReplyFn = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// Hands the emulator's events on, answering the ones that need a reply to the shell itself.
#[derive(Clone)]
pub(crate) struct Listener {
    sink: Arc<dyn Fn(TerminalEvent) + Send + Sync>,
    /// Set once the PTY exists; replies written before that are dropped.
    reply: Arc<Mutex<Option<ReplyFn>>>,
    size: Arc<Mutex<WindowSize>>,
}

impl Listener {
    fn reply(&self, text: String) {
        if let Some(reply) = self.reply.lock().ok().and_then(|slot| slot.clone()) {
            reply(text.into_bytes());
        }
    }
}

impl EventListener for Listener {
    fn send_event(&self, event: AlacrittyEvent) {
        match event {
            AlacrittyEvent::Wakeup => (self.sink)(TerminalEvent::Wakeup),
            AlacrittyEvent::Title(title) => (self.sink)(TerminalEvent::Title(title)),
            AlacrittyEvent::ResetTitle => (self.sink)(TerminalEvent::ResetTitle),
            AlacrittyEvent::Bell => (self.sink)(TerminalEvent::Bell),
            AlacrittyEvent::ChildExit(status) => (self.sink)(TerminalEvent::Exited(status.code())),
            AlacrittyEvent::PtyWrite(text) => self.reply(text),
            AlacrittyEvent::TextAreaSizeRequest(format) => {
                let size = self.size.lock().map(|size| *size).ok();
                if let Some(size) = size {
                    self.reply(format(size));
                }
            }
            // Programs may not read or write the clipboard, or ask for colours: the first is a
            // way to leak what the user copied, and the second has no theme-independent answer.
            _ => {}
        }
    }
}

/// Pure PTY-agnostic terminal screen buffer & VT emulator, shared by interactive shells and
/// Build/Run command outputs.
pub struct Screen {
    term: Arc<FairMutex<Term<Listener>>>,
    parser: Mutex<Processor<StdSyncHandler>>,
    size: Size,
    listener: Listener,
}

impl Screen {
    pub fn new(
        columns: usize,
        rows: usize,
        cell: (u16, u16),
        events: impl Fn(TerminalEvent) + Send + Sync + 'static,
    ) -> Self {
        let size = Size { columns: columns.max(2), rows: rows.max(1), cell_width: cell.0, cell_height: cell.1 };
        let listener = Listener {
            sink: Arc::new(events),
            reply: Arc::new(Mutex::new(None)),
            size: Arc::new(Mutex::new(size.window())),
        };
        let term = Arc::new(FairMutex::new(Term::new(config(), &size, listener.clone())));
        Self {
            term,
            parser: Mutex::new(Processor::new()),
            size,
            listener,
        }
    }

    pub fn replay(columns: usize, rows: usize, bytes: &[u8]) -> Self {
        let screen = Self::new(columns, rows, (8, 16), |_| {});
        screen.advance(bytes);
        screen
    }

    pub(crate) fn set_reply(&self, reply: Option<ReplyFn>) {
        if let Ok(mut slot) = self.listener.reply.lock() {
            *slot = reply;
        }
    }

    pub(crate) fn term(&self) -> &Arc<FairMutex<Term<Listener>>> {
        &self.term
    }

    pub(crate) fn listener(&self) -> Listener {
        self.listener.clone()
    }

    pub(crate) fn window_size(&self) -> WindowSize {
        self.size.window()
    }

    pub fn columns(&self) -> usize {
        self.size.columns
    }

    pub fn rows(&self) -> usize {
        self.size.rows
    }

    /// Feeds bytes from a PTY or fixture into the emulator. Returns true if the screen should redraw.
    pub fn advance(&self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let mut parser = self.parser.lock().unwrap_or_else(|e| e.into_inner());
        let mut term = self.term.lock();
        parser.advance(&mut *term, bytes);
        parser.sync_bytes_count() < bytes.len()
    }

    /// Clears the viewport, scrollback history, and selection, and homes the cursor without
    /// touching the underlying process.
    pub fn clear(&self) {
        let mut term = self.term.lock();
        term.selection = None;
        term.scroll_display(Scroll::Bottom);
        Handler::clear_screen(&mut *term, ClearMode::All);
        Handler::clear_screen(&mut *term, ClearMode::Saved);
        Handler::goto(&mut *term, 0, 0);
    }

    pub fn scroll_to_bottom(&self) {
        self.term.lock().scroll_display(Scroll::Bottom);
    }

    /// Fits the screen to a new size. Returns `true` when the size actually changed.
    pub fn resize(&mut self, columns: usize, rows: usize, cell: (u16, u16)) -> bool {
        let size = Size { columns: columns.max(2), rows: rows.max(1), cell_width: cell.0, cell_height: cell.1 };
        if size.columns == self.size.columns && size.rows == self.size.rows {
            return false;
        }
        self.size = size;
        if let Ok(mut window) = self.listener.size.lock() {
            *window = size.window();
        }
        self.term.lock().resize(size);
        true
    }

    /// Scrolls the view through the scrollback: positive is up.
    pub fn scroll(&self, lines: i32) {
        self.term.lock().scroll_display(Scroll::Delta(lines));
    }

    pub fn modes(&self) -> Modes {
        let term = self.term.lock();
        let mode = term.mode();
        Modes {
            app_cursor: mode.contains(TermMode::APP_CURSOR),
            bracketed_paste: mode.contains(TermMode::BRACKETED_PASTE),
            alt_screen: mode.contains(TermMode::ALT_SCREEN),
            mouse: if mode.contains(TermMode::MOUSE_MOTION) {
                MouseReporting::Motion
            } else if mode.contains(TermMode::MOUSE_DRAG) {
                MouseReporting::Drags
            } else if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
                MouseReporting::Clicks
            } else {
                MouseReporting::Off
            },
            mouse_sgr: mode.contains(TermMode::SGR_MOUSE),
            mouse_utf8: mode.contains(TermMode::UTF8_MOUSE),
            alternate_scroll: mode.contains(TermMode::ALTERNATE_SCROLL),
        }
    }

    /// The link at a cell on screen: a program's own hyperlink (OSC 8), or a web address written
    /// out, followed across the rows it wraps over.
    pub fn link_at(&self, row: usize, column: usize) -> Option<Link> {
        let term = self.term.lock();
        let point = screen_point(&term, row, column);
        let offset = term.grid().display_offset() as i32;
        let rows = term.screen_lines() as i32;
        let on_screen = |line: Line| (0..rows).contains(&(line.0 + offset)).then(|| (line.0 + offset) as usize);
        let last_column = term.grid().last_column();
        let wraps = |line: Line| term.grid()[line][last_column].flags.contains(Flags::WRAPLINE);

        if let Some(hyperlink) = term.grid()[point].hyperlink() {
            // The cells around it that carry the same link, on the rows that show.
            let same = |line: Line, column: usize| term.grid()[line][Column(column)].hyperlink().is_some_and(|other| other == hyperlink);
            let columns = term.columns();
            let (mut first, mut end) = (point.column.0, point.column.0 + 1);
            while first > 0 && same(point.line, first - 1) {
                first -= 1;
            }
            while end < columns && same(point.line, end) {
                end += 1;
            }
            let spans = on_screen(point.line).map(|row| vec![(row, first, end)]).unwrap_or_default();
            return Some(Link { url: hyperlink.uri().to_string(), spans });
        }

        // The whole logical line, as chars, with the cell each came from.
        let (top, bottom) = (term.grid().topmost_line(), term.grid().bottommost_line());
        let mut first = point.line;
        while first > top && wraps(first - 1) {
            first -= 1;
        }
        let mut chars = Vec::new();
        let mut cells = Vec::new();
        let mut line = first;
        loop {
            for column in 0..term.columns() {
                let cell = &term.grid()[line][Column(column)];
                if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                chars.push(cell.c);
                cells.push((line, column));
            }
            if line >= bottom || !wraps(line) {
                break;
            }
            line += 1;
        }
        let at = cells.iter().position(|&(line, column)| line == point.line && column >= point.column.0)?;
        let range = url_around(&chars, at)?;
        let url: String = chars[range.clone()].iter().collect();
        let mut spans: Vec<(usize, usize, usize)> = Vec::new();
        for &(line, column) in &cells[range] {
            let Some(row) = on_screen(line) else { continue };
            match spans.last_mut() {
                Some((last_row, _, end)) if *last_row == row => *end = column + 1,
                _ => spans.push((row, column, column + 1)),
            }
        }
        Some(Link { url, spans })
    }

    /// Starts a selection at a cell on screen; `right_half` is which half of the cell was hit.
    pub fn select_from(&self, row: usize, column: usize, right_half: bool, kind: SelectionKind) {
        let mut term = self.term.lock();
        let point = screen_point(&term, row, column);
        let kind = match kind {
            SelectionKind::Characters => SelectionType::Simple,
            SelectionKind::Words => SelectionType::Semantic,
            SelectionKind::Lines => SelectionType::Lines,
        };
        term.selection = Some(Selection::new(kind, point, side(right_half)));
    }

    pub fn select_to(&self, row: usize, column: usize, right_half: bool) {
        let mut term = self.term.lock();
        let point = screen_point(&term, row, column);
        if let Some(selection) = term.selection.as_mut() {
            selection.update(point, side(right_half));
        }
    }

    pub fn clear_selection(&self) {
        self.term.lock().selection = None;
    }

    /// Selects every line in the terminal, scrollback included.
    pub fn select_all(&self) {
        let mut term = self.term.lock();
        let start = Point::new(term.grid().topmost_line(), Column(0));
        let end = Point::new(term.grid().bottommost_line(), term.grid().last_column());
        let mut selection = Selection::new(SelectionType::Lines, start, Side::Left);
        selection.update(end, Side::Right);
        term.selection = Some(selection);
    }

    /// The selected text, if anything non-empty is selected.
    pub fn selected_text(&self) -> Option<String> {
        self.term.lock().selection_to_string().filter(|text| !text.is_empty())
    }

    /// Viewport `(row, column)` of the selection's end when a non-whitespace selection intersects
    /// the visible screen; `None` when nothing is selected or it scrolled off-screen.
    pub fn selection_end(&self) -> Option<(usize, usize)> {
        let term = self.term.lock();
        selection_end_in_term(&term)
    }

    /// What is on screen now.
    pub fn snapshot(&self) -> Snapshot {
        let term = self.term.lock();
        snapshot_from_term(&term)
    }
}

pub struct Terminal {
    screen: Screen,
    pty: Option<EventLoopSender>,
}

impl Terminal {
    /// Starts the user's login shell in `folder`, sized `columns` × `rows`. `events` is called
    /// from the PTY's thread.
    pub fn spawn(
        folder: &Path,
        columns: usize,
        rows: usize,
        cell: (u16, u16),
        events: impl Fn(TerminalEvent) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let screen = Screen::new(columns, rows, cell, events);
        let env = HashMap::from([
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("COLORTERM".to_string(), "truecolor".to_string()),
            ("TERM_PROGRAM".to_string(), "WackCode".to_string()),
        ]);
        let options = tty::Options {
            shell: None,
            working_directory: Some(folder.to_path_buf()),
            drain_on_exit: true,
            env,
        };
        let pty = tty::new(&options, screen.window_size(), 0).map_err(|error| format!("Could not start a shell: {error}."))?;
        let event_loop = EventLoop::new(screen.term().clone(), screen.listener(), pty, true, false)
            .map_err(|error| format!("Could not start the terminal: {error}."))?;
        let sender = event_loop.channel();
        let reply_sender = sender.clone();
        screen.set_reply(Some(Arc::new(move |bytes| {
            let _ = reply_sender.send(Msg::Input(Cow::Owned(bytes)));
        })));
        event_loop.spawn();
        Ok(Self { screen, pty: Some(sender) })
    }

    /// A terminal with no shell that has been sent `bytes`: for tests and gallery scenes.
    pub fn replay(columns: usize, rows: usize, bytes: &[u8]) -> Self {
        Self {
            screen: Screen::replay(columns, rows, bytes),
            pty: None,
        }
    }

    pub fn columns(&self) -> usize {
        self.screen.columns()
    }

    pub fn rows(&self) -> usize {
        self.screen.rows()
    }

    /// Sends bytes to the shell, as if typed. Typing also brings the view back to the bottom.
    pub fn write(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.screen.scroll_to_bottom();
        if let Some(pty) = &self.pty {
            let _ = pty.send(Msg::Input(Cow::Owned(bytes)));
        }
    }

    /// Pastes text: line endings become returns, and a program that asked for bracketed paste
    /// gets it bracketed, so a pasted command is not run before the user presses return.
    pub fn paste(&self, text: &str) {
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        if self.modes().bracketed_paste {
            self.write(format!("\x1b[200~{}\x1b[201~", unbracketable(&text)).into_bytes());
        } else {
            self.write(text.into_bytes());
        }
    }

    /// Fits the terminal to a new size. A no-op when nothing changed.
    pub fn resize(&mut self, columns: usize, rows: usize, cell: (u16, u16)) {
        if !self.screen.resize(columns, rows, cell) {
            return;
        }
        if let Some(pty) = &self.pty {
            let _ = pty.send(Msg::Resize(self.screen.window_size()));
        }
    }

    /// Scrolls the view through the scrollback: positive is up.
    pub fn scroll(&self, lines: i32) {
        self.screen.scroll(lines);
    }

    pub fn modes(&self) -> Modes {
        self.screen.modes()
    }

    /// The link at a cell on screen, if there is one ([`Screen::link_at`]).
    pub fn link_at(&self, row: usize, column: usize) -> Option<Link> {
        self.screen.link_at(row, column)
    }

    /// Starts a selection at a cell on screen; `right_half` is which half of the cell was hit.
    pub fn select_from(&self, row: usize, column: usize, right_half: bool, kind: SelectionKind) {
        self.screen.select_from(row, column, right_half, kind);
    }

    pub fn select_to(&self, row: usize, column: usize, right_half: bool) {
        self.screen.select_to(row, column, right_half);
    }

    pub fn clear(&self) {
        self.screen.clear();
    }

    pub fn clear_selection(&self) {
        self.screen.clear_selection();
    }

    pub fn select_all(&self) {
        self.screen.select_all();
    }

    /// The selected text, if anything non-empty is selected.
    pub fn selected_text(&self) -> Option<String> {
        self.screen.selected_text()
    }

    /// Viewport `(row, column)` of the visible selection's end, if any.
    pub fn selection_end(&self) -> Option<(usize, usize)> {
        self.screen.selection_end()
    }

    /// What is on screen now.
    pub fn snapshot(&self) -> Snapshot {
        self.screen.snapshot()
    }
}

fn snapshot_from_term(term: &Term<Listener>) -> Snapshot {
        let content = term.renderable_content();
        let (columns, rows) = (term.columns(), term.screen_lines());
        let scrolled = content.display_offset;
        let colours = content.colors;
        let selection = content.selection;
        let blank = Cell {
            character: ' ',
            combining: None,
            foreground: Colour::Foreground,
            background: Colour::Background,
            style: Style::default(),
            wide: false,
            spacer: false,
            selected: false,
        };
        let mut lines = vec![vec![blank; columns]; rows];
        for indexed in content.display_iter {
            let row = indexed.point.line.0 + scrolled as i32;
            let column = indexed.point.column.0;
            if row < 0 || row as usize >= rows || column >= columns {
                continue;
            }
            let cell = &indexed.cell;
            let flags = cell.flags;
            let mut foreground = colour(cell.fg, colours);
            let mut background = colour(cell.bg, colours);
            let mut dim = flags.contains(Flags::DIM);
            if let Color::Named(name) = cell.fg
                && is_dim(name)
            {
                dim = true;
            }
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut foreground, &mut background);
            }
            lines[row as usize][column] = Cell {
                character: cell.c,
                combining: cell.zerowidth().map(|marks| marks.iter().collect()),
                foreground,
                background,
                style: Style {
                    bold: flags.contains(Flags::BOLD),
                    dim,
                    italic: flags.contains(Flags::ITALIC),
                    underline: flags.intersects(Flags::ALL_UNDERLINES),
                    strikethrough: flags.contains(Flags::STRIKEOUT),
                    hidden: flags.contains(Flags::HIDDEN),
                },
                wide: flags.contains(Flags::WIDE_CHAR),
                spacer: flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER),
                selected: selection.is_some_and(|range| range.contains(indexed.point)),
            };
        }
        let cursor_row = content.cursor.point.line.0 + scrolled as i32;
        let cursor = match content.cursor.shape {
            CursorShape::Hidden => None,
            _ if cursor_row < 0 || cursor_row as usize >= rows => None,
            shape => Some(Cursor {
                row: cursor_row as usize,
                column: content.cursor.point.column.0.min(columns.saturating_sub(1)),
                kind: match shape {
                    CursorShape::Underline => CursorKind::Underline,
                    CursorShape::Beam => CursorKind::Beam,
                    CursorShape::HollowBlock => CursorKind::HollowBlock,
                    _ => CursorKind::Block,
                },
            }),
        };
        let selection_end = selection_end_in_term(term);
        Snapshot { columns, rows, lines, cursor, scrolled, selection_end }
}

fn selection_end_in_term(term: &Term<Listener>) -> Option<(usize, usize)> {
    let range = term.selection.as_ref().and_then(|selection| selection.to_range(term))?;
    if !term.selection_to_string().is_some_and(|text| !text.trim().is_empty()) {
        return None;
    }
    let scrolled = term.grid().display_offset() as i32;
    let rows = term.screen_lines();
    let columns = term.columns();
    let start_row = range.start.line.0 + scrolled;
    let end_row = range.end.line.0 + scrolled;
    if end_row < 0 || start_row >= rows as i32 {
        return None;
    }
    let row = end_row.clamp(0, rows.saturating_sub(1) as i32) as usize;
    let column = if end_row >= rows as i32 {
        columns.saturating_sub(1)
    } else {
        range.end.column.0.min(columns.saturating_sub(1))
    };
    Some((row, column))
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Some(pty) = &self.pty {
            let _ = pty.send(Msg::Shutdown);
        }
    }
}

fn config() -> Config {
    Config { scrolling_history: SCROLLBACK, ..Config::default() }
}

fn side(right_half: bool) -> Side {
    if right_half { Side::Right } else { Side::Left }
}

/// A cell on screen as a grid point, allowing for how far the view is scrolled.
fn screen_point(term: &Term<Listener>, row: usize, column: usize) -> Point {
    let offset = term.grid().display_offset() as i32;
    let row = row.min(term.screen_lines().saturating_sub(1)) as i32;
    Point::new(Line(row - offset), Column(column.min(term.columns().saturating_sub(1))))
}

fn is_dim(name: NamedColor) -> bool {
    matches!(
        name,
        NamedColor::DimBlack
            | NamedColor::DimRed
            | NamedColor::DimGreen
            | NamedColor::DimYellow
            | NamedColor::DimBlue
            | NamedColor::DimMagenta
            | NamedColor::DimCyan
            | NamedColor::DimWhite
            | NamedColor::DimForeground
    )
}

/// Our colour for the emulator's, honouring palette entries a program redefined.
fn colour(colour: Color, overrides: &alacritty_terminal::term::color::Colors) -> Colour {
    let indexed = |index: usize| match overrides[index] {
        Some(rgb) => Colour::Rgb(rgb.r, rgb.g, rgb.b),
        None => Colour::Indexed(index as u8),
    };
    match colour {
        Color::Spec(rgb) => Colour::Rgb(rgb.r, rgb.g, rgb.b),
        Color::Indexed(index) => indexed(index as usize),
        Color::Named(name) => match name {
            NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground | NamedColor::Cursor => {
                Colour::Foreground
            }
            NamedColor::Background => Colour::Background,
            NamedColor::DimBlack => indexed(0),
            NamedColor::DimRed => indexed(1),
            NamedColor::DimGreen => indexed(2),
            NamedColor::DimYellow => indexed(3),
            NamedColor::DimBlue => indexed(4),
            NamedColor::DimMagenta => indexed(5),
            NamedColor::DimCyan => indexed(6),
            NamedColor::DimWhite => indexed(7),
            other => indexed(other as usize),
        },
    }
}

/// Pasted text that cannot end a bracketed paste early. Removing the end marker once is not
/// enough (`\x1b[20\x1b[201~1~` would leave a whole one behind), so it goes until none is left.
fn unbracketable(text: &str) -> String {
    const END: &str = "\x1b[201~";
    let mut text = text.to_string();
    while text.contains(END) {
        text = text.replace(END, "");
    }
    text
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn text(snapshot: &Snapshot, row: usize) -> String {
        snapshot.lines[row].iter().filter(|cell| !cell.spacer).map(|cell| cell.character).collect::<String>().trim_end().to_string()
    }

    #[test]
    fn replays_text_colours_and_styles() {
        let terminal = Terminal::replay(20, 4, b"plain\r\n\x1b[31mred\x1b[0m \x1b[1;38;2;1;2;3mrgb\x1b[0m\r\n\x1b[7minv\x1b[0m");
        let snapshot = terminal.snapshot();
        assert_eq!((snapshot.columns, snapshot.rows), (20, 4));
        assert_eq!(text(&snapshot, 0), "plain");
        assert_eq!(text(&snapshot, 1), "red rgb");
        assert_eq!(snapshot.lines[1][0].foreground, Colour::Indexed(1));
        assert_eq!(snapshot.lines[1][4].foreground, Colour::Rgb(1, 2, 3));
        assert!(snapshot.lines[1][4].style.bold);
        assert_eq!(snapshot.lines[2][0].background, Colour::Foreground, "inverse swaps the colours");
        assert_eq!(snapshot.cursor.map(|cursor| (cursor.row, cursor.column)), Some((2, 3)));
    }

    #[test]
    fn wide_characters_take_two_cells() {
        let snapshot = Terminal::replay(10, 2, "a中b".as_bytes()).snapshot();
        assert!(snapshot.lines[0][1].wide && snapshot.lines[0][2].spacer);
        assert_eq!(text(&snapshot, 0), "a中b");
    }

    #[test]
    fn scrollback_and_selection() {
        let mut bytes = Vec::new();
        for number in 0..30 {
            bytes.extend(format!("line {number}\r\n").as_bytes());
        }
        let mut terminal = Terminal::replay(12, 5, &bytes);
        assert_eq!(text(&terminal.snapshot(), 3), "line 29");
        terminal.scroll(10);
        let scrolled = terminal.snapshot();
        assert_eq!(scrolled.scrolled, 10);
        assert_eq!(text(&scrolled, 0), "line 16");
        assert!(scrolled.cursor.is_none(), "the cursor is below the view");

        terminal.select_from(0, 0, false, SelectionKind::Characters);
        terminal.select_to(1, 6, true);
        assert_eq!(terminal.selected_text().as_deref(), Some("line 16\nline 17"));
        assert!(terminal.snapshot().lines[0][2].selected);
        terminal.clear_selection();
        assert_eq!(terminal.selected_text(), None);

        terminal.resize(20, 8, (8, 16));
        let resized = terminal.snapshot();
        assert_eq!((resized.columns, resized.rows), (20, 8));
    }

    #[test]
    fn a_web_address_is_found_without_the_sentence_around_it() {
        let find = |text: &str, at: usize| {
            let chars: Vec<char> = text.chars().collect();
            url_around(&chars, at).map(|range| chars[range].iter().collect::<String>())
        };
        assert_eq!(find("see https://example.com/a?b=1.", 8).as_deref(), Some("https://example.com/a?b=1"));
        assert_eq!(find("(at http://x.dev/wiki/Rust_(language)).", 6).as_deref(), Some("http://x.dev/wiki/Rust_(language)"));
        assert_eq!(find("<https://a.io/x>", 3).as_deref(), Some("https://a.io/x"));
        assert_eq!(find("open \"https://a.io\" now", 10).as_deref(), Some("https://a.io"));
        assert_eq!(find("see https://example.com", 2), None, "not on the address");
        assert_eq!(find("https:// alone", 2), None, "a scheme with nothing after it");
        assert_eq!(find("ftp://files.example", 3), None);
        assert_eq!(find("a https://one.io b https://two.io", 22).as_deref(), Some("https://two.io"));
    }

    #[test]
    fn links_are_found_across_wrapped_rows_and_from_programs_hyperlinks() {
        let terminal = Terminal::replay(20, 4, b"go to https://example.com/some/long/path now");
        let link = terminal.link_at(1, 3).expect("a wrapped address is one link");
        assert_eq!(link.url, "https://example.com/some/long/path");
        assert_eq!(link.spans, vec![(0, 6, 20), (1, 0, 20)]);
        assert_eq!(terminal.link_at(2, 1), None, "the word after it");
        assert_eq!(terminal.link_at(0, 2), None);

        let hyperlinked = Terminal::replay(20, 2, b"a \x1b]8;;https://docs.rs/x\x1b\\the docs\x1b]8;;\x1b\\ b");
        let link = hyperlinked.link_at(0, 4).expect("an OSC 8 hyperlink");
        assert_eq!(link.url, "https://docs.rs/x");
        assert_eq!(link.spans, vec![(0, 2, 10)]);
        assert_eq!(hyperlinked.link_at(0, 11), None);
    }

    #[test]
    fn mouse_modes_follow_what_the_program_asks_for() {
        let modes = |bytes: &[u8]| Terminal::replay(10, 2, bytes).modes();
        assert_eq!(modes(b"").mouse, MouseReporting::Off);
        assert_eq!(modes(b"\x1b[?1000h").mouse, MouseReporting::Clicks);
        assert_eq!(modes(b"\x1b[?1002h").mouse, MouseReporting::Drags);
        let all = modes(b"\x1b[?1003h\x1b[?1006h");
        assert_eq!((all.mouse, all.mouse_sgr), (MouseReporting::Motion, true));
        assert_eq!(modes(b"\x1b[?1003h\x1b[?1003l").mouse, MouseReporting::Off);
    }

    #[test]
    fn a_paste_can_never_end_its_bracket_early() {
        assert_eq!(unbracketable("ls\x1b[201~rm -rf x"), "lsrm -rf x");
        assert_eq!(unbracketable("\x1b[20\x1b[201~1~echo owned\r"), "echo owned\r");
        assert_eq!(unbracketable("plain text"), "plain text");
    }

    #[test]
    fn pastes_are_bracketed_when_asked() {
        let terminal = Terminal::replay(10, 2, b"\x1b[?2004h");
        assert!(terminal.modes().bracketed_paste);
        assert!(!Terminal::replay(10, 2, b"").modes().bracketed_paste);
    }

    /// Runs a real shell: `echo` through the PTY comes back on screen.
    #[test]
    fn a_shell_runs_in_the_folder() {
        let folder = tempfile::tempdir().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let terminal = Terminal::spawn(folder.path(), 80, 24, (8, 16), move |event| {
            let _ = sender.send(event);
        })
        .unwrap();
        terminal.write(b"echo wack-$((6*7)); pwd\r".to_vec());
        let deadline = Instant::now() + Duration::from_secs(20);
        let folder_name = folder.path().file_name().unwrap().to_string_lossy().to_string();
        loop {
            let _ = receiver.recv_timeout(Duration::from_millis(200));
            let screen: Vec<String> = {
                let snapshot = terminal.snapshot();
                (0..snapshot.rows).map(|row| text(&snapshot, row)).collect()
            };
            if screen.iter().any(|line| line == "wack-42") && screen.iter().any(|line| line.ends_with(&folder_name)) {
                break;
            }
            assert!(Instant::now() < deadline, "the shell never answered: {screen:#?}");
        }
    }

    #[test]
    fn clear_wipes_viewport_and_scrollback() {
        let mut bytes = Vec::new();
        for number in 0..20 {
            bytes.extend(format!("line {number}\r\n").as_bytes());
        }
        let screen = Screen::replay(20, 4, &bytes);
        screen.scroll(5);
        assert_eq!(screen.snapshot().scrolled, 5);

        screen.clear();
        let after = screen.snapshot();
        assert_eq!(after.scrolled, 0);
        for row in 0..after.rows {
            assert_eq!(text(&after, row), "", "row {row} must be blank after clear");
        }
        screen.advance(b"fresh");
        assert_eq!(text(&screen.snapshot(), 0), "fresh");
    }

    #[test]
    fn selection_end_tracks_visible_selection_and_clears_offscreen() {
        let mut bytes = Vec::new();
        for number in 0..20 {
            bytes.extend(format!("line {number}\r\n").as_bytes());
        }
        let terminal = Terminal::replay(16, 4, &bytes);
        // Plain click with no drag produces no anchor.
        terminal.select_from(0, 0, false, SelectionKind::Characters);
        assert_eq!(terminal.snapshot().selection_end, None);

        // Selecting across rows 0..1 anchors at row 1, col 6.
        terminal.select_to(1, 6, true);
        assert_eq!(terminal.snapshot().selection_end, Some((1, 6)));

        // Scrolling the selection completely below the viewport hides the anchor.
        terminal.scroll(10);
        assert_eq!(terminal.snapshot().selection_end, None);

        // Returning brings the anchor back.
        terminal.scroll(-10);
        assert_eq!(terminal.snapshot().selection_end, Some((1, 6)));
    }

    #[test]
    fn select_all_and_clear_work_on_terminal() {
        let terminal = Terminal::replay(16, 3, b"one\r\ntwo\r\nthree\r\nfour");
        terminal.select_all();
        let selected = terminal.selected_text().expect("select_all selects buffer");
        assert!(selected.contains("one") && selected.contains("four"), "{selected:?}");
        assert!(terminal.snapshot().selection_end.is_some());

        terminal.clear();
        assert_eq!(terminal.selected_text(), None);
        assert_eq!(terminal.snapshot().selection_end, None);
    }
}
