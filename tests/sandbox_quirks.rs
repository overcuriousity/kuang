#![allow(clippy::unwrap_used)]

#[path = "support/sandbox.rs"]
mod support;

use std::collections::BTreeMap;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::{Duration, Instant};

use kuang::Error;
use kuang::config::SandboxSettings;
use kuang::sandbox::{Finished, Op, Sandbox, policy};
use seccompiler::{BpfProgram, SeccompAction, SeccompFilter};
use support::{Place, parent, pids, place, place_with, running, text, unique_sleep, until_running};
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
    let harmless = "prlimit --pid $PPID --core=0:0";
    let write = "echo x > /proc/$PPID/fd/0";
    // The inner shell's parent is a shell too, which has /dev/null as its input.
    let inner_write = format!("sh -c '{write}' && true");
    for allowed in ["kill -0 $PPID", "cat /proc/$PPID/environ", harmless, &inner_write] {
        assert!(p.unconfined(allowed), "{allowed}");
    }
    for command in ["kill -9 $PPID", "kill -STOP $PPID", "cat /proc/$PPID/environ", harmless, write] {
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

const CALLS: &str = r#"
import ctypes, json, mmap, os, struct, sys
libc = ctypes.CDLL(None, use_errno=True)
numbers, offsets, other = json.loads(sys.argv[1]), json.loads(sys.argv[2]), int(sys.argv[3])
kept = []
def pointer(data):
    kept.append(ctypes.create_string_buffer(data, max(len(data), 128)))
    return ctypes.addressof(kept[-1])
def call(name, *args):
    result = libc.syscall(ctypes.c_long(numbers[name] + offset), *map(ctypes.c_long, args))
    return "done" if result >= 0 else os.strerror(ctypes.get_errno())
high = 1 << 32
mask = sum(1 << cpu for cpu in os.sched_getaffinity(0)).to_bytes(128, "little")
for offset in offsets:
    x32 = "x32 " if offset else ""
    for target, pid in [("other", other), ("other+high", high | other), ("self", 0), ("self+high", high)]:
        t = x32 + target
        print(t, "prlimit64:", call("prlimit64", pid, 4, pointer(bytes(16)), 0))
        print(t, "setpriority:", call("setpriority", 0, pid, 0))
        print(t, "ioprio_set:", call("ioprio_set", 1, pid, 2 << 13 | 4, 0))
        print(t, "sched_setscheduler:", call("sched_setscheduler", pid, 0, pointer(bytes(4))))
        print(t, "sched_setparam:", call("sched_setparam", pid, pointer(bytes(4))))
        print(t, "sched_setattr:", call("sched_setattr", pid, pointer(struct.pack("I", 48)), 0))
        print(t, "sched_setaffinity:", call("sched_setaffinity", pid, 128, pointer(mask)))
    print(x32 + "user setpriority:", call("setpriority", 2, 0, 0))
    # The kernel looks at the impossible class first, so this answer does not depend on the user's programs.
    print(x32 + "user ioprio_set:", call("ioprio_set", 3, 0, 7 << 13, 0))
    print(x32 + "unix socket:", call("socket", 1, 1, 0))
    print(x32 + "unix+high socket:", call("socket", high | 1, 1, 0))
    print(x32 + "inet socket:", call("socket", 2, 1, 0))
    print(x32 + "inet+high socket:", call("socket", high | 2, 2, 0))
    print(x32 + "netlink socket:", call("socket", 16, 3, 0))
    print(x32 + "unix socketpair:", call("socketpair", 1, 1, 0, pointer(b"")))
    print(x32 + "inet socketpair:", call("socketpair", 2, 1, 0, pointer(b"")))
    print(x32 + "io_uring_setup:", call("io_uring_setup", 8, pointer(b"")))
if len(offsets) > 1:
    if os.fork() == 0:
        # The 32-bit entry of x86: socket(AF_INET, SOCK_STREAM, 0) through int 0x80.
        page = mmap.mmap(-1, 4096, prot=7)
        page.write(bytes.fromhex("53b867010000bb02000000b90100000031d2cd805bc3"))
        entry = ctypes.CFUNCTYPE(ctypes.c_int)(ctypes.addressof(ctypes.c_char.from_buffer(page)))
        os._exit(entry() < 0)
    status = os.wait()[1]
    print("32-bit socket:", f"signal {os.WTERMSIG(status)}" if os.WIFSIGNALED(status) else "done" if status == 0 else "failed")
"#;

/// What each call answered, by name.
fn answers(output: &[u8]) -> BTreeMap<String, String> {
    text(output).lines().filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
}

#[tokio::test]
async fn system_calls_that_reach_other_processes_or_sockets_are_refused() {
    let numbers = serde_json::json!({
        "prlimit64": libc::SYS_prlimit64, "setpriority": libc::SYS_setpriority, "ioprio_set": libc::SYS_ioprio_set,
        "sched_setscheduler": libc::SYS_sched_setscheduler, "sched_setparam": libc::SYS_sched_setparam,
        "sched_setattr": libc::SYS_sched_setattr, "sched_setaffinity": libc::SYS_sched_setaffinity,
        "socket": libc::SYS_socket, "socketpair": libc::SYS_socketpair, "io_uring_setup": libc::SYS_io_uring_setup,
    });
    let offsets = if cfg!(target_arch = "x86_64") { "[0, 1073741824]" } else { "[0]" };
    let command = format!("python3 -u calls.py '{numbers}' '{offsets}' {}", std::process::id());
    let denied = "Operation not permitted";
    for network in [true, false] {
        let p = place_with(|_| SandboxSettings { network, ..SandboxSettings::default() });
        std::fs::write(p.workspace.join("calls.py"), CALLS).unwrap();
        let control = p.unconfined_output(&command);
        assert!(control.status.success(), "{}", text(&control.stderr));
        let control = answers(&control.stdout);
        let done = p.shell(&command).await;
        assert_eq!(done.code, Some(0), "{}", text(&done.stderr));
        let confined = answers(&done.stdout);
        assert_eq!(confined.len(), control.len());

        let mut wrong = Vec::new();
        for (name, answer) in &confined {
            let free = &control[name];
            let call = name.trim_start_matches("x32 ");
            let refused = match call {
                "32-bit socket" => {
                    // Without 32-bit support in the kernel this shows nothing.
                    if free == "done" && answer != &format!("signal {}", libc::SIGSYS) {
                        wrong.push(format!("{name}: {answer}"));
                    }
                    continue;
                }
                "unix socketpair" => false,
                "inet socket" | "inet+high socket" | "netlink socket" => !network,
                _ => !call.starts_with("self"),
            };
            // These two may fail for other reasons: a niced process of the user, or no IPv4 socket pairs.
            let must_work = !name.starts_with("x32") && !["user setpriority", "inet socketpair"].contains(&call);
            let unfiltered = if call == "user ioprio_set" { "Invalid argument" } else { "done" };
            if must_work && free != unfiltered {
                wrong.push(format!("unconfined {name}: {free}"));
            }
            if refused == (answer != denied) || (!refused && answer != free) {
                wrong.push(format!("{name}: {answer}"));
            }
        }
        assert!(wrong.is_empty(), "network {network}: {wrong:#?}");
    }
}

#[tokio::test]
async fn files_and_folders_can_be_moved_and_linked_between_folders() {
    let p = place();
    // Not mv, which copies when it may not move.
    let script = "import os
for name in ['a', 'b', 'a/folder']: os.mkdir(name)
for name in ['a/file', 'a/folder/x', 'a/linked']: open(name, 'w').close()
os.rename('a/file', 'b/file')
os.rename('a/folder', 'b/folder')
print(sorted(os.listdir('a')), sorted(os.listdir('b')))";
    std::fs::write(p.workspace.join("move.py"), script).unwrap();
    let done = p.shell("python3 move.py && ln a/linked b/linked && stat -c %h b/linked").await;
    assert_eq!(text(&done.stdout), "['linked'] ['file', 'folder']\n2\n", "{}", text(&done.stderr));

    // Out of the workspace and into it, by moving and by linking.
    std::fs::write(p.database.with_file_name("secret"), "").unwrap();
    for (from, to) in [("b/file", "../file"), ("../secret", "b/secret")] {
        let back = format!("python3 -c 'import os; os.rename(\"{to}\", \"{from}\")'");
        for command in [format!("python3 -c 'import os; os.rename(\"{from}\", \"{to}\")'"), format!("ln {from} {to}")] {
            assert_ne!(p.shell(&command).await.code, Some(0), "{command}");
            assert!(p.unconfined(&command), "{command}");
            assert!(p.unconfined(if command.starts_with("ln") { "true" } else { &back }), "{back}");
        }
    }
}

#[tokio::test]
async fn a_socket_pair_still_works() {
    let script = "import socket; a, b = socket.socketpair(); a.send(b\"hi\"); print(b.recv(2).decode())";
    let done = place().shell(&format!("python3 -c '{script}'")).await;
    assert_eq!((done.code, text(&done.stdout).as_str()), (Some(0), "hi\n"), "{}", text(&done.stderr));
}

#[tokio::test]
async fn a_unix_socket_outside_the_workspace_cannot_be_reached() {
    let p = place();
    let socket = p.database.with_file_name("sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let script = format!("import socket; socket.socket(socket.AF_UNIX).connect(\"{}\")", socket.display());
    let command = format!("python3 -c '{script}'");
    assert!(p.unconfined(&command));
    assert_ne!(p.shell(&command).await.code, Some(0));
}

fn signal(name: &str, pid: u32) {
    assert!(
        std::process::Command::new("kill").arg(format!("-{name}")).arg(pid.to_string()).status().unwrap().success()
    );
}

/// Starts the command and runs `harm` with the id of its supervisor.
async fn harmed(p: &Place, command: String, sleep: &str, harm: impl FnOnce(u32)) -> Result<Finished, Error> {
    let cancel = CancellationToken::new();
    let harm = async {
        until_running(sleep, 1).await;
        let mut pid = pids(sleep)[0];
        while !std::fs::read(format!("/proc/{pid}/cmdline")).unwrap().ends_with(b"\0sandbox-run\0") {
            pid = parent(pid);
        }
        harm(pid);
    };
    tokio::join!(p.sandbox.run(Op::Shell { command }, b"", Duration::from_secs(3), &cancel), harm).0
}

fn without_files(supervisor: u32) {
    let mut prlimit = std::process::Command::new("prlimit");
    assert!(prlimit.arg(format!("--pid={supervisor}")).arg("--nofile=0:0").status().unwrap().success());
}

#[tokio::test]
async fn a_supervisor_that_cannot_list_processes_still_stops_the_command() {
    let p = place();
    let sleep = unique_sleep();
    let result = harmed(&p, format!("{sleep} & wait"), &sleep, without_files).await;
    assert_eq!(running(&sleep), 0, "{result:?}");
    assert!(result.unwrap_err().to_string().starts_with("The command could not be watched: "));
}

#[tokio::test]
async fn a_supervisor_that_cannot_list_processes_stops_other_sessions_too() {
    let p = place();
    let sleep = unique_sleep();
    let result = harmed(&p, format!("setsid {sleep} & wait"), &sleep, without_files).await;
    assert_eq!(running(&sleep), 0, "{result:?}");
    assert!(result.unwrap_err().to_string().starts_with("The command could not be watched: "));
}

#[tokio::test]
async fn stopping_a_command_leaves_other_programs_alone() {
    let p = place();
    let (outside, other) = (unique_sleep(), unique_sleep());
    let mut program = std::process::Command::new("sleep").arg(outside.trim_start_matches("sleep ")).spawn().unwrap();
    let cancel = CancellationToken::new();
    let op = Op::Shell { command: other.clone() };
    let check = async {
        until_running(&other, 1).await;
        assert_eq!(p.shell("sleep 0.1 &").await.code, Some(0));
        let alive = (running(&outside), running(&other));
        cancel.cancel();
        alive
    };
    let (_, alive) = tokio::join!(p.sandbox.run(op, b"", Duration::from_secs(20), &cancel), check);
    program.kill().unwrap();
    program.wait().unwrap();
    assert_eq!(alive, (1, 1));
}

#[tokio::test]
async fn a_cleanup_that_takes_too_long_is_reported() {
    let p = place();
    let sleep = unique_sleep();
    let mut supervisor = 0;
    let result = harmed(&p, sleep.clone(), &sleep, |pid| {
        supervisor = pid;
        signal("STOP", pid);
    })
    .await;
    signal("CONT", supervisor);
    assert_eq!(result.unwrap_err().to_string(), LEFT_RUNNING);
    until_running(&sleep, 0).await;
}

const LEFT_RUNNING: &str = "The command could not be stopped completely, so parts of it may still be running.";

#[test]
fn a_link_into_a_folder_that_cannot_be_looked_into_is_named_as_such() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let (closed, link) = (dir.path().join("closed"), dir.path().join("link"));
    std::fs::create_dir(&closed).unwrap();
    std::fs::write(closed.join("file"), "").unwrap();
    symlink(closed.join("file"), &link).unwrap();
    let set_mode = |mode| std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap();
    let settings = SandboxSettings { read_paths: vec![link.clone()], ..SandboxSettings::default() };
    let build = || policy::build(&settings, &dir.path().join("data/workspace"), &[]).unwrap_err().to_string();

    set_mode(0o000);
    let sentence = build();
    set_mode(0o700);
    let reason = "it goes through a link into a folder that this user may not look into";
    assert_eq!(sentence, format!("The path {} cannot be used: {reason}.", link.display()));

    std::fs::remove_file(closed.join("file")).unwrap();
    assert!(build().contains("it goes through a link to something that does not exist"));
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

/// systemd does this to every service with a dynamic user, because its filter cannot look into the arguments of the
/// call.
#[test]
fn a_command_runs_where_openat2_is_missing() {
    let p = place();
    let done = std::thread::spawn(move || {
        let missing = SeccompAction::Errno(libc::ENOSYS.cast_unsigned());
        let calls = BTreeMap::from([(libc::SYS_openat2, Vec::new())]);
        let arch = std::env::consts::ARCH.try_into().unwrap();
        let filter: BpfProgram =
            SeccompFilter::new(calls, SeccompAction::Allow, missing, arch).unwrap().try_into().unwrap();
        // This holds for the thread and what it starts.
        seccompiler::apply_filter(&filter).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(p.shell("echo hi > a.txt; cat a.txt"))
    });
    let done = done.join().unwrap();
    assert_eq!(text(&done.stdout), "hi\n", "{}", text(&done.stderr));
}
