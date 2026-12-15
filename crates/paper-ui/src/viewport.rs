use crate::{
    layout::{Geometry, Layout, Mode, COLLAPSED_HEIGHT},
    sheet::{Block, BlockId, Content},
    theme::Theme,
    wire::Rect,
};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

const ESTIMATE: f64 = 2.5;
const OVERSCAN_PAGES: f64 = 2.0;

/// The appendable Fenwick tree stores corrections to an equal-height
/// baseline. Prefix sums and visible block lookup remain logarithmic.
#[derive(Default)]
struct Heights {
    values: Vec<f64>,
    tree: Vec<f64>,
}

impl Heights {
    fn prefix(&self, mut end: usize) -> f64 {
        let mut sum = end as f64 * ESTIMATE;
        end = end.min(self.values.len());
        while end > 0 {
            sum += self.tree[end - 1];
            end &= end - 1;
        }
        sum
    }

    fn append(&mut self) {
        let n = self.values.len() + 1;
        let start = n & (n - 1);
        let span = self.prefix(n - 1) - self.prefix(start) - (n - start - 1) as f64 * ESTIMATE;
        self.tree.push(span);
        self.values.push(ESTIMATE);
    }

    fn set(&mut self, index: usize, height: f64) {
        let delta = height - std::mem::replace(&mut self.values[index], height);
        let mut position = index + 1;
        while position <= self.tree.len() {
            self.tree[position - 1] += delta;
            position += position & position.wrapping_neg();
        }
    }

    fn at(&self, offset: f64) -> usize {
        if self.tree.is_empty() {
            return 0;
        }
        let mut index = 0;
        let mut sum = 0.0;
        let mut bit = 1 << self.tree.len().ilog2();
        while bit > 0 {
            let next = index + bit;
            if next <= self.tree.len() {
                let height = self.tree[next - 1] + bit as f64 * ESTIMATE;
                if sum + height <= offset {
                    index = next;
                    sum += height;
                }
            }
            bit >>= 1;
        }
        index.min(self.tree.len() - 1)
    }
}

struct Anchor {
    id: BlockId,
    index: usize,
    inside: f64,
    from_bottom: Option<f64>,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct Counts {
    pub measured: usize,
    pub markdown: usize,
}

struct Cached {
    revision: u64,
    open: bool,
    layout: Layout,
}

pub struct Viewport {
    activity: Option<&'static str>,
    scroll: f64,
    page: f64,
    follow: bool,
    layout_key: Option<(Geometry, Theme)>,
    heights: Heights,
    anchor: Option<Anchor>,
    layouts: HashMap<usize, Cached>,
    choices: HashMap<BlockId, bool>,
    search: Option<(usize, Range<usize>)>,
    jump: Option<(usize, Option<usize>)>,
    question_focus: Option<usize>,
    match_bounds: Vec<Rect>,
    pub counts: Counts,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            activity: None,
            scroll: 0.0,
            page: 0.0,
            follow: true,
            layout_key: None,
            heights: Heights::default(),
            anchor: None,
            layouts: HashMap::new(),
            choices: HashMap::new(),
            search: None,
            jump: None,
            question_focus: None,
            match_bounds: Vec::new(),
            counts: Counts::default(),
        }
    }
}

impl Viewport {
    pub fn total(&self) -> f64 {
        self.content_height() + f64::from(self.activity.is_some())
    }

    fn content_height(&self) -> f64 {
        self.heights.prefix(self.heights.values.len())
    }

    pub fn set_activity(&mut self, activity: Option<&'static str>) {
        self.activity = activity;
    }

    pub(crate) fn activity(&self) -> Option<(f32, &'static str)> {
        self.activity
            .map(|text| ((self.content_height() - self.scroll) as f32, text))
    }
    pub fn page(&self) -> f64 {
        self.page
    }
    pub fn scroll(&self) -> f64 {
        self.scroll
    }

    pub fn follows_tail(&self) -> bool {
        self.follow
    }

