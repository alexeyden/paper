use crate::{
    layout::{self, Action, Item, DISCLOSURE_ICON_SCALE},
    theme::Theme,
    viewport::Viewport,
    wire::{Draw, Rect},
};
use std::ops::Range;

#[derive(Clone, Copy)]
pub struct Page {
    pub columns: f32,
    pub height: f32,
    pub width: usize,
    pub x: f32,
    pub cell: [u16; 2],
}

impl Page {
    pub fn new(columns: u16, height: f32, width: u16, cell: [u16; 2]) -> Self {
        let width = usize::from(width.min(columns.saturating_sub(6).max(1)));
        let columns = f32::from(columns);
        Self {
            columns,
            height,
            width,
            x: ((columns - width as f32) / 2.0).floor(),
            cell,
        }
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
}

#[derive(Clone, Copy)]
pub enum Controls {
    ReadOnly,
    Interactive(Option<usize>),
}

pub fn sheet(
    page: Page,
    theme: Theme,
    viewport: &Viewport,
    visible: Range<usize>,
    controls: Controls,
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
    };
    if page.height == 0.0 {
        return result;
    }
    let margin = page.x.min(1.0);
    let card = [
        page.x - margin,
        0.0,
        page.width as f32 + 2.0 * margin,
        page.height,
    ];
    let radius = [5.0 / f32::from(page.cell[0]), 5.0 / f32::from(page.cell[1])];
    for offset in [0.34, 0.18] {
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
                    (layout.height - 0.35).max(0.0),
                ],
                color: theme.accent,
            });
        }
        if matches!(controls, Controls::Interactive(_))
            && layout.gutter_toggle
            && page.x >= DISCLOSURE_ICON_SCALE
            && (0.0..page.height).contains(&y)
            && result.commands.len() < limit
        {
            let x = (page.x - DISCLOSURE_ICON_SCALE - 0.5).max(0.0);
            result.commands.push(Draw::Text {
                at: [x, y],
                text: "▾".into(),
                color: theme.muted,
                scale: DISCLOSURE_ICON_SCALE,
                font: 0,
                right: false,
            });
            result.targets.push(Target {
                bounds: [x, y, page.x - x, DISCLOSURE_ICON_SCALE.min(layout.height)],
                index,
                action: Action::Toggle,
            });
        }
        for item in layout.visible(-y, page.height - y) {
            if result.commands.len() >= limit {
                break;
            }
            let draw = match item {
                Item::Draw(draw) => translated(draw.clone(), page.x, y),
                Item::Image {
                    bounds,
                    path,
                    alt,
                    resolved,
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
            result.commands.push(draw);
        }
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
    if viewport.total() > viewport.page() && result.commands.len() < limit {
        let height = (page.height * (viewport.page() / viewport.total()) as f32)
            .max(0.35)
            .min(page.height);
        let y = (page.height - height)
            * (viewport.scroll() / (viewport.total() - viewport.page())) as f32;
        result.commands.push(Draw::Rect {
            bounds: [(page.columns - 0.55).max(0.0), y, 0.30, height],
            color: theme.accent,
        });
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

fn translated(mut draw: Draw, x: f32, y: f32) -> Draw {
    match &mut draw {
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
