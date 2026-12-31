#!/bin/sh
set -eu
umask 077

# The KDC database lives in tmpfs. A fresh start replaces all lab credentials.
master=$(openssl rand -hex 32)
printf '%s\n%s\n' "$master" "$master" | kdb5_util create -s -r EXAMPLE.TEST
unset master

provision() {
    principal=$1
    file=$2
    kadmin.local -q "addprinc -randkey $principal"
    kadmin.local -q "ktadd -norandkey -k /tmp/$file.keytab $principal"
    klist -k "/tmp/$file.keytab" | grep -Fq "$principal"
}

provision alice@EXAMPLE.TEST alice
provision bob@EXAMPLE.TEST bob
provision HTTP/gateway.tokenmeter.test@EXAMPLE.TEST gateway

openssl req -newkey rsa:2048 -x509 -nodes -days 7 -sha256 \
    -subj '/CN=gateway.tokenmeter.test' \
    -addext 'subjectAltName=DNS:gateway.tokenmeter.test' \
    -addext 'basicConstraints=critical,CA:FALSE' \
    -addext 'extendedKeyUsage=serverAuth' \
    -keyout /tmp/server.key -out /tmp/server.crt

install -o 10001 -g 10001 -m 0400 /tmp/gateway.keytab /tmp/server.key /run/gateway/
install -o 10001 -g 10001 -m 0400 /tmp/alice.keytab /tmp/bob.keytab /run/clients/
install -m 0444 /tmp/server.crt /run/gateway/server.crt
install -m 0444 /tmp/server.crt /run/clients/server.crt
echo "EXAMPLE.TEST ready for Alice, Bob and HTTP/gateway.tokenmeter.test"
exec krb5kdc -n
