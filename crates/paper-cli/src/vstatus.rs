use crate::tasks;
use paper_core::{
    ids::MonitorId,
    monitor::{Monitor, MonitorStatus},
};
use std::{
    collections::HashMap,
    io,
    process::{Command, Stdio},
};

#[derive(Default)]
pub(crate) struct Vstatus {
    items: HashMap<MonitorId, Item>,
    unavailable: bool,
}

#[derive(PartialEq, Eq)]
struct Item {
    text: String,
    status: MonitorStatus,
    percent: Option<u8>,
}

impl Vstatus {
    pub(crate) fn update(&mut self, tasks: &[Monitor]) {
        if self.unavailable {
            return;
        }
        let next: HashMap<_, _> = tasks
            .iter()
            .filter(|task| {
                task.task_status() == MonitorStatus::Running || self.items.contains_key(&task.id)
            })
            .map(|task| {
                (
                    task.id.clone(),
                    Item {
                        text: format!("{} · {}", task.name, tasks::label(task)),
                        status: task.task_status(),
                        percent: task.progress.and_then(|progress| progress.percent()),
                    },
                )
            })
            .collect();
        for id in self.items.keys().filter(|id| !next.contains_key(*id)) {
            let _ = command().args(["clear", "-k", &key(id)]).status();
        }
        for (id, item) in &next {
            if self.items.get(id) == Some(item) {
                continue;
            }
            let level = match item.status {
                MonitorStatus::Failed => "error",
                MonitorStatus::Cancelled | MonitorStatus::Interrupted => "warn",
                _ => "info",
            };
            let mut process = command();
            process.args(["set", "-k", &key(id), "-l", level]);
            if item.status == MonitorStatus::Running {
                if let Some(percent) = item.percent {
                    process.args(["-p", &percent.to_string()]);
                } else {
                    process.arg("--spin");
                }
            }
            if process
                .args(["--", &item.text])
                .status()
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            {
                self.unavailable = true;
                return;
            }
        }
        self.items = next;
    }

    pub(crate) fn clear(&mut self) {
        if !self.items.is_empty() {
            let _ = command()
                .args(["clear", "--prefix", "-k", &prefix()])
                .status();
            self.items.clear();
        }
    }
}

fn prefix() -> String {
    format!("paper.{}.task.", std::process::id())
}

fn key(id: &MonitorId) -> String {
    format!("{}{}", prefix(), id.0)
}

fn command() -> Command {
    let mut command = Command::new("vstatus");
    command
        .arg("--tty")
        .arg(format!("/proc/{}/fd/1", std::process::id()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}
