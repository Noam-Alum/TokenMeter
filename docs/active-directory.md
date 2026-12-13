# Deploy TokenMeter with Active Directory

TokenMeter runs as a Linux container in Kubernetes. An AD domain controller
issues a Kerberos service ticket for the gateway. TokenMeter validates the
ticket with its service keytab and returns the verified user principal from
`GET /whoami`. Clients use the same HTTPS URL on Windows and Linux. See the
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
   Run these commands for the dedicated service account. [Microsoft ktpass reference](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/ktpass) · [Set-ADUser reference](https://learn.microsoft.com/en-us/powershell/module/activedirectory/set-aduser)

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

## Deploy in Kubernetes

The [example manifest](../packaging/kubernetes/deployment.yaml) runs the
[official image](../packaging/docker/Dockerfile) as a non-root user and mounts
the keytab and TLS material from a Secret. It starts with one replica and uses
`Recreate` because the MIT Kerberos replay cache is local to a pod. A restart
has a brief outage. Review replay-cache and availability requirements before
running multiple acceptors for the same service principal.

Use a private Layer 4 TCP load balancer to route external port `443` to the
Service. TokenMeter terminates TLS. Pass the TCP stream through so the client
sees the gateway's certificate and can complete HTTP/1.1 Negotiate on the same
connection. The Service is `ClusterIP`; configure the private load balancer
using your cluster's networking facilities. Its TCP health probe needs no
end-user credentials. Clients need AD DNS, KDC reachability to get and renew
tickets, and clocks synchronized with the gateway nodes and domain controllers.

1. Build and publish the official image to your registry. Use the platform of
   your cluster nodes and the same image reference in the manifest.

   ```sh
   docker buildx build --platform linux/amd64 --push \
     -f packaging/docker/Dockerfile \
     -t registry.corp.example.com/platform/tokenmeter:ad-pilot .
   ```

2. Copy and edit [config.example.toml](../packaging/kubernetes/config.example.toml)
   and [krb5.example.conf](../packaging/kubernetes/krb5.example.conf) into your
   secure deployment directory. Set the AD realm, SPN, vLLM service address,
   and vLLM token. The Kerberos config uses AD DNS SRV records to find the KDC.
   The example requires TLS channel binding. Test that both client builds
   provide the binding before using this setting. See the client checks below.
3. Create `group-config.yaml` with `priority: 1` and `promised_tps: 100` on
   separate lines. Create `member.yaml` with `name: alice@CORP.EXAMPLE.COM` and
   `priority: 1` on separate lines. Set `name` to the full principal returned by
   `/whoami`, including its realm and exact spelling.
4. Create the required objects in an existing namespace and deploy. Keep the
   keytab, TLS key, and populated `config.toml` out of Git and build contexts.
   Use your cluster's secret-management workflow if it manages these Secrets.
   [Kubernetes Secrets](https://kubernetes.io/docs/concepts/configuration/secret/)

   ```sh
   ns=inference
   deploy_dir=/secure/tokenmeter

   kubectl -n "$ns" create secret generic tokenmeter-config \
     --from-file=config.toml="$deploy_dir/config.toml"
   kubectl -n "$ns" create secret generic tokenmeter-credentials \
     --from-file=gateway.keytab="$deploy_dir/gateway.keytab" \
     --from-file=tls.crt="$deploy_dir/tls.crt" \
     --from-file=tls.key="$deploy_dir/tls.key"
   kubectl -n "$ns" create configmap tokenmeter-realm \
     --from-file=krb5.conf="$deploy_dir/krb5.conf"
   kubectl -n "$ns" create configmap tokenmeter-policy \
     --from-file=group-config.yaml="$deploy_dir/group-config.yaml" \
     --from-file=member.yaml="$deploy_dir/member.yaml"
   kubectl -n "$ns" apply -f packaging/kubernetes/deployment.yaml
   kubectl -n "$ns" rollout status deployment/tokenmeter
   ```

## Verify Windows and Linux clients

First call `/whoami` without credentials. Expect `401` and
`WWW-Authenticate: Negotiate`. Use a Windows domain session for the Windows
app and either an SSSD/PAM login or `kinit` for the Linux app. A background
process uses the credentials it runs with, so test the app under each expected
user identity. [Microsoft Windows Authentication guidance](https://learn.microsoft.com/en-us/aspnet/core/security/authentication/windowsauth)

On Windows, use a curl build with SSPI and Negotiate support or use your own SSPI
client. `klist` shows whether the Windows session obtained the gateway service
ticket. [Microsoft klist reference](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/klist)

```powershell
curl.exe -V
curl.exe --http1.1 --negotiate -u : https://gateway.corp.example.com/whoami
klist
```

On Linux, use a GSSAPI-enabled curl. Import the issuing CA into the system trust
store or pass it with `--cacert`. Run `kinit` if your login didn't obtain a TGT.

```sh
kinit alice@CORP.EXAMPLE.COM
curl --http1.1 --negotiate -u : https://gateway.corp.example.com/whoami
klist
```

Expect `{"principal":"alice@CORP.EXAMPLE.COM"}` for Alice. Repeat for a second
user, then run both clients concurrently and check that each gets its own
principal. Include an account with representative production group memberships,
since AD claims can produce larger Negotiate tokens. TokenMeter caps the base64
token at 64 KiB. [Microsoft Kerberos ticket size guidance](https://learn.microsoft.com/en-us/troubleshoot/windows-server/windows-security/kerberos-authentication-problems-if-user-belongs-to-groups)

### TLS channel binding

With `require_channel_binding = true`, each client's SSPI or GSSAPI integration
must attach the RFC 5929 binding for the verified HTTPS peer certificate. Some
Negotiate clients can authenticate with Kerberos but don't attach that binding.
Use the actual application builds to verify strict mode. For deployments whose
policy permits unbound Kerberos on MIT Kerberos 1.19 or later, set
`require_channel_binding = false` (the default). A supplied binding must still
match, and all requests still require Kerberos over HTTPS. [MIT GSSAPI channel binding behavior](https://web.mit.edu/kerberos/krb5-latest/doc/appdev/gssapi.html#channel-binding-behavior-and-gss-c-channel-bound-flag)

## Operate and troubleshoot

On service account password rotation, coordinate the new keytab and deploy it
with the matching KVNO. Allow for AD replication and cached service tickets
issued under the previous key. Restart the Deployment after changing the
mounted credentials, certificate, settings, or policy files with
`kubectl -n "$ns" rollout restart deployment/tokenmeter`, then verify both
clients again. On a host install, the RPM uses `/etc/tokenmeter/config.toml` and
`/etc/sysconfig/tokenmeter` for `KRB5_CONFIG` and `KRB5_KTNAME`.

| Symptom | Check |
| --- | --- |
| Pod never becomes ready | Check `kubectl logs deployment/tokenmeter`, mounted file permissions, service principal, and TLS certificate/key. |
| No ticket for `HTTP/gateway.corp.example.com` | Check the client ticket cache and account, AD DNS and KDC connectivity, clock synchronization, and unique SPN registration. |
| Ticket obtained, gateway returns `401` | Run the `kvno -k` check from the admin workstation. Verify the SPN, AES key, key version, and clock synchronization. |
| Only strict mode returns `401` | Check `TOKENMETER_LOG_LEVEL=debug` and verify that the client supplied the binding for the leaf certificate presented by TokenMeter. |
| `400`, `401`, `431`, or handshake reset only for users with many groups | Check ticket size and whether an HTTP intermediary is limiting headers. |
| TLS hostname or trust error | Check the certificate SAN, chain, and trusted CA on that client. |

The [local Docker lab](kerberos-lab.md) exercises the same gateway with real
tickets from an MIT KDC. Run this AD smoke test against your test domain before
using the deployment for production clients.
