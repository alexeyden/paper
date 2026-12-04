use crate::{arguments, cancelled, invalid};
use paper_core::tool::ToolResult;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

const MAX_OUTPUT_BYTES: usize = 30_000;
const MAX_EDIT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: PathBuf,
    #[serde(default, deserialize_with = "crate::optional_arg")]
    start_line: Option<u64>,
    #[serde(default, deserialize_with = "crate::optional_arg")]
    limit: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: PathBuf,
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: PathBuf,
    old_string: String,
    new_string: String,
}

fn target(cwd: &Path, path: &Path) -> io::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "path is empty"));
    }
    Ok(cwd.join(path))
}

pub(super) fn run(name: &str, cwd: &Path, args: Value, cancel: &CancellationToken) -> ToolResult {
    let result = match name {
        "fs.list" | "fs.glob" | "fs.grep" => search(name, cwd, args, cancel),
        "fs.read" => arguments(args).and_then(|args| read(cwd, args, cancel)),
        "fs.write" => arguments::<WriteArgs>(args).and_then(|args| {
            let path = target(cwd, &args.path).map_err(io_error)?;
            write(&path, args.content.as_bytes(), cancel)
        }),
        "fs.edit" => arguments(args).and_then(|args| edit(cwd, args, cancel)),
        _ => unreachable!("dispatcher selects only file tools"),
    };
    result.unwrap_or_else(|failure| failure)
}

fn io_error(error: io::Error) -> ToolResult {
    ToolResult::failure("io_error", error.to_string(), None)
}

fn open_regular(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}

fn read(cwd: &Path, args: ReadArgs, cancel: &CancellationToken) -> Result<ToolResult, ToolResult> {
    let start = args.start_line.unwrap_or(1);
    let limit = args.limit.unwrap_or(2_000);
    if start == 0 || limit == 0 || start.checked_add(limit - 1).is_none() {
        return Err(invalid(
            "start_line and limit must describe a positive line range",
        ));
    }
    let file = open_regular(&target(cwd, &args.path).map_err(io_error)?).map_err(io_error)?;
    let mut reader = BufReader::new(file);
    let mut lines = String::new();
    let mut number = 1;
    let mut emitted = 0u64;
    let mut truncated = false;
    loop {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let buffer = reader.fill_buf().map_err(io_error)?;
        if buffer.is_empty() {
            break;
        }
        if number < start {
            let count = buffer.iter().position(|b| *b == b'\n');
            let used = count.map_or(buffer.len(), |i| i + 1);
            reader.consume(used);
            number += u64::from(count.is_some());
            continue;
        }
        if emitted >= limit {
            truncated = true;
            break;
        }
        // Reserve room for the line number, the tab and the newline.
        let prefix = format!("{number}\t").len();
        let remaining = MAX_OUTPUT_BYTES.saturating_sub(lines.len());
        if remaining <= prefix + 1 {
            truncated = true;
            break;
        }
        let cap = remaining - prefix - 1;
        let mut bytes = Vec::new();
        (&mut reader)
            .take((cap + 1) as u64)
            .read_until(b'\n', &mut bytes)
            .map_err(io_error)?;
        let too_long = bytes.len() > cap;
        if too_long {
            bytes.truncate(cap);
        }
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(e) if too_long && e.error_len().is_none() => {
                std::str::from_utf8(&bytes[..e.valid_up_to()]).expect("valid prefix")
            }
            Err(_) => {
                return Err(ToolResult::failure(
                    "invalid_encoding",
                    "File is not UTF-8",
                    None,
                ))
            }
        };
        let text = text
            .strip_suffix('\n')
            .map_or(text, |line| line.strip_suffix('\r').unwrap_or(line));
        lines.push_str(&number.to_string());
        lines.push('\t');
        lines.push_str(text);
        lines.push('\n');
        emitted += 1;
        if too_long {
            truncated = true;
            break;
        }
        if number == u64::MAX {
            truncated = !reader.fill_buf().map_err(io_error)?.is_empty();
            break;
        }
        number += 1;
    }
    Ok(ToolResult::success(json!({
        "start_line": start,
        "lines": lines,
        "truncated": truncated,
    })))
}

