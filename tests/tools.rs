#![allow(clippy::unwrap_used)]

mod support;

use serde_json::json;
use support::tools::tools;

#[tokio::test]
async fn a_file_written_by_the_agent_reads_back_as_its_own() {
    let t = tools().await;
    let written = t.run("write_file", json!({"path": "notes/a.txt", "content": "hello\n"})).await;
    assert!(written.ok && !written.outside, "{}", written.text);
    let read = t.run("read_file", json!({"path": "notes/a.txt"})).await;
    assert_eq!((read.text.as_str(), read.ok, read.outside), ("hello\n", true, false));
}

#[tokio::test]
async fn a_file_changed_by_a_command_counts_as_outside_content() {
    let t = tools().await;
    t.run("write_file", json!({"path": "a.txt", "content": "hello\n"})).await;
    let command = t.run("execute_shell", json!({"command": "echo more >> a.txt"})).await;
    assert!(command.ok && command.outside, "{}", command.text);
    let read = t.run("read_file", json!({"path": "a.txt"})).await;
    assert_eq!((read.text.as_str(), read.ok, read.outside), ("hello\nmore\n", true, true));
}

#[tokio::test]
async fn a_file_written_after_outside_content_counts_as_outside() {
    let t = tools().await;
    // The same content twice: what counts is the last write, not the earlier entry with this hash.
    for (outside, content) in [(true, "first"), (false, "same"), (true, "same")] {
        t.run_after(outside, "write_file", json!({"path": "a.txt", "content": content})).await;
        let read = t.run("read_file", json!({"path": "a.txt"})).await;
        assert_eq!((read.text.as_str(), read.outside), (content, outside));
    }
}

#[tokio::test]
async fn a_binary_file_is_refused_with_a_reason() {
    let t = tools().await;
    std::fs::write(t.place.workspace.join("a.bin"), [0u8, 159, 146, 150].repeat(256)).unwrap();
    let read = t.run("read_file", json!({"path": "a.bin"})).await;
    assert_eq!((read.text.as_str(), read.ok), ("This is not a text file (1024 bytes).", false));
}

#[tokio::test]
async fn long_output_keeps_its_start_and_end() {
    let t = tools().await;
    let done = t.run("execute_shell", json!({"command": "echo first; seq 100000 110000; echo last"})).await;
    assert!(done.ok);
    assert!(done.text.starts_with("first\n100000\n"), "{}", &done.text[..50]);
    assert!(done.text.contains("\n110000\nlast\n"), "{}", &done.text[done.text.len() - 50..]);
    let notice = "[… 40018 characters left out …]";
    assert!(done.text.contains(notice), "{:?}", done.text.lines().find(|l| l.contains('…')));
    assert!(done.text.chars().count() < 30_100);
}

#[tokio::test]
async fn a_failing_command_is_reported_as_failed() {
    let t = tools().await;
    let done = t.run("execute_shell", json!({"command": "echo out; echo wrong >&2; exit 3"})).await;
    assert!(!done.ok);
    assert!(done.text.contains("exit code 3"), "{}", done.text);
    assert!(done.text.contains("out\n") && done.text.contains("wrong\n"), "{}", done.text);
}
