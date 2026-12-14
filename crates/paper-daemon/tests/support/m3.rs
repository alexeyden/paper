use super::*;
use chrono::{Duration as WallDuration, Utc};
use paper_core::{
    ids::{QuestionId, SessionId},
    question::Resolution,
    work::GoalStatus,
};
use paper_session::Catalog;

pub(super) async fn create(env: &Env) -> Value {
    let mut client = RpcClient::connect(&env.socket()).await;
    let result = client.call("session.create", json!({"cwd":env.cwd})).await;
    assert!(result["result"]["session_id"].is_string(), "{result}");
    result["result"]["session_id"].clone()
}

pub(super) fn journal_path(env: &Env, id: &Value) -> PathBuf {
    env.paper_state()
        .join("sessions")
        .join(id.as_str().unwrap())
        .join("events.jsonl")
}

pub(super) async fn wait_for(env: &Env, id: &Value, predicate: impl Fn(&Record) -> bool) -> Record {
    timeout(DEADLINE, async {
        loop {
            if let Ok(records) = Journal::read_path_after(&journal_path(env, id), 0) {
                if let Some(record) = records.into_iter().find(&predicate) {
                    break record;
                }
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected journal record")
}

pub(super) async fn kill(daemon: Child) {
    signal(&daemon, libc::SIGKILL);
    assert!(!output(daemon).await.status.success());
}

pub(super) fn multi(calls: &[(&str, &str, Value)]) -> String {
    let calls: Vec<_> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, args))| fragment(index, Some(id), Some(name), &args.to_string()))
        .collect();
    choice(
        json!({"tool_calls":calls,"reasoning_content":"Check the repository."}),
        None,
    ) + &done("tool_calls")
}

pub(super) fn ask(deadline: Option<chrono::DateTime<Utc>>) -> Value {
    json!({"deadline":deadline,"questions":[{"prompt":"Which check should be retried?","kind":"single_choice","choices":["unit","lint"]}]})
}

#[tokio::test]
async fn detached_goal_wake_restarts_waiting_and_answers_from_two_sheets() {
    cli_binary();
    let env = Env::new();
    let first = multi(&[
        (
            "todo",
            "todo_write",
            json!({"items":[{"id":"audit","text":"Audit repository","status":"in_progress"}]}),
        ),
        (
            "edit",
            "fs_edit",
            json!({"path":"note.txt","old_string":"draft","new_string":"ready"}),
        ),
        (
            "monitor",
            "shell_monitor",
            json!({"action":"start","name":"checks","command":"printf 'started\\n'; exec sleep 60"}),
        ),
        ("ask", "ask_user", ask(None)),
        ("read", "fs_read", json!({"path":"note.txt"})),
        (
            "todo2",
            "todo_update",
            json!({"id":"audit","status":"completed"}),
        ),
    ]);
    let (url, mock) = mock(vec![
        Response::Stream(first),
        Response::Stream(choice(json!({"content":"Repository checked."}), None) + &done("stop")),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let id = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let goal = client
        .call(
            "session.goal",
            json!({"session_id":id,"action":"set","text":"Check the repository","token_budget":24}),
        )
        .await;
    assert!(goal["result"]["goal"]["id"].is_string(), "{goal}");
    let wake = client.call("schedule.wake", json!({
        "session_id":id,"at":Utc::now() + WallDuration::milliseconds(400),"prompt":"Run the repository check."
    })).await;
    assert!(wake["result"]["id"].is_string(), "{wake}");
    drop(client);

    let waiting = wait_for(&env, &id, |r| matches!(r.event, Event::QuestionWaiting(_))).await;
    let Event::QuestionWaiting(waiting_question) = waiting.event else {
        unreachable!()
    };
    assert_eq!(
        fs::read_to_string(env.cwd.join("note.txt")).unwrap(),
        "ready\n"
    );
    kill(daemon).await;
    let daemon = env.daemon(&url).await;

    let make_sheet = || {
        let mut command = env.command(cli_binary());
        command.args(["attach", id.as_str().unwrap()]);
        interactive::pty::Pty::spawn(command, 90, 26)
    };
    let mut one = make_sheet();
    let mut two = make_sheet();
    tokio::join!(one.probe(b""), two.probe(b""));
    tokio::join!(
        one.until("question in first sheet", |pty| pty
            .screen
            .text("sheet", "Which check should be retried?")),
        two.until("question in second sheet", |pty| pty
            .screen
            .text("sheet", "Which check should be retried?")),
    );
    tokio::join!(one.send(b"\r"), two.send(b"\x1b[B\r"));
    tokio::join!(
        one.until("continued first sheet", |pty| pty
            .screen
            .text("sheet", "Repository checked.")),
        two.until("continued second sheet", |pty| pty
            .screen
            .text("sheet", "Repository checked.")),
    );
    let requests = mock.await.unwrap();
    assert_eq!(requests.len(), 2);
    let paired: Vec<_> = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["tool_call_id"].as_str().unwrap())
        .collect();
    assert_eq!(paired, ["todo", "edit", "monitor", "ask", "read", "todo2"]);
    assert_eq!(result(&requests[1], "read")["data"]["lines"], "1\tready\n");
    let answers = result(&requests[1], "ask")["data"]["answers"].clone();
    assert!(matches!(answers[0].as_str(), Some("unit" | "lint")));
    wait_for(&env, &id, |r| matches!(r.event, Event::TurnCompleted(_))).await;
    let records = Journal::read_path_after(&journal_path(&env, &id), 0).unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.event, Event::InputAccepted { .. }))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.event, Event::QuestionResolved { .. }))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(&r.event, Event::ToolStarted { name, .. } if name == "fs.edit"))
            .count(),
        1
    );
    assert!(records.iter().any(|r| matches!(&r.event, Event::MonitorChanged(m) if m.status == paper_core::monitor::MonitorStatus::Interrupted)));
    kill(daemon).await;
    let daemon = env.daemon(&url).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let answer = client
        .call(
            "session.answer",
            json!({"session_id":id,"question_id":waiting_question.id,"answers":answers}),
        )
        .await;
    assert_eq!(answer["result"]["resolution"]["answers"], answers);
    let conflicting = if answers[0] == "lint" { "unit" } else { "lint" };
    let answer = client
        .call(
            "session.answer",
            json!({"session_id":id,"question_id":waiting_question.id,"answers":[conflicting]}),
        )
        .await;
    assert_eq!(answer["error"]["code"], -32010);
    let goal = client.call("session.info", json!({"session_id":id})).await;
    let goal: paper_core::work::Goal =
        serde_json::from_value(goal["result"]["goal"].clone()).unwrap();
    assert_eq!(goal.status, GoalStatus::BudgetExhausted);
    assert_eq!(goal.tokens_used, 24);
    drop(one);
    drop(two);
    stop(daemon).await;
}

