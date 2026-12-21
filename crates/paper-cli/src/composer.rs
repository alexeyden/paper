use crate::input::{Key, MAX_DRAFT};
use std::{fs, path::Path};
use unicode_width::UnicodeWidthChar;

#[derive(Default)]
pub struct Composer {
    pub draft: String,
    cursor: usize,
    history: Vec<String>,
    browsing: Option<(usize, String, usize)>,
    pub completion: Option<String>,
}

impl Composer {
    pub fn at_end(&self) -> bool {
        self.cursor == self.draft.len()
    }

    pub fn address(&mut self, id: &str, reply: Option<&str>) {
        let body = if self.draft.trim_start().starts_with("/agents") || self.draft == "@agent" {
            ""
        } else if self.draft.starts_with("@agent:") {
            self.draft
                .split_once(char::is_whitespace)
                .map_or("", |(_, body)| body)
        } else {
            &self.draft
        };
        self.draft = format!(
            "@agent:{id}{} {body}",
            reply.map(|id| format!("#{id}")).unwrap_or_default()
        );
        self.cursor = self.draft.len();
        self.completion = None;
    }

    pub fn accepted(&mut self, text: String) {
        let submitted_draft = self.draft == text;
        if self.history.last() != Some(&text) {
            self.history.push(text);
        }
        if submitted_draft {
            self.clear();
        }
    }

    pub fn clear(&mut self) {
        self.draft.clear();
        self.cursor = 0;
        self.browsing = None;
        self.completion = None;
    }

    pub fn edit(&mut self, key: Key) {
        self.completion = None;
        match key {
            Key::Text(text) => self.insert(&text),
            Key::Paste(text) => self.insert(&text.replace("\r\n", "\n").replace('\r', "\n")),
            Key::Newline => self.insert("\n"),
            Key::Left | Key::Ctrl('b') => self.cursor = self.previous(),
            Key::Right | Key::Ctrl('f') => self.cursor = self.next(),
            Key::Alt('b') => self.cursor -= word_distance(self.draft[..self.cursor].chars().rev()),
            Key::Alt('f') => self.cursor += word_distance(self.draft[self.cursor..].chars()),
            Key::Home | Key::Ctrl('a') => self.cursor = self.line_start(),
            Key::End | Key::Ctrl('e') => self.cursor = self.line_end(),
            Key::Backspace => {
                let previous = self.previous();
                self.draft.replace_range(previous..self.cursor, "");
                self.cursor = previous;
            }
            Key::Alt('d') => {
                let end = self.cursor + word_distance(self.draft[self.cursor..].chars());
                self.draft.replace_range(self.cursor..end, "");
            }
            Key::BackwardWordDelete | Key::Ctrl('w') => {
                let start = self.cursor - word_distance(self.draft[..self.cursor].chars().rev());
                self.draft.replace_range(start..self.cursor, "");
                self.cursor = start;
            }
            Key::Delete | Key::Ctrl('d') => self.draft.replace_range(self.cursor..self.next(), ""),
            Key::Ctrl('u') => {
                let start = self.line_start();
                self.draft.replace_range(start..self.cursor, "");
                self.cursor = start;
            }
            Key::Ctrl('k') => self.draft.replace_range(self.cursor..self.line_end(), ""),
            Key::Up if self.browsing.is_some() || self.line_start() == 0 => self.history(-1),
            Key::Down if self.browsing.is_some() || self.line_end() == self.draft.len() => {
                self.history(1)
            }
            Key::Up => self.vertical(false),
            Key::Down => self.vertical(true),
            Key::Ctrl('p') => self.history(-1),
            Key::Ctrl('n') => self.history(1),
            _ => {}
        }
    }

    fn insert(&mut self, text: &str) {
        let mut inserted = String::new();
        for ch in text
            .chars()
            .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        {
            if self.draft.len() + inserted.len() + ch.len_utf8() > MAX_DRAFT {
                break;
            }
            inserted.push(ch);
        }
        self.draft.insert_str(self.cursor, &inserted);
        self.cursor += inserted.len();
    }

    fn previous(&self) -> usize {
        self.draft[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(at, _)| at)
    }

    fn next(&self) -> usize {
        self.cursor
            + self.draft[self.cursor..]
                .chars()
                .next()
                .map_or(0, char::len_utf8)
    }

    fn line_start(&self) -> usize {
        self.draft[..self.cursor].rfind('\n').map_or(0, |at| at + 1)
    }
    fn line_end(&self) -> usize {
        self.draft[self.cursor..]
            .find('\n')
            .map_or(self.draft.len(), |at| self.cursor + at)
    }

    fn vertical(&mut self, down: bool) {
        let (start, end) = (self.line_start(), self.line_end());
        let column = self.draft[start..self.cursor].chars().count();
        let (start, line) = if down {
            let start = end + 1;
            (start, self.draft[start..].split('\n').next().unwrap_or(""))
        } else {
            let end = start - 1;
            let start = self.draft[..end].rfind('\n').map_or(0, |at| at + 1);
            (start, &self.draft[start..end])
        };
        self.cursor = start
            + line
                .char_indices()
                .nth(column)
                .map_or(line.len(), |(at, _)| at);
    }

    fn history(&mut self, direction: isize) {
        let length = self.history.len();
        if length == 0 || (self.browsing.is_none() && direction > 0) {
            return;
        }
        let (index, saved, cursor) = self
            .browsing
            .get_or_insert_with(|| (length, self.draft.clone(), self.cursor));
        *index = index.saturating_add_signed(direction).min(length);
        if *index == length {
            self.draft.clone_from(saved);
            self.cursor = *cursor;
            self.browsing = None;
        } else {
            self.draft.clone_from(&self.history[*index]);
            self.cursor = self.draft.len();
        }
    }

