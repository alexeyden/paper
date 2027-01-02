//! Prompt-local slash command completion. Submission is guarded independently
//! so pasted commands and commands submitted with the menu closed are safe.
use crate::{composer::Composer, input::Key};
use paper_ui::{layout, paint, theme::Theme, wire::Draw};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Session,
    Welcome,
    Retry,
}

// Required arguments start with a placeholder, optional ones with '['.
const COMMANDS: &[(&str, &str, &str)] = &[
    ("/agents", "[NAME]", "Find or message an agent"),
    ("/auth", "[ACTION]", "Manage ChatGPT sign-in"),
    ("/cron", "[ACTION]", "Manage scheduled actions"),
    (
        "/draft",
        "[PATH|width N|close]",
        "Open or toggle a Markdown draft",
    ),
    ("/effort", "[LEVEL]", "Show or change reasoning effort"),
    ("/export", "[--include-draft] FILE", "Export this session"),
    ("/forget", "ID", "Delete a project note"),
    ("/fork", "[NAME]", "Continue in a copy of this session"),
    ("/goal", "[ACTION]", "Manage the session goal"),
    ("/help", "", "Open the manual"),
    ("/import", "FILE", "Restore a session in this workspace"),
    ("/login", "", "Sign in to a provider"),
    ("/memory", "", "List project notes"),
    ("/model", "[MODEL]", "Choose a model and billing"),
    ("/monitor", "[ACTION]", "Manage background monitors"),
    ("/new", "[NAME]", "Start a new session"),
    (
        "/notes",
        "[edit|export PATH]",
        "Toggle, edit or export session notes",
    ),
    ("/preset", "[NAME]", "Choose main and subagent models"),
    ("/quit", "", "Exit Paper"),
    ("/remember", "TEXT", "Save a project note"),
    ("/rename", "NAME", "Rename this session"),
    ("/resume", "[SESSION]", "Reopen a saved session"),
    ("/retry", "", "Retry opening the session"),
    ("/skill", "NAME [TASK]", "Invoke a skill in a prompt"),
    ("/skills", "", "List installed skills"),
    ("/tasks", "", "Inspect background tasks"),
    ("/theme", "[THEME]", "Change the color scheme"),
    ("/usage", "[DAYS]", "Show token usage and cost"),
];

fn available(screen: Screen, name: &str) -> bool {
    match screen {
        Screen::Session => name != "/retry",
        Screen::Welcome => matches!(name, "/login" | "/model" | "/help" | "/quit" | "/retry"),
        Screen::Retry => matches!(name, "/retry" | "/help" | "/quit"),
    }
}

fn canonical(name: &str) -> &str {
    if name == "/model-preset" {
        "/preset"
    } else {
        name
    }
}

fn parts(text: &str) -> Option<(&str, Option<&str>)> {
    let text = text.trim_start();
    let rest = text.strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).map_or(text.len(), |i| i + 1);
    let name = &text[..end];
    if name[1..].contains('/') {
        return None;
    } // absolute paths and // literals
    Some((name, (end < text.len()).then(|| text[end..].trim_start())))
}

pub fn validate(text: &str, screen: Screen) -> Result<(), String> {
    let Some((name, tail)) = parts(text.trim()) else {
        return Ok(());
    };
    let Some(&(_, args, _)) = COMMANDS
        .iter()
        .find(|&&(n, _, _)| n == canonical(name) && available(screen, n))
    else {
        return Err(format!(
            "Unknown command {}. Use /help or // to send literal text.",
            layout::elide(name, 32)
        ));
    };
    if (args.is_empty() && tail.is_some())
        || (required(args) && tail.is_none())
        || (screen != Screen::Session && tail.is_some())
    {
        return Err(format!(
            "Use {name} {}",
            if screen == Screen::Session { args } else { "" }
        )
        .trim_end()
        .to_owned());
    }
    Ok(())
}

// Fail closed even if a registered command has no handler in the current state.
// /skill is intentionally interpreted by the daemon as a model prompt.
pub fn prompt(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    if let Some(literal) = trimmed.strip_prefix("//") {
        Some(format!("{}/{literal}", &text[..text.len() - trimmed.len()]))
    } else if parts(trimmed).is_none() || trimmed.starts_with("/skill ") {
        Some(text.to_owned())
    } else {
        None
    }
}

