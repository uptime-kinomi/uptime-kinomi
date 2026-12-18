#!/bin/sh
# Verify, sign and publish a pre-release (SPEC.md §12.1).
#
# Runs on the maintainer's machine, where the offline minisign key lives.
#
# Needs:    sh, curl, minisign, cosign (apt install cosign), python3, git,
#           sha256sum or shasum, and a checkout of this repository with the
#           reviewed tag (for keys/ and the commit the binaries must come
#           from). No GitHub login: the attestations are public.
# Optional: GITHUB_TOKEN  - fine-grained token for this repository with
#                           "Contents: read and write"; used to upload the
#                           signature and publish. Without it, the script
#                           prints what to do in the browser.
#
# Usage: contrib/release/sign-release.sh vX.Y.Z [SECRET_KEY_FILE]
#        default key: ~/.minisign/uptime-kinomi-primary.key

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

[ $# -ge 1 ] && [ $# -le 2 ] || die "usage: $0 vX.Y.Z [SECRET_KEY_FILE]"
tag=$1
key=${2:-$HOME/.minisign/uptime-kinomi-primary.key}
echo "$tag" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+$' || die "tag must look like vX.Y.Z"
version=${tag#v}

keys_dir=$(cd "$(dirname "$0")/../../keys" && pwd)
checkout=$(cd "$(dirname "$0")/../.." && pwd)
for tool in curl minisign cosign python3 git; do
    command -v "$tool" >/dev/null || die "$tool is not installed (cosign: apt install cosign)"
done
# The commit of the tag in this checkout: the one that was reviewed. The
# binaries must have been built from it, not from whatever the tag on
# GitHub points to now.
commit=$(git -C "$checkout" rev-parse --verify --quiet "$tag^{commit}") ||
    die "tag $tag is not in this checkout (git fetch --tags, then review it)"
if command -v sha256sum >/dev/null; then
    sha256_check() { sha256sum -c "$1"; }
elif command -v shasum >/dev/null; then
    sha256_check() { shasum -a 256 -c "$1"; }
else
    die "neither sha256sum nor shasum is installed"
fi
[ -f "$key" ] || die "secret key $key not found"

start_dir=$(pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"

echo "==> Checking that $tag is an unsigned pre-release"
fetch "$api/releases/tags/$tag" >release.json || die "release $tag not found"
grep -Eq '"prerelease": *true' release.json || die "release $tag is not a pre-release (already published?)"
! grep -Eq '"name": *"SHA256SUMS.minisig"' release.json || die "release $tag is already signed"
# The release's own "id" is the first one in the JSON (before author and assets).
release_id=$(grep -Eo '"id": *[0-9]+' release.json | head -n 1 | grep -Eo '[0-9]+$')
[ -n "$release_id" ] || die "cannot read the release ID"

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

echo
cat SHA256SUMS
echo
printf 'Sign uptime-kinomi %s? [y/N] ' "$version"
read -r answer
[ "$answer" = y ] || [ "$answer" = Y ] || die "aborted"

minisign -S -s "$key" -m SHA256SUMS -x SHA256SUMS.minisig \
    -t "uptime-kinomi $version" \
    -c "signature of uptime-kinomi $version release checksums"

echo "==> Checking the signature against keys/"
verified=false
for pub in "$keys_dir/uptime-kinomi-primary.pub" "$keys_dir/uptime-kinomi-backup.pub"; do
    comment=$(minisign -V -m SHA256SUMS -x SHA256SUMS.minisig -p "$pub" -Q 2>/dev/null) || continue
    [ "$comment" = "uptime-kinomi $version" ] || die "unexpected trusted comment: $comment"
    verified=true
done
$verified || die "the signature does not verify with keys/ (wrong secret key?)"

if [ -z "${GITHUB_TOKEN:-}" ]; then
    cp SHA256SUMS.minisig "$start_dir/SHA256SUMS.minisig"
    cat <<EOT

Signed. GITHUB_TOKEN is not set, so publish it yourself:
  1. Open https://github.com/$repo/releases/edit/$tag
  2. Attach $start_dir/SHA256SUMS.minisig
  3. Untick "Set as a pre-release", tick "Set as the latest release",
     then "Update release".
(Or paste the signature below to whoever publishes the release.)

EOT
    cat SHA256SUMS.minisig
    exit 0
fi

# The token goes to curl in a file, not on its command line (which every
# local user can see in ps).
(umask 077 && printf 'Authorization: Bearer %s\n' "$GITHUB_TOKEN" > auth-header)

echo "==> Uploading signature"
fetch -X POST \
    -H @auth-header \
    -H "Accept: application/vnd.github+json" \
    -H "Content-Type: application/octet-stream" \
    --data-binary @SHA256SUMS.minisig \
    "https://uploads.github.com/repos/$repo/releases/$release_id/assets?name=SHA256SUMS.minisig" >/dev/null

echo "==> Publishing $tag as the latest release"
fetch -X PATCH \
    -H @auth-header \
    -H "Accept: application/vnd.github+json" \
    -d '{"prerelease": false, "make_latest": "true"}' \
    "$api/releases/$release_id" >/dev/null

echo "Published: https://github.com/$repo/releases/tag/$tag"
