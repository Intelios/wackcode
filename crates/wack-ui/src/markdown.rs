//! Markdown in replies, parsed into the few shapes the transcript draws.
//!
//! CommonMark plus tables, strikethrough and task lists (pulldown-cmark). Raw HTML is shown as
//! text, never interpreted. An image whose address is a picture reference (`![the page](img:3f2a…)`),
//! a local path (`docs/mockup.png`, `file:///…`), or a canvas reference (`canvas:…`) leaves its
//! paragraph and stands as a `Pictures` block where the model wrote it, with its alt text and
//! caption: the transcript and Plan pane draw that picture inline (`crate::pictures`). An image on
//! the web reads as a link: nothing a reply or plan names is fetched.
//! A reply is parsed again while it streams; an unfinished construct (an open code fence) simply
//! parses as what it is so far.

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// A Markdown table column's horizontal alignment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Paragraph(Vec<Span>),
    Heading(u8, Vec<Span>),
    /// `start` is the first number of an ordered list.
    List { start: Option<u64>, items: Vec<Item> },
    Code { language: String, text: String },
    Quote(Vec<Block>),
    Rule,
    Table { alignments: Vec<Align>, header: Vec<Vec<Span>>, rows: Vec<Vec<Vec<Span>>> },
    /// Pictures of the conversation the reply shows where they were written, one or several
    /// adjacent ones. Only ever inside a reply's flow, never in a heading or a table cell.
    Pictures(Vec<PictureRef>),
}

/// A picture a reply shows: its `img:` reference or the path it was read from, what the model
/// wrote it as (the alt text), and its caption (the title after the reference).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PictureRef {
    pub reference: String,
    pub alt: String,
    pub caption: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Item {
    /// `Some` for a task list item: whether it is ticked.
    pub task: Option<bool>,
    pub blocks: Vec<Block>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
    pub link: Option<String>,
    /// A picture of the conversation the reply shows. Never survives in a `Paragraph`:
    /// `paras` lifts it into a `Pictures` block; a heading or table cell keeps only its alt text.
    pub picture: Option<PictureRef>,
}

/// One open container while parsing.
enum Open {
    Paragraph(Vec<Span>),
    Heading(u8, Vec<Span>),
    List(Option<u64>, Vec<Item>),
    Item(Item, Vec<Span>),
    Quote(Vec<Block>),
    Code(String, String),
    Table(Vec<Align>, Vec<Vec<Span>>, Vec<Vec<Vec<Span>>>, bool),
    Row(Vec<Vec<Span>>),
    Cell(Vec<Span>),
}

#[derive(Default)]
struct Style {
    bold: u32,
    italic: u32,
    strike: u32,
    links: Vec<String>,
    /// Inside `![…](img:…)`: what is being gathered; its words go to the alt text, not the prose.
    picture: Option<PictureRef>,
}

