//! The plan card in the transcript: a compact summary & decision card that opens the full
//! formatted plan in the Plan side pane (`PaneKind::Plan`).
//!
//! Only the proposal still awaiting a decision wears the hero card, halo, lit head, preview
//! summary, and Approve / Save / Copy / Discard actions. Settled or earlier proposals (Approved,
//! Revising, Revised, Discarded) collapse to a slim clickable reference card that opens that exact
//! revision in the side pane. A plan from Ultra Plan wears the fixed prism and Ultra mark.

use gpui::{BoxShadow, Hsla, SharedString, div, point, prelude::*, px};

use crate::{
    actions::{ApprovePlan, ConfirmDiscardPlan, CopyPlan, DiscardPlan, KeepPlan, SavePlan, ShowPlan},
    button::{Button, Kind},
    conversation::{PlanDocId, ProposalStatus, plan_title},
    icon::Icon,
    markdown::{self, Block},
    tags::Tag,
    theme::Theme,
    tooltip::tip,
    typography::{Type, Typography},
    ultra::UltraMark,
};

/// What Approve sends.
pub const IMPLEMENT: &str = "Implement the plan.";

/// Maximum length of the plain-text preview excerpt shown on the compact transcript card.
const MAX_EXCERPT_CHARS: usize = 185;
/// Maximum number of section outline chips shown on the compact card before "+N more".
const MAX_SECTION_CHIPS: usize = 4;

/// Compact preview extracted from a Markdown plan for the transcript card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanSummary {
    pub title: SharedString,
    pub excerpt: Option<SharedString>,
    pub sections: Vec<SharedString>,
}

/// Extracts the title, a concise plain-text preview excerpt, and top-level section headings from a
/// Markdown plan so the transcript card stays scannable while full reading happens in the side pane.
pub fn summarize(text: &str) -> PlanSummary {
    let title = plan_title(text);
    let blocks = markdown::parse(text);

    let mut sections: Vec<String> = Vec::new();
    for block in &blocks {
        if let Block::Heading(2, spans) = block {
            let name = collapse_ws(&markdown::plain_text(spans));
            if !name.is_empty() && !name.eq_ignore_ascii_case(&title) {
                sections.push(name);
            }
        }
    }
    if sections.is_empty() {
        for block in &blocks {
            if let Block::Heading(3, spans) = block {
                let name = collapse_ws(&markdown::plain_text(spans));
                if !name.is_empty() && !name.eq_ignore_ascii_case(&title) {
                    sections.push(name);
                }
            }
        }
    }

    let excerpt = first_excerpt(&blocks, &title).map(|raw| truncate_words(&raw, MAX_EXCERPT_CHARS).into());

    PlanSummary {
        title: title.into(),
        excerpt,
        sections: sections.into_iter().map(Into::into).collect(),
    }
}

