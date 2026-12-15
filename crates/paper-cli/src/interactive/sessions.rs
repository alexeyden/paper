use super::{paint, paint_caret, Composer, Draw, Key, Page, SessionId, SessionMeta, Theme};
use paper_ui::layout;

pub(super) enum Action {
    Stay,
    Close,
    Open(Option<SessionId>),
}

pub(super) struct SessionPicker {
    sessions: Vec<SessionMeta>,
    searchable: Vec<String>,
    matches: Vec<usize>,
    field: Composer,
    startup: bool,
    pub selected: usize,
    pub first: usize,
    visible: usize,
    top: u16,
    height: u16,
    left: f32,
    right: f32,
}

impl SessionPicker {
    pub fn new(sessions: Vec<SessionMeta>, startup: bool) -> Self {
        let mut picker = Self {
            sessions: Vec::new(),
            searchable: Vec::new(),
            matches: Vec::new(),
            field: Composer::default(),
            startup,
            selected: 0,
            first: 0,
            visible: 1,
            top: 0,
            height: 1,
            left: 0.,
            right: 0.,
        };
        picker.replace(sessions);
        picker
    }

    pub fn replace(&mut self, sessions: Vec<SessionMeta>) {
        self.searchable = sessions
            .iter()
            .map(|m| format!("{}\n{}\n{}\n{}", m.name, m.id.0, m.cwd, m.model).to_lowercase())
            .collect();
        self.sessions = sessions;
        self.filter();
    }

    pub fn remove(&mut self, id: &SessionId) {
        if let Some(i) = self.sessions.iter().position(|m| m.id == *id) {
            self.sessions.remove(i);
            self.searchable.remove(i);
            self.filter();
        }
    }

    fn filter(&mut self) {
        let query = self.field.draft.to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        self.matches.clear();
        self.matches.extend(
            self.searchable
                .iter()
                .enumerate()
                // Keep terms together so digits in a session name cannot
                // match an unrelated ID or a directory in the same row.
                .filter_map(|(i, text)| {
                    text.lines()
                        .any(|field| terms.iter().all(|term| field.contains(term)))
                        .then_some(i)
                }),
        );
        self.reveal();
    }

    fn new_row(&self) -> usize {
        usize::from(self.startup && self.field.draft.is_empty())
    }

    pub fn count(&self) -> usize {
        self.new_row() + self.matches.len()
    }

    pub fn session(&self, index: usize) -> Option<&SessionMeta> {
        let matched = index.checked_sub(self.new_row())?;
        self.matches.get(matched).map(|&i| &self.sessions[i])
    }

    fn reveal(&mut self) {
        self.selected = self.selected.min(self.count().saturating_sub(1));
        self.first = self
            .first
            .min(self.count().saturating_sub(self.visible))
            .min(self.selected)
            .max((self.selected + 1).saturating_sub(self.visible));
    }

    pub fn key(&mut self, key: Key) -> Action {
        match key {
            Key::Ctrl('c') => return Action::Close,
            Key::Escape if self.field.draft.is_empty() => return Action::Close,
            Key::Up | Key::Ctrl('p') => self.selected = self.selected.saturating_sub(1),
            Key::Down | Key::Ctrl('n') => self.selected += 1,
            Key::Home => self.selected = 0,
            Key::End => self.selected = self.count().saturating_sub(1),
            Key::PageUp => {
                self.first = self.first.saturating_sub(self.visible);
                self.selected = self.selected.saturating_sub(self.visible);
            }
            Key::PageDown => {
                self.first += self.visible;
                self.selected += self.visible;
            }
            Key::Wheel(lines, _, _) => {
                self.first = self
                    .first
                    .saturating_add_signed(lines as isize)
                    .min(self.count().saturating_sub(self.visible));
                self.selected = self.selected.saturating_add_signed(lines as isize);
            }
            Key::Click(col, row) => {
                let x = f32::from(col) + 0.5;
                if x < self.left || x >= self.right || row < self.top {
                    return Action::Stay;
                }
                let offset = usize::from((row - self.top) / self.height);
                if offset < self.visible && self.first + offset < self.count() {
                    self.selected = self.first + offset;
                }
            }
            Key::Enter if self.count() > 0 => {
                return Action::Open(self.session(self.selected).map(|s| s.id.clone()))
            }
            Key::Enter | Key::Newline => {}
            key => {
                let before = self.field.draft.clone();
                match key {
                    Key::Escape => self.field.clear(),
                    Key::Paste(s) => self
                        .field
                        .edit(Key::Paste(s.replace(['\n', '\r', '\t'], " "))),
                    key => self.field.edit(key),
                }
                if self.field.draft != before {
                    self.selected = 0;
                    self.first = 0;
                    self.filter();
                }
            }
        }
        self.reveal();
        Action::Stay
    }

    pub fn resize(&mut self, page: Page, rows: u16) {
        let [x, _, w, _] = page.sheet_bounds(f32::from(rows));
        self.left = x;
        self.right = x + w;
        let (top, height, visible) = super::picker_geometry(rows, true);
        self.top = top;
        self.height = height;
        self.visible = visible.max(1);
        self.reveal();
    }

    pub fn header(&self, draws: &mut Vec<Draw>, page: Page, theme: Theme) {
        if self.top < 2 {
            return;
        }
        let count = if self.field.draft.is_empty() {
            if self.sessions.len() == 1 {
                "1 session".into()
            } else {
                format!("{} sessions", self.sessions.len())
            }
        } else {
            format!("{} of {}", self.matches.len(), self.sessions.len())
        };
        let space = if page.width >= count.len() + 16 {
            draws.push(paint::text(
                [page.x + page.width as f32, 1.],
                count.clone(),
                theme.muted,
                true,
            ));
            page.width - count.len() - 2
        } else {
            page.width.max(1)
        };
        let (lines, caret) = self.field.rows(space);
        let empty = self.field.draft.is_empty();
        let text = if empty {
            layout::elide("Search sessions", space)
        } else {
            lines[caret[1]].clone()
        };
        draws.push(paint::text(
            [page.x + 0.25, 1.],
            text,
            if empty { theme.muted } else { theme.ink },
            false,
        ));
        draws.push(paint_caret(
            page,
            theme,
            page.x + 0.25 + caret[0].min(space - 1) as f32,
            1.,
        ));
        if self.count() == 0 {
            let msg = if empty {
                "No stored sessions"
            } else {
                "No matching sessions"
            };
            draws.push(paint::text(
                [page.x, f32::from(self.top)],
                layout::elide(msg, page.width),
                theme.muted,
                false,
            ));
        }
        if self.count() > self.visible {
            let track = self.visible as f32 * f32::from(self.height);
            let thumb = (track * self.visible as f32 / self.count() as f32).max(0.5);
            let offset = (track - thumb) * self.first as f32 / (self.count() - self.visible) as f32;
            draws.push(Draw::Rect {
                bounds: [self.right - 0.25, f32::from(self.top) + offset, 0.2, thumb],
                color: theme.scrollbar,
            });
        }
    }
}
