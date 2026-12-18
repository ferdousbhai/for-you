# foryou

Standalone local-first attention and decision daemon (`foryoud`), CLI (`foryou`), Omarchy bar plugin (`plugin/`), agent skill (`skills/foryou/SKILL.md`), and local decision-model training pipeline (`training/`).

## Layout

| Path | Owns |
|---|---|
| `src/server.rs`, `src/http.rs`, `src/token.rs`, `src/client.rs` | Loopback-only authenticated HTTP server (`127.0.0.1:7719`), mode-`0600` bearer token, CLI client |
| `src/host.rs`, `src/daemon.rs`, `src/config.rs` | Runtime coordinator, `state.json` publisher (`$XDG_RUNTIME_DIR/foryou/state.json`), config & Ghost migration |
| `src/for_you.rs`, `src/sources_poll.rs`, `src/inbox.rs` | Cross-app snapshot pollers, event watchers, `Reminders/` inotify, decision triage, reversible action & Undo ledger |
| `src/decision.rs`, `src/decision_client.rs`, `src/setup.rs` | Decision API (`omarchy-local-ai` / `llama-server` `/v1/systemone` + Google `/v1beta/decisions`), guided setup & `omarchy-local-ai` delegation |
| `src/cli/` | `foryou` CLI (`list`, `open`, `done`, `snooze`, `dismiss`, `act`, `undo`, `actions`, `post`, `inbox`, `context`, `wake`, `decide`, `setup`, `skill`, `status`) |
| `install.sh` | One-command installer for humans (launches guided `foryou setup`) and AI agents (`--non-interactive --status --json`) |
| `plugin/` | Omarchy bar widget `ferdousbhai.foryou` (reads `$XDG_RUNTIME_DIR/foryou/state.json` + calls `foryou` CLI) |
| `skills/foryou/SKILL.md` | Agent skill installed by `foryou skill install` |
| `training/` | Reproducible synthetic shards, Google teacher distillation, owner-override `--extra-shard` merging, LoRA training, 200-case eval |

## Rules

1. **Never touch live services or state**: never test against `~/.local/share/foryou`, `~/.config/foryou`, port `7719`, or live port `9932` (`LLAMA_DECISION_BASE_URL=http://127.0.0.1:1` in tests).
2. **Never commit weights or personal data**: `.gguf`, `.tar.gz`, `training/data*/`, and exported audit JSONLs are gitignored.
3. **Security boundary**: `foryoud` binds `127.0.0.1` only, requires the `0600` bearer token on every route, and refuses browser `Origin`/`Sec-Fetch-Site: cross-site` requests.
4. **Reversibility**: every write/action (`done`, `act`, `snooze`, `dismiss`, model update) has an explicit undo or rollback path.

## Verification

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo build --release --locked
python3 -m py_compile training/*.py
python3 training/build_dataset.py --dry-run
python3 training/build_lanes_and_merge.py --dry-run
omarchy plugin validate plugin
```
