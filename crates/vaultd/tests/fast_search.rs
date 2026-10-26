#![cfg(unix)]

use serde_json::Value;
use std::{
    fs::{self, File},
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
    vault: PathBuf,
    config: PathBuf,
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
struct Daemon {
    child: Child,
    log: PathBuf,
}
impl Daemon {
    fn start(f: &Fixture, label: &str) -> Self {
        let log = f.root.join(format!("{label}.log"));
        let child = Command::new(env!("CARGO_BIN_EXE_vaultd"))
            .args(["--config"])
            .arg(&f.config)
            .current_dir(f.root.join("elsewhere"))
            .env("RUST_LOG", "info")
            .stdout(Stdio::null())
            .stderr(Stdio::from(File::create(&log).unwrap()))
            .spawn()
            .unwrap();
        Self { child, log }
    }
    fn address(&mut self) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let log = fs::read_to_string(&self.log).unwrap();
            if let Some(address) = log
                .split_whitespace()
                .find_map(|word| word.strip_prefix("listen_addr="))
            {
                return address.to_owned();
            }
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "daemon exited: {log}"
            );
            assert!(Instant::now() < deadline, "startup timed out: {log}");
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn stop(&mut self) {
        assert!(
            Command::new("kill")
                .arg("-INT")
                .arg(self.child.id().to_string())
                .status()
                .unwrap()
                .success()
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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
    let mut daemon = Daemon::start(&f, "broken");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = daemon.child.try_wait().unwrap() {
            assert!(!status.success());
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let log = fs::read_to_string(&daemon.log).unwrap();
    assert!(log.contains("vaultd failed"));
    assert!(!log.contains("vaultd listening"));
}
