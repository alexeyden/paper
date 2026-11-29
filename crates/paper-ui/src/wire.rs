//! Paper's VGE v0 subset, implemented from Veter's vector-graphics-extension
//! specification at bb496b56f9f2b0d3c8c1129d873eaf518b6422e1.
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

fn draw(out: &mut Vec<u8>, commands: &[Draw], caps: Caps) {
    let mut encoded = Vec::new();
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
                let mut remaining = text.as_str();
                let mut at = *at;
                let mut right_width = if *right && remaining.len() > caps.text {
                    remaining.width()
                } else {
                    0
                };
                let mut written = 0;
                while written < caps.commands - count {
                    let mut end = remaining.len().min(caps.text);
                    while !remaining.is_char_boundary(end) {
                        end -= 1;
                    }
                    let (chunk, end) = if end == 0 && !remaining.is_empty() {
                        ("?", remaining.chars().next().unwrap().len_utf8())
                    } else {
                        (&remaining[..end], end)
                    };
                    if right_width > 0 {
                        right_width = right_width.saturating_sub(remaining[..end].width());
                    }
                    remaining = &remaining[end..];
                    let anchor = [at[0] - right_width as f32 * scale, at[1]];
                    encoded.push(32);
                    units(&mut encoded, &anchor);
                    encoded.push(if *right { 2 } else { 0 });
                    flat(&mut encoded, *color);
                    encoded.push(*font);
                    units(&mut encoded, &[*scale]);
                    bytes(&mut encoded, chunk.as_bytes());
                    written += 1;
                    if remaining.is_empty() {
                        break;
                    }
                    if !right {
                        at[0] += chunk.width() as f32 * scale;
                    }
                }
                written
            }
            Draw::Rect { bounds, color } => {
                encoded.push(2);
                flat(&mut encoded, *color);
                encoded.push(1);
                units(&mut encoded, bounds);
                1
            }
            Draw::Rounded {
                bounds: [x, y, w, h],
                radius: [rx, ry],
                color,
            } => {
                encoded.push(1);
                flat(&mut encoded, *color);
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
                        units(
                            &mut encoded,
                            &[cx + rx * angle.cos(), cy + ry * angle.sin()],
                        );
                    }
                }
                1
            }
            Draw::Image { bounds, id: image } => {
                encoded.push(33);
                units(&mut encoded, bounds);
                id(&mut encoded, image);
                encoded.push(0);
                1
            }
        };
    }
    var(out, count);
    out.extend(encoded);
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
