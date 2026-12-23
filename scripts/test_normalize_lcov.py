"""Exercise the LCOV artifact boundary with a real Git index."""

import subprocess
import tempfile
import unittest
from pathlib import Path

from normalize_lcov import normalize, normalize_file


def record(name):
    return f"SF:{name}\nDA:1,0\nend_of_record\n"


class NormalizeTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve() / "test checkout"
        self.name = "crates/driver/src/radio ü.rs"
        self.source = self.root / self.name
        self.source.parent.mkdir(parents=True)
        self.source.touch()
        self.git("init", "--quiet")
        self.git("add", self.name)

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.root, check=True)

    def test_only_source_paths_change_and_repeated_records_survive(self):
        path = self.root / "lcov.info"
        counts = "FN:1,run\nFNDA:2,run\nDA:1,2,checksum\nBRDA:1,0,0,-\n"
        raw = f"TN:cli\nSF:{self.source}\n{counts}end_of_record\n" + record(
            "./" + self.name
        )
        path.write_bytes(raw.replace("\n", "\r\n").encode())
        expected = raw.replace(str(self.source), self.name).replace("SF:./", "SF:")
        for _ in range(2):
            normalize_file(path, self.root)
            self.assertEqual(path.read_bytes(), expected.replace("\n", "\r\n").encode())

    def test_zero_hits_still_measure_a_line(self):
        self.assertEqual(normalize(record(self.name), self.root), record(self.name))

    def test_unmapped_source_after_valid_record_leaves_input_intact(self):
        path = self.root / "lcov.info"
        untracked = self.root / "untracked.rs"
        untracked.touch()
        other = self.root.parent / "other" / self.name
        other.parent.mkdir(parents=True)
        other.touch()
        for name in ("", untracked, other, "../other/" + self.name, "missing.rs"):
            with self.subTest(name=name):
                report = (record(self.source) + record(name)).encode()
                path.write_bytes(report)
                with self.assertRaisesRegex(ValueError, "Unmapped"):
                    normalize_file(path, self.root)
                self.assertEqual(path.read_bytes(), report)

    def test_tracked_but_deleted_source_is_rejected(self):
        self.source.unlink()
        with self.assertRaisesRegex(ValueError, "Unmapped"):
            normalize(record(self.name), self.root)

    def test_tracked_symlink_cannot_redirect_coverage(self):
        link = self.root / "link.rs"
        link.symlink_to(self.source)
        self.git("add", link.name)
        with self.assertRaisesRegex(ValueError, "Unmapped"):
            normalize(record(link.name), self.root)

    def test_empty_and_incomplete_reports_are_rejected(self):
        source = f"SF:{self.name}\n"
        for report in (
            "",
            "TN:no sources\n",
            source + "end_of_record\n",
            source + "DA:1,0\n",
            source + record(self.name),
            source + "DA:invalid\nend_of_record\n",
            "DA:1,1\nend_of_record\n",
            "end_of_record\n",
        ):
            with self.subTest(report=report):
                with self.assertRaises(ValueError):
                    normalize(report, self.root)


if __name__ == "__main__":
    unittest.main()