fn edit(cwd: &Path, args: EditArgs, cancel: &CancellationToken) -> Result<ToolResult, ToolResult> {
    if args.old_string.is_empty() {
        return Err(invalid("old_string must not be empty"));
    }
    let path = target(cwd, &args.path).map_err(io_error)?;
    let mut contents = String::new();
    open_regular(&path)
        .map_err(io_error)?
        .take(MAX_EDIT_BYTES + 1)
        .read_to_string(&mut contents)
        .map_err(io_error)?;
    if contents.len() as u64 > MAX_EDIT_BYTES {
        return Err(ToolResult::failure(
            "file_too_large",
            "File exceeds edit size limit",
            None,
        ));
    }
    let Some(start) = contents.find(&args.old_string) else {
        return Err(ToolResult::failure(
            "match_missing",
            "old_string was not found",
            None,
        ));
    };
    let next = start + args.old_string.chars().next().expect("nonempty").len_utf8();
    if contents[next..].contains(&args.old_string) {
        return Err(ToolResult::failure(
            "match_ambiguous",
            "old_string occurs more than once",
            None,
        ));
    }
    contents.replace_range(start..start + args.old_string.len(), &args.new_string);
    write(&path, contents.as_bytes(), cancel)
}

fn write(
    path: &Path,
    contents: &[u8],
    cancel: &CancellationToken,
) -> Result<ToolResult, ToolResult> {
    let resolved;
    let path = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => {
            resolved = fs::canonicalize(path).map_err(io_error)?;
            &resolved
        }
        Ok(_) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => path,
        Err(e) => return Err(io_error(e)),
    };
    let permissions = match fs::metadata(path) {
        Ok(meta) if meta.is_file() => Some(meta.permissions()),
        Ok(_) => return Err(invalid("expected a regular destination file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error(e)),
    };
    let parent = path
        .parent()
        .ok_or_else(|| invalid("path has no parent directory"))?;
    let mut file = NamedTempFile::new_in(parent).map_err(io_error)?;
    file.write_all(contents).map_err(io_error)?;
    if let Some(permissions) = permissions {
        file.as_file()
            .set_permissions(permissions)
            .map_err(io_error)?;
    }
    file.as_file().sync_all().map_err(io_error)?;
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    file.persist(path).map_err(|e| io_error(e.error))?;
    Ok(ToolResult::success(json!({"bytes_written":contents.len()})))
}

const MAX_RESULTS: usize = 500;
const MAX_DIRECTORY_ENTRIES: usize = 10_000;
const MAX_VISITED: usize = 100_000;
const MAX_DEPTH: usize = 64;
const MAX_GREP_FILE: usize = 1024 * 1024;
const MAX_MATCH_BYTES: usize = 2048;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    query: String,
    path: Option<PathBuf>,
}

