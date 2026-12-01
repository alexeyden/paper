use super::*;

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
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
        result(&requests[4], "reference")["data"]["lines"][0]["text"],
        "SUPPORT_SENTINEL"
    );
    assert_eq!(result(&requests[4], "escape")["ok"], false);
    assert!(instructions(5).contains("PAPER_SKILL_BODY"));
    stop(daemon).await;
}
