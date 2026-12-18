# foryou

Cross-app attention and decision hub for Linux/Omarchy — usable standalone, from the Omarchy bar (`ferdousbhai.foryou`), or by any coding agent (`ghost`, `agy`, Claude Code, Codex) via CLI or skill.

## What it does

- Connects **only the optional apps you use**: Gmail & Google Calendar (`gwscli`), iCloud Mail/Calendar/Reminders/Notes (`icloud`), HEY Mail (`hey`), Cloudmail (`cloudmail`), WhatsApp (`wacli`), Telegram (`tgcli`), Signal (`sigcli`), GitHub (`gh`), and optional local Markdown `~/Documents/Reminders/*.md` (`~/Documents/Notes/` is never auto-scanned).
- Triages everything into one ranked **For you** feed using your choice of decision model:
  - **Local `ghost-decision-0.8b`** (`774 MiB` CPU via `omarchy-local-ai`: `omarchy models use ghost-decision-0.8b`, or any local `llama-server` via `LLAMA_DECISION_BASE_URL` / `127.0.0.1:9932`, private & offline), **or**
  - **Cloud Gemini Decision 2 (`google/gemini-decision-2`)** (zero download, zero local RAM, works anywhere without `omarchy-local-ai`, frontier accuracy, ~$0.10/1M input tokens with free AI Studio tier — a great low-effort choice if you already trust Google with Gmail/Calendar).
- Executes reversible actions (`done`, `snooze`, `dismiss`, `archive`, `spam`, `trash`, `block`) with a full **Undo** ledger (`foryou log`, `foryou undo <id>`).
- Exposes a general-purpose `foryou decide` classifier CLI + `POST /api/decide` HTTP API for any script or agent.
- Exports owner overrides (`undone`, `dismissed`, `manual_*`) and fresh Gemini Decision 2 teacher labels (`foryou decide audit --teacher --export`) so you can retrain or update the local `0.8B` model over time.

## Install & guided setup

### Human (interactive — one command)

```sh
curl -fsSL https://raw.githubusercontent.com/ferdousbhai/foryou/main/install.sh | bash
```

Or from a local clone:

```sh
bash install.sh
```

`install.sh` builds and installs `foryou` & `foryoud`, enables `foryoud.service`, installs the Omarchy bar plugin (`ferdousbhai.foryou`) and agent skill (`~/.agents/skills/foryou/SKILL.md`), and launches the guided `foryou setup` wizard right away:
1. Choose **Local `ghost-decision-0.8b`** or **Cloud Gemini Decision 2 (`google/gemini-decision-2`)** (or skip).
2. Pick **only the optional apps you use** (already signed-in apps connect in one Enter; missing selected apps install in one batched command).
3. Sign in only to the apps you picked (including auto-detecting `~/Downloads/client_secret*.json` for Google) and verify For you live.

Migrating from an older Ghost install? `foryou setup` detects `~/.config/ghost/config.json` automatically, or run `foryou setup --import-ghost`.

### AI agent / scripted (non-interactive JSON)

```sh
# 1. Install and inspect status, decision options, and optional app catalog:
bash install.sh --non-interactive --status --json

# 2. Preview exact batched install + auth commands without mutating anything:
foryou setup --decision google --apps gmail,whatsapp,github --plan --json

# 3. Apply non-interactive steps (or `--decision local`, `--apps ready`, `--no-reminders`):
foryou setup --decision local --apps ready --yes --json
```

`foryou setup --status --json` is self-describing (`decision.options`, per-app `installCommand` / `terminalInstallCommand` / `authCommand` / `terminalAuthCommand`, `localFiles`, `agentGuide`, and `recommendedNextSteps`) and never blocks on stdin in non-interactive mode.

## Managing the local decision model

- **Install, update, or remove via `omarchy-local-ai`** (delegated automatically by `foryou setup`):
  ```sh
  foryou setup --decision local --yes   # runs `omarchy models use ghost-decision-0.8b`
  foryou setup --update-decision        # runs `omarchy-local-ai update ghost-decision-0.8b`
  foryou setup --remove-decision        # runs `omarchy-local-ai remove ghost-decision-0.8b` (also cleans up any legacy unit)
  ```
- **No `omarchy-local-ai` on your machine?** Use cloud Gemini Decision 2 (`foryou setup --decision google --yes`) or run any `llama-server` with a native decision GGUF and point `LLAMA_DECISION_BASE_URL` at it (e.g. `http://127.0.0.1:9932`).
- **Retrain on your overrides and/or Gemini Decision 2 labels**:
  ```sh
  foryou decide audit --teacher --export ~/.local/state/foryou/feedback.jsonl
  # Rebuild dataset + fine-tune (see training/README.md), then serve the GGUF via LLAMA_DECISION_BASE_URL
  ```

## Security & privacy

- `foryoud` binds `127.0.0.1` only (`7719` by default) and refuses browser cross-origin requests.
- Every `/api/*` request requires the mode-`0600` bearer token at `$XDG_STATE_HOME/foryou/api-token`.
- Never scans `~/Documents/Notes/` (only optional `~/Documents/Reminders/*.md`, toggleable via `forYou.reminders` / `--no-reminders`).
- Never silently falls back from local to cloud decision models — cloud `google/gemini-decision-2` is always an explicit choice.
