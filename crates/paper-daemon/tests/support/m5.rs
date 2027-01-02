use super::*;

const OPAQUE: &str = "fixture-opaque-reasoning";

fn completed(items: Vec<Value>) -> String {
    frame(json!({"type":"response.completed","response":{
        "status":"completed", "output": items,
        "usage":{"input_tokens":12,"output_tokens":3,"total_tokens":15,
            "input_tokens_details":{"cached_tokens": 2}}
    }}))
}

fn answer(text: &str) -> String {
    frame(json!({"type":"response.output_text.delta","delta":text}))
        + &completed(vec![
            json!({"type":"message","id":"msg_final","role":"assistant",
            "status":"completed","content":[{"type":"output_text","text":text,"annotations":[]}]}),
        ])
}

fn function(id: &str, name: &str, arguments: Value) -> Value {
    json!({
        "type":"function_call", "id":format!("fc_{id}"), "call_id":format!("call_{id}"),
        "name":name,"arguments":arguments.to_string(),"status":"completed",
    })
}

async fn daemon(env: &Env, deepseek: &str, openai: &str, default: &str) -> Child {
    fs::create_dir_all(env.config.join("paper")).unwrap();
    fs::write(env.config.join("paper/config.toml"), format!(
        "[defaults]\nprovider = {default:?}\nmodel = {default:?}\n\n[providers.deepseek]\nbase_url = {deepseek:?}\napi_key_env = 'M0_FIXTURE_KEY'\n\n[providers.openai]\nbase_url = {openai:?}\napi_key_env = 'M5_FIXTURE_KEY'\n",
    )).unwrap();
    let daemon = env
        .command(daemon_binary())
        .env("M5_FIXTURE_KEY", TEST_KEY)
        .spawn()
        .unwrap();
    env.handshake().await;
    daemon
}

async fn prompt(client: &mut RpcClient, id: &Value, text: &str) -> Value {
    let result = client
        .call("session.prompt", json!({"session_id":id,"text":text}))
        .await;
    let turn = result["result"]["turn_id"].clone();
    assert!(turn.is_string(), "{result}");
    turn
}

async fn terminal(env: &Env, id: &Value, turn: &Value) -> Record {
    m3::wait_for(env, id, |r| {
        json!(r.turn_id) == *turn
            && matches!(r.event, Event::TurnCompleted(_) | Event::TurnFailed(_))
    })
    .await
}

#[tokio::test]
async fn dual_provider_restarts_waiting_with_ordered_stateless_tool_history() {
    let reasoning = json!({"type":"reasoning","id":"rs_first","summary":[],
        "encrypted_content":OPAQUE});
    let edit = function(
        "edit",
        "fs_edit",
        json!({"path":"note.txt","old_string":"draft","new_string":"ready"}),
    );
    let question = function("ask", "ask_user", m3::ask(None));
    let mut initial = frame(json!({"type":"response.output_text.delta","delta":"Checking 雪."}));
    for (item, delta) in [
        ("fc_edit", "{\"path\""),
        ("fc_ask", "{\"questions\""),
        ("fc_edit", ":\"note.txt\"}"),
    ] {
        initial += &frame(
            json!({"type":"response.function_call_arguments.delta","item_id":item,"delta":delta}),
        );
    }
    initial += &completed(vec![reasoning.clone(), edit.clone(), question.clone()]);
    let (openai, openai_requests) = mock_at(
        "POST /v1/responses HTTP/1.1\r\n",
        vec![
            Response::Stream(initial),
            Response::Status(503),
            Response::Stream(answer("GPT follow-up")),
        ],
    )
    .await;
    let (deepseek, deepseek_requests) = mock(vec![
        Response::Stream(choice(json!({"content":"DeepSeek"}), None) + &done("stop")),
        Response::Stream(choice(json!({"content":"Still DeepSeek"}), None) + &done("stop")),
    ])
    .await;

    let env = Env::new();
    let process = daemon(&env, &deepseek, &openai, "deepseek").await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let legacy = m3::create(&env).await;
    let legacy_turn = prompt(&mut client, &legacy, "Legacy").await;
    assert!(matches!(
        terminal(&env, &legacy, &legacy_turn).await.event,
        Event::TurnCompleted(_)
    ));

    let result = client
        .call(
            "session.create",
            json!({"cwd":env.cwd,"provider":"openai","model":"gpt-fixture"}),
        )
        .await;
    let gpt = result["result"]["session_id"].clone();
    assert!(gpt.is_string(), "{result}");
    let turn = prompt(&mut client, &gpt, "Edit and ask").await;
    let waiting = m3::wait_for(&env, &gpt, |r| matches!(r.event, Event::QuestionWaiting(_))).await;
    let Event::QuestionWaiting(waiting) = waiting.event else {
        unreachable!()
    };
    let rejected = client
        .call(
            "session.model",
            json!({"session_id":gpt,"model":"deepseek/deepseek-flash"}),
        )
        .await;
    assert!(rejected["error"]["message"]
        .as_str()
        .unwrap()
        .contains("idle"));
    assert_eq!(
        fs::read_to_string(env.cwd.join("note.txt")).unwrap(),
        "ready\n"
    );
    m3::kill(process).await;

    let process = daemon(&env, &deepseek, &openai, "openai").await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let attached = client
        .call("session.attach", json!({"session_id":gpt}))
        .await;
    assert_eq!(
        attached["result"]["metadata"]["route"]["provider"],
        "openai"
    );
    assert!(!attached.to_string().contains(OPAQUE));
    let result = client
        .call(
            "session.answer",
            json!({"session_id":gpt,"question_id":waiting.id,"answers":["unit"]}),
        )
        .await;
    assert!(result.get("error").is_none(), "{result}");
    assert!(matches!(
        terminal(&env, &gpt, &turn).await.event,
        Event::TurnCompleted(_)
    ));

    let resumed = client
        .call("session.resume", json!({"session_id":legacy}))
        .await;
    assert_eq!(resumed["result"]["provider"], "deepseek");
    let second = prompt(&mut client, &legacy, "After restart").await;
    assert!(matches!(
        terminal(&env, &legacy, &second).await.event,
        Event::TurnCompleted(_)
    ));
    stop(process).await;

    let records = Journal::read_path_after(&m3::journal_path(&env, &gpt), 0).unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(&r.event, Event::ToolStarted {name,..} if name == "fs.edit"))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter_map(|r| match &r.event {
                Event::Usage(usage) => Some(usage),
                _ => None,
            })
            .map(|usage| {
                assert_eq!(
                    usage.selection.as_ref().unwrap().model,
                    "openai/gpt-fixture"
                );
                assert_eq!(usage.cached_input_tokens, Some(2));
                usage.total_tokens
            })
            .sum::<u64>(),
        30
    );

    let deepseek = deepseek_requests.await.unwrap();
    assert!(deepseek
        .iter()
        .all(|request| request["model"] == "deepseek"));
    let requests = openai_requests.await.unwrap();
    assert_eq!(requests[1], requests[2]);
    assert_eq!(requests[0]["model"], "gpt-fixture");
    assert_eq!(requests[0]["store"], false);
    assert_eq!(requests[0]["tools"][0]["strict"], false);
    let history = requests[1]["input"].as_array().unwrap();
    assert_eq!(&history[1..4], &[reasoning, edit, question]);
    assert_eq!(history[4]["call_id"], "call_edit");
    assert_eq!(history[5]["call_id"], "call_ask");
    assert_eq!(history.len(), 6);
}