pub fn parse(text: &str) -> Vec<Block> {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut stack: Vec<Open> = Vec::new();
    let mut done: Vec<Block> = Vec::new();
    let mut style = Style::default();

    for event in Parser::new_ext(text, options) {
        match event {
            Event::Start(tag) => {
                // A block starting inside a list item ends the item's loose text first.
                if !matches!(tag, Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. })
                    && let Some(Open::Item(item, spans)) = stack.last_mut()
                    && !spans.is_empty()
                {
                    item.blocks.extend(paras(std::mem::take(spans)));
                }
                match tag {
                    Tag::Paragraph => stack.push(Open::Paragraph(Vec::new())),
                    Tag::Heading { level, .. } => stack.push(Open::Heading(heading_level(level), Vec::new())),
                    Tag::BlockQuote(_) => stack.push(Open::Quote(Vec::new())),
                    Tag::CodeBlock(kind) => {
                        let language = match kind {
                            CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_string(),
                            CodeBlockKind::Indented => String::new(),
                        };
                        stack.push(Open::Code(language, String::new()));
                    }
                    Tag::List(start) => stack.push(Open::List(start, Vec::new())),
                    Tag::Item => stack.push(Open::Item(Item::default(), Vec::new())),
                    Tag::Table(alignments) => {
                        let alignments = alignments
                            .into_iter()
                            .map(|align| match align {
                                Alignment::Center => Align::Center,
                                Alignment::Right => Align::Right,
                                Alignment::None | Alignment::Left => Align::Left,
                            })
                            .collect();
                        stack.push(Open::Table(alignments, Vec::new(), Vec::new(), false));
                    }
                    Tag::TableHead => {
                        if let Some(Open::Table(_, _, _, in_head)) = stack.last_mut() {
                            *in_head = true;
                        }
                        stack.push(Open::Row(Vec::new()));
                    }
                    Tag::TableRow => stack.push(Open::Row(Vec::new())),
                    Tag::TableCell => stack.push(Open::Cell(Vec::new())),
                    Tag::Emphasis => style.italic += 1,
                    Tag::Strong => style.bold += 1,
                    Tag::Strikethrough => style.strike += 1,
                    // A picture of the conversation, a local file path (including `file://`), or a
                    // canvas preview; anything on the web or `data:` stays out of image loading
                    // (the app fetches nothing a reply or plan names).
                    Tag::Image { dest_url, title, .. } if is_local_picture_ref(&dest_url) => {
                        let caption = if title.is_empty() { None } else { Some(title.to_string()) };
                        style.picture = Some(PictureRef { reference: dest_url.to_string(), alt: String::new(), caption });
                    }
                    Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => style.links.push(dest_url.to_string()),
                    _ => {}
                }
            }
            Event::End(end) => match end {
                TagEnd::Emphasis => style.italic = style.italic.saturating_sub(1),
                TagEnd::Strong => style.bold = style.bold.saturating_sub(1),
                TagEnd::Strikethrough => style.strike = style.strike.saturating_sub(1),
                TagEnd::Image if style.picture.is_some() => {
                    let picture = style.picture.take();
                    push_span(&mut stack, &mut done, Span { picture, ..Span::default() });
                }
                TagEnd::Link | TagEnd::Image => {
                    style.links.pop();
                }
                TagEnd::TableHead => {
                    if let Some(Open::Row(cells)) = stack.pop()
                        && let Some(Open::Table(_, header, _, in_head)) = stack.last_mut()
                    {
                        *header = cells;
                        *in_head = false;
                    }
                }
                TagEnd::TableRow => {
                    if let Some(Open::Row(cells)) = stack.pop()
                        && let Some(Open::Table(_, _, rows, _)) = stack.last_mut()
                    {
                        rows.push(cells);
                    }
                }
                TagEnd::TableCell => {
                    if let Some(Open::Cell(spans)) = stack.pop()
                        && let Some(Open::Row(cells)) = stack.last_mut()
                    {
                        cells.push(inline_alts(spans));
                    }
                }
                TagEnd::Item => {
                    if let Some(Open::Item(mut item, spans)) = stack.pop() {
                        item.blocks.extend(paras(spans));
                        if let Some(Open::List(_, items)) = stack.last_mut() {
                            items.push(item);
                        }
                    }
                }
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::BlockQuote(_)
                | TagEnd::CodeBlock
                | TagEnd::List(_)
                | TagEnd::Table => {
                    match stack.pop() {
                        Some(Open::Paragraph(spans)) => {
                            for block in paras(spans) {
                                place(&mut stack, &mut done, block);
                            }
                        }
                        other => {
                            let block = match other {
                                Some(Open::Heading(level, spans)) => Block::Heading(level, inline_alts(spans)),
                                Some(Open::Quote(blocks)) => Block::Quote(blocks),
                                Some(Open::Code(language, text)) => Block::Code { language, text: text.trim_end_matches('\n').to_string() },
                                Some(Open::List(start, items)) => Block::List { start, items },
                                Some(Open::Table(alignments, header, rows, _)) => Block::Table { alignments, header, rows },
                                _ => continue,
                            };
                            place(&mut stack, &mut done, block);
                        }
                    }
                }
                _ => {}
            },
            Event::Text(text) if style.picture.is_some() => {
                if let Some(picture) = &mut style.picture {
                    picture.alt.push_str(&text);
                }
            }
            Event::Text(text) => {
                if let Some(Open::Code(_, code)) = stack.last_mut() {
                    code.push_str(&text);
                } else {
                    push_span(&mut stack, &mut done, span(&text, &style, false));
                }
            }
            Event::Code(text) => push_span(&mut stack, &mut done, span(&text, &style, true)),
            Event::Html(text) | Event::InlineHtml(text) => push_span(&mut stack, &mut done, span(&text, &style, false)),
            Event::SoftBreak if style.picture.is_some() => {
                if let Some(picture) = &mut style.picture {
                    picture.alt.push(' ');
                }
            }
            Event::SoftBreak => push_span(&mut stack, &mut done, span(" ", &style, false)),
            Event::HardBreak => push_span(&mut stack, &mut done, span("\n", &style, false)),
            Event::Rule => place(&mut stack, &mut done, Block::Rule),
            Event::TaskListMarker(ticked) => {
                if let Some(Open::Item(item, _)) = stack.last_mut() {
                    item.task = Some(ticked);
                }
            }
            _ => {}
        }
    }
    // Close whatever an unfinished stream left open.
    while let Some(open) = stack.pop() {
        match open {
            Open::Paragraph(spans) => {
                for block in paras(spans) {
                    place(&mut stack, &mut done, block);
                }
                continue;
            }
            open => {
                let block = match open {
                    Open::Paragraph(_) => unreachable!(),
                    Open::Heading(level, spans) => Block::Heading(level, inline_alts(spans)),
                    Open::Quote(blocks) => Block::Quote(blocks),
                    Open::Code(language, text) => Block::Code { language, text },
                    Open::List(start, items) => Block::List { start, items },
                    Open::Item(mut item, spans) => {
                        item.blocks.extend(paras(spans));
                        Block::List { start: None, items: vec![item] }
                    }
                    Open::Table(alignments, header, rows, _) => Block::Table { alignments, header, rows },
                    Open::Row(_) | Open::Cell(_) => continue,
                };
                place(&mut stack, &mut done, block);
            }
        }
    }
    done
}

