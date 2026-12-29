use super::*;
use paper_core::{
    event::{Status, Terminal},
    ids::{SessionId, TurnId},
    tool::ToolResult,
};

fn events_path(env: &Env, id: &str) -> PathBuf {
    env.paper_state()
        .join("sessions")
        .join(id)
        .join("events.jsonl")
}

fn journal(env: &Env, id: &str) -> Journal {
    let mut journal = Journal::create(&env.paper_state(), SessionId(id.into())).unwrap();
    journal
        .append(
            None,
            Event::SessionCreated {
                cwd: env.cwd.to_str().unwrap().into(),
                model: "deepseek-flash".into(),
                route: None,
            },
        )
        .unwrap();
    journal
}

async fn run_cli(env: &Env, args: &[&str]) -> Output {
    output(env.command(cli_binary()).args(args).spawn().unwrap()).await
}

fn success(output: &Output) {
    assert!(output.status.success(), "{output:?}");
}

fn json_lines(bytes: &[u8]) -> Vec<Value> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

fn completed(text: &str) -> Response {
    Response::Stream(choice(json!({"content":text}), None) + &done("stop"))
}

pub(super) async fn read_paged(
    client: &mut RpcClient,
    id: &Value,
    after: u64,
) -> (Value, Vec<Value>) {
    let attached = client
        .call(
            "session.attach",
            json!({
                "session_id":id,"last_event_id":after,"format":1,
            }),
        )
        .await["result"]
        .clone();
    let high = attached["watermark"].as_u64().unwrap();
    let mut seq = after;
    let mut events = Vec::new();
    while seq < high {
        let response = client
            .call(
                "session.page",
                json!({
                    "session_id":id,"generation":attached["generation"],"after":seq,
                }),
            )
            .await;
        let page = &response["result"];
        for event in page["events"].as_array().unwrap() {
            seq += 1;
            assert_eq!(event["seq"], seq);
            events.push(event.clone());
        }
        assert_eq!(page["through"], seq);
    }
    (attached, events)
}

