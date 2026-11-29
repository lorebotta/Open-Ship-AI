FROM node:22-bookworm-slim AS dashboard
WORKDIR /build
COPY dashboard/package.json dashboard/package-lock.json ./
RUN npm ci --ignore-scripts
COPY dashboard/ ./
RUN npm run build

FROM rust:1.90-bookworm AS backend
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
RUN cargo build --release --locked -p open-ship

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* && mkdir -p /data /config && chown 10001:10001 /data
COPY --from=backend /build/target/release/open-ship /usr/local/bin/open-ship
COPY --from=dashboard /build/dist/ /opt/open-ship/dashboard/
USER 10001:10001
WORKDIR /config
EXPOSE 7934
ENTRYPOINT ["/usr/local/bin/open-ship"]
CMD ["serve", "--config", "/config/open-ship.toml"]
