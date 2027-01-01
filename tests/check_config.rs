#![allow(clippy::unwrap_used)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use kuang::config::{Checks, DecisionSettings, Embeddings, Memory, Roles, Settings, TrustNewIdentities};

const BACKEND: &str = r#"
[[app.backends]]
name = "local"
provider = "openai"
base_url = "http://127.0.0.1:11434/v1"
model = "m"

[app.roles]
base = ["local"]
"#;

// Not in /tmp: commands can use everything there, so a data directory in it is refused.
fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir_in("/var/tmp").unwrap()
}

fn run(dir: &Path, toml: &str) -> Output {
    checked(dir, toml).output().unwrap()
}

fn checked(dir: &Path, toml: &str) -> Command {
    let file = dir.join("config.toml");
    std::fs::write(&file, toml).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kuang"));
    for (k, _) in std::env::vars() {
        if k.starts_with("KUANG__") {
            cmd.env_remove(k);
        }
    }
    cmd.env("KUANG__DATA_DIR", dir.join("data")).arg("--config").arg(&file).arg("check-config");
    cmd
}

fn config(app: &str, rest: &str) -> String {
    format!("public_url = \"https://k.example.org\"\nbind = \"127.0.0.1:9123\"\n[app]\n{app}\n{rest}")
}

fn refusal(toml: &str) -> String {
    let dir = tempdir();
    let out = run(dir.path(), toml);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stdout));
    String::from_utf8(out.stderr).unwrap()
}

fn assert_refused(toml: &str, sentence: &str) {
    let stderr = refusal(toml);
    assert!(stderr.contains(sentence), "{stderr}");
}

#[test]
fn check_config_prints_bind_and_public_url() {
    let dir = tempdir();
    let out = run(dir.path(), &config("owner = \"alice\"", BACKEND));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "bind=127.0.0.1:9123\npublic_url=https://k.example.org\n");
    assert!(!dir.path().join("data").exists());
}

#[test]
fn check_config_names_what_is_missing() {
    assert_refused(&config("", BACKEND), "Set app.owner to your username.");
}

#[test]
fn a_role_must_name_a_configured_backend() {
    let toml = config("owner = \"alice\"", &BACKEND.replace("base = [\"local\"]", "base = [\"x\"]"));
    assert_refused(&toml, "app.roles.base names x, which is not in app.backends.");
    let toml = config("owner = \"alice\"", &format!("{BACKEND}compaction = [\"y\"]\n"));
    assert_refused(&toml, "app.roles.compaction names y, which is not in app.backends.");
    let toml = config("owner = \"alice\"", &format!("{BACKEND}translation = [\"z\"]\n"));
    assert_refused(&toml, "app.roles.translation names z, which is not in app.backends.");
    let toml = config("owner = \"alice\"", &format!("{BACKEND}checks = [\"w\"]\n"));
    assert_refused(&toml, "app.roles.checks names w, which is not in app.backends.");
    let toml = config("owner = \"alice\"", &format!("{BACKEND}memory = [\"v\"]\n"));
    assert_refused(&toml, "app.roles.memory names v, which is not in app.backends.");
}

#[test]
fn an_openai_backend_needs_a_base_url() {
    let toml = config("owner = \"alice\"", &BACKEND.replace("base_url = \"http://127.0.0.1:11434/v1\"\n", ""));
    assert_refused(&toml, "Set base_url for the backend local");
}

#[test]
fn a_permission_must_name_a_known_tool() {
    let toml = config("owner = \"alice\"", &format!("{BACKEND}\n[app.tools]\nshel = \"deny\""));
    assert_refused(&toml, "app.tools names shel");
}

#[test]
fn a_model_server_and_a_base_role_are_required() {
    assert_refused(&config("owner = \"alice\"", ""), "Add a model server under app.backends.");
    let toml = config("owner = \"alice\"", &BACKEND.replace("base = [\"local\"]", "base = []"));
    assert_refused(&toml, "Set app.roles.base to the name of a backend.");
}

#[test]
fn two_backends_cannot_share_a_name() {
    let second = "[[app.backends]]\nname = \"local\"\nprovider = \"anthropic\"\nmodel = \"n\"\n";
    let toml = config("owner = \"alice\"", &format!("{second}{BACKEND}"));
    assert_refused(&toml, "app.backends has two entries named local");
}

#[test]
fn an_unknown_time_zone_is_refused() {
    let toml = config("owner = \"alice\"\ntimezone = \"Mars/Olympus\"", BACKEND);
    assert_refused(&toml, "app.timezone Mars/Olympus is not a known time zone");
}

#[test]
fn a_limit_of_zero_is_refused() {
    for key in ["rounds", "minutes", "tokens"] {
        let toml = config("owner = \"alice\"", &format!("{BACKEND}\n[app.limits]\n{key} = 0"));
        assert_refused(&toml, &format!("Set app.limits.{key} to a number above zero."));
    }
}

#[test]
fn an_unknown_setting_is_refused() {
    assert_refused(&config("owner = \"alice\"\nownr = \"x\"", BACKEND), "ownr");
}

#[test]
fn an_address_that_is_not_http_is_refused() {
    let toml = config("owner = \"alice\"", &BACKEND.replace("http://127.0.0.1:11434/v1", "localhost:11434/v1"));
    assert_refused(&toml, "base_url of the backend local must start with http:// or https://.");
    let toml = config("owner = \"alice\"", &format!("{BACKEND}\n[app.search]\nsearxng_url = \"ftp://search.lan\""));
    assert_refused(&toml, "app.search.searxng_url must start with http:// or https://.");
}

