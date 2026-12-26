#![allow(clippy::unwrap_used)]

#[path = "support/sandbox.rs"]
mod support;

use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::{Duration, Instant};

use kuang::config::SandboxSettings;
use kuang::sandbox::{Finished, Op, Sandbox, policy};
use support::{Place, place, place_with, running, text, unique_sleep, until_running};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn processes_that_keep_forking_are_all_stopped() {
    let p = place();
    // Both give up by themselves after a while, so that a failing test does not harm the machine.
    let chain = "try:\n    if os.fork(): os._exit(0)\n  except OSError: pass";
    let bomb = "try: os.fork()\n  except OSError: pass";
    for (name, step) in [("chain", chain), ("bomb", bomb)] {
        let file = p.workspace.join(name);
        std::fs::write(&file, format!("import os, time\nend = time.time() + 8\nwhile time.time() < end:\n  {step}\n"))
            .unwrap();
        let line = format!("python3 {}", file.display());
        let op = Op::Shell { command: format!("ulimit -p 1000 || exit; {line}; sleep 20") };
        let start = Instant::now();
        let done = p.sandbox.run(op, b"", Duration::from_secs(1), &CancellationToken::new()).await.unwrap();
        // Otherwise it gave up before it was stopped, and this shows nothing.
        assert!(done.timed_out, "{name}: {}", text(&done.stderr));
        assert_eq!(running(&line), 0, "{name}");
        assert!(start.elapsed() < Duration::from_secs(5), "{name}");
    }
}

#[tokio::test]
async fn an_open_file_of_the_server_does_not_reach_the_command() {
    let p = place();
    let wrapper = p.workspace.join("leaky");
    let leaky = |program: &str| {
        let script = format!("#!/bin/sh\nexec 7<'{}'\nexec {program} \"$@\"\n", p.database.display());
        std::fs::write(&wrapper, script).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    leaky("/bin/sh -c 'cat <&7'");
    assert!(p.unconfined("./leaky"));

    leaky(env!("CARGO_BIN_EXE_kuang"));
    let policy = policy::build(&SandboxSettings::default(), &p.workspace, &[]).unwrap();
    let sandbox = Sandbox::new(wrapper.clone(), policy, p.workspace.clone());
    let op = Op::Shell { command: "ls /proc/self/fd; cat <&7".into() };
    let done = sandbox.run(op, b"", Duration::from_secs(20), &CancellationToken::new()).await.unwrap();
    // The fourth is the folder that ls itself reads.
    assert_eq!(text(&done.stdout), "0\n1\n2\n3\n");
    assert_ne!(done.code, Some(0));
}

#[tokio::test]
async fn a_command_cannot_reach_its_supervisor() {
    let p = place();
    assert!(p.unconfined("kill -0 $PPID"));
    for command in ["kill -9 $PPID", "kill -STOP $PPID", "cat /proc/$PPID/environ", "echo x > /proc/$PPID/fd/0"] {
        assert_ne!(p.shell(command).await.code, Some(0), "{command}");
    }
}

#[tokio::test]
async fn a_symlink_put_in_place_of_a_configured_folder_grants_nothing() {
    let p = place_with(|dir| {
        std::fs::create_dir_all(dir.join("shared/docs")).unwrap();
        SandboxSettings {
            read_paths: vec![dir.join("shared/docs")],
            write_paths: vec![dir.join("shared")],
            ..SandboxSettings::default()
        }
    });
    let swap = p.shell("cd ../../shared && rmdir docs && ln -s ../data docs").await;
    assert_eq!(swap.code, Some(0), "{}", text(&swap.stderr));
    let read = "cat ../../shared/docs/kuang.sqlite";
    assert!(p.unconfined(read));
    assert_ne!(p.shell(read).await.code, Some(0));
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn with_the_network_off_other_ways_to_a_socket_are_closed_too() {
    let script = r#"
import ctypes, mmap, os
libc = ctypes.CDLL(None, use_errno=True)
def call(number, *args):
    result = libc.syscall(ctypes.c_long(number), *map(ctypes.c_long, args))
    return "opened" if result >= 0 else os.strerror(ctypes.get_errno())
params = ctypes.create_string_buffer(120)
print("unix", call(41, 1, 1, 0))
print("netlink", call(41, 16, 3, 0))
print("high bits", call(41, 1 << 32 | 2, 1, 0))
print("x32", call(0x40000029, 2, 1, 0))
print("io_uring", call(425, 8, ctypes.addressof(params)))
if os.fork() == 0:
    # The 32-bit entry: socket(AF_INET, SOCK_STREAM, 0) through int 0x80.
    page = mmap.mmap(-1, 4096, prot=7)
    page.write(bytes.fromhex("53b867010000bb02000000b90100000031d2cd805bc3"))
    entry = ctypes.CFUNCTYPE(ctypes.c_int)(ctypes.addressof(ctypes.c_char.from_buffer(page)))
    os._exit(entry() < 0)
print("32-bit", "opened" if os.wait()[1] == 0 else "stopped")
"#;
    let settings = |network| move |_: &std::path::Path| SandboxSettings { network, ..SandboxSettings::default() };
    let mut answers = Vec::new();
    for network in [true, false] {
        let p = place_with(settings(network));
        std::fs::write(p.workspace.join("sockets.py"), script).unwrap();
        let done = p.shell("python3 -u sockets.py").await;
        assert_eq!(done.code, Some(0), "{}", text(&done.stderr));
        answers.push(text(&done.stdout));
    }
    assert!(answers[0].contains("netlink opened\nhigh bits opened\n"), "{}", answers[0]);
    // Many kernels lack the x32 calls, but there the error would be another one.
    let denied = "Operation not permitted";
    let expected =
        format!("unix opened\nnetlink {denied}\nhigh bits {denied}\nx32 {denied}\nio_uring {denied}\n32-bit stopped\n");
    assert_eq!(answers[1], expected);
}

async fn write(p: &Place, path: &str, content: &[u8]) -> Finished {
    p.op(Op::Write { path: path.into() }, content).await.unwrap()
}

#[tokio::test]
async fn a_file_is_written_whole_with_its_folders() {
    let p = place();
    // Longer than any pipe buffer.
    let content: Vec<u8> = (0..3_000_000_u32).map(|n| u8::try_from(n % 251).unwrap()).collect();
    let done = write(&p, "a/b/big.bin", &content).await;
    assert_eq!(done.code, Some(0), "{}", text(&done.stderr));
    let file = p.workspace.join("a/b/big.bin");
    assert_eq!(std::fs::read(&file).unwrap(), content);

    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o750)).unwrap();
    symlink("a/b/big.bin", p.workspace.join("link")).unwrap();
    assert_eq!(write(&p, "link", b"#!/bin/sh\n").await.code, Some(0));
    assert_eq!(std::fs::read(&file).unwrap(), b"#!/bin/sh\n");
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o750);
    assert!(p.workspace.join("link").is_symlink());
    assert_eq!(std::fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
}

