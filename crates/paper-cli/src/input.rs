#[derive(Debug, PartialEq)]
pub enum Key {
    Text(String),
    Paste(String),
    Enter,
    Newline,
    Tab,
    BackTab,
    Escape,
    Backspace,
    BackwardWordDelete,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Ctrl(char),
    Alt(char),
    Wheel(i32, u16, u16),
    Click(u16, u16),
}

const PASTE_END: &[u8] = b"\x1b[201~";
pub const MAX_DRAFT: usize = 256 * 1024;

#[derive(Default)]
pub struct Input {
    bytes: Vec<u8>,
    paste: Option<Vec<u8>>,
}

impl Input {
    pub fn waiting_escape(&self) -> bool {
        self.paste.is_none() && self.bytes == [27]
    }

    pub fn feed(&mut self, bytes: &[u8], expire_escape: bool) -> Vec<Key> {
        self.bytes.extend_from_slice(bytes);
        let mut keys = Vec::new();
        let mut rest = self.bytes.as_slice();
        while let Some(&first) = rest.first() {
            if let Some(paste) = &mut self.paste {
                if let Some(end) = rest
                    .windows(PASTE_END.len())
                    .position(|chunk| chunk == PASTE_END)
                {
                    paste
                        .extend_from_slice(&rest[..end.min(MAX_DRAFT.saturating_sub(paste.len()))]);
                    keys.push(Key::Paste(String::from_utf8_lossy(paste).into_owned()));
                    self.paste = None;
                    rest = &rest[end + PASTE_END.len()..];
                    continue;
                }
                let tail = (1..PASTE_END.len())
                    .rev()
                    .find(|&n| rest.ends_with(&PASTE_END[..n]))
                    .unwrap_or(0);
                let count = rest.len() - tail;
                paste.extend_from_slice(&rest[..count.min(MAX_DRAFT.saturating_sub(paste.len()))]);
                rest = &rest[count..];
                break;
            }
            let (read, key) = match first {
                27 => match rest.get(1) {
                    None if !expire_escape => break,
                    Some(b'[' | b'O') => {
                        let sequence = &rest[2..];
                        let Some(end) = sequence
                            .iter()
                            .position(|byte| (0x40..=0x7e).contains(byte))
                        else {
                            if sequence.len() <= 64 {
                                break;
                            }
                            rest = &rest[2..];
                            continue;
                        };
                        if sequence[..=end] == *b"200~" {
                            self.paste = Some(Vec::new());
                            (end + 3, None)
                        } else {
                            (end + 3, csi(&sequence[..=end]))
                        }
                    }
                    Some(b'\r' | b'\n') => (2, Some(Key::Newline)),
                    Some(8 | 127) => (2, Some(Key::BackwardWordDelete)),
                    Some(key @ (b'b' | b'B' | b'd' | b'D' | b'f' | b'F')) => {
                        (2, Some(Key::Alt(char::from(key.to_ascii_lowercase()))))
                    }
                    Some(_) => (1, Some(Key::Escape)),
                    None => (1, Some(Key::Escape)),
                },
                8 | 127 => (1, Some(Key::Backspace)),
                9 => (1, Some(Key::Tab)),
                10 => (1, Some(Key::Newline)),
                13 => (1, Some(Key::Enter)),
                1..=26 => (1, Some(Key::Ctrl(char::from(b'a' + first - 1)))),
                0..=31 => (1, None),
                _ => {
                    let end = rest
                        .iter()
                        .position(|byte| *byte < 32 || *byte == 127)
                        .unwrap_or(rest.len());
                    match std::str::from_utf8(&rest[..end]) {
                        Ok(text) => (end, Some(Key::Text(text.into()))),
                        Err(error) if error.valid_up_to() > 0 => {
                            let n = error.valid_up_to();
                            (
                                n,
                                Some(Key::Text(String::from_utf8_lossy(&rest[..n]).into_owned())),
                            )
                        }
                        Err(error) => match error.error_len() {
                            Some(n) => (n, Some(Key::Text("�".into()))),
                            None if end == rest.len() => break,
                            None => (end, Some(Key::Text("�".into()))),
                        },
                    }
                }
            };
            keys.extend(key);
            rest = &rest[read..];
        }
        let consumed = self.bytes.len() - rest.len();
        self.bytes.drain(..consumed);
        keys
    }
}

fn csi(sequence: &[u8]) -> Option<Key> {
    let (&last, params) = sequence.split_last()?;
    let params = std::str::from_utf8(params).ok()?;
    if let Some(mouse) = params.strip_prefix('<') {
        if last != b'M' {
            return None;
        }
        let mut fields = mouse.split(';').map(str::parse::<u16>);
        let button = fields.next()?.ok()? & !28;
        let col = fields.next()?.ok()?.saturating_sub(1);
        let row = fields.next()?.ok()?.saturating_sub(1);
        return match button {
            0 => Some(Key::Click(col, row)),
            64 => Some(Key::Wheel(-3, col, row)),
            65 => Some(Key::Wheel(3, col, row)),
            _ => None,
        };
    }
    let mut fields = params
        .split(';')
        .map(|part| part.split(':').next().unwrap_or("").parse::<u32>());
    let code = fields.next()?.unwrap_or(1);
    let modifiers = fields
        .next()
        .and_then(Result::ok)
        .unwrap_or(1)
        .saturating_sub(1);
    match last {
        b'A' => Some(Key::Up),
        b'B' => Some(Key::Down),
        b'C' if matches!(modifiers, 2 | 4) => Some(Key::Alt('f')),
        b'D' if matches!(modifiers, 2 | 4) => Some(Key::Alt('b')),
        b'C' => Some(Key::Right),
        b'D' => Some(Key::Left),
        b'H' => Some(Key::Home),
        b'F' => Some(Key::End),
        b'Z' => Some(Key::BackTab),
        b'u' => modified(code, modifiers),
        b'~' => match code {
            1 | 7 => Some(Key::Home),
            3 if modifiers == 4 => Some(Key::Alt('d')),
            3 => Some(Key::Delete),
            4 | 8 => Some(Key::End),
            5 => Some(Key::PageUp),
            6 => Some(Key::PageDown),
            27 => modified(fields.next()?.ok()?, modifiers),
            _ => None,
        },
        _ => None,
    }
}

fn modified(code: u32, modifiers: u32) -> Option<Key> {
    match code {
        13 if modifiers & 3 != 0 => Some(Key::Newline),
        13 => Some(Key::Enter),
        9 if modifiers & 1 != 0 => Some(Key::BackTab),
        9 => Some(Key::Tab),
        27 => Some(Key::Escape),
        8 | 127 if matches!(modifiers, 2 | 4) => Some(Key::BackwardWordDelete),
        127 => Some(Key::Backspace),
        code => {
            let ch = char::from_u32(code)?;
            if modifiers & 4 != 0 {
                if ch == 'j' {
                    Some(Key::Newline)
                } else {
                    Some(Key::Ctrl(ch.to_ascii_lowercase()))
                }
            } else if modifiers & 2 != 0 && matches!(ch.to_ascii_lowercase(), 'b' | 'd' | 'f') {
                Some(Key::Alt(ch.to_ascii_lowercase()))
            } else if !ch.is_control() {
                Some(Key::Text(ch.to_string()))
            } else {
                None
            }
        }
    }
}
