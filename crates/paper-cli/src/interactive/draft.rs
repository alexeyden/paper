use super::*;
use paper_core::session::Draft;
use std::{
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
};

const MAX_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Default)]
pub(super) struct DraftPane {
    pub dir: PathBuf,
    pub config: Option<Draft>,
    pub viewport: Viewport,
    pub blocks: Vec<Block>,
    pub left: Option<u16>,
    pub focused: bool,
    pub search: Option<Search>,
    pub outline: Option<Toc>,
    pub bar: Option<f32>,
    stamp: Option<(u64, u64, i64, i64)>,
    error: Option<String>,
    anchor: Option<(String, f32)>,
}

impl DraftPane {
    pub fn attach(&mut self, state: &Path, session: &str) -> Result<()> {
        if self.dir.file_name().is_some_and(|id| id == session) {
            return Ok(());
        }
        anyhow::ensure!(
            Path::new(session)
                .file_name()
                .is_some_and(|id| id == session),
            "Invalid session"
        );
        *self = Self {
            dir: state.join("sessions").join(session),
            ..Self::default()
        };
        if let Some(config) = Draft::load(&self.dir)? {
            self.open(config);
        }
        Ok(())
    }

    pub fn open(&mut self, config: Draft) {
        let dir = self.dir.clone();
        let blocks = vec![Block {
            id: BlockId {
                session: format!("draft:{}", config.path.display()),
                sequence: 0,
            },
            revision: 0,
            content: Content::Markdown(String::new()),
            image_artifacts: vec![],
        }];
        *self = Self {
            dir,
            blocks,
            config: Some(config),
            ..Self::default()
        };
        self.viewport.scroll_to(0., &self.blocks);
        self.refresh();
    }

    pub fn command(&mut self, arg: &str, cwd: &Path) -> Result<String> {
        if arg == "close" {
            if self.config.is_some() {
                fs::remove_file(self.dir.join("draft.json"))?;
            }
            *self = Self {
                dir: self.dir.clone(),
                ..Self::default()
            };
            return Ok("Draft closed".into());
        }
        if arg.is_empty() || arg == "width" || arg.starts_with("width ") {
            let mut cfg = self.config.clone().context("Use /draft <path> first")?;
            if arg.is_empty() {
                cfg.visible = !cfg.visible;
            } else {
                cfg.percent = arg[5..].trim().parse().context("Use /draft width 25–75")?;
                anyhow::ensure!(
                    (25..=75).contains(&cfg.percent),
                    "Draft width must be 25–75 percent"
                );
                cfg.visible = true;
            }
            cfg.save(&self.dir)?;
            let visible = cfg.visible;
            self.config = Some(cfg);
            if visible {
                self.refresh();
            }
            self.focused = false;
            return Ok(if visible {
                "Draft shown"
            } else {
                "Draft hidden · editing stays active"
            }
            .into());
        }
        let path = cwd.join(arg);
        anyhow::ensure!(
            path.is_absolute() && !arg.chars().any(char::is_control),
            "Invalid draft path"
        );
        if !path.try_exists()? {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::File::create_new(&path)?;
        }
        let path = path.canonicalize()?;
        let meta = fs::metadata(&path)?;
        anyhow::ensure!(
            meta.is_file() && meta.len() <= MAX_BYTES,
            "Choose a regular Markdown file up to 2 MiB"
        );
        let cfg = Draft {
            path,
            visible: true,
            percent: self.config.as_ref().map_or(50, |c| c.percent),
        };
        let mut next = Self {
            dir: self.dir.clone(),
            ..Self::default()
        };
        next.open(cfg.clone());
        anyhow::ensure!(next.error.is_none(), "{}", next.error.unwrap_or_default());
        cfg.save(&self.dir)?;
        *self = next;
        Ok(format!("Draft · {arg}"))
    }

    // A second attached client may switch or close the session's draft.
    pub fn poll(&mut self) -> bool {
        if self.dir.as_os_str().is_empty() {
            return false;
        }
        if let Ok(config) = Draft::load(&self.dir) {
            if config != self.config {
                match config {
                    None => {
                        *self = Self {
                            dir: self.dir.clone(),
                            ..Self::default()
                        }
                    }
                    Some(next) if self.config.as_ref().is_some_and(|c| c.path == next.path) => {
                        self.config = Some(next)
                    }
                    Some(next) => self.open(next),
                }
                return true;
            }
        }
        self.config.as_ref().is_some_and(|c| c.visible) && self.refresh()
    }

