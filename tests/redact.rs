#![allow(clippy::unwrap_used, clippy::expect_used)]

use kuang::config::{BackendConfig, Provider, Settings, secrets};
use kuang::tools::redact::Redactor;
use oc_kit::config::{OcConfig, OidcConfig, Secret};

fn redactor(secrets: &[&str]) -> Redactor {
    Redactor::new(secrets.iter().map(|s| (*s).to_owned()))
}

fn streamed(redactor: &Redactor, deltas: &[&str]) -> Vec<String> {
    let mut stream = redactor.stream();
    let mut out: Vec<String> = deltas.iter().map(|d| stream.push(d)).collect();
    out.push(stream.finish());
    out
}

fn settings_with_keys(keys: &[&str]) -> Settings {
    let backends = keys
        .iter()
        .enumerate()
        .map(|(i, key)| BackendConfig {
            name: format!("b{i}"),
            provider: Provider::Anthropic,
            base_url: None,
            api_key: Some(Secret::new(*key)),
            model: "m".into(),
            context_size: 32768,
            max_tokens: 4096,
            reasoning: false,
            images: false,
            allowance: None,
        })
        .collect();
    Settings { backends, ..Settings::default() }
}

#[test]
fn a_known_secret_is_replaced() {
    let text = redactor(&["sk-abcdefghijklmnop"]).clean("The key is sk-abcdefghijklmnop okay");
    assert_eq!(text, "The key is [API-KEY-REDACTED] okay");
}

#[test]
fn text_without_a_secret_is_left_alone() {
    assert_eq!(redactor(&["sk-abcdefghijklmnop"]).clean("Nothing sensitive here."), "Nothing sensitive here.");
}

#[test]
fn overlapping_secrets_never_leave_a_tail() {
    let text = redactor(&["sk-abcdefgh", "sk-abcdefghijklmnop"]).clean("key sk-abcdefghijklmnop end");
    assert_eq!(text, "key [API-KEY-REDACTED] end");
}

#[test]
fn secrets_that_cross_each_other_are_covered_whole() {
    let redactor = redactor(&["abcdefgh12", "gh12345678"]);
    assert_eq!(redactor.clean("x abcdefgh12345678 y"), "x [API-KEY-REDACTED] y");
    assert_eq!(streamed(&redactor, &["x abcdefgh12", "345678 y"]).concat(), "x [API-KEY-REDACTED] y");
}

#[test]
fn nothing_is_replaced_when_no_secret_is_configured() {
    assert_eq!(redactor(&[]).clean("sk-abcdefghijklmnop"), "sk-abcdefghijklmnop");
}

#[test]
fn empty_text_stays_empty() {
    assert_eq!(redactor(&["sk-abcdefghijklmnop"]).clean(""), "");
}

#[test]
fn every_configured_key_is_redacted() {
    let settings = settings_with_keys(&["backend-key-123456", "second-key-123456"]);
    let mut cfg = OcConfig::default();
    cfg.auth.oidc = Some(OidcConfig {
        issuer: "https://id.example.org".into(),
        client_id: "kuang".into(),
        client_secret: Secret::new("oidc-secret-123456"),
        scopes: Vec::new(),
        auto_provision: false,
        display_name: "SSO".into(),
    });
    let redactor = Redactor::new(secrets(&cfg, &settings));
    for secret in ["backend-key-123456", "second-key-123456", "oidc-secret-123456"] {
        assert_eq!(redactor.clean(secret), "[API-KEY-REDACTED]");
    }
}

#[test]
fn short_and_placeholder_keys_are_not_redacted() {
    let settings = settings_with_keys(&["short", "none", "whisper-1", "llama-server"]);
    let redactor = Redactor::new(secrets(&OcConfig::default(), &settings));
    let text = "short none whisper-1 llama-server";
    assert_eq!(redactor.clean(text), text);
}

#[test]
fn an_empty_configuration_has_no_secrets() {
    assert!(secrets(&OcConfig::default(), &Settings::default()).is_empty());
}

#[test]
fn a_secret_escaped_in_json_is_replaced() {
    let secret = r#"pa"ss\wo/rd-123"#;
    let redactor = redactor(&[secret]);
    let json = serde_json::to_string(secret).unwrap();
    for text in [json.clone(), json.replace('/', "\\/")] {
        assert_eq!(redactor.clean(&text), "\"[API-KEY-REDACTED]\"", "{text}");
    }
}

