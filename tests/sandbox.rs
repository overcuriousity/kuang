#![allow(clippy::unwrap_used)]

#[path = "support/sandbox.rs"]
mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use kuang::Error;
use kuang::config::SandboxSettings;
use kuang::sandbox::{Op, Unavailable, policy, unavailable, unconfinable};
use support::{place, place_with, running, text, unique_sleep, until_running};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn a_command_can_write_in_the_workspace_and_nowhere_else() {
    let p = place();
    let done = p.shell("mkdir sub other && echo hi > other/a.txt && mv other/a.txt sub && pwd && echo \"$HOME\"").await;
    assert_eq!(done.code, Some(0), "{}", text(&done.stderr));
    assert_eq!(std::fs::read_to_string(p.workspace.join("sub/a.txt")).unwrap(), "hi\n");
    let workspace = p.workspace.display();
    assert_eq!(text(&done.stdout), format!("{workspace}\n{workspace}\n"));

    for target in ["../beside.txt", "../kuang.sqlite", "../../etc/config.toml", "/var/tmp/kuang-outside.txt"] {
        assert!(p.unconfined(&format!(": >> {target}")), "{target}");
        assert_ne!(p.shell(&format!(": >> {target}")).await.code, Some(0), "{target}");
    }
    let _ = std::fs::remove_file("/var/tmp/kuang-outside.txt");
    assert!(p.unconfined("mv ../beside.txt ../moved.txt"));
    assert_ne!(p.shell("mv ../moved.txt ../beside.txt").await.code, Some(0));
    assert_ne!(p.shell("rm -f ../moved.txt").await.code, Some(0));
}

#[tokio::test]
async fn the_database_and_the_config_cannot_be_read() {
    let p = place();
    std::os::unix::fs::symlink(&p.database, p.workspace.join("link")).unwrap();
    for path in [p.database.clone(), p.config.clone(), p.workspace.join("link")] {
        let command = format!("cat '{}'", path.display());
        assert!(p.unconfined(&command));
        let done = p.shell(&command).await;
        assert_ne!(done.code, Some(0));
        assert!(done.stdout.is_empty(), "{}", text(&done.stdout));

        let done = p.op(Op::Read { path: path.clone(), max_bytes: 100 }, b"").await.unwrap();
        assert_eq!(done.code, Some(1));
        assert!(done.stdout.is_empty(), "{}", text(&done.stdout));
        assert_eq!(text(&done.stderr), format!("Access to {} is not allowed.\n", path.display()));
    }
    assert_ne!(p.shell("ls ..").await.code, Some(0));
}

#[tokio::test]
async fn the_environment_of_the_server_cannot_be_read() {
    let p = place();
    let command = format!("cat /proc/{}/environ", std::process::id());
    assert!(p.unconfined(&command));
    let done = p.shell(&command).await;
    assert_ne!(done.code, Some(0));
    assert!(done.stdout.is_empty());

    let done = p.shell("env | cut -d= -f1 | sort | tr '\\n' ' '").await;
    let names = text(&done.stdout);
    let unexpected: Vec<_> = names
        .split_whitespace()
        // The shell itself adds these.
        .filter(|n| !["PATH", "HOME", "LANG", "TERM", "TMPDIR", "PWD", "OLDPWD", "SHLVL", "_"].contains(n))
        .collect();
    assert!(unexpected.is_empty(), "{unexpected:?}");
}

#[tokio::test]
async fn a_command_cannot_signal_the_server() {
    let p = place();
    let command = format!("kill -0 {}", std::process::id());
    assert!(p.unconfined(&command));
    assert_ne!(p.shell(&command).await.code, Some(0));
}

#[tokio::test]
async fn a_process_left_in_the_background_is_gone_afterwards() {
    let p = place();
    let sleep = unique_sleep();
    let start = Instant::now();
    let done = p.shell(&format!("setsid {sleep} & (setsid sh -c '{sleep} & {sleep}' &) ; sleep 0.3; echo done")).await;
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!((done.code, text(&done.stdout).as_str()), (Some(0), "done\n"));
    assert_eq!(running(&sleep), 0);
}

