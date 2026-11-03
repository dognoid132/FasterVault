use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    cloud: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "fastervault-startup-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let config = root.join("vaultd.toml");
        fs::write(
            &config,
            format!(
                "vault_path = {vault:?}\ndata_dir = {:?}\nlisten_addr = \"127.0.0.1:0\"\n",
                root.join("data")
            ),
        )
        .unwrap();
        Self {
            config,
            cloud: root.join("qdrant.toml"),
            root,
        }
    }
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vaultd"));
        command
            .arg("--config")
            .arg(&self.config)
            .env("RUST_LOG", "info");
        command
    }
    fn fails(&self, expected: &str) {
        let output = self
            .command()
            .arg("--qdrant-config")
            .arg(&self.cloud)
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{log}");
        assert!(output.stdout.is_empty());
        assert!(log.contains(expected), "{log}");
        assert!(!log.contains("vaultd listening"), "{log}");
        assert!(!log.contains("SENTINEL_SECRET"), "credential leaked");
        assert!(!log.contains("panicked"), "{log}");
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn cloud_config_is_required_before_listening() {
    let f = Fixture::new();
    let output = f.command().output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--qdrant-config"));
    f.fails("cannot read Qdrant config");
}
#[test]
fn malformed_config_never_prints_secret() {
    let f = Fixture::new();
    fs::write(
        &f.cloud,
        "endpoint = \"https://example.invalid:6334\"\napi_key = SENTINEL_SECRET\n",
    )
    .unwrap();
    f.fails("invalid Qdrant config TOML");
}

#[test]
fn malformed_or_invalid_llm_configuration_fails_before_network_without_secret_leaks() {
    let f = Fixture::new();
    let base = fs::read_to_string(&f.config).unwrap();
    for llm in [
        "[llm]\napi_key = SENTINEL_SECRET",
        "[llm]\nprovider = \"deepseek\"\nbase_url = \"http://SENTINEL_SECRET@example.com\"\nmodel = \"deepseek-flash\"\napi_key = \"SENTINEL_SECRET\"\ntimeout_secs = 60\nmax_output_tokens = 1024",
    ] {
        fs::write(&f.config, format!("{base}{llm}\n")).unwrap();
        f.fails(if llm.contains("base_url") {
            "llm.base_url"
        } else {
            "cannot parse TOML config"
        });
    }
}
#[test]
fn unreachable_cloud_prevents_listening_without_printing_secret() {
    let f = Fixture::new();
    fs::write(
        &f.cloud,
        "endpoint = \"https://127.0.0.1:1\"\napi_key = \"SENTINEL_SECRET\"\n",
    )
    .unwrap();
    f.fails("cannot contact Qdrant");
}

#[test]
fn daemon_passes_custom_chunking_to_storage_before_contacting_cloud() {
    use std::io::Write;
    let f = Fixture::new();
    writeln!(
        fs::OpenOptions::new().append(true).open(&f.config).unwrap(),
        "collection = \"fastervault_custom\"\n[chunking]\nmax_tokens = 256\n[ranking]\ndefault_limit = 2"
    ).unwrap();
    fs::write(
        &f.cloud,
        "endpoint = \"https://127.0.0.1:1\"\napi_key = \"SENTINEL_SECRET\"\n",
    )
    .unwrap();
    f.fails("cannot contact Qdrant");
    let custom = vaultd::ChunkingConfig {
        max_tokens: 256,
        ..Default::default()
    };
    assert!(
        vaultd::storage::SqliteStore::open_existing_with_config(
            &f.root.join("data/metadata.sqlite"),
            custom,
        )
        .is_ok()
    );
    assert!(
        vaultd::storage::SqliteStore::open_existing(&f.root.join("data/metadata.sqlite"),).is_err()
    );
}

#[test]
fn missing_or_modified_tokenizer_requires_explicit_initialization_before_listening() {
    let f = Fixture::new();
    fs::write(
        &f.cloud,
        "endpoint = \"https://127.0.0.1:1\"\napi_key = \"SENTINEL_SECRET\"\n",
    )
    .unwrap();
    let asset = f.root.join("tokenizer.json");
    for (bytes, expected) in [
        (None, "prepare_tokenizer"),
        (Some("{}"), "checksum mismatch"),
    ] {
        if let Some(bytes) = bytes {
            fs::write(&asset, bytes).unwrap();
        }
        let output = f
            .command()
            .arg("--qdrant-config")
            .arg(&f.cloud)
            .env("FASTERVAULT_TOKENIZER", &asset)
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(log.contains(expected), "{log}");
        assert!(!log.contains("vaultd listening"));
        assert!(!log.contains("SENTINEL_SECRET"));
    }
}
