[![ci-test-build](https://github.com/cyejing/shuttle/actions/workflows/ci-test-build.yml/badge.svg)](https://github.com/cyejing/shuttle/actions/workflows/ci-test-build.yml)
[![License](https://img.shields.io/crates/l/shuttle-station)](https://github.com/cyejing/shuttle/blob/master/LICENSE)

Connect to networks without pain

## 功能

- **加密上网**：Trojan（可选 mux）、Trojan over WebSocket、Hysteria 2，本地提供 socks5/http 代理，支持 UDP。
- **内网穿透**：参考 [rathole](https://github.com/rathole-org/rathole)，按服务名配置，支持 TCP 和 UDP，预建数据通道，断线自动重连。
- 代理、WebSocket 和内网穿透共用服务端的同一个 TLS 端口。未认证的流量看到的是 nginx 的 404 页面。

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

`examples/` 里的配置都有注释：

| 文件 | 用途 |
|---|---|
| `server.yaml` | 服务端完整配置，可选项以注释给出 |
| `client.yaml` | 客户端完整配置（trojan，默认开启 mux） |
| `client-ws.yaml` | 代理客户端：Trojan over WebSocket |
| `client-hy2.yaml` | 代理客户端：Hysteria 2 |
| `client-rathole.yaml` | 内网穿透客户端 |

### 加密上网

```yaml
# server.yaml
listen: 0.0.0.0:443
tls: {cert: cert.pem, key: key.pem}
auth: {password: your_password}
# websocket: {path: /fly}           # 可选，同一端口
# hysteria2: {listen: 0.0.0.0:443}  # 可选，UDP 端口
```

```yaml
# client.yaml
server: example.com:443
proxy:
  listen: 127.0.0.1:1080
  auth: your_password
  mode: trojan          # trojan | websocket | hysteria2 | direct
```

浏览器把 socks5 或 http 代理设为 `127.0.0.1:1080` 即可。

超时、出站策略（拒绝代理到回环和内网地址）都是内置默认值，不需要配置。

### 内网穿透

对外端口在服务端声明，本地地址在客户端声明，两端用服务名和 token 对应：

```yaml
# server.yaml（追加）
rathole:
  services:
    ssh:
      token: your_ssh_token
      bind_addr: 0.0.0.0:2222
    dns:
      type: udp
      token: your_dns_token
      bind_addr: 0.0.0.0:5353
```

```yaml
# client-rathole.yaml（运行在内网机器上）
server: example.com:443
rathole:
  services:
    ssh:
      token: your_ssh_token
      local_addr: 127.0.0.1:22
    dns:
      token: your_dns_token
      local_addr: 127.0.0.1:53
```

此后访问 `example.com:2222` 就等于访问内网机器的 `127.0.0.1:22`。

工作方式：

- 每个服务一条控制通道，用 `sha224(服务名:token)` 认证。服务端每 30 秒发一次心跳，客户端 40 秒收不到就重连，重连间隔按指数退避，最长 60 秒。
- 客户端预先在服务端放好数据通道（TCP 服务 8 条，UDP 服务 1 条）。访客到来时直接取用一条，不用等待新建 TLS 连接；用掉一条就补一条，不够时服务端会再要。
- TCP 服务每个访客一条数据通道；UDP 服务共用一条数据通道，按访客地址区分。
- 所有通道都走代理的 TLS 端口。token 错误时只会看到 nginx 页面。
- 同一服务有新客户端连上时，旧客户端会被替换。

## 手机客户端

服务端兼容 sing-box 和 Shadowrocket：

| 客户端 | 可用的协议 |
|---|---|
| sing-box | trojan、trojan + ws（含 early data）、trojan + multiplex（h2mux）、hysteria2（含 salamander） |
| Shadowrocket | trojan、trojan + ws、trojan + 多路复用（Trojan-Go mux）、hysteria2（含 salamander） |

## 日志

日志同时写到终端和 `logs` 目录（`app.log`，以及只记录告警和错误的 `error.log`），按天和按大小滚动。
级别用 `RUST_LOG` 控制，例如 `RUST_LOG=debug ./shuttle server`。每条连接的日志都带 `conn{id=… peer=…}`，内网穿透的日志带 `rathole{service=…}`。

## 开发

```bash
make check   # cargo check、fmt、clippy -D warnings
cargo test   # 单元测试，tests/e2e.rs（进程内端到端），tests/process.rs（真实二进制）
```

开发时依赖同级目录的 `../borer-core` 和 `../borer-cli`（见下文）。

## 版本与发布

borer-core、borer-cli、shuttle 用同一份 `release.sh`（三份保持一致），依赖顺序是 borer-core → borer-cli → shuttle。
开发时依赖通过 `[patch.crates-io]` 指向同级目录 `../<仓库名>`（可用 `LOCAL_ROOT` 指定别的目录）；
提交到远端和发布到 crates.io 的 `Cargo.toml` 只用版本号。

| 命令 | 作用 |
|---|---|
| `make dev` | 开始开发新版本：当前版本已发布（有 tag 或已在 crates.io）就升 patch 号，`LEVEL=minor`/`major` 升对应位；依赖改成同级仓库当前的版本号，并加上指向本地的 patch |
| `make patch` | 只把依赖切到本地，不改版本 |
| `make unpatch` | 依赖改回已发布的版本号，去掉 patch，不提交 |
| `make publish` | borer-core、borer-cli：依赖改回版本号 → check + test → 提交 `release vX.Y.Z` → 打 tag → `cargo publish` → 等 crates.io 索引出现新版本 |
| `make push` | 依赖改回版本号 → check + test → 提交 → 推送当前分支，以及远端还没有的版本 tag |
| `make release` | shuttle（`publish = false`）：依赖改回版本号 → check + test → 提交 `release vX.Y.Z` → 打 tag 并推送，触发 CI 构建二进制 |
| `make status` | 显示版本是否已发布、各依赖指向本地还是 crates.io |

依赖改回版本号时，脚本会检查对应版本已经在 crates.io 上，没有就停下并提示先去依赖仓库 `make publish`。
执行前还会检查：工作区干净、当前分支有上游且不落后、tag 没被占用；推送和发布前要求确认。
`YES=1` 跳过确认，`DRY_RUN=1` 用 `cargo publish --dry-run` / `git push --dry-run` 演练（本地提交会保留，tag 会删掉）。

一次完整发版：

```bash
cd borer-core && make publish && make push
cd ../borer-cli && make publish && make push
cd ../shuttle && make release
# 之后各仓库 make dev 进入下一个版本
```

### tag 与 CI

- `ci-test-build`：推送到主分支时跑 fmt、clippy、feature 组合检查和三平台测试。CI 只拉取当前仓库，依赖从 crates.io 下载，所以推送前依赖必须是已发布的版本号（`make push`/`make publish` 会处理），依赖仓库也要先发布。
- `release-build`：推送 `v*` tag 时交叉编译 linux musl（x86_64、aarch64）、macOS（x86_64、aarch64）、windows 的二进制，上传到 GitHub Release。borer-cli 的 tag 由 `make publish` 打、`make push` 推送；shuttle 的 tag 由 `make release` 打并推送。
- 工具链固定为 `rust-toolchain(.toml)` 里的 1.86.0，workflow 里同样写死 1.86.0，升级时两处一起改。
- 本地模拟 Linux CI：`colima start` 后用 `rust:1.86` 镜像挂载三个仓库跑 `cargo clippy --all-targets -- -D warnings` 和 `cargo test`。

## License

GNU General Public License v3.0
