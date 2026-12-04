use paper_core::{
    ids::ToolCallId,
    tool::{ToolCall, ToolResult},
};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

async fn call(dir: &Path, name: &str, args: Value, cancel: &CancellationToken) -> ToolResult {
    paper_tools::dispatch(
        &ToolCall {
            id: ToolCallId("tool-test".into()),
            name: name.into(),
            arguments: args.to_string(),
        },
        dir,
        cancel,
        None,
    )
    .await
}

#[tokio::test]
async fn files_are_bounded_and_replaced_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let cancel = CancellationToken::new();
    let note = cwd.join("note");
    fs::write(&note, "draft").unwrap();
    fs::set_permissions(&note, fs::Permissions::from_mode(0o640)).unwrap();
    let original = fs::metadata(&note).unwrap().ino();
    assert!(
        call(
            cwd,
            "fs.write",
            json!({"path":"note","content":"aaa\nlast\n"}),
            &cancel
        )
        .await
        .ok
    );
    let metadata = fs::metadata(&note).unwrap();
    assert_ne!(original, metadata.ino());
    assert_eq!(metadata.mode() & 0o777, 0o640);
    let duplicate = call(
        cwd,
        "fs.edit",
        json!({"path":note,"old_string":"aa","new_string":"x"}),
        &cancel,
    )
    .await;
    assert_eq!(duplicate.error.unwrap().code, "match_ambiguous");
    assert_eq!(fs::read_to_string(&note).unwrap(), "aaa\nlast\n");
    let read = call(cwd, "fs.read", json!({"path":note,"limit":1}), &cancel)
        .await
        .data
        .unwrap();
    assert_eq!(
        read,
        json!({"start_line":1,"lines":"1\taaa\n","truncated":true})
    );
    let tail = call(cwd, "fs.read", json!({"path":note,"start_line":2}), &cancel)
        .await
        .data
        .unwrap();
    assert_eq!(
        tail,
        json!({"start_line":2,"lines":"2\tlast\n","truncated":false})
    );
    assert!(
        !call(cwd, "fs.read", json!({"path":note,"start_line":0}), &cancel)
            .await
            .ok
    );
    fs::write(&note, "☃".repeat(20_000)).unwrap();
    let read = call(cwd, "fs.read", json!({"path":note}), &cancel)
        .await
        .data
        .unwrap();
    assert_eq!(read["truncated"], true);
    assert!(read["lines"].as_str().unwrap().len() <= 30_000);
}

#[tokio::test]
async fn shell_drains_caps_times_out_and_kills_the_group() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let cancel = CancellationToken::new();
    let output = call(cwd, "shell.run", json!({
        "command":"head -c 150000 /dev/zero | tr '\\000' a; head -c 150000 /dev/zero >&2; exit 7"
    }), &cancel).await;
    assert_eq!(output.error.unwrap().code, "nonzero_exit");
    let output = output.data.unwrap();
    assert_eq!(output["exit_code"], 7);
    assert_eq!(output["stdout"].as_str().unwrap().len(), 30_000);
    assert_eq!(output["truncated"], true);
    let timed = call(
        cwd,
        "shell.run",
        json!({"command":"sleep 20", "timeout":1}),
        &cancel,
    )
    .await;
    assert_eq!(timed.error.unwrap().code, "timeout");

    let job = call(
        cwd,
        "shell.run",
        json!({"command":"(sleep 1; touch escaped) & touch started; wait"}),
        &cancel,
    );
    let trigger = async {
        while !cwd.join("started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(job, trigger) })
            .await
            .unwrap();
    assert_eq!(result.error.unwrap().code, "cancelled");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!cwd.join("escaped").exists());
}

