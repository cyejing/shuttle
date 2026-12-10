//! shuttle configuration: the borer proxy config plus the `rathole` block.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use borer_core::app::config::{self as core, load_yaml};
use serde::{Deserialize, Serialize};

use crate::rathole::config::{RatholeClientConfig, RatholeServerConfig};

/// Client config: optional local proxy plus optional NAT traversal services.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    #[serde(flatten)]
    pub core: core::ClientConfig,
    pub rathole: Option<RatholeClientConfig>,
    /// Removed field of the old format, kept only to report a helpful error.
    #[serde(default, skip_serializing)]
    pub hole: Option<serde_yaml::Value>,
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
        if self.hole.is_some() {
            bail!(
                "`hole` is no longer supported; use `rathole.services` instead:\n\
                 rathole:\n  services:\n    ssh:\n      token: <secret>\n      local_addr: 127.0.0.1:22"
            );
        }
        self.core.validate()?;
        if self.core.proxy.is_none() && self.rathole.is_none() {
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
    pub core: core::ServerConfig,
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
        self.core.validate()?;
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
        for name in [
            "client.yaml",
            "client-ws.yaml",
            "client-hy2.yaml",
            "client-rathole.yaml",
        ] {
            ClientConfig::load(Some(&root.join(name))).unwrap_or_else(|e| panic!("{name}: {e:#}"));
        }
        let server = ServerConfig::load(Some(&root.join("server.yaml"))).unwrap();
        assert!(!server.rathole.unwrap().services().unwrap().is_empty());
    }

    #[test]
    fn legacy_hole_block_is_rejected_with_hint() {
        let c: ClientConfig =
            serde_yaml::from_str("server: a:1\nhole: {auth: x, holes: []}\n").unwrap();
        assert!(
            c.validate()
                .unwrap_err()
                .to_string()
                .contains("rathole.services")
        );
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
