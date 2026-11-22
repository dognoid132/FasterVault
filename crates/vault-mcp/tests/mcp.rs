use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    response::IntoResponse,
};
use rmcp::{
    ServiceExt,
    model::{CallToolRequestParams, CallToolResult},
    service::RunningService,
    transport::TokioChildProcess,
};
use serde_json::{Value, json};
use std::{
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "vault-mcp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(fs::canonicalize(path).unwrap())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn client(f: &Fixture, address: SocketAddr) -> RunningService<rmcp::RoleClient, ()> {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_vault-mcp"));
    command
        .arg("--vault")
        .arg(&f.0)
        .arg("--server")
        .arg(address.to_string())
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .env("NO_PROXY", "");
    tokio::time::timeout(
        Duration::from_secs(10),
        ().serve(TokioChildProcess::new(command).unwrap()),
    )
    .await
    .unwrap()
    .unwrap()
}

async fn call(
    client: &RunningService<rmcp::RoleClient, ()>,
    name: &str,
    arguments: Value,
) -> CallToolResult {
    tokio::time::timeout(
        Duration::from_secs(5),
        client.call_tool(
            CallToolRequestParams::new(name.to_owned())
                .with_arguments(arguments.as_object().unwrap().clone()),
        ),
    )
    .await
    .unwrap()
    .unwrap()
}
fn text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .map(|block| block.as_text().unwrap().text.as_str())
        .collect::<Vec<_>>()
        .join("")
}

