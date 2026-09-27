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
    pub listen_addr: String,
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

        self.listen_addr.parse::<SocketAddr>().map_err(|error| {
            ConfigError::new(format!(
                "invalid listen_addr '{}': {error}",
                self.listen_addr
            ))
        })?;

        Ok(())
    }
}

pub fn load_config(path: &Path) -> Result<DaemonConfig, ConfigError> {
    let text = fs::read_to_string(path).map_err(|error| {
        ConfigError::new(format!("cannot read config '{}': {error}", path.display()))
    })?;

    let config: DaemonConfig = toml::from_str(&text).map_err(|error| {
        ConfigError::new(format!(
            "cannot parse TOML config '{}': {error}",
            path.display()
        ))
    })?;

    config.validate()?;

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

        assert_eq!(config.vault_path, vault);
        assert_eq!(config.listen_addr, "127.0.0.1:7878");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_missing_vault_directory() {
        let config = DaemonConfig {
            vault_path: temporary_directory("missing-vault"),
            listen_addr: "127.0.0.1:7878".to_owned(),
        };

        let error = config.validate().unwrap_err();

        assert!(error.to_string().contains("vault_path is not a directory"));
    }

    #[test]
    fn rejects_invalid_listen_address() {
        let config = DaemonConfig {
            vault_path: env::current_dir().unwrap(),
            listen_addr: "not-an-address".to_owned(),
        };

        let error = config.validate().unwrap_err();

        assert!(error.to_string().contains("invalid listen_addr"));
    }
}
