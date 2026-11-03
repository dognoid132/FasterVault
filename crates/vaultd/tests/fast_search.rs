#![cfg(unix)]

mod support;
use serde_json::Value;
use std::sync::Arc;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::Duration,
};
use support::FakeVectors;

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
    vault: PathBuf,
    config: PathBuf,
    vectors: Arc<FakeVectors>,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "fastervault-e2e-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir(root.join("elsewhere")).unwrap();
        let data = root.join("data");
        let config = root.join("vaultd.toml");
        fs::write(
            &config,
            format!("vault_path = {vault:?}\ndata_dir = {data:?}\nlisten_addr = \"127.0.0.1:0\"\n"),
        )
        .unwrap();
        Self {
            root,
            vault,
            config,
            vectors: Arc::new(FakeVectors::default()),
        }
    }
    fn cli(&self, server: &str, command: &[&str], scope: &[&str]) -> Output {
        let binary = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("vault");
        Command::new(binary)
            .args(command)
            .arg("--server")
            .arg(server)
            .args(scope)
            .current_dir(&self.vault)
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .env("NO_PROXY", "")
            .output()
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
// The real CLI talks to the production router and service; only Cloud is replaced.
struct Daemon {
    address: String,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Daemon {
    fn start(f: &Fixture, _: &str) -> Self {
        Self::start_with_model(f, None)
    }
    fn start_with_model(f: &Fixture, llm: Option<Arc<dyn vaultd::llm::LanguageModel>>) -> Self {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (shutdown, stop) = tokio::sync::oneshot::channel();
        let vault = f.vault.clone();
        let data = f.root.join("data");
        let vectors = f.vectors.clone();
        let thread = thread::spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let mut service = vaultd::service::VaultService::open(&vault, &data, vectors)
                        .await
                        .unwrap();
                    if let Some(llm) = llm {
                        service = service.with_language_model(llm);
                    }
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    ready_tx
                        .send(listener.local_addr().unwrap().to_string())
                        .unwrap();
                    axum::serve(listener, vaultd::http::build_router(service))
                        .with_graceful_shutdown(async {
                            let _ = stop.await;
                        })
                        .await
                        .unwrap();
                });
        });
        Self {
            address: ready_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            shutdown: Some(shutdown),
            thread: Some(thread),
        }
    }
    fn address(&mut self) -> String {
        self.address.clone()
    }
    fn stop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
    }
}
fn json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
fn failed(output: Output, message: &str) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(message),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn real_cli_indexes_searches_restarts_and_updates_one_configured_vault() {
    let f = Fixture::new();
    fs::write(
        f.vault.join("a.md"),
        "# Rust\n\n任务取消 CancellationToken\n",
    )
    .unwrap();
    fs::write(f.vault.join("b.md"), "beta").unwrap();
    let mut daemon = Daemon::start(&f, "first");
    let address = daemon.address();
    assert_eq!(
        json(f.cli(&address, &["status", "--json"], &[]))["index_ready"],
        false
    );
    let indexed = json(f.cli(&address, &["index", "--json"], &[]));
    assert_eq!(indexed["import"]["added"], 2);
    assert_eq!(
        json(f.cli(&address, &["status", "--json"], &[]))["index_ready"],
        true
    );
    let english = json(f.cli(&address, &["search", "CancellationToken", "--json"], &[]));
    let chinese = json(f.cli(
        &address,
        &["search", "任务取消", "--json"],
        &["--files", "a.md", "--files", "a.md"],
    ));
    assert_eq!(english[0]["stored"], chinese[0]["stored"]);
    let semantic = json(f.cli(
        &address,
        &[
            "search",
            "有关任务中止的笔记",
            "--mode",
            "semantic",
            "--json",
        ],
        &["--files", "a.md"],
    ));
    let hybrid = json(f.cli(
        &address,
        &["search", "有关任务中止的笔记", "--mode", "hybrid", "--json"],
        &["--files", "a.md"],
    ));
    assert_eq!(hybrid[0]["stored"], english[0]["stored"]);
    assert_eq!(semantic[0]["stored"], english[0]["stored"]);
    assert_eq!(chinese.as_array().unwrap().len(), 1);
    assert_eq!(english[0]["stored"]["chunk"]["start_line"], 3);
    let text = f.cli(&address, &["search", "任务取消"], &[]);
    assert!(text.status.success());
    assert!(String::from_utf8_lossy(&text.stdout).contains("a.md:3-3"));
    let explicit = f.vault.to_str().unwrap();
    assert_eq!(
        json(f.cli(
            &address,
            &["search", "CancellationToken", "--json"],
            &[
                "--vault",
                explicit,
                "--files",
                f.vault.join("a.md").to_str().unwrap()
            ]
        ))[0]["stored"],
        english[0]["stored"]
    );
    daemon.stop();
    let mut daemon = Daemon::start(&f, "restarted");
    let address = daemon.address();
    assert_eq!(
        json(f.cli(&address, &["status", "--json"], &[]))["index_ready"],
        true
    );
    assert_eq!(
        json(f.cli(&address, &["search", "CancellationToken", "--json"], &[]))[0]["stored"],
        english[0]["stored"]
    );
    fs::remove_file(f.vault.join("b.md")).unwrap();
    assert_eq!(
        json(f.cli(
            &address,
            &["search", "beta", "--json"],
            &["--files", f.vault.join("b.md").to_str().unwrap()]
        ))
        .as_array()
        .unwrap()
        .len(),
        1
    );
    assert_eq!(
        json(f.cli(
            &address,
            &["search", "beta", "--json"],
            &["--files", "b.md"]
        ))
        .as_array()
        .unwrap()
        .len(),
        1
    );
    fs::write(f.vault.join("a.md"), "updated gamma").unwrap();
    assert_eq!(
        json(f.cli(&address, &["index", "--json"], &["--files", "a.md"]))["import"]["updated"],
        1
    );
    assert_eq!(
        json(f.cli(
            &address,
            &["search", "beta", "--json"],
            &["--files", "b.md"]
        ))
        .as_array()
        .unwrap()
        .len(),
        1
    );
    let full = json(f.cli(&address, &["index", "--json"], &[]));
    assert_eq!(full["import"]["deleted"], 1);
    assert_eq!(
        json(f.cli(&address, &["search", "beta", "--json"], &[])),
        serde_json::json!([])
    );
    assert_eq!(
        json(f.cli(&address, &["search", "gamma", "--json"], &[]))
            .as_array()
            .unwrap()
            .len(),
        1
    );
    fs::rename(f.vault.join("a.md"), f.vault.join("renamed.md")).unwrap();
    json(f.cli(&address, &["index", "--json"], &[]));
    assert_eq!(
        json(f.cli(&address, &["search", "gamma", "--json"], &[]))[0]["stored"]["chunk"]["file_path"],
        "renamed.md"
    );
    failed(
        f.cli(&address, &["index"], &["--files", "missing.md"]),
        "No such file",
    );
    failed(
        f.cli(&address, &["search", "unknown:gamma", "--json"], &[]),
        "invalid query",
    );
    failed(
        f.cli(
            &address,
            &["search", "gamma", "--json"],
            &["--files", "../outside.md"],
        ),
        "..",
    );
    failed(
        f.cli(
            &address,
            &["search", "gamma", "--json"],
            &["--vault", f.root.join("elsewhere").to_str().unwrap()],
        ),
        "Vault mismatch",
    );
    failed(
        f.cli(&address, &["index", "--rebuild"], &[]),
        "unexpected argument",
    );
    failed(
        f.cli(&address, &["search", "gamma", "--tag", "rust"], &[]),
        "unexpected argument",
    );
    failed(
        f.cli("127.0.0.1:1", &["search", "gamma"], &[]),
        "cannot connect to vaultd",
    );
    daemon.stop();
}

