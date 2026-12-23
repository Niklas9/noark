#!/bin/sh
# Tests install.sh against a local, signed release: the signature and checksum
# checks, NOARK_REQUIRE_SIGNATURE, NOARK_PROGRAM, each way a release can fail
# them, and that a download cut short does nothing (docs/decisions.md §29,
# §30, §33 and §34).
# CI runs it on every push.
#
#   sh tests/install/test-install.sh
#
# Needs curl and an openssl with ML-DSA-65 (OpenSSL 3.5 or newer). Nothing is
# built and the noark release key signs nothing: the tarballs hold a stub, and
# each run makes throwaway keys.

set -eu

repo=$(cd "$(dirname "$0")/../.." && pwd)
install_sh=$repo/install.sh
version=0.1.0
pass=0
fail=0

die() {
    printf 'test-install: %s\n' "$*" >&2
    exit 1
}

ok() {
    pass=$((pass + 1))
    printf 'ok   %s\n' "$*"
}

not_ok() {
    fail=$((fail + 1))
    printf 'FAIL %s\n' "$*"
}

[ "$(uname -s)" = Linux ] || die "install.sh installs only on Linux"
case $(uname -m) in
    x86_64 | amd64) target=x86_64-unknown-linux-musl ;;
    aarch64 | arm64) target=aarch64-unknown-linux-musl ;;
    *) die "install.sh has no binary to install on $(uname -m)" ;;
esac
name=noark-$version-$target
openssl=$(command -v openssl) || die "openssl is required, OpenSSL 3.5 or newer"
"$openssl" list -signature-algorithms 2>/dev/null | grep -q 'ML-DSA-65' ||
    die "$("$openssl" version) has no ML-DSA-65; OpenSSL 3.5 or newer is required"
curl=$(command -v curl) || die "curl is required"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
trap 'exit 1' INT TERM
mkdir "$work/keys" "$work/stub" "$work/release" "$work/path" "$work/cases" "$work/tmp" "$work/home"

# Throwaway ML-DSA-65 keys: "release" plays the noark release key, "other"
# anyone else's.
for k in release other; do
    "$openssl" genpkey -algorithm ML-DSA-65 -out "$work/keys/$k.mldsa65.key"
    "$openssl" pkey -in "$work/keys/$k.mldsa65.key" -pubout -out "$work/keys/$k.mldsa65.pub"
done

sign() { # KEY FILE: writes FILE.mldsa65, as the release workflow does
    "$openssl" pkeyutl -sign -rawin -inkey "$work/keys/$1.mldsa65.key" -in "$2" -out "$2.mldsa65"
}
verify() { # KEY FILE: checks the signature on FILE
    "$openssl" pkeyutl -verify -rawin -pubin -inkey "$work/keys/$1.mldsa65.pub" \
        -in "$2" -sigfile "$2.mldsa65" >/dev/null
}

# The release as the release workflow lays it out: a tarball per program and
# target, SHA256SUMS and its signature. Each tarball holds a stub that
# prints its program, version and target.
for t in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    for p in noark noark-recovery; do
        n=$p-$version-$t
        mkdir "$work/stub/$n"
        printf '#!/bin/sh\necho "%s %s (stub for %s)"\n' "$p" "$version" "$t" >"$work/stub/$n/$p"
        chmod 0755 "$work/stub/$n/$p"
        tar -C "$work/stub" -czf "$work/release/$n.tar.gz" "$n"
    done
done
(cd "$work/release" && sha256sum -- *.tar.gz >SHA256SUMS)
sign release "$work/release/SHA256SUMS"
verify release "$work/release/SHA256SUMS" || die "could not sign the test release"

# What someone who replaces this machine's tarball would ship instead.
mkdir -p "$work/altered/$name"
printf '#!/bin/sh\necho "noark 6.6.6 (altered)"\n' >"$work/altered/$name/noark"
chmod 0755 "$work/altered/$name/noark"
tar -C "$work/altered" -czf "$work/altered.tar.gz" "$name"
altered_sum=$(sha256sum "$work/altered.tar.gz" | cut -d ' ' -f 1)

