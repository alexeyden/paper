use crate::{composer::Composer, input::Key};
use paper_blocks::Transcript;
use paper_core::ids::TurnId;
use paper_ui::{layout, paint, sheet::Content, theme::Theme, wire::Draw};
use std::collections::BTreeMap;
use tokio::{sync::watch, task::JoinHandle};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Target {
    pub sequence: u64,
    pub through: u64,
    pub heading: Option<usize>,
}

pub(crate) struct Passage {
    target: Target,
    revision: u64,
    turn: Option<TurnId>,
    request: bool,
    title: String,
    title_heading: Option<usize>,
    headings: Vec<(u8, String)>,
}

struct Entry {
    target: Target,
    label: String,
    depth: usize,
    request: bool,
}

pub(crate) struct IndexJob {
    pub task: JoinHandle<anyhow::Result<Vec<Passage>>>,
    pub progress: watch::Receiver<u8>,
}

pub(crate) struct Toc {
    field: Composer,
    document: bool,
    passages: BTreeMap<u64, Passage>,
    observed: Option<(u64, u64)>,
    entries: Vec<Entry>,
    selected: usize,
    top: usize,
    visible: usize,
    left: u16,
    height: f32,
    first_row: u16,
    background_row: usize,
    background_top: usize,
    background_scroll_limit: usize,
    job: Option<IndexJob>,
    failed: bool,
}

impl Toc {
    pub(crate) fn new(job: Option<IndexJob>) -> Self {
        Self {
            field: Composer::default(),
            document: false,
            passages: BTreeMap::new(),
            observed: None,
            entries: Vec::new(),
            selected: 0,
            top: 0,
            visible: 0,
            left: 0,
            height: 0.0,
            first_row: 2,
            background_row: 0,
            background_top: 0,
            background_scroll_limit: 0,
            job,
            failed: false,
        }
    }

    pub(crate) fn document(content: &Content, current: usize) -> Self {
        let mut toc = Self::new(None);
        toc.document = true;
        toc.update_document(content);
        toc.selected = current.min(toc.entries.len().saturating_sub(1));
        toc
    }

    pub(crate) fn update_document(&mut self, content: &Content) {
        let outline = content.response_outline().expect("Markdown draft");
        self.passages.insert(
            0,
            Passage {
                target: Target {
                    sequence: 0,
                    through: 0,
                    heading: None,
                },
                revision: 0,
                turn: None,
                request: false,
                title: String::new(),
                title_heading: None,
                headings: outline.headings,
            },
        );
        self.filter();
    }

    pub(crate) fn collect(passages: &mut BTreeMap<u64, Passage>, transcript: &Transcript) {
        let blocks = transcript.blocks();
        for (index, block) in blocks.iter().enumerate() {
            if !matches!(block.content, Content::Markdown(_) | Content::User(_)) {
                continue;
            }
            let sequence = block.id.sequence;
            let through = blocks.get(index + 1).map_or(transcript.sequence, |next| {
                next.id.sequence.saturating_sub(1)
            });
            if let Some(passage) = passages.get_mut(&sequence) {
                passage.target.through = through;
                if passage.revision == block.revision {
                    continue;
                }
            }
            let request = matches!(block.content, Content::User(_));
            let (title, title_heading, headings) = if let Content::User(text) = &block.content {
                let title = text
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("Request");
                (format!("You: {title}"), None, Vec::new())
            } else {
                let outline = block.content.response_outline().expect("Markdown response");
                let title = if outline.title.is_empty() {
                    "Response".into()
                } else {
                    outline.title
                };
                (title, outline.title_heading, outline.headings)
            };
            passages.insert(
                sequence,
                Passage {
                    target: Target {
                        sequence,
                        through,
                        heading: None,
                    },
                    revision: block.revision,
                    turn: transcript.block_turn(index).cloned(),
                    request,
                    title: layout::elide(&title, 160),
                    title_heading,
                    headings,
                },
            );
        }
    }

    pub(crate) fn next_response_after(&self, sequence: u64) -> Option<u64> {
        self.passages
            .range(sequence.saturating_add(1)..)
            .find(|(_, passage)| !passage.request)
            .map(|(&sequence, _)| sequence)
    }

    pub(crate) fn covers(&self, before: u64) -> bool {
        !self.failed && self.observed.is_some_and(|(_, seen)| seen >= before)
    }

    pub(crate) fn update(&mut self, transcript: &Transcript) {
        let observed = (transcript.before, transcript.sequence);
        if self.observed != Some(observed) {
            Self::collect(&mut self.passages, transcript);
            self.observed = Some(observed);
            self.filter();
        }
    }