    pub fn replace_window(
        &mut self,
        blocks: &[Block],
        preserve_anchor: bool,
        follow: bool,
        merged: Option<&BlockId>,
    ) {
        let anchor = self.anchor.take().map(|mut anchor| {
            if preserve_anchor && merged == Some(&anchor.id) {
                anchor.from_bottom = self
                    .heights
                    .values
                    .get(anchor.index)
                    .map(|height| (height - anchor.inside).max(0.0));
            } else {
                anchor.from_bottom = None;
            }
            anchor
        });
        let choices = std::mem::take(&mut self.choices);
        let page = self.page;
        *self = Self {
            page,
            follow,
            ..Self::default()
        };
        for block in blocks {
            self.heights.append();
            if let Some(&open) = choices.get(&block.id) {
                self.choices.insert(block.id.clone(), open);
            }
        }
        if preserve_anchor {
            self.anchor = anchor.and_then(|anchor| {
                let position =
                    blocks.binary_search_by_key(&anchor.id.sequence, |block| block.id.sequence);
                let index =
                    position.unwrap_or_else(|index| index.min(blocks.len().saturating_sub(1)));
                blocks.get(index).map(|block| Anchor {
                    id: block.id.clone(),
                    index,
                    inside: if block.id == anchor.id {
                        anchor.inside
                    } else {
                        0.0
                    },
                    from_bottom: if block.id == anchor.id {
                        anchor.from_bottom
                    } else {
                        None
                    },
                })
            });
        }
        self.restore(blocks);
    }
    pub fn top(&self) -> usize {
        self.heights.at(self.scroll)
    }
    pub fn block_at_row(&self, row: f64) -> Option<usize> {
        let offset = self.scroll + row;
        ((0.0..self.page).contains(&row) && offset < self.content_height())
            .then(|| self.heights.at(offset))
    }

    pub fn y(&self, index: usize) -> f32 {
        (self.heights.prefix(index) - self.scroll) as f32
    }

    pub fn height(&self, index: usize) -> f32 {
        self.heights.values.get(index).copied().unwrap_or(ESTIMATE) as f32
    }

    fn max_scroll(&self) -> f64 {
        (self.total() - self.page).max(0.0)
    }

    pub fn scroll_to(&mut self, target: f64, blocks: &[Block]) {
        let pending = self
            .anchor
            .as_ref()
            .is_some_and(|anchor| !self.layouts.contains_key(&anchor.index));
        if pending {
            // A replacement can be followed by key repeat before the next frame.
            // Its estimated maximum can even be zero, so accumulate the requested
            // delta before clamping instead of losing or re-anchoring that input.
            let delta = target - self.scroll;
            self.scroll = target.clamp(0.0, self.max_scroll());
            self.follow = target > 0.0 && target >= self.max_scroll() - 0.01;
            let anchor = self.anchor.as_mut().expect("pending anchor");
            anchor.inside += delta;
            if let Some(from_bottom) = &mut anchor.from_bottom {
                *from_bottom -= delta;
            }
            return;
        }
        self.scroll = target.clamp(0.0, self.max_scroll());
        self.follow = target > 0.0 && target >= self.max_scroll() - 0.01;
        self.remember(blocks);
    }

    fn remember(&mut self, blocks: &[Block]) {
        let index = self.top();
        self.anchor = blocks.get(index).map(|block| Anchor {
            id: block.id.clone(),
            index,
            inside: self.scroll - self.heights.prefix(index),
            from_bottom: None,
        });
    }

    fn restore(&mut self, blocks: &[Block]) {
        if self.follow {
            self.scroll = self.max_scroll();
        } else if let Some(anchor) = &self.anchor {
            if blocks
                .get(anchor.index)
                .is_some_and(|block| block.id == anchor.id)
            {
                let height = self.heights.values[anchor.index];
                let mut resolved = None;
                let mut inside = anchor.inside.min((height - 0.01).max(0.0));
                if anchor.from_bottom.is_some() && self.layouts.contains_key(&anchor.index) {
                    // Older content was merged before the reading position. Keep
                    // the existing passage stationary relative to the block's end
                    // until the corrected height is available, then use the normal
                    // top-relative anchor again.
                    inside =
                        (height - anchor.from_bottom.unwrap()).clamp(0.0, (height - 0.01).max(0.0));
                    resolved = Some(inside);
                }
                self.scroll =
                    (self.heights.prefix(anchor.index) + inside).clamp(0.0, self.max_scroll());
                if resolved.is_some() {
                    let anchor = self.anchor.as_mut().expect("existing anchor");
                    anchor.inside = inside;
                    anchor.from_bottom = None;
                }
            }
        }
    }

