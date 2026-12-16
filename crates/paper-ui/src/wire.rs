//! Paper's VGE v0 subset, implemented from Veter's vector-graphics-extension
//! specification at bb496b56f9f2b0d3c8c1129d873eaf518b6422e1 plus §16 app jump targets.
use std::io::{self, Write};
use unicode_width::UnicodeWidthStr as _;

pub type Color = [u8; 4];
pub type Rect = [f32; 4];
pub const PROBE_ID: u32 = 1;
const NO_REPLY: u32 = u32::MAX;
const STUFFING: [(u8, u8); 7] = [
    (27, 27),
    (b'~', b'T'),
    (17, b'Q'),
    (19, b'S'),
    (9, b'H'),
    (10, b'N'),
    (13, b'R'),
];

#[derive(Debug, Clone, Copy)]
pub struct Caps {
    pub cell: [u16; 2],
    pub elements: usize,
    pub commands: usize,
    pub text: usize,
    pub image_bytes: usize,
    pub images: usize,
    pub encodings: u8,
    pub jump_regions: usize,
}

impl Caps {
    pub fn from_reply(payload: &[u8]) -> Option<Self> {
        let packet = payload.get(5..)?;
        if payload[0] != 0 || number(payload, 1)? as usize != packet.len() {
            return None;
        }
        let mut frames = packet;
        while !frames.is_empty() {
            let len = number(frames, 5)? as usize;
            let body = frames.get(9..9 + len)?;
            if frames[0] == 3 && number(frames, 1)? == PROBE_ID {
                let short = |at| Some(u16::from_le_bytes(body.get(at..at + 2)?.try_into().ok()?));
                let caps = Self {
                    cell: [short(2)?, short(4)?],
                    elements: number(body, 10)? as usize,
                    commands: number(body, 14)? as usize,
                    text: number(body, 18)? as usize,
                    image_bytes: number(body, 22).unwrap_or(0) as usize,
                    images: number(body, 26).unwrap_or(0) as usize,
                    jump_regions: number(body, 32).unwrap_or(0).min(4096) as usize,
                    encodings: body.get(30).copied().unwrap_or(0),
                };
                return (caps.cell.iter().all(|&n| n > 0)
                    && caps.elements >= 2
                    && caps.commands >= 6
                    && caps.text > 0)
                    .then_some(caps);
            }
            frames = frames.get(9 + len..)?;
        }
        None
    }
}

#[derive(Debug, PartialEq)]
pub struct Jump {
    pub element: String,
    pub revision: u32,
    pub url: String,
    pub context: bool,
    pub position: [f32; 2],
}

impl Jump {
    pub fn from_reply(payload: &[u8]) -> Option<Self> {
        let body = payload.get(14..)?;
        if payload[0] != 0
            || number(payload, 1)? as usize != payload.len() - 5
            || payload[5] != 6
            || number(payload, 6)? != 0
            || number(payload, 10)? as usize != body.len()
        {
            return None;
        }
        // Element IDs are limited to 64 bytes, so their length fits one varint byte.
        let len = usize::from(*body.first()?);
        if len > 64 {
            return None;
        }
        let mut start = 5 + len;
        let first = *body.get(start)?;
        start += 1;
        let size = if first < 128 {
            usize::from(first)
        } else {
            let hi = *body.get(start)?;
            start += 1;
            usize::from(first & 127) | (usize::from(hi) << 7)
        };
        let end = start + size;
        if !(1..=8192).contains(&size) || body.len() != end + 9 {
            return None;
        }
        let position = [
            f32::from_bits(number(body, end + 1)?),
            f32::from_bits(number(body, end + 5)?),
        ];
        if !position.into_iter().all(f32::is_finite) {
            return None;
        }
        Some(Self {
            element: std::str::from_utf8(&body[1..1 + len]).ok()?.to_owned(),
            revision: number(body, 1 + len)?,
            url: std::str::from_utf8(&body[start..end]).ok()?.to_owned(),
            context: match body[end] {
                0 => false,
                1 => true,
                _ => return None,
            },
            position,
        })
    }
}