#[test]
fn a_secret_split_over_two_deltas_never_appears() {
    let secret = "sk-abcdefghijklmnop";
    let redactor = redactor(&[secret]);
    let text = format!("key {secret} end");
    for cut in 0..=text.len() {
        let parts = streamed(&redactor, &[&text[..cut], &text[cut..]]);
        assert_eq!(parts.concat(), "key [API-KEY-REDACTED] end", "cut at {cut}");
    }
}

#[test]
fn text_that_cannot_start_a_secret_is_not_held_back() {
    let parts = streamed(&redactor(&["sk-abcdefghijklmnop"]), &["hello ", "sk-ab", "out"]);
    assert_eq!(parts, ["hello ", "", "sk-about", ""]);
}

#[test]
fn multibyte_text_survives_streaming_redaction() {
    let redactor = redactor(&["geheim-äöü-schlüssel"]);
    let text = "äöü geheim-äöü-schlüssel 🔑 geheim-äö";
    let mut stream = redactor.stream();
    let mut out: String = text.chars().map(|c| stream.push(c.encode_utf8(&mut [0; 4]))).collect();
    out.push_str(&stream.finish());
    assert_eq!(out, "äöü [API-KEY-REDACTED] 🔑 geheim-äö");
}

#[test]
fn a_long_run_of_a_repetitive_secret_is_not_held_back() {
    let redactor = redactor(&["aaaaaaaa"]);
    let mut stream = redactor.stream();
    let mut shown = stream.push(&"a".repeat(20));
    assert_eq!(shown, "[API-KEY-REDACTED]");
    let started = std::time::Instant::now();
    for _ in 0..100_000 {
        shown.push_str(&stream.push("a"));
    }
    shown.push_str(&stream.push(" end"));
    shown.push_str(&stream.finish());
    assert_eq!(shown, "[API-KEY-REDACTED] end");
    assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
}

/// Xorshift, so that a failing case comes back on every run.
fn below(state: &mut u64, bound: usize) -> usize {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    (*state % bound as u64) as usize
}

#[test]
fn streamed_text_equals_text_cleaned_in_one_piece() {
    let redactor = redactor(&["aaaaaaaa", "abababab", "aaaabaaaa", "bbbbbbbbbbbb", "ääaäääaä"]);
    let mut state = 0x2545_f491_4f6c_dd1d;
    for case in 0..3000 {
        let mut text = String::new();
        for _ in 0..below(&mut state, 12) {
            let piece = ["a", "b", "ab", "ä", "aaaa", "ääaä", " "][below(&mut state, 7)];
            text.push_str(&piece.repeat(1 + below(&mut state, 6)));
        }
        let chars: Vec<char> = text.chars().collect();
        let mut deltas = Vec::new();
        let mut at = 0;
        while at < chars.len() {
            let end = chars.len().min(at + 1 + below(&mut state, 11));
            deltas.push(chars[at..end].iter().collect::<String>());
            at = end;
        }
        let deltas: Vec<&str> = deltas.iter().map(String::as_str).collect();
        assert_eq!(streamed(&redactor, &deltas).concat(), redactor.clean(&text), "case {case}: {deltas:?}");
    }
}

#[test]
fn a_secret_is_found_through_the_characters_that_nobody_sees() {
    let redactor = redactor(&["sk-test-12345678", "größe-geheim"]);
    let clean = |text: &str| redactor.clean_hidden(text);
    assert_eq!(clean("a sk-te\u{200b}st-123\u{fe0f}45678 b"), "a [API-KEY-REDACTED] b");
    assert_eq!(clean("\u{202e}grö\u{2060}\u{ad}ße-geheim\u{200b}!"), "\u{202e}[API-KEY-REDACTED]\u{200b}!");
    assert_eq!(clean("sk-test-12345678, sk-\u{200b}test-12345678"), "[API-KEY-REDACTED], [API-KEY-REDACTED]");
    // Nothing else is changed.
    for same in ["", "a\u{200b}b", "sk-te st-12345678", "\u{200b}"] {
        assert_eq!(clean(same), same);
    }
}
