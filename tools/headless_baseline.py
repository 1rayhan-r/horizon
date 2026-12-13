#!/usr/bin/env python3
"""Run the asset-free engine baselines and keep their raw reports together.

This command is intended for a Blacksmith testbox. It refuses to run locally so
that a measurement cannot accidentally compile or benchmark on a developer
machine. The individual benchmarks remain the source of truth for their
metrics. This script records their JSON output and adds only provenance and
command metadata around it.
"""

from __future__ import annotations

import argparse
from datetime import UTC, datetime
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import time
from typing import Any


ROOT = Path(__file__).resolve().parents[1]


def command_text(command: list[str]) -> str:
    if sys.platform == "win32":
        return subprocess.list2cmdline(command)
    return " ".join(_shell_quote(part) for part in command)


def _shell_quote(value: str) -> str:
    if value and all(character.isalnum() or character in "._/-=,:" for character in value):
        return value
    return "'" + value.replace("'", "'\\''") + "'"


def run_capture(
    command: list[str],
    output_path: Path,
    *,
    affinity: str | None,
    environment: dict[str, str] | None = None,
) -> dict[str, Any]:
    actual = command
    if affinity is not None:
        taskset = shutil.which("taskset")
        if taskset is None:
            raise RuntimeError("taskset is required unless --no-affinity is supplied")
        actual = [taskset, "--cpu-list", affinity, *command]

    started = time.monotonic()
    completed = subprocess.run(
        actual,
        cwd=ROOT,
        env={**os.environ, **(environment or {})},
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        check=False,
    )
    elapsed = time.monotonic() - started
    output_path.write_text(completed.stdout, encoding="utf-8")
    try:
        output_name = str(output_path.relative_to(ROOT))
    except ValueError:
        output_name = str(output_path)
    result = {
        "command": command_text(actual),
        "requested_command": command_text(command),
        "output": output_name,
        "exit_code": completed.returncode,
        "elapsed_seconds": elapsed,
        "environment": environment or {},
    }
    if completed.returncode:
        raise CommandFailed(result)
    return result


class CommandFailed(RuntimeError):
    def __init__(self, result: dict[str, Any]):
        super().__init__(
            f"command failed with exit code {result['exit_code']}: {result['requested_command']}"
        )
        self.result = result


def capture_metadata(repeats: int, affinity: str | None) -> dict[str, Any]:
    def query(command: list[str]) -> str:
        try:
            return subprocess.run(
                command,
                cwd=ROOT,
                capture_output=True,
                text=True,
                check=False,
            ).stdout.strip()
        except OSError as error:
            return f"unavailable: {error}"

    return {
        "created_at": datetime.now(UTC).isoformat(),
        "repository": str(ROOT),
        "commit": query(["git", "rev-parse", "HEAD"]),
        "working_tree": query(["git", "status", "--porcelain"]),
        "rustc": query(["rustc", "--version", "--verbose"]),
        "cargo": query(["cargo", "--version"]),
        "kernel": query(["uname", "-a"]),
        "python": platform.python_version(),
        "hostname": platform.node(),
        "runner": os.environ.get("RUNNER_NAME") or os.environ.get("GITHUB_RUNNER"),
        "cpu": query(["sh", "-c", "lscpu 2>/dev/null || true"]),
        "profile": "release",
        "repeats": repeats,
        "cpu_affinity": affinity,
        "allocator": "benchmark-defined",
        "cargo_target_dir": os.environ.get("CARGO_TARGET_DIR"),
        "cargo_incremental": os.environ.get("CARGO_INCREMENTAL"),
        "target_directory": str(cargo_target_directory()),
    }


def cargo_target_directory() -> Path:
    result = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    return Path(json.loads(result.stdout)["target_directory"])


def json_documents(text: str) -> list[Any]:
    decoder = json.JSONDecoder()
    candidates: list[tuple[int, Any]] = []
    for index, character in enumerate(text):
        if character not in "[{":
            continue
        try:
            value, end = decoder.raw_decode(text[index:])
        except json.JSONDecodeError:
            continue
        candidates.append((end, value))
    if not candidates:
        return []
    longest = max(candidates, key=lambda candidate: candidate[0])
    return [longest[1]]


def metric_rows(value: Any, path: str = "") -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    if isinstance(value, dict):
        if {"median", "mad", "mad_over_median"}.issubset(value):
            rows.append(
                {
                    "metric": path or "root",
                    "median": value["median"],
                    "mad": value["mad"],
                    "mad_over_median": value["mad_over_median"],
                }
            )
        for key, child in value.items():
            child_path = f"{path}.{key}" if path else key
            rows.extend(metric_rows(child, child_path))
    elif isinstance(value, list):
        for index, child in enumerate(value):
            rows.extend(metric_rows(child, f"{path}[{index}]"))
    return rows


def invariant_rows(value: Any, path: str = "") -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    if isinstance(value, dict):
        for key, child in value.items():
            child_path = f"{path}.{key}" if path else key
            if (
                isinstance(child, (str, int, float, bool))
                and ("sha256" in key or "digest" in key)
            ):
                rows.append({"name": child_path, "value": child})
            rows.extend(invariant_rows(child, child_path))
    elif isinstance(value, list):
        for index, child in enumerate(value):
            rows.extend(invariant_rows(child, f"{path}[{index}]"))
    return rows


