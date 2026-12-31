# Authentication providers

TokenMeter authenticates each HTTPS request in an in-process middleware
component. One listener can serve several credential schemes. The gateway
uses the same verified subject and request for every provider.

```mermaid
flowchart TD
    C["AI client"] -->|"HTTPS"| S
    subgraph Auth["Authentication middleware"]
        S{"One supported scheme?"}
        S -->|"Negotiate"| K["Kerberos"]
        S -->|"Bearer in tests"| T["Test bearer"]
        S -->|"Missing, unknown or ambiguous"| E["Challenge or error"]
        K --> V{"Verified?"}
        T --> V
        V -->|"Incomplete or rejected"| E
        V -->|"Yes"| R["Remove credentials and build AuthenticatedRequest"]
    end
    E --> C
    R --> G["Gateway"]
    G --> P["Look up member and group"]
```

## Configure the listener

**Upgrading from `[server.kerberos]` requires a config change.** Move
`certificate` and `private_key` into `[server.tls]`. Move `service_principal`
and `require_channel_binding` into a `[[auth.providers]]` entry with
`type = "kerberos"`. Remove the old table. Keep the other sections of
`config.toml` unchanged.

```toml
[server]
listen = "0.0.0.0:8000"

[server.tls]
certificate = "/etc/tokenmeter/tls/server.crt"
private_key = "/etc/tokenmeter/tls/server.key"

[[auth.providers]]
type = "kerberos"
service_principal = "HTTP/gateway.example.com@EXAMPLE.COM"
require_channel_binding = true
```

Relative TLS paths resolve against the configuration file. Kerberos uses the
system keytab selected by `KRB5_KTNAME`. Enable strict channel binding only
after checking client support. It defaults to `false`. See the
[AD runbook](active-directory.md) and [Kerberos exchange](authentication-flow.md).

Add one array entry per enabled provider. For example, the integration test
uses both of these entries on the same listener.

```toml
[[auth.providers]]
type = "kerberos"
service_principal = "HTTP/gateway.tokenmeter.test@EXAMPLE.TEST"
require_channel_binding = true

[[auth.providers]]
type = "test_bearer"
```

Kerberos is the only production provider today. The library test harness
compiles a Bearer provider with fixed mappings for Alice and Bob. The service
binary rejects `test_bearer`, including when the test schema is enabled.

TokenMeter validates the whole list and initializes all providers before
binding the listener. Missing or empty lists, unknown types or fields, invalid
settings, unavailable credentials and duplicate schemes prevent startup.
Scheme comparisons ignore ASCII case. Restart after changing providers, keys
or TLS files. Automatic group reloads and `SIGHUP` refresh only the YAML policy.

## Request and response contract

| Input or outcome | Middleware behavior |
| --- | --- |
| No recognized credential | Return `401` with one `WWW-Authenticate` challenge per provider in configuration order. |
| Duplicate, combined or conflicting credentials | Return `401` before calling any provider. |
| One matching scheme | Call only that provider with its credential. |
| Further negotiation needed | Return `401` with the provider's challenge. Retain the exchange only for that scheme and connection. |
| Rejected credential | Discard pending state and challenge only that scheme with `401`. Never retry another provider. |
| Internal failure | Return an empty `500` without provider details. |
| Verified | Call the gateway once. Add any final mutual authentication token to the outgoing response and set `Cache-Control: no-store`. |

A new connection gets its own state even if other clients share its IP.
An interrupted exchange is discarded. Success never authenticates the next
request on that connection. Kerberos exchanges use HTTP/1.1 and expire after
30 seconds. GSSAPI verifies Kerberos and handles replay detection.

The gateway accepts an `AuthenticatedRequest` with two fields.

| Field | Meaning |
| --- | --- |
| `identity.subject` | The exact verified YAML member name. Kerberos preserves case and realm. |
| `request` | The original method, path, query, application headers and unread body stream. |

The middleware removes authorization fields, cookies and client assertions
such as `X-Forwarded-User`, `X-Remote-User` and `X-TokenMeter-Subject`. The same
filter applies to trailing headers as they arrive, leaving data chunks intact.
It rejects alternate credentials such as `Proxy-Authorization` or `X-API-Key`
alongside `Authorization`. Send credentials only in `Authorization`.
The gateway looks up the subject against the current policy. It never derives
identity from a header. A successful request still returns the existing
`503` response while inference forwarding is under development.

## Register a provider

1. Add a typed variant to `ProviderSettings` in
   [the configuration crate](../crates/tokenmeter-config/src/auth.rs).
   Reject unknown settings and declare a unique HTTP scheme in `scheme()`.
2. Add a module under [auth](../crates/tokenmeter/src/auth/). Initialize
   shared resources in the provider's constructor and implement
   `AuthProvider::begin` to create a fresh `Exchange`.
3. Implement `Exchange::step`. Verify the credential and its mapping to a
   canonical subject before constructing an `Identity`. Return `Step::Continue`
   for an incomplete exchange or `Step::Verified` with any final challenge.
   Mark response tokens sensitive. Use `AuthError::Rejected` for bad credentials
   and `AuthError::Internal` for operational failures. Never log credentials.
4. Register the constructor in `Providers::load` in
   [the middleware](../crates/tokenmeter/src/auth.rs). Add tests for configuration,
   rejection, scheme selection and subject mapping. Routes, policy and allocation
   code stay unchanged.

## Verify

Run `cargo test --workspace --all-targets --locked` on the Linux build host.
The default tests use fixtures and deterministic exchanges without a KDC.

For a real Kerberos exchange, use an isolated `EXAMPLE.TEST` realm with the
service principal in the second example, a matching service keytab, and a
ticket cache for `alice@EXAMPLE.TEST`. Install Python 3 and `python3-gssapi`.
Set `KRB5_CONFIG`, `KRB5_KTNAME` and `KRB5CCNAME` to those test resources.
Keep replay detection enabled. Then run the opt-in test.

```sh
cargo test -p tokenmeter --lib --locked mixed_providers_over_https -- --ignored
```

It starts a loopback HTTPS listener with the repository's test certificate.
It checks strict channel binding, mutual authentication, replay rejection,
multi-round negotiation, isolation of two connections from the same IP and
switching from Kerberos to Bearer on one connection. The gateway must resolve
Alice to the same group through either provider.
