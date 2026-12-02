use crate::input::Key;
use paper_core::{
    event::Event,
    ids::MonitorId,
    monitor::{Monitor, MonitorLine, MonitorStatus},
};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct Tasks {
    items: Vec<Monitor>,
    pub(crate) panel: Option<Panel>,
}

pub(crate) struct Panel {
    pub(crate) selected: usize,
    pub(crate) detail: Option<Detail>,
}

pub(crate) struct Detail {
    pub(crate) id: MonitorId,
    pub(crate) lines: Vec<MonitorLine>,
    pub(crate) offset: usize,
    pub(crate) scroll_limit: usize,
    last_poll: Instant,
}

impl Tasks {
    pub(crate) fn items(&self) -> &[Monitor] {
        &self.items
    }

    pub(crate) fn active_monitors(&self) -> usize {
        self.items
            .iter()
            .filter(|task| task.status == MonitorStatus::Running)
            .count()
    }

    pub(crate) fn replace(&mut self, items: Vec<Monitor>) {
        self.items = items;
        if let Some(panel) = &mut self.panel {
            panel.selected = panel.selected.min(self.items.len().saturating_sub(1));
        }
    }

    pub(crate) fn open(&mut self) {
        self.panel = Some(Panel {
            selected: 0,
            detail: None,
        });
    }

    pub(crate) fn get(&self, id: &MonitorId) -> Option<&Monitor> {
        self.items.iter().find(|task| task.id == *id)
    }

    pub(crate) fn event(&mut self, event: &Event) {
        match event {
            Event::MonitorChanged(task) => {
                if let Some(old) = self.items.iter_mut().find(|old| old.id == task.id) {
                    let progress = task.progress.or(old.progress);
                    let outcome = task.outcome.clone().or_else(|| old.outcome.clone());
                    *old = task.clone();
                    old.progress = progress;
                    old.outcome = outcome;
                } else {
                    self.items.push(task.clone());
                }
                if self.items.len() > 40 {
                    if let Some(first) = self
                        .items
                        .iter()
                        .position(|task| task.status != MonitorStatus::Running)
                    {
                        self.items.remove(first);
                        if let Some(panel) = &mut self.panel {
                            if panel.selected > first {
                                panel.selected -= 1;
                            }
                            panel.selected = panel.selected.min(self.items.len().saturating_sub(1));
                        }
                    }
                }
            }
            Event::MonitorProgress { id, progress } => {
                if let Some(task) = self.items.iter_mut().find(|task| task.id == *id) {
                    task.progress = Some(*progress);
                }
            }
            Event::MonitorTail { id, lines } => self.output(id, lines.clone()),
            Event::MonitorFinished { id, outcome } => {
                if let Some(task) = self.items.iter_mut().find(|task| task.id == *id) {
                    task.outcome.get_or_insert_with(|| outcome.clone());
                }
            }
            _ => {}
        }
    }

    pub(crate) fn output(&mut self, id: &MonitorId, lines: Vec<MonitorLine>) {
        if let Some(detail) = self
            .panel
            .as_mut()
            .and_then(|panel| panel.detail.as_mut())
            .filter(|detail| detail.id == *id)
        {
            detail.lines = lines;
        }
    }

    pub(crate) fn key(&mut self, key: Key) -> Option<MonitorId> {
        let panel = self.panel.as_mut()?;
        if let Some(detail) = &mut panel.detail {
            match key {
                Key::Escape | Key::Ctrl('c') => panel.detail = None,
                Key::Up => detail.offset = detail.offset.saturating_sub(1),
                Key::Down => detail.offset = (detail.offset + 1).min(detail.scroll_limit),
                _ => {}
            }
            return None;
        }
        match key {
            Key::Escape | Key::Ctrl('c') => self.panel = None,
            Key::Up => panel.selected = panel.selected.saturating_sub(1),
            Key::Down => {
                panel.selected = (panel.selected + 1).min(self.items.len().saturating_sub(1))
            }
            Key::Enter => {
                let id = self.items.get(panel.selected)?.id.clone();
                panel.detail = Some(Detail {
                    id: id.clone(),
                    lines: Vec::new(),
                    offset: 0,
                    scroll_limit: 0,
                    last_poll: Instant::now(),
                });
                return Some(id);
            }
            _ => {}
        }
        None
    }

    pub(crate) fn refresh_id(&mut self) -> Option<MonitorId> {
        let detail = self.panel.as_mut()?.detail.as_mut()?;
        if detail.last_poll.elapsed() < Duration::from_millis(500) {
            return None;
        }
        let task = self.items.iter().find(|task| task.id == detail.id)?;
        if task.status != MonitorStatus::Running {
            return None;
        }
        detail.last_poll = Instant::now();
        Some(detail.id.clone())
    }
}

pub(crate) fn label(task: &Monitor) -> String {
    if let Some(limit) = task.expired {
        return limit.detail().into();
    }
    match task.task_status() {
        MonitorStatus::Running => match task.progress {
            Some(p) => match p.percent() {
                Some(percent) => format!("{percent}% · {} bytes", p.bytes),
                None => format!("Running · {} bytes", p.bytes),
            },
            None => "Running".into(),
        },
        MonitorStatus::Exited => "Completed".into(),
        MonitorStatus::Failed => task
            .exit_code
            .filter(|_| task.completion != Some(paper_core::monitor::CompletionMode::Signal))
            .map_or_else(|| "Failed".into(), |code| format!("Failed · exit {code}")),
        MonitorStatus::Interrupted => "Interrupted".into(),
        MonitorStatus::Cancelled => "Cancelled".into(),
    }
}
