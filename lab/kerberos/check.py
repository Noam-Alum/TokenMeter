"""End-to-end checks against real tickets and the gateway image over HTTPS."""

import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import http.client
import hashlib
import json
import os
from pathlib import Path
import ssl
import subprocess
import time

import gssapi


CA = "/run/client/dev-ca.crt"
HOST = "gateway.tokenmeter.test"
STRICT_HOST = "strict.tokenmeter.test"
TLS = ssl.create_default_context(cafile=CA)
SPNEGO = gssapi.OID.from_int_seq("1.3.6.1.5.5.2")
# RFC 4178 NegTokenInit offering Kerberos without an optimistic mechanism token.
# This fixture makes the acceptor return a continuation instead of completing
# the exchange in one request. All ticket cryptography still comes from GSSAPI.
MECHANISM_ONLY = bytes.fromhex("601b06062b0601050502a011300fa00d300b06092a864886f712010202")


def tlv(tag, value):
    """Encode a test SPNEGO envelope around a real GSSAPI-generated token."""
    n = len(value)
    size = n.to_bytes((n.bit_length() + 7) // 8, "big")
    length = bytes([n]) if n < 128 else bytes([0x80 | len(size)]) + size
    return bytes([tag]) + length + value


def connection(host=HOST):
    return closing(http.client.HTTPSConnection(host, 8443, context=TLS, timeout=10))


def request(conn, token=None, path="/whoami", extra_headers=None):
    headers = dict(extra_headers or {})
    if token is not None:
        headers["Authorization"] = "Negotiate " + base64.b64encode(token).decode()
    conn.request("GET", path, headers=headers)
    response = conn.getresponse()
    return response.status, dict(response.getheaders()), response.read()


def credentials(user):
    store = {"ccache": f"FILE:/tmp/{user}.ccache"}
    return gssapi.Credentials(usage="initiate", store=store)


def context(user, binding=None):
    return gssapi.SecurityContext(
        name=gssapi.Name("HTTP@" + HOST, gssapi.NameType.hostbased_service),
        creds=credentials(user),
        mech=SPNEGO,
        flags=[gssapi.RequirementFlag.mutual_authentication],
        channel_bindings=(
            gssapi.raw.ChannelBindings(application_data=binding) if binding is not None else None
        ),
        usage="initiate",
    )


def kerberos_continuation(user):
    ctx = gssapi.SecurityContext(
        name=gssapi.Name("HTTP@" + HOST, gssapi.NameType.hostbased_service),
        creds=credentials(user), mech=gssapi.MechType.kerberos, usage="initiate",
    )
    return tlv(0xA1, tlv(0x30, tlv(0xA2, tlv(0x04, ctx.step()))))


def authenticate(conn, user, path="/whoami", binding=None):
    ctx = context(user, binding)
    token = ctx.step()
    for _ in range(8):
        status, headers, body = request(conn, token, path)
        challenge = headers.get("www-authenticate", "")
        if challenge.startswith("Negotiate "):
            token = ctx.step(base64.b64decode(challenge.split(" ", 1)[1]))
        else:
            token = None
        if status != 401:
            assert ctx.complete, "mutual authentication did not finish"
            return status, headers, body
        assert token, f"authentication rejected for {user}: HTTP {status}"
    raise AssertionError("authentication exceeded round limit")


def expect_user(user):
    with connection() as conn:
        status, headers, body = authenticate(conn, user)
    assert status == 200, status
    assert json.loads(body) == {"principal": f"{user}@TOKENMETER.TEST"}, body
    assert headers.get("cache-control") == "no-store"


def main():
    # Readiness is bounded and checks an observable response, not a fixed sleep.
    for host in (HOST, "wrong-keytab.tokenmeter.test", STRICT_HOST):
        deadline = time.monotonic() + 60
        while True:
            try:
                with connection(host) as conn:
                    status, headers, _ = request(conn)
                assert status == 401
                assert headers["www-authenticate"] == "Negotiate"
                break
            except ssl.SSLCertVerificationError:
                raise
            except (OSError, http.client.HTTPException):
                if time.monotonic() >= deadline:
                    raise
                time.sleep(0.25)
    print("PASS: HTTPS readiness and unauthenticated challenge", flush=True)

    with closing(http.client.HTTPConnection(HOST, 8443, timeout=5)) as plaintext:
        try:
            plaintext.request("GET", "/whoami")
            plaintext.getresponse()
        except ConnectionError:
            pass
        except http.client.BadStatusLine as err:
            assert err.line.startswith("\x15\x03"), "expected a TLS alert"
        else:
            raise AssertionError("gateway responded to plaintext HTTP")
    print("PASS: plaintext HTTP rejected", flush=True)

    for user in ("alice", "bob"):
        subprocess.run(
            ["kinit", "-c", f"/tmp/{user}.ccache", f"{user}@TOKENMETER.TEST"],
            input=Path(f"/run/client/{user}.password").read_bytes(),
            check=True,
            capture_output=True,
            timeout=15,
        )
        # Also exercise the real curl/SPNEGO implementation.
        result = subprocess.run(
            ["curl", "--silent", "--show-error", "--fail", "--max-time", "15",
             "--http1.1", "--negotiate", "-u", ":", "--cacert", CA,
             "--service-name", "HTTP", f"https://{HOST}:8443/whoami"],
            env={**os.environ, "KRB5CCNAME": f"FILE:/tmp/{user}.ccache"},
            capture_output=True, check=True, timeout=20,
        )
        assert json.loads(result.stdout) == {"principal": f"{user}@TOKENMETER.TEST"}
        expect_user(user)
    print("PASS: Alice and Bob via curl and GSSAPI, including mutual authentication", flush=True)

    with connection(STRICT_HOST) as conn:
        conn.connect()
        leaf_der = conn.sock.getpeercert(binary_form=True)
        # The lab signs its leaf with SHA-256, as required by RFC 5929 here.
        binding = b"tls-server-end-point:" + hashlib.sha256(leaf_der).digest()
        assert request(conn, context("alice").step())[0] == 401
        status, _, body = authenticate(conn, "alice", binding=binding)
        assert status == 200 and json.loads(body) == {"principal": "alice@TOKENMETER.TEST"}
    with connection() as conn:
        # Even where unbound clients are allowed, a supplied binding must match.
        other_binding = binding[:-1] + bytes([binding[-1] ^ 1])
        assert request(conn, context("alice", other_binding).step())[0] == 401
    print("PASS: matching TLS channel binding accepted; missing and mismatched bindings rejected", flush=True)

    with connection() as conn:
        status, headers, _ = request(conn, MECHANISM_ONLY)
        assert status == 401 and headers["www-authenticate"].startswith("Negotiate ")
        status, _, body = request(conn, kerberos_continuation("alice"))
        assert status == 200
        assert json.loads(body) == {"principal": "alice@TOKENMETER.TEST"}
    with connection() as conn:
        assert request(conn, MECHANISM_ONLY)[0] == 401
    continuation = kerberos_continuation("alice")
    with connection() as conn:
        # Continuations cannot resume a different connection's handshake.
        # Use a fresh ticket authenticator so replay rejection cannot mask a bug.
        assert request(conn, continuation)[0] == 401
        assert request(conn, MECHANISM_ONLY)[0] == 401
        assert request(conn, extra_headers={"Authorization": "Negotiate !!!"})[0] == 401
        assert authenticate(conn, "bob")[0] == 200
    print("PASS: multi-round negotiation, connection isolation, and failed-handshake reset", flush=True)

    with connection() as conn:
        for value in ("Negotiate !!!", "Negotiate YWJj", "Basic YWJj"):
            status, _, _ = request(conn, extra_headers={"Authorization": value})
            assert status == 401, status
        status, _, _ = request(conn, extra_headers={"X-Remote-User": "alice@TOKENMETER.TEST"})
        assert status == 401
        # A completed context must not make the next request implicitly trusted.
        assert authenticate(conn, "alice")[0] == 200
        assert request(conn)[0] == 401
        assert json.loads(authenticate(conn, "bob")[2])["principal"] == "bob@TOKENMETER.TEST"
    print("PASS: invalid tokens, spoofed identity, and same-connection user isolation", flush=True)

    # Replaying one AP-REQ must fail even on the same established TCP connection.
    token = context("alice").step()
    with connection() as conn:
        assert request(conn, token)[0] == 200
        assert request(conn, token)[0] == 401
    print("PASS: replayed authentication token rejected", flush=True)

    with connection("wrong-keytab.tokenmeter.test") as conn:
        assert request(conn, context("alice").step())[0] == 401
    print("PASS: ticket rejected by gateway with mismatched service keytab", flush=True)

    with ThreadPoolExecutor(max_workers=8) as pool:
        list(pool.map(expect_user, ["alice", "bob"] * 12))
    print("PASS: concurrent identities from the same client IP remain isolated", flush=True)

    with connection() as conn:
        # Existing inference fallback is protected, and still reports unavailable.
        assert request(conn, path="/v1/models")[0] == 401
        status, headers, body = authenticate(conn, "alice", "/v1/models")
        assert status == 503
        assert headers["content-type"] == "application/json"
        assert json.loads(body)["error"]["type"] == "service_unavailable"
        assert b"tokenmeter" not in body.lower() and b"vllm" not in body.lower()
    print("PASS: protected inference fallback preserves current gateway behavior", flush=True)


if __name__ == "__main__":
    main()
