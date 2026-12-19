# for-you

Cross-app attention and decision hub for Linux/Omarchy — harness-agnostic by design: ships with its own CLI (`for-you`), minimalist bar UI (`ferdousbhai.for-you`), and agent skill (`skills/for-you/SKILL.md`), usable standalone or directly with `agy`, Claude Code, Codex, Ghost, or any custom script.

## What it does

- Connects **only the optional apps you use**: Gmail & Google Calendar (`gwscli`), iCloud Mail/Calendar/Reminders/Notes (`icloud`), HEY Mail (`hey`), Cloudmail (`cloudmail`), WhatsApp (`wacli`), Telegram (`tgcli`), Signal (`sigcli`), GitHub (`gh`), and optional local Markdown `~/Documents/Reminders/*.md` (`~/Documents/Notes/` is never auto-scanned).
- Triages everything into one ranked **For you** feed using your choice of decision model:
  - **Local `ghost-decision-0.8b`** (`774 MiB` CPU via `omarchy-local-ai`: `omarchy models use ghost-decision-0.8b`, or any local `llama-server` via `LLAMA_DECISION_BASE_URL` / `127.0.0.1:9932`, private & offline), **or**
  - **Cloud Gemini Decision 2 (`google/gemini-decision-2`)** (zero download, zero local RAM, works anywhere without `omarchy-local-ai`, frontier accuracy, ~$0.10/1M input tokens with free AI Studio tier — a great low-effort choice if you already trust Google with Gmail/Calendar).
- Executes reversible actions (`done`, `snooze`, `dismiss`, `archive`, `spam`, `trash`, `block`) with a full **Undo** ledger (`for-you log`, `for-you undo <id>`).
- Exposes a general-purpose `for-you decide` classifier CLI + `POST /api/decide` HTTP API for any script or agent.
- Exports owner overrides (`undone`, `dismissed`, `manual_*`) and fresh Gemini Decision 2 teacher labels (`for-you decide audit --teacher --export`) so you can retrain or update the local `0.8B` model over time.

## Install & guided setup

### Human (interactive — one command)

```sh
curl -fsSL https://raw.githubusercontent.com/ferdousbhai/for-you/main/install.sh | bash
```

Or from a local clone:

```sh
bash install.sh
```

`install.sh` builds and installs `for-you` & `for-youd`, enables `for-youd.service`, installs the Omarchy bar plugin (`ferdousbhai.for-you`) and agent skill (`~/.agents/skills/for-you/SKILL.md`, automatically linked into `~/.claude/skills/for-you` and `~/.codex/skills/for-you` when present), and launches the guided `for-you setup` wizard right away:
1. Choose **Local `ghost-decision-0.8b`** or **Cloud Gemini Decision 2 (`google/gemini-decision-2`)** (or skip).
2. Pick **only the optional apps you use** (already signed-in apps connect in one Enter; missing selected apps install in one batched command).
3. Sign in only to the apps you picked (including auto-detecting `~/Downloads/client_secret*.json` for Google) and verify For you live.

Migrating from an older Ghost install? `for-you setup` detects `~/.config/ghost/config.json` automatically, or run `for-you setup --import-ghost`.

### AI agent / scripted (non-interactive JSON)

```sh
# 1. Install and inspect status, decision options, and optional app catalog:
bash install.sh --non-interactive --status --json

# 2. Preview exact batched install + auth commands without mutating anything:
for-you setup --decision google --apps gmail,whatsapp,github --plan --json

# 3. Apply non-interactive steps (or `--decision local`, `--apps ready`, `--no-reminders`):
for-you setup --decision local --apps ready --yes --json
```

`for-you setup --status --json` is self-describing (`decision.options`, per-app `installCommand` / `terminalInstallCommand` / `authCommand` / `terminalAuthCommand`, `localFiles`, `agentGuide`, and `recommendedNextSteps`) and never blocks on stdin in non-interactive mode.

## Harness-agnostic agent handoff (optional)

`for-you` never assumes a specific agent harness. By default, clicking an item's agent button or **Handle all** in the bar widget launches whichever interactive harness is installed (`agy`, `claude`, or `codex` in your terminal via `xdg-terminal-exec`, or `ghost-bar`), or you can set `agentCommand` and `forYou.autoReviewCommand` explicitly in `~/.config/for-you/config.json` (with `{prompt}` substitution):

```json
{
  "agentCommand": ["xdg-terminal-exec", "agy", "-i", "{prompt}"],
  "forYou": {
    "batchSettleSeconds": 20,
    "batchMaxWaitSeconds": 600,
    "autoReviewAt": 6,
    "autoReviewCommand": ["claude", "-p", "{prompt}"]
  }
}
```

Background firehose arrivals batch in a sliding quiet settle window (`forYou.batchSettleSeconds`, default `20 s`) capped at `forYou.batchMaxWaitSeconds` (default `600 s` / 10 min) before waking the decision model, while explicit user actions (`done`, `snooze`, `act`, `undo`, `for-you --refresh`, local `Reminders/` edits) stay instant.

Examples for any harness:
- **agy**: `["xdg-terminal-exec", "agy", "-i", "{prompt}"]` (interactive) / `["agy", "-p", "{prompt}"]` (background)
- **Claude Code**: `["xdg-terminal-exec", "claude", "{prompt}"]` (interactive) / `["claude", "-p", "{prompt}"]` (background)
- **Codex**: `["xdg-terminal-exec", "codex", "{prompt}"]` (interactive) / `["codex", "exec", "{prompt}"]` (background)
- **Ghost**: `["ghost-bar", "--prefill", "{prompt}"]` (interactive) / `["ghost", "say", "--aside", "-q", "--", "{prompt}"]` (background)

## Managing the local decision model

- **Install, update, or remove via `omarchy-local-ai`** (delegated automatically by `for-you setup`):
  ```sh
  for-you setup --decision local --yes   # runs `omarchy models use ghost-decision-0.8b`
  for-you setup --update-decision        # runs `omarchy-local-ai update ghost-decision-0.8b`
  for-you setup --remove-decision        # runs `omarchy-local-ai remove ghost-decision-0.8b` (also cleans up any legacy unit)
  ```
- **No `omarchy-local-ai` on your machine?** Use cloud Gemini Decision 2 (`for-you setup --decision google --yes`) or run any `llama-server` with a native decision GGUF and point `LLAMA_DECISION_BASE_URL` at it (e.g. `http://127.0.0.1:9932`).
- **Retrain on your overrides and/or Gemini Decision 2 labels** (via [ghost-decision](https://github.com/ferdousbhai/ghost-decision)):
  ```sh
  for-you decide audit --teacher --export ~/.local/state/for-you/feedback.jsonl
  # Follow https://github.com/ferdousbhai/ghost-decision to distill, fine-tune, and publish
  ```

## Security & privacy

- `for-youd` binds `127.0.0.1` only (`7719` by default) and refuses browser cross-origin requests.
- Every `/api/*` request requires the mode-`0600` bearer token at `$XDG_STATE_HOME/for-you/api-token`.
- Never scans `~/Documents/Notes/` (only optional `~/Documents/Reminders/*.md`, toggleable via `forYou.reminders` / `--no-reminders`).
- Never silently falls back from local to cloud decision models — cloud `google/gemini-decision-2` is always an explicit choice.