fn first_excerpt(blocks: &[Block], title: &str) -> Option<String> {
    for block in blocks {
        match block {
            Block::Paragraph(spans) => {
                let text = collapse_ws(&markdown::plain_text(spans));
                if !text.is_empty() && !text.eq_ignore_ascii_case(title) {
                    return Some(text);
                }
            }
            Block::List { items, .. } => {
                let mut parts = Vec::new();
                for item in items.iter().take(2) {
                    if let Some(line) = item.blocks.iter().find_map(|inner| match inner {
                        Block::Paragraph(spans) => {
                            let text = collapse_ws(&markdown::plain_text(spans));
                            (!text.is_empty()).then_some(text)
                        }
                        _ => None,
                    }) {
                        parts.push(line);
                    }
                }
                if !parts.is_empty() {
                    return Some(parts.join(" · "));
                }
            }
            Block::Quote(inner) => {
                if let Some(found) = first_excerpt(inner, title) {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_words(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let slice: String = text.chars().take(max_chars).collect();
    let trimmed = match slice.rfind(' ') {
        Some(space) if space > max_chars / 2 => &slice[..space],
        _ => slice.as_str(),
    };
    format!("{}…", trimmed.trim_end_matches(['.', ',', ':', ';', ' ']))
}

#[derive(Clone, Debug)]
pub struct PlanCard {
    pub key: SharedString,
    pub id: PlanDocId,
    /// 1-based revision number within the chat.
    pub version: usize,
    /// Total number of plans in the chat (shown as `v1`, `v2` when > 1).
    pub total_versions: usize,
    pub title: SharedString,
    pub excerpt: Option<SharedString>,
    pub sections: Vec<SharedString>,
    pub ultra: bool,
    pub status: ProposalStatus,
    /// The proposal awaiting a decision.
    pub current: bool,
    /// Discard was pressed: the footer asks before it happens.
    pub confirming_discard: bool,
    /// A word after Copy or Save PLAN.md.
    pub notice: Option<SharedString>,
}

pub fn plan_card(card: &PlanCard, theme: &Theme) -> impl IntoElement {
    if !card.current {
        return settled_card(card, theme).into_any_element();
    }

    let (tone, tone_text) = if card.ultra { (theme.ultra, theme.ultra) } else { (theme.accent, theme.accent_text) };
    let line = Hsla { a: 0.48, ..tone };
    let open_id = card.id;

    let mark = div()
        .flex_none()
        .size(px(34.))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(Hsla { a: 0.14, ..tone })
        .border_1()
        .border_color(Hsla { a: 0.3, ..tone })
        .child(if card.ultra {
            UltraMark::new(SharedString::from(format!("{}-mark", card.key)), px(15.)).animated(true).into_any_element()
        } else {
            Icon::Brain.view(px(17.), tone_text).into_any_element()
        });

    let mut meta_parts: Vec<String> = vec![if card.ultra { "Ultra Plan".into() } else { "Proposed plan".into() }];
    if card.total_versions > 1 {
        meta_parts.push(format!("v{}", card.version));
    }
    if !card.sections.is_empty() {
        let count = card.sections.len();
        meta_parts.push(format!("{count} section{}", if count == 1 { "" } else { "s" }));
    }

    let title = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(1.))
        .child(div().min_w_0().truncate().typography(Type::Heading).text_color(theme.text).child(card.title.clone()))
        .child(div().min_w_0().truncate().typography(Type::Small).text_color(theme.text_dim).child(meta_parts.join(" · ")));

    let status = div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(6.))
        .px(px(9.))
        .h(px(22.))
        .rounded_full()
        .bg(Hsla { a: 0.12, ..tone })
        .child(div().size(px(6.)).rounded_full().bg(tone))
        .child(div().typography(Type::Small).text_color(tone_text).child("Awaiting you"));

    let head = div()
        .id(SharedString::from(format!("{}-head", card.key)))
        .flex()
        .items_center()
        .gap(px(12.))
        .px(px(16.))
        .py(px(12.))
        .border_b_1()
        .border_color(Hsla { a: 0.36, ..tone })
        .bg(gpui::linear_gradient(
            115.,
            gpui::linear_color_stop(Hsla { a: 0.15, ..tone }, 0.),
            gpui::linear_color_stop(Hsla { a: 0., ..tone }, 0.6),
        ))
        .cursor_pointer()
        .on_click(move |_, window, cx| window.dispatch_action(Box::new(ShowPlan { id: open_id }), cx))
        .child(mark)
        .child(title)
        .child(status);

    // Compact preview row: concise summary + section outline chips + "Open plan" callout.
    let preview_text = card
        .excerpt
        .clone()
        .unwrap_or_else(|| SharedString::from("Open the Plan panel to read the full implementation plan."));

    let open_pill = div()
        .flex_none()
        .h(px(26.))
        .px(px(10.))
        .rounded_full()
        .bg(Hsla { a: 0.10, ..tone })
        .border_1()
        .border_color(Hsla { a: 0.28, ..tone })
        .flex()
        .items_center()
        .gap(px(6.))
        .child(Icon::PanelRight.view(px(12.), tone_text))
        .child(div().typography(Type::Small).text_color(tone_text).child("Open plan"));

    let mut chips = div().flex().flex_wrap().items_center().gap(px(6.));
    for section in card.sections.iter().take(MAX_SECTION_CHIPS) {
        chips = chips.child(
            div()
                .max_w(px(180.))
                .h(px(20.))
                .px(px(8.))
                .rounded_full()
                .bg(theme.hover)
                .flex()
                .items_center()
                .child(div().min_w_0().truncate().typography(Type::Small).text_color(theme.text_dim).child(section.clone())),
        );
    }
    let extra_sections = card.sections.len().saturating_sub(MAX_SECTION_CHIPS);
    if extra_sections > 0 {
        chips = chips.child(
            div()
                .h(px(20.))
                .px(px(4.))
                .flex()
                .items_center()
                .typography(Type::Small)
                .text_color(theme.text_faint)
                .child(format!("+{extra_sections} more")),
        );
    }

    let body = div()
        .id(SharedString::from(format!("{}-open", card.key)))
        .px(px(16.))
        .py(px(12.))
        .flex()
        .flex_col()
        .gap(px(9.))
        .cursor_pointer()
        .hover(|body| body.bg(Hsla { a: 0.45, ..theme.hover }))
        .tooltip(tip("Open the full plan in the side panel"))
        .on_click(move |_, window, cx| window.dispatch_action(Box::new(ShowPlan { id: open_id }), cx))
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(12.))
                .child(div().flex_1().min_w_0().typography(Type::Step).text_color(theme.text_soft).child(preview_text))
                .child(open_pill),
        )
        .when(!card.sections.is_empty(), |body| body.child(chips))
        .tag("plan-open");

    let primary = if card.ultra { Kind::Ultra } else { Kind::Primary };
    let footer = if card.confirming_discard {
        div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(8.))
            .px(px(16.))
            .py(px(12.))
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .min_w(px(220.))
                    .flex()
                    .flex_col()
                    .child(div().typography(Type::UiStrong).text_color(theme.text).child("Discard this plan?"))
                    .child(div().typography(Type::Small).text_color(theme.text_dim).child(
                        "The task switches back to Build mode and the proposed plan is abandoned. The conversation is kept.",
                    )),
            )
            .child(Button::new("plan-keep", "Keep it", Kind::Secondary).action(KeepPlan))
            .child(Button::new("plan-discard-confirm", "Discard plan", Kind::Danger).action(ConfirmDiscardPlan))
            .into_any_element()
    } else {
        let hint = card
            .notice
            .clone()
            .unwrap_or_else(|| SharedString::from("Or type feedback below to revise"));
        let hint_colour = if card.notice.is_some() { theme.text_soft } else { theme.text_faint };
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .px(px(16.))
            .py(px(12.))
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(div().child(Button::new("plan-approve", "Approve & implement", primary).action(ApprovePlan)).tag("plan-approve"))
                    .child(div().child(Button::new("plan-save", "Save PLAN.md", Kind::Secondary).action(SavePlan)).tag("plan-save"))
                    .child(div().child(Button::new("plan-copy", "Copy", Kind::Secondary).action(CopyPlan)).tag("plan-copy"))
                    .child(div().child(Button::new("plan-discard", "Discard", Kind::Danger).action(DiscardPlan)).tag("plan-discard")),
            )
            .child(div().min_w_0().truncate().typography(Type::Small).text_color(hint_colour).child(hint))
            .into_any_element()
    };

    let card_view = div()
        .rounded(px(16.))
        .bg(theme.surface)
        .border_1()
        .border_color(line)
        .overflow_hidden()
        .shadow(vec![
            BoxShadow { color: Hsla { a: 0.10, ..tone }, offset: point(px(0.), px(0.)), blur_radius: px(0.), spread_radius: px(4.), inset: false },
            BoxShadow {
                color: Hsla { a: 0.22, ..theme.sidebar },
                offset: point(px(0.), px(12.)),
                blur_radius: px(32.),
                spread_radius: px(0.),
                inset: false,
            },
        ])
        .child(head)
        .child(body)
        .child(footer);

    div().py(px(4.)).child(card_view).tag("plan-card").into_any_element()
}

