"""Report production line coverage per CLI from the workspace LCOV file."""

import sys
from pathlib import Path


def test_lines(source):
    """Exclude top-level inline test modules in rustfmt-formatted binaries."""
    excluded = set()
    lines = source.splitlines()
    for index, line in enumerate(lines):
        if line == "mod tests {" and index and lines[index - 1] == "#[cfg(test)]":
            # Rustfmt leaves the closing brace of a top-level module in column 1.
            end = lines.index("}", index + 1)
            excluded.update(range(index + 1, end + 2))
    return excluded


def source_hits(report, directory):
    """Merge repeated records for a source line, including zero-hit lines."""
    hits = {}
    path = None
    for record in report:
        if record.startswith("SF:"):
            path = Path(record[3:].strip()).resolve()
        elif record.startswith("end_of_record"):
            path = None
        elif path and record.startswith("DA:") and path.is_relative_to(directory):
            number, count, *_ = record[3:].split(",")
            lines = hits.setdefault(path, {})
            line = int(number)
            lines[line] = lines.get(line, 0) + int(count)
    return hits


def count_lines(report, directory):
    roots = sorted(directory.glob("airspy_*.rs"))
    if not roots:
        raise ValueError(f"No CLI sources in {directory}")
    hits = source_hits(report, directory)
    missing = set(roots) - hits.keys()
    if missing:
        raise ValueError(f"Missing CLI coverage for {sorted(missing)}")
    counts = {path.stem: [] for path in roots}
    for path, lines in hits.items():
        relative = path.relative_to(directory)
        if "tests" in relative.parts or path.name == "tests.rs":
            continue
        tool = Path(relative.parts[0]).stem
        excluded = test_lines(path.read_text(encoding="utf-8"))
        counts[tool].extend(count > 0 for n, count in lines.items() if n not in excluded)
    return {tool: (sum(lines), len(lines)) for tool, lines in counts.items()}


def main():
    directory = Path(__file__).resolve().parents[1] / "crates/airspy-tools/src/bin"
    with Path(sys.argv[1]).open(encoding="utf-8") as report:
        counts = count_lines(report, directory)
    counts["Total"] = tuple(map(sum, zip(*counts.values())))
    print("### CLI production lines\n")
    print("| Binary | Covered | Measured | Coverage |")
    print("| --- | ---: | ---: | ---: |")
    for tool, (covered, total) in counts.items():
        print(f"| {tool} | {covered} | {total} | {covered / total:.2%} |")


if __name__ == "__main__":
    main()