#[tokio::test]
async fn kimi_pro_defaults_and_replays_reasoning_with_tool_history() {
    let cached_done = frame(json!({
        "choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":20,"completion_tokens":3,"total_tokens":23,
            "prompt_tokens_details":{"cached_tokens":6,"cache_write_tokens":4}}
    })) + "data: [DONE]\r\n\r\n";
    let (kimi, requests) = mock(vec![
        Response::Stream(
            choice(
                json!({"reasoning_content":"Kimi reasoning","tool_calls":[
                    fragment(0, Some("edit"), Some("fs_edit"), r#"{"path":"note.txt","old_string":"draft","new_string":"ready"}"#)
                ]}),
                None,
            ) + &done("tool_calls"),
        ),
        Response::Stream(choice(json!({"content":"Kimi Pro"}), None) + &cached_done),
        Response::Stream(choice(json!({"content":"Default effort"}), None) + &done("stop")),
    ])
    .await;
    let env = Env::new();
    fs::create_dir_all(env.config.join("paper")).unwrap();
    fs::write(
        env.config.join("paper/config.toml"),
        format!("[providers.kimi]\nbase_url = {kimi:?}\napi_key_env = 'M5_FIXTURE_KEY'\n"),
    )
    .unwrap();
    let process = env
        .command(daemon_binary())
        .env("M5_FIXTURE_KEY", TEST_KEY)
        .spawn()
        .unwrap();
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;

    let status = client.call("auth.status", json!({})).await;
    assert!(status["result"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|provider| provider["id"] == "kimi" && provider["configured"] == true));
    let created = client
        .call("session.create", json!({"cwd":env.cwd,"provider":"kimi"}))
        .await;
    let id = created["result"]["session_id"].clone();
    assert!(id.is_string(), "{created}");
    let resolved = client
        .call("session.resolve", json!({"session_id":id}))
        .await;
    assert_eq!(resolved["result"]["model"], "kimi/k3.1-pro");
    assert_eq!(resolved["result"]["route"]["provider"], "kimi");
    let effort = client
        .call("session.effort", json!({"session_id":id,"effort":"medium"}))
        .await;
    assert_eq!(effort["result"]["effort"], "medium", "{effort}");

    let turn = prompt(&mut client, &id, "Edit with Kimi").await;
    assert!(matches!(
        terminal(&env, &id, &turn).await.event,
        Event::TurnCompleted(_)
    ));
    assert_eq!(
        fs::read_to_string(env.cwd.join("note.txt")).unwrap(),
        "ready\n"
    );
    let records = Journal::read_path_after(&m3::journal_path(&env, &id), 0).unwrap();
    assert!(records.iter().any(
        |record| matches!(&record.event, Event::Usage(usage) if usage.cached_input_tokens == Some(6))
    ));
    stop(process).await;

    let process = env
        .command(daemon_binary())
        .env("M5_FIXTURE_KEY", TEST_KEY)
        .spawn()
        .unwrap();
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let info = client.call("session.info", json!({"session_id":id})).await;
    assert_eq!(info["result"]["session"]["effort"], "medium", "{info}");
    let reset = client
        .call(
            "session.effort",
            json!({"session_id":id,"effort":"default"}),
        )
        .await;
    assert_eq!(reset["result"]["effort"], "default", "{reset}");
    let turn = prompt(&mut client, &id, "Use the provider default").await;
    assert!(matches!(
        terminal(&env, &id, &turn).await.event,
        Event::TurnCompleted(_)
    ));
    stop(process).await;

    let requests = requests.await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests
        .iter()
        .all(|request| request["model"] == "k3.1-pro"));
    assert!(requests[..2]
        .iter()
        .all(|request| request["reasoning_effort"] == "high"));
    assert!(requests[2].get("reasoning_effort").is_none());
    assert_eq!(requests[0]["stream_options"]["include_usage"], true);
    let assistant = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "assistant")
        .unwrap();
    assert_eq!(assistant["reasoning_content"], "Kimi reasoning");
    assert_eq!(assistant["tool_calls"][0]["id"], "edit");
}

