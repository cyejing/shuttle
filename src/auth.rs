use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context as _, anyhow};
use borer_core::masquerade::http_send;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use tracing::{debug, info, warn};

use crate::config::{AuthConfig, AuthHttpConfig, AuthType};

const EXTERNAL_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const CACHE_OK_TTL: Duration = Duration::from_secs(300);
const CACHE_FAIL_TTL: Duration = Duration::from_secs(10);
const CACHE_MAX_ENTRIES: usize = 4096;

/// Credential presented by a client.
///
/// Trojan clients only send `hex(sha224(password))`; Hysteria 2 clients send
/// the password itself.
#[derive(Clone, Copy, Debug)]
pub enum Credential<'a> {
    TrojanHash(&'a str),
    Password(&'a str),
}

#[derive(Clone)]
pub struct AuthHandler {
    inner: Arc<Inner>,
}

struct Inner {
    auth_type: AuthType,
    password: Option<String>,
    password_hash: Option<String>,
    /// sha224("user:pass") -> user
    userpass_hash: HashMap<String, String>,
    /// "user:pass" -> user
    userpass_plain: HashMap<String, String>,
    http: Option<AuthHttpConfig>,
    command: Option<String>,
    cache: Mutex<HashMap<String, (Option<String>, Instant)>>,
}

#[derive(Serialize)]
struct HttpAuthRequest<'a> {
    addr: String,
    auth: &'a str,
    tx: u64,
}

#[derive(Deserialize)]
struct HttpAuthResponse {
    ok: bool,
    #[serde(default)]
    id: String,
}

