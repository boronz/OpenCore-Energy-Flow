# syntax=docker/dockerfile:1.7
# OpenCore Energy Flow — Rust, multi-stage, non-root, multi-arch (amd64/aarch64).
FROM debian:bookworm-slim AS builder

RUN apt-get update \
    && apt-get install --no-install-recommends -y \
        curl ca-certificates build-essential cmake clang libclang-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*

# Rust-toolchain met een vaste major-versie, vergelijkbaar met de
# lockfile-aanpak van de Python-versie.
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain 1.101.0 --profile minimal
ENV PATH="/usr/local/cargo/bin:${PATH}"

WORKDIR /build

# Bronnen en Cargo.lock; alleen bij code-wijzigingen wordt hier opnieuw gebouwd.
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p hems-server

# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install --no-install-recommends -y ca-certificates curl tini util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 hems \
    && useradd --system --uid 1000 --gid hems --create-home --home-dir /home/hems hems \
    && mkdir -p /data /app/web \
    && chown -R hems:hems /data /app

WORKDIR /app
COPY --from=builder --chown=hems:hems /build/target/release/opencore-energy-flow /app/opencore-energy-flow
COPY web /app/web
COPY docker/entrypoint.sh /usr/local/bin/oef-entrypoint
RUN chmod 0755 /usr/local/bin/oef-entrypoint

ENV HEMS_DATA_DIR=/data \
    HEMS_WEB_DIR=/app/web \
    HEMS_HOST=0.0.0.0 \
    HEMS_PORT=8099 \
    RUST_LOG=info

EXPOSE 8099
VOLUME ["/data"]

HEALTHCHECK --interval=30s --timeout=5s --start-period=25s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${HEMS_PORT}/api/health" >/dev/null || exit 1

# Bewust als root: de HA-supervisor hangt een root-eigenaar volume op /data.
# De entrypoint maakt /data geschikt voor uid 1000 en drop daarna privileges.
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/oef-entrypoint"]
CMD ["/app/opencore-energy-flow"]