use crate::{
    client::{Client, ConnectionError, RemoteError},
    commands,
    composer::Composer,
    history::{History, Position},
    images::{Images, VIEW_LIMIT},
    input::{Input, Key},
    links,
    live::{self, Command, Live, Message, PromptReceipt, Startup},
    login::{self, Login},
    search::Search,
    tasks::{self, Tasks},
    terminal::Terminal,
    Selection,
};
use anyhow::Result;
use paper_blocks::Transcript;
use paper_core::{
    config::{Paths, Theme as ThemeSetting, UiConfig},
    event::{Event, Record, Status},
    ids::{SessionId, TurnId},
    session::SessionMeta,
};
use paper_ui::{
    layout::{self, Action, Geometry},
    paint::{self, Controls, Page, Target},
    sheet::{Block, BlockId, Content, Tone, ToolGroup},
    theme::Theme,
    viewport::Viewport,
    wire::{command_batches, Caps, Draw, Packet},
};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};
use tokio::{
    signal::unix::{signal, SignalKind},
    task::{JoinHandle, JoinSet},
    time::{interval, sleep_until, Instant, MissedTickBehavior},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const FRAME_TIME: Duration = Duration::from_millis(25);
const ESCAPE_TIME: Duration = Duration::from_millis(30);
const PROMPT_ACK_TIMEOUT: Duration = Duration::from_secs(3);
const DOUBLE_INTERRUPT: Duration = Duration::from_secs(1);
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const RECENT_SESSION_LIMIT: usize = 10;

pub async fn run(name: Option<String>, selection: Selection, show_picker: bool) -> Result<u8> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut quit = signal(SignalKind::quit())?;
    let mut resize = signal(SignalKind::window_change())?;
    let mut terminal = Terminal::open(format!("paper.{}.", paper_core::ids::SessionId::fresh().0))?;
    let mut bytes = Vec::new();
    let caps = tokio::select! {
        result = terminal.probe(&mut bytes) => result?,
        _ = terminate.recv() => return Ok(143),
        _ = hangup.recv() => return Ok(129),
        _ = interrupt.recv() => return Ok(130),
        _ = quit.recv() => return Ok(131),
    };
    terminal.enter()?;
    let paths = Paths::resolve()?;
    let config = UiConfig::load(&paths.config)?;
    let mut startup = Startup {
        selection,
        created: None,
        resume: None,
    };
    let mut recent = None;
    let opened = tokio::select! {
        result = async {
            if show_picker {
                recent = Some(live::recent_sessions(RECENT_SESSION_LIMIT).await?);
                Ok(None)
            } else if let Some(name) = name.as_deref() {
                live::open(Some(name), false, &startup.selection).await.map(Some)
            } else {
                startup.open().await.map(Some)
            }
        } => result,
        _ = terminate.recv() => return Ok(143),
        _ = hangup.recv() => return Ok(129),
        _ = interrupt.recv() => return Ok(130),
        _ = quit.recv() => return Ok(131),
    };
    let (mut app, mut live) = match opened {
        Ok(Some((client, opened))) => {
            let (app, live) = attach(config, caps, client, opened);
            (app, Some(live))
        }
        Ok(None) => {
            let mut app = App::new(Transcript::new(SessionId::fresh()), config, caps);
            app.picker = recent.map(|sessions| (sessions, 0));
            app.setup = Some(startup);
            app.connected = false;
            (app, None)
        }
        Err(error)
            if !show_picker
                && name.is_none()
                && (startup.created.is_some()
                    || setup_error(&error)
                    || last_model_unavailable(&error)) =>
        {
            let mut app = App::new(Transcript::new(SessionId::fresh()), config, caps);
            app.notice = Some(setup_notice(&startup, &error));
            if last_model_unavailable(&error) {
                app.login = Some(Login::available_models());
            }
            app.setup = Some(startup);
            app.connected = false;
            (app, None)
        }
        Err(error) => return Err(error),
    };
    let mut admission: Option<Admission> = None;
    let mut keys = Input::default();
    let mut escape = None;
    let mut frame_due = Some(Instant::now());
    let mut dimensions = Terminal::dimensions()?;
    let mut reanchor = false;
    let mut graphical_openers = JoinSet::new();
    // A multiplexer can update the PTY without a SIGWINCH reaching this client.
    let mut size_check = interval(Duration::from_millis(250));
    size_check.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        if !bytes.is_empty() {
            if app.keys(
                keys.feed(&bytes, false),
                live.as_ref(),
                &mut terminal,
                &mut admission,
            )? {
                return Ok(0);
            }
            bytes.clear();
        }
        if let Some(mut opener) = app.link_open.take() {
            if opener.graphical {
                match opener.spawn() {
                    Ok(child) => {
                        graphical_openers.spawn(async move { opener.wait(child).await });
                    }
                    Err(error) => app.link_message(format!("{error:#}")),
                }
            } else {
                terminal.suspend()?;
                let result = match opener.spawn() {
                    Ok(child) => {
                        let wait = opener.wait(child);
                        tokio::pin!(wait);
                        loop {
                            tokio::select! {
                                result = &mut wait => break result,
                                _ = terminate.recv() => return Ok(143),
                                _ = hangup.recv() => return Ok(129),
                                _ = quit.recv() => return Ok(131),
                                _ = interrupt.recv() => {}
                            }
                        }
                    }
                    Err(error) => Err(error),
                };
                terminal.enter()?;
                keys = Input::default();
                app.sheet = Layers::default();
                app.chrome = Layers::default();
                app.images.forget_uploads();
                dimensions = Terminal::dimensions()?;
                reanchor = true;
                if let Err(error) = result {
                    app.link_message(format!("{error:#}"));
                }
            }
        }
        if terminal.pending_escape() || keys.waiting_escape() {
            escape.get_or_insert_with(|| Instant::now() + ESCAPE_TIME);
        } else {
            escape = None;
        }

        if app.dirty && frame_due.is_none() {
            frame_due = Some(Instant::now() + FRAME_TIME);
        }
        tokio::select! {
            _ = terminate.recv() => return Ok(143),
            _ = hangup.recv() => return Ok(129),
            _ = quit.recv() => return Ok(131),
            _ = interrupt.recv() => if app.keys([Key::Ctrl('c')], live.as_ref(), &mut terminal, &mut admission)? { return Ok(0); },
            signalled = async {
                tokio::select! {
                    _ = resize.recv() => true,
                    _ = size_check.tick() => false,
                }
            } => {
                let size = Terminal::dimensions()?;
                if signalled || size != dimensions {
                    dimensions = size;
                    reanchor = true;
                    app.dirty = true;
                }
                if let Some(login) = &mut app.login {
                    login.poll();
                }
                if let Some(live) = &live {
                    if let Some(id) = app.tasks.refresh_id() {
                        app.inspect_task(live, id);
                    }
                }
            }
            result = terminal.read(&mut bytes) => { result?; }
            _ = deadline(app.turn.ack_deadline()) => {
                if let Turn::Pending { deadline, .. } = &mut app.turn {
                    *deadline = None;
                    app.dirty = true;
                }
            }
            _ = deadline(escape) => {
                escape = None;
                terminal.finish_escape(&mut bytes);
                if app.keys(keys.feed(&bytes, true), live.as_ref(), &mut terminal, &mut admission)? { return Ok(0); }
                bytes.clear();
            }
            _ = deadline(app.interrupt) => {
                app.interrupt = None;
                app.dirty = true;
            }
            message = async {
                match &mut live {
                    Some(live) => live.receive.recv().await,
                    None => std::future::pending().await,
                }
            }, if !app.stream_closed => {
                if let Some(message) = message {
                    let live = live.as_mut().expect("live message");
                    app.message(message, live);
                    // Apply a burst completely before the next dirty frame.
                    for _ in 0..255 {
                        let Ok(message) = live.receive.try_recv() else { break };
                        app.message(message, live);
                    }
                } else {
                    app.stream_closed = true;
                    app.disconnect("Daemon disconnected");
                }
            }
            result = async {
                match &mut app.login {
                    Some(login) => login.completed().await,
                    None => std::future::pending().await,
                }
            } => {
                let login = app.login.as_mut().expect("login update");
                if let Some(notice) = login.apply(result, app.setup.as_ref().map(|setup| &setup.selection)) {
                    app.login = None;
                    app.notice = Some(notice);
                }
                app.dirty = true;
            }
            result = async {
                match &mut admission {
                    Some(job) => job.await,
                    None => std::future::pending().await,
                }
            } => {
                admission = None;
                app.connecting = false;
                let (startup, result) = result?;
                match result {
                    Ok((client, opened)) => {
                        let history_token = opened.cursor_token.clone().filter(|_| opened.history_windows);
                        live = Some(Live::new(client, opened.transcript.session.clone(),
                            opened.transcript.sequence, opened.cursor_token));
                        app.transcript = opened.transcript;
                        app.tasks.replace(opened.tasks);
                        app.schedule_count = opened.schedule_count;
                        app.history.reset(history_token, app.transcript.before);
                        app.preferences(&opened.preferences);
                        app.setup = None;
                        app.connected = true;
                        app.composer.clear();
                        app.notice = startup.resume.is_none().then(|| "Session ready. Enter a prompt to begin.".into());
                    }
                    Err(error) => {
                        app.notice = Some(setup_notice(&startup, &error));
                        if last_model_unavailable(&error) {
                            app.login = Some(Login::available_models());
                        }
                        app.setup = Some(startup);
                    }
                }
                app.dirty = true;
            }
            _ = deadline(frame_due) => {
                app.trim_history(dimensions[1]);
                app.frame(&mut terminal, dimensions, reanchor, &paths.state)?;
                reanchor = false;
                app.dirty = false;
                frame_due = None;
            }
            changed = app.images.complete() => app.dirty |= changed,
            (position, result) = app.history.complete() => {
                match result {
                    Ok(Some((transcript, preferences))) => {
                        app.replace_history(Some(transcript), position);
                        app.apply_preferences(&preferences);
                    }
                    Ok(None) => {}
                    Err(error) => app.notice = Some(format!("Could not load session history. {error:#}")),
                }
                if let (Position::Match(direction), Some(search)) = (position, &mut app.search) {
                    search.land(direction);
                }
                app.dirty = true;
            }
            result = async {
                match &mut app.picker_deletion {
                    Some(job) => job.await,
                    None => std::future::pending().await,
                }
            } => {
                app.picker_deletion = None;
                let (id, result) = result?;
                app.finish_picker_deletion(id, result);
            }
            Some(result) = graphical_openers.join_next(), if !graphical_openers.is_empty() => {
                if let Err(error) = result? {
                    app.link_message(format!("{error:#}"));
                }
            }
        }
    }
}

fn attach(config: UiConfig, caps: Caps, client: Client, opened: live::Opened) -> (App, Live) {
    let history_token = opened
        .cursor_token
        .clone()
        .filter(|_| opened.history_windows);
    let live = Live::new(
        client,
        opened.transcript.session.clone(),
        opened.transcript.sequence,
        opened.cursor_token,
    );
    let mut app = App::new(opened.transcript, config, caps);
    app.tasks.replace(opened.tasks);
    app.schedule_count = opened.schedule_count;
    app.history.reset(history_token, app.transcript.before);
    app.preferences(&opened.preferences);
    (app, live)
}

fn last_model_unavailable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RemoteError>().is_some_and(|error| {
        error
            .0
            .data
            .as_ref()
            .is_some_and(|data| data["kind"] == "last_model_unavailable")
    })
}

fn setup_error(error: &anyhow::Error) -> bool {
    error.is::<ConnectionError>()
        || error.downcast_ref::<RemoteError>().is_some_and(|error| {
            error
                .0
                .data
                .as_ref()
                .is_some_and(|data| data["kind"] == "credential_required")
                || error.0.message == "Specify a model for the selected provider"
        })
}

type Admission = JoinHandle<(Startup, Result<(Client, live::Opened)>)>;
type PickerDeletion = JoinHandle<(SessionId, Result<Result<Vec<SessionMeta>>>)>;

fn setup_notice(startup: &Startup, error: &anyhow::Error) -> String {
    if startup.resume.is_some() {
        format!("Could not open the selected session. Enter /retry to attach. {error:#}")
    } else if startup.created.is_some() {
        format!("Session created. Enter /retry to attach. {error:#}")
    } else if error.is::<ConnectionError>() {
        format!("{error:#}. Enter /retry to try again.")
    } else {
        error.to_string()
    }
}

struct Reader {
    blocks: Vec<Block>,
    viewport: Viewport,
    group: Option<InspectedGroup>,
    outline: Vec<OutlineEntry>,
    selected: usize,
    focus: ReaderFocus,
    outline_visible: bool,
}

struct OutlineEntry {
    block: usize,
    label: String,
}

#[derive(Default, PartialEq)]
enum ReaderFocus {
    #[default]
    Content,
    Outline,
}

struct InspectedGroup {
    index: usize,
    id: BlockId,
    revision: u64,
}

impl Reader {
    fn manual() -> Self {
        Self::new(include_str!("../../../docs/help.md"))
    }

    fn peer(peer: &paper_blocks::PeerReference) -> Self {
        let mut reader = Self::new("# Message details");
        let mut text = format!("Session  {}\nMessage  {}", peer.sender.0, peer.message.0);
        if let Some(parent) = &peer.reply_to {
            text.push_str(&format!("\nIn reply to  {}", parent.0));
        }
        reader.blocks.push(Block {
            id: BlockId {
                session: String::new(),
                sequence: 1,
            },
            revision: 0,
            content: Content::Plain {
                label: None,
                text,
                tone: Tone::Normal,
            },
            image_artifacts: Vec::new(),
        });
        reader
    }

