//! Trace connected strokes on the original character grid. Only consume
//! punctuation when its neighbors confirm a connection.
use crate::{
    theme::Theme,
    wire::{Color, Draw},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const L: u8 = 1;
const R: u8 = 2;
const U: u8 = 4;
const D: u8 = 8;
const LABELED_STEM: u8 = 16;

fn ports(c: char) -> u8 {
    match c {
        '-' | '─' | '━' | '═' => L | R,
        '|' | '│' | '┃' | '║' => U | D,
        '+' | '┼' | '╋' | '╬' => L | R | U | D,
        '┌' | '╭' | '┏' | '╔' => R | D,
        '┐' | '╮' | '┓' | '╗' => L | D,
        '└' | '╰' | '┗' | '╚' => R | U,
        '┘' | '╯' | '┛' | '╝' => L | U,
        '├' | '┣' | '╠' => R | U | D,
        '┤' | '┫' | '╣' => L | U | D,
        '┬' | '┳' | '╦' => L | R | D,
        '┴' | '┻' | '╩' => L | R | U,
        _ => tip(c),
    }
}
fn tip(c: char) -> u8 {
    match c {
        '>' | '▶' | '►' | '→' => L,
        '<' | '◀' | '◄' | '←' => R,
        'v' | 'V' | '▼' | '↓' => U,
        '^' | '▲' | '↑' => D,
        _ => 0,
    }
}

struct Grid {
    stride: usize,
    chars: Vec<char>,
    edges: Vec<u8>,
    origin: [f32; 2],
    scale: f32,
    theme: Theme,
    draws: Vec<Draw>,
}
impl Grid {
    fn point(&self, i: usize, dx: f32, dy: f32) -> [f32; 2] {
        [
            self.origin[0] + (i % self.stride) as f32 * self.scale + dx * self.scale,
            self.origin[1] + ((i / self.stride) as f32 + dy) * self.scale,
        ]
    }
    fn path(&mut self, points: Vec<[f32; 2]>, color: Color, fill: bool) {
        self.draws.push(Draw::Path {
            points,
            color,
            stroke: (!fill).then_some(0.115 * self.scale),
        });
    }

    // Qwen often gets the number of dashes wrong by one or two cells.
    // Move only isolated borders with unambiguous side walls. Never move
    // a label, shared divider or connector to accommodate the correction.
    fn align_borders(&mut self, start: usize, end: usize) {
        let mut i = start;
        while i < end {
            let a = i;
            i += 1;
            if !matches!(self.chars[a], '+' | '┌' | '└' | '╭' | '╰') {
                continue;
            }
            let dash = self.chars[i];
            if !matches!(dash, '-' | '─') {
                continue;
            }
            while i < end && self.chars[i] == dash {
                i += 1
            }
            let b = i;
            if b - a < 3 || !matches!(self.chars[b], '+' | '┐' | '┘' | '╮' | '╯') {
                continue;
            }
            let wall = |p: usize| {
                let mut candidates = (p.saturating_sub(2).max(start)..=(p + 2).min(end - 1))
                    .filter(|&j| {
                        [j - self.stride, j + self.stride]
                            .iter()
                            .any(|&k| ports(self.chars[k]) & (U | D) == U | D)
                    });
                let only = candidates.next()?;
                candidates.next().is_none().then_some(only)
            };
            let (Some(l), Some(r)) = (wall(a), wall(b)) else {
                continue;
            };
            if (l, r) == (a, b) || l + 2 >= r {
                continue;
            }
            let first = l.min(a);
            let last = r.max(b);
            if self.chars[first..a]
                .iter()
                .chain(&self.chars[b + 1..=last])
                .any(|&c| c != ' ')
                || ports(self.chars[first - 1]) & R != 0
                || ports(self.chars[last + 1]) & L != 0
            {
                continue;
            }
            let corners = (self.chars[a], self.chars[b]);
            self.chars[first..=last].fill(' ');
            self.chars[l..=r].fill(dash);
            self.chars[l] = corners.0;
            self.chars[r] = corners.1;
            i = last + 1;
        }
    }

    fn trace_bus(&mut self, start: usize, end: usize) {
        let mut p = start;
        while p < end {
            let a = p;
            while p < end && matches!(self.chars[p], '=' | 'X') {
                p += 1
            }
            if p == a {
                p += 1;
                continue;
            }
            let run = &self.chars[a..p];
            if !run.starts_with(&['=', '=']) || !run.ends_with(&['=', '=']) || !run.contains(&'X') {
                continue;
            }
            let mut j = a;
            while j < p {
                let left = j;
                while j < p && self.chars[j] == self.chars[left] {
                    j += 1
                }
                let cross = self.chars[left] == 'X';
                for dy in [-0.28, 0.28] {
                    self.path(
                        vec![
                            self.point(left, -0.5, dy),
                            self.point(j, -0.5, if cross { -dy } else { dy }),
                        ],
                        self.theme.visited_link,
                        false,
                    );
                }
            }
            self.chars[a..p].fill(' ');
        }
    }

    fn trace(&mut self, i: usize, step: usize, forward: u8, back: u8) {
        if self.edges[i] & (forward | back) != forward {
            return;
        }
        let mut j = i;
        while self.edges[j] & forward != 0 {
            j += step
        }
        let horizontal = step == 1;
        let delta = if horizontal { [1., 0.] } else { [0., 1.] };
        let arrow = tip(self.chars[i]) != 0
            || tip(self.chars[j]) != 0
            || (!horizontal && self.edges[j] & LABELED_STEM != 0);
        let color = if arrow {
            self.theme.visited_link
        } else {
            self.theme.accent
        };
        let mut ends = Vec::new();
        for (index, sign) in [(i, -1.), (j, 1.)] {
            let [x, y] = delta.map(|v| v * sign);
            let at = |along: f32, side: f32| {
                self.point(
                    index,
                    x * along - y * side * 0.52,
                    y * along + x * side * 0.48,
                )
            };
            if tip(self.chars[index]) != 0 {
                let (length, half) = if horizontal { (0.52, 0.54) } else { (0.31, 1.) };
                let points = vec![at(length, 0.), at(-length, half), at(-length, -half)];
                ends.push(at(-length * 0.75, 0.));
                self.path(points, color, true);
            } else {
                let loose = (self.edges[index] & !LABELED_STEM).count_ones() == 1;
                ends.push(at(if loose { 0.45 } else { 0. }, 0.));
            }
        }
        self.path(ends, color, false);
    }

    // Fill only complete rectangular compartments. Shared dividers remain
    // single strokes. A T junction on a side need not interrupt the box.
    fn panel(&mut self, i: usize) {
        if self.edges[i] & (R | D) != R | D {
            return;
        }
        let mut right = i;
        while self.edges[right] & R != 0 {
            right += 1;
            if self.edges[right] & D != 0 {
                break;
            }
        }
        if self.edges[right] & D == 0 || right - i < 2 {
            return;
        }
        let mut bottom = i;
        while self.edges[bottom] & D != 0 && self.edges[bottom + right - i] & D != 0 {
            bottom += self.stride;
            if self.edges[bottom] & R != 0 {
                break;
            }
        }
        if bottom - i < 2 * self.stride
            || !(bottom..bottom + right - i).all(|p| self.edges[p] & R != 0)
        {
            return;
        }
        let [x, y] = self.point(i, 0., 0.);
        self.draws.push(Draw::Rect {
            bounds: [
                x,
                y,
                (right - i) as f32 * self.scale,
                ((bottom - i) / self.stride) as f32 * self.scale,
            ],
            color: self.theme.user_paper,
        });
    }

    // Single-line timing sketches use the baseline and overline as two levels.
    fn waves(&mut self, start: usize, end: usize) {
        let mut i = start;
        while i < end {
            let a = i;
            while i < end && matches!(self.chars[i], '_' | '‾' | '/' | '\\') {
                i += 1
            }
            if i == a {
                i += 1;
                continue;
            }
            let run = &self.chars[a..i];
            if !run.contains(&'_')
                || !run.contains(&'‾')
                || !run.iter().any(|c| matches!(c, '/' | '\\'))
            {
                continue;
            }
            let mut points = Vec::new();
            for p in a..i {
                let (left, right) = match self.chars[p] {
                    '_' => (0.32, 0.32),
                    '‾' => (-0.32, -0.32),
                    '/' => (0.32, -0.32),
                    _ => (-0.32, 0.32),
                };
                if p == a || self.chars[p] != self.chars[p - 1] {
                    points.push(self.point(p, -0.5, left));
                }
                if p + 1 == i || self.chars[p] != self.chars[p + 1] {
                    points.push(self.point(p, 0.5, right));
                }
            }
            if points.len() <= 128 {
                points.dedup();
                self.path(points, self.theme.accent, false);
                self.chars[a..i].fill(' ');
            }
        }
    }
}

struct Bar<'a> {
    label: &'a str,
    length: f32,
    value: &'a str,
}

