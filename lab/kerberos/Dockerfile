# syntax=docker/dockerfile:1
FROM rust:1.101.0-bookworm AS build
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends build-essential ca-certificates clang curl krb5-user libclang-dev libkrb5-dev pkg-config procps python3-gssapi
WORKDIR /src
ENV CARGO_TARGET_DIR=/build
# Prefer the dependency installer's pinned crates. On a fresh clone Cargo
# downloads the same versions during the build, before network isolation.
RUN --mount=type=bind,target=/src \
    --mount=type=cache,target=/build \
    --mount=type=cache,target=/usr/local/cargo/registry \
    set -eu; \
    if [ -d target/tokenmeter-vendor ]; then \
        printf '%s\n' '[source.crates-io]' 'replace-with = "local-vendor"' \
            '[source.local-vendor]' 'directory = "/src/target/tokenmeter-vendor"' \
            > "$CARGO_HOME/config.toml"; \
        export CARGO_NET_OFFLINE=true; \
    fi; \
    cargo build --locked -p tokenmeter --bin tokenmeter; \
    install -m 0755 /build/debug/tokenmeter /usr/local/bin/tokenmeter; \
    cargo test --locked -p tokenmeter --lib --no-run --message-format=json-render-diagnostics > /tmp/artifacts.jsonl; \
    python3 -c 'import json, shutil; exe, = [m["executable"] for m in map(json.loads, open("/tmp/artifacts.jsonl")) if m.get("executable") and m["profile"]["test"] and m["target"]["name"] == "tokenmeter"]; shutil.copy(exe, "/usr/local/bin/mixed-test")'

FROM debian:bookworm-slim AS base
ENV KRB5_CONFIG=/lab/krb5.conf
WORKDIR /lab
COPY lab/kerberos/krb5.conf ./

FROM base AS kdc
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends krb5-kdc krb5-admin-server krb5-user openssl
ENV KRB5_KDC_PROFILE=/lab/kdc.conf
COPY lab/kerberos/kdc.conf lab/kerberos/provision.sh ./
CMD ["sh", "/lab/provision.sh"]

FROM base AS gateway
RUN apt-get update && apt-get install -y --no-install-recommends libgssapi-krb5-2 curl
COPY --from=build /usr/local/bin/tokenmeter /usr/local/bin/
COPY lab/kerberos/config.toml ./
COPY lab/kerberos/groups/ groups/
CMD ["tokenmeter", "--config", "/lab/config.toml"]

FROM base AS client
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends krb5-user python3-gssapi
COPY crates/tokenmeter/tests/mixed_auth.py lab/kerberos/client.py tests/
CMD ["python3", "-B", "tests/client.py"]

FROM client AS mixed
COPY --from=build /usr/local/bin/mixed-test /usr/local/bin/
# Use the lab's freshly generated certificate for the loopback listener too.
RUN mkdir -p tests/fixtures/kerberos && \
    ln -s /run/gateway/server.crt tests/fixtures/kerberos/server.crt && \
    ln -s /run/gateway/server.key tests/fixtures/kerberos/test-private-key.pem
CMD ["sh", "-ec", "kinit -k -t /run/clients/alice.keytab alice@EXAMPLE.TEST && exec mixed-test --ignored --exact gateway::tests::mixed_providers_over_https --nocapture"]
