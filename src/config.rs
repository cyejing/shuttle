use std::collections::HashMap;
use std::fs::File;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, anyhow};
use borer_core::{masquerade::Masquerade, mux, tls::TlsClientOptions};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};

use crate::auth::sha224;

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct ArgsConfig {
    // running mode
    #[command(subcommand)]
    pub mode: Mode,

    /// config path
    #[arg(short = 'c', long, global = true)]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum Mode {
    Server,
    Client,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    #[serde(default = "default_logs")]
    pub logs: PathBuf,
    pub server: String,
    pub proxy: Option<ProxyConfig>,
    pub tls: Option<ClientTlsConfig>,
    /// Hysteria 2 obfuscation, must match the server.
    pub obfs: Option<ObfsConfig>,
    pub hole: Option<HoleConfig>,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout: u64,
    #[serde(default = "default_proxy_list")]
    pub proxy_list: PathBuf,
    #[serde(default = "default_direct_list")]
    pub direct_list: PathBuf,
}

fn default_connect_timeout() -> u64 {
    3
}

fn default_proxy_list() -> PathBuf {
    PathBuf::from("proxy.txt")
}

fn default_direct_list() -> PathBuf {
    PathBuf::from("direct.txt")
}

impl ClientConfig {
    #[must_use]
    pub fn insecure(&self) -> bool {
        self.tls.as_ref().is_none_or(|t| t.insecure)
    }
    /// TLS options for connections to `server`.
    #[must_use]
    pub fn tls_options(&self) -> TlsClientOptions {
        let tls = self.tls.clone().unwrap_or_default();
        TlsClientOptions {
            insecure: self.insecure(),
            sni: tls.sni,
            ca: tls.ca,
            pin_sha256: tls.pin_sha256,
            alpn: Vec::new(),
        }
    }

    #[must_use]
    pub fn get_proxy(&self) -> Option<(String, ProxyMode)> {
        self.proxy
            .as_ref()
            .map(|proxy| (proxy.listen.clone(), proxy.mode.clone()))
    }
    pub fn get_holes(&self) -> &[HoleConfigItem] {
        self.hole.as_ref().map(|h| &h.holes).expect("hole is None")
    }
    pub fn get_hole_auth_hash(&self) -> String {
        self.hole
            .as_ref()
            .and_then(|h| h.auth_hash.as_ref())
            .map(std::string::ToString::to_string)
            .unwrap()
    }

    pub fn get_proxy_auth_hash(&self) -> String {
        self.proxy
            .as_ref()
            .and_then(|h| h.auth_hash.as_ref())
            .map(std::string::ToString::to_string)
            .unwrap()
    }

    pub fn connect_timeout_duration(&self) -> Duration {
        Duration::from_secs(self.connect_timeout)
    }

    pub fn gen_auth_hash(&mut self) {
        if let Some(mut proxy) = self.proxy.take() {
            proxy.auth_hash = Some(sha224(&proxy.auth));
            self.proxy = Some(proxy);
        }
        if let Some(mut hole) = self.hole.take() {
            hole.auth_hash = Some(sha224(&hole.auth));
            self.hole = Some(hole);
        }
    }
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct ProxyConfig {
    pub listen: String,
    pub auth: String,
    #[serde(skip)]
    pub auth_hash: Option<String>,
    #[serde(default)]
    pub mode: ProxyMode,
    /// Stream multiplexing for `trojan` and `websocket` modes (enabled by default).
    #[serde(default)]
    pub mux: MuxConfig,
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProxyMode {
    #[serde(alias = "direct")]
    Direct,
    #[default]
    #[serde(alias = "trojan")]
    Trojan,
    #[serde(alias = "websocket")]
    Websocket,
    #[serde(alias = "hysteria2", alias = "hy2")]
    Hysteria2,
}

/// sing-mux compatible multiplexing, configured like sing-box `multiplex`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuxConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub padding: bool,
    #[serde(default = "default_mux_max_connections", alias = "maxConnections")]
    pub max_connections: usize,
    #[serde(default = "default_mux_min_streams", alias = "minStreams")]
    pub min_streams: usize,
    /// Maximum streams per connection; 0 means use `max_connections`/`min_streams`.
    #[serde(default, alias = "maxStreams")]
    pub max_streams: usize,
}

impl Default for MuxConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            padding: true,
            max_connections: default_mux_max_connections(),
            min_streams: default_mux_min_streams(),
            max_streams: 0,
        }
    }
}

impl From<&MuxConfig> for mux::MuxConfig {
    fn from(c: &MuxConfig) -> Self {
        Self {
            max_connections: c.max_connections,
            min_streams: c.min_streams,
            max_streams: c.max_streams,
            padding: c.padding,
        }
    }
}

