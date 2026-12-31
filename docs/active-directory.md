# Deploy TokenMeter with Active Directory

TokenMeter runs as a systemd service on a RHEL-compatible host. An AD domain
controller issues a Kerberos service ticket for the gateway. TokenMeter validates
the ticket with its service keytab and uses the verified principal as the user's
identity. Clients use the same HTTPS URL on Windows and Linux. See the
[authentication flow](authentication-flow.md) for the request exchange.

This example uses one AD domain, `CORP.EXAMPLE.COM`, and the URL
`https://gateway.corp.example.com`. Replace these values throughout the setup.
The gateway can accept tickets with a keytab without joining the domain.
The current implementation verifies identities. Inference forwarding is still
under development. AD group memberships and PAC claims are outside the current
policy model.

## Provision the service identity

1. Choose one client-facing FQDN. Point it to the private TCP listener for
   TokenMeter. Use that hostname in the URL, the DNS subject alternative name
   (SAN) on the HTTPS certificate, and the `HTTP/<hostname>` service principal
   name (SPN). An explicit DNS record for the service avoids differences in how
   client libraries handle aliases. Use the SPN without a port number.
2. Have an AD administrator provision a dedicated service account such as
   `CORP\svc_tokenmeter` with no administrative roles or delegation. From an
   admin workstation with the AD tools, query for any existing registration.
   Register the SPN only if it is unassigned. If the query returns a different
   owner, resolve that conflict before continuing. [Microsoft setspn reference](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/setspn)

   ```powershell
   setspn -F -Q HTTP/gateway.corp.example.com
   setspn -S HTTP/gateway.corp.example.com 'CORP\svc_tokenmeter'
   ```

