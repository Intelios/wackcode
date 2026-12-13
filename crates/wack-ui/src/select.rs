//! Click-and-drag text selection and copy across transcripts and panes.
//!
//! GPUI's `StyledText` and `InteractiveText` do not select text. This module wraps laid-out text
//! runs in [`SelectableText`] inside a [`SelectScope`], supporting:
//! - Character-by-character click-and-drag across single blocks, wrapped paragraphs, multi-line
//!   code/output sheets, and seamlessly across multiple blocks and transcript items (including
//!   items inside GPUI's virtual `list()`).
//! - Double-click word selection and triple-click line/paragraph selection (both extendable by
//!   dragging), plus Shift+click extension.
//! - Link coexistence: hovering a link shows a pointing hand; clicking without dragging opens it;
//!   dragging across it selects its text instead.
//! - Clean clipboard output: invisible pill padding (`grounds::PAD`) is stripped, and spans across
//!   blocks join with semantic separators (`\n\n` for paragraphs, `\n` for lines/diff rows, `\t`
//!   for table cells).
//! - Floating `Copy` pill (with brief `Copied` confirmation) and right-click `Copy` context menu,
//!   alongside `⌘C` / `Edit › Copy` and `Esc` to clear.
//!
//! Pure text, word/line boundary, spatial hit-testing and multi-block extraction logic lives in
//! plain functions and is unit-tested below.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    AnchoredPositionMode, AnyElement, App, AvailableSpace, Bounds, ClipboardItem, CursorStyle, DispatchPhase, Element,
    ElementId, FocusHandle, Global, GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId, IntoElement,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, SharedString, Style,
    StyledText, TextLayout, Window, anchored, deferred, div, fill, point, prelude::*, px, size,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    grounds::{self, Ground},
    icon::Icon,
    tags::Tag,
    theme::Theme,
    transcript::Handler,
    typography::{Type, Typography},
};

/// How long the floating Copy pill shows a `Copied` checkmark after copying.
const COPIED_FOR: Duration = Duration::from_millis(1400);
/// Pointer travel (in points) below which a press+release counts as a click rather than a drag.
const CLICK_SLOP: f32 = 3.0;

/// Which scrollable surface owns a set of selectable text blocks. Dragging inside one scope
/// never spills into an adjacent pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    Transcript,
    Agents,
    Changes,
    Tasks,
    Plan,
    Scene,
}

/// Deterministic reading-order identity within a [`Scope`]: `(item_index, sub_index)`.
///
/// Using structural indices instead of pixel `y` means selections survive scrolling inside GPUI's
/// virtual `list()` cleanly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockId(pub usize, pub usize);

/// Separator placed after a block when a selection spans into a following block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    Paragraph,
    Line,
    Cell,
}

impl Join {
    pub fn separator(self) -> &'static str {
        match self {
            Join::Paragraph => "\n\n",
            Join::Line => "\n",
            Join::Cell => "\t",
        }
    }
}

/// One endpoint of a selection: which block and byte offset inside its displayed text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPos {
    pub block: BlockId,
    pub offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragMode {
    Characters,
    Words { anchor_start: usize, anchor_end: usize },
    Lines { anchor_start: usize, anchor_end: usize },
}

#[derive(Clone, Debug)]
struct CachedBlock {
    text: SharedString,
    join: Join,
}

struct VisibleBlock {
    id: BlockId,
    bounds: Bounds<Pixels>,
    visible_bounds: Bounds<Pixels>,
    layout: TextLayout,
    text: SharedString,
    join: Join,
}

struct PendingLink {
    block: BlockId,
    range: Range<usize>,
    url: String,
    open: Handler<String>,
}

struct ActiveSelection {
    scope: Scope,
    anchor: TextPos,
    focus: TextPos,
    mode: DragMode,
    dragging: bool,
    mouse_down_pos: Point<Pixels>,
    pending_link: Option<PendingLink>,
    /// Snapshot of blocks seen in this scope while the selection is alive, so blocks that scroll
    /// out of a virtual list still contribute their text on Copy.
    cached: BTreeMap<BlockId, CachedBlock>,
    /// Visual bottom-right end of the highlighted text, in window coordinates, for the Copy pill.
    pill_anchor: Option<(BlockId, Point<Pixels>)>,
}

impl ActiveSelection {
    /// Ordered `(start, end)` endpoints in reading order.
    fn ordered(&self) -> (TextPos, TextPos) {
        match self.mode {
            DragMode::Characters => {
                if self.anchor <= self.focus {
                    (self.anchor, self.focus)
                } else {
                    (self.focus, self.anchor)
                }
            }
            DragMode::Words { anchor_start, anchor_end } | DragMode::Lines { anchor_start, anchor_end } => {
                let a_start = TextPos { block: self.anchor.block, offset: anchor_start };
                let a_end = TextPos { block: self.anchor.block, offset: anchor_end };
                if self.focus.block < self.anchor.block || (self.focus.block == self.anchor.block && self.focus.offset < anchor_start) {
                    (self.focus, a_end)
                } else if self.focus.block > self.anchor.block || (self.focus.block == self.anchor.block && self.focus.offset > anchor_end) {
                    (a_start, self.focus)
                } else {
                    (a_start, a_end)
                }
            }
        }
    }

    fn is_empty(&self) -> bool {
        let (start, end) = self.ordered();
        start == end
    }
}

#[derive(Default)]
struct Inner {
    active: Option<ActiveSelection>,
    visible: HashMap<Scope, Vec<VisibleBlock>>,
    focus: Option<FocusHandle>,
    copied_at: Option<Instant>,
    context_menu: Option<Point<Pixels>>,
}

/// Window-wide text selection state, shared across the transcript and panes.
#[derive(Clone, Default)]
pub struct Selection(Rc<RefCell<Inner>>);

impl Global for Selection {}

impl Selection {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads the window's shared selection from GPUI globals, falling back to an inert local one
    /// (for isolated unit/scene renders that did not register a global).
    pub fn of(cx: &App) -> Self {
        cx.try_global::<Selection>().cloned().unwrap_or_default()
    }

