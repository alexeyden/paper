use crate::sheet::ResponseOutline;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub font: u8,
    pub accent: bool,
    pub chip: bool,
    pub link: bool,
}

#[derive(Debug, Clone)]
pub enum Inline {
    Text(String, Style),
    Break,
    Link(String),
    Image {
        path: String,
        alt: String,
        link: bool,
    },
}

#[derive(Debug)]
pub enum Node {
    Paragraph(Vec<Inline>),
    Heading(u8, Vec<Inline>),
    Code {
        language: Option<String>,
        text: String,
    },
    Quote(Vec<Node>),
    List(Option<u64>, Vec<Vec<Node>>),
    Table(Vec<Vec<Vec<Inline>>>),
    Rule,
}

pub fn parse(source: &str) -> Vec<Node> {
    let mut chart_paragraph = false;
    let mut events = Parser::new_ext(
        source,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH,
    )
    .into_offset_iter()
    .map(|(event, range)| {
        match &event {
            Event::Start(Tag::Paragraph) => {
                chart_paragraph = crate::ascii::is_chart(&source[range.clone()])
            }
            Event::End(TagEnd::Paragraph) => chart_paragraph = false,
            Event::SoftBreak if chart_paragraph => return Event::HardBreak,
            _ => {}
        }
        // CommonMark closes unfinished fences at EOF. While a response is
        // streaming, keep those as ordinary code until the delimiter arrives.
        if let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) = &event {
            if info.split_whitespace().next().is_some_and(|lang| {
                lang.eq_ignore_ascii_case("ascii")
                    || crate::layout::Diagram::language(lang).is_some()
            }) && !closed_fence(&source[range])
            {
                return Event::Start(Tag::CodeBlock(CodeBlockKind::Indented));
            }
        }
        event
    });
    blocks(&mut events, None, 0)
}

fn closed_fence(block: &str) -> bool {
    let Some(marker @ (b'`' | b'~')) = block.bytes().next() else {
        return false;
    };
    let width = block.bytes().take_while(|&b| b == marker).count();
    let Some((_, last)) = block.rsplit_once('\n') else {
        return false;
    };
    let last = last.trim_matches([' ', '\t', '>', '\r']);
    last.len() >= width && last.bytes().all(|b| b == marker)
}

pub(crate) fn outline(source: &str) -> ResponseOutline {
    fn visit(nodes: Vec<Node>, outline: &mut ResponseOutline) {
        for node in nodes {
            let text = match node {
                Node::Heading(level, text) => {
                    let text = one_line(&plain(text));
                    if outline.title.is_empty() && !text.is_empty() {
                        outline.title_heading = Some(outline.headings.len());
                    }
                    outline.headings.push((level, text.clone()));
                    text
                }
                Node::Paragraph(text) if outline.title.is_empty() => one_line(&plain(text)),
                Node::Code { text, .. } if outline.title.is_empty() => one_line(&text),
                Node::Table(rows) if outline.title.is_empty() => rows
                    .into_iter()
                    .next()
                    .into_iter()
                    .flatten()
                    .map(plain)
                    .collect::<Vec<_>>()
                    .join(" "),
                Node::Quote(nodes) => {
                    visit(nodes, outline);
                    continue;
                }
                Node::List(_, items) => {
                    for item in items {
                        visit(item, outline);
                    }
                    continue;
                }
                _ => continue,
            };
            if outline.title.is_empty() {
                outline.title = text;
            }
        }
    }

    fn one_line(text: &str) -> String {
        text.lines()
            .find(|line| !line.trim().is_empty())
            .map_or_else(String::new, |line| {
                line.split_whitespace().collect::<Vec<_>>().join(" ")
            })
    }

    let mut outline = ResponseOutline::default();
    visit(parse(source), &mut outline);
    outline
}

pub(crate) fn first_code(source: &str) -> Option<String> {
    fn find(nodes: Vec<Node>) -> Option<String> {
        nodes.into_iter().find_map(|node| match node {
            Node::Code { text, .. } => Some(text),
            Node::Quote(children) => find(children),
            Node::List(_, items) => items.into_iter().find_map(find),
            _ => None,
        })
    }
    find(parse(source))
}