#[test]
fn a_backend_needs_a_name_and_a_model() {
    let toml = config("owner = \"alice\"", &BACKEND.replace("name = \"local\"", "name = \" \""));
    assert_refused(&toml, "Give every entry in app.backends a name.");
    let toml = config("owner = \"alice\"", &BACKEND.replace("model = \"m\"", "model = \"\""));
    assert_refused(&toml, "Set model for the backend local.");
}

#[test]
fn an_answer_must_fit_inside_the_context() {
    let with = |lines: &str| {
        config("owner = \"alice\"", &BACKEND.replace("model = \"m\"", &format!("model = \"m\"\n{lines}")))
    };
    assert_refused(&with("context_size = 0"), "Set context_size for the backend local to a number above zero.");
    for lines in ["context_size = 4096", "context_size = 2000\nmax_tokens = 2001"] {
        assert_refused(&with(lines), "Set max_tokens for the backend local below its context_size.");
    }
}

#[test]
fn a_sandbox_path_that_would_expose_the_data_directory_is_refused() {
    let toml = config("owner = \"alice\"", &format!("{BACKEND}\n[app.sandbox]\nread_paths = [\"/var\"]"));
    assert_refused(&toml, "app.sandbox.read_paths has /var, which would let commands reach ");
}

#[test]
fn a_data_directory_that_commands_could_use_is_refused() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let out = run(dir.path(), &config("owner = \"alice\"", BACKEND));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!out.status.success());
    assert!(stderr.contains("Commands can use everything in /tmp, so "), "{stderr}");
}

#[test]
fn a_sandbox_path_that_would_expose_a_secret_file_is_refused() {
    let dir = tempdir();
    let secrets = dir.path().join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    std::fs::create_dir(dir.path().join("etc")).unwrap();
    std::fs::write(secrets.join("key"), "k").unwrap();
    let sandbox = format!("[app.sandbox]\nread_paths = [\"{}\"]", secrets.display());
    let key = format!("model = \"m\"\napi_key = \"file://{}/key\"", secrets.display());
    let with_key = config("owner = \"alice\"", &format!("{}\n{sandbox}", BACKEND.replace("model = \"m\"", &key)));
    let without = config("owner = \"alice\"", &format!("{BACKEND}\n{sandbox}"));

    let etc = dir.path().join("etc");
    let check = |toml: &str, secret: Option<&str>| {
        let file = etc.join("config.toml");
        std::fs::write(&file, toml).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kuang"));
        cmd.env("KUANG__DATA_DIR", dir.path().join("data")).arg("--config").arg(&file).arg("check-config");
        if let Some(name) = secret {
            cmd.env("KUANG__APP__LANGUAGE_FILE", secrets.join(name));
        }
        let out = cmd.output().unwrap();
        (out.status.success(), String::from_utf8(out.stderr).unwrap())
    };
    let (ok, stderr) = check(&without, None);
    assert!(ok, "{stderr}");
    for (toml, secret) in [(&with_key, None), (&without, Some("key"))] {
        let (ok, stderr) = check(toml, secret);
        assert!(!ok && stderr.contains("app.sandbox.read_paths has "), "{stderr}");
    }
}

