#!/bin/sh
# Verify, sign and publish a release (SPEC.md §12.1).
#
# Runs on the maintainer's machine, where the offline minisign keys live.
# Every release is signed twice: Ed25519 (SHA256SUMS.minisig) and the
# post-quantum SLH-DSA of Minisign 2 (SHA256SUMS.minisig2). self-update
# requires both.
#
# Usage:
#   contrib/release/sign-release.sh vX.Y.Z
#       Verify the pre-release (checksums, build provenance), sign it with
#       both keys and publish it.
#   contrib/release/sign-release.sh --add-pq vX.Y.Z
#       Add the post-quantum signature to a published release that has
#       only the Ed25519 one (releases before 1.7): it signs the
#       SHA256SUMS that its Ed25519 signature already vouches for.
#
# Keys (secret, offline):
#   ED_KEY  default ~/.minisign/uptime-kinomi-primary.key     (Ed25519)
#   PQ_KEY  default ~/.minisign/uptime-kinomi-pq-primary.key  (SLH-DSA)
#
# Needs:    sh, curl, minisign 2.0 or newer (SLH-DSA), cosign (apt install
#           cosign), python3, git, sha256sum or shasum, and a checkout of
#           this repository with the reviewed tag (for keys/ and the commit
#           the binaries must come from). No GitHub login: the attestations
#           are public.
# Optional: GITHUB_TOKEN  - fine-grained token for this repository with
#                           "Contents: read and write"; used to upload the
#                           signatures and publish. Without it, the script
#                           prints what to do in the browser.

set -eu

repo=uptime-kinomi/uptime-kinomi
api=https://api.github.com/repos/$repo
assets="uptime-kinomi-aarch64 uptime-kinomi-armv6 uptime-kinomi-armv7 uptime-kinomi-riscv64 uptime-kinomi-x86_64"

die() {
    echo "error: $*" >&2
    exit 1
}

# HTTPS only, fail on HTTP errors, bounded size and time.
fetch() {
    curl --proto '=https' --tlsv1.2 -fsSL --max-filesize 33554432 --max-time 300 "$@"
}

usage="usage: $0 [--add-pq] vX.Y.Z"
mode=release
if [ "${1:-}" = --add-pq ]; then
    mode=add-pq
    shift
