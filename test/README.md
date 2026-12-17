# Integration tests

Black-box checks against a **running** SmartDo process (real HTTP + SQLite), not `cargo test` unit tests inside crates.

## Quick run

From the repo root (builds `smartdo` if needed):

```bash
./test/run_smoke.sh
```

Override the binary:

```bash
SMARTDO_BIN=./target/release/smartdo ./test/run_smoke.sh
```

If SmartDo is already up:

```bash
BOARDDO_BASE_URL=http://127.0.0.1:8080 python3 -m unittest discover -s test/integration -p 'test_*.py' -v
```

## Layout

| Path | Role |
|------|------|
| `run_smoke.sh` | Temp DB/data dir, random loopback port, start SmartDo, run Python tests, tear down |
| `integration/test_smoke_api.py` | Health, workflow create/run, execution completion, Telegram capabilities (mock) |

CI runs `./test/run_smoke.sh` after `cargo build --release -p smartdo` (see `.github/workflows/ci.yml`).

## Requirements

- `python3` (stdlib only)
- `curl` (used by `run_smoke.sh` to wait for `/api/health`)
- Rust toolchain to build `smartdo` (unless `SMARTDO_BIN` points at an existing binary)