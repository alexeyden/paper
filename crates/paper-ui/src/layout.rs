use crate::{
    highlight,
    markdown::{self, Inline, Node, Style},
    search::TextMap,
    sheet::{Block, Content, QuestionInput, QuestionWidget, Tone, ToolStatus},
    theme::Theme,
    wire::{Color, Draw, Rect},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(crate) const DISCLOSURE_ICON_SCALE: f32 = 2.0;
const DISCLOSURE_HEIGHT: f32 = DISCLOSURE_ICON_SCALE;
pub const MERMAID_LIMIT: usize = 16 * 1024;
pub const VPLOT_LIMIT: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Diagram {
    Mermaid,
    Math,
    InlineMath,
    Vplot,
}

impl Diagram {
    pub(crate) fn language(lang: &str) -> Option<Self> {
        if lang.eq_ignore_ascii_case("math") || lang.eq_ignore_ascii_case("latex") {
            Some(Self::Math)
        } else if lang.eq_ignore_ascii_case("mermaid") {
            Some(Self::Mermaid)
        } else if lang.eq_ignore_ascii_case("vplot") {
            Some(Self::Vplot)
        } else {
            None
        }
    }

    fn limit(self) -> usize {
        match self {
            Self::Mermaid | Self::Math | Self::InlineMath => MERMAID_LIMIT,
            Self::Vplot => VPLOT_LIMIT,
        }
    }
}

// A NUL cannot occur in a filesystem path. Key previews by renderer, palette
// and complete bounded source so identical diagrams share a session cache entry.
pub fn diagram_source(key: &str) -> Option<(Diagram, &str, bool)> {
    let (lang, rest) = key.strip_prefix('\0')?.split_once(':')?;
    let kind = if lang == "inline" {
        Diagram::InlineMath
    } else {
        Diagram::language(lang)?
    };
    let (palette, source) = rest.split_once(':')?;
    let dark = match palette {
        "light" => false,
        "dark" => true,
        _ => return None,
    };
    (source.len() <= kind.limit()).then_some((kind, source, dark))
}

/// Convert the same four-pixel corner on each axis into terminal cells.
pub fn bubble_radius(cell: [u16; 2]) -> [f32; 2] {
    cell.map(|pixels| 4.0 / f32::from(pixels.max(1)))
}

pub const BLOCK_GAP: f32 = 0.75;
pub(crate) const COLLAPSED_HEIGHT: f64 = (DISCLOSURE_HEIGHT + BLOCK_GAP) as f64;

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
        ordinal: usize,
    },
}

impl Item {
    pub fn vertical(&self) -> (f32, f32) {
        match self {
            Self::Draw(Draw::Path { points, stroke, .. }) => {
                let pad = stroke.unwrap_or_default();
                points
                    .iter()
                    .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), p| {
                        (lo.min(p[1] - pad), hi.max(p[1] + pad))
                    })
            }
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

#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq)]
pub enum Action {
    Choice(usize),
    Toggle,
    Copy,
    CopyCode,
    Link(usize),
    Image(usize),
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub bounds: Rect,
    pub action: Action,
}

#[derive(Debug)]
pub struct Layout {
    pub height: f32,
    pub(crate) focus: Option<Rect>,
    pub items: Vec<Item>,
    pub hits: Vec<Hit>,
    pub links: Vec<String>,
    pub(crate) link_hits: Vec<(usize, usize)>,
    pub code: Vec<String>,
    pub image_sizes: Vec<(String, Option<[u32; 2]>)>,
    pub(crate) pending_diagrams: Vec<(usize, usize)>,
    pub(crate) heading_rows: Vec<f32>,
    pub(crate) search: Option<TextMap>,
    short: Vec<usize>,
    tall: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Draw,
    Highlight,
    Index,
}

impl Layout {
    pub fn heading_at(&self, row: f32) -> Option<usize> {
        self.heading_rows
            .partition_point(|&y| y <= row)
            .checked_sub(1)
    }

    pub fn build(
        block: &Block,
        open: bool,
        geometry: Geometry,
        theme: Theme,
        image: &impl Fn(&str) -> Option<[u32; 2]>,
    ) -> Self {
        Self::build_inner(block, open, geometry, theme, image, Mode::Draw)
    }

    pub fn search_source(block: &Block, geometry: Geometry) -> String {
        Self::build_inner(block, true, geometry, Theme::LIGHT, &|_| None, Mode::Index)
            .search
            .unwrap()
            .text
    }

