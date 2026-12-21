//! Draws a chat's docks from a [`Solution`]: each stack with its tabs, the lines between them,
//! the handles that resize them, and the drop zones shown while a tab is dragged.
//!
//! Everything is placed absolutely from the solver's rectangles, so what is drawn is exactly what
//! the property tests checked. Views never change the layout themselves: they dispatch actions
//! (`ActivatePane`, `MovePane`…) and drag values ([`Resizing`], [`DraggedTab`]) that the shell
//! applies to the chat, so a gallery scene draws the same docks and simply ignores them.
//!
//! The right dock is the side panel, a pane of its own beside the stage that runs the frame's full
//! height; its top stack's bar, as tall as the title strip, also holds version 2's "+" (a menu of
//! the panes not open yet) and Hide. The bottom dock lies under the transcript inside the stage,
//! on `theme.dock`, a step back from the lit page. A stack's tabs are pills centred in their bar,
//! each with its pane's icon, the one in front raised with the accent's rim, as the chat tabs' bead
//! is.

use gpui::{
    AnyElement, App, Context, CursorStyle, Hsla, IntoElement, Pixels, Point, SharedString, Window, div, prelude::*, px,
};

use super::{
    ChatPanes, Layout, PaneModel, PaneId, Stack, Target,
    changes,
    layout::{Axis, Dock, Edge, PaneKind},
    solve::{Rect, STRIP_HEIGHT, Solution, StackPlace},
};
use crate::{
    actions::{ActivatePane, ClosePaneId, ClosePaneMenu, EqualizeSplit, HideSidePanel, MovePane, NewTerminalWith, OpenPaneKind, ResetDockSize, TogglePaneMenu},
    icon::Icon,
    motion,
    tags::Tag,
    theme::Theme,
    typography::{Type, Typography},
};

/// The key context of a stack, where ⌘W closes the pane in front rather than the chat tab.
pub const PANE_CONTEXT: &str = "Pane";
pub const HEADER_HEIGHT: f32 = 34.;
/// A tab's pill.
/// The width a pane tab's close button answers to.
const CLOSE_HIT: f32 = 24.;
const TAB_HEIGHT: f32 = 24.;
/// How far either side of a line its resize handle reaches.
const HANDLE_REACH: f32 = 3.;
/// The share of a stack, from each edge, that drops a tab beside it rather than into it.
const EDGE_SHARE: f32 = 0.25;

/// What a resize handle drags. The shell turns the mouse position into a size.
#[derive(Clone, Debug, PartialEq)]
pub enum Resizing {
    Dock(Dock),
    /// The boundary between children `index` and `index + 1` of the split at `path`, which
    /// together span `total` points from `start` (window x for a row, content y for a column).
    Split { dock: Dock, path: Vec<usize>, index: usize, axis: Axis, start: f32, total: f32 },
}

/// Drawn under the pointer while a resize handle is dragged: nothing, the panes move instead.
pub struct ResizeGhost;

impl Render for ResizeGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// A tab being dragged to another stack, beside one, or into a dock.
#[derive(Clone, Debug)]
pub struct DraggedTab {
    pub pane: PaneId,
    pub title: SharedString,
}

impl Render for DraggedTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx);
        div()
            .h(px(28.))
            .px(px(12.))
            .rounded(px(8.))
            .flex()
            .items_center()
            .bg(theme.raised)
            .border_1()
            .border_color(theme.border_strong)
            .shadow_md()
            .typography(Type::UiStrong)
            .text_color(theme.text)
            .child(self.title.clone())
    }
}

/// Where in a stack a dragged tab would land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone {
    /// Into the stack, as a tab.
    Center,
    Edge(Edge),
}

