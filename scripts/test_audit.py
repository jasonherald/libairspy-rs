"""Exercise cargo-audit results and weekly reporting without contacting GitHub."""

import io
import json
import os
import re
import runpy
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

import audit

ID = "RUSTSEC-2026-0543"


def load_workflow():
    # Actions converts the workflow with the runner's yq. Local discovery
    # can use PyYAML directly without starting a subprocess.
    if os.environ.get("RUNNER_TEMP"):
        path = Path(os.environ["RUNNER_TEMP"]) / "workflow.json"
        return json.loads(path.read_text(encoding="utf-8"))
    import yaml

    return yaml.safe_load(Path(".github/workflows/audit.yml").read_bytes())


WORKFLOW = load_workflow()


def finding(version="0.4.45"):
    return {
        "advisory": {"id": ID, "title": "chrono is unmaintained"},
        "package": {"name": "chrono", "version": version},
    }


def result(vulnerabilities=None, **warnings):
    items = vulnerabilities or []
    report = {
        "vulnerabilities": {"found": bool(items), "count": len(items), "list": items},
        "warnings": warnings,
    }
    return int(bool(items)), io.StringIO(json.dumps(report))


class AuditTests(unittest.TestCase):
    def setUp(self):
        directory = self.enterContext(tempfile.TemporaryDirectory())
        self.output = Path(directory) / "output"
        self.log = self.enterContext(redirect_stdout(io.StringIO()))
        self.enterContext(
            patch.dict(
                os.environ,
                {
                    "GITHUB_REPOSITORY": "owner/project",
                    "GITHUB_EVENT_NAME": "schedule",
                    "GITHUB_OUTPUT": str(self.output),
                },
                clear=True,
            )
        )

    def weekly(self, response):
        audit.scan(*response)
        (line,) = self.output.read_text(encoding="utf-8").splitlines()
        name, _, value = line.partition("=")
        self.assertEqual(name, "advisories")
        return json.loads(value)

    def test_clean_lockfile(self):
        self.assertEqual(self.weekly(result()), {})
        self.assertIn("0 vulnerabilities, 0 warnings", self.log.getvalue())

    def test_push_and_pr_fail_on_vulnerabilities_only(self):
        for event in ("push", "pull_request"):
            with self.subTest(event=event):
                os.environ["GITHUB_EVENT_NAME"] = event
                audit.scan(*result(unmaintained=[finding()]))
                self.assertIn(
                    "::warning file=Cargo.lock::unmaintained", self.log.getvalue()
                )
                with self.assertRaises(SystemExit) as error:
                    audit.scan(*result([finding()]))
                self.assertEqual(error.exception.code, 1)
                self.assertIn(
                    "::error file=Cargo.lock::vulnerability", self.log.getvalue()
                )
                self.assertFalse(self.output.exists())

    def test_scan_errors_cannot_pass_as_weekly_findings(self):
        for response in (
            (1, result()[1]),
            (0, result([finding()])[1]),
        ):
            with self.subTest(response=response), self.assertRaises(ValueError):
                audit.scan(*response)
        self.assertFalse(self.output.exists())

    def test_a_scan_that_did_not_finish_asks_for_another_run(self):
        # cargo-audit ends with status 1 and no report if it cannot fetch
        # the advisory database, and with the same status for a finding.
        # timeout(1) ends a stalled scan with 124, or 137 after a kill,
        # whatever the scan has written by then.
        clean = result()[1].getvalue()
        found = result([finding()])[1].getvalue()
        for status, report in (
            (124, clean),
            (137, clean[:20]),
            (2, found),
            (101, ""),
            (1, ""),
            (0, ""),
            (1, "error: couldn't fetch advisory database"),
            (1, found[:-1]),
        ):
            for event in ("schedule", "push", "pull_request"):
                os.environ["GITHUB_EVENT_NAME"] = event
                with self.subTest(status=status, report=report, event=event):
                    with self.assertRaises(SystemExit) as error:
                        audit.scan(status, io.StringIO(report))
                    self.assertEqual(error.exception.code, audit.UNFINISHED)
        self.assertNotIn(audit.UNFINISHED, (0, 1))
        self.assertFalse(self.output.exists())
        log = self.log.getvalue()
        self.assertIn("cargo-audit ended with exit status 124 and no report", log)
        self.assertNotIn("::", log)

    def test_yanked_packages_warn_without_an_issue(self):
        yanked = {"package": {"name": "example", "version": "1.0.0"}}
        self.assertEqual(self.weekly(result(yanked=[yanked])), {})
        self.assertIn("::warning file=Cargo.lock::yanked", self.log.getvalue())

    def test_weekly_groups_packages_by_advisory(self):
        issues = self.weekly(result([finding(), finding("0.4.44")]))
        self.assertEqual(
            issues,
            {ID: ["vulnerability in chrono 0.4.45", "vulnerability in chrono 0.4.44"]},
        )

    def test_advisory_text_cannot_create_an_annotation_or_reach_the_writer(self):
        entry = finding()
        entry["advisory"]["title"] = "title%0A\n::error::example"
        issues = self.weekly(result(unmaintained=[entry]))
        self.assertEqual(issues, {ID: ["unmaintained in chrono 0.4.45"]})
        self.assertIn("title%250A ::error::example", self.log.getvalue())
        self.assertNotIn("\n::error::", self.log.getvalue())


class ReporterTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # Test the exact inline step. Only the read-only job checks out code.
        directory = cls.enterClassContext(tempfile.TemporaryDirectory())
        cls.reporter = Path(directory) / "report.py"
        cls.reporter.write_text(
            WORKFLOW["jobs"]["report"]["steps"][0]["run"], encoding="utf-8"
        )

    def setUp(self):
        self.enterContext(redirect_stdout(io.StringIO()))
        self.enterContext(
            patch.dict(
                os.environ,
                {
                    "GITHUB_REPOSITORY": "owner/project",
                    "GITHUB_EVENT_NAME": "schedule",
                    "GITHUB_REF": "refs/heads/main",
                    "ADVISORIES": json.dumps({ID: ["unmaintained in chrono 0.4.45"]}),
                },
                clear=True,
            )
        )
        self.lookup = self.enterContext(
            patch("subprocess.check_output", return_value="")
        )
        self.create = self.enterContext(patch("subprocess.run"))

    def test_create_only_title_and_body(self):
        runpy.run_path(str(self.reporter))
        self.create.assert_called_once()
        command = self.create.call_args
        self.assertEqual(
            command.args[0],
            [
                "gh",
                "api",
                "repos/owner/project/issues",
                "--method",
                "POST",
                "--input",
                "-",
                "--silent",
            ],
        )
        self.assertTrue(command.kwargs["check"])
        issue = json.loads(command.kwargs["input"])
        self.assertEqual(set(issue), {"title", "body"})
        self.assertEqual(issue["title"], f"{ID}: unmaintained in chrono 0.4.45")
        self.assertIn(f"https://rustsec.org/advisories/{ID}.html", issue["body"])

    def test_suppresses_existing_titles_across_all_pages(self):
        self.lookup.return_value = (
            json.dumps(["github-actions[bot]", "NONE", f"{ID}: title"]) + "\n"
        )
        runpy.run_path(str(self.reporter))
        command = self.lookup.call_args.args[0]
        self.assertEqual(
            command,
            [
                "gh",
                "api",
                "--paginate",
                "repos/owner/project/issues?state=all&per_page=100",
                "--jq",
                ".[] | [.user.login, .author_association, .title] | @json",
            ],
        )
        self.create.assert_not_called()

    def test_only_trusted_titles_can_suppress_a_report(self):
        title = "Fix rustsec-2026-0543 (#27)"
        self.lookup.return_value = json.dumps(["public", "NONE", title])
        runpy.run_path(str(self.reporter))
        self.create.assert_called_once()
        self.create.reset_mock()
        self.lookup.return_value = json.dumps(["owner", "OWNER", title])
        runpy.run_path(str(self.reporter))
        self.create.assert_not_called()

    def test_stop_before_creating_an_unexpected_batch(self):
        os.environ["ADVISORIES"] = json.dumps(
            {f"RUSTSEC-2026-{n:04}": ["notice in demo 1.0.0"] for n in range(11)}
        )
        with self.assertRaises(SystemExit):
            runpy.run_path(str(self.reporter))
        self.create.assert_not_called()

    def test_only_schedule_on_main_can_publish(self):
        for event, ref in (
            ("push", "main"),
            ("pull_request", "main"),
            ("schedule", "other"),
        ):
            os.environ.update(GITHUB_EVENT_NAME=event, GITHUB_REF=f"refs/heads/{ref}")
            with self.assertRaises(SystemExit):
                runpy.run_path(str(self.reporter))
        self.lookup.assert_not_called()
        self.create.assert_not_called()

    def test_reject_entire_invalid_batch_before_any_request(self):
        for invalid in (
            {"RUSTSEC-2026-0002": {"assignees": ["other"]}},
            {"RUSTSEC-2026-0002": ["notice in crate 1.0.0\n@someone"]},
            {"RUSTSEC-2026-0002": ["notice in $(cmd) 1.0.0"]},
            {"invalid": ["notice in crate 1.0.0"]},
        ):
            os.environ["ADVISORIES"] = json.dumps(
                {ID: ["notice in ok 1.0.0"], **invalid}
            )
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                runpy.run_path(str(self.reporter))
        self.lookup.assert_not_called()
        self.create.assert_not_called()

    def test_github_errors_fail_reporting(self):
        error = RuntimeError(1, "gh")
        self.lookup.side_effect = error
        with self.assertRaises(RuntimeError):
            runpy.run_path(str(self.reporter))
        self.create.assert_not_called()
        self.lookup.side_effect = None
        self.create.side_effect = error
        with self.assertRaises(RuntimeError):
            runpy.run_path(str(self.reporter))