def write_summary(path: Path, metadata: dict[str, Any], commands: list[dict[str, Any]]) -> None:
    lines = [
        "# Headless baseline",
        "",
        f"Commit {metadata['commit']}",
        f"Created {metadata['created_at']} on {metadata['hostname']}",
        (
            f"Profile {metadata['profile']}, repeats {metadata['repeats']}, "
            f"CPU affinity {metadata['cpu_affinity'] or 'none'}"
        ),
        "",
        "| Command | Exit | Median metrics | Output |",
        "| --- | ---: | --- | --- |",
    ]
    for record in commands:
        metrics = record.get("metrics", [])
        metric_text = ", ".join(
            f"{metric['metric']} = {metric['median']} "
            f"(MAD/median {metric['mad_over_median']})"
            for metric in metrics[:8]
        )
        if not metric_text:
            metric_text = "see raw JSON"
        lines.append(
            f"| {record['requested_command']} | {record['exit_code']} | "
            f"{metric_text} | {record['output']} |"
        )
    lines.extend(
        [
            "",
            (
                "The benchmark outputs remain authoritative. This table only indexes "
                "their raw JSON and records the run provenance."
            ),
        ]
    )
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True, help="directory for the baseline report")
    parser.add_argument("--repeats", type=int, default=7)
    parser.add_argument(
        "--affinity",
        default="0",
        help="CPU list passed to taskset, or use --no-affinity",
    )
    parser.add_argument("--no-affinity", action="store_true")
    parser.add_argument(
        "--skip-tests",
        action="store_true",
        help="skip the two ignored world benchmark tests",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if args.repeats <= 0:
        raise SystemExit("--repeats must be positive")
    if os.environ.get("HORIZON_TESTBOX") != "1":
        raise SystemExit(
            "headless_baseline.py must run on a Blacksmith testbox with HORIZON_TESTBOX=1"
        )

    output_root = args.out if args.out.is_absolute() else ROOT / args.out
    output_root.mkdir(parents=True, exist_ok=True)
    (output_root / "logs").mkdir(exist_ok=True)
    (output_root / "captures").mkdir(exist_ok=True)
    affinity = None if args.no_affinity else args.affinity
    metadata = capture_metadata(args.repeats, affinity)
    commands: list[dict[str, Any]] = []

    def write_manifest() -> None:
        manifest = {
            "format": "horizon-headless-baseline",
            "version": 1,
            "metadata": metadata,
            "commands": commands,
        }
        (output_root / "baseline.json").write_text(
            json.dumps(manifest, indent=2) + "\n",
            encoding="utf-8",
        )
        write_summary(output_root / "summary.md", metadata, commands)

    def run(
        name: str,
        command: list[str],
        *,
        timed: bool = True,
        environment: dict[str, str] | None = None,
    ) -> None:
        record = run_capture(
            command,
            output_root / "logs" / f"{len(commands):02d}-{name}.txt",
            affinity=affinity if timed else None,
            environment=environment,
        )
        output_path = Path(record["output"])
        if not output_path.is_absolute():
            output_path = ROOT / output_path
        output = output_path.read_text(encoding="utf-8")
        documents = json_documents(output)
        record["name"] = name
        record["json_documents"] = len(documents)
        record["metrics"] = metric_rows(documents[0]) if documents else []
        record["invariants"] = invariant_rows(documents[0]) if documents else []
        commands.append(record)
        write_manifest()

    try:
        run(
            "build",
            [
                "cargo",
                "build",
                "--locked",
                "--release",
                "-p",
                "horizon-protocol",
                "--example",
                "legacy_item_bench",
                "--example",
                "compression_bench",
                "-p",
                "horizon-world",
                "--example",
                "palette_bench",
                "--example",
                "tag_lookup_bench",
                "-p",
                "horizon-core",
                "--example",
                "level_ticks_bench",
            ],
            timed=False,
        )
        examples = cargo_target_directory() / "release" / "examples"
        run(
            "legacy-item",
            [str(examples / "legacy_item_bench"), "--json", "--repeats", str(args.repeats)],
        )
        for version in ("1.20.3", "current"):
            capture = output_root / "captures" / f"{version}.cap"
            run(
                f"compression-capture-{version}",
                [
                    str(examples / "compression_bench"),
                    "--make-capture",
                    version,
                    str(capture),
                ],
            )
            run(
                f"compression-session-{version}",
                [
                    str(examples / "compression_bench"),
                    "--session",
                    version,
                    "--digest",
                    "--json",
                    "--repeats",
                    str(args.repeats),
                    str(capture),
                ],
            )
        run(
            "palette",
            [str(examples / "palette_bench"), "--json", "--repeats", str(args.repeats)],
        )
        run(
            "tag-lookup",
            [str(examples / "tag_lookup_bench"), "--json", "--repeats", str(args.repeats)],
        )
        run(
            "level-ticks",
            [str(examples / "level_ticks_bench"), "--json", "--repeats", str(args.repeats)],
        )
        if not args.skip_tests:
            test_environment = {
                "HORIZON_BENCH_JSON": "1",
                "HORIZON_BENCH_REPEATS": str(args.repeats),
            }
            run(
                "paletted-container-test",
                [
                    "cargo",
                    "test",
                    "--locked",
                    "--release",
                    "-p",
                    "horizon-world",
                    "--lib",
                    "chunk::tests::benchmark_paletted_container_baseline",
                    "--",
                    "--ignored",
                    "--exact",
                    "--nocapture",
                ],
                environment=test_environment,
            )
            run(
                "lava-flood-test",
                [
                    "cargo",
                    "test",
                    "--locked",
                    "--release",
                    "-p",
                    "horizon-world",
                    "--lib",
                    "level::fluids::tests::benchmark_lava_flood",
                    "--",
                    "--ignored",
                    "--exact",
                    "--nocapture",
                ],
                environment=test_environment,
            )
    except CommandFailed as error:
        commands.append(error.result)
        write_manifest()
        print(str(error), file=sys.stderr)
        return int(error.result["exit_code"] or 1)

    write_manifest()
    print(output_root / "baseline.json")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
