#[path = "support/interactive.rs"]
mod interactive;
#[path = "support/m6.rs"]
mod m6;
#[path = "support/workspace.rs"]
mod workspace;

use futures_util::StreamExt as _;
use paper_core::{
    event::{Event, Outcome, Record},
    ids::ToolCallId,
    rpc::{self, MAX_RESPONSE_BYTES},
    tool::ToolCall,
};
use paper_daemon::server::Server;
use paper_providers::{
    CompletionRequest, EventStream, Message, Provider, ProviderEvent, StopReason,
};
use paper_session::Journal;
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream, UnixListener, UnixStream},
    process::{Child, Command},
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(10);
const TEST_KEY: &str = "paper-fixture-key-sentinel";
const DAEMON: &str = env!("CARGO_BIN_EXE_paperd");

fn installed_bin_dir() -> Option<PathBuf> {
    std::env::var_os("PAPER_TEST_BIN_DIR").map(PathBuf::from)
}

fn daemon_binary() -> &'static Path {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY.get_or_init(|| {
        installed_bin_dir().map_or_else(|| PathBuf::from(DAEMON), |dir| dir.join("paperd"))
    })
}

fn cli_binary() -> &'static Path {
    static CLI: OnceLock<PathBuf> = OnceLock::new();
    CLI.get_or_init(|| {
        if let Some(path) = installed_bin_dir() {
            return path.join("paper");
        }
        let target = Path::new(DAEMON).parent().unwrap();
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        // Cargo exposes paths to binaries from the package under test only.
        let mut build = std::process::Command::new(env!("CARGO"));
        if target.ends_with("release") {
            build.arg("build").arg("--release");
        } else {
            build.arg("build");
        }
        let status = build
            .args(["--locked", "--quiet", "-p", "paper-cli", "--target-dir"])
            .arg(target.parent().unwrap())
            .current_dir(workspace)
            .status()
            .unwrap();
        assert!(status.success());
        target.join("paper")
    })
}

// Allow one 3000-byte exchange before the soft limit and two before
// the hard limit, independent of the tool registry and system prompt size.
fn compact_test_context() -> paper_core::config::ContextLimits {
    let fixed = (serde_json::to_vec(&paper_tools::definitions())
        .unwrap()
        .len()
        + include_str!("../src/instructions.md").len())
        / 4;
    let context_window = fixed + 1975;
    paper_core::config::ContextLimits {
        context_window,
        compaction_threshold: (fixed + 975) as f64 / context_window as f64,
        idle_compaction: false,
        ..Default::default()
    }
}

struct Env {
    _root: tempfile::TempDir,
    cwd: PathBuf,
    config: PathBuf,
    runtime: PathBuf,
    state: PathBuf,
}