#[tokio::test]
async fn offline_daemon_still_allows_four_tool_discovery_and_errors_do_not_end_session() {
    let f = Fixture::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let client = client(&f, address).await;
    let tools = client.list_all_tools().await.unwrap();
    let mut names: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    names.sort();
    assert_eq!(
        names,
        ["vault_ask", "vault_context", "vault_search", "vault_status"]
    );
    for tool in &tools {
        assert_eq!(
            tool.annotations.as_ref().unwrap().read_only_hint,
            Some(true)
        );
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&json!(false))
        );
    }
    let schema = serde_json::to_value(
        &tools
            .iter()
            .find(|t| t.name == "vault_context")
            .unwrap()
            .input_schema,
    )
    .unwrap();
    assert_eq!(schema["required"], json!(["query"]));
    assert!(schema.to_string().contains("maximum"));
    for name in names {
        let arguments = if name == "vault_status" {
            json!({})
        } else {
            json!({"query":"public question"})
        };
        let result = call(&client, name, arguments).await;
        assert_eq!(result.is_error, Some(true));
        assert!(text(&result).contains("daemon_unavailable"));
    }
    assert_eq!(client.list_all_tools().await.unwrap().len(), 4);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn four_tools_preserve_routes_defaults_scope_responses_and_daemon_errors() {
    let f = Fixture::new();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let failure = Arc::new(Mutex::new(None::<(u16, Value)>));
    let captured = requests.clone();
    let injected = failure.clone();
    let vault = f.0.clone();
    let app = Router::new().fallback(move |request: Request<Body>| {
        let captured = captured.clone(); let injected = injected.clone(); let vault = vault.clone();
        async move {
            let path = request.uri().path().to_owned(); let method = request.method().to_string();
            let bytes = to_bytes(request.into_body(), 100_000).await.unwrap();
            let body = if bytes.is_empty() { json!({}) } else { serde_json::from_slice(&bytes).unwrap() };
            captured.lock().unwrap().push((method, path.clone(), body));
            if let Some((status, body)) = injected.lock().unwrap().clone() { return (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response(); }
            let body = match path.as_str() {
                "/v1/status" => json!({"service":"vaultd","version":"test","vault_path":vault,"index_ready":true,"index_state":"ready"}),
                "/v1/search" => json!([]),
                "/v1/context" => json!({"context":""}),
                "/v1/ask" => json!({"answer":"Public answer [1]\n\n来源：\n[1] note.md:1-2"}),
                _ => panic!("unexpected route {path}"),
            };
            axum::Json(body).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let daemon = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = client(&f, address).await;
    for (name, expected) in [
        ("vault_search", "[]"),
        ("vault_context", ""),
        ("vault_ask", "Public answer [1]\n\n来源：\n[1] note.md:1-2"),
    ] {
        let result = call(&client, name, json!({"query":"question"})).await;
        assert_ne!(result.is_error, Some(true));
        assert_eq!(text(&result), expected);
    }
    let result = call(&client, "vault_status", json!({})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&text(&result)).unwrap()["index_state"],
        "ready"
    );
    {
        let captured = requests.lock().unwrap();
        assert_eq!(captured[0].0, "POST");
        assert_eq!(captured[0].1, "/v1/search");
        assert_eq!(captured[1].1, "/v1/context");
        assert_eq!(captured[2].1, "/v1/ask");
        assert_eq!(captured[3].0, "GET");
        assert_eq!(captured[3].1, "/v1/status");
        for (i, mode) in ["keyword", "hybrid", "hybrid"].iter().enumerate() {
            assert_eq!(captured[i].2["mode"], *mode);
            assert_eq!(captured[i].2["vault_path"], json!(f.0));
            assert_eq!(captured[i].2["files"], json!([]));
            assert!(captured[i].2.get("limit").is_none());
            assert!(captured[i].2.get("max_chars").is_none());
        }
    }
    for name in ["vault_context", "vault_ask"] {
        let result = call(&client, name, json!({"query":"q","files":["deleted/note.md"],"mode":"keyword","limit":3,"max_chars":7000})).await;
        assert_ne!(result.is_error, Some(true));
        let captured = requests.lock().unwrap();
        let request = &captured.last().unwrap().2;
        assert_eq!(request["files"], json!(["deleted/note.md"]));
        assert_eq!(request["limit"], 3);
        assert_eq!(request["max_chars"], 7000);
        assert_eq!(request["mode"], "keyword");
    }
    let result = call(&client, "vault_ask", json!({"query":"q","strategy":"plan_execute","files":["deleted/note.md"],"mode":"keyword","limit":3,"max_chars":7000})).await;
    assert_ne!(result.is_error, Some(true));
    {
        let captured = requests.lock().unwrap();
        let request = &captured.last().unwrap().2;
        assert_eq!(request["strategy"], "plan_execute");
        assert_eq!(request["files"], json!(["deleted/note.md"]));
        assert_eq!(request["mode"], "keyword");
        assert_eq!(request["limit"], 3);
        assert_eq!(request["max_chars"], 7000);
    }
    for (status, code) in [
        (409, "index_changed"),
        (502, "plan_invalid"),
        (502, "evidence_check_invalid"),
        (504, "run_timeout"),
        (409, "index_repair_required"),
        (400, "invalid_request"),
        (502, "llm_authentication"),
        (502, "llm_balance"),
        (429, "llm_rate_limited"),
        (504, "llm_timeout"),
        (503, "llm_not_configured"),
    ] {
        *failure.lock().unwrap() = Some((status, json!({"code":code,"message":"safe message"})));
        let result = call(&client, "vault_ask", json!({"query":"q"})).await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            serde_json::from_str::<Value>(&text(&result)).unwrap()["code"],
            code
        );
    }
    *failure.lock().unwrap() = Some((
        200,
        json!({"service":"vaultd","version":"test","vault_path":"/wrong-vault","index_ready":true,"index_state":"ready"}),
    ));
    let result = call(&client, "vault_status", json!({})).await;
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("vault_mismatch"));
    *failure.lock().unwrap() = Some((200, json!({"wrong":"shape"})));
    let result = call(&client, "vault_context", json!({"query":"q"})).await;
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("invalid_response"));
    let before = requests.lock().unwrap().len();
    for (name, args) in [
        ("vault_status", json!({"query":"illegal"})),
        ("vault_search", json!({"query":"q","max_chars":3})),
        ("vault_ask", json!({"query":"q","server":"127.0.0.1:1"})),
        ("vault_context", json!({"query":"q","mode":"bad"})),
        ("vault_search", json!({})),
        ("vault_search", json!({"query":"q","limit":"3"})),
    ] {
        let result = client
            .call_tool(
                CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone()),
            )
            .await;
        assert!(result.is_err() || result.unwrap().is_error == Some(true));
    }
    for args in [
        json!({"query":" "}),
        json!({"query":"q","limit":0}),
        json!({"query":"q","limit":51}),
        json!({"query":"q","max_chars":0}),
    ] {
        assert_eq!(
            call(&client, "vault_context", args).await.is_error,
            Some(true)
        );
    }
    assert_eq!(requests.lock().unwrap().len(), before);
    assert!(
        client
            .call_tool(CallToolRequestParams::new("index"))
            .await
            .is_err()
    );
    client.cancel().await.unwrap();
    daemon.abort();
}

#[tokio::test]
async fn invalid_startup_and_stdio_eof_exit_cleanly_without_protocol_noise() {
    let f = Fixture::new();
    for server in ["0.0.0.0:7878", "192.0.2.1:7878"] {
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_vault-mcp"))
            .arg("--vault")
            .arg(&f.0)
            .args(["--server", server])
            .output()
            .await
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("loopback"));
    }
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_vault-mcp"))
        .arg("--vault")
        .arg(&f.0)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdin.take());
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked"));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn eof_after_sdk_handshake_exits_without_requiring_daemon_or_kill() {
    let f = Fixture::new();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_vault-mcp"))
        .arg("--vault")
        .arg(&f.0)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let service = ().serve((stdout, stdin)).await.unwrap();
    assert_eq!(service.list_all_tools().await.unwrap().len(), 4);
    service.cancel().await.unwrap();
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
