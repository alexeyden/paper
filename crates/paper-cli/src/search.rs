use crate::{composer::Composer, input::Key};
use paper_ui::{
    layout::{Geometry, Layout},
    search::Text,
    sheet::Block,
};
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Earlier,
    Later,
}

#[derive(Default)]
pub(crate) struct Search {
    pub(crate) field: Composer,
    geometry: Option<Geometry>,
    blocks: Vec<IndexedBlock>,
    query: String,
    matches: Vec<(usize, Range<usize>)>,
    current: usize,
    step: isize,
    seek: Option<Direction>,
    land: Option<Direction>,
}

struct IndexedBlock {
    text: Text,
    matches: Vec<Range<usize>>,
}

impl IndexedBlock {
    fn new(block: &Block, geometry: Geometry, query: &str) -> Self {
        let text = Text::new(Layout::search_source(block, geometry));
        let matches = text.matches(query).collect();
        Self { text, matches }
    }
}

impl Search {
    pub(crate) fn key(&mut self, key: Key) {
        match key {
            Key::Enter | Key::Down | Key::Ctrl('n' | 'f') => self.step += 1,
            Key::Up | Key::Ctrl('p') => self.step -= 1,
            Key::Paste(value) => self
                .field
                .edit(Key::Paste(value.replace(['\n', '\r'], " "))),
            Key::Text(_)
            | Key::Backspace
            | Key::Delete
            | Key::Left
            | Key::Right
            | Key::Home
            | Key::End
            | Key::Ctrl('a' | 'e' | 'u' | 'k') => self.field.edit(key),
            _ => {}
        }
    }

    pub(crate) fn invalidate(&mut self) {
        self.geometry = None;
    }

    pub(crate) fn take_seek(&mut self) -> Option<(String, Direction)> {
        self.seek
            .take()
            .map(|direction| (self.query.clone(), direction))
    }

    pub(crate) fn land(&mut self, direction: Direction) {
        self.land = Some(direction);
    }

    pub(crate) fn update(
        &mut self,
        geometry: Geometry,
        blocks: &[Block],
        changed: &[usize],
        paged: bool,
    ) -> Option<(usize, Range<usize>)> {
        let query: String = self
            .field
            .draft
            .trim()
            .chars()
            .flat_map(char::to_lowercase)
            .collect();
        if query.is_empty() {
            *self = Self {
                field: std::mem::take(&mut self.field),
                ..Self::default()
            };
            return None;
        }
        let rebuild = self.geometry != Some(geometry) || self.blocks.len() > blocks.len();
        let query_changed = self.query != query;
        if rebuild || !changed.is_empty() || self.blocks.len() != blocks.len() || query_changed {
            let previous = (!query_changed)
                .then(|| self.matches.get(self.current).cloned())
                .flatten();
            let build = |block| IndexedBlock::new(block, geometry, &query);
            if rebuild {
                self.blocks = blocks.iter().map(build).collect();
            } else {
                let indexed = self.blocks.len();
                if query_changed {
                    for block in &mut self.blocks {
                        block.matches = block.text.matches(&query).collect();
                    }
                }
                for &index in changed.iter().filter(|&&index| index < indexed) {
                    self.blocks[index] = build(&blocks[index]);
                }
                self.blocks.extend(blocks[indexed..].iter().map(build));
            }
            self.geometry = Some(geometry);
            self.query = query;
            self.matches = self
                .blocks
                .iter()
                .enumerate()
                .flat_map(|(index, block)| {
                    block
                        .matches
                        .iter()
                        .cloned()
                        .map(move |bytes| (index, bytes))
                })
                .collect();
            self.current = previous
                .and_then(|previous| self.matches.iter().position(|found| *found == previous))
                .unwrap_or(0);
        }
        let step = std::mem::take(&mut self.step);
        if let Some(direction) = self.land.take() {
            self.current = match direction {
                Direction::Earlier => self.matches.len().saturating_sub(1),
                Direction::Later => 0,
            };
        } else if self.matches.is_empty() {
            if paged && (query_changed || step != 0) {
                self.seek = Some(if step > 0 {
                    Direction::Later
                } else {
                    Direction::Earlier
                });
            }
        } else {
            let next = self.current as isize + step;
            let count = self.matches.len() as isize;
            if paged && !(0..count).contains(&next) {
                self.seek = Some(if next < 0 {
                    Direction::Earlier
                } else {
                    Direction::Later
                });
            } else {
                self.current = next.rem_euclid(count) as usize;
            }
        }
        self.matches.get(self.current).cloned()
    }

    pub(crate) fn status(&self) -> String {
        if self.query.is_empty() {
            "Search the current sheet".into()
        } else if self.matches.is_empty() {
            "No matches".into()
        } else {
            format!("Match {} of {}", self.current + 1, self.matches.len())
        }
    }
}
