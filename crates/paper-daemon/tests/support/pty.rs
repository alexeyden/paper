//! Linux PTY fixture and independent VGE v0 decoder. Wire values come
//! from Veter's specification at bb496b56f9f2b0d3c8c1129d873eaf518b6422e1 plus §16 app jump targets.
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Write},
    mem::MaybeUninit,
    os::fd::{AsRawFd, FromRawFd},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{unix::AsyncFd, Interest},
    process::{Child, Command},
    time::timeout,
};

const HEADER: &[u8] = b"\x1b_VGE";
const DEADLINE: Duration = Duration::from_secs(5);
const STUFF: [(u8, u8); 7] = [
    (27, 27),
    (126, b'T'),
    (17, b'Q'),
    (19, b'S'),
    (9, b'H'),
    (10, b'N'),
    (13, b'R'),
];

pub struct Pty {
    master: AsyncFd<File>,
    slave: File,
    saved: libc::termios,
    pub screen: Screen,
    pub raw: Vec<u8>,
    pub child: Option<Child>,
}

impl Pty {
    pub fn spawn(mut command: Command, cols: u16, rows: u16) -> Self {
        let mut master = -1;
        let mut slave = -1;
        let initial = size(cols, rows);
        // openpty initializes two owned descriptors with the specified winsize.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &initial,
                )
            },
            0
        );
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let fd = master.as_raw_fd();
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) },
            0
        );
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        let master = unsafe {
            AsyncFd::register_with_interest(master, Interest::READABLE | Interest::WRITABLE)
        }
        .unwrap();
        let saved = attributes(&slave);
        let child = command
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .spawn()
            .unwrap();
        Self {
            master,
            slave,
            saved,
            screen: Screen::default(),
            raw: Vec::new(),
            child: Some(child),
        }
    }

    pub fn process(&self) -> &Child {
        self.child.as_ref().unwrap()
    }

    pub async fn until(&mut self, label: &str, condition: impl Fn(&Self) -> bool) {
        let waited = timeout(DEADLINE, async {
            while !condition(self) {
                let mut ready = self.master.readable().await.unwrap();
                let mut bytes = [0; 8192];
                let Ok(result) = ready.try_io(|fd| fd.get_ref().read(&mut bytes)) else {
                    continue;
                };
                let count = result.unwrap();
                assert_ne!(count, 0);
                self.raw.extend_from_slice(&bytes[..count]);
                self.screen.consume(&self.raw);
            }
        })
        .await;
        assert!(
            waited.is_ok(),
            "timed out waiting for {label}; screen {:?}, raw tail {:?}",
            self.screen,
            String::from_utf8_lossy(&self.raw[self.raw.len().saturating_sub(200)..])
        );
    }

    pub async fn send(&self, mut bytes: &[u8]) {
        timeout(DEADLINE, async {
            while !bytes.is_empty() {
                let mut ready = self.master.writable().await.unwrap();
                let Ok(result) = ready.try_io(|fd| fd.get_ref().write(bytes)) else {
                    continue;
                };
                let count = result.unwrap();
                assert_ne!(count, 0);
                bytes = &bytes[count..];
            }
        })
        .await
        .unwrap();
    }

    pub async fn probe(&mut self, keyed_reply: &[u8]) {
        self.probe_with_command_limit(keyed_reply, 4096).await;
    }

    pub async fn probe_with_command_limit(&mut self, keyed_reply: &[u8], commands: u32) {
        self.probe_with_limits(keyed_reply, commands, 3).await;
    }

    pub async fn probe_with_limits(&mut self, keyed_reply: &[u8], commands: u32, images: u32) {
        self.screen.image_limit = images as usize;
        self.until("VGE probe", |pty| pty.screen.probes == 1).await;
        let mut body = Vec::new();
        for field in [0_u16, 9, 20] {
            body.extend(field.to_le_bytes());
        }
        body.extend(1.0_f32.to_le_bytes());
        for field in [4096_u32, commands, 65536, 1024 * 1024, images] {
            body.extend(field.to_le_bytes());
        }
        body.extend([3, 16]);
        body.extend(4096u32.to_le_bytes());
        self.reply(3, self.screen.probe_id, body, keyed_reply).await;
    }

    pub async fn jump(&mut self, revision: u32, url: &str) {
        self.activate(revision, url, false).await;
    }

    pub async fn activate(&mut self, revision: u32, url: &str, context: bool) {
        let id = format!("{}sheet", self.screen.prefix.as_ref().unwrap());
        let mut body = vec![id.len() as u8];
        body.extend(id.as_bytes());
        body.extend(revision.to_le_bytes());
        if url.len() >= 128 {
            body.push(url.len() as u8 | 128);
            body.push((url.len() >> 7) as u8);
        } else {
            body.push(url.len() as u8);
        }
        body.extend(url.as_bytes());
        body.push(context.into());
        body.extend(2.5f32.to_le_bytes());
        body.extend(4.5f32.to_le_bytes());
        self.reply(6, 0, body, &[]).await;
    }

    async fn reply(&mut self, kind: u8, request: u32, body: Vec<u8>, keyed_reply: &[u8]) {
        let mut payload = vec![0];
        payload.extend((9 + body.len() as u32).to_le_bytes());
        payload.push(kind);
        payload.extend(request.to_le_bytes());
        payload.extend((body.len() as u32).to_le_bytes());
        payload.extend(body);
        let mut reply = b"\x1b_vge".to_vec();
        for byte in payload {
            if let Some((_, code)) = STUFF.iter().find(|&&(plain, _)| plain == byte) {
                reply.extend([27, *code]);
            } else {
                reply.push(byte);
            }
        }
        reply.extend(b"\x1b\\");
        reply.extend_from_slice(keyed_reply);
        self.send(&reply).await;
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        assert_eq!(
            unsafe { libc::ioctl(self.slave.as_raw_fd(), libc::TIOCSWINSZ, &size(cols, rows)) },
            0
        );
        // This slave has no foreground process group. Leave signal delivery
        // out so the idle client must observe the changed PTY dimensions.
    }

    pub fn restored(&self) {
        let after = attributes(&self.slave);
        assert_eq!(after.c_iflag, self.saved.c_iflag);
        assert_eq!(after.c_oflag, self.saved.c_oflag);
        assert_eq!(after.c_cflag, self.saved.c_cflag);
        assert_eq!(after.c_lflag, self.saved.c_lflag);
        assert_eq!(after.c_cc, self.saved.c_cc);
    }

    pub fn contains_raw(&self, text: &[u8]) -> bool {
        self.raw.windows(text.len()).any(|window| window == text)
    }
}