class WorkflowTests(unittest.TestCase):
    def test_permissions_and_scheduled_job(self):
        self.assertEqual(WORKFLOW["permissions"], {})
        jobs = WORKFLOW["jobs"]
        self.assertEqual(set(jobs), {"audit", "report"})
        self.assertEqual(jobs["audit"]["permissions"], {"contents": "read"})
        self.assertNotIn("token", json.dumps(jobs["audit"]).lower())
        writer = jobs["report"]
        self.assertEqual(writer["permissions"], {"issues": "write"})
        self.assertEqual(writer["needs"], "audit")
        self.assertTrue(
            writer["if"].startswith(
                "github.event_name == 'schedule' && github.ref == 'refs/heads/main' &&"
            )
        )
        (step,) = writer["steps"]
        self.assertNotIn("uses", step)
        self.assertNotIn("${{", step["run"])
        self.assertEqual(step["shell"], "python3 -I {0}")

    def test_trigger_and_concurrency_isolation(self):
        self.assertEqual(
            WORKFLOW["on"],
            {
                "push": {"branches": ["main"]},
                "pull_request": {"branches": ["main"]},
                "schedule": [{"cron": "0 6 * * 1"}],
            },
        )
        group = WORKFLOW["concurrency"]["group"]
        self.assertIn("${{ github.event_name }}", group)
        self.assertIn("${{ github.ref }}", group)

    def test_verify_before_extracting_and_running_the_scanner(self):
        job = WORKFLOW["jobs"]["audit"]
        self.assertEqual(job["name"], "Dependency Audit")
        (scan,) = (step for step in job["steps"] if step.get("id") == "scan")
        self.assertEqual(scan["shell"], "bash")
        script = scan["run"]
        self.assertRegex(script, r"digest=[a-f0-9]{64}\n")
        self.assertLess(script.index("sha256sum --check -"), script.index("tar -x"))
        self.assertLess(
            script.index("tar -x"), script.index('"$dir/cargo-audit" audit')
        )
        # Only scripts/audit_scan.sh runs the scan, under its time limit.
        self.assertTrue(
            script.rstrip().endswith('bash scripts/audit_scan.sh "$dir/cargo-audit"')
        )
        self.assertNotIn("--json", script)

    def test_no_stalled_download_or_scan_can_use_up_the_job(self):
        # GitHub cancels a job at its limit, and a cancelled job says
        # nothing about what stalled (#291).
        job = WORKFLOW["jobs"]["audit"]
        (scan,) = (step for step in job["steps"] if step.get("id") == "scan")
        (download,) = re.findall(r"^curl (?:.*\\\n)*.*$", scan["run"], re.MULTILINE)
        self.assertIn("--connect-timeout ", download)
        one = int(re.search(r"--max-time (\d+)", download)[1])
        start = int(re.search(r"--retry-max-time (\d+)", download)[1])

        script = Path("scripts/audit_scan.sh").read_text(encoding="utf-8")
        attempts = int(re.search(r"^attempts=(\d+)$", script, re.MULTILINE)[1])
        limit = int(
            re.search(r"^limit=\$\{AUDIT_SCAN_LIMIT:-(\d+)\}$", script, re.M)[1]
        )
        pause = int(
            re.search(r"^pause=\$\{AUDIT_SCAN_PAUSE:-(\d+)\}$", script, re.M)[1]
        )
        kill = int(re.search(r"timeout --kill-after=(\d+) ", script)[1])
        self.assertIn(
            f'timeout --kill-after={kill} "$limit" "$scanner" '
            "audit --json --file Cargo.lock",
            script,
        )
        self.assertGreaterEqual(attempts, 2)
        # A pause comes between two runs, and none after the last.
        self.assertEqual(script.count("sleep"), 1)
        self.assertIn(
            "    if ((attempt < attempts)); then\n"
            "        sleep $((pause * attempt))\n",
            script,
        )
        pauses = sum(pause * attempt for attempt in range(1, attempts))
        worst = start + one + attempts * (limit + kill) + pauses
        # A minute is left for the checkout, the tests and the report.
        self.assertLessEqual(worst + 60, job["timeout-minutes"] * 60)
        # The job runs the script with the limits that it states.
        self.assertNotIn("AUDIT_SCAN_", json.dumps(WORKFLOW))

    def test_the_scan_script_runs_again_only_for_an_unfinished_scan(self):
        script = Path("scripts/audit_scan.sh").read_text(encoding="utf-8")
        self.assertIn(f"((outcome != {audit.UNFINISHED}))", script)
        (test,) = (
            step
            for step in WORKFLOW["jobs"]["audit"]["steps"]
            if step.get("name") == "Test audit policy and weekly reporting"
        )
        # The script's own test runs it on stand-ins for cargo-audit.
        self.assertIn("bash scripts/test_audit_scan.sh", test["run"])


if __name__ == "__main__":
    unittest.main()
