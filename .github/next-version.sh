#!/usr/bin/env bash
# Usage: next-version.sh BASE < tags
#
# BASE is the version in Cargo.toml; stdin lists the existing tags, one per line.
# Prints BASE if its major.minor line has no tag at or above it yet, otherwise
# the patch version after the newest tag in that line.
set -euo pipefail

if [[ ! $1 =~ ^([0-9]+\.[0-9]+)\.([0-9]+)$ ]]; then
  echo "version in Cargo.toml must look like 1.2.3, got: $1" >&2
  exit 1
fi
line=${BASH_REMATCH[1]}
patch=${BASH_REMATCH[2]}

while read -r tag; do
  if [[ $tag =~ ^v([0-9]+\.[0-9]+)\.([0-9]+)$ && ${BASH_REMATCH[1]} == "$line" ]] &&
    ((BASH_REMATCH[2] >= patch)); then
    patch=$((BASH_REMATCH[2] + 1))
  fi
done

echo "$line.$patch"
