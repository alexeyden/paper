use image::{codecs::webp::WebPEncoder, imageops::FilterType, ImageEncoder, ImageReader, Limits};
use paper_core::artifact::{
    local_image_path, read_plot, relative_path, IMAGE_LIMIT as FILE_LIMIT, IMAGE_SIDE_LIMIT,
    URL_PREFIX,
};
use paper_ui::{
    layout::{diagram_source, Diagram},
    wire::{Caps, Packet},
};
use std::{
    collections::{HashMap, HashSet},
    fs::{File, Metadata, OpenOptions},
    io::{Cursor, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use tokio::task::JoinSet;

// Bound hidden textures by decoded RGBA size, even for compressed uploads.
const HIDDEN_BYTES: u64 = 32 * 1024 * 1024;
const IMAGE_LIMIT: usize = 2 * 1024 * 1024;
const VIEW_LIMIT: usize = 12;
const EQUATION_LIMIT: usize = 256;
const EQUATION_BYTES: usize = 256 * 1024;
const EQUATION_CACHE: usize = EQUATION_LIMIT + 64;
const CACHE_SIZE: usize = 16;
const MISSING_CACHE_SIZE: usize = 128;
const RUNNING: usize = 4;
const RECHECK: Duration = Duration::from_secs(1);

fn equation(path: &str) -> bool {
    matches!(
        diagram_source(path),
        Some((Diagram::InlineMath | Diagram::Math, ..))
    )
}

// Apply the same quotas when requesting previews and when drawing them.
// Repeated uses of the same image only consume one terminal slot.
pub struct ImageBudget {
    remaining: usize,
    images: usize,
    equations: usize,
}

impl ImageBudget {
    pub fn new(terminal_limit: usize) -> Self {
        Self {
            remaining: terminal_limit,
            images: VIEW_LIMIT,
            equations: EQUATION_LIMIT,
        }
    }

    pub fn admit(&mut self, path: &str, available: impl FnOnce() -> bool) -> bool {
        let slots = if equation(path) {
            &mut self.equations
        } else {
            &mut self.images
        };
        if self.remaining == 0 || *slots == 0 || !available() {
            return false;
        }
        *slots -= 1;
        self.remaining -= 1;
        true
    }
}

struct Encoded {
    original_size: [u32; 2],
    upload_size: [u32; 2],
    encoding: u8,
    data: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FileVersion {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<Metadata> for FileVersion {
    fn from(metadata: Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

struct Asset {
    serial: u64,
    image: Encoded,
}

struct Entry {
    preview: Option<tempfile::TempPath>,
    version: Option<FileVersion>,
    seen: u64,
    checked: Instant,
    asset: Option<Arc<Asset>>,
}

enum ReadResult {
    Unchanged,
    DiagramFailed(String),
    Loaded(Option<FileVersion>, Option<Encoded>),
}

#[derive(Default)]
pub struct Images {
    serial: u64,
    frame: u64,
    needs_prune: bool,
    entries: HashMap<String, Entry>,
    assets: HashMap<FileVersion, Weak<Asset>>,
    pending: HashSet<String>,
    uploaded: HashMap<String, (u64, Weak<Asset>)>,
    jobs: JoinSet<(String, ReadResult, Option<tempfile::TempPath>)>,
}

fn image_path(path: &str, cwd: &Path, session: Option<&Path>) -> Option<std::path::PathBuf> {
    if let Some(artifact) = path.strip_prefix(URL_PREFIX) {
        session
            .zip(relative_path(artifact))
            .map(|(dir, path)| dir.join(path))
    } else {
        local_image_path(path).map(|path| cwd.join(path))
    }
}

impl Images {
    pub fn size(&self, path: &str) -> Option<[u32; 2]> {
        Some(self.entries.get(path)?.asset.as_ref()?.image.original_size)
    }

    pub fn id(&self, path: &str, prefix: &str) -> Option<String> {
        let asset = self.entries.get(path)?.asset.as_ref()?;
        Some(format!("{prefix}img.{}", asset.serial))
    }

    pub fn open_path(
        &self,
        path: &str,
        cwd: &Path,
        session: Option<&Path>,
    ) -> Option<std::path::PathBuf> {
        if diagram_source(path).is_some() || path.starts_with("vplot:") {
            return Some(self.entries.get(path)?.preview.as_ref()?.to_path_buf());
        }
        image_path(path, cwd, session)
    }

    pub fn request(
        &mut self,
        path: &str,
        cwd: &Path,
        session: Option<&Path>,
        caps: Caps,
        dark: bool,
    ) -> bool {
        let mut previous = None;
        let mut has_asset = false;
        if let Some(entry) = self.entries.get_mut(path) {
            entry.seen = self.frame;
            has_asset = entry.asset.is_some();
            if diagram_source(path).is_some()
                || path.starts_with("vplot:")
                || entry.checked.elapsed() < RECHECK
            {
                return has_asset;
            }
            previous = entry.version;
        }
        if self.pending.contains(path) {
            return true;
        }
        if self.pending.len() >= RUNNING
            || caps.images == 0
            || caps.image_bytes == 0
            || caps.encodings & 3 == 0
        {
            return has_asset;
        }
        if diagram_source(path).is_some() || path.starts_with("vplot:") {
            let session = session.map(Path::to_owned);
            self.pending.insert(path.into());
            let key = path.to_owned();
            self.jobs.spawn(async move {
                let stored;
                let (kind, source, dark) = if let Some(id) = key.strip_prefix("vplot:") {
                    let id = id.to_owned();
                    let source = tokio::task::spawn_blocking(move || {
                        read_plot(session.as_deref()?, &id).ok()
                    })
                    .await;
                    let Ok(Some(source)) = source else {
                        return (
                            key,
                            ReadResult::DiagramFailed("Unknown vplot ID".into()),
                            None,
                        );
                    };
                    stored = source;
                    (Diagram::Vplot, stored.as_str(), dark)
                } else {
                    diagram_source(&key).unwrap()
                };
                let preview = match crate::diagrams::render(kind, source, dark).await {
                    Ok(preview) => preview,
                    Err(error) => return (key, ReadResult::DiagramFailed(error.to_string()), None),
                };
                tokio::task::spawn_blocking(move || {
                    let mut caps = caps;
                    if matches!(kind, Diagram::InlineMath | Diagram::Math) {
                        caps.image_bytes = caps.image_bytes.min(EQUATION_BYTES);
                    }
                    let result = read(&preview, caps, None);
                    (key, result, Some(preview))
                })
                .await
                .expect("diagram decoder")
            });
            return true;
        }
        let Some(file) = image_path(path, cwd, session) else {
            return false;
        };
        self.pending.insert(path.into());
        let path = path.to_owned();
        self.jobs
            .spawn_blocking(move || (path, read(&file, caps, previous), None));
        true
    }

    pub async fn complete(&mut self) -> (bool, Option<String>) {
        if self.jobs.is_empty() {
            return std::future::pending().await;
        }
        let Some(Ok((path, result, preview))) = self.jobs.join_next().await else {
            return (false, None);
        };
        self.pending.remove(&path);
        if let ReadResult::Unchanged = result {
            if let Some(entry) = self.entries.get_mut(&path) {
                entry.checked = Instant::now();
            }
            return (true, None);
        }
        let (version, image, error) = match result {
            ReadResult::Loaded(version, image) => (version, image, None),
            ReadResult::DiagramFailed(error) => (None, None, Some(error)),
            ReadResult::Unchanged => unreachable!(),
        };
        let asset = version.zip(image).map(|(version, image)| {
            if let Some(asset) = self.assets.get(&version).and_then(Weak::upgrade) {
                return asset;
            }
            self.serial += 1;
            let asset = Arc::new(Asset {
                serial: self.serial,
                image,
            });
            self.assets.insert(version, Arc::downgrade(&asset));
            asset
        });
        self.needs_prune = true;
        self.entries.insert(
            path,
            Entry {
                preview: preview.filter(|_| asset.is_some()),
                version,
                seen: self.frame,
                checked: Instant::now(),
                asset,
            },
        );
        (true, error)
    }

    pub fn upload(&mut self, path: &str, prefix: &str) -> Option<Packet> {
        let id = self.id(path, prefix)?;
        let asset = self.entries.get(path)?.asset.as_ref()?;
        if self
            .uploaded
            .insert(id.clone(), (self.frame, Arc::downgrade(asset)))
            .is_some()
        {
            return None;
        }
        let image = &asset.image;
        let mut packet = Packet::default();
        packet.upload(&id, image.encoding, image.upload_size, &image.data);
        Some(packet)
    }

    // Keep the most recently displayed textures while their source is cached.
    // Only the slots needed for this frame must be freed before new uploads.
    pub fn evictions(
        &mut self,
        visible: &HashSet<String>,
        limit: usize,
    ) -> (HashSet<String>, Vec<String>) {
        let mut hidden = Vec::new();
        for (id, (seen, asset)) in &self.uploaded {
            if visible.contains(id) {
                continue;
            }
            let bytes = asset.upgrade().map(|asset| {
                let [w, h] = asset.image.upload_size;
                u64::from(w) * u64::from(h) * 4
            });
            hidden.push((bytes.is_some(), *seen, id, bytes));
        }
        hidden.sort_unstable();
        let shortage = (visible.len() + hidden.len()).saturating_sub(limit);
        let mut remaining = HIDDEN_BYTES;
        let mut before = HashSet::new();
        let mut after = Vec::new();
        for (index, (_, _, id, bytes)) in hidden.into_iter().enumerate().rev() {
            if index < shortage {
                before.insert(id.clone());
            } else if let Some(size) = bytes.filter(|&size| size <= remaining) {
                remaining -= size;
            } else {
                after.push(id.clone());
            }
        }
        for id in before.iter().chain(&after) {
            self.uploaded.remove(id);
        }
        (before, after)
    }

    pub fn prune(&mut self) {
        self.frame += 1;
        if !std::mem::take(&mut self.needs_prune) {
            return;
        }
        for (loaded, math, limit) in [
            (true, false, CACHE_SIZE),
            (true, true, EQUATION_CACHE),
            (false, false, MISSING_CACHE_SIZE),
        ] {
            let mut candidates: Vec<_> = self
                .entries
                .iter()
                .filter(|(path, entry)| {
                    entry.asset.is_some() == loaded
                        && (!loaded || equation(path) == math)
                        && !self.pending.contains(*path)
                })
                .map(|(path, entry)| (entry.seen, path))
                .collect();
            if candidates.len() > limit {
                candidates.sort_unstable();
                let count = candidates.len() - limit;
                let evicted: Vec<_> = candidates
                    .into_iter()
                    .take(count)
                    .map(|(_, path)| path.clone())
                    .collect();
                for path in evicted {
                    self.entries.remove(&path);
                }
            }
        }
        self.assets.retain(|_, asset| asset.strong_count() > 0);
    }

    pub fn reset(&mut self) {
        self.jobs.abort_all();
        // A blocking job already running can finish after a session switch.
        // Dropping its JoinSet keeps its result out of the new session's cache.
        self.jobs = JoinSet::new();
        self.pending.clear();
        self.entries.clear();
        self.assets.clear();
        // The next sheet update retires the expired uploads after replacing
        // the previous session's draw commands.
    }
}

fn read(path: &Path, caps: Caps, previous: Option<FileVersion>) -> ReadResult {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    else {
        return ReadResult::Loaded(None, None);
    };
    let Ok(metadata) = file.metadata() else {
        return ReadResult::Loaded(None, None);
    };
    if !metadata.is_file() || metadata.len() > FILE_LIMIT {
        return ReadResult::Loaded(None, None);
    }
    let version = FileVersion::from(metadata);
    if previous == Some(version) {
        return ReadResult::Unchanged;
    }
    ReadResult::Loaded(Some(version), decode(file, caps))
}

fn decode(file: File, caps: Caps) -> Option<Encoded> {
    let mut contents = Vec::new();
    file.take(FILE_LIMIT + 1).read_to_end(&mut contents).ok()?;
    if contents.len() as u64 > FILE_LIMIT {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(contents))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(IMAGE_SIDE_LIMIT);
    limits.max_image_height = Some(IMAGE_SIDE_LIMIT);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let mut image = reader.decode().ok()?;
    let cap = caps.image_bytes.min(IMAGE_LIMIT);
    let original_size = [image.width(), image.height()];
    loop {
        let size = [image.width(), image.height()];
        if caps.encodings & 1 != 0 && u64::from(size[0]) * u64::from(size[1]) * 4 <= cap as u64 {
            return Some(Encoded {
                original_size,
                upload_size: size,
                encoding: 1,
                data: image.into_rgba8().into_raw(),
            });
        }
        if caps.encodings & 2 != 0 {
            let mut data = Vec::new();
            WebPEncoder::new_lossless(&mut data)
                .write_image(
                    image.to_rgba8().as_raw(),
                    size[0],
                    size[1],
                    image::ExtendedColorType::Rgba8,
                )
                .ok()?;
            if data.len() <= cap {
                return Some(Encoded {
                    original_size,
                    upload_size: size,
                    encoding: 2,
                    data,
                });
            }
        }
        if size.iter().all(|&side| side <= 1) {
            return None;
        }
        image = image.resize(
            (size[0] / 2).max(1),
            (size[1] / 2).max(1),
            FilterType::Triangle,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_textures_obey_decoded_byte_budget_and_expire_on_reset() {
        let mut images = Images::default();
        for serial in 1..=4 {
            let size = [2048, 2048]; // 16 MiB decoded, regardless of compressed size.
            let asset = Arc::new(Asset {
                serial,
                image: Encoded {
                    original_size: size,
                    upload_size: size,
                    encoding: 2,
                    data: vec![0],
                },
            });
            images
                .uploaded
                .insert(serial.to_string(), (serial, Arc::downgrade(&asset)));
            images.entries.insert(
                serial.to_string(),
                Entry {
                    preview: None,
                    version: None,
                    seen: serial,
                    checked: Instant::now(),
                    asset: Some(asset),
                },
            );
        }
        let visible = HashSet::from(["1".to_string()]);
        let (before, after) = images.evictions(&visible, 4);
        assert!(before.is_empty());
        assert_eq!(after, ["2"]);
        images.reset();
        let (before, after) = images.evictions(&HashSet::new(), 4);
        assert!(before.is_empty());
        assert_eq!(after.len(), 3);
        assert!(images.uploaded.is_empty());
    }

    #[test]
    fn equation_slots_are_independent_but_share_the_terminal_limit() {
        let mut budget = ImageBudget::new(1024);
        for _ in 0..VIEW_LIMIT {
            assert!(budget.admit("photo.png", || true));
        }
        assert!(!budget.admit("\0mermaid:dark:graph", || true));
        for _ in 0..EQUATION_LIMIT {
            assert!(budget.admit("\0inline:dark:x", || true));
        }
        assert!(!budget.admit("\0math:light:y", || true));

        let mut budget = ImageBudget::new(2);
        assert!(!budget.admit("missing", || false));
        assert!(budget.admit("\0math:dark:y", || true));
        assert!(budget.admit("photo.png", || true));
        assert!(!budget.admit("\0inline:light:x", || true));
    }
}
