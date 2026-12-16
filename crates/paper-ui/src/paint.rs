use crate::{
    layout::{self, Action, Item},
    theme::Theme,
    viewport::Viewport,
    wire::{Draw, Rect},
};
use std::{collections::HashSet, ops::Range};

#[derive(Clone, Copy)]
pub struct Page {
    pub columns: f32,
    pub height: f32,
    pub width: usize,
    pub x: f32,
    pub cell: [u16; 2],
    sheet_padding: f32,
}

impl Page {
    pub fn new(columns: u16, height: f32, width: u16, cell: [u16; 2]) -> Self {
        let width = usize::from(width.min(columns.saturating_sub(6).max(1)));
        let columns = f32::from(columns);
        let x = ((columns - width as f32) / 2.0).floor();
        Self {
            columns,
            height,
            width,
            x,
            cell,
            sheet_padding: x.min(1.0),
        }
    }

    pub fn wide(columns: u16, height: f32, cell: [u16; 2]) -> Self {
        let mut page = Self::new(columns, height, columns, cell);
        let extra_padding = (page.width.saturating_sub(12) / 2).min(2);
        page.x += extra_padding as f32;
        page.width -= 2 * extra_padding;
        page.sheet_padding += extra_padding as f32;
        page
    }

    pub fn sheet_bounds(self, height: f32) -> Rect {
        [
            self.x - self.sheet_padding,
            0.0,
            self.width as f32 + 2.0 * self.sheet_padding,
            height,
        ]
    }

    fn scrollbar_left(self) -> Option<f32> {
        let [left, _, width, _] = self.sheet_bounds(self.height);
        let right = left + width;
        (self.columns - right >= 1.0).then(|| (self.columns - 2.0).max(right))
    }
}

#[derive(Debug)]
pub struct Target {
    pub bounds: Rect,
    pub index: usize,
    pub action: Action,
}

impl Target {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        let [left, top, w, h] = self.bounds;
        x >= left && x < left + w && y >= top && y < top + h
    }
}

pub struct Painted {
    pub commands: Vec<Draw>,
    pub targets: Vec<Target>,
    pub images: Vec<String>,
    pub scrollbar_left: Option<f32>,
}

#[derive(Clone, Copy)]
pub enum Controls<'a> {
    ReadOnly,
    Links(&'a HashSet<String>),
    Interactive(Option<usize>),
}

const SHADOW_OFFSETS: [f32; 2] = [0.34, 0.18];

pub fn sheet_bottom_shadow(page: Page, theme: Theme, space: f32) -> impl Iterator<Item = Draw> {
    let [x, _, width, _] = page.sheet_bounds(page.height);
    let pixel = 1.0 / f32::from(page.cell[1]);
    let depth = SHADOW_OFFSETS[0].min(space);
    let band = (depth / (4.0 * pixel)).ceil().max(1.0) * pixel;
    let steps = if page.height > 0.0 {
        (depth / band).ceil() as usize
    } else {
        0
    };
    (0..steps).map(move |step| {
        let offset = step as f32 * band;
        let height = band.min(depth - offset);
        let fade = 1.0 - (offset + height / 2.0) / depth;
        let spread = SHADOW_OFFSETS[0] * fade;
        let mut color = theme.shadow;
        color[3] = (f32::from(color[3]) * (2.0 - fade) * fade).round() as u8;
        Draw::Rect {
            bounds: [
                x - spread,
                page.height + offset,
                width + 2.0 * spread,
                height,
            ],
            color,
        }
    })
}