    fn tools(index: usize, block: &Block, group: &ToolGroup) -> Self {
        let mut reader = Self::new("# Tool call inspector");
        reader.group = Some(InspectedGroup {
            index,
            id: block.id.clone(),
            revision: block.revision,
        });
        reader.tool_blocks(group, block.revision);
        reader
    }

    fn new(markdown: &str) -> Self {
        let blocks = vec![Block {
            id: BlockId {
                session: String::new(),
                sequence: 0,
            },
            revision: 0,
            content: Content::Markdown(markdown.into()),
            image_artifacts: Vec::new(),
        }];
        let mut viewport = Viewport::default();
        viewport.scroll_to(0.0, &blocks);
        Self {
            blocks,
            viewport,
            group: None,
            outline: Vec::new(),
            selected: 0,
            focus: ReaderFocus::Content,
            outline_visible: false,
        }
    }

    fn refresh(&mut self, transcript: &Transcript) -> bool {
        let Some(inspected) = &mut self.group else {
            return true;
        };
        let Some(block) = transcript
            .blocks()
            .get(inspected.index)
            .filter(|block| block.id == inspected.id)
        else {
            return false;
        };
        if block.revision != inspected.revision {
            let Content::ToolGroup(group) = &block.content else {
                return false;
            };
            inspected.revision = block.revision;
            self.tool_blocks(group, block.revision);
        }
        true
    }

    fn tool_blocks(&mut self, group: &ToolGroup, revision: u64) {
        self.blocks.truncate(1);
        self.outline.clear();
        let mut sequence = 1;
        if let Some(reasoning) = &group.reasoning {
            let block = self.blocks.len();
            self.blocks.push(Block {
                id: BlockId {
                    session: String::new(),
                    sequence,
                },
                revision,
                image_artifacts: Vec::new(),
                content: Content::Plain {
                    label: Some(reasoning.title()),
                    text: reasoning.text.clone(),
                    tone: Tone::Muted,
                },
            });
            self.outline.push(OutlineEntry {
                block,
                label: reasoning.title(),
            });
            sequence += 1;
        }
        for (index, call) in group.calls.iter().enumerate() {
            let block = self.blocks.len();
            self.blocks.push(Block {
                id: BlockId {
                    session: String::new(),
                    sequence: sequence + index as u64,
                },
                revision,
                image_artifacts: Vec::new(),
                content: Content::Plain {
                    label: Some(call.heading(index)),
                    text: call.details(),
                    tone: call.status.tone(),
                },
            });
            self.outline.push(OutlineEntry {
                block,
                label: call.heading(index),
            });
        }
        self.selected = self.selected.min(self.outline.len().saturating_sub(1));
    }

    fn jump_to_outline(&mut self) {
        let Some(entry) = self.outline.get(self.selected) else {
            return;
        };
        let top = f64::from(self.viewport.y(entry.block)) + self.viewport.scroll();
        self.viewport.scroll_to(top, &self.blocks);
    }

    fn key(&mut self, key: Key) -> bool {
        if matches!(key, Key::Escape | Key::Ctrl('c')) {
            return true;
        }
        if self.outline_visible && matches!(key, Key::Tab | Key::BackTab) {
            self.focus = if self.focus == ReaderFocus::Outline {
                ReaderFocus::Content
            } else {
                self.jump_to_outline();
                ReaderFocus::Outline
            };
            return false;
        }
        if self.focus == ReaderFocus::Outline {
            match key {
                Key::Up | Key::Down | Key::Home | Key::End => {
                    self.selected = match key {
                        Key::Up => self.selected.saturating_sub(1),
                        Key::Down => (self.selected + 1).min(self.outline.len() - 1),
                        Key::Home => 0,
                        Key::End => self.outline.len() - 1,
                        _ => unreachable!(),
                    };
                    self.jump_to_outline();
                }
                Key::Enter | Key::Left | Key::Right => self.focus = ReaderFocus::Content,
                _ => {}
            }
            return false;
        }
        let amount = match key {
            Key::Up => -1.0,
            Key::Down => 1.0,
            Key::PageUp => -(self.viewport.page() - 1.0).max(1.0),
            Key::PageDown => (self.viewport.page() - 1.0).max(1.0),
            Key::Wheel(lines) => f64::from(lines),
            Key::Home => -self.viewport.total(),
            Key::End => self.viewport.total(),
            _ => return false,
        };
        self.viewport
            .scroll_to(self.viewport.scroll() + amount, &self.blocks);
        false
    }

    fn paint_outline(&self, page: Page, width: usize, theme: Theme) -> Vec<Draw> {
        if width == 0 {
            return Vec::new();
        }
        let x = page.x + (page.width - width) as f32;
        let mut draws = vec![Draw::Rect {
            bounds: [x, 0.0, width as f32, page.height],
            color: theme.code_paper,
        }];
        draws.push(paint::text(
            [x + 1.0, 0.4],
            "Outline".into(),
            theme.muted,
            false,
        ));
        let row_height = 1.4;
        let top = 2.0;
        let room = (((page.height - top).max(0.0) as usize) / 2).max(1);
        let first = self
            .selected
            .saturating_sub(room / 2)
            .min(self.outline.len().saturating_sub(room));
        for (row, (index, entry)) in self
            .outline
            .iter()
            .enumerate()
            .skip(first)
            .take(room)
            .enumerate()
        {
            let y = top + row as f32 * row_height;
            let selected = index == self.selected;
            if selected {
                draws.push(Draw::Rect {
                    bounds: [x + 0.25, y - 0.2, width as f32 - 0.5, 1.2],
                    color: theme.user_paper,
                });
            }
            let marker = if selected { "› " } else { "  " };
            let label = layout::elide(&entry.label, width.saturating_sub(4));
            draws.push(paint::text(
                [x + 0.7, y],
                format!("{marker}{label}"),
                if selected && self.focus == ReaderFocus::Outline {
                    theme.accent
                } else {
                    theme.ink
                },
                false,
            ));
        }
        draws
    }

    fn draw(&mut self, mut page: Page, rows: u16, theme: Theme, limit: usize) -> Vec<Draw> {
        page.height = f32::from(rows.saturating_sub(1));
        let outline_width = if !self.outline.is_empty() && page.width >= 64 {
            28.min(page.width / 3)
        } else {
            0
        };
        self.outline_visible = outline_width > 0;
        if !self.outline_visible {
            self.focus = ReaderFocus::Content;
        }
        let mut content = page;
        content.width -= outline_width;
        content.columns = (content.columns - outline_width as f32).max(1.0);
        let geometry = Geometry {
            width: content.width,
            cell: content.cell,
        };
        let visible = self.viewport.measure(
            &self.blocks,
            f64::from(content.height),
            geometry,
            theme,
            [],
            |_| None,
        );
        let mut draws = paint::sheet(
            content,
            theme,
            &self.viewport,
            visible,
            Controls::ReadOnly,
            limit.saturating_sub(2),
            |_| None,
        )
        .commands;
        draws.extend(self.paint_outline(page, outline_width, theme));
        let bottom = f32::from(rows.saturating_sub(1));
        draws.push(Draw::Rect {
            bounds: [0.0, bottom, page.columns, 1.0],
            color: theme.paper,
        });
        let help = if self.focus == ReaderFocus::Outline {
            "↑/↓ Jump · Enter Read · Tab Back · Esc Close"
        } else if self.outline_visible {
            "Tab Outline · ↑/↓ Scroll · PgUp/PgDn · Esc Close"
        } else {
            "↑/↓ Scroll · PgUp/PgDn · Esc Close"
        };
        draws.push(paint::text(
            [page.x, bottom],
            layout::elide(help, page.width),
            theme.muted,
            false,
        ));
        draws
    }
}

