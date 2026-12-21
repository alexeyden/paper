use super::*;
use resvg::{tiny_skia, usvg};
use std::fmt::Write as _;

fn rgb(color: &str, theme: Theme) -> Result<u32> {
    if let Some(hex) = color.strip_prefix('#') {
        ensure!(
            hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "expected #rrggbb"
        );
        return Ok(u32::from_str_radix(hex, 16)?);
    }
    let (light, dark) = match color {
        "paper" => (0xfaf5e8, 0x262421),
        "ink" => (0x282c34, 0xf2eee6),
        "muted" => (0x757983, 0xa9abb2),
        "blue" => (0x2167ba, 0x82bdff),
        "green" => (0x157550, 0x78d6a1),
        "orange" => (0xb45009, 0xffb270),
        "red" => (0xb42b31, 0xff9088),
        "purple" => (0x7549af, 0xd3a5ff),
        "accent" => (0x147971, 0x7eddd1),
        "black" => (0, 0),
        "white" => (0xffffff, 0xffffff),
        _ => bail!("unknown color {color:?}"),
    };
    Ok(if theme == Theme::Dark { dark } else { light })
}

impl Scene {
    pub fn validate(&self) -> Result<Vec<String>> {
        ensure!(
            (1..=4096).contains(&self.width) && (1..=4096).contains(&self.height),
            "canvas must be 1..4096 per side"
        );
        ensure!(
            (1..=2048).contains(&self.commands.len()),
            "expected 1..2048 drawing commands"
        );
        let mut warnings = Vec::new();
        let mut labels = Vec::new();
        let mut count = 0;
        for (i, c) in self.commands.iter().enumerate() {
            let id = i + 1;
            let (points, color): (&[Point], &str) = match c {
                Command::Path {
                    points,
                    color,
                    stroke,
                    alpha,
                } => {
                    ensure!(
                        (0.0..=128.).contains(stroke) && (0.0..=1.).contains(alpha),
                        "invalid stroke or opacity in command {id}"
                    );
                    ensure!(
                        (2 + usize::from(*stroke == 0.)..=1024).contains(&points.len()),
                        "invalid point count in command {id}"
                    );
                    (points, color)
                }
                Command::Text {
                    at: at @ [x, y],
                    text,
                    size,
                    color,
                } => {
                    ensure!(
                        (1.0..=256.).contains(size)
                            && text.len() <= 1024
                            && !text.chars().any(char::is_control),
                        "invalid text in command {id}"
                    );
                    let right = x + text.chars().count() as f32 * size * 0.6;
                    let bottom = y + size;
                    if let Some((other, ..)) = labels
                        .iter()
                        .find(|&&(_, l, t, r, b)| *x < r && *y < b && right > l && bottom > t)
                    {
                        warnings.push(format!("labels {other} and {id} may overlap"));
                    }
                    labels.push((id, *x, *y, right, bottom));
                    if right > self.width as f32 || bottom > self.height as f32 {
                        warnings.push(format!("label {id} may extend beyond canvas"));
                    }
                    (std::slice::from_ref(at), color)
                }
            };
            rgb(color, Theme::Light)?;
            count += points.len();
            ensure!(count <= 32768, "too many points");
            ensure!(
                points.iter().flatten().all(|v| v.abs() <= 1e5),
                "invalid coordinate in command {id}"
            );
            if points
                .iter()
                .any(|&[x, y]| x < 0. || y < 0. || x > self.width as f32 || y > self.height as f32)
            {
                warnings.push(format!("command {id} extends beyond canvas"));
            }
        }
        Ok(warnings)
    }

