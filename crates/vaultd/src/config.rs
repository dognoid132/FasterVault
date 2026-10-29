use serde::Deserialize;
use std::{
    error::Error,
    fmt, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};
use vaultd::{ChunkingConfig, qdrant::COLLECTION, retrieval::RankingConfig};

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DaemonConfig {
    pub vault_path: PathBuf,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    pub listen_addr: SocketAddr,
    #[serde(default = "default_collection")]
    pub collection: String,
    #[serde(default)]
    pub chunking: ChunkingConfig,
    #[serde(default)]
    pub ranking: RankingConfig,
}

fn default_collection() -> String {
    COLLECTION.to_owned()
}

fn default_data_dir() -> PathBuf {
    PathBuf::from(".fastervault")
}

#[derive(Debug)]
pub struct ConfigError(String);

impl ConfigError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl Error for ConfigError {}

impl DaemonConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.chunking
            .validate()
            .map_err(|error| ConfigError::new(error.to_string()))?;
        self.ranking.validate().map_err(ConfigError::new)?;
        if !self.vault_path.is_dir() {
            return Err(ConfigError::new(format!(
                "vault_path is not a directory: {}",
                self.vault_path.display()
            )));
        }

        if !self.listen_addr.ip().is_loopback() {
            return Err(ConfigError::new("listen_addr must use a loopback address"));
        }

        Ok(())
    }
}

pub fn load_config(path: &Path) -> Result<DaemonConfig, ConfigError> {
    let text = fs::read_to_string(path).map_err(|error| {
        ConfigError::new(format!("cannot read config '{}': {error}", path.display()))
    })?;

    let mut config: DaemonConfig = toml::from_str(&text).map_err(|error| {
        ConfigError::new(format!(
            "cannot parse TOML config '{}': {error}",
            path.display()
        ))
    })?;

    config.validate()?;

    // Resolve relative paths against the daemon's startup working directory.
    config.vault_path = fs::canonicalize(&config.vault_path).map_err(|error| {
        ConfigError::new(format!(
            "cannot resolve Vault '{}': {error}",
            config.vault_path.display()
        ))
    })?;

    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::{DaemonConfig, load_config};
    use std::{env, fs, path::PathBuf, process, time::SystemTime};

    fn temporary_directory(test_name: &str) -> PathBuf {
        let timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        env::temp_dir().join(format!(
            "fastervault-{test_name}-{}-{timestamp}",
            process::id()
        ))
    }

    #[test]
    fn rejects_non_loopback_addresses() {
        for address in ["0.0.0.0:7878", "[::]:7878", "192.0.2.1:7878"] {
            let config = DaemonConfig {
                vault_path: env::current_dir().unwrap(),
                data_dir: super::default_data_dir(),
                listen_addr: address.parse().unwrap(),
                collection: super::default_collection(),
                chunking: Default::default(),
                ranking: Default::default(),
            };
            assert!(
                config
                    .validate()
                    .unwrap_err()
                    .to_string()
                    .contains("loopback")
            );
        }
    }

    #[test]
    fn accepts_ipv4_and_ipv6_loopback_addresses() {
        for address in ["127.0.0.1:7878", "[::1]:7878", "127.0.0.1:0"] {
            let config = DaemonConfig {
                vault_path: env::current_dir().unwrap(),
                data_dir: super::default_data_dir(),
                listen_addr: address.parse().unwrap(),
                collection: super::default_collection(),
                chunking: Default::default(),
                ranking: Default::default(),
            };
            config.validate().unwrap();
        }
    }

    #[test]
    fn loads_valid_config() {
        let root = temporary_directory("valid-config");
        let vault = root.join("vault");
        let config_path = root.join("vaultd.toml");

        fs::create_dir_all(&vault).unwrap();
        fs::write(
            &config_path,
            format!(
                "vault_path = {:?}\nlisten_addr = \"127.0.0.1:7878\"\n",
                vault
            ),
        )
        .unwrap();

        let config = load_config(&config_path).unwrap();

        assert_eq!(config.vault_path, fs::canonicalize(&vault).unwrap());
        assert_eq!(config.listen_addr, "127.0.0.1:7878".parse().unwrap());
        assert_eq!(config.collection, vaultd::qdrant::COLLECTION);
        assert_eq!(config.chunking, vaultd::ChunkingConfig::default());
        assert_eq!(config.ranking, vaultd::retrieval::RankingConfig::default());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn partial_settings_override_only_supplied_fields() {
        let config: DaemonConfig = toml::from_str(&format!(
            r#"vault_path = {:?}
listen_addr = "127.0.0.1:7878"
collection = "fastervault_experiment"
[chunking]
max_tokens = 256
[ranking]
default_limit = 2
candidate_count = 40
title_weight = 1.0
rrf_k = 30
"#,
            env::current_dir().unwrap()
        ))
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.collection, "fastervault_experiment");
        assert_eq!(config.chunking.max_tokens, 256);
        assert_eq!(config.chunking.target_tokens, 256);
        assert_eq!(config.chunking.overlap_tokens, 32);
        assert_eq!(config.chunking.title_tokens, 96);
        assert_eq!(config.ranking.default_limit, 2);
        assert_eq!(config.ranking.candidate_count, Some(40));
        assert_eq!(config.ranking.title_weight, 1.0);
        assert_eq!(config.ranking.rrf_k, 30);
        assert_eq!(config.ranking.body_weight, 1.0);
    }

    #[test]
    fn rejects_unknown_fields_and_invalid_retrieval_settings() {
        let root = temporary_directory("invalid-retrieval-config");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("vaultd.toml");
        let base = format!("vault_path = {root:?}\nlisten_addr = \"127.0.0.1:0\"\n");
        for (settings, expected) in [
            ("collectoin = \"typo\"", "collectoin"),
            ("[chunking]\nmax_token = 256", "max_token"),
            ("[ranking]\ncandidate_counts = 40", "candidate_counts"),
            ("[chunking]\nmax_tokens = 128", "chunking token budgets"),
            ("[chunking]\nmax_tokens = 513", "chunking token budgets"),
            ("[ranking]\ndefault_limit = 0", "retrieval limit"),
            ("[ranking]\ndefault_limit = 51", "retrieval limit"),
            ("[ranking]\ncandidate_count = 201", "retrieval limit"),
            ("[ranking]\nrrf_k = 0", "RRF settings"),
            ("[ranking]\ntitle_weight = nan", "weights"),
        ] {
            fs::write(&path, format!("{base}{settings}\n")).unwrap();
            let error = load_config(&path).unwrap_err().to_string();
            assert!(error.contains(expected), "{settings}: {error}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_missing_vault_directory() {
        let config = DaemonConfig {
            vault_path: temporary_directory("missing-vault"),
            data_dir: super::default_data_dir(),
            listen_addr: "127.0.0.1:7878".parse().unwrap(),
            collection: super::default_collection(),
            chunking: Default::default(),
            ranking: Default::default(),
        };

        let error = config.validate().unwrap_err();

        assert!(error.to_string().contains("vault_path is not a directory"));
    }

    #[test]
    fn rejects_invalid_listen_address() {
        let root = temporary_directory("invalid-address");
        fs::create_dir_all(&root).unwrap();
        let config_path = root.join("vaultd.toml");
        fs::write(
            &config_path,
            format!("vault_path = {root:?}\nlisten_addr = \"not-an-address\"\n"),
        )
        .unwrap();

        let error = load_config(&config_path).unwrap_err();

        assert!(error.to_string().contains("cannot parse TOML config"));
        assert!(error.to_string().contains("listen_addr"));
        fs::remove_dir_all(root).unwrap();
    }
}
