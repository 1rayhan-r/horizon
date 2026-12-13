#!/usr/bin/env python3
"""Compare two headless baseline manifests.

The command compares metrics by benchmark name and metric path. It reports
timing changes together with the existing MAD/median noise gate and checks the
digest-style invariants recorded by ``headless_baseline.py``.
"""

from __future__ import annotations

import argparse
import json
import math
from pathlib import Path
import sys
from typing import Any


DEFAULT_NOISE_LIMIT = 0.05


def manifest_path(value: Path) -> Path:
    if value.is_dir():
        value = value / "baseline.json"
    return value


def load_manifest(path: Path) -> dict[str, Any]:
    path = manifest_path(path)
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except OSError as error:
        raise ValueError(f"cannot read {path}: {error}") from error
    except json.JSONDecodeError as error:
        raise ValueError(f"invalid JSON in {path}: {error}") from error
    if not isinstance(value, dict) or value.get("format") != "horizon-headless-baseline":
        raise ValueError(f"{path} is not a headless baseline manifest")
    commands = value.get("commands")
    if not isinstance(commands, list):
        raise ValueError(f"{path} has no commands list")
    return value


def command_name(record: dict[str, Any], index: int) -> str:
    for key in ("name", "requested_command", "command"):
        value = record.get(key)
        if isinstance(value, str) and value:
            return value
    return f"command-{index:02d}"


def command_map(manifest: dict[str, Any], label: str) -> dict[str, dict[str, Any]]:
    result: dict[str, dict[str, Any]] = {}
    for index, value in enumerate(manifest["commands"]):
        if not isinstance(value, dict):
            raise ValueError(f"{label} command {index} is not an object")
        name = command_name(value, index)
        if name in result:
            raise ValueError(f"{label} contains duplicate command name {name!r}")
        result[name] = value
    return result


def rows_by_name(record: dict[str, Any], field: str) -> dict[str, dict[str, Any]]:
    result: dict[str, dict[str, Any]] = {}
    rows = record.get(field) or []
    if not isinstance(rows, list):
        return result
    for row in rows:
        if isinstance(row, dict) and isinstance(row.get("metric" if field == "metrics" else "name"), str):
            key = row["metric"] if field == "metrics" else row["name"]
            result[key] = row
    return result


def stable(row: dict[str, Any] | None, metadata: dict[str, Any], limit: float) -> bool:
    if row is None:
        return False
    repeats = metadata.get("repeats")
    ratio = row.get("mad_over_median")
    return (
        isinstance(repeats, int)
        and repeats >= 5
        and isinstance(ratio, (int, float))
        and math.isfinite(float(ratio))
        and float(ratio) <= limit
    )


def number(value: Any) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return float(value)


def delta(before: Any, after: Any) -> tuple[float | None, float | None]:
    before_number = number(before)
    after_number = number(after)
    if before_number is None or after_number is None:
        return None, None
    change = after_number - before_number
    if before_number == 0:
        percent = 0.0 if after_number == 0 else None
    else:
        percent = change / before_number * 100.0
    return change, percent


def display(value: Any) -> str:
    if value is None:
        return "-"
    if isinstance(value, float):
        return f"{value:.6g}"
    return str(value)


def metadata_value(manifest: dict[str, Any], key: str) -> Any:
    metadata = manifest.get("metadata")
    return metadata.get(key) if isinstance(metadata, dict) else None