fn default_mux_max_connections() -> usize {
    4
}

fn default_mux_min_streams() -> usize {
    4
}

/// Hysteria 2 obfuscation settings.
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObfsConfig {
    #[serde(alias = "type", default)]
    pub obfs_type: String,
    pub salamander: Option<SalamanderConfig>,
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SalamanderConfig {
    pub password: String,
}

impl ObfsConfig {
    /// The Salamander password, or `None` when obfuscation is disabled.
    pub fn salamander_password(&self) -> anyhow::Result<Option<String>> {
        match self.obfs_type.as_str() {
            "" | "plain" => Ok(None),
            "salamander" => self
                .salamander
                .as_ref()
                .map(|s| Some(s.password.clone()))
                .ok_or_else(|| anyhow!("obfs.salamander.password is required")),
            other => Err(anyhow!("unsupported obfs type {other}")),
        }
    }
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct ClientTlsConfig {
    pub sni: Option<String>,
    #[serde(default = "default_true")]
    pub insecure: bool,
    /// Hex SHA-256 of the server certificate.
    #[serde(alias = "pinSHA256")]
    pub pin_sha256: Option<String>,
    /// PEM CA bundle used to verify the server.
    pub ca: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_logs")]
    pub logs: PathBuf,
    pub listen: String,
    pub tls: Option<ServerTlsConfig>,
    pub auth: AuthConfig,
    pub websocket: Option<WebSocketConfig>,
    pub traffic_stats: Option<TrafficStstsConfig>,
    pub masquerade: Option<MasqueradeConfig>,
    pub hysteria2: Option<Hysteria2Config>,

    pub rathole: Option<RatHole>,
}

/// Hysteria 2 listener; reuses the server `tls`, `auth` and `masquerade`.
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Hysteria2Config {
    /// UDP listen address, may share the port number of the TCP `listen`.
    pub listen: String,
    pub obfs: Option<ObfsConfig>,
    #[serde(default, alias = "disableUDP")]
    pub disable_udp: bool,
}

impl ServerConfig {
    pub fn gen_rathole_hash(&mut self) {
        if let Some(mut rathole) = self.rathole.take() {
            let password_hash = rathole.passwords.iter().map(|p| sha224(p)).collect();
            rathole.password_hash = password_hash;
            self.rathole = Some(rathole);
        }
    }
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct ServerTlsConfig {
    pub cert: String,
    pub key: String,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    #[serde(alias = "type")]
    pub auth_type: AuthType,
    pub password: Option<String>,
    pub userpass: Option<HashMap<String, String>>,
    pub http: Option<AuthHttpConfig>,
    pub command: Option<String>,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct WebSocketConfig {
    pub listen: String,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub enum AuthType {
    #[serde(alias = "password")]
    #[default]
    Password,
    #[serde(alias = "userpass")]
    Userpass,
    #[serde(alias = "http")]
    Http,
    #[serde(alias = "command")]
    Command,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct AuthHttpConfig {
    pub url: String,
    #[serde(default = "default_true")]
    pub insecure: bool,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct TrafficStstsConfig {
    pub listen: String,
    pub secret: String,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct MasqueradeConfig {
    #[serde(alias = "type", default)]
    pub masquerade_type: String,
    pub file: Option<MasqueradeFileConfig>,
    pub proxy: Option<MasqueradeProxyConfig>,
    pub string: Option<MasqueradeStringConfig>,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct MasqueradeFileConfig {
    pub dir: String,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct MasqueradeProxyConfig {
    pub url: String,
    #[serde(default = "default_true", alias = "rewriteHost")]
    pub rewrite_host: bool,
    #[serde(default)]
    pub insecure: bool,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct MasqueradeStringConfig {
    pub content: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default = "default_status_code", alias = "statusCode")]
    pub status_code: u16,
}

fn default_status_code() -> u16 {
    200
}

impl MasqueradeConfig {
    /// Build the masquerade handler described by this config.
    pub fn build(&self) -> anyhow::Result<Masquerade> {
        match self.masquerade_type.as_str() {
            "" | "404" => Ok(Masquerade::NotFound),
            "string" => {
                let c = self
                    .string
                    .as_ref()
                    .context("masquerade.string is required")?;
                Ok(Masquerade::String {
                    content: c.content.clone(),
                    headers: c.headers.clone(),
                    status_code: c.status_code,
                })
            }
            "file" => {
                let c = self.file.as_ref().context("masquerade.file is required")?;
                let dir = PathBuf::from(&c.dir);
                if !dir.is_dir() {
                    return Err(anyhow!("masquerade.file.dir {} is not a directory", c.dir));
                }
                Ok(Masquerade::File { dir })
            }
            "proxy" => {
                let c = self
                    .proxy
                    .as_ref()
                    .context("masquerade.proxy is required")?;
                Masquerade::proxy(&c.url, c.rewrite_host, c.insecure)
            }
            other => Err(anyhow!("unsupported masquerade type {other}")),
        }
    }
}

/// Build the configured masquerade, defaulting to a 404 page.
pub fn build_masquerade(config: &Option<MasqueradeConfig>) -> anyhow::Result<Masquerade> {
    config
        .as_ref()
        .map_or(Ok(Masquerade::NotFound), MasqueradeConfig::build)
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatHole {
    pub passwords: Vec<String>,
    #[serde(skip)]
    pub password_hash: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoleConfig {
    pub auth: String,
    #[serde(skip)]
    pub auth_hash: Option<String>,
    pub holes: Vec<HoleConfigItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoleConfigItem {
    pub name: String,
    pub remote_addr: String,
    pub local_addr: String,
}

const DEFAULT_CLIENT_CONFIG_PATH: [&str; 2] = ["client.yaml", "examples/client.yaml"];
const DEFAULT_SERVER_CONFIG_PATH: [&str; 2] = ["server.yaml", "examples/server.yaml"];

pub fn load_client_config(path: Option<PathBuf>) -> ClientConfig {
    let file = open_config_file(path, &DEFAULT_CLIENT_CONFIG_PATH);
    let mut cc: ClientConfig = serde_yaml::from_reader(file).expect("Can't serde read config file");
    cc.gen_auth_hash();
    cc
}

pub fn load_server_config(path: Option<PathBuf>) -> ServerConfig {
    let file = open_config_file(path, &DEFAULT_SERVER_CONFIG_PATH);
    let mut sc: ServerConfig = serde_yaml::from_reader(file)
        .context("Can't serde read config file")
        .unwrap();
    sc.gen_rathole_hash();
    sc
}

fn open_config_file(path: Option<PathBuf>, default_paths: &[&str]) -> File {
    if let Some(pb) = path {
        let path_str = pb
            .to_str()
            .unwrap_or_else(|| panic!("load config file {:?} failed", pb));
        info!("load config file : {}", path_str);
        File::open(pb.as_path()).unwrap()
    } else {
        let mut of: Option<File> = None;
        for path in default_paths {
            if let Ok(file) = File::open(*path) {
                info!("load config file: {}", *path);
                of = Some(file);
                break;
            }
        }

        of.unwrap_or_else(|| panic!("load default config file [{default_paths:?}] failed",))
    }
}

fn default_true() -> bool {
    true
}

fn default_logs() -> PathBuf {
    PathBuf::from("logs")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn load_client_config_populates_defaults_and_hashes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("client.yaml");
        fs::write(
            &path,
            r#"
server: 127.0.0.1:4982
proxy:
  listen: 127.0.0.1:4082
  auth: proxy-secret
  mode: direct
hole:
  auth: hole-secret
  holes:
    - name: test
      remote_addr: 127.0.0.1:6788
      local_addr: 127.0.0.1:6789
"#,
        )
        .unwrap();

        let config = load_client_config(Some(path));

        assert_eq!(config.logs, PathBuf::from("logs"));
        assert!(config.insecure());
        assert_eq!(
            config.get_proxy(),
            Some(("127.0.0.1:4082".to_string(), ProxyMode::Direct))
        );
        assert_eq!(config.get_proxy_auth_hash(), sha224("proxy-secret"));
        assert_eq!(config.get_hole_auth_hash(), sha224("hole-secret"));
        assert_eq!(config.get_holes().len(), 1);
    }

    #[test]
    fn load_server_config_generates_rathole_hashes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("server.yaml");
        fs::write(
            &path,
            r#"
listen: 127.0.0.1:4982
auth:
  type: password
  password: server-secret
rathole:
  passwords:
    - hole-secret
    - hole-secret-2
"#,
        )
        .unwrap();

        let config = load_server_config(Some(path));
        let rathole = config.rathole.expect("rathole config should exist");

        assert_eq!(config.logs, PathBuf::from("logs"));
        assert_eq!(rathole.password_hash.len(), 2);
        assert_eq!(rathole.password_hash[0], sha224("hole-secret"));
        assert_eq!(rathole.password_hash[1], sha224("hole-secret-2"));
    }

    #[test]
    fn client_insecure_defaults_to_tls_absent_or_enabled() {
        let config = ClientConfig {
            server: "127.0.0.1:4982".to_string(),
            ..Default::default()
        };
        assert!(config.insecure());

        let config = ClientConfig {
            server: "127.0.0.1:4982".to_string(),
            tls: Some(ClientTlsConfig {
                insecure: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!config.insecure());
    }
}