    pub(crate) async fn complete(&mut self) {
        if let Some(job) = &mut self.job {
            let result = tokio::select! {
                result = &mut job.task => result,
                changed = job.progress.changed() => {
                    if changed.is_ok() {
                        return;
                    }
                    (&mut job.task).await
                }
            };
            self.job = None;
            if let Ok(Ok(passages)) = result {
                for passage in passages {
                    self.passages
                        .entry(passage.target.sequence)
                        .or_insert(passage);
                }
                self.filter();
            } else {
                self.failed = true;
            }
        } else {
            std::future::pending().await
        }
    }

    fn filter(&mut self) {
        let previous = self
            .entries
            .get(self.selected)
            .map(|entry| (entry.target.sequence, entry.target.heading));
        let query = self.field.draft.trim().to_lowercase();
        let matches = |label: &str| label.to_lowercase().contains(&query);
        self.entries.clear();
        let mut passages = self.passages.values().peekable();
        while let Some(first) = passages.next() {
            let mut headings = Vec::new();
            let mut title_matches = !self.document && matches(&first.title);
            let mut passage = first;
            loop {
                headings.extend(
                    passage
                        .headings
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| {
                            passage.target.sequence != first.target.sequence
                                || Some(*index) != first.title_heading
                        })
                        .map(|(index, (level, label))| Entry {
                            target: Target {
                                heading: Some(index),
                                ..passage.target
                            },
                            depth: if self.document {
                                2 * usize::from(level.saturating_sub(1))
                            } else {
                                usize::from(*level)
                            },
                            request: false,
                            label: if label.is_empty() {
                                "Heading".into()
                            } else {
                                label.clone()
                            },
                        }),
                );
                if first.request
                    || first.turn.is_none()
                    || passages
                        .peek()
                        .is_none_or(|next| next.request || next.turn != first.turn)
                {
                    break;
                }
                passage = passages.next().expect("next response passage");
                title_matches |= matches(&passage.title);
            }
            if !title_matches {
                headings.retain(|heading| matches(&heading.label));
            }
            if !self.document && (title_matches || !headings.is_empty()) {
                self.entries.push(Entry {
                    target: Target {
                        heading: first.title_heading,
                        ..first.target
                    },
                    label: first.title.clone(),
                    depth: 0,
                    request: first.request,
                });
            }
            self.entries.extend(headings);
        }
        self.selected = previous
            .and_then(|(sequence, heading)| {
                self.entries.iter().position(|entry| {
                    entry.target.sequence == sequence && entry.target.heading == heading
                })
            })
            .unwrap_or(0);
        self.reveal();
    }

    pub(crate) fn width(columns: u16) -> u16 {
        (columns / 3).clamp(16, 42).min(columns / 2)
    }

    pub(crate) fn contains(&self, col: u16, row: u16) -> bool {
        col >= self.left && f32::from(row) < self.height
    }

    pub(crate) fn key(&mut self, key: Key) -> Option<Target> {
        let limit = self.entries.len().saturating_sub(1);
        let page = self.visible.max(1);
        match key {
            Key::Up | Key::Ctrl('p') => self.selected = self.selected.saturating_sub(1),
            Key::Down | Key::Ctrl('n') => self.selected = (self.selected + 1).min(limit),
            Key::PageUp => self.selected = self.selected.saturating_sub(page),
            Key::PageDown => self.selected = (self.selected + page).min(limit),
            Key::Wheel(lines, _, row)
                if self.background_row != 0 && usize::from(row) >= self.background_row =>
            {
                self.background_top = self
                    .background_top
                    .saturating_add_signed(lines as isize)
                    .min(self.background_scroll_limit);
                return None;
            }
            Key::Wheel(lines, _, _) => {
                self.selected = self
                    .selected
                    .saturating_add_signed(lines as isize)
                    .min(limit)
            }
            Key::Enter => return self.entries.get(self.selected).map(|entry| entry.target),
            Key::Click(col, row)
                if col >= self.left
                    && row >= self.first_row
                    && usize::from(row - self.first_row) < self.visible =>
            {
                let index = self.top + usize::from(row - self.first_row);
                if let Some(entry) = self.entries.get(index) {
                    self.selected = index;
                    return Some(entry.target);
                }
            }
            Key::Paste(value) => {
                self.field
                    .edit(Key::Paste(value.replace(['\n', '\r'], " ")));
                self.filter();
            }
            key => {
                let previous = self.field.draft.clone();
                self.field.edit(key);
                if previous != self.field.draft {
                    self.filter();
                }
            }
        }
        self.reveal();
        None
    }

    fn reveal(&mut self) {
        let visible = self.visible.max(1);
        self.top = self
            .top
            .clamp(self.selected.saturating_sub(visible - 1), self.selected);
        self.top = self.top.min(self.entries.len().saturating_sub(visible));
    }

    pub(crate) fn draw(
        &mut self,
        columns: u16,
        width: u16,
        height: f32,
        theme: Theme,
        budget: usize,
        focused: bool,
        background: &[String],
    ) -> Vec<Draw> {
        self.left = columns - width;
        self.height = height;
        let panel_rows = height.floor() as usize;
        let background_rows = background
            .len()
            .min(panel_rows.saturating_sub(5) / 2)
            .min(budget.saturating_sub(8));
        let footer_rows = if background_rows > 0 {
            background_rows + 1
        } else {
            0
        };
        self.background_row = if footer_rows > 0 {
            panel_rows - footer_rows
        } else {
            0
        };
        self.background_scroll_limit = background.len().saturating_sub(background_rows);
        self.background_top = self.background_top.min(self.background_scroll_limit);
        let rows = panel_rows.saturating_sub(2 + footer_rows);
        let capacity = budget.saturating_sub(5 + footer_rows);
        self.visible = rows.min(capacity);
        if self.entries.len() > self.visible {
            self.visible = rows.min(capacity.saturating_sub(1));
        }
        self.reveal();
        if width == 0 || height < 1.0 {
            return Vec::new();
        }
        let left = f32::from(self.left);
        let x = left + 1.0;
        let space = usize::from(width.saturating_sub(2)).max(1);
        let mut draws = vec![
            Draw::Rect {
                bounds: [left, 0.0, f32::from(width), height],
                color: theme.paper,
            },
            Draw::Rect {
                bounds: [left, 0.0, 0.12, height],
                color: theme.rule,
            },
            paint::text(
                [x, 0.0],
                layout::elide(
                    if self.document {
                        "Document outline · Esc to return"
                    } else {
                        "Overview"
                    },
                    space,
                ),
                theme.ink,
                false,
            ),
        ];
        if height < 2.0 {
            return draws;
        }
        let (lines, caret) = self.field.rows(space);
        let search = if self.field.draft.is_empty() {
            layout::elide("Search contents", space)
        } else {
            lines[caret[1]].clone()
        };
        draws.push(paint::text([x, 1.0], search, theme.muted, false));
        if focused {
            draws.push(Draw::Rect {
                bounds: [
                    x + caret[0].min(space.saturating_sub(1)) as f32,
                    1.12,
                    0.1,
                    0.76,
                ],
                color: theme.accent,
            });
        }
        self.first_row = 2;
        if self.visible > 0 && (self.entries.is_empty() || self.failed || self.job.is_some()) {
            let message = if let Some(job) = &self.job {
                format!("Indexing history {}%", *job.progress.borrow())
            } else if self.failed {
                "Earlier history unavailable".into()
            } else if self.field.draft.trim().is_empty() {
                if self.document {
                    "No headings yet"
                } else {
                    "No responses yet"
                }
                .into()
            } else {
                "No matches".into()
            };
            draws.push(paint::text(
                [x, 2.0],
                layout::elide(&message, space),
                theme.muted,
                false,
            ));
            self.first_row = 3;
            self.visible -= 1;
            self.reveal();
        }
        let first = f32::from(self.first_row);
        for (row, entry) in self
            .entries
            .iter()
            .skip(self.top)
            .take(self.visible)
            .enumerate()
        {
            let selected = self.top + row == self.selected;
            let depth = entry.depth.min(space.saturating_sub(2));
            let marker = if selected { "›" } else { " " };
            let label = format!("{marker} {}{}", " ".repeat(depth), entry.label);
            draws.push(paint::text(
                [x, first + row as f32],
                layout::elide(&label, space),
                if selected || entry.request {
                    theme.accent
                } else {
                    theme.ink
                },
                false,
            ));
        }
        if self.visible > 0 && self.entries.len() > self.visible && draws.len() < budget {
            let track = self.visible as f32;
            let thumb = (track * track / self.entries.len() as f32).max(0.35);
            let position =
                (track - thumb) * self.top as f32 / (self.entries.len() - self.visible) as f32;
            draws.push(Draw::Rect {
                bounds: [f32::from(columns) - 0.45, first + position, 0.2, thumb],
                color: theme.scrollbar,
            });
        }
        if background_rows > 0 {
            let row = self.background_row as f32;
            let heading = if background_rows < background.len() {
                format!(
                    "Background ({}/{})",
                    self.background_top + background_rows,
                    background.len()
                )
            } else {
                "Background".into()
            };
            draws.push(paint::text(
                [x, row],
                layout::elide(&heading, space),
                theme.accent,
                false,
            ));
            for (index, label) in background
                .iter()
                .skip(self.background_top)
                .take(background_rows)
                .enumerate()
            {
                draws.push(paint::text(
                    [x, row + 1.0 + index as f32],
                    layout::elide(label, space),
                    theme.ink,
                    false,
                ));
            }
        }
        draws
    }
}

impl Drop for Toc {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            job.task.abort();
        }
    }
}
