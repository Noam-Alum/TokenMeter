# Authentication flow

The [authentication middleware](authentication-providers.md) verifies every
HTTPS request. This guide covers the Kerberos provider. Windows and Linux
clients use the same exchange after obtaining their initial Kerberos credentials.

## Components

| Component | Responsibility |
| --- | --- |
| Windows or Linux application | Uses the current user's Kerberos credentials to authenticate to the gateway. |
| Active Directory domain controller | Acts as the Kerberos Key Distribution Center (KDC) and issues tickets. |
| Linux gateway | Validates authentication tokens and provides the verified principal to protected routes. |

Example names used below:

- Kerberos realm: `COMPANY.LOCAL`
- User principal: `alice@COMPANY.LOCAL`
- Gateway URL: `https://gateway.company.local`
- Gateway service principal name (SPN): `HTTP/gateway.company.local`

## Ticket types

- **Ticket-granting ticket (TGT):** Allows the client to request service tickets
  from Active Directory. It stays in the client's credential cache and is never
  sent to the gateway.
- **Service ticket:** Issued for the gateway's service principal. The client uses
  it to construct a Kerberos authentication token for the gateway.

The user's password is not sent to the gateway.

## 1. Obtain the user's initial credentials

### Windows client

1. Alice signs into Windows with her domain account.
2. When domain authentication is available, Windows normally obtains a TGT and
   manages it in Alice's logon session.
3. The application uses Windows authentication APIs (SSPI), directly or through
   its HTTP library, to authenticate using Alice's existing credentials.

The application runs under Alice's account and does not need to collect her
password.

### Linux client with domain-integrated login

1. Alice signs into Linux with her domain account.
2. A correctly configured Kerberos login integration, such as SSSD/PAM, obtains
   a TGT and stores it in her credential cache.
3. The application uses GSSAPI, directly or through its HTTP library, to access
   those credentials.

Domain membership alone does not guarantee that a user has a TGT. The login
method must obtain credentials, and the application's process must be able to
access that user's credential cache.

### Linux client without integrated login

1. The machine is configured to locate the Active Directory Kerberos realm/KDC.
2. Alice obtains a TGT explicitly, for example:

   ```sh
   kinit alice@COMPANY.LOCAL
   ```

3. The Kerberos tool authenticates Alice to Active Directory and stores her TGT
   in her credential cache.
4. The application uses that cache through GSSAPI.

The Linux client does not have to join the domain solely to use this approach.
If valid credentials are unavailable, the application requires the user to
authenticate before retrying.

## 2. Authenticate to the gateway

The following exchange applies to both Windows and Linux clients:

```mermaid
sequenceDiagram
    actor User as Alice
    participant App as Windows or Linux application
    participant AD as Active Directory KDC
    participant Gateway as Linux gateway

    Note over User,AD: User authentication has populated the client's TGT cache
    App->>Gateway: HTTPS request
    Gateway-->>App: 401 Unauthorized + WWW-Authenticate: Negotiate
    App->>AD: Use TGT to request ticket for HTTP/gateway.company.local
    AD-->>App: Gateway service ticket
    App->>Gateway: HTTPS request + Authorization: Negotiate <token>
    Note over Gateway: Validate token using service keytab
    Note over App,Gateway: Complete any additional authentication token exchange
    Note over Gateway: Attach authenticated principal to request
    Gateway-->>App: Protected route response
```

1. The application calls the gateway over HTTPS.
2. The gateway challenges an unauthenticated request using HTTP Negotiate.
3. The client's authentication library requests a service ticket from Active
   Directory, unless an appropriate ticket is already cached.
4. The library constructs a Kerberos authentication token and sends it in the
   `Authorization: Negotiate ...` header.
5. The gateway's authentication library validates the token using its service
   keytab. It verifies any channel binding against the gateway's HTTPS leaf
   certificate. A deployment can require every client to send this binding.
   The libraries complete any additional authentication exchange, including
   mutual authentication where configured.
6. After verification, the middleware removes client credentials and passes
   an `AuthenticatedRequest` to the gateway. Its `identity.subject` is the full
   principal, such as `alice@COMPANY.LOCAL`.
7. The gateway looks up this subject in the active policy.
   Use the full principal as the member's YAML `name`. At the `debug` log level,
   each authenticated request is logged with its principal. The inference route
   returns `503` while forwarding is under development.

Authentication libraries manage ticket reuse and token exchanges. The application
must not implement ticket validation itself or treat a decoded token or a
client-supplied username as proof of identity.

## Gateway prerequisites

- Configure the certificate and private key in `[server.tls]`. Set the service
  principal in a `[[auth.providers]]` entry with `type = "kerberos"`.
  TokenMeter exits before binding if Kerberos credentials or TLS
  configuration cannot be loaded. See the [AD deployment runbook](active-directory.md)
  for service provisioning, installation, and Windows/Linux checks.
- Register the gateway's SPN on the AD account representing the service. Ensure
  the SPN is unique and matches the hostname clients use.
- Provision a matching service keytab on the Linux gateway and restrict access
  to the service account. Update it when the underlying service keys change.
- Configure the gateway's Kerberos libraries and keep system clocks synchronized.
- Use an HTTP authentication implementation supporting Negotiate with Kerberos.
- Require HTTPS and verify that Kerberos is the negotiated mechanism; the
  `Negotiate` scheme name alone does not guarantee Kerberos.
- A TCP load balancer can pass TLS through to the gateway so each Negotiate
  exchange stays on one connection. TokenMeter gets the identity from the
  validated Kerberos context.

A correctly provisioned service principal and keytab can allow the Linux gateway
to accept Kerberos authentication without joining the host to the domain.
Domain joining is another deployment option.

## Connectivity, expiration, and identity boundaries

- Clients need access to the KDC when obtaining or renewing tickets. Cached
  tickets can be used while valid; unavailable or expired credentials require
  renewal or another user authentication.
- The gateway can normally validate incoming Kerberos authentication locally.
  Directory/group lookups or additional validation, such as PAC validation,
  can require domain controller connectivity.
- Credentials identify the account they belong to. An application running as a
  background service with service-account credentials authenticates as that
  service account, not automatically as the person using the machine.
- Keep the gateway keytab on the gateway. Do not distribute it to client
  applications or issue shared service credentials to identify individual users.
- Identifying the user does not require Kerberos delegation. Delegation is a
  separate concern if the gateway must access another service as that user.

## References

- [Microsoft: Kerberos authentication overview](https://learn.microsoft.com/en-us/windows-server/security/kerberos/kerberos-authentication-overview)
- [RFC 4559: HTTP Negotiate authentication](https://www.rfc-editor.org/rfc/rfc4559.html)
- [MIT Kerberos: Developing with GSSAPI](https://web.mit.edu/kerberos/krb5-current/doc/krb_appldev/gssapi.html)
- [MIT Kerberos: kinit](https://web.mit.edu/kerberos/krb5-current/doc/user/user_commands/kinit.html)
- [MIT Kerberos: Application servers and keytabs](https://web.mit.edu/Kerberos/krb5-latest/doc/admin/appl_servers.html)
- [Microsoft: Windows authentication, including Linux configuration](https://learn.microsoft.com/en-us/aspnet/core/security/authentication/windowsauth)
- [Red Hat: Configuring authentication and authorization in RHEL](https://docs.redhat.com/en/documentation/red_hat_enterprise_linux/10/html-single/configuring_authentication_and_authorization_in_rhel/configuring_authentication_and_authorization_in_rhel)