fn required(args: &str) -> bool {
    !args.is_empty() && !args.starts_with('[')
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum Source {
    Presets,
    Skills,
    Sessions,
}

#[derive(Default)]
pub struct Palette {
    cache: HashMap<Source, (Instant, Vec<(String, String)>)>,
    pending: Vec<Source>,
    query: String,
    screen: Option<Screen>,
    items: Vec<Item>,
    selected: usize,
    hidden: bool,
}

struct Item {
    value: String,
    hint: String,
    description: String,
    rank: u8,
    matched: Vec<usize>,
}

// Prefixes first, then substrings, ordered abbreviations and single typos.
// Positions are character indices, never byte offsets into user data.
fn score(value: &str, query: &str) -> Option<(u8, Vec<usize>)> {
    if query.is_empty() {
        return Some((1, vec![]));
    }
    let lower = value.to_ascii_lowercase();
    if let Some(start) = lower.find(query) {
        let rank = if value == query {
            0
        } else if start == 0 {
            1
        } else {
            2
        };
        let at = lower[..start].chars().count();
        return Some((rank, (at..at + query.chars().count()).collect()));
    }
    let mut chars = lower.chars().enumerate();
    if let Some(indices) = query
        .chars()
        .map(|q| chars.find(|(_, c)| *c == q).map(|(i, _)| i))
        .collect::<Option<Vec<_>>>()
    {
        return Some((3, indices));
    }
    if !query.is_ascii()
        || !lower.is_ascii()
        || query.len() < 3
        || lower.len().abs_diff(query.len()) > 1
    {
        return None;
    }
    let (a, b) = (lower.as_bytes(), query.as_bytes());
    let i = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (x, y) = (&a[i..], &b[i..]);
    let typo = match x.len().cmp(&y.len()) {
        std::cmp::Ordering::Less => x == &y[1..],
        std::cmp::Ordering::Greater => &x[1..] == y,
        std::cmp::Ordering::Equal => {
            x[1..] == y[1..] || (x.len() >= 2 && x[0] == y[1] && x[1] == y[0] && x[2..] == y[2..])
        }
    };
    typo.then(|| (4, (0..a.len()).filter(|&j| j != i).collect()))
}

fn arguments(command: &str) -> &'static [(&'static str, &'static str, &'static str)] {
    match command {
        "/effort" => &[
            ("low", "", "Less reasoning"),
            ("medium", "", "Balanced reasoning"),
            ("high", "", "More reasoning"),
            ("max", "", "Maximum reasoning"),
            ("default", "", "Provider default"),
        ],
        "/theme" => &[("dark", "", "Dark theme"), ("light", "", "Light theme")],
        "/auth" => &[
            ("status", "", "Check credentials"),
            ("login", "[ACCOUNT]", "Sign in"),
            ("logout", "[ACCOUNT]", "Sign out"),
            ("cancel", "", "Cancel sign-in"),
        ],
        "/cron" => &[
            ("list", "", "List schedules"),
            (
                "add",
                "MIN HOUR DOM MONTH DOW | PROMPT",
                "Recurring schedule",
            ),
            ("once", "RFC3339 PROMPT", "One-time schedule"),
            ("delete", "ID", "Delete a schedule"),
        ],
        "/monitor" => &[
            ("list", "", "List monitors"),
            ("start", "NAME | COMMAND", "Run a command"),
            ("watch", "NAME | COMMAND", "Watch for signals"),
            ("ws", "NAME | URL", "Watch a WebSocket"),
            ("cancel", "ID", "Stop a monitor"),
        ],
        "/goal" => &[
            ("get", "", "Show goal"),
            ("set", "[--budget=N] TEXT", "Set goal"),
            ("complete", "", "Mark goal complete"),
            ("clear", "", "Remove goal"),
        ],
        "/preset" => &[("off", "", "Restore global subagent routes")],
        "/model" => &[("task", "CLASS", "Select by task class")],
        "/model task" => &[
            ("bulk", "", "Routine work"),
            ("low_cost", "", "Low cost"),
            ("reasoning", "", "Reasoning"),
            ("planning_review", "", "Planning and review"),
            ("long_context", "", "Long context"),
        ],
        _ => &[],
    }
}