/// Slim, single-row clickable reference card for settled or earlier plans (Approved, Revising,
/// Revised, Discarded). Clicking opens that exact revision in the Plan side pane.
fn settled_card(card: &PlanCard, theme: &Theme) -> impl IntoElement {
    let open_id = card.id;
    let (tone, tone_text) = if card.ultra { (theme.ultra, theme.ultra) } else { (theme.accent, theme.accent_text) };

    let (badge_bg, badge_icon, status_label, status_colour) = match card.status {
        ProposalStatus::Approved => (
            Hsla { a: 0.14, ..theme.success },
            Icon::Check.view(px(13.), theme.success).into_any_element(),
            "Approved",
            theme.success,
        ),
        ProposalStatus::Revising => (
            Hsla { a: 0.14, ..tone },
            if card.ultra {
                UltraMark::new(SharedString::from(format!("{}-mark", card.key)), px(13.)).animated(false).into_any_element()
            } else {
                Icon::Brain.view(px(14.), tone_text).into_any_element()
            },
            "Revising",
            tone_text,
        ),
        ProposalStatus::Revised => (
            theme.hover,
            if card.ultra {
                UltraMark::new(SharedString::from(format!("{}-mark", card.key)), px(13.)).animated(false).into_any_element()
            } else {
                Icon::Brain.view(px(14.), theme.text_dim).into_any_element()
            },
            "Revised",
            theme.text_dim,
        ),
        ProposalStatus::Discarded => (
            theme.hover,
            Icon::Brain.view(px(14.), theme.text_faint).into_any_element(),
            "Discarded",
            theme.text_faint,
        ),
        ProposalStatus::AwaitingReview => (
            Hsla { a: 0.14, ..tone },
            Icon::Brain.view(px(14.), tone_text).into_any_element(),
            "Awaiting review",
            tone_text,
        ),
    };

    let mut sub_parts: Vec<String> = Vec::new();
    if card.total_versions > 1 {
        sub_parts.push(format!("Plan v{}", card.version));
    } else if card.ultra {
        sub_parts.push("Ultra Plan".into());
    } else {
        sub_parts.push("Plan".into());
    }
    if !card.sections.is_empty() {
        let count = card.sections.len();
        sub_parts.push(format!("{count} section{}", if count == 1 { "" } else { "s" }));
    }

    let status_pill = div()
        .flex_none()
        .h(px(20.))
        .px(px(8.))
        .rounded_full()
        .bg(match card.status {
            ProposalStatus::Approved => Hsla { a: 0.12, ..theme.success },
            ProposalStatus::Revising => Hsla { a: 0.12, ..tone },
            _ => theme.hover,
        })
        .flex()
        .items_center()
        .typography(Type::Small)
        .text_color(status_colour)
        .child(status_label);

    let row = div()
        .id(SharedString::from(format!("{}-settled", card.key)))
        .rounded(px(14.))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
        .px(px(14.))
        .py(px(10.))
        .flex()
        .items_center()
        .gap(px(10.))
        .cursor_pointer()
        .hover(|row| row.border_color(theme.accent_line))
        .tooltip(tip("Open this plan in the side panel"))
        .on_click(move |_, window, cx| window.dispatch_action(Box::new(ShowPlan { id: open_id }), cx))
        .child(
            div()
                .flex_none()
                .size(px(28.))
                .rounded_full()
                .bg(badge_bg)
                .flex()
                .items_center()
                .justify_center()
                .child(badge_icon),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(div().min_w_0().truncate().typography(Type::UiStrong).text_color(theme.text).child(card.title.clone()))
                .child(div().min_w_0().truncate().typography(Type::Small).text_color(theme.text_dim).child(sub_parts.join(" · "))),
        )
        .child(status_pill)
        .child(div().flex_none().typography(Type::Small).text_color(theme.accent_text).child("Open plan"));

    div().py(px(3.)).child(row).tag("plan-card")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_extracts_title_excerpt_and_sections() {
        let md = "# Plan Side Pane\n\nMove reading out of the transcript into a dedicated right-dock pane with rich formatting.\n\n## Architecture\nDetails here.\n\n## Tables & Headings\nMore details.\n\n## Verification\nRun tests.";
        let summary = summarize(md);
        assert_eq!(summary.title.as_ref(), "Plan Side Pane");
        assert_eq!(
            summary.excerpt.as_deref(),
            Some("Move reading out of the transcript into a dedicated right-dock pane with rich formatting.")
        );
        let sections: Vec<&str> = summary.sections.iter().map(AsRef::as_ref).collect();
        assert_eq!(sections, ["Architecture", "Tables & Headings", "Verification"]);
    }

    #[test]
    fn summarize_uses_list_items_when_plan_starts_with_h2_and_list() {
        let md = "## Keep drafts across a crash\n\n1. **Save as you pause.** Write the composer text.\n2. **Restore on open.** Read it back on load.";
        let summary = summarize(md);
        assert_eq!(summary.title.as_ref(), "Keep drafts across a crash");
        assert!(summary.sections.is_empty(), "H2 identical to title is not duplicated as a section chip");
        let excerpt = summary.excerpt.expect("list excerpt");
        assert!(excerpt.contains("Save as you pause.") && excerpt.contains("Restore on open."));
    }

    #[test]
    fn truncate_words_breaks_cleanly_with_ellipsis() {
        let long = "This is a deliberately long sentence describing a careful architectural change across multiple Rust crates in the workspace.";
        let cut = truncate_words(long, 40);
        assert!(cut.ends_with('…'));
        assert!(cut.chars().count() <= 41);
        assert!(!cut.contains("  "));
    }
}
