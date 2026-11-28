use crate::{arguments, cancelled, invalid};
use paper_core::tool::ToolResult;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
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
    let mut lines = Vec::new();
    let mut remaining = MAX_OUTPUT_BYTES;
    let mut number = 1;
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
        if number - start >= limit || remaining < 32 {
            truncated = true;
            break;
        }
        // Reserve room for the line number and bound even a line without a newline.
        let cap = remaining - 32;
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
        lines.push(json!({"line": number, "text": text}));
        remaining -= bytes.len() + 32;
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
    Ok(ToolResult::success(
        json!({"lines":lines,"truncated":truncated}),
    ))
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