fn size(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: cols * 9,
        ws_ypixel: rows * 20,
    }
}

fn attributes(file: &File) -> libc::termios {
    let mut termios = MaybeUninit::uninit();
    assert_eq!(
        unsafe { libc::tcgetattr(file.as_raw_fd(), termios.as_mut_ptr()) },
        0
    );
    unsafe { termios.assume_init() }
}

#[derive(Debug, Default)]
pub struct Screen {
    cursor: usize,
    pub probes: usize,
    pub opened: Vec<String>,
    probe_id: u32,
    pub elements: HashMap<String, Element>,
    images: HashSet<String>,
    image_limit: usize,
    pub total_uploads: usize,
    pub updates: usize,
    pub command_updates: usize,
    pub text_updates: usize,
    pub prefix: Option<String>,
}

#[derive(Debug)]
pub struct Element {
    pub order: i32,
    pub clip: [f32; 2],
    pub reanchors: usize,
    pub revision: u32,
    pub jumps: Vec<(String, Vec<[f32; 4]>)>,
    pub commands: Vec<Draw>,
}

#[derive(Debug)]
pub enum Draw {
    Shape(Vec<[f32; 2]>),
    Rect([f32; 4]),
    Text {
        at: [f32; 2],
        align: u8,
        color: [u8; 4],
        scale: f32,
        text: String,
    },
    Image {
        id: String,
        bounds: [f32; 4],
    },
}

// A prompt line can span multiple adjacent VGE runs.
pub fn text_rows<'a>(draws: impl IntoIterator<Item = &'a Draw>) -> Vec<([f32; 2], String)> {
    use unicode_width::UnicodeWidthChar;
    let mut rows: Vec<([f32; 2], String)> = Vec::new();
    let mut next = None;
    for draw in draws {
        let Draw::Text {
            at,
            text,
            scale,
            align,
            ..
        } = draw
        else {
            next = None;
            continue;
        };
        if *align == 0 && next == Some(*at) {
            rows.last_mut().unwrap().1.push_str(text);
        } else {
            rows.push((*at, text.clone()));
        }
        let cells = text.chars().filter_map(|ch| ch.width()).sum::<usize>();
        next = (*align == 0).then_some([at[0] + cells as f32 * scale, at[1]]);
    }
    rows
}

impl Screen {
    pub fn element(&self, part: &str) -> Option<&Element> {
        self.elements
            .get(&format!("{}{part}", self.prefix.as_ref()?))
    }

