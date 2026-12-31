//! The `tokenmeter` executable: config handling and startup.

use std::fs;
use std::io::Read;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_tokenmeter");
/// Exit status for invalid configuration (matches the systemd unit's
/// `RestartPreventExitStatus=2`).
const EXIT_CONFIG: i32 = 2;
const LOG_ENV: &str = "TOKENMETER_LOG_LEVEL";
/// Set by systemd for journal-connected services; cleared so tests always
/// see plain-text output, even when the test runner itself runs under systemd.
const JOURNAL_ENV: &str = "JOURNAL_STREAM";
const KERBEROS_SECTION: &str = r#"[[auth.providers]]
type = "kerberos"
service_principal = "HTTP/gateway.tokenmeter.test@TOKENMETER.TEST"
"#;

/// Writes a valid config listening on `port`, with a one-group policy.
fn write_config(dir: &Path, port: u16) -> PathBuf {
    let groups = dir.join("groups/cp");
    fs::create_dir_all(&groups).expect("create groups");
    fs::write(
        groups.join("config.yaml"),
        "priority: 5\nslot_quota: '30%'\n",
    )
    .expect("write");
    fs::write(groups.join("alon.yaml"), "name: ns1234354\npriority: 2\n").expect("write");

    let config = dir.join("config.toml");
    fs::write(
        &config,
        format!(
            r#"[server]
listen = "127.0.0.1:{port}"

[server.tls]
certificate = "server.crt"
private_key = "server.key"

{KERBEROS_SECTION}
[vllm]
host = "http://vllm.example.test:8000"
token = "vllm-secret-value"

[probe]
prompt = "Count from one to ten."
max_tokens = 100
measure_secs = 1000

[groups]
path = "groups"
"#
        ),
    )
    .expect("write config");
    config
}

/// Runs to completion with the given extra arguments.
fn run(config: &Path, args: &[&str]) -> Output {
    let keytab = config.with_file_name("gateway.keytab");
    Command::new(BIN)
        .env_remove(LOG_ENV)
        .env_remove(JOURNAL_ENV)
        .env("KRB5_KTNAME", format!("FILE:{}", keytab.display()))
        .arg("--config")
        .arg(config)
        .args(args)
        .output()
        .expect("run tokenmeter")
}

#[test]
fn missing_config_exits_with_config_status() {
    let dir = tempfile::tempdir().expect("temp dir");
    let missing = dir.path().join("nope.toml");
    let output = run(&missing, &[]);
    assert_eq!(output.status.code(), Some(EXIT_CONFIG), "{output:?}");
    let logs = String::from_utf8_lossy(&output.stdout);
    assert!(logs.contains(&missing.display().to_string()), "{logs}");
}

#[test]
fn missing_auth_section_exits_before_serving() {
    let dir = tempfile::tempdir().expect("temp dir");
    let config = write_config(dir.path(), 1);
    let text = fs::read_to_string(&config)
        .unwrap()
        .replace(KERBEROS_SECTION, "");
    fs::write(&config, text).unwrap();
    let output = run(&config, &[]);
    assert_eq!(output.status.code(), Some(EXIT_CONFIG));
    assert!(String::from_utf8_lossy(&output.stdout).contains("auth"));
}

#[test]
fn normal_binary_cannot_enable_test_bearer_even_with_dev_features() {
    let dir = tempfile::tempdir().unwrap();
    // Even a regression must terminate instead of leaving a running server.
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let config = write_config(dir.path(), taken.local_addr().unwrap().port());
    write_test_certificate(dir.path());
    let text = fs::read_to_string(&config).unwrap().replace(
        KERBEROS_SECTION,
        "[[auth.providers]]\ntype = \"test_bearer\"\n",
    );
    fs::write(&config, text).unwrap();
    let output = run(&config, &[]);
    let logs = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success());
    assert!(
        logs.contains("unsupported authentication provider") || logs.contains("test_bearer"),
        "{logs}"
    );
    assert!(!logs.contains("gateway listening"), "{logs}");
}

