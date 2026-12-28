#!/usr/bin/env bash
# Run the capture test that writes to a block device, on a loop device
# over a scratch file. Opening a block device takes root. Cargo builds
# as the calling user and starts only the test binary through sudo.
#
# An argument names another test. CI passes one that does not exist, to
# check that the script fails when no capture ran.
set -euo pipefail

name=${1:-capture::tests::named::a_named_block_device_takes_a_capture_and_stays_a_device}
image=$(mktemp)
device=
detach() {
    if [[ -n "$device" ]]; then
        sudo losetup --detach "$device" || echo "Could not detach $device" >&2
    fi
    rm -f "$image"
}
trap detach EXIT

truncate -s 1M "$image"
device=$(sudo losetup --find --show "$image")

# Cargo reads the runner of the host's own target from this variable.
host=$(rustc -vV | sed -n 's/^host: //p')
runner="CARGO_TARGET_$(tr 'a-z-' 'A-Z_' <<<"$host")_RUNNER"
env "$runner=sudo env AIRSPY_RX_TEST_BLOCK_DEVICE=$device" \
    cargo test -p airspy-tools --bin airspy_rx --locked -- --exact "$name"

# The test passes without a device, and Cargo passes when no test has
# that name. Only a capture leaves samples at the start of the file.
if cmp -s -n 4 "$image" /dev/zero; then
    echo "The block-device capture test wrote nothing to $device" >&2
    exit 1
else
    # A cmp error must fail the check too. Only 1 means a difference.
    test "$?" -eq 1
fi
