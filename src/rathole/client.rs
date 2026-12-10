//! Client side of the NAT traversal tunnel.
//!
//! Each service keeps one control channel to the server and reconnects with
//! exponential backoff when it breaks or no heartbeat arrives in time. When
//! the server announces a visitor, the client opens a data channel back to
//! the server and splices it to the local service.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, bail};
use borer_core::{
    Address,
    dial::AsyncStream,
    proto::trojan::udp as frame,
    stream::relay::relay,
    tls::TlsClientOptions,
    udp::{MAX_UDP_PAYLOAD, UdpPacket},
};
use tokio::{
    io::AsyncWriteExt as _,
    net::{TcpStream, UdpSocket},
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};
use tracing::{Instrument as _, debug, info, info_span, warn};

use super::{
    config::{RatholeClientConfig, Service, ServiceType},
    protocol::{self, ControlMsg},
};

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A session that lasted this long resets the retry backoff.
const STABLE_SESSION: Duration = Duration::from_secs(10);
const UDP_SESSION_TIMEOUT: Duration = Duration::from_secs(60);

/// Running tunnel client; all services stop when dropped.
pub struct TunnelClient {
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for TunnelClient {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// How to reach the server.
#[derive(Clone)]
struct Remote {
    server: String,
    tls: TlsClientOptions,
    connector: tokio_rustls::TlsConnector,
    connect_timeout: Duration,
}

impl Remote {
    /// Open a TLS connection and send `head` as the first line.
    async fn open(&self, head: &str) -> anyhow::Result<Box<dyn AsyncStream>> {
        let name = self.tls.server_name(&self.server)?;
        let stream = timeout(self.connect_timeout, async {
            let tcp = TcpStream::connect(&self.server)
                .await
                .with_context(|| format!("connect {} failed", self.server))?;
            let _ = tcp.set_nodelay(true);
            let mut tls = self
                .connector
                .connect(name, tcp)
                .await
                .with_context(|| format!("tls handshake with {} failed", self.server))?;
            protocol::write_head(&mut tls, head).await?;
            anyhow::Ok(tls)
        })
        .await
        .with_context(|| format!("connect {} timeout", self.server))??;
        Ok(Box::new(stream))
    }
}

impl TunnelClient {
    /// Start one control channel per configured service.
    pub fn start(
        server: &str,
        tls: TlsClientOptions,
        connect_timeout: Duration,
        config: &RatholeClientConfig,
    ) -> anyhow::Result<Self> {
        let remote = Remote {
            server: server.to_owned(),
            connector: tls.connector()?,
            tls,
            connect_timeout,
        };
        let heartbeat_timeout = config.heartbeat_timeout();
        let retry = config.retry_interval();
        let mut tasks = Vec::new();
        for service in config.services()? {
            info!(
                service = %service.name,
                r#type = ?service.service_type,
                local = %service.addr,
                server = %server,
                "rathole service starting"
            );
            let span = info_span!("rathole", service = %service.name);
            tasks.push(tokio::spawn(
                run_service(remote.clone(), service, heartbeat_timeout, retry).instrument(span),
            ));
        }
        Ok(Self { tasks })
    }
}

async fn run_service(
    remote: Remote,
    service: Service<String>,
    heartbeat_timeout: Option<Duration>,
    retry: Duration,
) {
    let mut backoff = retry;
    loop {
        let started = Instant::now();
        let mut registered = false;
        match control_session(&remote, &service, heartbeat_timeout, &mut registered).await {
            Ok(()) => info!("rathole control channel closed"),
            Err(e) => warn!("rathole control channel failed: {e:#}"),
        }
        if registered && started.elapsed() >= STABLE_SESSION {
            backoff = retry;
        }
        info!(retry_in = ?backoff, "rathole reconnecting");
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn control_session(
    remote: &Remote,
    service: &Service<String>,
    heartbeat_timeout: Option<Duration>,
    registered: &mut bool,
) -> anyhow::Result<()> {
    let head = protocol::service_head(&service.name, &service.token);
    let mut stream = remote.open(&head).await?;

    let hello = timeout(HELLO_TIMEOUT, ControlMsg::read_from(&mut stream))
        .await
        .context("no hello from server")?
        .context(
            "server rejected the service (wrong token or service not configured on the server?)",
        )?;
    match hello {
        ControlMsg::Hello {
            version,
            service: name,
        } if name == service.name => {
            if version != protocol::PROTOCOL_VERSION {
                warn!(
                    server = version,
                    client = protocol::PROTOCOL_VERSION,
                    "rathole protocol version mismatch"
                );
            }
        }
        ControlMsg::Error { message } => bail!("server error: {message}"),
        other => bail!("unexpected handshake message {other:?}"),
    }
    *registered = true;
    info!(local = %service.addr, "rathole service registered");

    loop {
        let read = ControlMsg::read_from(&mut stream);
        let msg = match heartbeat_timeout {
            Some(t) => timeout(t, read).await.context("heartbeat timeout")??,
            None => read.await?,
        };
        match msg {
            ControlMsg::Heartbeat => debug!("rathole heartbeat"),
            ControlMsg::CreateDataChannel { id } => {
                let remote = remote.clone();
                let service = service.clone();
                tokio::spawn(
                    async move {
                        if let Err(e) = data_channel(&remote, &service, &id).await {
                            warn!("rathole data channel failed: {e:#}");
                        }
                    }
                    .in_current_span(),
                );
            }
            ControlMsg::Error { message } => bail!("server error: {message}"),
            ControlMsg::Hello { .. } => {}
        }
    }
}

async fn data_channel(remote: &Remote, service: &Service<String>, id: &str) -> anyhow::Result<()> {
    let mut channel = remote.open(id).await?;
    match service.service_type {
        ServiceType::Tcp => {
            let mut local = timeout(remote.connect_timeout, TcpStream::connect(&service.addr))
                .await
                .with_context(|| format!("connect local {} timeout", service.addr))?
                .with_context(|| format!("connect local {} failed", service.addr))?;
            let _ = local.set_nodelay(true);
            debug!(local = %service.addr, "rathole tcp forwarding");
            match relay(&mut channel, &mut local, None).await {
                Ok((up, down)) => debug!(up, down, "rathole tcp forwarding closed"),
                Err(e) => debug!("rathole tcp forwarding closed: {e}"),
            }
            let _ = local.shutdown().await;
            Ok(())
        }
        ServiceType::Udp => udp_channel(channel, &service.addr).await,
    }
}

struct UdpSession {
    socket: Arc<UdpSocket>,
    task: JoinHandle<()>,
}

/// Relay a UDP data channel: one connected local socket per visitor.
async fn udp_channel(channel: Box<dyn AsyncStream>, local_addr: &str) -> anyhow::Result<()> {
    let local: SocketAddr = tokio::net::lookup_host(local_addr)
        .await
        .with_context(|| format!("resolve {local_addr} failed"))?
        .next()
        .with_context(|| format!("no address for {local_addr}"))?;
    let bind: SocketAddr = if local.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        "[::]:0".parse().expect("valid addr")
    };
    debug!(%local, "rathole udp forwarding");

    let (mut reader, mut writer) = tokio::io::split(channel);
    let (tx, mut rx) = mpsc::channel::<UdpPacket>(256);
    let upstream = async move {
        while let Some(packet) = rx.recv().await {
            writer.write_all(&frame::encode(&packet)?).await?;
            writer.flush().await?;
        }
        anyhow::Ok(())
    };

    let mut sessions: HashMap<SocketAddr, UdpSession> = HashMap::new();
    let downstream = async {
        while let Some(packet) = frame::read(&mut reader).await? {
            let Address::SocketAddress(visitor) = packet.addr else {
                continue;
            };
            if sessions.get(&visitor).is_none_or(|s| s.task.is_finished()) {
                if sessions.len() > 1024 {
                    sessions.retain(|_, s| !s.task.is_finished());
                }
                let socket = Arc::new(UdpSocket::bind(bind).await?);
                socket.connect(local).await?;
                let recv_socket = socket.clone();
                let tx = tx.clone();
                let task = tokio::spawn(async move {
                    let mut buf = vec![0u8; MAX_UDP_PAYLOAD];
                    while let Ok(Ok(n)) =
                        timeout(UDP_SESSION_TIMEOUT, recv_socket.recv(&mut buf)).await
                    {
                        let reply = UdpPacket::new(
                            Address::SocketAddress(visitor),
                            bytes::Bytes::copy_from_slice(&buf[..n]),
                        );
                        if tx.send(reply).await.is_err() {
                            break;
                        }
                    }
                });
                sessions.insert(visitor, UdpSession { socket, task });
            }
            if let Some(s) = sessions.get(&visitor) {
                if let Err(e) = s.socket.send(&packet.data).await {
                    debug!(%visitor, "rathole udp send to local failed: {e}");
                }
            }
        }
        anyhow::Ok(())
    };

    let result = tokio::select! {
        r = upstream => r,
        r = downstream => r,
    };
    for s in sessions.values() {
        s.task.abort();
    }
    result
}