/// The zone of `rect` (a stack, in content coordinates) under `x`, `y`; `None` outside it. Over
/// the tab bar is always the stack itself.
pub fn zone(rect: Rect, x: f32, y: f32) -> Option<Zone> {
    if x < rect.x || x >= rect.right() || y < rect.y || y >= rect.bottom() {
        return None;
    }
    let body = Rect { y: rect.y + HEADER_HEIGHT, height: (rect.height - HEADER_HEIGHT).max(1.), ..rect };
    if y < body.y {
        return Some(Zone::Center);
    }
    let across = (x - body.x) / body.width.max(1.);
    let down = (y - body.y) / body.height;
    let nearest = [(Edge::Left, across), (Edge::Right, 1. - across), (Edge::Top, down), (Edge::Bottom, 1. - down)]
        .into_iter()
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .filter(|(_, distance)| *distance < EDGE_SHARE);
    Some(nearest.map_or(Zone::Center, |(edge, _)| Zone::Edge(edge)))
}

/// The part of a stack a zone lights up: the half a new stack would take, or all of it.
pub fn zone_rect(rect: Rect, zone: Zone) -> Rect {
    let body = Rect { y: rect.y + HEADER_HEIGHT, height: (rect.height - HEADER_HEIGHT).max(0.), ..rect };
    match zone {
        Zone::Center => body,
        Zone::Edge(Edge::Left) => Rect { width: body.width / 2., ..body },
        Zone::Edge(Edge::Right) => Rect { x: body.x + body.width / 2., width: body.width / 2., ..body },
        Zone::Edge(Edge::Top) => Rect { height: body.height / 2., ..body },
        Zone::Edge(Edge::Bottom) => Rect { y: body.y + body.height / 2., height: body.height / 2., ..body },
    }
}

/// Where a dragged tab goes if dropped at `x`, `y` (content coordinates), and the area to light
/// up; `None` where a drop would change nothing.
pub fn drop_target(layout: &Layout, solution: &Solution, dragged: PaneId, x: f32, y: f32) -> Option<(Target, Rect)> {
    let found = solution.stacks.iter().find_map(|place| {
        let zone = zone(place.rect, x, y)?;
        let stack = layout.stack(place.dock, &place.path)?;
        let other = stack.active_pane().id;
        let target = match zone {
            Zone::Center => Target::With(other),
            Zone::Edge(edge) => Target::Beside(other, edge),
        };
        Some((target, zone_rect(place.rect, zone)))
    });
    let found = found.or_else(|| {
        // Over the transcript: the edge strips open a dock that is not showing.
        let transcript = solution.transcript;
        let right = Rect { x: transcript.right() - (transcript.width * 0.3).min(220.), width: (transcript.width * 0.3).min(220.), ..transcript };
        let bottom = Rect { y: transcript.bottom() - (transcript.height * 0.3).min(180.), height: (transcript.height * 0.3).min(180.), ..transcript };
        let inside = |rect: Rect| x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom();
        if solution.bottom.is_none() && inside(bottom) {
            Some((Target::Dock(Dock::Bottom), bottom))
        } else if solution.right.is_none() && inside(right) {
            Some((Target::Dock(Dock::Right), right))
        } else {
            None
        }
    })?;
    let mut moved = layout.clone();
    moved.move_pane(dragged, found.0);
    (moved != *layout).then_some(found)
}

/// What the docks draw from. The solution is in the solver's space (`shell::solver_space`),
/// `width` × `height`.
pub struct Frame<'a> {
    pub panes: &'a ChatPanes,
    pub solution: &'a Solution,
    pub width: f32,
    pub height: f32,
    /// The tab being dragged and the mouse in content coordinates, while a tab is dragged.
    pub dragging: Option<(PaneId, Point<Pixels>)>,
    /// The panes the side panel's "+" offers (those this chat may have), and whether its menu is
    /// open.
    pub addable: Vec<PaneKind>,
    pub menu_open: bool,
}

