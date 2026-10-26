#![cfg(unix)]

use std::{
    env,
    fs::{self, File},
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new() -> Self {
        let timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = env::temp_dir().join(format!(
            "fastervault-lifecycle-{}-{timestamp}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self { path }
    }

    fn write_config(&self, address: SocketAddr) -> PathBuf {
        let vault = self.path.join("vault");
        fs::create_dir(&vault).unwrap();

        let config = self.path.join("vaultd.toml");
        let data = self.path.join("data");
        let text =
            format!("vault_path = {vault:?}\ndata_dir = {data:?}\nlisten_addr = \"{address}\"\n");
        fs::write(&config, text).unwrap();
        config
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct Daemon {
    child: Child,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl Daemon {
    fn spawn(config: &Path, directory: &TestDirectory) -> Self {
        let stdout = directory.path.join("stdout.log");
        let stderr = directory.path.join("stderr.log");
        let child = Command::new(env!("CARGO_BIN_EXE_vaultd"))
            .arg("--config")
            .arg(config)
            .env("RUST_LOG", "info")
            .stdout(Stdio::from(File::create(&stdout).unwrap()))
            .stderr(Stdio::from(File::create(&stderr).unwrap()))
            .spawn()
            .unwrap();

        Self {
            child,
            stdout,
            stderr,
        }
    }

    fn stderr_text(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap()
    }

    fn wait_for_listener(&mut self) -> SocketAddr {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let logs = self.stderr_text();
            if let Some(address) = logs
                .split_whitespace()
                .find_map(|word| word.strip_prefix("listen_addr="))
            {
                return address.parse().unwrap();
            }

            assert!(
                self.child.try_wait().unwrap().is_none(),
                "daemon exited before listening: {logs}"
            );
            assert!(Instant::now() < deadline, "startup timed out: {logs}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not exit: {}",
                self.stderr_text()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Reap only the child created by this test, including on assertion failure.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn get_json(address: SocketAddr, path: &str) -> serde_json::Value {
    let timeout = Duration::from_secs(2);
    let mut stream = TcpStream::connect_timeout(&address, timeout).unwrap();
    stream.set_read_timeout(Some(timeout)).unwrap();
    stream.set_write_timeout(Some(timeout)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();

    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 OK"), "{response}");
    serde_json::from_str(body).unwrap()
}

#[test]
fn logs_to_stderr_and_exits_cleanly_on_ctrl_c() {
    let directory = TestDirectory::new();
    let config = directory.write_config("127.0.0.1:0".parse().unwrap());
    let mut daemon = Daemon::spawn(&config, &directory);
    let address = daemon.wait_for_listener();

    assert_eq!(
        get_json(address, "/health"),
        serde_json::json!({ "status": "ok" })
    );
    assert_eq!(
        get_json(address, "/v1/status"),
        serde_json::json!({
            "service": "vaultd",
            "version": env!("CARGO_PKG_VERSION"),
            "vault_path": fs::canonicalize(directory.path.join("vault")).unwrap().display().to_string(),
            "index_ready": false
        })
    );

    let signal_status = Command::new("kill")
        .arg("-INT")
        .arg(daemon.child.id().to_string())
        .status()
        .unwrap();
    assert!(signal_status.success());
    assert!(daemon.wait_for_exit().success());

    let logs = daemon.stderr_text();
    for expected in [
        "vaultd starting",
        "vault configured",
        "vault_path=",
        "vaultd listening",
        "listen_addr=",
        "Ctrl-C received; shutting down",
        "vaultd stopped",
    ] {
        assert!(logs.contains(expected), "missing {expected}: {logs}");
    }
    assert!(fs::read_to_string(&daemon.stdout).unwrap().is_empty());
    assert!(TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_err());
    TcpListener::bind(address).expect("the daemon must release its listening port");
}

#[test]
fn occupied_port_returns_failure_without_panicking() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let directory = TestDirectory::new();
    let config = directory.write_config(address);
    let mut daemon = Daemon::spawn(&config, &directory);

    assert_eq!(daemon.wait_for_exit().code(), Some(1));

    let logs = daemon.stderr_text();
    assert!(logs.contains("vaultd failed"), "{logs}");
    assert!(logs.contains(&format!("cannot bind {address}")), "{logs}");
    assert!(!logs.contains("panicked"), "{logs}");
    assert!(!logs.contains("vaultd listening"), "{logs}");
    assert!(fs::read_to_string(&daemon.stdout).unwrap().is_empty());
}
