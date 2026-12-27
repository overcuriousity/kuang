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

fn with_key(key: &Path) -> String {
    CONFIG.replace("model = \"m\"", &format!("model = \"m\"\napi_key = \"file://{}\"", key.display()))
}

#[test]
fn accounts_can_be_managed_where_the_secrets_of_the_service_are_out_of_reach() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    assert!(user(dir.path(), &data, &["add", "anna"]).status.success());
    let config = with_key(Path::new("/run/credentials/kuang.service/model-key"));
    let out = user_with(dir.path(), &config, &data, &["add", "bob"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// Started with sudo outside the unit, the data directory is that of root and not that of the service.
#[test]
fn no_second_database_is_created_beside_that_of_the_service() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let config = with_key(Path::new("/run/credentials/kuang.service/model-key"));
    for args in [&["add", "bob", "--admin"][..], &["set-password", "bob"]] {
        let out = user_with(dir.path(), &config, &data, args);
        let command = format!(
            "systemd-run --pty --wait -p DynamicUser=yes -p User=kuang -p StateDirectory=kuang {} --config {} user {}",
            env!("CARGO_BIN_EXE_kuang"),
            dir.path().join("config.toml").display(),
            args.join(" ")
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains(&data.display().to_string()) && stderr.contains(&command), "{stderr}");
        assert!(out.stdout.is_empty() && !data.exists());
    }
}

#[test]
fn no_database_is_created_with_a_key_of_someone_else() {
    let dir = tempfile::tempdir().unwrap();
    let (data, key) = (dir.path().join("data"), dir.path().join("key"));
    std::fs::write(&key, "k").unwrap();
    set_mode(&key, 0o000);
    let out = user_with(dir.path(), &with_key(&key), &data, &["add", "bob"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let sentence = format!(
        "{} cannot be read by this user; run the command as the user who runs the Kuang server.",
        key.display()
    );
    assert!(!out.status.success() && stderr.contains(&sentence), "{stderr}");
    assert!(!data.exists());
    set_mode(&key, 0o600);
    assert!(user_with(dir.path(), &with_key(&key), &data, &["add", "bob"]).status.success());
}

#[test]
fn every_success_names_the_data_directory() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    for args in [["add", "bob"], ["set-password", "bob"]] {
        let out = user(dir.path(), &data, &args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && stdout.contains(&format!(" in {}. ", data.display())), "{stdout}");
    }
}