#[test]
fn accounts_that_are_made_at_sign_in_bring_a_warning() {
    let oidc = "[auth.oidc]\nissuer = \"https://id.example.org\"\nclient_id = \"kuang\"\nclient_secret = \"s\"\n";
    for auto in [false, true] {
        let dir = tempdir();
        let toml = config("owner = \"alice\"", &format!("{BACKEND}{oidc}auto_provision = {auto}\n"));
        let out = run(dir.path(), &toml);
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(out.status.success(), "{stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "bind=127.0.0.1:9123\npublic_url=https://k.example.org\n");
        let warned = stderr.contains("Warning: ") && stderr.contains("`kuang user add alice --admin`");
        assert_eq!(warned, auto, "{stderr}");
        assert_eq!(stderr.is_empty(), !auto, "{stderr}");
    }
}

#[test]
fn an_address_with_a_password_is_refused_without_repeating_it() {
    let backend = |user: &str| BACKEND.replace("127.0.0.1", &format!("{user}@127.0.0.1"));
    let search = |user: &str| format!("{BACKEND}\n[app.search]\nsearxng_url = \"http://{user}@search.lan\"");
    for user in ["me:hunter2", ":hunter2", "hunter2"] {
        let said = refusal(&config("owner = \"alice\"", &backend(user)));
        assert!(said.contains("base_url of the backend local must not have a user name or password"), "{said}");
        assert!(!said.contains("hunter2"), "{said}");
        let said = refusal(&config("owner = \"alice\"", &search(user)));
        assert!(said.contains("app.search.searxng_url must not have a user name or password"), "{said}");
        assert!(!said.contains("hunter2"), "{said}");
    }
}

#[test]
fn an_error_in_the_configuration_does_not_repeat_the_value() {
    const APP: &str = "owner = \"alice\"";
    let base = |url: &str| config(APP, &BACKEND.replace("http://127.0.0.1:11434/v1", url));
    let search = |url: &str| config(APP, &format!("{BACKEND}\n[app.search]\nsearxng_url = \"{url}\""));
    let public = |url: &str| config(APP, BACKEND).replace("https://k.example.org", url);
    let issuer = |url: &str| {
        let oidc = format!("[auth.oidc]\nissuer = \"{url}\"\nclient_id = \"kuang\"\nclient_secret = \"s\"");
        config(APP, &format!("{BACKEND}{oidc}"))
    };
    let key =
        |value: &str| config(APP, &BACKEND.replace("model = \"m\"", &format!("model = \"m\"\napi_key = {value}")));
    let mut cases = Vec::new();
    for (url, reason) in [
        ("http://me:hun#ter2@127.0.0.1:1/", "invalid port number"),
        ("http://me:hunter2@k.lan:99999/", "invalid port number"),
        ("http://me:hunter2@k lan/", "invalid international domain name"),
    ] {
        cases.push((base(url), "app.backends.base_url", reason));
        cases.push((search(url), "app.search.searxng_url", reason));
        cases.push((public(url), "public_url", reason));
        cases.push((issuer(url), "auth.oidc.issuer", reason));
    }
    let login = "must not have a user name or password";
    cases.push((public("https://me:hunter2@k.example.org"), "public_url", login));
    cases.push((issuer("https://me:hunter2@k.example.org"), "auth.oidc.issuer", login));
    for broken in ["hunter2", "\"hunter2", "\"hunter2\" x", "\"\\hunter2\""] {
        cases.push((key(broken), "line 11", "TOML"));
    }
    let hosts = format!("extra_hosts = [\"http://me:hunter2@k.lan\"]\n{}", config(APP, BACKEND));
    cases.push((hosts, "extra_hosts", "must be a bare host name"));
    let size = config(APP, &BACKEND.replace("model = \"m\"", "model = \"m\"\ncontext_size = \"hunter2 \\\" hunter2\""));
    cases.push((size, "invalid type", "expected u32"));
    let tool = config(APP, &format!("{BACKEND}\n[app.tools]\nfetch_url = \"hunter2`hunter2\""));
    cases.push((tool, "unknown variant", "`allow`, `ask`, `deny`"));
    cases.push((key("true"), "invalid type", "expected a string"));
    for (toml, setting, reason) in cases {
        let said = refusal(&toml);
        assert!(said.contains(setting) && said.contains(reason), "{setting}, {reason}: {said}");
        assert!(!said.contains("hun") && !said.contains("ter2"), "{said}");
    }
    let said = refusal(&key("4815162342"));
    assert!(said.contains("expected a string") && !said.contains("4815162342"), "{said}");
}

#[test]
fn a_profile_with_an_unknown_tool_is_refused_at_the_start() {
    let with = |rest: &str| config("owner = \"alice\"", &format!("{BACKEND}\n{rest}"));
    let toml = with("[app.profiles.reader]\ntools = [\"read_file\", \"reed\"]");
    assert_refused(&toml, "app.profiles.reader names reed, which is not a tool; use one of execute_shell,");
    let toml = with("[app.profiles.reader]\ntools = [\"read_file\", \"recall\"]");
    assert_refused(&toml, "app.profiles.reader names recall, which no worker can use; leave it out.");
    let toml = with("[app.profiles.reader]\ntools = [\"send_file\", \"read_file\"]");
    assert_refused(&toml, "app.profiles.reader names send_file, which no worker can use; leave it out.");
    let toml = with("[app.profiles.reader]\ntools = []");
    assert_refused(&toml, "Give app.profiles.reader at least one tool.");
    let toml = with("[app.profiles.reader]\ntools = [\"read_file\"]\nsecnds = 3");
    assert_refused(&toml, "secnds");
}

#[test]
fn a_setting_of_the_workers_out_of_its_range_is_refused() {
    for (key, value, sentence) in [
        ("seconds", 9, "Set app.workers.seconds to a number from 10 to 3600."),
        ("seconds", 3601, "Set app.workers.seconds to a number from 10 to 3600."),
        ("extensions", 11, "Set app.workers.extensions to a number from 0 to 10."),
        ("parallel", 0, "Set app.workers.parallel to a number from 1 to 32."),
        ("rounds", 0, "Set app.workers.rounds to a number above zero."),
    ] {
        let toml = config("owner = \"alice\"", &format!("{BACKEND}\n[app.workers]\n{key} = {value}"));
        assert_refused(&toml, sentence);
    }
}

const DECISION: &str = r#"
[app.decision]
format = "systemone"
base_url = "http://127.0.0.1:8080/v1"
model = "kev-4b"
"#;

#[test]
fn a_decision_model_is_optional_and_needs_only_its_format_address_and_model() {
    let dir = tempdir();
    let more =
        format!("{DECISION}api_key = \"k\"\nactive = true\ncontext_chars = 2000\nthresholds = {{answered = 0.7}}\n");
    for decision in [DECISION.to_owned(), DECISION.replace("systemone", "decisions"), more] {
        let checks = "[app.checks]\nanswers = false\nworkers = true\n";
        let out = run(dir.path(), &config("owner = \"alice\"", &format!("{BACKEND}{checks}{decision}")));
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
}

#[test]
fn a_decision_model_that_cannot_be_asked_is_refused() {
    for (from, to, sentence) in [
        ("http://", "ftp://", "app.decision.base_url must start with http:// or https://."),
        ("http://127.0.0.1", "localhost", "app.decision.base_url must start with http:// or https://."),
        ("\"systemone\"", "\"system_two\"", "`systemone` or `decisions`"),
        ("kev-4b", " ", "Set app.decision.model to the name of a model."),
        ("model =", "context_chars = 1999\nmodel =", "Set app.decision.context_chars to a number of at least 2000."),
        ("model =", "thresholds = {answer = 0.7}\nmodel =", "app.decision.thresholds has answer, which is no question"),
        // There the likeliest answer counts, because there are more than two.
        ("model =", "thresholds = {missed_task = 0.7}\nmodel =", "app.decision.thresholds has missed_task"),
        (
            "model =",
            "thresholds = {answered = 70}\nmodel =",
            "Set app.decision.thresholds.answered to a number from 0 to 1.",
        ),
        ("model =", "modell =", "modell"),
        ("base_url = \"http://127.0.0.1:8080/v1\"\n", "", "base_url"),
    ] {
        let toml = config("owner = \"alice\"", &format!("{BACKEND}{}", DECISION.replace(from, to)));
        assert_refused(&toml, sentence);
    }
}

#[test]
fn a_password_in_the_address_of_the_decision_model_is_refused_without_repeating_it() {
    for (address, sentence) in [
        ("http://me:hunter2@127.0.0.1", "app.decision.base_url must not have a user name or password in it"),
        ("http://hunter2@127.0.0.1", "app.decision.base_url must not have a user name or password in it"),
        ("http://me:hunter2@k.lan:99999", "app.decision.base_url is not a valid address (invalid port number)"),
    ] {
        let decision = DECISION.replace("http://127.0.0.1:8080", address);
        let said = refusal(&config("owner = \"alice\"", &format!("{BACKEND}{decision}")));
        assert!(said.contains(sentence), "{said}");
        assert!(!said.contains("hunter2"), "{said}");
    }
}

/// The example with all its settings switched on, which are comments there.
fn example() -> toml::Table {
    let is_key = |key: &str| key.chars().all(|c| c.is_ascii_lowercase() || c == '_');
    let is_setting = |text: &&str| text.starts_with('[') || text.split_once(" = ").is_some_and(|(key, _)| is_key(key));
    let text: String = include_str!("../config.example.toml")
        .lines()
        .map(|line| format!("{}\n", line.strip_prefix("# ").filter(is_setting).unwrap_or(line)))
        .collect();
    // The files of the keys are not there.
    text.replace("file://", "").parse().unwrap()
}

#[test]
fn the_example_shows_the_settings_of_the_checks_with_their_defaults() {
    let app = &example()["app"];
    let keys: Vec<&str> = app["checks"].as_table().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["answers", "correct", "learned", "workers"]);
    assert!(app["roles"].get("checks").is_some());
    let shown: Settings = app.clone().try_into().unwrap();
    assert_eq!(shown.checks, Checks::default());
    assert_eq!(shown.roles.checks, Roles::default().checks);

    let decision = app["decision"].as_table().unwrap().clone();
    let keys: Vec<&str> = decision.keys().map(String::as_str).collect();
    assert_eq!(keys, ["active", "api_key", "base_url", "context_chars", "format", "model", "thresholds"]);
    let needed = decision.into_iter().filter(|(key, _)| ["base_url", "format", "model"].contains(&key.as_str()));
    let least: DecisionSettings = needed.collect::<toml::Table>().try_into().unwrap();
    assert!(least.active);
    let shown = shown.decision.unwrap();
    assert_eq!((shown.active, shown.context_chars), (least.active, least.context_chars));
}

const EMBEDDINGS: &str = r#"
[app.memory.embeddings]
base_url = "http://127.0.0.1:8081/v1"
model = "embeddinggemma-300m"
"#;

#[test]
fn embeddings_are_optional_and_need_only_their_address_and_model() {
    let dir = tempdir();
    let more =
        "dimensions = 1\nbatch = 1\nmax_chars = 1\nmin_similarity = 0\nmerge_similarity = 1.0\napi_key = \"k\"\n";
    let nothing_shown = "[app.memory]\nshown = 0\n[app.skills]\nshown = 0\n";
    for rest in [EMBEDDINGS.to_owned(), format!("{EMBEDDINGS}{more}"), nothing_shown.to_owned()] {
        let out = run(dir.path(), &config("owner = \"alice\"", &format!("{BACKEND}{rest}")));
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
}

#[test]
fn embeddings_that_cannot_be_used_are_refused() {
    let zero = |key: &str| format!("Set app.memory.embeddings.{key} to a number above zero.");
    let range = |key: &str| format!("Set app.memory.embeddings.{key} to a number from 0 to 1.");
    let add = |line: &str| format!("{line}\nmodel =");
    for (from, to, sentence) in [
        ("http://", "ftp://".into(), "app.memory.embeddings.base_url must start with http:// or https://.".into()),
        ("embeddinggemma-300m", " ".into(), "Set app.memory.embeddings.model to the name of a model.".into()),
        ("model =", "modell =".into(), "modell".into()),
        ("base_url = \"http://127.0.0.1:8081/v1\"\n", String::new(), "base_url".into()),
        ("model =", add("dimensions = 0"), zero("dimensions")),
        ("model =", add("batch = 0"), zero("batch")),
        ("model =", add("max_chars = 0"), zero("max_chars")),
        ("model =", add("min_similarity = 1.1"), range("min_similarity")),
        ("model =", add("merge_similarity = -0.1"), range("merge_similarity")),
        ("model =", add("merge_similarity = nan"), range("merge_similarity")),
    ] {
        let toml = config("owner = \"alice\"", &format!("{BACKEND}{}", EMBEDDINGS.replace(from, &to)));
        assert_refused(&toml, &sentence);
    }
    for section in ["memory", "skills"] {
        let toml = config("owner = \"alice\"", &format!("{BACKEND}\n[app.{section}]\nshwn = 3"));
        assert_refused(&toml, "shwn");
    }
}

#[test]
fn a_password_in_the_address_of_the_embeddings_is_refused_without_repeating_it() {
    for (address, sentence) in [
        ("http://me:hunter2@127.0.0.1", "app.memory.embeddings.base_url must not have a user name or password in it"),
        ("http://me:hunter2@k.lan:99999", "app.memory.embeddings.base_url is not a valid address"),
    ] {
        let embeddings = EMBEDDINGS.replace("http://127.0.0.1:8081", address);
        let said = refusal(&config("owner = \"alice\"", &format!("{BACKEND}{embeddings}")));
        assert!(said.contains(sentence), "{said}");
        assert!(!said.contains("hunter2"), "{said}");
    }
}

#[test]
fn the_example_shows_the_settings_of_memory_and_skills_with_their_defaults() {
    let app = &example()["app"];
    let keys = |table: &toml::Value| table.as_table().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&app["memory"]), ["embeddings", "enabled", "harvest", "merge", "shown"]);
    assert_eq!(keys(&app["skills"]), ["draft", "enabled", "shown"]);
    assert!(app["roles"].get("memory").is_some());
    let shown: Settings = app.clone().try_into().unwrap();
    let usual = Settings::default();
    let plain = |memory: &Memory| (memory.enabled, memory.shown, memory.harvest, memory.merge);
    assert_eq!(plain(&shown.memory), plain(&usual.memory));
    assert_eq!(shown.skills, usual.skills);
    assert_eq!(shown.roles.memory, usual.roles.memory);

    let embeddings = app["memory"]["embeddings"].as_table().unwrap().clone();
    let expected = [
        "api_key",
        "base_url",
        "batch",
        "dimensions",
        "document_prefix",
        "max_chars",
        "merge_similarity",
        "min_similarity",
        "model",
        "query_prefix",
    ];
    assert_eq!(embeddings.keys().collect::<Vec<_>>(), expected);
    let needed = embeddings.into_iter().filter(|(key, _)| ["base_url", "model"].contains(&key.as_str()));
    let least: Embeddings = needed.collect::<toml::Table>().try_into().unwrap();
    let shown = shown.memory.embeddings.unwrap();
    let defaults = |e: &Embeddings| (e.batch, e.max_chars, e.min_similarity, e.merge_similarity);
    assert_eq!(defaults(&shown), defaults(&least));
}

