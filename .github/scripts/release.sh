#!/usr/bin/env bash
# Decide and prepare the release for a tested push to main.
#
# Runs in the CI `release` job from a full clone checked out at $GITHUB_SHA.
# Writes `tag=vX.Y.Z` to $GITHUB_OUTPUT when a release must be started.
#
#   manual bump  The push raised workspace.package.version above every release:
#                tag the tested commit as is.
#   auto patch   Otherwise build a detached commit on top of the tested commit with
#                the next patch version in Cargo.toml and Cargo.lock, and push only
#                the tag. Nothing is written to main, so branch protection with
#                required status checks does not get in the way. The version in
#                main's Cargo.toml is the floor; tags carry the real release number.
#
# Inputs: BEFORE (github.event.before), GITHUB_SHA, GH_TOKEN, GITHUB_OUTPUT (optional).
set -euo pipefail

: "${GITHUB_SHA:?}"
BEFORE="${BEFORE:-}"
OUT="${GITHUB_OUTPUT:-/dev/null}"
BRANCH="${RELEASE_BRANCH:-main}"
STABLE='^v[0-9]+\.[0-9]+\.[0-9]+$'

version_at() {
  git show "$1:Cargo.toml" | python3 -c 'import sys, tomllib; print(tomllib.load(sys.stdin.buffer)["workspace"]["package"]["version"])'
}
notice() { echo "::notice::$*"; }

git fetch --quiet --tags origin "$BRANCH"

# Only the newest tested commit releases; it includes every earlier commit.
# This also keeps a stale run from tagging old code with a newer version.
if [[ "$(git rev-parse "origin/$BRANCH")" != "$GITHUB_SHA" ]]; then
  notice "$BRANCH moved past $GITHUB_SHA; the run for the newer commit will release it."
  exit 0
fi

# A rerun of a run that already tagged this commit: finish that release
# instead of cutting another one.
existing=$(git tag -l 'v*' --points-at "$GITHUB_SHA" | head -n1)
if [[ -z "$existing" ]]; then
  for t in $(git tag -l 'v*' --contains "$GITHUB_SHA"); do
    if [[ "$(git rev-parse "$t^{commit}^" 2>/dev/null)" == "$GITHUB_SHA" ]]; then existing=$t; break; fi
  done
fi
if [[ -n "$existing" ]]; then
  if gh release view "$existing" >/dev/null 2>&1; then
    notice "$GITHUB_SHA is already released as $existing."
  elif [[ -n "$(gh run list --workflow release.yml --branch "$existing" --limit 1 --json databaseId --jq '.[].databaseId')" ]]; then
    notice "$existing was tagged and its Release run exists; rerun that run if it failed."
  else
    echo "$existing was tagged but never started: starting it"
    echo "tag=$existing" >> "$OUT"
  fi
  exit 0
fi

current=$(version_at "$GITHUB_SHA")
highest=$( { echo "v$current"; git tag -l 'v*' | grep -E "$STABLE" || true; } | sort -V | tail -n1)
highest=${highest#v}

# A manual bump: the push changed the version and it is new.
if [[ -n "$BEFORE" && ! "$BEFORE" =~ ^0+$ ]] && git cat-file -e "$BEFORE^{commit}" 2>/dev/null; then
  previous=$(version_at "$BEFORE")
  if [[ "$current" != "$previous" ]]; then
    tag="v$current"
    if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
      notice "Version changed to $current but $tag already exists; releasing the next patch instead."
    elif [[ "$current" != *-* && "$highest" != "$current" ]]; then
      notice "Version changed to $current but it is below the latest release $highest; releasing the next patch instead."
    else
      echo "Manual version change $previous -> $current: releasing $tag"
      git push origin "$GITHUB_SHA:refs/tags/$tag"
      echo "tag=$tag" >> "$OUT"
      exit 0
    fi
  fi
fi

if [[ "$current" == *-* ]]; then
  notice "Version $current is a prerelease; change it manually to release."
  exit 0
fi

# Next patch after the highest of Cargo.toml and every stable vX.Y.Z tag.
IFS=. read -r major minor patch <<< "$highest"
next="$major.$minor.$((patch + 1))"
tag="v$next"
echo "Cargo.toml $current, highest release $highest: releasing $next"

# Rewrite the workspace version, then let cargo update workspace entries in Cargo.lock.
python3 - "$next" <<'PY'
import re, sys
path, new = "Cargo.toml", sys.argv[1]
text = open(path).read()
head, sep, rest = text.partition("[workspace.package]")
assert sep, "no [workspace.package] table"
rest, n = re.subn(r'(?m)^(version\s*=\s*)"[^"]*"', lambda m: f'{m.group(1)}"{new}"', rest, count=1)
assert n == 1, "no workspace version"
open(path, "w").write(head + sep + rest)
PY
# Not --offline: a fresh runner has no registry or git dependency cache.
# --workspace only moves the workspace members; every other entry stays locked.
cargo update --workspace
cargo metadata --locked --format-version 1 > /dev/null
[[ "$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml","rb"))["workspace"]["package"]["version"])')" == "$next" ]]

# A commit that only exists under the tag, on top of the tested commit.
git config user.name "github-actions[bot]"
git config user.email "41898282+github-actions[bot]@users.noreply.github.com"
git add Cargo.toml Cargo.lock
git commit --quiet -m "Release $tag" -m "Automatic patch release of the tested commit $GITHUB_SHA."

# Never forced: an existing tag fails the push instead of moving.
git push origin "HEAD:refs/tags/$tag"
echo "tag=$tag" >> "$OUT"
