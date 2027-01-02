#[path = "pty.rs"]
pub(super) mod pty;

use super::*;

async fn interactive_peer(env: &Env) -> (pty::Pty, BufReader<UnixStream>) {
    interactive_peer_with_command_limit(env, 4096).await
}

async fn interactive_peer_with_command_limit(
    env: &Env,
    commands: u32,
) -> (pty::Pty, BufReader<UnixStream>) {
    let (terminal, peer, _) =
        interactive_peer_with_options(env, commands, (80, 24, 3), false, false).await;
    (terminal, peer)
}

async fn interactive_peer_with_options(
    env: &Env,
    commands: u32,
    (cols, rows, images): (u16, u16, u32),
    account_status: bool,
    ssh: bool,
) -> (pty::Pty, BufReader<UnixStream>, UnixListener) {
    fs::create_dir_all(env.socket().parent().unwrap()).unwrap();
    let listener = UnixListener::bind(env.socket()).unwrap();
    let mut command = env.command(cli_binary());
    command.arg("--cwd").arg(&env.cwd).env(
        "PATH",
        std::env::join_paths([
            env._root.path().join("bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
        ])
        .unwrap(),
    );
    if ssh {
        command.env("SSH_TTY", "/dev/pts/1");
    }
    let mut pty = pty::Pty::spawn(command, cols, rows);
    pty.probe_with_limits(b"A", commands, images).await;
    let (peer, _) = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
    let mut peer = BufReader::new(peer);
    let init = expect_cli_request(&mut peer, "initialize").await;
    reply_to_cli(
        &mut peer,
        &init,
        json!({
            "protocolVersion":rpc::PROTOCOL_VERSION, "serverInfo":{"name":"paperd"},
            "accountStatus": account_status
        }),
    )
    .await;
    expect_cli_request(&mut peer, "initialized").await;
    let create = expect_cli_request(&mut peer, "session.create").await;
    reply_to_cli(&mut peer, &create, json!({"session_id":"ses_fixture"})).await;
    let attach = expect_cli_request(&mut peer, "session.attach").await;
    reply_to_cli(
        &mut peer,
        &attach,
        json!({
            "session_id":"ses_fixture","watermark":1,"status":"idle","events":[{
                "v":1,"seq":1,"at":"2026-11-28T12:00:00Z","session_id":"ses_fixture",
                "type":"session.created","data":{"cwd":env.cwd,"model":"deepseek-flash"}
            }]
        }),
    )
    .await;
    pty.until("pre-probe key retained", |pty| {
        pty.screen.text("chrome", "A")
    })
    .await;
    (pty, peer, listener)
}

async fn notify_fixture(peer: &mut BufReader<UnixStream>, sequence: u64, kind: &str, data: Value) {
    let frame = rpc::notification(
        "session.event",
        json!({
            "v":1, "seq":sequence, "at":"2026-11-28T12:00:00Z", "session_id":"ses_fixture",
            "turn_id":"turn_fixture","type":kind,"data":data
        }),
    );
    peer.get_mut()
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .unwrap();
}

pub(super) async fn verify_pty_exit(mut terminal: pty::Pty) {
    terminal
        .until("terminal cleanup", |pty| {
            pty.contains_raw(b"\x1b[?25h")
                && pty.screen.element("sheet").is_none()
                && pty.screen.element("chrome").is_none()
        })
        .await;
    assert!(terminal.screen.element("sheet").is_none());
    assert!(terminal.screen.element("chrome").is_none());
    assert!(terminal.contains_raw(b"\x1b[?1000l"));
    assert!(terminal.contains_raw(b"\x1b[?2004l"));
    assert!(terminal.contains_raw(b"\x1b[?1049l"));
    let result = output(terminal.child.take().unwrap()).await;
    assert!(result.status.success(), "{result:?}");
    terminal.restored();
    replay_veter("cleaned", &terminal.raw);
}

pub(super) fn replay_veter(mode: &str, raw: &[u8]) {
    let Some(executable) = std::env::var_os("PAPER_VETER_REPLAY") else {
        return;
    };
    use std::io::Write as _;
    let mut child = std::process::Command::new(executable)
        .arg(mode)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(raw).unwrap();
    assert!(child.wait().unwrap().success());
}

#[tokio::test]
async fn queued_prompts_survive_daemon_crash_and_sheet_accepts_another_turn() {
    let env = Env::new();
    let command = "while [ ! -f release ]; do sleep .05; done";
    let reply = |text| Response::Stream(choice(json!({"content":text}), None) + &done("stop"));
    let (url, requests) = mock(vec![
        Response::Stream(tool("wait", "shell_run", json!({"command":command}))),
        reply("First queued reply"),
        reply("Second queued reply"),
        reply("After restart reply"),
    ])
    .await;
    let mut daemon = env.daemon(&url).await;
    let mut start = env.command(cli_binary());
    start.arg("--cwd").arg(&env.cwd);
    let mut terminal = pty::Pty::spawn(start, 110, 30);
    terminal.probe(b"").await;
    terminal
        .until("ready", |pty| pty.screen.text("chrome", "Ready"))
        .await;
    terminal.send(b"Start work\r").await;
    terminal
        .until("running tool", |pty| {
            pty.screen.text("sheet", "Running · shell.run")
        })
        .await;
    for text in ["First follow-up", "Second follow-up"] {
        terminal.send(text.as_bytes()).await;
        terminal
            .until("editable follow-up", |pty| pty.screen.text("chrome", text))
            .await;
        terminal.send(b"\r").await;
        terminal
            .until("queued follow-up", |pty| {
                pty.screen.text("chrome", "Message queued") && !pty.screen.text("chrome", text)
            })
            .await;
    }
    daemon.kill().await.unwrap();
    fs::write(env.cwd.join("release"), b"").unwrap();
    let daemon = env.daemon(&url).await;
    terminal
        .until("queue drained after restart", |pty| {
            pty.screen.text("sheet", "Second queued reply") && pty.screen.text("chrome", "Ready")
        })
        .await;
    terminal.send(b"Continue in the same sheet\r").await;
    terminal
        .until("new turn after recovery", |pty| {
            pty.screen.text("sheet", "After restart reply")
        })
        .await;
    let requests = requests.await.unwrap();
    let last_user: Vec<_> = requests
        .iter()
        .map(|r| {
            r["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|m| m["role"] == "user")
                .unwrap()["content"]
                .as_str()
                .unwrap()
        })
        .collect();
    assert_eq!(
        last_user,
        [
            "Start work",
            "First follow-up",
            "Second follow-up",
            "Continue in the same sheet"
        ]
    );
    terminal.send(b"/quit\r").await;
    verify_pty_exit(terminal).await;
    stop(daemon).await;
}

#[tokio::test]
async fn missing_ack_preserves_draft_and_late_ack_preserves_edits() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    terminal.send(b" draft\r").await;
    let prompt = expect_cli_request(&mut peer, "session.prompt").await;
    terminal
        .until("acknowledgement timeout", |pty| {
            pty.screen.text("chrome", "acceptance unknown") && pty.screen.text("chrome", "A draft")
        })
        .await;
    terminal.send(b" edited\r").await;
    terminal
        .until("editable draft", |pty| {
            pty.screen.text("chrome", "A draft edited")
        })
        .await;
    assert!(timeout(Duration::from_millis(100), peer.fill_buf())
        .await
        .is_err());
    reply_to_cli(&mut peer, &prompt, json!({"turn_id":"turn_fixture"})).await;
    terminal
        .until("late acknowledgement", |pty| {
            pty.screen.text("sheet", "Thinking…") && pty.screen.text("chrome", "A draft edited")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn pane_title_and_activity_follow_the_session() {
    use std::os::unix::fs::PermissionsExt as _;

    let env = Env::new();
    let bin = env._root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("vstatus");
    fs::write(
        &stub,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> pane-status.log\n",
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
    let log = env.cwd.join("pane-status.log");
    let last_status = |suffix: &str| {
        fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .last()
            .is_some_and(|line| line.ends_with(suffix))
    };
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    assert!(terminal.contains_raw(b"\x1b]0;ses_fixture\x1b\\"));
    notify_fixture(
        &mut peer,
        2,
        "session.metadata",
        json!({
            "name":"New pane name","provider":"deepseek"
        }),
    )
    .await;
    terminal
        .until("pane title changes on rename", |pty| {
            pty.contains_raw(b"\x1b]0;New pane name\x1b\\")
        })
        .await;
    notify_fixture(&mut peer, 3, "turn.started", json!({})).await;
    terminal
        .until("thinking status", |_| {
            last_status("set -k paper.state -l info --spin -- Thinking…")
        })
        .await;
    notify_fixture(
        &mut peer,
        4,
        "tool.started",
        json!({
            "call_id":"read","name":"fs.read","arguments":{"path":env.cwd.join("note.txt")}
        }),
    )
    .await;
    terminal
        .until("tool replaces thinking status", |_| {
            last_status("set -k paper.state -l info --spin -- Read: note.txt")
        })
        .await;
    notify_fixture(
        &mut peer,
        5,
        "tool.completed",
        json!({
            "call_id":"read","name":"fs.read","result":{"ok":true,"data":{}}
        }),
    )
    .await;
    terminal
        .until("thinking resumes after the tool", |_| {
            last_status("set -k paper.state -l info --spin -- Thinking…")
        })
        .await;
    notify_fixture(
        &mut peer,
        6,
        "question.waiting",
        json!({
            "version":1,"id":"q_fixture","questions":[{"prompt":"Proceed?","kind":"free_text"}],
            "step":0,"completed":[],"remaining":[],
            "asking":{"start_seq":6,"call":{"id":"ask","name":"ask.user","arguments":"{}"}}
        }),
    )
    .await;
    terminal
        .until("a question replaces the spinner with a warning", |_| {
            last_status("set -k paper.state -l warn -- Waiting for your answer")
        })
        .await;
    notify_fixture(
        &mut peer,
        7,
        "turn.completed",
        json!({
            "outcome":"success","interrupted":false
        }),
    )
    .await;
    terminal
        .until("pane status clears after the turn", |_| {
            last_status("clear -k paper.state")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn clicking_a_sheet_link_opens_it() {
    use std::os::unix::fs::PermissionsExt as _;

    let env = Env::new();
    let bin = env._root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let opener = bin.join("xdg-open");
    fs::write(&opener, "#!/bin/sh\nprintf '%s' \"$1\" > opened-link\n").unwrap();
    fs::set_permissions(&opener, fs::Permissions::from_mode(0o700)).unwrap();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    notify_fixture(
        &mut peer,
        2,
        "text.delta",
        json!({
            "text": "[Open the guide](https://example.test/guide)"
        }),
    )
    .await;
    terminal
        .until("link label is visible", |pty| {
            pty.screen.text("sheet", "Open the guide")
        })
        .await;
    let [x, y] = terminal
        .screen
        .element("sheet")
        .unwrap()
        .commands
        .iter()
        .find_map(|draw| match draw {
            pty::Draw::Text { at, text, .. } if text == "Open the guide" => Some(*at),
            _ => None,
        })
        .unwrap();
    terminal
        .send(format!("\x1b[<0;{};{}M", x as u16 + 1, y as u16 + 1).as_bytes())
        .await;
    terminal
        .until("clicked link changes to the visited color", |pty| {
            pty.screen.element("sheet").is_some_and(|sheet| {
                sheet.commands.iter().any(|draw| {
                    matches!(draw, pty::Draw::Text { text, color, .. }
                if text == "Open the guide" && *color == [105, 65, 139, 255])
                })
            })
        })
        .await;
    timeout(DEADLINE, async {
        loop {
            if fs::read_to_string(env.cwd.join("opened-link"))
                .as_deref()
                .ok()
                == Some("https://example.test/guide")
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn sheet_jump_labels_open_links_and_pictures() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = Env::new();
    let bin = env._root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let opener = bin.join("xdg-open");
    fs::write(&opener, "#!/bin/sh\necho \"$1\" >> opened\n").unwrap();
    fs::set_permissions(&opener, fs::Permissions::from_mode(0o700)).unwrap();
    let picture = env.cwd.join("small pic.png");
    image::RgbaImage::new(54, 40).save(&picture).unwrap();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    notify_fixture(&mut peer, 2, "text.delta", json!({
        "text": "[Read **this** guide](https://example.test/guide)\n\n![picture](small%20pic.png)\n\n[![linked](small%20pic.png)](https://example.test/linked)"
    })).await;
    terminal
        .until("jump regions for a styled link and both pictures", |pty| {
            pty.screen
                .element("sheet")
                .is_some_and(|sheet| sheet.jumps.len() == 3)
        })
        .await;
    let sheet = terminal.screen.element("sheet").unwrap();
    assert!(sheet.jumps[0].1.len() > 1);
    assert_eq!(sheet.jumps[0].0, "https://example.test/guide");
    assert!(sheet.jumps[1].0.starts_with("paper://image/"));
    assert_eq!(sheet.jumps[2].0, "https://example.test/linked");
    let ids: Vec<_> = sheet.jumps.iter().map(|jump| jump.0.clone()).collect();
    let revision = sheet.revision;
    terminal.jump(revision, &ids[0]).await;
    terminal
        .until("visited link redraw republishes jumps", |pty| {
            pty.screen
                .element("sheet")
                .is_some_and(|sheet| sheet.revision != revision && sheet.jumps.len() == 3)
        })
        .await;
    let opened = env.cwd.join("opened");
    let current = terminal.screen.element("sheet").unwrap().revision;
    terminal.jump(revision, &ids[0]).await;
    assert!(terminal
        .screen
        .element("sheet")
        .unwrap()
        .jumps
        .iter()
        .map(|jump| &jump.0)
        .eq(ids.iter()));
    terminal.jump(current, "paper://file/unknown").await;
    terminal.activate(current, &ids[0], true).await;
    terminal
        .until("link menu", |p| p.screen.text("chrome", "Copy URL"))
        .await;
    assert!(terminal.screen.opened.is_empty());
    terminal.send(b"o").await;
    terminal
        .until("browser request", |p| {
            p.screen.opened == [ids[0].clone()]
                && p.screen
                    .element("sheet")
                    .is_some_and(|s| s.jumps.len() == 3)
        })
        .await;
    let current = terminal.screen.element("sheet").unwrap().revision;
    terminal.jump(current, &ids[1]).await;
    terminal
        .until("original picture request", |p| p.screen.opened.len() == 2)
        .await;
    assert!(terminal.screen.opened[1].ends_with("/small%20pic.png"));
    let current = terminal.screen.element("sheet").unwrap().revision;
    terminal.jump(current, &ids[2]).await;
    terminal.send(b"after jumps").await;
    terminal
        .until("input after jumps", |p| {
            p.screen.text("chrome", "after jumps")
        })
        .await;
    assert!(!opened.exists());
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn command_notice_expires_without_input() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    terminal.send(b"\x7f/effort high\r").await;
    let request = expect_cli_request(&mut peer, "session.effort").await;
    let response = rpc::response(
        request["id"].clone(),
        Err(paper_core::rpc::RpcError::new(
            -32602,
            "Effort changes require an idle session",
        )),
    );
    peer.get_mut()
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
    terminal
        .until("command error appears", |pty| {
            pty.screen
                .text("chrome", "Effort changes require an idle session")
        })
        .await;
    terminal
        .until("command error expires on its own", |pty| {
            pty.screen.text("chrome", "Ready · deepseek-flash")
                && !pty
                    .screen
                    .text("chrome", "Effort changes require an idle session")
                && !pty.screen.text("chrome", "Ctrl+T Contents")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn interactive_status_stays_below_and_aligned_with_the_prompt_on_resize() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    terminal.send(b"\n0123456789abcdefghijklmn").await;
    let rows = |pty: &pty::Pty, draft: &[&str], status_y: f32, width: Option<usize>| {
        let Some(chrome) = pty.screen.element("chrome") else {
            return false;
        };
        let lines = pty::text_rows(&chrome.commands);
        let row = |matches: &dyn Fn(&str) -> bool| {
            lines
                .iter()
                .find(|(_, text)| matches(text))
                .map(|(at, text)| (*at, text.chars().count()))
        };
        let Some(([x, y], status_width)) = row(&|text| text.starts_with("Ready")) else {
            return false;
        };
        if y != status_y || width.is_some_and(|width| status_width != width) {
            return false;
        }
        draft.iter().enumerate().all(|(index, line)| {
            row(&|text| text == *line)
                .is_some_and(|(at, _)| at == [x, y - (draft.len() - index) as f32 - 0.25])
        })
    };
    terminal
        .until("status below the multiline prompt", |pty| {
            rows(pty, &["A", "0123456789abcdefghijklmn"], 23.0, None)
        })
        .await;
    notify_fixture(&mut peer, 2, "session.effort", json!("high")).await;
    terminal
        .until("live reasoning effort appears in the status", |pty| {
            pty.screen.text("chrome", "effort high")
        })
        .await;
    notify_fixture(&mut peer, 3, "session.effort", json!("default")).await;
    terminal
        .until("default effort appears after resetting", |pty| {
            pty.screen.text("chrome", "effort default")
        })
        .await;
    terminal.resize(24, 10);
    terminal
        .until("prompt and status share their column after reflow", |pty| {
            rows(pty, &["A", "0123456789abcdefghij", "klmn"], 9.0, Some(20))
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn prompt_border_and_scrollbar_follow_the_visible_draft() {
    let env = Env::new();
    let (mut terminal, _peer) = interactive_peer_with_command_limit(&env, 12).await;
    let visible = |pty: &pty::Pty, first: usize, last: usize, rows: u16, thumb: Option<bool>| {
        let Some(prefix) = &pty.screen.prefix else {
            return false;
        };
        let chrome = format!("{prefix}chrome");
        // A text row can straddle two command batches.
        let mut batches: Vec<_> = pty
            .screen
            .elements
            .iter()
            .filter(|(id, _)| id.starts_with(&chrome))
            .collect();
        batches.sort_by_key(|(id, _)| id.rsplit('.').next().unwrap().parse::<usize>().unwrap_or(0));
        let draws: Vec<_> = batches
            .into_iter()
            .flat_map(|(_, element)| &element.commands)
            .collect();
        let bottom = f32::from(rows - 1);
        let height = (last - first + 1) as f32;
        let padding = (bottom - height).clamp(0.0, 0.25);
        let top = bottom - height - padding;
        let border = draws.iter().any(|draw| {
            matches!(draw, pty::Draw::Shape(points)
                if points.len() == 16 && points[0][1] == top && points[3][0] == 79.0
                && points[7][1] == top + height && points[11][0] == 1.0
                && points[0][0] < 79.0 && points[3][1] > top)
        });
        let status = draws.iter().any(|draw| {
            matches!(draw, pty::Draw::Text { at, text, .. }
                if at[1] == bottom && text.starts_with("Ready"))
        });
        let lines = pty::text_rows(draws.iter().copied());
        let shown = (1..=11).all(|row| {
            let item = format!("draft {row:02}");
            let y = top + row as f32 - first as f32;
            let displayed = lines
                .iter()
                .any(|(at, text)| at[1] == y && text.contains(&item));
            displayed == (first..=last).contains(&row)
        });
        let scrollbar = draws.iter().find_map(|draw| match draw {
            pty::Draw::Rect([_, y, w, h]) if *w == 0.24 => Some((*y, *h)),
            _ => None,
        });
        let scrollbar = match (thumb, scrollbar) {
            (None, None) => true,
            (Some(false), Some((y, _))) => (y - top - 0.05).abs() < 0.001,
            (Some(true), Some((y, h))) => (y + h - bottom + padding + 0.05).abs() < 0.001,
            _ => false,
        };
        let caret_y = if thumb == Some(false) {
            top
        } else {
            bottom - padding - 1.0
        };
        let caret = draws.iter().any(|draw| {
            matches!(draw, pty::Draw::Rect([_, y, _, h])
                if *h == 0.8 && (*y - caret_y - 0.1).abs() < 0.001)
        });
        border && status && shown && scrollbar && caret
    };

    let draft = (1..=10)
        .map(|row| format!("draft {row:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    terminal
        .send(format!("\x1b[200~{draft}\x1b[201~").as_bytes())
        .await;
    terminal
        .until("ten rows without a scrollbar", |pty| {
            visible(pty, 1, 10, 24, None)
        })
        .await;
    terminal.send(b"\ndraft 11").await;
    terminal
        .until("eleventh row scrolls into view", |pty| {
            visible(pty, 2, 11, 24, Some(true))
        })
        .await;
    terminal.send(b"\x1b[A".repeat(10).as_slice()).await;
    terminal
        .until("moving the caret up scrolls to the first row", |pty| {
            visible(pty, 1, 10, 24, Some(false))
        })
        .await;
    terminal.send(b"\x1b[B".repeat(10).as_slice()).await;
    terminal
        .until("moving the caret down scrolls to the last row", |pty| {
            visible(pty, 2, 11, 24, Some(true))
        })
        .await;
    terminal.send(b"\x05\x15\x7f").await;
    terminal
        .until("deleting the eleventh row removes the scrollbar", |pty| {
            visible(pty, 1, 10, 24, None)
        })
        .await;
    terminal.resize(80, 8);
    terminal
        .until("short pane fits seven editor rows and status", |pty| {
            visible(pty, 4, 10, 8, Some(true))
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn scrolling_dense_transcript_keeps_lower_rows_and_partial_lines_visible() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer_with_command_limit(&env, 12).await;
    for batch in 0..5 {
        let seq = (2 * batch + 2) as u64;
        notify_fixture(&mut peer, seq, "turn.started", json!({})).await;
        let lines: String = (batch * 10..(batch + 1) * 10)
            .map(|row| format!("Transcript row {row:02}\n\n"))
            .collect();
        notify_fixture(&mut peer, seq + 1, "text.delta", json!({"text":lines})).await;
    }
    let transcript = |pty: &pty::Pty| {
        let prefix = format!("{}sheet", pty.screen.prefix.as_deref().unwrap_or_default());
        let mut rows: Vec<_> = pty
            .screen
            .elements
            .iter()
            .filter(|(id, _)| id.starts_with(&prefix))
            .flat_map(|(_, element)| element.commands.iter())
            .filter_map(|draw| match draw {
                pty::Draw::Text {
                    at, text, scale, ..
                } if text.starts_with("Transcript row") => Some((text.clone(), at[1], *scale)),
                _ => None,
            })
            .collect();
        rows.sort_by(|a, b| a.1.total_cmp(&b.1));
        rows
    };
    terminal
        .until("last transcript row is drawn at the tail", |pty| {
            transcript(pty)
                .last()
                .is_some_and(|(text, _, _)| text == "Transcript row 49")
        })
        .await;
    terminal.send(b"\t").await;
    let mut partial = false;
    for _ in 0..8 {
        let previous = transcript(&terminal);
        terminal.send(b"k").await;
        terminal
            .until("transcript scrolled by one row", |pty| {
                transcript(pty) != previous
            })
            .await;
        let drawn = transcript(&terminal);
        let (_, top, height) = drawn.last().expect("visible transcript row");
        let bottom = terminal.screen.element("sheet").unwrap().clip[1];
        assert!(top + height >= bottom - 1.11, "{drawn:?}");
        partial |= top + height > bottom;
    }
    assert!(partial, "expected a partially visible lower row");
    terminal.resize(80, 7);
    terminal
        .until(
            "unused graphics layers are released after resizing",
            |pty| {
                pty.screen
                    .element("sheet")
                    .is_some_and(|sheet| sheet.clip[1] == 4.05)
                    && pty.screen.element("sheet.1").is_none()
            },
        )
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn reasoning_keeps_live_thinking_visible_around_tool_calls() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    notify_fixture(&mut peer, 2, "turn.started", json!({})).await;
    notify_fixture(
        &mut peer,
        3,
        "reasoning.delta",
        json!({"text":"Considering the next step"}),
    )
    .await;
    terminal
        .until("reasoning has a live indicator", |pty| {
            pty.screen.text("sheet", "Thought for 1s") && pty.screen.text("sheet", "Thinking…")
        })
        .await;
    notify_fixture(
        &mut peer,
        4,
        "tool.started",
        json!({"call_id":"read","name":"fs.read","arguments":{"path":"note.txt"}}),
    )
    .await;
    terminal
        .until("running tool is visible", |pty| {
            pty.screen.text("sheet", "fs.read") && !pty.screen.text("sheet", "Thinking…")
        })
        .await;
    notify_fixture(
        &mut peer,
        5,
        "tool.completed",
        json!({"call_id":"read","name":"fs.read","result":{"ok":true,"data":{"lines":"1\tready\n"}}}),
    )
    .await;
    notify_fixture(
        &mut peer,
        6,
        "reasoning.delta",
        json!({"text":" after the result"}),
    )
    .await;
    terminal
        .until("thinking resumes after the tool result", |pty| {
            pty.screen.text("sheet", "Thinking…") && pty.screen.text("sheet", "Thought for 2s")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn interactive_arrow_scrolling_handles_tall_blocks_and_returns_to_the_tail() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    notify_fixture(&mut peer, 2, "user.prompt", json!({"text":"Long history"})).await;
    notify_fixture(&mut peer, 3, "turn.started", json!({})).await;
    let long = (0..60)
        .map(|line| format!("Long response line {line:03}\n"))
        .collect::<String>();
    notify_fixture(&mut peer, 4, "text.delta", json!({"text":long})).await;
    notify_fixture(
        &mut peer,
        5,
        "agent.received",
        json!({
            "id":"msg_fixture","from":"ses_peer","to":"ses_fixture","summary":"Agent update",
            "body":"Small update","origin":"model","replyTo":null,"at":"2026-11-28T12:00:00Z"
        }),
    )
    .await;
    notify_fixture(
        &mut peer,
        6,
        "text.delta",
        json!({"text":"Final response at tail"}),
    )
    .await;
    terminal
        .until("final response is visible", |pty| {
            pty.screen.text("sheet", "Final response at tail")
        })
        .await;
    let first_line = terminal
        .screen
        .element("sheet")
        .unwrap()
        .commands
        .iter()
        .find_map(|draw| match draw {
            pty::Draw::Text { text, .. } if text.starts_with("Long response line ") => {
                Some(text.clone())
            }
            _ => None,
        })
        .unwrap();
    let line_y = |terminal: &pty::Pty| {
        terminal
            .screen
            .element("sheet")
            .unwrap()
            .commands
            .iter()
            .find_map(|draw| match draw {
                pty::Draw::Text { at, text, .. } if text == &first_line => Some(at[1]),
                _ => None,
            })
            .unwrap()
    };
    let before = line_y(&terminal);
    terminal.send(b"\t\x1b[A").await;
    terminal
        .until("up from the bottom scrolls one line", |pty| {
            (line_y(pty) - before - 1.0).abs() < 0.01
        })
        .await;
    terminal.send(b"\x1b[B").await;
    terminal
        .until("down restores the exact tail position", |pty| {
            (line_y(pty) - before).abs() < 0.01
                && pty.screen.text("sheet", "Final response at tail")
        })
        .await;
    terminal.send(b"\x1b[A\x1b[A").await;
    terminal
        .until("repeated arrows scroll two lines", |pty| {
            (line_y(pty) - before - 2.0).abs() < 0.01
        })
        .await;
    terminal.send(b"\x1b[B\x1b[B").await;
    terminal
        .until("down returns to the tail after repeated arrows", |pty| {
            (line_y(pty) - before).abs() < 0.01
                && pty.screen.text("sheet", "Final response at tail")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn interactive_status_shows_the_selected_accounts_usage() {
    let env = Env::new();
    let (mut terminal, mut peer, listener) =
        interactive_peer_with_options(&env, 4096, (80, 24, 3), true, false).await;
    let (balance_peer, _) = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
    let mut balance_peer = BufReader::new(balance_peer);
    let init = expect_cli_request(&mut balance_peer, "initialize").await;
    reply_to_cli(
        &mut balance_peer,
        &init,
        json!({
            "protocolVersion":rpc::PROTOCOL_VERSION, "serverInfo":{"name":"paperd"},
            "accountStatus": true,
        }),
    )
    .await;
    expect_cli_request(&mut balance_peer, "initialized").await;
    let request = expect_cli_request(&mut balance_peer, "account.status").await;
    let route = request["params"]["route"].clone();
    assert_eq!(route["provider"], "deepseek");
    reply_to_cli(
        &mut balance_peer,
        &request,
        json!({
            "route": route,
            "balances": [{"currency":"USD","total_balance":"12.34"}],
        }),
    )
    .await;
    terminal
        .until("DeepSeek balance", |pty| {
            pty.screen.text("chrome", "$12.34 left") && !pty.screen.text("chrome", "API key")
        })
        .await;
    notify_fixture(&mut peer, 2, "session.selection", json!({
        "provider":"openai","model":"openai/gpt-fixture","auth":"chatgpt_plan","account":"fixture-plan"
    })).await;
    let request = expect_cli_request(&mut peer, "account.status").await;
    let route = request["params"]["route"].clone();
    assert_eq!(route["account"], "fixture-plan");
    reply_to_cli(
        &mut peer,
        &request,
        json!({
            "route": route,
            "windows": [{"label":"5h","used_percent":42},{"label":"7d","used_percent":17}],
        }),
    )
    .await;
    terminal
        .until("ChatGPT quota windows", |pty| {
            pty.screen.text("chrome", "5h 58% left / 7d 83% left")
                && !pty.screen.text("chrome", "$12.34")
                && !pty.screen.text("chrome", "ChatGPT plan")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn interactive_usage_command_shows_provider_limits() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    // Clear the key retained from the VGE probe before entering the command.
    terminal.send(b"\x7f/usage\r").await;
    let request = expect_cli_request(&mut peer, "account.usage").await;
    assert_eq!(request["params"]["days"], 7);
    reply_to_cli(
        &mut peer,
        &request,
        json!({"days":7,"since":"2026-11-28","accounts":[{
            "account":"api-key:deepseek","auth":"api_key","quota":null,
            "fresh_input":12_000,"cached_input":3_000,"output":4_500,"turns":3,
            "usage":[]
        }]}),
    )
    .await;
    terminal
        .until("usage dialog lists the account", |pty| {
            pty.screen.text("chrome", "Usage and limits")
                && pty.screen.text("chrome", "api-key:deepseek")
                && pty.screen.text("chrome", "(api_key) · current")
                && pty.screen.text("chrome", "fresh 12.0k")
        })
        .await;
    terminal.send(b"\x1b").await;
    terminal
        .until("usage dialog closes", |pty| {
            !pty.screen.text("chrome", "Usage and limits")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn prompt_patches_only_the_text_and_caret_until_wrapping() {
    let env = Env::new();
    let (mut terminal, _peer) = interactive_peer(&env).await;
    let initial = terminal.screen.updates;
    terminal.send("é雪".as_bytes()).await;
    terminal
        .until("insert Unicode", |p| p.screen.text("chrome", "Aé雪"))
        .await;
    assert_eq!(terminal.screen.text_updates, 1);
    assert_eq!(terminal.screen.command_updates, 1);
    terminal.send(b"\x1b[D").await;
    terminal
        .until("move caret", |p| p.screen.command_updates == 2)
        .await;
    assert_eq!(terminal.screen.text_updates, 1);
    terminal.send("\x7fê".as_bytes()).await;
    terminal
        .until("replace inside line", |p| p.screen.text("chrome", "Aê雪"))
        .await;
    assert_eq!(terminal.screen.text_updates, 2);
    assert_eq!(terminal.screen.command_updates, 2);
    assert_eq!(terminal.screen.updates, initial);

    let height = terminal.screen.element("sheet").unwrap().clip[1];
    terminal.send(&[b'x'; 80]).await;
    terminal
        .until("wrap resizes sheet", |p| {
            p.screen.element("sheet").unwrap().clip[1] < height
        })
        .await;
    assert!(terminal.screen.updates > initial);
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn prompt_spaces_anchor_words_to_caret_cells_after_edits() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    let aligned = |pty: &pty::Pty, col: f32, caret: f32| {
        let Some(chrome) = pty.screen.element("chrome") else {
            return false;
        };
        let Some([x, y]) = chrome.commands.iter().find_map(|draw| match draw {
            pty::Draw::Text { at, text, .. } if text == "A   " => Some(*at),
            _ => None,
        }) else {
            return false;
        };
        // Inspect the actual draw commands. Joining adjacent runs would hide
        // a visible gap if Veter had to reposition midway through a word.
        chrome.commands.iter().any(|draw| {
            matches!(draw, pty::Draw::Text { at, text, .. }
                if text == "postprocessing" && *at == [x + col, y])
        }) && chrome.commands.iter().any(|draw| {
            matches!(draw, pty::Draw::Rect([left, top, 0.14, 0.8])
                if *left == x + caret - 0.07 && *top == y + 0.1)
        })
    };
    terminal.send("   猫    postprocessing".as_bytes()).await;
    terminal
        .until("one uninterrupted word after spaces", |p| {
            aligned(p, 10.0, 24.0)
        })
        .await;
    terminal
        .send(&b"\x1b[D".repeat("postprocessing".len()))
        .await;
    terminal.send(b"\x7f\x7f").await;
    terminal
        .until("delete two spaces", |p| aligned(p, 8.0, 8.0))
        .await;
    terminal.send(b" \r").await;
    let submitted = expect_cli_request(&mut peer, "session.prompt").await;
    assert_eq!(submitted["params"]["text"], "A   猫   postprocessing");
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn interactive_prompt_moves_by_character_word_and_line_with_a_centered_caret() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    terminal
        .send("\x7f\x1b[200~line one\ncaféteria beta gamma\x1b[201~".as_bytes())
        .await;
    let has_caret = |pty: &pty::Pty, column: f32| {
        let Some(chrome) = pty.screen.element("chrome") else {
            return false;
        };
        let Some(([x, y], _)) = pty::text_rows(&chrome.commands)
            .into_iter()
            .find(|(_, text)| text.contains("beta gamma"))
        else {
            return false;
        };
        chrome.commands.iter().any(|draw| {
            matches!(draw, pty::Draw::Rect([left, top, 0.14, 0.8])
                if *left == x + column - 0.07 && *top == y + 0.1)
        })
    };
    terminal
        .until("caret at end", |pty| has_caret(pty, 20.0))
        .await;
    terminal.send(b"\x01").await;
    terminal
        .until("caret at line start", |pty| has_caret(pty, 0.0))
        .await;
    terminal.send(b"[\x1bf").await;
    terminal
        .until("caret after first word", |pty| has_caret(pty, 10.0))
        .await;
    terminal
        .send(b"!\x06?\x02^\x05]\x1b[98;3u+\x01\x02.\r")
        .await;
    let submitted = expect_cli_request(&mut peer, "session.prompt").await;
    assert_eq!(
        submitted["params"]["text"],
        "line one.\n[caféteria! ^?beta +gamma]"
    );
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn contents_filters_headings_and_jumps_with_the_draft_intact() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    let headings: String = (0..35)
        .map(|index| format!("### Section {index:02}\n\n"))
        .collect();
    let filler = "Ordinary transcript line\n\n".repeat(45);
    notify_fixture(
        &mut peer,
        2,
        "user.prompt",
        json!({"text":"Review the diff"}),
    )
    .await;
    notify_fixture(
        &mut peer,
        3,
        "text.delta",
        json!({
            "text": format!("# First response\n\n## Earlier heading\n\n{filler}")
        }),
    )
    .await;
    notify_fixture(
        &mut peer,
        4,
        "tool.started",
        json!({
            "call_id":"call_fixture","name":"fs.read","arguments":{"path":"private-tool-label"}
        }),
    )
    .await;
    notify_fixture(
        &mut peer,
        5,
        "text.delta",
        json!({
            "text": format!("Continuation\n\n{headings}### Exact destination\n\n{filler}End of response")
        }),
    )
    .await;
    terminal
        .until("response tail", |pty| {
            pty.screen.text("sheet", "End of response")
        })
        .await;
    terminal.send(b"\x1b[<0;10;24M T").await;
    terminal
        .until("T remains part of the prompt draft", |pty| {
            pty.screen.text("chrome", "A T")
        })
        .await;
    terminal.send(b"\x14").await;
    terminal
        .until("contents open on the right", |pty| {
            pty.screen
                .element("sheet")
                .is_some_and(|sheet| sheet.clip[0] < 80.0)
                && pty.screen.element("chrome").is_some_and(|chrome| {
                    chrome
                        .commands
                        .iter()
                        .filter(|draw| {
                            matches!(draw, pty::Draw::Text { text, .. }
                        if text.trim_start_matches(['›', ' ']) == "First response")
                        })
                        .count()
                        == 1
                })
                && pty.screen.text("chrome", "Earlier heading")
                && pty.screen.text("chrome", "You: Review the diff")
                && !pty.screen.text("chrome", "Exact destination")
                && !pty.screen.text("chrome", "Continuation")
                && !pty.screen.text("chrome", "private-tool-label")
        })
        .await;
    terminal.send(b"\x1b[B").await;
    terminal
        .until("unselected request keeps its accent color", |pty| {
            pty.screen.element("chrome").is_some_and(|chrome| {
                chrome.commands.iter().any(|draw| {
                    matches!(draw, pty::Draw::Text { text, color, .. }
                if text == "  You: Review the diff" && *color == [53, 99, 94, 255])
                })
            })
        })
        .await;
    terminal.send(b"\x1b[6~\x1b[6~").await;
    terminal
        .until("contents scrolls to later headings", |pty| {
            pty.screen.text("chrome", "Exact destination")
                && !pty.screen.text("chrome", "Earlier heading")
        })
        .await;
    terminal.send(b"exact destination\x1b[A\x1b[B\r").await;
    terminal
        .until("selected heading at the sheet's reading edge", |pty| {
            let heading = pty.screen.element("sheet").is_some_and(|sheet| {
                sheet.commands.iter().any(|draw| {
                    matches!(draw, pty::Draw::Text { at, text, .. }
                if text == "Exact destination" && at[1].abs() < 0.1)
                })
            });
            heading && !pty.screen.text("chrome", "Earlier heading")
        })
        .await;
    terminal
        .until("jump keeps contents open and preserves the draft", |pty| {
            pty.screen
                .element("sheet")
                .is_some_and(|sheet| sheet.clip[0] < 80.0)
                && pty.screen.text("chrome", "Overview")
                && pty.screen.text("chrome", "A T")
        })
        .await;
    terminal.send(b"\x1b[<65;10;12M").await;
    terminal
        .until("wheel over the sheet scrolls after selection", |pty| {
            !pty.screen.text("sheet", "Exact destination")
                && pty.screen.text("sheet", "Ordinary transcript line")
                && pty.screen.text("chrome", "Overview")
        })
        .await;
    terminal.send(b"\t\x15review the diff\r").await;
    terminal
        .until(
            "Tab returns to contents and a request can be selected",
            |pty| {
                pty.screen.text("sheet", "Review the diff")
                    && pty.screen.text("chrome", "You: Review the diff")
            },
        )
        .await;
    terminal.send(b"\x14").await;
    terminal
        .until("Ctrl+T closes contents", |pty| {
            pty.screen
                .element("sheet")
                .is_some_and(|sheet| sheet.clip[0] == 80.0)
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn interactive_sheet_search_reveals_matches_and_preserves_the_draft() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    notify_fixture(
        &mut peer,
        2,
        "user.prompt",
        json!({"text":"Needle before scrollback"}),
    )
    .await;
    let filler = "Ordinary transcript line\n\n".repeat(45);
    let reply = format!("{filler}needle halfway through this block\n\n{filler}End of transcript");
    notify_fixture(&mut peer, 3, "text.delta", json!({"text":reply})).await;
    terminal
        .until("initially following the transcript tail", |pty| {
            pty.screen.text("sheet", "End of transcript")
        })
        .await;
    assert!(!terminal.screen.text("sheet", "Needle before scrollback"));

    terminal.send(b" draft\x1b[D\t\x06absent phrase").await;
    terminal
        .until("unmatched search", |pty| {
            pty.screen.text("chrome", "No matches")
        })
        .await;
    terminal.send(b"\x15needle").await;
    terminal
        .until("first highlighted match", |pty| {
            pty.screen.text("chrome", "Match 1 of 2")
                && pty.screen.text("sheet", "Needle before scrollback")
                && pty
                    .screen
                    .element("sheet")
                    .unwrap()
                    .commands
                    .iter()
                    .any(|draw| matches!(draw, pty::Draw::Rect([_, top, 6.0, 1.0]) if *top >= 0.0))
        })
        .await;
    terminal.send(b"\r").await;
    terminal
        .until("next match inside the long reply", |pty| {
            pty.screen.text("chrome", "Match 2 of 2")
                && pty
                    .screen
                    .text("sheet", "needle halfway through this block")
        })
        .await;
    terminal.resize(64, 18);
    terminal
        .until("match remains visible after reflow", |pty| {
            pty.screen.element("sheet").unwrap().clip == [64.0, 16.0]
                && pty.screen.text("chrome", "Match 2 of 2")
                && pty
                    .screen
                    .text("sheet", "needle halfway through this block")
        })
        .await;
    terminal.send(b"\x1b[A").await;
    terminal
        .until("previous match", |pty| {
            pty.screen.text("chrome", "Match 1 of 2")
                && pty.screen.text("sheet", "Needle before scrollback")
        })
        .await;
    terminal.send(b"\x1b").await;
    terminal
        .until("original draft after search", |pty| {
            pty.screen.text("chrome", "A draft") && !pty.screen.text("chrome", "Match 1 of 2")
        })
        .await;
    terminal.send(b"\tX\r").await;
    let submitted = expect_cli_request(&mut peer, "session.prompt").await;
    assert_eq!(submitted["params"]["text"], "A drafXt");
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn interactive_sheet_uses_pure_scrolling_and_reflows_between_widths() {
    let env = Env::new();
    fs::create_dir_all(env.config.join("paper")).unwrap();
    fs::write(
        env.config.join("paper/config.toml"),
        "[ui]\ncontent_width = 32\n",
    )
    .unwrap();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    let line = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu";
    notify_fixture(
        &mut peer,
        2,
        "user.prompt",
        json!({"text":format!("Entry preview\nHidden paragraph\n{line}")}),
    )
    .await;
    notify_fixture(
        &mut peer,
        3,
        "text.delta",
        json!({"text":"## Reply heading\n\nFull reply content.\n\n```rs\nlet answer = 42;\n```\n"}),
    )
    .await;
    terminal
        .until("wide by default", |pty| {
            pty.screen.text("sheet", line) && pty.screen.text("sheet", "Reply heading")
        })
        .await;

    terminal.send(b"w").await;
    terminal
        .until("w enters prompt text", |pty| {
            pty.screen.text("chrome", "Aw")
        })
        .await;
    terminal.send(b"	").await;
    let sheet = terminal.screen.element("sheet").unwrap();
    let [x, y] = sheet
        .commands
        .iter()
        .find_map(|draw| match draw {
            pty::Draw::Text { at, text, .. } if text == "Reply heading" => Some(*at),
            _ => None,
        })
        .unwrap();
    let click = format!("\x1b[<0;{};{}M", x as u16 + 1, y.round() as u16 + 1);
    terminal.send(click.as_bytes()).await;
    terminal.send(b"\rcCilr").await;
    terminal
        .until(
            "block actions stay disabled without changing content",
            |pty| {
                pty.screen.text("sheet", "Full reply content.")
                    && pty.screen.text("sheet", "Hidden paragraph")
                    && !pty.screen.text("chrome", "Open link")
                    && !pty.screen.element("sheet").unwrap().commands.iter().any(
                        |draw| matches!(draw, pty::Draw::Rect([_, _, width, _]) if *width == 0.16),
                    )
            },
        )
        .await;

    terminal.send(b"Full reply content.").await;
    terminal
        .until("search still finds sheet content", |pty| {
            pty.screen.text("chrome", "Match 1 of 1")
                && pty.screen.text("sheet", "Full reply content.")
        })
        .await;
    terminal.send(b"").await;
    terminal.send(b"w").await;
    terminal
        .until("configured narrow reading column", |pty| {
            pty.screen.element("sheet").unwrap().commands.iter().any(|draw| {
                matches!(draw, pty::Draw::Text { at: [25.0, _], text, .. } if text == "alpha beta gamma delta epsilon")
            })
        })
        .await;
    terminal.send(b"w").await;
    terminal
        .until("restored wide layout", |pty| pty.screen.text("sheet", line))
        .await;
    terminal.resize(60, 24);
    terminal
        .until("wide layout reflows when pane resizes", |pty| {
            pty.screen.element("sheet").unwrap().commands.iter().any(|draw| {
                matches!(draw, pty::Draw::Text { at: [6.0, _], text, .. } if text == "alpha beta gamma delta epsilon zeta eta theta")
            }) && pty.screen.text("chrome", "Aw")
        })
        .await;

    terminal.send(b"").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn interactive_pending_cancel_rejected_draft_gap_and_cleanup() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    assert_eq!(
        terminal.screen.element("sheet").unwrap().clip,
        [80.0, 21.05]
    );
    assert_eq!(terminal.screen.element("sheet").unwrap().order, 0);
    assert_eq!(terminal.screen.element("chrome").unwrap().order, 1);

    terminal.send(b"\x1b[200~").await;
    terminal.send("猫\r\n雪".as_bytes()).await;
    terminal.send(b"\x1b[201~\x1b[13;2uok\r\r\x1b").await;
    let prompt = expect_cli_request(&mut peer, "session.prompt").await;
    assert_eq!(prompt["params"]["text"], "A猫\n雪\nok");
    terminal
        .until("cancel requested before acknowledgement", |pty| {
            pty.screen.text("chrome", "Cancelling")
        })
        .await;
    notify_fixture(&mut peer, 2, "user.prompt", json!({"text":"A猫\n雪\nok"})).await;
    notify_fixture(&mut peer, 3, "turn.started", json!({})).await;
    let code = "\tlet proof = \"雪\";  \n";
    notify_fixture(
        &mut peer,
        4,
        "text.delta",
        json!({"text":format!("# Partial\n\n```rust\n{code}```")}),
    )
    .await;
    reply_to_cli(&mut peer, &prompt, json!({"turn_id":"turn_fixture"})).await;
    let cancel = expect_cli_request(&mut peer, "session.cancel").await;
    assert_eq!(
        cancel["params"],
        json!({"session_id":"ses_fixture","turn_id":"turn_fixture"})
    );
    reply_to_cli(&mut peer, &cancel, json!({"cancelled":true})).await;
    notify_fixture(&mut peer, 5, "session.status", json!({"status":"idle"})).await;
    terminal
        .until("partial assistant reply", |pty| {
            pty.screen.text("sheet", "Partial")
        })
        .await;
    let previous_updates = terminal.screen.updates;
    let burst = (6..=105)
        .map(|sequence| {
            let text = match sequence {
                6 => "\n\n",
                105 => " batch-end",
                _ => "x",
            };
            let frame = rpc::notification(
                "session.event",
                json!({
                    "v":1, "seq":sequence, "at":"2026-11-28T12:00:00Z", "session_id":"ses_fixture",
                    "turn_id":"turn_fixture","type":"text.delta","data":{"text":text}
                }),
            );
            format!("{frame}\n")
        })
        .collect::<String>();
    peer.get_mut().write_all(burst.as_bytes()).await.unwrap();
    terminal
        .until("batched reply", |pty| pty.screen.text("sheet", "batch-end"))
        .await;
    assert_eq!(terminal.screen.updates - previous_updates, 1);

    terminal.send(b"After cancellation\r").await;
    let queued = expect_cli_request(&mut peer, "session.prompt").await;
    assert_eq!(queued["params"]["queue_if_busy"], true);
    reply_to_cli(&mut peer, &queued, json!({"queued":true})).await;
    terminal
        .until("queued while cancellation finishes", |pty| {
            pty.screen.text("chrome", "Message queued")
        })
        .await;
    notify_fixture(
        &mut peer,
        106,
        "turn.failed",
        json!({"outcome":"cancelled","interrupted":true,"message":"Turn interrupted"}),
    )
    .await;
    terminal
        .until("cancelled turn returns to idle", |pty| {
            pty.screen.text("chrome", "Ready") && pty.screen.text("sheet", "interrupted")
        })
        .await;
    assert!(terminal.screen.text("sheet", "Partial"));
    terminal.send(b"Retry me\r").await;
    let retry = expect_cli_request(&mut peer, "session.prompt").await;
    assert_eq!(retry["params"]["text"], "Retry me");
    let busy = rpc::response(
        retry["id"].clone(),
        Err(rpc::RpcError::new(-32002, "Session is busy")),
    );
    peer.get_mut()
        .write_all(format!("{busy}\n").as_bytes())
        .await
        .unwrap();
    terminal
        .until("error retains draft", |pty| {
            pty.screen.text("chrome", "Session is busy") && pty.screen.text("chrome", "Retry me")
        })
        .await;
    terminal.send(b"\r").await;
    let retry = expect_cli_request(&mut peer, "session.prompt").await;
    assert_eq!(retry["params"]["text"], "Retry me");

    notify_fixture(
        &mut peer,
        108,
        "text.delta",
        json!({"text":"out of sequence"}),
    )
    .await;
    terminal
        .until("session sequence gap", |pty| {
            pty.screen.text("chrome", "sequence gap")
        })
        .await;
    assert!(!terminal.screen.text("sheet", "out of sequence"));
    assert!(peer.fill_buf().await.unwrap().is_empty());
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn interactive_probe_timeout_and_signal_restore_terminal() {
    let env = Env::new();
    let mut unsupported = pty::Pty::spawn(env.command(cli_binary()), 80, 24);
    unsupported
        .until("unsupported terminal probe", |pty| pty.screen.probes == 1)
        .await;
    let outcome = output(unsupported.child.take().unwrap()).await;
    assert_eq!(outcome.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&outcome.stderr).contains("paper -p"));
    assert!(unsupported.screen.elements.is_empty());
    assert!(!unsupported.contains_raw(b"\x1b[?1049h"));
    assert!(!env.socket().exists());
    unsupported.restored();

    let (mut interrupted, peer) = interactive_peer(&env).await;
    drop(peer);
    interrupted
        .until("daemon socket closed", |pty| {
            pty.screen.text("chrome", "Disconnected")
        })
        .await;
    signal(interrupted.process(), libc::SIGTERM);
    interrupted
        .until("SIGTERM terminal cleanup", |pty| {
            pty.contains_raw(b"\x1b[?25h")
        })
        .await;
    assert!(interrupted.screen.elements.is_empty());
    assert!(interrupted.contains_raw(b"\x1b[?1049l"));
    let outcome = output(interrupted.child.take().unwrap()).await;
    assert_eq!(outcome.status.code(), Some(143));
    interrupted.restored();
}

#[tokio::test]
async fn active_agents_share_the_counter_group_and_overview() {
    let env = Env::new();
    let sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let daemon = env
        .daemon(&format!("http://{}/v1/", sink.local_addr().unwrap()))
        .await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let id = rpc
        .call("session.create", json!({"cwd":env.cwd,"name":"work"}))
        .await["result"]["session_id"]
        .clone();
    let mut command = env.command(cli_binary());
    command.args(["attach", "work"]);
    let mut terminal = pty::Pty::spawn(command, 120, 30);
    terminal.probe(b"").await;
    terminal
        .until("initial sheet", |pty| pty.screen.text("chrome", "Ready"))
        .await;
    let child = rpc
        .call(
            "agent.spawn",
            json!({"session_id":id,"operation_id":"review","prompt":"Review changes","tools":[]}),
        )
        .await;
    assert!(child["result"]["session_id"].is_string(), "{child}");
    rpc.call(
        "shell.monitor",
        json!({"session_id":id,"action":"start","name":"watch","command":"exec sleep 60"}),
    )
    .await;
    rpc.call(
        "schedule.create",
        json!({"session_id":id,"kind":"cron","cron":"0 0 1 1 *","timezone":"UTC","prompt":"Check"}),
    )
    .await;
    terminal
        .until("activity group", |pty| {
            pty.screen.text("chrome", "1 agent | 1 monitor | 1 cron")
        })
        .await;
    assert!(terminal
        .screen
        .element("chrome")
        .unwrap()
        .commands
        .iter()
        .any(
            |draw| matches!(draw, pty::Draw::Text { at, align: 2, text, .. }
            if text == "1 agent | 1 monitor | 1 cron" && *at == [118.0, 29.0])
        ));
    terminal.send(b"\x14").await;
    terminal
        .until("agent in Overview", |pty| {
            pty.screen.text("chrome", "Agent · Review changes")
        })
        .await;
    terminal.send(b"\x14").await;
    terminal.send(b"/new empty\r").await;
    terminal
        .until("clear activity on switch", |pty| {
            pty.screen.text("chrome", "Ready")
                && !pty.screen.text("chrome", "1 agent")
                && !pty.screen.text("chrome", "1 monitor")
        })
        .await;
    terminal.send(b"/quit\r").await;
    verify_pty_exit(terminal).await;
    stop(daemon).await;
}

#[tokio::test]
async fn active_monitor_count_survives_reopen_and_clears_after_the_last_monitor() {
    let cli = cli_binary();
    let env = Env::new();
    let daemon = env.daemon("http://127.0.0.1:1/v1/").await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let session = rpc
        .call("session.create", json!({"cwd":env.cwd,"name":"counts"}))
        .await["result"]["session_id"]
        .clone();
    let open = || {
        let mut command = env.command(cli);
        command.args(["attach", "counts"]);
        pty::Pty::spawn(command, 100, 24)
    };
    let mut first = open();
    first.probe(b"").await;
    first
        .until("initial sheet", |pty| pty.screen.text("chrome", "Ready"))
        .await;
    for (name, command) in [
        ("first", "while [ ! -f done ]; do sleep .05; done"),
        ("second", "exec sleep 60"),
    ] {
        let started = rpc
            .call(
                "shell.monitor",
                json!({"session_id":session,"action":"start","name":name,"command":command}),
            )
            .await;
        assert!(started["result"]["id"].is_string(), "{started:?}");
    }
    first
        .until("two active monitors on idle sheet", |pty| {
            pty.screen.text("chrome", "2 monitors")
        })
        .await;
    first.send(b"/quit\r").await;
    verify_pty_exit(first).await;
    let mut resumed = open();
    resumed.probe(b"").await;
    resumed
        .until("two active monitors on reopened sheet", |pty| {
            pty.screen.text("chrome", "2 monitors")
        })
        .await;
    fs::write(env.cwd.join("done"), "").unwrap();
    resumed
        .until("one remaining active monitor", |pty| {
            pty.screen.text("chrome", "1 monitor")
        })
        .await;
    let list = rpc
        .call(
            "shell.monitor",
            json!({"session_id":session,"action":"list"}),
        )
        .await;
    let second = list["result"]["monitors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["name"] == "second")
        .unwrap();
    let cancel = rpc
        .call(
            "shell.monitor",
            json!({"session_id":session,"action":"cancel","id":second["id"]}),
        )
        .await;
    assert_eq!(cancel["result"]["cancelled"], true);
    resumed
        .until("no active monitor count", |pty| {
            pty.screen.text("sheet", "second · Cancelled")
                && !pty.screen.text("chrome", "1 monitor")
        })
        .await;
    resumed.send(b"/quit\r").await;
    verify_pty_exit(resumed).await;
    stop(daemon).await;
}

#[tokio::test]
async fn background_tasks_show_progress_and_terminal_status() {
    let cli = cli_binary();
    let env = Env::new();
    let daemon = env.daemon("http://127.0.0.1:1/v1/").await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let session = rpc
        .call("session.create", json!({"cwd":env.cwd,"name":"work"}))
        .await["result"]["session_id"]
        .clone();
    let mut command = env.command(cli);
    command.args(["attach", "work"]);
    let mut terminal = pty::Pty::spawn(command, 124, 36);
    terminal.probe(b"").await;
    terminal
        .until("task sheet ready", |pty| pty.screen.text("chrome", "Ready"))
        .await;
    let known = rpc.call("shell.monitor", json!({
        "session_id":session,"action":"start","name":"Known download",
        "command":r#"printf '%s\n' 'PAPER_PROGRESS {"bytes":30,"total":100}'; echo known.log; while [ ! -f done-known ]; do sleep .05; done; printf '%s\n' 'PAPER_PROGRESS {"bytes":100,"total":100}'"#
    })).await["result"]["id"].as_str().unwrap().to_owned();
    let _unknown = rpc.call("shell.monitor", json!({
        "session_id":session,"action":"start","name":"Unknown download",
        "command":r#"printf '%s\n' 'PAPER_PROGRESS {"bytes":42}'; echo unknown.log; while [ ! -f done-unknown ]; do sleep .05; done; exit 7"#
    })).await["result"]["id"].as_str().unwrap().to_owned();
    let build = rpc.call("shell.monitor", json!({
        "session_id":session,"action":"start","name":"Build job",
        "command":r#"i=0; while [ "$i" -lt 600 ]; do echo "recent-build-$i"; i=$((i + 1)); done; while [ ! -f done-build ]; do sleep .05; done"#
    })).await["result"]["id"].as_str().unwrap().to_owned();

    terminal.send(b"/tasks\r").await;
    terminal
        .until("live task list with known and unknown totals", |pty| {
            pty.screen.text("chrome", "Background tasks")
                && pty.screen.text("chrome", "Known download")
                && pty.screen.text("chrome", "Unknown download")
                && pty.screen.text("chrome", "30%")
                && pty.screen.text("chrome", "42 bytes")
                && pty.screen.text("chrome", "Build job")
        })
        .await;
    terminal.send(b"\x1b[B\x1b[B\r").await;
    terminal
        .until(
            "build inspector shows recent output beyond transcript cap",
            |pty| {
                pty.screen.text("chrome", "Build job")
                    && pty.screen.text("chrome", "recent-build-599")
            },
        )
        .await;
    terminal.send(b"\x1b").await;
    terminal
        .until("back to task list", |pty| {
            pty.screen.text("chrome", "Background tasks")
        })
        .await;

    fs::write(env.cwd.join("done-known"), "").unwrap();
    terminal
        .until("only the known download finished", |pty| {
            pty.screen.text("chrome", "Completed") && pty.screen.text("chrome", "42 bytes")
        })
        .await;
    fs::write(env.cwd.join("done-unknown"), "").unwrap();
    terminal
        .until("failure status visible in list", |pty| {
            pty.screen.text("chrome", "Failed · exit 7")
        })
        .await;
    let cancel = rpc
        .call(
            "shell.monitor",
            json!({"session_id":session,"action":"cancel","id":build}),
        )
        .await;
    assert_eq!(cancel["result"]["cancelled"], true);
    terminal
        .until("cancelled task visible", |pty| {
            pty.screen.text("chrome", "Cancelled")
        })
        .await;
    terminal.send(b"\x1b").await;
    terminal
        .until("task panel closed", |pty| {
            pty.screen.text("chrome", "Ready")
        })
        .await;
    terminal.send(b"/quit\r").await;
    verify_pty_exit(terminal).await;

    let inspection = rpc
        .call(
            "shell.monitor",
            json!({"session_id":session,"action":"inspect","id":known}),
        )
        .await;
    assert_eq!(inspection["result"]["task"]["progress"]["bytes"], 100);
    assert_eq!(inspection["result"]["output"][0]["text"], "known.log");
    stop(daemon).await;
}

#[tokio::test]
async fn fragmented_history_keeps_the_sheet_filled_on_attach_scroll_and_live_updates() {
    let env = Env::new();
    let id = paper_core::ids::SessionId("ses_fragmented_history".into());
    let mut journal = paper_session::Journal::create(&env.paper_state(), id.clone()).unwrap();
    journal
        .append(
            None,
            Event::SessionCreated {
                cwd: env.cwd.to_string_lossy().into_owned(),
                model: "deepseek-flash".into(),
                route: None,
            },
        )
        .unwrap();
    for i in 0..45 {
        let turn = Some(paper_core::ids::TurnId(format!("turn_frag_{i}")));
        journal
            .append(
                turn.clone(),
                Event::UserPrompt {
                    text: format!("Prompt {i:02}"),
                },
            )
            .unwrap();
        journal.append(turn.clone(), Event::TurnStarted {}).unwrap();
        journal
            .append(
                turn.clone(),
                Event::TextDelta {
                    text: format!("Reply {i:02} "),
                },
            )
            .unwrap();
        if i < 4 {
            for _ in 0..if i == 0 { 43_000 } else { 384 } {
                journal
                    .append(
                        turn.clone(),
                        Event::ReasoningDelta {
                            text: "thinking ".into(),
                        },
                    )
                    .unwrap();
            }
        }
        // Many provider deltas can occupy only a handful of screen rows.
        if i >= 40 {
            for _ in 0..160 {
                journal
                    .append(turn.clone(), Event::TextDelta { text: "x".into() })
                    .unwrap();
            }
        }
        journal
            .append(
                turn,
                Event::TurnCompleted(paper_core::event::Terminal {
                    outcome: paper_core::event::Outcome::Success,
                    failure: None,
                    interrupted: false,
                    message: None,
                }),
            )
            .unwrap();
    }
    drop(journal);

    let stream = choice(json!({"content":"new reply "}), None)
        + &choice(json!({"content":"y"}), None).repeat(300)
        + &choice(json!({"content":" FINISHED"}), None)
        + &done("stop");
    let (url, _requests) = mock(vec![Response::Stream(stream)]).await;
    let daemon = env.daemon(&url).await;
    let mut command = env.command(cli_binary());
    command.args(["attach", &id.0]);
    let mut terminal = pty::Pty::spawn(command, 100, 26);
    terminal.probe(b"").await;
    terminal
        .until("context above the fragmented tail", |p| {
            p.screen.text("sheet", "Prompt 43") && p.screen.text("sheet", "Reply 44")
        })
        .await;
    terminal.send(b"\x14\x1b[200~Prompt 00\x1b[201~").await;
    terminal
        .until(
            "contents finds a user request in an earlier history window",
            |pty| pty.screen.text("chrome", "› You: Prompt 00"),
        )
        .await;
    terminal.send(b"\r").await;
    terminal
        .until("contents jumps to the earlier request", |pty| {
            pty.screen.text("sheet", "Prompt 00")
        })
        .await;
    terminal.send(b"\x14").await;
    terminal
        .until("contents closed at the historical request", |pty| {
            pty.screen.text("sheet", "Prompt 00")
                && pty
                    .screen
                    .element("sheet")
                    .is_some_and(|sheet| sheet.clip[0] == 100.0)
        })
        .await;
    terminal
        .until("later replies load without scrolling", |pty| {
            pty.screen.text("sheet", "Prompt 00") && pty.screen.text("sheet", "Reply 02")
        })
        .await;
    terminal.send(b"\x1b[<65;10;12M").await;
    terminal
        .until("one wheel step advances after closing contents", |pty| {
            !pty.screen.text("sheet", "Prompt 00")
                && pty.screen.element("sheet").is_some_and(|sheet| {
                    sheet.commands.iter().any(|draw| {
                        matches!(draw, pty::Draw::Text { text, .. }
                if text.starts_with("Reply ") && text != "Reply 00")
                    })
                })
        })
        .await;
    terminal.send(b"G\t").await;
    terminal
        .until("tail and prompt restored", |pty| {
            pty.screen.text("sheet", "Reply 44") && pty.screen.text("chrome", "Write a prompt")
        })
        .await;
    terminal.send(b"continue\r").await;
    terminal
        .until("streaming past the trim threshold preserves context", |p| {
            p.screen.text("sheet", "FINISHED") && p.screen.text("sheet", "Prompt 44")
        })
        .await;
    terminal.send(b"\t\x1b[5~").await;
    terminal
        .until(
            "approaching the window edge prefetches older history",
            |p| {
                (0..40).any(|i| {
                    p.screen.text("sheet", &format!("Prompt {i:02}"))
                        && p.screen.text("sheet", &format!("Prompt {:02}", i + 2))
                })
            },
        )
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
    stop(daemon).await;
}

#[tokio::test]
async fn interactive_pages_image_history_and_searches_older_windows() {
    let cli = cli_binary();
    let env = Env::new();
    let id = paper_core::ids::SessionId("ses_image_windows".into());
    let mut journal = paper_session::Journal::create(&env.paper_state(), id.clone()).unwrap();
    let artifacts = journal.directory().join("artifacts");
    fs::create_dir(&artifacts).unwrap();
    journal
        .append(
            None,
            Event::SessionCreated {
                cwd: env.cwd.to_string_lossy().into_owned(),
                model: "deepseek-flash".into(),
                route: None,
            },
        )
        .unwrap();
    for i in 0..96 {
        let turn = Some(paper_core::ids::TurnId(format!("turn_window_{i}")));
        journal
            .append(
                turn.clone(),
                Event::UserPrompt {
                    text: format!("Image history entry {i:03}"),
                },
            )
            .unwrap();
        journal.append(turn.clone(), Event::TurnStarted {}).unwrap();
        let mut text = format!("Image history response {i:03}");
        if i == 0 || i == 92 {
            text.push_str(" · Cross-window needle");
        }
        let image = (i % 4 == 0).then(|| {
            let name = format!("{i:064x}");
            let image =
                image::RgbaImage::from_pixel(768, 512, image::Rgba([i as u8, 24, 144, 255]));
            image
                .save_with_format(artifacts.join(&name), image::ImageFormat::Png)
                .unwrap();
            let source = format!("/tmp/paper-fixture-missing-{i}.png");
            text.push_str(&format!("\n\n![Image {i:03}]({source})"));
            (source, format!("artifacts/{name}"))
        });
        let delta = journal
            .append(turn.clone(), Event::TextDelta { text })
            .unwrap();
        if let Some((source, path)) = image {
            journal
                .append(
                    turn.clone(),
                    Event::ImageArtifact {
                        first_text_seq: delta.seq,
                        source,
                        path,
                    },
                )
                .unwrap();
        }
        journal
            .append(
                turn,
                Event::TurnCompleted(paper_core::event::Terminal {
                    outcome: paper_core::event::Outcome::Success,
                    failure: None,
                    interrupted: false,
                    message: None,
                }),
            )
            .unwrap();
    }
    let watermark = journal.watermark();
    drop(journal);
    let daemon = env.daemon("http://127.0.0.1:1/v1/").await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let snapshot = rpc
        .call(
            "session.attach",
            json!({
                "session_id":id, "format":1, "tail":paper_core::rpc::HISTORY_WINDOW,
            }),
        )
        .await;
    assert_eq!(
        snapshot["result"]["after"],
        watermark - paper_core::rpc::HISTORY_WINDOW
    );
    let token = &snapshot["result"]["cursor_token"];
    let historical = rpc
        .call(
            "session.history",
            json!({
                "session_id":id, "after":0, "through":4, "cursor_token":token,
            }),
        )
        .await;
    let trailing = &historical["result"]["images"][0];
    assert_eq!(trailing[0], 4);
    assert_eq!(trailing[2], format!("artifacts/{:064x}", 0));

    let mut command = env.command(cli);
    command.args(["attach", &id.0]);
    let mut terminal = pty::Pty::spawn(command, 100, 26);
    terminal.probe(b"").await;
    terminal
        .until("latest history", |pty| {
            pty.screen.text("sheet", "Image history response 095")
        })
        .await;
    assert!(!terminal.screen.text("sheet", "Image history response 000"));
    terminal.send(b"draft\t\x06cross-window needle").await;
    terminal
        .until("latest search match", |pty| {
            pty.screen.text("chrome", "Match 1 of 1")
                && pty.screen.text("sheet", "Cross-window needle")
        })
        .await;
    terminal.send(b"\x1b[A").await;
    terminal
        .until("search loaded the earliest matching window", |pty| {
            pty.screen.text("sheet", "Image history response 000")
                && pty.screen.text("sheet", "Cross-window needle")
        })
        .await;
    terminal.send(b"\x1b").await;
    terminal
        .until("draft preserved", |pty| pty.screen.text("chrome", "draft"))
        .await;
    terminal.send(b"\x1b[H").await;
    terminal
        .until("oldest image uploaded", |pty| {
            pty.screen.text("sheet", "Image history response 000")
                && pty
                    .screen
                    .element("sheet")
                    .unwrap()
                    .commands
                    .iter()
                    .any(|draw| matches!(draw, pty::Draw::Image { .. }))
        })
        .await;
    terminal.send(b"\x1b[F").await;
    terminal
        .until("returned to latest history", |pty| {
            pty.screen.text("sheet", "Image history response 095")
        })
        .await;
    terminal.send(b"\x1b[H").await;
    terminal
        .until("oldest history reloaded and image displayed again", |pty| {
            pty.screen.text("sheet", "Image history response 000")
                && pty
                    .screen
                    .element("sheet")
                    .unwrap()
                    .commands
                    .iter()
                    .any(|draw| matches!(draw, pty::Draw::Image { .. }))
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
    stop(daemon).await;
}

#[tokio::test]
async fn interactive_image_artifacts_survive_restart_and_redisplay_after_scrolling() {
    let cli = cli_binary();
    let env = Env::new();
    let temporary = env._root.path().join("temporary");
    fs::create_dir(&temporary).unwrap();
    let source = temporary.join("generated image.png");
    let png = include_bytes!("../fixtures/tiny.png");
    fs::write(&source, png).unwrap();
    let markdown = format!(
        "![Durable preview](<{}>)\n\n{}\n\nEnd of image history",
        source.display(),
        "Unrelated transcript line.\n\n".repeat(45)
    );
    let (url, fixture) = mock(vec![Response::Stream(
        choice(json!({"content":markdown}), None) + &done("stop"),
    )])
    .await;
    let daemon = env.daemon(&url).await;
    let result = output(
        env.command(cli)
            .args(["--name", "generated", "-p", "Show the generated image"])
            .spawn()
            .unwrap(),
    )
    .await;
    assert!(result.status.success(), "{result:?}");
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let session = rpc
        .call("session.resolve", json!({"session_id":"generated"}))
        .await["result"]["id"]
        .clone();
    let journal = super::m3::journal_path(&env, &session);
    let records: Vec<Record> = fs::read_to_string(&journal)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let artifact = records
        .iter()
        .find_map(|record| match &record.event {
            Event::ImageArtifact {
                path,
                source: original,
                ..
            } if original == source.to_str().unwrap() => {
                Some(paper_core::artifact::relative_path(path).unwrap())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(
        fs::read(journal.parent().unwrap().join(artifact)).unwrap(),
        png
    );

    let fork = rpc
        .call(
            "session.fork",
            json!({"source_id":session,"through_seq":records.last().unwrap().seq}),
        )
        .await;
    let fork_id = fork["result"]["session_id"].as_str().unwrap();
    assert_eq!(
        fs::read(
            env.paper_state()
                .join("sessions")
                .join(fork_id)
                .join(artifact)
        )
        .unwrap(),
        png
    );

    let open = |id: &str| {
        let mut command = env.command(cli);
        command.args(["attach", id]);
        pty::Pty::spawn(command, 100, 24)
    };
    let has_image = |pty: &pty::Pty| {
        pty.screen.element("sheet").is_some_and(|sheet| {
            sheet
                .commands
                .iter()
                .any(|draw| matches!(draw, pty::Draw::Image { .. }))
        })
    };
    let mut first = open("generated");
    first.probe(b"").await;
    first
        .until("initial end of image history", |pty| {
            pty.screen.text("sheet", "End of image history")
        })
        .await;
    first.send(b"\t\x1b[H").await;
    first.until("image preview before restart", has_image).await;
    first.send(b"\x03\x03").await;
    verify_pty_exit(first).await;
    stop(daemon).await;
    fs::remove_file(&source).unwrap();

    let daemon = env.daemon(&url).await;
    for id in ["generated", fork_id] {
        let mut terminal = open(id);
        terminal.probe(b"").await;
        terminal
            .until("resumed at the end", |pty| {
                pty.screen.text("sheet", "End of image history")
            })
            .await;
        terminal.send(b"\t\x1b[H").await;
        terminal
            .until("image preview loaded from session storage", has_image)
            .await;
        terminal.send(b"\x1b[F").await;
        terminal
            .until("scrolled beyond the image", |pty| {
                pty.screen.text("sheet", "End of image history") && !has_image(pty)
            })
            .await;
        terminal.send(b"\x1b[H").await;
        terminal.until("image preview redisplayed", has_image).await;
        assert_eq!(terminal.screen.total_uploads, 1);
        terminal.send(b"\x03\x03").await;
        verify_pty_exit(terminal).await;
    }
    fixture.await.unwrap();
    stop(daemon).await;
}

#[tokio::test]
async fn interactive_real_binaries_render_tools_markdown_and_detach() {
    let env = Env::new();
    fs::write(
        env.cwd.join("tiny.png"),
        include_bytes!("../fixtures/tiny.png"),
    )
    .unwrap();
    fs::write(env.cwd.join("bad.png"), b"invalid PNG").unwrap();
    let first = tool("read", "fs_read", json!({"path":"note.txt"}));
    let final_reply = "# Report\n\n| File | Lines |\n| --- | ---: |\n| note.txt | 42 |\n\n```sh\necho ready\n```\n\n![tiny](tiny.png) ![missing](bad.png)\n\nHello\x1b[31m";
    let (release, wait) = tokio::sync::oneshot::channel();
    let (url, mock) = mock(vec![
        Response::Stream(first),
        Response::Stream(tool(
            "edit",
            "fs_edit",
            json!({
                "path":"note.txt","old_string":"draft","new_string":"ready"
            }),
        )),
        Response::Stream(tool(
            "check",
            "shell_run",
            json!({"command":format!("test \"$(cat note.txt)\" = ready # {TEST_KEY}")}),
        )),
        Response::Stream(choice(json!({"content":final_reply}), None) + &done("stop")),
        Response::Delayed(
            choice(json!({"content":"Still working"}), None),
            choice(json!({"content":" after detach."}), None) + &done("stop"),
            wait,
        ),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let config = env.config.join("paper/config.toml");
    let mut contents = fs::read_to_string(&config).unwrap();
    contents.push_str("\n[ui]\ntheme = 'dark'\ncontent_width = 64\n");
    fs::write(config, contents).unwrap();
    let mut command = env.command(cli_binary());
    command.arg("--cwd").arg(&env.cwd);
    command.env_remove("M0_FIXTURE_KEY");
    let mut terminal = pty::Pty::spawn(command, 80, 30);
    terminal.probe(b"").await;
    terminal
        .until("empty composer", |pty| {
            pty.screen.text("chrome", "Ready") && pty.screen.text("chrome", "Write a prompt")
        })
        .await;
    let panel = terminal.screen.element("chrome").unwrap();
    assert_eq!(
        panel
            .commands
            .iter()
            .filter(|draw| matches!(draw, pty::Draw::Text { .. }))
            .count(),
        2
    );

    terminal.send(b"Read and update @no\t").await;
    terminal
        .until("file completion", |pty| {
            pty.screen.text("chrome", "@note.txt")
        })
        .await;
    terminal.send(b"\r").await;
    terminal
        .until("rendered transcript and image", |pty| {
            pty.screen.text("sheet", "Report")
                && pty.screen.text("sheet", "missing")
                && pty
                    .screen
                    .element("sheet")
                    .unwrap()
                    .commands
                    .iter()
                    .any(|draw| matches!(draw, pty::Draw::Image { .. }))
                && pty.screen.text("chrome", "12 tokens")
        })
        .await;
    let screen = terminal.screen.element("sheet").unwrap();
    assert_eq!(screen.clip, [80.0, 27.05]);
    assert!(screen
        .commands
        .iter()
        .any(|command| matches!(command, pty::Draw::Text {
        text, color: [235, 222, 201, 255], scale, ..
    } if text == "Report" && *scale == 1.8)));
    let table_x = |label: &str| {
        screen
            .commands
            .iter()
            .find_map(|command| match command {
                pty::Draw::Text {
                    text, align: 0, at, ..
                } if text == label => Some(at[0]),
                _ => None,
            })
            .expect("left-aligned table cell")
    };
    assert_eq!(table_x("42"), table_x("Lines"));
    assert_eq!(table_x("note.txt"), table_x("File"));
    assert!(screen
        .commands
        .iter()
        .any(|command| matches!(command, pty::Draw::Image {
        id, bounds: [_, _, 2.0, 1.0]
    } if id.starts_with(terminal.screen.prefix.as_ref().unwrap()))));
    assert!(!terminal.contains_raw(b"\x1b[31m"));
    replay_veter("visible", &terminal.raw);
    assert_eq!(
        fs::read_to_string(env.cwd.join("note.txt")).unwrap(),
        "ready\n"
    );
    let (records, _) = env.journal().await;
    assert!(records
        .windows(2)
        .all(|pair| pair[0].seq + 1 == pair[1].seq));
    let tools = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ToolStarted { call_id, .. } => Some(call_id.0.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(tools, ["read", "edit", "check"]);
    assert_eq!(text(&records), final_reply);

    terminal.send(b"\tg").await;
    terminal
        .until("top of transcript", |pty| {
            pty.screen.text("sheet", "@note.txt")
        })
        .await;
    terminal.send(b"\r").await;
    terminal
        .until("tool summary remains without an inspector", |pty| {
            pty.screen
                .text("sheet", "Read 1 file, edited 1 file, ran 1 shell command")
                && !pty.screen.text("chrome", "Tool call inspector")
        })
        .await;
    assert!(!terminal.contains_raw(TEST_KEY.as_bytes()));
    let reanchors = terminal.screen.element("sheet").unwrap().reanchors;
    terminal.resize(112, 40);
    terminal
        .until("maximized pane while idle", |pty| {
            pty.screen.element("sheet").unwrap().clip == [112.0, 37.05]
                && pty.screen.element("chrome").unwrap().clip == [112.0, 40.0]
                && pty.screen.element("sheet").unwrap().reanchors > reanchors
                && pty.screen.element("chrome").unwrap().reanchors > reanchors
        })
        .await;
    terminal.resize(65, 19);
    terminal
        .until("resized clip", |pty| {
            pty.screen.element("sheet").unwrap().clip == [65.0, 16.05]
        })
        .await;
    terminal.send(b"G\t\x1b[A").await;
    terminal
        .until("prompt history", |pty| {
            pty.screen.text("chrome", "@note.txt")
        })
        .await;
    terminal.send(b"\x1b[Bsecond turn\r").await;
    terminal
        .until("live second turn", |pty| {
            pty.screen.text("sheet", "Still") && pty.screen.text("sheet", "Responding…")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
    release.send(()).unwrap();
    timeout(DEADLINE, async {
        loop {
            let (records, _) = env.journal().await;
            if records
                .iter()
                .filter(|record| matches!(record.event, Event::TurnCompleted(_)))
                .count()
                == 2
            {
                assert!(text(&records).ends_with("Still working after detach."));
                let mut turns = records.iter().filter(|r| {
                    matches!(
                        r.event,
                        Event::UserPrompt { .. } | Event::PromptAccepted { .. }
                    )
                });
                assert_ne!(turns.next().unwrap().turn_id, turns.next().unwrap().turn_id);
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let requests = mock.await.unwrap();
    assert_eq!(requests.len(), 5);
    stop(daemon).await;
}

#[tokio::test]
async fn interactive_resume_picker_confirms_and_deletes_a_saved_session() {
    let cli = cli_binary();
    let env = Env::new();
    let daemon = env.daemon("http://127.0.0.1:1/v1/").await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let keep = rpc
        .call(
            "session.create",
            json!({"cwd":env.cwd,"name":"Keep this sheet"}),
        )
        .await;
    let keep_id = keep["result"]["session_id"].as_str().unwrap();
    let mut command = env.command(cli);
    command.args(["attach", keep_id]);
    let mut terminal = pty::Pty::spawn(command, 100, 24);
    terminal.probe(b"").await;
    terminal
        .until("attached sheet", |pty| pty.screen.text("chrome", "Ready"))
        .await;

    let target = rpc
        .call(
            "session.create",
            json!({"cwd":env.cwd,"name":"Delete this sheet"}),
        )
        .await;
    let target_id = target["result"]["session_id"].as_str().unwrap();
    let target_dir = env.paper_state().join("sessions").join(target_id);
    terminal.send(b"/resume\r").await;
    terminal
        .until("sessions listed", |pty| {
            pty.screen.text("chrome", "Resume session")
                && pty.screen.text("chrome", "Keep this sheet")
                && pty.screen.text("chrome", "Delete this sheet")
        })
        .await;
    terminal.send(b"\x1b[3~").await;
    terminal
        .until("delete confirmation", |pty| {
            pty.screen.text("chrome", "Delete session?")
                && pty.screen.text("chrome", "Delete this sheet")
                && pty.screen.text("chrome", target_id)
        })
        .await;
    terminal.send(b"\x1b").await;
    terminal
        .until("cancel returns to picker", |pty| {
            pty.screen.text("chrome", "Resume session")
                && pty.screen.text("chrome", "Delete this sheet")
        })
        .await;
    assert!(target_dir.is_dir());
    assert_eq!(
        rpc.call("session.resolve", json!({"session_id":target_id}))
            .await["result"]["id"],
        target_id
    );

    terminal.send(target_id.as_bytes()).await;
    terminal
        .until("filter by id", |p| {
            p.screen.text("chrome", "1 of 2") && !p.screen.text("chrome", "Keep this sheet")
        })
        .await;
    terminal.send(b"\x1b[3~\r").await;
    terminal
        .until("filter retained after deletion", |p| {
            p.screen.text("chrome", "No matching sessions") && p.screen.text("chrome", "0 of 1")
        })
        .await;
    terminal.send(b"\x1b").await;
    terminal
        .until("remaining session visible after clearing", |p| {
            p.screen.text("chrome", "Keep this sheet")
        })
        .await;
    assert!(!target_dir.exists());
    let active = rpc
        .call("session.delete", json!({"session_id":keep_id}))
        .await;
    assert_eq!(active["error"]["code"], -32002);
    terminal.send(b"\x1b").await;
    terminal
        .until("picker closed", |pty| pty.screen.text("chrome", "Ready"))
        .await;
    terminal.send(b"\x15/quit\r").await;
    verify_pty_exit(terminal).await;

    let interrupted = rpc
        .call(
            "session.create",
            json!({"cwd":env.cwd,"name":"Interrupted deletion"}),
        )
        .await;
    let interrupted_id = interrupted["result"]["session_id"].as_str().unwrap();
    stop(daemon).await;
    // Simulate a stop after moving the journal but before removing its catalog row.
    let tombstone = env
        .paper_state()
        .join("deleted-sessions")
        .join(interrupted_id);
    fs::rename(
        env.paper_state().join("sessions").join(interrupted_id),
        &tombstone,
    )
    .unwrap();
    let daemon = env.daemon("http://127.0.0.1:1/v1/").await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let listed = rpc.call("session.list", json!({})).await;
    let sessions = listed["result"]["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["id"], keep_id);
    assert!(!tombstone.exists());
    stop(daemon).await;
}

#[tokio::test]
async fn interactive_startup_scrolls_and_searches_all_sessions_without_creating() {
    let env = Env::new();
    let (url, fixture) = mock(vec![Response::Stream(
        choice(json!({"content":"Startup picker stored reply"}), None) + &done("stop"),
    )])
    .await;
    let daemon = env.daemon(&url).await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let empty = rpc.call("session.list", json!({})).await;
    assert_eq!(empty["result"]["sessions"], json!([]));

    let mut terminal = pty::Pty::spawn(env.command(cli_binary()), 120, 32);
    terminal.probe(b"").await;
    terminal
        .until("empty startup picker", |pty| {
            pty.screen.text("chrome", "New session")
        })
        .await;
    terminal.send(b"\x1b").await;
    verify_pty_exit(terminal).await;
    assert_eq!(
        rpc.call("session.list", json!({})).await["result"],
        empty["result"]
    );

    for i in 0..10 {
        let result = rpc
            .call(
                "session.create",
                json!({"cwd":env.cwd,"name":format!("Older entry {i}")}),
            )
            .await;
        assert!(result["result"]["session_id"].is_string(), "{result:?}");
    }
    let unnamed = rpc.call("session.create", json!({"cwd":env.cwd})).await;
    let unnamed = unnamed["result"]["session_id"].as_str().unwrap();
    let latest = output(
        env.command(cli_binary())
            .args(["--name", "Latest named entry", "-p", "Fixture"])
            .spawn()
            .unwrap(),
    )
    .await;
    assert!(latest.status.success(), "{latest:?}");
    let before = rpc.call("session.list", json!({})).await;

    let mut terminal = pty::Pty::spawn(env.command(cli_binary()), 120, 32);
    terminal.probe(b"").await;
    terminal
        .until("recent sessions", |pty| {
            pty.screen.text("chrome", "Latest named entry") && pty.screen.text("chrome", unnamed)
        })
        .await;
    assert!(terminal.screen.text("chrome", "New session"));
    assert!(terminal.screen.text("chrome", "12 sessions"));
    assert!(terminal.screen.text("chrome", "Older entry 0"));
    terminal.resize(80, 12);
    terminal
        .until("short session list viewport", |p| {
            p.screen.element("chrome").unwrap().clip == [80., 12.]
                && !p.screen.text("chrome", "Older entry 0")
        })
        .await;
    terminal.send(b"\x1b[<65;10;5M").await;
    terminal
        .until("wheel scrolls past new session", |p| {
            !p.screen.text("chrome", "New session") && p.screen.text("chrome", "Older entry 9")
        })
        .await;
    terminal.send(b"\x1b[6~").await;
    terminal
        .until("page down", |p| p.screen.text("chrome", "Older entry 2"))
        .await;
    terminal.send(b"\x1b[F").await;
    terminal
        .until("end reaches oldest", |p| {
            p.screen.text("chrome", "Older entry 0")
        })
        .await;
    terminal.send(b"\x1b[H").await;
    terminal
        .until("home returns to new session", |p| {
            p.screen.text("chrome", "New session")
        })
        .await;
    terminal.send(b"OLDER entry 0").await;
    terminal
        .until("older session found", |p| {
            p.screen.text("chrome", "1 of 12") && p.screen.text("chrome", "Older entry 0")
        })
        .await;
    assert!(!terminal.screen.text("chrome", "New session"));
    terminal.send(b"xyz\r").await;
    terminal
        .until("empty results ignore enter", |p| {
            p.screen.text("chrome", "No matching sessions")
        })
        .await;
    terminal.send(b"\x1b").await;
    terminal
        .until("escape resets search", |p| {
            p.screen.text("chrome", "New session")
        })
        .await;
    assert_eq!(
        rpc.call("session.list", json!({})).await["result"],
        before["result"]
    );
    terminal.send(b"named LATEST\r").await;
    terminal
        .until("resumed latest session", |pty| {
            pty.screen.text("sheet", "Startup picker stored reply")
        })
        .await;
    terminal.send(b"/quit\r").await;
    verify_pty_exit(terminal).await;
    assert_eq!(
        rpc.call("session.list", json!({})).await["result"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        12
    );
    fixture.await.unwrap();
    stop(daemon).await;
}

#[tokio::test]
async fn interactive_fork_opens_independent_unnamed_and_named_copies() {
    let env = Env::new();
    let daemon = env.daemon("http://127.0.0.1:1/v1/").await;
    let mut terminal = pty::Pty::spawn(env.command(cli_binary()), 80, 24);
    terminal.probe(b"").await;
    terminal
        .until("startup picker", |pty| {
            pty.screen.text("chrome", "New session")
        })
        .await;
    terminal.send(b"\r").await;
    terminal
        .until("initial composer", |pty| {
            pty.screen.text("chrome", "Write a prompt")
        })
        .await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    for command in ["/fork release review", "/fork"] {
        terminal.send(format!("{command}\r").as_bytes()).await;
        terminal
            .until("fork opened", |pty| {
                pty.screen.text("chrome", "New session opened")
                    && pty.screen.text("chrome", "Write a prompt")
            })
            .await;
        if command == "/fork release review" {
            let named = rpc
                .call("session.resolve", json!({"session_id":"release review"}))
                .await;
            assert!(named["result"]["provenance"].is_object());
            terminal.send(b"/rename review copy\r").await;
            terminal
                .until("renamed fork", |pty| {
                    pty.screen.text("chrome", "Renamed session to review copy")
                })
                .await;
        }
    }
    let list = rpc.call("session.list", json!({})).await;
    let sessions = list["result"]["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 3);
    let named = sessions
        .iter()
        .find(|meta| meta["name"] == "review copy")
        .unwrap();
    let copy = sessions
        .iter()
        .find(|meta| meta["provenance"]["source_id"] == named["id"])
        .unwrap();
    assert_eq!(copy["name"], copy["id"]);
    terminal.send(b"/quit\r").await;
    verify_pty_exit(terminal).await;
    stop(daemon).await;
}

#[tokio::test]
async fn interactive_new_opens_a_focused_empty_session() {
    let env = Env::new();
    let daemon = env.daemon("http://127.0.0.1:1/v1/").await;
    let mut terminal = pty::Pty::spawn(env.command(cli_binary()), 80, 24);
    terminal.probe(b"").await;
    terminal
        .until("startup picker", |pty| {
            pty.screen.text("chrome", "New session")
        })
        .await;
    terminal.send(b"\r").await;
    terminal
        .until("initial composer", |pty| {
            pty.screen.text("chrome", "Write a prompt")
        })
        .await;
    terminal.send(b"/new release review\r").await;
    let sessions = env.paper_state().join("sessions");
    timeout(DEADLINE, async {
        while fs::read_dir(&sessions).unwrap().count() < 2 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // A clean composer and cursor after the new attach let /quit
    // submit without any leftover command text.
    terminal
        .until("new composer", |pty| {
            pty.screen.text("chrome", "New session opened")
                && pty.screen.text("chrome", "Write a prompt")
        })
        .await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let named = rpc
        .call("session.resolve", json!({"session_id":"release review"}))
        .await;
    let id = named["result"]["id"].as_str().unwrap().to_owned();
    terminal.send(b"/rename release notes\r").await;
    terminal
        .until("renamed session", |pty| {
            pty.screen
                .text("chrome", "Renamed session to release notes")
        })
        .await;
    let list = rpc.call("session.list", json!({})).await;
    assert!(list["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|meta| meta["id"] == id && meta["name"] == "release notes"));
    terminal.send(b"/quit\r").await;
    verify_pty_exit(terminal).await;
    assert_eq!(fs::read_dir(&sessions).unwrap().count(), 2);
    stop(daemon).await;
    let daemon = env.daemon("http://127.0.0.1:1/v1/").await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let resumed = rpc
        .call("session.resume", json!({"session_id":"release notes"}))
        .await;
    assert_eq!(resumed["result"]["id"], id);
    stop(daemon).await;
}

#[tokio::test]
async fn interactive_attach_picker_and_reconnect_preserve_draft() {
    let env = Env::new();
    let (url, fixture) = mock(vec![Response::Stream(
        choice(json!({"content":"Stored transcript"}), None) + &done("stop"),
    )])
    .await;
    let daemon = env.daemon(&url).await;
    let result = output(
        env.command(cli_binary())
            .args(["--name", "durable", "-p", "Fixture"])
            .spawn()
            .unwrap(),
    )
    .await;
    assert!(result.status.success(), "{result:?}");
    let mut first = pty::Pty::spawn(
        {
            let mut command = env.command(cli_binary());
            command.args(["attach", "durable"]);
            command
        },
        100,
        27,
    );
    let mut command = env.command(cli_binary());
    command.arg("--cwd").arg(&env.cwd);
    let mut second = pty::Pty::spawn(command, 100, 27);
    first.probe(b"").await;
    second.probe(b"").await;
    first
        .until("attached sheet", |pty| {
            pty.screen.text("sheet", "Stored transcript")
        })
        .await;
    second
        .until("initial composer", |pty| {
            pty.screen.text("chrome", "Write a prompt")
        })
        .await;
    second.send(b"/resume\r").await;
    second
        .until("resume picker", |pty| {
            pty.screen.text("chrome", "Resume session") && pty.screen.text("chrome", "durable")
        })
        .await;
    let selected_color = [53, 99, 94, 255];
    let rows_are_aligned = |terminal: &pty::Pty, selected: bool| {
        let draws = &terminal.screen.element("chrome").unwrap().commands;
        let row = |label: &str| {
            draws.iter().find_map(|draw| match draw {
                pty::Draw::Text {
                    at,
                    align,
                    color,
                    text,
                    ..
                } if text.starts_with(label) => Some((at[0], *align, *color)),
                _ => None,
            })
        };
        match (row("Resume session"), row("repo ·"), row("durable")) {
            (
                Some((header, 0, _)),
                Some((first, 0, first_color)),
                Some((saved, 0, saved_color)),
            ) => {
                header == first
                    && first == saved
                    && (first_color == selected_color) != selected
                    && (saved_color == selected_color) == selected
            }
            _ => false,
        }
    };
    assert!(rows_are_aligned(&second, false));
    second.resize(42, 8);
    second.send(b"\x1b[B").await;
    second
        .until("selected row remains aligned in a narrow pane", |pty| {
            pty.screen.element("chrome").unwrap().clip == [42.0, 8.0] && rows_are_aligned(pty, true)
        })
        .await;
    second.resize(100, 27);
    second.send(b"\r").await;
    second
        .until("picked durable session", |pty| {
            pty.screen.text("sheet", "Stored transcript")
        })
        .await;
    first.send(b"unsent draft").await;
    first
        .until("draft retained before restart", |pty| {
            pty.screen.text("chrome", "unsent draft")
        })
        .await;
    stop(daemon).await;
    first
        .until("disconnected sheet", |pty| {
            pty.screen.text("chrome", "Disconnected")
        })
        .await;
    let daemon = env.daemon(&url).await;
    first
        .until("reconnected sheet", |pty| {
            pty.screen.text("chrome", "Ready") && pty.screen.text("chrome", "unsent draft")
        })
        .await;
    second
        .until("second reader reconnected", |pty| {
            pty.screen.text("sheet", "Stored transcript")
        })
        .await;
    first.send(b"\x03\x03").await;
    second.send(b"/quit\r").await;
    verify_pty_exit(first).await;
    verify_pty_exit(second).await;
    assert_eq!(fixture.await.unwrap().len(), 1);
    stop(daemon).await;
}

#[tokio::test]
async fn interactive_model_picker_enter_keeps_the_exact_pinned_plan_selection() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    let plan_a = json!({"model":"openai/gpt-fixture","provider":"openai",
        "auth":"chatgpt_plan","account":"account-a"});
    let plan_b = json!({"model":"openai/gpt-fixture","provider":"openai",
        "auth":"chatgpt_plan","account":"account-b"});
    let api = json!({"model":"openai/gpt-fixture","provider":"openai","auth":"api_key"});
    notify_fixture(&mut peer, 2, "session.selection", plan_a.clone()).await;
    terminal
        .until("pinned plan", |pty| {
            pty.screen.text("chrome", "openai/gpt-fixture")
                && !pty.screen.text("chrome", "ChatGPT plan")
        })
        .await;

    // Select A by its full identity when listed, and retain A when discovery omits it.
    for models in [
        json!([api.clone(), plan_b.clone(), plan_a.clone()]),
        json!([api, plan_b]),
        json!([]),
    ] {
        terminal.send(b"\x0f").await;
        let list = expect_cli_request(&mut peer, "model.list").await;
        reply_to_cli(&mut peer, &list, json!({"models":models})).await;
        terminal
            .until("model picker open", |pty| {
                pty.screen.text("chrome", "Enter Apply")
            })
            .await;
        terminal.send(b"\r").await;
        terminal
            .until("model picker closed", |pty| {
                !pty.screen.text("chrome", "Enter Apply")
            })
            .await;
        assert!(
            timeout(Duration::from_millis(100), peer.fill_buf())
                .await
                .is_err(),
            "confirming the pinned selection must not send a model switch"
        );
        assert!(terminal.screen.text("chrome", "openai/gpt-fixture"));
        assert!(!terminal.screen.text("chrome", "ChatGPT plan"));
    }

    // A confirmed stale pin can be replaced explicitly with the live account.
    terminal.send(b"\x0f").await;
    let list = expect_cli_request(&mut peer, "model.list").await;
    assert_eq!(list["params"]["pinned_account"], "account-a");
    reply_to_cli(
        &mut peer,
        &list,
        json!({"models":[plan_b],"unavailable_account":"account-a"}),
    )
    .await;
    terminal
        .until("replacement picker", |pty| {
            pty.screen.text("chrome", "Enter Apply")
        })
        .await;
    terminal.send(b"\r").await;
    let change = expect_cli_request(&mut peer, "session.model").await;
    assert_eq!(change["params"]["account"], "account-b");
    reply_to_cli(&mut peer, &change, json!({"selection":plan_b})).await;

    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn interactive_help_preserves_session_and_receives_peer_messages() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    terminal.send(b"\x7f/help\r").await;
    terminal
        .until("manual heading", |pty| {
            pty.screen.text("chrome", "Paper manual")
        })
        .await;
    assert!(timeout(Duration::from_millis(100), peer.fill_buf())
        .await
        .is_err());
    let message = json!({
        "id":"msg_fixture","from":"ses_peer","to":"ses_fixture","summary":"Help test",
        "body":"Peer delivered behind help","origin":"model","replyTo":"msg_parent","at":"2026-11-28T12:00:00Z"
    });
    notify_fixture(&mut peer, 2, "agent.received", message).await;
    terminal.send(b"\x1b[6~").await;
    terminal
        .until("manual scrolled", |pty| {
            !pty.screen.text("chrome", "Paper manual")
        })
        .await;
    terminal.resize(46, 18);
    terminal
        .until("manual reflow", |pty| {
            pty.screen
                .element("chrome")
                .is_some_and(|element| element.clip == [46.0, 18.0])
        })
        .await;
    terminal.send(b"\x1b").await;
    terminal
        .until("peer message after closing help", |pty| {
            pty.screen.text("sheet", "Subagent update · Help test")
        })
        .await;
    assert!(!terminal.screen.text("sheet", "Peer delivered behind help"));
    terminal.send(b"\t\ri").await;
    terminal
        .until("peer actions remain disabled", |pty| {
            pty.screen.text("sheet", "Subagent update · Help test")
                && !pty.screen.text("sheet", "Peer delivered behind help")
                && !pty.screen.text("chrome", "Message details")
        })
        .await;
    assert!(timeout(Duration::from_millis(100), peer.fill_buf())
        .await
        .is_err());
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn scheduled_action_count_tracks_firing_deletion_and_resume() {
    let cli = cli_binary();
    let env = Env::new();
    let at = "2026-11-22T00:00:00Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();
    let clock = Arc::new(std::sync::Mutex::new(at));
    let move_clock = clock.clone();
    let server = Server::bind(
        &env.socket(),
        env.paper_state(),
        "scripted".into(),
        Arc::new(GatedProvider(Arc::new(tokio::sync::Semaphore::new(2)))),
        1,
        vec![],
    )
    .unwrap()
    .with_clock(move || *move_clock.lock().unwrap());
    let shutdown = CancellationToken::new();
    let serve = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let session = m3::create(&env).await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let open = || {
        let mut command = env.command(cli);
        command.args(["attach", session.as_str().unwrap()]);
        pty::Pty::spawn(command, 100, 24)
    };
    let mut first = open();
    first.probe(b"").await;
    first
        .until("initial sheet", |pty| pty.screen.text("chrome", "Ready"))
        .await;

    let monitor = rpc.call("shell.monitor", json!({
        "session_id":session, "action":"start", "name":"unrelated monitor", "command":"exec sleep 60",
    })).await;
    assert!(monitor["result"]["id"].is_string(), "{monitor}");
    let once = rpc.call("schedule.create", json!({
        "session_id":session, "kind":"once", "at":at + chrono::Duration::seconds(15), "prompt":"One-time action",
    })).await;
    let cron = rpc.call("schedule.create", json!({
        "session_id":session, "kind":"cron", "cron":"* * * * *", "timezone":"UTC", "prompt":"Recurring action",
    })).await;
    let once = once["result"]["id"].as_str().unwrap();
    let cron = cron["result"]["id"].as_str().unwrap();
    let both = |pty: &pty::Pty| pty.screen.text("chrome", "1 monitor | 2 crons");
    first.until("both pending schedules", both).await;
    let sheet = first.screen.element("sheet").unwrap();
    for title in ["unrelated monitor · Running", "Schedule created"] {
        assert!(sheet.commands.iter().any(|draw| matches!(draw,
            pty::Draw::Text { text, scale, .. } if text == title && *scale < 1.0)));
    }
    assert!(!first.screen.text("sheet", "Recurring action"));
    first.send(b"\x14").await;
    first
        .until("overview lists running monitors and schedules", |pty| {
            pty.screen.text("chrome", "Overview")
                && pty.screen.text("chrome", "Background")
                && pty.screen.text("chrome", "unrelated monitor · Running")
                && pty.screen.text("chrome", "Scheduled · One-time action")
                && pty.screen.text("chrome", "Cron · Recurring action")
        })
        .await;
    first.send(b"\x14").await;
    first
        .until("overview closed", |pty| {
            !pty.screen.text("chrome", "Overview")
        })
        .await;
    first.send(b"/quit\r").await;
    verify_pty_exit(first).await;

    let mut resumed = open();
    resumed.probe(b"").await;
    resumed.until("both scheduled actions restored", both).await;
    for (offset, id, prompt) in [
        (15, once, "One-time action"),
        (60, cron, "Recurring action"),
    ] {
        *clock.lock().unwrap() = at + chrono::Duration::seconds(offset);
        let turn = m3::wait_for(&env, &session, |record| matches!(&record.event,
            Event::InputAccepted { source: paper_core::schedule::InputSource::Schedule {schedule_id, ..}, .. }
            if schedule_id.0 == id
        )).await.turn_id;
        m3::wait_for(&env, &session, |record| {
            record.turn_id == turn && matches!(record.event, Event::TurnCompleted(_))
        })
        .await;
        resumed
            .until("one recurring schedule remains", |pty| {
                pty.screen.text("chrome", "1 monitor | 1 cron") && pty.screen.text("sheet", prompt)
            })
            .await;
    }

    let deleted = rpc
        .call("schedule.delete", json!({"session_id":session,"id":cron}))
        .await;
    assert_eq!(deleted["result"]["deleted"], true);
    resumed
        .until("only the monitor count remains", |pty| {
            pty.screen.text("chrome", "1 monitor") && !pty.screen.text("chrome", "1 cron")
        })
        .await;
    resumed.send(b"/quit\r").await;
    verify_pty_exit(resumed).await;
    shutdown.cancel();
    serve.await.unwrap().unwrap();
}

#[tokio::test]
async fn mermaid_sheet_renders_once_and_publishes_the_uploaded_image() {
    check_diagram("mermaid", "flowchart LR\nA-->B", "A-->B").await;
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn ensure_vplot() {
    if installed_bin_dir().is_none() {
        let target = cli_binary().parent().unwrap();
        let mut build = std::process::Command::new(env!("CARGO"));
        build
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/vplot"))
            .args(["build", "--locked", "--quiet", "--target-dir"])
            .arg(target.parent().unwrap());
        if target.ends_with("release") {
            build.arg("--release");
        }
        assert!(build.status().unwrap().success());
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[tokio::test]
async fn vplot_sheet_renders_once_and_publishes_the_uploaded_image() {
    ensure_vplot();
    check_diagram("vplot", "canvas(200,40).fillRect(0,0,20,20)", "fillRect").await;
}

#[tokio::test]
async fn math_sheet_renders_once_and_publishes_the_uploaded_image() {
    check_diagram("math", r"\frac{a}{b}", "frac").await;
}

#[tokio::test]
async fn scroll_reuses_equations_and_detaches_them_before_eviction() {
    for slots in [1, 2] {
        let env = Env::new();
        let (mut terminal, mut peer, _) =
            interactive_peer_with_options(&env, 4096, (80, 24, slots), false, false).await;
        let source = format!("Top $x^2$\n\n{}Bottom $y^2$", "space\n\n".repeat(40));
        notify_fixture(&mut peer, 2, "text.delta", json!({"text":source})).await;
        for (key, label) in [("", "Bottom"), ("\t\x1b[H", "Top"), ("\x1b[F", "Bottom")] {
            if !key.is_empty() {
                terminal.send(key.as_bytes()).await;
            }
            terminal
                .until(label, |pty| {
                    pty.screen.text("sheet", label)
                        && pty
                            .screen
                            .element("sheet")
                            .unwrap()
                            .commands
                            .iter()
                            .any(|draw| matches!(draw, pty::Draw::Image { .. }))
                })
                .await;
        }
        assert_eq!(
            terminal.screen.total_uploads,
            if slots == 1 { 3 } else { 2 }
        );
        terminal.send(b"\x03\x03").await;
        verify_pty_exit(terminal).await;
    }
}

#[tokio::test]
async fn dense_math_sheet_keeps_all_visible_equations_loaded() {
    let env = Env::new();
    let (mut terminal, mut peer, _) =
        interactive_peer_with_options(&env, 4096, (200, 100, 256), false, false).await;
    let mut source = String::new();
    for index in 0..40 {
        source.push_str(&format!("$x_{{{index}}}$ "));
    }
    source.push_str("\n\n## Identity $x_0 = 0$\n\n$$x_0 = 0$$");
    notify_fixture(&mut peer, 2, "text.delta", json!({"text":source})).await;
    terminal
        .until("all equations on one sheet", |pty| {
            pty.screen.element("sheet").is_some_and(|sheet| {
                sheet
                    .commands
                    .iter()
                    .filter(|d| matches!(d, pty::Draw::Image { .. }))
                    .count()
                    == 42
            })
        })
        .await;
    assert_eq!(terminal.screen.total_uploads, 42);
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn inline_math_streams_then_shares_an_image_between_delimiters() {
    check_diagram("inline", r"\frac{a}{b}", "frac").await;
}

async fn check_diagram(lang: &str, body: &str, needle: &str) {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    let (diagram, rest) = if lang == "inline" {
        (
            format!(r"Use \({body}"),
            format!(r"\) or ${body}$ here. $\invalidcommand{{invalid diagram}}$"),
        )
    } else {
        let invalid = if lang == "math" {
            "invalid diagram{"
        } else {
            "invalid diagram"
        };
        let diagram = format!("```{lang}\n{body}\n");
        let rest = format!("```\n\n{diagram}```\n\n```{lang}\n{invalid}\n```");
        (diagram, rest)
    };
    notify_fixture(&mut peer, 2, "text.delta", json!({"text":diagram})).await;
    terminal
        .until("streaming diagram source", |pty| {
            pty.screen.text("sheet", needle)
        })
        .await;
    assert_eq!(terminal.screen.total_uploads, 0);
    notify_fixture(
        &mut peer,
        3,
        "text.delta",
        json!({
            "text":rest
        }),
    )
    .await;
    terminal
        .until("two diagram previews and code fallback", |pty| {
            pty.screen.text("sheet", "invalid diagram")
                && pty.screen.element("sheet").is_some_and(|sheet| {
                    sheet.jumps.len() == 2
                        && sheet
                            .commands
                            .iter()
                            .filter(|d| matches!(d, pty::Draw::Image { .. }))
                            .count()
                            == 2
                })
        })
        .await;
    assert_eq!(terminal.screen.total_uploads, 1);
    let sheet = terminal.screen.element("sheet").unwrap();
    assert!(sheet
        .jumps
        .iter()
        .all(|(url, _)| url.starts_with("paper://image/")));
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn theme_switch_repaints_visible_text_and_persists_for_new_sheets() {
    cli_binary();
    let env = Env::new();
    let (url, requests) = mock(vec![Response::Stream(
        choice(json!({"content":"# Moonrise"}), None) + &done("stop"),
    )])
    .await;
    let daemon = env.daemon(&url).await;
    let id = m3::create(&env).await;
    let attach = || {
        let mut command = env.command(cli_binary());
        command.args(["attach", id.as_str().unwrap()]);
        pty::Pty::spawn(command, 80, 24)
    };
    let painted = |p: &pty::Pty, ink, muted| {
        [
            ("sheet", "Moonrise", ink),
            ("chrome", "Write a prompt", muted),
        ]
        .iter()
        .all(|(layer, label, expected)| {
            p.screen.element(layer).is_some_and(|e| {
                e.commands.iter().any(|d|
                matches!(d,pty::Draw::Text{text,color,..} if text==label && color==expected)
            )
            })
        })
    };
    let dark = |p: &pty::Pty| painted(p, [235, 222, 201, 255], [177, 161, 142, 255]);
    let light = |p: &pty::Pty| painted(p, [47, 41, 34, 255], [105, 91, 74, 255]);
    let mut sheet = attach();
    sheet.probe(b"").await;
    sheet
        .until("ready", |p| p.screen.text("chrome", "Write a prompt"))
        .await;
    sheet.send(b"Give me a heading\r").await;
    sheet.until("initial light palette", light).await;
    requests.await.unwrap();
    sheet.send(b"/theme dark\r").await;
    sheet.until("recolored sheet and composer", dark).await;
    let mut second = attach();
    second.probe(b"").await;
    second.until("remembered dark palette", dark).await;
    second.send(b"/theme\r").await;
    second.until("toggle to light", light).await;
    second.send(b"/theme blue\r").await;
    second
        .until("unsupported palette", |p| {
            p.screen.text("chrome", "Use /theme")
        })
        .await;
    assert!(dark(&sheet));
    stop(daemon).await;
}

#[tokio::test]
async fn ssh_file_jump_hands_the_tty_to_vsend_then_resumes_input() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let bin = env._root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let sender = bin.join("vsend");
    fs::write(
        &sender,
        r#"#!/bin/sh
test -t 0 && test -t 1 || exit 1
for path do :; done
printf '%s' "$path" > sent
"#,
    )
    .unwrap();
    fs::set_permissions(&sender, fs::Permissions::from_mode(0o700)).unwrap();
    let (mut terminal, mut peer, _listener) =
        interactive_peer_with_options(&env, 4096, (80, 24, 3), false, true).await;
    notify_fixture(
        &mut peer,
        2,
        "text.delta",
        json!({"text":"[file](note.txt)"}),
    )
    .await;
    terminal
        .until("file action", |p| {
            p.screen
                .element("sheet")
                .is_some_and(|s| s.jumps.len() == 1)
        })
        .await;
    let sheet = terminal.screen.element("sheet").unwrap();
    assert!(sheet.jumps[0].0.starts_with("paper://file/"));
    let (rev, id) = (sheet.revision, sheet.jumps[0].0.clone());
    terminal.jump(rev, &id).await;
    terminal
        .until("SSH file menu", |p| p.screen.text("chrome", "Copy path"))
        .await;
    assert!(!env.cwd.join("sent").exists());
    terminal.send(b"\x1b").await;
    terminal
        .until("dismissed menu restores jumps", |p| {
            p.screen
                .element("sheet")
                .is_some_and(|s| s.jumps.len() == 1)
        })
        .await;
    assert!(!env.cwd.join("sent").exists());
    let rev = terminal.screen.element("sheet").unwrap().revision;
    terminal.activate(rev, &id, true).await;
    terminal
        .until("file menu reopened", |p| {
            p.screen.text("chrome", "Copy path")
        })
        .await;
    terminal.send(b"o").await;
    terminal
        .until("transfer completed", |p| {
            p.screen.text("chrome", "File sent to Veter")
        })
        .await;
    assert_eq!(
        fs::read_to_string(env.cwd.join("sent")).unwrap(),
        env.cwd.join("note.txt").to_str().unwrap()
    );
    terminal.send(b"resume").await;
    terminal
        .until("prompt still active", |p| {
            p.screen.text("chrome", "Aresume")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn vplay_opens_original_picture_and_video_and_restores_draft() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let bin = env._root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let viewer = bin.join("vplay");
    fs::write(
        &viewer,
        r#"#!/bin/sh
test -t 0 && test -t 1 && test "$#" -eq 1 || exit 1
printf '%s' "$1" > viewed
"#,
    )
    .unwrap();
    fs::set_permissions(&viewer, fs::Permissions::from_mode(0o700)).unwrap();
    image::RgbaImage::new(54, 40)
        .save(env.cwd.join("still frame.png"))
        .unwrap();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    notify_fixture(
        &mut peer,
        2,
        "text.delta",
        json!({
            "text":"![still](still%20frame.png)\n\n[Movie](test%20clip.WeBM)"
        }),
    )
    .await;
    for (scheme, name) in [
        ("paper://image/", "still frame.png"),
        ("paper://file/", "test clip.WeBM"),
    ] {
        terminal
            .until("media targets", |p| {
                p.screen
                    .element("sheet")
                    .is_some_and(|s| s.jumps.len() == 2)
            })
            .await;
        let sheet = terminal.screen.element("sheet").unwrap();
        let url = sheet
            .jumps
            .iter()
            .find(|(u, _)| u.starts_with(scheme))
            .unwrap()
            .0
            .clone();
        terminal.activate(sheet.revision, &url, true).await;
        terminal
            .until("media viewer action", |p| {
                p.screen.text("chrome", "View in vplay")
            })
            .await;
        assert!(!terminal.screen.text("chrome", "Edit in nvim"));
        terminal.send(b"v").await;
        terminal
            .until("restored draft", |p| {
                p.screen.text("chrome", "A")
                    && !p.screen.text("chrome", "View in vplay")
                    && p.screen.text("sheet", "Movie")
            })
            .await;
        assert_eq!(
            fs::read_to_string(env.cwd.join("viewed")).unwrap(),
            env.cwd.join(name).to_str().unwrap()
        );
    }
    terminal.send(b"resumed").await;
    terminal
        .until("typing after viewer", |p| {
            p.screen.text("chrome", "Aresumed")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn ascii_fence_streams_as_code_then_paints_native_shapes() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    let diagram = "```ascii\n+-----+       +-----+\n| CPU |--->   | RAM |\n+-----+       +-----+\n";
    notify_fixture(&mut peer, 2, "text.delta", json!({"text":diagram})).await;
    terminal
        .until("unfinished fence", |p| p.screen.text("sheet", "+-----+"))
        .await;
    notify_fixture(&mut peer, 3, "text.delta", json!({"text":"```\n"})).await;
    terminal
        .until("native drawing", |p| {
            p.screen.text("sheet", "CPU")
                && !p.screen.text("sheet", "+-----+")
                && p.screen.element("sheet").is_some_and(|s| {
                    s.commands
                        .iter()
                        .filter(|d| matches!(d, pty::Draw::Shape(_)))
                        .count()
                        >= 4
                })
        })
        .await;
    assert_eq!(terminal.screen.total_uploads, 0);
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}
#[tokio::test]
async fn slash_palette_completes_commands_and_never_submits_typos() {
    let env = Env::new();
    let (mut terminal, mut peer) = interactive_peer(&env).await;
    let clip = terminal.screen.element("sheet").unwrap().clip;
    terminal.send(b"\x7f/modle").await;
    terminal
        .until("fuzzy match", |p| {
            p.screen.text("chrome", "Choose a model and billing")
        })
        .await;
    assert_eq!(terminal.screen.element("sheet").unwrap().clip, clip);
    terminal.send(b"\x1b").await;
    terminal
        .until("dismissed", |p| {
            !p.screen.text("chrome", "Choose a model and billing")
                && p.screen.text("chrome", "/modle")
        })
        .await;
    terminal.send(b"\r").await;
    terminal
        .until("typo stays local", |p| {
            p.screen.text("chrome", "Unknown command /modle")
        })
        .await;
    terminal.send(b"\x15/eff\tm").await;
    terminal
        .until("argument menu", |p| {
            p.screen.text("chrome", "Balanced reasoning")
        })
        .await;
    terminal.send(b"\x1b[B\t").await;
    terminal
        .until("next argument", |p| p.screen.text("chrome", "/effort max"))
        .await;
    terminal.send(b"\r").await;
    let req = expect_cli_request(&mut peer, "session.effort").await;
    assert_eq!(req["params"]["effort"], "max");
    reply_to_cli(&mut peer, &req, json!({"effort":"max"})).await;
    terminal.send(b"//quit\r").await;
    let req = expect_cli_request(&mut peer, "session.prompt").await;
    assert_eq!(req["params"]["text"], "/quit");
    reply_to_cli(&mut peer, &req, json!({"turn_id":"turn_fixture"})).await;
    terminal
        .until("escaped command accepted", |p| {
            p.screen.text("chrome", "Write a prompt")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    verify_pty_exit(terminal).await;
}

#[tokio::test]
async fn slash_palette_loads_sessions_skills_and_presets_without_opening_pickers() {
    let env = Env::new();
    let skill = env.config.join("paper/skills/review");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\ndescription: Check project changes\n---\nReview the current changes.",
    )
    .unwrap();
    fs::write(
        env.config.join("paper/config.toml"),
        r#"
[providers.deepseek]
base_url = "http://127.0.0.1:1/v1/"
api_key_env = "M0_FIXTURE_KEY"
[presets.subscription]
model = "openai/main"
auth = "chatgpt_plan"
subagents = "openai/helper"
"#,
    )
    .unwrap();
    let daemon = env.command(daemon_binary()).spawn().unwrap();
    env.handshake().await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    for name in ["here", "weekly review"] {
        rpc.call("session.create", json!({"cwd":env.cwd,"name":name}))
            .await;
    }
    let mut command = env.command(cli_binary());
    command.args(["attach", "here"]);
    let mut terminal = pty::Pty::spawn(command, 100, 24);
    terminal.probe(b"").await;
    terminal
        .until("ready", |p| p.screen.text("chrome", "Ready"))
        .await;
    terminal.send(b"/resume week").await;
    terminal
        .until("session suggestion", |p| {
            p.screen.text("chrome", "ly review")
        })
        .await;
    terminal.send(b"\t").await;
    terminal
        .until("session name filled", |p| {
            p.screen.text("chrome", "/resume weekly review")
        })
        .await;
    terminal.send(b"\x15/skill rev").await;
    terminal
        .until("skill suggestion", |p| {
            p.screen.text("chrome", "Check project changes")
        })
        .await;
    terminal.send(b"\t").await;
    terminal
        .until("skill name filled", |p| {
            p.screen.text("chrome", "/skill review ")
        })
        .await;
    terminal.send(b"\x15/preset sub").await;
    terminal
        .until("preset suggestion", |p| {
            p.screen.text("chrome", "openai/main")
        })
        .await;
    terminal.send(b"\t").await;
    terminal
        .until("preset name filled", |p| {
            p.screen.text("chrome", "/preset subscription")
        })
        .await;
    terminal.send(b"\x15/quit\r").await;
    verify_pty_exit(terminal).await;
    stop(daemon).await;
}

#[tokio::test]
async fn draft_pane_edits_scrolls_searches_and_resumes() {
    cli_binary();
    let env = Env::new();
    let (url, requests) = mock(vec![
        Response::Stream(tool("read", "fs_read", json!({"path":"docs/design notes.md"}))),
        Response::Stream(tool("edit", "fs_edit", json!({
            "path":"docs/design notes.md", "old_string":"# Proposal", "new_string":"# Revised proposal"
        }))),
        Response::Stream(choice(json!({"content":"Change summary"}), None) + &done("stop")),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let id = m3::create(&env).await;
    let attach = || {
        let mut command = env.command(cli_binary());
        command.args(["attach", id.as_str().unwrap()]);
        pty::Pty::spawn(command, 120, 28)
    };
    let mut term = attach();
    term.probe(b"").await;
    term.until("prompt", |p| p.screen.text("chrome", "Write a prompt"))
        .await;
    term.send(b"/draft docs/design notes.md\r").await;
    term.until("draft opened", |p| {
        p.screen.text("sheet", "design notes.md")
    })
    .await;
    // Veter clips both panes to the shared sheet element.
    assert_eq!(term.screen.element("sheet").unwrap().clip[0], 120.);
    let file = env.cwd.join("docs/design notes.md");
    assert_eq!(fs::read_to_string(&file).unwrap(), "");
    let text = format!(
        "# Proposal\n\n$y=x$\n\n{}Last paragraph",
        (0..60)
            .map(|i| format!("Paragraph {i:02}\n\n"))
            .collect::<String>()
    );
    fs::write(&file, &text).unwrap();
    term.until("external edit and equation", |p| {
        p.screen.text("sheet", "Proposal") && p.screen.total_uploads > 0
    })
    .await;
    term.send(b"/draft width 60\r").await;
    term.until("split resized", |p| {
        p.screen
            .element("sheet")
            .unwrap()
            .commands
            .iter()
            .any(|d| matches!(d,pty::Draw::Text{text,at,..} if text=="Proposal" && at[0]<60.))
    })
    .await;
    term.send(b"Revise the title\r").await;
    term.until("chat alongside document", |p| {
        p.screen.text("sheet", "Change summary") && p.screen.text("sheet", "Revised proposal")
    })
    .await;
    let text = text.replace("# Proposal", "# Revised proposal");
    assert_eq!(fs::read_to_string(&file).unwrap(), text);
    let calls = requests.await.unwrap();
    let system = calls[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("design notes.md") && system.contains("brief changelog"));
    term.send(b"\x1b[Z\x1b[6~").await;
    term.until("independent scroll", |p| {
        !p.screen.text("sheet", "Revised proposal")
            && p.screen.text("sheet", "Paragraph")
            && p.screen.text("sheet", "Change summary")
    })
    .await;
    let first = term
        .screen
        .element("sheet")
        .unwrap()
        .commands
        .iter()
        .find_map(|d| match d {
            pty::Draw::Text { text, at, .. } if text.starts_with("Paragraph") && at[1] >= 2. => {
                Some((text.clone(), at[1]))
            }
            _ => None,
        })
        .unwrap();
    let tmp = file.with_extension("tmp");
    fs::write(
        &tmp,
        format!(
            "{}{}",
            "Extra text\n\n".repeat(12),
            text.replace("Last paragraph", "End marker")
                .replace("Paragraph 18", "Fresh edit")
        ),
    )
    .unwrap();
    fs::rename(tmp, &file).unwrap();
    term.until("updated layout with the same reading position", |p| {
        p.screen.text("sheet", "Fresh edit")
            && p.screen.element("sheet").unwrap().commands.iter().any(|d| {
                matches!(d, pty::Draw::Text { text, at, .. }
                    if text == &first.0 && (at[1] - first.1).abs() < 0.01)
            })
    })
    .await;
    term.send(b"\x06End marker").await;
    term.until("draft search", |p| {
        p.screen.text("sheet", "Match 1 of 1") && p.screen.text("sheet", "End marker")
    })
    .await;

    term.send(b"\x03\x14").await;
    term.until("draft outline", |p| {
        p.screen.text("sheet", "Document outline") && p.screen.text("sheet", "Revised proposal")
    })
    .await;
    let revised = fs::read_to_string(&file)
        .unwrap()
        .replace("Paragraph 35", "## Design notes")
        .replace("Paragraph 50", "### Final decision");
    fs::write(&file, revised).unwrap();
    term.until("live heading update", |p| {
        p.screen.text("sheet", "Design notes") && p.screen.text("sheet", "Final decision")
    })
    .await;
    term.send(b"decision\r").await;
    term.until("outline jump", |p| {
        p.screen.text("sheet", "Final decision")
            && !p.screen.text("sheet", "Document outline")
            && !p.screen.text("sheet", "Design notes")
            && p.screen.text("sheet", "Change summary")
    })
    .await;
    term.send(b"t").await;
    term.until("reopened outline", |p| {
        p.screen.text("sheet", "Document outline")
    })
    .await;
    term.send(b"\x1b[<0;65;3M").await;
    term.until("click first heading", |p| {
        p.screen.text("sheet", "Revised proposal") && !p.screen.text("sheet", "Document outline")
    })
    .await;
    term.send(b"\t\t\x1b[Z\x14").await;
    term.until("backtab from chat sheet", |p| {
        p.screen.text("sheet", "Document outline")
    })
    .await;
    term.send(b"\x14\x07\x07\x1b[6~").await;
    term.until("alternate focus shortcut", |p| {
        !p.screen.text("sheet", "Revised proposal") && p.screen.text("sheet", "Paragraph")
    })
    .await;
    term.send(b"\t/draft\r").await;
    term.until("hidden", |p| {
        !p.screen.text("sheet", "design notes.md") && p.screen.text("chrome", "Draft hidden")
    })
    .await;
    term.send(b"/draft\r").await;
    term.until("shown", |p| p.screen.text("sheet", "design notes.md"))
        .await;
    term.send(b"\x03\x03").await;
    verify_pty_exit(term).await;
    let mut term = attach();
    term.probe(b"").await;
    term.until("restored draft", |p| {
        p.screen.text("sheet", "design notes.md") && p.screen.text("sheet", "Revised proposal")
    })
    .await;
    term.send(b"/draft close\r").await;
    term.until("closed", |p| {
        p.screen.text("chrome", "Draft closed") && !p.screen.text("sheet", "design notes.md")
    })
    .await;
    assert!(file.exists());
    term.send(b"\x03\x03").await;
    verify_pty_exit(term).await;
    stop(daemon).await;
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[tokio::test]
async fn vplot_tool_retries_and_publishes_portable_draft_and_fork() {
    ensure_vplot();
    let env = Env::new();
    let source = "const p=plot();p.axes();p.function(x=>x);";
    let link = "![Plot](vplot:plot_fcd4da7c99386b83)";
    let (url, requests) = mock(vec![
        Response::Stream(tool(
            "invalid",
            "vplot",
            json!({"source":"plot().axes(-1)"}),
        )),
        Response::Stream(tool("fixed", "vplot", json!({"source":source}))),
        Response::Stream(tool(
            "write",
            "fs_write",
            json!({"path":"plot.md","content":format!("# Chart\n\n{link}\n")}),
        )),
        Response::Stream(choice(json!({"content":link}), None) + &done("stop")),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let id = m3::create(&env).await;
    let open = |id: &str| {
        let mut cmd = env.command(cli_binary());
        cmd.args(["attach", id]);
        pty::Pty::spawn(cmd, 120, 36)
    };
    let mut term = open(id.as_str().unwrap());
    term.probe(b"").await;
    term.until("ready", |p| p.screen.text("chrome", "Write a prompt"))
        .await;
    term.send(b"/draft plot.md\r").await;
    term.until("draft", |p| p.screen.text("sheet", "plot.md"))
        .await;
    term.send(b"Draw a line\r").await;
    term.until("both previews", |p| p.screen.total_uploads >= 2)
        .await;
    let calls = requests.await.unwrap();
    assert!(calls[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["function"]["name"] == "vplot"));
    let failure = result(&calls[1], "invalid");
    assert_eq!(failure["error"]["code"], "invalid_plot");
    assert!(failure["error"]["message"]
        .as_str()
        .unwrap()
        .contains("invalid tick spacing"));
    assert_eq!(result(&calls[2], "fixed")["data"]["markdown"], link);
    assert_eq!(
        fs::read_to_string(env.cwd.join("plot.md")).unwrap(),
        format!("# Chart\n\n```vplot\n{source}\n```\n")
    );
    term.send(b"\x03\x03").await;
    verify_pty_exit(term).await;
    let end = m3::wait_for(&env, &id, |r| matches!(r.event, Event::TurnCompleted(_))).await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let fork = rpc
        .call(
            "session.fork",
            json!({"source_id":id,"through_seq":end.seq}),
        )
        .await;
    let mut term = open(fork["result"]["session_id"].as_str().unwrap());
    term.probe(b"").await;
    term.until("fork renders stored script", |p| p.screen.total_uploads > 0)
        .await;
    term.send(b"\x03\x03").await;
    verify_pty_exit(term).await;
    stop(daemon).await;
}

#[tokio::test]
async fn session_notes_edit_export_switch_and_resume() {
    cli_binary();
    let env = Env::new();
    let (url, requests) = mock(vec![
        Response::Stream(tool("read", "notes_read", json!({}))),
        Response::Stream(tool(
            "edit",
            "notes_edit",
            json!({"old_string":"192.0.2.1","new_string":"192.0.2.8"}),
        )),
        Response::Stream(choice(json!({"content":"Updated the host."}), None) + &done("stop")),
        Response::Stream(choice(json!({"content":"Still here."}), None) + &done("stop")),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let id = m3::create(&env).await;
    let attach = || {
        let mut command = env.command(cli_binary());
        command.env(
            "EDITOR",
            r##"/bin/sh -c 'echo "Host 192.0.2.1" >> "$1"' editor"##,
        );
        command.args(["attach", id.as_str().unwrap()]);
        pty::Pty::spawn(command, 120, 32)
    };
    fs::write(env.cwd.join("design.md"), "# Draft title").unwrap();
    let mut term = attach();
    term.probe(b"").await;
    term.until("ready", |p| p.screen.text("chrome", "Write a prompt"))
        .await;
    term.send(b"/draft design.md\r").await;
    term.until("draft", |p| p.screen.text("sheet", "Draft title"))
        .await;
    term.send(b"/notes\r").await;
    term.until("empty notes", |p| {
        p.screen.text("sheet", "Add notes") && !p.screen.text("sheet", "Draft title")
    })
    .await;
    term.send(b"/notes edit\r").await;
    term.until("edited notes", |p| p.screen.text("sheet", "Host 192.0.2.1"))
        .await;
    term.send(b"Update the host\r").await;
    term.until("model edit", |p| {
        p.screen.text("sheet", "Host 192.0.2.8") && p.screen.text("sheet", "Updated the host.")
    })
    .await;
    term.send(b"/notes export copies/host notes.md\r").await;
    term.until("export confirmation", |p| {
        p.screen.text("chrome", "Notes exported")
    })
    .await;
    assert_eq!(
        fs::read_to_string(env.cwd.join("copies/host notes.md")).unwrap(),
        "Host 192.0.2.8\n"
    );
    term.send(b"/notes export design.md\r").await;
    term.until("refuse overwrite", |p| {
        p.screen.text("chrome", "Could not export")
    })
    .await;
    assert_eq!(
        fs::read_to_string(env.cwd.join("design.md")).unwrap(),
        "# Draft title"
    );
    term.send(b"\x15\x1b[<0;63;1M").await;
    term.until("draft tab", |p| p.screen.text("sheet", "Draft title"))
        .await;
    term.send(b"\x1b[<0;70;1M").await;
    term.until("notes tab", |p| p.screen.text("sheet", "Host 192.0.2.8"))
        .await;
    term.send(b"\x03\x03").await;
    verify_pty_exit(term).await;
    let mut term = attach();
    term.probe(b"").await;
    term.until("notes restored", |p| {
        p.screen.text("sheet", "Host 192.0.2.8")
    })
    .await;
    term.send(b"/notes\r").await;
    term.until("hide notes", |p| p.screen.text("sheet", "Draft title"))
        .await;
    term.send(b"Recall the host\r").await;
    term.until("reply", |p| p.screen.text("sheet", "Still here."))
        .await;
    let calls = requests.await.unwrap();
    assert!(calls[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("192.0.2.1"));
    assert_eq!(
        result(&calls[1], "read")["data"]["content"],
        "Host 192.0.2.1\n"
    );
    let last = calls[3]["messages"][0]["content"].as_str().unwrap();
    assert!(last.contains("192.0.2.8") && last.contains("design.md"));
    term.send(b"\x03\x03").await;
    verify_pty_exit(term).await;
    stop(daemon).await;
}

#[tokio::test]
async fn portable_archive_slash_commands() {
    cli_binary();
    let env = Env::new();
    let daemon = env.daemon("http://127.0.0.1:1").await;
    let id = m3::create(&env).await;
    let mut command = env.command(cli_binary());
    command.args(["attach", id.as_str().unwrap()]);
    let mut term = pty::Pty::spawn(command, 120, 32);
    term.probe(b"").await;
    term.until("ready", |p| p.screen.text("chrome", "Write a prompt"))
        .await;
    term.send(b"/export my session.paper\r").await;
    term.until("export confirmation", |p| {
        p.screen.text("chrome", "Exported to")
    })
    .await;
    assert!(env.cwd.join("my session.paper").is_file());
    term.send(b"/import my session.paper\r").await;
    term.until("resume hint", |p| p.screen.text("chrome", "/resume "))
        .await;
    term.send(b"\x03\x03").await;
    verify_pty_exit(term).await;
    stop(daemon).await;
}
