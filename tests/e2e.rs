//! End-to-end tests: real shuttle server and client over loopback TLS.
//!
//! Covers the NAT traversal tunnel (TCP, UDP, wrong token, reconnect after a
//! server restart) and the proxy sharing the same TLS port.

use std::{
    net::SocketAddr,
    path::Path,
    time::{Duration, Instant},
};

use shuttle::{
    Client, Server,
    config::{ClientConfig, ServerConfig},
    start_client, start_server,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    time::timeout,
};

const T: Duration = Duration::from_secs(10);
const PROXY_PASSWORD: &str = "shuttle-e2e";

fn init_log() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = borer_core::app::setup_log(std::env::temp_dir().join("shuttle-e2e-logs"));
    });
}

fn cert(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join(name)
        .display()
        .to_string()
}

fn free_tcp_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn tcp_echo() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut ts, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = ts.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    addr
}

async fn udp_echo() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65536];
        while let Ok((n, from)) = socket.recv_from(&mut buf).await {
            let _ = socket.send_to(&buf[..n], from).await;
        }
    });
    addr
}

async fn server(listen: &str, services: &str) -> Server {
    init_log();
    let yaml = format!(
        "listen: {listen}\n\
         tls: {{cert: \"{c}\", key: \"{k}\"}}\n\
         auth: {{type: password, password: {PROXY_PASSWORD}}}\n\
         rathole:\n  heartbeat_interval: 1\n  services:\n{services}",
        c = cert("server.crt"),
        k = cert("server.key"),
    );
    let mut config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
    config.validate().unwrap();
    // Test targets listen on loopback.
    config.core.outbound = borer_core::outbound::Outbound::allow_all();
    start_server(&config).await.unwrap()
}

async fn client(server: SocketAddr, services: &str, proxy: &str) -> Client {
    let yaml = format!(
        "server: \"{server}\"\n\
         tls: {{insecure: true, sni: localhost}}\n\
         {proxy}\n\
         rathole:\n  heartbeat_timeout: 3\n  retry_interval: 1\n  services:\n{services}"
    );
    let config: ClientConfig = serde_yaml::from_str(&yaml).unwrap();
    config.validate().unwrap();
    start_client(&config).await.unwrap()
}