async fn deadline(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[derive(Default)]
enum Turn {
    #[default]
    Idle,
    Pending {
        text: String,
        submission: SessionId,
        cancel: bool,
        completed: Option<TurnId>,
        deadline: Option<Instant>,
    },
    Active {
        id: TurnId,
        cancelling: bool,
    },
}

impl Turn {
    fn ack_deadline(&self) -> Option<Instant> {
        match self {
            Turn::Pending { deadline, .. } => *deadline,
            _ => None,
        }
    }
}

#[derive(Default)]
struct Element {
    size: Option<[f32; 2]>,
    commands: Vec<Draw>,
}

#[derive(Default)]
struct Layers {
    elements: Vec<Element>,
}

impl Layers {
    fn discard_extra(&mut self, packet: &mut Packet, name: &str, count: usize) {
        for index in count..self.elements.len() {
            packet.delete_element(&layer_name(name, index));
        }
        self.elements.truncate(count);
    }

    fn update(
        &mut self,
        packet: &mut Packet,
        name: &str,
        size: [f32; 2],
        order: i32,
        batches: Vec<Vec<Draw>>,
        caps: Caps,
        reanchor: bool,
    ) {
        self.elements.resize_with(batches.len(), Element::default);
        // Equal-order elements are drawn by creation order.
        for (index, (element, commands)) in self.elements.iter_mut().zip(batches).enumerate() {
            let name = layer_name(name, index);
            element.update(packet, &name, size, order, commands, caps);
            if reanchor {
                // A height change can pull scrollback into the live screen.
                packet.anchor_to_viewport(&name);
            }
        }
    }
}

fn layer_name(name: &str, index: usize) -> String {
    if index == 0 {
        name.to_owned()
    } else {
        format!("{name}.{index}")
    }
}

impl Element {
    fn update(
        &mut self,
        packet: &mut Packet,
        name: &str,
        size: [f32; 2],
        order: i32,
        commands: Vec<Draw>,
        caps: Caps,
    ) {
        if let Some(previous) = self.size {
            if size != previous {
                packet.resize(name, size);
            }
            if commands != self.commands {
                packet.update(name, &commands, caps);
            }
        } else {
            packet.create(name, size, order, &commands, caps);
        }
        self.size = Some(size);
        self.commands = commands;
    }
}

struct App {
    transcript: Transcript,
    tasks: Tasks,
    schedule_count: usize,
    history: History,
    composer: Composer,
    prompt_top: usize,
    answer: Option<AnswerEditor>,
    info: Option<(String, Vec<String>, usize)>,
    reader: Option<Reader>,
    search: Option<Search>,
    links: Option<links::Navigation>,
    link_open: Option<links::Open>,
    login: Option<Login>,
    setup: Option<Startup>,
    viewport: Viewport,
    caps: Caps,
    theme: Theme,
    narrow_width: u16,
    narrow: bool,
    sheet: Layers,
    chrome: Layers,
    images: Images,
    reset_images: bool,
    targets: Vec<Target>,
    scrollbar_left: Option<f32>,
    last_sheet_click: Option<(BlockId, Instant)>,
    turn: Turn,
    connecting: bool,
    connected: bool,
    stream_closed: bool,
    agents: Option<(Vec<Value>, usize)>,
    send_pending: bool,
    sending: Option<(String, SessionId)>,
    picker: Option<(Vec<SessionMeta>, usize)>,
    picker_confirmation: Option<SessionMeta>,
    picker_deletion: Option<PickerDeletion>,
    picker_notice: Option<String>,
    retry: Option<(SessionId, String)>,
    sheet_focus: bool,
    selected: Option<usize>,
    dirty: bool,
    interrupt: Option<Instant>,
    notice: Option<String>,
    models: Option<(Vec<paper_core::route::Selection>, usize)>,
}

impl App {
    fn new(transcript: Transcript, config: UiConfig, caps: Caps) -> Self {
        Self {
            transcript,
            tasks: Tasks::default(),
            schedule_count: 0,
            history: History::default(),
            composer: Composer::default(),
            prompt_top: 0,
            answer: None,
            info: None,
            reader: None,
            search: None,
            links: None,
            link_open: None,
            login: None,
            setup: None,
            viewport: Viewport::default(),
            caps,
            theme: match config.theme {
                ThemeSetting::Light => Theme::LIGHT,
                ThemeSetting::Dark => Theme::DARK,
            },
            narrow_width: config.content_width,
            narrow: false,
            sheet: Layers::default(),
            chrome: Layers::default(),
            images: Images::default(),
            reset_images: false,
            targets: Vec::new(),
            scrollbar_left: None,
            last_sheet_click: None,
            turn: Turn::Idle,
            connecting: false,
            connected: true,
            stream_closed: false,
            agents: None,
            send_pending: false,
            sending: None,
            picker: None,
            picker_confirmation: None,
            picker_deletion: None,
            picker_notice: None,
            retry: None,
            sheet_focus: false,
            selected: None,
            dirty: true,
            interrupt: None,
            notice: None,
            models: None,
        }
    }

    fn busy(&self) -> bool {
        !matches!(self.turn, Turn::Idle)
            || self.transcript.active.is_some()
            || self.transcript.status == Status::Busy
    }

    fn dispatch(&mut self, live: &Live, command: Command) -> bool {
        if live.send.try_send(command).is_err() {
            self.disconnect("Daemon connection is unavailable");
            false
        } else {
            true
        }
    }

    fn disconnect(&mut self, message: impl Into<String>) {
        self.send_pending = false;
        self.connected = false;
        self.notice = Some(message.into());
        if let Turn::Pending { deadline, .. } = &mut self.turn {
            *deadline = None;
        }
        self.connecting = false;
        if let Some(answer) = &mut self.answer {
            answer.pending = false;
        }
        self.dirty = true;
    }

    fn message(&mut self, message: Message, live: &Live) {
        self.dirty = true;
        match message {
            Message::Notice(value) => {
                if let Err(error) = self.notification(&value) {
                    self.disconnect(error.to_string());
                }
            }
            Message::Prompt(result) => {
                let Turn::Pending {
                    text,
                    submission,
                    cancel,
                    completed,
                    ..
                } = std::mem::take(&mut self.turn)
                else {
                    self.disconnect("Unexpected prompt acknowledgement");
                    return;
                };
                match result {
                    Ok(PromptReceipt::Started(id)) => {
                        self.composer.accepted(text);
                        if completed.as_ref() != Some(&id) {
                            self.turn = Turn::Active {
                                id,
                                cancelling: false,
                            };
                            if cancel {
                                self.cancel(live);
                            }
                        }
                    }
                    Ok(PromptReceipt::Finished) => self.composer.accepted(text),
                    Ok(PromptReceipt::Queued) => {
                        self.composer.accepted(text);
                        self.notice = Some("Message queued".into());
                        if cancel {
                            self.cancel(live);
                        }
                    }
                    Ok(PromptReceipt::Missing) => {
                        self.retry = Some((submission, text));
                        self.notice = Some(
                            "Paper found no accepted submission. Press Enter to submit the draft."
                                .into(),
                        );
                    }
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
            Message::Cancel(result) => {
                if let Err(error) = result {
                    if let Turn::Active { cancelling, .. } = &mut self.turn {
                        *cancelling = false;
                    }
                    self.notice = Some(error.to_string());
                }
            }
            Message::Operation(method, result) => {
                if method == "agent.send" {
                    self.send_pending = false;
                }
                match result {
                    Ok(value) => {
                        self.notice = None;
                        if method != "session.answer" {
                            self.show_operation(method, value);
                        }
                    }
                    Err(error) => {
                        if let Some(answer) = &mut self.answer {
                            answer.pending = false;
                        }
                        self.notice = Some(error.to_string());
                    }
                }
            }
            Message::PreferenceError(error) => self.notice = Some(error.to_string()),
            Message::Open { result, created } => {
                self.connecting = false;
                match result {
                    Ok(opened) => {
                        self.agents = None;
                        self.send_pending = false;
                        self.sending = None;
                        self.transcript = opened.transcript;
                        self.tasks = Tasks::default();
                        self.tasks.replace(opened.tasks);
                        self.schedule_count = opened.schedule_count;
                        self.history.reset(
                            opened.cursor_token.filter(|_| opened.history_windows),
                            self.transcript.before,
                        );
                        self.composer = Composer::default();
                        self.viewport = Viewport::default();
                        self.reader = None;
                        self.search = None;
                        self.preferences(&opened.preferences);
                        self.targets.clear();
                        self.scrollbar_left = None;
                        self.last_sheet_click = None;
                        self.turn = Turn::Idle;
                        self.retry = None;
                        self.reset_images = true;
                        self.selected = None;
                        self.sheet_focus = false;
                        self.notice = created.then(|| "New session opened".into());
                    }
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
            Message::List(result) => {
                self.connecting = false;
                self.picker_notice = None;
                match result {
                    Ok(rows) if rows.is_empty() => self.notice = Some("No stored sessions".into()),
                    Ok(rows) => self.picker = Some((rows, 0)),
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
            Message::Reconnecting(error) => self.disconnect(error),
            Message::Reset(transcript) => {
                self.transcript = transcript;
                self.history.reset(None, self.transcript.before);
                self.viewport = Viewport::default();
                self.selected = None;
                if let Some(search) = &mut self.search {
                    search.invalidate();
                }
                for index in 0..self.transcript.blocks().len() {
                    self.viewport.invalidate(index);
                }
                self.targets.clear();
                self.scrollbar_left = None;
                self.last_sheet_click = None;
            }
            Message::Reconnected(baseline) => {
                self.connected = true;
                self.tasks.replace(baseline.tasks);
                self.schedule_count = baseline.schedule_count;
                self.transcript.status = baseline.status;
                self.transcript.active = baseline.active_turn_id;
                if baseline.history_windows {
                    self.history.token(baseline.cursor_token);
                    self.transcript.question = baseline.question;
                    if let Some(meta) = &baseline.metadata {
                        self.transcript.metadata(meta);
                    }
                }
                self.preferences(&baseline.preferences);
                if matches!(&self.turn, Turn::Active { id, .. } if self.transcript.active.as_ref() != Some(id))
                {
                    self.turn = Turn::Idle;
                }
                self.notice = None;
            }
            Message::Disconnected(error) => {
                self.stream_closed = true;
                self.disconnect(error.to_string());
            }
        }
    }

    fn preferences(&mut self, preferences: &HashMap<String, bool>) {
        self.history
            .preferences
            .extend(preferences.iter().map(|(key, value)| (key.clone(), *value)));
        if self.history.window.is_none() {
            self.apply_preferences(preferences);
        }
    }

    fn apply_preferences(&mut self, preferences: &HashMap<String, bool>) {
        let blocks = self.history.displaying(&self.transcript).blocks();
        for (index, block) in blocks.iter().enumerate() {
            if matches!(block.content, Content::ToolGroup(_)) {
                continue;
            }
            if let Some(collapsed) = preferences.get(&block.id.sequence.to_string()) {
                self.viewport.set_open(index, blocks, !collapsed);
            }
        }
    }

    fn notification(&mut self, value: &Value) -> Result<()> {
        let params = &value["params"];
        match value["method"].as_str() {
            Some("session.event") => {
                let record: Record = serde_json::from_value(params.clone())?;
                if record.session_id != self.transcript.session
                    || record.seq <= self.transcript.sequence
                {
                    return Ok(());
                }
                self.transcript.apply(&record)?;
                self.tasks.event(&record.event);
                match record.event {
                    Event::PromptAccepted {
                        ref submission_id, ..
                    } if submission_id.starts_with("input_user_")
                        && self.notice.as_deref() == Some("Message queued") =>
                    {
                        self.notice = None;
                    }
                    Event::ScheduleCount { count } => self.schedule_count = count,
                    Event::SessionArchive { archived: true } => self.schedule_count = 0,
                    _ => {}
                }
                if matches!(record.event, Event::TurnCompleted(_) | Event::TurnFailed(_)) {
                    if let Some(completed_turn) = record.turn_id {
                        match &mut self.turn {
                            Turn::Pending { completed, .. } => *completed = Some(completed_turn),
                            Turn::Active { id, .. } if *id == completed_turn => {
                                self.turn = Turn::Idle
                            }
                            _ => {}
                        }
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn sync_answer(&mut self) {
        match &self.transcript.question {
            Some(question)
                if self
                    .answer
                    .as_ref()
                    .is_none_or(|editor| editor.id != question.id) =>
            {
                self.answer = Some(AnswerEditor {
                    id: question.id.clone(),
                    index: 0,
                    answers: Vec::new(),
                    pending: false,
                    text: Composer::default(),
                    selected: 0,
                    checked: HashSet::new(),
                });
            }
            None => self.answer = None,
            _ => {}
        }
    }

    fn answer_key(&mut self, key: Key, live: &Live) {
        use paper_core::question::AnswerKind::*;
        let Some(question) = &self.transcript.question else {
            return;
        };
        let Some(editor) = &mut self.answer else {
            return;
        };
        if !self.connected || editor.pending {
            return;
        }
        if editor.index == question.questions.len() {
            if matches!(key, Key::Enter) {
                editor.pending = true;
                let args = json!({"question_id":editor.id, "answers":editor.answers});
                self.dispatch(
                    live,
                    Command::Operation {
                        method: "session.answer",
                        args,
                    },
                );
            }
            return;
        }
        let q = &question.questions[editor.index];
        let answer = match key {
            Key::Enter => match q.kind {
                FreeText => {
                    if let Err(error) = paper_core::question::validate_free_text(&editor.text.draft)
                    {
                        self.notice = Some(error.to_string());
                        return;
                    }
                    json!(editor.text.draft)
                }
                SingleChoice => json!(q.choices[editor.selected]),
                MultiSelect if !editor.checked.is_empty() => json!(q
                    .choices
                    .iter()
                    .enumerate()
                    .filter_map(|(i, choice)| editor.checked.contains(&i).then_some(choice))
                    .collect::<Vec<_>>()),
                MultiSelect => return,
            },
            key if matches!(q.kind, FreeText) => {
                editor.text.edit(key);
                self.notice = None;
                return;
            }
            Key::Up => {
                editor.selected = editor.selected.saturating_sub(1);
                return;
            }
            Key::Down => {
                editor.selected = (editor.selected + 1).min(q.choices.len() - 1);
                return;
            }
            Key::Text(text) if text == " " && matches!(q.kind, MultiSelect) => {
                if !editor.checked.insert(editor.selected) {
                    editor.checked.remove(&editor.selected);
                }
                return;
            }
            _ => return,
        };
        self.notice = None;
        editor.answers.push(answer);
        editor.index += 1;
        editor.selected = 0;
        editor.checked.clear();
        editor.text = Composer::default();
        if editor.index == question.questions.len() {
            editor.pending = true;
            let args = json!({"question_id":editor.id, "answers":editor.answers});
            self.dispatch(
                live,
                Command::Operation {
                    method: "session.answer",
                    args,
                },
            );
        }
    }

    fn show_operation(&mut self, method: &str, value: Value) {
        if method == "model.list" {
            match serde_json::from_value::<Vec<paper_core::route::Selection>>(
                value["models"].clone(),
            ) {
                Ok(mut models) if !models.is_empty() || !self.transcript.model.is_empty() => {
                    let current = paper_core::route::Selection {
                        model: self.transcript.model.clone(),
                        route: self.transcript.route.clone(),
                    };
                    let selected = models
                        .iter()
                        .position(|model| *model == current)
                        .unwrap_or_else(|| {
                            if !current.model.is_empty() {
                                models.insert(0, current);
                            }
                            0
                        });
                    self.models = Some((models, selected));
                }
                _ => {
                    self.notice = Some(
                        value["errors"]
                            .as_array()
                            .and_then(|errors| errors.first())
                            .and_then(Value::as_str)
                            .unwrap_or("No configured models")
                            .into(),
                    )
                }
            }
        } else if method.starts_with("auth.") {
            let lines = if let Some(url) = value["authorization_url"].as_str() {
                let mut lines = vec!["Open this URL in a browser to continue.".into()];
                lines.extend(layout::hard_wrap(url, usize::from(self.narrow_width)));
                lines
            } else {
                serde_json::to_string_pretty(&value)
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_owned)
                    .collect()
            };
            self.info = Some(("Authentication".into(), lines, 0));
        } else if method == "skill.list" {
            let mut lines = value["skills"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|skill| {
                    let name = str_field(skill, "name");
                    let description = str_field(skill, "description")
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    if description.is_empty() {
                        name.into()
                    } else {
                        format!("{name} · {description}")
                    }
                })
                .collect::<Vec<_>>();
            if lines.is_empty() {
                lines.push("No skills found.".into());
            } else {
                lines.insert(0, "Use /skill NAME with optional arguments.".into());
            }
            self.info = Some(("Available skills".into(), lines, 0));
        } else if method == "project.memory.list" {
            let mut lines = Vec::new();
            if let Some(notes) = value["notes"].as_array() {
                for note in notes {
                    let id = note["id"].as_i64().unwrap_or_default();
                    lines.push(format!("#{id} {}", str_field(note, "text")));
                }
            }
            if lines.is_empty() {
                lines.push("No notes saved. Use /remember TEXT to add a project decision.".into());
            }
            self.info = Some(("Project memory".into(), lines, 0));
        } else if method == "project.memory.save" {
            self.notice = Some(format!("Saved project note #{}", value["id"]));
        } else if method == "project.memory.delete" {
            self.notice = Some(if value["deleted"] == true {
                "Project note removed".into()
            } else {
                "Project note not found".into()
            });
        } else if method == "session.rename" {
            self.notice = Some(format!("Renamed session to {}", str_field(&value, "name")));
        } else if method == "session.effort" {
            let effort = str_field(&value, "effort");
            self.notice = Some(if effort == "default" {
                "Reasoning effort: provider default".into()
            } else {
                format!("Reasoning effort: {effort}")
            });
        } else if method == "session.model" {
            self.notice = Some(format!(
                "Selected {}",
                str_field(&value["selection"], "model")
            ));
        } else if method == "agent.list" {
            let rows = value["agents"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["id"] != self.transcript.session.0)
                .cloned()
                .collect::<Vec<_>>();
            if rows.is_empty() {
                self.notice = Some("No matching peers".into())
            } else {
                self.agents = Some((rows, 0))
            }
        } else if method == "agent.send" {
            if let Some((draft, _)) = self.sending.take() {
                if matches!(value["disposition"].as_str(), Some("queued" | "duplicate")) {
                    self.composer.accepted(draft);
                }
            }
            self.notice = Some(format!(
                "Message {} {}",
                str_field(&value, "disposition"),
                str_field(&value, "id")
            ));
        } else if let Some(items) = value["schedules"].as_array() {
            let mut rows: Vec<_> = items
                .iter()
                .map(|item| {
                    format!(
                        "{}  {}  {}",
                        str_field(item, "id"),
                        str_field(item, "next_due"),
                        str_field(item, "prompt")
                    )
                })
                .collect();
            if let Some(failures) = value["failed_schedules"].as_array() {
                for failure in failures {
                    rows.push(format!("{} · Failed", str_field(failure, "id")));
                    rows.push(str_field(failure, "error").to_owned());
                }
            }
            self.info = Some(("Schedules".into(), rows, 0));
        } else if let Ok(task) =
            serde_json::from_value::<paper_core::monitor::Monitor>(value["task"].clone())
        {
            let lines = serde_json::from_value(value["output"].clone()).unwrap_or_default();
            self.tasks.output(&task.id, lines);
        } else if let Some(items) = value["monitors"].as_array() {
            let rows = items
                .iter()
                .map(|item| {
                    format!(
                        "{}  {}  {}",
                        str_field(item, "id"),
                        str_field(item, "status"),
                        str_field(item, "name")
                    )
                })
                .collect();
            self.info = Some(("Monitors".into(), rows, 0));
        } else if method == "account.usage" {
            let current = self.transcript.route.quota_account();
            self.info = Some((
                "Usage and limits".into(),
                commands::usage_lines(&value, Some(&current)),
                0,
            ));
        } else if method == "session.goal" {
            let goal = &value["goal"];
            self.notice = Some(if goal.is_null() {
                "No goal".into()
            } else {
                format!(
                    "Goal {} · {} tokens used",
                    str_field(goal, "status"),
                    goal["tokens_used"]
                )
            });
        } else if let Some(id) = value["id"].as_str() {
            self.notice = Some(id.into());
        } else if value["deleted"].is_boolean() {
            self.notice = Some(
                if value["deleted"] == true {
                    "Schedule deleted"
                } else {
                    "Schedule ID not found"
                }
                .into(),
            );
        } else if value["cancelled"].is_boolean() {
            self.notice = Some(
                if value["cancelled"] == true {
                    "Cancelling monitor"
                } else {
                    "Monitor is inactive or unknown"
                }
                .into(),
            );
        }
    }

    fn cancel(&mut self, live: &Live) {
        if !self.connected || self.connecting {
            return;
        }
        let id = match &mut self.turn {
            Turn::Pending { cancel, .. } => {
                *cancel = true;
                return;
            }
            Turn::Active {
                id,
                cancelling: false,
            } => Some(id.clone()),
            Turn::Active { .. } => None,
            Turn::Idle => self.transcript.active.clone(),
        };
        if let Some(id) = id {
            if self.dispatch(live, Command::Cancel(id.clone())) {
                self.turn = Turn::Active {
                    id,
                    cancelling: true,
                };
            }
        }
    }

    fn submit(&mut self, live: &Live) -> bool {
        let draft = self.composer.draft.trim().to_owned();
        if self.local_command(&draft) {
            return false;
        }
        if self.connected && !self.connecting {
            if draft == "/model" {
                if self.dispatch(
                    live,
                    Command::Operation {
                        method: "model.list",
                        args: json!({}),
                    },
                ) {
                    self.composer.accepted(self.composer.draft.clone());
                }
                return false;
            }
            if draft == "/agents" || draft.starts_with("/agents ") {
                let name = draft.strip_prefix("/agents").unwrap_or("").trim();
                self.dispatch(live, Command::Agents(name.to_owned()));
                return false;
            }
            if let Some(addressed) = draft.strip_prefix("@agent:") {
                if self.send_pending {
                    return false;
                }
                if let Some((target, body)) = addressed.split_once(char::is_whitespace) {
                    let (to, reply) = target
                        .split_once('#')
                        .map_or((target, None), |(to, id)| (to, Some(id)));
                    let operation = self
                        .sending
                        .as_ref()
                        .filter(|(old, _)| old == &self.composer.draft)
                        .map(|(_, id)| id.clone())
                        .unwrap_or_else(SessionId::fresh);
                    let paths: Vec<_> = body
                        .split_whitespace()
                        .filter_map(|w| w.strip_prefix('@'))
                        .collect();
                    let args = json!({"to":to,"replyTo":reply,"summary":body.lines().next().unwrap_or("").chars().take(80).collect::<String>(),"body":body,"operation_id":operation,"paths":paths});
                    if self.dispatch(
                        live,
                        Command::Operation {
                            method: "agent.send",
                            args,
                        },
                    ) {
                        self.send_pending = true;
                        self.sending = Some((self.composer.draft.clone(), operation));
                    }
                } else {
                    self.notice = Some("Add a message after the recipient".into())
                }
                return false;
            }
            match background_command(&draft) {
                Some(Ok((method, args))) => {
                    if self.dispatch(live, Command::Operation { method, args }) {
                        self.composer = Composer::default();
                    }
                    return false;
                }
                Some(Err(hint)) => {
                    self.notice = Some(hint.into());
                    return false;
                }
                None => {}
            }
        }
        let (command, argument) = draft
            .split_once(char::is_whitespace)
            .map_or((draft.as_str(), ""), |(command, argument)| {
                (command, argument.trim())
            });
        match command {
            "/quit" if argument.is_empty() => return true,
            "/new" if self.connected && !self.connecting && self.turn.ack_deadline().is_none() => {
                let mut selection = Selection {
                    name: (!argument.is_empty()).then(|| argument.to_owned()),
                    cwd: (!self.transcript.cwd.is_empty())
                        .then(|| self.transcript.cwd.clone().into()),
                    ..Selection::default()
                };
                if !self.transcript.model.is_empty() {
                    selection.select_model(paper_core::route::Selection {
                        model: self.transcript.model.clone(),
                        route: self.transcript.route.clone(),
                    });
                }
                self.connecting = self.dispatch(live, Command::New(selection));
            }
            "/resume"
                if self.connected && !self.connecting && self.turn.ack_deadline().is_none() =>
            {
                let command = if argument.is_empty() {
                    Command::List
                } else {
                    Command::Resume(argument.into())
                };
                self.connecting = self.dispatch(live, command);
            }
            "/rename" if self.connected && !self.connecting => {
                if argument.is_empty() {
                    self.notice = Some("Enter /rename followed by a session name.".into());
                } else if self.dispatch(
                    live,
                    Command::Operation {
                        method: "session.rename",
                        args: json!({"name": argument}),
                    },
                ) {
                    self.composer.accepted(self.composer.draft.clone());
                }
            }
            "/new" | "/resume" | "/rename" => {}
            _ if !self.connected
                || matches!(self.turn, Turn::Pending { .. })
                || self.connecting => {}
            _ if self.transcript.archived && !draft.is_empty() => {
                self.notice = Some("Use /resume to reopen this archived session".into());
            }
            _ if !draft.is_empty() => {
                let text = self.composer.draft.clone();
                let submission = self
                    .retry
                    .take()
                    .filter(|(_, previous)| previous == &text)
                    .map_or_else(SessionId::fresh, |(submission, _)| submission);
                if self.dispatch(
                    live,
                    Command::Prompt {
                        text: text.clone(),
                        submission: submission.clone(),
                    },
                ) {
                    self.notice = None;
                    self.turn = Turn::Pending {
                        text,
                        submission,
                        cancel: false,
                        completed: None,
                        deadline: Some(Instant::now() + PROMPT_ACK_TIMEOUT),
                    };
                }
            }
            _ => {}
        }
        false
    }

    fn local_command(&mut self, command: &str) -> bool {
        match command {
            "/help" => self.reader = Some(Reader::manual()),
            "/tasks" if self.setup.is_none() => self.tasks.open(),
            "/login"
                if self
                    .setup
                    .as_ref()
                    .is_some_and(|setup| setup.session().is_some()) =>
            {
                self.notice = Some("Enter /retry to attach to the session.".into());
            }
            "/login" => self.login = Some(Login::new()),
            "/model" if self.setup.is_some() => {
                let startup = self.setup.as_ref().expect("welcome screen");
                if startup.session().is_some() {
                    self.notice = Some("Enter /retry to attach to the session.".into());
                } else {
                    self.login = Some(Login::model_picker(startup.selection.account.clone()));
                }
            }
            _ => return false,
        }
        self.composer.clear();
        true
    }

    fn start_admission(&mut self, admission: &mut Option<Admission>) {
        let mut startup = self.setup.clone().expect("initial selection");
        *admission = Some(tokio::spawn(async move {
            let result = startup.open().await;
            (startup, result)
        }));
        self.connecting = true;
    }

    fn keys(
        &mut self,
        keys: impl IntoIterator<Item = Key>,
        live: Option<&Live>,
        terminal: &mut Terminal,
        admission: &mut Option<Admission>,
    ) -> Result<bool> {
        for key in keys {
            self.dirty = true;
            if !matches!(key, Key::Click(..)) {
                self.last_sheet_click = None;
            }
            if self.picker.is_some() && self.picker_delete_key(&key) {
                continue;
            }
            if self.links.is_some() {
                self.link_key(key, terminal)?;
                if self.link_open.is_some() {
                    break;
                }
                continue;
            }
            if let Some(reader) = &mut self.reader {
                if reader.key(key) {
                    let group = reader.group.take();
                    self.reader = None;
                    if let Some(group) = group {
                        if self
                            .transcript
                            .blocks()
                            .get(group.index)
                            .is_some_and(|block| block.id == group.id)
                        {
                            self.reveal_selection(group.index);
                        }
                    }
                }
                continue;
            }
            if let Some(login) = &mut self.login {
                match login.key(
                    key,
                    terminal,
                    self.setup.as_ref().map(|setup| &setup.selection),
                )? {
                    login::Action::None => {}
                    login::Action::Close => self.login = None,
                    login::Action::Create(model) => {
                        let selection =
                            &mut self.setup.as_mut().expect("initial selection").selection;
                        selection.select_model(model);
                        self.start_admission(admission);
                        self.login = None;
                    }
                }
                continue;
            }
            let Some(live) = live else {
                if let Some((sessions, selected)) = &mut self.picker {
                    match key {
                        Key::Up => *selected = selected.saturating_sub(1),
                        Key::Down => *selected = (*selected + 1).min(sessions.len()),
                        Key::Escape | Key::Ctrl('c') => return Ok(true),
                        Key::Enter => {
                            let startup = self.setup.as_mut().expect("startup picker");
                            startup.resume = selected
                                .checked_sub(1)
                                .map(|index| sessions[index].id.clone());
                            self.picker = None;
                            self.start_admission(admission);
                        }
                        _ => {}
                    }
                    continue;
                }
                match key {
                    Key::Ctrl('c') if self.interrupt.is_some() => return Ok(true),
                    Key::Ctrl('c') => self.interrupt = Some(Instant::now() + DOUBLE_INTERRUPT),
                    Key::Enter if !self.connecting => {
                        let draft = self.composer.draft.trim().to_owned();
                        if draft == "/quit" {
                            return Ok(true);
                        }
                        if self.local_command(&draft) {
                            continue;
                        }
                        if draft == "/retry" {
                            self.start_admission(admission);
                            self.composer.clear();
                        }
                    }
                    key if !self.connecting => self.composer.edit(key),
                    _ => {}
                }
                continue;
            };
            if self.tasks.panel.is_some() {
                if let Some(id) = self.tasks.key(key) {
                    self.inspect_task(live, id);
                }
                continue;
            }
            if let Some(search) = &mut self.search {
                if matches!(key, Key::Escape | Key::Ctrl('c')) {
                    self.search = None;
                    self.history.cancel_search();
                } else {
                    let previous = search.field.draft.clone();
                    search.key(key);
                    if previous != search.field.draft {
                        self.history.cancel_search();
                    }
                }
                continue;
            }
            if let Some((models, index)) = &mut self.models {
                match key {
                    Key::Escape | Key::Ctrl('c') => self.models = None,
                    Key::Up => *index = index.saturating_sub(1),
                    Key::Down => *index = (*index + 1).min(models.len() - 1),
                    Key::Enter => {
                        let selection = models[*index].clone();
                        self.models = None;
                        if selection.model != self.transcript.model
                            || selection.route != self.transcript.route
                        {
                            self.dispatch(
                                live,
                                Command::Operation {
                                    method: "session.model",
                                    args: json!({"model":selection.model,"auth":selection.route.auth,"account":selection.route.account}),
                                },
                            );
                        }
                    }
                    _ => {}
                }
                continue;
            }
            if matches!(key, Key::Ctrl('o')) {
                self.dispatch(
                    live,
                    Command::Operation {
                        method: "model.list",
                        args: json!({}),
                    },
                );
                continue;
            }
            if let Some((rows, index)) = &mut self.agents {
                match key {
                    Key::Escape | Key::Ctrl('c') => self.agents = None,
                    Key::Up => *index = index.saturating_sub(1),
                    Key::Down => *index = (*index + 1).min(rows.len() - 1),
                    Key::Enter => {
                        let id = str_field(&rows[*index], "id").to_owned();
                        self.composer.address(&id, None);
                        self.agents = None;
                        self.sheet_focus = false;
                    }
                    _ => {}
                }
                continue;
            }
            if let Some((_, lines, offset)) = &mut self.info {
                match key {
                    Key::Up => *offset = offset.saturating_sub(1),
                    Key::Down => *offset = (*offset + 1).min(lines.len().saturating_sub(1)),
                    Key::PageUp => *offset = offset.saturating_sub(10),
                    Key::PageDown => *offset = (*offset + 10).min(lines.len().saturating_sub(1)),
                    Key::Escape | Key::Ctrl('c') | Key::Enter => self.info = None,
                    _ => {}
                }
                continue;
            }
            self.sync_answer();
            if self.answer.is_some() && self.picker.is_none() {
                match key {
                    Key::Ctrl('c') => {
                        if self.interrupt.is_some_and(|until| Instant::now() <= until) {
                            return Ok(true);
                        }
                        self.interrupt = Some(Instant::now() + DOUBLE_INTERRUPT);
                    }
                    Key::Escape => self.cancel(live),
                    _ => self.answer_key(key, live),
                }
                continue;
            }
            if let Some((sessions, selected)) = &mut self.picker {
                match key {
                    Key::Up => *selected = selected.saturating_sub(1),
                    Key::Down => *selected = (*selected + 1).min(sessions.len().saturating_sub(1)),
                    Key::Escape | Key::Ctrl('c') => self.picker = None,
                    Key::Enter if !sessions.is_empty() => {
                        let id = sessions[*selected].id.0.clone();
                        self.picker = None;
                        self.connecting = self.dispatch(live, Command::Resume(id));
                    }
                    _ => {}
                }
                continue;
            }
            match key {
                Key::Ctrl('f') if self.sheet_focus => self.search = Some(Search::default()),
                Key::Ctrl('c') => {
                    if self.interrupt.is_some_and(|until| Instant::now() <= until) {
                        return Ok(true);
                    }
                    self.interrupt = Some(Instant::now() + DOUBLE_INTERRUPT);
                }
                Key::Escape => self.cancel(live),
                Key::Tab
                    if !self.sheet_focus
                        && self.composer.draft.starts_with("@agent")
                        && !self.composer.draft.contains(char::is_whitespace) =>
                {
                    let name = self
                        .composer
                        .draft
                        .trim_start_matches("@agent")
                        .trim_start_matches(':')
                        .to_owned();
                    self.dispatch(live, Command::Agents(name.to_owned()));
                }
                Key::Tab
                    if !self.sheet_focus
                        && !self.connecting
                        && self.turn.ack_deadline().is_none()
                        && self.composer.complete(Path::new(&self.transcript.cwd)) => {}
                Key::Tab | Key::BackTab | Key::Ctrl('t') => {
                    self.sheet_focus = !self.sheet_focus;
                    self.selected = self.sheet_focus.then(|| self.viewport.top());
                }
                Key::Wheel(lines) => self.scroll(self.viewport.scroll() + f64::from(lines)),
                Key::Click(col, row) => self.click(col, row, terminal, live)?,
                key if self.sheet_focus => self.sheet_key(key, terminal, live)?,
                Key::Enter if self.submit(live) => return Ok(true),
                Key::Enter => {}
                key if !self.connecting && self.turn.ack_deadline().is_none() => {
                    if self.connected {
                        self.notice = None;
                    }
                    self.composer.edit(key);
                }
                _ => {}
            }
        }
        Ok(false)
    }

    fn inspect_task(&mut self, live: &Live, id: paper_core::ids::MonitorId) {
        if self.connected {
            self.dispatch(
                live,
                Command::Operation {
                    method: "shell.monitor",
                    args: json!({"action":"inspect","id":id}),
                },
            );
        }
    }

    fn scroll(&mut self, offset: f64) {
        let bottom = (self.viewport.total() - self.viewport.page()).max(0.0);
        if offset < 0.0 && self.history.displaying(&self.transcript).before != 0 {
            self.history.earlier(&self.transcript);
        } else if offset > bottom && self.history.window.is_some() && !self.history.loading() {
            if self
                .history
                .later(&self.transcript, self.viewport.page().ceil() as usize)
            {
                self.replace_history(None, Position::Anchor);
                return;
            }
        }
        self.viewport
            .scroll_to(offset, self.history.displaying(&self.transcript).blocks());
        self.selected = self.sheet_focus.then(|| self.viewport.top());
    }

    fn first_history(&mut self) {
        if self.history.displaying(&self.transcript).before == 0 {
            self.history.cancel();
            self.scroll(0.0);
        } else {
            self.history.first(&self.transcript);
        }
    }

    fn last_history(&mut self) {
        self.history.cancel();
        if self.history.window.is_some() {
            self.replace_history(None, Position::Last);
        } else {
            self.scroll(self.viewport.total());
        }
    }

    fn replace_history(&mut self, window: Option<Transcript>, position: Position) {
        let selected = self
            .selected
            .and_then(|index| {
                self.history
                    .displaying(&self.transcript)
                    .blocks()
                    .get(index)
            })
            .map(|block| block.id.clone());
        self.history.window = window;
        self.rebase_window(selected, position);
        if self.history.window.is_none() {
            let preferences = self.history.preferences.clone();
            self.apply_preferences(&preferences);
        }
    }

    fn rebase_window(&mut self, selected: Option<BlockId>, position: Position) {
        let blocks = self.history.displaying(&self.transcript).blocks();
        self.viewport.replace_window(
            blocks,
            position == Position::Anchor,
            position == Position::Last,
        );
        self.selected = self.sheet_focus.then(|| {
            selected
                .and_then(|id| {
                    blocks
                        .binary_search_by_key(&id.sequence, |block| block.id.sequence)
                        .ok()
                })
                .filter(|_| position == Position::Anchor)
                .unwrap_or_else(|| self.viewport.top())
        });
        self.targets.clear();
        self.scrollbar_left = None;
        self.last_sheet_click = None;
        if let Some(search) = &mut self.search {
            search.invalidate();
        }
    }

    fn trim_history(&mut self, rows: u16) {
        if !self.history.trim_due(self.transcript.sequence) {
            return;
        }
        let sequence = self.transcript.sequence;
        let cutoff = sequence.saturating_sub(paper_core::rpc::HISTORY_WINDOW);
        self.history.trim_at = sequence + paper_core::rpc::HISTORY_WINDOW;
        // A whole journal window can consist of deltas for a single short reply.
        // Keep enough distinct entries to fill the screen even at minimum height.
        let blocks = self.transcript.blocks();
        let screen = usize::from(rows) + 1;
        let Some(first_kept) = blocks.get(blocks.len().saturating_sub(screen)) else {
            return;
        };
        let cutoff = cutoff.min(first_kept.id.sequence.saturating_sub(1));
        if cutoff <= self.transcript.before {
            return;
        }
        let at_tail = self.history.window.is_none();
        let follow = self.viewport.follows_tail();
        let selected = self
            .selected
            .and_then(|index| self.transcript.blocks().get(index))
            .map(|block| block.id.clone());
        if at_tail
            && !follow
            && self
                .transcript
                .blocks()
                .get(self.viewport.top())
                .is_some_and(|block| block.id.sequence <= cutoff)
        {
            self.history.window = Some(self.transcript.clone());
        }
        self.transcript.trim_before(cutoff);
        self.history.preferences.retain(|key, _| {
            key.parse::<u64>()
                .is_ok_and(|seq| seq > self.transcript.before)
        });
        if self.history.window.is_none() {
            self.rebase_window(
                selected,
                if follow {
                    Position::Last
                } else {
                    Position::Anchor
                },
            );
        }
    }

    fn reveal_selection(&mut self, index: usize) {
        let top = self.viewport.y(index);
        let bottom = top + self.viewport.height(index);
        let adjustment = if bottom <= 0.0 {
            if self.viewport.height(index) <= self.viewport.page() as f32 {
                top
            } else {
                bottom - 1.0
            }
        } else if top >= self.viewport.page() as f32 {
            bottom - self.viewport.page() as f32
        } else {
            0.0
        };
        if adjustment != 0.0 {
            self.scroll(self.viewport.scroll() + f64::from(adjustment));
        }
        self.selected = Some(index);
    }

    fn click(&mut self, col: u16, row: u16, terminal: &mut Terminal, live: &Live) -> Result<()> {
        let previous = self.last_sheet_click.take();
        let (x, y) = (f32::from(col) + 0.5, f32::from(row) + 0.5);
        if y >= self.viewport.page() as f32 {
            self.sheet_focus = false;
            self.selected = None;
        } else {
            self.sheet_focus = true;
            if let Some(target) = self
                .targets
                .iter()
                .rev()
                .find(|target| target.contains(x, y))
            {
                let (index, action) = (target.index, target.action);
                self.selected = Some(index);
                self.action(index, action, terminal, live)?;
            } else if self.scrollbar_left.is_some_and(|left| x >= left) {
                self.scroll(
                    f64::from(y) / self.viewport.page()
                        * (self.viewport.total() - self.viewport.page()),
                );
            } else {
                self.selected = self.viewport.block_at_row(f64::from(y));
                if let Some((index, block)) = self.selected.and_then(|index| {
                    self.history
                        .displaying(&self.transcript)
                        .blocks()
                        .get(index)
                        .map(|block| (index, block))
                }) {
                    if self.viewport.open(block) {
                        let now = Instant::now();
                        if previous.is_some_and(|(id, at)| {
                            id == block.id && now.duration_since(at) <= DOUBLE_CLICK
                        }) {
                            self.action(index, Action::Toggle, terminal, live)?;
                        } else {
                            self.last_sheet_click = Some((block.id.clone(), now));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn picker_delete_key(&mut self, key: &Key) -> bool {
        if self.picker_deletion.is_some() {
            return true;
        }
        if let Some(session) = self.picker_confirmation.as_ref() {
            match key {
                Key::Escape | Key::Ctrl('c') => self.picker_confirmation = None,
                Key::Enter => {
                    let id = session.id.clone();
                    let limit = self.setup.is_some().then_some(RECENT_SESSION_LIMIT);
                    self.picker_deletion = Some(tokio::spawn(async move {
                        let result = live::delete_session(&id, limit).await;
                        (id, result)
                    }));
                }
                _ => {}
            }
            return true;
        }
        if *key != Key::Delete {
            return false;
        }
        self.picker_notice = None;
        let (sessions, selected) = self.picker.as_ref().expect("session picker");
        let offset = usize::from(self.setup.is_some());
        self.picker_confirmation = selected
            .checked_sub(offset)
            .and_then(|index| sessions.get(index))
            .cloned();
        true
    }

    fn finish_picker_deletion(&mut self, id: SessionId, result: Result<Result<Vec<SessionMeta>>>) {
        self.picker_confirmation = None;
        let (sessions, selected) = self.picker.as_mut().expect("session picker");
        self.picker_notice = match result {
            Ok(Ok(rows)) => {
                *sessions = rows;
                None
            }
            Ok(Err(error)) => {
                sessions.retain(|session| session.id != id);
                Some(format!(
                    "Session deleted. Could not refresh the list. {error}"
                ))
            }
            Err(error) => Some(error.to_string()),
        };
        *selected =
            (*selected).min((sessions.len() + usize::from(self.setup.is_some())).saturating_sub(1));
        self.dirty = true;
    }

    fn link_key(&mut self, key: Key, terminal: &mut Terminal) -> Result<()> {
        let navigation = self.links.as_mut().expect("link navigation");
        let cwd = Path::new(&self.transcript.cwd);
        match navigation.key(key) {
            links::Action::None => {}
            links::Action::Close => self.links = None,
            links::Action::Copy => {
                terminal.copy(&links::copy_destination(navigation.destination(), cwd))?;
                navigation.message = Some("Copied link destination".into());
            }
            links::Action::Open { graphical } => {
                match links::Open::new(navigation.destination(), cwd, graphical) {
                    Ok(opener) => {
                        navigation.message = None;
                        self.link_open = Some(opener);
                    }
                    Err(error) => navigation.message = Some(format!("{error:#}")),
                }
            }
        }
        Ok(())
    }

    fn link_message(&mut self, message: String) {
        if let Some(navigation) = &mut self.links {
            navigation.message = Some(message);
        } else {
            self.notice = Some(message);
        }
        self.dirty = true;
    }

    fn navigate_links(&mut self, index: usize) -> Result<()> {
        let Some(block) = self
            .history
            .displaying(&self.transcript)
            .blocks()
            .get(index)
        else {
            return Ok(());
        };
        if !matches!(block.content, Content::Markdown(_)) {
            return Ok(());
        }
        let destinations = if let Some(laid) = self
            .viewport
            .layout(index)
            .filter(|_| self.viewport.open(block))
        {
            laid.links.clone()
        } else {
            let [cols, _] = Terminal::dimensions()?;
            let width = if self.narrow {
                Page::new(cols, 0.0, self.narrow_width, self.caps.cell).width
            } else {
                Page::wide(cols, 0.0, self.caps.cell).width
            };
            layout::Layout::build(
                block,
                true,
                Geometry {
                    width,
                    cell: self.caps.cell,
                },
                self.theme,
                &|_| None,
            )
            .links
        };
        if !destinations.is_empty() {
            self.links = Some(links::Navigation::new(destinations, 0, false));
        }
        Ok(())
    }

    fn sheet_key(&mut self, key: Key, terminal: &mut Terminal, live: &Live) -> Result<()> {
        let scroll = self.viewport.scroll();
        let page = self.viewport.page().max(1.0);
        match key {
            Key::PageUp => self.scroll(scroll - page),
            Key::PageDown => self.scroll(scroll + page),
            Key::Ctrl('u') => self.scroll(scroll - page / 2.0),
            Key::Ctrl('d') => self.scroll(scroll + page / 2.0),
            Key::Home => self.first_history(),
            Key::End => self.last_history(),
            Key::Up | Key::Down => {
                let index = self.selected.unwrap_or_else(|| self.viewport.top());
                let limit = self
                    .history
                    .displaying(&self.transcript)
                    .blocks()
                    .len()
                    .saturating_sub(1);
                if key == Key::Up && index == 0 {
                    self.scroll(scroll - 1.0);
                    return Ok(());
                }
                if key == Key::Down && index >= limit {
                    let later_window = self.history.window.is_some();
                    self.scroll(self.viewport.total() + f64::from(later_window));
                    return Ok(());
                }
                let index = if key == Key::Up {
                    index.saturating_sub(1)
                } else {
                    (index + 1).min(limit)
                };
                self.reveal_selection(index);
            }
            Key::Text(text) => {
                for ch in text.chars() {
                    let scroll = self.viewport.scroll();
                    match ch {
                        'r' | 'i' => {
                            if let Some(peer) = self.selected.and_then(|i| {
                                self.history
                                    .displaying(&self.transcript)
                                    .peer_blocks
                                    .get(&i)
                            }) {
                                if ch == 'r' {
                                    self.composer.address(&peer.sender.0, Some(&peer.message.0));
                                    self.sheet_focus = false;
                                } else {
                                    self.reader = Some(Reader::peer(peer));
                                }
                            }
                        }
                        'j' => self.scroll(scroll + 1.0),
                        'k' => self.scroll(scroll - 1.0),
                        'g' => self.first_history(),
                        'G' => self.last_history(),
                        'w' => self.narrow = !self.narrow,
                        'l' => {
                            if let Some(index) = self.selected {
                                self.navigate_links(index)?;
                                if self.links.is_some() {
                                    break;
                                }
                            }
                        }
                        'c' => {
                            if let Some(index) = self.selected {
                                self.action(index, Action::Copy, terminal, live)?;
                            }
                        }
                        'C' => {
                            if let Some(index) = self.selected {
                                self.action(index, Action::CopyCode, terminal, live)?;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Key::Enter => {
                if let Some(index) = self.selected {
                    self.action(index, Action::Toggle, terminal, live)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn action(
        &mut self,
        index: usize,
        action: Action,
        terminal: &mut Terminal,
        live: &Live,
    ) -> Result<()> {
        let blocks = self.history.displaying(&self.transcript).blocks();
        let value = match action {
            Action::Link(link) => {
                if let Some(laid) = self
                    .viewport
                    .layout(index)
                    .filter(|laid| link < laid.links.len())
                {
                    self.links = Some(links::Navigation::new(laid.links.clone(), link, true));
                }
                return Ok(());
            }
            Action::Toggle => {
                if let Some(block) = blocks.get(index) {
                    if let Content::ToolGroup(group) = &block.content {
                        self.reader = Some(Reader::tools(index, block, group));
                        return Ok(());
                    }
                }
                if self.viewport.toggle(index, blocks) && self.connected {
                    let block = &blocks[index];
                    let collapsed = !self.viewport.open(block);
                    let id = block.id.sequence.to_string();
                    if self.history.window.is_none() {
                        self.history.preferences.insert(id.clone(), collapsed);
                    }
                    let command = Command::Preference {
                        block: id,
                        collapsed,
                    };
                    self.dispatch(live, command);
                }
                return Ok(());
            }
            Action::Copy => blocks.get(index).map(|block| block.content.text()),
            Action::CopyCode => self
                .viewport
                .layout(index)
                .and_then(|layout| layout.code.first())
                .map(|code| Cow::Borrowed(code.as_str()))
                .or_else(|| blocks.get(index)?.content.first_code().map(Cow::Owned)),
        };
        if let Some(value) = value {
            terminal.copy(&value)?;
            if self.connected {
                self.notice = Some("Copied to clipboard".into());
            }
        }
        Ok(())
    }

    fn frame(
        &mut self,
        terminal: &mut Terminal,
        [cols, rows]: [u16; 2],
        reanchor: bool,
        state: &Path,
    ) -> Result<()> {
        self.sync_answer();
        let mut page = if self.narrow {
            Page::new(cols, 0.0, self.narrow_width, self.caps.cell)
        } else {
            Page::wide(cols, 0.0, self.caps.cell)
        };
        let (_, editor_width) = prompt_column(page);
        let (editor, caret) = self.composer.rows(editor_width);
        let editor_height = editor
            .len()
            .min(if self.setup.is_some() { 5 } else { 10 })
            .min(usize::from(rows.saturating_sub(1).max(1)));
        let chrome_rows = if self.search.is_some() {
            2
        } else {
            editor_height as u16 + 1
        }
        .min(rows);
        page.height = f32::from(rows - chrome_rows);
        let activity = if self.connected
            && self.history.window.is_none()
            && self.busy()
            && !matches!(
                self.turn,
                Turn::Pending { .. }
                    | Turn::Active {
                        cancelling: true,
                        ..
                    }
            ) {
            self.transcript.live_activity()
        } else {
            None
        };
        self.viewport.set_activity(activity);

        let mut pending = Packet::default();
        if std::mem::take(&mut self.reset_images) {
            self.images.reset(&mut pending);
        }
        let paged_search = self.history.paged(&self.transcript);
        let mut changes: Vec<_> = self.transcript.changes().collect();
        let blocks = if let Some(window) = &mut self.history.window {
            changes = window.changes().collect();
            window.blocks()
        } else {
            self.transcript.blocks()
        };
        let geometry = Geometry {
            width: page.width,
            cell: page.cell,
        };
        let found = self.search.as_mut().and_then(|search| {
            changes.sort_unstable();
            changes.dedup();
            search.update(geometry, blocks, &changes, paged_search)
        });
        self.viewport.set_search(found, blocks);
        let visible = self.viewport.measure(
            blocks,
            f64::from(page.height),
            geometry,
            self.theme,
            changes,
            |path| self.images.size(path),
        );
        if let Some((query, direction)) = self.search.as_mut().and_then(Search::take_seek) {
            self.history
                .search(&self.transcript, query, direction, geometry);
        }

        let chrome = self.chrome_commands(page, rows, editor_height, &editor, caret);
        let chrome = command_batches(chrome, self.caps, self.caps.elements - 1);
        let sheet_limit = self.caps.elements - chrome.len();
        let prefix = terminal.prefix().to_owned();
        let mut drawn = HashSet::new();
        let mut uploads = Vec::new();
        let painted = paint::sheet(
            page,
            self.theme,
            &self.viewport,
            visible,
            Controls::Interactive(self.selected),
            self.caps.commands.saturating_mul(sheet_limit),
            |path| {
                let id = self.images.id(path, &prefix)?;
                if drawn.len() >= self.caps.images.min(VIEW_LIMIT) && !drawn.contains(&id) {
                    return None;
                }
                if drawn.insert(id.clone()) {
                    uploads.push(path.to_owned());
                }
                Some(id)
            },
        );
        self.targets = painted.targets;
        self.scrollbar_left = painted.scrollbar_left;
        let mut seen = HashSet::new();
        let session_id = Path::new(&self.transcript.session.0);
        let session_dir = session_id
            .file_name()
            .filter(|name| *name == session_id.as_os_str())
            .map(|name| state.join("sessions").join(name));
        let mut candidates = 0;
        let limit = self.caps.images.min(VIEW_LIMIT);
        for path in painted.images {
            if candidates >= limit {
                break;
            }
            if seen.insert(path.clone())
                && self.images.request(
                    &path,
                    Path::new(&self.transcript.cwd),
                    session_dir.as_deref(),
                    self.caps,
                )
            {
                candidates += 1;
            }
        }
        self.images.release_hidden(&drawn, &mut pending);
        terminal.send(pending)?;
        for path in uploads {
            if let Some(packet) = self.images.upload(&path, &prefix) {
                terminal.send(packet)?;
            }
        }

        self.images.prune();

        let sheet = command_batches(painted.commands, self.caps, sheet_limit);
        let sheet_name = format!("{prefix}sheet");
        let chrome_name = format!("{prefix}chrome");
        let mut packet = Packet::default();
        self.sheet
            .discard_extra(&mut packet, &sheet_name, sheet.len());
        self.chrome
            .discard_extra(&mut packet, &chrome_name, chrome.len());
        self.sheet.update(
            &mut packet,
            &sheet_name,
            [f32::from(cols), page.height],
            0,
            sheet,
            self.caps,
            reanchor,
        );
        self.chrome.update(
            &mut packet,
            &chrome_name,
            [f32::from(cols), f32::from(rows)],
            1,
            chrome,
            self.caps,
            reanchor,
        );
        if self.connected {
            terminal.vstatus.update(self.tasks.items());
        } else {
            terminal.vstatus.clear();
        }
        terminal.send(packet)?;
        Ok(())
    }

    fn chrome_commands(
        &mut self,
        page: Page,
        rows: u16,
        editor_height: usize,
        editor: &[String],
        caret: [usize; 2],
    ) -> Vec<Draw> {
        if let Some(panel) = &self.tasks.panel {
            if let Some(detail) = &panel.detail {
                let mut lines = vec![detail.id.0.clone()];
                if let Some(task) = self.tasks.get(&detail.id) {
                    lines.push(tasks::label(task));
                    if let Some(source) = &task.source {
                        lines.extend(layout::hard_wrap(source, page.width));
                    }
                    if let Some(detail) = task
                        .outcome
                        .as_ref()
                        .and_then(|outcome| outcome.detail.as_deref())
                        .or(task.detail.as_deref())
                    {
                        lines.extend(layout::hard_wrap(detail, page.width));
                    }
                    if task.status == paper_core::monitor::MonitorStatus::Running
                        && task.outcome.is_some()
                    {
                        lines.push("Watcher still running".into());
                    }
                }
                if detail.lines.is_empty() {
                    lines.push("No captured output.".into());
                }
                for line in &detail.lines {
                    let suffix = if line.truncated { " …" } else { "" };
                    lines.extend(layout::hard_wrap(
                        &format!("[{}] {}{suffix}", line.stream, line.text),
                        page.width,
                    ));
                }
                let title = self
                    .tasks
                    .get(&detail.id)
                    .map_or_else(|| "Background task".into(), |task| task.name.clone());
                let detail = self
                    .tasks
                    .panel
                    .as_mut()
                    .and_then(|panel| panel.detail.as_mut())
                    .expect("task detail");
                detail.scroll_limit = lines
                    .len()
                    .saturating_sub(usize::from(rows.saturating_sub(3)).max(1));
                detail.offset = detail.offset.min(detail.scroll_limit);
                return paint_dialog(
                    page,
                    rows,
                    self.theme,
                    &title,
                    lines.iter().skip(detail.offset),
                    "↑/↓ Scroll · Esc Tasks",
                );
            }
            if self.tasks.items().is_empty() {
                return paint_dialog(
                    page,
                    rows,
                    self.theme,
                    "Background tasks",
                    ["No background tasks.".into()].iter(),
                    "Esc Close",
                );
            }
            return paint_picker(
                page,
                rows,
                self.theme,
                "Background tasks",
                "↑/↓ Select · Enter Inspect · Esc Close",
                self.tasks.items().len(),
                panel.selected,
                |i| {
                    let task = &self.tasks.items()[i];
                    PickerRow {
                        name: task.name.clone(),
                        right: tasks::label(task),
                        path: task.id.0.clone(),
                        detail: String::new(),
                        compact: tasks::label(task),
                    }
                },
            );
        }
        if let Some(navigation) = &self.links {
            let graphical = links::graphical_available();
            let mut options = Vec::new();
            if let Some(choice) = navigation.choice() {
                options.push(format!(
                    "{} Open in terminal",
                    if choice { " " } else { "›" }
                ));
                options.push(if graphical {
                    format!("{} Open with xdg-open", if choice { "›" } else { " " })
                } else {
                    "  xdg-open unavailable over SSH".into()
                });
            }
            let mut lines = layout::hard_wrap(navigation.destination(), page.width);
            if let Some(message) = &navigation.message {
                options.extend(layout::hard_wrap(message, page.width));
            }
            let room = usize::from(rows.saturating_sub(3));
            lines.truncate(room.saturating_sub(options.len()).max(1));
            lines.extend(options);
            let footer = if graphical {
                "↑/↓ Move · Enter · o Terminal · O Desktop · c Copy · Esc Close"
            } else {
                "↑/↓ Move · Enter · o Terminal · c Copy · Esc Close"
            };
            return paint_dialog(
                page,
                rows,
                self.theme,
                &navigation.heading(),
                lines.iter(),
                footer,
            );
        }
        if let Some(reader) = &mut self.reader {
            if reader.refresh(self.history.displaying(&self.transcript)) {
                return reader.draw(page, rows, self.theme, self.caps.commands);
            }
            self.reader = None;
        }
        if let Some(login) = &self.login {
            let (title, lines, footer) = login.dialog(page.width, rows);
            return paint_dialog(page, rows, self.theme, title, lines.iter(), footer);
        }
        if let Some(startup) = self.setup.as_ref().filter(|_| self.picker.is_none()) {
            let room = usize::from(rows.saturating_sub(3));
            let editor_height = editor_height.min(room);
            let first = caret[1].saturating_sub(editor_height.saturating_sub(1));
            let prompt = if page.width >= 3 { "› " } else { "" };
            let mut lines = layout::hard_wrap(
                if self.connecting {
                    "Opening your session…"
                } else {
                    self.notice
                        .as_deref()
                        .unwrap_or("Sign in to start a session.")
                },
                page.width,
            );
            lines.truncate(room - editor_height);
            let prompt_row = lines.len();
            lines.extend(
                editor
                    .iter()
                    .skip(first)
                    .take(editor_height)
                    .map(|line| format!("{prompt}{line}")),
            );
            let mut draws = paint_dialog(
                page,
                rows,
                self.theme,
                "Welcome to Paper",
                lines.iter(),
                if startup.session().is_some() {
                    "/retry Attach · /help Manual · /quit"
                } else {
                    "/login Sign in · /model Pick model · /help Manual · /quit"
                },
            );
            if !self.connecting && editor_height > 0 {
                draws.push(paint_caret(
                    page,
                    self.theme,
                    page.x + prompt.chars().count() as f32 + caret[0] as f32,
                    DIALOG_BODY_Y + (prompt_row + caret[1] - first) as f32,
                ));
            }
            return draws;
        }
        if let Some(search) = &self.search {
            return paint_search(page, rows, self.theme, search, self.history.loading());
        }
        if let Some((models, index)) = &self.models {
            let title = format!(
                "Model · {} · {}",
                self.transcript.model,
                self.transcript.route.auth.label()
            );
            return paint_picker(
                page,
                rows,
                self.theme,
                &title,
                "↑/↓ Select   Enter Apply   Esc Close",
                models.len(),
                *index,
                |i| {
                    let selection = &models[i];
                    PickerRow {
                        name: selection.model.clone(),
                        right: selection.route.auth.label().into(),
                        path: String::new(),
                        detail: String::new(),
                        compact: selection.route.auth.label().into(),
                    }
                },
            );
        }
        if let Some((agents, index)) = &self.agents {
            return paint_picker(
                page,
                rows,
                self.theme,
                "Agents",
                "↑/↓ Select   Enter Address   Esc Cancel",
                agents.len(),
                *index,
                |i| {
                    let a = &agents[i];
                    let cwd = str_field(a, "cwd");
                    let id = str_field(a, "id");
                    let name = str_field(a, "name");
                    let short = short_session_id(id);
                    let label = if name == id {
                        directory_name(cwd)
                    } else {
                        name
                    };
                    let mut metadata = vec![cwd.to_owned()];
                    if let Some(tool) = a["currentTool"].as_str() {
                        metadata.push(tool.to_owned());
                    }
                    if let Some(parent) = a["parent"].as_str() {
                        metadata.push(format!("Parent {}", short_session_id(parent)));
                    }
                    for claim in a["claims"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|c| c["path"].as_str())
                    {
                        metadata.push(format!("Claim {claim}"));
                    }
                    PickerRow {
                        name: format!("{label} · {short}"),
                        right: str_field(a, "status").into(),
                        path: metadata.join(" · "),
                        detail: String::new(),
                        compact: String::new(),
                    }
                },
            );
        }
        if let Some(session) = &self.picker_confirmation {
            let mut lines = vec![session.name.clone()];
            if session.name != session.id.0 {
                lines.push(session.id.0.clone());
            }
            let footer = if self.picker_deletion.is_some() {
                "Deleting session…"
            } else {
                "Enter Delete permanently · Esc Cancel"
            };
            return paint_dialog(
                page,
                rows,
                self.theme,
                "Delete session?",
                lines.iter(),
                footer,
            );
        }
        if let Some((sessions, selected)) = &self.picker {
            let startup = self.setup.is_some();
            return paint_picker(
                page,
                rows,
                self.theme,
                if startup {
                    "Choose a session"
                } else {
                    "Resume session"
                },
                self.picker_notice
                    .as_deref()
                    .unwrap_or(if !startup && sessions.is_empty() {
                        "No stored sessions · Esc Close"
                    } else {
                        "↑/↓ Select   Enter Open   Del Delete   Esc Close"
                    }),
                sessions.len() + usize::from(startup),
                *selected,
                |i| {
                    if startup && i == 0 {
                        return PickerRow {
                            name: "New session".into(),
                            right: String::new(),
                            path: String::new(),
                            detail: String::new(),
                            compact: String::new(),
                        };
                    }
                    let meta = &sessions[i - usize::from(startup)];
                    let status = commands::status(meta);
                    let model = meta.model.strip_prefix("deepseek/").unwrap_or(&meta.model);
                    let name = if !startup && meta.name == meta.id.0 {
                        format!(
                            "{} · {}",
                            directory_name(&meta.cwd),
                            short_session_id(&meta.id.0)
                        )
                    } else {
                        meta.name.clone()
                    };
                    PickerRow {
                        name,
                        right: if page.width >= 40 {
                            meta.updated_at.format("%Y-%m-%d %H:%M").to_string()
                        } else {
                            String::new()
                        },
                        path: meta.cwd.clone(),
                        detail: format!("{model} · {status}"),
                        compact: format!("{status} · {model}"),
                    }
                },
            );
        }
        if let Some((title, lines, offset)) = &self.info {
            return paint_dialog(
                page,
                rows,
                self.theme,
                title,
                lines.iter().skip(*offset),
                "↑/↓ Scroll · Esc Close",
            );
        }
        if let (Some(editor), Some(question)) = (&self.answer, &self.transcript.question) {
            let q = &question.questions[editor.index.min(question.questions.len() - 1)];
            let title = format!(
                "Question {} of {}",
                editor.index.min(question.questions.len() - 1) + 1,
                question.questions.len()
            );
            let prompt_room = (usize::from(rows) / 3).max(1);
            let wrapped = layout::hard_wrap(&q.prompt, page.width);
            let mut lines: Vec<_> = wrapped.iter().take(prompt_room).cloned().collect();
            if wrapped.len() > prompt_room {
                if let Some(last) = lines.last_mut() {
                    *last = layout::elide(&format!("{last}…"), page.width);
                }
            }
            let hint = match q.kind {
                paper_core::question::AnswerKind::FreeText => {
                    lines.push(format!("› {}", editor.text.draft));
                    "Enter Confirm · Esc Cancel turn"
                }
                _ => {
                    let visible = usize::from(rows).saturating_sub(lines.len() + 3).max(1);
                    let first = editor.selected.saturating_sub(visible.saturating_sub(1));
                    for (index, choice) in q.choices.iter().enumerate().skip(first).take(visible) {
                        let cursor = if index == editor.selected { "›" } else { " " };
                        let mark = if editor.checked.contains(&index) {
                            "[x] "
                        } else if matches!(q.kind, paper_core::question::AnswerKind::MultiSelect) {
                            "[ ] "
                        } else {
                            ""
                        };
                        lines.push(format!("{cursor} {mark}{choice}"));
                    }
                    if matches!(q.kind, paper_core::question::AnswerKind::MultiSelect) {
                        "↑/↓ Move · Space Select · Enter Confirm · Esc Cancel turn"
                    } else {
                        "↑/↓ Move · Enter Confirm · Esc Cancel turn"
                    }
                }
            };
            let notice = if editor.pending {
                "Sending answer…"
            } else {
                self.notice.as_deref().unwrap_or(hint)
            };
            return paint_dialog(page, rows, self.theme, &title, lines.iter(), notice);
        }
        let edit_y = page.height;
        let edit_height = editor_height as f32;
        let edit_right = page.x + page.width as f32;
        let [pixel_x, pixel_y] = page.cell.map(|pixels| 1.0 / f32::from(pixels));
        let border_x = pixel_x.min(0.2);
        let border_y = pixel_y.min(0.2);
        let mut commands = vec![
            Draw::Rect {
                bounds: [0.0, edit_y, page.columns, f32::from(rows) - edit_y],
                color: self.theme.paper,
            },
            Draw::Rect {
                bounds: [page.x, edit_y, page.width as f32, edit_height],
                color: self.theme.rule,
            },
            Draw::Rect {
                bounds: [
                    page.x + border_x,
                    edit_y + border_y,
                    page.width as f32 - 2.0 * border_x,
                    edit_height - 2.0 * border_y,
                ],
                color: self.theme.paper,
            },
        ];
        let (edit_x, edit_width) = prompt_column(page);
        let status = if !self.connected {
            if matches!(self.turn, Turn::Pending { .. }) {
                "Prompt unconfirmed · Reconnecting…"
            } else {
                "Disconnected"
            }
        } else if self.connecting {
            "Opening session…"
        } else {
            match self.turn {
                Turn::Pending { deadline: None, .. } => "Prompt acceptance unknown · /new or /quit",
                Turn::Pending { cancel: true, .. }
                | Turn::Active {
                    cancelling: true, ..
                } => "Cancelling…",
                Turn::Pending { .. } => "Sending…",
                _ if self.busy() => "",
                _ if self.transcript.archived => "Archived",
                _ if self.transcript.status == Status::Error => "Session error",
                _ => "Ready",
            }
        };
        let mut status = status.to_owned();
        for (count, label) in [
            (self.tasks.active_monitors(), "active monitor"),
            (self.schedule_count, "scheduled action"),
        ] {
            if count > 0 {
                let separator = if status.is_empty() { "" } else { " · " };
                let suffix = if count == 1 { "" } else { "s" };
                status.push_str(&format!("{separator}{count} {label}{suffix}"));
            }
        }
        let details = if self.history.loading() {
            Some("Loading session history…")
        } else {
            self.notice
                .as_deref()
                .or(self.composer.completion.as_deref())
        };
        let separator = if status.is_empty() { "" } else { " · " };
        let status = if self.interrupt.is_some() {
            format!("{status}{separator}Press Ctrl+C again to exit")
        } else if let Some(details) = details {
            format!("{status}{separator}{details}")
        } else if let Some(usage) = self.transcript.usage.as_ref().filter(|usage| {
            usage.selection.as_ref().is_none_or(|selection| {
                selection.model == self.transcript.model && selection.route == self.transcript.route
            })
        }) {
            let estimate = usage
                .cost_estimate
                .as_ref()
                .map_or_else(String::new, |cost| format!(" · ≈${:.6}", cost.usd));
            format!(
                "{status}{separator}{} · {} · {} tokens{estimate}",
                self.transcript.model,
                self.transcript.route.auth.label(),
                usage.total_tokens
            )
        } else if !self.transcript.model.is_empty() {
            format!(
                "{status}{separator}{} · {}",
                self.transcript.model,
                self.transcript.route.auth.label()
            )
        } else {
            status
        };
        if rows >= 2 {
            commands.push(paint::text(
                [edit_x, f32::from(rows - 1)],
                layout::elide(&status, edit_width),
                if !self.connected {
                    self.theme.error
                } else if details.is_some() {
                    self.theme.warn
                } else {
                    self.theme.muted
                },
                false,
            ));
        }
        let hidden = editor.len() - editor_height;
        self.prompt_top = self.prompt_top.clamp(
            caret[1].saturating_sub(editor_height - 1),
            caret[1].min(hidden),
        );
        let first = self.prompt_top;
        if hidden > 0 {
            let track_height = edit_height - 2.0 * border_y;
            let thumb = (track_height * edit_height / editor.len() as f32).max(0.25);
            let y = edit_y + border_y + (track_height - thumb) * first as f32 / hidden as f32;
            commands.push(Draw::Rect {
                bounds: [edit_right - 0.46, y, 0.24, thumb],
                color: self.theme.muted,
            });
        }
        if self.composer.draft.is_empty() {
            commands.push(paint::text(
                [edit_x, edit_y],
                layout::elide("Write a prompt", edit_width),
                self.theme.muted,
                false,
            ));
        } else {
            for (row, line) in editor.iter().skip(first).take(editor_height).enumerate() {
                commands.push(paint::text(
                    [edit_x, edit_y + row as f32],
                    line.clone(),
                    self.theme.ink,
                    false,
                ));
            }
        }
        if !self.sheet_focus && self.turn.ack_deadline().is_none() && !self.connecting {
            commands.push(paint_caret(
                page,
                self.theme,
                (edit_x + caret[0] as f32).min(edit_right - 0.5),
                edit_y + (caret[1] - first) as f32,
            ));
        }
        commands
    }
}

struct AnswerEditor {
    id: paper_core::ids::QuestionId,
    index: usize,
    answers: Vec<Value>,
    pending: bool,
    text: Composer,
    selected: usize,
    checked: HashSet<usize>,
}

fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

fn background_command(draft: &str) -> Option<Result<(&'static str, Value), &'static str>> {
    let (command, tail) = draft.split_once(char::is_whitespace).unwrap_or((draft, ""));
    let tail = tail.trim();
    Some(match command {
        "/memory" if tail.is_empty() => Ok(("project.memory.list", json!({}))),
        "/memory" => Err("Use /memory to list this project's notes."),
        "/remember" if !tail.is_empty() => Ok(("project.memory.save", json!({"text":tail}))),
        "/remember" => Err("Use /remember TEXT to save an explicit project decision."),
        "/forget" => match tail.parse::<i64>() {
            Ok(id) if id > 0 => Ok(("project.memory.delete", json!({"id":id}))),
            _ => Err("Use /forget ID to remove a project note. Use /memory to find its ID."),
        },
        "/skills" if tail.is_empty() => Ok(("skill.list", json!({}))),
        "/skill" if tail.is_empty() => Err("Use /skill NAME or /skills to list available skills."),
        "/auth" => match tail.split_once(' ').unwrap_or((tail, "")) {
            ("" | "status", "") => Ok(("auth.status", json!({}))),
            (action @ ("login" | "logout"), account) => Ok((
                if action == "login" {
                    "auth.login"
                } else {
                    "auth.logout"
                },
                json!({"provider":"openai","mode":"chatgpt_plan","account":(!account.trim().is_empty()).then_some(account.trim())}),
            )),
            ("cancel", "") => Ok((
                "auth.cancel",
                json!({"provider":"openai","mode":"chatgpt_plan"}),
            )),
            _ => Err(
                "Use /auth status, /auth login [ACCOUNT], /auth logout [ACCOUNT] or /auth cancel",
            ),
        },
        "/usage" if tail.is_empty() => Ok(("account.usage", json!({"days":7}))),
        "/usage" => tail
            .parse::<u64>()
            .ok()
            .filter(|days| (1..=90).contains(days))
            .map(|days| ("account.usage", json!({"days":days})))
            .ok_or("Use /usage [DAYS] with a number from 1 to 90"),
        "/effort" if tail.is_empty() => Ok(("session.effort", json!({}))),
        "/effort" => paper_core::route::Effort::parse(tail)
            .map(|effort| ("session.effort", json!({"effort":effort})))
            .map_err(|_| "Use /effort [default|low|medium|high|max]"),
        "/model" if tail.starts_with("task ") => Ok((
            "session.model",
            json!({"task_class":tail[5..].trim().replace('-', "_")}),
        )),
        "/model" if !tail.is_empty() => Ok(("session.model", json!({"model":tail}))),
        "/cron" => match tail.split_once(' ').unwrap_or((tail, "")) {
            ("" | "list", "") => Ok(("schedule.list", json!({}))),
            ("delete", id) if !id.is_empty() => Ok(("schedule.delete", json!({"id":id.trim()}))),
            ("once", rest) => rest
                .split_once(' ')
                .map(|(at, prompt)| {
                    (
                        "schedule.create",
                        json!({"kind":"once","at":at,"prompt":prompt.trim()}),
                    )
                })
                .ok_or("Use /cron once RFC3339 prompt"),
            ("add", rest) => (|| {
                let help = "Use /cron add MIN HOUR DOM MONTH DOW [--tz=Zone] [--catch-up] | prompt";
                let (fields, prompt) = rest.split_once('|').ok_or(help)?;
                let mut fields = fields.split_ascii_whitespace();
                let cron = fields.by_ref().take(5).collect::<Vec<_>>();
                if cron.len() != 5 || prompt.trim().is_empty() {
                    return Err(help);
                }
                let mut args = json!({"kind":"cron","cron":cron.join(" "),"prompt":prompt.trim()});
                for flag in fields {
                    if let Some(zone) = flag.strip_prefix("--tz=") {
                        args["timezone"] = json!(zone);
                    } else if flag == "--catch-up" {
                        args["catch_up"] = json!(true);
                    } else {
                        return Err(help);
                    }
                }
                Ok(("schedule.create", args))
            })(),
            _ => Err("Use /cron list, /cron add, /cron once or /cron delete ID"),
        },
        "/goal" => match tail.split_once(' ').unwrap_or((tail, "")) {
            ("" | "get", "") => Ok(("session.goal", json!({"action":"get"}))),
            (action @ ("clear" | "complete"), "") => Ok(("session.goal", json!({"action":action}))),
            ("set", text) if !text.is_empty() => (|| {
                let mut args = json!({"action":"set","text":text});
                if let Some(option) = text.strip_prefix("--budget=") {
                    let help = "Use /goal set --budget=NUMBER text";
                    let (budget, text) = option.split_once(' ').ok_or(help)?;
                    args["token_budget"] = json!(budget.parse::<u64>().map_err(|_| help)?);
                    args["text"] = json!(text.trim());
                }
                Ok(("session.goal", args))
            })(),
            _ => Err("Use /goal set [--budget=N] text, /goal get, /goal complete or /goal clear"),
        },
        "/monitor" => match tail.split_once(' ').unwrap_or((tail, "")) {
            ("" | "list", "") => Ok(("shell.monitor", json!({"action":"list"}))),
            ("cancel", id) if !id.is_empty() => {
                Ok(("shell.monitor", json!({"action":"cancel","id":id.trim()})))
            }
            (kind @ ("start" | "watch" | "ws"), rest) => rest
                .split_once('|')
                .map(|(name, source)| {
                    let mut args = json!({"action":"start","name":name.trim()});
                    args[if kind == "ws" { "url" } else { "command" }] = json!(source.trim());
                    if kind == "watch" {
                        args["completion"] = json!("signal");
                    }
                    ("shell.monitor", args)
                })
                .ok_or("Use /monitor start NAME | command, /monitor watch NAME | command or /monitor ws NAME | URL"),
            _ => Err("Use /monitor list, /monitor start, /monitor watch, /monitor ws or /monitor cancel ID"),
        },
        _ => return None,
    })
}

#[cfg(test)]
mod effort_command_tests {
    use super::*;

    #[test]
    fn effort_command_reads_sets_and_resets() {
        let (method, args) = background_command("/effort").unwrap().unwrap();
        assert_eq!(method, "session.effort");
        assert_eq!(args, json!({}));
        for level in ["default", "low", "medium", "high", "max"] {
            let (method, args) = background_command(&format!("/effort {level}"))
                .unwrap()
                .unwrap();
            assert_eq!(method, "session.effort");
            assert_eq!(args["effort"], level);
        }
        assert!(background_command("/effort extreme").unwrap().is_err());
        assert!(background_command("/effort high now").unwrap().is_err());
    }

    #[test]
    fn usage_command_reads_the_ledger_for_the_default_or_given_days() {
        let (method, args) = background_command("/usage").unwrap().unwrap();
        assert_eq!(method, "account.usage");
        assert_eq!(args, json!({"days":7}));
        let (method, args) = background_command("/usage 30").unwrap().unwrap();
        assert_eq!(method, "account.usage");
        assert_eq!(args, json!({"days":30}));
        for invalid in ["/usage 0", "/usage 91", "/usage week", "/usage 7 days"] {
            assert!(background_command(invalid).unwrap().is_err(), "{invalid}");
        }
    }
}

const DIALOG_BODY_Y: f32 = 1.5;

fn prompt_column(page: Page) -> (f32, usize) {
    let inset = usize::from(page.width >= 3);
    (page.x + inset as f32, page.width - 2 * inset)
}

fn paint_panel(page: Page, rows: u16, theme: Theme) -> Vec<Draw> {
    let top = page.height;
    vec![
        Draw::Rect {
            bounds: [0.0, top, page.columns, f32::from(rows) - top],
            color: theme.paper,
        },
        Draw::Rect {
            bounds: [0.0, top, page.columns, 1.0 / f32::from(page.cell[1])],
            color: theme.rule,
        },
    ]
}

fn paint_search(page: Page, rows: u16, theme: Theme, search: &Search, loading: bool) -> Vec<Draw> {
    let mut draws = paint_panel(page, rows, theme);
    if rows >= 2 {
        let status = if loading {
            "Searching session history… · Esc Close".into()
        } else {
            format!("{} · ↑/↓ Previous/Next · Esc Close", search.status())
        };
        draws.push(paint::text(
            [page.x, page.height + 0.12],
            layout::elide(&status, page.width),
            theme.muted,
            false,
        ));
    }
    let prefix = if page.width >= 7 { "Find › " } else { "" };
    let prefix_width = prefix.width();
    let (field, [column, row]) = search.field.rows((page.width - prefix_width).max(1));
    let y = f32::from(rows) - 1.0;
    draws.push(paint::text(
        [page.x, y],
        format!("{prefix}{}", field[row]),
        theme.ink,
        false,
    ));
    draws.push(paint_caret(
        page,
        theme,
        page.x + (prefix_width + column) as f32,
        y,
    ));
    draws
}

fn paint_caret(page: Page, theme: Theme, x: f32, y: f32) -> Draw {
    const HALF_WIDTH: f32 = 0.07;
    Draw::Rect {
        bounds: [
            (x - HALF_WIDTH).clamp(0.0, page.columns - 2.0 * HALF_WIDTH),
            y + 0.1,
            2.0 * HALF_WIDTH,
            0.8,
        ],
        color: theme.accent,
    }
}

fn paint_dialog<'a>(
    page: Page,
    rows: u16,
    theme: Theme,
    title: &str,
    lines: impl Iterator<Item = &'a String>,
    footer: &str,
) -> Vec<Draw> {
    let mut draws = vec![
        Draw::Rect {
            bounds: [0.0, 0.0, page.columns, f32::from(rows)],
            color: theme.paper,
        },
        paint::text(
            [page.x, 0.2],
            layout::elide(title, page.width),
            theme.ink,
            false,
        ),
    ];
    for (index, line) in lines.take(usize::from(rows.saturating_sub(3))).enumerate() {
        draws.push(paint::text(
            [page.x, index as f32 + DIALOG_BODY_Y],
            layout::elide(line, page.width),
            theme.ink,
            false,
        ));
    }
    if rows > 1 {
        draws.push(paint::text(
            [page.x, f32::from(rows) - 1.0],
            layout::elide(footer, page.width),
            theme.muted,
            false,
        ));
    }
    draws
}

fn directory_name(cwd: &str) -> &str {
    Path::new(cwd)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cwd)
}

fn short_session_id(id: &str) -> String {
    id.strip_prefix("ses_")
        .unwrap_or(id)
        .chars()
        .take(8)
        .collect()
}

struct PickerRow {
    name: String,
    right: String,
    path: String,
    detail: String,
    compact: String,
}

fn paint_picker(
    page: Page,
    rows: u16,
    theme: Theme,
    title: &str,
    footer_text: &str,
    count: usize,
    selected: usize,
    row: impl Fn(usize) -> PickerRow,
) -> Vec<Draw> {
    let card = page.sheet_bounds(f32::from(rows));
    let [card_x, _, card_width, _] = card;
    let mut draws = vec![
        Draw::Rect {
            bounds: [0.0, 0.0, page.columns, f32::from(rows)],
            color: theme.background,
        },
        Draw::Rect {
            bounds: card,
            color: theme.paper,
        },
        paint::text(
            [page.x, 0.25],
            layout::elide(title, page.width),
            theme.ink,
            false,
        ),
    ];
    let spacious = rows >= 6;
    let top = if spacious { 2 } else { 1 };
    let row_height = if spacious { 2 } else { 1 };
    let footer = if spacious { 2 } else { 0 };
    let rule = 1.0 / f32::from(page.cell[1]);
    if spacious {
        draws.push(Draw::Rect {
            bounds: [page.x, 1.65, page.width as f32, rule],
            color: theme.rule,
        });
    }

    let visible = usize::from(rows.saturating_sub(top + footer) / row_height);
    let first = selected.saturating_sub(visible.saturating_sub(1));
    let right = page.x + page.width as f32;
    for index in (first..count).take(visible) {
        let item = row(index);
        let y = f32::from(top) + (index - first) as f32 * f32::from(row_height);
        let highlighted = index == selected;
        if highlighted {
            draws.extend([
                Draw::Rect {
                    bounds: [card_x, y, card_width, f32::from(row_height)],
                    color: theme.code_paper,
                },
                Draw::Rect {
                    bounds: [card_x, y, 0.16, f32::from(row_height)],
                    color: theme.accent,
                },
            ]);
        }
        let show_right = !item.right.is_empty() && page.width >= item.right.width() + 6;
        let name_width = if show_right {
            page.width - item.right.width() - 2
        } else {
            page.width
        };
        draws.push(paint::text(
            [page.x, y + 0.12],
            layout::elide(&item.name, name_width),
            if highlighted { theme.accent } else { theme.ink },
            false,
        ));
        if show_right {
            draws.push(paint::text(
                [right, y + 0.12],
                item.right,
                theme.muted,
                true,
            ));
        }
        if spacious {
            let details_width = item.detail.width();
            if item.detail.is_empty() {
                draws.push(paint::text(
                    [page.x, y + 1.1],
                    layout::elide(&item.path, page.width),
                    theme.muted,
                    false,
                ));
            } else if page.width >= details_width + 14 {
                draws.push(paint::text(
                    [page.x, y + 1.1],
                    path_tail(&item.path, page.width - details_width - 2),
                    theme.muted,
                    false,
                ));
                draws.push(paint::text(
                    [right, y + 1.1],
                    item.detail,
                    theme.muted,
                    true,
                ));
            } else {
                draws.push(paint::text(
                    [page.x, y + 1.1],
                    layout::elide(&item.compact, page.width),
                    theme.muted,
                    false,
                ));
            }
        }
    }
    if spacious {
        let y = f32::from(rows - 1);
        draws.push(Draw::Rect {
            bounds: [page.x, y - 0.25, page.width as f32, rule],
            color: theme.rule,
        });
        draws.push(paint::text(
            [page.x, y],
            layout::elide(footer_text, page.width),
            theme.muted,
            false,
        ));
    }
    draws
}

fn path_tail(path: &str, width: usize) -> String {
    let path = layout::clean(path);
    if path.width() <= width {
        return path;
    }
    let mut used = 1;
    let mut start = path.len();
    for (index, ch) in path.char_indices().rev() {
        used += ch.width().unwrap_or(0);
        if used > width {
            break;
        }
        start = index;
    }
    format!("…{}", &path[start..])
}
