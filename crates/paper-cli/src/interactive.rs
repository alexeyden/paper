use crate::{
    client::{Client, ConnectionError, RemoteError},
    commands,
    composer::Composer,
    history::{History, Position},
    images::{ImageBudget, Images},
    input::{Input, Key},
    live::{self, Command, Live, Message, PromptReceipt, Startup},
    login::{self, Login},
    search::Search,
    slash::{self, Palette, Screen},
    tasks::{self, Tasks},
    terminal::Terminal,
    toc::{Target as TocTarget, Toc},
    Selection,
};
use anyhow::{Context, Result};
mod draft;
mod links;
mod panel;
mod sessions;
use links::{LinkMenu, Operation, Target};
use paper_blocks::Transcript;
use paper_core::{
    config::{Paths, Theme as ThemeSetting, UiConfig},
    event::{Event, Record, Status},
    ids::{SessionId, TurnId},
    route::{ProviderId, Route},
    session::SessionMeta,
};
use paper_ui::{
    layout::{self, Geometry},
    paint::{self, Controls, Page},
    sheet::{Block, BlockId, Content, QuestionInput, QuestionWidget},
    theme::Theme,
    viewport::Viewport,
    wire::{command_batches, Caps, Draw, Packet, Rect},
};
use serde_json::{json, Value};
use sessions::SessionPicker;
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    path::Path,
    time::Duration,
};
use tokio::{
    signal::unix::{signal, SignalKind},
    task::JoinHandle,
    time::{interval, sleep_until, Instant, MissedTickBehavior},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const FRAME_TIME: Duration = Duration::from_millis(25);
const ESCAPE_TIME: Duration = Duration::from_millis(30);
const PROMPT_ACK_TIMEOUT: Duration = Duration::from_secs(3);
const DOUBLE_INTERRUPT: Duration = Duration::from_secs(1);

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
    let mut stored = None;
    let opened = tokio::select! {
        result = async {
            if show_picker {
                stored = Some(live::stored_sessions().await?);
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
            app.picker = stored.map(|sessions| SessionPicker::new(sessions, true));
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
    // A multiplexer can update the PTY without a SIGWINCH reaching this client.
    let mut size_check = interval(Duration::from_millis(250));
    size_check.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        if app.setup.is_none() {
            if let Err(e) = app.panel.attach(&paths.state, &app.transcript.session.0) {
                app.set_command_notice(Some(format!("Draft: {e}")));
            }
        }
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
        if let Some((op, target)) = app.link_job.take() {
            app.perform_link(op, target, &mut terminal).await?;
        }
        if terminal.pending_escape() || keys.waiting_escape() {
            escape.get_or_insert_with(|| Instant::now() + ESCAPE_TIME);
        } else {
            escape = None;
        }

        // Coalesce a single terminal read, but never make a key wait for the
        // streaming timer. A pending background frame still gets painted.
        if std::mem::take(&mut app.input_pending)
            || frame_due.is_some_and(|at| at <= Instant::now())
        {
            let prompt_only = !std::mem::take(&mut app.dirty);
            if !prompt_only {
                app.trim_history(dimensions[1]);
            }
            app.frame(
                &mut terminal,
                dimensions,
                reanchor,
                &paths.state,
                prompt_only,
            )?;
            reanchor = false;
            frame_due = None;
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
                app.dirty |= app.panel.poll();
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
                    app.refresh_account_status(live);
                    app.refresh_overview_schedules(live);
                    if let Some(id) = app.tasks.refresh_id() {
                        app.inspect_task(live, id);
                    }
                }
            }
            result = terminal.read(&mut bytes) => {
                result?;
                for jump in terminal.take_jumps() {
                    if jump.element == format!("{}sheet", terminal.prefix())
                        && jump.revision == app.jump_revision
                        && app.sheet_visible()
                    {
                        if let Some(index) = app.sheet_actions.iter().take(app.published_actions)
                            .position(|action| action.url == jump.url)
                        {
                            app.activate(index, Some((jump.context,jump.position)));
                        }
                    }
                }
            }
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
            _ = deadline(app.command_notice.as_ref().map(|(_, until)| *until)) => {
                app.command_notice = None;
                app.dirty = true;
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
                        app.stream_closed = false;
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
            _ = deadline(frame_due) => {}
            Some(result) = app.opening_links.join_next(), if !app.opening_links.is_empty() => {
                if let Err(error) = result.map_err(anyhow::Error::from).and_then(|result| result) {
                    app.set_command_notice(Some(error.to_string()));
                    app.dirty = true;
                }
            }
            (changed, error) = app.images.complete() => {
                app.dirty |= changed;
                if let Some(error) = error {
                    app.set_command_notice(Some(format!("Diagram failed · {error}")));
                }
            },
            _ = async {
                if let Some(toc) = &mut app.toc {
                    toc.complete().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => app.dirty |= app.toc_shown,
            (position, result) = app.history.complete() => {
                let advance = std::mem::take(&mut app.history.advance);
                match result {
                    Ok(Some((transcript, preferences, merged))) => {
                        app.history_advance = advance;
                        app.replace_history(Some(transcript), position, merged);
                        app.apply_preferences(&preferences);
                        match position {
                            Position::Contents(target) => { app.jump_to_response(target); }
                            Position::Later => {
                                if let Some(target) = app.fill_jump {
                                    app.jump_to_response(target);
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        app.fill_jump = None;
                        app.notice = Some(format!("Could not load session history. {error:#}"));
                    }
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
}

impl Reader {
    fn manual() -> Self {
        let blocks = vec![Block {
            id: BlockId {
                session: String::new(),
                sequence: 0,
            },
            revision: 0,
            content: Content::Markdown(include_str!("../../../docs/help.md").into()),
            image_artifacts: Vec::new(),
        }];
        let mut viewport = Viewport::default();
        viewport.scroll_to(0.0, &blocks);
        Self { blocks, viewport }
    }

    fn key(&mut self, key: Key) -> bool {
        if matches!(key, Key::Escape | Key::Ctrl('c')) {
            return true;
        }
        let amount = match key {
            Key::Up => -1.0,
            Key::Down => 1.0,
            Key::PageUp => -(self.viewport.page() - 1.0).max(1.0),
            Key::PageDown => (self.viewport.page() - 1.0).max(1.0),
            Key::Wheel(lines, _, _) => f64::from(lines),
            Key::Home => -self.viewport.total(),
            Key::End => self.viewport.total(),
            _ => return false,
        };
        self.viewport
            .scroll_to(self.viewport.scroll() + amount, &self.blocks);
        false
    }

    fn draw(&mut self, mut page: Page, rows: u16, theme: Theme, limit: usize) -> Vec<Draw> {
        page.height = f32::from(rows.saturating_sub(1));
        let geometry = Geometry {
            width: page.width,
            cell: page.cell,
        };
        let visible = self.viewport.measure(
            &self.blocks,
            f64::from(page.height),
            geometry,
            theme,
            [],
            |_| None,
        );
        let mut draws = paint::sheet(
            page,
            theme,
            &self.viewport,
            visible,
            Controls::ReadOnly,
            limit.saturating_sub(2),
            |_| None,
        )
        .commands;
        let bottom = f32::from(rows.saturating_sub(1));
        draws.push(Draw::Rect {
            bounds: [0.0, bottom, page.columns, 1.0],
            color: theme.paper,
        });
        draws.push(paint::text(
            [page.x, bottom],
            layout::elide("↑/↓ Scroll · PgUp/PgDn · Esc Close", page.width),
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
    ) -> bool {
        let mut first_updated = false;
        self.elements.resize_with(batches.len(), Element::default);
        // Equal-order elements are drawn by creation order.
        for (index, (element, commands)) in self.elements.iter_mut().zip(batches).enumerate() {
            let name = layer_name(name, index);
            let updated = element.update(packet, &name, size, order, commands, caps);
            if index == 0 {
                first_updated = updated;
            }
            if reanchor {
                // A height change can pull scrollback into the live screen.
                packet.anchor_to_viewport(&name);
            }
        }
        first_updated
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
    ) -> bool {
        if let Some(previous) = self.size {
            if size != previous {
                packet.resize(name, size);
            }
            if commands == self.commands {
                self.size = Some(size);
                return false;
            }
            packet.update(name, &commands, caps);
        } else {
            packet.create(name, size, order, &commands, caps);
        }
        self.size = Some(size);
        self.commands = commands;
        true
    }
}

enum InfoBody {
    Plain(Vec<String>),
    Markdown { source: String, scroll_limit: usize },
}

#[derive(PartialEq)]
enum Destination {
    Link(String),
    Picture(std::path::PathBuf),
}

#[derive(PartialEq)]
struct SheetAction {
    destination: Destination,
    url: String,
    regions: Vec<Rect>,
}

struct App {
    panel: panel::SidePanel,
    transcript: Transcript,
    tasks: Tasks,
    schedule_count: usize,
    active_agents: Vec<String>,
    overview_schedules: Vec<String>,
    overview_schedule_poll: Option<Instant>,
    history: History,
    composer: Composer,
    palette: Palette,
    prompt_top: usize,
    answer: Option<AnswerEditor>,
    info: Option<(String, InfoBody, usize)>,
    account_poll: Option<(Route, Instant)>,
    account_status: Option<(Route, String)>,
    reader: Option<Reader>,
    search: Option<Search>,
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
    scrollbar_left: Option<f32>,
    sheet_actions: Vec<SheetAction>,
    jump_revision: u32,
    published_actions: usize,
    visited_links: HashSet<String>,
    opening_links: tokio::task::JoinSet<Result<()>>,
    link_menu: Option<LinkMenu>,
    link_job: Option<(Operation, Target)>,
    turn: Turn,
    connecting: bool,
    connected: bool,
    stream_closed: bool,
    agents: Option<(Vec<Value>, usize)>,
    send_pending: bool,
    sending: Option<(String, SessionId)>,
    picker: Option<SessionPicker>,
    picker_confirmation: Option<SessionMeta>,
    picker_deletion: Option<PickerDeletion>,
    picker_notice: Option<String>,
    retry: Option<(SessionId, String)>,
    sheet_focus: bool,
    toc: Option<Toc>,
    toc_shown: bool,
    toc_focus: bool,
    history_advance: f64,
    fill_jump: Option<TocTarget>,
    dirty: bool,
    input_pending: bool,
    interrupt: Option<Instant>,
    notice: Option<String>,
    command_notice: Option<(String, Instant)>,
    models: Option<(Vec<paper_core::route::Selection>, usize)>,
    presets: Option<(Vec<paper_core::preset::Preset>, usize)>,
}

impl App {
    fn new(transcript: Transcript, config: UiConfig, caps: Caps) -> Self {
        Self {
            transcript,
            panel: panel::SidePanel::default(),
            tasks: Tasks::default(),
            schedule_count: 0,
            active_agents: Vec::new(),
            overview_schedules: Vec::new(),
            overview_schedule_poll: None,
            history: History::default(),
            composer: Composer::default(),
            palette: Palette::default(),
            prompt_top: 0,
            answer: None,
            info: None,
            account_poll: None,
            account_status: None,
            reader: None,
            search: None,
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
            scrollbar_left: None,
            sheet_actions: Vec::new(),
            jump_revision: 0,
            published_actions: 0,
            visited_links: HashSet::new(),
            opening_links: tokio::task::JoinSet::new(),
            link_menu: None,
            link_job: None,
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
            toc: None,
            toc_shown: false,
            toc_focus: false,
            history_advance: 0.0,
            fill_jump: None,
            dirty: true,
            input_pending: false,
            interrupt: None,
            notice: None,
            command_notice: None,
            models: None,
            presets: None,
        }
    }

    fn pane_status(&self) -> Option<(String, bool)> {
        if !self.connected {
            return None;
        }
        if self.transcript.question.is_some() {
            return Some(("Waiting for your answer".into(), true));
        }
        if !self.busy() {
            return None;
        }
        let text = if let Some(tool) = self.transcript.active_tool() {
            let label = tool.label();
            let detail = tool
                .path
                .as_deref()
                .map(|path| {
                    Path::new(path)
                        .strip_prefix(&self.transcript.cwd)
                        .ok()
                        .and_then(Path::to_str)
                        .filter(|path| !path.is_empty())
                        .unwrap_or(path)
                })
                .or(tool.preview.as_deref());
            detail.map_or_else(|| label.into(), |detail| format!("{label}: {detail}"))
        } else if matches!(
            self.turn,
            Turn::Active {
                cancelling: true,
                ..
            } | Turn::Pending { cancel: true, .. }
        ) {
            "Cancelling…".into()
        } else {
            self.transcript
                .live_activity()
                .unwrap_or("Thinking…")
                .into()
        };
        Some((text, false))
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

    fn refresh_account_status(&mut self, live: &Live) {
        let route = &self.transcript.route;
        if !self.connected
            || self.transcript.model.is_empty()
            || route.provider == ProviderId::Local
            || (route.provider == ProviderId::Openai && !route.is_plan())
        {
            return;
        }
        let now = Instant::now();
        if self
            .account_poll
            .as_ref()
            .is_some_and(|(previous, due)| previous == route && now < *due)
        {
            return;
        }
        let command = Command::Operation {
            method: "account.status",
            args: json!({"route": route}),
        };
        if live.send.try_send(command).is_ok() {
            self.account_poll = Some((route.clone(), now + Duration::from_secs(60)));
        }
    }

    fn set_command_notice(&mut self, message: Option<String>) {
        self.notice = None;
        self.command_notice = message.map(|text| (text, Instant::now() + Duration::from_secs(4)));
    }

    fn status_notice(&self) -> Option<&str> {
        self.notice
            .as_deref()
            .or_else(|| self.command_notice.as_ref().map(|(text, _)| text.as_str()))
    }

    fn refresh_overview_schedules(&mut self, live: &Live) {
        if !self.toc_shown || !self.connected || self.schedule_count == 0 {
            return;
        }
        let now = Instant::now();
        if self.overview_schedule_poll.is_some_and(|due| now < due) {
            return;
        }
        if live
            .send
            .try_send(Command::Operation {
                method: "overview.schedules",
                args: json!({}),
            })
            .is_ok()
        {
            self.overview_schedule_poll = Some(now + Duration::from_secs(5));
        }
    }

    fn disconnect(&mut self, message: impl Into<String>) {
        self.send_pending = false;
        self.connected = false;
        self.account_poll = None;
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
        let dirty = self.dirty;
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
            Message::Operation("account.status", result) => {
                if let Ok(value) = result {
                    if let Ok(route) = serde_json::from_value::<Route>(value["route"].clone()) {
                        if route == self.transcript.route {
                            self.account_status = Some((route, account_summary(&value)));
                        }
                    }
                }
            }
            Message::Suggestions(session, source, rows) => {
                self.dirty = dirty;
                if session == self.transcript.session {
                    self.palette.received(source, rows);
                    self.input_pending = true;
                }
            }
            Message::ActiveAgents(agents) => self.active_agents = agents,
            Message::Operation("overview.schedules", result) => {
                if let Ok(value) = result {
                    self.overview_schedules = value["schedules"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|item| {
                            let label = if item["cron"].is_string() {
                                "Cron"
                            } else {
                                "Scheduled"
                            };
                            let prompt = str_field(item, "prompt")
                                .lines()
                                .find(|line| !line.trim().is_empty())
                                .unwrap_or_default();
                            format!("{label} · {}", prompt.trim())
                        })
                        .collect();
                }
            }
            Message::Operation(method, result) => {
                if method == "agent.send" {
                    self.send_pending = false;
                }
                match result {
                    Ok(value) => {
                        self.set_command_notice(None);
                        if method != "session.answer" {
                            self.show_operation(method, value);
                            let message = self.notice.take();
                            self.set_command_notice(message);
                        }
                    }
                    Err(error) => {
                        if let Some(answer) = &mut self.answer {
                            answer.pending = false;
                        }
                        self.set_command_notice(Some(error.to_string()));
                    }
                }
            }
            Message::Open { result, created } => {
                self.connecting = false;
                match result {
                    Ok(opened) => {
                        self.agents = None;
                        self.send_pending = false;
                        self.sending = None;
                        if self.transcript.session != opened.transcript.session {
                            self.visited_links.clear();
                        }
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
                        self.palette.reset();
                        self.active_agents.clear();
                        self.overview_schedules.clear();
                        self.overview_schedule_poll = None;
                        self.command_notice = None;
                        self.toc = None;
                        self.toc_shown = false;
                        self.toc_focus = false;
                        self.history_advance = 0.0;
                        self.fill_jump = None;
                        self.preferences(&opened.preferences);
                        self.scrollbar_left = None;
                        self.sheet_actions.clear();
                        self.turn = Turn::Idle;
                        self.retry = None;
                        self.reset_images = true;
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
                    Ok(rows) => self.picker = Some(SessionPicker::new(rows, false)),
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
            Message::Reconnecting(error) => self.disconnect(error),
            Message::Reset(transcript) => {
                self.transcript = transcript;
                self.history.reset(None, self.transcript.before);
                self.viewport = Viewport::default();
                if let Some(search) = &mut self.search {
                    search.invalidate();
                }
                for index in 0..self.transcript.blocks().len() {
                    self.viewport.invalidate(index);
                }
                self.scrollbar_left = None;
                self.sheet_actions.clear();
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
                    Event::ScheduleCount { count } => {
                        self.schedule_count = count;
                        self.overview_schedule_poll = None;
                        if count == 0 {
                            self.overview_schedules.clear();
                        }
                    }
                    Event::SessionArchive { archived: true } => self.schedule_count = 0,
                    _ => {}
                }
                if matches!(record.event, Event::TurnCompleted(_) | Event::TurnFailed(_)) {
                    if let Some((_, due)) = &mut self.account_poll {
                        *due = (*due).min(Instant::now() + Duration::from_secs(2));
                    }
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
                    hits: Vec::new(),
                    reveal: true,
                    size: None,
                });
            }
            None => {
                if self.answer.take().is_some_and(|editor| editor.pending) {
                    self.last_history();
                }
            }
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
        if let Key::Click(col, row) = key {
            let (x, y) = (f32::from(col) + 0.5, f32::from(row) + 0.5);
            let Some(&(_, i)) = editor.hits.iter().find(|([left, top, w, h], _)| {
                x >= *left && x < left + w && y >= *top && y < top + h
            }) else {
                self.click(col, row);
                return;
            };
            editor.selected = i;
            if matches!(q.kind, MultiSelect) {
                editor.toggle();
                self.notice = None;
            }
            return;
        }
        editor.reveal = true;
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
                MultiSelect => {
                    self.notice = Some("Select at least one choice with Space".into());
                    return;
                }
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
                self.notice = None;
                editor.toggle();
                return;
            }
            _ => return,
        };
        self.notice = None;
        editor.answers.push(answer);
        editor.index += 1;
        editor.hits.clear();
        if editor.index < question.questions.len() {
            editor.selected = 0;
            editor.checked.clear();
            editor.text = Composer::default();
        } else {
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
        if method == "session.export" {
            self.notice = Some(format!("Exported to {}", str_field(&value, "path")));
            return;
        }
        if method == "session.import" {
            self.notice = Some(format!(
                "Imported · /resume {}",
                str_field(&value["metadata"], "name")
            ));
            return;
        }
        if method == "config.set" && value["key"] == "ui.theme" {
            self.reset_images = true;
            self.theme = match value["value"].as_str() {
                Some("dark") => Theme::DARK,
                Some("light") => Theme::LIGHT,
                _ => {
                    self.notice = Some("Unknown theme returned by Paper".into());
                    return;
                }
            };
            return;
        }
        if method == "session.preset" {
            if let Some(name) = value["name"].as_str() {
                self.notice = Some(if name == "off" {
                    "Preset off · default subagent routing restored".into()
                } else {
                    format!("Applied preset {name}")
                });
            } else if let Ok(presets) =
                serde_json::from_value::<Vec<paper_core::preset::Preset>>(value["presets"].clone())
            {
                if presets.is_empty() && self.transcript.preset.is_none() {
                    self.notice =
                        Some("No presets configured. Add [presets.NAME] to config.toml.".into());
                } else {
                    let selected = self
                        .transcript
                        .preset
                        .as_ref()
                        .and_then(|current| presets.iter().position(|p| p.name == current.name))
                        .unwrap_or(0);
                    self.presets = Some((presets, selected));
                }
            }
        } else if method == "model.list" {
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
                        // A resumed session may refer to an unavailable plan account.
                        // Highlight the live entry without changing accounts until Enter.
                        .or_else(|| {
                            models.iter().position(|model| {
                                current.route.is_plan()
                                    && current.route.account.as_deref().is_some_and(|id| {
                                        value["unavailable_account"].as_str() == Some(id)
                                    })
                                    && model.route.is_plan()
                                    && model.model == current.model
                            })
                        })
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
            self.info = Some(("Authentication".into(), InfoBody::Plain(lines), 0));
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
            self.info = Some(("Available skills".into(), InfoBody::Plain(lines), 0));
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
            self.info = Some(("Project memory".into(), InfoBody::Plain(lines), 0));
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
            self.info = Some(("Schedules".into(), InfoBody::Plain(rows), 0));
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
            self.info = Some(("Monitors".into(), InfoBody::Plain(rows), 0));
        } else if method == "account.usage" {
            let current = self.transcript.route.quota_account();
            self.info = Some((
                "Usage and limits".into(),
                InfoBody::Markdown {
                    source: commands::usage_lines(&value, Some(&current), true).join("\n"),
                    scroll_limit: 0,
                },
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
        if let Err(message) = slash::validate(&draft, Screen::Session) {
            self.set_command_notice(Some(message));
            return false;
        }
        if let Some(command @ ("/export" | "/import")) = draft.split_whitespace().next() {
            let arg = draft[command.len()..].trim();
            let export = command == "/export";
            let include = export && arg.split_whitespace().next() == Some("--include-draft");
            let file = if include {
                arg["--include-draft".len()..].trim()
            } else {
                arg
            };
            if file.is_empty() {
                self.set_command_notice(Some(format!("Use {command} FILE")));
                return false;
            }
            let cwd = Path::new(&self.transcript.cwd);
            let path = cwd.join(file);
            let (method, args) = if export {
                (
                    "session.export",
                    json!({"path":path,"include_draft":include}),
                )
            } else {
                ("session.import", json!({"path":path,"cwd":cwd}))
            };
            if self.dispatch(live, Command::Operation { method, args }) {
                self.composer.clear();
                self.set_command_notice(Some(
                    if export {
                        "Exporting session…"
                    } else {
                        "Importing session…"
                    }
                    .into(),
                ));
            }
            return false;
        }
        if let Some(command @ ("/draft" | "/notes")) = draft.split_whitespace().next() {
            let arg = draft[command.len()..].trim();
            let cwd = Path::new(&self.transcript.cwd);
            let result = if command == "/notes" {
                self.panel.notes_command(arg, cwd)
            } else {
                self.panel.draft_command(arg, cwd)
            };
            match result {
                Ok(msg) => {
                    if command == "/notes" && arg == "edit" {
                        self.link_job =
                            Some((Operation::EditNotes, Target::notes(&self.panel.draft.dir)));
                    }
                    self.composer.clear();
                    self.set_command_notice(Some(msg));
                }
                Err(e) => self.set_command_notice(Some(format!("{command} · {e:#}"))),
            }
            return false;
        }
        if self.local_command(&draft) {
            return false;
        }
        let mut words = draft.split_whitespace();
        if words.next() == Some("/theme") {
            let name = match (words.next(), words.next()) {
                (None, _) if self.theme == Theme::DARK => "light",
                (None, _) => "dark",
                (Some(name @ ("light" | "dark")), None) => name,
                _ => {
                    self.set_command_notice(Some("Use /theme [dark|light]".into()));
                    return false;
                }
            };
            if self.connected
                && !self.connecting
                && self.dispatch(
                    live,
                    Command::Operation {
                        method: "config.set",
                        args: json!({"key":"ui.theme","value":name}),
                    },
                )
            {
                self.composer.clear();
            }
            return false;
        }
        if self.connected && !self.connecting {
            if draft == "/model" {
                if self.dispatch(
                    live,
                    Command::Operation {
                        method: "model.list",
                        args: json!({"pinned_account":self.transcript.route.account}),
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
                    self.set_command_notice(Some("Add a message after the recipient".into()))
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
                    self.set_command_notice(Some(hint.into()));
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
            "/fork" if self.connected && !self.connecting && self.turn.ack_deadline().is_none() => {
                let name = (!argument.is_empty()).then(|| argument.to_owned());
                self.connecting = self.dispatch(live, Command::Fork(name));
            }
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
                if self.transcript.preset.is_some() {
                    selection.preset_from = Some(self.transcript.session.clone());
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
                    self.set_command_notice(Some(
                        "Enter /rename followed by a session name.".into(),
                    ));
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
            "/fork" | "/new" | "/resume" | "/rename" => {}
            _ if !self.connected
                || matches!(self.turn, Turn::Pending { .. })
                || self.connecting => {}
            _ if self.transcript.archived && !draft.is_empty() => {
                self.notice = Some("Use /resume to reopen this archived session".into());
            }
            _ if !draft.is_empty() => {
                let text = self.composer.draft.clone();
                let Some(prompt) = slash::prompt(&text) else {
                    self.set_command_notice(Some(
                        "Invalid command. Use /help for commands.".into(),
                    ));
                    return false;
                };
                let submission = self
                    .retry
                    .take()
                    .filter(|(_, previous)| previous == &text)
                    .map_or_else(SessionId::fresh, |(submission, _)| submission);
                if self.dispatch(
                    live,
                    Command::Prompt {
                        text: prompt,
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

    fn slash_screen(&self) -> Screen {
        match &self.setup {
            Some(startup) if startup.session().is_some() => Screen::Retry,
            Some(_) => Screen::Welcome,
            None => Screen::Session,
        }
    }

    fn slash_key(&mut self, key: &Key) -> bool {
        if self.sheet_focus
            || self.toc_focus
            || self.connecting
            || self.turn.ack_deadline().is_some()
        {
            return false;
        }
        self.palette.update(&self.composer, self.slash_screen());
        self.palette.key(key, &mut self.composer)
    }

    fn keys(
        &mut self,
        keys: impl IntoIterator<Item = Key>,
        live: Option<&Live>,
        terminal: &mut Terminal,
        admission: &mut Option<Admission>,
    ) -> Result<bool> {
        for key in keys {
            self.input_pending = true;
            let already_dirty = self.dirty;
            self.dirty = true;
            if let Some(mut menu) = self.link_menu.take() {
                match menu.key(key) {
                    links::Choice::Stay => self.link_menu = Some(menu),
                    links::Choice::Run(op) => self.link_job = Some((op, menu.target)),
                    links::Choice::Cancel => {}
                }
                continue;
            }
            if self.picker.is_some() && self.picker_delete_key(&key) {
                continue;
            }
            if let Some(reader) = &mut self.reader {
                if reader.key(key) {
                    self.reader = None;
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
            if let Some(picker) = &mut self.picker {
                match picker.key(key) {
                    sessions::Action::Stay => {}
                    sessions::Action::Close if live.is_none() => return Ok(true),
                    sessions::Action::Close => self.picker = None,
                    sessions::Action::Open(id) => {
                        self.picker = None;
                        if let Some(live) = live {
                            if let Some(id) = id {
                                self.connecting = self.dispatch(live, Command::Resume(id.0));
                            }
                        } else {
                            self.setup.as_mut().expect("startup picker").resume = id;
                            self.start_admission(admission);
                        }
                    }
                }
                continue;
            }
            let Some(live) = live else {
                if self.slash_key(&key) {
                    continue;
                }
                match key {
                    Key::Ctrl('c') if self.interrupt.is_some() => return Ok(true),
                    Key::Ctrl('c') => self.interrupt = Some(Instant::now() + DOUBLE_INTERRUPT),
                    Key::Enter if !self.connecting => {
                        let draft = self.composer.draft.trim().to_owned();
                        if let Err(message) = slash::validate(&draft, self.slash_screen()) {
                            self.notice = Some(message);
                            continue;
                        }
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
            if self.toc_shown {
                if matches!(key, Key::Escape | Key::Ctrl('t'))
                    || (self.toc_focus && key == Key::Ctrl('c'))
                {
                    self.toc_shown = false;
                    self.toc_focus = false;
                    continue;
                }
                let toc = self.toc.as_mut().expect("open contents panel");
                let handle = match key {
                    Key::Tab | Key::BackTab => {
                        self.toc_focus = !self.toc_focus;
                        self.sheet_focus = !self.toc_focus;
                        continue;
                    }
                    Key::Click(col, row) => {
                        self.toc_focus = toc.contains(col, row);
                        self.toc_focus
                    }
                    Key::Wheel(_, col, row) => toc.contains(col, row),
                    _ => self.toc_focus,
                };
                if handle {
                    if let Some(target) = toc.key(key) {
                        self.toc_focus = false;
                        self.sheet_focus = true;
                        self.select_contents(target);
                    }
                    continue;
                }
            }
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
            if let Some((presets, index)) = &mut self.presets {
                match key {
                    Key::Escape | Key::Ctrl('c') => self.presets = None,
                    Key::Up => *index = index.saturating_sub(1),
                    Key::Down => *index = (*index + 1).min(presets.len()),
                    Key::Enter => {
                        let name = presets
                            .get(*index)
                            .map_or("off", |p| p.name.as_str())
                            .to_owned();
                        self.presets = None;
                        self.dispatch(
                            live,
                            Command::Operation {
                                method: "session.preset",
                                args: json!({"name":name}),
                            },
                        );
                    }
                    _ => {}
                }
                continue;
            }
            if let Some((models, index)) = &mut self.models {
                if matches!(&key, Key::Text(s) if s.eq_ignore_ascii_case("p"))
                    || (matches!(key, Key::Enter) && *index == models.len())
                {
                    self.models = None;
                    self.dispatch(
                        live,
                        Command::Operation {
                            method: "session.preset",
                            args: json!({}),
                        },
                    );
                    continue;
                }
                match key {
                    Key::Escape | Key::Ctrl('c') => self.models = None,
                    Key::Up => *index = index.saturating_sub(1),
                    Key::Down => *index = (*index + 1).min(models.len()),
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
                        args: json!({"pinned_account":self.transcript.route.account}),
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
            if let Some((_, body, offset)) = &mut self.info {
                let limit = match body {
                    InfoBody::Plain(lines) => lines.len().saturating_sub(1),
                    InfoBody::Markdown { scroll_limit, .. } => *scroll_limit,
                };
                match key {
                    Key::Up => *offset = offset.saturating_sub(1),
                    Key::Down => *offset = (*offset + 1).min(limit),
                    Key::PageUp => *offset = offset.saturating_sub(10),
                    Key::PageDown => *offset = (*offset + 10).min(limit),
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
                    Key::Wheel(lines, _, _) => {
                        self.scroll(self.viewport.scroll() + f64::from(lines))
                    }
                    Key::PageUp | Key::PageDown => self.sheet_key(key),
                    _ => self.answer_key(key, live),
                }
                continue;
            }
            if let Some(left) = self.panel.active().left {
                match key {
                    Key::Click(col, row) | Key::Wheel(_, col, row)
                        if self.panel.active().outline.is_some()
                            && col >= left
                            && f64::from(row) < self.viewport.page() =>
                    {
                        self.panel.active_mut().key(key);
                        continue;
                    }
                    Key::Wheel(lines, col, row)
                        if col >= left && f64::from(row) < self.viewport.page() =>
                    {
                        let doc = self.panel.active_mut();
                        doc.scroll(doc.viewport.scroll() + f64::from(lines));
                        continue;
                    }
                    Key::Click(col, row)
                        if col >= left && f64::from(row) < self.viewport.page() =>
                    {
                        self.sheet_focus = false;
                        if row == 0
                            && self.panel.tabs()
                            && self.panel.active().search.is_none()
                            && col - left < 14
                        {
                            let result = if col - left < 7 {
                                self.panel.show_draft()
                            } else {
                                self.panel.select(true)
                            };
                            if let Err(e) = result {
                                self.set_command_notice(Some(e.to_string()));
                            }
                            self.panel.active_mut().focused = true;
                            continue;
                        }
                        self.panel.active_mut().focused = true;
                        if row == 0 {
                            self.panel.active_mut().toggle_outline();
                        } else if self
                            .panel
                            .active()
                            .bar
                            .is_some_and(|x| f32::from(col) + 0.5 >= x)
                        {
                            let doc = self.panel.active_mut();
                            let v = &doc.viewport;
                            doc.scroll(
                                f64::from(row.saturating_sub(1)) / v.page().max(1.)
                                    * (v.total() - v.page()),
                            );
                        } else if row > 0 {
                            self.click(col, row);
                            self.sheet_focus = false;
                        }
                        continue;
                    }
                    Key::Click(..) => self.panel.active_mut().blur(),
                    Key::BackTab | Key::Ctrl('g') => {
                        let focus = !self.panel.active().focused;
                        self.panel.active_mut().blur();
                        self.panel.active_mut().focused = focus;
                        self.sheet_focus = false;
                        continue;
                    }
                    Key::Tab if self.panel.active().focused => {
                        self.panel.active_mut().blur();
                        continue;
                    }
                    Key::Escape
                        if self.panel.active().focused
                            && self.panel.active().search.is_none()
                            && self.panel.active().outline.is_none() =>
                    {
                        self.panel.active_mut().blur();
                        continue;
                    }
                    Key::Wheel(..) => {}
                    Key::Ctrl('c')
                        if self.panel.active().search.is_none()
                            && self.panel.active().outline.is_none() => {}
                    _ if self.panel.active().focused => {
                        self.panel.active_mut().key(key);
                        continue;
                    }
                    _ => {}
                }
            }
            if self.slash_key(&key) {
                self.dirty = already_dirty;
                self.command_notice = None;
                continue;
            }
            match key {
                Key::Ctrl('t') => {
                    if self
                        .toc
                        .as_ref()
                        .is_none_or(|toc| !toc.covers(self.transcript.before))
                    {
                        self.toc = Some(Toc::new(self.history.contents(&self.transcript)));
                    }
                    if let Some(toc) = &mut self.toc {
                        toc.update(&self.transcript);
                    }
                    self.toc_shown = true;
                    self.overview_schedule_poll = None;
                    self.refresh_overview_schedules(live);
                    self.toc_focus = true;
                }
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
                Key::Tab | Key::BackTab => {
                    self.sheet_focus = !self.sheet_focus;
                }
                Key::Wheel(lines, _, _) => self.scroll(self.viewport.scroll() + f64::from(lines)),
                Key::Click(col, row) => self.click(col, row),
                key if self.sheet_focus => self.sheet_key(key),
                Key::Enter if self.submit(live) => return Ok(true),
                Key::Enter => {}
                key if !self.connecting && self.turn.ack_deadline().is_none() => {
                    if self.connected {
                        self.notice = None;
                        self.command_notice = None;
                    }
                    self.composer.edit(key);
                    // Preserve invalidations from other keys in this read or
                    // a pending event, but an edit alone only affects chrome.
                    self.dirty = already_dirty;
                }
                _ => {}
            }
        }
        if let Some(live) = live {
            if self.connected
                && self.sheet_visible()
                && !self.panel.active().focused
                && !self.sheet_focus
                && !self.connecting
                && self.search.is_none()
                && self.answer.is_none()
            {
                self.palette.update(&self.composer, Screen::Session);
                self.palette
                    .request(|source| live.send.try_send(Command::Suggest(source)).is_ok());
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
        self.fill_jump = None;
        let current = self.viewport.scroll();
        let page = self.viewport.page();
        let bottom = (self.viewport.total() - page).max(0.0);
        if offset < current {
            self.history.cancel_later();
            self.history_advance = 0.0;
            if offset <= page * 2.0 && self.history.displaying(&self.transcript).before != 0 {
                self.history.earlier(&self.transcript);
            }
        } else if offset > current && offset >= bottom - page * 2.0 {
            if let Some(window) = &self.history.window {
                let next_response = self
                    .toc
                    .as_ref()
                    .and_then(|toc| toc.next_response_after(window.sequence));
                if !self.history.loading() {
                    let anchor = window
                        .blocks()
                        .get(self.viewport.top())
                        .map(|block| block.id.sequence);
                    let latest = self.history.later(
                        &self.transcript,
                        page.ceil() as usize,
                        next_response,
                        anchor,
                        false,
                    );
                    if offset > bottom && latest {
                        self.replace_history(None, Position::Anchor, None);
                        self.history_advance = offset - bottom;
                        return;
                    }
                }
                self.history
                    .advance_when_loaded((offset - bottom).max(0.0), page);
            }
        }
        self.viewport
            .scroll_to(offset, self.history.displaying(&self.transcript).blocks());
    }

    fn jump_to_response(&mut self, target: TocTarget) -> bool {
        let window = self.history.displaying(&self.transcript);
        if target.heading.is_some() && window.sequence < target.through {
            return false;
        }
        if let Ok(index) = window
            .blocks()
            .binary_search_by_key(&target.sequence, |block| block.id.sequence)
        {
            self.viewport.jump_to(index, target.heading);
            true
        } else {
            false
        }
    }

    fn select_contents(&mut self, target: TocTarget) {
        self.history.cancel();
        self.fill_jump = Some(target);
        if self.jump_to_response(target) {
            return;
        }
        if self
            .transcript
            .blocks()
            .binary_search_by_key(&target.sequence, |block| block.id.sequence)
            .is_ok()
        {
            self.replace_history(None, Position::Contents(target), None);
            self.jump_to_response(target);
        } else {
            self.history.jump(&self.transcript, target);
        }
    }

    fn first_history(&mut self) {
        self.fill_jump = None;
        if self.history.displaying(&self.transcript).before == 0 {
            self.history.cancel();
            self.scroll(0.0);
        } else {
            self.history.first(&self.transcript);
        }
    }

    fn last_history(&mut self) {
        self.fill_jump = None;
        self.history.cancel();
        if self.history.window.is_some() {
            self.replace_history(None, Position::Last, None);
        } else {
            self.scroll(self.viewport.total());
        }
    }

    fn fill_after_jump(&mut self) {
        if self.fill_jump.is_none() || self.history.loading() {
            return;
        }
        let page = self.viewport.page();
        let Some(window) = self.history.window.as_ref().filter(|window| {
            window.sequence < self.transcript.sequence
                && page > 0.0
                && self.viewport.total() - self.viewport.scroll() < 2.0 * page
        }) else {
            self.fill_jump = None;
            return;
        };
        let anchor = window
            .blocks()
            .get(self.viewport.top())
            .map(|block| block.id.sequence);
        let next_response = self
            .toc
            .as_ref()
            .and_then(|toc| toc.next_response_after(window.sequence));
        self.history.later(
            &self.transcript,
            page.ceil() as usize,
            next_response,
            anchor,
            true,
        );
        self.dirty |= self.history.loading();
    }

    fn replace_history(
        &mut self,
        window: Option<Transcript>,
        position: Position,
        merged: Option<BlockId>,
    ) {
        self.history.window = window;
        self.rebase_window(position, merged.as_ref());
        if self.history.window.is_none() {
            let preferences = self.history.preferences.clone();
            self.apply_preferences(&preferences);
        }
    }

    fn rebase_window(&mut self, position: Position, merged: Option<&BlockId>) {
        let blocks = self.history.displaying(&self.transcript).blocks();
        self.viewport.replace_window(
            blocks,
            matches!(position, Position::Anchor | Position::Later),
            position == Position::Last,
            merged,
        );
        self.scrollbar_left = None;
        self.sheet_actions.clear();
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
                if follow {
                    Position::Last
                } else {
                    Position::Anchor
                },
                None,
            );
        }
    }

    fn click(&mut self, col: u16, row: u16) {
        let (x, y) = (f32::from(col) + 0.5, f32::from(row) + 0.5);
        if y >= self.viewport.page() as f32 {
            self.sheet_focus = false;
            return;
        }
        self.sheet_focus = true;
        if self.panel.active().left.is_none_or(|left| col < left)
            && self.scrollbar_left.is_some_and(|left| x >= left)
        {
            self.scroll(
                f64::from(y) / self.viewport.page()
                    * (self.viewport.total() - self.viewport.page()),
            );
        } else if let Some(action) = self.sheet_actions.iter().position(|action| {
            action
                .regions
                .iter()
                .any(|&[left, top, w, h]| x >= left && x < left + w && y >= top && y < top + h)
        }) {
            self.activate(action, None);
        }
    }

    fn sheet_visible(&self) -> bool {
        self.link_menu.is_none()
            && self.tasks.panel.is_none()
            && self.reader.is_none()
            && self.login.is_none()
            && self.setup.is_none()
            && self.models.is_none()
            && self.presets.is_none()
            && self.agents.is_none()
            && self.picker.is_none()
            && self.info.is_none()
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
                    self.picker_deletion = Some(tokio::spawn(async move {
                        let result = live::delete_session(&id).await;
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
        let picker = self.picker.as_ref().expect("session picker");
        self.picker_confirmation = picker.session(picker.selected).cloned();
        true
    }

    fn finish_picker_deletion(&mut self, id: SessionId, result: Result<Result<Vec<SessionMeta>>>) {
        self.picker_confirmation = None;
        let picker = self.picker.as_mut().expect("session picker");
        self.picker_notice = match result {
            Ok(Ok(rows)) => {
                picker.replace(rows);
                None
            }
            Ok(Err(error)) => {
                picker.remove(&id);
                Some(format!(
                    "Session deleted. Could not refresh the list. {error}"
                ))
            }
            Err(error) => Some(error.to_string()),
        };
        self.dirty = true;
    }

    fn sheet_key(&mut self, key: Key) {
        let scroll = self.viewport.scroll();
        let page = self.viewport.page().max(1.0);
        match key {
            Key::Up => self.scroll(scroll - 1.0),
            Key::Down => self.scroll(scroll + 1.0),
            Key::PageUp => self.scroll(scroll - page),
            Key::PageDown => self.scroll(scroll + page),
            Key::Ctrl('u') => self.scroll(scroll - page / 2.0),
            Key::Ctrl('d') => self.scroll(scroll + page / 2.0),
            Key::Home => self.first_history(),
            Key::End => self.last_history(),
            Key::Text(text) => {
                for ch in text.chars() {
                    let scroll = self.viewport.scroll();
                    match ch {
                        'j' => self.scroll(scroll + 1.0),
                        'k' => self.scroll(scroll - 1.0),
                        'g' => self.first_history(),
                        'G' => self.last_history(),
                        'w' => self.narrow = !self.narrow,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn frame(
        &mut self,
        terminal: &mut Terminal,
        [cols, rows]: [u16; 2],
        reanchor: bool,
        state: &Path,
        prompt_only: bool,
    ) -> Result<()> {
        self.sync_answer();
        let mut page = if self.narrow {
            Page::new(cols, 0.0, self.narrow_width, self.caps.cell)
        } else {
            Page::wide(cols, 0.0, self.caps.cell)
        };
        self.panel.active_mut().left = self
            .panel
            .active()
            .config
            .as_ref()
            .filter(|cfg| cfg.visible && !self.toc_shown && cols >= 48 && rows >= 6)
            .map(|cfg| {
                cols - ((u32::from(cols) * u32::from(cfg.percent) / 100) as u16)
                    .clamp(24, cols - 24)
            });
        if self.panel.active().left.is_none() {
            self.panel.active_mut().blur();
        }
        let sheet_cols = if self.toc_shown {
            cols - Toc::width(cols)
        } else {
            self.panel.active().left.unwrap_or(cols)
        };
        let mut sheet_page = if sheet_cols == cols {
            page
        } else if self.narrow {
            Page::new(sheet_cols, page.height, self.narrow_width, page.cell)
        } else {
            Page::wide(sheet_cols, page.height, page.cell)
        };
        let editor_width = if self.setup.is_some() {
            page.width - 2 * usize::from(page.width >= 3)
        } else {
            prompt_column(if self.panel.active().left.is_some() {
                page
            } else {
                sheet_page
            })
            .1
        };
        let (editor, caret) = self.composer.rows(editor_width);
        let editor_height = editor
            .len()
            .min(if self.setup.is_some() { 5 } else { 10 })
            .min(usize::from(rows.saturating_sub(1).max(1)));
        let chrome_rows = if self.answer.is_some() && self.search.is_none() {
            1
        } else if self.search.is_some() {
            2
        } else {
            editor_height as u16 + 1
        }
        .min(rows);
        let sheet_height = f32::from(rows - chrome_rows);
        page.height = if self.search.is_some() || self.answer.is_some() {
            sheet_height
        } else {
            snap_row(
                (sheet_height - PROMPT_PANEL_PADDING - PROMPT_GAP).max(0.0),
                page.cell[1],
            )
        };
        sheet_page.height = page.height;
        if prompt_only
            && !reanchor
            && !self.toc_shown
            && self.viewport.page() == f64::from(page.height)
        {
            let commands =
                self.chrome_commands(page, sheet_page, rows, editor_height, &editor, caret);
            let batches = command_batches(commands, self.caps, self.caps.elements - 1);
            // A change in the number of chrome layers changes the sheet's
            // command budget, even if the height stayed the same.
            if batches.len() == self.chrome.elements.len() {
                let mut packet = Packet::default();
                let name = format!("{}chrome", terminal.prefix());
                for (i, (element, commands)) in
                    self.chrome.elements.iter_mut().zip(batches).enumerate()
                {
                    packet.patch(
                        &layer_name(&name, i),
                        &element.commands,
                        &commands,
                        self.caps,
                    );
                    element.commands = commands;
                }
                terminal.send(packet)?;
                return Ok(());
            }
        }
        if let Some(editor) = &self.answer {
            if editor.reveal && self.history.window.is_some() {
                self.last_history();
            }
        }
        if let (Some(editor), Some(question)) = (&mut self.answer, &self.transcript.question) {
            editor.hits.clear();
            let index = editor.index.min(question.questions.len() - 1);
            let q = &question.questions[index];
            let width = sheet_page.width;
            let input = match q.kind {
                paper_core::question::AnswerKind::FreeText => {
                    let (rows, caret) = editor.text.rows(width - 2 * usize::from(width >= 3));
                    QuestionInput::Text { rows, caret }
                }
                _ => QuestionInput::Choices {
                    items: q.choices.clone(),
                    selected: editor.selected,
                    checked: matches!(q.kind, paper_core::question::AnswerKind::MultiSelect).then(
                        || {
                            (0..q.choices.len())
                                .map(|i| editor.checked.contains(&i))
                                .collect()
                        },
                    ),
                },
            };
            let widget = QuestionWidget {
                title: format!("Question {} of {}", index + 1, question.questions.len()),
                prompt: q.prompt.clone(),
                input,
            };
            let block = self.transcript.show_question(widget);
            if self.history.window.is_none()
                && (editor.reveal || editor.size != Some((width, rows)))
            {
                self.viewport.reveal_question(block);
                editor.reveal = false;
                editor.size = Some((width, rows));
            }
        }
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

        if std::mem::take(&mut self.reset_images) {
            self.images.reset();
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
            width: sheet_page.width,
            cell: page.cell,
        };
        let found = self.search.as_mut().and_then(|search| {
            changes.sort_unstable();
            changes.dedup();
            search.update(geometry, blocks, &changes, paged_search)
        });
        self.viewport.set_search(found, blocks);
        let mut visible = self.viewport.measure(
            blocks,
            f64::from(page.height),
            geometry,
            self.theme,
            changes,
            |path| self.images.size(path),
        );
        let advance = std::mem::take(&mut self.history_advance);
        let requested_scroll = self.viewport.scroll() + advance;
        if advance > 0.0 {
            self.viewport.scroll_to(requested_scroll, blocks);
            visible = self.viewport.measure(
                blocks,
                f64::from(page.height),
                geometry,
                self.theme,
                [],
                |path| self.images.size(path),
            );
        }
        if let Some((query, direction)) = self.search.as_mut().and_then(Search::take_seek) {
            self.history
                .search(&self.transcript, query, direction, geometry);
        }

        let mut chrome =
            self.chrome_commands(page, sheet_page, rows, editor_height, &editor, caret);
        if self.toc_shown {
            let toc = self.toc.as_mut().expect("open contents panel");
            toc.update(&self.transcript);
            let budget = self
                .caps
                .commands
                .saturating_mul(self.caps.elements - 1)
                .saturating_sub(chrome.len());
            let mut background: Vec<_> = self
                .tasks
                .items()
                .iter()
                .filter(|task| task.status == paper_core::monitor::MonitorStatus::Running)
                .map(|task| format!("{} · {}", task.name, tasks::label(task)))
                .collect();
            background.extend(
                self.active_agents
                    .iter()
                    .map(|label| format!("Agent · {label}")),
            );
            if self.schedule_count > 0 {
                background.extend(self.overview_schedules.iter().cloned());
            }
            chrome.extend(toc.draw(
                cols,
                Toc::width(cols),
                page.height,
                self.theme,
                budget,
                self.toc_focus,
                &background,
            ));
        }
        if let Some(menu) = &mut self.link_menu {
            menu.draw(&mut chrome, cols, rows, self.theme);
        }
        let chrome = command_batches(chrome, self.caps, self.caps.elements - 1);
        let sheet_limit = self.caps.elements - chrome.len();
        let prefix = terminal.prefix().to_owned();
        let mut drawn = HashSet::new();
        let mut budget = ImageBudget::new(self.caps.images);
        let mut uploads = Vec::new();
        let limit = self.caps.commands.saturating_mul(sheet_limit);
        let mut image_id = |path: &str| {
            let id = self.images.id(path, &prefix)?;
            if !drawn.contains(&id) && !budget.admit(path, || true) {
                return None;
            }
            if drawn.insert(id.clone()) {
                uploads.push(path.to_owned());
            }
            Some(id)
        };
        let mut painted = paint::sheet(
            sheet_page,
            self.theme,
            &self.viewport,
            visible,
            Controls::Links(&self.visited_links),
            if self.panel.active().left.is_some() {
                limit / 2
            } else {
                limit
            },
            &mut image_id,
        );
        let mut draft_targets = Vec::new();
        if let Some(left) = self.panel.active().left {
            let right = Page::wide(cols - left, page.height, page.cell);
            let notes = self.panel.showing_notes;
            let tabs = self.panel.tabs();
            let doc = self.panel.active_mut().paint(
                right,
                notes,
                tabs,
                self.theme,
                &self.images,
                &self.visited_links,
                limit.saturating_sub(painted.commands.len()),
                &mut image_id,
            );
            painted.commands.extend(doc.commands);
            painted.images.extend(doc.images);
            draft_targets = doc.targets;
        }
        self.scrollbar_left = painted.scrollbar_left;
        let mut seen = HashSet::new();
        let session_id = Path::new(&self.transcript.session.0);
        let session_dir = session_id
            .file_name()
            .filter(|name| *name == session_id.as_os_str())
            .map(|name| state.join("sessions").join(name));
        let mut actions: Vec<SheetAction> = Vec::new();
        if self.sheet_visible() {
            let blocks = self.history.displaying(&self.transcript).blocks();
            let mut links = HashMap::new();

            for (document, target) in painted
                .targets
                .into_iter()
                .map(|t| (false, t))
                .chain(draft_targets.into_iter().map(|t| (true, t)))
            {
                let (viewport, blocks, base) = if document {
                    let pane = self.panel.active();
                    (
                        &pane.viewport,
                        pane.blocks.as_slice(),
                        pane.config.as_ref().unwrap().path.parent().unwrap(),
                    )
                } else {
                    (&self.viewport, blocks, Path::new(&self.transcript.cwd))
                };
                let Some(layout) = viewport.layout(target.index) else {
                    continue;
                };
                let (destination, public) = match target.action {
                    layout::Action::Choice(index) => {
                        if let Some(editor) = &mut self.answer {
                            editor.hits.push((target.bounds, index));
                        }
                        continue;
                    }
                    layout::Action::Link(index) => {
                        // Each wrapped or styled fragment belongs to one Markdown link.
                        let action = *links
                            .entry((document, target.index, index))
                            .or_insert(actions.len());
                        if let Some(existing) = actions.get_mut(action) {
                            existing.regions.push(target.bounds);
                            continue;
                        }
                        let raw = &layout.links[index];
                        let jump = url::Url::parse(raw)
                            .ok()
                            .filter(|url| {
                                matches!(url.scheme(), "http" | "https")
                                    && url.has_host()
                                    && url.as_str().len() <= 8192
                                    && !raw.chars().any(char::is_control)
                            })
                            .map(String::from);
                        let raw = if document && jump.is_none() {
                            url::Url::from_directory_path(base)
                                .ok()
                                .and_then(|b| b.join(raw).ok())
                                .map(String::from)
                                .unwrap_or_else(|| raw.clone())
                        } else {
                            raw.clone()
                        };
                        (Destination::Link(raw), jump)
                    }
                    layout::Action::Image(index) => {
                        let (path, _) = &layout.image_sizes[index];
                        let resolved;
                        let path = if document && !path.contains([':', '\0']) {
                            resolved = base.join(path).to_string_lossy().into_owned();
                            &resolved
                        } else {
                            path
                        };
                        let Some(_) = self.images.id(path, &prefix) else {
                            continue;
                        };
                        let Some(path) = self.images.open_path(
                            path,
                            Path::new(&self.transcript.cwd),
                            session_dir.as_deref(),
                        ) else {
                            continue;
                        };
                        (Destination::Picture(path), None)
                    }
                    _ => continue,
                };
                // Keep Veter's key assignment stable across scrolling and reflow.
                let url = public.unwrap_or_else(|| {
                    let mut hash = DefaultHasher::new();
                    (&blocks[target.index].id, target.action).hash(&mut hash);
                    let kind = match destination {
                        Destination::Link(_) => "file",
                        Destination::Picture(_) => "image",
                    };
                    format!("paper://{kind}/{:016x}", hash.finish())
                });
                actions.push(SheetAction {
                    destination,
                    url,
                    regions: vec![target.bounds],
                });
            }
        }
        let mut budget = ImageBudget::new(self.caps.images);
        for path in painted.images {
            if seen.insert(path.clone()) {
                budget.admit(&path, || {
                    self.images.request(
                        &path,
                        Path::new(&self.transcript.cwd),
                        session_dir.as_deref(),
                        self.caps,
                        self.theme == Theme::DARK,
                    )
                });
            }
        }
        let sheet_name = format!("{prefix}sheet");
        let (before, after) = self.images.evictions(&drawn, self.caps.images);
        let mut detached = false;
        if !before.is_empty() {
            // At the terminal's hard limit we cannot upload replacements yet.
            // Remove all references first, even across multiple sheet batches.
            let mut pending = Packet::default();
            for (index, element) in self.sheet.elements.iter_mut().enumerate() {
                let old_len = element.commands.len();
                element
                    .commands
                    .retain(|draw| !matches!(draw, Draw::Image { id, .. } if before.contains(id)));
                if element.commands.len() != old_len {
                    pending.update(
                        &layer_name(&sheet_name, index),
                        &element.commands,
                        self.caps,
                    );
                    detached |= index == 0;
                }
            }
            for id in before {
                pending.drop_image(&id);
            }
            terminal.send(pending)?;
        }
        for path in uploads {
            if let Some(packet) = self.images.upload(&path, &prefix) {
                terminal.send(packet)?;
            }
        }

        self.images.prune();

        let sheet = command_batches(painted.commands, self.caps, sheet_limit);
        let chrome_name = format!("{prefix}chrome");
        let mut packet = Packet::default();
        self.sheet
            .discard_extra(&mut packet, &sheet_name, sheet.len());
        self.chrome
            .discard_extra(&mut packet, &chrome_name, chrome.len());
        // Veter clears an element's jump map on UpdateCommands. All sheet
        // batches share an origin and clip, so the first owns the entire map.
        // The draft shares the sheet layer. Overview lives in chrome.
        let clip_cols = if self.toc_shown { sheet_cols } else { cols };
        let updated = self.sheet.update(
            &mut packet,
            &sheet_name,
            [f32::from(clip_cols), page.height],
            0,
            sheet,
            self.caps,
            reanchor,
        );
        for id in after {
            packet.drop_image(&id);
        }
        let republish = if actions.is_empty() {
            self.published_actions != 0
        } else {
            detached || updated || actions != self.sheet_actions
        };
        self.sheet_actions = actions;
        if republish && self.caps.jump_regions > 0 {
            self.jump_revision = self.jump_revision.wrapping_add(1);
            let mut budget = self.caps.jump_regions;
            let targets: Vec<_> = self
                .sheet_actions
                .iter()
                .map_while(|action| {
                    let count = budget.min(action.regions.len());
                    budget -= count;
                    (count > 0).then_some((action.url.as_str(), &action.regions[..count]))
                })
                .collect();
            self.published_actions = targets.len();
            packet.set_jump_targets(&sheet_name, self.jump_revision, &targets);
        }
        self.chrome.update(
            &mut packet,
            &chrome_name,
            [f32::from(cols), f32::from(rows)],
            1,
            chrome,
            self.caps,
            reanchor,
        );
        let title = if self.transcript.model.is_empty() {
            "Paper"
        } else {
            &self.transcript.name
        };
        terminal.set_title(title)?;
        terminal.vstatus.update(self.pane_status());
        terminal.send(packet)?;
        self.fill_after_jump();
        if advance > 0.0
            && requested_scroll > self.viewport.scroll() + 0.01
            && self.history.window.is_some()
        {
            // A new window can still fit on screen without adding enough room to scroll.
            self.scroll(requested_scroll);
            self.dirty = self.history.loading() || self.history_advance > 0.0;
        }
        Ok(())
    }

    fn chrome_commands(
        &mut self,
        page: Page,
        sheet_page: Page,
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
                false,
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
        if let Some(reader) = &mut self.reader {
            return reader.draw(page, rows, self.theme, self.caps.commands);
        }
        if let Some(login) = &self.login {
            let (title, lines, footer) = login.dialog(page.width, rows);
            return paint_dialog(page, rows, self.theme, title, lines.iter(), footer);
        }
        if let Some(startup) = self.setup.as_ref().filter(|_| self.picker.is_none()) {
            // The first input frame can precede the admission result. Only
            // advertise commands once the welcome editor accepts them.
            if self.connecting {
                return paint_dialog(
                    page,
                    rows,
                    self.theme,
                    "Opening your session…",
                    std::iter::empty(),
                    "",
                );
            }
            let room = usize::from(rows.saturating_sub(3));
            let editor_height = editor_height.min(room);
            let first = caret[1].saturating_sub(editor_height.saturating_sub(1));
            let prompt = if page.width >= 3 { "› " } else { "" };
            let mut lines = layout::hard_wrap(
                self.notice
                    .as_deref()
                    .unwrap_or("Sign in to start a session."),
                page.width,
            );
            lines.truncate(room - editor_height);
            let prompt_row = lines.len();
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
            for (row, line) in editor.iter().skip(first).take(editor_height).enumerate() {
                paint_prompt_line(
                    &mut draws,
                    self.theme,
                    page.x,
                    DIALOG_BODY_Y + (prompt_row + row) as f32,
                    &format!("{prompt}{line}"),
                );
            }
            if editor_height > 0 {
                draws.push(paint_caret(
                    page,
                    self.theme,
                    page.x + prompt.chars().count() as f32 + caret[0] as f32,
                    DIALOG_BODY_Y + (prompt_row + caret[1] - first) as f32,
                ));
            }
            if !self.connecting {
                self.palette.update(&self.composer, self.slash_screen());
                self.palette.draw(
                    &mut draws,
                    self.theme,
                    page.x,
                    page.width,
                    f32::from(rows.saturating_sub(1)),
                );
            }
            return draws;
        }
        if let Some(search) = &self.search {
            return paint_search(page, rows, self.theme, search, self.history.loading());
        }
        if let Some((presets, index)) = &self.presets {
            return paint_picker(
                page,
                rows,
                self.theme,
                "Model presets",
                "↑/↓ Select   Enter Apply   Esc Close",
                presets.len() + 1,
                *index,
                false,
                |i| {
                    let Some(preset) = presets.get(i) else {
                        return PickerRow {
                            name: "Off · default subagent routing".into(),
                            right: String::new(),
                            path: "Keep the main model and effort. Restore global billing rules."
                                .into(),
                            detail: String::new(),
                            compact: String::new(),
                        };
                    };
                    let active = self
                        .transcript
                        .preset
                        .as_ref()
                        .is_some_and(|p| p.name == preset.name);
                    let label = if preset.plan_only() {
                        "ChatGPT only"
                    } else {
                        preset.main.selection.route.auth.label()
                    };
                    let summary = format!(
                        "Main {} · {}   Agents {} · {}",
                        preset.main.selection.slug(),
                        preset.main.effort.name(),
                        preset.subagents.selection.model,
                        preset.subagents.effort.name()
                    );
                    PickerRow {
                        name: format!("{}{}", if active { "✓ " } else { "" }, preset.name),
                        right: label.into(),
                        path: summary.clone(),
                        compact: summary,
                        detail: if preset.routes.is_empty() {
                            String::new()
                        } else {
                            format!("{} routes", preset.routes.len())
                        },
                    }
                },
            );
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
                "↑/↓ Select   Enter Apply   P Presets   Esc Close",
                models.len() + 1,
                *index,
                false,
                |i| {
                    if i == models.len() {
                        return PickerRow {
                            name: "Model presets…".into(),
                            right: "P".into(),
                            path: "Choose main and subagent models together".into(),
                            detail: String::new(),
                            compact: String::new(),
                        };
                    }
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
                false,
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
        if let Some(picker) = &mut self.picker {
            let startup = self.setup.is_some();
            picker.resize(page, rows);
            let mut draws = paint_picker(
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
                    .unwrap_or("↑/↓ Select  PgUp/PgDn  Enter Open  Del Delete  Esc Clear/close"),
                picker.count() - picker.first,
                picker.selected - picker.first,
                true,
                |i| {
                    let Some(meta) = picker.session(i + picker.first) else {
                        return PickerRow {
                            name: "New session".into(),
                            right: String::new(),
                            path: String::new(),
                            detail: String::new(),
                            compact: String::new(),
                        };
                    };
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
            picker.header(&mut draws, page, self.theme);
            return draws;
        }
        if let Some((title, body, offset)) = &mut self.info {
            let footer = "↑/↓ Scroll · Esc Close";
            return match body {
                InfoBody::Plain(lines) => paint_dialog(
                    page,
                    rows,
                    self.theme,
                    title,
                    lines.iter().skip(*offset),
                    footer,
                ),
                InfoBody::Markdown {
                    source,
                    scroll_limit,
                } => {
                    let block = Block {
                        id: BlockId {
                            session: String::new(),
                            sequence: 0,
                        },
                        revision: 0,
                        content: Content::Markdown(source.clone()),
                        image_artifacts: Vec::new(),
                    };
                    let geometry = Geometry {
                        width: page.width,
                        cell: page.cell,
                    };
                    let laid = layout::Layout::build(&block, true, geometry, self.theme, &|_| None);
                    let height = (f32::from(rows) - 1.0 - DIALOG_BODY_Y).max(0.0);
                    *scroll_limit =
                        (laid.height - layout::BLOCK_GAP - height).max(0.0).ceil() as usize;
                    *offset = (*offset).min(*scroll_limit);
                    let mut draws =
                        paint_dialog(page, rows, self.theme, title, std::iter::empty(), footer);
                    let top = *offset as f32;
                    let bottom = top + height;
                    for item in laid.visible(top, bottom) {
                        let (y, end) = item.vertical();
                        if y >= top && end <= bottom {
                            if let layout::Item::Draw(draw) = item {
                                draws.push(paint::translated(
                                    draw.clone(),
                                    page.x,
                                    DIALOG_BODY_Y - top,
                                ));
                            }
                        }
                    }
                    draws
                }
            };
        }
        if let (Some(editor), Some(question)) = (&self.answer, &self.transcript.question) {
            use paper_core::question::AnswerKind::*;
            let hint = if !self.connected {
                "Disconnected · Reconnecting…"
            } else if self.interrupt.is_some() {
                "Press Ctrl+C again to exit"
            } else if editor.pending {
                "Sending answer…"
            } else if let Some(notice) = self.status_notice() {
                notice
            } else if let Some(q) = question.questions.get(editor.index) {
                match q.kind {
                    FreeText => "Enter Confirm · Esc Cancel turn",
                    SingleChoice => "↑/↓ Choose · Enter Confirm · Esc Cancel turn",
                    MultiSelect => "↑/↓ Move · Space Toggle · Enter Confirm · Esc Cancel turn",
                }
            } else {
                "Enter Retry · Esc Cancel turn"
            };
            let mut draws = paint_panel(page, rows, self.theme);
            draws.push(paint::text(
                [page.x, page.height],
                layout::elide(hint, page.width),
                if self.notice.is_some() {
                    self.theme.warn
                } else {
                    self.theme.muted
                },
                false,
            ));
            return draws;
        }
        let unpadded_top = f32::from(rows.saturating_sub(editor_height as u16 + 1));
        let panel_y = snap_row((unpadded_top - PROMPT_PANEL_PADDING).max(0.0), page.cell[1]);
        let edit_y = (panel_y + PROMPT_PANEL_TOP_INSET).min(unpadded_top);
        let edit_height = editor_height as f32;
        let prompt_page = if self.panel.active().left.is_some() {
            page
        } else {
            sheet_page
        };
        let (edit_left, edit_width) = prompt_box(prompt_page);
        let edit_span = edit_width as f32;
        let edit_right = edit_left + edit_span;
        let [pixel_x, pixel_y] = page.cell.map(|pixels| 1.0 / f32::from(pixels));
        let border_x = pixel_x.min(0.2);
        let border_y = pixel_y.min(0.2);
        let [rx, ry] = layout::bubble_radius(page.cell);
        let rx = rx.min(edit_span / 2.0);
        let ry = ry.min(edit_height / 2.0);
        // Cover the antialiased edge of the clipped sheet layer before drawing its shadow.
        let mut shadow_page = sheet_page;
        if page.height > pixel_y {
            shadow_page.height -= pixel_y;
        }
        let gap = panel_y - shadow_page.height;
        let mut commands = vec![Draw::Rect {
            bounds: [0.0, shadow_page.height, page.columns, gap],
            color: self.theme.background,
        }];
        commands.extend(paint::sheet_bottom_shadow(shadow_page, self.theme, gap));
        if let Some(left) = self.panel.active().left {
            let right = Page::wide((page.columns as u16) - left, shadow_page.height, page.cell);
            commands.extend(
                paint::sheet_bottom_shadow(right, self.theme, gap)
                    .map(|d| paint::translated(d, left as f32, 0.)),
            );
        }
        commands.extend([
            Draw::Rect {
                bounds: [0.0, panel_y, page.columns, f32::from(rows) - panel_y],
                color: self.theme.paper,
            },
            Draw::Rect {
                bounds: [0.0, panel_y, page.columns, border_y],
                color: self.theme.rule,
            },
            Draw::Rounded {
                radius: [rx, ry],
                bounds: [edit_left, edit_y, edit_span, edit_height],
                color: self.theme.rule,
            },
            Draw::Rounded {
                radius: [rx - border_x, ry - border_y],
                bounds: [
                    edit_left + border_x,
                    edit_y + border_y,
                    edit_span - 2.0 * border_x,
                    edit_height - 2.0 * border_y,
                ],
                color: self.theme.paper,
            },
            Draw::Rect {
                bounds: [edit_left + rx, edit_y, edit_span - 2.0 * rx, border_y],
                color: self.theme.scrollbar,
            },
        ]);
        let (edit_x, edit_width) = prompt_column(prompt_page);
        let (status_x, status_width) = prompt_column(page);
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
        self.palette.update(&self.composer, Screen::Session);
        let hint = if self.sheet_focus || self.toc_focus || self.panel.active().focused {
            None
        } else {
            self.palette.hint()
        };
        let details = if self.history.loading() {
            Some("Loading session history…")
        } else {
            self.status_notice().or(self.composer.completion.as_deref())
        };
        let separator = if status.is_empty() { "" } else { " · " };
        let status = if self.interrupt.is_some() {
            format!("{status}{separator}Press Ctrl+C again to exit")
        } else if let Some(details) = details {
            format!("{status}{separator}{details}")
        } else if let Some(hint) = hint {
            format!("{status}{separator}{hint}")
        } else if !self.transcript.model.is_empty() {
            let mut line = format!(
                "{status}{separator}{} · effort {}",
                self.transcript.model,
                self.transcript.effort.name(),
            );
            if let Some(preset) = &self.transcript.preset {
                let changed = self.transcript.model != preset.main.selection.model
                    || self.transcript.route != preset.main.selection.route
                    || self.transcript.effort != preset.main.effort;
                line.push_str(&format!(
                    " · {}{}",
                    preset.name,
                    if changed { "*" } else { "" }
                ));
            }
            if let Some((route, summary)) = self
                .account_status
                .as_ref()
                .filter(|(route, _)| route == &self.transcript.route)
            {
                if !summary.is_empty() {
                    line.push_str(" · ");
                    line.push_str(summary);
                } else if route.is_plan() {
                    line.push_str(" · Limits unavailable");
                }
            }
            if let Some(usage) = self.transcript.usage.as_ref().filter(|usage| {
                usage.selection.as_ref().is_none_or(|selection| {
                    selection.model == self.transcript.model
                        && selection.route == self.transcript.route
                })
            }) {
                line.push_str(&format!(
                    " · {} tokens · {} context",
                    commands::compact(usage.total_tokens),
                    commands::compact(usage.prompt_tokens),
                ));
                if let Some(cost) = &usage.cost_estimate {
                    line.push_str(&format!(" · ≈${:.6}", cost.usd));
                }
            }
            line
        } else {
            status.to_owned()
        };
        if rows >= 2 {
            let counters = activity_counters(
                status_width,
                [
                    self.active_agents.len(),
                    self.tasks.active_monitors(),
                    self.schedule_count,
                ],
            );
            let status_width = if counters.is_empty() {
                status_width
            } else {
                let left = status_width - counters.len();
                commands.push(paint::text(
                    [status_x + status_width as f32, f32::from(rows - 1)],
                    counters,
                    self.theme.accent,
                    true,
                ));
                left.saturating_sub(2)
            };
            let status = if self.panel.draft.config.is_some()
                && (self.panel.showing_notes || self.panel.active().left.is_none())
            {
                format!("Draft hidden · {status}")
            } else {
                status
            };
            let status = if self.toc_shown {
                format!("{status} · Tab Switch pane · Esc Close overview")
            } else {
                status
            };
            commands.push(paint::text(
                [status_x, f32::from(rows - 1)],
                layout::elide(&status, status_width),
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
                paint_prompt_line(&mut commands, self.theme, edit_x, edit_y + row as f32, line);
            }
        }
        if !self.sheet_focus
            && !self.panel.active().focused
            && !self.toc_focus
            && self.turn.ack_deadline().is_none()
            && !self.connecting
        {
            self.palette
                .draw(&mut commands, self.theme, edit_left, edit_width, panel_y);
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
    hits: Vec<(Rect, usize)>,
    reveal: bool,
    size: Option<(usize, u16)>,
}

impl AnswerEditor {
    fn toggle(&mut self) {
        if !self.checked.insert(self.selected) {
            self.checked.remove(&self.selected);
        }
    }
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
        "/preset" | "/model-preset" if tail.is_empty()=>Ok(("session.preset",json!({}))),
        "/preset" | "/model-preset" => Ok(("session.preset",json!({"name":tail}))),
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
    fn activity_group_fits_without_crowding_status() {
        assert_eq!(
            activity_counters(100, [2, 1, 3]),
            "2 agents | 1 monitor | 3 crons"
        );
        assert_eq!(activity_counters(80, [0, 1, 0]), "1 monitor");
        assert_eq!(activity_counters(40, [2, 1, 3]), "2A 1M 3C");
        assert_eq!(activity_counters(12, [2, 1, 3]), "");
        assert_eq!(activity_counters(100, [0, 0, 0]), "");
    }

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
    fn account_summary_formats_remaining_quota_and_balance() {
        assert_eq!(
            super::account_summary(&json!({"windows": [
                {"label": "7d", "used_percent": 17},
                {"label": "5h", "used_percent": 42, "resets_at": 1},
                {"label": "300m", "used_percent": 42},
                {"label": "month", "used_percent": 1}
            ]})),
            "5h 58% left / 7d 83% left",
        );
        assert_eq!(
            super::account_summary(&json!({"balances": [
                {"currency": "USD", "total_balance": "12.34"},
                {"currency": "CNY", "total_balance": "5.00"}
            ]})),
            "$12.34 left / ¥5.00 left",
        );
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

fn account_summary(value: &Value) -> String {
    let now = chrono::Utc::now().timestamp();
    let mut parts = Vec::new();
    for (label, aliases) in [("5h", ["5h", "300m"]), ("7d", ["7d", "168h"])] {
        if let Some(used) = value["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|window| {
                let name = window["label"].as_str()?;
                if !aliases.contains(&name)
                    || window["resets_at"]
                        .as_i64()
                        .is_some_and(|reset| reset <= now)
                {
                    return None;
                }
                window["used_percent"].as_f64()
            })
        {
            parts.push(format!(
                "{label} {:.0}% left",
                (100.0 - used).clamp(0.0, 100.0)
            ));
        }
    }
    for (currency, symbol) in [("USD", "$"), ("CNY", "¥")] {
        if let Some(balance) =
            value["balances"]
                .as_array()
                .into_iter()
                .flatten()
                .find_map(|balance| {
                    if balance["currency"].as_str()? != currency {
                        return None;
                    }
                    balance["total_balance"]
                        .as_str()?
                        .parse::<f64>()
                        .ok()
                        .filter(|amount| amount.is_finite())
                })
        {
            parts.push(format!("{symbol}{balance:.2} left"));
        }
    }
    parts.join(" / ")
}

fn snap_row(row: f32, cell_height: u16) -> f32 {
    let pixels = f32::from(cell_height);
    (row * pixels).round() / pixels
}

const PROMPT_GAP: f32 = 0.5;
const PROMPT_PANEL_PADDING: f32 = 0.45;
const PROMPT_PANEL_TOP_INSET: f32 = 0.2;
const DIALOG_BODY_Y: f32 = 1.5;

async fn send_file(path: &Path) -> Result<()> {
    anyhow::ensure!(
        tokio::fs::metadata(path).await?.is_file(),
        "Expected a regular file"
    );
    let status = tokio::process::Command::new("vsend")
        .args(["--no-progress", "--timeout-ms", "3000", "--"])
        .arg(path)
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .context("Could not run vsend on the SSH server")?;
    anyhow::ensure!(status.success(), "vsend failed ({status})");
    Ok(())
}

fn link_destination(destination: &str, cwd: &Path) -> Result<std::ffi::OsString> {
    use url::{ParseError, Url};

    anyhow::ensure!(
        !destination.is_empty() && !destination.chars().any(char::is_control),
        "Invalid link destination"
    );
    let url = match Url::parse(destination) {
        Ok(url) => url,
        Err(ParseError::RelativeUrlWithoutBase) => Url::from_directory_path(cwd)
            .map_err(|_| anyhow::anyhow!("Invalid session working directory"))?
            .join(destination)?,
        Err(error) => return Err(error.into()),
    };
    match url.scheme() {
        "http" | "https" => Ok(url.as_str().into()),
        "file" => {
            let path = url
                .to_file_path()
                .map_err(|_| anyhow::anyhow!("Invalid local file link"))?;
            anyhow::ensure!(
                !path.as_os_str().as_encoded_bytes().contains(&0),
                "Invalid local file link"
            );
            Ok(path.into_os_string())
        }
        scheme => anyhow::bail!("Unsupported link scheme {scheme}"),
    }
}

fn prompt_box(page: Page) -> (f32, usize) {
    let columns = (page.columns as usize).max(1);
    let margin = usize::from(columns >= 3);
    (margin as f32, columns - 2 * margin)
}

// Counter text is ASCII so its byte length is also its width in cells.
fn activity_counters(width: usize, counts: [usize; 3]) -> String {
    if counts == [0; 3] {
        return String::new();
    }
    let full = counts
        .into_iter()
        .zip(["agent", "monitor", "cron"])
        .filter(|(count, _)| *count > 0)
        .map(|(count, label)| format!("{count} {label}{}", if count == 1 { "" } else { "s" }))
        .collect::<Vec<_>>()
        .join(" | ");
    if width >= full.len() + 26 {
        return full;
    }
    let compact = counts
        .into_iter()
        .zip(["A", "M", "C"])
        .filter(|(count, _)| *count > 0)
        .map(|(count, label)| format!("{count}{label}"))
        .collect::<Vec<_>>()
        .join(" ");
    if width >= compact.len() + 8 {
        compact
    } else {
        String::new()
    }
}

fn prompt_column(page: Page) -> (f32, usize) {
    let (left, width) = prompt_box(page);
    let inset = usize::from(width >= 3);
    (left + inset as f32, width - 2 * inset)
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

// Veter advances glyphs by fractional font metrics, while the caret uses
// terminal cells. Re-anchor only at whitespace so each word stays in one run.
fn paint_prompt_line(draws: &mut Vec<Draw>, theme: Theme, x: f32, y: f32, line: &str) {
    let mut start = 0;
    let mut column = 0;
    let mut width = 0;
    let mut after_space = false;
    for (offset, ch) in line.char_indices() {
        let cells = ch.width().unwrap_or(0);
        if after_space && !ch.is_whitespace() && cells > 0 {
            draws.push(paint::text(
                [x + column as f32, y],
                line[start..offset].into(),
                theme.ink,
                false,
            ));
            column += width;
            width = 0;
            start = offset;
        }
        width += cells;
        after_space = ch.is_whitespace();
    }
    draws.push(paint::text(
        [x + column as f32, y],
        line[start..].into(),
        theme.ink,
        false,
    ));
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

// Shared by rendering, mouse hit testing and page navigation.
fn picker_geometry(rows: u16, search: bool) -> (u16, u16, usize) {
    let spacious = rows >= 6;
    let top = if spacious { 2 } else { 1 } + u16::from(search && rows >= 3);
    let height = if spacious { 2 } else { 1 };
    let footer = if spacious { 2 - u16::from(search) } else { 0 };
    (
        top,
        height,
        usize::from(rows.saturating_sub(top + footer) / height),
    )
}

fn paint_picker(
    page: Page,
    rows: u16,
    theme: Theme,
    title: &str,
    footer_text: &str,
    count: usize,
    selected: usize,
    search: bool,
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
            [page.x, if search { 0. } else { 0.25 }],
            layout::elide(title, page.width),
            theme.ink,
            false,
        ),
    ];
    let (top, row_height, visible) = picker_geometry(rows, search);
    let spacious = row_height == 2;
    let rule = 1.0 / f32::from(page.cell[1]);
    if spacious {
        draws.push(Draw::Rect {
            bounds: [page.x, f32::from(top) - 0.35, page.width as f32, rule],
            color: theme.rule,
        });
    }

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
