use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use image::{ImageDecoder, ImageFormat, ImageReader, Limits};
use paper_core::tool::{ImageInput, ToolResult};
use std::{
    fs::OpenOptions,
    io::{Cursor, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

const MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_IMAGES: usize = 4;

// Only explicit @ tokens in fresh user input can trigger a read.
pub fn paths(mut text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    while !text.is_empty() {
        text = text.trim_start();
        let Some(tail) = text.strip_prefix('@') else {
            text = &text[text.find(char::is_whitespace).unwrap_or(text.len())..];
            continue;
        };
        let path;
        if let Some(quoted) = tail.strip_prefix('"') {
            let Some((name, rest)) = quoted.split_once('"') else {
                break;
            };
            path = name;
            text = rest;
        } else {
            let (name, rest) = tail.split_at(tail.find(char::is_whitespace).unwrap_or(tail.len()));
            path = name.trim_end_matches([',', '.', '?', '!', ';', ':']);
            text = rest;
        }
        if !path.contains("://")
            && !path.starts_with('@')
            && matches!(
                Path::new(path)
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("png" | "jpg" | "jpeg" | "webp")
            )
        {
            paths.push(path.to_owned());
            if paths.len() > MAX_IMAGES {
                break;
            }
        }
    }
    paths
}

fn read(cwd: &Path, path: &str) -> Result<ImageInput> {
    let file = match path.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?).join(rest),
        None => cwd.join(path),
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(file)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "Expected a regular file");
    ensure!(meta.len() <= MAX_BYTES, "Image exceeds 10 MiB");
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_BYTES, "Image exceeds 10 MiB");
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    ensure!(
        matches!(
            reader.format(),
            Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP)
        ),
        "Expected PNG, JPEG or WebP"
    );
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .context("Cannot decode image within size limits")?;
    ensure!(
        decoder.total_bytes() <= 96 * 1024 * 1024,
        "Decoded image exceeds 96 MiB"
    );
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = image::DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    if image.width().max(image.height()) > 2048 {
        image = image.thumbnail(2048, 2048);
    }
    // Send only decoded pixels, without file metadata or appended data.
    let mut out = Cursor::new(Vec::new());
    image.to_rgba8().write_to(&mut out, ImageFormat::Png)?;
    ensure!(out.position() <= MAX_BYTES, "Encoded image exceeds 10 MiB");
    Ok(ImageInput(
        format!(
            "data:image/png;base64,{}",
            STANDARD.encode(out.into_inner())
        )
        .into(),
    ))
}

pub async fn load(cwd: &Path, path: String) -> Result<ImageInput> {
    let cwd = cwd.to_owned();
    tokio::task::spawn_blocking(move || read(&cwd, &path)).await?
}

pub async fn view(cwd: &Path, args: &str) -> ToolResult {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        path: String,
    }
    let Ok(Args { path }) = serde_json::from_str(args) else {
        return ToolResult::failure("invalid_arguments", "Expected a local image path", None);
    };
    match load(cwd, path).await {
        Ok(image) => {
            let mut result = ToolResult::success(serde_json::json!({"viewed":true}));
            result.image = Some(image);
            result
        }
        Err(e) => ToolResult::failure("image_error", e.to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_local_image_mentions_attach() {
        assert_eq!(
            paths(r#"Compare @a.PNG, @"/tmp/some image.jpeg" and @~/photo.webp?"#),
            ["a.PNG", "/tmp/some image.jpeg", "~/photo.webp"]
        );
        assert!(paths("x.png @report.txt a@b.png @https://host/image.png @@skip.jpg").is_empty());
        assert_eq!(
            paths("@a.png @b.png @c.png @d.png @e.png").len(),
            MAX_IMAGES + 1
        );
    }

    #[tokio::test]
    async fn rejects_invalid_and_oversize_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bad.jpg");
        std::fs::write(&file, b"plain text").unwrap();
        assert!(!view(dir.path(), r#"{"path":"bad.jpg"}"#).await.ok);
        assert!(
            !view(dir.path(), r#"{"url":"https://example.org/a.png"}"#)
                .await
                .ok
        );
        assert!(read(dir.path(), ".").is_err());
        std::fs::File::create(file)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        assert!(read(dir.path(), "bad.jpg")
            .unwrap_err()
            .to_string()
            .contains("10 MiB"));
    }
}
