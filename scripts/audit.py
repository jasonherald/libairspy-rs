"""Check Cargo.lock and emit only advisory IDs and affected packages for Monday."""

import json
import os
import re
import subprocess
import sys
from pathlib import Path


def audit():
    scanner = Path(os.environ["RUNNER_TEMP"]) / "cargo-audit"
    result = subprocess.run(
        [str(scanner), "audit", "--json", "--file", "Cargo.lock"],
        stdout=subprocess.PIPE,
        text=True,
        check=False,
    )
    # cargo-audit 0.23 returns 1 with a report for vulnerabilities, 2 on error.
    if result.returncode not in (0, 1):
        result.check_returncode()
    report = json.loads(result.stdout)
    vulnerabilities = report["vulnerabilities"]
    findings = vulnerabilities["list"]
    warnings = report["warnings"]
    if (
        not isinstance(findings, list)
        or vulnerabilities["count"] != len(findings)
        or vulnerabilities["found"] is not bool(findings)
        or result.returncode != int(bool(findings))
        or not all(isinstance(group, list) for group in warnings.values())
    ):
        raise ValueError("Inconsistent cargo-audit results")
    return findings, warnings


def record(issues, finding, kind, level):
    package = finding["package"]
    affected = f"{kind} in {package['name']} {package['version']}"
    message = affected
    if kind != "yanked":
        advisory = finding["advisory"]
        identifier = advisory["id"]
        if not re.fullmatch(r"RUSTSEC-[0-9]{4}-[0-9]{4}", identifier):
            raise ValueError("Invalid RustSec advisory ID")
        issues.setdefault(identifier, []).append(affected)
        message += (
            f" — {advisory['title']} (https://rustsec.org/advisories/{identifier}.html)"
        )

    # Keep advisory text inside a single GitHub Actions annotation.
    safe = " ".join(message.split()).replace("%", "%25")
    print(f"::{level} file=Cargo.lock::{safe}")


def scan():
    vulnerabilities, warnings = audit()
    weekly = os.environ["GITHUB_EVENT_NAME"] == "schedule"
    issues = {}
    for finding in vulnerabilities:
        record(issues, finding, "vulnerability", "warning" if weekly else "error")
    for kind, entries in warnings.items():
        for warning in entries:
            record(issues, warning, kind, "warning")

    count = sum(map(len, warnings.values()))
    print(f"{len(vulnerabilities)} vulnerabilities, {count} warnings")
    if weekly:
        with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as output:
            print(f"advisories={json.dumps(issues)}", file=output)
    elif vulnerabilities:
        sys.exit(1)


if __name__ == "__main__":
    scan()
