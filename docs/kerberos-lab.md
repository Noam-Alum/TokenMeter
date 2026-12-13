# Kerberos authentication lab

This lab exercises real Kerberos tickets against TokenMeter's Rust gateway over
HTTPS. It runs an MIT Kerberos KDC, the official gateway image, and a Linux client.
It is the local development implementation of [the authentication flow](authentication-flow.md).

Kerberos over HTTPS is the gateway's authentication method. The verified
principal is the identity used for policy. This lab exercises authentication
and the current inference fallback. Policy enforcement and vLLM forwarding
are still under development.

## Start and verify

Prerequisites: Docker Engine/Desktop running, Docker Compose v2 or later, and
network access to pull base images and build dependencies. No host Kerberos
installation, domain membership, or production AD credentials are required.

From the repository root:

```sh
./lab/kerberos/run-checks.sh
```

The build compiles the gateway with locked Cargo dependencies in a Rust builder
image and copies the binary into a Debian slim runtime with the Kerberos
libraries. Subsequent builds reuse Docker's cached layers.

The check script provisions the realm, waits for HTTPS, and verifies:

- Missing authentication returns `401` with a Negotiate challenge.
- The listener rejects plaintext HTTP.
- Alice and Bob authenticate through both curl and GSSAPI and receive their own
  full principal in `/whoami` JSON. GSSAPI verifies the server's mutual-auth token.
- Strict TLS channel binding accepts the correct peer certificate binding and
  rejects a missing binding. A mismatch is rejected in compatibility mode too.
- A mechanism-only SPNEGO opening exercises multi-round continuation with a real
  Kerberos ticket. A continuation cannot resume another connection's handshake,
  and malformed input resets an incomplete handshake.
- Malformed tokens and spoofed identity headers are rejected.
- A completed authentication does not implicitly authorize a later request.
- Switching users on one connection does not reuse the previous user's identity.
- Replayed authentication tokens and tickets presented to the wrong service
  keytab are rejected.
- Concurrent Alice/Bob requests from one client IP keep their identities separate.
- Inference routes require authentication and retain the existing `503` fallback
  after authentication, since inference forwarding is not implemented yet.
- The gateway container runs without root privileges. The image excludes lab
  fixtures and authentication credentials.

The lab stays running after the checks. Inspect it with:

```sh
docker compose -f lab/kerberos/compose.yaml --profile test ps
docker compose -f lab/kerberos/compose.yaml logs gateway kdc
```

Stop it while preserving the disposable realm:

```sh
docker compose -f lab/kerberos/compose.yaml --profile test down
```

To delete **this lab's** generated credentials, realm database, and certificates:

```sh
docker compose -f lab/kerberos/compose.yaml --profile test down -v
```

## Manual client flow

Open a shell in a disposable client container:

```sh
docker compose -f lab/kerberos/compose.yaml --profile test run --rm client sh
```

Inside that container:

```sh
# Random lab password, generated on first startup; no password in Git.
kinit alice@TOKENMETER.TEST </run/client/alice.password
klist
curl --http1.1 --negotiate -u : \
  --cacert /run/client/dev-ca.crt \
  https://gateway.tokenmeter.test:8443/whoami
klist
```

Expected body:

```json
{"principal":"alice@TOKENMETER.TEST"}
```

The first `klist` shows a TGT. After curl, the cache also contains the gateway
service ticket. Repeat with Bob's password/principal to change the user.

The host binding is `127.0.0.1:8443`. Normal testing runs inside the lab network
so the KDC and gateway names resolve consistently. A host client additionally
needs hostname/realm configuration and connectivity to the KDC; port 88 is not
published to the host by default.

## Rust implementation and configuration

Build the official image from the repository root.

```sh
docker build -f packaging/docker/Dockerfile -t tokenmeter:local .
```

The image runs TokenMeter as UID `1000`. Provide `config.toml`, the groups
directory, and readable Kerberos and TLS files when deploying. The entry point
uses `/etc/tokenmeter/config.toml` by default. Set `KRB5_CONFIG` and `KRB5_KTNAME`
in the container environment.