#[test]
fn corrupt_database_prevents_listening() {
    let f = Fixture::new();
    fs::create_dir(f.root.join("data")).unwrap();
    fs::write(f.root.join("data/metadata.sqlite"), "not sqlite").unwrap();
    let qdrant = f.root.join("qdrant.toml");
    fs::write(
        &qdrant,
        "endpoint = \"https://127.0.0.1:1\"\napi_key = \"test-key\"\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_vaultd"))
        .arg("--config")
        .arg(&f.config)
        .arg("--qdrant-config")
        .arg(qdrant)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(log.contains("vaultd failed"));
    assert!(!log.contains("vaultd listening"));
}

#[test]
fn real_cli_context_uses_deleted_snapshot_sources_and_preserves_text_and_json() {
    let f = Fixture::new();
    let folder = f.vault.join("nested");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("note.md"), "# Rust\n\nalpha 中文\n").unwrap();
    fs::write(f.vault.join("other.md"), "alpha OUTSIDE SCOPE").unwrap();
    let mut daemon = Daemon::start(&f, "healthy");
    let address = daemon.address();
    json(f.cli(&address, &["index", "--json"], &[]));
    fs::write(folder.join("note.md"), "beta edited on disk").unwrap();
    fs::remove_file(folder.join("note.md")).unwrap();
    fs::remove_dir(folder).unwrap();
    let scope = ["--files", "nested/note.md"];
    let mut expected = String::new();
    for mode in ["keyword", "semantic", "hybrid"] {
        let response = json(f.cli(
            &address,
            &[
                "context",
                "alpha",
                "--mode",
                mode,
                "--limit",
                "1",
                "--max-chars",
                "8000",
                "--json",
            ],
            &scope,
        ));
        assert_eq!(response.as_object().unwrap().len(), 1);
        let text = response["context"].as_str().unwrap();
        assert_eq!(text, "[1] nested/note.md:3-3\n\nalpha 中文\n");
        expected = text.into();
    }
    f.vectors.search_calls.lock().unwrap().clear();
    let text = f.cli(&address, &["context", "alpha", "--limit", "1"], &scope);
    assert!(
        text.status.success(),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    assert_eq!(
        String::from_utf8(text.stdout).unwrap(),
        format!("{expected}\n")
    );
    assert_eq!(f.vectors.search_calls.lock().unwrap().len(), 2);
    for args in [
        vec!["context", "alpha", "--max-chars", "1", "--json"],
        vec!["context", "zzzznomatch", "--mode", "keyword", "--json"],
    ] {
        assert_eq!(
            json(f.cli(&address, &args, &scope)),
            serde_json::json!({"context":""})
        );
    }
    for args in [
        vec!["context", "alpha", "--max-chars", "0"],
        vec!["context", "alpha", "--max-chars", "-1"],
        vec!["context", "alpha", "--max-chars", "abc"],
        vec!["context", "alpha", "--limit", "0"],
        vec!["context", "alpha", "--limit", "51"],
    ] {
        let output = f.cli("127.0.0.1:1", &args, &[]);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("cannot connect"));
    }
    failed(
        f.cli("127.0.0.1:1", &["context", "alpha", "--json"], &scope),
        "cannot connect to vaultd",
    );
}

