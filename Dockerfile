# syntax=docker/dockerfile:1.7
# OpenCore Energy Flow — Rust, multi-stage.
# Release-tags bouwen linux/amd64 en linux/arm64 (arm64 via QEMU); de beta- en
# dev-builds bouwen alleen amd64. De image zelf is platformonafhankelijk.
#
# Bouwstructuur met dependency-cache:
#   Laag 1 compileert ALLEEN de dependencies (incl. HiGHS C++) tegen placeholder-
#   bronbestanden. Die laag blijft in de cache zolang Cargo.toml/Cargo.lock
#   ongewijzigd zijn — dat is het dure deel (~50 min, o.a. QEMU-arm64).
#   Verhoog voor een beta- of dev-versie daarom alleen ha-app/config.yaml
#   (APP_VERSION): de runtime toont die via HEMS_BUILD_VERSION als app-versie.
#   Cargo.toml/Cargo.lock pas bij een echte release bumpen.
#   Laag 2 compileert alleen de workspace-crates zelf (~5-15 min).
#   Nieuwe crate toegevoegd? Werk dan ARG CRATES bij; de sanity-check faalt
#   anders expliciet.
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

# --- Laag 1: dependencies ---------------------------------------------------
# Elke crate heeft een eigen Cargo.toml; die moeten vóór de dependency-build
# bestaan, anders kan cargo het workspace-lid niet inladen. Nieuwe crate?
# Hierboven een COPY-regel + ARG CRATES uitbreiden (sanity-check faalt
# anders expliciet).
ARG CRATES="hems-core hems-optimizer hems-ledger hems-safety hems-adapters hems-server"
COPY Cargo.toml Cargo.lock ./
COPY crates/hems-core/Cargo.toml crates/hems-core/
COPY crates/hems-optimizer/Cargo.toml crates/hems-optimizer/
COPY crates/hems-ledger/Cargo.toml crates/hems-ledger/
COPY crates/hems-safety/Cargo.toml crates/hems-safety/
COPY crates/hems-adapters/Cargo.toml crates/hems-adapters/
COPY crates/hems-server/Cargo.toml crates/hems-server/
RUN set -eux; \
    for crate in $CRATES; do \
        mkdir -p "crates/$crate/src"; \
        printf '// dependency-cache placeholder\n' > "crates/$crate/src/lib.rs"; \
    done; \
    printf 'fn main() {}\n' > crates/hems-server/src/main.rs; \
    cargo build --release --locked --workspace; \
    actual="$(ls crates | sort | tr '\n' ' ')"; \
    expected="$(echo $CRATES | tr ' ' '\n' | sort | tr '\n' ' ')"; \
    test "$actual" = "$expected"; \
    rm -rf crates/*/src

# --- Laag 2: echte broncode ---------------------------------------------------
# Alleen de workspace-crates worden opnieuw gecompileerd; dependencies en
# build-scripts (HiGHS) komen uit de cache-laag hierboven.
COPY crates ./crates
# COPY behoudt de mtime's uit de build-context (checkout = vóór de build),
# dus ouder dan de placeholder-artifacts uit laag 1. Cargo vindt dan alles
# "vers", bouwt de workspace-crates niet opnieuw en de image bevat het
# placeholder-binaire (fn main(){}) — de 0.1.4-image zat zo vol met een leeg
# programma dat stil met exit 0 afliep. Touch maakt de echte bronnen nieuwere:
# cargo bouwt de workspace-crates werkelijk opnieuw; de dependency-laag blijft
# uit de cache komen.
RUN find crates -type f -exec touch {} + \
    && cargo build --release --locked -p hems-server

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
# Bewaking tegen een placeholder-binary (zie laag 2): een echt geboude binair
# is nu ~22 MB; < 5 MB betekent met zekerheid dat cargo niets heeft gebouwd.
# Een placeholder faalt stil in de app; hier faalt de build luid.
RUN size=$(stat -c%s /app/opencore-energy-flow); \
    if [ "$size" -lt 5000000 ]; then \
        echo "FEIL: /app/opencore-energy-flow is $size bytes — lijkt een placeholder uit de dependency-laag"; \
        exit 1; \
    fi; \
    echo "binary-grootte OK: $size bytes"
COPY web /app/web
COPY docker/entrypoint.sh /usr/local/bin/oef-entrypoint
RUN chmod 0755 /usr/local/bin/oef-entrypoint

# Buildmarker: de workflow geeft de App-versie mee als build-arg, zodat de
# entrypoint-log altijd de echte build toont.
ARG APP_VERSION=dev
LABEL io.hass.version="${APP_VERSION}" \
      io.hass.type="app"
ENV HEMS_DATA_DIR=/data \
    HEMS_WEB_DIR=/app/web \
    HEMS_HOST=0.0.0.0 \
    HEMS_PORT=8099 \
    HEMS_OPTIONS_FILE=/data/options.json \
    RUST_LOG=info \
    HEMS_BUILD_VERSION="${APP_VERSION}"

EXPOSE 8099
VOLUME ["/data"]

HEALTHCHECK --interval=30s --timeout=5s --start-period=25s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${HEMS_PORT}/api/health" >/dev/null || exit 1

# De app draait als root (HA-default voor add-ons): de supervisor mount /data
# root-eigenaar en per-installatie ownership-variatie mag geen startup-fout
# geven. Het entrypoint logt een schrijftest + buildmarker in de add-on-log.
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/oef-entrypoint"]
CMD ["/app/opencore-energy-flow"]