    pub(crate) fn build_inner(
        block: &Block,
        open: bool,
        geometry: Geometry,
        theme: Theme,
        image: &impl Fn(&str) -> Option<[u32; 2]>,
        mode: Mode,
    ) -> Self {
        let mut view = Builder {
            y: 0.0,
            geometry,
            theme,
            image,
            image_artifacts: &block.image_artifacts,
            mode,
            laid: Layout {
                height: 0.0,
                items: Vec::new(),
                hits: Vec::new(),
                focus: None,
                links: Vec::new(),
                link_hits: Vec::new(),
                code: Vec::new(),
                image_sizes: Vec::new(),
                pending_diagrams: Vec::new(),
                heading_rows: Vec::new(),
                search: (mode != Mode::Draw).then(|| TextMap::new(mode == Mode::Highlight)),
                short: Vec::new(),
                tall: Vec::new(),
            },
        };
        let w = geometry.width.max(1) as f32;
        match &block.content {
            Content::Question(widget) => view.question(widget, w),
            Content::User(text) if open => {
                let inset = f32::from(w >= 3.0);
                view.y += 0.25;
                view.lines(text, inset, w - 2.0 * inset, theme.ink);
                view.y += 0.25;
                view.bubble(0, [0.0, 0.0, w, view.y], theme.user_paper);
            }
            Content::User(text) => view.collapsed(None, text, w, Tone::Normal, theme.user_paper),
            Content::Markdown(source) if open => view.nodes(markdown::parse(source), 0.0, w),
            Content::Markdown(source) => {
                view.collapsed(Some("Assistant"), source, w, Tone::Normal, theme.code_paper)
            }
            Content::Plain { label, text, tone } => {
                if open {
                    if let Some(label) = label {
                        view.label(label, w);
                    }
                    view.lines(text, 0.0, w, view.color(*tone));
                } else {
                    view.collapsed(
                        Some(label.as_deref().unwrap_or("Entry")),
                        text,
                        w,
                        *tone,
                        theme.code_paper,
                    );
                }
            }
            Content::Disclosure {
                title, text, tone, ..
            } => {
                view.disclosure(title, w, *tone, open, theme.code_paper);
                if open {
                    let x = w.min(10.0) / 10.0;
                    view.lines(text, x, w - x, view.color(*tone));
                }
            }
            Content::Activity { icon, title, text } => {
                view.activity_row(icon, title, w, theme.muted, false);
                if open {
                    view.lines(text, 0.0, w, theme.ink);
                }
            }
            Content::ToolGroup(group) => {
                if let Some((summary, tone)) = group.finished_summary() {
                    view.activity_row("🔧", &summary, w, view.color(tone), false);
                    if open {
                        if let Some(reasoning) = &group.reasoning {
                            view.label(&reasoning.title(), w);
                            view.lines(&reasoning.text, 0.0, w, view.color(Tone::Muted));
                        }
                        for (index, call) in group.calls.iter().enumerate() {
                            if call.status != ToolStatus::Running {
                                view.label(&call.heading(index), w);
                                view.lines(&call.details(), 0.0, w, view.color(call.status.tone()));
                            }
                        }
                    }
                }
                for call in &group.calls {
                    if call.status == ToolStatus::Running {
                        view.activity_row(
                            "🔧",
                            &format!("Running · {}", call.description()),
                            w,
                            theme.accent,
                            true,
                        );
                    }
                }
            }
        }
        view.laid.height = view.y.max(1.0) + BLOCK_GAP;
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
        self.visible_indexed(top, bottom).map(|(_, item)| item)
    }

    pub(crate) fn visible_indexed(
        &self,
        top: f32,
        bottom: f32,
    ) -> impl Iterator<Item = (usize, &Item)> {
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
        indices.into_iter().map(|index| (index, &self.items[index]))
    }
}

struct Equation {
    ordinal: usize,
    size: Option<[f32; 2]>,
}

struct InlineRun {
    equation: Option<Equation>,
    end: usize,
    style: Style,
    link: Option<usize>,
}

struct Builder<'a, F> {
    y: f32,
    geometry: Geometry,
    theme: Theme,
    image: &'a F,
    image_artifacts: &'a [(String, String)],
    mode: Mode,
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

    fn bubble(&mut self, index: usize, bounds: Rect, color: Color) {
        if self.mode != Mode::Index {
            self.laid.items.insert(
                index,
                Item::Draw(Draw::Rounded {
                    bounds,
                    radius: bubble_radius(self.geometry.cell),
                    color,
                }),
            );
        }
    }

    fn rect(&mut self, bounds: Rect, color: Color) {
        if self.mode == Mode::Index {
            return;
        }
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
        if self.mode == Mode::Index {
            return;
        }
        self.laid.items.push(Item::Draw(Draw::Text {
            at,
            text,
            color,
            scale,
            font: style.font,
            right,
        }));
    }

    fn label(&mut self, title: &str, width: f32) {
        self.label_text(
            title,
            [0.0, self.y],
            (width as usize).saturating_sub(2).max(1),
            self.theme.accent,
        );
        self.y += 1.25;
    }

