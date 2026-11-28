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
        json!({"lines":[{"line":1,"text":"aaa"}],"truncated":true})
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
    assert!(read["lines"][0]["text"].as_str().unwrap().len() <= 30_000);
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
