use super::*;
use interactive::pty::{Draw, Pty};
use std::collections::HashMap;

fn signed_in(env: &Env) -> Pty {
    let mut command = env.command(cli_binary());
    command
        .args(["--name", "first-sheet", "--cwd"])
        .arg(&env.cwd);
    Pty::spawn(command, 96, 24)
}

async fn show(pty: &mut Pty, text: &str) {
    pty.until(text, |pty| {
        pty.screen.text("chrome", text) || pty.screen.text("sheet", text)
    })
    .await;
}

async fn quit(mut pty: Pty) {
    pty.send(b"\x03\x03").await;
    pty.until("terminal restored", |pty| pty.contains_raw(b"\x1b[?25h"))
        .await;
    assert!(output(pty.child.take().unwrap()).await.status.success());
    pty.restored();
}

async fn show_welcome_caret(pty: &mut Pty, draft: &str, column: f32) {
    let prompt = format!("› {draft}");
    pty.until("welcome prompt caret", |pty| {
        let Some(chrome) = pty.screen.element("chrome") else {
            return false;
        };
        let Some([x, y]) = chrome.commands.iter().find_map(|draw| match draw {
            Draw::Text { at, text, .. } if text == &prompt => Some(*at),
            _ => None,
        }) else {
            return false;
        };
        chrome.commands.iter().any(|draw| {
            matches!(draw, Draw::Rect([left, top, width, height])
                if *left == x + 2.0 + column - 0.07 && *top == y + 0.1
                    && *width == 0.14 && *height == 0.8)
        })
    })
    .await;
}

