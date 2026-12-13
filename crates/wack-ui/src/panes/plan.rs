//! The Plan pane: a dedicated reading surface in the right dock for reviewing, revising, and
//! following along with a chat's implementation plan.
//!
//! - Pure reading + utility controls (status badge, revision switcher when multiple drafts exist,
//!   Copy, Save PLAN.md). Approve & implement and Discard stay in the transcript card.
//! - Keeps parsed Markdown cached by `(PlanDocId, raw_text)` so redraws never re-parse unchanged
//!   plans, and keeps the user's selected revision and scroll position across harmless updates.
//! - Uses `SelectScope` (`Scope::Plan`) and the shared `transcript::prose_column` pipeline so
//!   tables, headings, code blocks, links, and click-and-drag text selection behave identically
//!   to the transcript, with generous room beside it.

use std::{collections::HashMap, rc::Rc};

use gpui::{Context, FocusHandle, Hsla, ScrollHandle, SharedString, Window, div, prelude::*, px};

use crate::{
    actions::SavePlanDoc,
    conversation::{PlanDoc, PlanDocId, ProposalStatus},
    copy::CopyButton,
    icon::Icon,
    markdown,
    select::{Join, Scope, SelectScope, Selection},
    tags::Tag,
    theme::Theme,
    tooltip::tip,
    transcript::{self, Follows, Handlers, Prose},
    typography::{Type, Typography},
    ultra::UltraMark,
};

/// Max height of the revision pill strip when a chat has many plan revisions.
const REVISION_STRIP_MAX: f32 = 72.;
/// Comfortable reading measure inside a wide Plan pane, while keeping generous width for tables.
const READING_MAX_WIDTH: f32 = 780.;

pub struct PlanPane {
    plans: Vec<PlanDoc>,
    /// The revision currently shown; defaults to the latest plan when `None` or missing.
    pub selected: Option<PlanDocId>,
    /// Cached parsed Markdown per plan revision.
    parsed: HashMap<PlanDocId, (String, Rc<Vec<markdown::Block>>)>,
    /// Transient save notice shown beneath the header bar.
    notice: Option<SharedString>,
    scroll: ScrollHandle,
    follows: Follows,
    pub focus: FocusHandle,
}

impl PlanPane {
    pub fn new(plans: Vec<PlanDoc>, selected: Option<PlanDocId>, cx: &mut Context<Self>) -> Self {
        Self {
            plans,
            selected,
            parsed: HashMap::new(),
            notice: None,
            scroll: ScrollHandle::new(),
            follows: Follows::default(),
            focus: cx.focus_handle(),
        }
    }

    /// A pane populated with fixed plans, for gallery scenes.
    pub fn fixture(plans: Vec<PlanDoc>, selected: Option<PlanDocId>, cx: &mut Context<Self>) -> Self {
        Self::new(plans, selected, cx)
    }

    /// Replaces the chat's plan snapshots. When `select_latest` is true (e.g. a brand-new proposal
    /// arrived), jumps to the newest plan and resets scroll to the top.
    pub fn sync(&mut self, plans: Vec<PlanDoc>, select_latest: bool, cx: &mut Context<Self>) {
        let before_id = self.picked_id();
        self.plans = plans;
        if select_latest {
            self.selected = self.plans.last().map(|doc| doc.id);
            self.notice = None;
        } else if let Some(id) = self.selected
            && !self.plans.iter().any(|doc| doc.id == id)
        {
            self.selected = self.plans.last().map(|doc| doc.id);
        }
        // Evict cached parses for revisions removed by a rewind.
        self.parsed.retain(|id, _| self.plans.iter().any(|doc| doc.id == *id));
        if self.picked_id() != before_id {
            self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        }
        cx.notify();
    }

    /// Selects a specific plan revision, scrolling back to the top if switching documents.
    pub fn select(&mut self, id: PlanDocId, cx: &mut Context<Self>) {
        if self.picked_id() != Some(id) {
            self.selected = Some(id);
            self.notice = None;
            self.scroll.set_offset(gpui::point(px(0.), px(0.)));
            cx.notify();
        }
    }

    pub fn set_notice(&mut self, notice: Option<SharedString>, cx: &mut Context<Self>) {
        self.notice = notice;
        cx.notify();
    }

    fn picked_id(&self) -> Option<PlanDocId> {
        self.selected
            .filter(|id| self.plans.iter().any(|doc| doc.id == *id))
            .or_else(|| self.plans.last().map(|doc| doc.id))
    }

    pub fn selected_doc(&self) -> Option<&PlanDoc> {
        let id = self.picked_id()?;
        self.plans.iter().find(|doc| doc.id == id)
    }