#[tokio::test]
async fn incomplete_responses_preserve_text_and_report_typed_failure() {
    let partial = frame(json!({"type":"response.output_text.delta","delta":"Partial text"}))
        + &frame(
            json!({"type":"response.function_call_arguments.delta","item_id":"unfinished","delta":"{"}),
        );
    let (openai, requests) = mock_at(
        "POST /v1/responses HTTP/1.1\r\n",
        vec![Response::Stream(partial)],
    )
    .await;
    let env = Env::new();
    let process = daemon(&env, &openai, &openai, "openai").await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let id = m3::create(&env).await;
    let turn = prompt(&mut client, &id, "Stop before completion").await;
    let terminal = terminal(&env, &id, &turn).await;
    assert!(
        matches!(terminal.event, Event::TurnFailed(ref failure) if matches!(failure.failure, Some(paper_core::event::FailureKind::Incomplete)))
    );
    let records = Journal::read_path_after(&m3::journal_path(&env, &id), 0).unwrap();
    assert_eq!(text(&records), "Partial text");
    assert!(records
        .iter()
        .all(|r| !matches!(r.event, Event::ToolStarted { .. })));
    assert_eq!(requests.await.unwrap().len(), 1);
    stop(process).await;
}

#[tokio::test]
async fn configured_child_route_pins_grants_and_reports_to_openai_parent() {
    let (deepseek, child_requests) = mock(vec![Response::Stream(
        choice(json!({"content":"Child report"}), None) + &done("stop"),
    )])
    .await;
    let (openai, parent_requests) = mock_at(
        "POST /v1/responses HTTP/1.1\r\n",
        vec![Response::Stream(answer("Parent received"))],
    )
    .await;
    let env = Env::new();
    fs::create_dir_all(env.config.join("paper")).unwrap();
    fs::write(env.config.join("paper/config.toml"), format!(
        "[defaults]\nprovider = 'openai'\nmodel = 'openai/gpt-fixture'\n\n[routes]\nbulk = 'deepseek/deepseek-fixture'\n\n[providers.deepseek]\nbase_url = {deepseek:?}\napi_key_env = 'M0_FIXTURE_KEY'\n\n[providers.openai]\nbase_url = {openai:?}\napi_key_env = 'M5_FIXTURE_KEY'\n",
    )).unwrap();
    let process = env
        .command(daemon_binary())
        .env("M5_FIXTURE_KEY", TEST_KEY)
        .spawn()
        .unwrap();
    env.handshake().await;
    let parent = m3::create(&env).await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let child = client
        .call(
            "agent.spawn",
            json!({"session_id":parent,"operation_id":"m5-child",
        "prompt":"Report without tools","tools":[]}),
        )
        .await;
    let id = child["result"]["session_id"].clone();
    assert!(id.is_string(), "{child}");
    m3::wait_for(&env, &id, |r| matches!(r.event, Event::TurnCompleted(_))).await;
    m3::wait_for(
        &env,
        &parent,
        |r| matches!(&r.event, Event::PeerReceived(message) if message.from.0 == id),
    )
    .await;
    let known = client.call("session.info", json!({"session_id":id})).await;
    assert_eq!(
        known["result"]["session"]["model"],
        "deepseek/deepseek-fixture"
    );
    assert_eq!(known["result"]["session"]["policy"]["tools"], json!([]));
    m3::wait_for(&env, &parent, |r| {
        matches!(r.event, Event::TurnCompleted(_))
    })
    .await;
    let child_requests = child_requests.await.unwrap();
    assert_eq!(child_requests[0]["model"], "deepseek-fixture");
    assert_eq!(child_requests[0]["tools"], json!([]));
    assert!(child_requests[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("Finish within"));
    let requests = parent_requests.await.unwrap();
    assert_eq!(requests[0]["model"], "gpt-fixture");
    assert!(requests[0]["input"].to_string().contains("Child report"));
    stop(process).await;
}

#[tokio::test]
async fn a_saved_openai_key_takes_effect_in_a_running_daemon_and_is_redacted() {
    let (openai, requests) = mock_at(
        "POST /v1/responses HTTP/1.1\r\n",
        vec![Response::Stream(answer(TEST_KEY))],
    )
    .await;
    let env = Env::new();
    fs::create_dir_all(env.config.join("paper")).unwrap();
    fs::write(env.config.join("paper/config.toml"), format!(
        "[defaults]\nprovider = 'openai'\nmodel = 'openai/gpt-fixture'\n\n[providers.openai]\nbase_url = {openai:?}\napi_key_env = 'M5_FIXTURE_KEY'\n",
    )).unwrap();
    let process = env
        .command(daemon_binary())
        .env_remove("M0_FIXTURE_KEY")
        .spawn()
        .unwrap();
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let denied = client.call("session.create", json!({"cwd":env.cwd})).await;
    assert!(denied["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Missing openai API key"));
    let login = client
        .call(
            "auth.login",
            json!({"mode":"api_key","provider":"openai","key":TEST_KEY}),
        )
        .await;
    assert_eq!(login["result"]["configured"], true, "{login}");
    assert!(!login.to_string().contains(TEST_KEY));
    let id = m3::create(&env).await;
    let turn = prompt(&mut client, &id, "Reply").await;
    assert!(matches!(
        terminal(&env, &id, &turn).await.event,
        Event::TurnCompleted(_)
    ));
    let raw = fs::read_to_string(m3::journal_path(&env, &id)).unwrap();
    assert!(!raw.contains(TEST_KEY));
    assert!(raw.contains("[REDACTED]"));
    let path = env.config.join("paper/credentials.json");
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let removed = client
        .call("auth.logout", json!({"mode":"api_key","provider":"openai"}))
        .await;
    assert_eq!(removed["result"]["removed_saved_key"], true);
    let turn = prompt(&mut client, &id, "Reply again").await;
    assert!(matches!(
        terminal(&env, &id, &turn).await.event,
        Event::TurnFailed(_)
    ));
    assert_eq!(requests.await.unwrap().len(), 1);
    stop(process).await;
}

fn write_plan_accounts(env: &Env) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let account = |label: &str| {
        json!({
            "subject":format!("fixture-{label}"),
            "client_id":format!("oaiapp_fixture_{label}"),
            "credentials":{
                "access_token":format!("synthetic-access-{label}"),
                "refresh_token":format!("synthetic-refresh-{label}"),
                "scope":"offline_access resource.invoke chatgpt.tokens.use.direct",
                "expires_at":chrono::Utc::now().timestamp() + 3600,
            }
        })
    };
    let mut credentials = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(env.config.join("paper/credentials.json"))
        .unwrap();
    write!(
        credentials,
        "{}",
        json!({"active":"account-b","accounts":{"account-a":account("a"), "account-b":account("b")}}),
    )
    .unwrap();
    drop(credentials);
}

