use super::{
    link_destination, paint, send_file, App, Destination, Draw, Key, Packet, Terminal, Theme,
};
use anyhow::Result;
use std::path::{Path, PathBuf};
use unicode_width::UnicodeWidthStr;

enum Resource {
    Web(String),
    File(PathBuf),
}

pub(super) struct Target {
    resource: Resource,
    visited: Option<String>,
}

impl Target {
    pub(super) fn notes(dir: &Path) -> Self {
        Self {
            resource: Resource::File(dir.join(paper_core::notes::FILE)),
            visited: None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Desktop,
    Send,
    View,
    Play,
    Edit,
    EditNotes,
    Copy,
    LocalFallback,
}
use Operation::*;

impl Operation {
    fn label(self, web: bool) -> (&'static str, char) {
        match self {
            Desktop if web => ("Open in browser", 'o'),
            Desktop | Send => ("Open on desktop", 'o'),
            View => ("View in vmd", 'v'),
            Play => ("View in vplay", 'v'),
            Edit => ("Edit in nvim", 'e'),
            Copy if web => ("Copy URL", 'c'),
            Copy => ("Copy path", 'c'),
            LocalFallback | EditNotes => unreachable!(),
        }
    }
}

pub(super) struct LinkMenu {
    pub target: Target,
    anchor: [f32; 2],
    bounds: [f32; 4],
    items: Vec<Operation>,
    selected: usize,
}

pub(super) enum Choice {
    Stay,
    Cancel,
    Run(Operation),
}

impl LinkMenu {
    fn new(target: Target, anchor: [f32; 2], remote: bool, picture: bool) -> Self {
        let mut items = Vec::new();
        match &target.resource {
            Resource::Web(_) => items.push(Desktop),
            Resource::File(path) => {
                if !remote {
                    items.push(Desktop);
                }
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                // Match vplay’s still and video playlists. Inline pictures
                // can also be extensionless artifacts or diagram previews.
                let media = picture
                    || matches!(
                        ext.as_str(),
                        "png"
                            | "jpg"
                            | "jpeg"
                            | "jpe"
                            | "jfif"
                            | "webp"
                            | "mp4"
                            | "mkv"
                            | "webm"
                            | "mov"
                            | "avi"
                            | "m4v"
                            | "mpg"
                            | "mpeg"
                            | "wmv"
                            | "flv"
                            | "ts"
                            | "gif"
                            | "ogv"
                            | "3gp"
                    );
                if media {
                    items.push(Play);
                } else if matches!(ext.as_str(), "md" | "markdown" | "mdown") {
                    items.push(View);
                }
                // .ts can be either TypeScript or an MPEG transport stream.
                if (!media || ext == "ts") && !matches!(ext.as_str(), "pdf" | "zip" | "mp3" | "gz")
                {
                    items.push(Edit);
                }
                if remote {
                    items.push(Send);
                }
            }
        }
        items.push(Copy);
        Self {
            target,
            anchor,
            bounds: [0.; 4],
            items,
            selected: 0,
        }
    }

    pub fn key(&mut self, key: Key) -> Choice {
        let len = self.items.len();
        match key {
            Key::Escape | Key::Ctrl('c') => return Choice::Cancel,
            Key::Enter => return Choice::Run(self.items[self.selected]),
            Key::Up | Key::BackTab => self.selected = (self.selected + len - 1) % len,
            Key::Down | Key::Tab => self.selected = (self.selected + 1) % len,
            Key::Text(s) => {
                let web = matches!(self.target.resource, Resource::Web(_));
                if let Some(&op) = self
                    .items
                    .iter()
                    .find(|op| s == op.label(web).1.to_string())
                {
                    return Choice::Run(op);
                }
            }
            Key::Click(col, row) => {
                let [x, y, w, _] = self.bounds;
                let cx = f32::from(col) + 0.5;
                let cy = f32::from(row) + 0.5 - y - 1.;
                if cx >= x && cx < x + w && cy >= 0. && cy < len as f32 {
                    return Choice::Run(self.items[cy as usize]);
                }
                return Choice::Cancel;
            }
            _ => {}
        }
        Choice::Stay
    }

    pub fn draw(&mut self, out: &mut Vec<Draw>, cols: u16, rows: u16, t: Theme) {
        let w = f32::from(cols).min(32.);
        let h = self.items.len() as f32 + 1.;
        let x = self.anchor[0]
            .floor()
            .clamp(0., (f32::from(cols) - w).max(0.));
        let y = (self.anchor[1].floor() + 1.).clamp(0., (f32::from(rows) - h).max(0.));
        self.bounds = [x, y, w, h];
        let (title, web) = match &self.target.resource {
            Resource::Web(url) => (url.as_str(), true),
            Resource::File(path) => (
                path.file_name().and_then(|s| s.to_str()).unwrap_or("File"),
                false,
            ),
        };
        let fit = |text: &str, room: usize| {
            if text.width() <= room {
                return text.to_owned();
            }
            let mut s = String::new();
            for c in text.chars() {
                if s.width() + unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) >= room {
                    break;
                }
                s.push(c);
            }
            s.push('…');
            s
        };
        for (bounds, color) in [
            ([x + 0.35, y + 0.2, w, h], t.shadow),
            ([x - 0.1, y - 0.06, w + 0.2, h + 0.12], t.rule),
            ([x, y, w, h], t.paper),
        ] {
            out.push(Draw::Rounded {
                bounds,
                radius: [0.5, 0.25],
                color,
            });
        }
        out.push(paint::text(
            [x + 1., y],
            fit(title, (w as usize).saturating_sub(2)),
            t.muted,
            false,
        ));
        for (i, &item) in self.items.iter().enumerate() {
            let row = y + 1. + i as f32;
            let (label, key) = item.label(web);
            let selected = i == self.selected;
            if selected {
                out.push(Draw::Rect {
                    bounds: [x, row, w, 1.],
                    color: t.accent,
                });
            }
            out.push(paint::text(
                [x + 1., row],
                fit(label, (w as usize).saturating_sub(4)),
                if selected { t.paper } else { t.ink },
                false,
            ));
            out.push(paint::text(
                [x + w - 1., row],
                key.to_string(),
                if selected { t.paper } else { t.muted },
                true,
            ));
        }
    }
}

impl App {
    pub(super) fn activate(&mut self, index: usize, gesture: Option<(bool, [f32; 2])>) {
        let Some(action) = self.sheet_actions.get(index) else {
            return;
        };
        self.dirty = true;
        let (context, position) = gesture.unwrap_or((false, [0., 0.]));
        let target = match &action.destination {
            Destination::Picture(path) => Target {
                resource: Resource::File(path.clone()),
                visited: None,
            },
            Destination::Link(raw) => {
                let value = match link_destination(raw, Path::new(&self.transcript.cwd)) {
                    Ok(value) => value,
                    Err(error) => {
                        self.set_command_notice(Some(error.to_string()));
                        return;
                    }
                };
                let resource = if Path::new(&value).is_absolute() {
                    Resource::File(value.into())
                } else {
                    // Default HTTP(S) activations have already opened in Veter.
                    if gesture.is_some() && !context && !action.url.starts_with("paper:") {
                        self.visited_links.insert(raw.clone());
                        return;
                    }
                    Resource::Web(value.to_string_lossy().into_owned())
                };
                Target {
                    resource,
                    visited: Some(raw.clone()),
                }
            }
        };
        let remote = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
            .iter()
            .any(|key| std::env::var_os(key).is_some());
        if remote && gesture.is_none() && matches!(target.resource, Resource::Web(_)) {
            self.set_command_notice(Some(
                "Use Ctrl+Shift+F to open this web link in Veter".into(),
            ));
            return;
        }
        if context || remote && matches!(target.resource, Resource::File(_)) {
            self.link_menu = Some(LinkMenu::new(
                target,
                position,
                remote,
                matches!(action.destination, Destination::Picture(_)),
            ));
            return;
        }
        let op = if gesture.is_none() {
            LocalFallback
        } else {
            Desktop
        };
        self.link_job = Some((op, target));
    }