    fn label_text(&mut self, title: &str, at: [f32; 2], width: usize, color: Color) {
        let shown = elide(title, width);
        if let Some(search) = &mut self.laid.search {
            search.separate('\n');
            search.push(&clean(title), &shown, at, 1.0, false);
        }
        self.text(
            shown,
            at,
            1.0,
            Style {
                font: 1,
                ..Style::default()
            },
            color,
            false,
        );
    }

    fn activity_row(&mut self, icon: &str, title: &str, width: f32, color: Color, wrap: bool) {
        let scale = 0.85;
        let y = self.y;
        let pad = 0.2;
        let x = if width >= 4.0 { 2.0 } else { 0.0 };
        let capacity = ((width - x - pad) / scale).floor().max(1.0) as usize;
        let background = self.laid.items.len();
        self.y += 0.1;
        if x > 0.0 {
            self.text(
                icon.into(),
                [pad, self.y],
                scale,
                Style::default(),
                color,
                false,
            );
        }
        let mut widest = 0;
        let mut line = |row: String, raw: &str, first| {
            widest = widest.max(row.width());
            self.search_prose(raw, &row, [x, self.y], scale, false, first);
            self.text(row, [x, self.y], scale, Style::default(), color, false);
            self.y += scale;
        };
        if wrap {
            wrap_prose(title, capacity, |row, raw, _, first| line(row, raw, first));
        } else {
            line(elide(title, capacity), title, true);
        }
        self.y += 0.1;
        let bounds = [
            0.0,
            y,
            (x + widest as f32 * scale + pad).min(width),
            self.y - y,
        ];
        if self.mode != Mode::Index {
            self.bubble(background, bounds, self.theme.code_paper);
            self.laid.hits.push(Hit {
                bounds,
                action: Action::Toggle,
            });
        }
    }

    fn disclosure(&mut self, title: &str, width: f32, tone: Tone, open: bool, paper: Color) {
        let color = self.color(tone);
        if open {
            self.bubble(self.laid.items.len(), [0.0, self.y, width, 1.2], paper);
            self.label_text(title, [0.0, self.y], width as usize, color);
            self.y += 1.25;
            return;
        }
        let scale = DISCLOSURE_ICON_SCALE.min(width);
        self.bubble(
            self.laid.items.len(),
            [0.0, self.y, width, DISCLOSURE_HEIGHT],
            paper,
        );
        self.text(
            "▸".into(),
            [0.0, self.y + (DISCLOSURE_HEIGHT - scale) / 2.0],
            scale,
            Style::default(),
            color,
            false,
        );
        let title_x = if width >= 4.0 { scale + 0.5 } else { scale };
        let title_width = (width - title_x) as usize;
        if title_width > 0 {
            self.label_text(
                title,
                [title_x, self.y + (DISCLOSURE_HEIGHT - 1.0) / 2.0],
                title_width,
                color,
            );
        } else if let Some(search) = &mut self.laid.search {
            search.separate('\n');
            search.push(&clean(title), "", [0.0, self.y], 1.0, false);
        }
        self.laid.hits.push(Hit {
            bounds: [0.0, self.y, scale, DISCLOSURE_HEIGHT],
            action: Action::Toggle,
        });
        self.y += DISCLOSURE_HEIGHT;
    }

    fn collapsed(&mut self, title: Option<&str>, text: &str, width: f32, tone: Tone, paper: Color) {
        let preview = text.lines().map(str::trim).find(|line| !line.is_empty());
        if let Some(preview) = preview {
            let preview = elide(preview, width as usize);
            if let Some(title) = title {
                self.disclosure(&format!("{title} · {preview}"), width, tone, false, paper);
            } else {
                self.disclosure(&preview, width, tone, false, paper);
            }
        } else {
            self.disclosure(title.unwrap_or("Message"), width, tone, false, paper);
        }
    }