#[tokio::test]
async fn explicit_model_choice_repairs_only_unavailable_plan_pins() {
    let env = Env::new();
    fs::create_dir_all(env.config.join("paper")).unwrap();
    write_plan_accounts(&env);
    fs::write(
        env.config.join("paper/config.toml"),
        r#"
[presets.subscription]
model = "openai/main"
auth = "chatgpt_plan"
subagents = "openai/helper"
[presets.subscription.routes]
bulk = { effort = "medium" }
"#,
    )
    .unwrap();
    let daemon = env.command(daemon_binary()).spawn().unwrap();
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let created = client
        .call(
            "session.create",
            json!({"cwd":env.cwd,"account":"account-a","preset":"subscription"}),
        )
        .await;
    let id = &created["result"]["session_id"];
    assert!(id.is_string(), "{created}");
    let choice =
        json!({"session_id":id,"model":"openai/main","auth":"chatgpt_plan","account":"account-b"});
    assert!(client.call("session.model", choice.clone()).await["error"].is_object());
    drop(client);
    stop(daemon).await;

    let path = env.config.join("paper/credentials.json");
    let mut store: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    store["accounts"]
        .as_object_mut()
        .unwrap()
        .remove("account-a");
    fs::write(path, serde_json::to_vec(&store).unwrap()).unwrap();
    let daemon = env.command(daemon_binary()).spawn().unwrap();
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let result = client.call("session.model", choice).await;
    assert!(result["result"].is_object(), "{result}");
    let meta = client
        .call("session.resolve", json!({"session_id":id}))
        .await;
    let preset = &meta["result"]["preset"];
    assert_eq!(preset["main"]["selection"]["account"], "account-b");
    assert_eq!(preset["subagents"]["selection"]["account"], "account-b");
    assert!(!preset.to_string().contains("account-a"));
    stop(daemon).await;
}

