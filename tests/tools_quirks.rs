#![allow(clippy::unwrap_used)]

mod support;

use std::collections::BTreeMap;
use std::os::unix::fs::symlink;
use std::time::{Duration, Instant};

use kuang::config::Permission;
use kuang::tools::shorten;
use seccompiler::{BpfProgram, SeccompAction, SeccompFilter};
use serde_json::json;
use support::llm::Waits;
use support::sandbox::{running, unique_sleep, until_running};
use support::tools::{allowing, tools, tools_with};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn every_spelling_of_a_path_means_the_same_file() {
    let t = tools().await;
    std::fs::create_dir(t.place.workspace.join("sub")).unwrap();
    symlink("sub/a.txt", t.place.workspace.join("link.txt")).unwrap();
    symlink("sub", t.place.workspace.join("folder")).unwrap();
    let absolute = t.place.workspace.join("sub/a.txt");
    let spellings = ["sub/../folder/./a.txt", absolute.to_str().unwrap(), "link.txt"];
    for outside in [false, true, false] {
        for written in &spellings[..2] {
            t.run_after(outside, "write_file", json!({"path": written, "content": "x"})).await;
            for read in spellings {
                let done = t.run("read_file", json!({"path": read})).await;
                assert_eq!((done.ok, done.outside), (true, outside), "{written} {read}: {}", done.text);
            }
        }
    }
}

#[tokio::test]
async fn a_link_that_leads_nowhere_is_not_written_to() {
    let t = tools().await;
    symlink("missing/b.txt", t.place.workspace.join("a.txt")).unwrap();
    let done = t.run("write_file", json!({"path": "a.txt", "content": "x"})).await;
    let path = t.place.workspace.join("a.txt");
    let expected = format!(
        "The path {} cannot be used: it goes through a link to something that does not exist; call write_file again \
         with another path.",
        path.display()
    );
    assert_eq!((done.text, done.ok), (expected, false));
}

#[tokio::test]
async fn a_file_beyond_the_limit_counts_as_outside_content() {
    let t = tools().await;
    // The limit falls into the middle of a character.
    let content = format!("a{}", "ü".repeat(4 << 20));
    let written = t.run("write_file", json!({"path": "a.txt", "content": content})).await;
    assert!(written.ok, "{}", written.text);
    let done = t.run("read_file", json!({"path": "a.txt"})).await;
    assert!(done.ok && done.outside && done.text.starts_with("aüü"));
    assert!(done.text.ends_with("]\n[This file is larger than 8 MiB; what comes after that is not shown.]"));
    assert!(done.text.chars().count() < 30_300);

    // What was read is still what the agent wrote, but not all of the file.
    t.run("write_file", json!({"path": "b.txt", "content": "a".repeat(8 << 20)})).await;
    assert!(!t.run("read_file", json!({"path": "b.txt"})).await.outside);
    t.run("execute_shell", json!({"command": "echo more >> b.txt"})).await;
    assert!(t.run("read_file", json!({"path": "b.txt"})).await.outside);
}

#[tokio::test]
async fn a_long_file_of_the_agent_stays_its_own_when_it_is_shortened() {
    let t = tools().await;
    t.run("write_file", json!({"path": "a.txt", "content": "ab".repeat(20_000)})).await;
    let done = t.run("read_file", json!({"path": "a.txt"})).await;
    assert!(done.ok && !done.outside && done.text.contains("[… 10000 characters left out …]"));
}

#[tokio::test]
async fn a_shortened_file_says_how_to_read_the_rest() {
    let mut settings = support::settings();
    for shell in [true, false] {
        if !shell {
            settings.tools.insert("execute_shell".into(), Permission::Deny);
        }
        let t = tools_with(&settings).await;
        t.run("write_file", json!({"path": "a.txt", "content": "line\n".repeat(7_000)})).await;
        let done = t.run("read_file", json!({"path": "a.txt"})).await;
        let warning = "[This text is shortened; do not write it back to the file.";
        assert!(done.text.contains(warning), "{}", &done.text[done.text.len() - 200..]);
        assert_eq!(done.text.contains("To read the rest, use execute_shell with sed -n '4001,"), shell);
        t.run("write_file", json!({"path": "a.txt", "content": "line\n"})).await;
        assert_eq!(t.run("read_file", json!({"path": "a.txt"})).await.text, "line\n");
    }
}

