#!/usr/bin/env python3
"""Interleaved A/B (and Callgrind) bench runner for world-generation examples.

Runs a worldgen `--example` bench binary on a Blacksmith testbox for a base
ref and a branch ref, interleaved (AB, BA, AB, ... pairs, so machine drift
cancels), and compares:

- wall time per chunk per generation stage (medians over the repeats), and
- instruction counts (`valgrind --tool=callgrind`, cachegrind fallback) on a
  small input, parsed to `{binary, ir_total, ir_by_function_top20}` JSON.

Oracle: the generated output must be byte-identical for a fixed seed/region.
For `chunkgen_bench` the oracle hash is the sha256 of the `--snapshot`
payloads (computed on the box, per run); for `gen_light_bench` it is the
bench's own `checksum`; for `region_write_bench` its `sha256`. If any
repeat of one binary produces a different hash, or the two arms differ, this
script exits non-zero and prints both hashes. A missing/empty output hash on
either arm (including a missing chunkgen `--snapshot` payload, which hashes
as empty -- never as sha256("")) fails the run. Benches without an output
hash (`palette_bench`, `deco_order_bench`, `perlin_volume_bench`) report
`output_sha256: null` and skip the oracle check, loudly noted as a gap
(see docs/worldgen-bench.md).

Everything that compiles or runs a bench happens on the testbox. Locally
this script only drives `blacksmith`, `ssh`/`rsync` and parses the small
result files it downloads. The box job runs detached (`nohup`); this script
polls for its DONE/FAIL files and sends `testbox run true` keepalives.

    # Wall-clock A/B, base = origin/main, branch = the synced worktree:
    python3 tools/worldgen_bench_ab.py --bench chunkgen_bench --pairs 4

    # Instruction counts on a small input (chunkgen --size 3 --threads 1):
    python3 tools/worldgen_bench_ab.py --mode callgrind --bench deco_order_bench

    # Both, against an explicit base ref:
    python3 tools/worldgen_bench_ab.py --mode both --base origin/main --pairs 4

    # Plumbing self-test: base == branch (same commit), hashes and Ir must
    # be identical; builds both arms into separate target dirs anyway.
    python3 tools/worldgen_bench_ab.py --self-test

Results (raw stdout/stderr per run, per-run meta JSON, binaries.sha256,
callgrind JSON, summary.json and the remote script) land in --out-dir
(default .local/worldgen-bench-ab/<timestamp>-<bench>-<mode>/, gitignored).

Exit codes: 0 = ran, oracle holds (when the bench has one), table printed;
1 = build/bench/oracle failure; 2 = usage or local setup failure.
"""

import argparse
import datetime
import json
import re
import shlex
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_RESOURCES = "/home/bob/Documents/horizon/.local/horizon-client/26.3"
BOX_HOME = ".local/horizon-client/26.3"  # on the box, under $HOME
JOB_DIR = "worldgen-ab"  # on the box, under $HOME

# bench name -> (cargo package, needs game resources, oracle kind)
PROFILES = {
    "chunkgen_bench": ("horizon-world", True, "snapshot-sha256"),
    "deco_order_bench": ("horizon-world", False, "none"),
    "palette_bench": ("horizon-world", False, "none"),
    "region_write_bench": ("horizon-world", False, "bench-sha256"),
    "gen_light_bench": ("horizon-client-lib", True, "bench-checksum"),
    "perlin_volume_bench": ("horizon-core", False, "none"),
}


def log(msg):
    print(f"[worldgen_bench_ab] {msg}", flush=True)


