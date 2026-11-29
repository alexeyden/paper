use crate::{
    client::rpc_failure,
    commands,
    composer::Composer,
    images::{Images, VIEW_LIMIT},
    input::{Input, Key},
    live::{self, Command, Live, Message},
    terminal::Terminal,
    Selection,
};
use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine};
use paper_blocks::Transcript;
use paper_core::{
    config::{Paths, Theme as ThemeSetting, UiConfig},
    event::{Event, Record, Status},
    ids::{SessionId, TurnId},
    session::SessionMeta,
};
use paper_ui::{
    layout::{self, Action, Geometry},
    paint::{self, Page, Target},
    theme::Theme,
    viewport::Viewport,
    wire::{Caps, Draw, Packet},
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};
use tokio::{
    signal::unix::{signal, SignalKind},
    time::{interval, sleep_until, Instant, MissedTickBehavior},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const FRAME_TIME: Duration = Duration::from_millis(25);
const ESCAPE_TIME: Duration = Duration::from_millis(30);
const PROMPT_ACK_TIMEOUT: Duration = Duration::from_secs(3);
const DOUBLE_INTERRUPT: Duration = Duration::from_secs(1);

pub async fn run(name: Option<String>, selection: Selection) -> Result<u8> {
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
    let config = UiConfig::load(&Paths::resolve()?.config)?;
    let (client, opened) = tokio::select! {
        result = live::open(name.as_deref(), false, &selection) => result?,
        _ = terminate.recv() => return Ok(143),
        _ = hangup.recv() => return Ok(129),
        _ = interrupt.recv() => return Ok(130),
        _ = quit.recv() => return Ok(131),
    };
    let mut live = Live::new(
        client,
        opened.transcript.session.clone(),
        opened.transcript.sequence,
        opened.cursor_token,
    );
    let mut app = App::new(opened.transcript, config, caps);
    app.preferences(&opened.preferences);
    let mut keys = Input::default();
    let mut escape = None;
    let mut frame_due = Some(Instant::now());
    let mut dimensions = terminal.dimensions()?;
    let mut reanchor = false;
    // A multiplexer can update the PTY without a SIGWINCH reaching this client.
    let mut size_check = interval(Duration::from_millis(250));
    size_check.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        if !bytes.is_empty() {
            if app.keys(keys.feed(&bytes, false), &live, &mut terminal)? {
                return Ok(0);
            }
            bytes.clear();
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
            _ = interrupt.recv() => if app.keys([Key::Ctrl('c')], &live, &mut terminal)? { return Ok(0); },
            signalled = async {
                tokio::select! {
                    _ = resize.recv() => true,
                    _ = size_check.tick() => false,
                }
            } => {
                let size = terminal.dimensions()?;
                if signalled || size != dimensions {
                    dimensions = size;
                    reanchor = true;
                    app.dirty = true;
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
                if app.keys(keys.feed(&bytes, true), &live, &mut terminal)? { return Ok(0); }
                bytes.clear();
            }
            _ = deadline(app.interrupt) => {
                app.interrupt = None;
                app.dirty = true;
            }
            message = live.receive.recv(), if !app.stream_closed => {
                if let Some(message) = message {
                    app.message(message, &live);
                    // Apply a burst completely before the next dirty frame.
                    for _ in 0..255 {
                        let Ok(message) = live.receive.try_recv() else { break };
                        app.message(message, &live);
                    }
                } else {
                    app.stream_closed = true;
                    app.disconnect("Daemon disconnected");
                }
            }
            _ = deadline(frame_due) => {
                app.frame(&mut terminal, dimensions, reanchor)?;
                reanchor = false;
                app.dirty = false;
                frame_due = None;
            }
            changed = app.images.complete() => app.dirty |= changed,
        }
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
    composer: Composer,
    viewport: Viewport,
    caps: Caps,
    theme: Theme,
    width: u16,
    sheet: Element,
    chrome: Element,
    images: Images,
    reset_images: bool,
    targets: Vec<Target>,
    turn: Turn,
    connecting: bool,
    connected: bool,
    stream_closed: bool,
    picker: Option<(Vec<SessionMeta>, usize)>,
    retry: Option<(SessionId, String)>,
    sheet_focus: bool,
    selected: Option<usize>,
    dirty: bool,
    interrupt: Option<Instant>,
    notice: Option<String>,
}

impl App {
    fn new(transcript: Transcript, config: UiConfig, caps: Caps) -> Self {
        Self {
            transcript,
            composer: Composer::default(),
            viewport: Viewport::default(),
            caps,
            theme: match config.theme {
                ThemeSetting::Light => Theme::LIGHT,
                ThemeSetting::Dark => Theme::DARK,
            },
            width: config.content_width,
            sheet: Element::default(),
            chrome: Element::default(),
            images: Images::default(),
            reset_images: false,
            targets: Vec::new(),
            turn: Turn::Idle,
            connecting: false,
            connected: true,
            stream_closed: false,
            picker: None,
            retry: None,
            sheet_focus: false,
            selected: None,
            dirty: true,
            interrupt: None,
            notice: None,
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
        self.connected = false;
        self.notice = Some(message.into());
        if let Turn::Pending { deadline, .. } = &mut self.turn {
            *deadline = None;
        }
        self.connecting = false;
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
                    Ok(Some(id)) => {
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
                    Ok(None) => {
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
            Message::PreferenceError(error) => self.notice = Some(error.to_string()),
            Message::Open { result, created } => {
                self.connecting = false;
                match result {
                    Ok(opened) => {
                        self.transcript = opened.transcript;
                        self.composer = Composer::default();
                        self.viewport = Viewport::default();
                        self.preferences(&opened.preferences);
                        self.targets.clear();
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
                match result {
                    Ok(rows) if rows.is_empty() => self.notice = Some("No stored sessions".into()),
                    Ok(rows) => self.picker = Some((rows, 0)),
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
            Message::Reconnecting(error) => self.disconnect(error),
            Message::Reset(transcript) => {
                self.transcript = transcript;
                for index in 0..self.transcript.blocks().len() {
                    self.viewport.invalidate(index);
                }
                self.targets.clear();
            }
            Message::Reconnected(baseline) => {
                self.connected = true;
                self.transcript.status = baseline.status;
                self.transcript.active = baseline.active_turn_id;
                self.preferences(&baseline.preferences);
                if matches!(self.turn, Turn::Active { .. }) && self.transcript.active.is_none() {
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
        for (index, block) in self.transcript.blocks().iter().enumerate() {
            if let Some(collapsed) = preferences.get(&block.id.sequence.to_string()) {
                self.viewport
                    .set_open(index, self.transcript.blocks(), !collapsed);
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
            Some("session.error") if params["session_id"] == self.transcript.session.0 => {
                rpc_failure(&params["error"])
            }
            Some("connection.error") => rpc_failure(params),
            _ => Ok(()),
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
        match self.composer.draft.trim() {
            "/quit" => return true,
            "/new" if self.connected && !self.connecting && self.turn.ack_deadline().is_none() => {
                self.connecting = self.dispatch(live, Command::New);
            }
            "/resume"
                if self.connected && !self.connecting && self.turn.ack_deadline().is_none() =>
            {
                self.connecting = self.dispatch(live, Command::List);
            }
            draft
                if draft.starts_with("/resume ")
                    && self.connected
                    && !self.connecting
                    && self.turn.ack_deadline().is_none() =>
            {
                let name = draft["/resume ".len()..].trim().to_owned();
                self.connecting = self.dispatch(live, Command::Resume(name));
            }
            "/new" | "/resume" => {}
            _ if !self.connected || self.busy() || self.connecting => {}
            draft if self.transcript.archived && !draft.is_empty() => {
                self.notice = Some("Use /resume to reopen this archived session".into());
            }
            draft if !draft.is_empty() => {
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

    fn keys(
        &mut self,
        keys: impl IntoIterator<Item = Key>,
        live: &Live,
        terminal: &mut Terminal,
    ) -> Result<bool> {
        for key in keys {
            self.dirty = true;
            if let Some((sessions, selected)) = &mut self.picker {
                match key {
                    Key::Up => *selected = selected.saturating_sub(1),
                    Key::Down => *selected = (*selected + 1).min(sessions.len() - 1),
                    Key::Escape | Key::Ctrl('c') => self.picker = None,
                    Key::Enter => {
                        let id = sessions[*selected].id.0.clone();
                        self.picker = None;
                        self.connecting = self.dispatch(live, Command::Resume(id));
                    }
                    _ => {}
                }
                continue;
            }
            match key {
                Key::Ctrl('c') => {
                    if self.interrupt.is_some_and(|until| Instant::now() <= until) {
                        return Ok(true);
                    }
                    self.interrupt = Some(Instant::now() + DOUBLE_INTERRUPT);
                }
                Key::Escape => self.cancel(live),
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

    fn scroll(&mut self, offset: f64) {
        self.viewport.scroll_to(offset, self.transcript.blocks());
        self.selected = self.sheet_focus.then(|| self.viewport.top());
    }

    fn click(&mut self, col: u16, row: u16, terminal: &mut Terminal, live: &Live) -> Result<()> {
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
            } else if self.sheet.size.is_some_and(|size| x >= size[0] - 1.0) {
                self.scroll(
                    f64::from(y) / self.viewport.page()
                        * (self.viewport.total() - self.viewport.page()),
                );
            } else {
                self.selected = self.viewport.block_at_row(f64::from(y));
            }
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
            Key::Home => self.scroll(0.0),
            Key::End => self.scroll(self.viewport.total()),
            Key::Up | Key::Down => {
                let index = self.selected.unwrap_or_else(|| self.viewport.top());
                let limit = self.transcript.blocks().len().saturating_sub(1);
                let index = if key == Key::Up {
                    index.saturating_sub(1)
                } else {
                    (index + 1).min(limit)
                };
                let y = self.viewport.y(index);
                if !(0.0..page as f32).contains(&y) {
                    self.scroll(scroll + f64::from(y));
                }
                self.selected = Some(index);
            }
            Key::Text(text) => {
                for ch in text.chars() {
                    let scroll = self.viewport.scroll();
                    match ch {
                        'j' => self.scroll(scroll + 1.0),
                        'k' => self.scroll(scroll - 1.0),
                        'g' => self.scroll(0.0),
                        'G' => self.scroll(self.viewport.total()),
                        'c' => {
                            if let Some(index) = self.selected {
                                self.action(index, Action::Copy, terminal, live)?;
                            }
                        }
                        'C' => {
                            if let Some(index) = self.selected {
                                self.action(index, Action::CopyCode(0), terminal, live)?;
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
        let value = match action {
            Action::Toggle => {
                if self.viewport.toggle(index, self.transcript.blocks()) && self.connected {
                    let block = &self.transcript.blocks()[index];
                    let command = Command::Preference {
                        block: block.id.sequence.to_string(),
                        collapsed: !self.viewport.open(block),
                    };
                    self.dispatch(live, command);
                }
                return Ok(());
            }
            Action::Copy => self
                .transcript
                .blocks()
                .get(index)
                .map(|block| block.content.text()),
            Action::CopyCode(code) => self
                .viewport
                .layout(index)
                .and_then(|layout| layout.code.get(code))
                .map(String::as_str),
        };
        if let Some(value) = value {
            let message = format!("\x1b]52;c;{}\x1b\\", STANDARD.encode(value));
            terminal.write(message.as_bytes())?;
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
    ) -> Result<()> {
        let mut page = Page::new(cols, 0.0, self.width, self.caps.cell);
        let editor_width = page.width.saturating_sub(2).max(1);
        let (editor, caret) = self.composer.rows(editor_width);
        let editor_height = editor
            .len()
            .min(5)
            .min(usize::from(rows.saturating_sub(3).max(1)));
        let chrome_rows = (editor_height as u16 + 2).min(rows);
        page.height = f32::from(rows - chrome_rows);

        let mut pending = Packet::default();
        if std::mem::take(&mut self.reset_images) {
            self.images.reset(&mut pending);
        }
        let changes: Vec<_> = self.transcript.changes().collect();
        let visible = self.viewport.measure(
            self.transcript.blocks(),
            f64::from(page.height),
            Geometry {
                width: page.width,
                cell: page.cell,
            },
            self.theme,
            changes,
            |path| self.images.size(path),
        );
        let prefix = terminal.prefix().to_owned();
        let mut drawn = HashSet::new();
        let mut uploads = Vec::new();
        let painted = paint::sheet(
            page,
            self.theme,
            &self.viewport,
            visible,
            self.selected,
            self.caps.commands,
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
        let mut seen = HashSet::new();
        let mut candidates = 0;
        let limit = self.caps.images.min(VIEW_LIMIT);
        for path in painted.images {
            if candidates >= limit {
                break;
            }
            if seen.insert(path.clone())
                && self
                    .images
                    .request(&path, Path::new(&self.transcript.cwd), self.caps)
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

        let chrome = self.chrome_commands(page, rows, editor_height, &editor, caret);
        let mut packet = Packet::default();
        self.sheet.update(
            &mut packet,
            &format!("{prefix}sheet"),
            [f32::from(cols), page.height],
            0,
            painted.commands,
            self.caps,
        );
        self.chrome.update(
            &mut packet,
            &format!("{prefix}chrome"),
            [f32::from(cols), f32::from(rows)],
            1,
            chrome,
            self.caps,
        );
        if reanchor {
            // A height change can pull scrollback into the live screen. VGE
            // resolves a viewport origin to an absolute line when it is set.
            packet.anchor_to_viewport(&format!("{prefix}sheet"));
            packet.anchor_to_viewport(&format!("{prefix}chrome"));
        }
        terminal.send(packet)?;
        Ok(())
    }

    fn chrome_commands(
        &self,
        page: Page,
        rows: u16,
        editor_height: usize,
        editor: &[String],
        caret: [usize; 2],
    ) -> Vec<Draw> {
        if let Some((sessions, selected)) = &self.picker {
            return paint_picker(page, rows, self.theme, sessions, *selected);
        }
        let top = page.height;
        let rule = 1.0 / f32::from(page.cell[1]);
        let mut commands = vec![
            Draw::Rect {
                bounds: [0.0, top, page.columns, f32::from(rows) - top],
                color: self.theme.paper,
            },
            Draw::Rect {
                bounds: [0.0, top, page.columns, rule],
                color: self.theme.rule,
            },
        ];
        let status = if !self.connected {
            if matches!(self.turn, Turn::Pending { .. }) {
                "Prompt acceptance unknown · Reconnecting…"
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
                _ if self.busy() => "Working…",
                _ if self.transcript.archived => "Archived",
                _ if self.transcript.status == Status::Error => "Session error",
                _ => "Ready",
            }
        };
        let details = self.notice.as_ref().or(self.composer.completion.as_ref());
        let status = if self.interrupt.is_some() {
            format!("{status} · Press Ctrl+C again to exit")
        } else if let Some(details) = details {
            format!("{status} · {details}")
        } else if let Some(usage) = &self.transcript.usage {
            format!(
                "{status} · {} · {} tokens",
                self.transcript.model, usage.total_tokens
            )
        } else if !self.transcript.model.is_empty() {
            format!("{status} · {}", self.transcript.model)
        } else {
            status.into()
        };
        if rows >= 2 {
            commands.push(paint::text(
                [page.x, top + 0.12],
                layout::elide(&status, page.width),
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
        let first = caret[1]
            .saturating_sub(editor_height - 1)
            .min(editor.len().saturating_sub(editor_height));
        let edit_x = page.x + f32::from(page.width >= 3);
        let edit_y = (top + 1.0).min(f32::from(rows) - 1.0);
        if self.composer.draft.is_empty() {
            commands.push(paint::text(
                [edit_x, edit_y],
                layout::elide("Write a prompt", page.width.saturating_sub(2).max(1)),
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
            let x = (edit_x + caret[0] as f32).min(page.columns - 0.15);
            let y = edit_y + (caret[1] - first) as f32;
            commands.push(Draw::Rect {
                bounds: [x, y + 0.11, (2.0 / f32::from(page.cell[0])).min(0.8), 0.8],
                color: self.theme.accent,
            });
        }
        let help = if self.sheet_focus {
            "Sheet · ↑/↓ Select · Enter Expand · c Copy · Tab Prompt"
        } else if self.busy() {
            "Prompt · Esc Cancel · Tab Sheet · /quit"
        } else {
            "Prompt · Ctrl+J Newline · Tab Sheet / @file · /resume · /new · /quit"
        };
        if f32::from(rows) - top >= 3.0 {
            commands.push(paint::text(
                [page.x, f32::from(rows) - 1.0],
                layout::elide(help, page.width),
                self.theme.muted,
                false,
            ));
        }
        commands
    }
}

fn paint_picker(
    page: Page,
    rows: u16,
    theme: Theme,
    sessions: &[SessionMeta],
    selected: usize,
) -> Vec<Draw> {
    let margin = page.x.min(1.0);
    let card_x = page.x - margin;
    let card_width = page.width as f32 + 2.0 * margin;
    let mut draws = vec![
        Draw::Rect {
            bounds: [0.0, 0.0, page.columns, f32::from(rows)],
            color: theme.background,
        },
        Draw::Rect {
            bounds: [card_x, 0.0, card_width, f32::from(rows)],
            color: theme.paper,
        },
        paint::text(
            [page.x, 0.25],
            layout::elide("Resume session", page.width),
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
    for (index, meta) in sessions.iter().enumerate().skip(first).take(visible) {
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
        let name = if meta.name == meta.id.0 {
            let directory = Path::new(&meta.cwd)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&meta.cwd);
            let short: String = meta
                .id
                .0
                .strip_prefix("ses_")
                .unwrap_or(&meta.id.0)
                .chars()
                .take(8)
                .collect();
            format!("{directory} · {short}")
        } else {
            meta.name.clone()
        };
        let date = meta.updated_at.format("%Y-%m-%d %H:%M").to_string();
        let show_date = page.width >= 40;
        let name_width = if show_date {
            page.width - date.len() - 2
        } else {
            page.width
        };
        draws.push(paint::text(
            [page.x, y + 0.12],
            layout::elide(&name, name_width),
            if highlighted { theme.accent } else { theme.ink },
            false,
        ));
        if show_date {
            draws.push(paint::text([right, y + 0.12], date, theme.muted, true));
        }
        if spacious {
            let status = commands::status(meta);
            let model = meta.model.strip_prefix("deepseek/").unwrap_or(&meta.model);
            let details = format!("{model} · {status}");
            let details_width = details.width();
            if page.width >= details_width + 14 {
                draws.push(paint::text(
                    [page.x, y + 1.1],
                    path_tail(&meta.cwd, page.width - details_width - 2),
                    theme.muted,
                    false,
                ));
                draws.push(paint::text([right, y + 1.1], details, theme.muted, true));
            } else {
                draws.push(paint::text(
                    [page.x, y + 1.1],
                    layout::elide(&format!("{status} · {model}"), page.width),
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
            layout::elide("↑/↓ Select   Enter Open   Esc Close", page.width),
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