#[test]
fn the_example_shows_the_settings_of_the_night_with_their_defaults() {
    let app = &example()["app"];
    let keys: Vec<&str> = app["evolution"].as_table().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["dream_requests", "dreams", "enabled", "night"]);
    let shown: Settings = app.clone().try_into().unwrap();
    assert_eq!(shown.evolution, Settings::default().evolution);
}

#[test]
fn a_night_is_two_different_times_of_a_day() {
    let dir = tempdir();
    let fine =
        config("owner = \"alice\"", &format!("{BACKEND}[app.evolution]\nenabled = false\nnight = \"22:30-04:00\"\n"));
    assert!(run(dir.path(), &fine).status.success());
    for night in ["01:00-01:00", "1-6", "01:00", "24:00-06:00"] {
        let toml = config("owner = \"alice\"", &format!("{BACKEND}[app.evolution]\nnight = \"{night}\"\n"));
        assert_refused(&toml, "app.evolution.night is not two different times of a day; write it as 01:00-06:00");
    }
    // What only tests set is no setting.
    let toml = config("owner = \"alice\"", &format!("{BACKEND}[app.evolution]\nhousekeeping = false\n"));
    assert_refused(&toml, "housekeeping");
}

#[test]
fn a_night_has_at_most_50_requests_for_dreams() {
    let dir = tempdir();
    let with = |settings: &str| config("owner = \"alice\"", &format!("{BACKEND}[app.evolution]\n{settings}\n"));
    for fine in ["dreams = false", "dream_requests = 0", "dream_requests = 50"] {
        assert!(run(dir.path(), &with(fine)).status.success(), "{fine}");
    }
    let sentence = "Set app.evolution.dream_requests to a number from 0 to 50.";
    assert_refused(&with("dream_requests = 51"), sentence);
}