fn search(
    name: &str,
    cwd: &Path,
    args: Value,
    cancel: &CancellationToken,
) -> Result<ToolResult, ToolResult> {
    let (base, mode) = match name {
        "fs.list" => (arguments::<ListArgs>(args)?.path, SearchMode::List),
        "fs.glob" => {
            let args: GlobArgs = arguments(args)?;
            let pattern =
                glob::Pattern::new(&args.pattern).map_err(|error| invalid(error.to_string()))?;
            (args.path, SearchMode::Glob(pattern))
        }
        "fs.grep" => {
            let args: GrepArgs = arguments(args)?;
            if args.query.is_empty()
                || args.query.contains('\n')
                || args.query.len() > MAX_MATCH_BYTES
            {
                return Err(invalid(
                    "Expected a nonempty single-line literal of up to 2048 bytes",
                ));
            }
            (args.path, SearchMode::Grep(args.query))
        }
        _ => unreachable!(),
    };
    let root = target(cwd, base.as_deref().unwrap_or(Path::new("."))).map_err(io_error)?;
    let kind = fs::symlink_metadata(&root).map_err(io_error)?.file_type();
    let key = if kind.is_dir() {
        Path::new("")
    } else {
        root.file_name().map(Path::new).unwrap_or(&root)
    };
    if !kind.is_dir() && !matches!(mode, SearchMode::Grep(_)) {
        return Err(invalid("Expected a directory"));
    }
    let mut search = Search {
        mode,
        cancel,
        found: Vec::new(),
        omitted: 0,
        visited: 0,
        bytes: 0,
        truncated: false,
        grep_paths: HashSet::new(),
    };
    search.visit(&root, key, kind, 0)?;
    let Search {
        mode,
        found,
        omitted,
        truncated,
        ..
    } = search;
    let skipped = omitted;
    let data = match &mode {
        SearchMode::List => {
            let mut directories = Vec::new();
            let mut files = Vec::new();
            let mut symlinks = Vec::new();
            let mut other = Vec::new();
            for item in found {
                if let Found::List(name, kind) = item {
                    match kind {
                        "directory" => directories.push(name),
                        "file" => files.push(name),
                        "symlink" => symlinks.push(name),
                        _ => other.push(name),
                    }
                }
            }
            json!({
                "directories": directories,
                "files": files,
                "symlinks": symlinks,
                "other": other,
                "truncated": truncated,
                "skipped": skipped,
            })
        }
        SearchMode::Glob(_) => {
            let paths: Vec<String> = found
                .into_iter()
                .filter_map(|item| match item {
                    Found::Glob(path) => Some(path),
                    _ => None,
                })
                .collect();
            json!({"paths": paths, "truncated": truncated, "skipped": skipped})
        }
        SearchMode::Grep(_) => {
            let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
            let mut index: HashMap<String, usize> = HashMap::new();
            for item in found {
                if let Found::Grep {
                    path,
                    line,
                    text,
                    truncated: match_truncated,
                } = item
                {
                    let group = index.entry(path.clone()).or_insert_with(|| {
                        groups.push((path.clone(), Vec::new()));
                        groups.len() - 1
                    });
                    let mut value = json!({"line": line, "text": text});
                    if match_truncated {
                        value["truncated"] = json!(true);
                    }
                    groups[*group].1.push(value);
                }
            }
            let results: Vec<Value> = groups
                .into_iter()
                .map(|(path, matches)| json!({"path": path, "matches": matches}))
                .collect();
            json!({"results": results, "truncated": truncated, "skipped": skipped})
        }
    };
    Ok(ToolResult::success(data))
}

enum SearchMode {
    List,
    Glob(glob::Pattern),
    Grep(String),
}

enum Found {
    List(String, &'static str),
    Glob(String),
    Grep {
        path: String,
        line: u64,
        text: String,
        truncated: bool,
    },
}

struct Search<'a> {
    mode: SearchMode,
    cancel: &'a CancellationToken,
    found: Vec<Found>,
    omitted: usize,
    visited: usize,
    bytes: usize,
    truncated: bool,
    grep_paths: HashSet<String>,
}