impl Env {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("paper-m0-")
            .tempdir_in("/tmp")
            .unwrap();
        let cwd = root.path().join("repo");
        let config = root.path().join("config");
        let runtime = root.path().join("run");
        let state = root.path().join("state");
        fs::create_dir(&cwd).unwrap();
        fs::write(cwd.join("note.txt"), "draft\n").unwrap();
        Self {
            _root: root,
            cwd,
            config,
            runtime,
            state,
        }
    }

    fn socket(&self) -> PathBuf {
        self.runtime.join("paper/paperd.sock")
    }
    fn paper_state(&self) -> PathBuf {
        self.state.join("paper")
    }

    fn command(&self, executable: impl AsRef<Path>) -> Command {
        let mut command = Command::new(executable.as_ref());
        command
            .env_clear()
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_STATE_HOME", &self.state)
            .env("M0_FIXTURE_KEY", TEST_KEY)
            .current_dir(&self.cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    fn cli(&self, prompt: &str) -> Child {
        self.command(cli_binary())
            .args(["-p", prompt])
            .spawn()
            .unwrap()
    }

    async fn daemon(&self, base_url: &str) -> Child {
        self.daemon_from(base_url, daemon_binary()).await
    }

    async fn daemon_from(&self, base_url: &str, binary: &Path) -> Child {
        fs::create_dir_all(self.config.join("paper")).unwrap();
        fs::write(self.config.join("paper/config.toml"), format!(
            "[providers.deepseek]\nbase_url = {base_url:?}\napi_key_env = 'M0_FIXTURE_KEY'\nidle_timeout_secs = 1\n",
        )).unwrap();
        let path = std::env::join_paths([
            self._root.path().join("bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
        ])
        .unwrap();
        let daemon = self.command(binary).env("PATH", path).spawn().unwrap();
        self.handshake().await;
        daemon
    }

    async fn handshake(&self) {
        timeout(DEADLINE, async {
            let mut stream = loop {
                if let Ok(stream) = UnixStream::connect(self.socket()).await { break stream; }
                sleep(Duration::from_millis(10)).await;
            };
            stream.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"test\",\"version\":\"0\"}}}\n").await.unwrap();
            let response = rpc::read_frame(&mut BufReader::new(stream), &mut Vec::new(), MAX_RESPONSE_BYTES).await.unwrap().unwrap();
            let value: Value = serde_json::from_slice(&response).unwrap();
            assert_eq!(value["result"]["serverInfo"]["name"], "paperd");
        }).await.expect("daemon handshake deadline");
        assert_eq!(
            fs::metadata(self.socket()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(self.socket().parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    async fn journal(&self) -> (Vec<Record>, String) {
        timeout(DEADLINE, async {
            loop {
                let directory = self.paper_state().join("sessions");
                if let Ok(entries) = fs::read_dir(directory) {
                    let entries = entries.collect::<Result<Vec<_>, _>>().unwrap();
                    assert!(entries.len() <= 1);
                    if let Some(entry) = entries.first() {
                        let file = entry.path().join("events.jsonl");
                        if let Ok(records) = Journal::read_path_after(&file, 0) {
                            if records.last().is_some_and(|record| {
                                matches!(
                                    record.event,
                                    Event::TurnCompleted(_) | Event::TurnFailed(_)
                                )
                            }) {
                                return (records, fs::read_to_string(file).unwrap());
                            }
                        }
                    }
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("journal terminal deadline")
    }
}

async fn output(child: Child) -> Output {
    timeout(DEADLINE, child.wait_with_output())
        .await
        .expect("process deadline")
        .unwrap()
}

fn signal(child: &Child, signal: libc::c_int) {
    let id = child.id().unwrap();
    // SAFETY: signal a live test subprocess by its PID.
    assert_eq!(unsafe { libc::kill(id as libc::pid_t, signal) }, 0);
}

async fn stop(daemon: Child) {
    signal(&daemon, libc::SIGTERM);
    let stopped = output(daemon).await;
    assert!(stopped.status.success(), "{:?}", stopped);
}

fn text(records: &[Record]) -> String {
    records
        .iter()
        .filter_map(|r| match &r.event {
            Event::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

struct Scripted;

#[async_trait::async_trait]
impl Provider for Scripted {
    async fn stream(
        &self,
        request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> anyhow::Result<EventStream> {
        let prompt = request
            .history
            .iter()
            .find_map(|item| match item {
                Message::User(text) => Some(text.clone()),
                _ => None,
            })
            .unwrap();
        Ok(Box::pin(futures_util::stream::unfold(0, move |step| {
            let prompt = prompt.clone();
            async move {
                let event = match (prompt.as_str(), step) {
                    ("limit", 0) => ProviderEvent::ToolCall(ToolCall {
                        id: ToolCallId("scripted-call".into()),
                        name: "fs.read".into(),
                        arguments: r#"{"path":"note.txt"}"#.into(),
                    }),
                    ("limit", 1) => ProviderEvent::Done(StopReason::ToolCalls),
                    (_, 0) => ProviderEvent::TextDelta("first ".into()),
                    (_, 1) => {
                        sleep(Duration::from_millis(250)).await;
                        ProviderEvent::TextDelta("last\n".into())
                    }
                    (_, 2) => ProviderEvent::Done(StopReason::Stop),
                    _ => return None,
                };
                Some((Ok(event), step + 1))
            }
        })))
    }
}

#[tokio::test]
async fn injected_provider_streams_and_detached_turn_finishes() {
    for prompt in ["success", "detach", "limit"] {
        let env = Env::new();
        let server = Server::bind(
            &env.socket(),
            env.paper_state(),
            "scripted".into(),
            Arc::new(Scripted),
            1,
            vec![],
        )
        .unwrap();
        let stop = CancellationToken::new();
        let served = tokio::spawn(server.serve(stop.clone()));
        env.handshake().await;
        let mut cli = env.cli(prompt);
        if prompt == "detach" {
            let mut prefix = [0; 6];
            timeout(
                DEADLINE,
                cli.stdout.as_mut().unwrap().read_exact(&mut prefix),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(&prefix, b"first ");
            cli.kill().await.unwrap();
        } else {
            let result = output(cli).await;
            if prompt == "success" {
                assert!(result.status.success(), "{result:?}");
                assert_eq!(result.stdout, b"first last\n");
            } else {
                assert!(!result.status.success());
                assert!(String::from_utf8_lossy(&result.stderr).contains("1 round limit"));
            }
        }
        let (records, _) = env.journal().await;
        if prompt == "limit" {
            assert!(
                matches!(&records.last().unwrap().event, Event::TurnFailed(t) if t.outcome == Outcome::StepLimit)
            );
            assert!(records
                .iter()
                .any(|r| matches!(r.event, Event::ToolCompleted { .. })));
        } else {
            assert_eq!(text(&records), "first last\n");
            assert!(matches!(
                records.last().unwrap().event,
                Event::TurnCompleted(_)
            ));
        }
        stop.cancel();
        timeout(DEADLINE, served).await.unwrap().unwrap().unwrap();
        assert!(!env.socket().exists());
    }
}

enum Response {
    Status(u16),
    Stream(String),
    Stall(String),
    Delayed(String, String, tokio::sync::oneshot::Receiver<()>),
}

async fn mock(responses: Vec<Response>) -> (String, JoinHandle<Vec<Value>>) {
    mock_at("POST /v1/chat/completions HTTP/1.1\r\n", responses).await
}

async fn mock_at(
    request_line: &'static str,
    responses: Vec<Response>,
) -> (String, JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
            let mut socket = loop {
                let (socket, _) = timeout(DEADLINE, listener.accept())
                    .await
                    .expect("missing HTTP request")
                    .unwrap();
                let mut socket = BufReader::new(socket);
                if let Some(request) = read_request_or_balance(&mut socket, request_line).await {
                    requests.push(request);
                    break socket;
                }
            };
            let socket = socket.get_mut();
            match response {
                Response::Status(status) => {
                    let headers = format!(
                        "HTTP/1.1 {status} Mock\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        TEST_KEY.len()
                    );
                    socket.write_all(headers.as_bytes()).await.unwrap();
                    socket.write_all(TEST_KEY.as_bytes()).await.unwrap();
                }
                Response::Stream(events) => {
                    send_sse(socket, &events).await;
                    socket.write_all(b"0\r\n\r\n").await.unwrap();
                }
                Response::Delayed(initial, final_events, resume) => {
                    send_sse(socket, &initial).await;
                    timeout(DEADLINE, resume).await.unwrap().unwrap();
                    send_chunks(socket, &final_events).await;
                    socket.write_all(b"0\r\n\r\n").await.unwrap();
                }
                Response::Stall(events) => {
                    send_sse(socket, &events).await;
                    // Hold the connection open until the client times out.
                    let mut end = [0];
                    assert_eq!(
                        timeout(DEADLINE, socket.read(&mut end))
                            .await
                            .unwrap()
                            .unwrap(),
                        0
                    );
                }
            }
        }
        requests
    });
    (url, task)
}

async fn read_request(socket: &mut BufReader<TcpStream>, request_line: &str) -> Value {
    read_request_or_balance(socket, request_line).await.unwrap()
}

async fn read_request_or_balance(
    socket: &mut BufReader<TcpStream>,
    request_line: &str,
) -> Option<Value> {
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    let balance = matches!(
        line.as_str(),
        "GET /v1/user/balance HTTP/1.1\r\n" | "GET /user/balance HTTP/1.1\r\n"
    );
    if !balance {
        assert_eq!(line, request_line);
    }
    let mut length = None;
    let mut auth = None;
    loop {
        line.clear();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.trim_end().split_once(':').unwrap();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = Some(value.trim().parse().unwrap()),
            "authorization" => auth = Some(value.trim().to_owned()),
            _ => {}
        }
    }
    assert_eq!(auth.as_deref(), Some(format!("Bearer {TEST_KEY}").as_str()));
    if balance {
        let body = r#"{"balance_infos":[{"currency":"USD","total_balance":"12.34"}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        );
        socket
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        return None;
    }
    let mut body = vec![0; length.unwrap()];
    socket.read_exact(&mut body).await.unwrap();
    Some(serde_json::from_slice(&body).unwrap())
}

async fn send_sse(socket: &mut TcpStream, events: &str) {
    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
    send_chunks(socket, events).await;
}

async fn send_chunks(socket: &mut TcpStream, events: &str) {
    for piece in events.as_bytes().chunks(7) {
        socket
            .write_all(format!("{:x}\r\n", piece.len()).as_bytes())
            .await
            .unwrap();
        socket.write_all(piece).await.unwrap();
        socket.write_all(b"\r\n").await.unwrap();
    }
}

fn choice(delta: Value, finish: Option<&str>) -> String {
    frame(json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]}))
}

fn frame(value: Value) -> String {
    format!("data: {value}\r\n\r\n")
}

fn fragment(index: usize, id: Option<&str>, name: Option<&str>, args: &str) -> Value {
    json!({"index":index,"id":id,"function":{"name":name,"arguments":args}})
}

fn done(reason: &str) -> String {
    frame(
        json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}],
        "usage":{"prompt_tokens":9,"completion_tokens":3,"total_tokens":12}}),
    ) + "data: [DONE]\r\n\r\n"
}

fn tool(id: &str, name: &str, args: Value) -> String {
    choice(
        json!({"tool_calls":[fragment(0, Some(id), Some(name), &args.to_string())]}),
        None,
    ) + &done("tool_calls")
}

fn result(request: &Value, id: &str) -> Value {
    let messages = request["messages"].as_array().unwrap();
    let message = messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
        .unwrap();
    serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn real_binaries_read_recover_edit_check_and_stream() {
    let first = choice(
        json!({"content":"Checking 雪. ","reasoning_content":"Inspect first",
        "tool_calls":[fragment(4,Some("read"),Some("fs_read"),"{\"pa"), fragment(2,Some("bad"),Some("fs_edit"),"{broken")]}),
        None,
    ) + &choice(
        json!({"tool_calls":[fragment(4,None,None,"th\":\"note.txt\"}")]}),
        None,
    ) + &done("tool_calls");
    let final_response = choice(json!({"content":"Ready. paper-fixture-"}), None)
        + &choice(json!({"content":"key-sentinel\n"}), None)
        + &done("stop");
    let (url, mock) = mock(vec![
        Response::Status(429),
        Response::Stream(first),
        Response::Stream(tool(
            "edit",
            "fs_edit",
            json!({"path":"note.txt","old_string":"draft","new_string":"ready"}),
        )),
        Response::Stream(tool(
            "check",
            "shell_run",
            json!({"command":"test -z \"${M0_FIXTURE_KEY+x}\" && paper-m0-check-note"}),
        )),
        Response::Stream(final_response),
    ])
    .await;
    let env = Env::new();
    let bin = env._root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let executable = bin.join("paper-m0-check-note");
    fs::write(&executable, "#!/bin/sh\ncat note.txt\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let daemon = env.daemon(&url).await;
    let second = output(env.command(daemon_binary()).spawn().unwrap()).await;
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("address already in use"));

    let result_process = output(env.cli("Read, edit, check, and report")).await;
    assert!(result_process.status.success(), "{result_process:?}");
    assert_eq!(
        fs::read_to_string(env.cwd.join("note.txt")).unwrap(),
        "ready\n"
    );
    let (records, raw) = env.journal().await;
    assert_eq!(text(&records), "Checking 雪. Ready. [REDACTED]\n");
    assert_eq!(result_process.stdout, text(&records).as_bytes());
    assert!(!raw.contains(TEST_KEY));
    assert!(records
        .windows(2)
        .all(|pair| pair[0].seq + 1 == pair[1].seq));
    let actual: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.event {
            Event::ToolStarted { call_id, .. } => Some(call_id.0.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(actual, ["read", "bad", "edit", "check"]);
    let requests = mock.await.unwrap();
    assert_eq!(requests[0], requests[1]);
    assert_eq!(requests[0]["model"], "deepseek-flash");
    assert_eq!(requests[0]["tools"][0]["function"]["name"], "fs_read");
    assert_eq!(
        requests[0]["tools"][0]["function"]["parameters"]["additionalProperties"],
        false
    );
    assert_eq!(
        requests[2]["messages"][2]["reasoning_content"],
        "Inspect first"
    );
    assert_eq!(requests[2]["messages"][2]["tool_calls"][0]["id"], "read");
    assert_eq!(requests[2]["messages"][3]["tool_call_id"], "read");
    assert_eq!(requests[2]["messages"][4]["tool_call_id"], "bad");
    assert_eq!(result(&requests[2], "read")["data"]["lines"], "1\tdraft\n");
    assert_eq!(
        result(&requests[2], "bad")["error"]["code"],
        "invalid_arguments"
    );
    assert_eq!(result(&requests[3], "edit")["ok"], true);
    assert_eq!(result(&requests[4], "check")["data"]["stdout"], "ready\n");
    stop(daemon).await;
    assert!(!env.socket().exists());
}

#[tokio::test]
async fn ctrl_c_cancels_the_real_daemons_shell_group() {
    let (url, mock) = mock(vec![Response::Stream(
        choice(json!({"content":"Working. "}), None)
            + &tool(
                "shell",
                "shell_run",
                json!({"command":"(sleep 2; touch escaped) & touch started; wait"}),
            ),
    )])
    .await;
    let env = Env::new();
    let daemon = env.daemon(&url).await;
    let mut cli = env.cli("Run a command");
    let mut prefix = [0; 9];
    timeout(
        DEADLINE,
        cli.stdout.as_mut().unwrap().read_exact(&mut prefix),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&prefix, b"Working. ");
    timeout(DEADLINE, async {
        while !env.cwd.join("started").exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    signal(&cli, libc::SIGINT);
    let cli = output(cli).await;
    assert_eq!(cli.status.code(), Some(130));
    assert!(cli.stdout.is_empty());
    let (records, _) = env.journal().await;
    assert!(
        matches!(&records.last().unwrap().event, Event::TurnFailed(t) if t.interrupted && t.outcome == Outcome::Cancelled)
    );
    assert!(records.iter().any(|r| matches!(&r.event, Event::ToolCompleted {result,..} if result.error.as_ref().is_some_and(|e| e.code == "cancelled"))));
    mock.await.unwrap();
    stop(daemon).await;
    sleep(Duration::from_millis(2100)).await;
    assert!(!env.cwd.join("escaped").exists());
}

#[tokio::test]
async fn http_errors_preserve_partial_text_and_do_not_dispatch_unfinished_calls() {
    let partial = choice(
        json!({"content":"Partial ", "tool_calls":[fragment(
            0, Some("pending"), Some("fs_write"), r#"{"path":"forbidden","content":"unexpected"}"#,
        )]}),
        None,
    ) + &choice(json!({}), Some("tool_calls"));
    for (response, expected, stdout) in [
        (Response::Status(400), "HTTP 400", ""),
        (
            Response::Stream(partial.clone()),
            "stream ended before its final marker",
            "Partial ",
        ),
        (Response::Stall(partial), "stream idle timeout", "Partial "),
    ] {
        let (url, mock) = mock(vec![response]).await;
        let env = Env::new();
        let daemon = env.daemon(&url).await;
        let cli = output(env.cli("Try a turn")).await;
        assert!(!cli.status.success());
        assert_eq!(cli.stdout, stdout.as_bytes());
        assert!(
            String::from_utf8_lossy(&cli.stderr).contains(expected),
            "{cli:?}"
        );
        let (records, raw) = env.journal().await;
        assert!(
            matches!(&records.last().unwrap().event, Event::TurnFailed(t) if t.outcome == Outcome::ProviderFailure)
        );
        assert!(!records
            .iter()
            .any(|r| matches!(r.event, Event::ToolStarted { .. })));
        assert!(!env.cwd.join("forbidden").exists());
        assert!(!raw.contains(TEST_KEY));
        assert_eq!(mock.await.unwrap().len(), 1);
        stop(daemon).await;
    }
}

struct GatedProvider(Arc<tokio::sync::Semaphore>);

#[async_trait::async_trait]
impl Provider for GatedProvider {
    async fn stream(
        &self,
        _request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> anyhow::Result<EventStream> {
        let gate = self.0.clone();
        Ok(Box::pin(
            futures_util::stream::once(async move {
                gate.acquire().await.unwrap().forget();
                Ok(ProviderEvent::TextDelta("done".into()))
            })
            .chain(futures_util::stream::iter([Ok(ProviderEvent::Done(
                StopReason::Stop,
            ))])),
        ))
    }
}

struct RpcClient {
    socket: BufReader<UnixStream>,
    next_id: u64,
}

impl RpcClient {
    async fn connect(path: &Path) -> Self {
        let socket = UnixStream::connect(path).await.unwrap();
        let mut client = Self {
            socket: BufReader::new(socket),
            next_id: 0,
        };
        assert_eq!(
            client
                .call(
                    "initialize",
                    json!({
                        "clientInfo":{"name":"test","version":"0"}
                    })
                )
                .await["result"]["protocolVersion"],
            1
        );
        client
            .send(rpc::notification("initialized", json!({})))
            .await;
        client
    }

    async fn send(&mut self, value: Value) {
        let mut bytes = serde_json::to_vec(&value).unwrap();
        bytes.push(b'\n');
        self.socket.get_mut().write_all(&bytes).await.unwrap();
    }

    async fn read(&mut self) -> Value {
        let frame = rpc::read_frame(&mut self.socket, &mut Vec::new(), MAX_RESPONSE_BYTES)
            .await
            .unwrap()
            .unwrap();
        serde_json::from_slice(&frame).unwrap()
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        loop {
            let frame = self.read().await;
            if frame["id"] == id {
                return frame;
            }
            assert!(matches!(
                frame["method"].as_str(),
                Some("session.event" | "session.events")
            ));
        }
    }

    async fn through_completion(&mut self, mut seq: u64) -> u64 {
        loop {
            let frame = self.read().await;
            assert!(matches!(
                frame["method"].as_str(),
                Some("session.event" | "session.events")
            ));
            let record: Record = serde_json::from_value(frame["params"].clone()).unwrap();
            seq += 1;
            assert_eq!(record.seq, seq);
            match record.event {
                Event::TurnCompleted(_) => return seq,
                Event::TurnFailed(terminal) => panic!("unexpected failure {terminal:?}"),
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn attach_while_busy_and_ignore_cancellation_for_a_previous_turn() {
    timeout(DEADLINE, async {
        let env = Env::new();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let server = Server::bind(
            &env.socket(),
            env.paper_state(),
            "scripted".into(),
            Arc::new(GatedProvider(gate.clone())),
            1,
            vec![],
        )
        .unwrap();
        let stop = CancellationToken::new();
        let served = tokio::spawn(server.serve(stop.clone()));
        let mut first = RpcClient::connect(&env.socket()).await;
        let mut second = RpcClient::connect(&env.socket()).await;
        let session = first.call("session.create", json!({"cwd":env.cwd})).await["result"]
            ["session_id"]
            .clone();
        let valid_prompt = json!({"session_id":session,"text":"Go"});
        let first_id =
            first.call("session.prompt", valid_prompt.clone()).await["result"]["turn_id"].clone();
        assert_eq!(
            second.call("session.prompt", valid_prompt.clone()).await["error"]["code"],
            -32002
        );
        let snapshot = second
            .call(
                "session.attach",
                json!({"session_id":session,"lastEventId":2}),
            )
            .await["result"]
            .clone();
        assert_eq!(snapshot["status"], "busy");
        assert_eq!(snapshot["watermark"], 5);
        assert_eq!(
            snapshot["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["seq"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [3, 4, 5]
        );
        gate.add_permits(1);
        let first_terminal = second.through_completion(5).await;

        let second_id =
            first.call("session.prompt", valid_prompt).await["result"]["turn_id"].clone();
        assert_ne!(second_id, first_id);
        let cancelled = first
            .call(
                "session.cancel",
                json!({"session_id":session,"turn_id":first_id}),
            )
            .await;
        assert_eq!(cancelled["result"]["cancelled"], false);
        gate.add_permits(1);
        second.through_completion(first_terminal).await;
        stop.cancel();
        served.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

async fn cli_peer(env: &Env) -> (Child, BufReader<UnixStream>) {
    cli_peer_with_args(env, &[]).await
}

async fn cli_peer_with_args(env: &Env, args: &[&str]) -> (Child, BufReader<UnixStream>) {
    let socket = env.socket();
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    let cli = env
        .command(cli_binary())
        .args(["-p", "Test startup"])
        .args(args)
        .spawn()
        .unwrap();
    let (socket, _) = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
    (cli, BufReader::new(socket))
}

async fn expect_cli_request(peer: &mut BufReader<UnixStream>, method: &str) -> Value {
    let mut pending = Vec::new();
    let frame = timeout(
        DEADLINE,
        rpc::read_frame(peer, &mut pending, rpc::MAX_REQUEST_BYTES),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    let request: Value = serde_json::from_slice(&frame).unwrap();
    assert_eq!(request["method"], method);
    request
}

async fn reply_to_cli(peer: &mut BufReader<UnixStream>, request: &Value, result: Value) {
    let response = rpc::response(request["id"].clone(), Ok(result));
    peer.get_mut()
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
}

#[tokio::test]
async fn ctrl_c_exits_promptly_while_handshake_is_stalled() {
    let env = Env::new();
    let (cli, mut peer) = cli_peer(&env).await;
    expect_cli_request(&mut peer, "initialize").await;
    // Keep the connection open without sending an initialize response.
    signal(&cli, libc::SIGINT);
    let result = timeout(Duration::from_secs(2), cli.wait_with_output())
        .await
        .expect("CLI did not exit while the handshake was stalled")
        .unwrap();
    assert_eq!(result.status.code(), Some(130), "{result:?}");
    drop(peer);
}

#[tokio::test]
async fn ctrl_c_cancels_a_prompt_with_acknowledgement_in_flight() {
    let env = Env::new();
    let (cli, mut peer) = cli_peer(&env).await;
    let initialize = expect_cli_request(&mut peer, "initialize").await;
    reply_to_cli(
        &mut peer,
        &initialize,
        json!({
            "protocolVersion":rpc::PROTOCOL_VERSION, "serverInfo":{"name":"paperd"}
        }),
    )
    .await;
    expect_cli_request(&mut peer, "initialized").await;
    let create = expect_cli_request(&mut peer, "session.create").await;
    reply_to_cli(&mut peer, &create, json!({"session_id":"ses_waiting"})).await;
    let attach = expect_cli_request(&mut peer, "session.attach").await;
    reply_to_cli(&mut peer, &attach, json!({"watermark":0})).await;
    let prompt = expect_cli_request(&mut peer, "session.prompt").await;
    let accepted = rpc::response(prompt["id"].clone(), Ok(json!({"turn_id":"turn_accepted"})));
    let frame = format!("{accepted}\n");
    peer.get_mut()
        .write_all(&frame.as_bytes()[..10])
        .await
        .unwrap();
    signal(&cli, libc::SIGINT);
    sleep(Duration::from_millis(50)).await;
    peer.get_mut()
        .write_all(&frame.as_bytes()[10..])
        .await
        .unwrap();
    let cancel = expect_cli_request(&mut peer, "session.cancel").await;
    assert_eq!(
        cancel["params"],
        json!({"session_id":"ses_waiting","turn_id":"turn_accepted"})
    );
    reply_to_cli(&mut peer, &cancel, json!({"cancelled":true})).await;
    let result = output(cli).await;
    assert_eq!(result.status.code(), Some(130), "{result:?}");
}

#[path = "support/durable.rs"]
mod durable;

#[tokio::test]
async fn json_interrupt_reports_unknown_daemon_outcome() {
    async fn check(format: &str, response: &str, expected: &str) {
        let env = Env::new();
        let (mut cli, mut peer) = cli_peer_with_args(&env, &["--output-format", format]).await;
        let initialize = expect_cli_request(&mut peer, "initialize").await;
        reply_to_cli(
            &mut peer,
            &initialize,
            json!({
                "protocolVersion":rpc::PROTOCOL_VERSION, "serverInfo":{"name":"paperd"}
            }),
        )
        .await;
        expect_cli_request(&mut peer, "initialized").await;
        let create = expect_cli_request(&mut peer, "session.create").await;
        reply_to_cli(&mut peer, &create, json!({"session_id":"ses_waiting"})).await;
        let attach = expect_cli_request(&mut peer, "session.attach").await;
        reply_to_cli(&mut peer, &attach, json!({"watermark":0})).await;
        let prompt = expect_cli_request(&mut peer, "session.prompt").await;
        reply_to_cli(&mut peer, &prompt, json!({"turn_id":"turn_running"})).await;
        let mut streaming = if format == "stream-json" {
            let notice = rpc::notification(
                "session.event",
                json!({
                    "v":1,"session_id":"ses_waiting","turn_id":"turn_running","seq":1,
                    "at":"2026-11-29T00:00:00Z","type":"text.delta","data":{"text":"Partial"},
                }),
            );
            peer.get_mut()
                .write_all(format!("{notice}\n").as_bytes())
                .await
                .unwrap();
            let mut stdout = BufReader::new(cli.stdout.take().unwrap());
            let mut first = String::new();
            timeout(DEADLINE, stdout.read_line(&mut first))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&first).unwrap()["type"],
                "event"
            );
            Some(stdout)
        } else {
            None
        };

        signal(&cli, libc::SIGINT);
        let cancel = expect_cli_request(&mut peer, "session.cancel").await;
        let peer = match response {
            "disconnect" => {
                drop(peer);
                None
            }
            "decline" => {
                reply_to_cli(&mut peer, &cancel, json!({"cancelled":false})).await;
                Some(peer)
            }
            "timeout" => Some(peer),
            _ => unreachable!(),
        };
        let result = output(cli).await;
        drop(peer);
        assert_eq!(result.status.code(), Some(130), "{result:?}");
        let mut terminal = result.stdout;
        if let Some(stdout) = &mut streaming {
            stdout.read_to_end(&mut terminal).await.unwrap();
        }
        let terminal: Value = serde_json::from_slice(&terminal).unwrap();
        assert_eq!(terminal["type"], "terminal");
        assert_eq!(terminal["outcome"], "interrupted");
        assert_eq!(terminal["source"], "client");
        assert!(terminal["daemon_outcome"].is_null());
        assert_eq!(terminal["turn_id"], "turn_running");
        assert_eq!(terminal["cancellation"], expected);
        if format == "stream-json" {
            assert_eq!(terminal["text"], "Partial");
        }
    }
    tokio::join!(
        check("json", "decline", "not_accepted"),
        check("stream-json", "timeout", "unconfirmed"),
        check("json", "disconnect", "unconfirmed"),
    );
}

#[path = "support/m3.rs"]
mod m3;

#[path = "support/m4.rs"]
mod m4;

#[path = "support/m5.rs"]
mod m5;