    fn question(&mut self, widget: &QuestionWidget, w: f32) {
        self.label(&widget.title, w);
        self.lines(&widget.prompt, 0.0, w, self.theme.ink);
        self.y += 0.35;
        match &widget.input {
            QuestionInput::Choices {
                items,
                selected,
                checked,
            } => {
                let inset = if w >= 5.0 { 4.0 } else { 0.0 };
                for (i, choice) in items.iter().enumerate() {
                    let top = self.y;
                    let active = i == *selected;
                    let start = self.laid.items.len();
                    self.y += 0.15;
                    if inset > 0.0 {
                        let mark = match checked {
                            Some(flags) if flags[i] => "[✓]",
                            Some(_) => "[ ]",
                            None if active => " ●",
                            None => " ○",
                        };
                        self.text(
                            mark.into(),
                            [0.5, self.y],
                            1.0,
                            Style::default(),
                            self.theme.accent,
                            false,
                        );
                    }
                    self.lines(choice, inset, w - inset, self.theme.ink);
                    self.y += 0.15;
                    let bounds = [0.0, top, w, self.y - top];
                    if active {
                        self.laid.focus = Some(bounds);
                        self.bubble(start, bounds, self.theme.user_paper);
                    }
                    self.laid.hits.push(Hit {
                        bounds,
                        action: Action::Choice(i),
                    });
                }
            }
            QuestionInput::Text { rows, caret } => {
                let inset = f32::from(w >= 3.0);
                self.bubble(
                    self.laid.items.len(),
                    [0.0, self.y, w, rows.len() as f32 + 0.5],
                    self.theme.user_paper,
                );
                self.y += 0.25;
                let y = self.y + caret[1] as f32;
                for line in rows {
                    let (text, color) = if rows.len() == 1 && line.is_empty() {
                        (
                            elide("Type your answer", (w - 2.0 * inset) as usize),
                            self.theme.muted,
                        )
                    } else {
                        (line.clone(), self.theme.ink)
                    };
                    self.text(text, [inset, self.y], 1.0, Style::default(), color, false);
                    self.y += 1.0;
                }
                let x = (inset + caret[0] as f32 - 0.07).clamp(0.0, w - 0.14);
                self.rect([x, y + 0.1, 0.14, 0.8], self.theme.accent);
                self.laid.focus = Some([0.0, y, w, 1.0]);
                self.y += 0.25;
            }
        }
    }

    fn lines(&mut self, text: &str, x: f32, width: f32, color: Color) {
        let width = width.floor().max(1.0) as usize;
        wrap_prose(text, width, |row, source, _, first| {
            self.search_prose(source, &row, [x, self.y], 1.0, false, first);
            if !row.is_empty() {
                self.text(row, [x, self.y], 1.0, Style::default(), color, false);
            }
            self.y += 1.0;
        });
    }

    fn search_prose(
        &mut self,
        source: &str,
        shown: &str,
        at: [f32; 2],
        scale: f32,
        right: bool,
        first: bool,
    ) {
        if let Some(search) = &mut self.laid.search {
            if first {
                search.separate('\n');
            }
            search.push(&clean(source), shown, at, scale, right);
        }
    }

    fn search_wrapped(&mut self, text: &str, width: usize, [x, mut y]: [f32; 2], right: bool) {
        if let Some(search) = &mut self.laid.search {
            wrap(text, width, |row, source, _, first| {
                if first {
                    search.separate('\n');
                }
                search.push(&clean(source), &row, [x, y], 1.0, right);
                y += 1.0;
            });
        }
    }

