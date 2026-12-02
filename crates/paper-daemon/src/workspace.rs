use paper_core::tool::{ToolCall, ToolResult};
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    io::{self, BufRead, BufReader, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

const CLAUDE_FILES: &[&str] = &["CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md"];
const AGENT_FILES: &[&str] = &["AGENTS.md", ".claude/AGENTS.md"];
const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_PROJECT_BYTES: usize = 128 * 1024;

pub(crate) fn repository(cwd: &Path) -> Option<PathBuf> {
    let cwd = cwd.canonicalize().ok()?;
    let marker = cwd
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|path| path.exists())?;
    let git_dir = if marker.is_dir() {
        marker.canonicalize().ok()?
    } else {
        let pointer = read_document(&marker).ok()?;
        let path = pointer.trim().strip_prefix("gitdir: ")?.trim();
        marker.parent()?.join(path).canonicalize().ok()?
    };
    match read_document(&git_dir.join("commondir")) {
        Ok(path) => {
            let backlink = read_document(&git_dir.join("gitdir")).ok()?;
            if git_dir.join(backlink.trim()).canonicalize().ok()? != marker.canonicalize().ok()? {
                return None;
            }
            git_dir
                .join(path.trim())
                .canonicalize()
                .ok()
                .filter(|dir| dir.is_dir())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound && git_dir.is_dir() => Some(git_dir),
        Err(_) => None,
    }
}

pub(crate) struct Project {
    cwd: PathBuf,
    root: PathBuf,
    visited: HashSet<PathBuf>,
    loaded: HashSet<PathBuf>,
    instructions: String,
}

impl Project {
    pub(crate) fn discover(cwd: &Path) -> Self {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.into());
        let mut dirs: Vec<_> = cwd.ancestors().map(Path::to_owned).collect();
        dirs.reverse();
        let root = cwd
            .ancestors()
            .find(|dir| dir.join(".git").exists())
            .or_else(|| {
                dirs.iter().map(PathBuf::as_path).find(|dir| {
                    CLAUDE_FILES
                        .iter()
                        .chain(AGENT_FILES)
                        .any(|file| dir.join(file).is_file())
                })
            })
            .unwrap_or(&cwd)
            .to_owned();
        let mut project = Self {
            cwd,
            root,
            visited: dirs.iter().cloned().collect(),
            loaded: HashSet::new(),
            instructions: String::new(),
        };
        let load = |project: &mut Self, names: &[&str]| {
            for dir in &dirs {
                let scope = if dir.starts_with(&project.root) {
                    project.root.clone()
                } else {
                    dir.clone()
                };
                for name in names {
                    project.load(&dir.join(name), &scope, 0);
                }
            }
        };
        load(&mut project, CLAUDE_FILES);
        if project.loaded.is_empty() {
            load(&mut project, AGENT_FILES);
        }
        project
    }

    pub(crate) fn instructions(&self) -> &str {
        &self.instructions
    }

    pub(crate) fn observe(&mut self, call: &ToolCall, result: &ToolResult) {
        if call.name != "fs.read" || !result.ok {
            return;
        }
        let Ok(args) = serde_json::from_str::<Value>(&call.arguments) else {
            return;
        };
        let Some(path) = args["path"].as_str() else {
            return;
        };
        let Ok(path) = self.cwd.join(path).canonicalize() else {
            return;
        };
        let root = self.root.clone();
        if !path.starts_with(&root) {
            return;
        }
        let mut dirs: Vec<_> = path
            .ancestors()
            .skip(1)
            .take_while(|dir| dir.starts_with(&root))
            .collect();
        dirs.reverse();
        for dir in dirs {
            if !self.visited.insert(dir.to_owned()) {
                continue;
            }
            let mut found = false;
            for file in CLAUDE_FILES {
                found |= self.load(&dir.join(file), &root, 0);
            }
            if !found {
                for file in AGENT_FILES {
                    self.load(&dir.join(file), &root, 0);
                }
            }
        }
    }

    fn load(&mut self, path: &Path, scope: &Path, depth: usize) -> bool {
        if depth > 5 || self.instructions.len() >= MAX_PROJECT_BYTES {
            return false;
        }
        let Ok(path) = path.canonicalize() else {
            return false;
        };
        if !path.starts_with(scope) {
            return false;
        }
        if self.loaded.contains(&path) {
            return true;
        }
        let Ok(text) = read_document(&path) else {
            return false;
        };
        let heading = format!("\n\nProject instructions from {}\n", path.display());
        if self.instructions.len() + heading.len() + text.len() > MAX_PROJECT_BYTES {
            return false;
        }
        self.loaded.insert(path.clone());
        self.instructions.push_str(&heading);
        self.instructions.push_str(&text);
        if let Some(dir) = path.parent() {
            let mut code = false;
            for event in Parser::new(&text) {
                match event {
                    Event::Start(Tag::CodeBlock(_)) => code = true,
                    Event::End(TagEnd::CodeBlock) => code = false,
                    Event::Text(text) if !code => {
                        for token in text
                            .split_whitespace()
                            .filter_map(|word| word.strip_prefix('@'))
                        {
                            let token = token.trim_end_matches([',', ';', ')']);
                            let relative = Path::new(token);
                            if !token.is_empty() && relative.is_relative() {
                                self.load(&dir.join(relative), scope, depth + 1);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        true
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
struct Metadata {
    name: Option<String>,
    description: String,
    disable_model_invocation: bool,
}

#[derive(Serialize)]
pub(crate) struct SkillSummary<'a> {
    name: &'a str,
    description: &'a str,
}

struct Skill {
    directory: PathBuf,
    metadata: Metadata,
}

#[derive(Default)]
pub(crate) struct Skills(BTreeMap<String, Skill>);

#[derive(Clone, Default)]
pub(crate) struct SkillPaths {
    home: Option<PathBuf>,
    paper: Option<PathBuf>,
}

impl SkillPaths {
    pub(crate) fn for_config(config: &Path) -> Self {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .map(|path| path.canonicalize().unwrap_or(path));
        Self {
            home,
            paper: config.parent().map(|directory| directory.join("skills")),
        }
    }

    pub(crate) fn discover(&self, cwd: &Path) -> Skills {
        let mut skills = Skills::default();
        if let Some(home) = &self.home {
            skills.scan(&home.join(".claude/skills"));
        }
        if let Some(directory) = &self.paper {
            skills.scan(directory);
        }
        let dirs: Vec<_> = cwd.ancestors().collect();
        for dir in dirs.into_iter().rev() {
            if self.home.as_deref() != Some(dir) {
                skills.scan(&dir.join(".claude/skills"));
            }
        }
        skills
    }
}

impl Skills {
    fn scan(&mut self, root: &Path) {
        let Ok(entries) = fs::read_dir(root) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let Ok(directory) = entry.path().canonicalize() else {
                continue;
            };
            let Ok((metadata, _)) = read_skill(&directory.join("SKILL.md"), false) else {
                continue;
            };
            let fallback = entry.file_name();
            let Some(name) = metadata.name.as_deref().or_else(|| fallback.to_str()) else {
                continue;
            };
            if !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
            {
                self.0.insert(
                    name.into(),
                    Skill {
                        directory,
                        metadata,
                    },
                );
            }
        }
    }

    pub(crate) fn list(&self) -> impl Iterator<Item = SkillSummary<'_>> {
        self.0.iter().map(|(name, skill)| SkillSummary {
            name,
            description: skill.metadata.description.trim(),
        })
    }

    pub(crate) fn descriptions(&self) -> String {
        let mut descriptions = String::new();
        for (name, skill) in &self.0 {
            if !skill.metadata.disable_model_invocation {
                descriptions.push_str(&format!(
                    "\n- {name}: {}",
                    skill.metadata.description.trim()
                ));
            }
        }
        if !descriptions.is_empty() {
            descriptions.insert_str(0, "\n\nAvailable skills. Use skill.load to load instructions and skill.read for supporting files:");
        }
        descriptions
    }

    pub(crate) fn has_model_skills(&self) -> bool {
        self.0
            .values()
            .any(|skill| !skill.metadata.disable_model_invocation)
    }

    pub(crate) fn load(&self, name: &str, from_model: bool) -> anyhow::Result<(PathBuf, String)> {
        let skill = self.find(name)?;
        anyhow::ensure!(
            !from_model || !skill.metadata.disable_model_invocation,
            "Skill {name} requires explicit user invocation"
        );
        let (_, body) = read_skill(&skill.directory.join("SKILL.md"), true)?;
        Ok((skill.directory.clone(), body.trim().into()))
    }

    pub(crate) fn support(
        &self,
        name: &str,
        path: &Path,
        invoked: Option<&str>,
    ) -> anyhow::Result<PathBuf> {
        let skill = self.find(name)?;
        anyhow::ensure!(
            !skill.metadata.disable_model_invocation || invoked == Some(name),
            "Skill {name} requires explicit user invocation"
        );
        anyhow::ensure!(
            path.is_relative() && !path.as_os_str().is_empty(),
            "Provide a path relative to the skill directory"
        );
        let path = skill.directory.join(path).canonicalize()?;
        anyhow::ensure!(
            path.starts_with(&skill.directory),
            "Path is outside the skill directory"
        );
        Ok(path)
    }

    fn find(&self, name: &str) -> anyhow::Result<&Skill> {
        self.0.get(name).ok_or_else(|| {
            anyhow::anyhow!("Unknown skill {name}. Use /skills to list available skills.")
        })
    }
}

fn read_skill(path: &Path, include_body: bool) -> io::Result<(Metadata, String)> {
    let mut reader = BufReader::new(open_document(path)?);
    let mut line = String::new();
    let mut bytes = reader.read_line(&mut line)?;
    let first = line.trim_start_matches('\u{feff}');
    let (metadata, mut body) = if first.trim_end() == "---" {
        let mut yaml = String::new();
        loop {
            line.clear();
            let count = reader.read_line(&mut line)?;
            bytes += count;
            if count == 0 || bytes > MAX_FILE_BYTES {
                return Err(io::Error::other("Unterminated SKILL.md front matter"));
            }
            if line.trim_end() == "---" {
                break;
            }
            yaml.push_str(&line);
        }
        let metadata = if yaml.trim().is_empty() {
            Metadata::default()
        } else {
            serde_saphyr::from_str(&yaml)
                .map_err(|_| io::Error::other("Invalid SKILL.md front matter"))?
        };
        (metadata, String::new())
    } else {
        (
            Metadata::default(),
            if include_body {
                first.into()
            } else {
                String::new()
            },
        )
    };
    if include_body {
        bytes += reader.read_to_string(&mut body)?;
    }
    if bytes > MAX_FILE_BYTES {
        return Err(io::Error::other("Instruction file exceeds 64 KiB"));
    }
    Ok((metadata, body))
}

fn open_document(path: &Path) -> io::Result<io::Take<fs::File>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Expected a regular file"));
    }
    Ok(file.take((MAX_FILE_BYTES + 1) as u64))
}

fn read_document(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    open_document(path)?.read_to_string(&mut text)?;
    if text.len() > MAX_FILE_BYTES {
        return Err(io::Error::other("Instruction file exceeds 64 KiB"));
    }
    Ok(text)
}