For a host install, build the RPM with `./packaging/rpm/build.sh` in the RPM
build environment. `packaging/docker/Dockerfile.rpm` verifies that build on
Rocky Linux and installs the resulting package into a clean image.

Build with `cargo build --locked`. Linux build dependencies
include Kerberos development headers and libclang; runtime requires GSSAPI/Kerberos
libraries. The RPM declares these dependencies. macOS can compile the gateway
using its system GSS framework; the integration lab exercises Linux MIT Kerberos.

Configure the required Kerberos and TLS settings in `config.toml`.

```toml
[server]
listen = "0.0.0.0:8443"

[server.kerberos]
service_principal = "HTTP/gateway.company.local@COMPANY.LOCAL"
certificate = "tls/server.crt"
private_key = "tls/server.key"
```

The config also requires `[vllm]`, `[probe]`, and `[groups]` with a valid groups
directory. TLS paths resolve relative to the configuration file. Before starting
the process, set `KRB5_CONFIG` to the Kerberos configuration and `KRB5_KTNAME` to
`FILE:/path/to/gateway.keytab`. On RPM installations use `/etc/sysconfig/tokenmeter`.

`[server.kerberos]` is required. Missing settings, an unavailable service
credential, or unusable TLS files stop startup before TokenMeter opens a
listener. Older configurations may still contain `[ldap]`, which can be removed.
Use the full verified Kerberos principal, such as `alice@COMPANY.LOCAL`, for the
member's YAML `name`.

The implementation uses the safe `libgssapi` API. It accepts only a completed
Kerberos context, rejects anonymous/other mechanisms, returns any final server
token, and never logs authentication tokens or key material. Kerberos protects
every gateway route. `/whoami` returns the verified principal.

HTTP/1.1 is required: a pending multi-round handshake is scoped to one connection
and must continue on that connection. Clients must not interleave handshakes on
one connection. Each request needs authentication and receives its own verified
principal. An incomplete handshake expires after 30 seconds if the client tries
to continue it, and the server drops it on disconnect. GSSAPI runs on blocking
workers. The gateway terminates HTTPS and verifies any supplied TLS channel
binding with GSSAPI. Set `require_channel_binding = true` to require it from
every client. The lab runs both settings.

## Windows and Active Directory validation

The MIT KDC lab verifies the core protocol. Use the
[Active Directory deployment runbook](active-directory.md) to provision the
service account and test Windows and Linux clients against your domain.

For a Rust application on both client platforms, `cross-krb5` offers a common
SSPI/GSSAPI interface. The client still needs HTTP token-exchange integration.
The local lab intentionally uses independent curl/Python clients to avoid
testing the Rust server solely against a matching Rust client implementation.

## Troubleshooting

| Symptom | Check |
| --- | --- |
| Docker socket unavailable | Start Docker Desktop/Engine and run `docker info`. |
| KDC fails to become healthy | Inspect `logs kdc`; stale/partial realm volumes can be reset using the lab-only `down -v` command above. |
| Gateway exits on startup | Check `logs gateway`, SPN/keytab match, mounted secret permissions, and TLS paths. |
| `Server not found in Kerberos database` | Use the gateway DNS hostname, not an IP or `localhost`; confirm SPN and realm configuration. |
| `No credentials were supplied` | Run `kinit`, inspect `klist`, and ensure the process can access the user's cache. |
| Authentication fails with time/skew errors | Synchronize host/VM clocks. |
| Certificate expired | Development certificates last seven days; reset the disposable lab volumes to regenerate them. |
| curl does not support `--negotiate` | Use the lab client image, which installs a GSSAPI-enabled curl. |
| Wrong-keytab instance returns `401` | Expected: it deliberately holds another service's keys. |

## References

- [MIT Kerberos KDC setup](https://web.mit.edu/kerberos/krb5-latest/doc/admin/install_kdc.html)
- [Rust libgssapi](https://docs.rs/libgssapi/latest/libgssapi/)
- [Rust cross-krb5](https://docs.rs/cross-krb5/latest/cross_krb5/)
- [HTTP Negotiate exchange](https://www.rfc-editor.org/rfc/rfc4559.html)
- [Microsoft Kerberos overview](https://learn.microsoft.com/en-us/windows-server/security/kerberos/kerberos-authentication-overview)