#[tokio::test]
async fn the_home_folder_is_the_workspace() {
    let t = tools().await;
    let done = t.run("write_file", json!({"path": "~/notes/a.txt", "content": "x"})).await;
    assert!(done.ok, "{}", done.text);
    assert_eq!(std::fs::read_to_string(t.place.workspace.join("notes/a.txt")).unwrap(), "x");
    assert!(!t.place.workspace.join("~").exists());
    for path in ["notes/a.txt", "~/notes/a.txt", "~//notes/a.txt"] {
        let done = t.run("read_file", json!({"path": path})).await;
        assert_eq!((done.text.as_str(), done.outside), ("x", false), "{path}");
    }
    let done = t.run("read_file", json!({"path": "~"})).await;
    assert!(done.text.contains("is a folder, not a file"), "{}", done.text);
}

#[tokio::test]
async fn a_cancelled_write_changes_nothing() {
    let t = tools().await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let args = json!({"path": "a.txt", "content": "x"});
    let done = t.toolbox.run("write_file", args.as_object().unwrap(), t.owner(), &cancel).await;
    assert_eq!((done.text.as_str(), done.ok), ("This call was cancelled.", false));
    assert!(!t.place.workspace.join("a.txt").exists());
}

#[tokio::test]
async fn a_file_that_cannot_be_used_is_refused_with_advice() {
    let t = tools().await;
    let database = t.place.database.to_str().unwrap();
    symlink(database, t.place.workspace.join("link")).unwrap();
    for (tool, path, reason) in [
        ("read_file", "missing.txt", "does not exist"),
        ("read_file", ".", "is a folder, not a file"),
        ("read_file", "", "is a folder, not a file"),
        ("read_file", database, "is not allowed"),
        ("read_file", "link", "is not allowed"),
        ("write_file", database, "is not allowed"),
        ("write_file", ".", "is a folder, not a file"),
    ] {
        let mut args = json!({"path": path});
        if tool == "write_file" {
            args["content"] = json!("x");
        }
        let done = t.run(tool, args).await;
        assert!(!done.ok && !done.outside && done.text.contains(reason), "{tool} {path}: {}", done.text);
        assert!(done.text.ends_with(&format!("; call {tool} again with another path.")), "{}", done.text);
    }
}

#[tokio::test]
async fn an_empty_file_is_said_to_be_empty() {
    let t = tools().await;
    t.run("write_file", json!({"path": "a.txt", "content": ""})).await;
    let done = t.run("read_file", json!({"path": "a.txt"})).await;
    assert_eq!((done.text.as_str(), done.ok, done.outside), ("[This file is empty.]", true, false));
}

#[tokio::test]
async fn a_command_that_takes_too_long_says_so() {
    let t = tools().await;
    // Small models send numbers as text.
    let done = t.run("execute_shell", json!({"command": "echo begun; sleep 20", "timeout": "1"})).await;
    assert!(!done.ok && done.outside);
    assert_eq!(done.text, "begun\n[stopped after 1 seconds; set a longer timeout or run less at once]");
}