#[test]
fn real_cli_ask_uses_context_and_model_with_snapshot_scope_and_typed_failures() {
    let f = Fixture::new();
    fs::create_dir(f.vault.join("nested")).unwrap();
    fs::write(f.vault.join("nested/note.md"), "# Rust\n\nalpha 中文\n").unwrap();
    fs::write(f.vault.join("other.md"), "alpha EXCLUDED").unwrap();
    let llm = Arc::new(support::FakeLanguageModel::default());
    let mut daemon = Daemon::start_with_model(&f, Some(llm.clone()));
    let address = daemon.address();
    json(f.cli(&address, &["index", "--json"], &[]));
    fs::remove_file(f.vault.join("nested/note.md")).unwrap();
    fs::remove_dir(f.vault.join("nested")).unwrap();
    let scope = ["--files", "nested/note.md"];
    let expected = "公开回答。[1]\n\n来源：\n[1] nested/note.md:3-3";
    for mode in ["keyword", "semantic", "hybrid"] {
        assert_eq!(
            json(f.cli(
                &address,
                &[
                    "ask",
                    "alpha",
                    "--mode",
                    mode,
                    "--limit",
                    "1",
                    "--max-chars",
                    "8000",
                    "--json"
                ],
                &scope
            )),
            serde_json::json!({"answer":expected})
        );
    }
    f.vectors.search_calls.lock().unwrap().clear();
    let text = f.cli(&address, &["ask", "alpha"], &scope);
    assert!(
        text.status.success(),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    assert_eq!(
        String::from_utf8(text.stdout).unwrap(),
        format!("{expected}\n")
    );
    assert_eq!(f.vectors.search_calls.lock().unwrap().len(), 2);
    assert_eq!(llm.calls.lock().unwrap().len(), 4);
    assert!(
        llm.calls
            .lock()
            .unwrap()
            .iter()
            .all(|(_, user)| user.contains("alpha 中文") && !user.contains("EXCLUDED"))
    );
    assert_eq!(
        json(f.cli(
            &address,
            &["ask", "alpha", "--max-chars", "1", "--json"],
            &scope
        ))["answer"],
        vaultd::service::INSUFFICIENT_EVIDENCE
    );
    assert_eq!(llm.calls.lock().unwrap().len(), 4);
    *llm.result.lock().unwrap() = Err(vaultd::llm::LlmError::Authentication);
    failed(
        f.cli(&address, &["ask", "alpha", "--json"], &scope),
        "authentication",
    );
    *llm.result.lock().unwrap() = Ok("fake source [99]".into());
    failed(
        f.cli(&address, &["ask", "alpha", "--json"], &scope),
        "invalid citations",
    );
    f.vectors.fail_apply.store(true, Ordering::SeqCst);
    failed(
        f.cli(&address, &["index", "--json"], &[]),
        "run index again",
    );
    failed(
        f.cli(&address, &["ask", "alpha", "--json"], &scope),
        "run index again to repair",
    );
    for args in [
        vec!["ask", "alpha", "--max-chars", "0"],
        vec!["ask", "alpha", "--limit", "51"],
        vec!["ask", "alpha", "--unknown"],
        vec!["ask", "alpha", "--timeout-secs", "120"],
    ] {
        let output = f.cli("127.0.0.1:1", &args, &[]);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("cannot connect"));
    }
    failed(
        f.cli("127.0.0.1:1", &["ask", "alpha", "--json"], &scope),
        "cannot connect to vaultd",
    );
}

