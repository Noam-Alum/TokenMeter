#!/bin/sh
# Disposable development realm only. Secrets are generated into Docker volumes.
set -eu
umask 077
export KRB5_KDC_PROFILE=/lab/kdc.conf
mkdir -p /var/lib/krb5kdc /gateway-secrets /client-secrets
if [ ! -f /var/lib/krb5kdc/principal ]; then
    master=$(openssl rand -hex 32)
    kdb5_util create -s -P "$master" -r TOKENMETER.TEST
    for user in alice bob; do
        password=$(openssl rand -hex 24)
        kadmin.local -q "addprinc -pw $password $user@TOKENMETER.TEST"
        printf '%s\n' "$password" >"/client-secrets/$user.password"
    done
    for service in gateway wrong; do
        kadmin.local -q "addprinc -randkey HTTP/$service.tokenmeter.test@TOKENMETER.TEST"
        kadmin.local -q "ktadd -k /gateway-secrets/$service.keytab HTTP/$service.tokenmeter.test@TOKENMETER.TEST"
    done
    # Give the unprivileged gateway access to its service keys.
    chown 1000:1000 /gateway-secrets/*.keytab
    touch /var/lib/krb5kdc/provisioned
fi
test -f /var/lib/krb5kdc/provisioned
test -f /gateway-secrets/gateway.keytab
test -f /client-secrets/alice.password
exec krb5kdc -n