#[tokio::test]
async fn subscription_preset_pins_children_and_preserves_route_effort() {
    let env = Env::new();
    fs::create_dir_all(env.config.join("paper")).unwrap();
    write_plan_accounts(&env);
    fs::write(
        env.config.join("paper/config.toml"),
        r#"
[presets.subscription]
model = "openai/main"
effort = "medium"
auth = "chatgpt_plan"
subagents = "openai/helper"
subagent_effort = "low"
[presets.subscription.routes]
bulk = { effort = "medium" }
planning_review = { model = "inherit", effort = "high" }
"#,
    )
    .unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let daemon = env
        .command(daemon_binary())
        .env(
            "HTTPS_PROXY",
            format!("http://{}", proxy.local_addr().unwrap()),
        )
        .spawn()
        .unwrap();
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let created = client
        .call(
            "session.create",
            json!({"cwd":env.cwd,"account":"account-a","preset":"subscription"}),
        )
        .await;
    let id = &created["result"]["session_id"];
    assert!(id.is_string(), "{created}");
    let list = client
        .call("session.preset", json!({"session_id":id}))
        .await;
    assert_eq!(
        list["result"]["presets"][0]["name"], "subscription",
        "{list}"
    );
    let blocked = client.call("agent.spawn",json!({"session_id":id,"operation_id":"escape","prompt":"Child fixture","tools":[],"model":"deepseek/other"})).await;
    assert!(
        blocked["error"]["message"]
            .as_str()
            .unwrap()
            .contains("preset"),
        "{blocked}"
    );
    for (class, model, effort) in [
        ("bulk", "openai/helper", "medium"),
        ("planning_review", "openai/main", "high"),
    ] {
        let child = client.call("agent.spawn",json!({"session_id":id,"operation_id":class,"prompt":"Child fixture","tools":[],"task_class":class})).await;
        let child_id = &child["result"]["session_id"];
        assert!(child_id.is_string(), "{child}");
        let resolved = client
            .call("session.resolve", json!({"session_id":child_id}))
            .await;
        let meta = &resolved["result"];
        assert_eq!(meta["model"], model, "{resolved}");
        assert_eq!(meta["effort"], effort, "{resolved}");
        assert_eq!(meta["route"]["auth"], "chatgpt_plan");
        assert_eq!(meta["route"]["account"], "account-a");
    }
    client
        .call("session.effort", json!({"session_id":id,"effort":"high"}))
        .await;
    let new = client
        .call("session.create", json!({"cwd":env.cwd,"preset_from":id}))
        .await;
    let args = json!({"session_id":new["result"]["session_id"]});
    let res = client.call("session.resolve", args.clone()).await;
    assert_eq!(res["result"]["effort"], "high", "{res}");
    assert_eq!(res["result"]["preset"]["subagents"]["effort"], "low");
    for name in ["off", "subscription"] {
        let op = client
            .call(
                "session.preset",
                json!({"session_id":args["session_id"],"name":name}),
            )
            .await;
        assert_eq!(op["result"]["name"], name, "{op}");
        let res = client.call("session.resolve", args.clone()).await;
        assert_eq!(res["result"]["preset"].is_null(), name == "off");
        assert_eq!(
            res["result"]["effort"],
            if name == "off" { "high" } else { "medium" }
        );
    }
    stop(daemon).await;
}

#[tokio::test]
async fn plan_task_routes_preserve_the_pinned_account_for_sessions_and_children() {
    let env = Env::new();
    fs::create_dir_all(env.config.join("paper")).unwrap();
    fs::write(
        env.config.join("paper/config.toml"),
        "[defaults]\nprovider = 'openai'\nmodel = 'openai/gpt-fixture'\n\n[routes]\nbulk = 'openai/gpt-fixture'\n\n[providers.openai]\nauth = 'chatgpt_plan'\n\n[agents]\nplan_auth_children = 'inherit'\n",
    )
    .unwrap();

    write_plan_accounts(&env);

    // Child dispatch may begin immediately. Sink its HTTPS CONNECT on loopback.
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let daemon = env
        .command(daemon_binary())
        .env(
            "HTTPS_PROXY",
            format!("http://{}", proxy.local_addr().unwrap()),
        )
        .spawn()
        .unwrap();
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let status = client.call("auth.status", json!({})).await;
    assert_eq!(status["result"]["chatgpt"]["active_account"], "account-b");
    let result = client
        .call(
            "session.create",
            json!({"cwd":env.cwd,"account":"account-a"}),
        )
        .await;
    let parent = result["result"]["session_id"].clone();
    assert!(parent.is_string(), "{result}");

    let result = client
        .call(
            "session.model",
            json!({"session_id":parent,"task_class":"bulk"}),
        )
        .await;
    assert_eq!(
        result["result"]["selection"]["account"], "account-a",
        "{result}"
    );
    let child = client
        .call("agent.spawn", json!({
            "session_id":parent,"operation_id":"pinned-child","prompt":"Child fixture","tools":[]
        }))
        .await;
    let child_id = &child["result"]["session_id"];
    assert!(child_id.is_string(), "{child}");
    let resolved = client
        .call("session.resolve", json!({"session_id":child_id}))
        .await;
    assert_eq!(
        resolved["result"]["route"]["auth"], "chatgpt_plan",
        "{resolved}"
    );
    assert_eq!(
        resolved["result"]["route"]["account"], "account-a",
        "{resolved}"
    );

    let explicit = client
        .call(
            "session.model",
            json!({"session_id":parent,"task_class":"bulk","account":"account-b"}),
        )
        .await;
    assert_eq!(
        explicit["result"]["selection"]["account"], "account-b",
        "{explicit}"
    );
    stop(daemon).await;
}

