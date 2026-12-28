#!/usr/bin/env bash
# Scan Cargo.lock with the cargo-audit named by the first argument, and
# hand each run's exit status and report to scripts/audit.py.
#
# cargo-audit fetches the RustSec advisory database and updates the
# crates.io index before it reads Cargo.lock, and with --json it prints
# nothing while it does. A fetch that stalled held the job until GitHub
# cancelled it at the job's limit, with nothing in the log to say why
# (#291). So each run gets a time limit, where it normally takes a few
# seconds, and a scan that did not finish is run again after a pause.
#
# The exit status is that of scripts/audit.py for the scan that finished,
# or 2 if none did. scripts/test_audit_scan.sh sets the two variables.
set -euo pipefail

scanner=$1
attempts=3
limit=${AUDIT_SCAN_LIMIT:-90}
pause=${AUDIT_SCAN_PAUSE:-10}
report=$(mktemp)
trap 'rm -f "$report"' EXIT

for ((attempt = 1; attempt <= attempts; attempt++)); do
    status=0
    timeout --kill-after=5 "$limit" "$scanner" audit --json --file Cargo.lock \
        > "$report" || status=$?
    outcome=0
    python3 -I "$(dirname "$0")/audit.py" "$status" < "$report" || outcome=$?
    # 75 asks for another run. Any other status is the result of the scan.
    if ((outcome != 75)); then
        exit "$outcome"
    fi
    echo "::warning::cargo-audit did not finish (attempt $attempt of $attempts)"
    if ((attempt < attempts)); then
        sleep $((pause * attempt))
    fi
done
echo "::error::cargo-audit did not finish in $attempts attempts, so Cargo.lock was" \
    "not checked. Before it reads Cargo.lock it fetches the RustSec advisory" \
    "database and updates the crates.io index."
exit 2