#[test]
fn missing_keytab_or_tls_credentials_stop_startup() {
    let dir = tempfile::tempdir().expect("temp dir");
    let config = write_config(dir.path(), 0);
    let output = run(&config, &[]);
    assert!(!output.status.success());
    let logs = String::from_utf8_lossy(&output.stdout);
    assert!(
        logs.contains("cannot load gateway TLS configuration"),
        "{logs}"
    );
    assert!(!logs.contains("gateway listening"), "{logs}");

    write_test_certificate(dir.path());
    let output = run(&config, &[]);
    assert!(!output.status.success());
    let logs = String::from_utf8_lossy(&output.stdout);
    assert!(
        logs.contains("cannot acquire Kerberos service credential"),
        "{logs}"
    );
    assert!(!logs.contains("gateway listening"), "{logs}");
}

#[test]
fn occupied_port_is_reported_with_its_address() {
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
    let address = taken.local_addr().expect("address");
    let dir = tempfile::tempdir().expect("temp dir");
    let config = write_config(dir.path(), address.port());
    write_test_keytab(dir.path());
    write_test_certificate(dir.path());
    let output = run(&config, &[]);
    assert!(!output.status.success());
    let logs = String::from_utf8_lossy(&output.stdout);
    assert!(
        logs.contains(&format!("cannot listen on {address}")),
        "{logs}"
    );
    assert!(!logs.contains("gateway listening"), "{logs}");
}

#[test]
fn requests_without_a_valid_kerberos_token_are_rejected() {
    let service = Running::start(&["--log-level", "debug"], &[]);
    for authorization in [
        None,
        Some("Basic YWJj"),
        Some("Negotiate !!!"),
        Some("Negotiate YWJj"),
        Some("Bearer fixture-alice"),
    ] {
        let response = service.request(authorization).to_ascii_lowercase();
        assert!(response.starts_with("http/1.1 401"), "{response}");
        assert!(
            response.contains("www-authenticate: negotiate"),
            "{response}"
        );
    }
    let logs = service.stop();
    assert!(
        logs.contains("Kerberos authentication rejected by GSSAPI"),
        "{logs}"
    );
    assert!(!logs.contains("authenticated "), "{logs}");
    assert!(!logs.contains("fixture-alice"), "{logs}");
}

#[test]
fn invalid_policy_exits_with_config_status() {
    let dir = tempfile::tempdir().expect("temp dir");
    let config = write_config(dir.path(), 1);
    let bad = dir.path().join("groups/cp/alon.yaml");
    fs::write(&bad, "name: ns1234354\npriority: high\n").expect("write");
    let output = run(&config, &[]);
    assert_eq!(output.status.code(), Some(EXIT_CONFIG), "{output:?}");
    let logs = String::from_utf8_lossy(&output.stdout);
    // The reason is in the message text itself, not only in a field: rsyslog
    // and `journalctl -o cat` show only the message.
    let message = format!("invalid configuration: invalid {}", bad.display());
    assert!(logs.contains(&message), "{logs}");
}

#[test]
fn logs_never_contain_secrets() {
    let dir = tempfile::tempdir().expect("temp dir");
    let config = write_config(dir.path(), 1);
    // Make startup fail after the settings were parsed.
    fs::remove_file(dir.path().join("groups/cp/alon.yaml")).expect("remove");
    let output = run(&config, &["--log-level", "debug"]);
    let logs = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!logs.contains("vllm-secret-value"), "{logs}");
}

/// A running service. Killed on drop even if an assertion fails.
struct Running {
    child: Child,
    port: u16,
    dir: TempDir,
}

/// This offline keytab belongs to a reserved test realm and has no KDC.
fn write_test_keytab(dir: &Path) -> PathBuf {
    let file = dir.join("gateway.keytab");
    let keytab = STANDARD
        .decode(include_str!("fixtures/kerberos/keytab.b64").trim())
        .unwrap();
    fs::write(&file, keytab).expect("write test keytab");
    file
}