pub fn sheet(
    page: Page,
    theme: Theme,
    viewport: &Viewport,
    visible: Range<usize>,
    controls: Controls<'_>,
    limit: usize,
    mut image_id: impl FnMut(&str) -> Option<String>,
) -> Painted {
    let mut result = Painted {
        commands: vec![Draw::Rect {
            bounds: [0.0, 0.0, page.columns, page.height],
            color: theme.background,
        }],
        targets: Vec::new(),
        images: Vec::new(),
        scrollbar_left: None,
    };
    if page.height == 0.0 {
        return result;
    }
    let card = page.sheet_bounds(page.height);
    let radius = [5.0 / f32::from(page.cell[0]), 5.0 / f32::from(page.cell[1])];
    for offset in SHADOW_OFFSETS {
        let mut bounds = card;
        bounds[0] -= offset;
        bounds[2] += 2.0 * offset;
        result.commands.push(Draw::Rounded {
            bounds,
            radius,
            color: theme.shadow,
        });
    }
    result.commands.push(Draw::Rounded {
        bounds: card,
        radius,
        color: theme.paper,
    });
    for index in visible {
        let Some(layout) = viewport.layout(index) else {
            continue;
        };
        let y = viewport.y(index);
        if y >= page.height {
            break;
        }
        if matches!(controls, Controls::Interactive(Some(selected)) if selected == index) {
            result.commands.push(Draw::Rect {
                bounds: [
                    (page.x - 0.5).max(0.0),
                    y,
                    0.16,
                    (layout.height - crate::layout::BLOCK_GAP).max(0.0),
                ],
                color: theme.accent,
            });
        }
        for (item_index, item) in layout.visible_indexed(-y, page.height - y) {
            if result.commands.len() >= limit {
                break;
            }
            if let Ok(pos) = layout
                .pending_diagrams
                .binary_search_by_key(&item_index, |&(item, _)| item)
            {
                let ordinal = layout.pending_diagrams[pos].1;
                result.images.push(layout.image_sizes[ordinal].0.clone());
            }
            let mut draw = match item {
                Item::Draw(draw) => translated(draw.clone(), page.x, y),
                Item::Image {
                    bounds,
                    path,
                    alt,
                    resolved,
                    ..
                } => {
                    result.images.push(path.clone());
                    if let Some(id) = resolved.then(|| image_id(path)).flatten() {
                        Draw::Image {
                            bounds: shift(*bounds, page.x, y),
                            id,
                        }
                    } else {
                        text(
                            [bounds[0] + page.x, bounds[1] + y],
                            alt.clone(),
                            theme.muted,
                            false,
                        )
                    }
                }
            };
            if let Controls::Links(visited) = controls {
                let hit = layout
                    .link_hits
                    .binary_search_by_key(&item_index, |&(item, _)| item)
                    .ok()
                    .map(|pos| &layout.hits[layout.link_hits[pos].1]);
                if let Some(hit) = hit {
                    if let (Action::Link(link), Draw::Text { color, .. }) = (hit.action, &mut draw)
                    {
                        if visited.contains(&layout.links[link]) {
                            *color = theme.visited_link;
                        }
                    }
                    result.targets.push(Target {
                        bounds: shift(hit.bounds, page.x, y),
                        action: hit.action,
                        index,
                    });
                } else if let (Item::Image { ordinal, .. }, Draw::Image { bounds, .. }) =
                    (item, &draw)
                {
                    result.targets.push(Target {
                        bounds: *bounds,
                        action: Action::Image(*ordinal),
                        index,
                    });
                }
            }
            result.commands.push(draw);
        }
        if matches!(controls, Controls::Interactive(_))
            || layout.focus.is_some() && matches!(controls, Controls::Links(_))
        {
            for hit in &layout.hits {
                let [x, top, w, height] = shift(hit.bounds, page.x, y);
                if top < page.height && top + height > 0.0 {
                    result.targets.push(Target {
                        bounds: [x, top, w, height],
                        action: hit.action,
                        index,
                    });
                }
            }
        }
    }
    if let Some((y, activity)) = viewport.activity() {
        if y < page.height && y + 1.0 > 0.0 && result.commands.len() < limit {
            result.commands.push(text(
                [page.x, y],
                layout::elide(activity, page.width),
                theme.muted,
                false,
            ));
        }
    }
    if let Some(left) = page
        .scrollbar_left()
        .filter(|_| viewport.total() > viewport.page() && result.commands.len() < limit)
    {
        let height = (page.height * (viewport.page() / viewport.total()) as f32)
            .max(0.35)
            .min(page.height);
        let y = (page.height - height)
            * (viewport.scroll() / (viewport.total() - viewport.page())) as f32;
        result.commands.push(Draw::Rect {
            bounds: [left + 0.2, y, 0.60, height],
            color: theme.scrollbar,
        });
        result.scrollbar_left = Some(left);
    }
    for [x, y, width, height] in viewport.match_bounds() {
        if result.commands.len() >= limit {
            break;
        }
        if y < page.height && y + height > 0.0 && width > 0.0 {
            let mut color = theme.accent;
            color[3] = 100;
            result.commands.push(Draw::Rect {
                bounds: [page.x + x, y, width, height],
                color,
            });
        }
    }
    result
}

fn shift([x, y, w, h]: Rect, dx: f32, dy: f32) -> Rect {
    [x + dx, y + dy, w, h]
}

pub fn translated(mut draw: Draw, x: f32, y: f32) -> Draw {
    match &mut draw {
        Draw::Path { points, .. } => {
            for p in points {
                p[0] += x;
                p[1] += y;
            }
        }
        Draw::Rect { bounds, .. } | Draw::Rounded { bounds, .. } | Draw::Image { bounds, .. } => {
            *bounds = shift(*bounds, x, y);
        }
        Draw::Text { at, .. } => {
            at[0] += x;
            at[1] += y;
        }
    }
    draw
}

pub fn text(at: [f32; 2], text: String, color: [u8; 4], right: bool) -> Draw {
    Draw::Text {
        at,
        text: layout::clean(&text),
        color,
        scale: 1.0,
        font: 0,
        right,
    }
}
