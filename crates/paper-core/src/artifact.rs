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