    fn blocks_for(&mut self, id: PlanDocId, markdown_text: &str) -> Rc<Vec<markdown::Block>> {
        match self.parsed.get(&id) {
            Some((cached, blocks)) if cached == markdown_text => blocks.clone(),
            _ => {
                let blocks = Rc::new(markdown::parse(markdown_text));
                self.parsed.insert(id, (markdown_text.to_string(), blocks.clone()));
                blocks
            }
        }
    }
}

/// Colour and short label for a plan's lifecycle status.
fn status_style(status: ProposalStatus, ultra: bool, theme: &Theme) -> (&'static str, Hsla, Hsla) {
    match status {
        ProposalStatus::AwaitingReview => {
            let (tone, text) = if ultra { (theme.ultra, theme.ultra) } else { (theme.accent, theme.accent_text) };
            ("Awaiting review", tone, text)
        }
        ProposalStatus::Approved => ("Approved", theme.success, theme.success),
        ProposalStatus::Revising => {
            let (tone, text) = if ultra { (theme.ultra, theme.ultra) } else { (theme.accent, theme.accent_text) };
            ("Revising", tone, text)
        }
        ProposalStatus::Revised => ("Revised", theme.text_faint, theme.text_dim),
        ProposalStatus::Discarded => ("Discarded", theme.text_faint, theme.text_faint),
    }
}

