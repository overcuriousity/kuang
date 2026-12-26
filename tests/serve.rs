#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const CONFIG: &str = r#"
bind = "127.0.0.1:0"
[app]
owner = "mario"
[[app.backends]]
name = "local"
provider = "openai"
base_url = "http://127.0.0.1:11434/v1"
model = "m"
[app.roles]
base = ["local"]
"#;

fn place() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(dir.path().join("etc")).unwrap();
    (dir, data)
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Runs the server until it listens or gives up, then `check`, and returns the log.
fn serve(dir: &Path, more: &str, check: impl FnOnce()) -> String {
    let file = dir.join("etc/config.toml");
    std::fs::write(&file, format!("{CONFIG}{more}")).unwrap();
    // Without `timeout`, a server that says nothing would block this test.
    let mut cmd = Command::new("timeout");
    cmd.args(["20", env!("CARGO_BIN_EXE_kuang")]).env("KUANG__DATA_DIR", dir.join("data"));
    let mut server = cmd.arg("--config").arg(&file).arg("serve").stderr(Stdio::piped()).spawn().unwrap();
    let mut log = String::new();
    for line in BufReader::new(server.stderr.take().unwrap()).lines().map_while(Result::ok) {
        log.push_str(&line);
        if line.contains("Listening on ") {
            break;
        }
    }
    check();
    let _ = Command::new("kill").arg(server.id().to_string()).stderr(Stdio::null()).status();
    server.wait().unwrap();
    log
}

#[test]
fn starting_the_server_makes_the_data_private_again() {
    let (dir, data) = place();
    let files = ["kuang.sqlite", "kuang.sqlite-wal", "kuang.sqlite-shm"].map(|name| data.join(name));
    std::fs::create_dir(&data).unwrap();
    for file in &files {
        std::fs::write(file, "").unwrap();
        set_mode(file, 0o644);
    }
    set_mode(&data, 0o755);
    let log = serve(dir.path(), "", || {
        assert_eq!(mode(&data), 0o700);
        assert_eq!(files.each_ref().map(|f| mode(f)), [0o600; 3]);
    });
    assert!(log.contains("Listening on "), "{log}");
}

#[test]
fn a_new_data_directory_is_private() {
    let (dir, data) = place();
    let log = serve(dir.path(), "", || assert_eq!(mode(&data), 0o700));
    assert!(log.contains("Listening on "), "{log}");
}

#[test]
fn a_folder_that_holds_no_data_of_kuang_keeps_its_mode() {
    let (dir, data) = place();
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("of-another-program"), "").unwrap();
    set_mode(&data, 0o755);
    let log = serve(dir.path(), "", || assert_eq!(mode(&data), 0o755));
    assert!(log.contains("Listening on "), "{log}");
}

#[test]
fn a_refused_configuration_changes_nothing() {
    let (dir, data) = place();
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("kuang.sqlite"), "").unwrap();
    set_mode(&data, 0o755);
    let log = serve(dir.path(), "[app.sandbox]\nread_paths = [\"/var\"]\n", || {});
    assert!(log.contains("app.sandbox.read_paths has /var"), "{log}");
    assert_eq!(mode(&data), 0o755);
    assert_eq!(std::fs::read(data.join("kuang.sqlite")).unwrap(), b"");
}
