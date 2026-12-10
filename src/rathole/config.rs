//! Configuration of the NAT traversal (rathole style) tunnel.
//!
//! Services are declared by name on both sides, like
//! [rathole](https://github.com/rathole-org/rathole): the server decides where
//! a service is exposed (`bind_addr`), the client decides where it is served
//! from (`local_addr`), and both share a per-service `token`.

use std::{collections::BTreeMap, time::Duration};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};

fn default_heartbeat_interval() -> u64 {
    30
}

fn default_heartbeat_timeout() -> u64 {
    40
}

fn default_retry_interval() -> u64 {
    1
}

/// Transport of a forwarded service.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceType {
    #[default]
    Tcp,
    Udp,
}

/// `rathole` block of the server config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RatholeServerConfig {
    /// Token for services that do not set their own.
    pub default_token: Option<String>,
    /// Seconds between heartbeats on control channels; 0 disables them.
    #[serde(default = "default_heartbeat_interval")]
    pub heartbeat_interval: u64,
    #[serde(default)]
    pub services: BTreeMap<String, ServerServiceConfig>,
    /// Removed field of the old format, kept only to report a helpful error.
    #[serde(default, skip_serializing)]
    pub passwords: Option<serde_yaml::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerServiceConfig {
    #[serde(rename = "type", default)]
    pub service_type: ServiceType,
    pub token: Option<String>,
    /// Where visitors connect, e.g. `0.0.0.0:2222`.
    pub bind_addr: String,
}

/// `rathole` block of the client config. The client connects to the
/// top-level `server` with the top-level `tls` options.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RatholeClientConfig {
    pub default_token: Option<String>,
    /// Reconnect when no heartbeat arrives for this many seconds; 0 disables.
    /// Must be larger than the server `heartbeat_interval`.
    #[serde(default = "default_heartbeat_timeout")]
    pub heartbeat_timeout: u64,
    /// First retry delay in seconds; doubled up to one minute.
    #[serde(default = "default_retry_interval")]
    pub retry_interval: u64,
    #[serde(default)]
    pub services: BTreeMap<String, ClientServiceConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientServiceConfig {
    #[serde(rename = "type", default)]
    pub service_type: ServiceType,
    pub token: Option<String>,
    /// The local service, e.g. `127.0.0.1:22`.
    pub local_addr: String,
}

/// A service with its token resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service<T> {
    pub name: String,
    pub token: String,
    pub service_type: ServiceType,
    pub addr: T,
}

fn resolve_token(
    name: &str,
    token: &Option<String>,
    default: &Option<String>,
) -> anyhow::Result<String> {
    let token = token
        .clone()
        .or_else(|| default.clone())
        .with_context(|| format!("service `{name}` has no token and no `default_token` is set"))?;
    if token.is_empty() {
        bail!("service `{name}` has an empty token");
    }
    Ok(token)
}

fn check_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.contains(':') {
        bail!("invalid service name `{name}`");
    }
    Ok(())
}

impl RatholeServerConfig {
    pub fn heartbeat_interval(&self) -> Option<Duration> {
        (self.heartbeat_interval > 0).then(|| Duration::from_secs(self.heartbeat_interval))
    }

    pub fn services(&self) -> anyhow::Result<Vec<Service<String>>> {
        if self.passwords.is_some() {
            bail!(
                "`rathole.passwords` is no longer supported; declare services instead:\n\
                 rathole:\n  services:\n    ssh:\n      token: <secret>\n      bind_addr: 0.0.0.0:2222"
            );
        }
        self.services
            .iter()
            .map(|(name, s)| {
                check_name(name)?;
                Ok(Service {
                    name: name.clone(),
                    token: resolve_token(name, &s.token, &self.default_token)?,
                    service_type: s.service_type,
                    addr: s.bind_addr.clone(),
                })
            })
            .collect()
    }
}

impl RatholeClientConfig {
    pub fn heartbeat_timeout(&self) -> Option<Duration> {
        (self.heartbeat_timeout > 0).then(|| Duration::from_secs(self.heartbeat_timeout))
    }

    pub fn retry_interval(&self) -> Duration {
        Duration::from_secs(self.retry_interval.max(1))
    }

    pub fn services(&self) -> anyhow::Result<Vec<Service<String>>> {
        if self.services.is_empty() {
            bail!("`rathole.services` is empty");
        }
        self.services
            .iter()
            .map(|(name, s)| {
                check_name(name)?;
                Ok(Service {
                    name: name.clone(),
                    token: resolve_token(name, &s.token, &self.default_token)?,
                    service_type: s.service_type,
                    addr: s.local_addr.clone(),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_services_resolve_default_token() {
        let c: RatholeServerConfig = serde_yaml::from_str(
            "default_token: d\nservices:\n  ssh: {bind_addr: 0.0.0.0:2222}\n  dns: {type: udp, token: t, bind_addr: 0.0.0.0:53}\n",
        )
        .unwrap();
        let s = c.services().unwrap();
        assert_eq!(s.len(), 2);
        let dns = s.iter().find(|s| s.name == "dns").unwrap();
        assert_eq!(
            (dns.token.as_str(), dns.service_type),
            ("t", ServiceType::Udp)
        );
        let ssh = s.iter().find(|s| s.name == "ssh").unwrap();
        assert_eq!(
            (ssh.token.as_str(), ssh.service_type),
            ("d", ServiceType::Tcp)
        );
        assert_eq!(c.heartbeat_interval(), Some(Duration::from_secs(30)));
    }

    #[test]
    fn missing_token_and_legacy_format_are_rejected() {
        let c: RatholeServerConfig =
            serde_yaml::from_str("services:\n  ssh: {bind_addr: x}\n").unwrap();
        assert!(c.services().unwrap_err().to_string().contains("no token"));

        let c: RatholeServerConfig = serde_yaml::from_str("passwords: [a]\n").unwrap();
        assert!(
            c.services()
                .unwrap_err()
                .to_string()
                .contains("no longer supported")
        );
    }

    #[test]
    fn client_defaults() {
        let c: RatholeClientConfig =
            serde_yaml::from_str("services:\n  ssh: {token: t, local_addr: 127.0.0.1:22}\n")
                .unwrap();
        assert_eq!(c.heartbeat_timeout(), Some(Duration::from_secs(40)));
        assert_eq!(c.retry_interval(), Duration::from_secs(1));
        assert_eq!(c.services().unwrap()[0].addr, "127.0.0.1:22");

        let empty: RatholeClientConfig = serde_yaml::from_str("{}").unwrap();
        assert!(empty.services().is_err());
    }
}
