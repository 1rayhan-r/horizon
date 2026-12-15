#!/usr/bin/env python3
"""Split a parity selection over several runners, and export the dependency lists a fresh runner's run traced, for
runners without parity state of their own to select what a change reaches.

  python3 tools/parity_plan.py --plan plan.json -- --changed origin/main   # the shards this selection needs
  python3 tools/parity_plan.py --shard 2/5 -- --all                        # the names in shard 2 of 5, one per line
  python3 tools/parity_plan.py --export-dependencies DIR                   # a fresh runner's dependency lists

The selection is parity.py's own: the arguments after `--` go to `parity.py --list`, so nothing is built or run.
What parity.py leaves out of it (named only, skipped on this platform) is listed with its reason, as not run.
Each harness joins the group of the probe it builds (game, client, world, other; from its record here or the shared
dependency list in PARITY_SHARED), and a shard holds one group, so a runner pays only that group's cold build.
Within a group, harnesses are balanced over its shards by their recorded seconds when parity.py has timed them
(a harness with none weighs its group's mean), and dealt in turn when nothing is timed. Runners then run
`parity.py <names>`. This file is never imported by parity.py or a harness: a change to it reruns no harness.
"""
import argparse
import json
import math
import re
import shutil
import subprocess
import sys
from pathlib import Path

try:
    from . import parity
except ImportError:
    import parity

# Harnesses per shard for about 20 minutes on a cold 16-vCPU hosted runner with no GPU (measured 2026-11-19 on
# blacksmith-16vcpu-ubuntu-2404, 8 harnesses at a time): ~60 s of setup and data, then the group's cold build (world
# ~40 s; client ~530 s for client_probe's fast and dev profiles; game ~480 s for its two builds), then 3-10 s of
# runner time per harness, nearly all of it in the vanilla oracle. other: probes nothing recorded names.
GROUPS = ("game", "client", "world", "other")
SHARD_SIZES = {"game": 50, "client": 100, "world": 150, "other": 50}
GAME_PACKAGES = {"horizon-game", "horizon-client", "horizon-client-lib"}
# GitHub starts at most 256 jobs from one matrix.
MATRIX_LIMIT = 256
# The lines parity.py --list prints for what it leaves out (a test pins them to parity.py's own wording).
NAMED_ONLY_LINE = re.compile(r"not selected \(runs when named, and nightly\): ([^\s:]+): (.*)")
SKIPPED_LINE = re.compile(r"(skipped on .+?): ([^\s:]+): (.*)")


def selection(arguments):
    """(the harnesses `parity.py ARGUMENTS --list` would run, in its order; {name: reason} for those it left out).
    Exits as parity.py does on a bad argument."""
    result = subprocess.run([sys.executable, str(Path(parity.__file__)), *arguments, "--list"], cwd=parity.ROOT,
                            capture_output=True, text=True)
    sys.stderr.write(result.stderr)
    if result.returncode:
        sys.exit(result.returncode)
    found = parity.harnesses()
    names, left_out = [], {}
    for line in result.stdout.splitlines():
        if line in found:
            names.append(line)
        elif match := NAMED_ONLY_LINE.fullmatch(line):
            left_out[match[1]] = f"named only: {match[2]}"
        elif match := SKIPPED_LINE.fullmatch(line):
            left_out[match[2]] = f"{match[1]}: {match[3]}"
    return names, left_out


def artifacts(name, records):
    """The probes a harness built: its record here, else the shared dependency list (as parity.py prebuilds them)."""
    record = records.get(name)
    if not record or "artifacts" not in record:
        template = parity.SHARED / "dependencies" / f"{name}.json"
        record = json.loads(template.read_text(encoding="utf-8")) if template.exists() else {}
    return parity.recorded_artifacts(record)


def probe_group(built):
    """game when it builds the game's executables, else client or world for that crate's probe, else other."""
    def packages(artifact):
        chosen = artifact[3] if len(artifact) > 3 else []
        return {value for flag, value in zip(chosen, chosen[1:]) if flag == "-p"}
    # A binary built with no -p may be any workspace crate's: counted as the game.
    if any(artifact[0] in ("bin", "bins") and (packages(artifact) & GAME_PACKAGES or not packages(artifact))
           for artifact in built):
        return "game"
    names = {artifact[1] for artifact in built}
    every = set().union(*map(packages, built)) if built else set()
    if "client_probe" in names or every & {"horizon-client", "horizon-client-lib"}:
        return "client"
    if "world_probe" in names or "horizon-world" in every:
        return "world"
    return "other"


