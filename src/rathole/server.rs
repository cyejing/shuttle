//! Server side of the NAT traversal tunnel.
//!
//! For every service the server listens on `bind_addr` and keeps a pool of
//! data channels the client opened in advance. A visitor takes a parked
//! channel, the server writes [`DataChannelCmd`] on it and splices the two,
//! so no TLS handshake sits between the visitor and the first byte. Control
//! and data channels arrive on the shared TLS port through
//! [`borer_core::server::Inbound`].

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use borer_core::{
    Address, AsyncStream,
    common::{
        relay::relay,
        udp::{MAX_UDP_PAYLOAD, UdpPacket},
    },
    protocol::trojan::udp as frame,
    server::Inbound,
};
use futures::FutureExt as _;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _, ReadHalf, WriteHalf},
    net::{TcpListener, UdpSocket},
    sync::{Mutex, mpsc},
    task::JoinHandle,
};
use tracing::{Instrument as _, debug, info, info_span, warn};

use super::{
    config::{RatholeServerConfig, Service, ServiceType},
    protocol::{self, ControlMsg, DataChannelCmd},
};

/// How long a visitor waits for a data channel.
const DATA_CHANNEL_TIMEOUT: Duration = Duration::from_secs(10);
/// Control channel heartbeat; clients reconnect after 40 s of silence.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
/// Parked data channels the client keeps per service.
const TCP_POOL_SIZE: u8 = 8;
const UDP_POOL_SIZE: u8 = 1;

type Channel = Box<dyn AsyncStream>;

/// Live state of one service.
struct ServiceState {
    service: Service,
    /// The connected client's control channel, newest client wins.
    control: std::sync::Mutex<Option<(u64, mpsc::Sender<ControlMsg>)>>,
    next_control_id: AtomicU64,
    pool_tx: mpsc::Sender<Channel>,
    pool_rx: Mutex<mpsc::Receiver<Channel>>,
}

impl ServiceState {
    fn new(service: Service) -> Self {
        let size = pool_size(service.service_type) as usize;
        // Room for the steady pool plus channels opened on demand.
        let (pool_tx, pool_rx) = mpsc::channel(size * 4);
        Self {
            service,
            control: std::sync::Mutex::new(None),
            next_control_id: AtomicU64::new(0),
            pool_tx,
            pool_rx: Mutex::new(pool_rx),
        }
    }

    fn control(&self) -> Option<mpsc::Sender<ControlMsg>> {
        let control = self.control.lock().ok()?;
        control.as_ref().map(|(_, tx)| tx.clone())
    }

    /// Take a live parked data channel and start it with `cmd`.
    async fn take_channel(&self, cmd: DataChannelCmd) -> anyhow::Result<Channel> {
        let mut pool = self.pool_rx.lock().await;
        loop {
            let mut channel = match pool.try_recv() {
                Ok(c) => c,
                Err(_) => {
                    // Pool exhausted (burst of visitors): ask for one more.
                    let control = self.control().context("no client connected")?;
                    let _ = control.try_send(ControlMsg::CreateDataChannel);
                    tokio::time::timeout(DATA_CHANNEL_TIMEOUT, pool.recv())
                        .await
                        .context("client did not open a data channel in time")?
                        .context("data channel pool closed")?
                }
            };
            if !is_alive(&mut channel) {
                debug!("[rathole] skip closed data channel");
                continue;
            }
            match cmd.write_to(&mut channel).await {
                Ok(()) => return Ok(channel),
                Err(e) => {
                    debug!(error = %format_args!("{e:#}"), "[rathole] skip broken data channel")
                }
            }
        }
    }
}

fn pool_size(service_type: ServiceType) -> u8 {
    match service_type {
        ServiceType::Tcp => TCP_POOL_SIZE,
        ServiceType::Udp => UDP_POOL_SIZE,
    }
}

