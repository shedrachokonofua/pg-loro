ARG PG_MAJOR=19
ARG PG_DEV_BASE=ghcr.io/cloudnative-pg/postgresql:19.0-standard-trixie@sha256:9955fe9f9b675c4c4ac3891b96ea58a69dc7e029211c9d6a6cd1b2b68deb57c9

ARG RUNTIME_BASE=${PG_DEV_BASE}
FROM rust:1.100-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578 AS rust

FROM ${PG_DEV_BASE} AS builder
ARG PG_MAJOR=19
USER root
ENV PATH=/usr/lib/postgresql/${PG_MAJOR}/bin:/usr/local/cargo/bin:$PATH \
    RUSTUP_HOME=/usr/local/rustup \
    PGRX_PG_CONFIG_PATH=/usr/lib/postgresql/${PG_MAJOR}/bin/pg_config

RUN apt-get update && apt-get install -y --no-install-recommends \
    "postgresql-server-dev-${PG_MAJOR}=$(dpkg-query -W -f='${Version}' postgresql-${PG_MAJOR})" \
    build-essential pkg-config libclang-dev clang && \
    rm -rf /var/lib/apt/lists/*

COPY --from=rust /usr/local/cargo /usr/local/cargo
COPY --from=rust /usr/local/rustup /usr/local/rustup

WORKDIR /src
COPY Cargo.toml Cargo.lock pg_loro.control ./
ENV CARGO_BUILD_JOBS=4 CARGO_PROFILE_RELEASE_OPT_LEVEL=1 CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target \
    mkdir src && echo 'pgrx::pg_module_magic!();' >src/lib.rs && cargo build --release --locked
COPY src/ src/
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target \
    touch src/lib.rs && cargo build --release --locked && cp target/release/libpg_loro.so /tmp/pg_loro.so
FROM ${RUNTIME_BASE}
USER root
COPY --from=builder /tmp/pg_loro.so /usr/lib/postgresql/19/lib/
COPY pg_loro.control sql/*.sql /usr/share/postgresql/19/extension/
USER 26