fn blocks<'a>(
    events: &mut impl Iterator<Item = Event<'a>>,
    until: Option<TagEnd>,
    depth: usize,
) -> Vec<Node> {
    let mut result = Vec::new();
    let mut loose = Vec::new();
    let mut loose_styles = vec![Style::default()];
    while let Some(event) = events.next() {
        match event {
            Event::End(tag) if Some(tag) == until => break,
            Event::Start(tag) => {
                if depth >= 32 {
                    skip(events, tag.to_end());
                    continue;
                }
                let block = match tag {
                    Tag::Paragraph
                    | Tag::Heading { .. }
                    | Tag::CodeBlock(_)
                    | Tag::BlockQuote(_)
                    | Tag::List(_)
                    | Tag::Table(_) => true,
                    _ => false,
                };
                if block && !loose.is_empty() {
                    result.push(Node::Paragraph(std::mem::take(&mut loose)));
                }
                match tag {
                    Tag::Paragraph => {
                        result.push(Node::Paragraph(inlines(events, TagEnd::Paragraph)))
                    }
                    Tag::Heading { level, .. } => result.push(Node::Heading(
                        level as u8,
                        inlines(events, TagEnd::Heading(level)),
                    )),
                    Tag::CodeBlock(kind) => {
                        let language = match kind {
                            CodeBlockKind::Fenced(info) => {
                                info.split_whitespace().next().map(str::to_owned)
                            }
                            CodeBlockKind::Indented => None,
                        };
                        result.push(Node::Code {
                            language,
                            text: plain(inlines(events, TagEnd::CodeBlock)),
                        });
                    }
                    Tag::BlockQuote(_) => {
                        result.push(Node::Quote(blocks(events, Some(tag.to_end()), depth + 1)))
                    }
                    Tag::List(start) => {
                        let mut items = Vec::new();
                        while let Some(event) = events.next() {
                            match event {
                                Event::Start(Tag::Item) => {
                                    items.push(blocks(events, Some(TagEnd::Item), depth + 1))
                                }
                                Event::End(TagEnd::List(_)) => break,
                                _ => {}
                            }
                        }
                        result.push(Node::List(start, items));
                    }
                    Tag::Table(_) => result.push(Node::Table(table(events))),
                    _ => append(Event::Start(tag), events, &mut loose, &mut loose_styles),
                }
            }
            Event::Rule => {
                if !loose.is_empty() {
                    result.push(Node::Paragraph(std::mem::take(&mut loose)));
                }
                result.push(Node::Rule);
            }
            other => {
                // Tight list items emit their inlines directly.
                append(other, events, &mut loose, &mut loose_styles);
            }
        }
    }
    if !loose.is_empty() {
        result.push(Node::Paragraph(loose));
    }
    result
}

fn skip<'a>(events: &mut impl Iterator<Item = Event<'a>>, end: TagEnd) {
    let mut depth = 0;
    for event in events {
        match event {
            Event::Start(_) => depth += 1,
            Event::End(tag) if depth == 0 && tag == end => break,
            Event::End(_) => depth -= 1,
            _ => {}
        }
    }
}

fn table<'a>(events: &mut impl Iterator<Item = Event<'a>>) -> Vec<Vec<Vec<Inline>>> {
    let mut rows = Vec::new();
    let mut cells = Vec::new();
    while let Some(event) = events.next() {
        match event {
            Event::Start(Tag::TableCell) => cells.push(inlines(events, TagEnd::TableCell)),
            Event::End(TagEnd::TableRow | TagEnd::TableHead) => {
                rows.push(std::mem::take(&mut cells))
            }
            Event::End(TagEnd::Table) => break,
            _ => {}
        }
    }
    rows
}

fn inlines<'a>(events: &mut impl Iterator<Item = Event<'a>>, end: TagEnd) -> Vec<Inline> {
    let mut result = Vec::new();
    let mut styles = vec![Style::default()];
    while let Some(event) = events.next() {
        if event == Event::End(end) {
            break;
        }
        append(event, events, &mut result, &mut styles);
    }
    result
}

fn append<'a>(
    event: Event<'a>,
    events: &mut impl Iterator<Item = Event<'a>>,
    result: &mut Vec<Inline>,
    styles: &mut Vec<Style>,
) {
    let mut style = styles.last().copied().unwrap_or_default();
    match event {
        Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
            result.push(Inline::Text(text.into_string(), style))
        }
        Event::SoftBreak => result.push(Inline::Text(" ".into(), style)),
        Event::HardBreak => result.push(Inline::Break),
        Event::Code(text) => {
            style.chip = true;
            result.push(Inline::Text(text.into_string(), style));
        }
        Event::Start(Tag::Image { dest_url, .. }) => {
            let mut alt = String::new();
            for event in events {
                match event {
                    Event::End(TagEnd::Image) => break,
                    Event::Text(text) | Event::Code(text) => alt.push_str(&text),
                    Event::SoftBreak | Event::HardBreak => alt.push(' '),
                    _ => {}
                }
            }
            result.push(Inline::Image {
                path: dest_url.into_string(),
                alt,
                link: style.link,
            });
        }
        Event::Start(tag) => {
            match tag {
                Tag::Strong => style.font |= 1,
                Tag::Emphasis => style.font |= 2,
                Tag::Link { dest_url, .. } => {
                    style.font |= 4;
                    style.accent = true;
                    result.push(Inline::Link(dest_url.into_string()));
                    style.link = true;
                }
                Tag::Strikethrough => style.font |= 8,
                _ => {}
            }
            styles.push(style);
        }
        Event::End(_) => {
            if styles.len() > 1 {
                styles.pop();
            }
        }
        _ => {}
    }
}

pub fn plain(inlines: Vec<Inline>) -> String {
    inlines
        .into_iter()
        .filter_map(|inline| match inline {
            Inline::Text(text, _) | Inline::Image { alt: text, .. } => Some(text),
            Inline::Break => Some("\n".into()),
            Inline::Link(_) => None,
        })
        .collect()
}