/// Whether a Markdown image destination is a local/internal reference (relative or absolute path,
/// `file://`, `img:`, or `canvas:`) rather than a remote URL or inline `data:` URI.
fn is_local_picture_ref(dest_url: &str) -> bool {
    let trimmed = dest_url.trim();
    if trimmed.is_empty() || trimmed.starts_with("data:") {
        return false;
    }
    if trimmed.starts_with("file://") {
        return true;
    }
    !trimmed.contains("://")
}

/// Joins a slice of inline spans into plain text without formatting markers.
pub fn plain_text(spans: &[Span]) -> String {
    let mut out = String::new();
    for span in spans {
        if let Some(picture) = &span.picture {
            out.push_str(&picture.alt);
        } else {
            out.push_str(&span.text);
        }
    }
    out
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// A paragraph's spans as blocks: prose stays paragraphs, and each picture leaves the prose for
/// a `Pictures` block where it was written, adjacent ones joining. Prose ends are trimmed against
/// a picture — the whitespace between one and the words around it only ever separated them.
fn paras(spans: Vec<Span>) -> Vec<Block> {
    if !spans.iter().any(|span| span.picture.is_some()) {
        return if spans.is_empty() { Vec::new() } else { vec![Block::Paragraph(spans)] };
    }
    let mut out: Vec<Block> = Vec::new();
    let mut prose: Vec<Span> = Vec::new();
    let flush = |prose: &mut Vec<Span>, out: &mut Vec<Block>| {
        if prose.is_empty() {
            return;
        }
        if let Some(first) = prose.first_mut() {
            first.text = first.text.trim_start().to_string();
        }
        if let Some(last) = prose.last_mut() {
            last.text = last.text.trim_end().to_string();
        }
        prose.retain(|span| !span.text.is_empty());
        if !prose.is_empty() {
            out.push(Block::Paragraph(std::mem::take(prose)));
        } else {
            prose.clear();
        }
    };
    for span in spans {
        match span.picture {
            Some(picture) => {
                flush(&mut prose, &mut out);
                if let Some(Block::Pictures(pictures)) = out.last_mut() {
                    pictures.push(picture);
                } else {
                    out.push(Block::Pictures(vec![picture]));
                }
            }
            None => prose.push(span),
        }
    }
    flush(&mut prose, &mut out);
    out
}

/// Spans for a place pictures can't stand in (a heading, a table cell): a picture keeps only
/// its alt text, as if the model had written the words.
fn inline_alts(spans: Vec<Span>) -> Vec<Span> {
    spans
        .into_iter()
        .map(|span| match span.picture {
            Some(picture) => Span { text: picture.alt, ..Span::default() },
            None => span,
        })
        .collect()
}

fn span(text: &str, style: &Style, code: bool) -> Span {
    Span {
        text: text.to_string(),
        bold: style.bold > 0,
        italic: style.italic > 0,
        strike: style.strike > 0,
        code,
        link: style.links.last().cloned(),
        picture: None,
    }
}

/// Adds a finished block to the container it belongs in.
fn place(stack: &mut [Open], done: &mut Vec<Block>, block: Block) {
    match stack.last_mut() {
        Some(Open::Quote(blocks)) => blocks.push(block),
        Some(Open::Item(item, spans)) => {
            if !spans.is_empty() {
                let pending = paras(std::mem::take(spans));
                item.blocks.extend(pending);
            }
            item.blocks.push(block);
        }
        _ => done.push(block),
    }
}

/// Adds inline text to whatever is collecting it, merging with the previous span when the style
/// matches.
fn push_span(stack: &mut Vec<Open>, done: &mut Vec<Block>, span: Span) {
    let spans = match stack.last_mut() {
        Some(Open::Paragraph(spans) | Open::Heading(_, spans) | Open::Item(_, spans) | Open::Cell(spans)) => spans,
        _ => {
            // Inline text with no paragraph around it (raw HTML at the top level, say).
            stack.push(Open::Paragraph(Vec::new()));
            let Some(Open::Paragraph(spans)) = stack.last_mut() else { unreachable!() };
            spans.push(span);
            if let Some(Open::Paragraph(spans)) = stack.pop() {
                for block in paras(spans) {
                    place(stack, done, block);
                }
            }
            return;
        }
    };
    if let Some(last) = spans.last_mut()
        && last.bold == span.bold
        && last.italic == span.italic
        && last.strike == span.strike
        && last.code == span.code
        && last.link == span.link
        && last.picture.is_none()
        && span.picture.is_none()
    {
        last.text.push_str(&span.text);
    } else {
        spans.push(span);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str) -> Span {
        Span { text: text.into(), ..Span::default() }
    }

    #[test]
    fn paragraphs_keep_inline_styles() {
        let blocks = parse("Fixed. **The decoder** now `flushes`, see [docs](https://x.dev).");
        let Block::Paragraph(spans) = &blocks[0] else { panic!("{blocks:?}") };
        assert_eq!(spans[0], plain("Fixed. "));
        assert!(spans[1].bold && spans[1].text == "The decoder");
        assert!(spans[3].code && spans[3].text == "flushes");
        assert_eq!(spans[5].link.as_deref(), Some("https://x.dev"));
    }

    #[test]
    fn lists_nest_and_tight_items_are_paragraphs() {
        let blocks = parse("- one\n- two\n  - inner\n\n3. three\n4. four\n");
        let Block::List { start: None, items } = &blocks[0] else { panic!("{blocks:?}") };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].blocks, [Block::Paragraph(vec![plain("one")])]);
        assert!(matches!(&items[1].blocks[1], Block::List { items, .. } if items.len() == 1));
        assert!(matches!(&blocks[1], Block::List { start: Some(3), items } if items.len() == 2));
    }

    #[test]
    fn code_fences_keep_their_language_even_unfinished() {
        let blocks = parse("```rust\nfn main() {}\n```\n");
        assert_eq!(blocks[0], Block::Code { language: "rust".into(), text: "fn main() {}".into() });
        let streaming = parse("Look:\n\n```py\nprint(1)\n");
        assert!(matches!(&streaming[1], Block::Code { language, text } if language == "py" && text.contains("print(1)")));
    }

    #[test]
    fn tables_quotes_rules_and_tasks() {
        let blocks = parse("| a | b | c |\n|:---|:---:|---:|\n| 1 | 2 | 3 |\n\n> quoted\n\n---\n\n- [x] done\n- [ ] todo\n");
        assert!(matches!(
            &blocks[0],
            Block::Table { alignments, header, rows }
                if alignments == &[Align::Left, Align::Center, Align::Right] && header.len() == 3 && rows.len() == 1
        ));
        assert!(matches!(&blocks[1], Block::Quote(inner) if inner.len() == 1));
        assert_eq!(blocks[2], Block::Rule);
        let Block::List { items, .. } = &blocks[3] else { panic!() };
        assert_eq!((items[0].task, items[1].task), (Some(true), Some(false)));
    }

    #[test]
    fn html_is_text() {
        let blocks = parse("<script>alert(1)</script>");
        assert!(matches!(&blocks[0], Block::Paragraph(spans) if spans[0].text.contains("<script>")));
    }

    fn picture(reference: &str, alt: &str, caption: Option<&str>) -> PictureRef {
        PictureRef { reference: reference.into(), alt: alt.into(), caption: caption.map(str::to_string) }
    }

    #[test]
    fn a_picture_stands_where_it_was_written_with_its_caption() {
        let blocks = parse("The login page now:\n\n![the login page](img:3f2a9c01b4d7 \"Centred form, full-width button\")\n\nThe button spans the card.");
        assert_eq!(blocks.len(), 3);
        let Block::Paragraph(before) = &blocks[0] else { panic!("{blocks:?}") };
        assert_eq!(before[0].text, "The login page now:");
        assert_eq!(blocks[1], Block::Pictures(vec![picture("img:3f2a9c01b4d7", "the login page", Some("Centred form, full-width button"))]));
        let Block::Paragraph(after) = &blocks[2] else { panic!("{blocks:?}") };
        assert_eq!(after[0].text, "The button spans the card.");
    }

    #[test]
    fn a_picture_inside_prose_splits_the_paragraph_and_adjacent_ones_join() {
        let blocks = parse("Before ![a](img:aaaaaaaaaaaa) after ![b](img:bbbbbbbbbbbb) ![c](img:cccccccccccc) end.");
        assert_eq!(blocks.len(), 5);
        let Block::Paragraph(first) = &blocks[0] else { panic!("{blocks:?}") };
        assert_eq!(first.iter().map(|span| span.text.as_str()).collect::<String>(), "Before");
        assert_eq!(blocks[1], Block::Pictures(vec![picture("img:aaaaaaaaaaaa", "a", None)]));
        let Block::Paragraph(middle) = &blocks[2] else { panic!("{blocks:?}") };
        assert_eq!(middle.iter().map(|span| span.text.as_str()).collect::<String>(), "after");
        assert_eq!(blocks[3], Block::Pictures(vec![picture("img:bbbbbbbbbbbb", "b", None), picture("img:cccccccccccc", "c", None)]));
        let Block::Paragraph(last) = &blocks[4] else { panic!("{blocks:?}") };
        assert_eq!(last.iter().map(|span| span.text.as_str()).collect::<String>(), "end.");
    }

    #[test]
    fn pictures_split_inside_list_items_but_not_headings_or_web_images() {
        let blocks = parse("- one ![x](img:aaaaaaaaaaaa)\n\n## A ![heading](img:bbbbbbbbbbbb) here\n\n![web](https://example.com/a.png)");
        let Block::List { items, .. } = &blocks[0] else { panic!("{blocks:?}") };
        assert_eq!(items[0].blocks.len(), 2);
        assert!(matches!(&items[0].blocks[0], Block::Paragraph(spans) if spans[0].text.trim_end() == "one"));
        assert_eq!(items[0].blocks[1], Block::Pictures(vec![picture("img:aaaaaaaaaaaa", "x", None)]));
        let Block::Heading(_, spans) = &blocks[1] else { panic!("{blocks:?}") };
        assert!(spans.iter().all(|span| span.picture.is_none()));
        assert_eq!(spans.iter().map(|span| span.text.as_str()).collect::<String>(), "A heading here");
        // A web image stays inline as a link: nothing a reply names is fetched.
        let Block::Paragraph(spans) = &blocks[2] else { panic!("{blocks:?}") };
        assert!(spans.iter().all(|span| span.picture.is_none()));
    }

    #[test]
    fn a_streaming_picture_parses_before_its_reference_is_whole() {
        let blocks = parse("Look:\n\n![the pa");
        assert!(blocks.iter().all(|block| !matches!(block, Block::Pictures(_))));
        let whole = parse("Look:\n\n![the page](img:3f2a9c01b4d7)");
        assert_eq!(whole.len(), 2);
    }

    #[test]
    fn local_file_urls_spaced_paths_and_canvases_parse_as_pictures_while_web_and_data_stay_excluded() {
        let blocks = parse(
            "![HUD](file:///Users/you/Game/mockups/hud.png \"Main HUD\")\n\n\
             ![Inventory](<docs/UI Mockups/inventory.png>)\n\n\
             ![Board](canvas:hud-layout)\n\n\
             ![Web](https://example.com/hud.png) ![Data](data:image/png;base64,AAAA)",
        );
        assert_eq!(blocks[0], Block::Pictures(vec![picture("file:///Users/you/Game/mockups/hud.png", "HUD", Some("Main HUD"))]));
        assert_eq!(blocks[1], Block::Pictures(vec![picture("docs/UI Mockups/inventory.png", "Inventory", None)]));
        assert_eq!(blocks[2], Block::Pictures(vec![picture("canvas:hud-layout", "Board", None)]));
        let Block::Paragraph(spans) = &blocks[3] else { panic!("{blocks:?}") };
        assert!(spans.iter().all(|span| span.picture.is_none()), "remote and data URLs must not become Block::Pictures");
    }
}