#[tokio::test]
async fn legacy_import_and_index_repair_cover_crash_boundaries() {
    let env = Env::new();
    let healthy = events_path(&env, "ses_a");
    fs::create_dir_all(healthy.parent().unwrap()).unwrap();
    let original = include_bytes!("../../../paper-session/tests/fixtures/m0.jsonl");
    fs::write(&healthy, original).unwrap();
    let mut corrupt = journal(&env, "damaged");
    corrupt
        .append(
            None,
            Event::SessionStatus {
                status: Status::Idle,
            },
        )
        .unwrap();
    drop(corrupt);

    for (index, name) in ["accepted", "before_dispatch", "after_result", "after_idle"]
        .into_iter()
        .enumerate()
    {
        let mut journal = journal(&env, name);
        let turn = Some(TurnId(format!("turn_{name}")));
        journal
            .append(
                turn.clone(),
                Event::PromptAccepted {
                    submission_id: format!("submission_{name}"),
                    text: "Work".into(),
                },
            )
            .unwrap();
        if index > 0 {
            journal.append(turn.clone(), Event::TurnStarted {}).unwrap();
            journal
                .append(
                    turn.clone(),
                    Event::TextDelta {
                        text: "Partial".into(),
                    },
                )
                .unwrap();
            journal
                .append(
                    turn.clone(),
                    Event::ToolStarted {
                        call_id: ToolCallId("call".into()),
                        name: "shell.run".into(),
                        arguments: json!({"command":"false"}),
                    },
                )
                .unwrap();
        }
        if index > 1 {
            journal
                .append(
                    turn.clone(),
                    Event::ToolCompleted {
                        call_id: ToolCallId("call".into()),
                        name: "shell.run".into(),
                        result: ToolResult::failure("fixture", "Observed exit", None),
                    },
                )
                .unwrap();
        }
        if index > 2 {
            journal
                .append(
                    turn,
                    Event::SessionStatus {
                        status: Status::Idle,
                    },
                )
                .unwrap();
        }
        journal.sync().unwrap();
    }
    use std::io::Write as _;
    let damaged = events_path(&env, "damaged");
    let mut damaged_file = fs::OpenOptions::new().append(true).open(&damaged).unwrap();
    damaged_file.write_all(b"invalid interior\n").unwrap();
    let tail = events_path(&env, "accepted");
    fs::OpenOptions::new()
        .append(true)
        .open(&tail)
        .unwrap()
        .write_all(b"{\"v\":1")
        .unwrap();

    let mut old_snapshot = Value::Null;
    for _ in 0..2 {
        let daemon = env.daemon("http://127.0.0.1:1/v1/").await;
        let mut client = RpcClient::connect(&env.socket()).await;
        let list = client.call("session.list", json!({})).await;
        assert_eq!(list["result"]["sessions"].as_array().unwrap().len(), 5);
        assert!(list["result"]["errors"]["damaged"]
            .as_str()
            .unwrap()
            .contains("byte"));
        assert_eq!(
            client
                .call("session.resolve", json!({"session_id":"damaged"}))
                .await["error"]["code"],
            -32003
        );
        for name in ["accepted", "before_dispatch", "after_result", "after_idle"] {
            let (snapshot, events) = read_paged(&mut client, &json!(name), 0).await;
            if name == "after_idle" {
                old_snapshot = snapshot;
            }
            let interrupted: Vec<_> = events
                .iter()
                .filter(|event| event["type"] == "turn.failed")
                .collect();
            assert_eq!(interrupted.len(), 1);
            assert_eq!(interrupted[0]["data"]["outcome"], "interrupted");
            assert_eq!(
                interrupted[0]["data"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("outcome unknown"),
                name == "before_dispatch"
            );
        }
        assert_eq!(fs::read(&healthy).unwrap(), original);
        assert_eq!(
            fs::read(tail.with_extension("partial")).unwrap(),
            b"{\"v\":1"
        );
        client
            .call(
                "session.preference",
                json!({"session_id":"accepted","block_id":"2","collapsed":true}),
            )
            .await;
        stop(daemon).await;
    }

    // Replace an indexed record in place so the sequence and byte offsets still match.
    let archive = events_path(&env, "after_idle");
    let mut edited = fs::read_to_string(&archive).unwrap();
    edited = edited.replacen("Partial", "Changed", 1);
    fs::write(&archive, edited).unwrap();
    let daemon = env.daemon("http://127.0.0.1:1/v1/").await;
    let mut reader = RpcClient::connect(&env.socket()).await;
    let (snap, events) = read_paged(&mut reader, &json!("accepted"), 0).await;
    assert_eq!(snap["preferences"]["2"], true);
    assert_eq!(events.last().unwrap()["data"]["outcome"], "interrupted");
    let replaced = reader
        .call(
            "session.attach",
            json!({
                "session_id":"after_idle","format":1,"last_event_id":old_snapshot["watermark"],
                "cursor_token":old_snapshot["cursor_token"],
            }),
        )
        .await;
    assert_eq!(replaced["result"]["reset"], true);
    assert_eq!(replaced["result"]["after"], 0);
    let (_, events) = read_paged(&mut reader, &json!("after_idle"), 0).await;
    assert!(events
        .iter()
        .any(|event| event["data"]["text"] == "Changed"));
    stop(daemon).await;
}

#[tokio::test]
async fn actual_daemon_crash_preserves_tool_observation_and_fork_isolation() {
    let env = Env::new();
    let command = "printf x >> marker; while [ ! -f settle ]; do sleep .05; done";
    let (url, provider) = mock(vec![
        Response::Stream(
            choice(json!({"content":"Starting the shell. "}), None)
                + &tool("same", "shell_run", json!({"command":command})),
        ),
        completed("original response"),
        completed("fork response"),
    ])
    .await;
    let mut daemon = env.daemon(&url).await;
    let mut first = RpcClient::connect(&env.socket()).await;
    let created = first
        .call("session.create", json!({"cwd":env.cwd,"name":"crash-me"}))
        .await;
    let id = created["result"]["session_id"].clone();
    first
        .send(json!({"jsonrpc":"2.0","id":200,"method":"session.prompt",
        "params":{"session_id":id,"text":"Write one marker","submission_id":"once"}}))
        .await;
    drop(first); // Discard the prompt acknowledgement.
    let marker = env.cwd.join("marker");
    timeout(DEADLINE, async {
        while !marker.exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut second = RpcClient::connect(&env.socket()).await;
    let (attached, before) = read_paged(&mut second, &id, 0).await;
    assert_eq!(attached["status"], "busy");
    assert!(attached["active_turn_id"].is_string());
    let tool = before
        .iter()
        .find(|event| event["type"] == "tool.started")
        .unwrap()["seq"]
        .as_u64()
        .unwrap();

    daemon.kill().await.unwrap();
    fs::write(env.cwd.join("settle"), b"").unwrap();
    let daemon = env.daemon(&url).await;
    let mut resumed = RpcClient::connect(&env.socket()).await;
    let (_, after) = read_paged(&mut resumed, &id, attached["watermark"].as_u64().unwrap()).await;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0]["data"]["outcome"], "interrupted");
    assert!(after[0]["data"]["message"]
        .as_str()
        .unwrap()
        .contains("outcome unknown"));
    for _ in 0..2 {
        assert_eq!(
            resumed
                .call(
                    "session.prompt",
                    json!({
                        "session_id":id,"text":"Write one marker","submission_id":"once",
                    })
                )
                .await["result"]["turn_id"],
            attached["active_turn_id"]
        );
    }

    let fork = run_cli(&env, &["fork", "crash-me", "--at", &tool.to_string()]).await;
    success(&fork);
    let fork = std::str::from_utf8(&fork.stdout).unwrap().trim();
    let original = run_cli(
        &env,
        &[
            "-p",
            "Continue original",
            "--resume",
            "crash-me",
            "--output-format",
            "json",
        ],
    )
    .await;
    success(&original);
    let terminal = json_lines(&original.stdout);
    assert_eq!(terminal.len(), 1);
    assert_eq!(terminal[0]["session_id"], id);
    assert_eq!(terminal[0]["text"], "original response");
    let child = run_cli(
        &env,
        &[
            "-p",
            "Continue fork",
            "--resume",
            fork,
            "--output-format",
            "stream-json",
        ],
    )
    .await;
    success(&child);
    let stream = json_lines(&child.stdout);
    assert!(stream.len() > 2);
    assert_eq!(stream.last().unwrap()["text"], "fork response");
    assert_eq!(stream.last().unwrap()["session_id"], fork);
    let requests = provider.await.unwrap();
    assert!(requests[1]["messages"]
        .to_string()
        .contains("outcome unknown"));
    assert!(requests[2]["messages"]
        .to_string()
        .contains("This fork ends inside the original turn"));
    assert!(!requests[2]["messages"]
        .to_string()
        .contains("Continue original"));
    assert_eq!(fs::read(marker).unwrap(), b"x");
    success(&run_cli(&env, &["kill", "crash-me"]).await);
    let listing = run_cli(&env, &["ls"]).await;
    success(&listing);
    assert!(String::from_utf8_lossy(&listing.stdout).contains("crash-me\tarchived"));
    let logs = run_cli(&env, &["logs", "crash-me", "--tail", "2"]).await;
    success(&logs);
    let events = json_lines(&logs.stdout);
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["type"], "session.archive");
    stop(daemon).await;
}

#[tokio::test]
async fn normalized_multiround_requests_match_through_restart() {
    async fn workflow(restart: bool) -> Vec<Value> {
        let env = Env::new();
        let turned = choice(
            json!({"reasoning_content":"Inspect fixture","content":"Checking. "}),
            None,
        ) + &tool("repeat", "fs_read", json!({"path":"note.txt"}));
        let malformed = choice(
            json!({"reasoning_content":"Validate arguments",
            "tool_calls":[fragment(0, Some("repeat"), Some("fs_read"), "{malformed")]}),
            None,
        ) + &done("tool_calls");
        let (url, requests) = mock(vec![
            Response::Stream(turned),
            Response::Stream(malformed),
            completed("Done."),
            completed("Follow-up done."),
        ])
        .await;
        let mut daemon = env.daemon(&url).await;
        success(&run_cli(&env, &["--name", "parity", "-p", "First exchange"]).await);
        if restart {
            stop(daemon).await;
            daemon = env.daemon(&url).await;
        }
        success(&run_cli(&env, &["--resume", "parity", "-p", "Follow-up"]).await);
        stop(daemon).await;
        requests.await.unwrap()
    }
    let continuous = workflow(false).await;
    let restarted = workflow(true).await;
    assert_eq!(continuous, restarted);
    assert_eq!(
        restarted[3]["messages"][2]["reasoning_content"],
        "Inspect fixture"
    );
    assert_eq!(
        restarted[3]["messages"][4]["tool_calls"][0]["function"]["arguments"],
        "{malformed"
    );
}

struct SummarizingProvider {
    seen: Arc<std::sync::Mutex<Vec<(bool, Value)>>>,
}