    /// Gives the selection the shell's focus handle so dragging text in a transcript or pane
    /// cleanly moves focus out of any focused terminal or input field for `⌘C` and `Esc`.
    pub fn set_focus(&self, focus: FocusHandle) {
        self.0.borrow_mut().focus = Some(focus);
    }

    /// A pre-settled selection for gallery scenes so highlighted text and the floating Copy pill
    /// can be visually verified.
    pub fn fixture(scope: Scope, start: TextPos, end: TextPos) -> Self {
        let selection = Self::new();
        selection.0.borrow_mut().active = Some(ActiveSelection {
            scope,
            anchor: start,
            focus: end,
            mode: DragMode::Characters,
            dragging: false,
            mouse_down_pos: point(px(0.), px(0.)),
            pending_link: None,
            cached: BTreeMap::new(),
            pill_anchor: None,
        });
        selection
    }

    /// Whether there is a non-empty text selection.
    pub fn has_selection(&self) -> bool {
        self.0.borrow().active.as_ref().is_some_and(|active| !active.is_empty())
    }

    /// Clears the selection and any open selection menu. Returns true if anything was cleared.
    pub fn clear(&self) -> bool {
        let mut inner = self.0.borrow_mut();
        let had = inner.active.is_some() || inner.context_menu.is_some();
        inner.active = None;
        inner.context_menu = None;
        inner.copied_at = None;
        had
    }

    /// Closes only the right-click selection context menu, keeping the highlight.
    pub fn close_menu(&self) -> bool {
        self.0.borrow_mut().context_menu.take().is_some()
    }

    /// Right-click selection menu position, when open.
    pub fn context_menu(&self) -> Option<Point<Pixels>> {
        let inner = self.0.borrow();
        let pos = inner.context_menu?;
        inner.active.as_ref().filter(|active| !active.is_empty())?;
        Some(pos)
    }

    /// Floating Copy pill position (window coordinates) and whether it is showing `Copied`
    /// confirmation. Hidden while dragging or while a context menu is open.
    pub fn pill(&self) -> Option<(Point<Pixels>, bool)> {
        let inner = self.0.borrow();
        if inner.context_menu.is_some() {
            return None;
        }
        let active = inner.active.as_ref()?;
        if active.dragging || active.is_empty() {
            return None;
        }
        let (_, pos) = active.pill_anchor?;
        let copied = inner.copied_at.is_some_and(|at| at.elapsed() < COPIED_FOR);
        Some((pos, copied))
    }

    /// The clean text currently selected across all spanned blocks, or `None` when empty.
    pub fn selected_text(&self) -> Option<String> {
        let inner = self.0.borrow();
        let active = inner.active.as_ref()?;
        let (start, end) = active.ordered();
        if start == end {
            return None;
        }
        let text = extract_text(&active.cached, start, end);
        (!text.is_empty()).then_some(text)
    }

