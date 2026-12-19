#!/bin/sh
# Verify the post-quantum release signature (Minisign 2, SLH-DSA-SHA2-128s)
# of SHA256SUMS: with minisign 2, or else with OpenSSL 3.5 or newer. Used by
# the Ansible roles (contrib/install.sh has the same check built in).
#
# Usage: verify-minisig2.sh SHA256SUMS SHA256SUMS.minisig2 PUBKEY...
#   PUBKEY: release public keys as base64 ("U0..."), keys/ in the repository.
#
# Prints the signed trusted comment ("uptime-kinomi X.Y.Z") and exits 0 if
# one of the keys verifies the signature; prints "unchecked" and exits 0 if
# this system has neither minisign 2 nor OpenSSL 3.5; exits 1 otherwise.

set -eu

[ $# -ge 3 ] || {
    echo "usage: $0 SHA256SUMS SHA256SUMS.minisig2 PUBKEY..." >&2
    exit 2
}
file=$1
sigfile=$2
shift 2

have() { command -v "$1" >/dev/null 2>&1; }
b64decode() { base64 -d 2>/dev/null || openssl base64 -d -A; }

if have minisign && minisign -h 2>&1 | grep -q SLH-DSA; then
    for key in "$@"; do
        if comment=$(minisign -V -m "$file" -x "$sigfile" -P "$key" -Q 2>/dev/null); then
            printf '%s\n' "$comment"
            exit 0
        fi
    done
    exit 1
fi

if ! have openssl || ! openssl list -signature-algorithms 2>/dev/null | grep -q 'SLH-DSA-SHA2-128s'; then
    echo "unchecked"
    exit 0
fi

w=$(mktemp -d)
trap 'rm -rf "$w"' EXIT
sed -n 2p "$sigfile" | b64decode >"$w/sig" 2>/dev/null || exit 1
trusted=$(sed -n 3p "$sigfile")
case "$trusted" in
    "trusted comment: "*) comment=${trusted#trusted comment: } ;;
    *) exit 1 ;;
esac
[ "$(head -c 2 "$w/sig")" = "SL" ] && [ "$(wc -c <"$w/sig" | tr -d ' ')" = 7866 ] || exit 1
tail -c 7856 "$w/sig" >"$w/sig.bin"
head -c 10 "$w/sig" | tail -c 8 >"$w/sig.keyid"
# Signed: SHA-256 of the file, then the trusted comment; context "minisign".
openssl dgst -sha256 -binary "$file" >"$w/msg"
printf '%s' "$comment" >>"$w/msg"
for key in "$@"; do
    printf '%s' "$key" | b64decode >"$w/pk"
    [ "$(head -c 2 "$w/pk")" = SL ] || continue
    head -c 10 "$w/pk" | tail -c 8 >"$w/pk.keyid"
    cmp -s "$w/pk.keyid" "$w/sig.keyid" || continue
    # SLH-DSA-SHA2-128s SubjectPublicKeyInfo prefix + the 32 key bytes.
    printf '\060\060\060\013\006\011\140\206\110\001\145\003\004\003\024\003\041\000' >"$w/pk.der"
    tail -c 32 "$w/pk" >>"$w/pk.der"
    if openssl pkeyutl -verify -pubin -keyform DER -inkey "$w/pk.der" -rawin -in "$w/msg" \
        -sigfile "$w/sig.bin" -pkeyopt context-string:minisign >/dev/null 2>&1; then
        printf '%s\n' "$comment"
        exit 0
    fi
done
exit 1