impl Search<'_> {
    fn visit(
        &mut self,
        path: &Path,
        relative: &Path,
        kind: fs::FileType,
        depth: usize,
    ) -> Result<(), ToolResult> {
        if self.cancel.is_cancelled() {
            return Err(cancelled());
        }
        if self.full() || depth > MAX_DEPTH {
            self.truncated = true;
            return Ok(());
        }
        self.visited += 1;
        if !relative.as_os_str().is_empty() {
            match &self.mode {
                SearchMode::List => {
                    self.push_found(Found::List(
                        relative.to_string_lossy().into_owned(),
                        entry_kind(kind),
                    ));
                    return Ok(());
                }
                SearchMode::Glob(pattern)
                    if pattern.matches_path_with(
                        relative,
                        glob::MatchOptions {
                            require_literal_separator: true,
                            ..glob::MatchOptions::new()
                        },
                    ) =>
                {
                    let mut matched = relative.to_string_lossy().into_owned();
                    if kind.is_dir() {
                        matched.push('/');
                    }
                    self.push_found(Found::Glob(matched));
                }
                SearchMode::Grep(_) if kind.is_file() => return self.grep(path, relative, depth),
                _ => {}
            }
        }
        if !kind.is_dir() {
            return Ok(());
        }
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) if depth == 0 => return Err(io_error(error)),
            Err(_) => {
                self.omitted += 1;
                return Ok(());
            }
        };
        let mut sorted = std::collections::BTreeMap::new();
        for entry in entries {
            if self.cancel.is_cancelled() {
                return Err(cancelled());
            }
            let Ok(entry) = entry else {
                self.omitted += 1;
                continue;
            };
            sorted.insert(entry.file_name(), entry);
            if sorted.len() > MAX_DIRECTORY_ENTRIES {
                sorted.pop_last();
                self.truncated = true;
            }
        }
        for (name, entry) in sorted {
            if self.full() {
                self.truncated = true;
                break;
            }
            let Ok(kind) = entry.file_type() else {
                self.omitted += 1;
                continue;
            };
            self.visit(&entry.path(), &relative.join(name), kind, depth + 1)?;
        }
        Ok(())
    }

    fn grep(&mut self, path: &Path, relative: &Path, depth: usize) -> Result<(), ToolResult> {
        let mut bytes = Vec::new();
        let read = open_regular(path).and_then(|file| {
            file.take((MAX_GREP_FILE + 1) as u64)
                .read_to_end(&mut bytes)
        });
        if let Err(error) = read {
            if depth == 0 {
                return Err(io_error(error));
            }
            self.omitted += 1;
            return Ok(());
        }
        if bytes.len() > MAX_GREP_FILE {
            self.truncated = true;
            let end = bytes[..MAX_GREP_FILE]
                .iter()
                .rposition(|&byte| byte == b'\n')
                .map_or(0, |i| i + 1);
            bytes.truncate(end);
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            self.omitted += 1;
            return Ok(());
        };
        if text.contains('\0') {
            self.omitted += 1;
            return Ok(());
        }
        let query = match &self.mode {
            SearchMode::Grep(query) => query.clone(),
            _ => unreachable!(),
        };
        for (index, line) in text.lines().enumerate() {
            if self.cancel.is_cancelled() {
                return Err(cancelled());
            }
            if self.full() {
                self.truncated = true;
                break;
            }
            if let Some(found) = line.find(&query) {
                let (matched, truncated) = match_window(line, found);
                self.push_found(Found::Grep {
                    path: relative.to_string_lossy().into_owned(),
                    line: index as u64 + 1,
                    text: matched.to_owned(),
                    truncated,
                });
            }
        }
        Ok(())
    }

    fn full(&self) -> bool {
        self.found.len() >= MAX_RESULTS
            || self.visited >= MAX_VISITED
            || self.bytes >= MAX_OUTPUT_BYTES
    }

    fn push_found(&mut self, item: Found) {
        let size = match &item {
            Found::List(name, kind) => name.len() + kind.len() + 8,
            Found::Glob(path) => path.len() + 4,
            Found::Grep {
                path, line, text, ..
            } => {
                let path_cost = if self.grep_paths.insert(path.clone()) {
                    path.len() + 24
                } else {
                    0
                };
                text.len() + 24 + path_cost + line.to_string().len()
            }
        };
        if size > MAX_OUTPUT_BYTES.saturating_sub(self.bytes) {
            self.truncated = true;
            self.bytes = MAX_OUTPUT_BYTES;
        } else {
            self.bytes += size;
            self.found.push(item);
        }
    }
}

/// Keep the full line when it fits; otherwise return a bounded window around
/// the match so a single huge line cannot dominate the output.
fn match_window(line: &str, found: usize) -> (&str, bool) {
    if line.len() <= MAX_MATCH_BYTES {
        return (line, false);
    }
    let mut from = found.saturating_sub(160);
    while !line.is_char_boundary(from) {
        from -= 1;
    }
    let mut to = (from + MAX_MATCH_BYTES).min(line.len());
    while !line.is_char_boundary(to) {
        to -= 1;
    }
    (&line[from..to], true)
}

fn entry_kind(kind: fs::FileType) -> &'static str {
    if kind.is_symlink() {
        "symlink"
    } else if kind.is_dir() {
        "directory"
    } else if kind.is_file() {
        "file"
    } else {
        "other"
    }
}
