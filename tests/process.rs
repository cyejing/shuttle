//! Process-level test: the real `shuttle` binary as server and client, with
//! the proxy and NAT traversal running together.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn shuttle(args: &[&str], dir: &Path) -> Proc {
    Proc(
        Command::new(env!("CARGO_BIN_EXE_shuttle"))
            .args(args)
            .current_dir(dir)
            .env("BORER_ALLOW_PRIVATE", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn shuttle"),
    )
}

fn echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut r = s.try_clone().unwrap();
                let _ = std::io::copy(&mut r, &mut s);
            });
        }
    });
    addr
}

/// Retry until `f` succeeds or 15 s pass.
fn eventually(what: &str, mut f: impl FnMut() -> std::io::Result<()>) {
    let start = Instant::now();
    loop {
        match f() {
            Ok(()) => return,
            Err(e) if start.elapsed() < Duration::from_secs(15) => {
                let _ = e;
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => panic!("{what}: {e}"),
        }
    }
}

fn echo_round_trip(mut s: TcpStream, payload: &[u8]) -> std::io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.write_all(payload)?;
    let mut out = vec![0u8; payload.len()];
    s.read_exact(&mut out)?;
    if out != payload {
        return Err(std::io::Error::other("payload mismatch"));
    }
    Ok(())
}

fn socks_connect(proxy: SocketAddr, target: SocketAddr) -> std::io::Result<TcpStream> {
    let mut s = TcpStream::connect(proxy)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.write_all(&[5, 1, 0])?;
    let mut hs = [0u8; 2];
    s.read_exact(&mut hs)?;
    let SocketAddr::V4(v4) = target else {
        unreachable!()
    };
    let mut req = vec![5, 1, 0, 1];
    req.extend_from_slice(&v4.ip().octets());
    req.extend_from_slice(&v4.port().to_be_bytes());
    s.write_all(&req)?;
    let mut reply = [0u8; 10];
    s.read_exact(&mut reply)?;
    if reply[1] != 0 {
        return Err(std::io::Error::other(format!("socks reply {}", reply[1])));
    }
    Ok(s)
}

#[test]
fn shuttle_binary_runs_proxy_and_tunnel() {
    let dir = tempfile::tempdir().unwrap();
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let server_port = free_port();
    let service_port = free_port();
    let proxy_port = free_port();
    let local = echo_server();
    let target = echo_server();

    std::fs::write(
        dir.path().join("server.yaml"),
        format!(
            "logs: logs-server\nlisten: 127.0.0.1:{server_port}\n\
             tls: {{cert: \"{c}\", key: \"{k}\"}}\n\
             auth: {{type: password, password: pw}}\n\
             rathole:\n  services:\n    echo: {{token: tk, bind_addr: \"127.0.0.1:{service_port}\"}}\n",
            c = examples.join("server.crt").display(),
            k = examples.join("server.key").display(),
        ),
    )
    .unwrap();
    std::fs::write(dir.path().join("all.txt"), "***\n").unwrap();
    std::fs::write(
        dir.path().join("client.yaml"),
        format!(
            "logs: logs-client\nserver: 127.0.0.1:{server_port}\n\
             tls: {{insecure: true, sni: localhost}}\n\
             proxy: {{listen: \"127.0.0.1:{proxy_port}\", auth: pw}}\n\
             proxy_list: all.txt\ndirect_list: direct.txt\n\
             rathole:\n  services:\n    echo: {{token: tk, local_addr: \"{local}\"}}\n"
        ),
    )
    .unwrap();

    for (mode, file) in [("server", "server.yaml"), ("client", "client.yaml")] {
        let ok = Command::new(env!("CARGO_BIN_EXE_shuttle"))
            .args(["check", mode, "-c", file])
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success();
        assert!(ok, "check {mode}");
    }

    let _server = shuttle(&["server", "-c", "server.yaml"], dir.path());
    eventually("server up", || {
        TcpStream::connect(("127.0.0.1", server_port)).map(drop)
    });
    let _client = shuttle(&["client", "-c", "client.yaml"], dir.path());

    eventually("tunnel", || {
        echo_round_trip(
            TcpStream::connect(("127.0.0.1", service_port))?,
            b"through the tunnel",
        )
    });
    let proxy = SocketAddr::from(([127, 0, 0, 1], proxy_port));
    eventually("proxy", || {
        echo_round_trip(socks_connect(proxy, target)?, b"through the proxy")
    });
    assert!(dir.path().join("logs-server/app.log").exists());
    assert!(dir.path().join("logs-client/app.log").exists());
}

#[test]
fn invalid_config_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("bad.yaml"),
        "server: a:1\nrathole: {services: {ssh: {token: t, local_addr: x, bind_addr: y}}}\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_shuttle"))
        .args(["check", "client", "-c", "bad.yaml"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("bind_addr"));
}
