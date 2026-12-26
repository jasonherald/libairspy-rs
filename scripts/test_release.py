"""Check the driver release and the workspace's crates.io publishing boundary."""

import os
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DRIVER = "crates/libairspy"
TOOLS = "crates/airspy-tools"


def manifest(directory):
    with (ROOT / directory / "Cargo.toml").open("rb") as source:
        return tomllib.load(source)


class ReleaseTests(unittest.TestCase):
    def test_workspace_uses_the_driver_package_version(self):
        # Cargo accepts compatible version ranges. Release metadata must
        # also agree on the exact version advertised to users.
        dependency = manifest(".")["workspace"]["dependencies"]["libairspy-rs"]
        driver = manifest(DRIVER)["package"]
        self.assertEqual(driver["name"], "libairspy-rs")
        self.assertEqual(dependency["path"], DRIVER)
        self.assertEqual(dependency["version"], driver["version"])
        if "AIRSPY_RELEASE_TAG" in os.environ:
            self.assertEqual(os.environ["AIRSPY_RELEASE_TAG"], f"v{driver['version']}")

    def test_driver_can_publish_to_crates_io(self):
        self.assertIn(DRIVER, manifest(".")["workspace"]["members"])
        publish = manifest(DRIVER)["package"].get("publish", True)
        if publish is not True:
            self.assertIsInstance(publish, list)
            self.assertIn("crates-io", publish)

    def test_cli_ships_in_the_workspace_only(self):
        self.assertIn(TOOLS, manifest(".")["workspace"]["members"])
        tools = manifest(TOOLS)
        self.assertEqual(tools["package"]["name"], "airspy-tools")
        self.assertIs(tools["package"].get("publish"), False)
        self.assertIs(tools["dependencies"]["libairspy-rs"]["workspace"], True)


if __name__ == "__main__":
    unittest.main()