#[tokio::test]
async fn interactive_fresh_sheet_api_sign_in() {
    for (provider, model, arrows, inference) in [
        (
            "local",
            "unsloth/example-GGUF",
            b"\x1b[B\x1b[B\x1b[B\x1b[B\r".as_slice(),
            "/chat/completions",
        ),
        (
            "deepseek",
            "deepseek-flash",
            b"\x1b[B\x1b[B\r".as_slice(),
            "/chat/completions",
        ),
        (
            "openai",
            "fixture-gpt",
            b"\x1b[B\r".as_slice(),
            "/responses",
        ),
    ] {
        let env = Env::new();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config_dir = env.config.join("paper");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("config.toml"),
            format!(
                "[providers.{provider}]\nbase_url = 'http://{}'\n",
                listener.local_addr().unwrap()
            ),
        )
        .unwrap();
        let _daemon = env.command(daemon_binary()).spawn().unwrap();
        env.handshake().await;
        let mut pty = signed_in(&env);
        pty.probe(b"").await;
        show(&mut pty, "Welcome to Paper").await;
        show_welcome_caret(&mut pty, "", 0.0).await;
        pty.send(b"/help\r").await;
        show(&mut pty, "Paper manual").await;
        pty.send(b"\x1b").await;
        show(&mut pty, "Welcome to Paper").await;
        pty.send(b"/login").await;
        show_welcome_caret(&mut pty, "/login", 6.0).await;
        pty.send(b"\x1b[D").await;
        show_welcome_caret(&mut pty, "/login", 5.0).await;
        pty.send(b"\r").await;
        show(&mut pty, "Continue with ChatGPT").await;
        pty.send(arrows).await;
        show(&mut pty, "Paste or type").await;
        const CANCELLED: &[u8] = b"fixture-cancelled-private-key";
        pty.send(&[b"\x1b[200~", CANCELLED, b"\x1b[201~"].concat())
            .await;
        show(&mut pty, "••••").await;
        pty.send(b"\x1b").await;
        show(&mut pty, "Continue with ChatGPT").await;
        pty.send(arrows).await;
        show(&mut pty, "Paste or type").await;
        assert!(!pty.screen.text("chrome", "••••"));

        let fixture = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut headers = String::new();
            loop {
                let mut line = String::new();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                headers.push_str(&line);
            }
            assert!(headers.starts_with("GET /models "));
            assert!(headers.contains(TEST_KEY));
            let body = json!({"data":[{"id":model}]}).to_string();
            socket.get_mut().write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
            ).as_bytes()).await.unwrap();

            // The status panel can refresh the DeepSeek balance before the first prompt.
            let request_line = format!("POST {inference} HTTP/1.1\r\n");
            let (mut socket, prompt) = loop {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                if let Some(prompt) = read_request_or_balance(&mut socket, &request_line).await {
                    break (socket, prompt);
                }
                assert_eq!(provider, "deepseek");
            };
            assert_eq!(prompt["model"], model);
            assert!(prompt.to_string().contains("first prompt"));
            if provider == "openai" {
                let body = format!("provider rejected {TEST_KEY}");
                socket.get_mut().write_all(format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
                ).as_bytes()).await.unwrap();
            } else {
                let reply = choice(json!({"content":"first complete"}), None) + &done("stop");
                send_sse(socket.get_mut(), &reply).await;
                socket.get_mut().write_all(b"0\r\n\r\n").await.unwrap();
            }
        });
        pty.send(format!("\x1b[200~{TEST_KEY}\x1b[201~\r").as_bytes())
            .await;
        show(&mut pty, "Choose the first session model").await;
        assert!(pty.screen.text("chrome", "API key"));
        pty.send(b"\r").await;
        show(&mut pty, "Session ready").await;
        pty.send(b"first prompt\r").await;
        let (records, journal) = env.journal().await;
        let Event::SessionCreated {
            cwd,
            model: selected,
            route,
        } = &records[0].event
        else {
            panic!("Missing session creation event");
        };
        assert_eq!(cwd, env.cwd.to_str().unwrap());
        assert_eq!(selected, &format!("{provider}/{model}"));
        let route = route.clone().unwrap_or_default();
        assert_eq!(route.provider.name(), provider);
        assert_eq!(route.auth, paper_core::route::AuthMode::ApiKey);
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(record.event, Event::PromptAccepted { .. }))
                .count(),
            1
        );
        assert!(
            matches!(records.last().map(|record| &record.event),
            Some(Event::TurnFailed(_)) if provider == "openai")
                || matches!(records.last().map(|record| &record.event),
                Some(Event::TurnCompleted(_)) if provider != "openai")
        );
        if provider != "openai" {
            show(&mut pty, "first complete").await;
        } else {
            show(&mut pty, "401").await;
        }
        let mut client = RpcClient::connect(&env.socket()).await;
        let sessions = client.call("session.list", json!({})).await;
        assert_eq!(sessions["result"]["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(sessions["result"]["sessions"][0]["name"], "first-sheet");
        let credentials = config_dir.join("credentials.json");
        assert_eq!(
            fs::metadata(&credentials).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let saved = fs::read_to_string(credentials).unwrap();
        assert!(saved.contains(TEST_KEY));
        assert!(!saved.contains(std::str::from_utf8(CANCELLED).unwrap()));
        assert!(!pty.contains_raw(TEST_KEY.as_bytes()) && !pty.contains_raw(CANCELLED));
        assert!(
            !journal.contains(TEST_KEY)
                && !journal.contains(std::str::from_utf8(CANCELLED).unwrap())
        );
        fixture.await.unwrap();
        quit(pty).await;
    }
}

#[tokio::test]
async fn interactive_cold_launches_share_daemon_and_isolate_login_screen() {
    let env = Env::new();
    assert!(!env.socket().exists());
    let mut first = Pty::spawn(env.command(cli_binary()), 96, 24);
    let mut second = Pty::spawn(env.command(cli_binary()), 96, 24);
    tokio::join!(first.probe(b""), second.probe(b""));
    show(&mut first, "New session").await;
    first.send(b"\r").await;
    show(&mut first, "Welcome to Paper").await;

    let mut client = RpcClient::connect(&env.socket()).await;
    let pid = client.call("daemon.status", json!({})).await["result"]["pid"].clone();
    assert!(pid.as_u64().is_some());
    show(&mut second, "New session").await;
    second.send(b"\r").await;
    show(&mut second, "Welcome to Paper").await;
    second.send(b"/login\r\r").await;
    show(&mut second, "Waiting for browser sign-in").await;
    assert!(second.contains_raw(b"\x1b[?1049h"));
    interactive::replay_veter("login", &second.raw);

    let mut second_client = RpcClient::connect(&env.socket()).await;
    assert_eq!(
        second_client.call("daemon.status", json!({})).await["result"]["pid"],
        pid
    );
    second.send(b"\x1b").await;
    show(&mut second, "Provider sign-in").await;
    second.send(b"\x1b").await;
    show(&mut second, "Welcome to Paper").await;
    for terminal in [first, second] {
        terminal.send(b"\x03\x03").await;
        interactive::verify_pty_exit(terminal).await;
    }

    let stopped = output(
        env.command(cli_binary())
            .args(["daemon", "stop"])
            .spawn()
            .unwrap(),
    )
    .await;
    assert!(stopped.status.success(), "{stopped:?}");
}

#[tokio::test]
async fn interactive_browser_observer_cannot_cancel_owner() {
    let env = Env::new();
    let _daemon = env.command(daemon_binary()).spawn().unwrap();
    env.handshake().await;
    let mut owner = signed_in(&env);
    owner.probe(b"").await;
    show(&mut owner, "Welcome to Paper").await;
    owner.send(b"/login\r\r").await;
    show(&mut owner, "Waiting for browser sign-in").await;
    owner.send(b"\r").await;
    owner
        .until("browser URL copied", |pty| pty.contains_raw(b"\x1b]52;c;"))
        .await;

    let mut observer = signed_in(&env);
    observer.probe(b"").await;
    show(&mut observer, "Welcome to Paper").await;
    observer.send(b"/login\r\r").await;
    show(&mut observer, "Waiting for browser sign-in").await;
    observer.send(b"\x1b").await;
    show(&mut observer, "Welcome to Paper").await;
    quit(observer).await;

    let mut client = RpcClient::connect(&env.socket()).await;
    let status = client.call("auth.status", json!({})).await;
    assert_eq!(status["result"]["chatgpt"]["pending"], true);
    owner.send(b"\x1b").await;
    show(&mut owner, "Provider sign-in").await;
    let status = timeout(DEADLINE, async {
        loop {
            let status = client.call("auth.status", json!({})).await;
            if status["result"]["chatgpt"]["pending"] == false {
                break status;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        status["result"]["chatgpt"]["error"],
        "ChatGPT sign-in cancelled"
    );
    owner.send(b"\x1b").await;
    show(&mut owner, "Welcome to Paper").await;
    quit(owner).await;
}

#[tokio::test]
async fn interactive_browser_paste_submits_without_echoing_redirect() {
    let env = Env::new();
    let daemon = env.command(daemon_binary()).spawn().unwrap();
    env.handshake().await;
    let mut pty = signed_in(&env);
    pty.probe(b"").await;
    show(&mut pty, "Welcome to Paper").await;
    pty.send(b"/login\r\r").await;
    show(&mut pty, "p Paste redirect URL").await;

    let mut client = RpcClient::connect(&env.socket()).await;
    let status = client.call("auth.status", json!({})).await;
    let authorize = reqwest::Url::parse(
        status["result"]["chatgpt"]["authorization_url"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let fields: HashMap<_, _> = authorize.query_pairs().into_owned().collect();

    pty.send(b"p").await;
    show(&mut pty, "Paste the full redirect URL").await;
    pty.send(b"\x1b[200~fixture-invalid-redirect\x1b[201~\r")
        .await;
    show(&mut pty, "Couldn't submit the redirect URL").await;
    let redirect = format!(
        "{}?state={}&error=access_denied&error_description=fixture-private-redirect",
        fields["redirect_uri"], fields["state"],
    );
    pty.send(format!("\x1b[200~{redirect}\x1b[201~").as_bytes())
        .await;
    show(&mut pty, "Redirect URL entered").await;
    pty.send(b"\r").await;
    show(&mut pty, "ChatGPT sign-in was denied").await;
    assert!(!pty.contains_raw(b"fixture-invalid-redirect"));
    assert!(!pty.contains_raw(b"fixture-private-redirect"));

    pty.send(b"\x1b").await;
    show(&mut pty, "Provider sign-in").await;
    pty.send(b"\x1b").await;
    show(&mut pty, "Welcome to Paper").await;
    quit(pty).await;
    assert_eq!(
        client.call("daemon.stop", json!({})).await["result"]["stopping"],
        true
    );
    let output = output(daemon).await;
    assert!(output.status.success());
    for stream in [&output.stdout, &output.stderr] {
        let log = String::from_utf8_lossy(stream);
        assert!(!log.contains("fixture-invalid-redirect"));
        assert!(!log.contains("fixture-private-redirect"));
    }
}

#[tokio::test]
async fn plain_terminal_and_config_diagnostics() {
    let env = Env::new();
    let no_input = output(
        env.command(cli_binary())
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    )
    .await;
    assert_eq!(no_input.status.code(), Some(1));
    assert!(no_input.stdout.is_empty());
    let mut piped = env
        .command(cli_binary())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = piped.stdin.take().unwrap();
    let _ = stdin.write_all(b"piped prompt\n").await;
    drop(stdin);
    let piped = output(piped).await;
    assert_eq!(piped.status.code(), Some(1));
    assert!(piped.stdout.is_empty());
    assert!(String::from_utf8_lossy(&piped.stderr).contains("paper -p PROMPT"));

    let dir = env.config.join("paper");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    fs::write(&path, "[broken").unwrap();
    let doctor = output(env.command(cli_binary()).arg("doctor").spawn().unwrap()).await;
    assert_eq!(doctor.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(report["config"]["valid"], false);
    assert_eq!(report["daemon"]["reachable"], false);
    assert!(report["vge"]["available"].is_null());

    fs::write(
        &path,
        "# Preserve this comment\n[unrelated]\nplugin = 'retained'\n",
    )
    .unwrap();
    let mut daemon = env.command(daemon_binary()).spawn().unwrap();
    env.handshake().await;
    let mut a = RpcClient::connect(&env.socket()).await;
    let mut b = RpcClient::connect(&env.socket()).await;
    let (theme, model) = tokio::join!(
        a.call("config.set", json!({"key":"ui.theme","value":"dark"})),
        b.call(
            "config.set",
            json!({"key":"defaults.model","value":"openai/fixture-gpt"})
        ),
    );
    assert_eq!(theme["result"]["takes_effect"], "new_sheet");
    assert_eq!(model["result"]["takes_effect"], "daemon_restart");
    let saved = fs::read_to_string(&path).unwrap();
    for text in [
        "# Preserve this comment",
        "retained",
        "dark",
        "openai/fixture-gpt",
    ] {
        assert!(saved.contains(text));
    }
    assert!(a
        .call("config.set", json!({"key":"defaults.max_steps","value":-1}))
        .await
        .get("error")
        .is_some());
    assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    for (key, default, value) in [
        ("defaults.idle_compaction", json!(true), json!(false)),
        (
            "defaults.idle_compaction_min_tokens",
            json!(200000),
            json!(50000),
        ),
        ("defaults.idle_compaction_delay_secs", json!(3600), json!(0)),
    ] {
        assert_eq!(
            a.call("config.get", json!({"key":key})).await["result"]["value"],
            default
        );
        let set = a
            .call("config.set", json!({"key":key, "value":value}))
            .await;
        assert_eq!(set["result"]["value"], value);
        assert_eq!(set["result"]["takes_effect"], "daemon_restart");
    }
    for (key, value) in [
        ("defaults.idle_compaction_min_tokens", 0),
        ("defaults.idle_compaction_delay_secs", -1),
    ] {
        assert!(a
            .call("config.set", json!({"key":key, "value":value}))
            .await
            .get("error")
            .is_some());
    }
    let unlimited = a
        .call("config.set", json!({"key":"defaults.max_steps","value":0}))
        .await;
    assert_eq!(unlimited["result"]["value"], 0);
    assert_eq!(unlimited["result"]["takes_effect"], "daemon_restart");
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.contains("max_steps = 0"));
    // Refuse to replace a non-regular configuration file and leave its target intact.
    let backup = dir.join("saved.toml");
    fs::rename(&path, &backup).unwrap();
    std::os::unix::fs::symlink(&backup, &path).unwrap();
    assert!(a
        .call("config.set", json!({"key":"ui.theme","value":"light"}))
        .await
        .get("error")
        .is_some());
    assert_eq!(fs::read_to_string(&backup).unwrap(), saved);
    fs::rename(backup, &path).unwrap();
    assert_eq!(
        a.call("daemon.status", json!({})).await["result"]["default_selection"]["model"],
        "deepseek/deepseek-flash"
    );
    assert_eq!(
        a.call("daemon.stop", json!({})).await["result"]["stopping"],
        true
    );
    assert!(timeout(DEADLINE, daemon.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    let _daemon = env.command(daemon_binary()).spawn().unwrap();
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    assert_eq!(
        client.call("daemon.status", json!({})).await["result"]["default_selection"]["model"],
        "openai/fixture-gpt"
    );
}

async fn fixture_client(listener: &UnixListener) -> BufReader<UnixStream> {
    let (stream, _) = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
    let mut peer = BufReader::new(stream);
    let request = expect_cli_request(&mut peer, "initialize").await;
    reply_to_cli(
        &mut peer,
        &request,
        json!({
            "protocolVersion":rpc::PROTOCOL_VERSION,"serverInfo":{"name":"paperd"}
        }),
    )
    .await;
    expect_cli_request(&mut peer, "initialized").await;
    peer
}

#[tokio::test]
async fn welcome_model_picker_and_new_use_the_saved_plan_route() {
    let env = Env::new();
    fs::create_dir_all(env.socket().parent().unwrap()).unwrap();
    let listener = UnixListener::bind(env.socket()).unwrap();
    let mut terminal = signed_in(&env);
    terminal.probe(b"").await;
    let mut peer = fixture_client(&listener).await;
    let create = expect_cli_request(&mut peer, "session.create").await;
    let error = rpc::RpcError::new(-32602, "Sign in first")
        .with_data(json!({"kind":"credential_required"}));
    let response = rpc::response(create["id"].clone(), Err(error));
    peer.get_mut()
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
    drop(peer);
    show(&mut terminal, "Welcome to Paper").await;

    terminal.send(b"/model\r").await;
    let mut peer = fixture_client(&listener).await;
    let status = expect_cli_request(&mut peer, "auth.status").await;
    reply_to_cli(&mut peer, &status, json!({"chatgpt":{"accounts":[]}})).await;
    drop(peer);
    show(&mut terminal, "No saved ChatGPT sign-in").await;
    terminal.send(b"\x1b").await;
    show(&mut terminal, "Welcome to Paper").await;

    terminal.send(b"/model\r").await;
    let mut peer = fixture_client(&listener).await;
    let status = expect_cli_request(&mut peer, "auth.status").await;
    reply_to_cli(&mut peer, &status, json!({"chatgpt":{
        "active_account":"fixture-account", "accounts":[{"id":"fixture-account","signed_in":true}]
    }})).await;
    drop(peer);
    let mut peer = fixture_client(&listener).await;
    let catalog = expect_cli_request(&mut peer, "model.list").await;
    let route = json!({"provider":"openai","auth":"chatgpt_plan","account":"fixture-account"});
    assert_eq!(catalog["params"]["route"], route);
    let mut model = route.clone();
    model["model"] = json!("openai/fixture-gpt");
    reply_to_cli(&mut peer, &catalog, json!({"models":[model]})).await;
    show(&mut terminal, "Choose the first session model").await;
    terminal.send(b"\r").await;
    let mut peer = fixture_client(&listener).await;
    let create = expect_cli_request(&mut peer, "session.create").await;
    for key in ["provider", "auth", "account", "model"] {
        assert_eq!(create["params"][key], model[key]);
    }
    reply_to_cli(&mut peer, &create, json!({"session_id":"ses_fixture"})).await;
    let attach = expect_cli_request(&mut peer, "session.attach").await;
    reply_to_cli(&mut peer, &attach, json!({"session_id":"ses_fixture","watermark":1,"status":"idle","events":[{
        "v":1,"seq":1,"at":"2026-11-28T12:00:00Z","session_id":"ses_fixture","type":"session.created",
        "data":{"cwd":env.cwd,"model":model["model"],"route":route}
    }]})).await;
    show(&mut terminal, "Session ready").await;
    terminal.send(b"/model openai/changed-gpt\r").await;
    let update = expect_cli_request(&mut peer, "session.model").await;
    assert_eq!(update["params"]["model"], "openai/changed-gpt");
    model["model"] = json!("openai/changed-gpt");
    model["account"] = json!("changed-account");
    let event = rpc::notification(
        "session.event",
        json!({"v":1,"seq":2,"at":"2026-11-28T12:00:00Z",
        "session_id":"ses_fixture","type":"session.selection","data":model}),
    );
    peer.get_mut()
        .write_all(format!("{event}\n").as_bytes())
        .await
        .unwrap();
    reply_to_cli(&mut peer, &update, json!({"selection":model})).await;
    show(&mut terminal, "Selected openai/changed-gpt").await;
    terminal.send(b"/new\r").await;
    let mut new_peer = fixture_client(&listener).await;
    let create = expect_cli_request(&mut new_peer, "session.create").await;
    assert!(create["params"]["name"].is_null());
    for key in ["provider", "auth", "account", "model"] {
        assert_eq!(create["params"][key], model[key]);
    }
    quit(terminal).await;
}

#[tokio::test]
async fn interactive_browser_paste_reports_unsupported_daemon() {
    let env = Env::new();
    fs::create_dir_all(env.socket().parent().unwrap()).unwrap();
    let listener = UnixListener::bind(env.socket()).unwrap();
    let mut terminal = signed_in(&env);
    terminal.probe(b"").await;

    let mut peer = fixture_client(&listener).await;
    let create = expect_cli_request(&mut peer, "session.create").await;
    let error = rpc::RpcError::new(-32602, "Sign in first")
        .with_data(json!({"kind":"credential_required"}));
    let response = rpc::response(create["id"].clone(), Err(error));
    peer.get_mut()
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
    drop(peer);
    show(&mut terminal, "Welcome to Paper").await;
    terminal.send(b"/login\r\r").await;

    let mut peer = fixture_client(&listener).await;
    let status = expect_cli_request(&mut peer, "auth.status").await;
    reply_to_cli(
        &mut peer,
        &status,
        json!({"chatgpt":{
            "pending":true,"flow_id":"test-flow","authorization_url":"http://127.0.0.1/fixture"
        }}),
    )
    .await;
    drop(peer);

    // Keep the first poll outstanding until entering the paste screen aborts it.
    let mut poll = fixture_client(&listener).await;
    expect_cli_request(&mut poll, "auth.status").await;
    show(&mut terminal, "p Paste redirect URL").await;
    terminal.send(b"p").await;
    show(&mut terminal, "Paste the full redirect URL").await;
    drop(poll);

    let redirect = "http://127.0.0.1:44581/auth/callback?code=private-fixture-code&state=fixture";
    terminal
        .send(format!("\x1b[200~{redirect}\x1b[201~\r").as_bytes())
        .await;
    let mut peer = fixture_client(&listener).await;
    let request = expect_cli_request(&mut peer, "auth.redirect").await;
    assert_eq!(request["params"]["flow_id"], "test-flow");
    assert_eq!(request["params"]["redirect_url"], redirect);
    let error = rpc::RpcError::new(-32601, "Unknown RPC method");
    let response = rpc::response(request["id"].clone(), Err(error));
    peer.get_mut()
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();

    show(
        &mut terminal,
        "Install the matching paperd version and restart the daemon",
    )
    .await;
    assert!(terminal.screen.text("chrome", "start a fresh sign-in"));
    assert!(!terminal.screen.text("chrome", "Copy the full URL"));
    assert!(!terminal.contains_raw(b"private-fixture-code"));
    terminal.send(b"\x1b").await;
    show(&mut terminal, "Provider sign-in").await;
    terminal.send(b"\x1b").await;
    show(&mut terminal, "Welcome to Paper").await;
    quit(terminal).await;
}

#[tokio::test]
async fn interactive_browser_recovers_status_and_pins_first_turn() {
    let env = Env::new();
    fs::create_dir_all(env.socket().parent().unwrap()).unwrap();
    let listener = UnixListener::bind(env.socket()).unwrap();
    let mut terminal = signed_in(&env);
    terminal.probe(b"").await;

    let mut peer = fixture_client(&listener).await;
    let create = expect_cli_request(&mut peer, "session.create").await;
    let error = rpc::RpcError::new(-32602, "Sign in first")
        .with_data(json!({"kind":"credential_required"}));
    peer.get_mut()
        .write_all(format!("{}\n", rpc::response(create["id"].clone(), Err(error))).as_bytes())
        .await
        .unwrap();
    drop(peer);
    show(&mut terminal, "Welcome to Paper").await;
    terminal.send(b"/login\r\r").await;

    let mut peer = fixture_client(&listener).await;
    let status = expect_cli_request(&mut peer, "auth.status").await;
    reply_to_cli(
        &mut peer,
        &status,
        json!({"chatgpt":{
            "pending":true,"flow_id":"test-flow","authorization_url":"http://127.0.0.1/fixture"
        }}),
    )
    .await;
    drop(peer);

    // Connection loss after the browser callback and before status acknowledgement.
    let mut peer = fixture_client(&listener).await;
    expect_cli_request(&mut peer, "auth.status").await;
    drop(peer);
    let mut peer = fixture_client(&listener).await;
    let status = expect_cli_request(&mut peer, "auth.status").await;
    reply_to_cli(
        &mut peer,
        &status,
        json!({"chatgpt":{
            "pending":false,"flow_id":"test-flow","account":"fixture-account"
        }}),
    )
    .await;
    drop(peer);

    let mut peer = fixture_client(&listener).await;
    let catalog = expect_cli_request(&mut peer, "model.list").await;
    let route = json!({"provider":"openai","auth":"chatgpt_plan","account":"fixture-account"});
    assert_eq!(catalog["params"]["route"], route);
    let mut model = route.clone();
    model["model"] = json!("openai/fixture-gpt");
    reply_to_cli(&mut peer, &catalog, json!({"models":[model],"errors":[]})).await;
    drop(peer);
    show(&mut terminal, "Choose the first session model").await;
    assert!(terminal.screen.text("chrome", "ChatGPT plan"));
    terminal.send(b"\r").await;

    let mut peer = fixture_client(&listener).await;
    let created = expect_cli_request(&mut peer, "session.create").await;
    assert_eq!(created["params"]["cwd"], json!(env.cwd));
    assert_eq!(created["params"]["name"], "first-sheet");
    for key in ["provider", "auth", "account", "model"] {
        assert_eq!(created["params"][key], model[key]);
    }
    let error = rpc::RpcError::new(-32000, "Retry fixture creation");
    peer.get_mut()
        .write_all(format!("{}\n", rpc::response(created["id"].clone(), Err(error))).as_bytes())
        .await
        .unwrap();
    drop(peer);
    show(&mut terminal, "Retry fixture creation").await;
    terminal.send(b"/retry\r").await;

    let mut peer = fixture_client(&listener).await;
    let retried = expect_cli_request(&mut peer, "session.create").await;
    assert_eq!(retried["params"], created["params"]);
    reply_to_cli(&mut peer, &retried, json!({"session_id":"ses_fixture"})).await;
    let attach = expect_cli_request(&mut peer, "session.attach").await;
    assert_eq!(attach["params"]["session_id"], "ses_fixture");
    drop(peer);
    show(&mut terminal, "Session created. Enter /retry to attach.").await;
    terminal.send(b"/retry\r").await;

    let mut peer = fixture_client(&listener).await;
    let attached = expect_cli_request(&mut peer, "session.attach").await;
    assert_eq!(attached["params"], attach["params"]);
    reply_to_cli(
        &mut peer,
        &attached,
        json!({
            "session_id":"ses_fixture","watermark":1,"status":"idle","events":[{
                "v":1,"seq":1,"at":"2026-11-28T12:00:00Z","session_id":"ses_fixture",
                "type":"session.created","data":{"cwd":env.cwd,"model":model["model"],"route":route}
            }]
        }),
    )
    .await;
    show(&mut terminal, "Session ready").await;
    terminal.send(b"first plan prompt\r").await;
    let prompt = expect_cli_request(&mut peer, "session.prompt").await;
    assert_eq!(prompt["params"]["session_id"], "ses_fixture");
    assert_eq!(prompt["params"]["text"], "first plan prompt");
    reply_to_cli(&mut peer, &prompt, json!({"turn_id":"turn_fixture"})).await;
    assert!(timeout(Duration::from_millis(100), peer.fill_buf())
        .await
        .is_err());
    quit(terminal).await;
}