def run(cmd, cwd=None, timeout=None, check=True, capture=True):
    """Run a local command (blacksmith/git/ssh wrappers); return CompletedProcess."""
    if capture:
        proc = subprocess.run(cmd, cwd=cwd, timeout=timeout, text=True,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    else:
        proc = subprocess.run(cmd, cwd=cwd, timeout=timeout)
    if check and proc.returncode != 0:
        out = (proc.stdout or "") if capture else ""
        raise RuntimeError(f"command failed ({proc.returncode}): {shlex.join(cmd)}\n{out[-4000:]}")
    return proc


def git_out(*args):
    return run(["git", *args], cwd=ROOT).stdout.strip()


def resolve_ref(ref):
    """Local (sha, fetchable branch name or None) for a ref like origin/main or HEAD."""
    sha = git_out("rev-parse", f"{ref}^{{commit}}")
    fetch = None
    if ref == "HEAD":
        fetch = None
    elif ref.startswith("origin/"):
        fetch = ref[len("origin/"):]
    elif "/" not in ref and not re.fullmatch(r"[0-9a-f]{7,40}", ref):
        fetch = ref
    return sha, fetch


# --------------------------------------------------------------------------
# Callgrind parsing (also used on the box via --parse-callgrind)
# --------------------------------------------------------------------------

def _resolve_fn(rest, names):
    rest = rest.strip()
    m = re.match(r"\((\d+)\)\s*(.*)$", rest)
    if m:
        num, name = m.groups()
        if name:
            names[num] = name
            return name
        return names.get(num, f"fn#{num}")
    return rest


def parse_callgrind(path, label, tool):
    """Parse a callgrind/cachegrind outfile into {binary, ir_total, ir_by_function_top20}.

    Self Ir is summed per function from the cost lines directly under each
    `fn=` block (cost lines after a `cfn=`/`calls=` pair are the callee's
    inclusive call cost, not the caller's self cost, so they are skipped).
    `ir_total` comes from the `totals:`/`summary:` line when present.
    Names are demangled with c++filt when available (best effort).
    """
    text = Path(path).read_text(errors="replace")
    names = {}
    ir_by_fn = {}
    current = None
    in_call = False
    total = None
    summary = None
    for line in text.splitlines():
        if line.startswith("totals:"):
            m = re.search(r"totals:\s*(\d+)", line)
            if m:
                total = int(m.group(1))
        elif line.startswith("summary:"):
            m = re.search(r"summary:\s*(\d+)", line)
            if m:
                summary = int(m.group(1))
        elif line.startswith("fn="):
            current = _resolve_fn(line[3:], names)
            in_call = False
        elif line.startswith("cfn="):
            _resolve_fn(line[4:], names)  # register the callee's name for later fn=(id) refs
            in_call = True
        elif line.startswith("cob="):
            in_call = True
        elif line.startswith(("fl=", "fi=", "fe=", "calls=", "jump=", "jcnd=")):
            continue
        elif current is not None and not in_call:
            m = re.match(r"(?:\d+|\*)\s+(\d+)\b", line)
            if m:
                ir_by_fn[current] = ir_by_fn.get(current, 0) + int(m.group(1))
    if total is None:
        total = summary if summary is not None else sum(ir_by_fn.values())
    top = sorted(ir_by_fn.items(), key=lambda kv: -kv[1])[:20]
    top = [{"function": fn, "ir": ir} for fn, ir in top]
    filt = shutil.which("c++filt")
    if filt and top:
        try:
            proc = subprocess.run([filt], input="\n".join(t["function"] for t in top),
                                  capture_output=True, text=True, timeout=60)
            if proc.returncode == 0:
                for entry, demangled in zip(top, proc.stdout.splitlines()):
                    if demangled.strip():
                        entry["function"] = demangled.strip()
        except (OSError, subprocess.SubprocessError):
            pass
    return {"binary": label, "tool": tool, "ir_total": total,
            "ir_by_function_top20": top}


# --------------------------------------------------------------------------
# Remote (on-box) job script
# --------------------------------------------------------------------------

REMOTE_TEMPLATE = r"""#!/usr/bin/env bash
# Generated by tools/worldgen_bench_ab.py -- do not edit on the box.
set -uo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
JOB="$HOME/__JOB_DIR__"
RESOURCES="$HOME/__BOX_HOME__"
mkdir -p "$JOB/results" "$JOB/bins/base" "$JOB/bins/branch"
exec > >(tee -a "$JOB/run.log") 2>&1
echo "job start $(date -Is) bench=__BENCH__ mode=__MODE__ tool=__TOOL__"
fail() { echo "FAIL: $*" | tee "$JOB/status.log"; echo failed > "$JOB/FAIL"; exit 1; }
REPO="__CHECKOUT__"
[ -d "$REPO" ] || fail "checkout not found: $REPO"
PKG="__PACKAGE__"; EX="__EXAMPLE__"
BASE_SHA="__BASE_SHA__"; BASE_FETCH="__BASE_FETCH__"
BRANCH_SHA="__BRANCH_SHA__"; BRANCH_FETCH="__BRANCH_FETCH__"; BRANCH_WORKTREE="__BRANCH_WORKTREE__"
SEED="__SEED__"; SIZE="__SIZE__"; THREADS="__THREADS__"; CX="__CX__"; CZ="__CZ__"; DIM="__DIM__"
RADIUS="__RADIUS__"; EXTRA_ARGS=(__EXTRA_ARGS__)
build_one() {  # $1=label $2=srcdir $3=targetdir
  local label="$1" src="$2" tgt="$3"
  echo "=== build $label from $src (target $tgt) ==="
  ( cd "$src" && CARGO_TARGET_DIR="$tgt" cargo build --release --locked __CARGO_EXTRA__ -p "$PKG" --example "$EX" ) \
    >> "$JOB/build-$label.log" 2>&1 || fail "build $label (see build-$label.log)"
  mkdir -p "$JOB/bins/$label"
  cp "$tgt/release/examples/$EX" "$JOB/bins/$label/$EX" || fail "copy $label binary"
}
FETCH_DIR=""
fetch_ref() {  # $1=fetch-arg $2=sha $3=label ; sets FETCH_DIR (no subshell: fail must exit)
  local fetch="$1" sha="$2" label="$3"
  FETCH_DIR="$HOME/__JOB_DIR__-src-$label"
  git -C "$REPO" fetch -q origin "$fetch" >> "$JOB/build-$label.log" 2>&1 \
    || git -C "$REPO" fetch -q origin main >> "$JOB/build-$label.log" 2>&1 \
    || fail "git fetch for $label ($fetch)"
  git -C "$REPO" rev-parse -q --verify "$sha^{commit}" >/dev/null 2>&1 \
    || fail "$label sha $sha not present after fetch"
  rm -rf "$FETCH_DIR"
  git -C "$REPO" worktree prune >> "$JOB/build-$label.log" 2>&1 || true
  git -C "$REPO" worktree add -f --detach "$FETCH_DIR" "$sha" >> "$JOB/build-$label.log" 2>&1 \
    || fail "worktree add for $label"
}
# branch first (the synced worktree), then base (pristine fetch)
if [ "$BRANCH_WORKTREE" = "1" ]; then
  build_one branch "$REPO" "$HOME/target-branch-ab"
else
  fetch_ref "$BRANCH_FETCH" "$BRANCH_SHA" branch
  build_one branch "$FETCH_DIR" "$HOME/target-branch-ab"
fi
fetch_ref "$BASE_FETCH" "$BASE_SHA" base
build_one base "$FETCH_DIR" "$HOME/target-base-ab"
(cd "$JOB/bins" && sha256sum "base/$EX" "branch/$EX") > "$JOB/binaries.sha256" 2>&1 \
  || fail "sha256sum binaries"
cat "$JOB/binaries.sha256"
BASE_BIN="$JOB/bins/base/$EX"; BRANCH_BIN="$JOB/bins/branch/$EX"
mkdir -p "$JOB/work"
wall_args() {  # $1=snapshot-base $2=scratch-dir
  case "__BENCH__" in
    chunkgen_bench) echo "$RESOURCES --seed $SEED --size $SIZE --threads $THREADS --center $CX $CZ --dimension $DIM --json --no-map --snapshot $1" ;;
    gen_light_bench) echo "$RESOURCES --seed $SEED --radius $RADIUS --threads $THREADS --repeat 1 --json" ;;
    palette_bench) echo "--json --repeats 7" ;;
    region_write_bench) echo "$2" ;;
    deco_order_bench) echo "32 32" ;;
    perlin_volume_bench) echo "" ;;
  esac
}
small_args() {  # $1=work-dir (scratch is $1/scratch, snapshot base $1/snap)
  case "__BENCH__" in
    chunkgen_bench) echo "$RESOURCES --seed $SEED --size 3 --threads 1 --json --no-map --snapshot $1/snap" ;;
    gen_light_bench) echo "$RESOURCES --seed $SEED --radius 3 --threads 1 --repeat 1 --json" ;;
    palette_bench) echo "--json --repeats 1" ;;
    region_write_bench) echo "$1/scratch" ;;
    deco_order_bench) echo "32 32" ;;
    perlin_volume_bench) echo "" ;;
  esac
}
output_hash() {  # $1=profile-hash-kind $2=stdout-file $3=snapshot-base
  case "$1" in
    # Missing/empty snapshot payloads must yield an EMPTY hash (the local
    # oracle check then fails), never sha256("") -- hashing an empty stream
    # would give both arms the same e3b0... "hash" and pass silently.
    snapshot-sha256) if [ -s "$3-terrain.bin" ] && [ -s "$3-decorated.bin" ]; then cat "$3-terrain.bin" "$3-decorated.bin" | sha256sum | cut -d' ' -f1; else echo ""; fi ;;
    bench-checksum) grep -o '"checksum": "[0-9a-f]*"' "$2" | head -n1 | grep -o '[0-9a-f]*' ;;
    bench-sha256) grep -o '"sha256": "[0-9a-f]*"' "$2" | head -n1 | grep -o '[0-9a-f]*' ;;
    *) echo "" ;;
  esac
}
run_wall() {  # $1=seq $2=arm
  local seq="$1" arm="$2" bin="$3"
  local dir="$JOB/work/run-$seq-$arm"; mkdir -p "$dir"
  local out="$JOB/results/$seq-$arm.stdout" err="$JOB/results/$seq-$arm.stderr"
  local snap="$dir/snap" scratch="$dir/scratch"; mkdir -p "$scratch"
  local args; args=$(wall_args "$snap" "$scratch")
  # word-splitting intentional: arg lists are flat tokens by construction
  "$bin" $args "${EXTRA_ARGS[@]}" >"$out" 2>"$err"
  local code=$?
  local hash=""; hash=$(output_hash "__HASH_KIND__" "$out" "$snap")
  rm -rf "$dir"
  printf '{"seq": %s, "arm": "%s", "exit_code": %s, "output_sha256": "%s"}\n' \
    "$seq" "$arm" "$code" "$hash" > "$JOB/results/$seq-$arm.meta.json"
  [ "$code" = 0 ] || fail "bench run seq=$seq arm=$arm exit=$code (see $seq-$arm.stderr)"
  echo "wall seq=$seq arm=$arm ok hash=$hash"
}
ensure_valgrind() {
  if command -v valgrind >/dev/null 2>&1; then return 0; fi
  echo "valgrind missing; installing..."
  ( sudo -n apt-get update -qq && sudo -n apt-get install -y -qq valgrind ) >> "$JOB/build-valgrind.log" 2>&1 \
    || echo "apt-get install valgrind failed (see build-valgrind.log)" >> "$JOB/build-valgrind.log"
  command -v valgrind >/dev/null 2>&1
}
run_callgrind() {  # $1=arm $2=bin
  local arm="$1" bin="$2" tool="__TOOL__"
  local dir="$JOB/work/cg-$arm"; mkdir -p "$dir/scratch"
  local cgout="$JOB/results/callgrind.$arm.out"
  local args; args=$(small_args "$dir")
  if [ "$tool" = "auto" ]; then tool="callgrind"; fi
  if ! ensure_valgrind; then fail "valgrind unavailable and install failed"; fi
  if [ "$tool" = "cachegrind" ]; then
    valgrind --tool=cachegrind --cachegrind-out-file="$cgout" "$bin" $args "${EXTRA_ARGS[@]}" \
      > "$JOB/results/callgrind-$arm.stdout" 2> "$JOB/results/callgrind-$arm.stderr" \
      || fail "cachegrind run failed for $arm"
  else
    valgrind --tool=callgrind --cache-sim=no --branch-sim=no --collect-jumps=no \
      --callgrind-out-file="$cgout" "$bin" $args "${EXTRA_ARGS[@]}" \
      > "$JOB/results/callgrind-$arm.stdout" 2> "$JOB/results/callgrind-$arm.stderr"
    local code=$?
    if [ "$code" != 0 ] && [ "__TOOL__" = "auto" ]; then
      echo "callgrind failed (exit $code); falling back to cachegrind"
      tool="cachegrind"
      valgrind --tool=cachegrind --cachegrind-out-file="$cgout" "$bin" $args "${EXTRA_ARGS[@]}" \
        > "$JOB/results/callgrind-$arm.stdout" 2> "$JOB/results/callgrind-$arm.stderr" \
        || fail "cachegrind fallback failed for $arm"
    elif [ "$code" != 0 ]; then
      fail "callgrind run failed for $arm (exit $code)"
    fi
  fi
  python3 "$JOB/worldgen_bench_ab.py" --parse-callgrind "$cgout" \
    --binary-label "$EX ($arm)" --tool "$tool" \
    > "$JOB/results/callgrind-$arm.json" || fail "parse callgrind output for $arm"
  # Oracle hash for this arm too: callgrind mode must not skip the check a
  # missing/empty hash on either arm fails the run locally.
  local cg_hash=""; cg_hash=$(output_hash "__HASH_KIND__" "$JOB/results/callgrind-$arm.stdout" "$dir/snap")
  printf '{"arm": "%s", "exit_code": 0, "output_sha256": "%s"}\n' \
    "$arm" "$cg_hash" > "$JOB/results/callgrind-$arm.meta.json"
  rm -rf "$dir"
  echo "callgrind arm=$arm tool=$tool ok"
}
case "__MODE__" in
  wall|both)
    for token in __SEQ__; do
      seq="${token%%:*}"; arm="${token##*:}"
      if [ "$arm" = "base" ]; then run_wall "$seq" base "$BASE_BIN"; else run_wall "$seq" branch "$BRANCH_BIN"; fi
    done ;;
esac
case "__MODE__" in
  callgrind|both)
    run_callgrind base "$BASE_BIN"
    run_callgrind branch "$BRANCH_BIN" ;;
esac
echo done > "$JOB/DONE"
echo "job done $(date -Is)"
"""


def remote_script(args, checkout, base_sha, base_fetch, branch_sha, branch_fetch, seq):
    pkg, _needs, hash_kind = PROFILES[args.bench]
    extra = " ".join(shlex.quote(a) for a in args.bench_arg)
    repl = {
        "__JOB_DIR__": JOB_DIR, "__BOX_HOME__": BOX_HOME, "__CHECKOUT__": checkout,
        "__BENCH__": args.bench, "__MODE__": args.mode, "__TOOL__": args.tool,
        "__PACKAGE__": pkg, "__EXAMPLE__": args.bench,
        "__BASE_SHA__": base_sha, "__BASE_FETCH__": base_fetch or "main",
        "__BRANCH_SHA__": branch_sha, "__BRANCH_FETCH__": branch_fetch or "main",
        "__BRANCH_WORKTREE__": "0" if branch_fetch else "1",
        "__SEED__": str(args.seed), "__SIZE__": str(args.size), "__THREADS__": str(args.threads),
        "__CX__": str(args.center[0]), "__CZ__": str(args.center[1]), "__DIM__": args.dimension,
        "__RADIUS__": str(args.radius), "__EXTRA_ARGS__": extra,
        "__CARGO_EXTRA__": args.cargo_extra, "__HASH_KIND__": hash_kind,
        "__SEQ__": " ".join(seq),
    }
    script = REMOTE_TEMPLATE
    for k, v in repl.items():
        script = script.replace(k, v)
    leftover = re.findall(r"__[A-Z_]+__", script)
    if leftover:
        raise RuntimeError(f"unsubstituted remote tokens: {sorted(set(leftover))}")
    return script


def alternating_seq(pairs):
    """AB, BA, AB, BA ... as (seq, arm) tokens; consecutive pairs read ABBA."""
    tokens = []
    seq = 0
    for i in range(pairs):
        order = ("base", "branch") if i % 2 == 0 else ("branch", "base")
        for arm in order:
            tokens.append(f"{seq}:{arm}")
            seq += 1
    return tokens


# --------------------------------------------------------------------------
# Local analysis of downloaded results
# --------------------------------------------------------------------------

def median_or_none(values):
    return statistics.median(values) if values else None


def mad_over_median(values):
    if not values:
        return None
    med = statistics.median(values)
    mad = statistics.median([abs(v - med) for v in values])
    if med == 0:
        return 0.0 if mad == 0 else None
    return mad / abs(med)


def parse_bench_lines(stdout_path):
    rows = []
    for line in Path(stdout_path).read_text(errors="replace").splitlines():
        if line.startswith("BENCH "):
            try:
                rows.append(json.loads(line[len("BENCH "):]))
            except json.JSONDecodeError:
                pass
    return rows


def check_hashes(runs, profile, where="wall"):
    """Oracle: (hashes by arm, ok, notes) for a list of per-run meta dicts.

    A missing/empty output hash on EITHER arm fails (ok=False) whenever the
    bench profile has a hash kind -- it must never pass silently. Repeats of
    one arm must agree, and base must equal branch.
    """
    notes = []
    hashes = {}
    ok = True
    for r in runs:
        if r.get("exit_code", 0) != 0:
            ok = False
            notes.append(f"{where} run arm={r.get('arm')} seq={r.get('seq')} exited {r.get('exit_code')}")
        h = r.get("output_sha256") or None
        if h:
            if hashes.setdefault(r["arm"], h) != h:
                ok = False
                notes.append(f"NONDETERMINISTIC arm={r['arm']}: hash {h} != {hashes[r['arm']]}")
    hash_kind = PROFILES.get(profile, (None, None, "none"))[2]
    if hash_kind != "none":
        for r in runs:
            if not r.get("output_sha256"):
                ok = False
                notes.append(f"MISSING output hash: {where} seq={r.get('seq')} arm={r.get('arm')} (bench {profile})")
        if set(hashes) != {"base", "branch"}:
            ok = False
            notes.append(f"output hash missing for an arm (have {sorted(hashes)})")
    if len(hashes) == 2:
        if hashes["base"] != hashes["branch"]:
            ok = False
            notes.append(f"ORACLE MISMATCH base hash {hashes['base']} != branch hash {hashes['branch']}")
    elif not hashes and hash_kind == "none":
        notes.append(f"bench {profile} has no output hash; oracle check skipped (gap)")
    return hashes, ok, notes


def analyze_wall(results_dir, profile):
    """Return (summary dict, oracle_ok bool, notes list)."""
    notes = []
    metas = sorted(results_dir.glob("*.meta.json"))
    metas = [p for p in metas if not p.name.startswith("callgrind-")]
    if not metas:
        return {"runs": []}, False, ["no wall runs found"]
    runs = [json.loads(p.read_text()) for p in metas]
    hashes, oracle_ok, notes = check_hashes(runs, profile, where="wall")
    for r in runs:
        r["_stdout"] = results_dir / f"{r['seq']}-{r['arm']}.stdout"
    # Per-phase wall times from BENCH lines.
    phases = {}
    for r in runs:
        if not r["_stdout"].exists():
            continue
        for row in parse_bench_lines(r["_stdout"]):
            phase = row.get("phase", profile)
            wall = row.get("wall_s")
            chunks = row.get("chunks") or row.get("columns")
            if wall is None:
                if "ns_per_chunk" in row:
                    wall = row["ns_per_chunk"] * 1e-9
                    chunks = 1
                else:
                    continue
            phases.setdefault(phase, {}).setdefault(r["arm"], []).append(
                {"ns_per_chunk": (wall * 1e9 / chunks) if chunks else None,
                 "wall_s": wall, **{k: v for k, v in row.items()
                                    if isinstance(v, (int, float)) and k not in ("wall_s",)}})
    summary = {"arms": {}, "phases": {}}
    for arm, h in hashes.items():
        summary["arms"][arm] = {"output_sha256": h}
    for phase, by_arm in phases.items():
        entry = {}
        for arm in ("base", "branch"):
            rows = by_arm.get(arm, [])
            ns = [r["ns_per_chunk"] for r in rows if r.get("ns_per_chunk") is not None]
            entry[arm] = {"runs": len(rows),
                          "median_ns_per_chunk": median_or_none(ns),
                          "mad_over_median_ns_per_chunk": mad_over_median(ns),
                          "median_wall_s": median_or_none([r["wall_s"] for r in rows])}
            # per-stage medians (chunkgen StageTimings fields, *_ms_chunk)
            stages = {}
            for key in rows[0] if rows else []:
                if key.endswith(("_ms_chunk", "_s")) and key != "wall_s":
                    vals = [r[key] for r in rows if isinstance(r.get(key), (int, float))]
                    if vals:
                        stages[key] = median_or_none(vals)
            entry[arm]["stages_median"] = stages
        b, t = entry["base"]["median_ns_per_chunk"], entry["branch"]["median_ns_per_chunk"]
        entry["delta_pct"] = ((t - b) / b * 100.0) if (b and t) else None
        summary["phases"][phase] = entry
    clean_runs = [{k: v for k, v in r.items() if not k.startswith("_")} for r in runs]
    summary["runs"] = clean_runs
    return summary, oracle_ok, notes


def analyze_callgrind(results_dir):
    out = {}
    for arm in ("base", "branch"):
        p = results_dir / f"callgrind-{arm}.json"
        if p.exists():
            out[arm] = json.loads(p.read_text())
    return out


def print_report(wall, callgrind, notes):
    print("\n## worldgen A/B summary\n")
    for n in notes:
        print(f"note: {n}")
    if wall and wall.get("phases"):
        print("| phase | arm | runs | median ns/chunk | MAD/median | median wall s |")
        print("|---|---|---|---|---|---|")
        for phase, entry in wall["phases"].items():
            for arm in ("base", "branch"):
                a = entry[arm]
                ns = a["median_ns_per_chunk"]
                print(f"| {phase} | {arm} | {a['runs']} | "
                      f"{ns:,.0f} |" if ns is not None else f"| {phase} | {arm} | {a['runs']} | - |", end="")
                mad = a["mad_over_median_ns_per_chunk"]
                print(f" {mad:.3f} | {a['median_wall_s']:.3f} |" if mad is not None and a["median_wall_s"] else " - | - |")
            d = entry.get("delta_pct")
            if d is not None:
                print(f"\nphase `{phase}`: branch vs base median ns/chunk delta {d:+.2f}%")
            for arm in ("base", "branch"):
                for k, v in entry[arm].get("stages_median", {}).items():
                    print(f"  {phase} {arm} {k}: {v:.4g}")
        for arm, info in wall.get("arms", {}).items():
            print(f"arm `{arm}` output_sha256: {info['output_sha256']}")
    if callgrind:
        print("\n### instruction counts (small input)\n")
        print("| arm | tool | Ir total |")
        print("|---|---|---|")
        for arm, cg in callgrind.items():
            print(f"| {arm} | {cg.get('tool')} | {cg['ir_total']:,} |")
        b = callgrind.get("base", {}).get("ir_total")
        t = callgrind.get("branch", {}).get("ir_total")
        if b and t:
            print(f"\nIr delta (branch-base): {t-b:+,} ({(t-b)/b*100:+.2f}%)")
        by_fn = {}
        for arm, cg in callgrind.items():
            for e in cg.get("ir_by_function_top20", []):
                by_fn.setdefault(e["function"], {})[arm] = e["ir"]
        print("\n| function (top by base Ir) | base Ir | branch Ir | delta |")
        print("|---|---|---|---|")
        for fn, arms in sorted(by_fn.items(), key=lambda kv: -kv[1].get("base", 0))[:20]:
            bv, tv = arms.get("base", 0), arms.get("branch", 0)
            print(f"| `{fn}` | {bv:,} | {tv:,} | {tv-bv:+,} |")


# --------------------------------------------------------------------------
# Testbox driver
# --------------------------------------------------------------------------

def testbox_warmup():
    proc = run(["blacksmith", "testbox", "warmup", "testbox.yml", "--ref",
                "testbox/agents", "--idle-timeout", "15"], cwd=ROOT, timeout=300)
    m = re.search(r"tbx_[a-z0-9]+", proc.stdout)
    if not m:
        raise RuntimeError(f"could not parse testbox id from warmup output:\n{proc.stdout[-2000:]}")
    return m.group(0)


def testbox_run(box_id, remote_cmd, timeout=1800):
    return run(["blacksmith", "testbox", "run", "--id", box_id, remote_cmd],
               cwd=ROOT, timeout=timeout, check=False)


def connection(box_id):
    path = Path.home() / ".blacksmith" / "testboxes" / box_id / "connection.json"
    for _ in range(30):
        if path.exists():
            return json.loads(path.read_text()), path.parent
        testbox_run(box_id, "true", timeout=600)
    raise RuntimeError(f"connection.json never appeared for {box_id}")


def binaries_differ(results_dir):
    p = results_dir / "binaries.sha256"
    if not p.exists():
        return None
    hashes = []
    for line in p.read_text().splitlines():
        parts = line.split()
        if parts:
            hashes.append(parts[0])
    if len(hashes) >= 2:
        return hashes[0] != hashes[1]
    return None


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--bench", default="chunkgen_bench", choices=sorted(PROFILES))
    ap.add_argument("--mode", default="wall", choices=["wall", "callgrind", "both"])
    ap.add_argument("--tool", default="auto", choices=["auto", "callgrind", "cachegrind"],
                    help="callgrind mode tool; auto = callgrind, cachegrind fallback")
    ap.add_argument("--base", default="origin/main")
    ap.add_argument("--branch", default="HEAD",
                    help="HEAD = build the synced worktree; else a fetched ref")
    ap.add_argument("--pairs", type=int, default=4)
    ap.add_argument("--seed", type=int, default=0)
    ap.add_argument("--size", type=int, default=16, help="chunkgen_bench --size (N x N chunks)")
    ap.add_argument("--threads", type=int, default=2)
    ap.add_argument("--center", type=int, nargs=2, default=[0, 0])
    ap.add_argument("--dimension", default="overworld")
    ap.add_argument("--radius", type=int, default=12, help="gen_light_bench --radius")
    ap.add_argument("--bench-arg", action="append", default=[], dest="bench_arg")
    ap.add_argument("--cargo-extra", default="")
    ap.add_argument("--resources", default=DEFAULT_RESOURCES)
    ap.add_argument("--out-dir", default=None)
    ap.add_argument("--box-id", default=None)
    ap.add_argument("--keep-box", action="store_true")
    ap.add_argument("--allow-identical", action="store_true",
                    help="do not fail when base/branch binaries hash identically (self-test)")
    ap.add_argument("--skip-data-sync", action="store_true")
    ap.add_argument("--timeout-minutes", type=int, default=50)
    ap.add_argument("--poll-seconds", type=int, default=20)
    ap.add_argument("--self-test", action="store_true",
                    help="base==branch plumbing test: HEAD vs HEAD, allow-identical, pairs=2, size=3, mode=both")
    ap.add_argument("--analyze-only", default=None, metavar="RESULTS_DIR",
                    help="re-analyse a downloaded results dir (oracle + report), no testbox; exit nonzero on oracle failure")
    ap.add_argument("--parse-callgrind", default=None, help="parse a callgrind/cachegrind outfile to JSON and exit")
    ap.add_argument("--binary-label", default="binary")
    args = ap.parse_args(argv)

    if args.self_test:
        args.base = args.branch = "HEAD"
        args.allow_identical = True
        args.pairs = 2
        args.size = 3
        args.mode = "both"
        log("self-test: base==branch==HEAD (worktree), mode=both, pairs=2, size=3")

    if args.parse_callgrind:
        print(json.dumps(parse_callgrind(args.parse_callgrind, args.binary_label,
                                         "cachegrind" if args.tool == "cachegrind" else "callgrind"),
                         indent=1))
        return 0

    if args.analyze_only:
        results_dir = Path(args.analyze_only)
        if not results_dir.is_dir():
            print(f"analyze-only: no such results dir: {results_dir}", file=sys.stderr)
            return 2
        notes = []
        wall_summary, rc = {}, 0
        wall_metas = [p for p in sorted(results_dir.glob("*.meta.json"))
                      if not p.name.startswith("callgrind-")]
        if wall_metas:
            wall_summary, oracle_ok, wall_notes = analyze_wall(results_dir, args.bench)
            notes += wall_notes
            rc = 0 if oracle_ok else 1
        cg_metas = [json.loads(p.read_text()) for p in sorted(results_dir.glob("callgrind-*.meta.json"))]
        if cg_metas:
            _h, cg_ok, cg_notes = check_hashes(cg_metas, args.bench, where="callgrind")
            notes += cg_notes
            rc = rc or (0 if cg_ok else 1)
        if not wall_metas and not cg_metas:
            print("analyze-only: no *.meta.json / callgrind-*.meta.json in results dir", file=sys.stderr)
            return 2
        callgrind = analyze_callgrind(results_dir)
        if callgrind and set(callgrind) != {"base", "branch"}:
            notes.append("callgrind JSON missing for an arm")
            rc = 1
        print_report(wall_summary, callgrind, notes)
        print(f"\nanalyze-only exit_code: {rc}")
        return rc

    if args.pairs < 1:
        ap.error("--pairs must be >= 1")
    # Local checkout sanity: this script must live at <toplevel>/tools/, and
    # git's own --show-toplevel must agree with ROOT -- fail loudly before
    # warming a box if the worktree layout is not what we think it is.
    local_top = Path(git_out("rev-parse", "--show-toplevel")).resolve()
    if local_top != ROOT:
        print(f"local checkout mismatch: git rev-parse --show-toplevel = {local_top}, "
              f"script root = {ROOT}; refusing to run", file=sys.stderr)
        return 2
    _pkg, needs_resources, _hk = PROFILES[args.bench]
    if needs_resources and not args.skip_data_sync and not Path(args.resources, "facts.json").exists():
        print(f"resources not found at {args.resources} (facts.json missing); "
              "pass --resources or --skip-data-sync", file=sys.stderr)
        return 2

    base_sha, base_fetch = resolve_ref(args.base)
    branch_sha, branch_fetch = resolve_ref(args.branch)
    if branch_fetch is None and args.branch != "HEAD":
        branch_fetch = branch_sha  # fetch by sha on the box
    seq = alternating_seq(args.pairs)
    ts = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out_dir = Path(args.out_dir) if args.out_dir else ROOT / ".local" / "worldgen-bench-ab" / f"{ts}-{args.bench}-{args.mode}"
    (out_dir / "results").mkdir(parents=True, exist_ok=True)
    log(f"base={args.base} ({base_sha[:12]}, fetch={base_fetch}) "
        f"branch={args.branch} ({branch_sha[:12]}, fetch={branch_fetch}) seq={' '.join(seq)}")
    log(f"out-dir={out_dir}")

    box_id = args.box_id
    own_box = box_id is None
    ssh = None
    started = time.monotonic()
    try:
        if own_box:
            box_id = testbox_warmup()
            log(f"testbox {box_id}")
        conn, conn_dir = connection(box_id)
        host = f"runner@{conn['ip']}"
        ssh = ["ssh", "-i", str(conn_dir / "id_ed25519"), "-p", str(conn["ssh_port"]),
               "-o", f"UserKnownHostsFile={conn_dir}/known_hosts",
               "-o", "StrictHostKeyChecking=accept-new", "-o", "BatchMode=yes", host]

        def remote(cmd, timeout=120):
            return run([*ssh, cmd], timeout=timeout, check=False)

        # Boot the box + learn the synced checkout path (also writes connection.json).
        # Detection is VERIFIED, not guessed from path-looking lines: the box
        # prints an explicit TOP=<git rev-parse --show-toplevel> marker, and a
        # candidate only counts if `git -C <cand> rev-parse --show-toplevel`
        # on the box returns exactly <cand> and <cand>/.github/workflows/testbox.yml exists.
        # Any disagreement fails loudly instead of building in the wrong tree.
        boot = testbox_run(box_id, "pwd; echo TOP=$(git rev-parse --show-toplevel)", timeout=1200)
        candidates = []
        m_top = re.search(r"^TOP=(/\S+)", boot.stdout or "", re.M)
        if m_top:
            candidates.append(m_top.group(1).strip())
        candidates += [ln.strip() for ln in (boot.stdout or "").splitlines()
                       if ln.strip().startswith("/") and " " not in ln.strip()
                       and ln.strip() not in candidates]

        def verify_checkout(cand):
            # ssh prints a "Warning: Permanently added ... to known hosts"
            # line (stderr merged into stdout by run()) -- parse only the
            # real payload lines, never string-compare the raw blob.
            def payload(out):
                return [ln.strip() for ln in (out or "").splitlines()
                        if ln.strip() and not ln.strip().startswith("Warning:")]
            q = shlex.quote(cand)
            top_lines = payload(remote(f"git -C {q} rev-parse --show-toplevel").stdout)
            top = top_lines[-1] if top_lines else ""
            has_yml = "yes" in payload(remote(
                f"test -f {q}/.github/workflows/testbox.yml && echo yes").stdout)
            return top == cand, has_yml, top

        checkout = None
        tried = []
        for cand in candidates:
            is_top, has_yml, top = verify_checkout(cand)
            tried.append(f"{cand} (show-toplevel={top!r}, testbox.yml={has_yml})")
            if is_top and has_yml:
                checkout = cand
                break
        if not checkout:
            raise RuntimeError(f"could not verify box checkout path; boot candidates tried:\n"
                               + "\n".join(tried)
                               + f"\nboot output tail:\n{(boot.stdout or '')[-2000:]}")
        # Cross-check the winner one more time, explicitly.
        is_top, has_yml, top = verify_checkout(checkout)
        if not (is_top and has_yml):
            raise RuntimeError(f"box checkout verification FAILED for {checkout}: "
                               f"git -C rev-parse --show-toplevel gave {top!r}, testbox.yml={has_yml}; "
                               "refusing to build in an unverified tree")
        log(f"box checkout (verified: git -C rev-parse --show-toplevel == {checkout}, .github/workflows/testbox.yml present): {checkout}")

        job = f"{JOB_DIR}"
        if needs_resources and not args.skip_data_sync:
            remote(f"mkdir -p ~/.local/horizon-client")
            log("rsyncing game resources to ~/.local/horizon-client/26.3 on the box ...")
            rsync_cmd = ["rsync", "-aL", "-e", shlex.join(ssh[:-1]), f"{args.resources.rstrip('/')}/", f"{host}:.local/horizon-client/26.3/"]
            run(rsync_cmd, timeout=1200)
        remote(f"mkdir -p ~/{job} && rm -f ~/{job}/DONE ~/{job}/FAIL")
        # Ship the helper (for --parse-callgrind on the box) and the remote script.
        run(["rsync", "-a", "-e", shlex.join(ssh[:-1]), str(Path(__file__).resolve()),
             f"{host}:{job}/worldgen_bench_ab.py"], timeout=300)
        script = remote_script(args, checkout, base_sha, base_fetch, branch_sha, branch_fetch, seq)
        (out_dir / "remote_run.sh").write_text(script)
        run(["rsync", "-a", "-e", shlex.join(ssh[:-1]), str(out_dir / "remote_run.sh"),
             f"{host}:{job}/run.sh"], timeout=300)
        remote(f"chmod +x ~/{job}/run.sh")

        # Detached launch: stdin is /dev/null FIRST, then stdout/stderr to the
        # log, so the background job holds none of the ssh channel's fds and
        # the ssh call returns at once instead of hanging until the job ends.
        # `cd ...;` (not `cd ... && ... &`, which would background the whole
        # && list) keeps the background operator on the nohup alone.
        launch = remote(f"cd ~/{job}; nohup bash run.sh </dev/null >launch.log 2>&1 & echo pid=$!", timeout=120)
        if launch.returncode != 0 or "pid=" not in (launch.stdout or ""):
            raise RuntimeError(f"failed to launch remote job:\n{(launch.stdout or '')[-2000:]}")
        log(f"remote job launched detached ({(launch.stdout or '').strip()}); polling for DONE/FAIL ...")

        deadline = time.monotonic() + args.timeout_minutes * 60
        last_keepalive = time.monotonic()
        status = None
        while time.monotonic() < deadline:
            probe = remote(f"test -f ~/{job}/DONE && echo DONE; test -f ~/{job}/FAIL && echo FAIL",
                           timeout=120).stdout or ""
            if "FAIL" in probe:
                status = "FAIL"
                break
            if "DONE" in probe:
                status = "DONE"
                break
            if time.monotonic() - last_keepalive > 300:
                testbox_run(box_id, "true", timeout=600)  # keepalive vs 15-min idle death
                last_keepalive = time.monotonic()
            time.sleep(args.poll_seconds)
        if status is None:
            raise RuntimeError(f"remote job did not finish within {args.timeout_minutes} min; "
                               f"box {box_id} left running (see --keep-box)")
        log(f"remote job status: {status}")
        # Copy results back immediately, whatever happened.
        run(["rsync", "-a", "-e", shlex.join(ssh[:-1]),
             f"{host}:{job}/results/", str(out_dir / "results") + "/"], timeout=1200, check=False)
        for name in ("binaries.sha256", "run.log", "status.log", "build-base.log", "build-branch.log"):
            run(["rsync", "-a", "-e", shlex.join(ssh[:-1]), f"{host}:{job}/{name}",
                 str(out_dir / name)], timeout=600, check=False)
        if status != "DONE":
            tail = (out_dir / "run.log")
            print(((tail.read_text(errors="replace")[-4000:] if tail.exists() else "(no run.log)")), file=sys.stderr)
            print(f"remote job FAILED; logs in {out_dir} (box {box_id})", file=sys.stderr)
            return 1

        differ = binaries_differ(out_dir)
        summary = {"bench": args.bench, "mode": args.mode, "base": args.base, "base_sha": base_sha,
                   "branch": args.branch, "branch_sha": branch_sha, "pairs": args.pairs,
                   "seed": args.seed, "size": args.size, "threads": args.threads,
                   "binaries_differ": differ, "box_id": box_id,
                   "elapsed_min": round((time.monotonic() - started) / 60, 1)}
        rc = 0
        if differ is False and not args.allow_identical:
            print("FAIL: base and branch binaries are byte-identical; refusing to compare "
                  "(stale copy or wrong refs). Pass --allow-identical for a plumbing self-test.", file=sys.stderr)
            rc = 1
        elif differ is False:
            print("note: binaries are byte-identical (--allow-identical); hashes/Ir must match exactly.")
        notes = []
        wall_summary, oracle_ok, wall_notes = ({}, True, [])
        if args.mode in ("wall", "both"):
            wall_summary, oracle_ok, wall_notes = analyze_wall(out_dir / "results", args.bench)
            notes += wall_notes
            if not oracle_ok:
                rc = 1
        callgrind = analyze_callgrind(out_dir / "results") if args.mode in ("callgrind", "both") else {}
        if args.mode in ("callgrind", "both"):
            if set(callgrind) != {"base", "branch"}:
                notes.append("callgrind JSON missing for an arm")
                rc = 1
            elif differ is False or args.allow_identical:
                # Same code on both arms: Ir totals must agree -- but not
                # bit-exactly. Two runs of the identical binary vary by
                # ~0.004% (allocator/ASLR) in practice, so allow 0.1%.
                b_ir = callgrind["base"]["ir_total"]
                t_ir = callgrind["branch"]["ir_total"]
                rel = abs(t_ir - b_ir) / b_ir if b_ir else 0.0
                if rel > 0.001:
                    notes.append(f"identical-code arms but Ir totals differ by {rel*100:.3f}% "
                                 "(>0.1% tolerance; nondeterministic profile?)")
                    rc = 1
                elif rel > 0:
                    notes.append(f"identical-code arms: Ir totals differ by {rel*100:.3f}% "
                                 "(within 0.1% same-binary variance)")
            # Callgrind runs carry their own output hashes; a missing/empty
            # hash on either arm fails here just like in wall mode.
            cg_metas = [json.loads(p.read_text())
                        for p in sorted((out_dir / "results").glob("callgrind-*.meta.json"))]
            _cg_hashes, cg_ok, cg_notes = check_hashes(cg_metas, args.bench, where="callgrind")
            notes += cg_notes
            if not cg_ok:
                rc = 1
            summary["callgrind"] = {a: {"tool": c.get("tool"), "ir_total": c["ir_total"]} for a, c in callgrind.items()}
            summary["callgrind_output_sha256"] = _cg_hashes
        summary["wall"] = wall_summary
        summary["exit_code"] = rc
        (out_dir / "summary.json").write_text(json.dumps(summary, indent=1) + "\n")
        print_report(wall_summary, callgrind, notes)
        print(f"\nsummary: {out_dir / 'summary.json'}")
        return rc
    finally:
        if own_box and box_id and not args.keep_box:
            log(f"stopping testbox {box_id}")
            run(["blacksmith", "testbox", "stop", "--id", box_id], timeout=300, check=False)
        elif box_id:
            log(f"box {box_id} kept (--keep-box or reused)")


if __name__ == "__main__":
    try:
        sys.exit(main())
    except RuntimeError as e:
        print(f"error: {e}", file=sys.stderr)
        sys.exit(1)
