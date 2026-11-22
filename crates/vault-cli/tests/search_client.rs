use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "fastervault-client-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("note.md"), "alpha").unwrap();
        Self(root)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn server(
    path: &'static str,
    status: &'static str,
    response: Value,
    delay: Duration,
) -> (String, thread::JoinHandle<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    listener.set_nonblocking(true).unwrap();
    let worker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "CLI never connected");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("{error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 1024];
        let boundary = loop {
            let n = stream.read(&mut buffer).unwrap();
            assert!(n > 0);
            bytes.extend_from_slice(&buffer[..n]);
            if let Some(i) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
        };
        let headers = String::from_utf8_lossy(&bytes[..boundary]);
        assert!(
            headers.starts_with(&format!("POST {path} HTTP/1.1\r\n")),
            "{headers}"
        );
        let length: usize = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(str::trim)
                    .map(str::to_owned)
            })
            .unwrap()
            .parse()
            .unwrap();
        while bytes.len() < boundary + length {
            let n = stream.read(&mut buffer).unwrap();
            assert!(n > 0);
            bytes.extend_from_slice(&buffer[..n]);
        }
        let request: Value = serde_json::from_slice(&bytes[boundary..boundary + length]).unwrap();
        thread::sleep(delay);
        let body = response.to_string();
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        request
    });
    (address, worker)
}

#[test]
fn index_waits_longer_than_status_and_sends_canonical_vault_relative_files() {
    let f = Fixture::new();
    let response = json!({"import":{"added":1,"updated":0,"unchanged":0,"deleted":0,"total_chunks":1},"chunks":{"added":1,"updated":0,"unchanged":0,"deleted":0},"rebuild":{"generation":"generation-test","indexed_chunks":1,"snapshot":"test"}});
    let (address, worker) = server(
        "/v1/index",
        "200 OK",
        response.clone(),
        Duration::from_millis(2200),
    );
    let output = Command::new(env!("CARGO_BIN_EXE_vault"))
        .args([
            "index", "--json", "--server", &address, "--files", "note.md",
        ])
        .current_dir(&f.0)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        response
    );
    let request = worker.join().unwrap();
    assert_eq!(
        request["vault_path"],
        fs::canonicalize(&f.0).unwrap().to_str().unwrap()
    );
    assert_eq!(request["files"], json!(["note.md"]));
}

#[test]
fn keyword_search_and_context_preserve_two_second_timeout() {
    for command in ["search", "context"] {
        let f = Fixture::new();
        let (address, worker) = server(
            if command == "search" {
                "/v1/search"
            } else {
                "/v1/context"
            },
            "200 OK",
            if command == "search" {
                json!([])
            } else {
                json!({"context":""})
            },
            Duration::from_millis(2200),
        );
        let output = Command::new(env!("CARGO_BIN_EXE_vault"))
            .args([
                command, "alpha", "--mode", "keyword", "--json", "--server", &address,
            ])
            .current_dir(&f.0)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("did not respond within 2 seconds")
        );
        let request = worker.join().unwrap();
        assert_eq!(request["query"], "alpha");
        assert!(request.get("limit").is_none());
    }
}

#[test]
fn context_client_defaults_to_hybrid_and_prints_the_response_text_or_json() {
    let f = Fixture::new();
    let response = json!({"context":"[1] note.md:1-1\n\nalpha 中文"});
    for as_json in [false, true] {
        let (address, worker) = server("/v1/context", "200 OK", response.clone(), Duration::ZERO);
        let mut command = Command::new(env!("CARGO_BIN_EXE_vault"));
        command.args([
            "context", "alpha", "--server", &address, "--files", "note.md",
        ]);
        if as_json {
            command.arg("--json");
        }
        let output = command.current_dir(&f.0).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if as_json {
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                response
            );
        } else {
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!("{}\n", response["context"].as_str().unwrap())
            );
        }
        let request = worker.join().unwrap();
        assert_eq!(request["mode"], "hybrid");
        assert_eq!(request["files"], json!(["note.md"]));
        assert!(request.get("limit").is_none());
        assert!(request.get("max_chars").is_none());
    }
}

#[test]
fn context_hybrid_allows_cloud_latency_and_sends_explicit_limits() {
    let f = Fixture::new();
    let (address, worker) = server(
        "/v1/context",
        "200 OK",
        json!({"context":""}),
        Duration::from_millis(2200),
    );
    let output = Command::new(env!("CARGO_BIN_EXE_vault"))
        .args([
            "context",
            "alpha",
            "--limit",
            "3",
            "--max-chars",
            "8000",
            "--json",
            "--server",
            &address,
        ])
        .current_dir(&f.0)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"context":""})
    );
    let request = worker.join().unwrap();
    assert_eq!(request["mode"], "hybrid");
    assert_eq!(request["limit"], 3);
    assert_eq!(request["max_chars"], 8000);
}