    /// Copies the current selection to the clipboard and starts the brief `Copied` confirmation.
    /// Returns true if text was copied.
    pub fn copy_to_clipboard(&self, window: &mut Window, cx: &mut App) -> bool {
        let Some(text) = self.selected_text() else {
            return false;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        {
            let mut inner = self.0.borrow_mut();
            inner.copied_at = Some(Instant::now());
            inner.context_menu = None;
        }
        window.refresh();
        window
            .spawn(cx, async move |cx| {
                cx.background_executor().timer(COPIED_FOR).await;
                cx.update(|window, _| window.refresh()).ok();
            })
            .detach();
        true
    }

    fn begin_scope(&self, scope: Scope) {
        let mut inner = self.0.borrow_mut();
        inner.visible.entry(scope).or_default().clear();
        if let Some(active) = inner.active.as_mut()
            && active.scope == scope
        {
            active.pill_anchor = None;
        }
    }

    fn register_block(&self, scope: Scope, block: VisibleBlock) {
        let mut inner = self.0.borrow_mut();
        if let Some(active) = inner.active.as_mut()
            && active.scope == scope
        {
            active.cached.insert(block.id, CachedBlock { text: block.text.clone(), join: block.join });
        }
        inner.visible.entry(scope).or_default().push(block);
    }

    fn selected_range(&self, scope: Scope, id: BlockId, len: usize) -> Option<Range<usize>> {
        let inner = self.0.borrow();
        let active = inner.active.as_ref()?;
        if active.scope != scope {
            return None;
        }
        let (start, end) = active.ordered();
        if start == end || id < start.block || id > end.block {
            return None;
        }
        let from = if id == start.block { start.offset.min(len) } else { 0 };
        let to = if id == end.block { end.offset.min(len) } else { len };
        (from < to).then_some(from..to)
    }

    fn record_pill_anchor(&self, scope: Scope, id: BlockId, pos: Point<Pixels>) {
        let mut inner = self.0.borrow_mut();
        if let Some(active) = inner.active.as_mut()
            && active.scope == scope
            && active.pill_anchor.is_none_or(|(prev_id, _)| id >= prev_id)
        {
            active.pill_anchor = Some((id, pos));
        }
    }

    fn is_dragging(&self, scope: Scope) -> bool {
        self.0.borrow().active.as_ref().is_some_and(|active| active.scope == scope && active.dragging)
    }

    fn contains_point(&self, scope: Scope, id: BlockId, offset: usize) -> bool {
        let inner = self.0.borrow();
        let Some(active) = inner.active.as_ref() else { return false };
        if active.scope != scope || active.is_empty() {
            return false;
        }
        let (start, end) = active.ordered();
        let pos = TextPos { block: id, offset };
        pos >= start && pos <= end
    }

    fn open_context_menu(&self, position: Point<Pixels>) {
        self.0.borrow_mut().context_menu = Some(position);
    }

    fn focus_handle(&self) -> Option<FocusHandle> {
        self.0.borrow().focus.clone()
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_drag(
        &self,
        scope: Scope,
        block: BlockId,
        text: &str,
        offset: usize,
        position: Point<Pixels>,
        click_count: usize,
        shift: bool,
        pending_link: Option<PendingLink>,
    ) {
        let mut inner = self.0.borrow_mut();
        inner.context_menu = None;
        inner.copied_at = None;
        let offset = clamp_boundary(text, offset);

        // Shift+click extends an existing selection in the same scope.
        if shift
            && let Some(active) = inner.active.as_mut()
            && active.scope == scope
        {
            active.focus = TextPos { block, offset };
            active.dragging = true;
            active.pending_link = None;
            active.mouse_down_pos = position;
            return;
        }

        let (mode, anchor_offset, focus_offset) = match click_count {
            2 => {
                let range = word_range(text, offset);
                (DragMode::Words { anchor_start: range.start, anchor_end: range.end }, range.start, range.end)
            }
            n if n >= 3 => {
                let range = line_range(text, offset);
                (DragMode::Lines { anchor_start: range.start, anchor_end: range.end }, range.start, range.end)
            }
            _ => (DragMode::Characters, offset, offset),
        };

        let mut cached = BTreeMap::new();
        if let Some(blocks) = inner.visible.get(&scope) {
            for visible in blocks {
                cached.insert(visible.id, CachedBlock { text: visible.text.clone(), join: visible.join });
            }
        }
        inner.active = Some(ActiveSelection {
            scope,
            anchor: TextPos { block, offset: anchor_offset },
            focus: TextPos { block, offset: focus_offset },
            mode,
            dragging: true,
            mouse_down_pos: position,
            pending_link: if click_count <= 1 { pending_link } else { None },
            cached,
            pill_anchor: None,
        });
    }

    fn update_drag(&self, scope: Scope, position: Point<Pixels>) -> bool {
        let mut inner = self.0.borrow_mut();
        let Some(active) = inner.active.as_ref() else { return false };
        if active.scope != scope || !active.dragging {
            return false;
        }
        let anchor = active.anchor;
        let mode = active.mode;
        let Some(blocks) = inner.visible.get(&scope) else { return false };
        let Some((block, raw_offset, text_snap)) = hit_test_visible(blocks, position, Some(anchor)) else {
            return false;
        };
        let snapped_offset = match mode {
            DragMode::Characters => raw_offset,
            DragMode::Words { anchor_start, anchor_end } => {
                let word = word_range(&text_snap, raw_offset);
                if block < anchor.block || (block == anchor.block && raw_offset < anchor_start) {
                    word.start
                } else if block > anchor.block || (block == anchor.block && raw_offset > anchor_end) {
                    word.end
                } else {
                    anchor_end
                }
            }
            DragMode::Lines { anchor_start, anchor_end } => {
                let line = line_range(&text_snap, raw_offset);
                if block < anchor.block || (block == anchor.block && raw_offset < anchor_start) {
                    line.start
                } else if block > anchor.block || (block == anchor.block && raw_offset > anchor_end) {
                    line.end
                } else {
                    anchor_end
                }
            }
        };
        let next = TextPos { block, offset: snapped_offset };
        let Some(active) = inner.active.as_mut() else { return false };
        if active.focus != next {
            active.focus = next;
            return true;
        }
        false
    }

    fn end_drag(&self, scope: Scope, position: Point<Pixels>) -> Option<(String, Handler<String>)> {
        let mut inner = self.0.borrow_mut();
        let active = inner.active.as_mut()?;
        if active.scope != scope || !active.dragging {
            return None;
        }
        active.dragging = false;
        let dx = f32::from(position.x - active.mouse_down_pos.x);
        let dy = f32::from(position.y - active.mouse_down_pos.y);
        let clicked = dx * dx + dy * dy <= CLICK_SLOP * CLICK_SLOP;
        let pending = active.pending_link.take();

        let mut link_to_open = None;
        if clicked
            && let Some(link) = pending
            && let Some(blocks) = inner.visible.get(&scope)
            && let Some(block) = blocks.iter().find(|block| block.id == link.block)
            && block.visible_bounds.contains(&position)
            && let Ok(up_index) = block.layout.index_for_position(position)
            && link.range.contains(&up_index)
        {
            link_to_open = Some((link.url, link.open));
        }

        if inner.active.as_ref().is_some_and(ActiveSelection::is_empty) {
            inner.active = None;
        }
        link_to_open
    }
}

/// Wraps a scrollable region (transcript, Agents pane, Changes diff, Tasks output) so every
/// [`SelectableText`] inside it registers cleanly and shares a single window-level drag handler.
pub struct SelectScope {
    scope: Scope,
    selection: Selection,
    child: AnyElement,
}

impl SelectScope {
    pub fn new(scope: Scope, selection: Selection, child: impl IntoElement) -> Self {
        Self { scope, selection, child: child.into_any_element() }
    }
}

impl IntoElement for SelectScope {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SelectScope {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let id = self.child.request_layout(window, cx);
        (id, ())
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _: Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut App) {
        self.selection.begin_scope(self.scope);
        self.child.prepaint(window, cx);
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _: Bounds<Pixels>, _: &mut (), _: &mut (), window: &mut Window, cx: &mut App) {
        self.child.paint(window, cx);

        let scope = self.scope;
        let selection = self.selection.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, _| {
            if phase == DispatchPhase::Bubble && selection.is_dragging(scope) {
                if event.pressed_button != Some(MouseButton::Left) {
                    selection.end_drag(scope, event.position);
                    window.refresh();
                } else if selection.update_drag(scope, event.position) {
                    window.refresh();
                }
            }
        });

        let selection = self.selection.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && event.button == MouseButton::Left && selection.is_dragging(scope) {
                let link = selection.end_drag(scope, event.position);
                window.refresh();
                if let Some((url, open)) = link {
                    open(url, window, cx);
                }
            }
        });
    }
}