fn number(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

pub fn unstuff_mark(mark: u8) -> Option<u8> {
    STUFFING
        .iter()
        .find_map(|&(byte, code)| (code == mark).then_some(byte))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Draw {
    /// A filled polygon, or an open line strip when a stroke width is set.
    Path {
        points: Vec<[f32; 2]>,
        color: Color,
        stroke: Option<f32>,
    },
    Rect {
        bounds: Rect,
        color: Color,
    },
    Rounded {
        bounds: Rect,
        radius: [f32; 2],
        color: Color,
    },
    Text {
        at: [f32; 2],
        text: String,
        color: Color,
        scale: f32,
        font: u8,
        right: bool,
    },
    Image {
        bounds: Rect,
        id: String,
    },
}

fn units(out: &mut Vec<u8>, values: &[f32]) {
    for value in values {
        out.extend(value.to_le_bytes());
    }
}

fn var(out: &mut Vec<u8>, mut value: usize) {
    while value >= 128 {
        out.push((value as u8 & 127) | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

fn bytes(out: &mut Vec<u8>, value: &[u8]) {
    var(out, value.len());
    out.extend(value);
}

fn id(out: &mut Vec<u8>, value: &str) {
    bytes(out, value.as_bytes());
}

fn flat(out: &mut Vec<u8>, color: Color) {
    out.extend([1, 1]);
    out.extend(color);
}

fn text_parts(
    text: &str,
    mut at: [f32; 2],
    scale: f32,
    right: bool,
    limit: usize,
) -> impl Iterator<Item = ([f32; 2], &str)> {
    let mut remaining = Some(text);
    let mut right_width = if right && text.len() > limit {
        text.width()
    } else {
        0
    };
    std::iter::from_fn(move || {
        let text = remaining.take()?;
        let end = text.floor_char_boundary(text.len().min(limit));
        let (chunk, end) = if end == 0 && !text.is_empty() {
            ("?", text.chars().next().expect("nonempty text").len_utf8())
        } else {
            (&text[..end], end)
        };
        if end < text.len() {
            remaining = Some(&text[end..]);
        }
        right_width = right_width.saturating_sub(text[..end].width());
        let anchor = [at[0] - right_width as f32 * scale, at[1]];
        if !right {
            at[0] += chunk.width() as f32 * scale;
        }
        Some((anchor, chunk))
    })
}

/// Split a draw list across clipped elements without changing its paint order.
pub fn command_batches(commands: Vec<Draw>, caps: Caps, elements: usize) -> Vec<Vec<Draw>> {
    if elements == 0 {
        return Vec::new();
    }
    if commands.len() <= caps.commands
        && commands
            .iter()
            .all(|draw| !matches!(draw, Draw::Text { text, .. } if text.len() > caps.text))
    {
        return vec![commands];
    }
    let mut batches = vec![Vec::new()];
    let mut push = |draw| {
        if batches.last().expect("first batch").len() == caps.commands {
            if batches.len() == elements {
                return false;
            }
            batches.push(Vec::new());
        }
        batches.last_mut().expect("draw batch").push(draw);
        true
    };
    'commands: for command in commands {
        if let Draw::Text {
            at,
            text,
            color,
            scale,
            font,
            right,
        } = &command
        {
            if text.len() > caps.text {
                for (at, text) in text_parts(text, *at, *scale, *right, caps.text) {
                    if !push(Draw::Text {
                        at,
                        text: text.into(),
                        color: *color,
                        scale: *scale,
                        font: *font,
                        right: *right,
                    }) {
                        break 'commands;
                    }
                }
                continue;
            }
        }
        if !push(command) {
            break;
        }
    }
    batches
}

fn draw(out: &mut Vec<u8>, commands: &[Draw], caps: Caps) {
    let mut encoded = Vec::new();
    let count = encode_commands(&mut encoded, commands, caps);
    var(out, count);
    out.extend(encoded);
}

fn encode_commands(encoded: &mut Vec<u8>, commands: &[Draw], caps: Caps) -> usize {
    let mut count = 0;
    for command in commands {
        if count == caps.commands {
            break;
        }
        count += match command {
            Draw::Text {
                at,
                text,
                color,
                scale,
                font,
                right,
            } => {
                let mut written = 0;
                for (anchor, chunk) in
                    text_parts(text, *at, *scale, *right, caps.text).take(caps.commands - count)
                {
                    encoded.push(32);
                    units(encoded, &anchor);
                    encoded.push(if *right { 2 } else { 0 });
                    flat(encoded, *color);
                    encoded.push(*font);
                    units(encoded, &[*scale]);
                    bytes(encoded, chunk.as_bytes());
                    written += 1;
                }
                written
            }
            Draw::Path {
                points,
                color,
                stroke,
            } => {
                encoded.push(if stroke.is_some() { 6 } else { 1 });
                flat(encoded, *color);
                if let Some(width) = stroke {
                    units(encoded, &[*width]);
                }
                var(encoded, points.len());
                for point in points {
                    units(encoded, point);
                }
                1
            }
            Draw::Rect { bounds, color } => {
                encoded.push(2);
                flat(encoded, *color);
                encoded.push(1);
                units(encoded, bounds);
                1
            }
            Draw::Rounded {
                bounds: [x, y, w, h],
                radius: [rx, ry],
                color,
            } => {
                encoded.push(1);
                flat(encoded, *color);
                encoded.push(16);
                let (rx, ry) = (rx.min(w / 2.0), ry.min(h / 2.0));
                for (cx, cy, start) in [
                    (x + w - rx, y + ry, -90.0_f32),
                    (x + w - rx, y + h - ry, 0.0),
                    (x + rx, y + h - ry, 90.0),
                    (x + rx, y + ry, 180.0),
                ] {
                    for step in 0..4 {
                        let angle = (start + 30.0 * step as f32).to_radians();
                        units(encoded, &[cx + rx * angle.cos(), cy + ry * angle.sin()]);
                    }
                }
                1
            }
            Draw::Image { bounds, id: image } => {
                encoded.push(33);
                units(encoded, bounds);
                id(encoded, image);
                encoded.push(0);
                1
            }
        };
    }
    count
}

#[derive(Default)]
pub struct Packet(Vec<u8>);

impl Packet {
    fn frame(&mut self, kind: u8, request: u32, body: &[u8]) {
        self.0.push(kind);
        self.0.extend(request.to_le_bytes());
        self.0.extend((body.len() as u32).to_le_bytes());
        self.0.extend(body);
    }

    pub fn probe() -> Self {
        let mut packet = Self::default();
        packet.frame(1, PROBE_ID, &[]);
        packet
    }

    pub fn create(
        &mut self,
        name: &str,
        size: [f32; 2],
        order: i32,
        commands: &[Draw],
        caps: Caps,
    ) {
        let mut body = Vec::new();
        id(&mut body, name);
        draw(&mut body, commands, caps);
        units(&mut body, &[0.0, 0.0]);
        body.push(1);
        body.extend(order.to_le_bytes());
        body.push(2); // size and clip
        units(&mut body, &size);
        self.frame(3, NO_REPLY, &body);
    }

    pub fn update(&mut self, name: &str, commands: &[Draw], caps: Caps) {
        let mut body = Vec::new();
        id(&mut body, name);
        draw(&mut body, commands, caps);
        self.frame(5, NO_REPLY, &body);
    }

    /// Patch a stable, already split command batch. Prefer a single full
    /// update when reflow changes the count or more than a row and caret.
    pub fn patch(&mut self, name: &str, old: &[Draw], new: &[Draw], caps: Caps) {
        let changes = old.iter().zip(new).enumerate().filter(|(_, (a, b))| a != b);
        if old.len() != new.len() || changes.clone().nth(2).is_some() {
            self.update(name, new, caps);
            return;
        }
        for (index, (before, after)) in changes {
            let mut body = Vec::new();
            id(&mut body, name);
            var(&mut body, index);
            if let (
                Draw::Text {
                    text: a,
                    at,
                    color,
                    scale,
                    font,
                    right,
                },
                Draw::Text {
                    text: b,
                    at: pos,
                    color: ink,
                    scale: size,
                    font: face,
                    right: align,
                },
            ) = (before, after)
            {
                if (at, color, scale, font, right) == (pos, ink, size, face, align) {
                    // Veter ranges use byte offsets on UTF-8 boundaries.
                    let common = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
                    let start = a.floor_char_boundary(common);
                    let suffix = a[start..]
                        .bytes()
                        .rev()
                        .zip(b[start..].bytes().rev())
                        .take_while(|(x, y)| x == y)
                        .count();
                    let end = a.ceil_char_boundary(a.len() - suffix);
                    body.push(1);
                    var(&mut body, start);
                    var(&mut body, end);
                    bytes(&mut body, &b.as_bytes()[start..b.len() - (a.len() - end)]);
                    self.frame(7, NO_REPLY, &body);
                    continue;
                }
            }
            let count = encode_commands(&mut body, std::slice::from_ref(after), caps);
            debug_assert_eq!(count, 1);
            self.frame(6, NO_REPLY, &body);
        }
    }

    pub fn open_url(&mut self, url: &str) {
        let mut body = Vec::new();
        bytes(&mut body, url.as_bytes());
        self.frame(0x13, NO_REPLY, &body);
    }

    pub fn set_jump_targets(&mut self, name: &str, revision: u32, targets: &[(&str, &[Rect])]) {
        let mut body = Vec::new();
        id(&mut body, name);
        body.extend(revision.to_le_bytes());
        var(&mut body, targets.len());
        for (url, regions) in targets {
            bytes(&mut body, url.as_bytes());
            var(&mut body, regions.len());
            for rect in *regions {
                units(&mut body, rect);
            }
        }
        self.frame(0x12, NO_REPLY, &body);
    }

    pub fn anchor_to_viewport(&mut self, name: &str) {
        let mut body = Vec::new();
        id(&mut body, name);
        units(&mut body, &[0.0, 0.0]);
        self.frame(9, NO_REPLY, &body); // UpdateOrigin with the default viewport anchor
    }

    pub fn resize(&mut self, name: &str, size: [f32; 2]) {
        let mut body = Vec::new();
        id(&mut body, name);
        units(&mut body, &size);
        self.frame(15, NO_REPLY, &body);
    }

    pub fn delete_prefix(&mut self, prefix: &str) {
        assert!(!prefix.is_empty());
        self.remove(4, prefix, true);
        self.remove(13, prefix, true);
    }

    pub fn delete_element(&mut self, name: &str) {
        self.remove(4, name, false);
    }

    pub fn drop_image(&mut self, name: &str) {
        self.remove(13, name, false);
    }

    fn remove(&mut self, kind: u8, name: &str, prefix: bool) {
        let mut body = vec![u8::from(prefix)];
        id(&mut body, name);
        self.frame(kind, NO_REPLY, &body);
    }

    pub fn upload(&mut self, name: &str, encoding: u8, size: [u32; 2], data: &[u8]) {
        for (index, chunk) in data.chunks(32 * 1024).enumerate() {
            let offset = index * 32 * 1024;
            let mut body = Vec::new();
            id(&mut body, name);
            body.push(encoding);
            for value in [size[0], size[1], data.len() as u32, offset as u32] {
                body.extend(value.to_le_bytes());
            }
            body.extend([u8::from(offset + chunk.len() == data.len()), 1]);
            bytes(&mut body, chunk);
            self.frame(12, NO_REPLY, &body);
        }
    }

    pub fn write(self, mut writer: impl Write) -> io::Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let mut out = b"\x1b_VGE".to_vec();
        for byte in [0]
            .into_iter()
            .chain((self.0.len() as u32).to_le_bytes())
            .chain(self.0)
        {
            if let Some((_, mark)) = STUFFING.iter().find(|&&(plain, _)| plain == byte) {
                out.extend([27, *mark]);
            } else {
                out.push(byte);
            }
        }
        out.extend(b"\x1b\\");
        writer.write_all(&out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_chunks_count_toward_each_layers_command_limit() {
        let caps = Caps {
            cell: [9, 20],
            elements: 3,
            commands: 2,
            text: 4,
            image_bytes: 0,
            images: 0,
            encodings: 0,
            jump_regions: 0,
        };
        let batches = command_batches(
            vec![
                Draw::Text {
                    at: [8.0, 1.0],
                    text: "aébc".into(),
                    color: [0; 4],
                    scale: 1.0,
                    font: 0,
                    right: true,
                },
                Draw::Rect {
                    bounds: [0.0, 2.0, 1.0, 1.0],
                    color: [0; 4],
                },
            ],
            caps,
            2,
        );
        assert!(matches!(batches[0].as_slice(), [
            Draw::Text {text: head, at: [7.0, 1.0], right: true, ..},
            Draw::Text {text: tail, at: [8.0, 1.0], right: true, ..},
        ] if head == "aéb" && tail == "c"));
        assert!(matches!(batches[1].as_slice(), [Draw::Rect { .. }]));
    }
}