#[test]
fn real_cli_reports_pending_after_restart_and_repairs_without_mixing_statistics() {
    use std::sync::atomic::Ordering::SeqCst;
    let f = Fixture::new();
    fs::write(f.vault.join("a.md"), "alpha").unwrap();
    let mut daemon = Daemon::start(&f, "healthy");
    let address = daemon.address();
    json(f.cli(&address, &["index", "--json"], &[]));
    fs::write(f.vault.join("a.md"), "bravo").unwrap();
    f.vectors.fail_apply.store(true, SeqCst);
    failed(
        f.cli(&address, &["index", "--json"], &[]),
        "run index again",
    );
    let status = json(f.cli(&address, &["status", "--json"], &[]));
    assert_eq!(status["index_state"], "needs_repair");
    assert_eq!(status["index_ready"], false);
    failed(
        f.cli(&address, &["search", "alpha", "--json"], &[]),
        "run index again to repair",
    );
    failed(
        f.cli(&address, &["context", "alpha", "--json"], &[]),
        "run index again to repair",
    );
    daemon.stop();
    f.vectors.fail_connect.store(true, SeqCst);
    let mut daemon = Daemon::start(&f, "pending-offline");
    let address = daemon.address();
    let status = f.cli(&address, &["status"], &[]);
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("index_state: needs_repair"));
    fs::write(f.vault.join("a.md"), "charlie").unwrap();
    f.vectors.fail_connect.store(false, SeqCst);
    f.vectors.fail_apply.store(false, SeqCst);
    let response = json(f.cli(&address, &["index", "--json"], &[]));
    assert_eq!(response["import"]["updated"], 1);
    assert!(response.get("recovered").is_none());
    assert_eq!(
        json(f.cli(&address, &["status", "--json"], &[]))["index_state"],
        "ready"
    );
    assert_eq!(
        json(f.cli(&address, &["search", "charlie", "--json"], &[]))
            .as_array()
            .unwrap()
            .len(),
        1
    );
    daemon.stop();
}
