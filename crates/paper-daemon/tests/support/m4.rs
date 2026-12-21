use super::m3::{ask, create, journal_path, kill, multi, wait_for};
use super::*;

fn final_text(text: &str) -> Response {
    Response::Stream(choice(json!({"content":text}), None) + &done("stop"))
}
fn records(env: &Env, id: &Value) -> Vec<Record> {
    Journal::read_path_after(&journal_path(env, id), 0).unwrap()
}
fn db(env: &Env) -> rusqlite::Connection {
    rusqlite::Connection::open(env.paper_state().join("paper.db")).unwrap()
}

#[tokio::test]
async fn child_grants_claims_wait_and_goal_survive_detach_and_restart() {
    let env = Env::new();
    fs::create_dir(env.cwd.join(".git")).unwrap();
    let (resume, gate) = tokio::sync::oneshot::channel();
    let (url, requests) = mock(vec![
        Response::Delayed(
            choice(json!({"content":"Working."}), None),
            multi(&[
                (
                    "write",
                    "fs_write",
                    json!({"path":"note.txt","content":"changed"}),
                ),
                (
                    "forbidden",
                    "shell_run",
                    json!({"command":"touch forbidden"}),
                ),
            ]),
            gate,
        ),
        final_text("Task finished."),
        Response::Stream(multi(&[(
            "finish",
            "session_goal",
            json!({"action":"complete"}),
        )])),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let parent = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let goal=client.call("session.goal",json!({"session_id":parent,"action":"set","text":"Delegate edit","token_budget":100000})).await;
    let goal_id = goal["result"]["goal"]["id"].clone();
    assert!(goal_id.is_string());
    let claim = client
        .call(
            "agent.claim",
            json!({"session_id":parent,"path":"note.txt"}),
        )
        .await;
    assert!(claim["result"]["id"].is_string(), "{claim}");
    let spawn = json!({"session_id":parent,"prompt":"Edit the note","tools":["fs_write","fs.write","fs_read"],"operation_id":"delegate"});
    let reply = client.call("agent.spawn", spawn.clone()).await;
    let child = reply["result"]["session_id"].clone();
    assert!(child.is_string(), "{reply}");
    for (caller, name) in [(&parent, "fs_unknown"), (&child, "shell_run")] {
        let rejected=client.call("agent.spawn",json!({"session_id":caller,"prompt":"Invalid subset","tools":[name],"operation_id":"invalid"})).await;
        assert!(rejected["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ungranted"));
    }
    wait_for(&env, &child, |r| {
        matches!(&r.event, Event::TextDelta { .. })
    })
    .await;
    let peers=client.call("agent.list",json!({"session_id":parent,"repo":env.cwd,"parent":parent,"status":"busy","cwd":env.cwd,"name":"ses_"})).await;
    assert_eq!(peers["result"]["agents"][0]["id"], child, "{peers}");
    let wait = client
        .call(
            "agent.wait",
            json!({"session_id":parent,"to":child,"operation_id":"watch"}),
        )
        .await;
    let wait_id = wait["result"]["id"].as_str().unwrap().to_owned();
    assert_eq!(wait["result"]["immediate"], false);
    for op in ["watch_again", "third_watch"] {
        assert_eq!(
            client
                .call(
                    "agent.wait",
                    json!({"session_id":parent,"to":child,"operation_id":op})
                )
                .await["result"],
            wait["result"]
        );
    }
    assert!(wait["result"]["guidance"]
        .as_str()
        .unwrap()
        .contains("Paper will wake you"));
    drop(client);
    resume.send(()).unwrap();
    wait_for(&env,&parent,|r|matches!(&r.event,Event::GoalChanged(g) if g.status==paper_core::work::GoalStatus::Completed)).await;
    let requests = requests.await.unwrap();
    for request in &requests {
        let instructions = request["messages"][0]["content"].as_str().unwrap();
        assert!(instructions.contains("When you complete a task"));
        assert!(instructions.contains("as you finish each meaningful milestone"));
        assert!(instructions.contains("what, if anything, the user needs to do or decide"));
    }
    let names: Vec<_> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["fs_read", "fs_write"]);
    assert_eq!(requests[0]["messages"][0], requests[1]["messages"][0]);
    assert!(requests[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("50 rounds"));
    assert_eq!(
        result(&requests[1], "forbidden")["error"]["code"],
        "permission_denied"
    );
    assert_eq!(
        fs::read_to_string(env.cwd.join("note.txt")).unwrap(),
        "changed"
    );
    assert!(!env.cwd.join("forbidden").exists());
    assert!(records(&env, &child)
        .iter()
        .any(|r| matches!(&r.event,Event::ClaimWarning{owner,..} if json!(owner)==parent)));
    kill(daemon).await;
    // Recreate a lost SQLite acknowledgement after the journal acceptance.
    db(&env).execute("UPDATE pending_inputs SET state='queued',turn_id=NULL WHERE id GLOB 'input_msg_result_*'",[]).unwrap();
    for _ in 0..2 {
        let daemon = env.daemon(&url).await;
        let mut client = RpcClient::connect(&env.socket()).await;
        assert_eq!(
            client.call("agent.spawn", spawn.clone()).await["result"],
            reply["result"]
        );
        let history = records(&env, &parent);
        let cards: Vec<_> = history
            .iter()
            .filter_map(|r| match &r.event {
                Event::PeerReceived(m) => Some(m),
                _ => None,
            })
            .collect();
        assert_eq!(cards.len(), 1);
        assert!(cards[0].body.contains("Task finished.") && cards[0].body.contains(&wait_id));
        assert_eq!(
            history
                .iter()
                .filter(|r| matches!(&r.event, Event::InputAccepted { .. }))
                .count(),
            1
        );
        assert!(history.iter().any(
            |r| matches!(&r.event,Event::GoalRequestStarted{goal_id:id,..} if json!(id)==goal_id)
        ));
        stop(daemon).await;
    }
}

#[tokio::test]
async fn large_threaded_peer_message_waits_for_question_and_replays_once() {
    cli_binary();
    let env = Env::new();
    let (url, requests) = mock(vec![
        Response::Stream(multi(&[
            ("ask", "ask_user", ask(None)),
            ("read", "fs_read", json!({"path":"note.txt"})),
        ])),
        final_text("Received after question."),
        final_text("Received reply."),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let a = create(&env).await;
    let b = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    client
        .call("session.prompt", json!({"session_id":b,"text":"Ask first"}))
        .await;
    let question = wait_for(&env, &b, |r| matches!(r.event, Event::QuestionWaiting(_))).await;
    let Event::QuestionWaiting(q) = question.event else {
        unreachable!()
    };
    let attach = |id: &Value| {
        let mut cmd = env.command(cli_binary());
        cmd.args(["attach", id.as_str().unwrap()]);
        interactive::pty::Pty::spawn(cmd, 100, 26)
    };
    let mut left = attach(&a);
    let mut right = attach(&b);
    tokio::join!(left.probe(b""), right.probe(b""));
    right
        .until("question editor", |p| {
            p.screen.text("sheet", "Which check should be retried?")
        })
        .await;
    right.send(b"\x1b[B").await;
    let body = "\n".repeat(999_995) + "Z";
    let send =
        json!({"session_id":a,"operation_id":"original","to":b,"summary":"Note","body":body});
    let first = client.call("agent.send", send.clone()).await;
    assert_eq!(first["result"]["disposition"], "queued", "{first}");
    let msg = first["result"]["id"].clone();
    assert!(!records(&env, &b)
        .iter()
        .any(|r| matches!(r.event, Event::PeerReceived(_))));
    right.resize(78, 22);
    right
        .until("incoming send preserves question", |p| {
            p.screen.text("sheet", "Which check should be retried?")
        })
        .await;
    drop(left);
    drop(right);
    kill(daemon).await;
    let daemon = env.daemon(&url).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    assert_eq!(
        client.call("agent.send", send).await["result"],
        first["result"]
    );
    let answer = client
        .call(
            "session.answer",
            json!({"session_id":b,"question_id":q.id,"answers":["unit"]}),
        )
        .await;
    assert!(answer.get("error").is_none(), "{answer}");
    wait_for(&env, &b, |r| matches!(r.event, Event::TurnCompleted(_))).await;
    let reply=client.call("agent.send",json!({"session_id":b,"operation_id":"reply","to":a,"summary":"Reply","body":"Thanks","replyTo":msg})).await;
    assert_eq!(reply["result"]["disposition"], "queued", "{reply}");
    wait_for(&env, &a, |r| matches!(r.event, Event::TurnCompleted(_))).await;
    let requests = requests.await.unwrap();
    let history = requests[1]["messages"].as_array().unwrap();
    assert_eq!(history[history.len() - 3]["tool_call_id"], "ask");
    assert_eq!(history[history.len() - 2]["tool_call_id"], "read");
    assert!(history.last().unwrap()["content"]
        .as_str()
        .unwrap()
        .contains(msg.as_str().unwrap()));
    assert!(history.last().unwrap()["content"].as_str().unwrap().len() <= 8192);
    let journal = records(&env, &b);
    assert_eq!(
        journal
            .iter()
            .filter(|r| matches!(&r.event,Event::PeerReceived(m) if m.body==body))
            .count(),
        1
    );
    assert_eq!(
        journal
            .iter()
            .filter(|r| matches!(r.event, Event::PeerIncorporated { .. }))
            .count(),
        1
    );
    assert!(!journal
        .iter()
        .any(|r| matches!(r.event, Event::InputAccepted { .. })));
    let logs = output(
        env.command(cli_binary())
            .args(["logs", b.as_str().unwrap()])
            .spawn()
            .unwrap(),
    )
    .await;
    assert!(logs.status.success());
    let lines = String::from_utf8(logs.stdout).unwrap();
    assert_eq!(
        lines
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["type"] == "agent.received" && event["data"]["id"] == msg)
            .count(),
        1
    );
    let (_, replayed) = durable::read_paged(&mut client, &b, 0).await;
    assert_eq!(
        replayed
            .iter()
            .filter(|e| e["type"] == "agent.received" && e["data"]["body"] == body)
            .count(),
        1
    );
    stop(daemon).await;
}

#[tokio::test]
async fn crash_after_busy_display_admits_one_idle_turn_and_never_repeats_a_mutation() {
    let env = Env::new();
    let path = env.cwd.join("release");
    let tools = multi(&[
        (
            "first",
            "shell_run",
            json!({"command":"printf 1 >> count; touch started; while ! test -f release; do sleep 0.01; done"}),
        ),
        (
            "second",
            "shell_run",
            json!({"command":"printf 2 >> count; exec sleep 2"}),
        ),
    ]);
    let (url, requests) = mock(vec![
        Response::Stream(tools),
        final_text("Processed after crash."),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let a = create(&env).await;
    let b = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    client
        .call(
            "session.prompt",
            json!({"session_id":b,"text":"Run two mutations"}),
        )
        .await;
    timeout(DEADLINE, async {
        while !env.cwd.join("started").exists() {
            sleep(Duration::from_millis(10)).await
        }
    })
    .await
    .unwrap();
    let send = json!({"session_id":a,"to":b,"operation_id":"lost","summary":"Boundary","body":"Process once"});
    // Drop the actual response, then recover its receipt.
    let mut lost = RpcClient::connect(&env.socket()).await;
    lost.send(json!({"jsonrpc":"2.0","id":108,"method":"agent.send","params":send}))
        .await;
    drop(lost);
    let msg = client.call("agent.send", send.clone()).await["result"]["id"].clone();
    fs::write(path, "").unwrap();
    wait_for(
        &env,
        &b,
        |r| matches!(&r.event,Event::PeerReceived(m) if json!(m.id)==msg),
    )
    .await;
    timeout(DEADLINE, async {
        while fs::read_to_string(env.cwd.join("count")).unwrap_or_default() != "12" {
            sleep(Duration::from_millis(10)).await
        }
    })
    .await
    .unwrap();
    kill(daemon).await;
    let daemon = env.daemon(&url).await;
    wait_for(&env, &b, |r| matches!(r.event, Event::TurnCompleted(_))).await;
    let history = records(&env, &b);
    assert_eq!(
        history
            .iter()
            .filter(|r| matches!(r.event, Event::PeerReceived(_)))
            .count(),
        1
    );
    assert_eq!(
        history
            .iter()
            .filter(|r| matches!(r.event, Event::InputAccepted { .. }))
            .count(),
        1
    );
    assert_eq!(fs::read_to_string(env.cwd.join("count")).unwrap(), "12");
    let requests = requests.await.unwrap();
    assert!(
        requests[1]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("Process once")
    );
    stop(daemon).await;
}

#[tokio::test]
async fn reservation_and_published_journal_recover_one_child_and_task() {
    use paper_core::{
        ids::SessionId,
        peer::{ChildPolicy, Spawn},
    };
    for journal_exists in [false, true] {
        let env = Env::new();
        let (url, requests) = mock(vec![
            Response::Stream(multi(&[(
                "marker",
                "shell_run",
                json!({"command":"printf X >> marker"}),
            )])),
            final_text("Complete."),
            final_text("Acknowledged."),
        ])
        .await;
        let daemon = env.daemon(&url).await;
        let parent = create(&env).await;
        stop(daemon).await;
        let parent = SessionId(parent.as_str().unwrap().into());
        let spawn = Spawn {
            parent_turn: None,
            preset: None,
            child: SessionId::fresh(),
            cwd: env.cwd.display().to_string(),
            model: "deepseek-flash".into(),
            route: Default::default(),
            prompt: "Create marker".into(),
            policy: ChildPolicy {
                parent: Some(parent.clone()),
                tools: vec!["shell.run".into()],
                siblings: false,
                token_budget: None,
            },
            goal: None,
            at: chrono::Utc::now(),
        };
        let mut catalog = paper_session::Catalog::open(&env.paper_state()).unwrap();
        catalog.reserve_spawn(&parent, "rpc_crash", &spawn).unwrap();
        if journal_exists {
            let mut journal = Journal::create(&env.paper_state(), spawn.child.clone()).unwrap();
            journal
                .append(
                    None,
                    Event::SessionCreated {
                        cwd: spawn.cwd.clone(),
                        model: spawn.model.clone(),
                        route: None,
                    },
                )
                .unwrap();
            journal
                .append(None, Event::ChildPolicy(spawn.policy.clone()))
                .unwrap();
            journal.sync().unwrap();
        }
        drop(catalog);
        for _ in 0..2 {
            let daemon = env.daemon(&url).await;
            wait_for(&env, &json!(parent), |r| {
                matches!(r.event, Event::TurnCompleted(_))
            })
            .await;
            let mut client = RpcClient::connect(&env.socket()).await;
            let result=client.call("agent.spawn",json!({"session_id":parent,"operation_id":"crash","prompt":"Create marker","tools":["shell.run"]})).await;
            assert_eq!(result["result"]["session_id"], json!(spawn.child));
            assert_eq!(
                records(&env, &json!(spawn.child))
                    .iter()
                    .filter(|r| matches!(r.event, Event::InputAccepted { .. }))
                    .count(),
                1
            );
            assert_eq!(fs::read_to_string(env.cwd.join("marker")).unwrap(), "X");
            stop(daemon).await;
        }
        assert_eq!(requests.await.unwrap().len(), 3);
    }
}

#[tokio::test]
async fn interactive_independent_roots_keep_drafts_during_delivery_resize_and_picker_cancel() {
    cli_binary();
    let env = Env::new();
    let (release, gate) = tokio::sync::oneshot::channel();
    let (url, requests) = mock(vec![
        Response::Delayed(
            choice(json!({"content":"Already writing."}), None),
            done("stop"),
            gate,
        ),
        final_text("Read peer message."),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let a = create(&env).await;
    let b = create(&env).await;
    let attach = |id: &Value| {
        let mut cmd = env.command(cli_binary());
        cmd.args(["attach", id.as_str().unwrap()]);
        interactive::pty::Pty::spawn(cmd, 110, 30)
    };
    let mut sender = attach(&a);
    let mut receiver = attach(&b);
    tokio::join!(sender.probe(b""), receiver.probe(b""));
    let mut client = RpcClient::connect(&env.socket()).await;
    client
        .call(
            "session.prompt",
            json!({"session_id":b,"text":"Long final response"}),
        )
        .await;
    wait_for(&env, &b, |r| matches!(&r.event, Event::TextDelta { .. })).await;
    receiver.send(b"unsent draft").await;
    sender.send(b"/agents\r").await;
    let recipient = b.as_str().unwrap();
    let label = format!("repo · {}", &recipient["ses_".len()..][..8]);
    sender
        .until("unnamed peer has a compact label", |t| {
            t.screen.text("chrome", &label) && !t.screen.text("chrome", recipient)
        })
        .await;
    sender.send(b"\x1b").await;
    sender
        .until("preserved picker draft", |t| {
            t.screen.text("chrome", "/agents") && !t.screen.text("chrome", "Agents")
        })
        .await;
    sender.send(b"\r").await;
    sender
        .until("reopened picker", |t| t.screen.text("chrome", "Agents"))
        .await;
    sender.send(b"\r").await;
    sender
        .until("visible recipient", |t| {
            t.screen.text("chrome", b.as_str().unwrap())
        })
        .await;
    sender.send(b"Peer delivery\r").await;
    sender
        .until("queued message", |t| {
            t.screen.text("chrome", "Message queued")
        })
        .await;
    receiver.resize(92, 23);
    release.send(()).unwrap();
    receiver
        .until("message and live draft", |t| {
            t.screen.text("sheet", "Peer delivery") && t.screen.text("chrome", "unsent draft")
        })
        .await;
    interactive::replay_veter("peers", &receiver.raw);
    let history = records(&env, &b);
    assert_eq!(
        history
            .iter()
            .filter(|r| matches!(r.event, Event::PeerReceived(_)))
            .count(),
        1
    );
    assert_eq!(requests.await.unwrap().len(), 2);
    drop(sender);
    drop(receiver);
    stop(daemon).await;
}

#[tokio::test]
async fn discovery_and_claims_resolve_worktrees_ancestors_expiry_and_archive() {
    use chrono::{Duration as WallDuration, Utc};
    use std::os::unix::fs::symlink;
    let env = Env::new();
    let repo = env.cwd.clone();
    let nested = repo.join("src");
    let other = env._root.path().join("other/repo");
    fs::create_dir(repo.join(".git")).unwrap();
    fs::create_dir_all(other.join(".git")).unwrap();
    fs::create_dir(&nested).unwrap();
    symlink(&nested, repo.join("alias")).unwrap();
    let clock = Arc::new(std::sync::Mutex::new(Utc::now()));
    let now = clock.clone();
    let server = Server::bind(
        &env.socket(),
        env.paper_state(),
        "scripted".into(),
        Arc::new(Scripted),
        1,
        vec![],
    )
    .unwrap()
    .with_clock(move || *now.lock().unwrap());
    let shutdown = CancellationToken::new();
    let serve = tokio::spawn(server.serve(shutdown.clone()));
    env.handshake().await;
    let mut c = RpcClient::connect(&env.socket()).await;
    let mut ids = Vec::new();
    for cwd in [&repo, &nested, &other] {
        ids.push(
            c.call("session.create", json!({"cwd":cwd,"name":"duplicate"}))
                .await["result"]["session_id"]
                .clone(),
        );
    }
    let (a, b) = (&ids[0], &ids[1]);
    let page = c
        .call("agent.list", json!({"session_id":a,"repo":repo,"limit":1}))
        .await["result"]
        .clone();
    let next = c
        .call(
            "agent.list",
            json!({"session_id":a,"repo":repo,"after":page["next"],"limit":1}),
        )
        .await["result"]
        .clone();
    assert!(next["next"].is_null());
    assert_ne!(next["agents"][0]["id"], page["agents"][0]["id"]);
    let ambiguous=c.call("agent.send",json!({"session_id":a,"to":"duplicate","summary":"ambiguous","body":"text","operation_id":"x"})).await;
    assert!(ambiguous["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Ambiguous"));
    let claim = c
        .call(
            "agent.claim",
            json!({"session_id":a,"path":"alias","kind":"directory"}),
        )
        .await["result"]["id"]
        .clone();
    let own = c
        .call(
            "agent.claim",
            json!({"session_id":b,"path":"new/../module.rs"}),
        )
        .await;
    assert_eq!(own["result"]["overlaps"][0]["owner"], *a);
    assert_eq!(own["result"]["overlaps"][0]["path"], json!(nested));
    let independent = c
        .call(
            "agent.claim",
            json!({"session_id":b,"path":"../src-old/module.rs"}),
        )
        .await;
    assert_eq!(independent["result"]["overlaps"], json!([]));
    assert_eq!(
        c.call("agent.release", json!({"session_id":b,"id":claim}))
            .await["result"]["released"],
        false
    );
    *clock.lock().unwrap() += WallDuration::minutes(16);
    let peers = c.call("agent.list", json!({"session_id":b})).await;
    assert!(peers["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .all(|p| p["claims"] == json!([])));
    let mut another = RpcClient::connect(&env.socket()).await;
    let (_, close) = tokio::join!(
        c.call("agent.claim", json!({"session_id":a,"path":"close-race"})),
        another.call("session.close", json!({"session_id":a}))
    );
    assert_eq!(close["result"]["archived"], true);
    assert_eq!(
        db(&env)
            .query_row(
                "SELECT count(*) FROM claims WHERE owner=?",
                [a.as_str().unwrap()],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(
        c.call(
            "agent.send",
            json!({"session_id":b,"to":a,"summary":"Closed","body":"Test","operation_id":"archive"})
        )
        .await["result"]["disposition"],
        "archived"
    );
    shutdown.cancel();
    serve.await.unwrap().unwrap();
}

#[tokio::test]
async fn siblings_and_early_fork_preserve_grants_and_late_results_stay_readable() {
    let env = Env::new();
    let (url, requests) = mock(vec![
        Response::Stream(multi(&[("ask", "ask_user", ask(None))])),
        Response::Stream(multi(&[("ask", "ask_user", ask(None))])),
        final_text("Late answer."),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let parent = create(&env).await;
    let mut c = RpcClient::connect(&env.socket()).await;
    c.call(
        "session.goal",
        json!({"session_id":parent,"action":"set","text":"Old goal","token_budget":10000}),
    )
    .await;
    let mut children = Vec::new();
    for op in ["one", "two"] {
        let child = c
            .call(
                "agent.spawn",
                json!({"session_id":parent,"tools":["ask_user"],"prompt":"Ask","operation_id":op}),
            )
            .await["result"]["session_id"]
            .clone();
        let q = wait_for(&env, &child, |r| {
            matches!(r.event, Event::QuestionWaiting(_))
        })
        .await;
        let Event::QuestionWaiting(q) = q.event else {
            unreachable!()
        };
        children.push((child, q.id));
    }
    let (child, q) = &children[0];
    let denied=c.call("agent.send",json!({"session_id":child,"to":children[1].0,"summary":"Sibling","body":"Hello","operation_id":"sibling"})).await;
    assert!(denied["error"].is_object(), "{denied}");
    let fork = c
        .call("session.fork", json!({"source_id":child,"through_seq":1}))
        .await["result"]
        .clone();
    assert_eq!(fork["metadata"]["policy"]["tools"], json!(["ask_user"]));
    assert!(fork["metadata"]["policy"]["parent"].is_null());
    c.call(
        "session.goal",
        json!({"session_id":parent,"action":"complete"}),
    )
    .await;
    c.call(
        "session.answer",
        json!({"session_id":child,"question_id":q,"answers":["unit"]}),
    )
    .await;
    wait_for(
        &env,
        &parent,
        |r| matches!(&r.event,Event::PeerReceived(m) if m.origin=="result"),
    )
    .await;
    assert!(!records(&env, &parent).iter().any(|r| matches!(
        r.event,
        Event::InputAccepted { .. } | Event::TurnStarted { .. }
    )));
    assert_eq!(requests.await.unwrap().len(), 3);
    stop(daemon).await;
}

#[tokio::test]
async fn corrupt_inbox_does_not_block_reciprocal_sends_or_healthy_schedule() {
    let env = Env::new();
    let (url, requests) = mock(vec![
        final_text("One."),
        final_text("Two."),
        final_text("Scheduled."),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let a = create(&env).await;
    let b = create(&env).await;
    let damaged = create(&env).await;
    db(&env).execute("INSERT INTO pending_inputs(id,session_id,intended_at,payload) VALUES('input_bad',?,0,'{')",[damaged.as_str().unwrap()]).unwrap();
    let mut first = RpcClient::connect(&env.socket()).await;
    let mut second = RpcClient::connect(&env.socket()).await;
    let (one, two) = tokio::join!(
        first.call(
            "agent.send",
            json!({"session_id":a,"to":b,"operation_id":"ab","summary":"A","body":"From A"})
        ),
        second.call(
            "agent.send",
            json!({"session_id":b,"to":a,"operation_id":"ba","summary":"B","body":"From B"})
        )
    );
    for response in [one, two] {
        assert_eq!(response["result"]["disposition"], "queued", "{response}");
    }
    let at = chrono::Utc::now() + chrono::Duration::milliseconds(250);
    first
        .call(
            "schedule.create",
            json!({"session_id":damaged,"kind":"once","at":at,"prompt":"Healthy reminder"}),
        )
        .await;
    wait_for(&env, &damaged, |r| {
        matches!(r.event, Event::TurnCompleted(_))
    })
    .await;
    assert_eq!(
        db(&env)
            .query_row(
                "SELECT state FROM pending_inputs WHERE id='input_bad'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "settled"
    );
    assert_eq!(requests.await.unwrap().len(), 3);
    stop(daemon).await;
}

#[tokio::test]
async fn queued_child_completion_survives_two_restarts_behind_a_question() {
    let env = Env::new();
    let prior = std::env::var_os("PAPER_TEST_PRIOR_DAEMON").map(PathBuf::from);
    assert!(
        installed_bin_dir().is_none() || prior.is_some(),
        "Installed upgrade fixture requires PAPER_TEST_PRIOR_DAEMON"
    );
    let legacy = journal_path(&env, &json!("ses_a"));
    let legacy_journal = include_bytes!("../../../paper-session/tests/fixtures/m0.jsonl");
    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    fs::write(&legacy, legacy_journal).unwrap();
    let (finish, gate) = tokio::sync::oneshot::channel();
    let (url, requests) = mock(vec![
        Response::Stream(multi(&[("ask", "ask_user", ask(None))])),
        Response::Delayed(
            choice(json!({"content":"Child result"}), None),
            done("stop"),
            gate,
        ),
        final_text("Received once."),
    ])
    .await;
    let daemon = env
        .daemon_from(&url, prior.as_deref().unwrap_or(daemon_binary()))
        .await;
    let mut c = RpcClient::connect(&env.socket()).await;
    let parent = c
        .call(
            "session.create",
            json!({
                "cwd":env.cwd,"name":"pinned-parent","provider":"deepseek",
                "model":"deepseek/deepseek-flash","auth":"api_key"
            }),
        )
        .await["result"]["session_id"]
        .clone();
    assert!(parent.is_string());
    let fork = c
        .call("session.fork", json!({"source_id":parent,"through_seq":1}))
        .await;
    let fork = fork["result"]["session_id"].clone();
    assert!(fork.is_string());
    assert!(c
        .call("session.attach", json!({"session_id":parent}))
        .await
        .get("result")
        .is_some());
    assert_eq!(
        c.call(
            "session.preference",
            json!({
                "session_id":parent,"block_id":"1","collapsed":true
            })
        )
        .await["result"]["saved"],
        true
    );
    let schedule = c
        .call(
            "schedule.create",
            json!({
                "session_id":parent,"kind":"once","at":chrono::Utc::now()+chrono::Duration::days(1),
                "prompt":"Scheduled before upgrade"
            }),
        )
        .await;
    assert!(schedule["result"]["id"].is_string(), "{schedule}");
    c.call(
        "session.prompt",
        json!({"session_id":parent,"text":"Pause for my answer."}),
    )
    .await;
    let waiting = wait_for(&env, &parent, |r| {
        matches!(r.event, Event::QuestionWaiting(_))
    })
    .await;
    let Event::QuestionWaiting(q) = waiting.event else {
        unreachable!()
    };
    let spawn = c
        .call(
            "agent.spawn",
            json!({"session_id":parent,"prompt":"Report","tools":[],"operation_id":"task"}),
        )
        .await;
    let child = &spawn["result"]["session_id"];
    let wait = c
        .call(
            "agent.wait",
            json!({"session_id":parent,"to":child,"operation_id":"watch"}),
        )
        .await;
    assert_eq!(wait["result"]["immediate"], false);
    drop(c);
    finish.send(()).unwrap();
    timeout(DEADLINE,async{loop{
        let pending:bool=db(&env).query_row("SELECT EXISTS(SELECT 1 FROM pending_inputs WHERE id GLOB 'input_msg_result_*' AND state='queued')",[],|r|r.get(0)).unwrap();
        if pending{break}sleep(Duration::from_millis(10)).await;
    }}).await.unwrap();
    let prefix = fs::read(journal_path(&env, &parent)).unwrap();
    if prior.is_some() {
        stop(daemon).await;
    } else {
        kill(daemon).await;
    }
    let daemon = env.daemon(&url).await;
    assert!(!records(&env, &parent)
        .iter()
        .any(|r| matches!(r.event, Event::PeerReceived(_))));
    stop(daemon).await;
    let daemon = env.daemon(&url).await;
    let mut c = RpcClient::connect(&env.socket()).await;
    assert_eq!(fs::read(&legacy).unwrap(), legacy_journal);
    assert_eq!(
        db(&env)
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        9
    );
    let attached = c
        .call("session.attach", json!({"session_id":parent,"format":1}))
        .await;
    assert_eq!(attached["result"]["preferences"]["1"], true);
    let listing = c.call("schedule.list", json!({"session_id":parent})).await;
    assert!(
        listing.to_string().contains("Scheduled before upgrade"),
        "{listing}"
    );
    let info = c
        .call("session.resolve", json!({"session_id":parent}))
        .await;
    assert_eq!(info["result"]["route"]["auth"], "api_key");
    assert_eq!(
        c.call("session.resolve", json!({"session_id":fork})).await["result"]["id"],
        fork
    );
    c.call(
        "session.answer",
        json!({"session_id":parent,"question_id":q.id,"answers":["unit"]}),
    )
    .await;
    wait_for(&env, &parent, |r| {
        matches!(r.event, Event::TurnCompleted(_))
    })
    .await;
    let history = records(&env, &parent);
    assert!(fs::read(journal_path(&env, &parent))
        .unwrap()
        .starts_with(&prefix));
    assert_eq!(
        fs::read_to_string(env.cwd.join("note.txt")).unwrap(),
        "draft\n"
    );
    let completions: Vec<_> = history
        .iter()
        .filter_map(|r| match &r.event {
            Event::PeerReceived(m) => m.completion.as_ref(),
            _ => None,
        })
        .collect();
    assert_eq!(completions.len(), 1);
    assert_eq!(json!(completions[0].waits), json!([wait["result"]["id"]]));
    assert_eq!(
        history
            .iter()
            .filter(|r| matches!(r.event, Event::TurnStarted {}))
            .count(),
        1
    );
    assert_eq!(requests.await.unwrap().len(), 3);
    stop(daemon).await;
}

#[tokio::test]
async fn model_send_and_threaded_reply_join_the_next_provider_round() {
    let env = Env::new();
    let first = env.daemon("http://127.0.0.1:9/v1/").await;
    let sender = create(&env).await;
    let peer = create(&env).await;
    stop(first).await;
    let (url, requests) = mock(vec![
        Response::Stream(multi(&[("ask", "ask_user", ask(None))])),
        Response::Stream(multi(&[
            (
                "send",
                "agent_send",
                json!({"to":peer,"summary":"Review","body":"Check the note."}),
            ),
            (
                "barrier",
                "shell_run",
                json!({"command":"touch reviewing; while ! test -f release; do sleep 0.01; done"}),
            ),
            ("read", "fs_read", json!({"path":"note.txt"})),
        ])),
        final_text("Threaded reply received."),
    ])
    .await;
    let daemon = env.daemon(&url).await;
    let mut c = RpcClient::connect(&env.socket()).await;
    c.call(
        "session.prompt",
        json!({"session_id":peer,"text":"Ask first."}),
    )
    .await;
    wait_for(&env, &peer, |r| {
        matches!(r.event, Event::QuestionWaiting(_))
    })
    .await;
    c.call(
        "session.prompt",
        json!({"session_id":sender,"text":"Consult the peer."}),
    )
    .await;
    timeout(DEADLINE, async {
        while !env.cwd.join("reviewing").exists() {
            sleep(Duration::from_millis(10)).await
        }
    })
    .await
    .unwrap();
    let original = db(&env)
        .query_row(
            "SELECT id FROM messages WHERE sender=?",
            [sender.as_str().unwrap()],
            |r| r.get::<_, String>(0),
        )
        .unwrap();
    let reply=c.call("agent.send",json!({"session_id":peer,"to":sender,"summary":"Reviewed","body":"Proceed.","replyTo":original,"operation_id":"review"})).await;
    assert_eq!(reply["result"]["disposition"], "queued");
    fs::write(env.cwd.join("release"), "").unwrap();
    wait_for(&env, &sender, |r| {
        matches!(r.event, Event::TurnCompleted(_))
    })
    .await;
    let requests = requests.await.unwrap();
    let messages = requests[2]["messages"].as_array().unwrap();
    let tail = &messages[messages.len() - 4..];
    assert_eq!(tail[0]["tool_call_id"], "send");
    assert_eq!(tail[1]["tool_call_id"], "barrier");
    assert_eq!(tail[2]["tool_call_id"], "read");
    assert!(tail[3]["content"].as_str().unwrap().contains(&original));
    let rows = records(&env, &sender);
    assert_eq!(
        rows.iter()
            .filter(|r| matches!(r.event, Event::PeerReceived(_)))
            .count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|r| matches!(r.event, Event::PeerIncorporated { .. }))
            .count(),
        1
    );
    stop(daemon).await;
}

#[tokio::test]
async fn discovery_pages_do_not_activate_peer_writers() {
    let env = Env::new();
    let daemon = env.daemon("http://127.0.0.1:9/v1/").await;
    let mut c = RpcClient::connect(&env.socket()).await;
    let mut session = Value::Null;
    for _ in 0..105 {
        session =
            c.call("session.create", json!({"cwd":env.cwd})).await["result"]["session_id"].clone();
    }
    let first = c
        .call("agent.list", json!({"session_id":session,"limit":100}))
        .await;
    let second = c
        .call(
            "agent.list",
            json!({"session_id":session,"limit":100,"after":first["result"]["next"]}),
        )
        .await;
    assert_eq!(first["result"]["agents"].as_array().unwrap().len(), 100);
    assert_eq!(second["result"]["agents"].as_array().unwrap().len(), 5);
    let writers = fs::read_dir(format!("/proc/{}/fd", daemon.id().unwrap()))
        .unwrap()
        .flatten()
        .filter_map(|fd| fs::read_link(fd.path()).ok())
        .filter(|p| p.ends_with("events.jsonl"))
        .count();
    assert_eq!(writers, 0);
    stop(daemon).await;
}

#[tokio::test]
async fn child_acceptance_and_terminal_journal_reconcile_before_sqlite_ack() {
    use paper_core::{
        event::Terminal,
        ids::{SessionId, TurnId},
        peer::{ChildPolicy, Spawn},
        schedule::InputSource,
    };
    for finished in [false, true] {
        let env = Env::new();
        let (url, requests) = mock(vec![final_text("Got the result.")]).await;
        let daemon = env.daemon(&url).await;
        let parent = create(&env).await;
        stop(daemon).await;
        let caller = SessionId(parent.as_str().unwrap().into());
        let spawn = Spawn {
            parent_turn: None,
            preset: None,
            child: SessionId::fresh(),
            cwd: env.cwd.display().to_string(),
            model: "deepseek-flash".into(),
            route: Default::default(),
            prompt: "Run only once".into(),
            policy: ChildPolicy {
                parent: Some(caller.clone()),
                tools: Vec::new(),
                siblings: false,
                token_budget: None,
            },
            goal: None,
            at: chrono::Utc::now(),
        };
        let mut catalog = paper_session::Catalog::open(&env.paper_state()).unwrap();
        catalog
            .reserve_spawn(&caller, "rpc_recover", &spawn)
            .unwrap();
        let mut journal = Journal::create(&env.paper_state(), spawn.child.clone()).unwrap();
        journal
            .append(
                None,
                Event::SessionCreated {
                    cwd: spawn.cwd.clone(),
                    model: spawn.model.clone(),
                    route: None,
                },
            )
            .unwrap();
        journal
            .append(None, Event::ChildPolicy(spawn.policy.clone()))
            .unwrap();
        let task = Some(TurnId(format!("turn_task_{}", spawn.child.0)));
        journal
            .append(
                task.clone(),
                Event::InputAccepted {
                    submission_id: format!("input_task_{}", spawn.child.0),
                    text: spawn.prompt.clone(),
                    source: InputSource::Session {
                        origin: caller,
                        intended_at: spawn.at,
                    },
                },
            )
            .unwrap();
        journal.append(task.clone(), Event::TurnStarted {}).unwrap();
        if finished {
            journal
                .append(
                    task.clone(),
                    Event::TextDelta {
                        text: "Completed offline".into(),
                    },
                )
                .unwrap();
            journal
                .append(
                    task,
                    Event::TurnCompleted(Terminal {
                        failure: None,
                        outcome: Outcome::Success,
                        interrupted: false,
                        message: None,
                    }),
                )
                .unwrap();
        }
        journal.sync().unwrap();
        drop(journal);
        drop(catalog);
        for _ in 0..2 {
            let daemon = env.daemon(&url).await;
            wait_for(&env, &parent, |r| {
                matches!(r.event, Event::TurnCompleted(_))
            })
            .await;
            let history = records(&env, &parent);
            let cards = history
                .iter()
                .filter_map(|r| match &r.event {
                    Event::PeerReceived(m) => Some(m),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(cards.len(), 1);
            assert_eq!(
                cards[0].completion.as_ref().unwrap().outcome,
                Some(if finished {
                    Outcome::Success
                } else {
                    Outcome::Interrupted
                })
            );
            assert_eq!(
                records(&env, &json!(spawn.child))
                    .iter()
                    .filter(|r| matches!(r.event, Event::TurnStarted {}))
                    .count(),
                1
            );
            stop(daemon).await;
        }
        assert_eq!(requests.await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn child_budget_excludes_cached_input_and_reserves_one_report() {
    // A cached review request used 8,247 total tokens but spent only 439.
    let read = |id, prompt: u64, cached, output| {
        let usage = json!({"prompt_tokens":prompt,"prompt_cache_hit_tokens":cached,
            "completion_tokens":output,"total_tokens":prompt + output});
        Response::Stream(
            multi(&[(id, "fs_read", json!({"path":"note.txt"}))]).replace(
                &done("tool_calls"),
                &(frame(json!({
                    "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
                    "usage":usage
                })) + "data: [DONE]\r\n\r\n"),
            ),
        )
    };
    // Cross 90% in one case and go over the full budget in the other.
    for prompt in [9_u64, 100] {
        let (url, requests) = mock(vec![
            read("read", 8037, 7808, 210_u64),
            read("again", prompt, 0, 3),
            final_text("Review complete."),
        ])
        .await;
        let env = Env::new();
        fs::write(env.cwd.join("note.txt"), "test").unwrap();
        let daemon = env.daemon(&url).await;
        let parent = create(&env).await;
        let mut client = RpcClient::connect(&env.socket()).await;
        let child = client
            .call(
                "agent.spawn",
                json!({
                    "session_id":parent,"operation_id":"budget","prompt":"Budget child",
                    "tools":["fs.read"],"token_budget":500
                }),
            )
            .await;
        let id = &child["result"]["session_id"];
        assert!(id.is_string(), "{child}");
        let record = wait_for(&env, id, |record| {
            matches!(record.event, Event::TurnFailed(_) | Event::TurnCompleted(_))
        })
        .await;
        assert!(
            matches!(record.event, Event::TurnCompleted(_)),
            "{record:?}"
        );
        let requests = requests.await.unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(requests[2]["tools"], json!([]));
        let messages = requests[2]["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1]["role"], "user");
        let transcript = messages[1]["content"].as_str().unwrap();
        assert!(
            transcript.contains("note.txt") && transcript.contains("test"),
            "{transcript}"
        );
        assert!(!transcript.contains("Check the repository."));
        assert!(requests[2]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Final round"));
        let info = client.call("session.info", json!({"session_id":id})).await;
        assert_eq!(
            info["result"]["usage"]["total_tokens"],
            8247 + prompt + 3 + 12
        );
        stop(daemon).await;
    }
}

#[tokio::test]
async fn model_spawns_use_configured_budget_and_obey_turn_limit() {
    let spawn = Response::Stream(multi(&[
        (
            "first",
            "agent_spawn",
            json!({"prompt":"Review","token_budget":4200}),
        ),
        ("second", "agent_spawn", json!({"prompt":"Review again"})),
    ]));
    let (url, requests) = mock(vec![spawn, final_text("Done"), final_text("Done")]).await;
    let env = Env::new();
    fs::create_dir_all(env.config.join("paper")).unwrap();
    fs::write(env.config.join("paper/config.toml"), format!(
        "[providers.deepseek]\nbase_url={url:?}\napi_key_env='M0_FIXTURE_KEY'\n[agents]\nmax_children_per_turn=1\ndefault_child_token_budget=50000\n"
    )).unwrap();
    let daemon = env.command(daemon_binary()).spawn().unwrap();
    env.handshake().await;
    let parent = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let reply = client
        .call(
            "session.prompt",
            json!({"session_id":parent,"text":"Review"}),
        )
        .await;
    let turn = &reply["result"]["turn_id"];
    wait_for(&env, &parent, |r| {
        json!(r.turn_id) == *turn && matches!(r.event, Event::TurnCompleted(_))
    })
    .await;
    let results: Vec<_> = records(&env, &parent)
        .into_iter()
        .filter(|r| json!(r.turn_id) == *turn)
        .filter_map(|r| match r.event {
            Event::ToolCompleted { result, .. } => Some(json!(result)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    let child = &results[0]["data"]["session_id"];
    assert!(child.is_string(), "{results:?}");
    assert!(results[1]["error"]["message"]
        .as_str()
        .unwrap()
        .contains("this turn"));
    let info = client
        .call("session.info", json!({"session_id":child}))
        .await;
    assert_eq!(info["result"]["spawn_budget"], 50000);
    wait_for(&env, child, |r| matches!(r.event, Event::TurnCompleted(_))).await;
    let requests = requests.await.unwrap();
    let tool = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["function"]["name"] == "agent_spawn")
        .unwrap();
    assert!(tool["function"]["parameters"]["properties"]
        .get("token_budget")
        .is_none());
    stop(daemon).await;
}

#[tokio::test]
async fn child_rejects_literal_invocations_and_returns_follow_up_to_parent() {
    let (url, requests) = mock(vec![
        final_text("\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"shell_run\">"),
        final_text("Request a report."),
        final_text("Verified the duplicate check in parking.rs."),
        final_text("Received follow-up."),
    ])
    .await;
    let env = Env::new();
    let daemon = env.daemon(&url).await;
    let parent = create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let spawn = client
        .call(
            "agent.spawn",
            json!({
                "session_id":parent, "prompt":"Review parking", "operation_id":"review"
            }),
        )
        .await;
    let child = &spawn["result"]["session_id"];
    wait_for(&env, &parent, |r| {
        matches!(r.event, Event::TurnCompleted(_))
    })
    .await;
    let initial = records(&env, &parent)
        .into_iter()
        .find_map(|r| match r.event {
            Event::PeerReceived(msg) => Some(msg),
            _ => None,
        })
        .unwrap();
    assert!(initial.body.contains("unexecuted tool markup"));
    assert!(!initial.body.contains("shell_run"));
    assert_eq!(
        initial.completion.unwrap().outcome,
        Some(Outcome::ProviderFailure)
    );
    let sent = client
        .call(
            "agent.send",
            json!({
                "session_id":parent,"to":child,"summary":"Finish review",
                "body":"Report only what you verified.","operation_id":"followup"
            }),
        )
        .await;
    let message = &sent["result"]["id"];
    assert!(message.is_string(), "{sent}");
    wait_for(&env, &parent, |r| {
        matches!(&r.event, Event::PeerReceived(m)
        if json!(m.reply_to) == *message && m.body.contains("Verified the duplicate check"))
    })
    .await;
    let requests = requests.await.unwrap();
    assert!(requests[3]["messages"]
        .to_string()
        .contains("Verified the duplicate check"));
    stop(daemon).await;
}
