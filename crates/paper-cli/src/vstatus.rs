use std::{
    io,
    process::{Command, Stdio},
};

const KEY: &str = "paper.state";

#[derive(Default)]
pub(crate) struct Vstatus {
    item: Option<(String, bool)>,
    initialized: bool,
    unavailable: bool,
}

impl Vstatus {
    pub(crate) fn update(&mut self, item: Option<(String, bool)>) {
        if self.unavailable || (self.initialized && self.item == item) {
            return;
        }
        let result = if let Some((text, warning)) = &item {
            let text: String = text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .filter(|ch| !ch.is_control())
                .take(180)
                .collect();
            let mut process = command();
            process.args([
                "set",
                "-k",
                KEY,
                "-l",
                if *warning { "warn" } else { "info" },
            ]);
            if !warning {
                process.arg("--spin");
            }
            process.args(["--", &text]).status()
        } else {
            command().args(["clear", "-k", KEY]).status()
        };
        if result.is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
            self.unavailable = true;
        }
        self.initialized = true;
        self.item = item;
    }

    pub(crate) fn clear(&mut self) {
        if self.item.is_some() {
            self.update(None);
        }
    }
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
