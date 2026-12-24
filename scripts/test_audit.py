"""Exercise cargo-audit results and weekly reporting without contacting GitHub."""

import io
import json
import os
import runpy
import subprocess
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

import audit

ID = "RUSTSEC-2026-0543"
REAL_RUN = subprocess.run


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
    return subprocess.CompletedProcess("cargo", int(bool(items)), json.dumps(report))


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
                    "RUNNER_TEMP": directory,
                },
                clear=True,
            )
        )
        self.run_command = self.enterContext(patch("audit.subprocess.run"))

    def weekly(self, response):
        self.run_command.return_value = response
        audit.scan()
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
                self.run_command.return_value = result(unmaintained=[finding()])
                audit.scan()
                self.assertIn(
                    "::warning file=Cargo.lock::unmaintained", self.log.getvalue()
                )
                self.run_command.return_value = result([finding()])
                with self.assertRaises(SystemExit) as error:
                    audit.scan()
                self.assertEqual(error.exception.code, 1)
                self.assertIn(
                    "::error file=Cargo.lock::vulnerability", self.log.getvalue()
                )
                self.assertFalse(self.output.exists())

    def test_scan_checks_workspace_lockfile(self):
        self.run_command.return_value = result()
        audit.scan()
        self.assertEqual(
            self.run_command.call_args.args[0],
            [
                str(self.output.parent / "cargo-audit"),
                "audit",
                "--json",
                "--file",
                "Cargo.lock",
            ],
        )

    def test_scan_errors_cannot_pass_as_weekly_findings(self):
        error = result([finding()])
        error.returncode = 2
        self.run_command.return_value = error
        with self.assertRaises(subprocess.CalledProcessError):
            audit.scan()
        for response in (
            subprocess.CompletedProcess("cargo", 0, ""),
            result(),
            result([finding()]),
        ):
            with self.subTest(response=response):
                response.returncode = 1 - response.returncode
                self.run_command.return_value = response
                with self.assertRaises(ValueError):
                    audit.scan()
        self.assertFalse(self.output.exists())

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
        cls.reporter.write_bytes(
            subprocess.check_output(
                ["yq", "-r", ".jobs.report.steps[0].run", ".github/workflows/audit.yml"]
            )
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
        self.lookup.return_value = "Other issue\nFix rustsec-2026-0543 (#27)\n"
        runpy.run_path(str(self.reporter))
        command = self.lookup.call_args.args[0]
        self.assertIn("--paginate", command)
        self.assertIn("repos/owner/project/issues?state=all&per_page=100", command)
        self.create.assert_not_called()

    def test_only_trusted_titles_can_suppress_a_report(self):
        runpy.run_path(str(self.reporter))
        query = self.lookup.call_args.args[0][-1]
        titles = [
            {"user": {"login": "github-actions[bot]"}, "title": "bot"},
            {"author_association": "OWNER", "title": "owner"},
            {"author_association": "NONE", "title": "public"},
        ]
        result = REAL_RUN(
            ["jq", "-r", query],
            check=True,
            text=True,
            input=json.dumps(titles),
            capture_output=True,
        )
        self.assertEqual(result.stdout.splitlines(), ["bot", "owner"])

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
        error = subprocess.CalledProcessError(1, "gh")
        self.lookup.side_effect = error
        with self.assertRaises(subprocess.CalledProcessError):
            runpy.run_path(str(self.reporter))
        self.create.assert_not_called()
        self.lookup.side_effect = None
        self.create.side_effect = error
        with self.assertRaises(subprocess.CalledProcessError):
            runpy.run_path(str(self.reporter))


if __name__ == "__main__":
    unittest.main()
