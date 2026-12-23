#!/usr/bin/env bash
# Cached, optimized build helper for NestHub on Linux and macOS.
#
# Examples:
#   ./scripts/build.sh
#   ./scripts/build.sh --release
#   ./scripts/build.sh --release --small
#   ./scripts/build.sh --test
#   ./scripts/build.sh --release --low-mem
#   ./scripts/build.sh --manifest-path extensions/my-ext/Cargo.toml --release

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

RELEASE=0
SMALL=0
TEST_MODE=0
LOW_MEM=0
NATIVE_CPU=0
LOCKED=0
MANIFEST_PATH=""
TARGET=""
EXTRA_ARGS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --release) RELEASE=1; shift ;;
    --small) SMALL=1; shift ;;
    --test) TEST_MODE=1; shift ;;
    --low-mem) LOW_MEM=1; shift ;;
    --native-cpu) NATIVE_CPU=1; shift ;;
    --locked) LOCKED=1; shift ;;
    --manifest-path) MANIFEST_PATH="$2"; shift 2 ;;
    --target) TARGET="$2"; shift 2 ;;
    --) shift; EXTRA_ARGS+=("$@"); break ;;
    -h|--help)
      sed -n '2,10p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) EXTRA_ARGS+=("$1"); shift ;;
  esac
done

if ! command -v cargo >/dev/null 2>&1; then
  CARGO_BIN="${CARGO_HOME:-$HOME/.cargo}/bin"
  if [[ -x "${CARGO_BIN}/cargo" ]]; then
    export PATH="${CARGO_BIN}:${PATH}"
  else
    echo "error: cargo not found on PATH. Install Rust from https://rustup.rs/" >&2
    exit 1
  fi
fi

# Share the root target/ cache when building an extension manifest unless overridden.
if [[ -n "${MANIFEST_PATH}" && -z "${CARGO_TARGET_DIR:-}" ]]; then
  export CARGO_TARGET_DIR="${REPO_ROOT}/target"
fi

# Auto-enable sccache if installed and RUSTC_WRAPPER is unset.
SCCACHE_BIN=""
if command -v sccache >/dev/null 2>&1; then
  SCCACHE_BIN="$(command -v sccache)"
fi
if [[ -n "${SCCACHE_BIN}" && -z "${RUSTC_WRAPPER:-}" ]]; then
  export RUSTC_WRAPPER="${SCCACHE_BIN}"
  export SCCACHE_CACHE_SIZE="${SCCACHE_CACHE_SIZE:-10G}"
  echo "[build] Cache: sccache (${SCCACHE_BIN})"
elif [[ -n "${RUSTC_WRAPPER:-}" ]]; then
  echo "[build] Cache: RUSTC_WRAPPER=${RUSTC_WRAPPER}"
else
  echo "[build] Cache: target/ only (install sccache for cross-build caching)"
fi

if [[ "${LOW_MEM}" -eq 1 ]]; then
  export CARGO_BUILD_JOBS=1
  export CARGO_INCREMENTAL=0
  echo "[build] Mode: low-memory (CARGO_BUILD_JOBS=1, CARGO_INCREMENTAL=0)"
fi

if [[ "${NATIVE_CPU}" -eq 1 ]]; then
  export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }-C target-cpu=native"
  echo "[build] CPU tuning: -C target-cpu=native (non-portable binary)"
fi

CMD="build"
[[ "${TEST_MODE}" -eq 1 ]] && CMD="test"

ARGS=("${CMD}")
if [[ -n "${MANIFEST_PATH}" ]]; then
  ARGS+=(--manifest-path "${MANIFEST_PATH}")
else
  ARGS+=(--manifest-path "${REPO_ROOT}/Cargo.toml")
fi

if [[ "${SMALL}" -eq 1 ]]; then
  ARGS+=(--profile release-small)
elif [[ "${RELEASE}" -eq 1 ]]; then
  ARGS+=(--release)
fi

[[ -n "${TARGET}" ]] && ARGS+=(--target "${TARGET}")
[[ "${LOCKED}" -eq 1 ]] && ARGS+=(--locked)
[[ ${#EXTRA_ARGS[@]} -gt 0 ]] && ARGS+=("${EXTRA_ARGS[@]}")

# Wrap with `mold -run` on Linux when installed: speeds linking without changing
# RUSTFLAGS or invalidating sccache entries. Rust 1.90+ on x86_64-unknown-linux-gnu
# already defaults to rust-lld otherwise.
RUNNER=()
if [[ "$(uname -s)" == "Linux" ]] && command -v mold >/dev/null 2>&1; then
  RUNNER=(mold -run)
  echo "[build] Linker: mold (via mold -run)"
elif [[ "$(uname -s)" == "Linux" ]]; then
  echo "[build] Linker: rustc default (rust-lld on Rust 1.90+ x86_64-linux-gnu)"
fi

echo "[build] Running: ${RUNNER[*]:+${RUNNER[*]} }cargo ${ARGS[*]}"
START_TS="$(date +%s)"
if [[ ${#RUNNER[@]} -gt 0 ]]; then
  "${RUNNER[@]}" cargo "${ARGS[@]}"
else
  cargo "${ARGS[@]}"
fi
END_TS="$(date +%s)"
echo "[build] Finished in $((END_TS - START_TS))s"

if [[ -n "${SCCACHE_BIN}" ]]; then
  "${SCCACHE_BIN}" --show-stats | grep -E "Compile requests|Cache hits|Cache misses|Cache size" | sed 's/^/[sccache] /' || true
fi
