use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime},
};

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "fastervault-status-{}-{timestamp}-{}",
            std::process::id(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        for name in ["vault", "elsewhere"] {
            fs::create_dir(path.join(name)).unwrap();
        }
        Self(path)
    }

    fn status_body(&self) -> String {
        serde_json::json!({
            "service": "vaultd",
            "version": "0.1.0",
            "vault_path": fs::canonicalize(self.0.join("vault"))
                .unwrap().display().to_string(),
            "index_ready": false,
            "index_state": "unindexed"
        })
        .to_string()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn run_cli(cwd: &Path, arguments: &[&str]) -> Output {
    let child = Command::new(env!("CARGO_BIN_EXE_vault"))
        .args(arguments)
        .current_dir(cwd)
        // A local request must succeed even with unusable proxy settings.
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("http_proxy", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("https_proxy", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .env("all_proxy", "http://127.0.0.1:1")
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut guard = ChildGuard(Some(child));
    let deadline = Instant::now() + Duration::from_secs(6);
    while guard.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "CLI did not exit within six seconds"
        );
        thread::sleep(Duration::from_millis(10));
    }
    guard.0.take().unwrap().wait_with_output().unwrap()
}

struct MockServer {
    address: SocketAddr,
    worker: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(code: &str, body: String, header_delay: Duration, body_delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let code = code.to_owned();
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "CLI did not connect");
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept failed: {error}"),
                }
            };
            // Accepted sockets may inherit nonblocking mode on some platforms.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 512];
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                let count = stream.read(&mut buffer).unwrap();
                assert!(count > 0, "request ended before headers");
                request.extend_from_slice(&buffer[..count]);
                assert!(request.len() <= 8192);
            }
            let request = String::from_utf8(request).unwrap();
            assert!(
                request.starts_with("GET /v1/status HTTP/1.1\r\n"),
                "{request}"
            );
            thread::sleep(header_delay);

            let location = if code.starts_with("302") {
                "Location: http://127.0.0.1:1/should-not-follow\r\n"
            } else {
                ""
            };
            let headers = format!(
                "HTTP/1.1 {code}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n{location}Connection: close\r\n\r\n",
                body.len()
            );
            // Timeout cases may close the socket before a write completes.
            if stream.write_all(headers.as_bytes()).is_ok() {
                thread::sleep(body_delay);
                let _ = stream.write_all(body.as_bytes());
            }
        });
        Self {
            address,
            worker: Some(worker),
        }
    }

    fn ok(body: String) -> Self {
        Self::start("200 OK", body, Duration::ZERO, Duration::ZERO)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        let result = self.worker.take().unwrap().join();
        if !thread::panicking() {
            result.expect("mock server failed");
        }
    }
}

fn assert_failure(output: Output, message: &str) {
    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "failure must not print a successful response"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(message), "{stderr}");
}

#[test]
fn json_status_uses_daemon_vault_from_another_directory_and_bypasses_proxy() {
    let fixture = Fixture::new();
    let body = fixture.status_body();
    let server = MockServer::ok(body.clone());
    let output = run_cli(
        &fixture.0.join("elsewhere"),
        &["status", "--json", "--server", &server.address.to_string()],
    );
    assert!(output.status.success(), "{:?}", output);
    assert!(output.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        serde_json::from_str::<serde_json::Value>(&body).unwrap()
    );
}

#[test]
fn text_status_and_explicit_matching_vault_succeed() {
    let fixture = Fixture::new();
    let server = MockServer::ok(fixture.status_body());
    let output = run_cli(
        &fixture.0,
        &[
            "status",
            "--server",
            &server.address.to_string(),
            "--vault",
            "vault",
        ],
    );
    assert!(output.status.success(), "{:?}", output);
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).unwrap();
    for field in [
        "service: vaultd",
        "version: 0.1.0",
        "vault_path:",
        "index_ready: false",
    ] {
        assert!(stdout.contains(field), "{stdout}");
    }
}

#[cfg(unix)]
#[test]
fn symlink_to_the_same_vault_succeeds() {
    let fixture = Fixture::new();
    std::os::unix::fs::symlink(fixture.0.join("vault"), fixture.0.join("alias")).unwrap();
    let server = MockServer::ok(fixture.status_body());
    let output = run_cli(
        &fixture.0,
        &[
            "status",
            "--server",
            &server.address.to_string(),
            "--vault",
            "alias",
        ],
    );
    assert!(output.status.success(), "{:?}", output);
}

#[test]
fn mismatched_vault_is_rejected_without_success_output() {
    let fixture = Fixture::new();
    let server = MockServer::ok(fixture.status_body());
    assert_failure(
        run_cli(
            &fixture.0,
            &[
                "status",
                "--json",
                "--server",
                &server.address.to_string(),
                "--vault",
                "elsewhere",
            ],
        ),
        "Vault mismatch",
    );
}

#[test]
fn invalid_local_arguments_are_rejected_before_connecting() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("not-a-directory"), "").unwrap();
    for (arguments, message) in [
        (
            vec!["status", "--files", "missing.md"],
            "does not support --files",
        ),
        (vec!["status", "--vault", "missing"], "cannot access Vault"),
        (
            vec!["status", "--vault", "not-a-directory"],
            "not a directory",
        ),
        (vec!["status", "--server", "0.0.0.0:7878"], "loopback"),
        (vec!["status", "--server", "192.0.2.1:7878"], "loopback"),
    ] {
        assert_failure(run_cli(&fixture.0, &arguments), message);
    }
}

#[test]
fn daemon_unavailable_reports_connection_failure() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    assert_failure(
        run_cli(
            &fixture.0,
            &["status", "--json", "--server", &address.to_string()],
        ),
        "cannot connect to vaultd",
    );
}

#[test]
fn non_success_statuses_and_redirects_report_http_errors() {
    let fixture = Fixture::new();
    for (status, expected) in [
        ("302 Found", "HTTP 302"),
        ("404 Not Found", "HTTP 404"),
        ("500 Internal Server Error", "HTTP 500"),
    ] {
        let server = MockServer::start(
            status,
            "not-json".to_owned(),
            Duration::ZERO,
            Duration::ZERO,
        );
        assert_failure(
            run_cli(
                &fixture.0,
                &["status", "--json", "--server", &server.address.to_string()],
            ),
            expected,
        );
    }
}

#[test]
fn invalid_json_missing_fields_and_wrong_types_are_rejected() {
    let fixture = Fixture::new();
    for body in [
        "not-json",
        r#"{"service":"vaultd"}"#,
        r#"{"service":"vaultd","version":"0.1.0","vault_path":"/vault","index_ready":"false"}"#,
    ] {
        let server = MockServer::ok(body.to_owned());
        assert_failure(
            run_cli(
                &fixture.0,
                &["status", "--server", &server.address.to_string()],
            ),
            "invalid status response",
        );
    }
}

#[test]
fn both_header_and_body_delays_report_timeout() {
    let fixture = Fixture::new();
    for (headers, body) in [
        (Duration::from_millis(2300), Duration::ZERO),
        (Duration::ZERO, Duration::from_millis(2300)),
    ] {
        let server = MockServer::start("200 OK", fixture.status_body(), headers, body);
        assert_failure(
            run_cli(
                &fixture.0,
                &["status", "--server", &server.address.to_string()],
            ),
            "did not respond within 2 seconds",
        );
    }
}