impl Palette {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn received(&mut self, source: Source, result: Option<Vec<(String, String)>>) {
        self.pending.retain(|s| *s != source);
        self.cache.insert(
            source,
            (
                Instant::now() + Duration::from_secs(if result.is_some() { 30 } else { 3 }),
                result.unwrap_or_default(),
            ),
        );
        // Refilter only if still editing this argument. Keep a dismissed menu closed.
        if !self.hidden && self.source() == Some(source) {
            self.query.clear();
        }
    }

    fn source(&self) -> Option<Source> {
        let (name, tail) = parts(&self.query)?;
        let tail = tail?;
        match canonical(name) {
            "/preset" => Some(Source::Presets),
            "/skill" if !tail.contains(char::is_whitespace) => Some(Source::Skills),
            "/resume" => Some(Source::Sessions),
            _ => None,
        }
    }

    pub fn request(&mut self, send: impl FnOnce(Source) -> bool) {
        if self.hidden {
            return;
        }
        if let Some(source) = self.source() {
            if !self.pending.contains(&source)
                && self
                    .cache
                    .get(&source)
                    .is_none_or(|(due, _)| Instant::now() >= *due)
                && send(source)
            {
                self.pending.push(source);
            }
        }
    }

    pub fn update(&mut self, composer: &Composer, screen: Screen) {
        let draft = &composer.draft;
        if draft.len() > 512
            || !composer.at_end()
            || !draft.trim_start().starts_with('/')
            || draft.contains('\n')
        {
            self.items.clear();
            self.query.clear();
            return;
        }
        if *draft == self.query && self.screen == Some(screen) {
            return;
        }
        self.screen = Some(screen);
        self.query.clone_from(draft);
        self.selected = 0;
        self.hidden = false;
        self.items.clear();
        let Some((name, tail)) = parts(draft) else {
            return;
        };
        let (command, query) = match tail {
            None => ("", name),
            Some(_) if screen != Screen::Session => return,
            Some(t) if name == "/model" && t.starts_with("task ") => {
                ("/model task", t[5..].trim_start())
            }
            Some(t) => (canonical(name), t),
        };
        let source = self.source();
        let query = query.to_ascii_lowercase();
        let mut add = |value: &str, hint: &str, description: &str| {
            if let Some((rank, matched)) = score(value, &query) {
                self.items.push(Item {
                    value: value.into(),
                    hint: hint.into(),
                    description: description.into(),
                    rank,
                    matched,
                });
            }
        };
        if command.is_empty() {
            for &(value, hint, desc) in COMMANDS {
                if available(screen, value) {
                    add(
                        value,
                        if screen == Screen::Session { hint } else { "" },
                        desc,
                    );
                }
            }
            if screen == Screen::Session && query.starts_with("/model-") {
                add("/model-preset", "[NAME]", "Alias for /preset");
            }
        } else {
            for &(value, hint, desc) in arguments(command) {
                add(value, hint, desc);
            }
            if let Some((_, rows)) = source.and_then(|s| self.cache.get(&s)) {
                for (value, desc) in rows {
                    if !value.is_empty() && !value.chars().any(char::is_control) {
                        add(value, "", desc);
                    }
                }
            }
        }
        self.items.sort_by_key(|i| i.rank);
    }

    pub fn hint(&self) -> Option<String> {
        if self.hidden {
            return None;
        }
        if !self.items.is_empty() {
            return Some(format!(
                "{}/{} · ↑↓ Select · Tab Complete · Esc Close",
                self.selected + 1,
                self.items.len()
            ));
        }
        let (name, tail) = parts(&self.query)?;
        let tail = tail?;
        let (action, _) = tail.split_once(char::is_whitespace).unwrap_or((tail, ""));
        if let Some((_, hint, _)) = arguments(canonical(name))
            .iter()
            .find(|(value, hint, _)| *value == action && !hint.is_empty())
        {
            return Some(format!("{name} {action} {hint}"));
        }
        let (_, hint, _) = COMMANDS
            .iter()
            .find(|(value, hint, _)| *value == canonical(name) && !hint.is_empty())?;
        Some(format!("{name} {hint}"))
    }

