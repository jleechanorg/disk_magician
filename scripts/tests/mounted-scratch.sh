#!/usr/bin/env bash
# Give each CI suite a new disposable filesystem with a real mount boundary.
set -euo pipefail
volume=$(mktemp -d "${RUNNER_TEMP:?}/scratch.XXXXXXXX")
case $(uname -s) in
  Linux)
    sudo apt-get -qq update
    sudo apt-get -qq install -y fsverity
    image=$(mktemp "${RUNNER_TEMP:?}/diskm-image.XXXXXXXX")
    test -f "$image" && test ! -s "$image" || exit 1
    truncate -s 14G "$image"
    mkfs.ext4 -q -m 0 -O verity "$image"
    sudo mount -o loop "$image" "$volume"
    trap 'sudo umount "$volume"' EXIT
    sudo chown "$(id -u):$(id -g)" "$volume"
    ;;
  Darwin)
    image="$volume.sparseimage"
    hdiutil create -quiet -size 14g -type SPARSE -fs APFS -volname DiskmTest "$volume.sparseimage"
    hdiutil attach -quiet -nobrowse -mountpoint "$volume" "$volume.sparseimage"
    detach_fixture() {
      for delay in 1 2 4 8; do
        sleep "$delay"
        if hdiutil detach "$volume"; then return 0; fi
      done
      return 1
    }
    trap detach_fixture EXIT
    ;;
esac
export TEST_BACKING_IMAGE="$image"
export OUTPUT_ROOT="$(cd "$volume" && pwd -P)"
cargo test --release --locked --no-fail-fast -- --test-threads=1
