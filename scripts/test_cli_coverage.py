"""Keep test-only code and duplicate LCOV records out of the CLI totals."""

import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from cli_coverage import count_lines, inline_test_lines, source_hits


class CoverageTests(unittest.TestCase):
    def test_relative_and_absolute_sources_share_the_checkout_root(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            binary = root / "bin" / "airspy_example.rs"
            records = [
                "SF:bin/airspy_example.rs\n", "DA:1,2", "end_of_record",
                f"SF:{binary}", "DA:1,1",
            ]
            with patch("cli_coverage.ROOT", root):
                self.assertEqual(source_hits(records, root / "bin"), {binary: {1: 3}})

    def test_inline_tests_external_tests_and_repeated_records(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            binary = root / "airspy_example.rs"
            binary.write_text(
                "fn main() {}\n#[cfg(test)]\nmod tests {\n    fn check() {}\n}\nfn run() {}\n",
                encoding="utf-8",
            )
            module = root / "airspy_example" / "radio.rs"
            module.parent.mkdir()
            module.write_text("fn open() {}\n", encoding="utf-8")
            records = [
                f"SF:{binary}", "DA:1,0", "DA:4,1", "DA:6,0",
                f"SF:{module}", "DA:1,1,checksum",
                f"SF:{module.parent}/tests.rs", "DA:1,1",
                f"SF:{module.parent}/tests/helper.rs", "DA:1,1",
                f"SF:{binary}", "DA:1,2",
            ]
            self.assertEqual(count_lines(records, root), {"airspy_example": (2, 3)})

    def test_nested_test_module_does_not_hide_production_lines_after_it(self):
        source = """mod receiver {
    #[cfg(test)]
    mod tests {
        mod fixtures {
            fn setup() {}
        }
        fn after_inner_module() {}
    }
    fn open() {}
}
"""
        self.assertEqual(inline_test_lines(source), set(range(2, 9)))

    def test_missing_binary_is_an_error(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            (root / "airspy_missing.rs").touch()
            with self.assertRaisesRegex(ValueError, "airspy_missing"):
                count_lines([], root)


if __name__ == "__main__":
    unittest.main()