#[tokio::test]
async fn file_search_is_sorted_bounded_and_does_not_follow_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let cancel = CancellationToken::new();
    fs::create_dir(cwd.join("a")).unwrap();
    fs::write(
        cwd.join("a/notes.txt"),
        format!(
            "first\n{}needle{}\n",
            "x".repeat(40_000),
            "x".repeat(40_000)
        ),
    )
    .unwrap();
    fs::write(cwd.join("z.dat"), b"binary\0needle\n").unwrap();
    std::os::unix::fs::symlink(cwd, cwd.join("a/cycle")).unwrap();
    let list = call(cwd, "fs.list", json!({}), &cancel).await.data.unwrap();
    assert_eq!(list["directories"], json!(["a"]));
    assert_eq!(list["files"], json!(["z.dat"]));
    assert_eq!(list["symlinks"], json!([]));
    assert_eq!(list["other"], json!([]));
    let listing = call(cwd, "fs.list", json!({"path":"a"}), &cancel)
        .await
        .data
        .unwrap();
    assert_eq!(listing["symlinks"], json!(["cycle"]));
    assert_eq!(listing["files"], json!(["notes.txt"]));
    let glob = call(cwd, "fs.glob", json!({"pattern":"**/*.txt"}), &cancel)
        .await
        .data
        .unwrap();
    assert_eq!(glob["paths"], json!(["a/notes.txt"]));
    let top = call(cwd, "fs.glob", json!({"pattern":"*"}), &cancel)
        .await
        .data
        .unwrap();
    assert_eq!(top["paths"], json!(["a/", "z.dat"]));
    let grep = call(cwd, "fs.grep", json!({"query":"needle"}), &cancel)
        .await
        .data
        .unwrap();
    assert_eq!(grep["skipped"], 1);
    assert_eq!(grep["results"][0]["path"], "a/notes.txt");
    let matched = &grep["results"][0]["matches"][0];
    assert_eq!(matched["line"], 2);
    assert!(matched["text"].as_str().unwrap().contains("needle"));
    assert_eq!(matched["truncated"], true);
    fs::create_dir(cwd.join("empty")).unwrap();
    let empty = call(cwd, "fs.list", json!({"path":"empty"}), &cancel)
        .await
        .data
        .unwrap();
    assert_eq!(empty["directories"], json!([]));
    assert_eq!(empty["files"], json!([]));
    for i in 0..520 {
        fs::write(cwd.join("empty").join(format!("{:04}", 520 - i)), "").unwrap();
    }
    let capped = call(cwd, "fs.list", json!({"path":"empty"}), &cancel)
        .await
        .data
        .unwrap();
    assert_eq!(capped["files"].as_array().unwrap().len(), 500);
    assert_eq!(capped["truncated"], true);
}

#[tokio::test]
async fn web_tools_bound_responses_and_normalize_results() {
    use paper_tools::WebTools;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for _ in 0..8 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            let path = request
                .split_ascii_whitespace()
                .nth(1)
                .unwrap()
                .split('?')
                .next()
                .unwrap();
            let mut key = false;
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                key |= line.eq_ignore_ascii_case("x-subscription-token: dummy-key\r\n");
            }
            let stream = stream.get_mut();
            let body = match path {
                "/redirect" => {
                    stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                    continue;
                }
                "/html" => ("200 OK", "text/html", "<html><title>Summary</title><body><nav>noise</nav><main><h1>Result</h1><p>Safe &amp; sound</p></main></body></html>"),
                "/binary" => ("200 OK", "application/octet-stream", "binary"),
                "/missing" => ("404 Not Found", "text/plain", ""),
                "/throttle" => {
                    assert!(key);
                    ("429 Too Many Requests", "application/json", "{}")
                }
                "/malformed" => ("200 OK", "application/json", "{"),
                "/brave" => {
                    assert!(key);
                    ("200 OK", "application/json", r#"{"web":{"results":[{"title":"<b>Title</b>","description":"search &amp; find","url":"https://example.org/"}]}}"#)
                }
                "/large" => {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
                    let chunk = "x".repeat(32 * 1024);
                    for _ in 0..20 {
                        if stream.write_all(format!("{:x}\r\n{chunk}\r\n", chunk.len()).as_bytes()).await.is_err() { break; }
                    }
                    let _ = stream.write_all(b"0\r\n\r\n").await;
                    continue;
                }
                _ => unreachable!(),
            };
            let (status, mime, body) = body;
            stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        }
    });
    let cancel = CancellationToken::new();
    let web = WebTools::new(None).unwrap();
    let fetch = |path: &'static str| {
        let args = json!({"url":format!("{origin}{path}")}).to_string();
        let web = &web;
        let cancel = &cancel;
        async move { web.dispatch("web.fetch", &args, cancel).await }
    };
    let html = fetch("/redirect").await.data.unwrap();
    assert_eq!(html["title"], "Summary");
    assert_eq!(html["url"], format!("{origin}/html"));
    let markdown = html["markdown"].as_str().unwrap();
    assert!(
        markdown.contains("# Result")
            && markdown.contains("Safe & sound")
            && !markdown.contains("noise"),
        "{markdown:?}"
    );
    assert_eq!(
        fetch("/binary").await.error.unwrap().code,
        "unsupported_content"
    );
    assert_eq!(fetch("/missing").await.error.unwrap().code, "http_status");
    let large = fetch("/large").await.data.unwrap();
    assert_eq!(large["truncated"], true);
    assert!(large["markdown"].as_str().unwrap().len() <= 30_000);

    let query = r#"{"query":"test"}"#;
    assert_eq!(
        web.dispatch("web.search", query, &cancel)
            .await
            .error
            .unwrap()
            .code,
        "search_unconfigured"
    );
    for (path, key, err) in [
        ("/brave", None, Some("missing_credentials")),
        ("/throttle", Some("dummy-key"), Some("rate_limited")),
        ("/malformed", Some("dummy-key"), Some("invalid_response")),
        ("/brave", Some("dummy-key"), None),
    ] {
        let backend = WebTools::new(Some((
            format!("{origin}{path}").parse().unwrap(),
            key.map(str::to_owned),
        )))
        .unwrap();
        let result = backend.dispatch("web.search", query, &cancel).await;
        if let Some(code) = err {
            assert_eq!(result.error.unwrap().code, code);
        } else {
            assert_eq!(
                result.data.unwrap()["results"],
                json!([{"title":"Title","snippet":"search & find","url":"https://example.org/"}])
            );
        }
    }
    server.await.unwrap();
}

