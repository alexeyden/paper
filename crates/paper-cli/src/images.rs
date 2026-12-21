use image::{codecs::webp::WebPEncoder, imageops::FilterType, ImageEncoder, ImageReader, Limits};
use paper_core::artifact::{
    local_image_path, relative_path, IMAGE_LIMIT as FILE_LIMIT, IMAGE_SIDE_LIMIT, URL_PREFIX,
};
use paper_ui::{
    layout::diagram_source,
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

const IMAGE_LIMIT: usize = 2 * 1024 * 1024;
pub const VIEW_LIMIT: usize = 12;
const CACHE_SIZE: usize = 16;
const MISSING_CACHE_SIZE: usize = 128;
const RUNNING: usize = 4;
const RECHECK: Duration = Duration::from_secs(1);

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
    entries: HashMap<String, Entry>,
    assets: HashMap<FileVersion, Weak<Asset>>,
    pending: HashSet<String>,
    uploaded: HashSet<String>,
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
        if diagram_source(path).is_some() {
            return Some(self.entries.get(path)?.preview.as_ref()?.to_path_buf());
        }
        image_path(path, cwd, session)
    }

    pub fn request(&mut self, path: &str, cwd: &Path, session: Option<&Path>, caps: Caps) -> bool {
        let mut previous = None;
        let mut has_asset = false;
        if let Some(entry) = self.entries.get_mut(path) {
            entry.seen = self.frame;
            has_asset = entry.asset.is_some();
            if diagram_source(path).is_some() || entry.checked.elapsed() < RECHECK {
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
        if diagram_source(path).is_some() {
            self.pending.insert(path.into());
            let key = path.to_owned();
            self.jobs.spawn(async move {
                let (kind, source, dark) = diagram_source(&key).unwrap();
                let preview = match crate::diagrams::render(kind, source, dark).await {
                    Ok(preview) => preview,
                    Err(error) => return (key, ReadResult::DiagramFailed(error.to_string()), None),
                };
                tokio::task::spawn_blocking(move || {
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
        if !self.uploaded.insert(id.clone()) {
            return None;
        }
        let image = &self.entries.get(path)?.asset.as_ref()?.image;
        let mut packet = Packet::default();
        packet.upload(&id, image.encoding, image.upload_size, &image.data);
        Some(packet)
    }

    pub fn release_hidden(&mut self, visible: &HashSet<String>, packet: &mut Packet) {
        self.uploaded.retain(|id| {
            if visible.contains(id) {
                true
            } else {
                packet.drop_image(id);
                false
            }
        });
    }

    pub fn prune(&mut self) {
        self.frame += 1;
        for (loaded, limit) in [(true, CACHE_SIZE), (false, MISSING_CACHE_SIZE)] {
            let mut candidates: Vec<_> = self
                .entries
                .iter()
                .filter(|(path, entry)| {
                    entry.asset.is_some() == loaded && !self.pending.contains(*path)
                })
                .map(|(path, entry)| (entry.seen, path.clone()))
                .collect();
            if candidates.len() > limit {
                candidates.sort_unstable();
                let count = candidates.len() - limit;
                for (_, path) in candidates.into_iter().take(count) {
                    self.entries.remove(&path);
                }
            }
        }
        self.assets.retain(|_, asset| asset.strong_count() > 0);
    }

    pub fn reset(&mut self, packet: &mut Packet) {
        self.jobs.abort_all();
        // A blocking job already running can finish after a session switch.
        // Dropping its JoinSet keeps its result out of the new session's cache.
        self.jobs = JoinSet::new();
        self.pending.clear();
        self.entries.clear();
        self.assets.clear();
        for id in self.uploaded.drain() {
            packet.drop_image(&id);
        }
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
