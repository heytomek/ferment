"""Compare brew's and fm's `info --json=v2` objects for tap packages.

Reads target/linux/oracle/{brew,fm}.jsonl written by
scripts/linux/tap-oracle.sh and prints, per top-level field, how many
packages (and taps) differ, with a few examples. Packages that brew itself
cannot load are left out.

    python3 -I scripts/tap-oracle-diff.py target/linux/oracle [field]
"""

import json
import sys
from collections import defaultdict
from enum import StrEnum
from pathlib import Path
from typing import Any, TypedDict


class Kind(StrEnum):
    FORMULA = "formula"
    CASK = "cask"


class Line(TypedDict, total=False):
    name: str
    kind: str
    hash: dict[str, Any]
    info: dict[str, Any]
    error: str


# Fields whose values legitimately differ between two tools or runs.
IGNORED: set[str] = {
    "installed",
    "linked_keg",
    "pinned",
    "outdated",
    "installed_time",
    "tap_git_head",
    "ruby_source_path",
    "ruby_source_checksum",
    "analytics",
    "generated_date",
    "variations",
    "outdated",
    "bundle_version",
    "install_receipt",
}


def normalise_cellars(value: Any) -> None:
    """`brew ruby` lacks the default prefixes `brew info` has, so it prints
    `/Cellar` where `brew info --json=v2` prints `/opt/homebrew/Cellar` or
    `/home/linuxbrew/.linuxbrew/Cellar` (checked by hand); map it back."""
    files = (((value or {}).get("bottle") or {}).get("stable") or {}).get("files") or {}
    for tag, spec in files.items():
        if spec.get("cellar") == "/Cellar":
            spec["cellar"] = (
                "/home/linuxbrew/.linuxbrew/Cellar" if tag.endswith("_linux") else "/opt/homebrew/Cellar"
            )


def load(path: Path) -> dict[tuple[str, str], Line]:
    lines: dict[tuple[str, str], Line] = {}
    for raw in path.read_text().splitlines():
        try:
            line: Line = json.loads(raw)
        except json.JSONDecodeError:
            continue
        if "hash" in line:
            normalise_cellars(line["hash"])
        lines[(line["kind"], line["name"])] = line
    return lines


def fm_object(line: Line) -> dict[str, Any] | None:
    info = line.get("info")
    if info is None:
        return None
    key = "casks" if line["kind"] == Kind.CASK else "formulae"
    items: list[dict[str, Any]] = info.get(key) or []
    return items[0] if items else None


def main() -> None:
    root = Path(sys.argv[1])
    only: str | None = sys.argv[2] if len(sys.argv) > 2 else None
    brew = load(root / "brew.jsonl")
    fm = load(root / "fm.jsonl")
    brew_failed = 0
    fm_failed: dict[str, list[str]] = defaultdict(list)
    field_diffs: dict[str, list[tuple[str, Any, Any]]] = defaultdict(list)
    compared: dict[str, int] = defaultdict(int)
    identical: dict[str, int] = defaultdict(int)
    for key, brew_line in brew.items():
        kind, name = key
        expected = brew_line.get("hash")
        if expected is None:
            brew_failed += 1
            continue
        fm_line = fm.get(key)
        actual = fm_object(fm_line) if fm_line else None
        if actual is None:
            error = (fm_line or {}).get("error", "missing")
            fm_failed[error[:120]].append(name)
            continue
        compared[kind] += 1
        same = True
        for field in sorted(set(expected) | set(actual)):
            if field in IGNORED or (only and field != only):
                continue
            if expected.get(field) != actual.get(field):
                same = False
                field_diffs[f"{kind}.{field}"].append((name, expected.get(field), actual.get(field)))
        identical[kind] += int(same)

    def tap_of(name: str) -> str:
        return "/".join(name.split("/")[:2])

    print(f"brew could not load {brew_failed} packages (left out)")
    for kind in Kind:
        print(f"{kind}: compared {compared[kind]}, identical {identical[kind]}")
    print(f"fm failed on {sum(len(v) for v in fm_failed.values())} packages brew loads:")
    for error, names in sorted(fm_failed.items(), key=lambda kv: -len(kv[1]))[:25]:
        taps = {tap_of(n) for n in names}
        print(f"  {len(names):5} ({len(taps)} taps) {error}  e.g. {names[0]}")
    print("fields that differ:")
    for field, diffs in sorted(field_diffs.items(), key=lambda kv: -len({tap_of(d[0]) for d in kv[1]})):
        taps = {tap_of(d[0]) for d in diffs}
        print(f"  {len(diffs):5} ({len(taps)} taps) {field}")
        for name, want, got in diffs[: 6 if only else 2]:
            print(f"        {name}\n          brew {json.dumps(want)[:300]}\n          fm   {json.dumps(got)[:300]}")


if __name__ == "__main__":
    main()
