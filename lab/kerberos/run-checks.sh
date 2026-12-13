#!/usr/bin/env bash
# Run from any directory. Keep the lab running afterwards for manual inspection.
set -euo pipefail
lab_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
compose=(docker compose -f "$lab_dir/compose.yaml" --profile test)
"${compose[@]}" build
"${compose[@]}" up -d kdc certificates gateway wrong-keytab strict
"${compose[@]}" run --rm client
"${compose[@]}" exec -T gateway sh -ec '
    test "$(id -u)" != 0
    /usr/bin/tokenmeter --version
'
# Inspect the image without the lab mounts.
docker run --rm --user 0 --entrypoint sh tokenmeter:kerberos-lab -ec '
    test ! -e /lab
    test ! -e /src
    files=$(find / -xdev -type f \( -name "*.keytab" -o -name "*.ccache" -o -name "test-private-key.pem" \) -print)
    test -z "$files"
'