/// A selectable run of text (plain, styled, highlighted code, or rich Markdown with pills and
/// clickable links).
pub struct SelectableText {
    id: BlockId,
    scope: Scope,
    selection: Selection,
    text: SharedString,
    styled: StyledText,
    grounds: Vec<Ground>,
    font_size: f32,
    links: Vec<(Range<usize>, String)>,
    open_link: Option<Handler<String>>,
    join: Join,
    selection_color: Hsla,
}

impl SelectableText {
    /// Plain text inheriting the parent element's typography and text colour.
    pub fn plain(
        id: BlockId,
        scope: Scope,
        selection: Selection,
        text: impl Into<SharedString>,
        join: Join,
        selection_color: Hsla,
    ) -> Self {
        let text: SharedString = text.into();
        let styled = StyledText::new(text.clone());
        Self {
            id,
            scope,
            selection,
            text,
            styled,
            grounds: Vec::new(),
            font_size: 14.,
            links: Vec::new(),
            open_link: None,
            join,
            selection_color,
        }
    }

    /// Pre-styled text (Markdown runs, syntax-highlighted code, `@` mentions).
    pub fn styled(
        id: BlockId,
        scope: Scope,
        selection: Selection,
        text: impl Into<SharedString>,
        styled: StyledText,
        join: Join,
        selection_color: Hsla,
    ) -> Self {
        Self {
            id,
            scope,
            selection,
            text: text.into(),
            styled,
            grounds: Vec::new(),
            font_size: 14.,
            links: Vec::new(),
            open_link: None,
            join,
            selection_color,
        }
    }

    /// Rounded pills painted beneath stretches of text (inline code, `@` mentions).
    pub fn with_grounds(mut self, grounds: Vec<Ground>, font_size: f32) -> Self {
        self.grounds = grounds;
        self.font_size = font_size;
        self
    }

    /// Clickable link ranges inside the text: click opens, drag selects.
    pub fn with_links(mut self, links: Vec<(Range<usize>, String)>, open_link: Handler<String>) -> Self {
        self.links = links;
        self.open_link = Some(open_link);
        self
    }
}

impl IntoElement for SelectableText {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

pub struct SelectablePrepaint {
    hitbox: Option<Hitbox>,
    rects: Vec<Bounds<Pixels>>,
}

impl Element for SelectableText {
    type RequestLayoutState = ();
    type PrepaintState = SelectablePrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, inspector: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        self.styled.request_layout(None, inspector, window, cx)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> SelectablePrepaint {
        self.styled.prepaint(None, inspector, bounds, state, window, cx);
        let visible_bounds = bounds.intersect(&window.content_mask().bounds);
        let hitbox = (!visible_bounds.is_empty()).then(|| window.insert_hitbox(visible_bounds, HitboxBehavior::Normal));
        let layout = self.styled.layout().clone();
        self.selection.register_block(
            self.scope,
            VisibleBlock {
                id: self.id,
                bounds,
                visible_bounds,
                layout: layout.clone(),
                text: self.text.clone(),
                join: self.join,
            },
        );
        let mut rects = Vec::new();
        if let Some(range) = self.selection.selected_range(self.scope, self.id, self.text.len()) {
            rects = selection_rects(&layout, &range, &self.text);
            let mut last_visible: Option<Bounds<Pixels>> = None;
            for rect in &rects {
                if !visible_bounds.is_empty() && rect.bottom() > visible_bounds.top() && rect.top() < visible_bounds.bottom() {
                    last_visible = Some(*rect);
                }
            }
            if let Some(last) = last_visible {
                let anchor_x = last.right().clamp(visible_bounds.left(), visible_bounds.right());
                let anchor_y = last.bottom().min(visible_bounds.bottom());
                self.selection.record_pill_anchor(self.scope, self.id, point(anchor_x, anchor_y));
            }
        }
        SelectablePrepaint { hitbox, rects }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        prepaint: &mut SelectablePrepaint,
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = self.styled.layout().clone();

        // 1. Cursor style: pointing hand over a link (when not dragging), I-beam over selectable text.
        if let Some(hitbox) = prepaint.hitbox.as_ref()
            && hitbox.is_hovered(window)
        {
            let over_link = !self.links.is_empty()
                && !self.selection.is_dragging(self.scope)
                && layout
                    .index_for_position(window.mouse_position())
                    .ok()
                    .is_some_and(|ix| self.links.iter().any(|(range, _)| range.contains(&ix)));
            window.set_cursor_style(
                if over_link { CursorStyle::PointingHand } else { CursorStyle::IBeam },
                hitbox,
            );
        }

        // 2. Inline code / @mention grounds beneath selection & text.
        if !self.grounds.is_empty() {
            let line_height = f32::from(layout.line_height());
            let left = f32::from(layout.bounds().left());
            let high = (self.font_size * 1.32).min(line_height);
            let inset = (line_height - high) / 2.;
            for ground in &self.grounds {
                let at = |index: usize| layout.position_for_index(index).map(|p| (f32::from(p.x), f32::from(p.y)));
                for (y, from, to) in grounds::rows(&ground.range, layout.len(), at, left) {
                    let rect = Bounds::new(
                        point(px(from - grounds::PAD_X), px(y + inset)),
                        size(px((to - from) + 2. * grounds::PAD_X), px(high)),
                    );
                    let mut quad = fill(rect, ground.colour).corner_radii(px(grounds::RADIUS));
                    if let Some(edge) = ground.edge {
                        quad = quad.border_widths(px(1.)).border_color(edge);
                    }
                    window.paint_quad(quad);
                }
            }
        }

        // 3. Selection highlight quads beneath glyphs.
        let count = prepaint.rects.len();
        for (ix, rect) in prepaint.rects.iter().enumerate() {
            let radii = if count == 1 {
                gpui::Corners::all(px(3.))
            } else {
                let top = if ix == 0 { px(3.) } else { px(1.) };
                let bottom = if ix + 1 == count { px(3.) } else { px(1.) };
                gpui::Corners { top_left: top, top_right: top, bottom_right: bottom, bottom_left: bottom }
            };
            window.paint_quad(fill(*rect, self.selection_color).corner_radii(radii));
        }

        // 4. Text glyphs on top.
        self.styled.paint(None, inspector, bounds, &mut (), &mut (), window, cx);

        // 5. Mouse down to begin selection, extend with Shift, or open right-click Copy menu.
        if let Some(hitbox) = prepaint.hitbox.clone() {
            let selection = self.selection.clone();
            let scope = self.scope;
            let id = self.id;
            let text = self.text.clone();
            let links = std::mem::take(&mut self.links);
            let open_link = self.open_link.take();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                    return;
                }
                let offset = index_for_point(&layout, &text, event.position);
                match event.button {
                    MouseButton::Left => {
                        let pending_link = open_link.as_ref().and_then(|open| {
                            if event.modifiers.shift || event.click_count > 1 {
                                return None;
                            }
                            let exact = layout.index_for_position(event.position).ok()?;
                            let (range, url) = links.iter().find(|(range, _)| range.contains(&exact))?;
                            Some(PendingLink { block: id, range: range.clone(), url: url.clone(), open: open.clone() })
                        });
                        if let Some(focus) = selection.focus_handle() {
                            window.focus(&focus, cx);
                        }
                        selection.begin_drag(
                            scope,
                            id,
                            &text,
                            offset,
                            event.position,
                            event.click_count,
                            event.modifiers.shift,
                            pending_link,
                        );
                        cx.stop_propagation();
                        window.refresh();
                    }
                    MouseButton::Right if selection.contains_point(scope, id, offset) => {
                        selection.open_context_menu(event.position);
                        cx.stop_propagation();
                        window.refresh();
                    }
                    _ => {}
                }
            });
        }
    }
}