    fn code(&mut self, code: String, language: Option<&str>, x: f32, width: f32) {
        let top = self.y;
        let source = code.strip_suffix('\n').unwrap_or(&code);
        let capacity = (width as usize).saturating_sub(2).max(1);
        let text_x = x + f32::from(width >= 3.0);
        self.search_wrapped(source, capacity, [text_x, top + 0.3], false);
        if self.mode == Mode::Index {
            return;
        }

        if self.mode == Mode::Draw
            && language.is_none_or(|lang| {
                matches!(
                    lang.to_ascii_lowercase().as_str(),
                    "ascii" | "text" | "plaintext"
                )
            })
        {
            if let Some((height, commands)) =
                crate::ascii::chart(source, [x, top], width, self.theme)
            {
                self.laid.items.extend(commands.into_iter().map(Item::Draw));
                self.y += height;
                self.laid.code.push(code);
                return;
            }
        }

        if self.mode == Mode::Draw
            && language.is_some_and(|lang| lang.eq_ignore_ascii_case("ascii"))
        {
            if let Some((height, commands)) =
                crate::ascii::render(source, [x, top], width, self.theme)
            {
                self.laid.items.extend(commands.into_iter().map(Item::Draw));
                self.y += height;
                self.laid.code.push(code);
                return;
            }
        }

        // The highlight pass keeps the searchable code rows and their exact
        // offsets. Normal layout replaces them once a preview is available.
        if let Some(kind) = language.and_then(Diagram::language).filter(|kind| {
            self.mode == Mode::Draw && !source.trim().is_empty() && code.len() <= kind.limit()
        }) {
            let palette = if self.theme.paper == Theme::DARK.paper {
                "dark"
            } else {
                "light"
            };
            let (lang, alt) = match kind {
                Diagram::InlineMath => unreachable!(),
                Diagram::Math => ("math", "Display equation"),
                Diagram::Mermaid => ("mermaid", "Mermaid diagram"),
                Diagram::Vplot => ("vplot", "vplot illustration"),
            };
            let path = format!("\0{lang}:{palette}:{code}");
            if let Some([pixels, rows]) = (self.image)(&path) {
                if kind == Diagram::Math {
                    // Math is rasterized at 48 px/em. Display at 1.1 terminal rows/em.
                    let [cw, ch] = self.geometry.cell.map(|v| f32::from(v.max(1)));
                    let ratio = (ch * 1.1 / 48.).min(width * cw / pixels.max(1) as f32);
                    let w = pixels as f32 * ratio / cw;
                    let h = rows as f32 * ratio / ch;
                    self.laid.items.push(Item::Image {
                        bounds: [x + (width - w) / 2., self.y, w, h],
                        path: path.clone(),
                        alt: alt.into(),
                        resolved: true,
                        ordinal: self.laid.image_sizes.len(),
                    });
                    self.laid.image_sizes.push((path, Some([pixels, rows])));
                    self.y += h;
                    self.laid.code.push(code);
                    return;
                }
                self.inlines(
                    vec![Inline::Image {
                        path,
                        alt: alt.into(),
                        link: false,
                    }],
                    x,
                    width,
                    1.0,
                    0,
                );
                self.laid.code.push(code);
                return;
            }
            // The background rectangle spans the full source block. Queue a
            // render only when that rectangle reaches the visible sheet.
            self.laid
                .pending_diagrams
                .push((self.laid.items.len(), self.laid.image_sizes.len()));
            self.laid.image_sizes.push((path, None));
        }

        let spans = language.and_then(|language| highlight::code(language, &code, self.theme));
        let spans = spans.as_deref().unwrap_or_default();
        let mut rows = Vec::new();
        wrap(source, capacity, |row, raw, start, _| {
            rows.push((row, raw, start))
        });
        let height = rows.len() as f32 + 0.65;
        self.rect([x, top, width, height], self.theme.code_paper);
        self.y += 0.3;
        for (row, raw, start) in rows {
            self.code_row(row, raw, start, text_x, spans);
            self.y += 1.0;
        }
        self.y = top + height;
        self.laid.code.push(code);
    }

    fn code_row(
        &mut self,
        row: String,
        raw: &str,
        offset: usize,
        x: f32,
        spans: &[highlight::Span],
    ) {
        let first = spans.partition_point(|span| span.bytes.end <= offset);
        let mut spans = spans[first..].iter().peekable();
        if spans
            .peek()
            .is_none_or(|span| span.bytes.start >= offset + raw.len())
        {
            self.text(
                row,
                [x, self.y],
                1.0,
                Style::default(),
                self.theme.ink,
                false,
            );
            return;
        }

        let mut start = 0;
        let mut color = self.theme.ink;
        for ((raw_at, _), (at, ch)) in raw.char_indices().zip(row.char_indices()) {
            let raw_at = offset + raw_at;
            while spans.peek().is_some_and(|span| span.bytes.end <= raw_at) {
                spans.next();
            }
            let next_color = spans
                .peek()
                .filter(|span| span.bytes.contains(&raw_at))
                .map_or(self.theme.ink, |span| span.color);
            if color != next_color && ch.width() != Some(0) {
                if at > start {
                    self.text(
                        row[start..at].to_owned(),
                        [x + row[..start].width() as f32, self.y],
                        1.0,
                        Style::default(),
                        color,
                        false,
                    );
                }
                start = at;
                color = next_color;
            }
        }
        self.text(
            row[start..].to_owned(),
            [x + row[..start].width() as f32, self.y],
            1.0,
            Style::default(),
            color,
            false,
        );
    }

