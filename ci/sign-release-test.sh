#!/usr/bin/env bash
# Self-test for ci/sign-release.sh with a stand-in cosign: no network, no signing identity.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/sign-release.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
dir="$work/artifacts"
export GITHUB_REPOSITORY=owner/repo
export VERIFY_ARGS="$work/verify-args"
export PATH="$work/bin:$PATH"

mkdir "$work/bin"
cat > "$work/bin/cosign" <<'STUB'
#!/usr/bin/env bash
# The bundle is the blob's digest. FAIL_sign / FAIL_verify name a blob on which that verb fails.
verb=${1%-blob} blob=${!#}
[ "$verb" != verify ] || echo "$*" >> "$VERIFY_ARGS"
while [ "$1" != --bundle ]; do shift; done
fail=FAIL_$verb
[ "${!fail:-}" != "$blob" ] || exit 1
case $verb in
  sign) sha256sum "$blob" > "$2" ;;
  verify) sha256sum --check --status "$2" ;;
esac
STUB
chmod +x "$work/bin/cosign"

archives=(a.tar.gz b.tar.gz c.zip)
fresh() {
  rm -rf "$dir"
  mkdir "$dir"
  for a in "${archives[@]}"; do echo "$a" > "$dir/$a"; done
}
run() { "$script" "$dir" "${archives[@]}" > "$work/log" 2>&1; }
checksums_match() { (cd "$dir" && sha256sum --check --status SHA256SUMS); }
nothing_written() { [ -z "$(find "$dir" -name '*.sigstore.json' -o -name SHA256SUMS)" ]; }
die() { echo "FAIL: $*" >&2; cat "$work/log" >&2; exit 1; }

fresh
run || die "complete set rejected"
checksums_match || die "checksums do not match"
identity='^https://github\.com/owner/repo/\.github/workflows/release\.yml@refs/tags/v'
issuer=https://token.actions.githubusercontent.com
for a in "${archives[@]}"; do
  grep -qxF -- "verify-blob --bundle $a.sigstore.json --certificate-identity-regexp $identity --certificate-oidc-issuer $issuer $a" "$VERIFY_ARGS" \
    || die "$a: not verified against this repository's release workflow on a v* tag"
done
for a in "${archives[@]}"; do
  grep -q " $a\$" "$dir/SHA256SUMS" || die "no checksum for $a"
  [ -s "$dir/$a.sigstore.json" ] || die "no bundle for $a"
done
echo tampered >> "$dir/b.tar.gz"
! checksums_match || die "tampered archive passed the checksum"

fresh
rm "$dir/b.tar.gz"
! run || die "missing archive accepted"
nothing_written || die "missing archive: output was written"

fresh
: > "$dir/b.tar.gz"
! run || die "empty archive accepted"
nothing_written || die "empty archive: output was written"

fresh
echo extra > "$dir/extra.tar.gz"
! run || die "unlisted archive accepted"
nothing_written || die "unlisted archive: output was written"

fresh
! FAIL_sign=b.tar.gz run || die "signing failure ignored"
fresh
! FAIL_verify=b.tar.gz run || die "verification failure ignored"

echo "sign-release.sh self-test passed"
