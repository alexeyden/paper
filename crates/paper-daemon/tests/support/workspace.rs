use super::*;

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[tokio::test]
async fn project_memory_survives_restart_and_stays_with_its_repository() {
    let cli = cli_binary();
    let env = Env::new();
    let nested = env.cwd.join("pkg");
    let other = env._root.path().join("unrelated");
    let linked = env._root.path().join("linked");
    let git_dir = env.cwd.join(".git");
    fs::create_dir(&nested).unwrap();
    fs::create_dir_all(other.join(".git")).unwrap();
    write(
        &linked.join(".git"),
        &format!("gitdir: {}\n", git_dir.join("worktrees/linked").display()),
    );
    write(&git_dir.join("worktrees/linked/commondir"), "../..\n");
    write(
        &git_dir.join("worktrees/linked/gitdir"),
        &format!("{}\n", linked.join(".git").display()),
    );
    let end = || Response::Stream(choice(json!({"content":"Done"}), None) + &done("stop"));
    let (url, fixture) = mock(vec![
        Response::Stream(tool(
            "save",
            "memory_save",
            json!({"text":"Use the package naming convention called TULIP."}),
        )),
        end(),
        Response::Stream(tool("read-main", "memory_read", json!({"id":2}))),
        end(),
        Response::Stream(
            choice(
                json!({"tool_calls":[
                    fragment(0, Some("foreign"), Some("memory_read"), r#"{"id":2}"#),
                    fragment(1, Some("read-other"), Some("memory_read"), r#"{"id":3}"#)
                ]}),
                None,
            ) + &done("tool_calls"),
        ),
        end(),
        Response::Stream(tool("read-linked", "memory_read", json!({"id":1}))),
        end(),
    ])
    .await;
    let daemon = env.daemon(&url).await;

    let mut command = env.command(cli);
    command.args(["--name", "decisions", "--cwd"]).arg(&nested);
    let mut terminal = interactive::pty::Pty::spawn(command, 100, 24);
    terminal.probe(b"").await;
    terminal
        .until("fresh sheet", |pty| pty.screen.text("chrome", "Ready"))
        .await;
    terminal
        .send(b"/remember Keep the project export format set to ORCHID.\r")
        .await;
    terminal
        .until("saved note", |pty| {
            pty.screen.text("chrome", "Saved project note #")
        })
        .await;
    terminal.send(b"/memory\r").await;
    terminal
        .until("listed note", |pty| {
            pty.screen
                .text("chrome", "Keep the project export format set to ORCHID.")
        })
        .await;
    terminal.send(b"\x1b").await;
    terminal
        .until("closed memory listing", |pty| {
            pty.screen.text("chrome", "Ready")
        })
        .await;
    terminal.send(b"/quit\r").await;
    interactive::verify_pty_exit(terminal).await;
    let saved_by_model = output(
        env.command(cli)
            .args([
                "--resume",
                "decisions",
                "-p",
                "Use the package naming convention called TULIP from now on.",
            ])
            .spawn()
            .unwrap(),
    )
    .await;
    assert!(saved_by_model.status.success(), "{saved_by_model:?}");
    stop(daemon).await;

    let daemon = env.daemon(&url).await;
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let linked_id =
        rpc.call("session.create", json!({"cwd":linked})).await["result"]["session_id"].clone();
    let notes = rpc
        .call("project.memory.list", json!({"session_id":linked_id}))
        .await;
    let note = &notes["result"]["notes"][0];
    assert_eq!(
        note["text"],
        "Keep the project export format set to ORCHID."
    );
    assert_eq!(
        notes["result"]["notes"][1]["text"],
        "Use the package naming convention called TULIP."
    );
    let other_id =
        rpc.call("session.create", json!({"cwd":other})).await["result"]["session_id"].clone();
    let saved = rpc
        .call(
            "project.memory.save",
            json!({"session_id":other_id,"text":"For this unrelated project use the AZURE export format."}),
        )
        .await;
    assert!(saved["result"]["id"].is_i64());
    let removed = rpc
        .call(
            "project.memory.delete",
            json!({"session_id":other_id,"id":note["id"]}),
        )
        .await;
    assert_eq!(removed["result"]["deleted"], false);

    for (name, cwd) in [
        ("recall", &env.cwd),
        ("isolated", &other),
        ("worktree", &linked),
    ] {
        let run = output(
            env.command(cli)
                .arg("--cwd")
                .arg(cwd)
                .args([
                    "--name",
                    name,
                    "-p",
                    "What did we decide about the export format?",
                ])
                .spawn()
                .unwrap(),
        )
        .await;
        assert!(run.status.success(), "{run:?}");
    }
    let requests = fixture.await.unwrap();
    assert_eq!(result(&requests[1], "save")["ok"], true);
    for (i, own, foreign) in [
        (2, "Use the package naming", "For this unrelated project"),
        (4, "For this unrelated project", "Use the package naming"),
        (6, "Keep the project export", "For this unrelated project"),
    ] {
        let context = requests[i]["messages"][0]["content"].as_str().unwrap();
        assert!(context.contains(own), "{context}");
        for marker in [foreign, "ORCHID", "AZURE", "TULIP"] {
            assert!(!context.contains(marker), "{context}");
        }
    }
    assert_eq!(
        result(&requests[3], "read-main")["data"]["text"],
        "Use the package naming convention called TULIP."
    );
    assert_eq!(result(&requests[5], "foreign")["ok"], false);
    assert_eq!(
        result(&requests[5], "read-other")["data"]["text"],
        "For this unrelated project use the AZURE export format."
    );
    assert_eq!(
        result(&requests[7], "read-linked")["data"]["text"],
        note["text"]
    );
    let removed = rpc
        .call(
            "project.memory.delete",
            json!({"session_id":linked_id,"id":note["id"]}),
        )
        .await;
    assert_eq!(removed["result"]["deleted"], true);
    let notes = rpc
        .call("project.memory.list", json!({"session_id":linked_id}))
        .await;
    assert_eq!(notes["result"]["notes"].as_array().unwrap().len(), 1);
    stop(daemon).await;
}

#[tokio::test]
async fn project_memory_auto_save_can_be_disabled() {
    let cli = cli_binary();
    let env = Env::new();
    fs::create_dir(env.cwd.join(".git")).unwrap();
    let (url, fixture) = mock(vec![
        Response::Stream(tool(
            "disabled",
            "memory_save",
            json!({"text":"This must not be stored"}),
        )),
        Response::Stream(choice(json!({"content":"Done"}), None) + &done("stop")),
    ])
    .await;
    write(&env.config.join("paper/config.toml"), &format!(
        "[providers.deepseek]\nbase_url = {url:?}\napi_key_env = 'M0_FIXTURE_KEY'\n[project_memory]\nauto_save = false\n"
    ));
    let daemon = env.command(daemon_binary()).spawn().unwrap();
    env.handshake().await;
    let run = output(
        env.command(cli)
            .args(["--name", "no-save", "-p", "Use a stable format."])
            .spawn()
            .unwrap(),
    )
    .await;
    assert!(run.status.success(), "{run:?}");
    let requests = fixture.await.unwrap();
    let tools = requests[0]["tools"].as_array().unwrap();
    assert!(tools
        .iter()
        .any(|tool| tool["function"]["name"] == "memory_read"));
    assert!(!tools
        .iter()
        .any(|tool| tool["function"]["name"] == "memory_save"));
    assert_eq!(result(&requests[1], "disabled")["ok"], false);
    let mut rpc = RpcClient::connect(&env.socket()).await;
    let notes = rpc
        .call("project.memory.list", json!({"session_id":"no-save"}))
        .await;
    assert_eq!(notes["result"]["notes"], json!([]));
    stop(daemon).await;
}

#[tokio::test]
async fn discovers_project_instructions_and_loads_skills_on_demand() {
    let env = Env::new();
    let cwd = env.cwd.join("package");
    let nested = cwd.join("src");
    let home = env._root.path().join("home");
    write(&env.cwd.join(".git"), "gitdir: fixture\n");
    write(&env.cwd.join("AGENTS.md"), "ROOT_AGENT_SENTINEL\n");
    write(&nested.join("AGENTS.md"), "NESTED_AGENT_SENTINEL\n");
    write(&nested.join("module.rs"), "fixture source\n");
    let end = || Response::Stream(choice(json!({"content":"Done"}), None) + &done("stop"));
    let (url, fixture) = mock(vec![
        end(),
        Response::Stream(tool("source", "fs_read", json!({"path":"src/module.rs"}))),
        Response::Stream(tool("load", "skill_load", json!({"name":"review"}))),
        Response::Stream(choice(json!({"tool_calls":[
            fragment(0, Some("reference"), Some("skill_read"), r#"{"name":"review","path":"docs/checks.md"}"#),
            fragment(1, Some("escape"), Some("skill_read"), r#"{"name":"review","path":"../outside.txt"}"#)
        ]}), None) + &done("tool_calls")),
        end(),
        end(),
    ]).await;
    write(
        &env.config.join("paper/config.toml"),
        &format!("[providers.deepseek]\nbase_url = {url:?}\napi_key_env = 'M0_FIXTURE_KEY'\n"),
    );
    let daemon = env
        .command(daemon_binary())
        .env("HOME", &home)
        .spawn()
        .unwrap();
    env.handshake().await;

    for (name, prompt) in [
        ("fallback", "Initial project check"),
        ("discovery", "Review the source"),
        ("manual", "/skill local-check extra details"),
    ] {
        if name == "discovery" {
            write(
                &env.cwd.join("CLAUDE.md"),
                "ROOT_CLAUDE_SENTINEL\n\n@AGENTS.md\n\n`@ignored.md`\n",
            );
            write(
                &env.cwd.join(".claude/CLAUDE.md"),
                "DOT_CLAUDE_SENTINEL\n\n@../AGENTS.md\n",
            );
            write(&env.cwd.join("CLAUDE.local.md"), "LOCAL_CLAUDE_SENTINEL\n");
            write(&env.cwd.join("ignored.md"), "IGNORED_IMPORT_SENTINEL\n");
            let project_skills = env.cwd.join(".claude/skills");
            write(&project_skills.join("review/SKILL.md"), "---\nname: review\ndescription: >-\n  Review changes\n  with project checks.\n---\nPROJECT_SKILL_BODY\nRead docs/checks.md.\n");
            write(
                &project_skills.join("review/docs/checks.md"),
                "SUPPORT_SENTINEL\n",
            );
            write(&project_skills.join("outside.txt"), "OUTSIDE_SENTINEL\n");
            write(
                &home.join(".claude/skills/review/SKILL.md"),
                "---\ndescription: SHADOWED_DESCRIPTION\n---\nSHADOWED_BODY\n",
            );
            write(
                &home.join(".claude/skills/personal/SKILL.md"),
                "---\ndescription: PERSONAL_DESCRIPTION\n---\nPERSONAL_BODY\n",
            );
            write(&env.config.join("paper/skills/local-check/SKILL.md"), "---\ndescription: PAPER_DESCRIPTION\ndisable-model-invocation: true\n---\nPAPER_SKILL_BODY\n");
        }
        let run = output(
            env.command(cli_binary())
                .arg("--cwd")
                .arg(&cwd)
                .args(["--name", name, "-p", prompt])
                .spawn()
                .unwrap(),
        )
        .await;
        assert!(run.status.success(), "{run:?}");
    }

    let mut rpc = RpcClient::connect(&env.socket()).await;
    let session = rpc
        .call("session.resolve", json!({"session_id":"discovery"}))
        .await;
    let listed = rpc
        .call("skill.list", json!({"session_id": session["result"]["id"]}))
        .await;
    assert_eq!(
        listed["result"]["skills"],
        json!([
            {"name":"local-check","description":"PAPER_DESCRIPTION"},
            {"name":"personal","description":"PERSONAL_DESCRIPTION"},
            {"name":"review","description":"Review changes with project checks."}
        ])
    );

    let requests = fixture.await.unwrap();
    let instructions = |index: usize| requests[index]["messages"][0]["content"].as_str().unwrap();
    assert!(instructions(0).contains("ROOT_AGENT_SENTINEL"));
    assert!(instructions(0).contains("fenced `mermaid` block"));
    assert!(instructions(0).contains("fenced `vplot` block"));
    assert!(instructions(0).contains("fenced `ascii` block"));
    assert!(!instructions(0).contains("NESTED_AGENT_SENTINEL"));
    let initial = instructions(1);
    for marker in [
        "ROOT_CLAUDE_SENTINEL",
        "DOT_CLAUDE_SENTINEL",
        "LOCAL_CLAUDE_SENTINEL",
        "ROOT_AGENT_SENTINEL",
        "PERSONAL_DESCRIPTION",
        "Review changes with project checks.",
    ] {
        assert!(initial.contains(marker), "{marker}");
    }
    assert_eq!(initial.matches("ROOT_AGENT_SENTINEL").count(), 1);
    for marker in [
        "NESTED_AGENT_SENTINEL",
        "IGNORED_IMPORT_SENTINEL",
        "SHADOWED_DESCRIPTION",
        "PROJECT_SKILL_BODY",
        "PAPER_DESCRIPTION",
        "PAPER_SKILL_BODY",
    ] {
        assert!(!initial.contains(marker), "{marker}");
    }
    assert!(instructions(2).contains("NESTED_AGENT_SENTINEL"));
    assert!(result(&requests[3], "load")["data"]["instructions"]
        .as_str()
        .unwrap()
        .contains("PROJECT_SKILL_BODY"));
    assert_eq!(
        result(&requests[4], "reference")["data"]["lines"],
        "1\tSUPPORT_SENTINEL\n"
    );
    assert_eq!(result(&requests[4], "escape")["ok"], false);
    assert!(instructions(5).contains("PAPER_SKILL_BODY"));
    stop(daemon).await;
}