impl Render for PlanPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let still = cx.reduce_motion();

        let Some(doc) = self.selected_doc().cloned() else {
            return div()
                .track_focus(&self.focus)
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .px(px(28.))
                .child(Icon::Brain.view(px(18.), theme.text_faint))
                .child(div().typography(Type::Ui).text_color(theme.text_dim).child("No plan yet"))
                .child(
                    div()
                        .max_w(px(280.))
                        .text_center()
                        .typography(Type::Small)
                        .text_color(theme.text_faint)
                        .child("Switch to Plan mode (⇧Tab) and the agent's implementation plan will open here."),
                )
                .tag("plan-pane")
                .into_any_element();
        };

        let blocks = self.blocks_for(doc.id, &doc.markdown);
        let starts_with_h1 = matches!(blocks.first(), Some(markdown::Block::Heading(1, _)));
        let awaiting = doc.status == ProposalStatus::AwaitingReview;
        let (status_label, status_tone, status_text) = status_style(doc.status, doc.ultra, &theme);

        // Status pill
        let pill_bg = match doc.status {
            ProposalStatus::AwaitingReview | ProposalStatus::Approved | ProposalStatus::Revising => Hsla { a: 0.13, ..status_tone },
            ProposalStatus::Revised | ProposalStatus::Discarded => theme.hover,
        };
        let status_pill = div()
            .flex_none()
            .h(px(22.))
            .px(px(9.))
            .rounded_full()
            .bg(pill_bg)
            .flex()
            .items_center()
            .gap(px(6.))
            .child(match doc.status {
                ProposalStatus::Approved => Icon::Check.view(px(11.), status_text).into_any_element(),
                ProposalStatus::AwaitingReview if doc.ultra => {
                    UltraMark::new(SharedString::from(format!("plan-pane-ultra-{}", doc.version)), px(11.))
                        .animated(!still)
                        .into_any_element()
                }
                _ => div().size(px(6.)).rounded_full().bg(status_tone).into_any_element(),
            })
            .child(div().typography(Type::Small).text_color(status_text).child(status_label));

        let ultra_tag = (doc.ultra && !awaiting).then(|| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(5.))
                .typography(Type::Small)
                .text_color(theme.text_dim)
                .child(UltraMark::new(SharedString::from(format!("plan-pane-ultra-settled-{}", doc.version)), px(10.)).animated(false))
                .child("Ultra Plan")
        });

        let version_badge = (self.plans.len() > 1).then(|| {
            div()
                .flex_none()
                .typography(Type::Small)
                .text_color(theme.text_faint)
                .child(format!("v{} of {}", doc.version, self.plans.len()))
        });

        let copy_button = CopyButton::new(
            format!("plan-pane-copy-{}", doc.version),
            doc.markdown.clone(),
            "Copy",
            "plan-pane-copy",
        );

        let save_id = doc.id;
        let save_button = div()
            .id("plan-pane-save")
            .flex_none()
            .h(px(22.))
            .px(px(8.))
            .rounded_full()
            .flex()
            .items_center()
            .gap(px(5.))
            .typography(Type::Small)
            .text_color(theme.text_dim)
            .cursor_pointer()
            .hover(|button| button.bg(theme.hover).text_color(theme.text))
            .tooltip(tip("Write this plan to PLAN.md in the project folder"))
            .on_click(move |_, window, cx| window.dispatch_action(Box::new(SavePlanDoc { id: save_id }), cx))
            .child(Icon::Download.view(px(12.), theme.text_dim))
            .child("Save PLAN.md")
            .tag("plan-pane-save");

        let top_row = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(16.))
            .py(px(10.))
            .when(awaiting, |row| {
                row.bg(gpui::linear_gradient(
                    115.,
                    gpui::linear_color_stop(Hsla { a: 0.11, ..status_tone }, 0.),
                    gpui::linear_color_stop(Hsla { a: 0., ..status_tone }, 0.65),
                ))
            })
            .child(status_pill)
            .children(ultra_tag)
            .children(version_badge)
            .child(div().flex_1())
            .child(copy_button)
            .child(save_button);

        // Revision pill strip when the chat has multiple plan revisions.
        let revisions = (self.plans.len() > 1).then(|| {
            let mut strip = div()
                .id("plan-revisions")
                .flex_none()
                .max_h(px(REVISION_STRIP_MAX))
                .overflow_y_scroll()
                .px(px(14.))
                .py(px(7.))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .flex_wrap()
                .gap(px(6.));
            for plan in &self.plans {
                let picked = plan.id == doc.id;
                let (word, dot, _) = status_style(plan.status, plan.ultra, &theme);
                let id = plan.id;
                let pane = cx.entity();
                strip = strip.child(
                    div()
                        .id(("plan-revision", plan.version))
                        .h(px(24.))
                        .px(px(9.))
                        .rounded_full()
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .border_1()
                        .border_color(if picked { theme.border_strong } else { theme.border })
                        .when(picked, |pill| pill.bg(theme.hover))
                        .hover(|pill| pill.bg(theme.hover))
                        .tooltip(tip(format!("v{} · {} — {}", plan.version, word, plan.title)))
                        .on_click(move |_, _, cx| pane.update(cx, |pane, cx| pane.select(id, cx)))
                        .child(div().flex_none().size(px(6.)).rounded_full().bg(dot))
                        .child(
                            div()
                                .flex_none()
                                .typography(Type::Small)
                                .text_color(if picked { theme.text } else { theme.text_soft })
                                .child(format!("v{}", plan.version)),
                        )
                        .child(div().flex_none().typography(Type::Small).text_color(theme.text_dim).child(word))
                        .tag("plan-revision-pill"),
                );
            }
            strip
        });

        let notice = self.notice.clone().map(|text| {
            let pane = cx.entity();
            div()
                .px(px(16.))
                .py(px(6.))
                .border_t_1()
                .border_color(theme.border)
                .bg(Hsla { a: 0.45, ..theme.hover })
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().flex_1().min_w_0().truncate().typography(Type::Small).text_color(theme.text_soft).child(text))
                .child(
                    div()
                        .id("plan-pane-notice-dismiss")
                        .flex_none()
                        .size(px(18.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|btn| btn.bg(theme.hover))
                        .on_click(move |_, _, cx| pane.update(cx, |pane, cx| pane.set_notice(None, cx)))
                        .child(Icon::Close.view(px(10.), theme.text_dim)),
                )
        });

        let header = div()
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .child(top_row)
            .children(revisions)
            .children(notice);

        // Document body with full SelectScope text selection & shared Markdown rendering.
        let selection = Selection::of(cx);
        let handlers = Handlers {
            open_link: Rc::new(|url, _, cx| {
                if url.starts_with("https://") || url.starts_with("http://") {
                    cx.open_url(&url);
                }
            }),
            still,
            follows: self.follows.clone(),
            ..Handlers::inert()
        }
        .with_selection(selection.clone(), Scope::Plan)
        .for_item(doc.version);

        let prose_key = format!("plan-doc-v{}", doc.version);
        let document = div()
            .w_full()
            .max_w(px(READING_MAX_WIDTH))
            .mx_auto()
            .px(px(24.))
            .pt(px(20.))
            .pb(px(40.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .when(!starts_with_h1, |col| {
                col.child(
                    div()
                        .typography(Type::ReplyTitle)
                        .text_color(theme.text)
                        .child(handlers.selectable_plain(doc.title.clone(), Join::Paragraph, &theme)),
                )
            })
            .child(transcript::prose_column(&prose_key, &blocks, &[], 0., Prose::reply(&theme), &theme, &handlers));

        let body = SelectScope::new(Scope::Plan, selection, document);

        div()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id("plan-pane-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(body)
                    .tag("plan-pane-body"),
            )
            .tag("plan-pane")
            .into_any_element()
    }
}
