# foryou

Local-first cross-app attention and decision hub for Linux/Omarchy — usable standalone, from the Omarchy bar (`ferdousbhai.foryou`), or by any coding agent (`ghost`, `agy`, Claude Code, Codex) via CLI or skill.

## What it does

- Watches local message/calendar/mail CLIs (`wacli`, `tgcli`, `sigcli`, `cloudmail`, `hey`, `icloud`, `gwscli`, `gh`) and `~/Documents/Reminders/*.md` (`inotify`).
- Triages everything locally with a fine-tuned `0.8B` decision model (`llama-server` on `127.0.0.1:9932`, or optional `google/gemini-decision-1`) into a single ranked **For you** feed.
- Executes reversible actions (`done`, `snooze`, `dismiss`, `archive`, `spam`, `trash`, `block`) with a full **Undo** ledger (`foryou actions`, `foryou undo <id>`).
- Exposes a general-purpose `foryou decide` classifier CLI + `POST /api/decide` HTTP API for any script or agent.
- Exports owner overrides (`undone`, `dismissed`, `manual_*`) and fresh Google teacher shadow labels (`foryou decide audit --export`) so you can update or retrain the local `0.8B` decision model over time.

## Quick start

```sh
cargo build --release --locked
install -Dm755 target/release/foryou target/release/foryoud ~/.local/bin/
install -Dm644 contrib/foryoud.service ~/.config/systemd/user/foryoud.service
systemctl --user daemon-reload && systemctl --user enable --now foryoud.service

# First-time setup (installs local 0.8B decision model + discovers installed CLIs):
foryou setup

# Migrating from an older Ghost install:
foryou setup --import-ghost

# Install the agent skill for agy / Claude Code / Codex / Ghost:
foryou skill install
```

### Bar plugin (Omarchy)

Copy or symlink `plugin/` into `~/.config/omarchy/plugins/ferdousbhai.foryou` and add it via `omarchy bar`.

## Updating the local decision model

- **Pull upstream HF release** (checks `SHA256SUMS`, backs up `.prev`, verifies `/health`, auto-rolls back on failure):
  ```sh
  foryou setup --update-decision
  foryou setup --rollback-decision
  ```
- **Install a custom GGUF** (from retraining on your overrides and/or the latest Google decision model):
  ```sh
  foryou decide audit --teacher --export ~/.local/state/foryou/feedback.jsonl
  # Rebuild dataset + fine-tune (see training/README.md), then install:
  foryou setup --model-file training/out/colab/ghost-decision-0.8b-Q8_0.gguf
  ```

## Security & privacy

- `foryoud` binds `127.0.0.1` only (`7719` by default) and refuses browser cross-origin requests.
- Every `/api/*` request requires the mode-`0600` bearer token at `$XDG_STATE_HOME/foryou/api-token`.
- Never scans `~/Documents/Notes/` (only `~/Documents/Reminders/*.md`).
- Never silently falls back from local to cloud decision models.
