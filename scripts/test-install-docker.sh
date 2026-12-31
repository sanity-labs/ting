#!/usr/bin/env bash
# Install a Ting release with the public curl installer inside a clean Linux
# container, then run `ting self-update` and report the versions.
#
# NOTE: Works only once `sanity-labs/ting` is public and has published releases
# containing `ting-installer.sh`.
#
# Usage: scripts/test-install-docker.sh [options]
#   --from TAG|latest   release to install first (default: latest), e.g. v0.2.4
#   --expect TAG|latest version that must be installed after self-update
#                       (default: latest; the tag is resolved from the public repo)
#   --platform P        docker platform, e.g. linux/amd64 (default: native)
#   --image IMAGE       base image (default: ubuntu:24.04)
#
# Upgrade test once two public releases exist:
#   scripts/test-install-docker.sh --from v0.2.4 --expect latest
# With --from latest the update step must report "up to date".
#
# Needs docker and network access. Runs in a throwaway container; nothing on
# the host is touched. Uses no credentials.
set -euo pipefail

from=latest
expect=latest
platform=
image=ubuntu:24.04
repo=sanity-labs/ting

while [[ $# -gt 0 ]]; do
  case "$1" in
    --from) from=${2:?--from needs a value}; shift 2 ;;
    --expect) expect=${2:?--expect needs a value}; shift 2 ;;
    --platform) platform=${2:?--platform needs a value}; shift 2 ;;
    --image) image=${2:?--image needs a value}; shift 2 ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

resolve_latest() {
  local url
  url=$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest")
  echo "${url##*/}"
}

if [[ "$expect" == latest ]]; then
  expect=$(resolve_latest)
fi
if [[ "$from" == latest ]]; then
  installer="https://github.com/$repo/releases/latest/download/ting-installer.sh"
else
  installer="https://github.com/$repo/releases/download/$from/ting-installer.sh"
fi

platform_args=()
if [[ -n "$platform" ]]; then
  platform_args=(--platform "$platform")
fi

echo "== image=$image platform=${platform:-native} from=$from expect=$expect"

docker run --rm ${platform_args[@]+"${platform_args[@]}"} \
  -e INSTALLER_URL="$installer" -e EXPECT_TAG="$expect" -e FROM="$from" \
  "$image" bash -euo pipefail -c '
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null
apt-get install -y -qq curl xz-utils ca-certificates >/dev/null
echo "arch: $(uname -m)"
curl --proto "=https" --tlsv1.2 -LsSf "$INSTALLER_URL" | sh
export PATH="$HOME/.local/bin:$PATH"
command -v ting
before=$(ting --version)
echo "installed: $before"
if [ "$FROM" != latest ] && ! printf "%s" "$before" | grep -q "${FROM#v}"; then
  echo "FAIL: installed version does not match requested $FROM" >&2; exit 1
fi
echo "-- self-update --check"
ting self-update --check
echo "-- self-update"
out=$(ting self-update 2>&1) && status=0 || status=$?
echo "$out"
[ "$status" -eq 0 ] || { echo "FAIL: self-update exited $status" >&2; exit 1; }
after=$(ting --version)
echo "after update: $after"
if ! printf "%s" "$after" | grep -q "${EXPECT_TAG#v}"; then
  echo "FAIL: expected $EXPECT_TAG after self-update, got: $after" >&2; exit 1
fi
if [ "$before" = "$after" ]; then
  printf "%s" "$out" | grep -q "up to date" || { echo "FAIL: same version but no \"up to date\" message" >&2; exit 1; }
fi
echo "OK: $before -> $after"
'
