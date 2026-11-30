use anyhow::{ensure, Result};

pub(crate) const MAX_EVENT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Sse {
    line: Vec<u8>,
    data: Vec<u8>,
    started: bool,
}

impl Sse {
    pub(crate) fn push(&mut self, byte: u8) -> Result<Option<Vec<u8>>> {
        if byte != b'\n' {
            ensure!(
                self.line.len() < MAX_EVENT_BYTES,
                "Provider SSE line exceeds limit"
            );
            self.line.push(byte);
            return Ok(None);
        }
        let line = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
        let line = if self.started {
            line
        } else {
            line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line)
        };
        self.started = true;
        let mut event = None;
        if line.is_empty() && !self.data.is_empty() {
            self.data.pop();
            event = Some(std::mem::take(&mut self.data));
        } else if let Some(data) = line.strip_prefix(b"data:") {
            let data = data.strip_prefix(b" ").unwrap_or(data);
            ensure!(
                self.data.len() + data.len() < MAX_EVENT_BYTES,
                "Provider SSE event exceeds limit"
            );
            self.data.extend_from_slice(data);
            self.data.push(b'\n');
        }
        self.line.clear();
        Ok(event)
    }
}