#[tokio::test]
async fn a_file_outside_the_workspace_is_not_written() {
    let p = place();
    let data = p.database.parent().unwrap();
    symlink(&p.database, p.workspace.join("file")).unwrap();
    symlink(data, p.workspace.join("folder")).unwrap();
    let outside = p.database.display().to_string();
    for path in ["file", "folder/kuang.sqlite", "folder/new/x", "../new.txt", &outside] {
        let done = write(&p, path, b"x").await;
        assert_eq!(done.code, Some(1), "{path}");
        assert!(text(&done.stderr).ends_with(" is not allowed.\n"), "{path}: {}", text(&done.stderr));
    }
    assert_eq!(std::fs::read(&p.database).unwrap(), b"secret-data");
    assert_eq!(std::fs::read_dir(data).unwrap().count(), 2);
}

#[tokio::test]
async fn only_regular_files_are_read_or_replaced() {
    let p = place();
    assert!(p.unconfined("mkfifo pipe && mkdir folder"));
    let start = Instant::now();
    for (path, reason) in [("pipe", "is not a regular file."), ("folder", "is a folder, not a file.")] {
        for op in [Op::Read { path: path.into(), max_bytes: 10 }, Op::Write { path: path.into() }] {
            let done = p.op(op, b"x").await.unwrap();
            assert_eq!(done.code, Some(1));
            assert!(text(&done.stderr).contains(reason), "{}", text(&done.stderr));
        }
    }
    assert!(start.elapsed() < Duration::from_secs(5));
    let done = p.op(Op::Read { path: "nothing".into(), max_bytes: 10 }, b"").await.unwrap();
    assert!(text(&done.stderr).ends_with("/nothing does not exist.\n"));
}

#[tokio::test]
async fn a_file_is_read_up_to_the_limit_asked_for() {
    let p = place();
    let content = vec![b'x'; 300_000];
    std::fs::write(p.workspace.join("long.txt"), &content).unwrap();
    for (max_bytes, cut) in [(299_999, true), (300_000, false)] {
        let done = p.op(Op::Read { path: "long.txt".into(), max_bytes }, b"").await.unwrap();
        assert_eq!((done.code, done.cut), (Some(0), cut));
        assert_eq!(done.stdout.len() as u64, max_bytes);
    }
}

#[tokio::test]
async fn the_way_a_command_ends_is_reported() {
    let p = place();
    assert_eq!(p.shell("exit 3").await.code, Some(3));
    let done = p.shell("kill -9 $$").await;
    assert_eq!((done.code, done.timed_out), (None, false));
    let done = p.shell("echo first; head -c 300000 /dev/zero; echo last").await;
    assert!(done.cut);
    assert_eq!(done.stdout.len(), 128 * 1024);
    assert!(done.stdout.starts_with(b"first\n") && done.stdout.ends_with(b"last\n"));
}

#[tokio::test]
async fn a_cancelled_command_stops() {
    let p = place();
    let sleep = unique_sleep();
    let cancel = CancellationToken::new();
    let op = Op::Shell { command: sleep.clone() };
    let stop = async {
        until_running(&sleep, 1).await;
        cancel.cancel();
    };
    let (done, ()) = tokio::join!(p.sandbox.run(op, b"", Duration::from_secs(50), &cancel), stop);
    let done = done.unwrap();
    assert_eq!((done.code, done.timed_out), (None, false));
    assert_eq!(running(&sleep), 0);
}
