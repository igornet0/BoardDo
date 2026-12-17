#!/usr/bin/env bash
# Start SmartDo on a random loopback port and run HTTP integration tests.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

CARGO="${CARGO:-cargo}"
PROFILE="${SMARTDO_PROFILE:-}"

resolve_smartdo_bin() {
  python3 - "$ROOT" "$CARGO" "${PROFILE:-}" <<'PY'
import json, os, subprocess, sys

root, cargo, profile = sys.argv[1:4]
args = [cargo, "metadata", "--format-version", "1", "--no-deps"]
meta = json.loads(subprocess.check_output(args, cwd=root, text=True))
target = meta["target_directory"]
if not profile:
    profile = os.environ.get("SMARTDO_PROFILE", "debug")
print(os.path.join(target, profile, "smartdo"))
PY
}

SMARTDO_BIN="${SMARTDO_BIN:-}"
if [[ -z "$SMARTDO_BIN" ]]; then
  resolved="$(resolve_smartdo_bin)"
  if [[ -x "$resolved" ]]; then
    SMARTDO_BIN="$resolved"
  elif [[ -x "$ROOT/target/release/smartdo" ]]; then
    SMARTDO_BIN="$ROOT/target/release/smartdo"
  elif [[ -x "$ROOT/target/debug/smartdo" ]]; then
    SMARTDO_BIN="$ROOT/target/debug/smartdo"
  else
    if [[ "$PROFILE" == "release" ]]; then
      echo "→ building smartdo (release)…"
      "$CARGO" build --release -p smartdo
    else
      echo "→ building smartdo (debug)…"
      "$CARGO" build -p smartdo
    fi
    SMARTDO_BIN="$(resolve_smartdo_bin)"
  fi
fi
if [[ ! -x "$SMARTDO_BIN" ]]; then
  echo "SmartDo binary not found: $SMARTDO_BIN" >&2
  exit 1
fi

TMP="$(mktemp -d "${TMPDIR:-/tmp}/boarddo-smoke.XXXXXX")"
LOG="$TMP/smartdo.log"
cleanup() {
  if [[ -n "${SMARTDO_PID:-}" ]] && kill -0 "$SMARTDO_PID" 2>/dev/null; then
    kill "$SMARTDO_PID" 2>/dev/null || true
    wait "$SMARTDO_PID" 2>/dev/null || true
  fi
  rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"
LISTEN="127.0.0.1:${PORT}"
BASE="http://${LISTEN}"
DATA_DIR="$TMP/data"
mkdir -p "$DATA_DIR"

# Relative sqlite path (same style as local dev); cwd is isolated under $TMP.
cd "$TMP"
export DATABASE_URL="sqlite:boarddo.db?mode=rwc"
export BOARDDO_DATA_DIR="$DATA_DIR"
export LISTEN_ADDR="$LISTEN"
export RUST_LOG="${RUST_LOG:-warn}"

echo "▶ SmartDo → ${BASE}"
echo "▶ DB      → ${TMP}/boarddo.db"
echo "▶ bin     → ${SMARTDO_BIN}"

"$SMARTDO_BIN" >"$LOG" 2>&1 &
SMARTDO_PID=$!

deadline=$((SECONDS + 60))
until curl -fsS "${BASE}/api/health" >/dev/null 2>&1; do
  if ! kill -0 "$SMARTDO_PID" 2>/dev/null; then
    echo "SmartDo exited before health check (see log):" >&2
    tail -n 40 "$LOG" >&2 || true
    exit 1
  fi
  if (( SECONDS >= deadline )); then
    echo "Timed out waiting for ${BASE}/api/health" >&2
    exit 1
  fi
  sleep 0.25
done

# Protected routes require the owner token. If the caller did not supply one,
# read the token the server generated into <data_dir>/api_token (0600).
if [[ -z "${BOARDDO_API_TOKEN:-}" && -f "$DATA_DIR/api_token" ]]; then
  export BOARDDO_API_TOKEN="$(cat "$DATA_DIR/api_token")"
fi
export BOARDDO_BASE_URL="$BASE"
python3 -m unittest discover -s "$ROOT/test/integration" -p 'test_*.py' -v