/// Floating `Copy` pill anchored just below the end of a settled selection, matching WackCode's
/// terminal selection pill aesthetic.
pub fn copy_pill(selection: Selection, position: Point<Pixels>, copied: bool, theme: &Theme, still: bool) -> AnyElement {
    let offset_pos = point((position.x - px(58.)).max(px(8.)), position.y + px(6.));
    let hover = theme.hover;
    let accent_line = theme.accent_line;
    let body = if copied {
        div()
            .flex()
            .items_center()
            .gap(px(5.))
            .child(Icon::Check.view(px(12.), theme.success))
            .child(div().typography(Type::Small).font_weight(gpui::FontWeight::SEMIBOLD).text_color(theme.success).child("Copied"))
    } else {
        div()
            .flex()
            .items_center()
            .gap(px(5.))
            .child(Icon::Copy.view(px(12.), theme.accent_text))
            .child(div().typography(Type::Small).font_weight(gpui::FontWeight::SEMIBOLD).text_color(theme.text).child("Copy"))
    };
    let pill = div()
        .id("selection-copy-pill")
        .occlude()
        .h(px(26.))
        .px(px(10.))
        .rounded_full()
        .flex()
        .items_center()
        .bg(theme.raised)
        .border_1()
        .border_color(theme.border_strong)
        .shadow_md()
        .cursor_pointer()
        .hover(move |pill| pill.bg(hover).border_color(accent_line))
        // Keep the selection alive until on_click runs.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            selection.copy_to_clipboard(window, cx);
        })
        .child(body);
    let pill: AnyElement = if still {
        pill.tag("selection-copy-pill").into_any_element()
    } else {
        crate::motion::enter("selection-pill-arrive", pill).tag("selection-copy-pill").into_any_element()
    };
    deferred(
        anchored()
            .position_mode(AnchoredPositionMode::Window)
            .position(offset_pos)
            .snap_to_window_with_margin(px(8.))
            .child(pill),
    )
    .with_priority(2)
    .into_any_element()
}

/// Right-click context menu for an active text selection (`Copy ⌘C`).
pub fn context_menu(selection: Selection, position: Point<Pixels>, viewport: gpui::Size<Pixels>, theme: &Theme) -> AnyElement {
    let close_left = selection.clone();
    let close_right = selection.clone();
    let backdrop = anchored()
        .position_mode(AnchoredPositionMode::Window)
        .position(point(px(0.), px(0.)))
        .child(
            div()
                .id("selection-menu-backdrop")
                .w(viewport.width)
                .h(viewport.height)
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    close_left.close_menu();
                    cx.stop_propagation();
                    window.refresh();
                })
                .on_mouse_down(MouseButton::Right, move |_, window, cx| {
                    close_right.close_menu();
                    cx.stop_propagation();
                    window.refresh();
                }),
        );
    let hover = theme.hover;
    let copy_sel = selection.clone();
    let card = div()
        .id("selection-context-menu")
        .occlude()
        .w(px(176.))
        .p(px(5.))
        .rounded(px(12.))
        .bg(theme.raised)
        .border_1()
        .border_color(theme.border_strong)
        .shadow_lg()
        .flex()
        .flex_col()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .id("selection-menu-copy")
                .h(px(30.))
                .px(px(10.))
                .rounded(px(8.))
                .flex()
                .items_center()
                .gap(px(9.))
                .cursor_pointer()
                .hover(move |row| row.bg(hover))
                .on_click(move |_, window, cx| {
                    copy_sel.copy_to_clipboard(window, cx);
                })
                .child(Icon::Copy.view(px(13.), theme.text_dim))
                .child(div().flex_1().typography(Type::Ui).text_color(theme.text).child("Copy"))
                .child(div().typography(Type::Small).text_color(theme.text_faint).child("⌘C")),
        );
    let menu = anchored()
        .position_mode(AnchoredPositionMode::Window)
        .position(position)
        .snap_to_window_with_margin(px(8.))
        .child(crate::motion::enter("arrive-selection-menu", card).tag("selection-context-menu"));
    div()
        .child(deferred(backdrop).with_priority(3))
        .child(deferred(menu).with_priority(4))
        .into_any_element()
}