#[tokio::test]
async fn a_command_that_waits_for_input_returns_at_once() {
    let start = Instant::now();
    let done = place().shell("cat").await;
    assert_eq!(done.code, Some(0));
    assert!(done.stdout.is_empty());
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_timeout_stops_the_whole_process_tree() {
    let p = place();
    let sleep = unique_sleep();
    let op = Op::Shell { command: format!("echo started; {sleep} & setsid {sleep} & (trap '' TERM; {sleep}) & wait") };
    let start = Instant::now();
    let done = p.sandbox.run(op, b"", Duration::from_secs(1), &CancellationToken::new()).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(done.timed_out);
    assert_eq!((done.code, text(&done.stdout).as_str()), (None, "started\n"));
    assert_eq!(running(&sleep), 0);
}

#[tokio::test]
async fn closing_the_control_pipe_stops_the_command() {
    let p = place();
    let sleep = unique_sleep();
    let (sandbox, command) = (p.sandbox.clone(), format!("setsid {sleep} & {sleep}"));
    let server = tokio::spawn(async move {
        let op = Op::Shell { command };
        sandbox.run(op, b"", Duration::from_secs(50), &CancellationToken::new()).await
    });
    until_running(&sleep, 2).await;
    // Dropping the call closes its end of the pipe and does nothing else, just as a crash would.
    server.abort();
    until_running(&sleep, 0).await;
}

#[tokio::test]
async fn with_the_network_off_no_tcp_or_udp_socket_opens() {
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port();
    let online = place();
    let offline = place_with(|_| SandboxSettings { network: false, ..SandboxSettings::default() });
    for kind in ["tcp", "udp"] {
        let command = format!("bash -c ': > /dev/{kind}/127.0.0.1/{port}'");
        assert_eq!(online.shell(&command).await.code, Some(0), "{kind}");
        let done = offline.shell(&command).await;
        assert_ne!(done.code, Some(0), "{kind}");
        assert!(text(&done.stderr).contains("Operation not permitted"), "{}", text(&done.stderr));
    }
    assert_eq!(offline.shell("echo still works").await.code, Some(0));
}

fn refusal(settings: &SandboxSettings, workspace: &Path, protected: &[&Path]) -> String {
    let protected: Vec<_> = protected.iter().map(|p| p.to_path_buf()).collect();
    match policy::build(settings, workspace, &protected) {
        Err(Error::Config(sentence)) => sentence,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_configured_path_above_the_data_directory_is_refused() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let data = dir.path().join("data");
    let workspace = data.join("workspace");
    for path in [dir.path(), &data, &data.join("kuang.sqlite"), Path::new("/")] {
        let settings = SandboxSettings { read_paths: vec![path.into()], ..SandboxSettings::default() };
        assert!(refusal(&settings, &workspace, &[&data]).starts_with("app.sandbox.read_paths has "));
        let settings = SandboxSettings { write_paths: vec![path.into()], ..SandboxSettings::default() };
        assert!(refusal(&settings, &workspace, &[&data]).starts_with("app.sandbox.write_paths has "));
    }
    let beside = dir.path().join("data-of-another-app");
    let settings = SandboxSettings { write_paths: vec![beside.clone()], ..SandboxSettings::default() };
    let policy = policy::build(&settings, &workspace, std::slice::from_ref(&data)).unwrap();
    assert!(policy.write.contains(&beside) && policy.write.contains(&workspace));
    assert!(!data.exists());
}

#[test]
fn a_symlink_to_a_protected_path_is_refused() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&data, &link).unwrap();
    for path in [link.clone(), link.join("not-there-yet")] {
        let settings = SandboxSettings { read_paths: vec![path], ..SandboxSettings::default() };
        assert!(refusal(&settings, &data.join("workspace"), &[&data]).contains("app.sandbox.read_paths has "));
    }
    // The protected path may be the link, too.
    let settings = SandboxSettings { read_paths: vec![data.clone()], ..SandboxSettings::default() };
    assert!(refusal(&settings, &link.join("workspace"), &[&link]).contains("app.sandbox.read_paths has "));
}

#[test]
fn as_root_the_shell_is_unavailable() {
    assert_eq!(unavailable(0, 7, false), Some(Unavailable::AsRoot));
    assert_eq!(unavailable(0, 7, true), Some(Unavailable::AsRoot));
    assert_eq!(unavailable(1000, 6, false), None);
    assert_eq!(unavailable(1000, 5, false), Some(Unavailable::OldKernel { abi: 5 }));
    assert_eq!(unavailable(1000, 5, true), None);
    assert_eq!(unavailable(1000, 1, true), None);
    assert_eq!(unavailable(1000, 0, true), Some(Unavailable::OldKernel { abi: 0 }));
}

#[test]
fn file_tools_need_the_same_kernel_as_commands_but_work_as_root() {
    for (abi, allow_weaker) in [(6, false), (5, true), (1, true)] {
        assert_eq!(unconfinable(abi, allow_weaker), None);
    }
    for (abi, allow_weaker) in [(5, false), (0, false), (0, true)] {
        assert_eq!(unconfinable(abi, allow_weaker), Some(Unavailable::OldKernel { abi }));
        assert!(unconfinable(abi, allow_weaker).unwrap().to_string().starts_with("Commands and file tools are off "));
    }
}
