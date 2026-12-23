"""Validate cargo-llvm-cov sources before the checkout-free Codacy upload."""

import re
import sys
from pathlib import Path

LINE_DATA = re.compile(r"DA:[1-9][0-9]*,[0-9]+(,.*)?")


def tracked_sources(root, names):
    """Read the NUL-delimited output of git ls-files -z without splitting spaces."""
    if not names.endswith(b"\0") or names == b"\0":
        raise ValueError("Expected a nonempty, NUL-terminated list of tracked files")
    return {root / name for name in names[:-1].decode("utf-8").split("\0")}


def relative_source(name, root, tracked):
    # Joining leaves absolute names intact. Require the exact tracked path,
    # so a matching suffix in another checkout cannot pass validation.
    path = root / name
    if path not in tracked or not path.is_file() or path.resolve() != path:
        raise ValueError(f"Unmapped LCOV source: {name!r}")
    return path.relative_to(root).as_posix()


def normalize(report, root, names):
    """Make LCOV source paths relative to the checkout, preserving coverage data."""
    tracked = tracked_sources(root, names)
    lines = report.splitlines(keepends=True)
    source = None
    has_data = False
    for index, line in enumerate(lines):
        record = line.rstrip("\r\n")
        if record.startswith("SF:"):
            if source is not None:
                raise ValueError(f"Missing end_of_record for {source}")
            source = relative_source(record[3:], root, tracked)
            lines[index] = f"SF:{source}" + line[len(record) :]
        elif record.startswith("DA:"):
            if source is None or not LINE_DATA.fullmatch(record):
                raise ValueError(f"Invalid LCOV line data at line {index + 1}")
            has_data = True
        elif record.startswith("end_of_record"):
            if source is None or record != "end_of_record":
                raise ValueError(f"Invalid LCOV terminator at line {index + 1}")
            source = None
    if source is not None:
        raise ValueError(f"Missing end_of_record for {source}")
    if not has_data:
        raise ValueError("No LCOV line data")
    return "".join(lines)


def normalize_file(path, root, names):
    # Validate the whole report before replacing any of its contents.
    report = normalize(path.read_bytes().decode("utf-8"), root, names)
    path.write_bytes(report.encode("utf-8"))


if __name__ == "__main__":
    if len(sys.argv) != 2 or sys.stdin.isatty():
        sys.exit("Usage: git ls-files -z | python3 scripts/normalize_lcov.py lcov.info")
    try:
        normalize_file(
            Path(sys.argv[1]),
            Path(__file__).resolve().parents[1],
            sys.stdin.buffer.read(),
        )
    except (OSError, ValueError) as error:
        sys.exit(f"Cannot normalize LCOV report: {error}")