# Mirrors with the URL layout install.sh expects, one for each way to fail.
mirror() { # NAME; sets $d to its download directory
    d=$work/mirrors/$1/download/v$version
    mkdir -p "$d"
    cp "$work/release/"* "$d/"
}
alter_sums() { # points this machine's line in $d/SHA256SUMS at the altered tarball
    awk -v f="$name.tar.gz" -v s="$altered_sum" '$2 == f { print s "  " f; next } { print }' \
        "$d/SHA256SUMS" >"$d/SHA256SUMS.new"
    mv "$d/SHA256SUMS.new" "$d/SHA256SUMS"
}
mirror good
mirror unsigned
rm "$d/SHA256SUMS.mldsa65"
mirror other-key # the genuine sums, signed by another key
sign other "$d/SHA256SUMS"
mirror truncated # the genuine signature without its last byte
sig=$work/release/SHA256SUMS.mldsa65
head -c "$(($(wc -c <"$sig") - 1))" "$sig" >"$d/SHA256SUMS.mldsa65"
mirror altered-tarball # under the genuine, signed sums
cp "$work/altered.tar.gz" "$d/$name.tar.gz"
mirror altered-sums # the sums changed to match, the genuine signature left in place
cp "$work/altered.tar.gz" "$d/$name.tar.gz"
alter_sums
mirror resigned # ... and signed again with another key
cp "$work/altered.tar.gz" "$d/$name.tar.gz"
alter_sums
sign other "$d/SHA256SUMS"
verify other "$d/SHA256SUMS" || die "could not re-sign the altered sums"