#[tokio::test]
async fn websocket_monitor_reconnects_and_cancel_stops_backoff() {
    use futures_util::SinkExt as _;
    use paper_core::{
        ids::MonitorId,
        monitor::{Monitor, MonitorStatus},
    };
    use paper_tools::monitor::{run, Source};
    use tokio::{net::TcpListener, sync::mpsc, time::timeout};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = Source::WebSocket(format!("ws://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        for expected in ["one", "two"] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.send(Message::Text(expected.into())).await.unwrap();
            ws.close(None).await.unwrap();
        }
        // A cancelled job must never reconnect after the second disconnect.
        timeout(Duration::from_millis(2200), listener.accept())
            .await
            .is_err()
    });
    let cancel = CancellationToken::new();
    let worker_cancel = cancel.clone();
    let (sender, mut output) = mpsc::channel(8);
    let worker = tokio::spawn(async move {
        run(
            Monitor {
                id: MonitorId("test".into()),
                version: 1,
                name: "socket".into(),
                source: None,
                progress: None,
                completion: None,
                outcome: None,
                status: MonitorStatus::Running,
                expired: None,
                exit_code: None,
                detail: None,
                dropped_bytes: 0,
                dropped_lines: 0,
            },
            source,
            Path::new("/"),
            None,
            true,
            worker_cancel,
            sender,
            tokio::sync::watch::channel(Default::default()).0,
            Default::default(),
            paper_tools::monitor::Activity::new(Default::default()),
        )
        .await
    });
    for expected in ["one", "two"] {
        let line = timeout(Duration::from_secs(4), output.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line.text, expected);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel.cancel();
    let status = timeout(Duration::from_secs(1), worker)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.status, MonitorStatus::Cancelled);
    assert!(server.await.unwrap());
}

#[tokio::test]
async fn cancelling_a_fetch_drops_an_incomplete_response() {
    use paper_tools::WebTools;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        sync::oneshot,
        time::timeout,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/slow", listener.local_addr().unwrap());
    let (sent, headers) = oneshot::channel();
    let endpoint = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        loop {
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
        }
        stream.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n").await.unwrap();
        sent.send(()).unwrap();
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(2), stream.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    });
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let fetch = tokio::spawn(async move {
        WebTools::new(None)
            .unwrap()
            .dispatch("web.fetch", &json!({"url":url}).to_string(), &token)
            .await
    });
    headers.await.unwrap();
    cancel.cancel();
    let error = timeout(Duration::from_secs(2), fetch)
        .await
        .unwrap()
        .unwrap()
        .error
        .unwrap();
    assert_eq!(error.code, "cancelled");
    endpoint.await.unwrap();
}
