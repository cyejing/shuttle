//! Client side of the NAT traversal tunnel.
//!
//! Each service keeps one control channel to the server and reconnects with
//! exponential backoff when it breaks or no heartbeat arrives in time. While
//! registered it keeps the number of data channels the server asked for
//! parked on the server; each one, once started, is spliced to the local
//! service and immediately replaced by a fresh one.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, bail};
use borer_core::{
    Address, AsyncStream,
    common::{
        relay::relay,
        udp::{MAX_UDP_PAYLOAD, UdpPacket},
    },
    protocol::trojan::udp as frame,
    transport::tls::{TlsClientOptions, TlsDialer},
};
use tokio::{
    io::AsyncWriteExt as _,
    net::{TcpStream, UdpSocket},
    sync::mpsc,
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tracing::{Instrument as _, debug, info, info_span, warn};

use super::{
    config::{RatholeClientConfig, Service},
    protocol::{self, ControlMsg, DataChannelCmd},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Reconnect when no heartbeat arrives for this long (server sends every 30 s).
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(40);
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A session that lasted this long resets the retry backoff.
const STABLE_SESSION: Duration = Duration::from_secs(10);
/// Parked data channels are replaced after this long, before middleboxes
/// drop idle connections.
const PARKED_TTL: Duration = Duration::from_secs(300);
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

impl TunnelClient {
    /// Start one control channel per configured service.
    pub fn start(
        server: &str,
        tls: &TlsClientOptions,
        config: &RatholeClientConfig,
    ) -> anyhow::Result<Self> {
        let dialer = TlsDialer::new(server, tls, CONNECT_TIMEOUT)?;
        let mut tasks = Vec::new();
        for service in config.services()? {
            info!(
                service = %service.name,
                local = %service.addr,
                server = %server,
                "[rathole] service starting"
            );
            let span = info_span!("rathole", service = %service.name);
            tasks.push(tokio::spawn(
                run_service(dialer.clone(), Arc::new(service)).instrument(span),
            ));
        }
        Ok(Self { tasks })
    }
}

async fn run_service(dialer: TlsDialer, service: Arc<Service>) {
    let mut backoff = MIN_BACKOFF;
    loop {
        let started = Instant::now();
        let mut registered = false;
        match control_session(&dialer, &service, &mut registered).await {
            Ok(()) => info!("[rathole] control channel closed"),
            Err(e) => warn!(error = %format_args!("{e:#}"), "[rathole] control channel failed"),
        }
        if registered && started.elapsed() >= STABLE_SESSION {
            backoff = MIN_BACKOFF;
        }
        info!(retry_in = ?backoff, "[rathole] reconnecting");
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Open a TLS connection to the server and send `head`.
async fn open(dialer: &TlsDialer, head: &str) -> anyhow::Result<Box<dyn AsyncStream>> {
    let mut stream = dialer.connect().await?;
    protocol::write_head(&mut stream, head).await?;
    Ok(Box::new(stream))
}

async fn control_session(
    dialer: &TlsDialer,
    service: &Arc<Service>,
    registered: &mut bool,
) -> anyhow::Result<()> {
    let mut stream = open(
        dialer,
        &protocol::control_head(&service.name, &service.token),
    )
    .await?;

    let hello = timeout(HELLO_TIMEOUT, ControlMsg::read_from(&mut stream))
        .await
        .context("no hello from server")?
        .context(
            "server rejected the service (wrong token or service not configured on the server?)",
        )?;
    let pool = match hello {
        ControlMsg::Hello {
            version,
            service: name,
            pool,
        } if name == service.name => {
            if version != protocol::PROTOCOL_VERSION {
                bail!(
                    "protocol version mismatch: server {version}, client {}",
                    protocol::PROTOCOL_VERSION
                );
            }
            pool
        }
        ControlMsg::Error { message } => bail!("server error: {message}"),
        other => bail!("unexpected handshake message {other:?}"),
    };
    *registered = true;
    info!(local = %service.addr, pool, "[rathole] service registered");

    // Dropped with the session, which closes every parked channel.
    let mut channels = JoinSet::new();
    for _ in 0..pool {
        channels.spawn(pooled_channel(dialer.clone(), service.clone()).in_current_span());
    }

    loop {
        let msg = tokio::select! {
            msg = timeout(HEARTBEAT_TIMEOUT, ControlMsg::read_from(&mut stream)) => {
                msg.context("heartbeat timeout")??
            }
            Some(_) = channels.join_next() => continue,
        };
        match msg {
            ControlMsg::Heartbeat => debug!("[rathole] heartbeat"),
            ControlMsg::CreateDataChannel => {
                let (dialer, service) = (dialer.clone(), service.clone());
                channels.spawn(
                    async move {
                        if let Err(e) = data_channel(&dialer, &service).await {
                            debug!(error = %format_args!("{e:#}"), "[rathole] extra data channel failed");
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

/// Keep one data channel parked: when it is used or expires, open another.
async fn pooled_channel(dialer: TlsDialer, service: Arc<Service>) {
    let mut backoff = MIN_BACKOFF;
    loop {
        match data_channel(&dialer, &service).await {
            Ok(()) => backoff = MIN_BACKOFF,
            Err(e) => {
                debug!(error = %format_args!("{e:#}"), "[rathole] data channel failed");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

/// Park one data channel on the server, then serve it once started.
async fn data_channel(dialer: &TlsDialer, service: &Service) -> anyhow::Result<()> {
    let mut channel = open(dialer, &protocol::data_head(&service.name, &service.token)).await?;
    let Ok(cmd) = timeout(PARKED_TTL, DataChannelCmd::read_from(&mut channel)).await else {
        // Idle too long: replace it.
        return Ok(());
    };
    // Serve in the background so the pool refills right away.
    let local = service.addr.clone();
    match cmd? {
        DataChannelCmd::StartTcp => tokio::spawn(tcp_channel(channel, local).in_current_span()),
        DataChannelCmd::StartUdp => tokio::spawn(
            async move {
                if let Err(e) = udp_channel(channel, &local).await {
                    debug!(error = %format_args!("{e:#}"), "[rathole/udp] forwarding end");
                }
            }
            .in_current_span(),
        ),
    };
    Ok(())
}

async fn tcp_channel(mut channel: Box<dyn AsyncStream>, local_addr: String) {
    let local = timeout(CONNECT_TIMEOUT, TcpStream::connect(&local_addr)).await;
    let mut local = match local {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return warn!(local = %local_addr, error = %e, "[rathole] connect local failed");
        }
        Err(_) => return warn!(local = %local_addr, "[rathole] connect local timeout"),
    };
    let _ = local.set_nodelay(true);
    match relay(&mut channel, &mut local, None).await {
        Ok((up, down)) => debug!(up, down, "[rathole/tcp] forwarding closed"),
        Err(e) => debug!(error = %e, "[rathole/tcp] forwarding closed"),
    }
    let _ = local.shutdown().await;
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
        ([0u16; 8], 0).into()
    };
    info!(%local, "[rathole/udp] forwarding");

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
                    debug!(%visitor, error = %e, "[rathole/udp] send to local failed");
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
