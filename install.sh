#!/bin/sh
# noark installer.
#
#   curl -fsSL https://raw.githubusercontent.com/niklas9/noark/main/install.sh | sh
#
# Downloads the static binary for this machine from the GitHub release,
# verifies it against the release's SHA256SUMS and installs it. SHA256SUMS is
# signed with the noark release key below, using ML-DSA-65 (FIPS 204), a
# post-quantum signature. Before installing, it checks that signature when
# openssl is OpenSSL 3.5 or newer; with an older openssl, or none, the
# signature is reported as not verified.
#
# It installs the noark backup writer. Every release also carries the read-only
# companion noark-recovery, for the machine that checks and restores backups:
#
#   curl -fsSL https://raw.githubusercontent.com/niklas9/noark/main/install.sh | NOARK_PROGRAM=noark-recovery sh
#
# Environment:
#   NOARK_PROGRAM            noark (default) or noark-recovery
#   NOARK_VERSION            version to install, e.g. 0.1.0 (default: latest release)
#   NOARK_INSTALL_DIR        where to put the binary (default: /usr/local/bin)
#   NOARK_REQUIRE_SIGNATURE  1 installs nothing unless the ML-DSA-65 signature
#                            was verified; 0 warns and installs (default)
#   NOARK_BASE_URL           release base URL, for mirrors and tests
#                            (default: https://github.com/niklas9/noark/releases)
#
# Prefer not to pipe into a shell? Download the tarball, SHA256SUMS and
# SHA256SUMS.mldsa65 from the releases page and verify them yourself; see the
# README.

set -eu

BASE_URL="${NOARK_BASE_URL:-https://github.com/niklas9/noark/releases}"
PROGRAM="${NOARK_PROGRAM:-noark}"
INSTALL_DIR="${NOARK_INSTALL_DIR:-/usr/local/bin}"
VERSION="${NOARK_VERSION:-}"
REQUIRE_SIGNATURE="${NOARK_REQUIRE_SIGNATURE:-0}"

# Public half of the ML-DSA-65 key the release workflow signs SHA256SUMS with,
# as PEM, for SHA256SUMS.mldsa65. README.md shows the same key; the release
# workflow checks that they match.
MLDSA_PUBKEY="-----BEGIN PUBLIC KEY-----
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
G7cb/kM+
-----END PUBLIC KEY-----"

say() {
    printf 'noark-install: %s\n' "$*"
}

warn() {
    printf 'noark-install: warning: %s\n' "$*" >&2
}

die() {
    printf 'noark-install: error: %s\n' "$*" >&2
    exit 1
}

need() {
    command -v "$1" >/dev/null 2>&1 || die "'$1' is required but was not found"
}

detect_target() {
    os=$(uname -s)
    arch=$(uname -m)
    [ "$os" = "Linux" ] || die "only Linux binaries are published (this is $os); build from source: cargo install --locked --git https://github.com/niklas9/noark $PROGRAM"
    case "$arch" in
        x86_64 | amd64) echo "x86_64-unknown-linux-musl" ;;
        aarch64 | arm64) echo "aarch64-unknown-linux-musl" ;;
        *) die "no published binary for architecture '$arch'; build from source: cargo install --locked --git https://github.com/niklas9/noark $PROGRAM" ;;
    esac
}

# The latest release is found by following the /latest redirect to /tag/vX.Y.Z,
# which needs neither the GitHub API nor a JSON parser.
latest_version() {
    url=$(curl -fsSL -o /dev/null -w '%{url_effective}' "$BASE_URL/latest") ||
        die "could not find a latest release at $BASE_URL/latest (none published yet, or no network)"
    tag=${url##*/}
    case "$tag" in
        v[0-9]*) echo "${tag#v}" ;;
        *) die "could not determine the latest version from '$url' (is there a release yet?)" ;;
    esac
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d ' ' -f 1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d ' ' -f 1
    else
        die "neither 'sha256sum' nor 'shasum' found; refusing to install an unverified binary"
    fi
}

# Whether openssl can check ML-DSA-65 signatures, which takes OpenSSL 3.5 or
# newer. openssl is asked which signature algorithms it has, because a version
# number says nothing about how it was built or configured.
has_mldsa() {
    command -v openssl >/dev/null 2>&1 &&
        openssl list -signature-algorithms 2>/dev/null | grep -q 'ML-DSA-65'
}

# Why the ML-DSA-65 signature cannot be checked here, for messages.
no_mldsa() {
    if command -v openssl >/dev/null 2>&1; then
        echo "this openssl ($(openssl version 2>/dev/null | cut -d ' ' -f 1-2)) has no ML-DSA-65"
    else
        echo "openssl is not installed"
    fi
}

