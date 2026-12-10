# Shuttle

## 项目概述

Shuttle 是用 Rust 编写的加密代理和内网穿透工具：

- **加密上网**：Trojan（可选 sing-box 兼容的 h2mux 多路复用）、WebSocket、Hysteria 2。本地提供 socks5/http 代理，支持 TCP 和 UDP。
- **内网穿透**：参考 [rathole](https://github.com/rathole-org/rathole)，按服务名配置，支持 TCP 和 UDP，有心跳和断线重连。
- 代理和内网穿透共用服务端的同一个 TLS 端口；未认证的流量会看到伪装网站。

## 技术栈

- Rust 1.86.0（Edition 2024），Tokio
- 核心库 `borer-core`（同级目录 `../borer-core`，当前 0.6.0，开启 `app` feature）
- 同族项目：`../borer-cli`（只有代理的 `borer` 命令行）、`borer-st`、`borer-board`

## 三个仓库的分工

| 仓库 | 内容 |
|---|---|
| `borer-core` | 全部代理能力：协议（trojan、mux、hysteria2、websocket）、拨号器、本地 socks5/http 入口、出站策略、伪装，以及 `app` 层（YAML 配置、认证、日志、`start_proxy`、`start_server`） |
| `borer-cli` | `borer` 二进制，只是对 `borer_core::app` 的薄封装 |
| `shuttle` | 复用 `borer_core::app`，另加内网穿透（`src/rathole/`） |

代理相关的改动都放在 borer-core；shuttle 只负责内网穿透和命令行。

## 项目结构

```
shuttle/
├── src/
│   ├── main.rs           # 只解析命令行，调用 shuttle::run
│   ├── lib.rs            # Args/Mode、run、start_server、start_client
│   ├── config.rs         # ClientConfig / ServerConfig = borer-core 配置（flatten）+ rathole 块
│   └── rathole/          # 内网穿透
│       ├── mod.rs        # 架构说明
│       ├── config.rs     # services 配置（按服务名，token，tcp/udp）
│       ├── protocol.rs   # 线上协议：head、控制消息
│       ├── server.rs     # TunnelServer：服务监听、控制通道、数据通道路由；实现 borer-core Inbound
│       └── client.rs     # TunnelClient：每个服务一条控制通道，心跳超时与指数退避重连
├── examples/             # 带注释的配置示例（tests 会校验它们都能加载）
└── tests/
    ├── e2e.rs            # 进程内端到端：TCP/UDP 穿透、错误 token、服务端重启后重连、代理与穿透共用端口
    └── process.rs        # 启动真实 shuttle 二进制验证代理和穿透
```

## 核心流程

### 服务端 TLS 端口上的分流（borer-core `app::server`）

TLS 握手后读第一行的 56 个字符：

1. 由 `Inbound`（shuttle 的 `TunnelServer`）识别：控制通道 head 为 `sha224("{服务名}:{token}")`，数据通道 head 为一次性 id。
2. 否则按 Trojan 认证（password / userpass / http / command）。
3. 都不匹配，交给 masquerade 伪装网站处理。

握手和读请求限时 10 秒；代理出站拒绝内网地址，连接超时 5 秒、空闲 300 秒断开。这些是 `ServerConfig` 上的 `#[serde(skip)]` 字段，不进配置文件；测试通过代码或 `BORER_ALLOW_PRIVATE=1` 放开内网。

### 内网穿透协议（`src/rathole/protocol.rs`）

- 控制消息格式为 `tag(u8) | len(u16) | payload`，共四种：Hello、Heartbeat、CreateDataChannel、Error。
- 访客连接服务端 `bind_addr` 后，服务端生成一次性 id，通过控制通道发 CreateDataChannel；客户端用该 id 回连作为数据通道，再拼接到 `local_addr`。
- TCP 服务每个访客一条数据通道。UDP 服务共用一条数据通道，帧格式复用 Trojan UDP（`地址 | 长度 | CRLF | 数据`），地址为访客地址；客户端为每个访客建一个本地 UDP socket。

## 开发指南

```bash
./patch.sh          # 本地联调：让 borer-core 依赖指向 ../borer-core
make check          # cargo check + fmt --check + clippy -D warnings
cargo test          # 单元测试 + e2e
./target/debug/shuttle check server -c examples/server.yaml   # 校验配置
```

- 错误处理用 `anyhow`，返回 `Result`，不要 `unwrap`/`panic`；配置在加载时用 `validate()` 校验并给出具体字段名。
- 日志用 `tracing`，连接级日志放在 `conn{id, peer}` 或 `rathole{service}` span 里；正常断开记 debug，需要用户处理的记 warn。
- 改了配置格式要同步 `examples/`，`config::tests::shipped_examples_are_valid` 会校验示例。
- borer-core 的端到端测试在 `../borer-core/tests/app_e2e.rs`（需要 `--all-features`）。

## 发布

`release.sh` 会把 `borer-core` 依赖改成 `../borer-core` 当前的版本号，并删掉 `[patch.crates-io]`。
所以发版前要先在 borer-core 里 `make release`，把对应版本发布到 crates.io。