/// Top-level window overlay that renders the floating `Copy` pill or right-click `Copy` menu
/// using the current frame's freshly prepainted selection anchor (zero 1-frame scroll lag, and
/// works on frame 1 in headless gallery scenes).
pub struct Overlay {
    selection: Selection,
    theme: Theme,
    still: bool,
}

impl Overlay {
    pub fn new(selection: Selection, theme: Theme, still: bool) -> Self {
        Self { selection, theme, still }
    }
}

impl IntoElement for Overlay {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Overlay {
    type RequestLayoutState = ();
    type PrepaintState = Option<AnyElement>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let style = Style { position: gpui::Position::Absolute, ..Style::default() };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let viewport = window.viewport_size();
        let mut child = if let Some(pos) = self.selection.context_menu() {
            context_menu(self.selection.clone(), pos, viewport, &self.theme)
        } else if let Some((pos, copied)) = self.selection.pill() {
            copy_pill(self.selection.clone(), pos, copied, &self.theme, self.still)
        } else {
            return None;
        };
        let space = size(AvailableSpace::Definite(viewport.width), AvailableSpace::Definite(viewport.height));
        child.prepaint_as_root(point(px(0.), px(0.)), space, window, cx);
        Some(child)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        child: &mut Option<AnyElement>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(child) = child.as_mut() {
            child.paint(window, cx);
        }
    }
}

// --- Pure geometry, hit-testing and text helpers ---

/// Maps a window point into the nearest valid UTF-8 byte boundary inside `text`.
///
/// Uses [`gpui::WrappedLineLayout::closest_index_for_position`] so clicking or dragging across
/// the right half of a character snaps to the boundary after it (matching native macOS text
/// selection), and clamps the bottom edge of each line so hitting `y == line_bottom` never wraps
/// back to offset 0.
fn index_for_point(layout: &TextLayout, text: &str, position: Point<Pixels>) -> usize {
    let bounds = layout.bounds();
    if position.y < bounds.top() {
        return 0;
    }
    let line_height = layout.line_height();
    let layouts = layout.line_layouts();
    let mut line_top = bounds.top();
    let mut line_start_ix = 0usize;

    for (ix, line) in layouts.iter().enumerate() {
        let height = line.size(line_height).height;
        let line_bottom = line_top + height;
        let is_last = ix + 1 == layouts.len();
        if !is_last && position.y >= line_bottom {
            line_top = line_bottom;
            line_start_ix += line.len() + 1;
            continue;
        }
        if position.y >= line_bottom {
            return text.len();
        }
        let local_y = (position.y - line_top).clamp(px(0.), (height - px(0.5)).max(px(0.)));
        let local = point(position.x - bounds.left(), local_y);
        let within = match line.closest_index_for_position(local, line_height) {
            Ok(offset) | Err(offset) => offset,
        };
        return clamp_boundary(text, line_start_ix + within);
    }

    text.len()
}

/// Computes visual highlight rectangles for `range` across hard newlines and soft-wrapped rows.
fn selection_rects(layout: &TextLayout, range: &Range<usize>, text: &str) -> Vec<Bounds<Pixels>> {
    let mut rects = Vec::new();
    let end = range.end.min(text.len());
    let start = range.start.min(end);
    if start >= end {
        return rects;
    }
    let bounds = layout.bounds();
    let line_height = layout.line_height();
    let layouts = layout.line_layouts();
    let mut line_y = bounds.top();
    let mut hard_start = 0usize;

    for (hard_text, wrapped) in text.split('\n').zip(layouts.iter()) {
        let hard_end = hard_start + hard_text.len();
        let visual_rows = wrapped.wrap_boundaries.len() + 1;
        if end <= hard_start {
            break;
        }
        if start <= hard_end {
            if hard_text.is_empty() {
                // Blank line spanned inside a multi-line selection gets a small visible bar.
                if start <= hard_start && end > hard_start {
                    rects.push(Bounds::new(point(bounds.left(), line_y), size(px(6.), line_height)));
                }
            } else {
                let local_start = start.saturating_sub(hard_start).min(hard_text.len());
                let local_end = end.saturating_sub(hard_start).min(hard_text.len());
                let mut row_bounds = Vec::with_capacity(visual_rows + 1);
                row_bounds.push(0usize);
                for boundary in &wrapped.wrap_boundaries {
                    if let Some(run) = wrapped.unwrapped_layout.runs.get(boundary.run_ix)
                        && let Some(glyph) = run.glyphs.get(boundary.glyph_ix)
                    {
                        row_bounds.push(glyph.index.min(hard_text.len()));
                    }
                }
                row_bounds.push(hard_text.len());

                for r in 0..row_bounds.len().saturating_sub(1) {
                    let rs = row_bounds[r];
                    let re = row_bounds[r + 1];
                    let s = local_start.max(rs);
                    let e = local_end.min(re);
                    if s < e {
                        let row_start_x = wrapped.unwrapped_layout.x_for_index(rs);
                        let x0 = bounds.left() + (wrapped.unwrapped_layout.x_for_index(s) - row_start_x);
                        let x1 = bounds.left() + (wrapped.unwrapped_layout.x_for_index(e) - row_start_x);
                        let width = (x1 - x0).max(px(2.));
                        rects.push(Bounds::new(point(x0, line_y + line_height * r as f32), size(width, line_height)));
                    }
                }
            }
        }
        line_y += line_height * visual_rows as f32;
        hard_start = hard_end + 1;
    }
    rects
}

