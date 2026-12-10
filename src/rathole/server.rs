//! Server side of the NAT traversal tunnel.
//!
//! For every service the server listens on `bind_addr`. A visitor connection
//! is parked while the server asks the service's client (over its control
//! channel) to open a data channel; the data channel is then spliced to the
//! visitor. Control and data channels arrive on the shared TLS port through
//! [`borer_core::app::Inbound`].

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, anyhow, bail};
use async_trait::async_trait;
use borer_core::{
    app::{Inbound, InboundStream},
    proto::trojan::udp as frame,
    stream::relay::relay,
    udp::UdpPacket,
};
use dashmap::DashMap;
use tokio::{
    io::{AsyncWriteExt as _, ReadHalf, WriteHalf},
    net::{TcpListener, UdpSocket},
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
};
use tracing::{Instrument as _, debug, info, info_span, warn};

use super::{
    config::{RatholeServerConfig, Service, ServiceType},
    protocol::{self, ControlMsg},
};

/// How long a visitor waits for the client to open a data channel.
const DATA_CHANNEL_TIMEOUT: Duration = Duration::from_secs(10);
/// UDP visitors without traffic for this long are forgotten.
const UDP_SESSION_TIMEOUT: Duration = Duration::from_secs(60);

/// Live state of one service.
struct ServiceState {
    service: Service<String>,
    /// Sender of the current control channel, if a client is connected.
    control: Mutex<Option<(u64, mpsc::Sender<ControlMsg>)>>,
    next_control_id: std::sync::atomic::AtomicU64,
}

impl ServiceState {
    async fn request_data_channel(
        &self,
        pending: &DashMap<String, PendingChannel>,
    ) -> anyhow::Result<oneshot::Receiver<InboundStream>> {
        let control = self
            .control
            .lock()
            .await
            .as_ref()
            .map(|(_, tx)| tx.clone())
            .ok_or_else(|| anyhow!("no client connected"))?;
        let id = protocol::new_channel_id();
        let (tx, rx) = oneshot::channel();
        pending.insert(
            id.clone(),
            PendingChannel {
                service: self.service.name.clone(),
                created: Instant::now(),
                tx,
            },
        );
        if control
            .send(ControlMsg::CreateDataChannel { id: id.clone() })
            .await
            .is_err()
        {
            pending.remove(&id);
            bail!("control channel closed");
        }
        Ok(rx)
    }
}

struct PendingChannel {
    service: String,
    created: Instant,
    tx: oneshot::Sender<InboundStream>,
}