    pub fn text(&self, part: &str, value: &str) -> bool {
        self.element(part).is_some_and(|element| {
            text_rows(&element.commands)
                .iter()
                .any(|(_, text)| text.contains(value))
        })
    }

    fn consume(&mut self, bytes: &[u8]) {
        while self.cursor < bytes.len() {
            let available = &bytes[self.cursor..];
            let Some(marker) = available
                .windows(HEADER.len())
                .position(|window| window == HEADER)
            else {
                self.cursor = bytes
                    .len()
                    .saturating_sub(HEADER.len() - 1)
                    .max(self.cursor);
                return;
            };
            self.cursor += marker;
            let mut payload = Vec::new();
            let mut remaining = &bytes[self.cursor + HEADER.len()..];
            loop {
                match remaining {
                    [27, b'\\', tail @ ..] => {
                        self.cursor = bytes.len() - tail.len();
                        break;
                    }
                    [27, escape, tail @ ..] => {
                        let value = STUFF.iter().find(|&&(_, code)| code == *escape).unwrap().0;
                        payload.push(value);
                        remaining = tail;
                    }
                    [27] | [] => return,
                    [byte, tail @ ..] => {
                        payload.push(*byte);
                        remaining = tail;
                    }
                }
            }
            let mut packet = Reader(&payload);
            assert_eq!(packet.u8(), 0);
            let length = packet.u32();
            assert_eq!(packet.0.len(), length as usize);
            while !packet.0.is_empty() {
                let kind = packet.u8();
                let request = packet.u32();
                let length = packet.u32();
                let mut body = Reader(packet.take(length as usize));
                self.frame(kind, request, &mut body);
                assert!(body.0.is_empty(), "unparsed command {kind}");
            }
        }
    }

    fn frame(&mut self, kind: u8, request: u32, body: &mut Reader<'_>) {
        if kind == 1 {
            self.probes += 1;
            self.probe_id = request;
            return;
        }
        assert_eq!(request, u32::MAX);
        match kind {
            3 => {
                let id = body.string();
                assert!(id.len() <= 64);
                let commands = self.draws(body);
                assert_eq!(body.floats::<2>(), [0.0, 0.0]);
                assert_eq!(body.u8(), 1);
                let order = i32::from_le_bytes(body.take(4).try_into().unwrap());
                assert_eq!(body.u8(), 2, "clipped element");
                let clip = body.floats();
                if let Some(prefix) = id.strip_suffix("sheet") {
                    assert!(!prefix.is_empty());
                    self.prefix = Some(prefix.into());
                }
                assert!(self
                    .elements
                    .insert(
                        id,
                        Element {
                            order,
                            clip,
                            reanchors: 0,
                            revision: 0,
                            jumps: Vec::new(),
                            commands
                        }
                    )
                    .is_none());
            }
            4 => {
                let selector = body.u8();
                let name = body.string();
                assert!(name.starts_with("paper."));
                match selector {
                    0 => {
                        assert!(self
                            .prefix
                            .as_ref()
                            .is_some_and(|prefix| name.starts_with(prefix)));
                        assert!(self.elements.remove(&name).is_some());
                    }
                    1 => {
                        assert!(self.prefix.as_ref().is_none_or(|owned| owned == &name));
                        self.prefix = Some(name.clone());
                        self.elements.retain(|id, _| !id.starts_with(&name));
                    }
                    _ => panic!("invalid delete selector {selector}"),
                }
            }
            5 => {
                let id = body.string();
                let commands = self.draws(body);
                let el = self.elements.get_mut(&id).unwrap();
                el.commands = commands;
                el.jumps.clear();
                self.updates += 1;
            }
            6 => {
                let id = body.string();
                let index = body.var();
                let draw = self.draw(body);
                let el = self.elements.get_mut(&id).unwrap();
                el.commands[index] = draw;
                el.jumps.clear();
                self.command_updates += 1;
            }
            7 => {
                let id = body.string();
                let index = body.var();
                let el = self.elements.get_mut(&id).unwrap();
                let Draw::Text { text, .. } = &mut el.commands[index] else {
                    panic!("text update on non-text command")
                };
                let range = match body.u8() {
                    0 => 0..text.len(),
                    1 => body.var()..body.var(),
                    _ => panic!("invalid text update mode"),
                };
                text.replace_range(range, &body.string());
                assert!(text.len() <= 65536 && !text.chars().any(char::is_control));
                el.jumps.clear();
                self.text_updates += 1;
            }
            12 => {
                let id = body.string();
                assert!(matches!(body.u8(), 1 | 2));
                let width = body.u32();
                let height = body.u32();
                let length = body.u32();
                let offset = body.u32();
                let last = body.u8() != 0;
                assert_eq!(body.u8(), 1);
                assert!(length <= 1024 * 1024 && width > 0 && height > 0);
                let bytes = body.buffer();
                assert_eq!(last, offset as usize + bytes.len() == length as usize);
                if last {
                    assert!(self.images.insert(id));
                    assert!(self.images.len() <= self.image_limit);
                    self.total_uploads += 1;
                }
            }
            13 => {
                let prefix = body.u8() == 1;
                let id = body.string();
                if prefix {
                    assert_eq!(self.prefix.as_ref(), Some(&id));
                    self.images.retain(|key| !key.starts_with(&id));
                } else {
                    assert!(
                        !self.elements.values().any(|el| el.commands.iter().any(
                            |draw| matches!(draw, Draw::Image { id: drawn, .. } if drawn == &id)
                        )),
                        "deleted image {id} while still on screen"
                    );
                    assert!(self.images.remove(&id));
                }
            }
            9 => {
                let id = body.string();
                assert_eq!(body.floats::<2>(), [0.0, 0.0]);
                self.elements.get_mut(&id).unwrap().reanchors += 1;
            }
            15 => {
                let id = body.string();
                self.elements.get_mut(&id).unwrap().clip = body.floats();
            }
            0x12 => {
                let el = self.elements.get_mut(&body.string()).unwrap();
                el.revision = body.u32();
                el.jumps = (0..body.var())
                    .map(|_| {
                        let id = body.string();
                        let count = body.var();
                        assert!(count > 0);
                        (id, (0..count).map(|_| body.floats()).collect())
                    })
                    .collect();
                assert!(el.jumps.iter().map(|(_, rects)| rects.len()).sum::<usize>() <= 4096);
            }
            0x13 => self.opened.push(body.string()),
            _ => panic!("unexpected VGE command {kind}"),
        }
    }