fn bar(line: &str) -> Option<Bar<'_>> {
    let start = line.find('█')?;
    let label = line[..start].trim();
    let run = &line[start..];
    let value = run.trim_start_matches('█');
    if label.is_empty()
        || !line[..start].ends_with(char::is_whitespace)
        || (!value.is_empty() && !value.starts_with(char::is_whitespace))
        || value.contains('█')
    {
        return None;
    }
    let length = (run.len() - value.len()) / '█'.len_utf8();
    Some(Bar {
        label,
        length: length as f32,
        value: value.trim(),
    })
}

pub(crate) fn is_chart(source: &str) -> bool {
    source.contains('█')
        && source
            .lines()
            .filter(|line| bar(line).is_some())
            .take(2)
            .count()
            == 2
}

pub(crate) fn chart(
    source: &str,
    [x, mut y]: [f32; 2],
    width: f32,
    theme: Theme,
) -> Option<(f32, Vec<Draw>)> {
    if source.len() > 16384 || !source.contains('█') {
        return None;
    }
    let top = y;
    let mut lines = source.trim().lines().peekable();
    let title = if bar(lines.peek()?).is_none() {
        lines.next()
    } else {
        None
    };
    let mut bars = lines
        .skip_while(|line| line.trim().is_empty())
        .map(bar)
        .collect::<Option<Vec<_>>>()?;
    if !(2..=64).contains(&bars.len()) {
        return None;
    }
    let labels = bars.iter().map(|b| b.label.width()).max()? as f32;
    let values = bars.iter().map(|b| b.value.width()).max()? as f32;
    let longest = bars.iter().map(|b| b.length).fold(0., f32::max);
    // Recover precision lost by rounding to whole blocks, but only when
    // every number agrees with the drawing to within one block.
    let numbers: Option<Vec<f32>> = bars
        .iter()
        .map(|b| {
            b.value
                .trim_end_matches('%')
                .parse::<f32>()
                .ok()
                .filter(|n| n.is_finite() && *n > 0.)
        })
        .collect();
    if let Some(numbers) = numbers {
        let max = numbers.iter().copied().fold(0., f32::max);
        let lengths = numbers.iter().map(|n| (n / max) * longest);
        if bars
            .iter()
            .zip(lengths.clone())
            .all(|(bar, length)| (bar.length - length).abs() <= 1.)
        {
            for (bar, length) in bars.iter_mut().zip(lengths) {
                bar.length = length;
            }
        }
    }
    let scale = (width / (labels + values + 12.)).min(1.);
    if scale < 0.7 {
        return None;
    }
    let left = x + (labels + 1.) * scale;
    let span = width - (labels + values + 2.) * scale;
    let mut draws = Vec::new();
    if let Some(title) = title {
        for line in crate::layout::hard_wrap(title.trim(), (width / scale) as usize) {
            draws.push(Draw::Text {
                at: [x, y],
                text: line,
                scale,
                font: 0,
                right: false,
                color: theme.ink,
            });
            y += scale;
        }
        y += 0.35;
    }
    for bar in bars {
        draws.push(Draw::Text {
            at: [x, y],
            text: bar.label.into(),
            scale,
            font: 0,
            right: false,
            color: theme.ink,
        });
        draws.push(Draw::Rect {
            bounds: [
                left,
                y + 0.2 * scale,
                span * bar.length / longest,
                0.6 * scale,
            ],
            color: theme.accent,
        });
        if !bar.value.is_empty() {
            draws.push(Draw::Text {
                at: [x + width, y],
                text: bar.value.into(),
                scale,
                font: 0,
                right: true,
                color: theme.ink,
            });
        }
        y += 1.25 * scale;
    }
    Some((y - top, draws))
}