    pub fn key(&mut self, key: &Key, composer: &mut Composer) -> bool {
        if self.hidden {
            return false;
        }
        if self.items.is_empty() {
            if *key == Key::Escape && self.source().is_some_and(|s| self.pending.contains(&s)) {
                self.hidden = true;
                return true;
            }
            return false;
        }
        match key {
            Key::Escape => self.hidden = true,
            Key::Up => self.selected = (self.selected + self.items.len() - 1) % self.items.len(),
            Key::Down => self.selected = (self.selected + 1) % self.items.len(),
            Key::Tab | Key::Enter => {
                let item = &self.items[self.selected];
                let Some((name, tail)) = parts(&self.query) else {
                    return false;
                };
                let (prefix, typed) = match tail {
                    None => ("", name),
                    Some(t) if name == "/model" && t.starts_with("task ") => {
                        ("/model task ", t[5..].trim_start())
                    }
                    Some(t) => (&self.query[..self.query.len() - t.len()], t),
                };
                let needs = required(&item.hint) || item.value == "set" && name == "/goal";
                // Completing /mo with Tab adds a space. Enter still opens the
                // model picker unless the user selects or types an argument.
                let complete = (!needs && typed == item.value)
                    || (typed.is_empty()
                        && prefix.trim() == name
                        && validate(name, Screen::Session).is_ok());
                if *key == Key::Enter && self.selected == 0 && complete {
                    return false;
                }
                let space =
                    needs || (*key == Key::Tab && !item.hint.is_empty()) || name == "/skill";
                composer.clear();
                composer.edit(Key::Text(format!(
                    "{prefix}{}{}",
                    item.value,
                    if space { " " } else { "" }
                )));
                self.hidden = true;
            }
            _ => return false,
        }
        true
    }