def shards_needed(names, groups):
    return sum(math.ceil(sum(groups[name] == group for name in names) / SHARD_SIZES[group]) for group in GROUPS)


def _seconds(value):
    """value as a harness's seconds when it is a usable timing (a positive finite number), else None."""
    return float(value) if isinstance(value, (int, float)) and not isinstance(value, bool) \
        and math.isfinite(value) and value > 0 else None


def harness_seconds(name, records):
    """The seconds a harness last ran in: its record here (by label or base name), else the shared
    dependency list's, else None when untimed (or its recorded seconds are not a usable timing). Mirrors
    artifacts()'s lookup."""
    keys = dict.fromkeys((name, parity.base_name(name)))
    for key in keys:
        seconds = _seconds((records.get(key) or {}).get("seconds"))
        if seconds is not None:
            return seconds
    for key in keys:
        template = parity.SHARED / "dependencies" / f"{key}.json"
        if template.exists():
            try:
                listed = json.loads(template.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                continue
            seconds = _seconds(listed.get("seconds")) if isinstance(listed, dict) else None
            if seconds is not None:
                return seconds
    return None


def harness_weights(names, records):
    """{name: seconds} to balance shards by: harness_seconds for each name. A harness with no usable
    timing is absent."""
    weights = {}
    for name in names:
        seconds = harness_seconds(name, records)
        if seconds is not None:
            weights[name] = seconds
    return weights


def _load_key(loads):
    """How unbalanced shard loads are: the longest shard first, then the sum of their squares (a move that fits
    under the longest shard can still lower the squares, leaving room for the next move)."""
    return (max(loads, default=0.0), sum(load * load for load in loads))


def _balanced(members, count, cap, weights):
    """members over count shards of at most cap harnesses each (the cap rises to fit when count shards cannot hold
    them under it), balancing their weights. Starts from the better of dealing members in turn — what plan() did
    before timings — and longest-first onto the lightest shard, then moves or swaps single harnesses off the longest
    shard while any lowers _load_key. Harnesses are atomic here: an entry such as world_spawn#1 is placed whole,
    never split. Members keep their given order within a shard, and every tie goes to the earliest shard or member,
    so the split is the same every time."""
    if count < 2 or not members:
        return [members[index::count] for index in range(count)]
    weight = {index: weights[name] for index, name in enumerate(members)}
    cap = max(cap, math.ceil(len(members) / count))
    dealt = [list(range(index, len(members), count)) for index in range(count)]
    greedy = [[] for _ in range(count)]
    loads = [0.0] * count
    for index in sorted(range(len(members)), key=lambda member: (-weight[member], member)):
        open_shards = [shard for shard in range(count) if len(greedy[shard]) < cap] or list(range(count))
        lightest = min(open_shards, key=lambda shard: (loads[shard], shard))
        greedy[lightest].append(index)
        loads[lightest] += weight[index]

    def loads_of(shards):
        return [sum(weight[index] for index in shard) for shard in shards]

    shards = dealt if _load_key(loads_of(dealt)) <= _load_key(loads_of(greedy)) else greedy
    shards = [list(shard) for shard in shards]
    for _ in range(4 * len(members) + 4):
        loads = loads_of(shards)
        longest, best = max(loads), None
        for source in range(count):
            if loads[source] != longest:
                continue
            for out in sorted(shards[source], key=lambda member: (-weight[member], member)):
                for target in range(count):
                    if target == source:
                        continue
                    trials = []
                    if len(shards[target]) < cap and loads[target] + weight[out] <= longest:
                        after = list(loads)
                        after[source] -= weight[out]
                        after[target] += weight[out]
                        trials.append((_load_key(after), (target, out, -1), ("move", source, target, out, None)))
                    for other in sorted(shards[target], key=lambda member: (-weight[member], member)):
                        if weight[other] >= weight[out] or loads[target] + weight[out] - weight[other] > longest:
                            continue
                        after = list(loads)
                        after[source] += weight[other] - weight[out]
                        after[target] += weight[out] - weight[other]
                        trials.append((_load_key(after), (target, out, other), ("swap", source, target, out, other)))
                    for trial_key, tie, action in trials:
                        if trial_key < _load_key(loads) and (best is None or (trial_key, tie) < (best[0], best[1])):
                            best = (trial_key, tie, action)
        if best is None:
            break
        kind, source, target, out, other = best[2]
        shards[source].remove(out)
        shards[target].append(out)
        if kind == "swap":
            shards[target].remove(other)
            shards[source].append(other)
    return [[members[index] for index in sorted(shard)] for shard in shards]


def plan(names, groups, count, seconds=None):
    """count shards of names: [(group, [names])], each group's shards together, in GROUPS order.

    Every group with harnesses gets a shard of its own while there are enough; the rest go one at a time to the group
    whose shards are fullest for their size. A group's harnesses are dealt in turn, so the entries of a sharded
    harness (world_spawn#1...) spread over its shards. With fewer shards than groups, whole groups share shards,
    the largest first into the emptiest.

    seconds ({name: seconds}, as harness_weights returns, None or absent when untimed) balances by time
    instead of count: a harness with no timing weighs its group's mean timing (every timed harness's mean,
    else a nominal figure from SHARD_SIZES, when its group has none), extra shards beyond what the sizes need
    go to the group whose shards carry the most time each, whole groups are largest by time into the lightest
    shard, and a group's harnesses split by _balanced. With no timings at all — no harness timed yet — the
    split is exactly the count-based one above."""
    if count < 1:
        raise ValueError("a plan needs at least one shard")
    members = {group: [name for name in names if groups[name] == group] for group in GROUPS}
    present = [group for group in GROUPS if members[group]]
    if not present:
        return [("", [])] * count
    timed = {name: timing for name in names
             if (timing := _seconds((seconds or {}).get(name))) is not None}
    group_mean = {group: sum(timed[name] for name in members[group] if name in timed) /
                  sum(name in timed for name in members[group])
                  for group in present if any(name in timed for name in members[group])}
    overall = sum(timed.values()) / len(timed) if timed else None
    effective = {name: timed.get(name) or group_mean.get(groups[name]) or overall
                 or 1200.0 / SHARD_SIZES[groups[name]] for name in names}
    totals = {group: sum(effective[name] for name in members[group]) for group in present}
    if count < len(present):
        sized = totals if timed else {group: float(len(members[group])) for group in present}
        shards = [([], []) for _ in range(count)]
        carried = [0.0] * count
        for group in sorted(present, key=lambda group: (-sized[group], GROUPS.index(group))):
            emptiest = min(range(count), key=lambda shard: (carried[shard], shard))
            labels, harnesses = shards[emptiest]
            labels.append(group)
            harnesses += members[group]
            carried[emptiest] += sized[group]
        return [("+".join(labels), [name for name in names if name in set(harnesses)]) for labels, harnesses in shards]
    minimum = {group: math.ceil(len(members[group]) / SHARD_SIZES[group]) for group in present}
    if timed and count >= sum(minimum.values()):
        counts = dict(minimum)
        for _ in range(count - sum(minimum.values())):
            fullest = max(present, key=lambda group: (totals[group] / counts[group], -GROUPS.index(group)))
            counts[fullest] += 1
    else:
        counts = {group: 1 for group in present}
        for _ in range(count - len(present)):
            fullest = max(present, key=lambda group: (len(members[group]) / (counts[group] * SHARD_SIZES[group]),
                                                      -GROUPS.index(group)))
            counts[fullest] += 1
    shards = []
    for group in present:
        if timed:
            shards += [(group, shard) for shard in
                       _balanced(members[group], counts[group], SHARD_SIZES[group], effective)]
        else:
            shards += [(group, members[group][index::counts[group]]) for index in range(counts[group])]
    return shards


def hosted_left_out(names, config, known_failing=False):
    """{name: reason} for the selected harnesses hosted runners don't run: those the "hosted" entry of
    tools/parity_hosts.json excludes (data their runners lack), left out as playhorizon's excludes are there, the
    local-only and named-only ones, and the known failing ones unless known_failing (main's full runs take them, so a
    pass says which can come off the list)."""
    reasons = {**{name: f"named only: {why}" for name, why in parity.named_only(config).items()},
               **({} if known_failing else
                  {name: f"known failing: {why}" for name, why in parity.known_failing(config).items()}),
               **{name: f"local only: {why}" for name, why in config.get("local_only", {}).items()},
               **parity.platform_skips(config, "hosted")}
    return {name: reasons.get(name) or reasons[parity.base_name(name)] for name in names
            if name in reasons or parity.base_name(name) in reasons}


class IncompleteExport(Exception):
    pass


def export_dependencies(records, found, directory):
    """Write NAME.json ({"dependencies", "artifacts", "tests"} plus its seconds when timed, as parity.py's shared
    lists) for each harness passed here.

    Only meaningful on a runner that started without parity state and ran parity.py once: every record is then that
    run's, traced at this commit. Complete or nothing: it raises IncompleteExport, writing nothing, when a record was
    taken from the shared folder (state this run did not trace), a pass has no dependency or probe list (its trace
    was lost), or DIR is not empty. A failed harness gets no list (its trace may stop early): a runner without its
    list counts it as reached by every change. If a write fails, DIR is removed. Returns how many lists."""
    problems = [f"{name}: its pass was taken from the shared folder, not traced by this run"
                for name in sorted(found) if (records.get(name) or {}).get("shared")]
    passed = [name for name in sorted(found) if (records.get(name) or {}).get("status") == "pass"
              and not records[name].get("shared")]
    problems += [f"{name}: passed without a dependency or probe list" for name in passed
                 if not records[name].get("dependencies") or "artifacts" not in records[name]]
    if directory.exists() and any(directory.iterdir()):
        problems.append(f"{directory} is not empty")
    if problems:
        raise IncompleteExport("; ".join(problems))
    directory.mkdir(parents=True, exist_ok=True)
    try:
        for name in passed:
            data = {"dependencies": records[name]["dependencies"], "artifacts": records[name]["artifacts"],
                    **({"tests": records[name]["tests"]} if "tests" in records[name] else {}),
                    **({"seconds": records[name]["seconds"]}
                       if _seconds(records[name].get("seconds")) is not None else {})}
            (directory / f"{name}.json").write_text(json.dumps(data), encoding="utf-8")
    except OSError as error:
        shutil.rmtree(directory, ignore_errors=True)
        raise IncompleteExport(f"writing the lists failed ({error}); {directory} removed") from error
    return len(passed)


def shard_spec(text):
    match = re.fullmatch(r"(\d+)/(\d+)", text)
    if not match or not 1 <= int(match[1]) <= int(match[2]):
        raise argparse.ArgumentTypeError(f"--shard takes I/N with 1 <= I <= N, not {text!r}")
    return int(match[1]), int(match[2])


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    ours, rest = (argv[:argv.index("--")], argv[argv.index("--") + 1:]) if "--" in argv else (argv, [])
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--plan", metavar="FILE", help="write the shards the selection needs as JSON, and list them")
    action.add_argument("--shard", type=shard_spec, metavar="I/N", help="print the names in shard I of N")
    action.add_argument("--export-dependencies", metavar="DIR", type=Path,
                        help="write the dependency lists of the harnesses passed here into DIR (empty or new; no "
                             "selection). Only meaningful on a runner that started without parity state and ran "
                             "parity.py once; exits 1, writing nothing, when the export would be incomplete")
    parser.add_argument("--hosted", action="store_true",
                        help="leave out what hosted runners don't run (hosted_left_out), and list it")
    parser.add_argument("--known-failing", action="store_true",
                        help="with --hosted: keep tools/parity_hosts.json's known_failing harnesses in")
    args = parser.parse_args(ours)
    records = parity.load_state()["harnesses"]
    if args.export_dependencies:
        try:
            count = export_dependencies(records, parity.harnesses(), args.export_dependencies)
        except IncompleteExport as error:
            print(f"no dependency lists exported: {error}", file=sys.stderr)
            return 1
        print(f"{count} dependency lists written to {args.export_dependencies}")
        return 0
    names, left_out = selection(rest)
    if args.hosted:
        left_out.update(hosted_left_out(names, parity.host_config(), args.known_failing))
    for name, reason in left_out.items():
        print(f"not run here: {name}: {reason}", file=sys.stderr if args.shard else sys.stdout)
    names = [name for name in names if name not in left_out]
    groups = {name: probe_group(artifacts(name, records)) for name in names}
    seconds = harness_weights(names, records)
    if args.shard:
        index, count = args.shard
        for name in plan(names, groups, count, seconds)[index - 1][1]:
            print(name)
        return 0
    count = shards_needed(names, groups)
    if count > MATRIX_LIMIT:
        print(f"{len(names)} harnesses need {count} shards, more than the {MATRIX_LIMIT} jobs GitHub starts from one "
              "matrix: name fewer harnesses", file=sys.stderr)
        return 1
    shards = plan(names, groups, count, seconds) if names else []
    Path(args.plan).write_text(json.dumps({"shards": [{"group": group, "harnesses": harnesses}
                                                      for group, harnesses in shards], "left_out": left_out},
                                          indent=1) + "\n", encoding="utf-8")
    for index, (group, harnesses) in enumerate(shards, 1):
        print(f"shard {index}/{len(shards)} {group}: {len(harnesses)}: {' '.join(harnesses)}")
    print(f"{len(names)} harnesses in {len(shards)} shards: "
          + ", ".join(f"{sum(groups[name] == group for name in names)} {group}" for group in GROUPS))
    return 0


if __name__ == "__main__":
    sys.exit(main())
