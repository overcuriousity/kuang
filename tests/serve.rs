#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

#[test]
fn starting_the_server_makes_the_data_private_again() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let file = dir.path().join("etc/config.toml");
    let data = dir.path().join("data");
    std::fs::create_dir(dir.path().join("etc")).unwrap();
    let config = r#"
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
    std::fs::write(&file, config).unwrap();
    // Without `timeout`, a server that says nothing would block this test.
    let mut cmd = Command::new("timeout");
    cmd.args(["20", env!("CARGO_BIN_EXE_kuang")]).env("KUANG__DATA_DIR", &data).arg("--config").arg(&file).arg("serve");

    std::fs::create_dir(&data).unwrap();
    let files = ["kuang.sqlite", "kuang.sqlite-wal", "kuang.sqlite-shm"].map(|name| data.join(name));
    let open = |path: &std::path::Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    for file in &files {
        std::fs::write(file, "").unwrap();
        open(file, 0o644);
    }
    open(&data, 0o755);

    let mut server = cmd.stderr(Stdio::piped()).spawn().unwrap();
    let mut log = String::new();
    for line in BufReader::new(server.stderr.take().unwrap()).lines().map_while(Result::ok) {
        log.push_str(&line);
        if line.contains("Listening on ") {
            break;
        }
    }
    let mode = |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let modes: Vec<_> = files.iter().map(|f| mode(f)).collect();
    let data_mode = mode(&data);
    Command::new("kill").arg(server.id().to_string()).status().unwrap();
    server.wait().unwrap();
    assert!(log.contains("Listening on "), "{log}");
    assert_eq!(data_mode, 0o700);
    assert_eq!(modes, [0o600; 3]);
}