/// Retry `f` until it succeeds: the client registers asynchronously.
async fn eventually<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let start = Instant::now();
    loop {
        match f().await {
            Ok(()) => return,
            Err(e) if start.elapsed() < T => {
                tracing::debug!("{what} not ready yet: {e:#}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => panic!("{what} failed: {e:#}"),
        }
    }
}

async fn tcp_round_trip(addr: SocketAddr, len: usize) -> anyhow::Result<()> {
    let mut ts = timeout(T, TcpStream::connect(addr)).await??;
    let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    let (mut r, mut w) = ts.split();
    let send = async {
        w.write_all(&payload).await?;
        anyhow::Ok(())
    };
    let mut out = vec![0u8; len];
    let recv = async {
        timeout(T, r.read_exact(&mut out)).await??;
        anyhow::Ok(())
    };
    tokio::try_join!(send, recv)?;
    anyhow::ensure!(out == payload, "payload mismatch");
    Ok(())
}

async fn udp_round_trip(addr: SocketAddr, payload: &[u8]) -> anyhow::Result<()> {
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    socket.send_to(payload, addr).await?;
    let mut buf = vec![0u8; 65536];
    let n = timeout(Duration::from_secs(1), socket.recv(&mut buf)).await??;
    anyhow::ensure!(&buf[..n] == payload, "udp payload mismatch");
    Ok(())
}

#[tokio::test]
async fn tcp_service_is_forwarded() {
    let local = tcp_echo().await;
    let bind = format!("127.0.0.1:{}", free_tcp_port());
    let server = server(
        "127.0.0.1:0",
        &format!("    echo: {{token: t1, bind_addr: \"{bind}\"}}\n"),
    )
    .await;
    let _client = client(
        server.proxy.tcp_addr,
        &format!("    echo: {{token: t1, local_addr: \"{local}\"}}\n"),
        "",
    )
    .await;

    let visitor: SocketAddr = bind.parse().unwrap();
    eventually("tcp tunnel", || tcp_round_trip(visitor, 16)).await;
    tcp_round_trip(visitor, 4 * 1024 * 1024).await.unwrap();
    // Many concurrent visitors each get their own data channel.
    let tasks: Vec<_> = (0..20)
        .map(|_| tokio::spawn(tcp_round_trip(visitor, 64 * 1024)))
        .collect();
    for t in tasks {
        t.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn udp_service_is_forwarded_per_visitor() {
    let local = udp_echo().await;
    let bind = format!("127.0.0.1:{}", free_udp_port());
    let server = server(
        "127.0.0.1:0",
        &format!("    dns: {{type: udp, token: t2, bind_addr: \"{bind}\"}}\n"),
    )
    .await;
    let _client = client(
        server.proxy.tcp_addr,
        &format!("    dns: {{type: udp, token: t2, local_addr: \"{local}\"}}\n"),
        "",
    )
    .await;

    let visitor: SocketAddr = bind.parse().unwrap();
    eventually("udp tunnel", || udp_round_trip(visitor, b"first")).await;
    // Several visitors at once, each must get its own replies back.
    let tasks: Vec<_> = (0..8u8)
        .map(|i| {
            tokio::spawn(async move {
                let payload = vec![i; 1000 + i as usize];
                for _ in 0..5 {
                    if udp_round_trip(visitor, &payload).await.is_ok() {
                        return Ok(());
                    }
                }
                anyhow::bail!("visitor {i} got no reply")
            })
        })
        .collect();
    for t in tasks {
        t.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn wrong_token_is_not_registered() {
    let local = tcp_echo().await;
    let bind = format!("127.0.0.1:{}", free_tcp_port());
    let server = server(
        "127.0.0.1:0",
        &format!("    echo: {{token: right, bind_addr: \"{bind}\"}}\n"),
    )
    .await;
    let _client = client(
        server.proxy.tcp_addr,
        &format!("    echo: {{token: wrong, local_addr: \"{local}\"}}\n"),
        "",
    )
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;

    // The service port accepts, but without a registered client the visitor is dropped.
    let visitor: SocketAddr = bind.parse().unwrap();
    assert!(tcp_round_trip(visitor, 16).await.is_err());
}

#[tokio::test]
async fn client_reconnects_after_server_restart() {
    let local = tcp_echo().await;
    let listen = format!("127.0.0.1:{}", free_tcp_port());
    let bind = format!("127.0.0.1:{}", free_tcp_port());
    let services = format!("    echo: {{token: t3, bind_addr: \"{bind}\"}}\n");
    let first = server(&listen, &services).await;
    let _client = client(
        listen.parse().unwrap(),
        &format!("    echo: {{token: t3, local_addr: \"{local}\"}}\n"),
        "",
    )
    .await;
    let visitor: SocketAddr = bind.parse().unwrap();
    eventually("tunnel before restart", || tcp_round_trip(visitor, 16)).await;

    drop(first);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _second = server(&listen, &services).await;
    eventually("tunnel after restart", || tcp_round_trip(visitor, 16)).await;
}

#[tokio::test]
async fn proxy_and_tunnel_share_the_tls_port() {
    let local = tcp_echo().await;
    let target = tcp_echo().await;
    let bind = format!("127.0.0.1:{}", free_tcp_port());
    let server = server(
        "127.0.0.1:0",
        &format!("    echo: {{token: t4, bind_addr: \"{bind}\"}}\n"),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("proxy.txt"), "***\n").unwrap();
    let proxy = format!(
        "proxy: {{listen: 127.0.0.1:0, auth: {PROXY_PASSWORD}, mode: trojan}}\n\
         proxy_list: \"{}\"\ndirect_list: \"{}\"",
        dir.path().join("proxy.txt").display(),
        dir.path().join("direct.txt").display()
    );
    let client = client(
        server.proxy.tcp_addr,
        &format!("    echo: {{token: t4, local_addr: \"{local}\"}}\n"),
        &proxy,
    )
    .await;

    eventually("tunnel", || tcp_round_trip(bind.parse().unwrap(), 1024)).await;

    // socks5 CONNECT through the trojan proxy on the same server port.
    let proxy_addr = client.proxy.as_ref().unwrap().local_addr();
    let mut ts = TcpStream::connect(proxy_addr).await.unwrap();
    ts.write_all(&[5, 1, 0]).await.unwrap();
    let mut hs = [0u8; 2];
    ts.read_exact(&mut hs).await.unwrap();
    assert_eq!(hs, [5, 0]);
    let SocketAddr::V4(v4) = target else {
        unreachable!()
    };
    let mut req = vec![5, 1, 0, 1];
    req.extend_from_slice(&v4.ip().octets());
    req.extend_from_slice(&v4.port().to_be_bytes());
    ts.write_all(&req).await.unwrap();
    let mut reply = [0u8; 10];
    timeout(T, ts.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply[1], 0, "socks reply");
    ts.write_all(b"via-proxy").await.unwrap();
    let mut out = [0u8; 9];
    timeout(T, ts.read_exact(&mut out)).await.unwrap().unwrap();
    assert_eq!(&out, b"via-proxy");
}