/// A pane kind's icon, on its tab and in the "+" menu, as version 2 drew them.
pub fn kind_icon(kind: PaneKind) -> Icon {
    match kind {
        PaneKind::Changes => Icon::Branch,
        PaneKind::Terminal => Icon::Terminal,
        PaneKind::Build => Icon::Hammer,
        PaneKind::Run => Icon::Play,
        PaneKind::Tasks => Icon::Tasks,
        PaneKind::Agents => Icon::Duck,
        PaneKind::Browser => Icon::Globe,
        PaneKind::Canvas => Icon::Board,
        PaneKind::Plan => Icon::Brain,
        PaneKind::CargoCleaner => Icon::Cargo,
    }
}

/// The docks' elements, each group placed absolutely in its own parent.
#[derive(Default)]
pub struct Docks {
    /// The bottom dock, from the stage's top-left corner (the transcript's).
    pub stage: Vec<AnyElement>,
    /// The right dock's stacks, from the side panel's top-left corner.
    pub side: Vec<AnyElement>,
    /// The lines, the resize handles and the drop zones, over everything, in the solver's space.
    pub over: Vec<AnyElement>,
}

pub fn docks(frame: &Frame, theme: &Theme, cx: &App) -> Docks {
    let at = |origin: (f32, f32), rect: Rect| {
        div().absolute().left(px(rect.x - origin.0)).top(px(rect.y - origin.1)).w(px(rect.width)).h(px(rect.height))
    };
    let solution = frame.solution;
    let stage = (solution.transcript.x, solution.transcript.y);
    let side = solution.right.map_or((0., 0.), |right| (right.x, right.y));
    let mut docks = Docks::default();
    // The bottom dock is a step back from the stage, and rounds the stage's corners beneath it,
    // inside the stage's one-point rim. Over a picture it is a tint on the stage's glass.
    if let Some(bottom) = solution.bottom {
        let corner = px(crate::shell::PANE_RADIUS - 1.);
        let ground = if theme.veil > 0. { Hsla { a: 0.5, ..theme.dock } } else { theme.dock };
        let inside = Rect { x: bottom.x + 1., width: bottom.width - 2., height: bottom.height - 1., ..bottom };
        docks.stage.push(at(stage, inside).bg(ground).rounded_bl(corner).rounded_br(corner).into_any_element());
    }
    for place in &solution.stacks {
        if let Some(stack) = frame.panes.layout.stack(place.dock, &place.path) {
            let view = stack_view(place, stack, frame, theme, cx);
            match place.dock {
                Dock::Right => docks.side.push(at(side, place.rect).child(view).into_any_element()),
                Dock::Bottom => docks.stage.push(at(stage, place.rect).child(view).into_any_element()),
            }
        }
    }
    let elements = &mut docks.over;
    let place = |rect: Rect| at((0., 0.), rect);
    elements.extend(lines(frame, theme));
    if let Some((dragged, mouse)) = frame.dragging
    {
        if let Some((_, rect)) = drop_target(&frame.panes.layout, frame.solution, dragged, f32::from(mouse.x), f32::from(mouse.y)) {
            elements.push(
                place(rect)
                    .p(px(6.))
                    .child(div().size_full().rounded(px(8.)).bg(theme.accent_wash).border_1().border_color(theme.accent_line))
                    .into_any_element(),
            );
        }
        // One catcher over the whole area takes the drop, wherever it lands.
        let (layout, solution) = (frame.panes.layout.clone(), frame.solution.clone());
        elements.push(
            div()
                .id("pane-drop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .on_drop(move |tab: &DraggedTab, window, cx| {
                    let mouse = window.mouse_position();
                    let (x, y) = crate::shell::to_solver(f32::from(mouse.x), f32::from(mouse.y));
                    if let Some((target, _)) = drop_target(&layout, &solution, tab.pane, x, y) {
                        window.dispatch_action(Box::new(MovePane { pane: tab.pane, target }), cx);
                    }
                })
                .into_any_element(),
        );
    }
    docks
}

