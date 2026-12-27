"""Check the driver release and the workspace's crates.io publishing boundary."""

import os
import re
import tomllib
import unittest
from pathlib import Path
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[1]
DRIVER = "crates/libairspy"
TOOLS = "crates/airspy-tools"
CHANGELOG = "CHANGELOG.md"
READMES = ("README.md", f"{DRIVER}/README.md")

# A version as these texts write it: 0.4.6, 0.4 or 1.0.0-rc.1.
VERSION = r"\d+(?:\.\d+)*(?:-[0-9A-Za-z.]+)?"

# The ways a text names the version of the driver to use. A dependency
# yields whatever stands between the quotes, so a requirement such as
# "^0.4.6" is found as written. A docs.rs link to /latest/ names no
# version and is not found.
MENTIONS = (
    ("dependency", re.compile(r'libairspy-rs\s*=\s*"([^"]*)"')),
    (
        "dependency",
        re.compile(r'libairspy-rs\s*=\s*\{[^}]*\bversion\s*=\s*"([^"]*)"'),
    ),
    ("--precise command", re.compile(rf"libairspy-rs\s+--precise\s+({VERSION})")),
    ("docs.rs link", re.compile(rf"docs\.rs/libairspy-rs/({VERSION})")),
)

# `## [Unreleased]` and `## [0.4.6] - 2026-12-27`.
SECTION = re.compile(r"^## \[([^\]]+)\]", re.MULTILINE)
HEADING = re.compile(r"#{1,6}\s+(.*\S)\s*")
# The destination of a Markdown link, of a link definition, of an
# autolink or of an HTML link: `](…)`, `]: …`, `<…>` or `href="…"`. The
# destination may start on the next line, but not after a blank line.
# The fragment runs to the end of the destination, so a stray full stop
# in it is read and reported. Link text and bare URLs are not
# destinations.
GAP = r"[ \t]*(?:\n[ \t]*)?"
CHANGELOG_LINK = re.compile(
    rf"""(?:\]\({GAP}<?|\]:{GAP}<?|<|href\s*=\s*["'])"""
    r"""[^\s<>()"']*CHANGELOG\.md#([^\s<>()"']+)"""
)


def manifest(directory):
    with (ROOT / directory / "Cargo.toml").open("rb") as source:
        return tomllib.load(source)


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def driver_version():
    return manifest(DRIVER)["package"]["version"]


def documents():
    """The files that name the driver's version by hand.

    CHANGELOG.md is not one of them: its older sections name older versions.
    """
    sources = sorted((ROOT / DRIVER / "src").rglob("*.rs"))
    return [*READMES, *(source.relative_to(ROOT).as_posix() for source in sources)]


def version_mentions(content):
    """Yield (line, kind, version) for each version of the driver in `content`."""
    for line, row in enumerate(content.splitlines(), start=1):
        for kind, pattern in MENTIONS:
            for found in pattern.finditer(row):
                yield line, kind, found.group(1)


def stale_mentions(document, content, version):
    """The places in `content` that name another version than `version`."""
    return [
        f"{document}:{line}: {kind} names {found}, the driver is {version}"
        for line, kind, found in version_mentions(content)
        if found != version
    ]


def anchors(markdown):
    """The link fragments GitHub gives the headings of `markdown`."""
    fragments = set()
    repeats = {}
    fenced = False
    for row in markdown.splitlines():
        if row.lstrip().startswith("```"):
            fenced = not fenced
        heading = None if fenced else HEADING.fullmatch(row)
        if heading:
            # GitHub drops punctuation, turns each space into a hyphen and
            # numbers a repeated heading: fixed, fixed-1, fixed-2.
            kept = re.sub(r"[^\w\- ]", "", heading.group(1).lower())
            slug = kept.replace(" ", "-")
            repeat = repeats.get(slug, 0)
            repeats[slug] = repeat + 1
            fragments.add(f"{slug}-{repeat}" if repeat else slug)
    return fragments


def changelog_links(content):
    """Yield (line, fragment) for each link to a heading of CHANGELOG.md."""
    for found in CHANGELOG_LINK.finditer(content):
        line = content.count("\n", 0, found.start(1)) + 1
        yield line, unquote(found.group(1))


def broken_changelog_links(document, content, known):
    """The links in `content` to a heading that CHANGELOG.md does not have."""
    return [
        f"{document}:{line}: {CHANGELOG} has no heading for #{fragment}"
        for line, fragment in changelog_links(content)
        if fragment not in known
    ]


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

    def test_documentation_names_the_driver_version(self):
        # A release changes these by hand. A dependency that enables a
        # feature has to give the full version as well: "0.4" also accepts
        # an earlier release that does not have the feature.
        version = driver_version()
        stale = []
        for document in documents():
            content = read(document)
            if document in READMES:
                kinds = {kind for _, kind, _ in version_mentions(content)}
                self.assertIn("dependency", kinds, f"{document} shows no dependency")
            stale += stale_mentions(document, content, version)
        if stale:
            self.fail("\n".join(stale))

    def test_changelog_opens_with_the_driver_version(self):
        # `[Unreleased]` is skipped. Between releases the newest released
        # section still names the version in the manifest.
        content = read(CHANGELOG)
        released = [s for s in SECTION.finditer(content) if s.group(1) != "Unreleased"]
        self.assertTrue(released, f"{CHANGELOG} has no section for a release")
        line = content.count("\n", 0, released[0].start()) + 1
        self.assertEqual(
            released[0].group(1),
            driver_version(),
            f"{CHANGELOG}:{line} is not the section of the driver's version",
        )

    def test_readme_links_reach_a_changelog_heading(self):
        # The fragment of a release section holds its date, typed by hand.
        known = anchors(read(CHANGELOG))
        broken = []
        for readme in READMES:
            broken += broken_changelog_links(readme, read(readme), known)
        if broken:
            self.fail("\n".join(broken))