    fn draws(&self, body: &mut Reader<'_>) -> Vec<Draw> {
        let count = body.var();
        assert!(count <= 4096);
        (0..count).map(|_| self.draw(body)).collect()
    }

    fn draw(&self, body: &mut Reader<'_>) -> Draw {
        match body.u8() {
            2 => {
                body.color();
                assert_eq!(body.var(), 1);
                Draw::Rect(body.floats())
            }
            op @ (1 | 6) => {
                body.color();
                if op == 6 {
                    let [stroke] = body.floats();
                    assert!(stroke.is_finite() && stroke > 0.);
                }
                let count = body.var();
                assert!((2 + usize::from(op == 1)..=128).contains(&count));
                let points = (0..count).map(|_| body.floats::<2>()).collect::<Vec<_>>();
                assert!(points.iter().flatten().all(|n| n.is_finite()));
                Draw::Shape(points)
            }
            32 => {
                let at = body.floats();
                let align = body.u8();
                let color = body.color();
                body.u8();
                let [scale] = body.floats();
                let text = body.string();
                assert!(text.len() <= 65536 && !text.chars().any(char::is_control));
                Draw::Text {
                    at,
                    align,
                    color,
                    scale,
                    text,
                }
            }
            33 => {
                let bounds = body.floats();
                let id = body.string();
                assert!(self.images.contains(&id), "missing image {id}");
                assert_eq!(body.u8(), 0);
                Draw::Image { id, bounds }
            }
            other => panic!("unexpected draw opcode {other}"),
        }
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> &'a [u8] {
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        head
    }
    fn u8(&mut self) -> u8 {
        self.take(1)[0]
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take(4).try_into().unwrap())
    }
    fn floats<const N: usize>(&mut self) -> [f32; N] {
        std::array::from_fn(|_| f32::from_le_bytes(self.take(4).try_into().unwrap()))
    }
    fn var(&mut self) -> usize {
        let mut value = 0;
        for shift in (0..42).step_by(7) {
            let next = self.u8();
            value |= usize::from(next & 127) << shift;
            if next < 128 {
                return value;
            }
        }
        panic!("invalid VGE varint")
    }
    fn buffer(&mut self) -> &'a [u8] {
        let n = self.var();
        self.take(n)
    }
    fn string(&mut self) -> String {
        String::from_utf8(self.buffer().to_vec()).unwrap()
    }
    fn color(&mut self) -> [u8; 4] {
        assert_eq!(self.take(2), [1, 1]);
        self.take(4).try_into().unwrap()
    }
}