/// Writes the self-signed certificate and key named in the TLS settings.
fn write_test_certificate(dir: &Path) {
    let cert = include_bytes!("fixtures/kerberos/server.crt");
    let key = include_bytes!("fixtures/kerberos/test-private-key.pem");
    fs::write(dir.join("server.crt"), cert).expect("write certificate");
    fs::write(dir.join("server.key"), key).expect("write key");
}

impl Running {
    /// Starts the service with a valid config and waits until it listens.
    fn start(args: &[&str], envs: &[(&str, &str)]) -> Self {
        // Reserve a free port, release it, and hand it to the service.
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .and_then(|l| l.local_addr())
            .expect("free port")
            .port();
        let dir = tempfile::tempdir().expect("temp dir");
        let config = write_config(dir.path(), port);
        let keytab = write_test_keytab(dir.path());
        write_test_certificate(dir.path());
        let child = Command::new(BIN)
            .env_remove(LOG_ENV)
            .env_remove(JOURNAL_ENV)
            .env("KRB5_KTNAME", format!("FILE:{}", keytab.display()))
            .envs(envs.iter().copied())
            .arg("-c")
            .arg(&config)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tokenmeter");
        let running = Self { child, port, dir };

        let deadline = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
            assert!(Instant::now() < deadline, "service did not start listening");
            thread::sleep(Duration::from_millis(50));
        }
        running
    }

    /// Sends an HTTPS request with `curl` and returns the response headers.
    fn request(&self, authorization: Option<&str>) -> String {
        let mut curl = Command::new("curl");
        curl.args(["--silent", "--show-error", "--insecure", "--http1.1"])
            .args(["--max-time", "10", "--output", "/dev/null"])
            .args(["--dump-header", "-"]);
        if let Some(value) = authorization {
            curl.arg("--header").arg(format!("Authorization: {value}"));
        }
        let output = curl
            .arg(format!("https://127.0.0.1:{}/v1/models", self.port))
            .output()
            .expect("run curl");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).expect("headers are UTF-8")
    }

    fn assert_listening(&self) {
        TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).expect("gateway is still listening");
    }

    /// Stops the service and returns everything it wrote.
    fn stop(mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut logs = String::new();
        if let Some(mut stdout) = self.child.stdout.take() {
            stdout.read_to_string(&mut logs).expect("read stdout");
        }
        if let Some(mut stderr) = self.child.stderr.take() {
            stderr.read_to_string(&mut logs).expect("read stderr");
        }
        logs
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const STARTUP_INFO: &str = "configuration loaded";
const STARTUP_DEBUG: &str = "loading TLS configuration and authentication providers";

/// Starts the service and collects its startup logs.
fn logs_for(args: &[&str], envs: &[(&str, &str)]) -> String {
    Running::start(args, envs).stop()
}

#[test]
fn default_level_is_info() {
    let logs = logs_for(&[], &[]);
    assert!(logs.contains(STARTUP_INFO), "{logs}");
    assert!(logs.contains("gateway listening on 127.0.0.1:"), "{logs}");
    assert!(!logs.contains(STARTUP_DEBUG), "{logs}");
}

#[test]
fn debug_level_logs_everything() {
    let logs = logs_for(&["--log-level", "debug"], &[]);
    assert!(logs.contains(STARTUP_INFO), "{logs}");
    assert!(logs.contains(STARTUP_DEBUG), "{logs}");
}

#[test]
fn error_level_logs_only_errors() {
    let logs = logs_for(&["--log-level", "error"], &[]);
    assert!(
        logs.is_empty(),
        "nothing failed, so nothing is logged: {logs}"
    );
}

#[test]
fn error_level_still_reports_config_errors() {
    let dir = tempfile::tempdir().expect("temp dir");
    let missing = dir.path().join("nope.toml");
    let output = run(&missing, &["--log-level", "error"]);
    assert_eq!(output.status.code(), Some(EXIT_CONFIG), "{output:?}");
    let logs = String::from_utf8_lossy(&output.stdout);
    assert!(logs.contains("ERROR"), "{logs}");
    assert!(logs.contains(&missing.display().to_string()), "{logs}");
}

#[test]
fn environment_variable_sets_level() {
    let logs = logs_for(&[], &[(LOG_ENV, "error")]);
    assert!(logs.is_empty(), "{logs}");
}

#[test]
fn flag_overrides_environment_variable() {
    let logs = logs_for(&["--log-level", "debug"], &[(LOG_ENV, "error")]);
    assert!(logs.contains(STARTUP_DEBUG), "{logs}");
}

#[test]
fn piped_output_has_no_colour_codes() {
    let logs = logs_for(&["--log-level", "debug"], &[]);
    assert!(!logs.is_empty());
    assert!(!logs.contains('\x1b'), "{logs:?}");
}

#[test]
fn stale_journal_stream_still_logs_to_stdout() {
    // An inherited JOURNAL_STREAM that does not name our stderr must not
    // send logs to the journal (systemd.exec(5)).
    let logs = logs_for(&[], &[(JOURNAL_ENV, "1:1")]);
    assert!(logs.contains(STARTUP_INFO), "{logs}");
}

/// Gives the service time to notice and reload a policy change. Its logs
/// can only be read after it stops, so the tests wait instead of polling.
fn settle() {
    // Quiet period (500 ms) plus reload time, with margin for slow CI.
    thread::sleep(Duration::from_secs(3));
}

#[test]
fn policy_file_change_is_hot_reloaded() {
    let service = Running::start(&[], &[]);
    let member = service.dir.path().join("groups/cp/alon.yaml");
    fs::write(&member, "name: ns1234354\npriority: 9\n").expect("write");
    settle();
    // The service keeps answering throughout.
    service.assert_listening();
    let logs = service.stop();
    assert!(logs.contains("watching "), "{logs}");
    assert!(logs.contains("policy reloaded from "), "{logs}");
}

#[test]
fn invalid_policy_change_is_rejected_without_stopping() {
    let service = Running::start(&[], &[]);
    let member = service.dir.path().join("groups/cp/alon.yaml");
    fs::write(&member, "name: ns1234354\npriority: high\n").expect("write");
    settle();
    service.assert_listening();
    let logs = service.stop();
    let expected = format!(
        "policy change rejected, keeping the previous policy: invalid {}",
        member.display()
    );
    assert!(logs.contains(&expected), "{logs}");
    assert!(!logs.contains("policy reloaded from "), "{logs}");
}

#[test]
fn sighup_reloads_only_the_policy() {
    let service = Running::start(&["--log-level", "debug"], &[]);
    // Editing the provider list takes effect only on restart. The invalid
    // configuration on disk must not disturb the live Kerberos listener.
    let config = service.dir.path().join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    let invalid = text.replace(KERBEROS_SECTION, "[auth]\nproviders = []\n");
    fs::write(&config, invalid).unwrap();
    let status = Command::new("kill")
        .arg("-HUP")
        .arg(service.child.id().to_string())
        .status()
        .expect("run kill");
    assert!(status.success());
    thread::sleep(Duration::from_secs(1));
    let response = service.request(None).to_ascii_lowercase();
    assert!(response.starts_with("http/1.1 401"), "{response}");
    assert!(
        response.contains("www-authenticate: negotiate"),
        "{response}"
    );
    let logs = service.stop();
    assert!(logs.contains("unchanged after SIGHUP"), "{logs}");
}

#[test]
fn library_internals_stay_out_of_info_logs() {
    // Deleting a watched directory makes the file watcher (on Linux) log an
    // internal detail at info level; only TokenMeter's own info belongs here.
    let service = Running::start(&[], &[]);
    let scratch = service.dir.path().join("groups/scratch");
    fs::create_dir(&scratch).expect("create");
    thread::sleep(Duration::from_secs(1));
    fs::remove_dir(&scratch).expect("remove");
    settle();
    let logs = service.stop();
    assert!(!logs.contains("watch descriptor"), "{logs}");
    assert!(logs.contains(STARTUP_INFO), "{logs}");
}