    /// If the current word is a file mention, Tab completes it or displays
    /// the available choices. Shift+Tab always changes focus.
    pub fn complete(&mut self, cwd: &Path) -> bool {
        let text = &self.draft[..self.cursor];
        let start = text.rfind(char::is_whitespace).map_or(0, |at| {
            at + text[at..].chars().next().map_or(0, char::len_utf8)
        });
        let Some(mention) = text[start..].strip_prefix('@') else {
            return false;
        };
        if Path::new(mention).is_absolute() {
            return false;
        }
        let (directory, prefix) = mention
            .rsplit_once('/')
            .map_or(("", mention), |(dir, prefix)| (dir, prefix));
        let Ok(entries) = fs::read_dir(cwd.join(directory)) else {
            self.completion = Some("Directory unavailable".into());
            return true;
        };
        let mut choices: Vec<_> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                if !name.starts_with(prefix)
                    || (name.starts_with('.') && !prefix.starts_with('.'))
                    || name.chars().any(|ch| ch.is_control() || ch.is_whitespace())
                {
                    return None;
                }
                let slash = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    "/"
                } else {
                    ""
                };
                Some(format!("{name}{slash}"))
            })
            .take(256)
            .collect();
        choices.sort_unstable();
        if let Some(first) = choices.first() {
            let common: String = first
                .char_indices()
                .map(|(at, ch)| at + ch.len_utf8())
                .take_while(|&end| choices.iter().all(|name| name.starts_with(&first[..end])))
                .last()
                .map_or("", |end| &first[..end])
                .into();
            self.insert(&common[prefix.len()..]);
            if choices.len() > 1 {
                self.completion = Some(choices.into_iter().take(8).collect::<Vec<_>>().join("  "));
            } else if !common.ends_with('/') {
                self.insert(" ");
            }
        } else {
            self.completion = Some("No matching files".into());
        }
        true
    }

    pub fn rows(&self, width: usize) -> (Vec<String>, [usize; 2]) {
        let width = width.max(1);
        let mut rows = Vec::new();
        let mut caret = [0, 0];
        let mut start = 0;
        for line in self.draft.split('\n') {
            let mut rest = line;
            loop {
                let mut row = String::new();
                let mut column = 0;
                let mut end = 0;
                let mut boundary = None;
                for (offset, raw) in rest.char_indices() {
                    let mut ch = if raw == '\t' { ' ' } else { raw };
                    if ch.width().unwrap_or(0) > width {
                        ch = '…';
                    }
                    let size = ch.width().unwrap_or(0);
                    if column + size > width {
                        if ch.is_whitespace() {
                            // A separator at the right edge belongs to this row.
                            end = offset + raw.len_utf8();
                        } else if let Some((word_start, shown)) = boundary {
                            row.truncate(shown);
                            end = word_start;
                        }
                        break;
                    }
                    row.push(ch);
                    column += size;
                    end = offset + raw.len_utf8();
                    if ch.is_whitespace() {
                        boundary = Some((end, row.len()));
                    }
                }
                if (start..=start + end).contains(&self.cursor) {
                    let chars_before = rest[..self.cursor - start].chars().count();
                    let x = row
                        .chars()
                        .take(chars_before)
                        .filter_map(|ch| ch.width())
                        .sum();
                    caret = [x, rows.len()];
                }
                rows.push(row);
                start += end;
                rest = &rest[end..];
                if rest.is_empty() {
                    break;
                }
            }
            start += 1;
        }
        (rows, caret)
    }
}

fn word_distance(chars: impl Iterator<Item = char>) -> usize {
    let mut in_word = false;
    chars
        .take_while(|ch| {
            if ch.is_alphanumeric() {
                in_word = true;
                true
            } else {
                !in_word
            }
        })
        .map(char::len_utf8)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Input;

    #[test]
    fn prompt_wraps_words_and_tracks_the_insertion_point() {
        let mut editor = Composer::default();
        editor.edit(Key::Paste("go café 猫猫\nabcdefg\n".into()));
        let (rows, caret) = editor.rows(5);
        assert_eq!(rows, ["go ", "café ", "猫猫", "abcde", "fg", ""]);
        assert_eq!(caret, [0, 5]);
        editor.cursor = "go ".len();
        assert_eq!(editor.rows(5).1, [0, 1]);
        editor.cursor = "go café 猫".len();
        assert_eq!(editor.rows(5).1, [2, 2]);
        assert_eq!(editor.rows(20).1, [10, 0]);

        editor.clear();
        editor.edit(Key::Text("hello world".into()));
        assert_eq!(
            editor.rows(5),
            (vec!["hello".into(), "world".into()], [5, 1])
        );
    }

    #[test]
    fn terminal_word_deletion_edits_the_draft() {
        for forward in [
            b"\x1bd".as_slice(),
            b"\x1b[100;3u",
            b"\x1b[27;3;100~",
            b"\x1b[3;5~",
        ] {
            for backward in [b"\x17".as_slice(), b"\x1b\x7f", b"\x1b[127;3u"] {
                let mut editor = Composer::default();
                editor.edit(Key::Text("one café 猫!".into()));
                let mut input = Input::default();
                for bytes in [b"\x01".as_slice(), b"\x1b[1;5C", forward, backward, b"\x04"] {
                    for byte in bytes {
                        for key in input.feed(&[*byte], false) {
                            editor.edit(key);
                        }
                    }
                }
                assert_eq!(editor.draft, "猫!");
                assert_eq!(editor.cursor, 0);
            }
        }
    }
}