    pub(super) async fn perform_link(
        &mut self,
        op: Operation,
        target: Target,
        terminal: &mut Terminal,
    ) -> Result<()> {
        let text = || match &target.resource {
            Resource::File(path) => path.to_string_lossy().into_owned(),
            Resource::Web(url) => url.clone(),
        };
        self.dirty = true;
        let result = match op {
            Copy => {
                terminal.copy(&text())?;
                self.set_command_notice(Some("Copied to clipboard".into()));
                return Ok(());
            }
            Desktop => {
                let url = match &target.resource {
                    Resource::Web(url) => Some(url.clone()),
                    Resource::File(path) => url::Url::from_file_path(path).ok().map(String::from),
                };
                if let Some(url) = url.filter(|s| s.len() <= 8192) {
                    let mut packet = Packet::default();
                    packet.open_url(&url);
                    terminal.send(packet)?;
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("Cannot encode this file URL"))
                }
            }
            LocalFallback => {
                let text = text();
                self.opening_links.spawn(async move {
                    let status = tokio::process::Command::new("xdg-open")
                        .arg(text)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .await?;
                    anyhow::ensure!(status.success(), "Could not open link ({status})");
                    Ok(())
                });
                Ok(())
            }
            Send => {
                // Only an explicit menu choice gives vsend exclusive use of the PTY.
                let Resource::File(path) = &target.resource else {
                    return Ok(());
                };
                let result = send_file(path).await;
                if result.is_ok() {
                    self.set_command_notice(Some("File sent to Veter".into()));
                }
                result
            }
            View | Play | Edit | EditNotes => {
                let Resource::File(path) = &target.resource else {
                    return Ok(());
                };
                let editor;
                let _lock;
                let (tool, args): (&str, &[String]) = match op {
                    View => ("vmd", &[]),
                    Play => ("vplay", &[]),
                    Edit => ("nvim", &[]),
                    EditNotes => {
                        _lock = match paper_core::notes::lock(path.parent().unwrap()) {
                            Ok(lock) => lock,
                            Err(e) => {
                                self.set_command_notice(Some(e.to_string()));
                                return Ok(());
                            }
                        };
                        let command = std::env::var("EDITOR")
                            .ok()
                            .filter(|v| !v.trim().is_empty())
                            .unwrap_or_else(|| "nvim".into());
                        editor = shlex::split(&command).unwrap_or_default();
                        let Some((tool, args)) = editor.split_first() else {
                            self.set_command_notice(Some("Invalid $EDITOR".into()));
                            return Ok(());
                        };
                        (tool, args)
                    }
                    _ => unreachable!(),
                };
                terminal.suspend()?;
                let outcome = tokio::process::Command::new(tool)
                    .args(args)
                    .arg(path)
                    .kill_on_drop(true)
                    .status()
                    .await;
                terminal.enter()?;
                self.panel.poll();
                self.sheet = Default::default();
                self.chrome = Default::default();
                // suspend already removed every uploaded image by prefix.
                self.images = Default::default();
                self.input_pending = true;
                match outcome {
                    Ok(s) if s.success() => Ok(()),
                    Ok(s) => Err(anyhow::anyhow!("{tool} exited with {s}")),
                    Err(e) => Err(anyhow::anyhow!("Could not run {tool}: {e}")),
                }
            }
        };
        match result {
            Err(e) => self.set_command_notice(Some(e.to_string())),
            Ok(()) => {
                if let Some(link) = target.visited {
                    self.visited_links.insert(link);
                }
            }
        }
        Ok(())
    }
}