    pub fn svg(&self, theme: Theme) -> String {
        let hex = |c: &str| format!("#{:06x}", rgb(c, theme).unwrap());
        let mut s = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{}" height="{}"><rect width="100%" height="100%" fill="{}"/>"#,
            self.width,
            self.height,
            hex("paper")
        );
        for c in &self.commands {
            match c {
                Command::Path {
                    points,
                    color,
                    stroke,
                    alpha,
                } => {
                    if *stroke > 0. {
                        write!(s,r#"<polyline stroke="{}" stroke-width="{stroke}" stroke-linejoin="round" fill="none" "#,hex(color)).unwrap();
                    } else {
                        write!(s, r#"<polygon fill="{}" "#, hex(color)).unwrap();
                    }
                    write!(s, "opacity=\"{alpha}\" points=\"").unwrap();
                    for [x, y] in points {
                        write!(s, "{x},{y} ").unwrap();
                    }
                    s.push_str("\"/>\n");
                }
                Command::Text {
                    at: [x, y],
                    text,
                    size,
                    color,
                } => {
                    let safe = text
                        .replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;");
                    writeln!(s,r#"<text x="{x}" y="{}" font-family="Noto Sans Mono,DejaVu Sans Mono,monospace" font-size="{size}" fill="{}" xml:space="preserve">{safe}</text>"#,y+size*0.82,hex(color)).unwrap();
                }
            }
        }
        s.push_str("</svg>");
        s
    }

    pub fn png(
        &self,
        theme: Theme,
        width: Option<u32>,
        opts: &usvg::Options<'_>,
    ) -> Result<Vec<u8>> {
        let w = width.unwrap_or(self.width);
        let scale = w as f32 / self.width as f32;
        let h = (self.height as f32 * scale).round().max(1.) as u32;
        ensure!(h <= 4096, "scaled PNG exceeds 4096 pixels high");
        let tree = usvg::Tree::from_str(&self.svg(theme), opts)?;
        let mut image = tiny_skia::Pixmap::new(w, h).context("PNG allocation failed")?;
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut image.as_mut(),
        );
        Ok(image.encode_png()?)
    }

    // Local draw list only. The embedding application owns the VGE element.
    pub fn vge(&self, theme: Theme) -> Vec<u8> {
        fn var(out: &mut Vec<u8>, mut n: usize) {
            while n >= 128 {
                out.push(n as u8 | 128);
                n >>= 7;
            }
            out.push(n as u8);
        }
        let style = |out: &mut Vec<u8>, color: &str, alpha: f32| {
            out.extend([1, 1]);
            out.extend(&rgb(color, theme).unwrap().to_be_bytes()[1..]);
            out.push((alpha * 255.).round() as u8);
        };
        let point = |out: &mut Vec<u8>, [x, y]: Point| {
            out.extend((x / 8.).to_le_bytes());
            out.extend((y / 16.).to_le_bytes());
        };
        let mut out = b"VPL1".to_vec();
        out.extend(self.width.to_le_bytes());
        out.extend(self.height.to_le_bytes());
        var(&mut out, self.commands.len());
        for c in &self.commands {
            match c {
                Command::Path {
                    points,
                    color,
                    stroke,
                    alpha,
                } => {
                    out.push(if *stroke > 0. { 6 } else { 1 });
                    style(&mut out, color, *alpha);
                    if *stroke > 0. {
                        out.extend((stroke / 12.).to_le_bytes());
                    }
                    var(&mut out, points.len());
                    for p in points {
                        point(&mut out, *p);
                    }
                }
                Command::Text {
                    at,
                    text,
                    size,
                    color,
                } => {
                    out.push(32);
                    point(&mut out, *at);
                    out.push(0);
                    style(&mut out, color, 1.);
                    out.push(0);
                    out.extend((size / 16.).to_le_bytes());
                    var(&mut out, text.len());
                    out.extend(text.as_bytes());
                }
            }
        }
        out
    }
}

// Load bytes eagerly because the preview sandbox cannot open font files.
pub fn load_font(opts: &mut usvg::Options<'_>) -> Result<()> {
    let db = opts.fontdb_mut();
    for font in [
        "/usr/share/fonts/noto/NotoSansMono-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/dejavu/DejaVuSansMono.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(font) {
            db.load_font_data(bytes);
            if !db.is_empty() {
                break;
            }
        }
    }
    if db.is_empty() {
        let mut system = usvg::fontdb::Database::new();
        system.load_system_fonts();
        let face = system
            .faces()
            .find(|f| f.monospaced)
            .or_else(|| system.faces().next())
            .context("PNG labels require a system font")?;
        system.with_face_data(face.id, |bytes, _| db.load_font_data(bytes.to_vec()));
    }
    let family = db
        .faces()
        .find(|f| f.monospaced)
        .or_else(|| db.faces().next())
        .context("PNG labels require a system font")?
        .families[0]
        .0
        .clone();
    db.set_monospace_family(family);
    Ok(())
}