3. Export an AES256 keytab. `ktpass` can change the account password and
   principal mapping, so coordinate the command with the administrator who owns
   the account. `/pass '*'` prompts for the approved service password. Preserve
   the exact case of the principal in the keytab and TokenMeter configuration.
   Run these commands for the dedicated service account. [Microsoft ktpass reference](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/ktpass) � [Set-ADUser reference](https://learn.microsoft.com/en-us/powershell/module/activedirectory/set-aduser)

   ```powershell
   ktpass /princ HTTP/gateway.corp.example.com@CORP.EXAMPLE.COM `
     /mapuser 'CORP\svc_tokenmeter' /mapop set -desonly /pass '*' `
     /crypto AES256-SHA1 /ptype KRB5_NT_PRINCIPAL /out gateway.keytab

   Set-ADUser -Identity svc_tokenmeter -KerberosEncryptionType AES256
   setspn -F -Q HTTP/gateway.corp.example.com
   ```

4. Transfer the keytab through your approved secret store. On a trusted Linux
   admin workstation, use an AD test user's fresh ticket cache and verify that
   the keytab can decrypt an actual service ticket. `klist -kte` shows the
   service principal, key version (KVNO), and encryption type. `kvno -k`
   verifies the ticket against the keytab. [MIT kvno reference](https://web.mit.edu/kerberos/krb5-latest/doc/user/user_commands/kvno.html)

   ```sh
   export KRB5_CONFIG=/secure/tokenmeter/krb5.conf
   kinit alice@CORP.EXAMPLE.COM
   klist -kte /secure/tokenmeter/gateway.keytab
   kvno -k /secure/tokenmeter/gateway.keytab HTTP/gateway.corp.example.com@CORP.EXAMPLE.COM
   ```

5. Issue a certificate for `gateway.corp.example.com` from a CA trusted by the
   Windows and Linux clients. Supply `tls.crt` in PEM format with the leaf first,
   then any intermediates, and a matching PEM private key in `tls.key`. Use a
   leaf certificate with an RSA PKCS#1 or ECDSA signature using SHA-256, SHA-384,
   or SHA-512. TokenMeter uses that signature's hash algorithm to derive the
   `tls-server-end-point` binding from the leaf certificate. [RFC 5929](https://www.rfc-editor.org/rfc/rfc5929.html)

## Install on the gateway host

1. Install the TokenMeter RPM built by `packaging/rpm/build.sh`. It creates the
   `tokenmeter` user and `/etc/tokenmeter`.
2. Place the keytab and TLS files where only root and the service can read them.
   The service reads the keytab from `/etc/tokenmeter/gateway.keytab` by default.

   ```sh
   install -o root -g tokenmeter -m 0640 gateway.keytab /etc/tokenmeter/gateway.keytab
   install -d -o root -g tokenmeter -m 0750 /etc/tokenmeter/tls
   install -o root -g tokenmeter -m 0640 tls.crt /etc/tokenmeter/tls/server.crt
   install -o root -g tokenmeter -m 0640 tls.key /etc/tokenmeter/tls/server.key
   ```

3. Configure the AD realm in `/etc/krb5.conf`. To use another keytab or Kerberos
   config, set `KRB5_KTNAME` or `KRB5_CONFIG` in `/etc/sysconfig/tokenmeter`.
4. Edit `/etc/tokenmeter/config.toml`. Set the listen address, the certificate
   and key in `[server.tls]`, and the vLLM address and token. Configure a
   [Kerberos provider](authentication-providers.md) in `[[auth.providers]]` with
   `type = "kerberos"` and the service principal. Leave `require_channel_binding`
   off until both client builds are known to supply the binding.
5. Create the group policy under `/etc/tokenmeter/groups`. Set each member's
   `name` to the full principal, such as `alice@CORP.EXAMPLE.COM`, including its
   realm and exact spelling.
6. Start the service and check that it reports `gateway listening on`.

   ```sh
   systemctl enable --now tokenmeter
   journalctl -u tokenmeter
   ```

TokenMeter terminates TLS. If a load balancer sits in front of it, pass the TCP
stream through so the client sees the gateway's certificate and can complete
HTTP/1.1 Negotiate on the same connection. Clients need AD DNS, KDC reachability
to get and renew tickets, and clocks synchronized with the gateway host and
domain controllers.

## Verify Windows and Linux clients

Set `TOKENMETER_LOG_LEVEL=debug` in `/etc/sysconfig/tokenmeter` and restart the
service, so that it logs each authenticated request. Set it back to `info` after
the checks.

First call `/v1/models` without credentials. Expect `401` and
`WWW-Authenticate: Negotiate`. Use a Windows domain session for the Windows
app and either an SSSD/PAM login or `kinit` for the Linux app. A background
process uses the credentials it runs with, so test the app under each expected
user identity. [Microsoft Windows Authentication guidance](https://learn.microsoft.com/en-us/aspnet/core/security/authentication/windowsauth)

On Windows, use a curl build with SSPI and Negotiate support or use your own SSPI
client. `klist` shows whether the Windows session obtained the gateway service
ticket. [Microsoft klist reference](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/klist)

```powershell
curl.exe -V
curl.exe --http1.1 --negotiate -u : https://gateway.corp.example.com/v1/models
klist
```

On Linux, use a GSSAPI-enabled curl. Import the issuing CA into the system trust
store or pass it with `--cacert`. Run `kinit` if your login didn't obtain a TGT.

```sh
kinit alice@CORP.EXAMPLE.COM
curl --http1.1 --negotiate -u : https://gateway.corp.example.com/v1/models
klist
```

Expect `503` while inference forwarding is under development, and this line in
`journalctl -u tokenmeter` for Alice:

```text
authenticated alice@CORP.EXAMPLE.COM: GET /v1/models
```

Repeat for a second user, then run both clients concurrently and check that each
is logged under its own principal. Include an account with representative production group memberships,
since AD claims can produce larger Negotiate tokens. TokenMeter caps the base64
token at 64 KiB. [Microsoft Kerberos ticket size guidance](https://learn.microsoft.com/en-us/troubleshoot/windows-server/windows-security/kerberos-authentication-problems-if-user-belongs-to-groups)

### TLS channel binding

With `require_channel_binding = true`, each client's SSPI or GSSAPI integration
must attach the RFC 5929 binding for the verified HTTPS peer certificate. Some
Negotiate clients can authenticate with Kerberos but don't attach that binding.
Use the actual application builds to verify strict mode. For deployments whose
policy permits unbound Kerberos on MIT Kerberos 1.19 or later, set
`require_channel_binding = false` (the default). A supplied binding must still
match. This single-provider deployment requires Kerberos over HTTPS. [MIT GSSAPI channel binding behavior](https://web.mit.edu/kerberos/krb5-latest/doc/appdev/gssapi.html#channel-binding-behavior-and-gss-c-channel-bound-flag)

## Operate and troubleshoot

On service account password rotation, coordinate the new keytab and deploy it
with the matching KVNO. Allow for AD replication and cached service tickets
issued under the previous key. Run `systemctl restart tokenmeter` after changing
the keytab, certificate or `config.toml`, then verify both clients again. Policy
files are reloaded automatically.

| Symptom | Check |
| --- | --- |
| Service does not start | Check `journalctl -u tokenmeter`, keytab and TLS file permissions, service principal, and TLS certificate/key. |
| No ticket for `HTTP/gateway.corp.example.com` | Check the client ticket cache and account, AD DNS and KDC connectivity, clock synchronization, and unique SPN registration. |
| Ticket obtained, gateway returns `401` | Run the `kvno -k` check from the admin workstation. Verify the SPN, AES key, key version, and clock synchronization. |
| Only strict mode returns `401` | Check `TOKENMETER_LOG_LEVEL=debug` and verify that the client supplied the binding for the leaf certificate presented by TokenMeter. |
| `400`, `401`, `431`, or handshake reset only for users with many groups | Check ticket size and whether an HTTP intermediary is limiting headers. |
| TLS hostname or trust error | Check the certificate SAN, chain, and trusted CA on that client. |

Run these client checks against your test domain before using the gateway for
production clients.
