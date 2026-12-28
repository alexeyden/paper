pub const IMAGE_LIMIT: u64 = 12 * 1024 * 1024;
pub const IMAGE_SIDE_LIMIT: u32 = 4096;
pub const URL_PREFIX: &str = "paper-artifact:";

pub fn relative_path(path: &str) -> Option<&str> {
    let name = path.strip_prefix("artifacts/")?;
    (name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())).then_some(path)
}

pub fn local_image_path(destination: &str) -> Option<String> {
    if destination.starts_with("//") || destination.contains([':', '\0']) {
        return None;
    }
    let mut bytes = destination.bytes();
    let mut decoded = Vec::new();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            decoded.push((high * 16 + low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    let path = String::from_utf8(decoded).ok()?;
    (!path.is_empty() && !path.starts_with("//") && !path.contains([':', '\0'])).then_some(path)
}

pub const PLOT_LIMIT: usize = 64 * 1024;

/// Only session-local IDs can select a script. Never interpret a URL as a path.
pub fn plot_path(id: &str) -> Option<String> {
    let digest = id.strip_prefix("plot_")?;
    (digest.len() == 16 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| format!("artifacts/{id}"))
}

pub fn read_plot(session: &std::path::Path, id: &str) -> std::io::Result<String> {
    use std::io::{Error, Read};
    let path = plot_path(id).ok_or_else(|| Error::other("invalid vplot ID"))?;
    let mut source = String::new();
    std::fs::File::open(session.join(path))?
        .take(PLOT_LIMIT as u64 + 1)
        .read_to_string(&mut source)?;
    if source.len() > PLOT_LIMIT {
        return Err(Error::other("plot exceeds 64 KiB"));
    }
    Ok(source)
}