#[test]
fn ask_client_defaults_and_overrides_share_text_json_and_a_longer_timeout() {
    let f = Fixture::new();
    let response = json!({"answer":"公开回答。[1]\n\n来源：\n[1] note.md:1-1"});
    for (as_json, mode) in [(false, None), (true, Some("keyword"))] {
        let (address, worker) = server(
            "/v1/ask",
            "200 OK",
            response.clone(),
            Duration::from_millis(2200),
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_vault"));
        command.args(["ask", "alpha", "--server", &address, "--files", "note.md"]);
        if let Some(mode) = mode {
            command.args([
                "--mode",
                mode,
                "--limit",
                "3",
                "--max-chars",
                "7000",
                "--strategy",
                "plan-execute",
            ]);
        }
        if as_json {
            command.arg("--json");
        }
        let output = command.current_dir(&f.0).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if as_json {
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                response
            );
        } else {
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!("{}\n", response["answer"].as_str().unwrap())
            );
        }
        let request = worker.join().unwrap();
        assert_eq!(
            request["vault_path"],
            fs::canonicalize(&f.0).unwrap().to_str().unwrap()
        );
        assert_eq!(request["query"], "alpha");
        assert_eq!(request["files"], json!(["note.md"]));
        assert_eq!(request["mode"], mode.unwrap_or("hybrid"));
        if mode.is_some() {
            assert_eq!(request["strategy"], "plan_execute");
            assert_eq!(request["limit"], 3);
            assert_eq!(request["max_chars"], 7000);
        } else {
            assert!(request.get("strategy").is_none());
            assert!(request.get("limit").is_none());
            assert!(request.get("max_chars").is_none());
        }
    }
}

#[test]
fn ask_client_errors_never_become_successful_answers() {
    let f = Fixture::new();
    for (status, response, expected) in [
        (
            "503 Service Unavailable",
            json!({"code":"llm_not_configured","message":"Ask requires an [llm] configuration"}),
            "[llm]",
        ),
        (
            "502 Bad Gateway",
            json!({"code":"llm_authentication","message":"LLM authentication failed"}),
            "authentication",
        ),
        (
            "504 Gateway Timeout",
            json!({"code":"run_timeout","message":"Plan-Execute exceeded its total deadline"}),
            "total deadline",
        ),
        (
            "409 Conflict",
            json!({"code":"index_changed","message":"index snapshot changed"}),
            "snapshot changed",
        ),
        (
            "200 OK",
            json!({"unexpected":"not an answer"}),
            "invalid ask response",
        ),
    ] {
        let (address, worker) = server("/v1/ask", status, response, Duration::ZERO);
        let output = Command::new(env!("CARGO_BIN_EXE_vault"))
            .args(["ask", "alpha", "--json", "--server", &address])
            .current_dir(&f.0)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
        worker.join().unwrap();
    }
}

#[test]
fn server_errors_keep_the_failure_phase_and_never_print_success_json() {
    let f = Fixture::new();
    let (address, worker) = server(
        "/v1/index",
        "500 Internal Server Error",
        json!({"code":"internal","message":"index rebuild failed (SQLite import already committed): injected failure"}),
        Duration::ZERO,
    );
    let output = Command::new(env!("CARGO_BIN_EXE_vault"))
        .args(["index", "--json", "--server", &address])
        .current_dir(&f.0)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("HTTP 500"));
    assert!(error.contains("SQLite import already committed"));
    worker.join().unwrap();
}

#[test]
fn vector_search_modes_send_mode_and_allow_cloud_latency() {
    for mode in ["semantic", "hybrid"] {
        let f = Fixture::new();
        let (address, worker) = server(
            "/v1/search",
            "200 OK",
            json!([]),
            Duration::from_millis(2200),
        );
        let output = Command::new(env!("CARGO_BIN_EXE_vault"))
            .args([
                "search",
                "意思相近",
                "--mode",
                mode,
                "--limit",
                "2",
                "--json",
                "--server",
                &address,
            ])
            .current_dir(&f.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let request = worker.join().unwrap();
        assert_eq!(request["mode"], mode);
        assert_eq!(request["limit"], 2);
    }
}