pub fn render(
    source: &str,
    [x, y]: [f32; 2],
    width: f32,
    theme: Theme,
) -> Option<(f32, Vec<Draw>)> {
    if source.len() > 16384 || width <= 0. {
        return None;
    }
    let rows = source.lines().count();
    let cols = source.lines().map(|line| line.width()).max()?;
    if rows > 96 || cols > 240 || cols == 0 {
        return None;
    }
    let stride = cols + 2;
    let scale = (width / (cols + 1) as f32).min(1.2);
    // One empty cell of padding avoids special cases at all four edges.
    let mut grid = Grid {
        stride,
        chars: vec![' '; stride * (rows + 2)],
        edges: vec![0; stride * (rows + 2)],
        origin: [x + (width - (cols + 1) as f32 * scale) / 2., y],
        scale,
        theme,
        draws: Vec::new(),
    };
    for (r, line) in source.lines().enumerate() {
        let mut p = (r + 1) * stride + 1;
        for c in line.chars() {
            let w = c.width()?;
            if w == 0 || p + w > (r + 2) * stride - 1 {
                return None;
            }
            grid.chars[p] = c;
            if w == 2 {
                grid.chars[p + 1] = '\0';
            }
            p += w;
        }
    }
    for r in 1..=rows {
        let start = r * stride + 1;
        grid.align_borders(start, start + cols);
    }
    let connections = |grid: &Grid, i: usize| {
        if matches!(grid.chars[i], 'v' | 'V')
            && (grid.chars[i - 1].is_alphanumeric() || grid.chars[i + 1].is_alphanumeric())
        {
            0
        } else {
            ports(grid.chars[i])
        }
    };
    for i in stride + 1..(rows + 1) * stride {
        let here = connections(&grid, i);
        for (step, out, back) in [(1, R, L), (stride, D, U)] {
            let j = i + step;
            if here & out != 0 && connections(&grid, j) & back != 0 {
                grid.edges[i] |= out;
                grid.edges[j] |= back;
            }
        }
    }
    for i in stride + 1..(rows + 1) * stride {
        grid.panel(i);
        if grid.draws.len() > 256 {
            return None;
        }
    }
    // A label can occupy the row between a stem and its arrowhead.
    // Draw the head separately so the stroke never crosses the label.
    for r in 3..=rows {
        for col in 1..=cols {
            let i = r * stride + col;
            if grid.edges[i] == 0
                && connections(&grid, i) == U
                && matches!(grid.chars[i - 2 * stride], '|' | '│' | '┃' | '║')
                && grid.chars[i - stride].is_alphanumeric()
                && grid.chars[i - 1] == ' '
                && grid.chars[i + 1] == ' '
            {
                grid.path(
                    vec![
                        grid.point(i, 0., 0.31),
                        grid.point(i, -0.52, -0.31),
                        grid.point(i, 0.52, -0.31),
                    ],
                    theme.visited_link,
                    true,
                );
                let stem = i - 2 * stride;
                if grid.edges[stem] == 0 {
                    grid.path(
                        vec![grid.point(stem, 0., -0.5), grid.point(stem, 0., 0.5)],
                        theme.visited_link,
                        false,
                    );
                }
                grid.edges[stem] |= LABELED_STEM;
                grid.edges[i] = LABELED_STEM;
                if grid.draws.len() > 256 {
                    return None;
                }
            }
        }
    }
    for r in 1..=rows {
        let start = r * stride + 1;
        grid.waves(start, start + cols);
        grid.trace_bus(start, start + cols);
        for i in start..start + cols {
            grid.trace(i, 1, R, L);
            grid.trace(i, stride, D, U);
        }
        if grid.draws.len() > 256 {
            return None;
        }
    }
    if grid.draws.is_empty() {
        return None;
    }
    for r in 1..=rows {
        let mut p = r * stride + 1;
        let end = p + cols;
        while p < end {
            if grid.edges[p] != 0 || grid.chars[p] == ' ' {
                p += 1;
                continue;
            }
            let a = p;
            while p < end && grid.edges[p] == 0 {
                p += 1
            }
            let text: String = grid.chars[a..p].iter().filter(|&&c| c != '\0').collect();
            grid.draws.push(Draw::Text {
                at: grid.point(a, -0.5, -0.5),
                text: text.trim_end().into(),
                scale,
                font: 0,
                right: false,
                color: theme.ink,
            });
            if grid.draws.len() > 256 {
                return None;
            }
        }
    }
    Some(((rows + 1) as f32 * scale, grid.draws))
}
