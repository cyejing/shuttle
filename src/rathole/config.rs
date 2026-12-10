//! Configuration of the NAT traversal tunnel.
//!
//! Services are declared by name on both sides, like
//! [rathole](https://github.com/rathole-org/rathole): the server decides where
//! a service is exposed (`bind_addr`) and whether it is TCP or UDP, the client
//! decides where it is served from (`local_addr`); both share a per-service
//! `token`. Heartbeats, reconnect backoff and the data channel pool are built
//! in.

use std::collections::BTreeMap;

use anyhow::bail;
use serde::{Deserialize, Serialize};

/// Transport of a forwarded service.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceType {
    #[default]
    Tcp,
    Udp,
}

/// `rathole` block of the server config.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RatholeServerConfig {
    #[serde(default)]
    pub services: BTreeMap<String, ServerServiceConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerServiceConfig {
    #[serde(rename = "type", default)]
    pub service_type: ServiceType,
    pub token: String,
    /// Where visitors connect, e.g. `0.0.0.0:2222`.
    pub bind_addr: String,
}

/// `rathole` block of the client config. The client connects to the
/// top-level `server` with the top-level `tls` options.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RatholeClientConfig {
    #[serde(default)]
    pub services: BTreeMap<String, ClientServiceConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientServiceConfig {
    pub token: String,
    /// The local service, e.g. `127.0.0.1:22`. TCP or UDP is decided by the server.
    pub local_addr: String,
}

/// A validated service; `addr` is `bind_addr` on the server and
/// `local_addr` on the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub name: String,
    pub token: String,
    pub service_type: ServiceType,
    pub addr: String,
}

fn check(name: &str, token: &str, addr: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.contains(':') {
        bail!("invalid service name `{name}`");
    }
    if token.is_empty() {
        bail!("service `{name}` has an empty token");
    }
    if addr.is_empty() {
        bail!("service `{name}` has no address");
    }
    Ok(())
}

impl RatholeServerConfig {
    pub fn services(&self) -> anyhow::Result<Vec<Service>> {
        self.services
            .iter()
            .map(|(name, s)| {
                check(name, &s.token, &s.bind_addr)?;
                Ok(Service {
                    name: name.clone(),
                    token: s.token.clone(),
                    service_type: s.service_type,
                    addr: s.bind_addr.clone(),
                })
            })
            .collect()
    }
}

impl RatholeClientConfig {
    pub fn services(&self) -> anyhow::Result<Vec<Service>> {
        if self.services.is_empty() {
            bail!("`rathole.services` is empty");
        }
        self.services
            .iter()
            .map(|(name, s)| {
                check(name, &s.token, &s.local_addr)?;
                Ok(Service {
                    name: name.clone(),
                    token: s.token.clone(),
                    // The server announces the type on every data channel.
                    service_type: ServiceType::Tcp,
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
    fn server_services() {
        let c: RatholeServerConfig = serde_yaml::from_str(
            "services:\n  ssh: {token: a, bind_addr: '0.0.0.0:2222'}\n  dns: {type: udp, token: t, bind_addr: '0.0.0.0:53'}\n",
        )
        .unwrap();
        let s = c.services().unwrap();
        let dns = s.iter().find(|s| s.name == "dns").unwrap();
        assert_eq!(dns.service_type, ServiceType::Udp);
        let ssh = s.iter().find(|s| s.name == "ssh").unwrap();
        assert_eq!(ssh.service_type, ServiceType::Tcp);
    }

    #[test]
    fn bad_services_are_rejected() {
        assert!(
            serde_yaml::from_str::<RatholeServerConfig>("services:\n  ssh: {bind_addr: x}\n")
                .is_err()
        );
        let c: RatholeServerConfig =
            serde_yaml::from_str("services:\n  'a:b': {token: t, bind_addr: x}\n").unwrap();
        assert!(c.services().is_err());
        // Removed knobs are reported instead of silently ignored.
        assert!(serde_yaml::from_str::<RatholeServerConfig>("heartbeat_interval: 3\n").is_err());
        assert!(
            serde_yaml::from_str::<RatholeClientConfig>(
                "services:\n  dns: {type: udp, token: t, local_addr: x}\n"
            )
            .is_err()
        );

        let empty: RatholeClientConfig = serde_yaml::from_str("{}").unwrap();
        assert!(empty.services().is_err());
    }
}