/// Spatial hit-test over visible blocks in a scope during a drag: exact block hit first, then
/// horizontal band match (for short lines / table rows / gutters), then vertical gap clamping.
fn hit_test_visible(blocks: &[VisibleBlock], pos: Point<Pixels>, anchor: Option<TextPos>) -> Option<(BlockId, usize, SharedString)> {
    if blocks.is_empty() {
        return None;
    }
    // 1. Direct hit inside a visible block.
    if let Some(block) = blocks.iter().find(|block| block.visible_bounds.contains(&pos)) {
        return Some((block.id, index_for_point(&block.layout, &block.text, pos), block.text.clone()));
    }
    // 2. Pointer is on the same horizontal band as one or more blocks (e.g. gutter or beside a short line).
    let band_hit = blocks
        .iter()
        .filter(|block| !block.visible_bounds.is_empty() && pos.y >= block.visible_bounds.top() && pos.y <= block.visible_bounds.bottom())
        .min_by(|a, b| horizontal_distance(a.visible_bounds, pos.x).total_cmp(&horizontal_distance(b.visible_bounds, pos.x)));
    if let Some(block) = band_hit {
        let clamped_x = pos.x.clamp(block.bounds.left(), block.bounds.right());
        let clamped = point(clamped_x, pos.y);
        return Some((block.id, index_for_point(&block.layout, &block.text, clamped), block.text.clone()));
    }
    // 3. Pointer is above, below, or in a vertical gap between blocks.
    let mut non_empty: Vec<&VisibleBlock> = blocks.iter().filter(|block| !block.visible_bounds.is_empty()).collect();
    if non_empty.is_empty() {
        return None;
    }
    non_empty.sort_by_key(|a| a.id);
    let first = non_empty[0];
    if pos.y < first.visible_bounds.top() {
        return Some((first.id, 0, first.text.clone()));
    }
    let last = *non_empty.last().unwrap();
    if pos.y > last.visible_bounds.bottom() {
        return Some((last.id, last.text.len(), last.text.clone()));
    }
    // Strictly between `above` and `below`.
    let above = non_empty.iter().rfind(|block| block.visible_bounds.bottom() <= pos.y).copied();
    let below = non_empty.iter().find(|block| block.visible_bounds.top() >= pos.y).copied();
    match (above, below) {
        (Some(above), Some(below)) => {
            let dragging_up = anchor.is_some_and(|anchor| anchor.block >= below.id);
            if dragging_up {
                Some((below.id, 0, below.text.clone()))
            } else {
                Some((above.id, above.text.len(), above.text.clone()))
            }
        }
        (Some(block), None) => Some((block.id, block.text.len(), block.text.clone())),
        (None, Some(block)) => Some((block.id, 0, block.text.clone())),
        (None, None) => None,
    }
}

fn horizontal_distance(bounds: Bounds<Pixels>, x: Pixels) -> f32 {
    if x < bounds.left() {
        f32::from(bounds.left() - x)
    } else if x > bounds.right() {
        f32::from(x - bounds.right())
    } else {
        0.0
    }
}

/// Clamps `offset` into `0..=text.len()` on a valid UTF-8 character boundary.
pub fn clamp_boundary(text: &str, offset: usize) -> usize {
    let mut at = offset.min(text.len());
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Strips invisible thin-space pill padding (`grounds::PAD`) from copied text.
pub fn clean_copied_text(raw: &str) -> String {
    raw.replace(grounds::PAD, "")
}

/// The word surrounding `offset`, for double-click selection (consistent with `TextField`).
pub fn word_range(text: &str, offset: usize) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }
    let offset = clamp_boundary(text, offset);
    for (start, word) in text.split_word_bound_indices() {
        let end = start + word.len();
        if offset < end || end == text.len() {
            // Trim invisible pill-padding thin spaces at word boundaries.
            let pad = grounds::PAD;
            let trimmed_start = if word.starts_with(pad) && end - start > pad.len() { start + pad.len() } else { start };
            let trimmed_end = if word.ends_with(pad) && end - trimmed_start > pad.len() { end - pad.len() } else { end };
            return trimmed_start..trimmed_end;
        }
    }
    offset..offset
}

/// The hard line containing `offset` (or the whole block if it has no newlines), for triple-click.
pub fn line_range(text: &str, offset: usize) -> Range<usize> {
    let offset = clamp_boundary(text, offset);
    let start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
    let end = text[offset..].find('\n').map_or(text.len(), |index| offset + index);
    start..end
}