def compare(before: dict[str, Any], after: dict[str, Any], noise_limit: float) -> tuple[str, bool]:
    before_commands = command_map(before, "before")
    after_commands = command_map(after, "after")
    command_names = list(before_commands)
    command_names.extend(name for name in after_commands if name not in before_commands)
    structural_failure = set(before_commands) != set(after_commands)

    lines = [
        "# Headless baseline comparison",
        "",
        f"Before commit: `{display(metadata_value(before, 'commit'))}`",
        f"After commit: `{display(metadata_value(after, 'commit'))}`",
        f"Noise limit: MAD/median <= {noise_limit:g}, with at least five repeats",
        "",
        "| Command | Metric | Before | After | Delta | Change | Status |",
        "| --- | --- | ---: | ---: | ---: | ---: | --- |",
    ]

    for name in command_names:
        before_record = before_commands.get(name)
        after_record = after_commands.get(name)
        before_metrics = rows_by_name(before_record or {}, "metrics")
        after_metrics = rows_by_name(after_record or {}, "metrics")
        metric_names = list(before_metrics)
        metric_names.extend(name for name in after_metrics if name not in before_metrics)
        if not metric_names:
            lines.append(f"| {name} | - | - | - | - | - | no metrics |")
        for metric_name in metric_names:
            before_row = before_metrics.get(metric_name)
            after_row = after_metrics.get(metric_name)
            change, percent = delta(
                before_row.get("median") if before_row else None,
                after_row.get("median") if after_row else None,
            )
            before_stable = stable(
                before_row,
                before.get("metadata") if isinstance(before.get("metadata"), dict) else {},
                noise_limit,
            )
            after_stable = stable(
                after_row,
                after.get("metadata") if isinstance(after.get("metadata"), dict) else {},
                noise_limit,
            )
            if before_row is None:
                status = "missing before"
                structural_failure = True
            elif after_row is None:
                status = "missing after"
                structural_failure = True
            elif before_stable and after_stable:
                status = "stable"
            elif not before_stable and not after_stable:
                status = "noisy both"
            elif not before_stable:
                status = "noisy before"
            else:
                status = "noisy after"
            lines.append(
                f"| {name} | {metric_name} | "
                f"{display(before_row.get('median') if before_row else None)} | "
                f"{display(after_row.get('median') if after_row else None)} | "
                f"{display(change)} | {display(percent)}% | {status} |"
            )

    lines.extend(["", "## Work invariants", "", "| Command | Invariant | Before | After | Status |", "| --- | --- | --- | --- | --- |"])
    for name in command_names:
        before_invariants = rows_by_name(before_commands.get(name) or {}, "invariants")
        after_invariants = rows_by_name(after_commands.get(name) or {}, "invariants")
        invariant_names = list(before_invariants)
        invariant_names.extend(name for name in after_invariants if name not in before_invariants)
        for invariant_name in invariant_names:
            before_value = before_invariants.get(invariant_name, {}).get("value")
            after_value = after_invariants.get(invariant_name, {}).get("value")
            if invariant_name not in before_invariants:
                status = "missing before"
                structural_failure = True
            elif invariant_name not in after_invariants:
                status = "missing after"
                structural_failure = True
            elif before_value == after_value:
                status = "unchanged"
            else:
                status = "CHANGED"
                structural_failure = True
            lines.append(
                f"| {name} | {invariant_name} | {display(before_value)} | "
                f"{display(after_value)} | {status} |"
            )

    if not any(rows_by_name(record, "invariants") for record in before_commands.values()) and not any(
        rows_by_name(record, "invariants") for record in after_commands.values()
    ):
        lines.append("| - | - | - | - | no digest-style invariants recorded |")

    if set(before_commands) != set(after_commands):
        missing = sorted(set(before_commands) - set(after_commands))
        added = sorted(set(after_commands) - set(before_commands))
        lines.extend(["", f"Command mismatch. Missing after: {missing or 'none'}. Added after: {added or 'none'}."])

    lines.extend([
        "",
        "Timing rows marked noisy remain available for inspection, but should not be used as a performance conclusion.",
    ])
    return "\n".join(lines) + "\n", structural_failure


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--output", type=Path, help="write Markdown here instead of stdout")
    parser.add_argument("--noise-limit", type=float, default=DEFAULT_NOISE_LIMIT)
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if args.noise_limit < 0:
        raise SystemExit("--noise-limit must be non-negative")
    try:
        before = load_manifest(args.before)
        after = load_manifest(args.after)
        report, structural_failure = compare(before, after, args.noise_limit)
    except ValueError as error:
        print(str(error), file=sys.stderr)
        return 2
    if args.output:
        args.output.write_text(report, encoding="utf-8")
    else:
        print(report, end="")
    return 1 if structural_failure else 0


if __name__ == "__main__":
    raise SystemExit(main())
