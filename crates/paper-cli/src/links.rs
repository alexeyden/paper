use crate::input::Key;
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::{env, path::Path, process::Stdio};
use tokio::process::{Child, Command};
use url::Url;

pub struct Navigation {
    destinations: Vec<String>,
    index: usize,
    choice: Option<bool>,
    pub message: Option<String>,
}

pub enum Action {
    None,
    Close,
    Copy,
    Open { graphical: bool },
}

impl Navigation {
    pub fn new(destinations: Vec<String>, index: usize, chooser: bool) -> Self {
        Self {
            destinations,
            index,
            choice: chooser.then_some(false),
            message: None,
        }
    }

    pub fn destination(&self) -> &str {
        &self.destinations[self.index]
    }

    pub fn heading(&self) -> String {
        let title = if self.choice.is_some() {
            "Open link"
        } else {
            "Links in entry"
        };
        format!(
            "{title} · {} of {}",
            self.index + 1,
            self.destinations.len()
        )
    }

    pub fn choice(&self) -> Option<bool> {
        self.choice
    }

    pub fn key(&mut self, key: Key) -> Action {
        match key {
            Key::Escape | Key::Ctrl('c') => return Action::Close,
            Key::Text(text) if text == "c" => return Action::Copy,
            Key::Text(text) if text == "o" => return Action::Open { graphical: false },
            Key::Text(text) if text == "O" && graphical_available() => {
                return Action::Open { graphical: true };
            }
            _ => {}
        }
        let previous = matches!(key, Key::Up | Key::Left | Key::BackTab);
        let next = matches!(key, Key::Down | Key::Right | Key::Tab);
        if let Some(graphical) = &mut self.choice {
            if key == Key::Enter {
                return Action::Open {
                    graphical: *graphical,
                };
            }
            if previous || next {
                *graphical = next && graphical_available();
            }
        } else if key == Key::Enter {
            self.choice = Some(false);
        } else if previous || next {
            let count = self.destinations.len();
            self.index = if previous {
                (self.index + count - 1) % count
            } else {
                (self.index + 1) % count
            };
            self.message = None;
        }
        Action::None
    }
}

pub fn graphical_available() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .all(|key| env::var_os(key).is_none_or(|value| value.is_empty()))
}

enum Target {
    Web(Url),
    File(std::path::PathBuf),
}

impl Target {
    fn resolve(destination: &str, cwd: &Path) -> Result<Self> {
        ensure!(
            !destination.is_empty() && !destination.chars().any(char::is_control),
            "Invalid link destination"
        );
        let url = match Url::parse(destination) {
            Ok(url) => url,
            Err(url::ParseError::RelativeUrlWithoutBase) => Url::from_directory_path(cwd)
                .map_err(|_| anyhow!("Invalid session working directory"))?
                .join(destination)?,
            Err(error) => return Err(error.into()),
        };
        match url.scheme() {
            "http" | "https" => Ok(Self::Web(url)),
            "file" => {
                let path = url
                    .to_file_path()
                    .map_err(|_| anyhow!("The file link is outside this host"))?;
                ensure!(
                    !path.as_os_str().as_encoded_bytes().contains(&0),
                    "Invalid file link"
                );
                Ok(Self::File(path))
            }
            scheme => bail!("Unsupported link scheme {scheme}"),
        }
    }
}

pub fn copy_destination(destination: &str, cwd: &Path) -> String {
    match Target::resolve(destination, cwd) {
        Ok(Target::File(path)) => path.to_string_lossy().into_owned(),
        _ => destination.to_owned(),
    }
}

pub struct Open {
    command: Command,
    program: String,
    pub graphical: bool,
}

impl Open {
    pub fn new(destination: &str, cwd: &Path, graphical: bool) -> Result<Self> {
        ensure!(
            !graphical || graphical_available(),
            "Graphical opening is unavailable over SSH"
        );
        let target = Target::resolve(destination, cwd)?;
        let (program, args) = if graphical {
            ("xdg-open".into(), Vec::new())
        } else {
            match &target {
                Target::Web(_) => configured_tool(&["BROWSER"], "w3m")?,
                Target::File(path) => {
                    let extension = path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .unwrap_or_default();
                    match extension.to_ascii_lowercase().as_str() {
                        "md" | "markdown" | "mdown" | "mkd" => ("vmd".into(), Vec::new()),
                        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "avif" | "mp4"
                        | "mkv" | "webm" | "mov" | "avi" => ("vplay".into(), Vec::new()),
                        _ => configured_tool(&["VISUAL", "EDITOR"], "vi")?,
                    }
                }
            }
        };
        let mut command = Command::new(&program);
        command.args(args).current_dir(cwd);
        match target {
            Target::Web(url) => command.arg(url.as_str()),
            Target::File(path) => command.arg(path),
        };
        if graphical {
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
        } else {
            command.kill_on_drop(true);
        }
        Ok(Self {
            command,
            program,
            graphical,
        })
    }

    pub fn spawn(&mut self) -> Result<Child> {
        self.command
            .spawn()
            .with_context(|| format!("Could not start {}", self.program))
    }

    pub async fn wait(&self, mut child: Child) -> Result<()> {
        let status = child.wait().await?;
        ensure!(status.success(), "{} exited with {status}", self.program);
        Ok(())
    }
}

fn configured_tool(keys: &[&str], default: &str) -> Result<(String, Vec<String>)> {
    for key in keys {
        if let Ok(value) = env::var(key) {
            let args = shlex::split(&value).ok_or_else(|| anyhow!("Invalid {key} command"))?;
            let mut args = args.into_iter();
            if let Some(program) = args.next() {
                return Ok((program, args.collect()));
            }
        }
    }
    Ok((default.into(), Vec::new()))
}
