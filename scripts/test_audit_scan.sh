#!/usr/bin/env bash
# Run scripts/audit_scan.sh on stand-ins for cargo-audit: one that
# finishes, one that finds something, one that stalls, one that ends
# without a report, one that finishes on its second run and one whose
# report contradicts its exit status. No network, and about five seconds.
set -euo pipefail

cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

clean='{"vulnerabilities": {"found": false, "count": 0, "list": []}, "warnings": {}}'
found='{"vulnerabilities": {"found": true, "count": 1, "list": [{"advisory":
  {"id": "RUSTSEC-2026-0543", "title": "example"}, "package": {"name": "example",
  "version": "1.0.0"}}]}, "warnings": {}}'

# Each stand-in counts its runs and refuses any other command line.
stand_in() { # name, what it does
    {
        echo '#!/usr/bin/env bash'
        echo "echo run >> '$work/runs'"
        echo '[[ "$*" == "audit --json --file Cargo.lock" ]] || exit 64'
        echo "$2"
    } > "$work/$1"
    chmod 700 "$work/$1"
}
stand_in clean "echo '$clean'"
stand_in found "echo '$found'; exit 1"
# What a stalled scan has written so far looks like a clean report.
stand_in stall "echo \$\$ >> '$work/pids'; echo '$clean'; exec sleep 60"
# cargo-audit 0.23 without a route to the advisory database.
stand_in no_fetch "echo \"error: couldn't fetch advisory database\" >&2; exit 1"
# The first run stalls after it has written a finding. The second finishes.
stand_in second "[[ \$(wc -l < '$work/runs') -ge 2 ]] || {
    echo '$found'
    exec sleep 60
}
echo '$clean'"
stand_in contradiction "echo '$found'"

checks=0
failed=0
check() { # stand-in, event, exit status, runs, then lines that the output has
    local name=$1 event=$2 status=$3 runs=$4 got=0 output line
    shift 4
    : > "$work/runs"
    : > "$work/output"
    output=$(AUDIT_SCAN_LIMIT=1 AUDIT_SCAN_PAUSE=0 GITHUB_EVENT_NAME=$event \
        GITHUB_OUTPUT=$work/output \
        bash scripts/audit_scan.sh "$work/$name" 2>&1) || got=$?
    checks=$((checks + 1))
    if [[ $got != "$status" || $(wc -l < "$work/runs") != "$runs" ]]; then
        echo "FAIL $name ($event): status $got after $(wc -l < "$work/runs") runs," \
            "expected $status after $runs"
        failed=$((failed + 1))
    fi
    for line in "$@"; do
        if ! grep -qxF -- "$line" <<< "$output"; then
            echo "FAIL $name ($event): no line '$line' in:"
            echo "    ${output//$'\n'/$'\n'    }"
            failed=$((failed + 1))
        fi
    done
    last=$output
}
weekly() { # the advisories that the run handed to the weekly report
    checks=$((checks + 1))
    if [[ $(< "$work/output") != "$1" ]]; then
        echo "FAIL weekly output '$(< "$work/output")', expected '$1'"
        failed=$((failed + 1))
    fi
}

check clean pull_request 0 1 "0 vulnerabilities, 0 warnings"
check clean schedule 0 1
weekly 'advisories={}'

check found pull_request 1 1 "1 vulnerabilities, 0 warnings"
check found schedule 0 1
weekly 'advisories={"RUSTSEC-2026-0543": ["vulnerability in example 1.0.0"]}'

unfinished="::error::cargo-audit did not finish in 3 attempts, so Cargo.lock was\
 not checked. Before it reads Cargo.lock it fetches the RustSec advisory database\
 and updates the crates.io index."
: > "$work/pids"
check stall schedule 2 3 \
    "cargo-audit ended with exit status 124 and no report" \
    "::warning::cargo-audit did not finish (attempt 1 of 3)" \
    "::warning::cargo-audit did not finish (attempt 3 of 3)" \
    "$unfinished"
weekly ''
checks=$((checks + 1))
while read -r pid; do
    if kill -0 "$pid" 2> /dev/null; then
        echo "FAIL stall: run $pid is still there"
        failed=$((failed + 1))
    fi
done < "$work/pids"
if [[ $(wc -l < "$work/pids") != 3 ]]; then
    echo "FAIL stall: $(wc -l < "$work/pids") runs started, expected 3"
    failed=$((failed + 1))
fi

check no_fetch pull_request 2 3 \
    "error: couldn't fetch advisory database" \
    "cargo-audit ended with exit status 1 and no report" \
    "$unfinished"

# Only the report of the run that finished counts.
check second pull_request 0 2 \
    "cargo-audit ended with exit status 124 and no report" \
    "::warning::cargo-audit did not finish (attempt 1 of 3)" \
    "0 vulnerabilities, 0 warnings"
checks=$((checks + 1))
if grep -q "attempt 2 of 3\|::error::" <<< "$last"; then
    echo "FAIL second: a finished scan was reported as unfinished"
    failed=$((failed + 1))
fi

# An error at once, with no second run: the scan finished.
check contradiction schedule 1 1 "ValueError: Inconsistent cargo-audit results"
weekly ''

if ((failed)); then
    echo "audit scan: $failed failures in $checks checks"
    exit 1
fi
echo "audit scan: $checks checks passed"
