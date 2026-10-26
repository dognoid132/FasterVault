use serde::Deserialize;
use std::{
    error::Error,
    fmt, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

#[derive(Debug, Deserialize, PartialEq)]
pub struct DaemonConfig {
    pub vault_path: PathBuf,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    pub listen_addr: SocketAddr,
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

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_missing_vault_directory() {
        let config = DaemonConfig {
            vault_path: temporary_directory("missing-vault"),
            data_dir: super::default_data_dir(),
            listen_addr: "127.0.0.1:7878".parse().unwrap(),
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