#[tokio::test]
async fn default_plan_parent_spawns_api_key_children_without_a_lifetime_cap() {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let env = Env::new();
    fs::create_dir_all(env.config.join("paper")).unwrap();
    fs::write(
        env.config.join("paper/config.toml"),
        "[defaults]\nprovider = 'openai'\nmodel = 'openai/gpt-fixture'\n\n[routes]\nbulk = 'openai/gpt-fixture'\n\n[providers.openai]\nauth = 'chatgpt_plan'\n\n[providers.deepseek]\napi_key_env = 'M5_FIXTURE_KEY'\n\n[agents]\nmax_children = 1\n",
    )
    .unwrap();
    let mut credentials = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(env.config.join("paper/credentials.json"))
        .unwrap();
    write!(
        credentials,
        "{}",
        json!({"active":"account-a","accounts":{"account-a":{
            "subject":"fixture-a",
            "client_id":"oaiapp_fixture_a",
            "credentials":{
                "access_token":"synthetic-access-a",
                "refresh_token":"synthetic-refresh-a",
                "scope":"offline_access resource.invoke chatgpt.tokens.use.direct",
                "expires_at":chrono::Utc::now().timestamp() + 3600,
            }
        }}}),
    )
    .unwrap();
    drop(credentials);

    // Child dispatch may begin immediately; sink its HTTPS CONNECT on loopback.
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let daemon = env
        .command(daemon_binary())
        .env(
            "HTTPS_PROXY",
            format!("http://{}", proxy.local_addr().unwrap()),
        )
        .env("M5_FIXTURE_KEY", TEST_KEY)
        .spawn()
        .unwrap();
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let parent = client
        .call(
            "session.create",
            json!({"cwd":env.cwd,"account":"account-a"}),
        )
        .await["result"]["session_id"]
        .clone();
    assert!(parent.is_string());
    let child = client
        .call(
            "agent.spawn",
            json!({
                "session_id":parent,"operation_id":"first","prompt":"Child fixture","tools":[]
            }),
        )
        .await;
    let child_id = child["result"]["session_id"].clone();
    assert!(child_id.is_string(), "{child}");
    let resolved = client
        .call("session.resolve", json!({"session_id":child_id}))
        .await;
    assert_eq!(
        resolved["result"]["route"]["provider"], "deepseek",
        "{resolved}"
    );
    assert_eq!(resolved["result"]["route"]["auth"], "api_key", "{resolved}");
    assert_eq!(
        resolved["result"]["model"], "deepseek/deepseek-flash",
        "{resolved}"
    );
    let info = client
        .call("session.info", json!({"session_id":child_id}))
        .await;
    assert_eq!(info["result"]["spawn_budget"], json!(1_000_000), "{info}");
    let parent_info = client
        .call("session.info", json!({"session_id":parent}))
        .await;
    assert_eq!(
        parent_info["result"]["children"]["total"],
        json!(1),
        "{parent_info}"
    );
    let second = client
        .call(
            "agent.spawn",
            json!({
                "session_id":parent,"operation_id":"second","prompt":"Second child","tools":[]
            }),
        )
        .await;
    // Two independent RPCs outside a turn do not share the legacy
    // max_children = 1 cap, which now applies per turn.
    assert!(second["result"]["session_id"].is_string(), "{second}");
    let db = rusqlite::Connection::open(env.paper_state().join("paper.db")).unwrap();
    db.execute(
        "INSERT INTO quota_state(account, exhausted_until) VALUES (?1, ?2)
         ON CONFLICT(account) DO UPDATE SET exhausted_until=excluded.exhausted_until",
        rusqlite::params!["account-a", chrono::Utc::now().timestamp() + 3600],
    )
    .unwrap();
    drop(db);
    let turn = client
        .call(
            "session.prompt",
            json!({"session_id":parent,"text":"Blocked"}),
        )
        .await["result"]["turn_id"]
        .clone();
    let record = m3::wait_for(&env, &parent, |record| {
        json!(record.turn_id) == turn
            && matches!(record.event, Event::TurnCompleted(_) | Event::TurnFailed(_))
    })
    .await;
    match record.event {
        Event::TurnCompleted(terminal) | Event::TurnFailed(terminal) => {
            assert!(
                terminal
                    .message
                    .clone()
                    .unwrap_or_default()
                    .contains("quota is exhausted"),
                "{terminal:?}"
            );
        }
        other => panic!("unexpected event: {other:?}"),
    }
    let db = rusqlite::Connection::open(env.paper_state().join("paper.db")).unwrap();
    db.execute(
        "INSERT INTO quota_usage(account,auth,model,day,fresh_input,cached_input,output,turns)
         VALUES ('account-a','chatgpt_plan','openai/gpt-fixture',?1,1000,500,50,3)",
        rusqlite::params![chrono::Utc::now().format("%Y-%m-%d").to_string()],
    )
    .unwrap();
    drop(db);
    let report = client.call("account.usage", json!({"days":7})).await;
    let account = &report["result"]["accounts"][0];
    assert_eq!(account["account"], "account-a", "{report}");
    assert_eq!(account["fresh_input"], json!(1000), "{report}");
    assert_eq!(account["cached_input"], json!(500), "{report}");
    assert!(
        account["quota"]["exhausted_until"].as_i64().is_some(),
        "{report}"
    );
    stop(daemon).await;
}

