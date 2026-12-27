#![allow(clippy::unwrap_used)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const CONFIG: &str = r#"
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

fn user(dir: &Path, data: &Path, args: &[&str]) -> Output {
    user_with(dir, CONFIG, data, args)
}

fn user_with(dir: &Path, config: &str, data: &Path, args: &[&str]) -> Output {
    let file = dir.join("config.toml");
    std::fs::write(&file, config).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kuang"));
    for (k, _) in std::env::vars() {
        if k.starts_with("KUANG__") {
            cmd.env_remove(k);
        }
    }
    cmd.env("KUANG__DATA_DIR", data).arg("--config").arg(&file).arg("user").args(args).output().unwrap()
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn set_password_for_an_unknown_user_says_how_to_add_one() {
    let dir = tempfile::tempdir().unwrap();
    let out = user(dir.path(), &dir.path().join("data"), &["set-password", "bob"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    let sentence = "There is no user named bob. Create the account with `kuang user add bob`.";
    assert!(stderr.contains(sentence), "{stderr}");
}

#[test]
fn a_data_directory_that_may_not_be_entered_is_named_as_such() {
    let dir = tempfile::tempdir().unwrap();
    let (outer, data) = (dir.path().join("outer"), dir.path().join("outer/data"));
    std::fs::create_dir_all(&data).unwrap();
    let folder = data.display();
    let own =
        format!("Kuang may not use the data directory {folder}; give its owner all permissions with chmod u+rwx.");
    let hidden = format!(
        "This user may not open the data directory {folder}; run the command as the user who runs the Kuang server."
    );
    for (closed, sentence) in [(&data, own), (&outer, hidden)] {
        set_mode(closed, 0o000);
        let out = user(dir.path(), &data, &["add", "bob"]);
        // Otherwise the folder could not be removed.
        set_mode(closed, 0o700);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && stderr.contains(&sentence), "{stderr}");
    }
    assert_eq!(std::fs::read_dir(&data).unwrap().count(), 0);
}

#[test]
fn accounts_can_be_managed_where_the_secrets_of_the_service_are_out_of_reach() {
    let dir = tempfile::tempdir().unwrap();
    let secret = "model = \"m\"\napi_key = \"file:///run/credentials/kuang.service/model-key\"";
    let out =
        user_with(dir.path(), &CONFIG.replace("model = \"m\"", secret), &dir.path().join("data"), &["add", "bob"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}