# install.sh with only its key changed to the throwaway one. install.sh cannot
# be told to trust another key from outside, on purpose. MLDSA_PUBKEY is a PEM
# block over several lines, from its first line to the one ending in '"'.
script=$work/install.sh
PQ="MLDSA_PUBKEY=\"$(cat "$work/keys/release.mldsa65.pub")\"" awk '
    /^MLDSA_PUBKEY="/ { print ENVIRON["PQ"]; k = 1 }
    k { if (/"$/) k = 0; next }
    { print }
' "$install_sh" >"$script"

# Each case runs in an empty environment whose PATH decides what is installed:
# a directory of links to every command on this PATH except the hidden ones,
# after a directory that adds openssl or a stand-in for an older openssl. sudo
# is always hidden, so no case can install as root, and curl is a
# wrapper that logs each download.
farm() { # NAME HIDDEN...
    f=$work/path/$1
    shift
    mkdir "$f"
    reversed=
    IFS=:
    for p in $PATH; do
        case $p in /*) reversed="$p:$reversed" ;; esac
    done
    for p in $reversed; do # last first, so that earlier directories win
        if [ -d "$p" ]; then ln -sf "$p"/* "$f/" 2>/dev/null || :; fi
    done
    unset IFS
    for c in sudo curl "$@"; do rm -f "$f/$c"; done
    cat >"$f/curl" <<EOF
#!/bin/sh
echo "\$*" >>"$work/curl.log"
exec "$curl" "\$@"
EOF
    chmod 0755 "$f/curl"
}
farm plain openssl
farm nosha openssl sha256sum shasum
mkdir "$work/path/openssl" "$work/path/old-openssl"
ln -s "$openssl" "$work/path/openssl/openssl"
# OpenSSL before 3.5 has no ML-DSA. The stand-in lists the algorithms of the
# real one without ML-DSA and fails every other command but version, so a case
# fails if install.sh tries to verify with it.
cat >"$work/path/old-openssl/openssl" <<EOF
#!/bin/sh
case "\$1" in
    version) echo "OpenSSL 3.0.13 30 Jan 2024 (Library: OpenSSL 3.0.13 30 Jan 2024)" ;;
    list) "$openssl" "\$@" | grep -v 'ML-DSA' ;;
    *) echo "openssl stand-in: '\$1' is not supported" >&2; exit 1 ;;
esac
EOF
chmod 0755 "$work/path/old-openssl/openssl"
p=$work/path
pq=$p/openssl:$p/plain       # OpenSSL 3.5 or newer
old=$p/old-openssl:$p/plain  # an older OpenSSL
none=$p/plain                # no openssl
no_sha=$p/openssl:$p/nosha
lists_mldsa() { # PATH: whether the openssl on PATH lists ML-DSA-65, as install.sh asks it
    (PATH=$1 && openssl list -signature-algorithms 2>/dev/null | grep -q 'ML-DSA-65')
}
if (PATH=$none && command -v openssl) >/dev/null 2>&1; then
    die "could not hide openssl"
fi
if (PATH=$no_sha && command -v sha256sum || command -v shasum) >/dev/null 2>&1; then
    die "could not hide sha256sum and shasum"
fi
lists_mldsa "$pq" || die "the openssl on the test PATH does not list ML-DSA-65"
(PATH=$old && command -v openssl) >/dev/null 2>&1 || die "the stand-in for an older openssl is missing"
if lists_mldsa "$old"; then die "the stand-in for an older openssl lists ML-DSA-65"; fi

clean_env() { # PATH COMMAND...: runs COMMAND in the environment each case starts from
    clean_path=$1
    shift
    env -i HOME="$work/home" TMPDIR="$work/tmp" PATH="$clean_path" \
        NOARK_BASE_URL="file://$work/mirrors/good" NOARK_VERSION="$version" "$@"
}

# run CASE EXIT PATH SCRIPT [VAR=value ...]
# Pipes SCRIPT into $shell, as `curl ... | sh` does (or passes it as a file when
# $how is "file"), and checks the exit status. The checks after it look at this
# case.
run() {
    case_name=$shell/$1
    want=$2
    case_path=$3
    case_script=$4
    shift 4
    dir=$work/cases/$case_name
    mkdir -p "$dir"
    rm -f "$work/curl.log"
    status=0
    if [ "$how" = file ]; then
        clean_env "$case_path" NOARK_INSTALL_DIR="$dir/bin" "$@" "$shell" "$case_script" \
            >"$dir/out" 2>"$dir/err" || status=$?
    else
        # shellcheck disable=SC2002 # a pipe on purpose, as in curl ... | sh
        cat "$case_script" | clean_env "$case_path" NOARK_INSTALL_DIR="$dir/bin" "$@" "$shell" \
            >"$dir/out" 2>"$dir/err" || status=$?
    fi
    if [ -e "$work/curl.log" ]; then mv "$work/curl.log" "$dir/curl.log"; fi
    if [ "$status" = "$want" ]; then
        ok "$case_name: exit $status"
    else
        not_ok "$case_name: exit $status, expected $want"
        show
    fi
    if [ -n "$(ls -A "$work/tmp")" ]; then
        not_ok "$case_name: left files in TMPDIR"
        rm -rf "$work/tmp"
        mkdir "$work/tmp"
    fi
}

show() { # prints the case's output, once
    if [ ! -e "$dir/shown" ]; then
        : >"$dir/shown"
        sed 's/^/       out: /' "$dir/out"
        sed 's/^/       err: /' "$dir/err"
    fi
}

says() { # out|err TEXT
    if grep -qF -- "$2" "$dir/$1"; then
        ok "$case_name: $1 has '$2'"
    else
        not_ok "$case_name: $1 lacks '$2'"
        show
    fi
}

quiet() {
    if [ ! -s "$dir/err" ]; then
        ok "$case_name: nothing on stderr"
    else
        not_ok "$case_name: wrote to stderr"
        show
    fi
}

installed() { # the stub for this machine from the genuine tarball
    if [ -x "$dir/bin/noark" ] && [ "$("$dir/bin/noark" version)" = "noark $version (stub for $target)" ]; then
        ok "$case_name: installed the build for $target"
    else
        not_ok "$case_name: did not install the build for $target"
        show
    fi
}

installed_recovery() { # the companion's stub for this machine, and nothing else
    if [ -x "$dir/bin/noark-recovery" ] && [ ! -e "$dir/bin/noark" ] &&
        [ "$("$dir/bin/noark-recovery" version)" = "noark-recovery $version (stub for $target)" ]; then
        ok "$case_name: installed only noark-recovery's build for $target"
    else
        not_ok "$case_name: did not install only noark-recovery's build for $target"
        show
    fi
}

installed_nothing() {
    if [ ! -e "$dir/bin" ]; then
        ok "$case_name: installed nothing"
    else
        not_ok "$case_name: created $dir/bin"
        show
    fi
}

downloaded_nothing() {
    if [ ! -e "$dir/curl.log" ]; then
        ok "$case_name: refused before downloading anything"
    else
        not_ok "$case_name: downloaded before refusing"
        sed 's/^/       curl /' "$dir/curl.log"
    fi
}

printf '== the release key\n'
# ML-DSA-65 is the only release signature: install.sh holds one key, and
# neither it nor the README mentions the minisign signature dropped in §34.
if [ "$(grep -c '^[A-Z_]*PUBKEY=' "$install_sh")" = 1 ] &&
    ! grep -qi 'minisign' "$install_sh" "$repo/README.md"; then
    ok "install.sh holds one release key, and it and README.md do not mention minisign"
else
    not_ok "install.sh holds more than one release key, or it or README.md still mentions minisign"
fi

pem_of() { # FILE: the PEM that FILE sets MLDSA_PUBKEY to
    awk '/^MLDSA_PUBKEY="/ { k = 1; sub(/^MLDSA_PUBKEY="/, "") } k { e = sub(/"$/, ""); print; if (e) exit }' "$1"
}
release_pem=$(pem_of "$install_sh")
# openssl writes the key back unchanged only if it read exactly one well-formed key.
if [ "$(grep -c '^MLDSA_PUBKEY=' "$install_sh")" = 1 ] &&
    [ "$(printf '%s\n' "$release_pem" | "$openssl" pkey -pubin -pubout 2>/dev/null)" = "$release_pem" ] &&
    [ "$(printf '%s\n' "$release_pem" | "$openssl" pkey -pubin -noout -text 2>/dev/null | head -n 1)" = "ML-DSA-65 Public-Key:" ]; then
    ok "install.sh sets MLDSA_PUBKEY once, to an ML-DSA-65 public key in PEM"
else
    not_ok "install.sh's MLDSA_PUBKEY is missing, repeated or not an ML-DSA-65 public key in PEM"
fi
# The README shows the PEM block as it is; its base64 lines, joined, must appear
# there as one run, the same check the release workflow makes.
body=$(printf '%s\n' "$release_pem" | grep -v -- '-----' | tr -d '\n')
readme=$(tr -d '\n' <"$repo/README.md")
case $readme in
    *"$body"*) shown=yes ;;
    *) shown=no ;;
esac
if [ -n "$body" ] && [ "$shown" = yes ]; then
    ok "README.md shows the same ML-DSA-65 key"
else
    not_ok "README.md does not show install.sh's ML-DSA-65 key"
fi

strip_key() { # FILE: FILE without the lines that set the key
    awk '/^MLDSA_PUBKEY="/ { k = 1 } k { if (/"$/) k = 0; next } { print }' "$1"
}
if [ "$(strip_key "$install_sh")" = "$(strip_key "$script")" ] &&
    [ "$(pem_of "$script")" = "$(cat "$work/keys/release.mldsa65.pub")" ]; then
    ok "the test copy of install.sh differs from it only in the key"
else
    not_ok "the test copy of install.sh differs from it in more than the key"
    diff "$install_sh" "$script" | sed 's/^/       /' | head -n 20
fi

how="pipe"
for shell in sh bash; do
    if ! command -v "$shell" >/dev/null 2>&1; then
        printf '\n== %s is not installed; skipped\n' "$shell"
        continue
    fi
    printf '\n== install.sh piped into %s\n' "$shell"

    run verified 0 "$pq" "$script"
    says out "ML-DSA-65 signature ok: SHA256SUMS is signed with the noark release key"
    says out "checksum ok"
    says out "installed noark $version (stub for $target) to $dir/bin/noark (ML-DSA-65 signature and checksum verified)"
    installed
    quiet

    run recovery 0 "$pq" "$script" NOARK_PROGRAM=noark-recovery
    says out "installed noark-recovery $version (stub for $target) to $dir/bin/noark-recovery (ML-DSA-65 signature and checksum verified)"
    says out "next: https://github.com/niklas9/noark/tree/main/recovery#configure"
    installed_recovery
    quiet

    run program-invalid 1 "$pq" "$script" NOARK_PROGRAM=noark-observer
    says err "NOARK_PROGRAM must be noark or noark-recovery, not 'noark-observer'"
    downloaded_nothing
    installed_nothing

    # Without an openssl that can check the signature, it is a warning, and
    # the checksum still applies.
    run old-openssl 0 "$old" "$script"
    says err "warning: ML-DSA-65 signature NOT verified: this openssl (OpenSSL 3.0.13) has no ML-DSA-65; checking it takes OpenSSL 3.5 or newer"
    says err "warning: the checksum shows that the download is intact, not who published it; NOARK_REQUIRE_SIGNATURE=1 refuses to install without the signature check"
    says out "installed noark $version (stub for $target) to $dir/bin/noark (checksum verified, ML-DSA-65 signature NOT verified)"
    installed

    run no-openssl 0 "$none" "$script"
    says err "warning: ML-DSA-65 signature NOT verified: openssl is not installed; checking it takes OpenSSL 3.5 or newer"
    says out "(checksum verified, ML-DSA-65 signature NOT verified)"
    installed

    run altered-tarball-old-openssl 1 "$old" "$script" NOARK_BASE_URL="file://$work/mirrors/altered-tarball"
    says err "checksum mismatch for $name.tar.gz"
    installed_nothing

    # NOARK_REQUIRE_SIGNATURE=1 needs an openssl that can check the
    # signature, and refuses before any download without one.
    run strict-old-openssl 1 "$old" "$script" NOARK_REQUIRE_SIGNATURE=1
    says err "NOARK_REQUIRE_SIGNATURE=1 but this openssl (OpenSSL 3.0.13) has no ML-DSA-65; install OpenSSL 3.5 or newer"
    downloaded_nothing
    installed_nothing

    run strict-no-openssl 1 "$none" "$script" NOARK_REQUIRE_SIGNATURE=1
    says err "NOARK_REQUIRE_SIGNATURE=1 but openssl is not installed; install OpenSSL 3.5 or newer"
    downloaded_nothing
    installed_nothing

    run strict 0 "$pq" "$script" NOARK_REQUIRE_SIGNATURE=1
    says out "(ML-DSA-65 signature and checksum verified)"
    installed
    quiet

    run strict-off 0 "$none" "$script" NOARK_REQUIRE_SIGNATURE=0
    says err "ML-DSA-65 signature NOT verified: openssl is not installed"
    says out "(checksum verified, ML-DSA-65 signature NOT verified)"
    installed

    # pq and all chose between two signatures; with one, they are gone.
    for value in yes pq all; do
        run "strict-invalid-$value" 1 "$pq" "$script" NOARK_REQUIRE_SIGNATURE=$value
        says err "NOARK_REQUIRE_SIGNATURE must be 0 or 1, not '$value'"
        downloaded_nothing
        installed_nothing
    done

    # A signature that can be checked must be there and valid.
    run unsigned 1 "$pq" "$script" NOARK_BASE_URL="file://$work/mirrors/unsigned"
    says err "SHA256SUMS.mldsa65; every noark release is signed, so not installing without it"
    installed_nothing

    run other-key 1 "$pq" "$script" NOARK_BASE_URL="file://$work/mirrors/other-key"
    says err "ML-DSA-65 signature check FAILED: SHA256SUMS is not signed with the noark release key; not installing"
    installed_nothing

    run truncated 1 "$pq" "$script" NOARK_BASE_URL="file://$work/mirrors/truncated"
    says err "ML-DSA-65 signature check FAILED"
    installed_nothing

    run altered-sums 1 "$pq" "$script" NOARK_BASE_URL="file://$work/mirrors/altered-sums"
    says err "ML-DSA-65 signature check FAILED"
    installed_nothing

    run resigned 1 "$pq" "$script" NOARK_BASE_URL="file://$work/mirrors/resigned"
    says err "ML-DSA-65 signature check FAILED"
    installed_nothing

    run altered-tarball 1 "$pq" "$script" NOARK_BASE_URL="file://$work/mirrors/altered-tarball"
    says out "ML-DSA-65 signature ok"
    says err "checksum mismatch for $name.tar.gz"
    installed_nothing

    # The real key must reject the test signature.
    run release-key 1 "$pq" "$install_sh"
    says err "ML-DSA-65 signature check FAILED"
    installed_nothing

    run no-sha256-tool 1 "$no_sha" "$script"
    says err "neither 'sha256sum' nor 'shasum' found; refusing to install an unverified binary"
    installed_nothing

    how="file"
    run as-file 0 "$pq" "$script"
    says out "(ML-DSA-65 signature and checksum verified)"
    installed
    how="pipe"
done

printf '\n== install.sh cut short\n'
# A download cut short must do nothing: install.sh only defines functions until
# its last line calls main. Feed sh every prefix of the unmodified script; none
# may download or install anything unless it ends in that call. The complete
# script is the control: it must act, or this check could not see a prefix act.
len=$(wc -c <"$install_sh")
acted=0
early=0
first_early=
whole=no
n=1
while [ "$n" -le "$len" ]; do
    head -c "$n" "$install_sh" | clean_env "$pq" NOARK_INSTALL_DIR="$work/cut/bin" sh >/dev/null 2>&1 || :
    if [ -e "$work/curl.log" ] || [ -e "$work/cut" ]; then
        last=$(head -c "$n" "$install_sh" | tail -n 1)
        case $last in
            main*)
                acted=$((acted + 1))
                if [ "$n" -eq "$len" ]; then whole=yes; fi
                ;;
            *)
                early=$((early + 1))
                if [ -z "$first_early" ]; then first_early="the first $n bytes, ending in '$last'"; fi
                ;;
        esac
        rm -rf "$work/curl.log" "$work/cut" "$work/tmp"
        mkdir "$work/tmp"
    fi
    n=$((n + 1))
done
if [ "$early" -eq 0 ]; then
    ok "of $len prefixes, only the $acted ending in the final main call act"
else
    not_ok "$early of $len prefixes act before the final main call, starting with $first_early"
fi
if [ "$whole" = yes ]; then
    ok "the complete install.sh acts"
else
    not_ok "the complete install.sh did nothing, so no prefix could be seen acting"
fi

printf '\n'
if [ "$fail" -eq 0 ]; then
    printf 'all %d checks passed\n' "$pass"
else
    printf '%d of %d checks failed\n' "$fail" "$((pass + fail))"
    exit 1
fi