#[async_trait::async_trait]
impl Provider for SummarizingProvider {
    async fn stream(
        &self,
        request: CompletionRequest,
        _: CancellationToken,
    ) -> anyhow::Result<EventStream> {
        let summarize = request.tools.is_empty();
        self.seen
            .lock()
            .unwrap()
            .push((summarize, serde_json::to_value(&request.history)?));
        let current = request
            .history
            .iter()
            .rev()
            .take_while(|item| !matches!(item, Message::User(_)));
        let needs_tool = !summarize
            && !current
                .clone()
                .any(|item| matches!(item, Message::Tool { .. }))
            && request
                .history
                .iter()
                .rev()
                .find_map(|message| match message {
                    Message::User(text) => Some(text.starts_with("recent exchange")),
                    _ => None,
                })
                .unwrap_or(false);
        if needs_tool {
            return Ok(Box::pin(futures_util::stream::iter([
                Ok(ProviderEvent::ToolCall(ToolCall {
                    id: ToolCallId("recent-tool".into()),
                    name: "fs.read".into(),
                    arguments: r#"{"path":"note.txt"}"#.into(),
                })),
                Ok(ProviderEvent::Done(StopReason::ToolCalls)),
            ])));
        }
        let answer = if summarize {
            "memory of the first exchange"
        } else {
            "answer"
        };
        Ok(Box::pin(futures_util::stream::iter([
            Ok(ProviderEvent::TextDelta(answer.into())),
            Ok(ProviderEvent::Done(StopReason::Stop)),
        ])))
    }
}

#[tokio::test]
async fn compacted_memory_and_complete_boundaries_survive_restart_and_fork() {
    let env = Env::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(SummarizingProvider { seen: seen.clone() });
    let start = || {
        let server = Server::bind_with_context(
            &env.socket(),
            env.paper_state(),
            "deepseek-flash".into(),
            provider.clone(),
            10,
            vec![],
            compact_test_context(),
        )
        .unwrap();
        let stop = CancellationToken::new();
        (stop.clone(), tokio::spawn(server.serve(stop)))
    };
    let (shutdown, task) = start();
    let first = format!("first exchange {}", "x".repeat(3000));
    let second = format!("recent exchange {}", "y".repeat(3000));
    success(&run_cli(&env, &["-p", &first, "--name", "compact"]).await);
    success(&run_cli(&env, &["-p", &second, "--resume", "compact"]).await);
    success(&run_cli(&env, &["-p", "third exchange", "--resume", "compact"]).await);
    let mut client = RpcClient::connect(&env.socket()).await;
    let id = client
        .call("session.resolve", json!({"session_id":"compact"}))
        .await["result"]["id"]
        .clone();
    let (_, events) = read_paged(&mut client, &id, 0).await;
    let summary = events
        .iter()
        .find(|event| event["type"] == "context.compacted")
        .unwrap();
    let through = summary["data"]["through_seq"].as_u64().unwrap();
    let summary_seq = summary["seq"].as_u64().unwrap();
    let through_kind = events[through as usize - 1]["type"].as_str().unwrap();
    assert!(
        matches!(through_kind, "turn.completed" | "round.committed"),
        "{through_kind}"
    );
    let fork = |response: Value| {
        response["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let before = fork(
        client
            .call(
                "session.fork",
                json!({"source_id":id, "through_seq":summary_seq - 1}),
            )
            .await,
    );
    let after = fork(
        client
            .call(
                "session.fork",
                json!({"source_id":id, "through_seq":summary_seq}),
            )
            .await,
    );
    let memory = |id: &str| events_path(&env, id).with_file_name("memory.md");
    assert!(!memory(&before).exists());
    assert_eq!(
        fs::read_to_string(memory(&after)).unwrap(),
        "memory of the first exchange"
    );
    let memory_path = memory(id.as_str().unwrap());
    fs::remove_file(&memory_path).unwrap();
    shutdown.cancel();
    task.await.unwrap().unwrap();
    let (shutdown, task) = start();
    success(&run_cli(&env, &["-p", "restart follow-up", "--resume", "compact"]).await);
    assert_eq!(
        fs::read_to_string(memory_path).unwrap(),
        "memory of the first exchange"
    );
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.iter().filter(|(summarize, _)| *summarize).count(), 1);
        let restarted = seen.last().unwrap().1.to_string();
        assert!(restarted.contains("memory of the first exchange"));
        assert!(restarted.contains("recent exchange"));
        assert!(restarted.contains("recent-tool"));
        assert!(restarted.contains("draft"));
        assert!(!restarted.contains(&first));
    }
    shutdown.cancel();
    task.await.unwrap().unwrap();
}

struct RoundProvider {
    rounds: usize,
    fail: bool,
    summary: String,
    calls: std::sync::atomic::AtomicUsize,
    seen: Arc<std::sync::Mutex<Vec<(bool, Value)>>>,
}

#[async_trait::async_trait]
impl Provider for RoundProvider {
    async fn stream(
        &self,
        request: CompletionRequest,
        _: CancellationToken,
    ) -> anyhow::Result<EventStream> {
        let summarize = request.tools.is_empty();
        self.seen
            .lock()
            .unwrap()
            .push((summarize, serde_json::to_value(&request.history)?));
        if summarize {
            return Ok(Box::pin(futures_util::stream::iter([
                Ok(ProviderEvent::TextDelta(self.summary.clone())),
                Ok(ProviderEvent::Done(StopReason::Stop)),
            ])));
        }
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if call <= self.rounds {
            return Ok(Box::pin(futures_util::stream::iter([
                Ok(ProviderEvent::ToolCall(ToolCall {
                    id: ToolCallId(format!("round-{call}")),
                    name: "fs.read".into(),
                    arguments: json!({"path":format!("note{call}.txt")}).to_string(),
                })),
                Ok(ProviderEvent::Done(StopReason::ToolCalls)),
            ])));
        }
        if self.fail {
            return Ok(Box::pin(futures_util::stream::iter([Err(
                anyhow::anyhow!("provider unavailable after the round limit"),
            )])));
        }
        Ok(Box::pin(futures_util::stream::iter([
            Ok(ProviderEvent::TextDelta("finished".into())),
            Ok(ProviderEvent::Done(StopReason::Stop)),
        ])))
    }
}

fn round_limits(registry_tokens: usize) -> paper_core::config::ContextLimits {
    let context_window = registry_tokens + 9000;
    paper_core::config::ContextLimits {
        context_window,
        compaction_threshold: (registry_tokens + 6300) as f64 / context_window as f64,
        idle_compaction: false,
        ..Default::default()
    }
}