fi
[ $# -eq 1 ] || die "$usage"
tag=$1
echo "$tag" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+$' || die "tag must look like vX.Y.Z"
version=${tag#v}
ed_key=${ED_KEY:-$HOME/.minisign/uptime-kinomi-primary.key}
pq_key=${PQ_KEY:-$HOME/.minisign/uptime-kinomi-pq-primary.key}

keys_dir=$(cd "$(dirname "$0")/../../keys" && pwd)
checkout=$(cd "$(dirname "$0")/../.." && pwd)
for tool in curl minisign cosign python3 git; do
    command -v "$tool" >/dev/null || die "$tool is not installed (cosign: apt install cosign)"
done
# minisign 2 knows SLH-DSA (its help says so; the version format is not
# documented).
minisign -h 2>&1 | grep -q SLH-DSA ||
    die "minisign 2.0 or newer is needed for SLH-DSA (this is: $(minisign -v 2>&1 | head -n 1))"
if command -v sha256sum >/dev/null; then
    sha256_check() { sha256sum -c "$1"; }
elif command -v shasum >/dev/null; then
    sha256_check() { shasum -a 256 -c "$1"; }
else
    die "neither sha256sum nor shasum is installed"
fi
[ -f "$pq_key" ] || die "post-quantum secret key $pq_key not found (set PQ_KEY)"
if [ "$mode" = release ]; then
    [ -f "$ed_key" ] || die "secret key $ed_key not found (set ED_KEY)"
    # The commit of the tag in this checkout: the one that was reviewed.
    # The binaries must have been built from it, not from whatever the tag
    # on GitHub points to now.
    commit=$(git -C "$checkout" rev-parse --verify --quiet "$tag^{commit}") ||
        die "tag $tag is not in this checkout (git fetch --tags, then review it)"
fi

# check_signature SIGFILE PUBKEY...: the trusted comment of SIGFILE for
# SHA256SUMS, if one of the public keys verifies it.
check_signature() {
    sig=$1
    shift
    for pub in "$@"; do
        minisign -V -m SHA256SUMS -x "$sig" -p "$pub" -Q 2>/dev/null && return 0
    done
    return 1
}
ed_pubs="$keys_dir/uptime-kinomi-primary.pub $keys_dir/uptime-kinomi-backup.pub"
pq_pubs="$keys_dir/uptime-kinomi-pq-primary.pub $keys_dir/uptime-kinomi-pq-backup.pub"

start_dir=$(pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"

fetch "$api/releases/tags/$tag" >release.json || die "release $tag not found"
# The release's own "id" is the first one in the JSON (before author and assets).
release_id=$(grep -Eo '"id": *[0-9]+' release.json | head -n 1 | grep -Eo '[0-9]+$')
[ -n "$release_id" ] || die "cannot read the release ID"
! grep -Eq '"name": *"SHA256SUMS.minisig2"' release.json ||
    die "release $tag already has a post-quantum signature"

if [ "$mode" = release ]; then
    echo "==> Checking that $tag is an unsigned pre-release"
    grep -Eq '"prerelease": *true' release.json || die "release $tag is not a pre-release (already published?)"
    ! grep -Eq '"name": *"SHA256SUMS.minisig"' release.json || die "release $tag is already signed"

# (Still the release mode, up to "else": not indented, because the Python
# here-documents below need their end marker at the start of a line.)
echo "==> Downloading assets"
for file in SHA256SUMS $assets; do
    fetch -o "$file" "https://github.com/$repo/releases/download/$tag/$file"
done

echo "==> Verifying checksums"
listed=$(awk '{ print $2 }' SHA256SUMS | LC_ALL=C sort | tr '\n' ' ')
expected=$(printf '%s\n' $assets | LC_ALL=C sort | tr '\n' ' ')
[ "$listed" = "$expected" ] || die "SHA256SUMS lists unexpected files: $listed"
grep -Evq '^[0-9a-f]{64}  uptime-kinomi-[a-z0-9_]+$' SHA256SUMS && die "SHA256SUMS is malformed"
sha256_check SHA256SUMS

echo "==> Verifying build provenance: built by release.yml from $tag at"
echo "    $(git -C "$checkout" log -1 --format='%h %s' "$commit") on a GitHub-hosted runner"
# The attestations (Sigstore bundles) come from GitHub's public API, without
# a login; cosign checks their signatures and certificates (workflow, tag,
# commit), then the signed statement is read for the runner.
for asset in $assets; do
    digest=$(awk -v f="$asset" '$2 == f { print $1 }' SHA256SUMS)
    fetch -H "Accept: application/vnd.github+json" \
        "$api/attestations/sha256:$digest" >"$asset.attestations.json" ||
        die "$asset: no attestations found"
    python3 -I - "$asset" <<'PY'
import json, sys
asset = sys.argv[1]
with open(asset + ".attestations.json") as f:
    found = json.load(f).get("attestations", [])
for i, a in enumerate(found[:10]):
    with open(f"{asset}.bundle{i}.json", "w") as out:
        json.dump(a["bundle"], out)
PY
    ok=false
    for bundle in "$asset".bundle*.json; do
        [ -f "$bundle" ] || break
        cosign verify-blob-attestation --new-bundle-format --bundle "$bundle" \
            --type https://slsa.dev/provenance/v1 \
            --certificate-oidc-issuer https://token.actions.githubusercontent.com \
            --certificate-identity "https://github.com/$repo/.github/workflows/release.yml@refs/tags/$tag" \
            --certificate-github-workflow-repository "$repo" \
            --certificate-github-workflow-ref "refs/tags/$tag" \
            --certificate-github-workflow-sha "$commit" \
            "$asset" >/dev/null 2>&1 || continue
        # Verified above: the statement in this bundle is signed.
        python3 -I - "$bundle" <<'PY' || continue
import base64, json, sys
with open(sys.argv[1]) as f:
    bundle = json.load(f)
statement = json.loads(base64.b64decode(bundle["dsseEnvelope"]["payload"]))
internal = statement["predicate"]["buildDefinition"].get("internalParameters", {})
sys.exit(internal.get("github", {}).get("runner_environment") != "github-hosted")
PY
        ok=true
        break
    done
    $ok || die "$asset: no attestation for release.yml at $tag ($commit) on a GitHub-hosted runner"
    echo "$asset: OK"
done

else
    echo "==> Checking the Ed25519 signature of the published $tag"
    grep -Eq '"name": *"SHA256SUMS.minisig"' release.json ||
        die "release $tag has no Ed25519 signature to add to"
    for file in SHA256SUMS SHA256SUMS.minisig; do
        fetch -o "$file" "https://github.com/$repo/releases/download/$tag/$file"
    done
    # Only what the Ed25519 key already vouched for gets the second
    # signature.
    # shellcheck disable=SC2086
    comment=$(check_signature SHA256SUMS.minisig $ed_pubs) ||
        die "SHA256SUMS of $tag is not signed by an Ed25519 release key in keys/"
    [ "$comment" = "uptime-kinomi $version" ] || die "unexpected trusted comment: $comment"
    echo "OK: $comment"
fi

echo
cat SHA256SUMS
echo
if [ "$mode" = release ]; then
    printf 'Sign uptime-kinomi %s (Ed25519 and post-quantum)? [y/N] ' "$version"
else
    printf 'Add the post-quantum signature to uptime-kinomi %s? [y/N] ' "$version"
fi
read -r answer
[ "$answer" = y ] || [ "$answer" = Y ] || die "aborted"

signatures=SHA256SUMS.minisig2
if [ "$mode" = release ]; then
    minisign -S -s "$ed_key" -m SHA256SUMS -x SHA256SUMS.minisig \
        -t "uptime-kinomi $version" \
        -c "signature of uptime-kinomi $version release checksums"
    signatures="SHA256SUMS.minisig SHA256SUMS.minisig2"
fi
minisign -S -s "$pq_key" -m SHA256SUMS -x SHA256SUMS.minisig2 \
    -t "uptime-kinomi $version" \
    -c "post-quantum signature of uptime-kinomi $version release checksums"

echo "==> Checking the signatures against keys/"
for sig in $signatures; do
    case $sig in
        *.minisig2) pubs=$pq_pubs ;;
        *) pubs=$ed_pubs ;;
    esac
    # shellcheck disable=SC2086
    comment=$(check_signature "$sig" $pubs) ||
        die "$sig does not verify with keys/ (wrong secret key?)"
    [ "$comment" = "uptime-kinomi $version" ] || die "unexpected trusted comment in $sig: $comment"
    echo "$sig: OK"
done

if [ -z "${GITHUB_TOKEN:-}" ]; then
    for sig in $signatures; do
        cp "$sig" "$start_dir/$sig"
    done
    echo
    echo "Signed. GITHUB_TOKEN is not set, so upload it yourself:"
    echo "  1. Open https://github.com/$repo/releases/edit/$tag"
    echo "  2. Attach from $start_dir: $signatures"
    if [ "$mode" = release ]; then
        echo "  3. Untick \"Set as a pre-release\", tick \"Set as the latest release\","
        echo "     then \"Update release\"."
    else
        echo "  3. \"Update release\" (leave the other settings as they are)."
    fi
    exit 0
fi

# The token goes to curl in a file, not on its command line (which every
# local user can see in ps).
(umask 077 && printf 'Authorization: Bearer %s\n' "$GITHUB_TOKEN" > auth-header)

for sig in $signatures; do
    echo "==> Uploading $sig"
    fetch -X POST \
        -H @auth-header \
        -H "Accept: application/vnd.github+json" \
        -H "Content-Type: application/octet-stream" \
        --data-binary @"$sig" \
        "https://uploads.github.com/repos/$repo/releases/$release_id/assets?name=$sig" >/dev/null
done

if [ "$mode" = release ]; then
    echo "==> Publishing $tag as the latest release"
    fetch -X PATCH \
        -H @auth-header \
        -H "Accept: application/vnd.github+json" \
        -d '{"prerelease": false, "make_latest": "true"}' \
        "$api/releases/$release_id" >/dev/null
    echo "Published: https://github.com/$repo/releases/tag/$tag"
else
    echo "Added: https://github.com/$repo/releases/tag/$tag"
fi