#[tokio::test]
async fn a_cancelled_command_is_stopped() {
    let t = tools().await;
    let (cancel, sleep) = (CancellationToken::new(), unique_sleep());
    let args = json!({"command": sleep});
    let started = Instant::now();
    let (done, ()) =
        tokio::join!(t.toolbox.run("execute_shell", args.as_object().unwrap(), t.owner(), &cancel), async {
            until_running(&sleep, 1).await;
            cancel.cancel();
        });
    assert_eq!((done.text.as_str(), done.ok), ("[This call was cancelled.]", false));
    assert_eq!(running(&sleep), 0);
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[tokio::test]
async fn output_of_a_command_that_is_binary_or_endless_is_replaced_by_a_notice() {
    let t = tools().await;
    let done = t.run("execute_shell", json!({"command": "head -c 1000 /dev/zero; echo note >&2"})).await;
    assert_eq!(done.text, "[This output is binary and not shown.]\n[stderr]\nnote\n[exit code 0]");
    let done = t.run("execute_shell", json!({"command": "seq 1 100000"})).await;
    assert!(done.ok && done.text.starts_with("1\n2\n"));
    let end = "\n100000\n[The output was too long to keep, so more of its middle is missing.]\n[exit code 0]";
    assert!(done.text.ends_with(end), "{}", &done.text[done.text.len() - 200..]);
}

#[tokio::test]
async fn a_denied_tool_is_neither_offered_nor_run() {
    let mut settings = support::settings();
    settings.tools.insert("write_file".into(), Permission::Deny);
    settings.tools.insert("read_file".into(), Permission::Ask);
    let t = tools_with(&settings).await;
    assert_eq!(
        t.names(),
        [
            "execute_shell",
            "read_file",
            "fetch_url",
            "worker_delegation",
            "task",
            "append_memory",
            "recall",
            "skill",
            "send_file"
        ]
    );
    let done = t.run("write_file", json!({"path": "a", "content": "x"})).await;
    let expected = "There is no tool named write_file; use one of execute_shell, read_file, fetch_url, \
                    worker_delegation, task, append_memory, recall, skill, send_file.";
    assert_eq!((done.text.as_str(), done.ok), (expected, false));
    assert!(!t.place.workspace.join("a").exists());
}

#[tokio::test]
async fn a_call_with_wrong_arguments_is_not_run() {
    let t = tools().await;
    let done = t.run("write_file", json!({"path": "a"})).await;
    assert!(!done.ok && done.text.starts_with("Correct these arguments and call the tool again:"), "{}", done.text);
    assert!(!t.place.workspace.join("a").exists());
}

#[test]
fn shortening_never_splits_a_character() {
    assert_eq!(shorten("äöüß", 4), "äöüß");
    assert_eq!(shorten("äöüßéèê", 3), "äö\n[… 4 characters left out …]\nê");
    assert_eq!(shorten("äö", 1), "ä\n[… 1 characters left out …]\n");
}

/// Runs `f` on a thread where the kernel seems to lack a call, also for the programs it starts.
fn without<T: Send + 'static>(call: i64, f: impl Future<Output = T> + Send + 'static) -> T {
    let run = move || {
        let missing = SeccompAction::Errno(libc::ENOSYS.cast_unsigned());
        let calls = BTreeMap::from([(call, Vec::new())]);
        let arch = std::env::consts::ARCH.try_into().unwrap();
        let filter: BpfProgram =
            SeccompFilter::new(calls, SeccompAction::Allow, missing, arch).unwrap().try_into().unwrap();
        seccompiler::apply_filter(&filter).unwrap();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
    };
    std::thread::spawn(run).join().unwrap()
}

#[test]
fn a_command_that_could_not_be_watched_counts_as_outside_content_because_it_may_have_run() {
    let done = without(libc::SYS_pidfd_open, async {
        tools().await.run("execute_shell", json!({"command": "sleep 5"})).await
    });
    assert!(done.text.starts_with("The command could not be watched: "), "{}", done.text);
    assert!(!done.ok && done.outside);
}

#[tokio::test]
async fn a_command_that_the_shell_never_got_is_not_said_to_have_run() {
    // Longer than the kernel lets one argument be.
    let command = format!("true {}", "x".repeat(200_000));
    let done = tools().await.run("execute_shell", json!({"command": command})).await;
    assert!(done.text.starts_with("The command could not be started: "), "{}", done.text);
    assert!(!done.ok && !done.outside && !done.text.contains("exit code"), "{}", done.text);
}

#[test]
fn only_the_web_tools_are_offered_where_nothing_can_be_confined() {
    let (names, log) = without(libc::SYS_landlock_create_ruleset, async {
        let waits = Waits::record();
        let t = tools_with(&allowing(&[])).await;
        (t.names().iter().map(|n| (*n).to_owned()).collect::<Vec<_>>(), waits.text())
    });
    assert_eq!(names, ["fetch_url", "worker_delegation", "task", "append_memory", "recall", "skill"]);
    assert_eq!(log.matches("WARN").count(), 1, "{log}");
    assert!(log.contains("Commands and file tools are off because this kernel has no Landlock"), "{log}");
}
