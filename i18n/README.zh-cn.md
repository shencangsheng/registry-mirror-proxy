# registry-mirror-proxy

[![Docker Pulls](https://img.shields.io/docker/pulls/shencangsheng/registry-mirror-proxy.svg)](https://hub.docker.com/r/shencangsheng/registry-mirror-proxy)

[English](../README.md) | 简体中文

基于 Rust 编写的高性能 OCI Registry V2 智能流式缓存与路由网关（**纯静态编译二进制，彻底去除 `/var/run/docker.sock` 依赖**）。

## 核心特性 (v2.0)

1. **可变 Tag 动态版本同步（彻底解决 `latest`、`jdk:1.8` 同名覆盖不更新）**：
   - 支持短窗口防抖校验（默认 `DOCKER_TAG_TTL=60` 秒，设为 `0` 则每次拉取实时校验）+ 按 `(repo, tag)` 粒度的 **Singleflight 并发合并**。
   - 防抖窗口内直接改写为本地不可变 `sha256` Digest 查询（`<1ms` 命中本地磁盘，零上游请求）；超出窗口自动向 Docker Hub 发起轻量 `HEAD` 校验 Digest，发现上游重推同名 Tag 时立即流式同步最新层。
2. **断网与限流高可用兜底**：
   - 当 Docker Hub 或代理不可达、触发 `429` 限流或 `5xx` 时，自动回退至本地最近一次已知的缓存 Digest（`OFFLINE-FALLBACK`）或私有 Hosted 仓库，保障离线环境稳定拉取。
3. **零 `docker.sock` 挂载 & 原生多架构支持**：
   - 纯异步 HTTP/1.1 流式透传（`hyper` + `tokio`），完整保留 OCI Image Index / Manifest List（同时支持 `linux/amd64`、`linux/arm64` 等多架构客户端拉取），绝不污染宿主机 `docker images`。
4. **统一端口 Group 聚合路由（公有缓存 + 私有 Hosted 仓库）**：
   - 单一入口（`:5000`）同时支持上游镜像加速拉取、单段官方镜像名补全（`ip:5000/busybox:latest` -> `library/busybox:latest`）以及团队私有镜像 `docker push` / `docker pull`。
5. **内置零宿主机污染预热子命令**：
   - `registry-mirror-proxy warm [--all-arch] <镜像列表>` 直接通过 V2 HTTP 流式预热缓存层，常驻内存恒定 O(1)。

## 架构原理

```mermaid
flowchart LR
    Client["Docker / K8s 客户端"] -->|":5000 pull / push"| GW["registry-mirror-proxy (Rust v2.0)"]
    GW -->|"可变 Tag 防抖 + Singleflight"| Cache["registry:2 (Pull-Through 缓存层)"]
    GW -->|"私有镜像 Push / Hosted 兜底"| Hosted["registry:2 (私有 Hosted :15000)"]
    Cache -->|"轻量 HEAD 校验 Digest / 增量拉取 (支持容器级 HTTP_PROXY)"| Hub["Docker Hub"]
```

## 环境变量配置

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `GATEWAY_LISTEN_HOST` | `0.0.0.0` | 监听地址 |
| `GATEWAY_LISTEN_PORT` | `3000` | 监听端口 |
| `CACHE_BACKEND_URL` | `http://docker-registry-cache:5001` | Pull-Through Cache `registry:2` 地址 |
| `HOSTED_BACKEND_URL` | `http://docker-registry:5000` | 私有可写 Hosted `registry:2` 地址 |
| `DOCKER_TAG_TTL` | `60` | 可变 Tag Digest 防抖秒数（`0` = 每次 pull 实时校验上游） |
| `DOCKER_PRIVATE_PREFIXES` | *(空)* | 优先路由至私有 Hosted 仓库的前缀（逗号分隔，如 `mycorp,internal`） |
| `GATEWAY_STATE_FILE` | `/var/lib/registry/.easy-gateway-state.json` | 已知 Tag Digest 与私有仓库索引持久化路径 |
| `GATEWAY_ACCESS_LOG` | `true` | 是否开启请求访问日志与 Blob 流式传输日志（`true`/`false`） |
| `GATEWAY_MANIFEST_TIMEOUT_SECS` | `180` | 上游 Manifest 校验与拉取超时秒数（`0` = 不限制） |
| `GATEWAY_BLOB_HEADER_TIMEOUT_SECS` | `300` | Blob 响应头等待超时秒数（`0` = 不限制） |
| `GATEWAY_BLOB_IDLE_TIMEOUT_SECS` | `600` | Blob 流式传输单块空闲超时秒数（`0` = 不限制） |

## CLI 与管理接口

```bash
# 启动网关服务（默认）
registry-mirror-proxy

# 流式预热镜像（当前架构或全架构）
registry-mirror-proxy warm nginx:latest eclipse-temurin:8-jdk
registry-mirror-proxy warm --all-arch busybox:latest

# 查看网关实时状态摘要
registry-mirror-proxy status

# HTTP 管理接口
curl http://127.0.0.1:3000/v2/_easy_mirror/status
curl -X POST http://127.0.0.1:3000/v2/_easy_mirror/refresh -d '{"image":"openjdk:8-jdk"}'
curl -X POST http://127.0.0.1:3000/v2/_easy_mirror/ttl -d '{"ttl":60}'
```

## 致谢

配套 [shencangsheng/easy-registry-mirror](https://github.com/shencangsheng/easy-registry-mirror) 私有镜像源套件设计，亦可独立部署使用。

## License

MIT © Cangsheng Shen