fn stack_view(place: &StackPlace, stack: &Stack, frame: &Frame, theme: &Theme, cx: &App) -> AnyElement {
    let panes = frame.panes;
    let active = stack.active_pane();
    // The side panel's top stack heads the panel: its bar is as tall as the title strip, and holds
    // the panel's "+" and Hide.
    let heads_frame = place.dock == Dock::Right && place.rect.y <= 0.5;
    let header_height = if heads_frame { STRIP_HEIGHT } else { HEADER_HEIGHT };
    let over_picture = theme.veil > 0.;
    let raised = if over_picture { Hsla { a: 0.86, ..theme.raised } } else { theme.raised };
    let tabs = stack.panes.iter().map(|pane| {
        let selected = pane.id == active.id;
        let title = panes.title(*pane, cx);
        let badge = panes.badge(*pane, cx);
        let status_dot = panes.command_status(*pane, cx).and_then(|status| match status {
            wack_core::CommandStatus::Running => Some(theme.accent_text),
            wack_core::CommandStatus::Finished => Some(theme.success),
            wack_core::CommandStatus::Failed { .. } => Some(theme.danger),
            _ => None,
        });
        let group: SharedString = format!("pane-tab-{}", pane.id).into();
        let (id, dragged) = (pane.id, DraggedTab { pane: pane.id, title: title.clone() });
        div()
            .id(("pane-tab", pane.id as usize))
            .group(group.clone())
            .relative()
            .flex_none()
            .max_w(px(236.))
            .h(px(TAB_HEIGHT))
            .pl(px(9.))
            .pr(px(1.))
            .rounded_full()
            .flex()
            .items_center()
            .gap(px(6.))
            .border_1()
            .map(|tab| {
                if selected {
                    tab.bg(raised).border_color(theme.accent_line).shadow(vec![gpui::BoxShadow {
                        color: theme.glass_highlight,
                        offset: gpui::point(px(0.), px(1.)),
                        blur_radius: px(0.),
                        spread_radius: px(0.),
                        inset: true,
                    }])
                } else {
                    tab.border_color(gpui::transparent_black()).hover(|tab| tab.bg(theme.hover))
                }
            })
            .cursor_pointer().on_click(move |_, window, cx| window.dispatch_action(Box::new(ActivatePane { pane: id }), cx))
            .on_drag(dragged, |tab, _, _, cx| cx.new(|_| tab.clone()))
            .child(kind_icon(pane.kind).view(px(13.), if selected { theme.accent_text } else { theme.text_dim }))
            .when_some(status_dot, |tab, dot| {
                tab.child(div().flex_none().size(px(6.)).rounded_full().bg(dot))
            })
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .typography(if selected { Type::UiStrong } else { Type::Ui })
                    .text_color(if selected { theme.text } else { theme.text_dim })
                    .when(!selected, |title| title.group_hover(group.clone(), |title| title.text_color(theme.text_soft)))
                    .child(title),
            )
            .when_some(badge, |tab, badge| {
                tab.child(div().flex_none().typography(Type::Small).text_color(theme.text_faint).child(badge))
            })
            // Close takes the tab's whole height and a generous width, so it is easy to hit; the
            // circle inside lights when the pointer is anywhere on it. Always shown on the tab in
            // front, on the others when hovered.
            .child({
                let close_group: SharedString = format!("pane-close-{}", pane.id).into();
                div()
                    .id(("close-pane", pane.id as usize))
                    .group(close_group.clone())
                    .flex_none()
                    .w(px(CLOSE_HIT))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .when(!selected, |close| close.invisible().group_hover(group.clone(), |close| close.visible()))
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        window.dispatch_action(Box::new(ClosePaneId { pane: id }), cx);
                    })
                    .child(
                        div()
                            .size(px(20.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .group_hover(close_group, |circle| circle.bg(theme.hover))
                            .child(Icon::Close.view(px(12.), if selected { theme.text_dim } else { theme.text_faint })),
                    )
                    .tag("close-pane")
            })
            .tag(match pane.kind {
                PaneKind::Changes => "pane-tab-changes",
                PaneKind::Terminal => "pane-tab-terminal",
                PaneKind::Build => "pane-tab-build",
                PaneKind::Run => "pane-tab-run",
                PaneKind::Tasks => "pane-tab-tasks",
                PaneKind::Agents => "pane-tab-agents",
                PaneKind::Browser => "pane-tab-browser",
                PaneKind::Canvas => "pane-tab-canvas",
                PaneKind::Plan => "pane-tab-plan",
                PaneKind::CargoCleaner => "pane-tab-cargo-cleaner",
            })
    });
    let round = |id: &'static str, icon: Icon, tip: &'static str| {
        div()
            .id(id)
            .flex_none()
            .size(px(TAB_HEIGHT))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .hover(|button| button.bg(theme.hover))
            .tooltip(crate::tooltip::tip(tip))
            .child(icon.view(px(13.), theme.text_dim))
    };
    // The side panel's "+" offers every pane; a lower stack's, a terminal beside its own.
    let add = if heads_frame {
        Some(
            div()
                .relative()
                .flex_none()
                .child(round("pane-add", Icon::Plus, "Open a pane").cursor_pointer().on_click(|_, window, cx| window.dispatch_action(Box::new(TogglePaneMenu), cx)).tag("pane-add"))
                .when(frame.menu_open, |host| host.child(pane_menu(frame, theme)))
                .into_any_element(),
        )
    } else {
        (active.kind == PaneKind::Terminal).then(|| {
            round("new-terminal", Icon::Plus, "New terminal")
                .cursor_pointer().on_click(move |_, window, cx| window.dispatch_action(Box::new(NewTerminalWith { pane: active.id }), cx))
                .tag("new-terminal")
                .into_any_element()
        })
    };
    let hide = heads_frame.then(|| {
        round("hide-side-panel", Icon::PanelRight, "Hide panel").cursor_pointer().on_click(|_, window, cx| window.dispatch_action(Box::new(HideSidePanel), cx)).tag("hide-side-panel")
    });
    let header = div()
        .flex_none()
        .h(px(header_height))
        .px(px(8.))
        .flex()
        .items_center()
        .gap(px(4.))
        .border_b_1()
        .border_color(theme.border)
        .child(div().flex_shrink_1().min_w_0().flex().items_center().gap(px(2.)).overflow_hidden().children(tabs))
        .children(add)
        .child(div().flex_1())
        .children(hide);
    let content = match panes.model(active.id) {
        Some(PaneModel::Changes(model)) => changes::view(model, place.rect.width, theme, cx),
        Some(PaneModel::Terminal(model)) => model.clone().into_any_element(),
        Some(PaneModel::Build(model)) | Some(PaneModel::Run(model)) => model.clone().into_any_element(),
        Some(PaneModel::Tasks(model)) => model.clone().into_any_element(),
        Some(PaneModel::Agents(model)) => model.clone().into_any_element(),
        Some(PaneModel::Browser(model)) => model.clone().into_any_element(),
        Some(PaneModel::Canvas(model)) => model.clone().into_any_element(),
        Some(PaneModel::Plan(model)) => model.clone().into_any_element(),
        Some(PaneModel::CargoCleaner(model)) => model.clone().into_any_element(),
        None => div().into_any_element(),
    };
    // The pane in front arrives from the side its dock opens on.
    let (from_right, from_below) = match place.dock {
        Dock::Right => (28., 0.),
        Dock::Bottom => (0., 20.),
    };
    let content = motion::slide_in(("pane-arrive", active.id as usize), div().size_full().child(content), from_right, from_below);
    div()
        .size_full()
        .flex()
        .flex_col()
        .key_context(PANE_CONTEXT)
        .child(header)
        .child(div().flex_1().min_h_0().overflow_hidden().child(content))
        .into_any_element()
}

