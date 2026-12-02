use paper_core::artifact::{local_image_path, IMAGE_LIMIT, IMAGE_SIDE_LIMIT};
use pulldown_cmark::{Event, Options, Parser, Tag};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Cursor, Read},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
};

pub(crate) fn capture(markdown: &str, cwd: &Path, session: &Path) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    Parser::new_ext(
        markdown,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH,
    )
    .filter_map(|event| {
        let Event::Start(Tag::Image { dest_url, .. }) = event else {
            return None;
        };
        if dest_url.len() > 4096 {
            return None;
        }
        let local = local_image_path(&dest_url)?;
        if !seen.insert(dest_url.to_string()) {
            return None;
        }
        Some((dest_url.into_string(), cwd.join(local)))
    })
    .filter_map(|(source, file)| match persist(&file, session) {
        Ok(Some(path)) => Some((source, path)),
        Ok(None) => None,
        Err(error) => {
            eprintln!("paperd: could not persist an image artifact: {error}");
            None
        }
    })
    .collect()
}

fn persist(source: &Path, session: &Path) -> io::Result<Option<String>> {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(source)
    else {
        return Ok(None);
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > IMAGE_LIMIT {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(IMAGE_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > IMAGE_LIMIT {
        return Ok(None);
    }
    let reader = image::ImageReader::new(Cursor::new(&bytes)).with_guessed_format()?;
    let Ok((width, height)) = reader.into_dimensions() else {
        return Ok(None);
    };
    if width == 0 || height == 0 || width > IMAGE_SIDE_LIMIT || height > IMAGE_SIDE_LIMIT {
        return Ok(None);
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
    let name: String = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let dir = session.join("artifacts");
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => File::open(session)?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let path = dir.join(&name);
    if !path.is_file() {
        paper_session::atomic_write(&path, &bytes)?;
    }
    Ok(Some(format!("artifacts/{name}")))
}