    pub fn refresh(&mut self) -> bool {
        let Some(cfg) = &self.config else {
            return false;
        };
        let result = (|| -> Result<_> {
            let meta = fs::metadata(&cfg.path)?;
            let stamp = (meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec());
            if Some(stamp) == self.stamp && self.error.is_none() {
                return Ok(None);
            }
            anyhow::ensure!(
                meta.is_file() && meta.len() <= MAX_BYTES,
                "Expected a file up to 2 MiB"
            );
            let mut text = String::new();
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&cfg.path)?
                .take(MAX_BYTES + 1)
                .read_to_string(&mut text)?;
            anyhow::ensure!(text.len() <= MAX_BYTES as usize, "Draft exceeds 2 MiB");
            Ok(Some((stamp, text)))
        })();
        match result {
            Ok(None) => false,
            Err(e) => {
                let msg = e.to_string();
                self.error.replace(msg.clone()) != Some(msg)
            }
            Ok(Some((stamp, text))) => {
                self.stamp = Some(stamp);
                let recovered = self.error.take().is_some();
                let block = &mut self.blocks[0];
                if matches!(&block.content,Content::Markdown(old) if old==&text) {
                    return recovered;
                }
                // Use a nearby visible line to keep the reader in place when
                // paragraphs are inserted or removed above the viewport.
                let y = self.viewport.scroll() as f32;
                self.anchor = if y > 0. && self.search.is_none() {
                    self.viewport.layout(0).and_then(|l| {
                        l.visible(y, y + self.viewport.page() as f32)
                            .find_map(|item| match item {
                                layout::Item::Draw(Draw::Text { at, text, .. })
                                    if !text.trim().is_empty() =>
                                {
                                    Some((text.clone(), at[1] - y))
                                }
                                _ => None,
                            })
                    })
                } else {
                    None
                };
                block.revision += 1;
                block.content = Content::Markdown(text);
                if let Some(toc) = &mut self.outline {
                    toc.update_document(&block.content);
                }
                if let Some(search) = &mut self.search {
                    search.invalidate();
                }
                true
            }
        }
    }

    pub fn scroll(&mut self, y: f64) {
        self.viewport.scroll_to(y, &self.blocks);
    }
    pub fn blur(&mut self) {
        self.focused = false;
        self.search = None;
        self.outline = None;
    }

    pub fn toggle_outline(&mut self) {
        self.search = None;
        if self.outline.take().is_none() {
            let current = self
                .viewport
                .layout(0)
                .and_then(|l| l.heading_at(self.viewport.scroll() as f32))
                .unwrap_or(0);
            self.outline = Some(Toc::document(&self.blocks[0].content, current));
        }
    }

    pub fn key(&mut self, key: Key) {
        if let Some(toc) = &mut self.outline {
            if matches!(key, Key::Escape | Key::Ctrl('c' | 't') | Key::Click(_, 0)) {
                self.outline = None;
            } else if let Some(target) = toc.key(key) {
                self.anchor = None;
                self.viewport.jump_to(0, target.heading);
                self.outline = None;
            }
            return;
        }
        if key == Key::Ctrl('t')
            || (self.search.is_none() && matches!(&key, Key::Text(s) if s == "t"))
        {
            self.toggle_outline();
            return;
        }
        if let Some(search) = &mut self.search {
            if matches!(key, Key::Escape | Key::Ctrl('c')) {
                self.search = None;
            } else {
                search.key(key);
            }
            return;
        }
        let y = self.viewport.scroll();
        let page = self.viewport.page().max(1.);
        match key {
            Key::Ctrl('f') => self.search = Some(Search::default()),
            Key::Up => self.scroll(y - 1.),
            Key::Down => self.scroll(y + 1.),
            Key::PageUp => self.scroll(y - page),
            Key::PageDown => self.scroll(y + page),
            Key::Home => self.scroll(0.),
            Key::End => self.scroll(self.viewport.total()),
            Key::Text(s) => {
                for c in s.chars() {
                    match c {
                        'j' => self.scroll(self.viewport.scroll() + 1.),
                        'k' => self.scroll(self.viewport.scroll() - 1.),
                        'g' => self.scroll(0.),
                        'G' => self.scroll(self.viewport.total()),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    pub fn paint(
        &mut self,
        mut page: Page,
        notes: bool,
        tabs: bool,
        theme: Theme,
        images: &Images,
        visited: &HashSet<String>,
        limit: usize,
        mut id: impl FnMut(&str) -> Option<String>,
    ) -> paint::Painted {
        let cfg = self.config.as_ref().unwrap();
        let left = f32::from(self.left.unwrap());
        if let Some(toc) = &mut self.outline {
            let width = page.columns as u16;
            return paint::Painted {
                commands: toc.draw(
                    left as u16 + width,
                    width,
                    page.height,
                    theme,
                    limit,
                    true,
                    &[],
                ),
                images: Vec::new(),
                targets: Vec::new(),
                scrollbar_left: None,
            };
        }
        page.height = (page.height - 1.).max(0.);
        let geometry = Geometry {
            width: page.width,
            cell: page.cell,
        };
        let found = self
            .search
            .as_mut()
            .and_then(|s| s.update(geometry, &self.blocks, &[], false));
        self.viewport.set_search(found, &self.blocks);
        let dir = cfg.path.parent().unwrap_or(Path::new("/"));
        let resolve = |path: &str| {
            if path.contains([':', '\0']) || Path::new(path).is_absolute() {
                path.to_owned()
            } else {
                dir.join(path).to_string_lossy().into_owned()
            }
        };
        let visible = self.viewport.measure(
            &self.blocks,
            page.height as f64,
            geometry,
            theme,
            [],
            |path| images.size(&resolve(path)),
        );
        if let Some((line, delta)) = self.anchor.take() {
            let y = self.viewport.scroll() as f32;
            let target = self.viewport.layout(0).and_then(|l| {
                l.items
                    .iter()
                    .filter_map(|item| match item {
                        layout::Item::Draw(Draw::Text { at, text, .. }) if *text == line => {
                            Some(at[1] - delta)
                        }
                        _ => None,
                    })
                    .min_by(|a, b| (a - y).abs().total_cmp(&(b - y).abs()))
            });
            if let Some(target) = target {
                self.viewport.scroll_to(target as f64, &self.blocks);
            }
        }
        let mut result = paint::sheet(
            page,
            theme,
            &self.viewport,
            visible,
            Controls::Links(visited),
            limit,
            |path| id(&resolve(path)),
        );
        for path in &mut result.images {
            *path = resolve(path);
        }
        self.bar = result.scrollbar_left.map(|x| x + left);
        for target in &mut result.targets {
            target.bounds[0] += left;
            target.bounds[1] += 1.;
        }
        result.commands = result
            .commands
            .into_iter()
            .map(|d| paint::translated(d, left, 1.))
            .collect();
        let heading = if notes {
            "Notes".into()
        } else {
            cfg.path.file_name().unwrap_or_default().to_string_lossy()
        };
        let header = if let Some(search) = &self.search {
            format!("{} · {}", search.status(), search.field.draft)
        } else if let Some(error) = &self.error {
            format!("{heading} · {error}")
        } else {
            let hint = if self.focused {
                "t Outline · Ctrl-F Find · Esc Prompt"
            } else {
                "Shift-Tab Focus · t Outline"
            };
            if tabs && notes {
                hint.into()
            } else {
                format!("{heading} · {hint}")
            }
        };
        if notes
            && self.error.is_none()
            && page.height >= 3.
            && matches!(&self.blocks[0].content,Content::Markdown(s) if s.trim().is_empty())
        {
            result.commands.push(paint::text(
                [left + page.x, 2.],
                layout::elide("Add notes with /notes edit", page.width),
                theme.muted,
                false,
            ));
        }
        result.commands.push(Draw::Rect {
            bounds: [left, 0., page.columns, 1.],
            color: theme.background,
        });
        let mut inset = 1;
        if tabs && self.search.is_none() {
            for (label, selected) in [("Draft", !notes), ("Notes", notes)] {
                result.commands.push(paint::text(
                    [left + inset as f32, 0.],
                    label.to_owned(),
                    if selected { theme.accent } else { theme.muted },
                    false,
                ));
                inset += 7;
            }
        }
        result.commands.push(paint::text(
            [left + inset as f32, 0.],
            layout::elide(&header, page.columns as usize - inset - 1),
            if self.error.is_some() {
                theme.error
            } else if self.focused {
                theme.accent
            } else {
                theme.muted
            },
            false,
        ));
        result
    }
}