/// Extracts and joins clean text between `start` and `end` across cached blocks in reading order.
fn extract_text(blocks: &BTreeMap<BlockId, CachedBlock>, start: TextPos, end: TextPos) -> String {
    let (start, end) = if start <= end { (start, end) } else { (end, start) };
    if start == end {
        return String::new();
    }
    let mut out = String::new();
    let mut prev_join: Option<Join> = None;
    for (&id, block) in blocks.range(start.block..=end.block) {
        let from = if id == start.block { clamp_boundary(&block.text, start.offset) } else { 0 };
        let to = if id == end.block { clamp_boundary(&block.text, end.offset) } else { block.text.len() };
        if from > to {
            continue;
        }
        let piece = clean_copied_text(&block.text[from..to]);
        if let Some(join) = prev_join {
            out.push_str(join.separator());
        }
        out.push_str(&piece);
        prev_join = Some(block.join);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_and_line_ranges_match_expected_boundaries() {
        let text = "Hello, world!\nSecond line here";
        assert_eq!(&text[word_range(text, 1)], "Hello");
        assert_eq!(&text[word_range(text, 8)], "world");
        assert_eq!(&text[line_range(text, 3)], "Hello, world!");
        assert_eq!(&text[line_range(text, 20)], "Second line here");
    }

    #[test]
    fn clean_copied_text_strips_pill_padding_thin_spaces() {
        let padded = format!("Run {}cargo test{} in {}@crates/wack-ui{}.", grounds::PAD, grounds::PAD, grounds::PAD, grounds::PAD);
        assert_eq!(clean_copied_text(&padded), "Run cargo test in @crates/wack-ui.");
    }

    #[test]
    fn extracts_single_and_multi_block_selections_with_semantic_separators() {
        let mut blocks = BTreeMap::new();
        blocks.insert(BlockId(0, 0), CachedBlock { text: "First paragraph.".into(), join: Join::Paragraph });
        blocks.insert(BlockId(0, 1), CachedBlock { text: "Line one".into(), join: Join::Line });
        blocks.insert(BlockId(0, 2), CachedBlock { text: "Line two".into(), join: Join::Paragraph });
        blocks.insert(BlockId(1, 0), CachedBlock { text: "Next item.".into(), join: Join::Paragraph });

        // Single block, reversed order normalizes cleanly.
        let single = extract_text(
            &blocks,
            TextPos { block: BlockId(0, 0), offset: 15 },
            TextPos { block: BlockId(0, 0), offset: 6 },
        );
        assert_eq!(single, "paragraph");

        // Across paragraphs, list/diff lines, and into the next item.
        let multi = extract_text(
            &blocks,
            TextPos { block: BlockId(0, 0), offset: 6 },
            TextPos { block: BlockId(1, 0), offset: 4 },
        );
        assert_eq!(multi, "paragraph.\n\nLine one\nLine two\n\nNext");
    }

    #[test]
    fn cell_join_uses_tabs_between_table_cells() {
        let mut blocks = BTreeMap::new();
        blocks.insert(BlockId(0, 0), CachedBlock { text: "File".into(), join: Join::Cell });
        blocks.insert(BlockId(0, 1), CachedBlock { text: "Lines".into(), join: Join::Line });
        blocks.insert(BlockId(0, 2), CachedBlock { text: "retry.rs".into(), join: Join::Cell });
        blocks.insert(BlockId(0, 3), CachedBlock { text: "142".into(), join: Join::Paragraph });

        let text = extract_text(
            &blocks,
            TextPos { block: BlockId(0, 0), offset: 0 },
            TextPos { block: BlockId(0, 3), offset: 3 },
        );
        assert_eq!(text, "File\tLines\nretry.rs\t142");
    }

    #[test]
    fn clamp_boundary_never_splits_multibyte_utf8() {
        let text = "Hello — 世界";
        for offset in 0..=text.len() + 4 {
            let clamped = clamp_boundary(text, offset);
            assert!(text.is_char_boundary(clamped));
        }
    }

    #[test]
    fn word_range_trims_inline_pill_padding() {
        let pad = grounds::PAD;
        let text = format!("Use {pad}cargo{pad} here");
        let cargo_offset = text.find("cargo").unwrap() + 2;
        assert_eq!(&text[word_range(&text, cargo_offset)], "cargo");
    }

    #[test]
    fn diff_blank_lines_are_preserved_across_line_joined_blocks() {
        let mut blocks = BTreeMap::new();
        blocks.insert(BlockId(0, 0), CachedBlock { text: "fn a() {}".into(), join: Join::Line });
        blocks.insert(BlockId(1, 0), CachedBlock { text: "".into(), join: Join::Line });
        blocks.insert(BlockId(2, 0), CachedBlock { text: "fn b() {}".into(), join: Join::Line });

        let text = extract_text(
            &blocks,
            TextPos { block: BlockId(0, 0), offset: 0 },
            TextPos { block: BlockId(2, 0), offset: 9 },
        );
        assert_eq!(text, "fn a() {}\n\nfn b() {}");
    }

    #[test]
    fn word_and_line_drag_modes_keep_anchor_unit_covered_in_both_directions() {
        let make = |mode: DragMode, anchor: TextPos, focus: TextPos| ActiveSelection {
            scope: Scope::Transcript,
            anchor,
            focus,
            mode,
            dragging: true,
            mouse_down_pos: point(px(0.), px(0.)),
            pending_link: None,
            cached: BTreeMap::new(),
            pill_anchor: None,
        };
        let mode = DragMode::Words { anchor_start: 6, anchor_end: 11 };
        let anchor = TextPos { block: BlockId(1, 0), offset: 6 };

        // Dragging backwards keeps the anchor word's end included.
        let back = make(mode, anchor, TextPos { block: BlockId(1, 0), offset: 0 });
        assert_eq!(back.ordered(), (TextPos { block: BlockId(1, 0), offset: 0 }, TextPos { block: BlockId(1, 0), offset: 11 }));

        // Dragging forwards keeps the anchor word's start included.
        let fwd = make(mode, anchor, TextPos { block: BlockId(1, 0), offset: 18 });
        assert_eq!(fwd.ordered(), (TextPos { block: BlockId(1, 0), offset: 6 }, TextPos { block: BlockId(1, 0), offset: 18 }));

        // Staying inside the anchor word keeps the full word selected.
        let inside = make(mode, anchor, TextPos { block: BlockId(1, 0), offset: 8 });
        assert_eq!(inside.ordered(), (TextPos { block: BlockId(1, 0), offset: 6 }, TextPos { block: BlockId(1, 0), offset: 11 }));
    }

    #[test]
    fn selection_begin_drag_handles_double_triple_and_shift_clicks() {
        let selection = Selection::new();
        let text = "Hello world\nSecond line";
        let pos = point(px(10.), px(10.));

        // Double click selects the word under cursor.
        selection.begin_drag(Scope::Transcript, BlockId(0, 0), text, 7, pos, 2, false, None);
        selection.0.borrow_mut().active.as_mut().unwrap().cached.insert(BlockId(0, 0), CachedBlock { text: text.into(), join: Join::Paragraph });
        assert_eq!(selection.selected_text().as_deref(), Some("world"));

        // Shift+click extends to a new offset in the same scope.
        selection.begin_drag(Scope::Transcript, BlockId(0, 0), text, text.len(), pos, 1, true, None);
        assert_eq!(selection.selected_text().as_deref(), Some("world\nSecond line"));

        // Triple click selects the full line.
        selection.begin_drag(Scope::Transcript, BlockId(0, 0), text, 2, pos, 3, false, None);
        selection.0.borrow_mut().active.as_mut().unwrap().cached.insert(BlockId(0, 0), CachedBlock { text: text.into(), join: Join::Paragraph });
        assert_eq!(selection.selected_text().as_deref(), Some("Hello world"));

        // Context menu closes independently from clearing selection.
        selection.open_context_menu(pos);
        assert!(selection.context_menu().is_some());
        assert!(selection.close_menu());
        assert!(selection.context_menu().is_none());
        assert!(selection.has_selection());
        assert!(selection.clear());
        assert!(!selection.has_selection());
    }
}