#[tokio::test]
async fn scheduled_goal_charges_zero_for_http_rejection_but_estimates_after_ambiguous_retry() {
    for (compact, ambiguous_retry) in [(false, false), (true, false), (false, true)] {
        let mut responses = Vec::new();
        if compact {
            for _ in 0..2 {
                responses.push(Response::Stream(
                    choice(json!({"content":"History"}), None)
                        + &choice(json!({}), Some("stop"))
                        + "data: [DONE]\r\n\r\n",
                ));
            }
        }
        if ambiguous_retry {
            responses.push(Response::Status(503));
        }
        responses.push(Response::Status(401));
        let (url, requests) = mock(responses).await;
        let env = Env::new();
        let provider = Arc::new(
            paper_providers::DeepSeek::new(
                &paper_core::config::DeepSeekConfig {
                    base_url: url,
                    ..Default::default()
                },
                Some(TEST_KEY.into()),
            )
            .unwrap(),
        );
        let context = if compact {
            compact_test_context()
        } else {
            Default::default()
        };
        let server = Server::bind_with_context(
            &env.socket(),
            env.paper_state(),
            "deepseek-flash".into(),
            provider,
            5,
            vec![],
            context,
        )
        .unwrap();
        let shutdown = CancellationToken::new();
        let serve = tokio::spawn(server.serve(shutdown.clone()));
        env.handshake().await;
        let id = m3::create(&env).await;
        let mut client = RpcClient::connect(&env.socket()).await;

        if compact {
            for text in ["a".repeat(3000), "b".repeat(3000)] {
                let turn = prompt(&mut client, &id, &text).await;
                assert!(matches!(
                    terminal(&env, &id, &turn).await.event,
                    Event::TurnCompleted(_)
                ));
            }
        }
        let goal = client.call("session.goal", json!({
            "session_id":id,"action":"set","text":"Test request settlement","token_budget":128
        })).await;
        let goal_id = &goal["result"]["goal"]["id"];
        assert!(goal_id.is_string(), "{goal}");
        let wake = client
            .call(
                "schedule.wake",
                json!({
                    "session_id":id,"at":chrono::Utc::now() + chrono::Duration::milliseconds(100),
                    "prompt":if compact {"c".repeat(3000)} else {"Go".to_owned()}
                }),
            )
            .await;
        assert!(wake["result"]["id"].is_string(), "{wake}");

        let failed = m3::wait_for(&env, &id, |r| matches!(&r.event, Event::TurnFailed(_))).await;
        assert!(matches!(&failed.event, Event::TurnFailed(failure)
            if matches!(failure.failure, Some(paper_core::event::FailureKind::Authentication))));
        let records = Journal::read_path_after(&m3::journal_path(&env, &id), 0).unwrap();
        let charges: Vec<_> = records
            .iter()
            .filter_map(|r| match &r.event {
                Event::GoalRequestCharged {
                    tokens, estimated, ..
                } => Some((*tokens, *estimated)),
                _ => None,
            })
            .collect();
        let info = client.call("session.info", json!({"session_id":id})).await;
        if ambiguous_retry {
            assert!(
                matches!(charges.as_slice(), [(tokens, true)] if *tokens > 128),
                "{charges:?}"
            );
        } else {
            assert_eq!(charges, [(0, false)]);
            assert_eq!(info["result"]["goal"]["tokens_used"], 0);
            assert_eq!(info["result"]["goal"]["status"], "active");
            assert_eq!(info["result"]["remaining_goal_tokens"], 128);
        }
        let requests = requests.await.unwrap();
        assert_eq!(
            requests.len(),
            1 + usize::from(ambiguous_retry) + 2 * usize::from(compact)
        );
        assert_eq!(requests.last().unwrap()["tools"] == json!([]), compact);
        shutdown.cancel();
        serve.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn startup_reuses_a_successful_model_and_offers_replacements_when_removed() {
    let env = Env::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/", listener.local_addr().unwrap());
    let fixture = tokio::spawn(async move {
        for available in [true, false, false] {
            if available {
                let (socket, _) = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
                let mut socket = BufReader::new(socket);
                let request = read_request(&mut socket, "POST /v1/responses HTTP/1.1\r\n").await;
                assert_eq!(request["model"], "gpt-remembered");
                send_sse(socket.get_mut(), &answer("First response")).await;
                socket.get_mut().write_all(b"0\r\n\r\n").await.unwrap();
            }
            let (socket, _) = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert_eq!(line, "GET /v1/models HTTP/1.1\r\n");
            while line != "\r\n" {
                line.clear();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            }
            let model = if available {
                "gpt-remembered"
            } else {
                "gpt-replacement"
            };
            let body = json!({"data":[{"id":model}]}).to_string();
            socket.get_mut().write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len(),
            ).as_bytes()).await.unwrap();
            if available {
                let (socket, _) = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
                let mut socket = BufReader::new(socket);
                let request = read_request(&mut socket, "POST /v1/responses HTTP/1.1\r\n").await;
                assert_eq!(request["model"], "gpt-remembered");
                send_sse(socket.get_mut(), &answer("Remembered response")).await;
                socket.get_mut().write_all(b"0\r\n\r\n").await.unwrap();
            }
        }
    });
    let daemon = daemon(&env, "http://127.0.0.1:1/v1/", &url, "deepseek").await;
    let first = output(
        env.command(cli_binary())
            .args(["--model", "openai/gpt-remembered", "-p", "First prompt"])
            .spawn()
            .unwrap(),
    )
    .await;
    assert!(first.status.success(), "{first:?}");

    let mut terminal = interactive::pty::Pty::spawn(env.command(cli_binary()), 120, 32);
    terminal.probe(b"").await;
    terminal
        .until("startup picker", |pty| {
            pty.screen.text("chrome", "New session")
        })
        .await;
    terminal.send(b"\r").await;
    terminal
        .until("remembered session", |pty| {
            pty.screen.text("chrome", "Session ready")
        })
        .await;
    terminal.send(b"Second prompt\r").await;
    terminal
        .until("reply on remembered model", |pty| {
            pty.contains_raw(b"Remembered response")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    interactive::verify_pty_exit(terminal).await;

    let mut terminal = interactive::pty::Pty::spawn(env.command(cli_binary()), 120, 32);
    terminal.probe(b"").await;
    terminal
        .until("startup picker", |pty| {
            pty.screen.text("chrome", "New session")
        })
        .await;
    terminal.send(b"\r").await;
    terminal
        .until("replacement model", |pty| {
            pty.screen.text("chrome", "openai/gpt-replacement")
        })
        .await;
    terminal.send(b"\r").await;
    terminal
        .until("replacement session", |pty| {
            pty.screen.text("chrome", "Session ready")
        })
        .await;
    terminal.send(b"\x03\x03").await;
    interactive::verify_pty_exit(terminal).await;
    fixture.await.unwrap();
    stop(daemon).await;
}

#[tokio::test]
async fn local_alias_pins_chat_requests_and_child_models() {
    let (base, requests) = mock(vec![
        Response::Stream(tool("read", "fs_read", json!({"path":"note.txt"}))),
        Response::Stream(choice(json!({"content":"read locally"}), None) + &done("stop")),
        Response::Stream(choice(json!({"content":"local child"}), None) + &done("stop")),
    ])
    .await;
    let env = Env::new();
    fs::create_dir_all(env.config.join("paper")).unwrap();
    fs::write(env.config.join("paper/config.toml"), format!(
        "[routes]\nbulk = 'deepseek/deepseek-flash'\n[providers.local]\nbase_url = {base:?}\napi_key_env = 'M5_FIXTURE_KEY'\n[providers.local.models]\nsmall = 'org/test-gguf'\n"
    )).unwrap();
    let process = env
        .command(daemon_binary())
        .env("M5_FIXTURE_KEY", TEST_KEY)
        .spawn()
        .unwrap();
    env.handshake().await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let unknown = client
        .call(
            "session.create",
            json!({"cwd":env.cwd,"model":"local/not-listed"}),
        )
        .await;
    assert!(unknown.get("error").is_some(), "{unknown}");
    let created = client
        .call(
            "session.create",
            json!({"cwd":env.cwd,"model":"local/small"}),
        )
        .await;
    let id = created["result"]["session_id"].clone();
    assert!(id.is_string(), "{created}");
    let turn = prompt(&mut client, &id, "read the file").await;
    assert!(matches!(
        terminal(&env, &id, &turn).await.event,
        Event::TurnCompleted(_)
    ));
    let child = client.call("agent.spawn",json!({"session_id":id,"prompt":"check","tools":["fs.read"],"operation_id":"local-child"})).await;
    let child_id = child["result"]["session_id"].clone();
    assert!(child_id.is_string(), "{child}");
    let child_meta = client
        .call("session.resolve", json!({"session_id":child_id}))
        .await;
    assert_eq!(child_meta["result"]["model"], "local/small");
    let requests = requests.await.unwrap();
    assert!(requests
        .iter()
        .all(|request| request["model"] == "org/test-gguf"));
    assert_eq!(
        requests[1]["messages"].as_array().unwrap().last().unwrap()["role"],
        "tool"
    );
    let records = Journal::read_path_after(&m3::journal_path(&env, &id), 0).unwrap();
    assert!(records.iter().any(
        |r| matches!(&r.event,Event::Usage(u) if u.total_tokens==12 && u.cost_estimate.is_none())
    ));
    stop(process).await;
}

#[tokio::test]
async fn image_inputs_reach_responses_without_persisting_or_reopening_pixels() {
    let (openai, requests) = mock_at(
        "POST /v1/responses HTTP/1.1\r\n",
        vec![
            Response::Stream(completed(vec![function(
                "look",
                "view_image",
                json!({"path":"second.webp"}),
            )])),
            Response::Stream(answer("Compared")),
            Response::Stream(answer("Done")),
        ],
    )
    .await;
    let env = Env::new();
    let first = env.cwd.join("first image.png");
    let second = env.cwd.join("second.webp");
    image::RgbImage::from_pixel(2, 2, image::Rgb([255, 0, 0]))
        .save(&first)
        .unwrap();
    image::RgbImage::from_pixel(2, 2, image::Rgb([0, 255, 0]))
        .save(&second)
        .unwrap();
    let process = daemon(&env, &openai, &openai, "deepseek").await;
    let mut client = RpcClient::connect(&env.socket()).await;
    let created = client
        .call(
            "session.create",
            json!({"cwd":env.cwd,"provider":"openai","model":"gpt-fixture"}),
        )
        .await;
    let id = &created["result"]["session_id"];
    let turn = prompt(
        &mut client,
        id,
        r#"Compare @"first image.png" with second.webp"#,
    )
    .await;
    let end = terminal(&env, id, &turn).await;
    assert!(matches!(end.event, Event::TurnCompleted(_)), "{end:?}");
    fs::remove_file(first).unwrap();
    fs::remove_file(second).unwrap();
    let next = prompt(&mut client, id, "Follow up").await;
    assert!(matches!(
        terminal(&env, id, &next).await.event,
        Event::TurnCompleted(_)
    ));
    let requests = requests.await.unwrap();
    let first = &requests[0]["input"][0]["content"];
    assert_eq!(first[0]["type"], "input_text");
    assert_eq!(first[1]["type"], "input_image");
    assert_eq!(first.as_array().unwrap().len(), 2);
    assert!(requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "view_image"));
    let output = &requests[1]["input"][2];
    assert_eq!(output["call_id"], "call_look");
    assert_eq!(output["output"][0]["type"], "input_image");
    for (item, expected) in [
        (&first[1], [255, 0, 0]),
        (&output["output"][0], [0, 255, 0]),
    ] {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(
                item["image_url"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("data:image/png;base64,")
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(
            image::load_from_memory(&bytes)
                .unwrap()
                .to_rgb8()
                .get_pixel(0, 0)
                .0,
            expected
        );
    }
    assert!(!requests[2].to_string().contains("data:image"));
    assert!(!fs::read_to_string(m3::journal_path(&env, id))
        .unwrap()
        .contains("data:image"));
    stop(process).await;
}