/// A parked channel must have nothing to read: EOF or data means the client
/// closed it (it recycles idle channels) or broke the protocol.
fn is_alive(channel: &mut Channel) -> bool {
    let mut probe = [0u8; 1];
    channel.read(&mut probe).now_or_never().is_none()
}

/// The tunnel server: owns the service listeners and routes channels.
pub struct TunnelServer {
    /// Control channel head -> service.
    control_heads: HashMap<String, Arc<ServiceState>>,
    /// Data channel head -> service.
    data_heads: HashMap<String, Arc<ServiceState>>,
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
        let mut control_heads = HashMap::new();
        let mut data_heads = HashMap::new();
        let mut tasks = Vec::new();

        for service in config.services()? {
            let state = Arc::new(ServiceState::new(service.clone()));
            let span = info_span!("rathole", service = %service.name);
            let bind_failed =
                || format!("bind service {} on {} failed", service.name, service.addr);
            let task = match service.service_type {
                ServiceType::Tcp => {
                    let listener = TcpListener::bind(&service.addr)
                        .await
                        .with_context(bind_failed)?;
                    info!(service = %service.name, bind = %listener.local_addr()?, "[rathole/tcp] service up");
                    tokio::spawn(serve_tcp(listener, state.clone()).instrument(span))
                }
                ServiceType::Udp => {
                    let socket = UdpSocket::bind(&service.addr)
                        .await
                        .with_context(bind_failed)?;
                    info!(service = %service.name, bind = %socket.local_addr()?, "[rathole/udp] service up");
                    tokio::spawn(serve_udp(Arc::new(socket), state.clone()).instrument(span))
                }
            };
            tasks.push(task);
            control_heads.insert(
                protocol::control_head(&service.name, &service.token),
                state.clone(),
            );
            data_heads.insert(protocol::data_head(&service.name, &service.token), state);
        }

        Ok(Arc::new(Self {
            control_heads,
            data_heads,
            tasks,
        }))
    }

    /// Wrap as an inbound for the shared TLS port.
    pub fn inbound(self: &Arc<Self>) -> Arc<dyn Inbound> {
        Arc::new(TunnelInbound(self.clone()))
    }
}