/// The "+" menu: every pane this chat may have, those already open marked, with their keys.
fn pane_menu(frame: &Frame, theme: &Theme) -> impl IntoElement {
    let viewport_cover = gpui::anchored().position_mode(gpui::AnchoredPositionMode::Window).position(gpui::point(px(0.), px(0.))).child(
        div().id("pane-menu-backdrop").w(px(frame.width + 400.)).h(px(frame.height + 400.)).on_mouse_down(gpui::MouseButton::Left, |_, window, cx| {
            cx.stop_propagation();
            window.dispatch_action(Box::new(ClosePaneMenu), cx);
        }),
    );
    let rows = frame.addable.iter().map(|&kind| {
        let open = frame.panes.layout.first_of(kind).is_some() && kind != PaneKind::Terminal;
        let label = match kind {
            PaneKind::Terminal if frame.panes.layout.first_of(kind).is_some() => "New terminal",
            _ => kind.title(),
        };
        let keys = match kind {
            PaneKind::Changes => Some("⌘⇧G"),
            PaneKind::Terminal => Some("⌃`"),
            PaneKind::Plan => Some("⌘⇧P"),
            PaneKind::CargoCleaner => Some("⌘⇧C"),
            _ => None,
        };
        div()
            .id(("pane-menu-item", kind as usize))
            .h(px(30.))
            .px(px(10.))
            .rounded(px(8.))
            .flex()
            .items_center()
            .gap(px(9.))
            .cursor_pointer()
            .hover(|row| row.bg(theme.hover))
            .on_click(move |_, window, cx| window.dispatch_action(Box::new(OpenPaneKind { kind }), cx))
            .child(kind_icon(kind).view(px(14.), if open { theme.accent_text } else { theme.text_dim }))
            .child(div().flex_1().typography(Type::Ui).text_color(theme.text).child(label))
            .when(open, |row| row.child(div().size(px(5.)).rounded_full().bg(theme.accent_text)))
            .when_some(keys, |row, keys| row.child(div().typography(Type::Small).text_color(theme.text_faint).child(keys)))
    });
    let card = div()
        .id("pane-menu")
        .occlude()
        .w(px(220.))
        .p(px(5.))
        .rounded(px(12.))
        .bg(theme.raised)
        .border_1()
        .border_color(theme.border_strong)
        .shadow_lg()
        .flex()
        .flex_col()
        .children(rows);
    div()
        .child(gpui::deferred(viewport_cover).with_priority(1))
        .child(gpui::deferred(div().absolute().top(px(TAB_HEIGHT)).left_0().child(
            gpui::anchored().offset(gpui::point(px(0.), px(6.))).snap_to_window_with_margin(px(8.)).child(motion::enter("pane-menu-arrive", card)),
        )).with_priority(2))
}

