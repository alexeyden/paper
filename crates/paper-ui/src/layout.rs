use crate::{
    markdown::{self, Inline, Node, Style},
    sheet::{Block, Content, Tone},
    theme::Theme,
    wire::{Color, Draw, Rect},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Copy, PartialEq)]
pub struct Geometry {
    pub width: usize,
    pub cell: [u16; 2],
}

#[derive(Debug)]
pub enum Item {
    Draw(Draw),
    Image {
        bounds: Rect,
        path: String,
        alt: String,
        resolved: bool,
    },
}

impl Item {
    pub fn vertical(&self) -> (f32, f32) {
        match self {
            Self::Draw(Draw::Text { at, scale, .. }) => (at[1], at[1] + scale),
            Self::Draw(
                Draw::Rect { bounds, .. }
                | Draw::Rounded { bounds, .. }
                | Draw::Image { bounds, .. },
            )
            | Self::Image { bounds, .. } => (bounds[1], bounds[1] + bounds[3]),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Action {
    Toggle,
    Copy,
    CopyCode(usize),
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub bounds: Rect,
    pub action: Action,
}

#[derive(Debug)]
pub struct Layout {
    pub height: f32,
    pub items: Vec<Item>,
    pub hits: Vec<Hit>,
    pub code: Vec<String>,
    pub image_sizes: Vec<(String, Option<[u32; 2]>)>,
    short: Vec<usize>,
    tall: Vec<usize>,
}

impl Layout {
    pub fn build(
        block: &Block,
        open: bool,
        geometry: Geometry,
        theme: Theme,
        image: &impl Fn(&str) -> Option<[u32; 2]>,
    ) -> Self {
        let mut view = Builder {
            y: 0.0,
            geometry,
            theme,
            image,
            laid: Layout {
                height: 0.0,
                items: Vec::new(),
                hits: Vec::new(),
                code: Vec::new(),
                image_sizes: Vec::new(),
                short: Vec::new(),
                tall: Vec::new(),
            },
        };
        let w = geometry.width.max(1) as f32;
        match &block.content {
            Content::Markdown(source) => view.nodes(markdown::parse(source), 0.0, w),
            Content::Plain { label, text, tone } => {
                if let Some(label) = label {
                    view.label(label, w, *tone, false);
                }
                view.lines(text, 0.0, w, view.color(*tone));
            }
            Content::Disclosure {
                title, text, tone, ..
            } => {
                let heading = format!("{} {title}", if open { "▾" } else { "▸" });
                view.label(&heading, w, *tone, true);
                view.laid.hits.push(Hit {
                    bounds: [0.0, 0.0, (w - 2.0).max(1.0), 1.25],
                    action: Action::Toggle,
                });
                if open {
                    let x = w.min(10.0) / 10.0;
                    view.lines(text, x, w - x, view.color(*tone));
                }
            }
        }
        view.laid.height = view.y.max(1.0) + 0.75;
        for (index, item) in view.laid.items.iter().enumerate() {
            let (start, end) = item.vertical();
            if end - start > 3.0 {
                view.laid.tall.push(index);
            } else {
                view.laid.short.push(index);
            }
        }
        view.laid.short.sort_by(|&a, &b| {
            view.laid.items[a]
                .vertical()
                .0
                .total_cmp(&view.laid.items[b].vertical().0)
        });
        view.laid
    }
    pub fn visible(&self, top: f32, bottom: f32) -> impl Iterator<Item = &Item> {
        let start = self
            .short
            .partition_point(|&index| self.items[index].vertical().0 + 3.0 < top);
        let end = self
            .short
            .partition_point(|&index| self.items[index].vertical().0 < bottom);
        let mut indices: Vec<_> = self.short[start.min(end)..end]
            .iter()
            .chain(&self.tall)
            .copied()
            .filter(|&index| {
                let (y, end) = self.items[index].vertical();
                end > top && y < bottom
            })
            .collect();
        indices.sort_unstable();
        indices.into_iter().map(|index| &self.items[index])
    }
}

struct InlineRun {
    start: usize,
    end: usize,
    style: Style,
    text: String,
}

struct Builder<'a, F> {
    y: f32,
    geometry: Geometry,
    theme: Theme,
    image: &'a F,
    laid: Layout,
}

impl<F: Fn(&str) -> Option<[u32; 2]>> Builder<'_, F> {
    fn color(&self, tone: Tone) -> Color {
        match tone {
            Tone::Normal => self.theme.ink,
            Tone::Muted => self.theme.muted,
            Tone::Error => self.theme.error,
        }
    }

    fn rect(&mut self, bounds: Rect, color: Color) {
        self.laid
            .items
            .push(Item::Draw(Draw::Rect { bounds, color }));
    }

    fn text(
        &mut self,
        text: String,
        at: [f32; 2],
        scale: f32,
        style: Style,
        color: Color,
        right: bool,
    ) {
        self.laid.items.push(Item::Draw(Draw::Text {
            at,
            text,
            color,
            scale,
            font: style.font,
            right,
        }));
    }

    fn label(&mut self, title: &str, width: f32, tone: Tone, shaded: bool) {
        if shaded {
            self.rect([0.0, self.y, width, 1.2], self.theme.code_paper);
        }
        self.text(
            elide(title, (width as usize).saturating_sub(2).max(1)),
            [0.0, self.y],
            1.0,
            Style {
                font: 1,
                ..Style::default()
            },
            if shaded {
                self.color(tone)
            } else {
                self.theme.accent
            },
            false,
        );
        self.y += 1.25;
    }

    fn lines(&mut self, text: &str, x: f32, width: f32, color: Color) {
        for row in hard_wrap(text, width.floor().max(1.0) as usize) {
            if !row.is_empty() {
                self.text(row, [x, self.y], 1.0, Style::default(), color, false);
            }
            self.y += 1.0;
        }
    }

    fn nodes(&mut self, nodes: Vec<Node>, x: f32, width: f32) {
        for node in nodes {
            match node {
                Node::Paragraph(inlines) => self.inlines(inlines, x, width, 1.0, 0),
                Node::Heading(level, text) => {
                    let scale = [1.8, 1.55, 1.35, 1.22, 1.12, 1.0][usize::from(level - 1)];
                    self.inlines(text, x, width, scale, 1);
                }
                Node::Code(code) => {
                    let top = self.y;
                    let index = self.laid.code.len();
                    let rows = hard_wrap(
                        code.strip_suffix('\n').unwrap_or(&code),
                        (width as usize).saturating_sub(2).max(1),
                    );
                    let height = rows.len() as f32 + 0.65;
                    self.laid.code.push(code);
                    self.rect([x, top, width, height], self.theme.code_paper);
                    self.y += 0.3;
                    for line in rows {
                        self.text(
                            line,
                            [x + f32::from(width >= 3.0), self.y],
                            1.0,
                            Style::default(),
                            self.theme.ink,
                            false,
                        );
                        self.y += 1.0;
                    }
                    self.y = top + height;
                    self.laid.hits.push(Hit {
                        bounds: [x, top, width, height],
                        action: Action::CopyCode(index),
                    });
                }
                Node::Quote(quoted) => {
                    let y = self.y;
                    let indent = (width - 1.0).clamp(0.0, 2.0);
                    self.nodes(quoted, x + indent, width - indent);
                    self.rect([x, y, 0.15, self.y - y], self.theme.rule);
                }
                Node::List(start, items) => {
                    for (index, item) in items.into_iter().enumerate() {
                        let bullet = start.map_or_else(
                            || "•".into(),
                            |start| format!("{}.", start.saturating_add(index as u64)),
                        );
                        let indent = (bullet.width() as f32 + 1.0).min((width - 1.0).max(0.0));
                        if indent > 0.0 {
                            self.text(
                                elide(&bullet, indent as usize),
                                [x, self.y],
                                1.0,
                                Style::default(),
                                self.theme.muted,
                                false,
                            );
                        }
                        self.nodes(item, x + indent, width - indent);
                    }
                }
                Node::Table(rows) => self.table(rows, x, width),
                Node::Rule => {
                    self.rect(
                        [x, self.y + 0.2, width, self.rule_height()],
                        self.theme.rule,
                    );
                    self.y += 0.5;
                }
            }
            self.y += 0.35;
        }
    }

    fn rule_height(&self) -> f32 {
        1.0 / f32::from(self.geometry.cell[1].max(1))
    }

    fn table(&mut self, rows: Vec<Vec<Vec<Inline>>>, x: f32, width: f32) {
        let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
        if columns == 0 {
            return;
        }
        if columns > width as usize {
            for row in rows {
                for cell in row {
                    self.inlines(cell, x, width, 1.0, 0);
                }
                self.rect([x, self.y, width, self.rule_height()], self.theme.rule);
            }
            return;
        }
        let col = (width / columns as f32).floor();
        let gutter = f32::from(col >= 2.0);
        let capacity = (col - gutter) as usize;
        for (row_index, row) in rows.into_iter().enumerate() {
            let top = self.y;
            let mut height = 1.0_f32;
            for (i, cell) in row.into_iter().enumerate() {
                let value = markdown::plain(cell);
                let right = row_index > 0 && value.trim().replace(',', "").parse::<f64>().is_ok();
                let x = x + i as f32 * col + if right { col - gutter } else { 0.0 };
                let lines = hard_wrap(&value, capacity);
                height = height.max(lines.len() as f32);
                for (line, value) in lines.into_iter().enumerate() {
                    self.text(
                        value,
                        [x, top + line as f32],
                        1.0,
                        Style {
                            font: u8::from(row_index == 0),
                            ..Style::default()
                        },
                        self.theme.ink,
                        right,
                    );
                }
            }
            self.y += height + 0.18;
            self.rect([x, self.y, width, self.rule_height()], self.theme.rule);
            self.y += 0.2;
        }
    }

    fn inlines(&mut self, inlines: Vec<Inline>, x: f32, width: f32, scale: f32, font: u8) {
        let scale = scale.min(width.max(1.0));
        let limit = (width / scale).floor().max(1.0) as usize;
        let mut cursor = 0;
        let mut run: Option<InlineRun> = None;
        for inline in inlines {
            match inline {
                Inline::Text(text, mut style) => {
                    style.font |= font;
                    let text = clean(&text);
                    for part in text.split_inclusive(char::is_whitespace) {
                        let (word, spaces) = part
                            .rsplit_once(char::is_whitespace)
                            .map_or((part, 0), |(word, _)| (word, 1));
                        let measured = word.width();
                        if !word.is_empty() {
                            if cursor > 0 && cursor + measured > limit {
                                self.inline_run(run.take(), x, scale);
                                self.y += scale;
                                cursor = 0;
                            }
                            let word = elide(word, limit);
                            let end = cursor + word.width();
                            if let Some(existing) = run.as_mut().filter(|run| run.style == style) {
                                for _ in existing.end..cursor {
                                    existing.text.push(' ');
                                }
                                existing.text.push_str(&word);
                                existing.end = end;
                            } else {
                                self.inline_run(run.take(), x, scale);
                                run = Some(InlineRun {
                                    start: cursor,
                                    end,
                                    style,
                                    text: word,
                                });
                            }
                            cursor = end;
                        }
                        if cursor > 0 {
                            cursor = (cursor + spaces).min(limit);
                        }
                    }
                }
                Inline::Break => {
                    self.inline_run(run.take(), x, scale);
                    self.y += scale;
                    cursor = 0;
                }
                Inline::Image { path, alt } => {
                    self.inline_run(run.take(), x, scale);
                    if cursor > 0 {
                        self.y += scale;
                        cursor = 0;
                    }
                    let size = (self.image)(&path);
                    self.laid.image_sizes.push((path.clone(), size));
                    let (w, h) = if let Some([pixel_w, pixel_h]) = size {
                        let cell = self.geometry.cell.map(|size| f32::from(size.max(1)));
                        let original = pixel_w as f32 / cell[0];
                        let w = width.min(original);
                        (w, pixel_h as f32 / cell[1] * w / original)
                    } else {
                        (width, 1.0)
                    };
                    let alt = if alt.is_empty() { path.clone() } else { alt };
                    self.laid.items.push(Item::Image {
                        bounds: [x, self.y, w, h],
                        path,
                        alt: elide(&alt, limit),
                        resolved: size.is_some(),
                    });
                    self.y += h + 0.15;
                }
            }
        }
        let has_run = run.is_some();
        self.inline_run(run, x, scale);
        if has_run || cursor > 0 || limit == 1 {
            self.y += scale;
        }
    }
    fn inline_run(&mut self, run: Option<InlineRun>, x: f32, scale: f32) {
        let Some(InlineRun {
            start,
            end,
            style,
            text,
        }) = run
        else {
            return;
        };
        let at = [x + start as f32 * scale, self.y];
        if style.chip {
            self.rect(
                [at[0], at[1], (end - start) as f32 * scale, scale],
                self.theme.code_paper,
            );
        }
        let color = if style.accent {
            self.theme.accent
        } else {
            self.theme.ink
        };
        self.text(text, at, scale, style, color, false);
    }
}

pub fn clean(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            '\t' => ' ',
            ch if ch.is_control() => '�',
            other => other,
        })
        .collect()
}

pub fn elide(text: &str, width: usize) -> String {
    let text = clean(text);
    if text.width() <= width {
        return text;
    }
    let mut line = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let size = ch.width().unwrap_or(0);
        if used + size >= width {
            break;
        }
        used += size;
        line.push(ch);
    }
    line.push('…');
    line
}

pub fn hard_wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let mut row = String::new();
        let mut used = 0;
        let line = clean(line.strip_suffix('\r').unwrap_or(line));
        for ch in line.chars() {
            let size = ch.width().unwrap_or(0);
            if used + size > width && !row.is_empty() {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            if size > width {
                row.push('…');
                used += 1;
            } else {
                row.push(ch);
                used += size;
            }
        }
        rows.push(row);
    }
    rows
}
