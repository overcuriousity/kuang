#![allow(clippy::unwrap_used)]

use std::process::Command;

#[test]
fn set_password_for_an_unknown_user_says_how_to_add_one() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    let config = r#"
public_url = "https://k.example.org"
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
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kuang"));
    for (k, _) in std::env::vars() {
        if k.starts_with("KUANG__") {
            cmd.env_remove(k);
        }
    }
    cmd.env("KUANG__DATA_DIR", dir.path().join("data")).arg("--config").arg(&file);
    let out = cmd.args(["user", "set-password", "bob"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    let sentence = "There is no user named bob. Create the account with `kuang user add bob`.";
    assert!(stderr.contains(sentence), "{stderr}");
}
