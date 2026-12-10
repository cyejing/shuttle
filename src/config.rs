//! shuttle configuration: the borer config plus the `rathole` block.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use borer_cli::config::{self as borer, load_yaml};
use serde::{Deserialize, Serialize};

use crate::rathole::config::{RatholeClientConfig, RatholeServerConfig};

/// Client config: optional local proxy plus optional NAT traversal services.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    #[serde(flatten)]
    pub borer: borer::ClientConfig,
    pub rathole: Option<RatholeClientConfig>,
}

impl ClientConfig {
    pub const DEFAULT_PATHS: &'static [&'static str] = &["client.yaml", "examples/client.yaml"];

    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        let (config, path): (Self, PathBuf) = load_yaml(path, Self::DEFAULT_PATHS)?;
        config
            .validate()
            .with_context(|| format!("invalid config {}", path.display()))?;
        Ok(config)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        self.borer.validate()?;
        if self.borer.proxy.is_none() && self.rathole.is_none() {
            bail!("nothing to run: configure `proxy` and/or `rathole`");
        }
        if let Some(rathole) = &self.rathole {
            rathole.services().context("invalid `rathole`")?;
        }
        Ok(())
    }
}

/// Server config: the borer server plus optional NAT traversal services.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(flatten)]
    pub borer: borer::ServerConfig,
    pub rathole: Option<RatholeServerConfig>,
}

impl ServerConfig {
    pub const DEFAULT_PATHS: &'static [&'static str] = &["server.yaml", "examples/server.yaml"];

    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        let (config, path): (Self, PathBuf) = load_yaml(path, Self::DEFAULT_PATHS)?;
        config
            .validate()
            .with_context(|| format!("invalid config {}", path.display()))?;
        Ok(config)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        self.borer.validate()?;
        if let Some(rathole) = &self.rathole {
            rathole.services().context("invalid `rathole`")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_examples_are_valid() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        for entry in std::fs::read_dir(&root).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if !name.ends_with(".yaml") {
                continue;
            }
            let result = if name.starts_with("server") {
                load_yaml::<ServerConfig>(Some(&path), &[]).map(drop)
            } else {
                load_yaml::<ClientConfig>(Some(&path), &[]).and_then(|(c, _)| c.validate())
            };
            result.unwrap_or_else(|e| panic!("{name}: {e:#}"));
        }
    }

    #[test]
    fn client_needs_proxy_or_rathole() {
        let c: ClientConfig = serde_yaml::from_str("server: a:1\n").unwrap();
        assert!(c.validate().is_err());
        let c: ClientConfig = serde_yaml::from_str(
            "server: a:1\nrathole: {services: {ssh: {token: t, local_addr: '127.0.0.1:22'}}}\n",
        )
        .unwrap();
        c.validate().unwrap();
    }
}