    fn nodes(&mut self, nodes: Vec<Node>, x: f32, width: f32) {
        for (index, node) in nodes.into_iter().enumerate() {
            if index > 0 {
                self.y += 0.35;
            }
            match node {
                Node::Paragraph(inlines) => {
                    if self.mode == Mode::Draw
                        && inlines
                            .iter()
                            .any(|i| matches!(i, Inline::Text(text,_) if text.contains('█')))
                        && inlines.iter().all(|i| {
                            matches!(i, Inline::Break)
                                || matches!(i, Inline::Text(_,style) if *style==Style::default())
                        })
                    {
                        let source = markdown::plain(inlines.clone());
                        if let Some((height, commands)) =
                            crate::ascii::chart(&source, [x, self.y], width, self.theme)
                        {
                            self.laid.items.extend(commands.into_iter().map(Item::Draw));
                            self.y += height;
                            continue;
                        }
                    }
                    self.inlines(inlines, x, width, 1.0, 0)
                }
                Node::Heading(level, text) => {
                    self.laid.heading_rows.push(self.y);
                    let scale = [1.8, 1.55, 1.35, 1.22, 1.12, 1.0][usize::from(level - 1)];
                    self.inlines(text, x, width, scale, 1);
                }
                Node::Code { language, text } => self.code(text, language.as_deref(), x, width),
                Node::Quote(quoted) => {
                    let y = self.y;
                    let indent = (width - 1.0).clamp(0.0, 2.0);
                    self.nodes(quoted, x + indent, width - indent);
                    self.rect([x, y, 0.15, self.y - y], self.theme.rule);
                }
                Node::List(start, items) => {
                    for (index, item) in items.into_iter().enumerate() {
                        if index > 0 {
                            self.y += 0.35;
                        }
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
        // A column needs room for at least one character and its padding.
        let stacked = width < 2.0 * columns as f32;
        let tracks = if stacked { 1 } else { columns };
        let col = width / tracks as f32;
        let inset = ((col - 1.0) / 2.0).clamp(0.0, 0.5);
        let capacity = (col - 2.0 * inset).floor().max(1.0) as usize;
        let top = self.y;
        let rule = self.rule_height();
        self.rect([x, self.y, width, rule], self.theme.rule);
        for (row_index, row) in rows.into_iter().enumerate() {
            self.y += 0.2;
            let row_top = self.y;
            let mut bottom = row_top + 1.0;
            let font = u8::from(row_index == 0);
            for (i, cell) in row.into_iter().enumerate() {
                let left = x + inset + if stacked { 0.0 } else { i as f32 * col };
                if !stacked {
                    self.y = row_top;
                }
                if stacked
                    || cell
                        .iter()
                        .any(|inline| matches!(inline, Inline::Link(_) | Inline::Math(..)))
                {
                    self.inlines(cell, left, capacity as f32, 1.0, font);
                } else {
                    let value = markdown::plain(cell);
                    wrap_prose(&value, capacity, |row, source, _, first| {
                        let at = [left, self.y];
                        self.search_prose(source, &row, at, 1.0, false, first);
                        self.text(
                            row,
                            at,
                            1.0,
                            Style {
                                font,
                                ..Style::default()
                            },
                            self.theme.ink,
                            false,
                        );
                        self.y += 1.0;
                    });
                }
                bottom = bottom.max(self.y);
            }
            self.y = bottom + 0.18;
            self.rect([x, self.y, width, rule], self.theme.rule);
        }
        let stroke = 1.0 / f32::from(self.geometry.cell[0].max(1));
        for i in 0..=tracks {
            let edge = (i as f32 * col - stroke / 2.0).clamp(0.0, width - stroke);
            self.rect(
                [x + edge, top, stroke, self.y + rule - top],
                self.theme.rule,
            );
        }
        self.y += 0.2;
    }

    fn inline_equation(&mut self, tex: &str, scale: f32, limit: usize) -> Equation {
        let palette = if self.theme.paper == Theme::DARK.paper {
            "dark"
        } else {
            "light"
        };
        let path = format!("\0inline:{palette}:{tex}");
        let pixels = (self.image)(&path);
        let size = pixels.map(|[w, h]| {
            let [cw, ch] = self.geometry.cell.map(|v| f32::from(v.max(1)));
            let ratio = (0.86 * scale * ch / 48.).min(limit as f32 * scale * cw / w.max(1) as f32);
            [w as f32 * ratio / cw, h as f32 * ratio / ch]
        });
        let ordinal = self.laid.image_sizes.len();
        self.laid.image_sizes.push((path, pixels));
        Equation { ordinal, size }
    }

    fn inlines(&mut self, inlines: Vec<Inline>, x: f32, width: f32, scale: f32, font: u8) {
        let scale = scale.min(width.max(1.0));
        let limit = (width / scale).floor().max(1.0) as usize;
        let mut text = String::new();
        let mut runs: Vec<InlineRun> = Vec::new();
        if let Some(search) = &mut self.laid.search {
            search.separate('\n');
        }
        let mut after_image = false;
        for inline in inlines {
            if after_image && !matches!(&inline, Inline::Link(_)) {
                self.y += 0.15;
                after_image = false;
            }
            let is_math = matches!(inline, Inline::Math(..));
            match inline {
                Inline::Link(destination) => self.laid.links.push(destination),
                Inline::Text(part, mut style) | Inline::Math(part, mut style) => {
                    if part.is_empty() {
                        continue;
                    }
                    let equation = is_math.then(|| self.inline_equation(&part, scale, limit));
                    style.font |= font;
                    let link = style.link.then(|| self.laid.links.len() - 1);
                    text.push_str(&clean(&part));
                    if let Some(last) = runs.last_mut().filter(|last| {
                        equation.is_none()
                            && last.equation.is_none()
                            && last.style == style
                            && last.link == link
                    }) {
                        last.end = text.len();
                    } else {
                        runs.push(InlineRun {
                            equation,
                            end: text.len(),
                            style,
                            link,
                        });
                    }
                }
                Inline::Break => {
                    if text.is_empty() {
                        self.y += scale;
                    } else {
                        self.inline_text(&text, &runs, x, scale, limit);
                        text.clear();
                        runs.clear();
                    }
                    if let Some(search) = &mut self.laid.search {
                        search.separate('\n');
                    }
                }
                Inline::Image { path, alt, link } => {
                    self.inline_text(&text, &runs, x, scale, limit);
                    text.clear();
                    runs.clear();
                    let alt = if alt.is_empty() { path.clone() } else { alt };
                    let path = self
                        .image_artifacts
                        .iter()
                        .find(|(source, _)| source == &path)
                        .map(|(_, destination)| destination.clone())
                        .unwrap_or(path);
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
                    let shown = elide(&alt, limit);
                    if let Some(search) = &mut self.laid.search {
                        search.separate('\n');
                        search.push(&clean(&alt), &shown, [x, self.y], 1.0, false);
                        search.separate('\n');
                    }
                    if link {
                        self.link_hit(self.laid.links.len() - 1, [x, self.y, w, h]);
                    }
                    self.laid.items.push(Item::Image {
                        bounds: [x, self.y, w, h],
                        path,
                        alt: shown,
                        resolved: size.is_some(),
                        ordinal: self.laid.image_sizes.len() - 1,
                    });
                    self.y += h;
                    after_image = true;
                }
            }
        }
        self.inline_text(&text, &runs, x, scale, limit);
    }

    fn inline_text(&mut self, text: &str, runs: &[InlineRun], x: f32, scale: f32, limit: usize) {
        if text.is_empty() {
            return;
        }
        let mut offset = 0;
        let mut first = 0;
        while offset < text.len() {
            // A resolved equation consumes its full TeX range in one step.
            // Pending and failed equations wrap as ordinary source text.
            let mut cursor = first;
            let (len, wrapped) = prose_break(&text[offset..], limit, |at| {
                let pos = offset + at;
                while pos >= runs[cursor].end {
                    cursor += 1;
                }
                let run = &runs[cursor];
                let [w, _] = run.equation.as_ref()?.size?;
                Some((run.end - pos, w / scale))
            });
            let end = offset + len;
            let last = first + runs[first..].partition_point(|r| r.end < end);
            let line = &runs[first..=last];
            let height = line
                .iter()
                .filter_map(|r| Some(r.equation.as_ref()?.size?[1]))
                .fold(scale, f32::max);
            let top = self.y;
            self.y += (height - scale) / 2.;
            let mut left = x;
            let visible = if wrapped {
                offset + text[offset..end].trim_end().len()
            } else {
                end
            };
            let has_image = line
                .iter()
                .any(|r| r.equation.as_ref().is_some_and(|eq| eq.size.is_some()));
            if !has_image {
                let shown = &text[offset..visible];
                let shown = if limit == 1 && shown.width() > 1 {
                    "…"
                } else {
                    shown
                };
                self.search_prose(
                    &text[offset..end],
                    shown,
                    [left, self.y],
                    scale,
                    false,
                    false,
                );
            }
            for run in line {
                let stop = run.end.min(end);
                let raw = &text[offset..stop];
                if let Some(eq) = &run.equation {
                    if let Some([w, h]) = eq.size {
                        let bounds = [left, top + (height - h) / 2., w, h];
                        if let Some(search) = &mut self.laid.search {
                            search.equation(raw, bounds);
                        }
                        if let Some(link) = run.link {
                            self.link_hit(link, bounds);
                        }
                        self.laid.items.push(Item::Image {
                            bounds,
                            path: self.laid.image_sizes[eq.ordinal].0.clone(),
                            alt: elide(raw, (w / scale).floor().max(1.) as usize),
                            resolved: true,
                            ordinal: eq.ordinal,
                        });
                        left += w;
                        offset = stop;
                        continue;
                    }
                    if offset < visible {
                        self.laid
                            .pending_diagrams
                            .push((self.laid.items.len(), eq.ordinal));
                    }
                }
                let shown = &text[offset..visible.min(stop).max(offset)];
                let shown = if limit == 1 && shown.width() > 1 {
                    "…"
                } else {
                    shown
                };
                if has_image {
                    self.search_prose(raw, shown, [left, self.y], scale, false, false);
                }
                // Veter shapes each run in fractional pixels, but the next
                // style starts at a cell boundary. Distribute that difference
                // over real word spaces instead of leaving it at the join.
                if stop < visible && run.equation.is_none() && !run.style.chip {
                    let mut word_x = left;
                    let mut words = shown.split_inclusive(char::is_whitespace).peekable();
                    while let Some(word) = words.next() {
                        // Keep punctuation flush with the preceding word.
                        let right = words.peek().is_none()
                            && text[stop..visible]
                                .starts_with(|ch: char| ch.is_ascii_punctuation());
                        self.inline_run(word, word_x, scale, run, right);
                        word_x += word.width() as f32 * scale;
                    }
                } else {
                    self.inline_run(shown, left, scale, run, false);
                }
                left += shown.width() as f32 * scale;
                offset = stop;
            }
            first = last + usize::from(runs[last].end == end);
            self.y = top + height;
        }
    }

    fn link_hit(&mut self, index: usize, bounds: Rect) {
        if self.mode != Mode::Index && bounds[2] > 0.0 {
            self.laid
                .link_hits
                .push((self.laid.items.len(), self.laid.hits.len()));
            self.laid.hits.push(Hit {
                bounds,
                action: Action::Link(index),
            });
        }
    }

    fn inline_run(&mut self, text: &str, x: f32, scale: f32, run: &InlineRun, right: bool) {
        if text.is_empty() {
            return;
        }
        let style = run.style;
        let at = [x, self.y];
        if style.chip {
            self.rect(
                [at[0], at[1], text.width() as f32 * scale, scale],
                self.theme.code_paper,
            );
        }
        let color = if style.accent {
            self.theme.accent
        } else {
            self.theme.ink
        };
        if let Some(index) = run.link {
            self.link_hit(index, [x, self.y, text.width() as f32 * scale, scale]);
        }
        let anchor = if right {
            [x + text.width() as f32 * scale, self.y]
        } else {
            at
        };
        self.text(text.to_owned(), anchor, scale, style, color, right);
    }
}

pub fn clean(text: &str) -> String {
    text.chars().map(display_char).collect()
}

fn display_char(ch: char) -> char {
    match ch {
        '\t' => ' ',
        ch if ch.is_control() => '�',
        other => other,
    }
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
    let mut rows = Vec::new();
    wrap(text, width, |row, _, _, _| rows.push(row));
    rows
}

fn wrap_prose<'a>(text: &'a str, width: usize, mut emit: impl FnMut(String, &'a str, usize, bool)) {
    let width = width.max(1);
    let mut line_start = 0;
    for source in text.split('\n') {
        let mut line = source.strip_suffix('\r').unwrap_or(source);
        let mut offset = 0;
        loop {
            let (end, wrapped) = prose_break(line, width, |_| None);
            let (raw, remaining) = line.split_at(end);
            // Keep the separator in the searchable source across a visual wrap.
            let shown = if wrapped {
                raw.trim_end_matches(char::is_whitespace)
            } else {
                raw
            };
            let row = shown
                .chars()
                .map(display_char)
                .map(|ch| {
                    if ch.width().unwrap_or(0) > width {
                        '…'
                    } else {
                        ch
                    }
                })
                .collect();
            emit(row, raw, line_start + offset, offset == 0);
            if remaining.is_empty() {
                break;
            }
            offset += end;
            line = remaining;
        }
        line_start += source.len() + 1;
    }
}

fn prose_break(
    line: &str,
    width: usize,
    mut object: impl FnMut(usize) -> Option<(usize, f32)>,
) -> (usize, bool) {
    let mut used = 0.;
    let mut boundary = None;
    let mut offset = 0;
    while offset < line.len() {
        let (bytes, size) = object(offset).unwrap_or_else(|| {
            let raw = line[offset..].chars().next().unwrap();
            let ch = display_char(raw);
            if ch.is_whitespace() {
                boundary = Some(offset + raw.len_utf8());
            }
            let size = ch.width().unwrap_or(0);
            (raw.len_utf8(), if size > width { 1. } else { size as f32 })
        });
        if used + size > width as f32 && offset > 0 {
            let end = boundary.map_or(offset, |end| {
                line.len() - line[end..].trim_start_matches(char::is_whitespace).len()
            });
            return (end, true);
        }
        used += size;
        offset += bytes;
    }
    (line.len(), false)
}

fn wrap<'a>(text: &'a str, width: usize, mut emit: impl FnMut(String, &'a str, usize, bool)) {
    let width = width.max(1);
    let mut line_start = 0;
    for source in text.split('\n') {
        let mut row = String::new();
        let mut used = 0;
        let line = source.strip_suffix('\r').unwrap_or(source);
        let mut start = 0;
        for (offset, ch) in line.char_indices() {
            let ch = display_char(ch);
            let size = ch.width().unwrap_or(0);
            if used + size > width && !row.is_empty() {
                emit(
                    std::mem::take(&mut row),
                    &line[start..offset],
                    line_start + start,
                    start == 0,
                );
                start = offset;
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
        emit(row, &line[start..], line_start + start, start == 0);
        line_start += source.len() + 1;
    }
}
