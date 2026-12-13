#!/bin/sh
set -eu
umask 077
mkdir -p /gateway-secrets /client-secrets
if [ ! -s /gateway-secrets/server.key ] || ! openssl verify -verify_hostname strict.tokenmeter.test \
    -CAfile /client-secrets/dev-ca.crt /gateway-secrets/server.crt >/dev/null 2>&1; then
    openssl req -x509 -newkey rsa:2048 -nodes -days 7 \
        -subj /CN=TokenMeter-Development-CA \
        -addext 'basicConstraints=critical,CA:TRUE' \
        -addext 'keyUsage=critical,keyCertSign,cRLSign' \
        -keyout /tmp/ca.key -out /client-secrets/dev-ca.crt
    openssl req -newkey rsa:2048 -nodes \
        -subj /CN=gateway.tokenmeter.test \
        -keyout /gateway-secrets/server.key -out /tmp/server.csr
    printf '%s\n' 'subjectAltName=DNS:gateway.tokenmeter.test,DNS:wrong-keytab.tokenmeter.test,DNS:strict.tokenmeter.test' \
        'basicConstraints=critical,CA:FALSE' \
        'keyUsage=critical,digitalSignature,keyEncipherment' \
        'subjectKeyIdentifier=hash' 'authorityKeyIdentifier=keyid,issuer' \
        'extendedKeyUsage=serverAuth' >/tmp/server.ext
    openssl x509 -req -in /tmp/server.csr \
        -CA /client-secrets/dev-ca.crt -CAkey /tmp/ca.key -CAcreateserial \
        -days 7 -extfile /tmp/server.ext -out /gateway-secrets/server.crt
    rm -f /tmp/ca.key /tmp/server.csr /tmp/server.ext /client-secrets/dev-ca.srl
    chown 1000:1000 /gateway-secrets/server.*
fi
openssl x509 -checkend 0 -noout -in /gateway-secrets/server.crt