/// The tunnel server: owns the service listeners and routes channels.
pub struct TunnelServer {
    /// Control channel head -> service.
    services: HashMap<String, Arc<ServiceState>>,
    pending: Arc<DashMap<String, PendingChannel>>,
    heartbeat: Option<Duration>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for TunnelServer {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl TunnelServer {
    /// Bind every service listener.
    pub async fn start(config: &RatholeServerConfig) -> anyhow::Result<Arc<Self>> {
        let pending: Arc<DashMap<String, PendingChannel>> = Arc::new(DashMap::new());
        let mut services = HashMap::new();
        let mut tasks = Vec::new();

        for service in config.services()? {
            let head = protocol::service_head(&service.name, &service.token);
            let state = Arc::new(ServiceState {
                service: service.clone(),
                control: Mutex::new(None),
                next_control_id: Default::default(),
            });
            let span = info_span!("rathole", service = %service.name);
            let task = match service.service_type {
                ServiceType::Tcp => {
                    let listener = TcpListener::bind(&service.addr).await.with_context(|| {
                        format!("bind service {} on {} failed", service.name, service.addr)
                    })?;
                    info!(service = %service.name, bind = %listener.local_addr()?, "rathole tcp service up");
                    tokio::spawn(
                        serve_tcp(listener, state.clone(), pending.clone()).instrument(span),
                    )
                }
                ServiceType::Udp => {
                    let socket = UdpSocket::bind(&service.addr).await.with_context(|| {
                        format!("bind service {} on {} failed", service.name, service.addr)
                    })?;
                    info!(service = %service.name, bind = %socket.local_addr()?, "rathole udp service up");
                    tokio::spawn(
                        serve_udp(Arc::new(socket), state.clone(), pending.clone())
                            .instrument(span),
                    )
                }
            };
            tasks.push(task);
            services.insert(head, state);
        }

        // Drop data channel requests the client never answered.
        let gc = pending.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::time::sleep(DATA_CHANNEL_TIMEOUT).await;
                gc.retain(|_, p| p.created.elapsed() < DATA_CHANNEL_TIMEOUT * 2);
            }
        }));

        Ok(Arc::new(Self {
            services,
            pending,
            heartbeat: config.heartbeat_interval(),
            tasks,
        }))
    }

    /// Wrap as an inbound for [`borer_core::app::start_server`].
    pub fn inbound(self: &Arc<Self>) -> Arc<dyn Inbound> {
        Arc::new(TunnelInbound(self.clone()))
    }

    async fn serve_control(
        &self,
        state: Arc<ServiceState>,
        stream: InboundStream,
        peer: SocketAddr,
    ) -> anyhow::Result<()> {
        let (tx, mut rx) = mpsc::channel::<ControlMsg>(64);
        let id = state
            .next_control_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some((_, old)) = state.control.lock().await.replace((id, tx)) {
            // The newest client wins, like rathole: tell the old one to stop.
            let _ = old
                .send(ControlMsg::Error {
                    message: "replaced by a new client".into(),
                })
                .await;
        }
        info!(service = %state.service.name, %peer, "rathole client connected");

        let (mut reader, mut writer) = tokio::io::split(stream);
        ControlMsg::Hello {
            version: protocol::PROTOCOL_VERSION,
            service: state.service.name.clone(),
        }
        .write_to(&mut writer)
        .await?;

        let heartbeat = self.heartbeat;
        let writer_task = async move {
            let mut ticker = heartbeat.map(tokio::time::interval);
            loop {
                let msg = match &mut ticker {
                    Some(t) => tokio::select! {
                        m = rx.recv() => m,
                        _ = t.tick() => Some(ControlMsg::Heartbeat),
                    },
                    None => rx.recv().await,
                };
                let Some(msg) = msg else {
                    return anyhow::Ok(());
                };
                let fatal = matches!(msg, ControlMsg::Error { .. });
                msg.write_to(&mut writer).await?;
                if fatal {
                    return Ok(());
                }
            }
        };
        // The client never sends on the control channel; reading only detects close.
        let reader_task = async move {
            let mut sink = [0u8; 64];
            loop {
                let n = tokio::io::AsyncReadExt::read(&mut reader, &mut sink).await?;
                if n == 0 {
                    return anyhow::Ok(());
                }
            }
        };
        let result = tokio::select! {
            r = writer_task => r,
            r = reader_task => r,
        };

        let mut current = state.control.lock().await;
        if current.as_ref().is_some_and(|(cid, _)| *cid == id) {
            *current = None;
        }
        info!(service = %state.service.name, %peer, "rathole client disconnected");
        result
    }
}

struct TunnelInbound(Arc<TunnelServer>);

#[async_trait]
impl Inbound for TunnelInbound {
    fn accepts(&self, head: &str) -> bool {
        self.0.services.contains_key(head) || self.0.pending.contains_key(head)
    }

    async fn serve(&self, mut stream: InboundStream, peer: SocketAddr) -> anyhow::Result<()> {
        let head = protocol::read_head(&mut stream).await?;
        if let Some(state) = self.0.services.get(&head) {
            return self.0.serve_control(state.clone(), stream, peer).await;
        }
        let Some((_, pending)) = self.0.pending.remove(&head) else {
            bail!("unknown or expired data channel");
        };
        debug!(service = %pending.service, %peer, "rathole data channel opened");
        pending
            .tx
            .send(stream)
            .map_err(|_| anyhow!("visitor left before the data channel arrived"))
    }
}

