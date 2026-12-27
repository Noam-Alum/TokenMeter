//! `Settings::load` for the global `config.toml`.

use std::fs;
use std::path::{Path, PathBuf};

use secrecy::ExposeSecret;
use tempfile::TempDir;
use tokenmeter_config::{Policy, Settings, SettingsError};

fn fixture_config() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config.toml")
}

fn fixture_text() -> String {
    fs::read_to_string(fixture_config()).expect("read fixture")
}

/// Writes the fixture with `from` replaced by `to` and loads it.
fn load_modified(from: &str, to: &str) -> (TempDir, PathBuf, Result<Settings, SettingsError>) {
    let text = fixture_text();
    assert!(text.contains(from), "fixture lacks {from:?}");
    let dir = tempfile::tempdir().expect("create temp dir");
    let path = dir.path().join("config.toml");
    fs::write(&path, text.replacen(from, to, 1)).expect("write config");
    let result = Settings::load(&path);
    (dir, path, result)
}

fn assert_rejected(from: &str, to: &str, mentions: &str) {
    let (_dir, path, result) = load_modified(from, to);
    match result {
        Err(err @ SettingsError::Parse { .. }) => {
            let message = err.to_string();
            assert!(message.contains(&path.display().to_string()), "{message}");
            assert!(message.contains(mentions), "{message}");
            assert!(!message.contains('\n'), "must be one line: {message:?}");
        }
        other => panic!("expected Parse error for {to:?}, got {other:?}"),
    }
}

#[test]
fn loads_fixture() {
    let settings = Settings::load(fixture_config()).expect("fixture is valid");
    assert_eq!(settings.server.listen.to_string(), "127.0.0.1:8000");
    assert_eq!(settings.ldap.host.as_str(), "dc.example.test");
    assert_eq!(settings.ldap.password.expose_secret(), "ldap-secret-value");
    assert_eq!(
        settings.vllm.host.as_url().as_str(),
        "http://vllm.example.test:8000/"
    );
    assert_eq!(settings.vllm.token.expose_secret(), "vllm-secret-value");
    assert_eq!(settings.probe.prompt.as_str(), "Count from one to ten.");
    assert_eq!(settings.probe.max_tokens.get(), 100);
    assert_eq!(settings.probe.measure_secs.get(), 1000);
    assert_eq!(settings.scheduler.max_active.get(), 100);
    assert_eq!(settings.scheduler.min_active.get(), 20);
}

// The values the scheduler plan confirms; the deadline is spec section 1.2.
#[test]
fn optional_scheduler_settings_default_to_the_plan() {
    let settings = Settings::load(fixture_config()).expect("fixture is valid");
    assert_eq!(settings.server.first_token_secs.get(), 15 * 60);
    assert_eq!(settings.server.status_listen, None);
    let scheduler = &settings.scheduler;
    assert_eq!(scheduler.limit_hold_secs, 5);
    assert_eq!(scheduler.start_protect_secs, 2);
    assert_eq!(scheduler.starved_turn_secs, 5);
    assert_eq!(scheduler.starved_turn_growth, 1.5);
    assert_eq!(scheduler.compact_max_output_tokens.get(), 20_000);
    assert_eq!(scheduler.max_pause_secs.get(), 4 * 60 * 60);
    assert_eq!(scheduler.reconnect_limit_secs.get(), 2 * 60 * 60);
    let stems: Vec<_> = scheduler.compact_stems.iter().map(|s| s.as_str()).collect();
    assert_eq!(stems, ["summar", "continu"]);
}

#[test]
fn context_limit_can_be_switched_off() {
    let (_dir, _path, result) = load_modified(
        "min_active = 20",
        "min_active = 20\nstarved_context_tokens = 0",
    );
    let settings = result.expect("0 is the documented off value");
    assert_eq!(settings.scheduler.starved_context_tokens, 0);
}