/// The hairlines between the transcript and the bottom dock and between stacks, with their
/// handles, and the handle in the gap before the side panel.
fn lines(frame: &Frame, theme: &Theme) -> Vec<AnyElement> {
    let mut elements = Vec::new();
    let mut line = |rect: Rect, axis: Axis, drawn: bool, resizing: Resizing, reset: Box<dyn gpui::Action>, tag: &'static str| {
        let (hairline, handle) = match axis {
            Axis::Row => (
                Rect { width: 1., ..rect },
                Rect { x: rect.x - HANDLE_REACH, width: rect.width + 2. * HANDLE_REACH + 1., ..rect },
            ),
            Axis::Column => (
                Rect { height: 1., ..rect },
                Rect { y: rect.y - HANDLE_REACH, height: rect.height + 2. * HANDLE_REACH + 1., ..rect },
            ),
        };
        if drawn {
            elements.push(
                div()
                    .absolute()
                    .left(px(hairline.x))
                    .top(px(hairline.y))
                    .w(px(hairline.width))
                    .h(px(hairline.height))
                    .bg(theme.border)
                    .into_any_element(),
            );
        }
        let reset = std::rc::Rc::new(reset);
        elements.push(
            div()
                .id(SharedString::from(format!("{tag}-{}-{}", hairline.x, hairline.y)))
                .absolute()
                .left(px(handle.x))
                .top(px(handle.y))
                .w(px(handle.width))
                .h(px(handle.height))
                .cursor(match axis {
                    Axis::Row => CursorStyle::ResizeLeftRight,
                    Axis::Column => CursorStyle::ResizeUpDown,
                })
                .on_drag(resizing, |_, _, _, cx| cx.new(|_| ResizeGhost))
                .on_click(move |event, window, cx| {
                    if event.click_count() == 2 {
                        window.dispatch_action(reset.boxed_clone(), cx);
                    }
                })
                .tag(tag)
                .into_any_element(),
        );
    };
    // The side panel's edge is the frame's gap: the whole gap takes the drag, and nothing is drawn.
    if let Some(gap) = frame.solution.gap {
        let edge = Rect { width: gap.width - 1., ..gap };
        line(edge, Axis::Row, false, Resizing::Dock(Dock::Right), Box::new(ResetDockSize { dock: Dock::Right }), "right-dock-edge");
    }
    if let Some(bottom) = frame.solution.bottom {
        let edge = Rect { height: 0., ..bottom };
        line(edge, Axis::Column, true, Resizing::Dock(Dock::Bottom), Box::new(ResetDockSize { dock: Dock::Bottom }), "bottom-dock-edge");
    }
    for divider in &frame.solution.dividers {
        let start = match divider.axis {
            Axis::Row => divider.line.x - divider.before,
            Axis::Column => divider.line.y - divider.before,
        };
        let resizing = Resizing::Split {
            dock: divider.dock,
            path: divider.path.clone(),
            index: divider.index,
            axis: divider.axis,
            start,
            total: divider.before + divider.after,
        };
        let reset = EqualizeSplit { dock: divider.dock, path: divider.path.clone(), index: divider.index };
        line(divider.line, divider.axis, true, resizing, Box::new(reset), "divider");
    }
    elements
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panes::solve;

    #[test]
    fn zones_split_a_stack_by_its_edges() {
        let rect = Rect { x: 100., y: 0., width: 400., height: 334. };
        assert_eq!(zone(rect, 99., 50.), None);
        assert_eq!(zone(rect, 300., 10.), Some(Zone::Center), "over the tabs");
        assert_eq!(zone(rect, 300., 184.), Some(Zone::Center));
        assert_eq!(zone(rect, 110., 184.), Some(Zone::Edge(Edge::Left)));
        assert_eq!(zone(rect, 490., 184.), Some(Zone::Edge(Edge::Right)));
        assert_eq!(zone(rect, 300., 40.), Some(Zone::Edge(Edge::Top)));
        assert_eq!(zone(rect, 300., 330.), Some(Zone::Edge(Edge::Bottom)));
        assert_eq!(zone_rect(rect, Zone::Edge(Edge::Right)).x, 300.);
    }

    #[test]
    fn a_drop_that_changes_nothing_is_not_offered() {
        let mut layout = Layout::default();
        let terminal = layout.add(PaneKind::Terminal);
        let solution = solve(1400., 900., false, &layout);
        let stack = solution.stacks[0].rect;
        // Its own stack, alone: no target in the middle or at an edge.
        assert!(drop_target(&layout, &solution, terminal, stack.x + stack.width / 2., stack.y + 120.).is_none());
        assert!(drop_target(&layout, &solution, terminal, stack.x + 5., stack.y + 120.).is_none());
        // Over the transcript's foot, Changes would open the bottom dock; a terminal never does.
        let transcript = solution.transcript;
        assert!(drop_target(&layout, &solution, terminal, transcript.x + 50., transcript.bottom() - 10.).is_none());
        let changes = layout.add(PaneKind::Changes);
        let solution = solve(1400., 900., false, &layout);
        let (target, _) = drop_target(&layout, &solution, changes, transcript.x + 50., transcript.bottom() - 10.).unwrap();
        assert_eq!(target, Target::Dock(Dock::Bottom));
    }
}