impl AuthHandler {
    #[must_use]
    pub fn new(config: &AuthConfig) -> Self {
        let password_hash = config.password.as_ref().map(|p| sha224(p));
        let (userpass_hash, userpass_plain) = config
            .userpass
            .as_ref()
            .map(|m| {
                m.iter()
                    .map(|(user, pass)| {
                        let plain = format!("{user}:{pass}");
                        ((sha224(&plain), user.clone()), (plain, user.clone()))
                    })
                    .unzip()
            })
            .unwrap_or_default();
        Self {
            inner: Arc::new(Inner {
                auth_type: config.auth_type.clone(),
                password: config.password.clone(),
                password_hash,
                userpass_hash,
                userpass_plain,
                http: config.http.clone(),
                command: config.command.clone(),
                cache: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Validate the configuration, failing fast on missing settings.
    pub fn validate(&self) -> anyhow::Result<()> {
        let i = &self.inner;
        match i.auth_type {
            AuthType::Password if i.password.is_none() => Err(anyhow!("auth.password is required")),
            AuthType::Userpass if i.userpass_plain.is_empty() => {
                Err(anyhow!("auth.userpass is required"))
            }
            AuthType::Http if i.http.is_none() => Err(anyhow!("auth.http.url is required")),
            AuthType::Command if i.command.as_deref().is_none_or(str::is_empty) => {
                Err(anyhow!("auth.command is required"))
            }
            _ => Ok(()),
        }
    }

    /// Authenticate a credential, returning the user id on success.
    ///
    /// For `http`/`command` the `auth` value passed to the backend is the Trojan
    /// hash for Trojan clients and the raw password for Hysteria 2 clients.
    pub async fn auth(&self, peer: SocketAddr, cred: Credential<'_>) -> Option<String> {
        match self.inner.auth_type {
            AuthType::Password => self.auth_password(cred),
            AuthType::Userpass => self.auth_userpass(cred),
            AuthType::Http | AuthType::Command => self.auth_external(peer, cred).await,
        }
    }

    fn auth_password(&self, cred: Credential<'_>) -> Option<String> {
        let i = &self.inner;
        let ok = match cred {
            Credential::TrojanHash(h) => i.password_hash.as_deref() == Some(h),
            Credential::Password(p) => i.password.as_deref() == Some(p),
        };
        // The password itself is not a user name; identify the user by its hash.
        ok.then(|| i.password_hash.clone()).flatten()
    }

    fn auth_userpass(&self, cred: Credential<'_>) -> Option<String> {
        let i = &self.inner;
        match cred {
            Credential::TrojanHash(h) => i.userpass_hash.get(h).cloned(),
            Credential::Password(p) => i.userpass_plain.get(p).cloned(),
        }
    }

    async fn auth_external(&self, peer: SocketAddr, cred: Credential<'_>) -> Option<String> {
        let auth = match cred {
            Credential::TrojanHash(h) | Credential::Password(h) => h,
        };
        let key = sha224(auth);
        if let Some(hit) = self.cache_get(&key) {
            return hit;
        }
        let result = match self.inner.auth_type {
            AuthType::Http => self.auth_http(peer, auth).await,
            _ => self.auth_command(peer, auth).await,
        };
        let user = match result {
            Ok(user) => user,
            Err(e) => {
                // Backend errors are not cached so that recovery is immediate.
                warn!(error = ?e, "external auth failed");
                return None;
            }
        };
        self.cache_put(key, user.clone());
        user
    }

    async fn auth_http(&self, peer: SocketAddr, auth: &str) -> anyhow::Result<Option<String>> {
        let http = self.inner.http.as_ref().context("auth.http is missing")?;
        let url: http::Uri = http.url.parse().context("invalid auth.http.url")?;
        let body = serde_json::to_vec(&HttpAuthRequest {
            addr: peer.to_string(),
            auth,
            tx: 0,
        })?;
        let host = url
            .authority()
            .context("auth.http.url has no host")?
            .to_string();
        let path = url.path_and_query().map_or("/", |p| p.as_str());
        let req = http::Request::post(path)
            .header(http::header::HOST, host)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Bytes::from(body))?;
        let resp = tokio::time::timeout(EXTERNAL_AUTH_TIMEOUT, http_send(&url, req, http.insecure))
            .await
            .context("auth http timeout")??;
        if !resp.status().is_success() {
            debug!(status = %resp.status(), "auth http rejected");
            return Ok(None);
        }
        let body: HttpAuthResponse =
            serde_json::from_slice(resp.body()).context("invalid auth http response")?;
        Ok(body.ok.then(|| non_empty_or(body.id, auth)))
    }

    async fn auth_command(&self, peer: SocketAddr, auth: &str) -> anyhow::Result<Option<String>> {
        let command = self
            .inner
            .command
            .as_deref()
            .context("auth.command is missing")?;
        let output = tokio::time::timeout(
            EXTERNAL_AUTH_TIMEOUT,
            tokio::process::Command::new(command)
                .arg(peer.to_string())
                .arg(auth)
                .arg("0")
                .kill_on_drop(true)
                .output(),
        )
        .await
        .context("auth command timeout")?
        .with_context(|| format!("run auth command {command} failed"))?;
        if !output.status.success() {
            debug!(status = %output.status, "auth command rejected");
            return Ok(None);
        }
        let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(Some(non_empty_or(id, auth)))
    }

    fn cache_get(&self, key: &str) -> Option<Option<String>> {
        let cache = self.inner.cache.lock().unwrap();
        let (user, at) = cache.get(key)?;
        let ttl = if user.is_some() {
            CACHE_OK_TTL
        } else {
            CACHE_FAIL_TTL
        };
        (at.elapsed() < ttl).then(|| user.clone())
    }

    fn cache_put(&self, key: String, user: Option<String>) {
        let mut cache = self.inner.cache.lock().unwrap();
        if cache.len() >= CACHE_MAX_ENTRIES {
            cache.retain(|_, (u, at)| {
                at.elapsed()
                    < if u.is_some() {
                        CACHE_OK_TTL
                    } else {
                        CACHE_FAIL_TTL
                    }
            });
            if cache.len() >= CACHE_MAX_ENTRIES {
                info!("auth cache full, clearing");
                cache.clear();
            }
        }
        cache.insert(key, (user, Instant::now()));
    }
}

/// External backends may omit the id; fall back to the (hashed) credential.
fn non_empty_or(id: String, auth: &str) -> String {
    if id.is_empty() { sha224(auth) } else { id }
}

pub fn sha224(password: &str) -> String {
    let mut hasher = sha2::Sha224::new();
    hasher.update(password.as_bytes());
    let hash = hasher.finalize();
    let result = base16ct::lower::encode_string(&hash);
    debug!(length = result.len(), "sha224 generated");
    result
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, net::SocketAddr};

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    fn peer() -> SocketAddr {
        "127.0.0.1:40000".parse().unwrap()
    }

    fn password_config() -> AuthConfig {
        AuthConfig {
            auth_type: AuthType::Password,
            password: Some("secret".to_string()),
            userpass: None,
            http: None,
            command: None,
        }
    }

    #[test]
    fn sha224_is_stable() {
        assert_eq!(
            sha224("secret"),
            "95c7fbca92ac5083afda62a564a3d014fc3b72c9140e3cb99ea6bf12"
        );
    }

    #[tokio::test]
    async fn password_auth_accepts_hash_and_plain() {
        let handler = AuthHandler::new(&password_config());
        let hash = sha224("secret");

        assert_eq!(
            handler.auth(peer(), Credential::TrojanHash(&hash)).await,
            Some(hash.clone())
        );
        assert_eq!(
            handler.auth(peer(), Credential::Password("secret")).await,
            Some(hash)
        );
        assert_eq!(
            handler
                .auth(peer(), Credential::TrojanHash(&sha224("other")))
                .await,
            None
        );
        assert_eq!(
            handler.auth(peer(), Credential::Password("other")).await,
            None
        );
    }

    #[tokio::test]
    async fn userpass_auth_returns_username() {
        let mut userpass = HashMap::new();
        userpass.insert("alice".to_string(), "wonderland".to_string());
        let config = AuthConfig {
            auth_type: AuthType::Userpass,
            password: None,
            userpass: Some(userpass),
            http: None,
            command: None,
        };
        let handler = AuthHandler::new(&config);

        assert_eq!(
            handler
                .auth(peer(), Credential::TrojanHash(&sha224("alice:wonderland")))
                .await,
            Some("alice".to_string())
        );
        assert_eq!(
            handler
                .auth(peer(), Credential::Password("alice:wonderland"))
                .await,
            Some("alice".to_string())
        );
        assert_eq!(
            handler
                .auth(peer(), Credential::TrojanHash(&sha224("alice:wrong")))
                .await,
            None
        );
    }

    #[test]
    fn validate_reports_missing_settings() {
        let mut config = password_config();
        assert!(AuthHandler::new(&config).validate().is_ok());
        config.password = None;
        assert!(AuthHandler::new(&config).validate().is_err());
        config.auth_type = AuthType::Command;
        assert!(AuthHandler::new(&config).validate().is_err());
    }

    async fn mock_http_auth() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut ts, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0; 4096];
                    let n = ts.read(&mut buf).await.unwrap();
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let body = if req.contains(r#""auth":"good""#) {
                        r#"{"ok":true,"id":"bob"}"#
                    } else {
                        r#"{"ok":false,"id":""}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    ts.write_all(resp.as_bytes()).await.unwrap();
                });
            }
        });
        format!("http://{addr}/auth")
    }

    #[tokio::test]
    async fn http_auth_uses_backend_and_cache() {
        let config = AuthConfig {
            auth_type: AuthType::Http,
            password: None,
            userpass: None,
            http: Some(AuthHttpConfig {
                url: mock_http_auth().await,
                insecure: false,
            }),
            command: None,
        };
        let handler = AuthHandler::new(&config);
        assert_eq!(
            handler.auth(peer(), Credential::Password("good")).await,
            Some("bob".to_string())
        );
        assert_eq!(
            handler.auth(peer(), Credential::Password("bad")).await,
            None
        );
        // Served from cache.
        assert_eq!(
            handler.auth(peer(), Credential::Password("good")).await,
            Some("bob".to_string())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_auth_uses_exit_code_and_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("auth.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n[ \"$2\" = \"good\" ] && { echo carol; exit 0; }\nexit 1\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = AuthConfig {
            auth_type: AuthType::Command,
            password: None,
            userpass: None,
            http: None,
            command: Some(script.to_string_lossy().to_string()),
        };
        let handler = AuthHandler::new(&config);
        assert_eq!(
            handler.auth(peer(), Credential::Password("good")).await,
            Some("carol".to_string())
        );
        assert_eq!(
            handler.auth(peer(), Credential::Password("bad")).await,
            None
        );
    }
}