    pub fn open(&self, block: &Block) -> bool {
        self.choices
            .get(&block.id)
            .copied()
            .unwrap_or_else(|| block.content.default_open())
    }

    pub fn toggle(&mut self, index: usize, blocks: &[Block]) -> bool {
        let Some(block) = blocks.get(index) else {
            return false;
        };
        self.set_open(index, blocks, !self.open(block));
        true
    }

    pub fn set_open(&mut self, index: usize, blocks: &[Block], open: bool) {
        let Some(block) = blocks.get(index) else {
            return;
        };
        self.choices.insert(block.id.clone(), open);
        while self.heights.values.len() <= index {
            self.heights.append();
        }
        self.heights
            .set(index, if open { ESTIMATE } else { COLLAPSED_HEIGHT });
        self.invalidate(index);
        self.restore(blocks);
    }

    pub fn invalidate(&mut self, index: usize) {
        self.layouts.remove(&index);
    }

    pub fn layout(&self, index: usize) -> Option<&Layout> {
        self.layouts.get(&index).map(|cached| &cached.layout)
    }

    pub fn set_search(&mut self, found: Option<(usize, Range<usize>)>, blocks: &[Block]) {
        if let Some((index, _)) = &self.search {
            let index = *index;
            if found.as_ref().is_none_or(|(next, _)| *next != index)
                && blocks.get(index).is_some_and(|block| !self.open(block))
            {
                self.heights.set(index, COLLAPSED_HEIGHT);
                self.invalidate(index);
            }
        }
        self.search = found;
    }

