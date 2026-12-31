"""HTTPS client for the ignored mixed_providers_over_https Rust test."""

import base64
from contextlib import closing
import hashlib
import http.client
import socket
import ssl
import sys

import gssapi


HOST = "gateway.tokenmeter.test"
SPNEGO = gssapi.OID.from_int_seq("1.3.6.1.5.5.2")
# RFC 4178 NegTokenInit with Kerberos as the sole mechanism and no initial
# mechanism token. This forces a continuation even with a cached service ticket.
MECHANISM_ONLY = bytes.fromhex("601b06062b0601050502a011300fa00d300b06092a864886f712010202")


def connect(port):
    tls = ssl.create_default_context(cafile="tests/fixtures/kerberos/server.crt")
    conn = http.client.HTTPSConnection(HOST, port, context=tls, timeout=10)
    # Use the test listener without changing DNS or disabling verification.
    sock = socket.create_connection(("127.0.0.1", port), timeout=10)
    conn.sock = tls.wrap_socket(sock, server_hostname=HOST)
    return closing(conn)


def request(conn, credential=None):
    headers = {"X-Forwarded-User": "spoofed"}
    if credential is not None:
        headers["Authorization"] = credential
    sock = conn.sock
    conn.request("GET", "/v1/models", headers=headers)
    response = conn.getresponse()
    response.read()
    assert conn.sock is sock and sock is not None, "connection was replaced"
    return response.status, response.headers.get_all("WWW-Authenticate", [])


def negotiate(conn, token):
    return request(conn, "Negotiate " + base64.b64encode(token).decode("ascii"))


def context(binding, mechanism=SPNEGO):
    return gssapi.SecurityContext(
        name=gssapi.Name(
            "HTTP/" + HOST + "@EXAMPLE.TEST", gssapi.NameType.kerberos_principal
        ),
        mech=mechanism,
        flags=[gssapi.RequirementFlag.mutual_authentication],
        channel_bindings=(
            gssapi.raw.ChannelBindings(application_data=binding) if binding else None
        ),
        usage="initiate",
    )


def tlv(tag, payload):
    size = len(payload)
    raw = size.to_bytes((size.bit_length() + 7) // 8, "big")
    length = bytes([size]) if size < 128 else bytes([0x80 | len(raw)]) + raw
    return bytes([tag]) + length + payload


def continuation(binding):
    # A test SPNEGO NegTokenResp around a fresh GSSAPI-generated token.
    token = context(binding, gssapi.MechType.kerberos).step()
    return tlv(0xA1, tlv(0x30, tlv(0xA2, tlv(0x04, token))))


def main(port):
    with connect(port) as conn, connect(port) as other:
        leaf = conn.sock.getpeercert(binary_form=True)
        binding = b"tls-server-end-point:" + hashlib.sha256(leaf).digest()
        assert negotiate(conn, context(None).step())[0] == 401
        assert negotiate(conn, context(binding + b"x").step())[0] == 401

        client = context(binding)
        initial = token = client.step()
        for _ in range(8):
            status, challenges = negotiate(conn, token)
            assert len(challenges) == 1 and challenges[0].startswith("Negotiate ")
            token = client.step(base64.b64decode(challenges[0].split()[1]))
            if status == 503:
                break
            assert status == 401 and token
        assert status == 503 and client.complete
        assert gssapi.RequirementFlag.mutual_authentication in client.actual_flags

        assert request(conn) == (401, ["Negotiate", "Bearer"])
        assert request(conn, "Bearer fixture-bob") == (503, [])
        assert request(conn, "Bearer fixture-alice") == (503, [])
        assert negotiate(other, initial)[0] == 401  # replay on a fresh connection

        status, challenges = negotiate(conn, MECHANISM_ONLY)
        assert status == 401 and challenges[0].startswith("Negotiate ")
        assert negotiate(other, continuation(binding))[0] == 401
        assert negotiate(conn, continuation(binding))[0] == 503


if __name__ == "__main__":
    main(int(sys.argv[1]))
