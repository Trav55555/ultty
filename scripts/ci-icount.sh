#!/usr/bin/env bash
# CI gate for VT instruction counts: measure the merge-base and this commit in
# the same job, with the same toolchain, valgrind and libc, and fail when any
# case regresses past scripts/bench/icount-gate.sh's threshold.
#
# Regressions under that threshold would add up unseen, so this commit is also
# compared with the pinned commit in bench/baselines/icount-reference, built in
# the same job, and fails when any case is more than CI_ICOUNT_DRIFT percent
# (default 5) above it.
#
# The committed bench/baselines/icount.json is a developer-machine file; it
# records that machine's rustc and valgrind, and counts shift by up to a few
# percent with libc alone, so CI does not compare against it.
#
# Usage: scripts/ci-icount.sh <base-commit>
# Needs valgrind (installed with apt when missing) and a history that holds the
# base commit.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
die() { echo "ci-icount: $*" >&2; exit 1; }

given="${1:?usage: ci-icount.sh <base-commit>}"
# A new branch push reports an all-zero "before": fall back to the first parent.
[[ "$given" =~ ^0+$ ]] && given=$(git rev-parse HEAD^1)
base=$(git merge-base HEAD "$given") || die "no merge-base of HEAD and $given (shallow checkout?)"
echo "ci-icount: comparing HEAD $(git rev-parse --short HEAD) with base $(git rev-parse --short "$base")" >&2

if [[ "${CI_ICOUNT_FORCE:-0}" != 1 ]] &&
  git diff --quiet "$base" HEAD -- crates/ultty-vt tools/ultty-bench Cargo.toml Cargo.lock rust-toolchain.toml bench/baselines/icount-reference; then
  msg="ci-icount: no changes in crates/ultty-vt, tools/ultty-bench, Cargo.toml, Cargo.lock, rust-toolchain.toml, or the icount reference; skipping"
  echo "$msg" >&2
  if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    printf '### VT icount\n\nSkipped: no changes in VT core, benchmark harness, or workspace toolchain/lockfile.\n' >>"$GITHUB_STEP_SUMMARY"
  fi
  exit 0
fi

pin_file=bench/baselines/icount-reference
pin=$(awk '!/^#/ && NF {print $1; exit}' "$pin_file")
[[ "$pin" =~ ^[0-9a-f]{40}$ ]] || die "$pin_file must name a full commit hash (got '$pin')"
git cat-file -e "$pin^{commit}" 2>/dev/null || die "reference commit $pin is not in this checkout"
# Counts are only comparable over the same work.
git diff --quiet "$pin" HEAD -- tools/ultty-bench/src/corpus.rs tools/ultty-bench/src/bin/ultty-bench.rs ||
  die "the benchmark corpora or passes changed since the reference $pin: move $pin_file to a commit that has them"

if ! command -v valgrind >/dev/null; then
  apt=(apt-get)
  [[ "$(id -u)" == 0 ]] || apt=(sudo apt-get)
  "${apt[@]}" update -qq
  "${apt[@]}" install -y -qq --no-install-recommends valgrind
fi

# Thin LTO builds much faster than fat LTO while keeping identical codegen
# flags across base and HEAD so instruction-count deltas stay apples-to-apples.
export CARGO_PROFILE_RELEASE_LTO=thin

work=$(mktemp -d)
trap 'rm -rf "$work"; git worktree prune' EXIT

# measure NAME COMMIT: build ultty-bench at COMMIT and write its counts to
# $work/NAME.json. Each build has its own target directory, so one can never
# reuse the other's artifacts, and uses this checkout's toolchain so that the
# toolchain cancels out.
toolchain=""
if command -v rustup >/dev/null; then
  toolchain=$(rustup show active-toolchain | awk '{print $1}')
fi
measure() {
  local name="$1" commit="$2"
  git worktree add --detach "$work/$name" "$commit" >&2
  (cd "$work/$name" &&
    env ${toolchain:+RUSTUP_TOOLCHAIN="$toolchain"} CARGO_TARGET_DIR="$work/$name-target" \
      cargo build --release --locked -p ultty-bench >&2)
  scripts/bench/icount-gate.sh --update --skip-memory \
    --bin "$work/$name-target/release/ultty-bench" \
    --baseline "$work/$name.json" --out "$work/$name-out"
}

measure base "$base"
reference="$work/base.json"
if [[ "$(git rev-parse "$base")" != "$pin" ]]; then
  measure reference "$pin"
  reference="$work/reference.json"
fi

# Heap budgets run in the Test job; this one is instruction counts only.
status=0
scripts/bench/icount-gate.sh --skip-memory --baseline "$work/base.json" --out "$work/head-out" || status=1
# A run that failed before measuring leaves nothing to compare.
[[ -f "$work/head-out/current.json" ]] || exit 1
echo "ci-icount: drift since reference ${pin:0:12}" >&2
scripts/bench/icount-gate.sh --baseline "$reference" --current "$work/head-out/current.json" \
  --threshold "${CI_ICOUNT_DRIFT:-5}" --label "VT icount drift since ${pin:0:12}" || {
  echo "ci-icount: instruction counts drifted past the reference; fix the regression, or move $pin_file (see docs/perf/README.md)" >&2
  status=1
}
exit "$status"
