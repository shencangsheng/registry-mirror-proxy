# registry-mirror-proxy

[![Docker Pulls](https://img.shields.io/docker/pulls/shencangsheng/registry-mirror-proxy.svg)](https://hub.docker.com/r/shencangsheng/registry-mirror-proxy)

English | [简体中文](./i18n/README.zh-cn.md)

High-performance OCI Registry V2 Smart Pull-Through & Group Gateway written in Rust (**static binary, zero `/var/run/docker.sock` required**).

## Key Features (v2.0)

1. **Mutable Tag Auto-Sync (`latest`, `jdk:1.8`, etc.)**:
   - Solves stale cached tags when upstream image authors overwrite an existing tag on Docker Hub.
   - Short-window digest debounce (`DOCKER_TAG_TTL=60` by default, `0` = revalidate every pull) + per-`(repo, tag)` **Singleflight** coalescing: repeated cluster pulls within the window hit local cache by immutable `sha256` digest in `<1ms` with zero upstream rate-limit cost; expired tags trigger lightweight upstream digest validation and stream updated layers immediately.
2. **Offline & Rate-Limit Resilience**:
   - Automatically falls back to the last known cached digest (`OFFLINE-FALLBACK`) or private hosted registry if Docker Hub returns `429 Too Many Requests`, `5xx`, or is unreachable.
3. **Zero `docker.sock` & Native Multi-Arch**:
   - Pure async HTTP/1.1 streaming gateway (`hyper` + `tokio`). Preserves full OCI Image Index / Docker Manifest Lists (`linux/amd64`, `linux/arm64`, etc.) without polluting host `docker images`.
4. **Unified Group Endpoint (Pull-Through Cache + Private Hosted Registry)**:
   - Supports `docker push` of private images and `docker pull` of both private & upstream images through a single port (`:5000`), automatically normalizing single-segment official images (`ip:5000/busybox:latest` -> `library/busybox:latest`).
5. **Built-in Zero-Host-Pollution Pre-Warmer CLI**:
   - `registry-mirror-proxy warm [--all-arch] <image1> [image2 ...]` streams manifests & blobs into the cache in constant O(1) memory.

## Architecture

```mermaid
flowchart LR
    Client["Docker / K8s Client"] -->|":5000 pull / push"| GW["registry-mirror-proxy (Rust v2.0)"]
    GW -->|"Mutable Tag Debounce + Singleflight"| Cache["registry:2 (Pull-Through Cache)"]
    GW -->|"Private Push / Hosted Fallback"| Hosted["registry:2 (Private Hosted :15000)"]
    Cache -->|"HEAD Digest Check / Stream Miss (Optional HTTP_PROXY)"| Hub["Docker Hub"]
```

## Configuration (Environment Variables)

| Variable | Default | Description |
| :--- | :--- | :--- |
| `GATEWAY_LISTEN_HOST` | `0.0.0.0` | Bind IP address |
| `GATEWAY_LISTEN_PORT` | `3000` | Listen port |
| `CACHE_BACKEND_URL` | `http://docker-registry-cache:5001` | Upstream pull-through cache `registry:2` URL |
| `HOSTED_BACKEND_URL` | `http://docker-registry:5000` | Writable private hosted `registry:2` URL |
| `DOCKER_TAG_TTL` | `60` | Mutable tag debounce window in seconds (`0` = revalidate on every pull) |
| `DOCKER_PRIVATE_PREFIXES` | *(empty)* | Comma-separated private repo prefixes (e.g. `mycorp,internal`) |
| `GATEWAY_STATE_FILE` | `/var/lib/registry/.easy-gateway-state.json` | Persistent known digests & private repo index |
| `GATEWAY_ACCESS_LOG` | `true` | Enable per-request access & blob stream lifecycle logging (`true`/`false`) |
| `GATEWAY_MANIFEST_TIMEOUT_SECS` | `180` | Upstream manifest request timeout in seconds (`0` = unlimited) |
| `GATEWAY_BLOB_HEADER_TIMEOUT_SECS` | `300` | Blob response header wait timeout in seconds (`0` = unlimited) |
| `GATEWAY_BLOB_IDLE_TIMEOUT_SECS` | `600` | Blob stream per-chunk idle timeout in seconds (`0` = unlimited) |

## CLI & Admin API

```bash
# Start gateway server (default)
registry-mirror-proxy

# Pre-warm images (current arch or all architectures)
registry-mirror-proxy warm nginx:latest eclipse-temurin:8-jdk
registry-mirror-proxy warm --all-arch busybox:latest

# Show live gateway status
registry-mirror-proxy status

# Admin HTTP endpoints
curl http://127.0.0.1:3000/v2/_easy_mirror/status
curl -X POST http://127.0.0.1:3000/v2/_easy_mirror/refresh -d '{"image":"openjdk:8-jdk"}'
curl -X POST http://127.0.0.1:3000/v2/_easy_mirror/ttl -d '{"ttl":60}'
```

## Credits

Designed for [shencangsheng/easy-registry-mirror](https://github.com/shencangsheng/easy-registry-mirror).

## License

MIT © Cangsheng Shen