async fn serve_control(state: Arc<ServiceState>, stream: Channel) -> anyhow::Result<()> {
    let (tx, mut rx) = mpsc::channel::<ControlMsg>(64);
    let id = state.next_control_id.fetch_add(1, Ordering::Relaxed);
    let old = state
        .control
        .lock()
        .ok()
        .and_then(|mut c| c.replace((id, tx)));
    if let Some((_, old)) = old {
        // The newest client wins, like rathole: tell the old one to stop.
        let _ = old.try_send(ControlMsg::Error {
            message: "replaced by a new client".into(),
        });
    }
    info!("[rathole] client connected");

    let (mut reader, mut writer) = tokio::io::split(stream);
    ControlMsg::Hello {
        version: protocol::PROTOCOL_VERSION,
        service: state.service.name.clone(),
        pool: pool_size(state.service.service_type),
    }
    .write_to(&mut writer)
    .await?;

    let writer_task = async move {
        let mut ticker = tokio::time::interval(HEARTBEAT_INTERVAL);
        ticker.tick().await;
        loop {
            let msg = tokio::select! {
                m = rx.recv() => m,
                _ = ticker.tick() => Some(ControlMsg::Heartbeat),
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
        while reader.read(&mut sink).await? > 0 {}
        anyhow::Ok(())
    };
    let result = tokio::select! {
        r = writer_task => r,
        r = reader_task => r,
    };

    if let Ok(mut current) = state.control.lock() {
        if current.as_ref().is_some_and(|(cid, _)| *cid == id) {
            *current = None;
        }
    }
    info!("[rathole] client disconnected");
    result
}

struct TunnelInbound(Arc<TunnelServer>);

#[async_trait]
impl Inbound for TunnelInbound {
    fn accepts(&self, head: &str) -> bool {
        self.0.control_heads.contains_key(head) || self.0.data_heads.contains_key(head)
    }

    async fn serve(&self, mut stream: Channel, _peer: SocketAddr) -> anyhow::Result<()> {
        let head = protocol::read_head(&mut stream).await?;
        if let Some(state) = self.0.control_heads.get(&head) {
            let span = info_span!("rathole", service = %state.service.name);
            return serve_control(state.clone(), stream).instrument(span).await;
        }
        let Some(state) = self.0.data_heads.get(&head) else {
            bail!("unknown rathole head");
        };
        if state.pool_tx.try_send(stream).is_err() {
            debug!(service = %state.service.name, "[rathole] data channel pool full, drop channel");
        }
        Ok(())
    }
}

async fn serve_tcp(listener: TcpListener, state: Arc<ServiceState>) {
    loop {
        let (mut visitor, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                warn!(error = %e, "[rathole] accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = visitor.set_nodelay(true);
        let state = state.clone();
        tokio::spawn(
            async move {
                let mut channel = match state.take_channel(DataChannelCmd::StartTcp).await {
                    Ok(c) => c,
                    Err(e) => {
                        warn!(error = %format_args!("{e:#}"), "[rathole/tcp] visitor rejected");
                        return;
                    }
                };
                debug!("[rathole/tcp] visitor connected");
                match relay(&mut visitor, &mut channel, None).await {
                    Ok((up, down)) => debug!(up, down, "[rathole/tcp] visitor closed"),
                    Err(e) => debug!(error = %e, "[rathole/tcp] visitor closed"),
                }
            }
            .instrument(info_span!("visitor", %peer)),
        );
    }
}

/// UDP: one data channel per service carries packets of every visitor,
/// tagged with the visitor address.
async fn serve_udp(socket: Arc<UdpSocket>, state: Arc<ServiceState>) {
    let mut channel: Option<(WriteHalf<Channel>, JoinHandle<()>)> = None;
    let mut buf = vec![0u8; MAX_UDP_PAYLOAD];
    loop {
        let (n, from) = match socket.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) => {
                debug!(error = %e, "[rathole/udp] recv failed");
                continue;
            }
        };
        if channel.as_ref().is_some_and(|(_, t)| t.is_finished()) {
            channel = None;
        }
        if channel.is_none() {
            match state.take_channel(DataChannelCmd::StartUdp).await {
                Ok(stream) => {
                    let (r, w) = tokio::io::split(stream);
                    let task = tokio::spawn(udp_downstream(r, socket.clone()).in_current_span());
                    channel = Some((w, task));
                    info!("[rathole/udp] data channel ready");
                }
                Err(e) => {
                    debug!(peer = %from, error = %format_args!("{e:#}"), "[rathole/udp] packet dropped");
                    continue;
                }
            }
        }
        let Some((w, _)) = channel.as_mut() else {
            continue;
        };
        let packet = UdpPacket::new(
            Address::SocketAddress(from),
            bytes::Bytes::copy_from_slice(&buf[..n]),
        );
        let sent = async {
            w.write_all(&frame::encode(&packet)?).await?;
            w.flush().await?;
            anyhow::Ok(())
        };
        if let Err(e) = sent.await {
            debug!(error = %format_args!("{e:#}"), "[rathole/udp] data channel broken");
            if let Some((_, task)) = channel.take() {
                task.abort();
            }
        }
    }
}

async fn udp_downstream(mut reader: ReadHalf<Channel>, socket: Arc<UdpSocket>) {
    loop {
        let packet = match frame::read(&mut reader).await {
            Ok(Some(p)) => p,
            Ok(None) => return,
            Err(e) => {
                debug!(error = %format_args!("{e:#}"), "[rathole/udp] data channel read failed");
                return;
            }
        };
        let Address::SocketAddress(visitor) = packet.addr else {
            continue;
        };
        if let Err(e) = socket.send_to(&packet.data, visitor).await {
            debug!(%visitor, error = %e, "[rathole/udp] send failed");
        }
    }
}