class VersionMentionTests(unittest.TestCase):
    def test_each_way_of_naming_a_version_is_found_with_its_line(self):
        content = "\n".join(
            [
                'libairspy-rs = "1.2.3"',
                'libairspy-rs = { version = "1.2", features = ["test-util"] }',
                '//! libairspy-rs = { features = ["tokio"], version = "1.2.3" }',
                "`cargo update -p libairspy-rs --precise 1.2.4` updates the lockfile.",
                "[docs](https://docs.rs/libairspy-rs/1.2.5/libairspy_rs/index.html)",
                "The link ends the sentence: https://docs.rs/libairspy-rs/1.2.6.",
                "[guide]: https://docs.rs/libairspy-rs/latest/libairspy_rs/",
                "[![docs.rs](https://example.org/badge)](https://docs.rs/libairspy-rs)",
                "libairspy-rs 1.2.7 adds API and removes none.",
                "`cargo update -p libairspy-rs --precise 2.0.0-rc.1`",
            ]
        )
        self.assertEqual(
            list(version_mentions(content)),
            [
                (1, "dependency", "1.2.3"),
                (2, "dependency", "1.2"),
                (3, "dependency", "1.2.3"),
                (4, "--precise command", "1.2.4"),
                (5, "docs.rs link", "1.2.5"),
                (6, "docs.rs link", "1.2.6"),
                (10, "--precise command", "2.0.0-rc.1"),
            ],
        )

    def test_only_another_version_is_reported_with_its_file_and_line(self):
        content = "\n".join(
            [
                'libairspy-rs = "1.2.3"',
                "",
                "`cargo update -p libairspy-rs --precise 1.2.2`",
            ]
        )
        self.assertEqual(
            stale_mentions("README.md", content, "1.2.3"),
            ["README.md:3: --precise command names 1.2.2, the driver is 1.2.3"],
        )


class ChangelogLinkTests(unittest.TestCase):
    def test_headings_get_the_fragments_github_gives_them(self):
        markdown = "\n".join(
            [
                "# Changelog",
                "## [Unreleased]",
                "### Fixed",
                "## [1.2.3] - 2026-01-02",
                "### Fixed",
                "### `airspy_rx` exit status — what changed?",
                "```sh",
                "# a comment in a code block is not a heading",
                "```",
                "#hashtag is not a heading either",
            ]
        )
        self.assertEqual(
            anchors(markdown),
            {
                "changelog",
                "unreleased",
                "fixed",
                "123---2026-01-02",
                "fixed-1",
                "airspy_rx-exit-status--what-changed",
            },
        )

    def test_links_into_the_changelog_are_found_with_their_line(self):
        content = "\n".join(
            [
                "See [CHANGELOG.md](CHANGELOG.md) for the release history.",
                "[1.2.3 release notes](CHANGELOG.md#123---2026-01-02).",
                "Two: [a](CHANGELOG.md#fixed) and [b](../../CHANGELOG.md#fixed-1)",
                "[c]: https://example.org/blob/main/CHANGELOG.md#unreleased",
                '[d](CHANGELOG.md#1.2.3---2026-01-02 "a title") and',
                "<https://example.org/CHANGELOG.md#fixed.>",
                "[CHANGELOG.md#nowhere](CHANGELOG.md#%66ixed)",
                '<a href="CHANGELOG.md#fixed-2">notes</a>',
                "Text: CHANGELOG.md#nowhere, https://example.org/CHANGELOG.md#gone.",
                '<a href = "CHANGELOG.md#spaced">notes</a>',
                "A destination on the next line: [e](",
                "CHANGELOG.md#wrapped) and a definition:",
                "[f]:",
                "  CHANGELOG.md#defined",
                "A blank line ends a link: [g](",
                "",
                "CHANGELOG.md#paragraph) and [h]:",
                "",
                "CHANGELOG.md#paragraph",
            ]
        )
        self.assertEqual(
            list(changelog_links(content)),
            [
                (2, "123---2026-01-02"),
                (3, "fixed"),
                (3, "fixed-1"),
                (4, "unreleased"),
                (5, "1.2.3---2026-01-02"),
                (6, "fixed."),
                (7, "fixed"),
                (8, "fixed-2"),
                (10, "spaced"),
                (12, "wrapped"),
                (14, "defined"),
            ],
        )

    def test_only_a_link_to_a_missing_heading_is_reported_with_its_file_and_line(self):
        content = "\n".join(
            [
                "[a](CHANGELOG.md#fixed)",
                "[b](CHANGELOG.md#123---2026-01-03)",
                "[c](CHANGELOG.md#fixed.)",
            ]
        )
        self.assertEqual(
            broken_changelog_links("README.md", content, {"fixed", "123---2026-01-02"}),
            [
                "README.md:2: CHANGELOG.md has no heading for #123---2026-01-03",
                "README.md:3: CHANGELOG.md has no heading for #fixed.",
            ],
        )


if __name__ == "__main__":
    unittest.main()
