use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use paper_ui::wire::{self, Caps, Packet};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    mem::MaybeUninit,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    time::Duration,
};
use tokio::{
    io::{unix::AsyncFd, Interest},
    time::timeout,
};

const UNSUPPORTED: &str =
    "Interactive Paper requires a VGE terminal. Use paper -p PROMPT for headless output.";
const TERMINAL_REPLY: &[u8] = b"\x1b_vge";
const ENTER: &[u8] = b"\x1b[22;0t\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[>9u";
const LEAVE: &[u8] =
    b"\x1b[<u\x1b[?2004l\x1b[?1006l\x1b[?1000l\x1b[?1049l\x1b[?25h\x1b]0;\x1b\\\x1b[23;0t";

pub struct Terminal {
    pub(crate) vstatus: crate::vstatus::Vstatus,
    input: AsyncFd<File>,
    saved: libc::termios,
    output: io::Stdout,
    prefix: String,
    enabled: bool,
    title: String,
    replies: Replies,
}

impl Terminal {
    pub fn open(prefix: String) -> Result<Self> {
        if unsafe { libc::isatty(0) == 0 || libc::isatty(1) == 0 } {
            bail!(UNSUPPORTED);
        }
        // Open a separate description so O_NONBLOCK never changes the
        // calling shell's inherited descriptor.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open("/proc/self/fd/0")?;
        // File owns a descriptor that cannot change while registered.
        let input = unsafe { AsyncFd::register_with_interest(file, Interest::READABLE) }?;
        let fd = input.get_ref().as_raw_fd();
        let mut saved = MaybeUninit::uninit();
        syscall(unsafe { libc::tcgetattr(fd, saved.as_mut_ptr()) })?;
        let saved = unsafe { saved.assume_init() };
        set_raw(fd, saved)?;
        Ok(Self {
            vstatus: Default::default(),
            input,
            saved,
            output: io::stdout(),
            prefix,
            enabled: false,
            title: String::new(),
            replies: Replies::default(),
        })
    }

    pub async fn probe(&mut self, keys: &mut Vec<u8>) -> Result<Caps> {
        self.send(Packet::probe())?;
        timeout(Duration::from_millis(300), async {
            loop {
                if let Some(caps) = self.read(keys).await? {
                    return Ok::<_, anyhow::Error>(caps);
                }
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!(UNSUPPORTED))?
    }

    pub fn enter(&mut self) -> io::Result<()> {
        set_raw(self.input.get_ref().as_raw_fd(), self.saved)?;
        // Veter indexes the active text grid for hints. Preserve the shell
        // grid on the main screen while the graphics sheet is visible.
        self.enabled = true;
        self.title.clear();
        self.write(ENTER)
    }

    pub fn suspend(&mut self) -> io::Result<()> {
        let mut packet = Packet::default();
        packet.delete_prefix(&self.prefix);
        self.send(packet)?;
        self.write(LEAVE)?;
        self.enabled = false;
        syscall(unsafe {
            libc::tcsetattr(self.input.get_ref().as_raw_fd(), libc::TCSANOW, &self.saved)
        })
    }

    pub fn dimensions() -> Result<[u16; 2]> {
        let mut size = MaybeUninit::<libc::winsize>::zeroed();
        syscall(unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ, size.as_mut_ptr()) })
            .context("Read terminal dimensions")?;
        let size = unsafe { size.assume_init() };
        Ok([size.ws_col.max(1), size.ws_row.max(1)])
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub async fn read(&mut self, keys: &mut Vec<u8>) -> Result<Option<Caps>> {
        let mut bytes = [0; 8192];
        loop {
            let mut ready = self.input.readable().await?;
            if let Ok(result) = ready.try_io(|fd| fd.get_ref().read(&mut bytes)) {
                let count = result?;
                if count == 0 {
                    bail!("Terminal input closed");
                }
                return Ok(self.replies.feed(&bytes[..count], keys));
            }
        }
    }

    pub fn take_jumps(&mut self) -> Vec<wire::Jump> {
        std::mem::take(&mut self.replies.jumps)
    }

    pub fn finish_escape(&mut self, keys: &mut Vec<u8>) {
        if self.replies.marker == 1 && self.replies.body.is_none() {
            keys.push(27);
            self.replies.marker = 0;
        }
    }

    pub fn pending_escape(&self) -> bool {
        self.replies.marker == 1 && self.replies.body.is_none()
    }

    pub fn set_title(&mut self, title: &str) -> io::Result<()> {
        let title: String = title
            .chars()
            .filter(|ch| !ch.is_control())
            .take(200)
            .collect();
        if self.title != title {
            self.write(format!("\x1b]0;{title}\x1b\\").as_bytes())?;
            self.title = title;
        }
        Ok(())
    }

    pub fn send(&mut self, packet: Packet) -> io::Result<()> {
        packet.write(&mut self.output)?;
        self.output.flush()
    }

    pub fn copy(&mut self, value: &str) -> io::Result<()> {
        let message = format!("\x1b]52;c;{}\x1b\\", STANDARD.encode(value));
        self.write(message.as_bytes())
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.output.write_all(bytes)?;
        self.output.flush()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.vstatus.clear();
        if self.enabled {
            let _ = self.suspend();
        }
        let _ = unsafe {
            libc::tcsetattr(self.input.get_ref().as_raw_fd(), libc::TCSANOW, &self.saved)
        };
    }
}

fn syscall(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn set_raw(fd: libc::c_int, mut attributes: libc::termios) -> io::Result<()> {
    unsafe { libc::cfmakeraw(&mut attributes) };
    syscall(unsafe { libc::tcsetattr(fd, libc::TCSANOW, &attributes) })
}

#[derive(Default)]
struct Replies {
    jumps: Vec<wire::Jump>,
    marker: usize,
    body: Option<Vec<u8>>,
    escape: bool,
    invalid: bool,
}

impl Replies {
    fn feed(&mut self, bytes: &[u8], keys: &mut Vec<u8>) -> Option<Caps> {
        let mut probe = None;
        for &byte in bytes {
            if let Some(body) = &mut self.body {
                let decoded = if std::mem::take(&mut self.escape) {
                    if byte == b'\\' {
                        if !self.invalid {
                            if let Some(jump) = wire::Jump::from_reply(body) {
                                self.jumps.push(jump);
                            } else {
                                probe = Caps::from_reply(body).or(probe);
                            }
                        }
                        self.body = None;
                        self.invalid = false;
                        continue;
                    }
                    wire::unstuff_mark(byte)
                } else if byte == 27 {
                    self.escape = true;
                    continue;
                } else {
                    Some(byte)
                };
                match decoded {
                    Some(byte) if !self.invalid && body.len() < 64 * 1024 => body.push(byte),
                    _ => self.invalid = true,
                }
                continue;
            }

            if byte == TERMINAL_REPLY[self.marker] {
                self.marker += 1;
                if self.marker == TERMINAL_REPLY.len() {
                    self.body = Some(Vec::new());
                    self.marker = 0;
                }
            } else {
                keys.extend(&TERMINAL_REPLY[..self.marker]);
                self.marker = usize::from(byte == 27);
                if byte != 27 {
                    keys.push(byte);
                }
            }
        }
        probe
    }
}