# The checksum only shows that the download is intact: whoever can replace a
# release's tarball can replace its SHA256SUMS too. The signature shows that
# SHA256SUMS comes from the release workflow. When openssl can check it, it
# must be present and valid, or nothing is installed; whether it is checked
# depends on openssl alone, never on the files a release offers. Sets
# $verified for the summary line.
check_signature() { # SUMS URL: the downloaded SHA256SUMS and where it came from
    if [ "$have_mldsa" = yes ]; then
        curl -fsSL -o "$1.mldsa65" "$2.mldsa65" ||
            die "could not download $2.mldsa65; every noark release is signed, so not installing without it"
        printf '%s\n' "$MLDSA_PUBKEY" >"$1.mldsa65.pub"
        openssl pkeyutl -verify -rawin -pubin -inkey "$1.mldsa65.pub" -in "$1" -sigfile "$1.mldsa65" >/dev/null 2>&1 ||
            die "ML-DSA-65 signature check FAILED: SHA256SUMS is not signed with the noark release key; not installing"
        say "ML-DSA-65 signature ok: SHA256SUMS is signed with the noark release key"
        verified="ML-DSA-65 signature and checksum verified"
    else
        warn "ML-DSA-65 signature NOT verified: $(no_mldsa); checking it takes OpenSSL 3.5 or newer"
        warn "the checksum shows that the download is intact, not who published it; NOARK_REQUIRE_SIGNATURE=1 refuses to install without the signature check"
        verified="checksum verified, ML-DSA-65 signature NOT verified"
    fi
}

as_root() {
    if [ "$use_sudo" = yes ]; then
        sudo "$@"
    else
        "$@"
    fi
}

main() {
    need curl
    need tar
    need uname
    need install

    case "$PROGRAM" in
        noark | noark-recovery) ;;
        *) die "NOARK_PROGRAM must be noark or noark-recovery, not '$PROGRAM'" ;;
    esac
    case "$REQUIRE_SIGNATURE" in
        0 | 1) ;;
        *) die "NOARK_REQUIRE_SIGNATURE must be 0 or 1, not '$REQUIRE_SIGNATURE'" ;;
    esac
    have_mldsa=no
    if has_mldsa; then have_mldsa=yes; fi
    # A signature that must be verified needs an openssl that can check it:
    # refuse before downloading.
    if [ "$REQUIRE_SIGNATURE" = 1 ] && [ "$have_mldsa" = no ]; then
        die "NOARK_REQUIRE_SIGNATURE=1 but $(no_mldsa); install OpenSSL 3.5 or newer, or verify by hand as the README describes"
    fi

    target=$(detect_target)
    VERSION=${VERSION#v}
    [ -n "$VERSION" ] || VERSION=$(latest_version)

    name="$PROGRAM-$VERSION-$target"
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT INT TERM

    say "downloading $name"
    curl -fsSL -o "$tmp/$name.tar.gz" "$BASE_URL/download/v$VERSION/$name.tar.gz" ||
        die "download failed: $BASE_URL/download/v$VERSION/$name.tar.gz"
    curl -fsSL -o "$tmp/SHA256SUMS" "$BASE_URL/download/v$VERSION/SHA256SUMS" ||
        die "download failed: $BASE_URL/download/v$VERSION/SHA256SUMS"
    check_signature "$tmp/SHA256SUMS" "$BASE_URL/download/v$VERSION/SHA256SUMS"

    expected=$(awk -v f="$name.tar.gz" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
    [ -n "$expected" ] || die "SHA256SUMS has no entry for $name.tar.gz"
    actual=$(sha256_of "$tmp/$name.tar.gz")
    [ "$expected" = "$actual" ] || die "checksum mismatch for $name.tar.gz (expected $expected, got $actual)"
    say "checksum ok"

    tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
    [ -f "$tmp/$name/$PROGRAM" ] || die "archive does not contain $name/$PROGRAM"

    use_sudo=no
    if ! mkdir -p "$INSTALL_DIR" 2>/dev/null || [ ! -w "$INSTALL_DIR" ]; then
        if [ "$(id -u)" -ne 0 ]; then
            command -v sudo >/dev/null 2>&1 ||
                die "$INSTALL_DIR is not writable and sudo is not available; set NOARK_INSTALL_DIR"
            say "$INSTALL_DIR is not writable, using sudo"
            use_sudo=yes
        fi
    fi
    as_root mkdir -p "$INSTALL_DIR"
    as_root install -m 0755 "$tmp/$name/$PROGRAM" "$INSTALL_DIR/$PROGRAM"

    say "installed $("$INSTALL_DIR/$PROGRAM" version) to $INSTALL_DIR/$PROGRAM ($verified)"
    case ":$PATH:" in
        *":$INSTALL_DIR:"*) ;;
        *) say "note: $INSTALL_DIR is not on your PATH" ;;
    esac
    case "$PROGRAM" in
        noark) say "next: https://github.com/niklas9/noark#quick-start" ;;
        *) say "next: https://github.com/niklas9/noark/tree/main/recovery#configure" ;;
    esac
}

# Everything runs from main so a truncated download cannot execute half a script.
main "$@"