#[test]
fn rejects_min_active_above_max_active() {
    let (_dir, path, result) = load_modified("min_active = 20", "min_active = 101");
    let err = result.expect_err("rejected");
    assert!(matches!(err, SettingsError::ActiveBounds { .. }), "{err:?}");
    let message = err.to_string();
    for word in [
        &path.display().to_string(),
        "min_active (101)",
        "max_active (100)",
    ] {
        assert!(message.contains(word), "{message}");
    }
}

#[test]
fn rejects_turns_that_would_shrink() {
    for growth in ["0.9", "nan", "inf"] {
        assert_rejected(
            "min_active = 20",
            &format!("min_active = 20\nstarved_turn_growth = {growth}"),
            "1 or more",
        );
    }
}

#[test]
fn rejects_zero_and_missing_active_limits() {
    assert_rejected("max_active = 100", "max_active = 0", "max_active");
    assert_rejected("min_active = 20", "", "min_active");
}

#[test]
fn resolves_relative_groups_path_against_config_dir() {
    let settings = Settings::load(fixture_config()).expect("fixture is valid");
    let expected = fixture_config()
        .parent()
        .expect("has parent")
        .join("groups");
    assert_eq!(settings.groups.path, expected);
    // The resolved path loads the spec example policy.
    let policy = Policy::load(&settings.groups.path).expect("groups load");
    assert!(policy.lookup("ns1234354").is_some());
}

#[test]
fn keeps_absolute_groups_path() {
    let (_dir, _path, result) =
        load_modified("path = \"groups\"", "path = \"/etc/tokenmeter/groups/\"");
    let settings = result.expect("valid");
    assert_eq!(settings.groups.path, Path::new("/etc/tokenmeter/groups/"));
}

#[test]
fn debug_output_hides_secrets() {
    let settings = Settings::load(fixture_config()).expect("fixture is valid");
    let debug = format!("{settings:?}");
    assert!(!debug.contains("ldap-secret-value"), "{debug}");
    assert!(!debug.contains("vllm-secret-value"), "{debug}");
}

#[test]
fn rejects_unknown_key() {
    assert_rejected(
        "max_tokens = 100",
        "max_tokens = 100\nmax_token = 5",
        "max_token",
    );
}

#[test]
fn rejects_missing_field() {
    assert_rejected("measure_secs = 1000", "", "measure_secs");
}

#[test]
fn rejects_wrong_type() {
    assert_rejected("max_tokens = 100", "max_tokens = \"100\"", "max_tokens");
}

#[test]
fn rejects_invalid_listen_address() {
    assert_rejected(
        "listen = \"127.0.0.1:8000\"",
        "listen = \"localhost\"",
        "listen",
    );
}

#[test]
fn rejects_empty_host() {
    assert_rejected("host = \"dc.example.test\"", "host = \" \"", "host");
}

#[test]
fn rejects_vllm_host_without_scheme() {
    assert_rejected(
        "host = \"http://vllm.example.test:8000\"",
        "host = \"vllm.example.test:8000\"",
        "host",
    );
}

#[test]
fn rejects_empty_prompt() {
    assert_rejected(
        "prompt = \"Count from one to ten.\"",
        "prompt = \"\"",
        "prompt",
    );
}

#[test]
fn rejects_zero_max_tokens() {
    assert_rejected("max_tokens = 100", "max_tokens = 0", "max_tokens");
}

#[test]
fn rejects_zero_measure_secs() {
    assert_rejected("measure_secs = 1000", "measure_secs = 0", "measure_secs");
}

#[test]
fn rejects_missing_file() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let missing = dir.path().join("config.toml");
    let err = Settings::load(&missing).expect_err("missing file is rejected");
    assert!(
        matches!(&err, SettingsError::Io { path, .. } if *path == missing),
        "{err:?}"
    );
}

#[test]
fn syntax_error_is_one_line_with_position() {
    let (_dir, path, result) = load_modified("[groups]", "garbage\n[groups]");
    let message = result.expect_err("rejected").to_string();
    assert!(!message.contains('\n'), "{message:?}");
    assert!(
        message.starts_with(&format!("invalid {}: line ", path.display())),
        "{message}"
    );
    assert!(message.contains("key with no value"), "{message}");
}
