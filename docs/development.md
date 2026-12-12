# 开发文档

面向开发者：日志约定、测试、版本与发布。使用说明见 [README](../README.md)。

## 日志

日志同时写到终端和 `logs` 目录（`app.log`，以及只记录告警和错误的 `error.log`），按天和按大小滚动。
级别用 `RUST_LOG` 控制，例如 `RUST_LOG=debug ./shuttle server`。没设 `RUST_LOG` 时 rustls 只记录错误，扫描器发来的畸形握手（比如把 IP 当 SNI）不会刷告警。

日志格式为 `时间 级别 span: [标签] 消息 字段=值`，例如：

```text
INFO conn{id=95e967b03466d2f6 peer=1.2.3.4:55785 user=macbook}: [trojan/mux/tcp] connect github.com:443
INFO conn{id=bfc28b8f12583bb1 peer=127.0.0.1:62543}: [proxy/trojan/websocket/mux] connect github.com:443
INFO rathole{service=ssh}:visitor{peer=1.2.3.4:6000}: [rathole/tcp] visitor connected
```

- 标签是 `协议/传输/类型`。服务端有 `trojan`、`trojan/websocket`、`trojan/mux`（sing-box h2mux/smux 和 shuttle 客户端）、`trojan-go/mux`（Shadowrocket）、`hysteria2`，后面再跟 `/tcp` 或 `/udp`。客户端有 `direct` 和 `proxy/…`，其他还有 `local`（本地 socks/http 入口）、`socks`、`http`、`nginx`（伪装）、`list`、`auth`、`stats`、`rathole`。
- 每条连接的日志都带 `conn{id=… peer=…}`。认证后加上 `user`，只有 `auth.type` 是 `userpass`、`http` 或 `command` 时才会出现；单一 `password` 的用户 id 是哈希，不会记录。给每台设备配不同的用户名，就能从日志看出是哪台设备。
- 内网穿透的日志带 `rathole{service=…}`。

## 开发

```bash
make check   # cargo check、fmt、clippy -D warnings
cargo test   # 单元测试，tests/e2e.rs（进程内端到端），tests/process.rs（真实二进制）
```

开发时依赖同级目录的 `../borer-core` 和 `../borer-cli`（见下面的“版本与发布”）。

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
