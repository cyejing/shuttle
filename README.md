[![ci-test-build](https://github.com/cyejing/shuttle/actions/workflows/ci-test-build.yml/badge.svg)](https://github.com/cyejing/shuttle/actions/workflows/ci-test-build.yml)
[![License](https://img.shields.io/crates/l/shuttle-station)](https://github.com/cyejing/shuttle/blob/master/LICENSE)

Connect to networks without pain

## 功能

- **加密上网**：Trojan（可选 mux）、WebSocket、Hysteria 2 三种协议，本地提供 socks5/http 代理，支持 UDP。
- **内网穿透**：参考 [rathole](https://github.com/rathole-org/rathole) 的设计，按服务名配置，支持 TCP 和 UDP，断线自动重连。
- 代理和内网穿透共用服务端的同一个 TLS 端口。未认证的流量会看到伪装网站。

## 架构

```text
             ┌──────┐                          ┌─────────┐
             │ user │                          │ visitor │
             └──┬───┘                          └────┬────┘
                │ socks5/http                       │ bind_addr
          ┌─────▼──────┐                            │
          │   shuttle  │  trojan / ws / hysteria2   │
          │   client   ├───────────┐                │
          └────────────┘           │                │
                          ┌────────▼────────────────▼──┐
                          │   public shuttle server    │
                          │  (one TLS port, + QUIC)    │
                          └────────┬────────────────▲──┘
                                   │                │ control + data channels
                            ┌──────▼─────┐   ┌──────┴──────┐
                            │  internet  │   │ LAN shuttle │──> local_addr
                            └────────────┘   │   client    │
                                             └─────────────┘
```

## 下载

从 [Release 页面](https://github.com/cyejing/shuttle/releases) 下载可执行文件。

## 快速开始

```bash
./shuttle server -c examples/server.yaml          # 服务端
./shuttle client -c examples/client.yaml          # 代理客户端
./shuttle client -c examples/client-rathole.yaml  # 内网穿透客户端
./shuttle check server -c examples/server.yaml    # 只校验配置
```

`examples/` 里的每个配置都有完整注释：

| 文件 | 用途 |
|---|---|
| `server.yaml` | 服务端：Trojan、Hysteria 2、WebSocket、伪装、内网穿透服务 |
| `client.yaml` | 代理客户端（trojan，默认开启 mux） |
| `client-ws.yaml` | 代理客户端（websocket） |
| `client-hy2.yaml` | 代理客户端（hysteria2） |
| `client-rathole.yaml` | 内网穿透客户端 |

### 加密上网

```yaml
# server.yaml
listen: 0.0.0.0:4845
tls: {cert: server.crt, key: server.key}
auth: {type: password, password: your_password}
hysteria2: {listen: 0.0.0.0:4845}   # 可选
masquerade:
  type: proxy
  proxy: {url: https://news.ycombinator.com/}
```

```yaml
# client.yaml
server: example.com:4845
proxy:
  listen: 127.0.0.1:1082
  auth: your_password
  mode: trojan          # direct | trojan | websocket | hysteria2
```

浏览器把 socks5 或 http 代理设为 `127.0.0.1:1082` 即可。

服务端固定拒绝代理到回环和内网地址；出站连接超时 5 秒，空闲 300 秒断开，TLS 握手和首行请求限时 10 秒。这些不在配置文件里。

| 参数 | 默认值 | 说明 |
|---|---|---|
| `proxy.mux.enabled` | `true` | 多路复用（trojan/websocket），兼容 sing-box h2mux |
| `proxy.username` / `proxy.password` | 无 | 本地代理认证；对局域网开放时务必设置 |
| `proxy.udp` | `true` | socks5 UDP ASSOCIATE |
| `connect_timeout` | `3` | 连接超时（秒） |
| `proxy_list` | `proxy.txt` | 自动学习的“需走代理”地址；写入 `***` 表示全部走代理 |
| `direct_list` | `direct.txt` | 自动学习的“可直连”地址 |

### 内网穿透

服务端声明服务在哪里对外暴露，客户端声明服务从哪里提供，两端用服务名和 token 对应：

```yaml
# server.yaml（追加）
rathole:
  services:
    ssh:
      token: your_ssh_token
      bind_addr: 0.0.0.0:4022
    dns:
      type: udp
      token: your_dns_token
      bind_addr: 0.0.0.0:5353
```

```yaml
# client-rathole.yaml（运行在内网机器上）
server: example.com:4845
rathole:
  services:
    ssh:
      token: your_ssh_token
      local_addr: 127.0.0.1:22
    dns:
      type: udp
      token: your_dns_token
      local_addr: 127.0.0.1:53
```

此后访问 `example.com:4022` 就等于访问内网机器的 `127.0.0.1:22`。

工作方式：

- 每个服务一条控制通道，认证方式为 `sha224(服务名:token)`。服务端每 `heartbeat_interval`（默认 30 秒）发一次心跳。客户端超过 `heartbeat_timeout`（默认 40 秒）没收到心跳就重连，重连间隔按指数退避，最长 60 秒。
- 有访客连接时，服务端通过控制通道下发一次性 id，客户端用这个 id 回连，建立数据通道。TCP 服务每个访客一条数据通道；UDP 服务共用一条数据通道，按访客地址区分。
- 控制通道和数据通道都走代理的 TLS 端口。token 错误时只会看到伪装网站。
- 同一服务有新客户端连上时，旧客户端会被替换。

> 旧格式的 `hole` / `rathole.passwords` 已不再支持。程序启动时会报错，并给出新格式示例。

## 日志

日志同时写到终端和 `logs` 目录（`app.log`，以及只记录告警和错误的 `error.log`），按天和按大小滚动。
级别用 `RUST_LOG` 控制，例如 `RUST_LOG=debug ./shuttle server`。每条连接的日志都带 `conn{id=… peer=…}`，内网穿透的日志带 `rathole{service=…}`。

## 开发

```bash
make check   # cargo check、fmt、clippy -D warnings
cargo test   # 单元测试，tests/e2e.rs（进程内端到端），tests/process.rs（真实二进制）
```

本地联调 borer-core 时先运行 `./patch.sh`，让依赖指向 `../borer-core`。

## License

GNU General Public License v3.0