const MATRIX: &str = r#"
[app.matrix]
homeserver = "https://matrix.example.org"
user_id = "@kuang:example.org"
owners = ["@alice:example.org"]
"#;

const SIGNAL: &str = r#"
[app.signal]
account = "+4915112345678"
owners = ["+4915187654321", "0a1b2c3d-0000-4000-8000-00000000000f"]
"#;

const TRANSCRIPTION: &str = r#"
[app.transcription]
base_url = "http://127.0.0.1:8082/v1"
model = "whisper-1"
"#;

fn assert_each_refused(section: &str, cases: &[(&str, &str, &str)]) {
    for (from, to, sentence) in cases {
        assert!(section.contains(from), "{from}");
        assert_refused(&config("owner = \"alice\"", &format!("{BACKEND}{}", section.replace(from, to))), sentence);
    }
}

#[test]
fn a_messenger_needs_only_its_account_and_an_owner() {
    let dir = tempdir();
    // Nothing listens there.
    let matrix = MATRIX.replace("https://matrix.example.org", "http://127.0.0.1:1");
    let out = run(dir.path(), &config("owner = \"alice\"", &format!("{BACKEND}{matrix}{SIGNAL}{TRANSCRIPTION}")));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// The lines of a check that passes, each without `Warning: `.
fn warnings(dir: &Path, app: &str) -> Vec<String> {
    warnings_of(&mut checked(dir, &config("owner = \"alice\"", &format!("{BACKEND}{app}"))))
}

fn warnings_of(command: &mut Command) -> Vec<String> {
    let out = command.output().unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{said}");
    assert!(String::from_utf8(out.stdout).unwrap().starts_with("bind="));
    said.lines().map(|line| line.strip_prefix("Warning: ").unwrap_or_else(|| panic!("{said}")).to_owned()).collect()
}

/// One that only knows its version and notes how it was called.
fn signal_cli(dir: &Path, says: &str) -> String {
    let program = dir.join("signal-cli");
    let script = format!("#!/bin/sh\necho \"$*\" >>'{}'\n{says}\n", dir.join("calls").display());
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    SIGNAL.replace("[app.signal]", &format!("[app.signal]\ncommand = \"{}\"", program.display()))
}

fn register(dir: &Path, is_registered: bool) {
    let folder = dir.join("data/signal/data");
    std::fs::create_dir_all(&folder).unwrap();
    let accounts =
        r#"{"accounts":[{"path":"123","environment":"LIVE","number":"+4915112345678","uuid":null}],"version":2}"#;
    std::fs::write(folder.join("accounts.json"), accounts).unwrap();
    std::fs::write(folder.join("123"), format!("{{\"registered\":{is_registered}}}")).unwrap();
}

#[test]
fn check_config_looks_for_signal_cli_and_its_account() {
    let dir = tempdir();
    let missing = SIGNAL.replace("[app.signal]", "[app.signal]\ncommand = \"no-signal-cli\"");
    let unregistered = format!(
        "The number +4915112345678 is not registered with signal-cli; register it with `signal-cli --config {} -a \
         +4915112345678 register`. The README has more.",
        dir.path().join("data/signal").display()
    );
    let found = warnings(dir.path(), &missing);
    let not_found = "The program no-signal-cli was not found; install signal-cli 0.14.9 or later, or set \
                     app.signal.command to its path.";
    assert_eq!(found, [not_found.to_owned(), unregistered.replace("`signal-cli", "`no-signal-cli")]);

    let app = signal_cli(dir.path(), "echo signal-cli 0.14.8");
    let program = dir.path().join("signal-cli").display().to_string();
    let unregistered = unregistered.replace("`signal-cli", &format!("`{program}"));
    let old = "signal-cli 0.14.8 is too old; install version 0.14.9 or later.".to_owned();
    assert_eq!(warnings(dir.path(), &app), [old, unregistered.clone()]);
    assert!(!dir.path().join("data").exists());

    register(dir.path(), false);
    let app = signal_cli(dir.path(), "echo signal-cli 0.14.11");
    assert_eq!(warnings(dir.path(), &app), [unregistered]);
    register(dir.path(), true);
    assert_eq!(warnings(dir.path(), &app), Vec::<String>::new());
    let app = signal_cli(dir.path(), "echo no java >&2; exit 1");
    assert_eq!(
        warnings(dir.path(), &app),
        [format!("{program} --version does not work; start it by hand to see why.")]
    );
    let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
    assert!(calls.lines().all(|call| call == "--version"), "{calls}");
}

#[test]
fn check_config_says_where_signal_cli_must_not_be() {
    let dir = tempdir();
    register(dir.path(), true);
    let workspace = dir.path().join("data/workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let app = signal_cli(&workspace, "echo signal-cli 0.14.11");
    let program = workspace.join("signal-cli");
    let changeable = format!(
        "Commands of the agent can change {}, which Kuang runs outside of the sandbox; move it, such as into /opt.",
        program.display()
    );
    assert_eq!(warnings(dir.path(), &app), std::slice::from_ref(&changeable));
    // By a link too, and by one that commands can point elsewhere.
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&program, &link).unwrap();
    let by = |link: &Path| SIGNAL.replace("[app.signal]", &format!("[app.signal]\ncommand = \"{}\"", link.display()));
    assert_eq!(warnings(dir.path(), &by(&link)), std::slice::from_ref(&changeable));
    signal_cli(dir.path(), "echo signal-cli 0.14.11");
    let open = workspace.join("link");
    std::os::unix::fs::symlink(dir.path().join("signal-cli"), &open).unwrap();
    let of_link = changeable.replace("workspace/signal-cli", "workspace/link");
    assert_eq!(warnings(dir.path(), &by(&open)), std::slice::from_ref(&of_link));
    let (start, end) = (dir.path().join("start"), dir.path().join("end"));
    std::os::unix::fs::symlink(&open, &start).unwrap();
    std::os::unix::fs::symlink(&start, &end).unwrap();
    assert_eq!(warnings(dir.path(), &by(&end)), [of_link]);

    let app = SIGNAL.replace("[app.signal]", "[app.signal]\ncommand = \"/home/you/signal-cli\"");
    let mut service = checked(dir.path(), &config("owner = \"alice\"", &format!("{BACKEND}{app}")));
    let hidden = "The service cannot see /home/you/signal-cli, because it is in a home directory; move it, such as into \
                  /opt.";
    assert_eq!(warnings_of(service.env("STATE_DIRECTORY", dir.path().join("data"))), [hidden]);
}

#[test]
fn in_the_unit_its_own_environment_counts() {
    let dir = tempdir();
    register(dir.path(), true);
    signal_cli(dir.path(), "echo signal-cli 0.14.11; echo \"$JAVA_HOME\" >\"$0\".java");
    let app = SIGNAL.replace("[app.signal]", "[app.signal]\ncommand = \"signal-cli\"");
    let mut service = checked(dir.path(), &config("owner = \"alice\"", &format!("{BACKEND}{app}")));
    let path = format!("{}:/usr/bin:/bin", dir.path().display());
    service.env("STATE_DIRECTORY", dir.path().join("data")).env("PATH", path).env("JAVA_HOME", "/opt/java");
    assert_eq!(warnings_of(&mut service), Vec::<String>::new());
    assert_eq!(std::fs::read_to_string(dir.path().join("signal-cli.java")).unwrap(), "/opt/java\n");
}

#[test]
fn check_config_changes_nothing_and_says_what_it_cannot_read() {
    let dir = tempdir();
    let app = signal_cli(dir.path(), "echo signal-cli 0.14.11; stat -c '%n %a' \"$TMPDIR\" >\"$0\".tmp");
    register(dir.path(), true);
    assert_eq!(warnings(dir.path(), &app), Vec::<String>::new());
    let folder = dir.path().join("data/signal");
    let unpacked = std::fs::read_to_string(dir.path().join("signal-cli.tmp")).unwrap();
    // The service, or a command of its agent, could change what is unpacked in a folder of its own.
    let (place, mode) = unpacked.trim_end().split_once(' ').unwrap();
    assert_eq!(mode, "700");
    assert_ne!(Path::new(place), folder.join("tmp"));
    assert!(!Path::new(place).exists() && !folder.join("tmp").exists());

    std::fs::write(folder.join("data/accounts.json"), "{").unwrap();
    let unknown = format!(
        "Whether +4915112345678 is registered with signal-cli could not be checked, because its files in {} cannot be \
         read.",
        folder.display()
    );
    assert_eq!(warnings(dir.path(), &app), [unknown]);
}

#[test]
#[cfg(feature = "matrix")]
fn check_config_wants_a_password_or_a_session_for_matrix() {
    let dir = tempdir();
    // Nothing listens there.
    let matrix = MATRIX.replace("https://matrix.example.org", "http://127.0.0.1:1");
    let sentence = "Kuang has to sign in to Matrix; set app.matrix.password. Later the saved session is enough.";
    let has = |app: &str| warnings(dir.path(), app).iter().any(|line| line == sentence);
    assert!(has(&matrix) && !has(&format!("{matrix}password = \"pw\"\n")));
    std::fs::create_dir_all(dir.path().join("data/matrix")).unwrap();
    std::fs::write(dir.path().join("data/matrix/session.json"), "{}").unwrap();
    assert!(!has(&matrix));
}

#[tokio::test]
#[cfg(feature = "matrix")]
async fn check_config_asks_the_homeserver_without_signing_in() {
    use std::io::{Read, Write};
    let dir = tempdir();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let app = MATRIX.replace("https://matrix.example.org", &address) + "password = \"pw\"\n";
    let answers = [
        ("200 OK", r#"{"versions":["v1.11"]}"#),
        ("404 Not Found", "nothing"),
        ("200 OK", "<html>"),
        ("302 Found\r\nLocation: https://matrix.example.org", ""),
    ];
    let count = answers.len();
    let server = std::thread::spawn(move || {
        answers.map(|(status, body)| {
            let mut stream = listener.accept().unwrap().0;
            let mut request = [0; 4096];
            let length = stream.read(&mut request).unwrap();
            let answer =
                format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.write_all(answer.as_bytes()).unwrap();
            String::from_utf8_lossy(&request[..length]).into_owned()
        })
    });
    let not_one = format!("{address} does not answer as a homeserver of Matrix does; check app.matrix.homeserver.");
    assert_eq!(warnings(dir.path(), &app), Vec::<String>::new());
    for _ in 1..count {
        assert_eq!(warnings(dir.path(), &app), std::slice::from_ref(&not_one));
    }
    for request in server.join().unwrap() {
        assert!(request.starts_with("GET /_matrix/client/versions HTTP/1.1\r\n"), "{request}");
        assert!(!request.to_lowercase().contains("authorization") && !request.contains("kuang"), "{request}");
    }
    let gone =
        format!("The homeserver {address} cannot be reached; check app.matrix.homeserver and the connection to it.");
    assert_eq!(warnings(dir.path(), &app), [gone]);
}

#[test]
fn check_config_looks_for_the_program_that_converts_recordings() {
    let is_there = ["/usr/local/bin", "/usr/bin", "/bin"].iter().any(|dir| Path::new(dir).join("ffmpeg").exists());
    let found = warnings(tempdir().path(), TRANSCRIPTION);
    let missing = "The program ffmpeg was not found, so recordings are sent to the server as they have come, and not \
                   every server can read them.";
    assert_eq!(found, if is_there { vec![] } else { vec![missing.to_owned()] });
}

#[test]
fn a_messenger_without_an_owner_is_refused() {
    let nobody = "Add your own Matrix ID to app.matrix.owners, or nobody can write to Kuang there.";
    let owners = "owners = [\"@alice:example.org\"]";
    assert_each_refused(MATRIX, &[(owners, "owners = []", nobody), (owners, "", nobody)]);
    let nobody = "Add your own number or ACI to app.signal.owners, or nobody can write to Kuang there.";
    let owners = "owners = [\"+4915187654321\", \"0a1b2c3d-0000-4000-8000-00000000000f\"]";
    assert_each_refused(SIGNAL, &[(owners, "owners = []", nobody), (owners, "", nobody)]);
}

#[test]
fn a_messenger_that_cannot_be_used_is_refused() {
    let no_id = "app.matrix.owners has alice, which is not a Matrix ID";
    assert_each_refused(
        MATRIX,
        &[
            ("https://", "ftp://", "app.matrix.homeserver must start with http:// or https://."),
            ("https://", "https://me:hunter2@", "app.matrix.homeserver must not have a user name or password in it"),
            ("@kuang:example.org", "kuang", "Set app.matrix.user_id to the Matrix ID of Kuang"),
            ("@alice:example.org", "alice", no_id),
            ("owners =", "guests = [\"@bob\"]\nowners =", "app.matrix.guests has @bob, which is not a Matrix ID"),
            ("@alice", "@Alice", "app.matrix.owners has @Alice:example.org, which has capital letters"),
            ("@kuang:example", "@kuang:Example", "Set app.matrix.user_id to the Matrix ID of Kuang in small letters"),
            ("@alice", "@kuang", "app.matrix.owners has the account of Kuang itself; it is not to answer itself."),
            (
                "owners =",
                "guests = [\"@kuang:example.org\"]\nowners =",
                "app.matrix.guests has the account of Kuang itself",
            ),
            ("owners =", "groups = [\"#all:example.org\"]\nowners =", "app.matrix.groups has #all:example.org"),
            ("owners =", "ownrs = []\nowners =", "ownrs"),
        ],
    );
    assert_each_refused(
        SIGNAL,
        &[
            ("+4915112345678", "015112345678", "Set app.signal.account to the number of Kuang"),
            ("+4915187654321", "+49 151 87654321", "app.signal.owners has +49 151 87654321, which is neither"),
            ("0a1b2c3d", "0A1B2C3D", "nor an ACI in small letters"),
            ("+4915187654321", "+4915112345678", "app.signal.owners has the account of Kuang itself; it is not to"),
            ("owners =", "command = \"\"\nowners =", "Set app.signal.command to the program signal-cli."),
            ("owners =", "groups = [\"\"]\nowners =", "app.signal.groups has an empty entry"),
            ("owners =", "trust_new_identities = \"never\"\nowners =", "on-first-use"),
        ],
    );
    assert_each_refused(
        TRANSCRIPTION,
        &[
            ("http://", "ftp://", "app.transcription.base_url must start with http:// or https://."),
            ("http://", "http://me:hunter2@", "app.transcription.base_url must not have a user name or password"),
            ("whisper-1", " ", "Set app.transcription.model to the name of a model."),
            ("model =", "max_minutes = 0\nmodel =", "Set app.transcription.max_minutes to a number from 1 to 120."),
            ("model =", "max_minutes = 121\nmodel =", "Set app.transcription.max_minutes to a number from 1 to 120."),
        ],
    );
}

#[test]
fn the_account_of_the_guests_cannot_be_the_owner() {
    assert_refused(&config("owner = \"(Guests)\"", BACKEND), "app.owner cannot be (guests)");
}

#[test]
fn the_example_shows_the_settings_of_the_messengers_with_their_defaults() {
    let app = &example()["app"];
    let keys = |name: &str| app[name].as_table().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys("matrix"), ["groups", "guests", "homeserver", "owners", "password", "user_id"]);
    assert_eq!(keys("signal"), ["account", "command", "groups", "guests", "owners", "trust_new_identities"]);
    assert_eq!(keys("transcription"), ["api_key", "base_url", "language", "max_minutes", "model"]);
    let shown: Settings = app.clone().try_into().unwrap();
    shown.validate().unwrap();
    let least: Settings = toml::from_str(&format!("{MATRIX}{SIGNAL}{TRANSCRIPTION}").replace("[app.", "[")).unwrap();
    let signal = |settings: &Settings| {
        let signal = settings.signal.clone().unwrap();
        (signal.command, signal.guests, signal.groups, signal.trust_new_identities)
    };
    assert_eq!(signal(&shown), signal(&least));
    assert_eq!(signal(&least).3, TrustNewIdentities::OnFirstUse);
    let matrix = |settings: &Settings| settings.matrix.clone().map(|matrix| (matrix.guests, matrix.groups));
    assert_eq!(matrix(&shown), matrix(&least));
    let minutes = |settings: &Settings| settings.transcription.as_ref().map(|t| t.max_minutes);
    assert_eq!((minutes(&shown), minutes(&least)), (Some(30), Some(30)));
}