    pub fn draw(&self, out: &mut Vec<Draw>, theme: Theme, x: f32, width: usize, bottom: f32) {
        if self.hidden || self.items.is_empty() || width < 5 {
            return;
        }
        let count = self
            .items
            .len()
            .min(8)
            .min((bottom - 0.5).max(0.0) as usize);
        if count == 0 {
            return;
        }
        let top = bottom - count as f32 - 0.3;
        let width = width.min(88);
        let start = (self.selected + 1).saturating_sub(count);
        let shown = &self.items[start..start + count];
        let column = shown
            .iter()
            .map(|i| i.value.width())
            .max()
            .unwrap_or(0)
            .min(width / 2)
            + 2;
        out.push(Draw::Rect {
            bounds: [x, top - 0.15, width as f32, count as f32 + 0.3],
            color: theme.rule,
        });
        out.push(Draw::Rect {
            bounds: [x + 0.1, top - 0.1, width as f32 - 0.2, count as f32 + 0.2],
            color: theme.paper,
        });
        for (row, item) in shown.iter().enumerate() {
            let y = top + row as f32;
            let selected = start + row == self.selected;
            if selected {
                out.push(Draw::Rect {
                    bounds: [x + 0.1, y, width as f32 - 0.2, 1.0],
                    color: theme.user_paper,
                });
                out.push(paint::text([x + 0.6, y], "›".into(), theme.accent, false));
            }
            let room = width - 3;
            let value = layout::elide(&item.value, room);
            let mut offset = x + 2.0;
            let mut run = String::new();
            let mut accent = false;
            for (index, ch) in value.chars().enumerate() {
                let highlight = item.matched.binary_search(&index).is_ok();
                if highlight != accent && !run.is_empty() {
                    let cells = run.width();
                    out.push(paint::text(
                        [offset, y],
                        std::mem::take(&mut run),
                        if accent { theme.accent } else { theme.ink },
                        false,
                    ));
                    offset += cells as f32;
                }
                accent = highlight;
                run.push(ch);
            }
            out.push(paint::text(
                [offset, y],
                run,
                if accent { theme.accent } else { theme.ink },
                false,
            ));
            let col = column.max(value.width() + 2);
            if room > col + 3 {
                let detail = if item.hint.is_empty() {
                    item.description.clone()
                } else {
                    format!("{}  {}", item.hint, item.description)
                };
                out.push(paint::text(
                    [x + 2.0 + col as f32, y],
                    layout::elide(&detail, room - col),
                    theme.muted,
                    false,
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(text: &str) -> Composer {
        let mut c = Composer::default();
        c.edit(Key::Text(text.into()));
        c
    }

    #[test]
    fn only_prompts_paths_and_explicit_invocations_reach_the_model() {
        for text in [
            "/",
            "/modle",
            " /no-such-command args",
            "/help oops",
            "/quit please",
            "/tasks now",
            "/skills wrong",
            "/skill",
            "/retry",
            "/model\nplease",
        ] {
            assert!(prompt(text).is_none(), "{text}");
        }
        for text in ["  /whatever", "/help extra", "/skills foo", "/retry"] {
            assert!(validate(text, Screen::Session).is_err());
        }
        for text in [
            "ordinary /message",
            "/tmp/test.rs check",
            "/skill review check this",
            "/usr/bin/env",
        ] {
            assert_eq!(prompt(text).as_deref(), Some(text));
        }
        assert_eq!(prompt("  //quit").unwrap(), "  /quit");
    }

    #[test]
    fn fuzzy_enter_never_executes_and_escape_keeps_the_draft() {
        let mut p = Palette::default();
        for (text, expected) in [
            ("/modle", "/model"),
            ("/efrt", "/effort"),
            ("/effort m", "/effort medium"),
            ("/cron ad", "/cron add "),
            ("/rename", "/rename "),
        ] {
            let mut c = draft(text);
            p.update(&c, Screen::Session);
            assert!(p.key(&Key::Enter, &mut c), "{text}");
            assert_eq!(c.draft, expected);
        }
        let mut c = draft("/modle");
        p.update(&c, Screen::Session);
        assert!(p.key(&Key::Escape, &mut c));
        assert!(!p.key(&Key::Enter, &mut c));
        assert_eq!(c.draft, "/modle");
        assert!(validate(&c.draft, Screen::Session).is_err());
    }

    #[test]
    fn tab_then_enter_preserves_a_commands_default_action() {
        let mut p = Palette::default();
        let mut c = draft("/mo");
        p.update(&c, Screen::Session);
        assert!(p.key(&Key::Tab, &mut c));
        assert_eq!(c.draft, "/model ");
        p.update(&c, Screen::Session);
        assert!(!p.key(&Key::Enter, &mut c));
    }

    #[test]
    fn screen_filter_and_cursor_position() {
        let mut p = Palette::default();
        let mut c = draft("/");
        p.update(&c, Screen::Welcome);
        assert_eq!(
            p.items.iter().map(|i| i.value.as_str()).collect::<Vec<_>>(),
            ["/help", "/login", "/model", "/quit", "/retry"]
        );
        c.edit(Key::Left);
        p.update(&c, Screen::Session);
        assert!(p.items.is_empty());
    }

    #[test]
    fn cache_deduplicates_requests_and_ignores_late_results() {
        let mut p = Palette::default();
        let mut c = draft("/resume weekly");
        p.update(&c, Screen::Session);
        p.request(|source| {
            assert_eq!(source, Source::Sessions);
            true
        });
        p.request(|_| panic!("duplicate request"));
        c = draft("/effort high");
        p.update(&c, Screen::Session);
        p.received(
            Source::Sessions,
            Some(vec![("weekly notes".into(), "project".into())]),
        );
        assert!(!p.key(&Key::Enter, &mut c));
        c = draft("/resume weekly");
        p.update(&c, Screen::Session);
        p.request(|_| panic!("uncached"));
        assert!(p.key(&Key::Tab, &mut c));
        assert_eq!(c.draft, "/resume weekly notes");
    }
}
