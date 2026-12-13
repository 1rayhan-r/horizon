#!/usr/bin/env bash
# Run the asset-free headless baseline on a Blacksmith testbox and download its report.
#
# Usage:
#   tools/testbox_headless_baseline.sh NAME [--repeats N] [--runs N] [--skip-tests] [--idle-timeout N]
set -euo pipefail

usage() {
  sed -n '2,7p' "$0"
}

if [ "$#" -eq 1 ] && { [ "$1" = "--help" ] || [ "$1" = "-h" ]; }; then
  usage
  exit 0
fi

if ! command -v blacksmith >/dev/null 2>&1; then
  echo "blacksmith CLI is required" >&2
  exit 2
fi
if [ "$#" -lt 1 ]; then
  usage >&2
  exit 2
fi

name=$1
shift
if [[ ! "$name" =~ ^[A-Za-z0-9_-]+$ ]]; then
  echo "NAME must contain only letters, numbers, underscores, and hyphens" >&2
  exit 2
fi

repeats=7
runs=1
idle_timeout=5
skip_tests=0
while [ "$#" -gt 0 ]; do
  case $1 in
    --repeats)
      [ "$#" -ge 2 ] || { echo "--repeats needs a value" >&2; exit 2; }
      repeats=$2
      shift 2
      ;;
    --runs)
      [ "$#" -ge 2 ] || { echo "--runs needs a value" >&2; exit 2; }
      runs=$2
      shift 2
      ;;
    --idle-timeout)
      [ "$#" -ge 2 ] || { echo "--idle-timeout needs a value" >&2; exit 2; }
      idle_timeout=$2
      shift 2
      ;;
    --skip-tests)
      skip_tests=1
      shift
      ;;
    *)
      echo "unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if ! [[ "$repeats" =~ ^[1-9][0-9]*$ ]]; then
  echo "--repeats must be a positive integer" >&2
  exit 2
fi
if ! [[ "$runs" =~ ^[1-9][0-9]*$ ]]; then
  echo "--runs must be a positive integer" >&2
  exit 2
fi

ref="testbox/$name"
remote_root=".local/headless-baseline"
local_root="$PWD/.local/headless-baseline/$name-$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p "$local_root"
warmup_log=$(mktemp)
testbox_id=

cleanup() {
  if [ -n "$testbox_id" ]; then
    blacksmith testbox stop --id "$testbox_id" >/dev/null 2>&1 || true
  fi
  rm -f "$warmup_log"
}
trap cleanup EXIT

blacksmith testbox warmup testbox.yml --ref "$ref" --idle-timeout "$idle_timeout" 2>&1 | tee "$warmup_log"
testbox_id=$(grep -oE 'tbx_[A-Za-z0-9_-]+' "$warmup_log" | head -n 1 || true)
if [ -z "$testbox_id" ]; then
  testbox_id=$(blacksmith testbox list | awk -v ref="$ref" '$0 ~ ref { print $1; exit }')
fi
if [ -z "$testbox_id" ]; then
  echo "could not determine the testbox ID from warmup output" >&2
  exit 1
fi

remote_base="$remote_root/$name"
for run_number in $(seq 1 "$runs"); do
  if [ "$runs" -eq 1 ]; then
    remote_out="$remote_base"
  else
    remote_out="$remote_base/run-$run_number"
  fi
  remote_command="env HORIZON_TESTBOX=1 python3 tools/headless_baseline.py --out '$remote_out' --repeats '$repeats'"
  if [ "$skip_tests" -eq 1 ]; then
    remote_command="$remote_command --skip-tests"
  fi
  blacksmith testbox run --id "$testbox_id" "$remote_command" | tee "$local_root/run-$run_number.log"
done
blacksmith testbox download --id "$testbox_id" "$remote_base/" "$local_root/"
printf 'Downloaded baseline to %s\n' "$local_root"