async fn serve_tcp(
    listener: TcpListener,
    state: Arc<ServiceState>,
    pending: Arc<DashMap<String, PendingChannel>>,
) {
    loop {
        let (mut visitor, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                warn!(error = %e, "rathole accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = visitor.set_nodelay(true);
        let state = state.clone();
        let pending = pending.clone();
        tokio::spawn(
            async move {
                let channel = async {
                    let rx = state.request_data_channel(&pending).await?;
                    tokio::time::timeout(DATA_CHANNEL_TIMEOUT, rx)
                        .await
                        .context("client did not open a data channel in time")?
                        .context("data channel request dropped")
                };
                let mut channel = match channel.await {
                    Ok(c) => c,
                    Err(e) => {
                        warn!(%peer, "rathole visitor rejected: {e:#}");
                        return;
                    }
                };
                info!(%peer, "rathole visitor connected");
                match relay(&mut visitor, &mut channel, None).await {
                    Ok((up, down)) => debug!(%peer, up, down, "rathole visitor closed"),
                    Err(e) => debug!(%peer, "rathole visitor closed: {e}"),
                }
            }
            .instrument(info_span!("visitor", %peer)),
        );
    }
}

/// UDP: one data channel per service carries packets of every visitor,
/// tagged with the visitor address.
async fn serve_udp(
    socket: Arc<UdpSocket>,
    state: Arc<ServiceState>,
    pending: Arc<DashMap<String, PendingChannel>>,
) {
    let mut channel: Option<WriteHalf<InboundStream>> = None;
    let mut reader_task: Option<JoinHandle<()>> = None;
    let mut buf = vec![0u8; borer_core::udp::MAX_UDP_PAYLOAD];
    loop {
        let (n, from) = match socket.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) => {
                warn!(error = %e, "rathole udp recv failed");
                continue;
            }
        };
        if reader_task.as_ref().is_some_and(|t| t.is_finished()) {
            channel = None;
        }
        if channel.is_none() {
            let opened = async {
                let rx = state.request_data_channel(&pending).await?;
                tokio::time::timeout(DATA_CHANNEL_TIMEOUT, rx)
                    .await
                    .context("client did not open a data channel in time")?
                    .context("data channel request dropped")
            };
            match opened.await {
                Ok(stream) => {
                    let (r, w) = tokio::io::split(stream);
                    reader_task = Some(tokio::spawn(udp_downstream(r, socket.clone())));
                    channel = Some(w);
                    info!("rathole udp data channel ready");
                }
                Err(e) => {
                    debug!(peer = %from, "rathole udp packet dropped: {e:#}");
                    continue;
                }
            }
        }
        let packet = UdpPacket::new(
            borer_core::Address::SocketAddress(from),
            bytes::Bytes::copy_from_slice(&buf[..n]),
        );
        let w = channel.as_mut().expect("channel is set above");
        let sent = async {
            w.write_all(&frame::encode(&packet)?).await?;
            w.flush().await?;
            anyhow::Ok(())
        };
        if let Err(e) = sent.await {
            debug!("rathole udp data channel broken: {e:#}");
            channel = None;
        }
    }
}

async fn udp_downstream(mut reader: ReadHalf<InboundStream>, socket: Arc<UdpSocket>) {
    loop {
        let packet =
            match tokio::time::timeout(UDP_SESSION_TIMEOUT * 10, frame::read(&mut reader)).await {
                Ok(Ok(Some(p))) => p,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(e)) => {
                    debug!("rathole udp data channel read failed: {e:#}");
                    return;
                }
            };
        let borer_core::Address::SocketAddress(visitor) = packet.addr else {
            continue;
        };
        if let Err(e) = socket.send_to(&packet.data, visitor).await {
            debug!(%visitor, "rathole udp send failed: {e}");
        }
    }
}
