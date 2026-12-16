FROM rust:1.89-alpine3.22 AS builder

RUN apk add --no-cache musl-dev

WORKDIR /usr/src/app

# Cache dependency compilation layer
COPY Cargo.toml ./
RUN mkdir -p src \
    && echo "fn main() {}" > src/main.rs \
    && cargo build --release \
    && rm -rf src target/release/registry-mirror-proxy target/release/deps/registry_mirror_proxy* target/release/.fingerprint/registry-mirror-proxy*

# Build static release binary
COPY src ./src
RUN touch src/main.rs && cargo build --release

FROM alpine:3.22

RUN apk add --no-cache ca-certificates \
    && mkdir -p /usr/src/app /var/lib/registry

WORKDIR /usr/src/app

COPY --from=builder /usr/src/app/target/release/registry-mirror-proxy /usr/local/bin/registry-mirror-proxy
RUN ln -sf /usr/local/bin/registry-mirror-proxy /usr/src/app/registry-mirror-proxy

EXPOSE 3000

CMD ["registry-mirror-proxy"]