#[tokio::test]
async fn firing_and_question_journal_barriers_survive_independent_store_recovery() {
    let env = Env::new();
    let (url, mock) = mock(vec![
        Response::Stream(multi(&[
            (
                "mark",
                "shell_run",
                json!({"command":"printf 'once\\n' >> marker"}),
            ),
            ("ask", "ask_user", ask(None)),
            ("after", "fs_read", json!({"path":"note.txt"})),
        ])),
        Response::Stream(choice(json!({"content":"Confirmed."}), None) + &done("stop")),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let id = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let due = Utc::now() + WallDuration::hours(1);
    let schedule = client
        .call(
            "schedule.create",
            json!({
                 "session_id":id,"kind":"once","at":due,"prompt":"Run once"
            }),
        )
        .await;
    assert!(schedule["result"]["id"].is_string(), "{schedule}");
    drop(client);
    kill(daemon).await;

    // Simulate loss after the firing transaction and before the session actor sees it.
    let mut catalog = Catalog::open(&env.paper_state()).unwrap();
    catalog.mark_startup_overdue(due).unwrap();
    assert_eq!(catalog.fire_due(due).unwrap().scanned, 1);
    assert_eq!(catalog.fire_due(due).unwrap().scanned, 0);
    drop(catalog);
    let daemon = env.daemon(&url).await;
    let waiting = wait_for(&env, &id, |r| matches!(r.event, Event::QuestionWaiting(_))).await;
    let Event::QuestionWaiting(question) = waiting.event else {
        unreachable!()
    };
    kill(daemon).await;

    // The journal acceptance survives while the queue acknowledgement is lost.
    let db = rusqlite::Connection::open(env.paper_state().join("paper.db")).unwrap();
    db.execute("UPDATE pending_inputs SET state='queued',turn_id=NULL", [])
        .unwrap();
    let session = SessionId(id.as_str().unwrap().into());
    let mut journal = Journal::open(&env.paper_state(), session).unwrap();
    journal
        .append(
            waiting.turn_id,
            Event::QuestionResolved {
                id: QuestionId(question.id.0),
                resolution: Resolution::Answered {
                    answers: vec![json!("lint")],
                },
            },
        )
        .unwrap();
    journal.sync().unwrap();
    drop(journal);
    drop(db);
    let daemon = env.daemon(&url).await;
    wait_for(&env, &id, |r| matches!(r.event, Event::TurnCompleted(_))).await;
    stop(daemon).await;
    let daemon = env.daemon(&url).await;

    let records = Journal::read_path_after(&journal_path(&env, &id), 0).unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.event, Event::InputAccepted { .. }))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.event, Event::TurnStarted {}))
            .count(),
        1
    );
    assert_eq!(
        fs::read_to_string(env.cwd.join("marker")).unwrap(),
        "once\n"
    );
    let requests = mock.await.unwrap();
    assert_eq!(
        result(&requests[1], "ask")["data"]["answers"],
        json!(["lint"])
    );
    timeout(DEADLINE, async {
        loop {
            let db = rusqlite::Connection::open(env.paper_state().join("paper.db")).unwrap();
            let state: String = db
                .query_row("SELECT state FROM pending_inputs", [], |row| row.get(0))
                .unwrap();
            if state == "accepted" {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    stop(daemon).await;
}

#[tokio::test]
async fn question_deadline_elapsed_while_daemon_was_down() {
    let env = Env::new();
    let deadline = Utc::now() + WallDuration::milliseconds(900);
    let (url, mock) = mock(vec![
        Response::Stream(tool("ask", "ask_user", ask(Some(deadline)))),
        Response::Stream(choice(json!({"content":"Timed out."}), None) + &done("stop")),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let id = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let prompt = client
        .call(
            "session.prompt",
            json!({"session_id":id,"text":"Ask a question"}),
        )
        .await;
    assert!(prompt["result"]["turn_id"].is_string());
    wait_for(&env, &id, |r| matches!(r.event, Event::QuestionWaiting(_))).await;
    kill(daemon).await;
    sleep((deadline - Utc::now()).to_std().unwrap_or_default() + Duration::from_millis(30)).await;
    let daemon = env.daemon(&url).await;
    wait_for(&env, &id, |r| matches!(r.event, Event::TurnCompleted(_))).await;
    let requests = mock.await.unwrap();
    assert_eq!(result(&requests[1], "ask")["error"]["code"], "timed_out");
    stop(daemon).await;
}

#[tokio::test]
async fn injected_clock_queues_busy_session_and_ignores_backward_repeat() {
    let env = Env::new();
    let clock = Arc::new(std::sync::Mutex::new(
        "2026-11-22T00:00:00Z"
            .parse::<chrono::DateTime<Utc>>()
            .unwrap(),
    ));
    let move_clock = clock.clone();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let server = Server::bind(
        &env.socket(),
        env.paper_state(),
        "scripted".into(),
        Arc::new(GatedProvider(gate.clone())),
        1,
        vec![],
    )
    .unwrap()
    .with_clock(move || *move_clock.lock().unwrap());
    let shutdown = CancellationToken::new();
    let serve = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let id = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let create_schedule = client.call("schedule.create", json!({
        "session_id":id,"kind":"cron","cron":"* * * * *","timezone":"UTC","prompt":"Scheduled",
    })).await;
    assert!(
        create_schedule["result"]["id"].is_string(),
        "{create_schedule}"
    );
    let prompt = client
        .call(
            "session.prompt",
            json!({"session_id":id,"text":"Interactive"}),
        )
        .await;
    assert!(prompt["result"]["turn_id"].is_string());
    let initial = *clock.lock().unwrap();
    *clock.lock().unwrap() = initial + WallDuration::minutes(1);
    let state = |expected: &str| {
        let expected = expected.to_owned();
        let env = &env;
        async move {
            timeout(DEADLINE, async {
                loop {
                    let db =
                        rusqlite::Connection::open(env.paper_state().join("paper.db")).unwrap();
                    let state = db.query_row("SELECT state FROM pending_inputs", [], |row| {
                        row.get::<_, String>(0)
                    });
                    if state.is_ok_and(|state| state == expected) {
                        break;
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        }
    };
    state("queued").await;
    gate.add_permits(1);
    state("accepted").await;
    gate.add_permits(1);
    let accepted = wait_for(&env, &id, |r| {
        matches!(r.event, Event::InputAccepted { .. })
    })
    .await
    .turn_id;
    wait_for(&env, &id, |r| {
        r.turn_id == accepted && matches!(r.event, Event::TurnCompleted(_))
    })
    .await;
    *clock.lock().unwrap() = initial;
    sleep(Duration::from_millis(1100)).await;
    *clock.lock().unwrap() = initial + WallDuration::minutes(1);
    sleep(Duration::from_millis(1100)).await;
    let records = Journal::read_path_after(&journal_path(&env, &id), 0).unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.event, Event::InputAccepted { .. }))
            .count(),
        1
    );
    let closed = client.call("session.close", json!({"session_id":id})).await;
    assert_eq!(closed["result"]["archived"], true);
    let list = client.call("schedule.list", json!({"session_id":id})).await;
    assert_eq!(list["result"]["schedules"], json!([]));
    shutdown.cancel();
    serve.await.unwrap().unwrap();
}

#[tokio::test]
async fn missed_firings_coalesce_and_schedule_limit_is_transactional() {
    let env = Env::new();
    let at = "2026-11-22T00:00:00Z"
        .parse::<chrono::DateTime<Utc>>()
        .unwrap();
    let server = Server::bind(
        &env.socket(),
        env.paper_state(),
        "scripted".into(),
        Arc::new(Scripted),
        1,
        vec![],
    )
    .unwrap()
    .with_clock(move || at);
    let shutdown = CancellationToken::new();
    let serve = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let id = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    for catch_up in [false, true] {
        for kind in ["cron", "once"] {
            let mut spec = json!({"session_id":id,"kind":kind,"timezone":"UTC","catch_up":catch_up,"prompt":format!("{kind}-{catch_up}")});
            if kind == "cron" {
                spec["cron"] = json!("* * * * *");
            } else {
                spec["at"] = json!(at + WallDuration::minutes(1));
            }
            let response = client.call("schedule.create", spec).await;
            assert!(response["result"]["id"].is_string(), "{response}");
        }
    }
    shutdown.cancel();
    serve.await.unwrap().unwrap();
    let session = SessionId(id.as_str().unwrap().into());
    let mut catalog = Catalog::open(&env.paper_state()).unwrap();
    let later = at + WallDuration::weeks(1);
    catalog.mark_startup_overdue(later).unwrap();
    assert_eq!(catalog.fire_due(later).unwrap().scanned, 4);
    assert_eq!(catalog.fire_due(later).unwrap().scanned, 0);
    let prompt: Vec<_> = catalog
        .pending_inputs()
        .unwrap()
        .into_iter()
        .map(|input| input.text)
        .collect();
    assert_eq!(prompt.len(), 1, "only the head of the queue is eligible");
    let head = catalog.queued_head(&session).unwrap().unwrap();
    assert!(head.text.ends_with("-true"));
    catalog.acknowledge_input(&head, None).unwrap();
    let second = catalog.queued_head(&session).unwrap().unwrap();
    assert!(second.text.ends_with("-true"));
    assert_ne!(second.text, head.text);
    catalog.acknowledge_input(&second, None).unwrap();
    assert!(catalog.queued_head(&session).unwrap().is_none());
    assert_eq!(catalog.schedules(&session).unwrap().len(), 2);
    assert!(catalog
        .schedules(&session)
        .unwrap()
        .iter()
        .all(|schedule| schedule.next_due == later + WallDuration::minutes(1)));

    let request = |i: u64| {
        paper_core::schedule::ScheduleRequest {
            kind: paper_core::schedule::TriggerKind::Once,
            cron: None,
            at: Some(later + WallDuration::hours(1)),
            timezone: Some("UTC".into()),
            catch_up: false,
            prompt: format!("reminder {i}"),
        }
        .prepare(session.clone(), later)
        .unwrap()
    };
    for i in 0..47 {
        catalog.create_schedule(request(i), Some(i)).unwrap();
    }
    let retry = catalog.create_schedule(request(0), Some(0)).unwrap();
    assert_eq!(
        retry.id,
        catalog.schedule_operation(&session, 0).unwrap().unwrap().id
    );
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let jobs: Vec<_> = (0..2)
        .map(|i| {
            let root = env.paper_state();
            let barrier = barrier.clone();
            let schedule = request(100 + i);
            std::thread::spawn(move || {
                let mut db = Catalog::open(&root).unwrap();
                barrier.wait();
                db.create_schedule(schedule, None).is_ok()
            })
        })
        .collect();
    assert_eq!(
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .filter(|success| *success)
            .count(),
        1
    );
    assert_eq!(catalog.schedules(&session).unwrap().len(), 50);
}

#[tokio::test]
async fn monitor_completion_wakes_the_owner_once_for_each_task() {
    let cli = cli_binary();
    let env = Env::new();
    let finish = |text| Response::Stream(choice(json!({"content":text}), None) + &done("stop"));
    let (url, providers) = mock(vec![
        Response::Stream(tool("start-download", "shell_monitor", json!({
            "action":"start","name":"successful transfer",
            "command":r#"printf '%s\n' 'PAPER_PROGRESS {"bytes":10,"total":20}'; while [ ! -f finish-download ]; do sleep .05; done"#
        }))),
        finish("Transfer started."),
        finish("Transfer completed."),
        finish("Transfer failed."),
        finish("Watched transfer completed."),
    ]).await;
    let daemon = env.daemon(&url).await;
    let run = output(
        env.command(cli)
            .args(["--name", "downloads", "-p", "Start the download"])
            .spawn()
            .unwrap(),
    )
    .await;
    assert!(run.status.success(), "{run:?}");
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let session = rpc
        .call("session.resolve", json!({"session_id":"downloads"}))
        .await["result"]["id"]
        .clone();
    let progress = wait_for(&env, &session, |record| {
        matches!(record.event, Event::MonitorProgress { .. })
    })
    .await;
    let Event::MonitorProgress { id: first, .. } = progress.event else {
        unreachable!()
    };
    let notice = |record: &Record| {
        matches!(
            &record.event,
            Event::InputAccepted {
                source: paper_core::schedule::InputSource::Monitor { .. },
                ..
            }
        )
    };
    let records = || Journal::read_path_after(&journal_path(&env, &session), 0).unwrap();
    assert_eq!(records().iter().filter(|record| notice(record)).count(), 0);
    fs::write(env.cwd.join("finish-download"), "").unwrap();

    async fn reported(env: &Env, session: &Value, id: &str, marker: &str) {
        let accepted = wait_for(env, session, |record| {
            matches!(
                &record.event, Event::InputAccepted {
                    source:paper_core::schedule::InputSource::Monitor {id: monitor, ..},
                    text, ..
                } if monitor.0 == id && text.contains(marker)
            )
        })
        .await;
        wait_for(env, session, |record| {
            record.turn_id == accepted.turn_id && matches!(record.event, Event::TurnCompleted(_))
        })
        .await;
    }

    reported(&env, &session, &first.0, "\"status\":\"completed\"").await;
    let failed = rpc
        .call(
            "shell.monitor",
            json!({
                "session_id":session,"action":"start","name":"failing transfer","command":"exit 7"
            }),
        )
        .await["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    reported(&env, &session, &failed, "\"status\":\"failed\"").await;
    let watcher = rpc.call("shell.monitor", json!({
        "session_id":session,"action":"start","name":"watcher","completion":"signal",
        "command":r#"printf '%s\n' 'PAPER_COMPLETE {"ok":true,"detail":"download finished"}' 'PAPER_COMPLETE {"ok":false}'; while [ ! -f finish-watcher ]; do sleep .05; done; exit 9"#
    })).await["result"]["id"].as_str().unwrap().to_owned();
    reported(&env, &session, &watcher, "download finished").await;
    let watched = rpc
        .call(
            "shell.monitor",
            json!({"session_id":session,"action":"inspect","id":watcher}),
        )
        .await;
    assert_eq!(watched["result"]["task"]["status"], "running");
    assert_eq!(watched["result"]["task"]["outcome"]["ok"], true);
    fs::write(env.cwd.join("finish-watcher"), "").unwrap();
    wait_for(&env, &session, |record| {
        matches!(&record.event, Event::MonitorChanged(task)
        if task.id.0 == watcher && task.exit_code == Some(9))
    })
    .await;
    assert_eq!(records().iter().filter(|record| notice(record)).count(), 3);

    let requests = providers.await.unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| message["role"] == "tool"
            && message["content"]
                .as_str()
                .is_some_and(|text| text.contains("end your turn")
                    && text.contains("No polling or scheduled wake"))));
    assert!(requests[2].to_string().contains("successful transfer"));
    assert!(requests[3].to_string().contains("Exit code 7"));
    assert!(requests[4].to_string().contains("download finished"));
    stop(daemon).await;
    let daemon = env.daemon(&url).await;
    assert_eq!(records().iter().filter(|record| notice(record)).count(), 3);
    let catalog = Catalog::open(&env.paper_state()).unwrap();
    assert!(catalog.pending_inputs().unwrap().is_empty());
    stop(daemon).await;
}

#[tokio::test]
async fn monitor_caps_output_and_cancels_its_process_group() {
    let env = Env::new();
    let (url, mock) = mock(vec![Response::Stream(
        choice(json!({"content":"Other session responsive."}), None) + &done("stop"),
    )])
    .await;
    let daemon = env.daemon(&url).await;
    let id = create(&env).await;
    let other = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let started = client.call("shell.monitor", json!({
        "session_id":id,"action":"start","name":"noisy checks",
        "command":"head -c 20000 /dev/zero | tr '\\000' x; echo; (sleep 3; touch leaked) & echo ready > spawned; yes noise | head -n 30000; wait",
    })).await;
    assert!(started["result"]["id"].is_string(), "{started}");
    let monitor = started["result"]["id"].clone();
    drop(client);
    timeout(DEADLINE, async {
        while !env.cwd.join("spawned").is_file() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut client = RpcClient::connect(&env.socket()).await;
    let prompt = client
        .call(
            "session.prompt",
            json!({"session_id":other,"text":"Continue independently"}),
        )
        .await;
    assert!(prompt["result"]["turn_id"].is_string());
    wait_for(&env, &other, |r| matches!(r.event, Event::TurnCompleted(_))).await;
    let cancelled = client
        .call(
            "shell.monitor",
            json!({"session_id":id,"action":"cancel","id":monitor}),
        )
        .await;
    assert_eq!(cancelled["result"]["cancelled"], true);
    let terminal = wait_for(&env, &id, |r| matches!(&r.event, Event::MonitorChanged(m) if m.status == paper_core::monitor::MonitorStatus::Cancelled)).await;
    let Event::MonitorChanged(terminal) = terminal.event else {
        unreachable!()
    };
    assert!(terminal.dropped_bytes >= 20000 - 4096);
    let records = Journal::read_path_after(&journal_path(&env, &id), 0).unwrap();
    let retained: Vec<_> = records
        .iter()
        .flat_map(|record| match &record.event {
            Event::MonitorOutput { lines, .. } => lines.as_slice(),
            _ => &[],
        })
        .collect();
    assert!(retained
        .iter()
        .any(|line| line.truncated && line.text.len() == 4096));
    assert!(retained.len() <= 512);
    assert!(fs::metadata(journal_path(&env, &id)).unwrap().len() < 256 * 1024);
    sleep(Duration::from_secs(3)).await;
    assert!(!env.cwd.join("leaked").exists());
    mock.await.unwrap();
    stop(daemon).await;
}

#[tokio::test]
async fn parallel_fetches_finish_out_of_order_and_edit_is_a_barrier() {
    let env = Env::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let web = tokio::spawn(async move {
        let mut connections = Vec::new();
        for _ in 0..2 {
            let (stream, _) = timeout(Duration::from_secs(2), listener.accept())
                .await
                .expect("both independent reads must start before either finishes")
                .unwrap();
            let mut stream = BufReader::new(stream);
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            let path = request.split_ascii_whitespace().nth(1).unwrap().to_owned();
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            connections.push((path, stream.into_inner()));
        }
        connections.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        for (path, mut stream) in connections {
            let body = path.trim_start_matches('/');
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            sleep(Duration::from_millis(50)).await;
        }
    });
    let first = multi(&[
        ("one", "web_fetch", json!({"url":format!("{origin}/one")})),
        ("two", "web_fetch", json!({"url":format!("{origin}/two")})),
        (
            "edit",
            "fs_edit",
            json!({"path":"note.txt","old_string":"draft","new_string":"ready"}),
        ),
        ("read", "fs_read", json!({"path":"note.txt"})),
    ]);
    let (url, mock) = mock(vec![
        Response::Stream(first),
        Response::Stream(choice(json!({"content":"Finished."}), None) + &done("stop")),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let result_process = output(env.cli("Run the checks")).await;
    assert!(result_process.status.success(), "{result_process:?}");
    let requests = mock.await.unwrap();
    let paired: Vec<_> = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["tool_call_id"].as_str())
        .collect();
    assert_eq!(paired, ["one", "two", "edit", "read"]);
    assert_eq!(result(&requests[1], "one")["data"]["markdown"], "one");
    assert_eq!(result(&requests[1], "two")["data"]["markdown"], "two");
    assert_eq!(result(&requests[1], "read")["data"]["lines"], "1\tready\n");
    let (records, _) = env.journal().await;
    let first_results: Vec<_> = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ToolCompleted { call_id, .. } => Some(call_id.0.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(first_results, paired);
    web.await.unwrap();
    stop(daemon).await;
}

struct BudgetProvider(Arc<std::sync::Mutex<Vec<bool>>>);

#[async_trait::async_trait]
impl Provider for BudgetProvider {
    async fn stream(
        &self,
        request: CompletionRequest,
        _: CancellationToken,
    ) -> anyhow::Result<EventStream> {
        let summary = request.tools.is_empty();
        self.0.lock().unwrap().push(summary);
        if summary {
            assert!(request.instructions.contains("Current goal: Audit notes"));
        }
        use paper_core::event::Usage;
        Ok(Box::pin(futures_util::stream::iter([
            Ok(ProviderEvent::Usage(Usage {
                prompt_tokens: 0,
                completion_tokens: 6,
                total_tokens: 6,
                ..Usage::default()
            })),
            Ok(ProviderEvent::Usage(Usage {
                prompt_tokens: 0,
                completion_tokens: 12,
                total_tokens: 12,
                ..Usage::default()
            })),
            Ok(ProviderEvent::TextDelta(
                if summary { "memory" } else { "done" }.into(),
            )),
            Ok(ProviderEvent::Done(StopReason::Stop)),
        ])))
    }
}

#[tokio::test]
async fn goal_replacement_invalidates_wakes_and_summary_charges_usage_once() {
    let env = Env::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let clock = Arc::new(std::sync::Mutex::new(
        "2026-11-22T00:00:00Z"
            .parse::<chrono::DateTime<Utc>>()
            .unwrap(),
    ));
    let move_clock = clock.clone();
    let tools = serde_json::to_vec(&paper_tools::definitions())
        .unwrap()
        .len()
        / 4;
    let server = Server::bind_with_context(
        &env.socket(),
        env.paper_state(),
        "scripted".into(),
        Arc::new(BudgetProvider(seen.clone())),
        5,
        vec![],
        paper_core::config::ContextLimits {
            context_window: tools + 2200,
            compaction_threshold: (tools + 1200) as f64 / (tools + 2200) as f64,
            idle_compaction: false,
            ..Default::default()
        },
    )
    .unwrap()
    .with_clock(move || *move_clock.lock().unwrap());
    let shutdown = CancellationToken::new();
    let serve = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let id = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    for text in ["a".repeat(3000), "b".repeat(3000)] {
        let result = client
            .call("session.prompt", json!({"session_id":id,"text":text}))
            .await;
        let turn = result["result"]["turn_id"].as_str().unwrap().to_owned();
        wait_for(&env, &id, |r| {
            r.turn_id.as_ref().is_some_and(|id| id.0 == turn)
                && matches!(r.event, Event::TurnCompleted(_))
        })
        .await;
    }
    let at = *clock.lock().unwrap();
    let old = client
        .call(
            "session.goal",
            json!({"session_id":id,"action":"set","text":"Old goal"}),
        )
        .await;
    let old_id = old["result"]["goal"]["id"].clone();
    let wake = client
        .call(
            "schedule.wake",
            json!({"session_id":id,"at":at + WallDuration::seconds(30),"prompt":"stale wake"}),
        )
        .await;
    assert!(wake["result"]["id"].is_string());
    let goal = client
        .call(
            "session.goal",
            json!({"session_id":id,"action":"set","text":"Audit notes","token_budget":10}),
        )
        .await;
    assert_ne!(goal["result"]["goal"]["id"], old_id);
    let list = client.call("schedule.list", json!({"session_id":id})).await;
    assert_eq!(list["result"]["schedules"], json!([]));
    let wake = client
        .call(
            "schedule.wake",
            json!({"session_id":id,"at":at + WallDuration::seconds(60),"prompt":"new wake"}),
        )
        .await;
    assert!(wake["result"]["id"].is_string());
    *clock.lock().unwrap() = at + WallDuration::minutes(5);
    wait_for(&env, &id, |r| matches!(&r.event, Event::TurnFailed(terminal) if terminal.outcome == Outcome::GoalStopped)).await;
    let info = client.call("session.info", json!({"session_id":id})).await;
    assert_eq!(info["result"]["goal"]["tokens_used"], 12);
    assert_eq!(info["result"]["goal_overrun_tokens"], 2);
    assert_eq!(info["result"]["usage"]["total_tokens"], 36);
    assert_eq!(*seen.lock().unwrap(), [false, false, true]);
    let explicit = client
        .call(
            "session.prompt",
            json!({"session_id":id,"text":"Explicit follow up"}),
        )
        .await;
    let turn = explicit["result"]["turn_id"].as_str().unwrap().to_owned();
    wait_for(&env, &id, |r| {
        r.turn_id.as_ref().is_some_and(|id| id.0 == turn)
            && matches!(r.event, Event::TurnCompleted(_))
    })
    .await;
    assert_eq!(*seen.lock().unwrap(), [false, false, true, false]);
    shutdown.cancel();
    serve.await.unwrap().unwrap();
}

#[tokio::test]
async fn crashed_goal_request_is_charged_an_estimate_on_restart() {
    let env = Env::new();
    let (url, mock) = mock(vec![
        Response::Stall(choice(json!({"content":"Streaming."}), None)),
        Response::Stream(
            choice(json!({"content":"Explicit prompt still works."}), None) + &done("stop"),
        ),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let id = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let goal = client
        .call(
            "session.goal",
            json!({"session_id":id,"action":"set","text":"Audit","token_budget":100}),
        )
        .await;
    assert!(goal["result"]["goal"]["id"].is_string());
    let wake = client
        .call(
            "schedule.wake",
            json!({
                "session_id":id,"at":Utc::now() + WallDuration::milliseconds(250),"prompt":"Start"
            }),
        )
        .await;
    assert!(wake["result"]["id"].is_string());
    wait_for(&env, &id, |r| matches!(r.event, Event::TextDelta { .. })).await;
    kill(daemon).await;
    let daemon = env.daemon(&url).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let info = client.call("session.info", json!({"session_id":id})).await;
    let goal = &info["result"]["goal"];
    assert_eq!(goal["status"], "budget_exhausted");
    assert_eq!(goal["tokens_used"], goal["estimated_tokens"]);
    assert!(info["result"]["goal_overrun_tokens"].as_u64().unwrap() > 0);
    let explicit = client
        .call("session.prompt", json!({"session_id":id,"text":"Explicit"}))
        .await;
    assert!(explicit["result"]["turn_id"].is_string(), "{explicit}");
    wait_for(&env, &id, |r| matches!(r.event, Event::TurnCompleted(_))).await;
    assert_eq!(mock.await.unwrap().len(), 2);
    stop(daemon).await;
}

#[tokio::test]
async fn fork_keeps_question_history_and_archive_settles_background_work() {
    let env = Env::new();
    let (url, mock) = mock(vec![
        Response::Stream(tool("ask", "ask_user", ask(None))),
        Response::Stream(
            choice(json!({"content":"Fork works independently."}), None) + &done("stop"),
        ),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let source = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let prompt = client
        .call(
            "session.prompt",
            json!({"session_id":source,"text":"Ask now"}),
        )
        .await;
    assert!(prompt["result"]["turn_id"].is_string());
    let waiting = wait_for(&env, &source, |r| {
        matches!(r.event, Event::QuestionWaiting(_))
    })
    .await;
    let Event::QuestionWaiting(question) = waiting.event else {
        unreachable!()
    };
    for (delay, prompt) in [
        (WallDuration::milliseconds(300), "Already queued"),
        (WallDuration::hours(1), "Future reminder"),
    ] {
        let scheduled = client
            .call(
                "schedule.create",
                json!({"session_id":source,"kind":"once","at":Utc::now() + delay,"prompt":prompt}),
            )
            .await;
        assert!(scheduled["result"]["id"].is_string());
    }
    let fork = client
        .call(
            "session.fork",
            json!({"source_id":source,"through_seq":waiting.seq}),
        )
        .await;
    let fork = fork["result"]["session_id"].clone();
    assert!(fork.is_string());
    let attached = client
        .call("session.attach", json!({"session_id":fork}))
        .await;
    assert_eq!(attached["result"]["status"], "idle");
    assert!(attached["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|event| event["type"] == "question.waiting"));
    let list = client
        .call("schedule.list", json!({"session_id":fork}))
        .await;
    assert_eq!(list["result"]["schedules"], json!([]));
    let stale = client
        .call(
            "session.answer",
            json!({"session_id":fork,"question_id":question.id,"answers":["lint"]}),
        )
        .await;
    assert_eq!(stale["error"]["code"], -32011);
    let prompt = client
        .call(
            "session.prompt",
            json!({"session_id":fork,"text":"Work independently"}),
        )
        .await;
    assert!(prompt["result"]["turn_id"].is_string(), "{prompt}");
    wait_for(&env, &fork, |r| matches!(r.event, Event::TurnCompleted(_))).await;

    let source_id = SessionId(source.as_str().unwrap().into());
    let pending = timeout(DEADLINE, async {
        loop {
            let catalog = Catalog::open(&env.paper_state()).unwrap();
            if let Some(pending) = catalog.queued_head(&source_id).unwrap() {
                break pending;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let archive = client
        .call("session.close", json!({"session_id":source}))
        .await;
    assert_eq!(archive["result"]["archived"], true);
    let catalog = Catalog::open(&env.paper_state()).unwrap();
    assert_eq!(
        catalog.input_delivery(&source_id, &pending.id).unwrap(),
        Some(paper_core::schedule::InputDelivery::Settled)
    );
    assert!(catalog.schedules(&source_id).unwrap().is_empty());
    let stale = client
        .call(
            "session.answer",
            json!({"session_id":source,"question_id":question.id,"answers":["lint"]}),
        )
        .await;
    assert_eq!(stale["error"]["data"]["outcome"], "cancelled");
    assert_eq!(mock.await.unwrap().len(), 2);
    let source_events = Journal::read_path_after(&journal_path(&env, &source), 0).unwrap();
    assert!(!source_events
        .iter()
        .any(|record| matches!(record.event, Event::InputAccepted { .. })));
    stop(daemon).await;
}

struct DeadlineProvider(chrono::DateTime<Utc>);

#[async_trait::async_trait]
impl Provider for DeadlineProvider {
    async fn stream(
        &self,
        request: CompletionRequest,
        _: CancellationToken,
    ) -> anyhow::Result<EventStream> {
        let events = if matches!(request.history.as_slice(), [Message::User(text)] if text == "Ask now")
        {
            vec![
                ProviderEvent::ToolCall(ToolCall {
                    id: ToolCallId("ask".into()),
                    name: "ask_user".into(),
                    arguments: ask(Some(self.0)).to_string(),
                }),
                ProviderEvent::Done(StopReason::ToolCalls),
            ]
        } else {
            vec![ProviderEvent::Done(StopReason::Stop)]
        };
        Ok(Box::pin(futures_util::stream::iter(
            events.into_iter().map(Ok),
        )))
    }
}

#[tokio::test]
async fn invalid_due_rows_leave_healthy_reminders_and_question_deadlines_running() {
    let env = Env::new();
    let at = "2026-11-22T10:00:00Z"
        .parse::<chrono::DateTime<Utc>>()
        .unwrap();
    let deadline = at + WallDuration::minutes(2);
    let clock = Arc::new(std::sync::Mutex::new(at));
    let move_clock = clock.clone();
    let server = Server::bind(
        &env.socket(),
        env.paper_state(),
        "scripted".into(),
        Arc::new(DeadlineProvider(deadline)),
        5,
        vec![],
    )
    .unwrap()
    .with_clock(move || *move_clock.lock().unwrap());
    let shutdown = CancellationToken::new();
    let serve = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let reminder = create(&env).await;
    let question = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let mut invalid_ids = Vec::new();
    for _ in 0..2 {
        let response = client.call("schedule.create", json!({
            "session_id":reminder,"kind":"cron","cron":"* * * * *","timezone":"UTC","prompt":"Corrupt fixture",
        })).await;
        invalid_ids.push(response["result"]["id"].as_str().unwrap().to_owned());
    }
    let healthy = client
        .call(
            "schedule.create",
            json!({
                "session_id":reminder,"kind":"once","at":deadline,"prompt":"Healthy reminder",
            }),
        )
        .await;
    assert!(healthy["result"]["id"].is_string());
    let prompt = client
        .call(
            "session.prompt",
            json!({"session_id":question,"text":"Ask now"}),
        )
        .await;
    assert!(prompt["result"]["turn_id"].is_string());
    wait_for(&env, &question, |record| {
        matches!(record.event, Event::QuestionWaiting(_))
    })
    .await;

    let db = rusqlite::Connection::open(env.paper_state().join("paper.db")).unwrap();
    db.execute(
        "UPDATE schedules SET payload='{' WHERE id=?1",
        [&invalid_ids[0]],
    )
    .unwrap();
    db.execute(
        "UPDATE schedules SET payload=json_set(payload, '$.cron', '0 9 31 2 *') WHERE id=?1",
        [&invalid_ids[1]],
    )
    .unwrap();
    drop(db);
    *clock.lock().unwrap() = deadline;

    wait_for(&env, &reminder, |record| matches!(&record.event, Event::InputAccepted { text, .. } if text == "Healthy reminder")).await;
    wait_for(&env, &reminder, |record| {
        matches!(record.event, Event::TurnCompleted(_))
    })
    .await;
    wait_for(&env, &question, |record| {
        matches!(
            &record.event,
            Event::QuestionResolved {
                resolution: Resolution::TimedOut,
                ..
            }
        )
    })
    .await;
    wait_for(&env, &question, |record| {
        matches!(record.event, Event::TurnCompleted(_))
    })
    .await;

    let listing = client
        .call("schedule.list", json!({"session_id":reminder}))
        .await;
    assert_eq!(listing["result"]["schedules"], json!([]));
    let failures = listing["result"]["failed_schedules"].as_array().unwrap();
    assert_eq!(failures.len(), 2);
    for (id, expected) in invalid_ids
        .iter()
        .zip(["Invalid schedule payload", "Cannot compute next occurrence"])
    {
        let failure = failures
            .iter()
            .find(|failure| failure["id"] == id.as_str())
            .unwrap();
        assert!(
            failure["error"].as_str().unwrap().starts_with(expected),
            "{failure}"
        );
    }
    let mut catalog = Catalog::open(&env.paper_state()).unwrap();
    assert_eq!(catalog.fire_due(deadline).unwrap().scanned, 0);
    assert_eq!(catalog.next_due().unwrap(), None);
    let deleted = client
        .call(
            "schedule.delete",
            json!({"session_id":reminder,"id":invalid_ids[0]}),
        )
        .await;
    assert_eq!(deleted["result"]["deleted"], true);
    shutdown.cancel();
    serve.await.unwrap().unwrap();
}

#[tokio::test]
async fn one_shot_created_after_rewind_is_live_work() {
    let env = Env::new();
    let startup = "2026-11-22T10:00:00Z"
        .parse::<chrono::DateTime<Utc>>()
        .unwrap();
    let clock = Arc::new(std::sync::Mutex::new(startup));
    let move_clock = clock.clone();
    let server = Server::bind(
        &env.socket(),
        env.paper_state(),
        "scripted".into(),
        Arc::new(Scripted),
        1,
        vec![],
    )
    .unwrap()
    .with_clock(move || *move_clock.lock().unwrap());
    let shutdown = CancellationToken::new();
    let serve = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let id = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    *clock.lock().unwrap() = startup - WallDuration::hours(1);
    let intended_at = startup - WallDuration::minutes(30);
    let response = client
        .call(
            "schedule.create",
            json!({
                "session_id":id,"kind":"once","at":intended_at,"prompt":"Created after rewind",
            }),
        )
        .await;
    assert_eq!(response["result"]["catch_up"], false);
    *clock.lock().unwrap() = intended_at;
    wait_for(&env, &id, |record| matches!(
        &record.event,
        Event::InputAccepted { source: paper_core::schedule::InputSource::Schedule { intended_at: at, .. }, .. } if *at == intended_at
    )).await;
    wait_for(&env, &id, |record| {
        matches!(record.event, Event::TurnCompleted(_))
    })
    .await;
    let listing = client.call("schedule.list", json!({"session_id":id})).await;
    assert_eq!(listing["result"]["schedules"], json!([]));
    shutdown.cancel();
    serve.await.unwrap().unwrap();
}

#[tokio::test]
async fn oversized_free_text_stays_editable_until_it_fits_the_byte_limit() {
    use paper_core::question::MAX_FREE_TEXT_ANSWER_BYTES;

    cli_binary();
    let env = Env::new();
    let (url, mock) = mock(vec![
        Response::Stream(tool(
            "ask",
            "ask_user",
            json!({
                "questions":[{"prompt":"Enter the response.","kind":"free_text"}]
            }),
        )),
        Response::Stream(choice(json!({"content":"Answer received."}), None) + &done("stop")),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let id = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let prompt = client
        .call("session.prompt", json!({"session_id":id,"text":"Ask now"}))
        .await;
    assert!(prompt["result"]["turn_id"].is_string());
    wait_for(&env, &id, |record| {
        matches!(record.event, Event::QuestionWaiting(_))
    })
    .await;

    let mut command = env.command(cli_binary());
    command.args(["attach", id.as_str().unwrap()]);
    let mut sheet = interactive::pty::Pty::spawn(command, 90, 26);
    sheet.probe(b"").await;
    sheet
        .until("free-text question", |pty| {
            pty.screen.text("sheet", "Enter the response.")
        })
        .await;
    let valid = "é".repeat(MAX_FREE_TEXT_ANSWER_BYTES / 'é'.len_utf8());
    let paste = format!("\x1b[200~{valid}é\x1b[201~\r");
    sheet.send(paste.as_bytes()).await;
    sheet
        .until("client-side byte limit", |pty| {
            pty.screen
                .text("chrome", "Answer must be at most 16384 bytes")
        })
        .await;
    assert!(!Journal::read_path_after(&journal_path(&env, &id), 0)
        .unwrap()
        .iter()
        .any(|record| matches!(record.event, Event::QuestionResolved { .. })));

    // Removing the last UTF-8 character should submit the original draft at exactly 16 KiB.
    sheet.send(b"\x7f\r").await;
    sheet
        .until("accepted corrected draft", |pty| {
            pty.screen.text("sheet", "Answer received.")
        })
        .await;
    let requests = mock.await.unwrap();
    assert_eq!(
        result(&requests[1], "ask")["data"]["answers"],
        json!([valid])
    );
    stop(daemon).await;
}

#[tokio::test]
async fn monitor_limits_stop_jobs_and_report_each_expiration_once() {
    let env = Env::new();
    let reply =
        || Response::Stream(choice(json!({"content":"Task expired."}), None) + &done("stop"));
    let (url, provider) = mock(vec![reply(), reply()]).await;
    let daemon = env.daemon(&url).await;
    let session = create(&env).await;
    let mut rpc = RpcClient::connect(&env.socket()).await;

    let invalid = rpc.call("shell.monitor", json!({
        "session_id":session,"action":"start","name":"zero limit","command":"true","max_runtime_secs":0
    })).await;
    assert!(invalid["error"]["message"]
        .as_str()
        .unwrap()
        .contains("max_runtime_secs"));

    let quiet = rpc.call("shell.monitor", json!({
        "session_id":session, "action":"start", "name":"stalled transfer", "completion":"signal",
        "inactivity_timeout_secs":1, "max_runtime_secs":4, "retry":true,
        "command":r#"while true; do printf '%s\n' 'PAPER_PROGRESS {"bytes":1}'; sleep .1; done"#
    })).await["result"]["id"].as_str().unwrap().to_owned();
    let active = rpc.call("shell.monitor", json!({
        "session_id":session, "action":"start", "name":"active transfer",
        "inactivity_timeout_secs":1, "max_runtime_secs":2, "retry":true,
        "command":r#"i=0; while true; do i=$((i + 1)); printf 'PAPER_PROGRESS {"bytes":%s}\n' "$i"; sleep .1; done"#
    })).await["result"]["id"].as_str().unwrap().to_owned();

    for (id, reason, detail) in [
        (quiet, "inactivity", "Inactivity timeout expired"),
        (active, "max_runtime", "Maximum runtime expired"),
    ] {
        wait_for(&env, &session, |record| {
            matches!(&record.event,
                Event::MonitorChanged(task) if task.id.0 == id && task.expired.is_some()
            )
        })
        .await;
        let reply = rpc
            .call(
                "shell.monitor",
                json!({
                    "session_id":session, "action":"inspect", "id":id
                }),
            )
            .await;
        assert_eq!(reply["result"]["task"]["expired"], reason);
        assert_eq!(reply["result"]["task"]["detail"], detail);
        assert_eq!(reply["result"]["task"]["status"], "failed");
        wait_for(&env, &session, |record| {
            matches!(&record.event,
                Event::InputAccepted {
                    source:paper_core::schedule::InputSource::Monitor {id: monitor, ..}, text, ..
                } if monitor.0 == id && text.contains(detail)
            )
        })
        .await;
    }

    assert_eq!(provider.await.unwrap().len(), 2);
    let records = Journal::read_path_after(&journal_path(&env, &session), 0).unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::InputAccepted {
                    source: paper_core::schedule::InputSource::Monitor { .. },
                    ..
                }
            ))
            .count(),
        2
    );
    stop(daemon).await;
}

#[tokio::test]
async fn inline_questions_support_mouse_keyboard_and_text_in_one_turn() {
    use interactive::pty::{Draw, Pty};
    cli_binary();
    let env = Env::new();
    let (url, mock) = mock(vec![
        Response::Stream(tool("ask", "ask_user", json!({"questions":[
            {"prompt":"Choose the target","kind":"single_choice","choices":["desktop","mobile"]},
            {"prompt":"Which checks?","kind":"multi_select","choices":["unit","lint","build"]},
            {"prompt":"Any notes?","kind":"free_text"}
        ]}))),
        Response::Stream(choice(json!({"content":"Answers received."}), None) + &done("stop")),
    ]).await;
    let daemon = env.daemon(&url).await;
    let id = create(&env).await;
    let mut command = env.command(cli_binary());
    command.args(["attach", id.as_str().unwrap()]);
    let mut sheet = Pty::spawn(command, 80, 26);
    sheet.probe(b"").await;
    sheet
        .until("ready", |p| p.screen.text("chrome", "Write a prompt"))
        .await;
    sheet.send(b"saved draft").await;
    let mut client = RpcClient::connect(&env.socket()).await;
    client
        .call(
            "session.prompt",
            json!({"session_id":id,"text":"Ask for preferences"}),
        )
        .await;
    sheet
        .until("inline choice", |p| {
            p.screen.text("sheet", "mobile") && p.screen.text("sheet", "Question 1 of 3")
        })
        .await;
    assert!(sheet.screen.text("sheet", "Ask for preferences"));
    assert!(!sheet.screen.text("chrome", "Choose the target"));
    let click = |sheet: &Pty, label: &str| {
        let [x, y] = sheet
            .screen
            .element("sheet")
            .unwrap()
            .commands
            .iter()
            .find_map(|draw| match draw {
                Draw::Text { at, text, .. } if text == label => Some(*at),
                _ => None,
            })
            .unwrap();
        format!("\x1b[<0;{};{}M", x as u16 + 1, (y + 0.5) as u16 + 1)
    };
    sheet.send(click(&sheet, "mobile").as_bytes()).await;
    sheet.send(b"\r").await;
    sheet
        .until("multiple choices", |p| {
            p.screen.text("sheet", "Which checks?")
        })
        .await;
    sheet.send(b"\r").await;
    sheet
        .until("requires selection", |p| {
            p.screen.text("chrome", "Select at least one")
        })
        .await;
    sheet.send(click(&sheet, "lint").as_bytes()).await;
    sheet.send(b"\x1b[B \r").await;
    sheet
        .until("inline text", |p| {
            p.screen.text("sheet", "Type your answer")
        })
        .await;
    sheet.send(b"hell!\x1b[Do").await;
    sheet
        .until("editable answer", |p| p.screen.text("sheet", "hello!"))
        .await;
    sheet.send(b"\r").await;
    sheet
        .until("restored draft", |p| {
            p.screen.text("chrome", "saved draft") && p.screen.text("sheet", "Answers received.")
        })
        .await;
    let requests = mock.await.unwrap();
    assert_eq!(
        result(&requests[1], "ask")["data"]["answers"],
        json!(["mobile", ["build", "lint"], "hello!"])
    );
    assert!(sheet.screen.text("sheet", "build, lint"));
    stop(daemon).await;
}