    pub fn match_bounds(&self) -> impl Iterator<Item = Rect> + '_ {
        self.search.iter().flat_map(|(index, _)| {
            let offset = self.y(*index);
            self.match_bounds
                .iter()
                .map(move |&[x, y, w, h]| [x, y + offset, w, h])
        })
    }

    pub fn reveal_question(&mut self, index: usize) {
        self.question_focus = Some(index);
    }

    pub fn jump_to(&mut self, index: usize, heading: Option<usize>) {
        self.jump = Some((index, heading));
    }

    pub fn measure(
        &mut self,
        blocks: &[Block],
        page: f64,
        geometry: Geometry,
        theme: Theme,
        changed: impl IntoIterator<Item = usize>,
        image: impl Fn(&str) -> Option<[u32; 2]>,
    ) -> Range<usize> {
        // Cached draw commands include palette colors and themed diagram keys.
        if self.layout_key != Some((geometry, theme)) {
            self.layout_key = Some((geometry, theme));
            self.layouts.clear();
        }
        self.page = page;
        while self.heights.values.len() < blocks.len() {
            self.heights.append();
        }
        for index in changed.into_iter().collect::<HashSet<_>>() {
            self.invalidate(index);
            if !self.open(&blocks[index]) {
                self.heights.set(index, COLLAPSED_HEIGHT);
            }
        }
        if blocks.is_empty() {
            return 0..0;
        }
        if let Some((index, heading)) = self.jump.take() {
            if let Some(block) = blocks.get(index) {
                self.build(index, block, geometry, theme, &image);
                let layout = &self.layouts[&index].layout;
                let row = heading
                    .and_then(|heading| layout.heading_rows.get(heading))
                    .copied()
                    .unwrap_or(0.0);
                self.follow = false;
                self.anchor = Some(Anchor {
                    id: block.id.clone(),
                    index,
                    inside: f64::from(row),
                    from_bottom: None,
                });
            }
        }
        self.restore(blocks);
        if let Some(index) = self.question_focus.take().filter(|&i| i < blocks.len()) {
            self.build(index, &blocks[index], geometry, theme, &image);
            self.restore(blocks);
            if let Some([_, row, _, height]) = self.layouts[&index].layout.focus {
                let top = f64::from(self.y(index) + row);
                let bottom = top + f64::from(height);
                if top < 0.0 || bottom > page {
                    let delta = if top < 0.0 {
                        top - page * 0.25
                    } else {
                        (bottom - page + 0.5).min(top)
                    };
                    self.scroll_to(self.scroll + delta, blocks);
                }
            }
        }
        self.match_bounds.clear();
        if let Some((index, bytes)) = self.search.clone() {
            if let Some(block) = blocks.get(index) {
                self.build(index, block, geometry, theme, &image);
                self.match_bounds = self.layouts[&index]
                    .layout
                    .search
                    .as_ref()
                    .unwrap()
                    .bounds(bytes);
                if let Some(&[_, row, _, _]) = self.match_bounds.first() {
                    let offset = self.y(index);
                    let bottom = self
                        .match_bounds
                        .iter()
                        .map(|bounds| bounds[1] + bounds[3])
                        .fold(row, f32::max);
                    self.follow = false;
                    let inside = if offset + row < 0.0 || offset + bottom > self.page as f32 {
                        let context =
                            (self.page - f64::from(bottom - row)).clamp(0.0, self.page * 0.25);
                        f64::from(row) - context
                    } else {
                        self.scroll - self.heights.prefix(index)
                    };
                    // Measure other blocks around the active passage without moving it.
                    self.anchor = Some(Anchor {
                        id: block.id.clone(),
                        index,
                        inside,
                        from_bottom: None,
                    });
                    self.restore(blocks);
                }
            }
        }
        let overscan = self.page * OVERSCAN_PAGES;
        let mut start = self.heights.at((self.scroll - overscan).max(0.0));
        let mut end;
        // Start at the reading edge. Measuring the tail first prevents
        // a tall new reply from causing work above a following reader.
        if self.follow {
            start = blocks.len() - 1;
            end = blocks.len();
            self.build(start, &blocks[start], geometry, theme, &image);
        } else {
            let anchor = self.top();
            start = start.min(anchor);
            end = (anchor + 1).max(start + 1);
            for (index, block) in blocks.iter().enumerate().take(end).skip(start) {
                self.build(index, block, geometry, theme, &image);
            }
        }
        loop {
            self.restore(blocks);
            let needed_start = self.heights.at((self.scroll - overscan).max(0.0));
            let needed_end = self.heights.at(self.scroll + self.page + overscan) + 1;
            if needed_start >= start && needed_end <= end {
                break;
            }
            // A single correction can move the needed range. Measure
            // the adjacent block and re-evaluate before extending again.
            if needed_start < start {
                start -= 1;
                self.build(start, &blocks[start], geometry, theme, &image);
            }
            if needed_end > end {
                self.build(end, &blocks[end], geometry, theme, &image);
                end += 1;
            }
        }
        self.layouts.retain(|&index, _| {
            index >= start.saturating_sub(16) && index < end.saturating_add(16)
        });
        self.remember(blocks);
        self.heights.at(self.scroll)..(self.heights.at(self.scroll + self.page) + 1)
    }

    fn build(
        &mut self,
        index: usize,
        block: &Block,
        geometry: Geometry,
        theme: Theme,
        image: &impl Fn(&str) -> Option<[u32; 2]>,
    ) {
        let searchable = self
            .search
            .as_ref()
            .is_some_and(|(active, _)| *active == index);
        let open = searchable || self.open(block);
        if self.layouts.get(&index).is_some_and(|entry| {
            entry.revision == block.revision
                && entry.open == open
                && searchable == entry.layout.search.is_some()
                && entry
                    .layout
                    .image_sizes
                    .iter()
                    .all(|(path, known)| image(path) == *known)
        }) {
            return;
        }
        self.counts.measured += 1;
        self.counts.markdown += usize::from(open && matches!(block.content, Content::Markdown(_)));
        let mode = if searchable {
            Mode::Highlight
        } else {
            Mode::Draw
        };
        let layout = Layout::build_inner(block, open, geometry, theme, image, mode);
        self.heights.set(index, f64::from(layout.height));
        self.layouts.insert(
            index,
            Cached {
                revision: block.revision,
                open,
                layout,
            },
        );
    }
}