fn round_notes(env: &Env) {
    for round in 1..=4 {
        let marker = format!("round-{round}-marker");
        let body = format!("{marker} {}", "r".repeat(20_000));
        fs::write(env.cwd.join(format!("note{round}.txt")), body).unwrap();
    }
}

#[tokio::test]
async fn live_turn_compacts_committed_rounds_and_replays_its_memory() {
    check_live_compaction("summary marker".into(), "summary marker").await;
}

#[tokio::test]
async fn oversized_summary_compacts_and_replays_after_restart() {
    check_live_compaction("📝".repeat(5000), "[Summary truncated]").await;
}

async fn check_live_compaction(summary: String, expected: &str) {
    let env = Env::new();
    round_notes(&env);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(RoundProvider {
        rounds: 2,
        fail: false,
        summary,
        calls: std::sync::atomic::AtomicUsize::new(0),
        seen: seen.clone(),
    });
    let registry_tokens = serde_json::to_vec(&paper_tools::definitions())
        .unwrap()
        .len()
        / 4;
    let limits = round_limits(registry_tokens);
    let server = Server::bind_with_context(
        &env.socket(),
        env.paper_state(),
        "deepseek-flash".into(),
        provider,
        10,
        vec![],
        limits.clone(),
    )
    .unwrap();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let id = client
        .call(
            "session.create",
            json!({"cwd":env.cwd,"name":"round compaction"}),
        )
        .await["result"]["session_id"]
        .clone();
    let turn = client
        .call(
            "session.prompt",
            json!({"session_id":id,"text":"run the rounds"}),
        )
        .await["result"]["turn_id"]
        .clone();
    let turn_id = TurnId(turn.as_str().unwrap().into());
    m3::wait_for(&env, &id, |record| {
        record.turn_id.as_ref() == Some(&turn_id) && matches!(record.event, Event::TurnCompleted(_))
    })
    .await;
    let (_, events) = read_paged(&mut client, &id, 0).await;
    let compacted = events
        .iter()
        .find(|event| event["type"] == "context.compacted")
        .expect("live turn compaction");
    let through = compacted["data"]["through_seq"].as_u64().unwrap();
    assert_eq!(events[through as usize - 1]["type"], "round.committed");
    assert_eq!(events[through as usize - 1]["turn_id"], turn);
    let requests = seen.lock().unwrap().clone();
    let final_request = requests
        .iter()
        .rev()
        .find(|(summary, _)| !summary)
        .expect("final regular request");
    let history = final_request.1.to_string();
    assert!(history.contains(expected), "{history}");
    assert!(history.contains("round-2-marker"), "{history}");
    assert!(!history.contains("round-1-marker"), "{history}");
    shutdown.cancel();
    task.await.unwrap().unwrap();

    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(RoundProvider {
        rounds: 0,
        fail: false,
        summary: "summary marker".into(),
        calls: std::sync::atomic::AtomicUsize::new(0),
        seen: seen.clone(),
    });
    let server = Server::bind_with_context(
        &env.socket(),
        env.paper_state(),
        "deepseek-flash".into(),
        provider,
        10,
        vec![],
        limits,
    )
    .unwrap();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let turn = client
        .call(
            "session.prompt",
            json!({"session_id":id,"text":"after restart"}),
        )
        .await["result"]["turn_id"]
        .clone();
    let turn_id = TurnId(turn.as_str().unwrap().into());
    m3::wait_for(&env, &id, |record| {
        record.turn_id.as_ref() == Some(&turn_id) && matches!(record.event, Event::TurnCompleted(_))
    })
    .await;
    let requests = seen.lock().unwrap().clone();
    // A large saved summary may trigger another compaction on resume.
    let history = requests.first().unwrap().1.to_string();
    assert!(history.contains(expected), "{history}");
    assert!(history.contains("round-2-marker"), "{history}");
    assert!(!history.contains("round-1-marker"), "{history}");
    shutdown.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn unusable_model_summary_uses_fallback_memory() {
    let env = Env::new();
    round_notes(&env);
    let provider = Arc::new(RoundProvider {
        rounds: 2,
        fail: false,
        summary: "I'll inspect the model.\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"shell.run\">".into(),
        calls: std::sync::atomic::AtomicUsize::new(0),
        seen: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    let registry_tokens = serde_json::to_vec(&paper_tools::definitions())
        .unwrap()
        .len()
        / 4;
    let server = Server::bind_with_context(
        &env.socket(),
        env.paper_state(),
        "deepseek-flash".into(),
        provider,
        10,
        vec![],
        round_limits(registry_tokens),
    )
    .unwrap();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let id = client
        .call(
            "session.create",
            json!({"cwd":env.cwd,"name":"bad summary"}),
        )
        .await["result"]["session_id"]
        .clone();
    let turn = client
        .call(
            "session.prompt",
            json!({"session_id":id,"text":"run the rounds"}),
        )
        .await["result"]["turn_id"]
        .clone();
    let turn_id = TurnId(turn.as_str().unwrap().into());
    m3::wait_for(&env, &id, |record| {
        record.turn_id.as_ref() == Some(&turn_id) && matches!(record.event, Event::TurnCompleted(_))
    })
    .await;
    let (_, events) = read_paged(&mut client, &id, 0).await;
    let summary = events
        .iter()
        .find(|event| event["type"] == "context.compacted")
        .expect("fallback compaction")["data"]["summary"]
        .as_str()
        .unwrap();
    assert!(
        summary.starts_with("Automatic fallback memory."),
        "{summary}"
    );
    assert!(!summary.contains("DSML"), "{summary}");
    assert!(summary.contains("run the rounds"), "{summary}");
    shutdown.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn poisoned_context_summary_is_ignored_on_reload() {
    let env = Env::new();
    let provider = Arc::new(RoundProvider {
        rounds: 0,
        fail: false,
        summary: "summary marker".into(),
        calls: std::sync::atomic::AtomicUsize::new(0),
        seen: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    let limits = paper_core::config::ContextLimits {
        context_window: 10_000_000,
        compaction_threshold: 0.7,
        idle_compaction: false,
        ..Default::default()
    };
    let server = Server::bind_with_context(
        &env.socket(),
        env.paper_state(),
        "deepseek-flash".into(),
        provider,
        10,
        vec![],
        limits.clone(),
    )
    .unwrap();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let id = client
        .call("session.create", json!({"cwd":env.cwd,"name":"poison"}))
        .await["result"]["session_id"]
        .clone();
    let turn = client
        .call(
            "session.prompt",
            json!({"session_id":id,"text":"original request marker"}),
        )
        .await["result"]["turn_id"]
        .clone();
    let turn_id = TurnId(turn.as_str().unwrap().into());
    m3::wait_for(&env, &id, |record| {
        record.turn_id.as_ref() == Some(&turn_id) && matches!(record.event, Event::TurnCompleted(_))
    })
    .await;
    shutdown.cancel();
    task.await.unwrap().unwrap();

    let path = events_path(&env, id.as_str().unwrap());
    let records = Journal::read_path_after(&path, 0).unwrap();
    let (turn, through) = records
        .iter()
        .rev()
        .find_map(|record| {
            matches!(record.event, Event::TurnCompleted(_))
                .then(|| (record.turn_id.clone(), record.seq))
        })
        .expect("completed turn");
    let mut journal =
        Journal::open(&env.paper_state(), SessionId(id.as_str().unwrap().into())).unwrap();
    journal
        .append(
            turn,
            Event::ContextCompacted {
                version: 1,
                model: "deepseek-flash".into(),
                through_seq: through,
                summary: "poisoned <｜｜DSML｜｜ calls> invoke name=\"shell.run\"".into(),
            },
        )
        .unwrap();
    drop(journal);

    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(RoundProvider {
        rounds: 0,
        fail: false,
        summary: "summary marker".into(),
        calls: std::sync::atomic::AtomicUsize::new(0),
        seen: seen.clone(),
    });
    let server = Server::bind_with_context(
        &env.socket(),
        env.paper_state(),
        "deepseek-flash".into(),
        provider,
        10,
        vec![],
        limits,
    )
    .unwrap();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let turn = client
        .call(
            "session.prompt",
            json!({"session_id":id,"text":"follow up"}),
        )
        .await["result"]["turn_id"]
        .clone();
    let turn_id = TurnId(turn.as_str().unwrap().into());
    m3::wait_for(&env, &id, |record| {
        record.turn_id.as_ref() == Some(&turn_id) && matches!(record.event, Event::TurnCompleted(_))
    })
    .await;
    let requests = seen.lock().unwrap().clone();
    let history = requests.last().unwrap().1.to_string();
    assert!(history.contains("original request marker"), "{history}");
    assert!(!history.contains("DSML"), "{history}");
    assert!(!history.contains("poisoned"), "{history}");
    shutdown.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn failed_oversized_turn_compacts_before_the_next_prompt() {
    let env = Env::new();
    round_notes(&env);
    let provider = Arc::new(RoundProvider {
        rounds: 3,
        fail: true,
        summary: "summary marker".into(),
        calls: std::sync::atomic::AtomicUsize::new(0),
        seen: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    let server = Server::bind_with_context(
        &env.socket(),
        env.paper_state(),
        "deepseek-flash".into(),
        provider,
        10,
        vec![],
        paper_core::config::ContextLimits {
            context_window: 10_000_000,
            compaction_threshold: 0.7,
            idle_compaction: false,
            ..Default::default()
        },
    )
    .unwrap();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let id = client
        .call(
            "session.create",
            json!({"cwd":env.cwd,"name":"failed rounds"}),
        )
        .await["result"]["session_id"]
        .clone();
    let turn = client
        .call(
            "session.prompt",
            json!({"session_id":id,"text":"long task"}),
        )
        .await["result"]["turn_id"]
        .clone();
    let turn_id = TurnId(turn.as_str().unwrap().into());
    m3::wait_for(&env, &id, |record| {
        record.turn_id.as_ref() == Some(&turn_id) && matches!(record.event, Event::TurnFailed(_))
    })
    .await;
    shutdown.cancel();
    task.await.unwrap().unwrap();

    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(RoundProvider {
        rounds: 0,
        fail: false,
        summary: "summary marker".into(),
        calls: std::sync::atomic::AtomicUsize::new(0),
        seen: seen.clone(),
    });
    let registry_tokens = serde_json::to_vec(&paper_tools::definitions())
        .unwrap()
        .len()
        / 4;
    let server = Server::bind_with_context(
        &env.socket(),
        env.paper_state(),
        "deepseek-flash".into(),
        provider,
        10,
        vec![],
        round_limits(registry_tokens),
    )
    .unwrap();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let turn = client
        .call("session.prompt", json!({"session_id":id,"text":"continue"}))
        .await["result"]["turn_id"]
        .clone();
    let turn_id = TurnId(turn.as_str().unwrap().into());
    m3::wait_for(&env, &id, |record| {
        record.turn_id.as_ref() == Some(&turn_id) && matches!(record.event, Event::TurnCompleted(_))
    })
    .await;
    let requests = seen.lock().unwrap().clone();
    assert!(
        requests.iter().any(|(summary, _)| *summary),
        "the failed turn was not summarized: {requests:?}"
    );
    let history = requests.last().unwrap().1.to_string();
    assert!(history.contains("summary marker"), "{history}");
    shutdown.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn idle_compaction_summarizes_completed_turns_without_a_new_prompt() {
    let env = Env::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(SummarizingProvider { seen: seen.clone() });
    let server = Server::bind_with_context(
        &env.socket(),
        env.paper_state(),
        "deepseek-flash".into(),
        provider,
        10,
        vec![],
        paper_core::config::ContextLimits {
            // Reach the idle minimum well before active compaction at 70%.
            idle_compaction_min_tokens: 1000,
            idle_compaction_delay_secs: 2,
            ..Default::default()
        },
    )
    .unwrap();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let first = format!("first exchange {}", "x".repeat(3000));
    let second = format!("recent exchange {}", "y".repeat(3000));
    success(&run_cli(&env, &["-p", &first, "--name", "idle-compact"]).await);
    success(&run_cli(&env, &["-p", &second, "--resume", "idle-compact"]).await);
    // A detached session normally releases its writer after one second.
    sleep(Duration::from_millis(1100)).await;
    assert!(!seen.lock().unwrap().iter().any(|(summary, _)| *summary));
    let restarted = tokio::time::Instant::now();
    success(&run_cli(&env, &["-p", "newest prompt", "--resume", "idle-compact"]).await);
    // Leave the session detached until the summary request actually starts.
    timeout(Duration::from_secs(5), async {
        while !seen.lock().unwrap().iter().any(|(summary, _)| *summary) {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(restarted.elapsed() >= Duration::from_secs(2));
    let mut client = RpcClient::connect(&env.socket()).await;
    let id = client
        .call("session.resolve", json!({"session_id":"idle-compact"}))
        .await["result"]["id"]
        .clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (_, events) = read_paged(&mut client, &id, 0).await;
        if let Some(summary) = events
            .iter()
            .find(|event| event["type"] == "context.compacted")
        {
            let requests = seen.lock().unwrap();
            let summaries: Vec<_> = requests.iter().filter(|(summary, _)| *summary).collect();
            assert_eq!(summaries.len(), 1);
            let input = summaries[0].1.to_string();
            assert!(input.contains("first exchange") && input.contains("recent exchange"));
            assert!(!input.contains("newest prompt"));
            let through = summary["data"]["through_seq"].as_u64().unwrap();
            let through_kind = events[through as usize - 1]["type"].as_str().unwrap();
            assert!(
                matches!(through_kind, "turn.completed" | "round.committed"),
                "{through_kind}"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "idle compaction did not run; journal tail {:?}",
            events.last()
        );
        sleep(Duration::from_millis(50)).await;
    }
    // An eligible session with a new timer should not delay daemon shutdown.
    success(&run_cli(&env, &["-p", "one more prompt", "--resume", "idle-compact"]).await);
    shutdown.cancel();
    timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn idle_compaction_skips_short_sessions() {
    let env = Env::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(SummarizingProvider { seen: seen.clone() });
    let server = Server::bind_with_context(
        &env.socket(),
        env.paper_state(),
        "deepseek-flash".into(),
        provider,
        10,
        vec![],
        paper_core::config::ContextLimits {
            idle_compaction_min_tokens: 60_000,
            idle_compaction_delay_secs: 0,
            ..Default::default()
        },
    )
    .unwrap();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    success(&run_cli(&env, &["-p", "hello", "--name", "short"]).await);
    success(&run_cli(&env, &["-p", "world", "--resume", "short"]).await);
    sleep(Duration::from_millis(150)).await;
    shutdown.cancel();
    task.await.unwrap().unwrap();
    assert!(!seen.lock().unwrap().iter().any(|(summary, _)| *summary));
}

#[tokio::test]
async fn reader_replays_more_than_a_frame_and_missing_ready_never_stalls_the_writer() {
    let env = Env::new();
    let mut journal = journal(&env, "big");
    let turn = Some(TurnId("old".into()));
    journal
        .append(
            turn.clone(),
            Event::UserPrompt {
                text: "old history".into(),
            },
        )
        .unwrap();
    for _ in 0..144 {
        journal
            .append(
                turn.clone(),
                Event::TextDelta {
                    text: "x".repeat(256 * 1024),
                },
            )
            .unwrap();
    }
    journal
        .append(
            turn,
            Event::TurnCompleted(Terminal {
                failure: None,
                outcome: Outcome::Success,
                interrupted: false,
                message: None,
            }),
        )
        .unwrap();
    let original = journal.watermark();
    journal.sync().unwrap();
    drop(journal);
    assert!(fs::metadata(events_path(&env, "big")).unwrap().len() > MAX_RESPONSE_BYTES as u64);
    let server = Server::bind_with_context(
        &env.socket(),
        env.paper_state(),
        "scripted".into(),
        Arc::new(GatedProvider(Arc::new(tokio::sync::Semaphore::new(0)))),
        2,
        vec![],
        paper_core::config::ContextLimits {
            context_window: 20_000_000,
            ..Default::default()
        },
    )
    .unwrap();
    let stop = CancellationToken::new();
    let served = tokio::spawn(server.serve(stop.clone()));
    let id = json!("big");
    let mut slow = RpcClient::connect(&env.socket()).await;
    let attach = slow
        .call("session.attach", json!({"session_id":id,"format":1}))
        .await;
    assert_eq!(attach["result"]["watermark"], original);
    let mut fast = RpcClient::connect(&env.socket()).await;
    assert_eq!(
        fast.call("session.attach", json!({"session_id":id})).await["error"]["code"],
        -32006
    );
    let opened = fast
        .call(
            "session.attach",
            json!({"session_id":id,"lastEventId":original,"format":1}),
        )
        .await["result"]
        .clone();
    assert_eq!(opened["watermark"], original);
    fast.call(
        "session.ready",
        json!({"session_id":id,"generation":opened["generation"],"after":original}),
    )
    .await;
    let mut control = RpcClient::connect(&env.socket()).await;
    let prompt = control
        .call(
            "session.prompt",
            json!({"session_id":id,"text":"new activity","submission_id":"big_prompt"}),
        )
        .await;
    assert!(prompt["result"]["turn_id"].is_string(), "{prompt}");
    let cancel = control
        .call(
            "session.cancel",
            json!({"session_id":id,"turn_id":prompt["result"]["turn_id"]}),
        )
        .await;
    assert_eq!(cancel["result"]["cancelled"], true);
    let mut seq = original;
    timeout(DEADLINE, async {
        loop {
            let frame = fast.read().await;
            assert_eq!(frame["method"], "session.events");
            assert_eq!(frame["params"]["from"], seq + 1);
            for event in frame["params"]["events"].as_array().unwrap() {
                seq += 1;
                assert_eq!(event["seq"], seq);
                if event["type"] == "turn.failed" {
                    assert_eq!(event["data"]["outcome"], "cancelled");
                    return;
                }
            }
        }
    })
    .await
    .unwrap();
    let cli = run_cli(&env, &["logs", "big"]).await;
    success(&cli);
    assert!(cli.stdout.len() > MAX_RESPONSE_BYTES);
    assert_eq!(json_lines(&cli.stdout).last().unwrap()["seq"], seq);
    stop.cancel();
    served.await.unwrap().unwrap();
}

#[tokio::test]
async fn cli_starts_one_daemon_and_stops_the_socket_owner() {
    let env = Env::new();
    let spawn = || {
        env.command(cli_binary())
            .args(["daemon", "start"])
            .spawn()
            .unwrap()
    };
    let (first, second) = tokio::join!(output(spawn()), output(spawn()));
    success(&first);
    success(&second);
    assert_eq!(first.stdout, second.stdout);
    let status = run_cli(&env, &["daemon", "status"]).await;
    success(&status);
    assert_eq!(status.stdout, first.stdout);

    // The same state directory cannot be written through a second socket.
    let other_runtime = env._root.path().join("other-run");
    let rejected = output(
        env.command(daemon_binary())
            .env("XDG_RUNTIME_DIR", other_runtime)
            .spawn()
            .unwrap(),
    )
    .await;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("owns this state directory"));

    success(&run_cli(&env, &["daemon", "stop"]).await);
    assert!(!run_cli(&env, &["daemon", "status"]).await.status.success());
}

struct BurstProvider;

#[async_trait::async_trait]
impl Provider for BurstProvider {
    async fn stream(
        &self,
        _: CompletionRequest,
        _: CancellationToken,
    ) -> anyhow::Result<EventStream> {
        Ok(Box::pin(
            futures_util::stream::iter((0..48).map(|index| {
                Ok(ProviderEvent::TextDelta(format!(
                    "{index:03}{}",
                    "x".repeat(63 * 1024)
                )))
            }))
            .chain(futures_util::stream::pending()),
        ))
    }
}

#[tokio::test]
async fn live_stall_does_not_block_cancellation_and_reconnect_matches_journal() {
    let env = Env::new();
    let server = Server::bind(
        &env.socket(),
        env.paper_state(),
        "scripted".into(),
        Arc::new(BurstProvider),
        2,
        vec![],
    )
    .unwrap();
    let stop = CancellationToken::new();
    let served = tokio::spawn(server.serve(stop.clone()));
    let mut control = RpcClient::connect(&env.socket()).await;
    let id = control.call("session.create", json!({"cwd":env.cwd})).await["result"]["session_id"]
        .clone();
    let mut slow = RpcClient::connect(&env.socket()).await;
    let (slow_baseline, common) = read_paged(&mut slow, &id, 0).await;
    let cursor = slow_baseline["watermark"].as_u64().unwrap();
    slow.call(
        "session.ready",
        json!({"session_id":id,"generation":slow_baseline["generation"],"after":cursor}),
    )
    .await;
    let mut fast = RpcClient::connect(&env.socket()).await;
    let (fast_baseline, _) = read_paged(&mut fast, &id, cursor).await;
    fast.call(
        "session.ready",
        json!({"session_id":id,"generation":fast_baseline["generation"],"after":cursor}),
    )
    .await;
    let turn = control
        .call("session.prompt", json!({"session_id":id,"text":"Stream"}))
        .await["result"]["turn_id"]
        .clone();
    let mut recorded = common;
    timeout(DEADLINE, async {
        loop {
            let frame = fast.read().await;
            assert_eq!(frame["method"], "session.events");
            let events = frame["params"]["events"].as_array().unwrap();
            assert_eq!(frame["params"]["from"], recorded.len() as u64 + 1);
            for event in events {
                recorded.push(event.clone());
                assert_eq!(event["seq"], recorded.len() as u64);
                if event["data"]["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("047"))
                {
                    assert_eq!(
                        control
                            .call("session.cancel", json!({"session_id":id,"turn_id":turn}))
                            .await["result"]["cancelled"],
                        true
                    );
                }
                if event["type"] == "turn.failed" {
                    assert_eq!(event["data"]["outcome"], "cancelled");
                    return;
                }
            }
        }
    })
    .await
    .unwrap();
    drop(slow);
    let mut recovering = RpcClient::connect(&env.socket()).await;
    let (_, restored) = read_paged(&mut recovering, &id, cursor).await;
    assert_eq!(restored, recorded[cursor as usize..]);
    let straight = fs::read(events_path(&env, id.as_str().unwrap())).unwrap();
    assert_eq!(json_lines(&straight), recorded);
    stop.cancel();
    served.await.unwrap().unwrap();
}

#[tokio::test]
async fn log_follow_crosses_the_watermark_and_detaches_on_interrupt() {
    let env = Env::new();
    let (url, fixture) = mock(vec![completed("Followed.")]).await;
    let daemon = env.daemon(&url).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let id = client
        .call("session.create", json!({"cwd":env.cwd,"name":"followed"}))
        .await["result"]["session_id"]
        .clone();
    let mut logs = env
        .command(cli_binary())
        .args(["logs", "followed", "--tail", "1", "--follow"])
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(logs.stdout.take().unwrap());
    let first: Value = timeout(DEADLINE, async {
        let mut line = String::new();
        stdout.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(first["seq"], 2);
    success(&run_cli(&env, &["-p", "Run", "--resume", "followed"]).await);
    timeout(DEADLINE, async {
        let mut seq = 2;
        loop {
            let mut line = String::new();
            assert_ne!(stdout.read_line(&mut line).await.unwrap(), 0);
            let event: Value = serde_json::from_str(&line).unwrap();
            seq += 1;
            assert_eq!(event["seq"], seq);
            assert_eq!(event["session_id"], id);
            if event["type"] == "turn.completed" {
                break;
            }
        }
    })
    .await
    .unwrap();
    signal(&logs, libc::SIGINT);
    success(&output(logs).await);
    assert_eq!(fixture.await.unwrap().len(), 1);
    stop(daemon).await;
}

#[tokio::test]
async fn startup_rebuilds_bad_catalog_rows_and_keeps_their_preferences() {
    let env = Env::new();
    for name in ["bad_metadata", "bad_recovery", "healthy"] {
        let mut journal = journal(&env, name);
        journal
            .append(
                None,
                Event::SessionMetadata {
                    name: format!("Named {name}"),
                    provider: "deepseek".into(),
                },
            )
            .unwrap();
        journal.sync().unwrap();
    }
    let url = "http://127.0.0.1:1/v1/";
    stop(env.daemon(url).await).await;
    let catalog = paper_session::Catalog::open(&env.paper_state()).unwrap();
    catalog
        .preference(&SessionId("bad_metadata".into()), "2", true)
        .unwrap();
    drop(catalog);
    let db = rusqlite::Connection::open(env.paper_state().join("paper.db")).unwrap();
    db.execute(
        "UPDATE sessions SET metadata = '{' WHERE id = 'bad_metadata'",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE sessions SET recovery = '{\"active\":42}' WHERE id = 'bad_recovery'",
        [],
    )
    .unwrap();
    drop(db);
    let original = fs::read(events_path(&env, "bad_metadata")).unwrap();

    let daemon = env.daemon(url).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let listing = client.call("session.list", json!({})).await;
    assert_eq!(listing["result"]["errors"], json!({}));
    let sessions = listing["result"]["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 3);
    assert!(sessions
        .iter()
        .any(|session| session["name"] == "Named bad_metadata"));
    let (snapshot, events) = read_paged(&mut client, &json!("bad_metadata"), 0).await;
    assert_eq!(snapshot["preferences"], json!({"2":true}));
    assert_eq!(events.len(), 2);
    assert_eq!(
        fs::read(events_path(&env, "bad_metadata")).unwrap(),
        original
    );
    stop(daemon).await;
}

fn journal_handles(pid: u32) -> Vec<PathBuf> {
    fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| {
            target
                .file_name()
                .is_some_and(|name| name == "events.jsonl")
        })
        .collect()
}

#[tokio::test]
async fn closed_readers_release_journal_handles_and_live_readers_keep_their_task() {
    // Keep a cold CLI build outside the provider fixture's request deadline.
    cli_binary();
    let env = Env::new();
    for index in 0..48 {
        journal(&env, &format!("stored_{index}")).sync().unwrap();
    }
    let (url, fixture) = mock(vec![completed("After eviction")]).await;
    let daemon = env.daemon(&url).await;
    let pid = daemon.id().unwrap();
    let mut attached = RpcClient::connect(&env.socket()).await;
    let (baseline, _) = read_paged(&mut attached, &json!("stored_0"), 0).await;
    assert_eq!(baseline["watermark"], 1);

    for index in 0..48 {
        success(&run_cli(&env, &["logs", &format!("stored_{index}"), "--tail", "1"]).await);
    }
    timeout(DEADLINE, async {
        loop {
            if journal_handles(pid) == [events_path(&env, "stored_0")] {
                break;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("closed readers should release their journal writers");
    assert_eq!(
        attached
            .call(
                "session.ready",
                json!({
                    "session_id":"stored_0", "generation":baseline["generation"], "after":1,
                })
            )
            .await["result"]["ready"],
        true
    );
    drop(attached);

    let resumed = run_cli(&env, &["-p", "Continue", "--resume", "stored_47"]).await;
    success(&resumed);
    assert_eq!(resumed.stdout, b"After eviction");
    assert_eq!(fixture.await.unwrap().len(), 1);
    stop(daemon).await;
}

#[tokio::test]
async fn portable_archive_moves_history_and_files_between_installations() {
    cli_binary();
    let source = Env::new();
    let target = Env::new();
    let (url, requests) = mock(vec![
        Response::Stream(
            choice(
                json!({"content":"First result ![figure](figure.png)"}),
                None,
            ) + &done("stop"),
        ),
        Response::Stream(choice(json!({"content":"Continued here."}), None) + &done("stop")),
    ])
    .await;
    let daemon = source.daemon(&url).await;
    let png = include_bytes!("../fixtures/tiny.png");
    fs::write(source.cwd.join("figure.png"), png).unwrap();
    success(&run_cli(&source, &["--name", "trip", "-p", "First prompt"]).await);
    let mut rpc = RpcClient::connect(&source.socket()).await;
    let original = rpc
        .call("session.resolve", json!({"session_id":"trip"}))
        .await["result"]["id"]
        .clone();
    let original_dir = source
        .paper_state()
        .join("sessions")
        .join(original.as_str().unwrap());
    paper_core::notes::edit(&original_dir, "", "Test host").unwrap();
    fs::write(original_dir.join("notes.visible"), "").unwrap();
    let draft = paper_core::session::Draft {
        path: source.cwd.join("design.md"),
        visible: true,
        percent: 65,
    };
    fs::write(&draft.path, "# Roadmap").unwrap();
    draft.save(&original_dir).unwrap();
    let archive = target.cwd.join("portable session.paper");
    let file = archive.to_str().unwrap();
    success(&run_cli(&source, &["export", "trip", file, "--include-draft"]).await);
    assert_eq!(
        fs::metadata(&archive).unwrap().permissions().mode() & 0o077,
        0
    );
    let bytes = fs::read(&archive).unwrap();
    assert!(!run_cli(&source, &["export", "trip", file])
        .await
        .status
        .success());
    assert_eq!(fs::read(&archive).unwrap(), bytes);
    success(
        &run_cli(
            &source,
            &[
                "export",
                "trip",
                "-o",
                target.cwd.join("plain.paper").to_str().unwrap(),
            ],
        )
        .await,
    );
    stop(daemon).await;
    drop(source);

    let daemon = target.daemon(&url).await;
    fs::write(target.cwd.join("broken.paper"), &bytes[..bytes.len() - 3]).unwrap();
    assert!(!run_cli(&target, &["import", "broken.paper"])
        .await
        .status
        .success());
    assert!(run_cli(&target, &["ls"]).await.stdout.is_empty());
    assert_eq!(
        fs::read_dir(target.paper_state().join("sessions"))
            .unwrap()
            .count(),
        0
    );
    let workspace = target.cwd.join("my project");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("design.md"), "Do not overwrite").unwrap();
    let imported = run_cli(&target, &["import", file, "--cwd", "my project"]).await;
    success(&imported);
    let id = String::from_utf8(imported.stdout).unwrap();
    let id = id.trim();
    assert_ne!(original, id);
    let dir = target.paper_state().join("sessions").join(id);
    assert_eq!(
        fs::read_to_string(dir.join("notes.md")).unwrap(),
        "Test host"
    );
    assert!(dir.join("notes.visible").exists());
    let saved = paper_core::session::Draft::load(&dir).unwrap().unwrap();
    assert_eq!(saved.percent, 65);
    assert_eq!(saved.path, dir.join("draft.md"));
    assert_eq!(fs::read_to_string(saved.path).unwrap(), "# Roadmap");
    assert_eq!(
        fs::read_to_string(workspace.join("design.md")).unwrap(),
        "Do not overwrite"
    );
    let events = Journal::read_path_after(&dir.join("events.jsonl"), 0).unwrap();
    let image = events
        .iter()
        .find_map(paper_session::artifact_path)
        .unwrap();
    assert_eq!(fs::read(dir.join(image)).unwrap(), png);
    assert!(events.iter().all(|e| e.session_id.0 == id));
    assert!(matches!(&events[0].event,Event::SessionCreated{cwd,..} if Path::new(cwd)==workspace));
    let another = run_cli(&target, &["import", "plain.paper"]).await;
    success(&another);
    let second = String::from_utf8(another.stdout).unwrap();
    assert_ne!(id, second.trim());
    assert!(!target
        .paper_state()
        .join("sessions")
        .join(second.trim())
        .join("draft.json")
        .exists());
    stop(daemon).await;
    let daemon = target.daemon(&url).await;
    success(&run_cli(&target, &["--resume", "trip", "-p", "Follow up"]).await);
    let calls = requests.await.unwrap();
    let history = calls[1]["messages"].to_string();
    for phrase in ["First prompt", "First result", "Test host", "Follow up"] {
        assert!(history.contains(phrase), "{phrase}");
    }
    stop(daemon).await;
}
