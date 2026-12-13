# Build the gateway directly and copy its release binary into the runtime image.
FROM rust:1.97-trixie AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends libkrb5-dev libclang-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/
RUN cargo build --release --locked -p tokenmeter \
    && strip target/release/tokenmeter

FROM debian:trixie-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends libgssapi-krb5-2 ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/tokenmeter /usr/bin/tokenmeter
COPY LICENSE /usr/share/doc/tokenmeter/LICENSE
USER 1000:1000
ENTRYPOINT ["/usr/bin/tokenmeter"]
