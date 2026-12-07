#!/usr/bin/env bash
# Build the TokenMeter source RPM and binary RPM.
#
#   packaging/rpm/build.sh [--allow-dirty] [--srpm-only]
#
# Works in packaging/rpm/build/ (rpmbuild's _topdir, recreated each run, never
# the source tree): creates tokenmeter-<version>.tar.gz (the source tree) and
# tokenmeter-<version>-vendor.tar.gz (every crate, from `cargo vendor`), fills
# the version from crates/tokenmeter/Cargo.toml into the spec's @VERSION@,
# builds the source RPM, then rebuilds it into the binary RPM.
# The compile step is offline: every crate comes from the vendor tarball.
# Results: packaging/rpm/build/SRPMS/ and packaging/rpm/build/RPMS/.
#
#   --allow-dirty   package the working tree when it has uncommitted changes
#                   (default: refuse, and package the committed HEAD)
#   --srpm-only     stop after the source RPM; build the binary RPM elsewhere,
#                   for example offline: rpmbuild --rebuild tokenmeter-*.src.rpm
#
# Needs: git, cargo, tar, gzip; for the RPM also rpm-build,
# systemd-rpm-macros and rust-toolset (checked before anything is built).
set -euo pipefail

allow_dirty=false
srpm_only=false
for arg in "$@"; do
    case "$arg" in
        --allow-dirty) allow_dirty=true ;;
        --srpm-only) srpm_only=true ;;
        -h | --help) awk 'NR > 1 && !/^#/ { exit } NR > 1 { sub(/^# ?/, ""); print }' "$0"; exit 0 ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

# Fail early, before any work, if the build image lacks a tool or an RPM
# macro the spec uses. An undefined macro would otherwise be copied into the
# scriptlets literally and break installs.
missing=()
tools=(git cargo tar gzip sed rpm rpmbuild)
for tool in "${tools[@]}"; do
    command -v "$tool" >/dev/null || missing+=("command: $tool")
done
if command -v rpm >/dev/null; then
    # systemd-rpm-macros: unit/sysusers paths and scriptlet helpers.
    # rust-toolset: offline vendored build, tests and bundled-crate manifest.
    for macro in _unitdir _sysusersdir sysusers_create_compat \
        systemd_post systemd_preun systemd_postun_with_restart \
        cargo_prep cargo_build cargo_test cargo_vendor_manifest \
        cargo_license cargo_license_summary; do
        [[ "$(rpm --eval "%{?$macro:defined}" 2>/dev/null)" == defined ]] ||
            missing+=("RPM macro: %$macro")
    done
fi
if ((${#missing[@]})); then
    echo "the build environment is missing:" >&2
    printf '  %s\n' "${missing[@]}" >&2
    echo "install: dnf install rpm-build systemd-rpm-macros rust-toolset git" >&2
    exit 1
fi

pkg_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$pkg_dir/../.." && pwd)"
spec="$pkg_dir/SPECS/tokenmeter.spec"
cd "$repo"

# One version: crates/tokenmeter/Cargo.toml. The spec only has @VERSION@.
pkgid="$(cargo pkgid --offline -p tokenmeter)"
version="${pkgid##*[#@]}"
if ! grep -q '^Version:[[:space:]]*@VERSION@$' "$spec"; then
    echo "$spec must contain 'Version: @VERSION@'" >&2
    exit 1
fi

name="tokenmeter-$version"
# rpmbuild deletes its sources and spec after --rebuild, so it must never
# work in packaging/rpm itself.
top="$pkg_dir/build"
rm -rf "$top"
mkdir -p "$top/SOURCES" "$top/SPECS"
cp "$pkg_dir"/SOURCES/* "$top/SOURCES/"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# Source0: the source tree under tokenmeter-<version>/.
if [[ -z "$(git status --porcelain)" ]]; then
    git archive --format=tar --prefix="$name/" HEAD | tar -xf - -C "$work"
elif "$allow_dirty"; then
    echo "warning: packaging uncommitted changes" >&2
    mkdir "$work/$name"
    # Tracked and untracked files that git does not ignore; no IDE state.
    git ls-files -z --cached --others --exclude-standard |
        grep -zv '^\.idea/' |
        tar --null -T - -cf - | tar -xf - -C "$work/$name"
else
    echo "working tree has uncommitted changes; commit them or pass --allow-dirty" >&2
    exit 1
fi
tar -czf "$top/SOURCES/$name.tar.gz" -C "$work" "$name"

# Source1: vendored crates, exactly as pinned by Cargo.lock.
(cd "$work/$name" && cargo vendor --locked --versioned-dirs vendor >/dev/null)
tar -czf "$top/SOURCES/$name-vendor.tar.gz" -C "$work/$name" vendor

echo "wrote $top/SOURCES/$name.tar.gz"
echo "wrote $top/SOURCES/$name-vendor.tar.gz"

# The source RPM carries the filled-in spec, so it rebuilds anywhere.
sed "s/@VERSION@/$version/" "$spec" >"$top/SPECS/tokenmeter.spec"
srpm="$(rpmbuild -bs --define "_topdir $top" "$top/SPECS/tokenmeter.spec" |
    sed -n 's/^Wrote: //p')"
echo "wrote $srpm"
"$srpm_only" && exit 0

rpmbuild --rebuild --define "_topdir $top" "$srpm"
