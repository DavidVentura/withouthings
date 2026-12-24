#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"

REF="${1:-HEAD}"
COMMIT="$(git rev-parse --verify "$REF^{commit}")"
OUT="$PWD/release"
IMAGE=withoutings-build

mkdir -p "$OUT"

git archive "$COMMIT" Dockerfile rust-toolchain.toml | docker build -t "$IMAGE" -

git archive "$COMMIT" | docker run --rm -i \
  --user "$(id -u):$(id -g)" \
  -v "$OUT:/out" \
  "$IMAGE" \
  bash -euc '
    tar -x
    ./gradlew --no-daemon :app:assembleRelease < /dev/null
    cp app/build/outputs/apk/release/app-release-unsigned.apk /out/
  '

sha256sum "$OUT/app-release-unsigned.apk"
