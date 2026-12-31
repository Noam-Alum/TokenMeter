//! `Settings::load` for the global `config.toml`.

use std::fs;
use std::path::{Path, PathBuf};

use secrecy::ExposeSecret;
use tempfile::TempDir;
use tokenmeter_config::{Policy, ProviderSettings, Settings, SettingsError};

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
    assert_eq!(
        settings.vllm.host.as_url().as_str(),
        "http://vllm.example.test:8000/"
    );
    assert_eq!(settings.vllm.token.expose_secret(), "vllm-secret-value");
    assert_eq!(settings.probe.prompt.as_str(), "Count from one to ten.");
    assert_eq!(settings.probe.max_tokens.get(), 100);
    assert_eq!(settings.probe.measure_secs.get(), 1000);
}

#[test]
fn tls_paths_and_providers_are_independent() {
    let (_dir, path, result) = load_modified("[vllm]", "[vllm]");
    let settings = result.expect("valid config");
    let base = path.parent().unwrap();
    assert_eq!(settings.server.tls.certificate, base.join("tls/server.crt"));
    assert_eq!(settings.server.tls.private_key, base.join("tls/server.key"));
    let [ProviderSettings::Kerberos(kerberos)] = settings.auth.providers() else {
        panic!("expected one Kerberos provider");
    };
    assert_eq!(
        kerberos.service_principal.as_str(),
        "HTTP/gateway.example.test@EXAMPLE.TEST"
    );
    assert!(!kerberos.require_channel_binding);
    assert_rejected("private_key = \"tls/server.key\"", "", "private_key");
    assert_rejected(
        "HTTP/gateway.example.test@EXAMPLE.TEST",
        " ",
        "must not be empty",
    );
}

#[test]
fn rejects_invalid_or_ambiguous_authentication() {
    let text = fixture_text();
    let providers = &text[text.find("[[auth.providers]]").unwrap()..text.find("[vllm]").unwrap()];
    assert_rejected(providers, "", "auth");
    assert_rejected(providers, "[auth]\nproviders = []\n", "must not be empty");
    assert_rejected(providers, &providers.repeat(2), "conflicting");
    assert_rejected("type = \"kerberos\"", "type = \"unknown\"", "unknown");
    assert_rejected(
        providers,
        "[[auth.providers]]\ntype = \"kerberos\"\n",
        "service_principal",
    );
    assert_rejected(
        "type = \"kerberos\"",
        "type = \"kerberos\"\nrequire_channel_binding = 1",
        "boolean",
    );
    assert_rejected(
        "type = \"kerberos\"",
        "type = \"kerberos\"\ncertificate = \"misplaced\"",
        "certificate",
    );
    assert_rejected("[server.tls]", "[server.kerberos]", "kerberos");
}

#[cfg(feature = "test-providers")]
#[test]
fn allows_distinct_schemes_in_configuration_order() {
    let bearer = "[[auth.providers]]\ntype = \"test_bearer\"\n";
    let (_dir, _path, result) = load_modified("[vllm]", &format!("{bearer}[vllm]"));
    let settings = result.unwrap();
    let schemes: Vec<_> = settings
        .auth
        .providers()
        .iter()
        .map(ProviderSettings::scheme)
        .collect();
    assert_eq!(schemes, ["Negotiate", "Bearer"]);
    assert_rejected("[vllm]", &format!("{bearer}{bearer}[vllm]"), "conflicting");
    assert_rejected(
        "[vllm]",
        &format!("{bearer}subject = \"x\"\n[vllm]"),
        "subject",
    );
}

#[cfg(not(feature = "test-providers"))]
#[test]
fn production_schema_excludes_test_bearer() {
    assert_rejected(
        "type = \"kerberos\"",
        "type = \"test_bearer\"",
        "test_bearer",
    );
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
    assert!(policy.lookup("ns1234354@EXAMPLE.TEST").is_some());
}

#[test]
fn keeps_absolute_groups_path() {
    let absolute = if cfg!(windows) {
        "C:/etc/tokenmeter/groups/"
    } else {
        "/etc/tokenmeter/groups/"
    };
    let (_dir, _path, result) =
        load_modified("path = \"groups\"", &format!("path = \"{absolute}\""));
    let settings = result.expect("valid");
    assert_eq!(settings.groups.path, Path::new(absolute));
}

#[test]
fn debug_output_hides_secrets() {
    let settings = Settings::load(fixture_config()).expect("fixture is valid");
    let debug = format!("{settings:?}");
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
    assert_rejected(
        "host = \"http://vllm.example.test:8000\"",
        "host = \"\"",
        "host",
    );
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
