# For you

**[ferdousbhai.com/for-you](https://ferdousbhai.com/for-you)** · Your local AI chief of staff across mail, chats, calendar, GitHub, and reminders on [Omarchy](https://omarchy.org), Arch Linux, and Apple Silicon macOS.

One unified inbox and AI inbox triage daemon (`for-youd`) with an Omarchy bar notification widget, CLI, and agent skill. A `774 MiB` local CPU model (`ghost-decision-0.8b` via `llama.cpp`, or opt-in cloud Gemini) mutes the noise so raw inbox firehoses never burn coding-agent tokens. Clear items in one click with a full undo ledger, or set decision-gated triggers (`for-you wait`) that wake Claude Code, Codex, `agy`, [Ghost](https://ferdousbhai.com/ghost), or any script when real events hit.

![For you: cross-app triage in the Omarchy bar with local ghost-decision-0.8b, 1-click actions, and undo](docs/preview.webp)

## What it does

- Connects only the optional apps you use: Gmail and Google Calendar (`gwscli`), iCloud & native Apple apps via unified `icloud` (Mail, Calendar, Reminders, Notes on Linux and macOS), HEY (`hey`), Cloudmail (`cloudmail`), WhatsApp (`wacli`), Telegram (`tgcli`), Signal (`sigcli`), Google Messages on Android (`gmsgcli`), iMessage (`imsgcli`), GitHub (`gh`), and optional local Markdown `~/Documents/Reminders/*.md` (`~/Documents/Notes/` is never auto-scanned).
- Batches background firehose arrivals before waking the decision model (`forYou.batchSettleSeconds`, default `20 s`, capped at `forYou.batchMaxWaitSeconds`, default `600 s` / 10 min) so chat bursts and staggered pollers score together in one batch. Explicit user actions (`done`, `snooze`, `act`, `undo`, `for-you --refresh`, local `Reminders/` edits) stay instant.
- Filters noise into one ranked **For you** feed using whichever decision model you or your agent configure:
  - Local `ghost-decision-0.8b` (`774 MiB` CPU via `omarchy-local-ai`, or any local `llama-server` via `LLAMA_DECISION_BASE_URL` / `127.0.0.1:9932`; private and offline).
  - Cloud Google decision models (`google/gemini-decision-2`, or any newer `google/gemini-decision-*`; zero download, zero local RAM, works without `omarchy-local-ai`, ~$0.10/1M input tokens with a free AI Studio tier).
  - None (unfiltered feed).
- Runs reversible actions (`done`, `snooze`, `dismiss`, `archive`, `spam`, `trash`, `block`) with a full Undo ledger (`for-you undo <id>`, persisted in `~/.local/share/for-you/state.sqlite`).
- Exposes a general-purpose `for-you decide` classifier CLI and `POST /api/decide` HTTP API for any script or agent.
- Supports generalizable decision-gated triggers (`for-you wait add "<when X>" --do "<do Y>"`): tell `for-you` what you are waiting for, and when an incoming item matches with high confidence and low false-trigger risk, `for-youd` launches your headless agent (`agy`, `claude`, `codex`, `ghost`) or an explicit command (`-- <cmd...>`) and posts the outcome back to your feed.

## Install and setup

### Interactive (human)

**Arch Linux / Omarchy (and other Linux):**

```sh
(
  f=$(mktemp) && trap 'rm -f "$f"' EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/for-you/releases/download/v0.6.2/install.sh &&
    echo "7c90fda2c84d0d7bd7645bb953889454e5ae381ecd9d482c4039c5e8b597ea7d  $f" | sha256sum -c &&
    bash "$f"
)
```

On Omarchy and Arch Linux this adds a signed package repository (`sudo` asks for your password), so `omarchy update` brings later versions. Other Linux systems build from source.

**macOS (Apple Silicon / `aarch64-apple-darwin`):**

Download the prebuilt archive + `SHA256SUMS`, verify, install `for-you` / `for-youd` and the LaunchAgent, and run setup:

```sh
(
  set -eu
  d=$(mktemp -d)
  trap 'rm -rf "$d"' EXIT
  curl -fsSLo "$d/for-you-0.6.2-aarch64-apple-darwin.tar.gz" https://github.com/ferdousbhai/for-you/releases/download/v0.6.2/for-you-0.6.2-aarch64-apple-darwin.tar.gz
  curl -fsSLo "$d/SHA256SUMS" https://github.com/ferdousbhai/for-you/releases/download/v0.6.2/SHA256SUMS
  (cd "$d" && grep -F '  for-you-0.6.2-aarch64-apple-darwin.tar.gz' SHA256SUMS | shasum -a 256 -c)
  tar -C "$d" -xzf "$d/for-you-0.6.2-aarch64-apple-darwin.tar.gz"
  mkdir -p /opt/homebrew/bin ~/Library/LaunchAgents
  install -m755 "$d/for-you-0.6.2-aarch64-apple-darwin/for-you" /opt/homebrew/bin/for-you
  install -m755 "$d/for-you-0.6.2-aarch64-apple-darwin/for-youd" /opt/homebrew/bin/for-youd
  install -m644 "$d/for-you-0.6.2-aarch64-apple-darwin/com.ferdousbhai.for-youd.plist" ~/Library/LaunchAgents/com.ferdousbhai.for-youd.plist
  launchctl bootout "gui/$(id -u)" ~/Library/LaunchAgents/com.ferdousbhai.for-youd.plist 2>/dev/null || true
  launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.ferdousbhai.for-youd.plist
)
for-you skill install
for-you setup
```

For Homebrew users, each release also publishes a rendered `for-you.rb` formula (template at [`contrib/homebrew/for-you.rb`](contrib/homebrew/for-you.rb)) with exact `SHA256SUMS` digests ready for a tap (e.g. `brew tap-new "$USER/local"`, copy the verified `for-you.rb` into `"$(brew --repository "$USER/local")/Formula/for-you.rb"`, then `brew install "$USER/local/for-you" && brew services start for-you`).

Standalone prebuilt archives with `for-you`, `for-youd`, service/LaunchAgent unit (`com.ferdousbhai.for-youd.plist` on macOS, `for-youd.service` + `plugin/` on Linux), `SKILL.md`, and `SHA256SUMS` are published on every [GitHub Release](https://github.com/ferdousbhai/for-you/releases/tag/v0.6.2) for `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, and `aarch64-unknown-linux-gnu`.

Or build from a local clone (Linux and macOS):

```sh
bash install.sh
```

From a clone, `install.sh` builds and installs `for-you` and `for-youd`, enables `for-youd.service` (Linux systemd user unit) or `com.ferdousbhai.for-youd.plist` (macOS LaunchAgent), installs the Omarchy bar plugin (`ferdousbhai.for-you`, Linux/Omarchy only) and agent skill (`~/.agents/skills/for-you/SKILL.md`, symlinked into `~/.claude/skills/for-you` and `~/.codex/skills/for-you` when present), and launches `for-you setup` to pick your decision model and optional apps.

Migrating from an older Ghost install? `for-you setup` detects `~/.config/ghost/config.json` automatically, or run `for-you setup --import-ghost`.

### Non-interactive (AI agent or script)

```sh
# 1. Install and inspect status, decision options, detected agents, and app catalog:
bash install.sh --non-interactive --status --json

# 2. Preview exact batched install and auth commands without mutating anything:
for-you setup --decision google --apps gmail,whatsapp,github --plan --json

# 3. Apply non-interactive steps (or --decision local, --decision google/gemini-decision-2, --apps ready, --no-reminders):
for-you setup --decision local --apps ready --yes --json
```

`for-you setup --status --json` is self-describing (`decision.options`, `agents`, per-app install/auth commands, `localFiles`, `agentGuide`, and `recommendedNextSteps`) and never blocks on stdin in non-interactive mode.

## Common CLI commands

```sh
for-you                          # list curated For you items (--refresh, --limit N, --json)
for-you open <id>                # open item in its native app, browser, or editor
for-you done <id> [--undo]       # mark handled (ticks Reminders checkbox or clears by fingerprint)
for-you snooze <id> [--hours 24] # hide for 1-720 h (--undo reverses)
for-you dismiss <id> [--undo]    # hide until content changes
for-you act <id> <action>        # archive, spam, trash, or block
for-you undo <action-id>         # reverse a logged action (query ledger via sqlite3 -readonly -json ~/.local/share/for-you/state.sqlite)
for-you add <title>              # surface a script or subagent outcome in the bar card
for-you wait add "<X>" --do "<Y>" # trigger a headless agent or command when X happens (test, remove --undo)
for-you decide --question ...    # calibrated classifier (--batch for large JSONL streams)
for-you skill install            # install/link SKILL.md for agy, Claude Code, Codex, and Ghost
for-you status                   # check daemon, active decision model, and item counts
```

## Decision models (local or Google)

Switch or inspect decision models at any time via CLI or `for-you setup`:

```sh
for-you decide model                            # show active decision model
for-you decide model local                      # use local ghost-decision-0.8b / llama.cpp decision server
for-you decide model google/gemini-decision-2   # use Google's decision model (supports google/gemini-decision-*)
```

- Local model lifecycle via `omarchy-local-ai`: `for-you setup --decision local --yes` (installs `ghost-decision-0.8b`), `--decision update`, `--decision remove`. Without `omarchy-local-ai`, point `LLAMA_DECISION_BASE_URL` at any `llama-server` running a native decision GGUF, or use Google (`for-you setup --decision google --yes`).
- Retrain custom local weights from your overrides and/or Google teacher labels via [ghost-models](https://github.com/ferdousbhai/ghost-models) (`decision/`):
  ```sh
  for-you decide audit --teacher --export ~/.local/state/for-you/feedback.jsonl
  ```

## Agent handoff and batching

Clicking an item's agent button or **Handle all** in the bar widget defaults to **Ghost** (`ghost-bar` / `ghost say --aside`) when Ghost is running locally (fresh `ghost/state.json` with an active model) or configured remotely (`ghost/config.json`). When Ghost is unavailable, `for-you` falls back to `agy`, `claude`, or `codex` in your terminal via `xdg-terminal-exec` (or `ghost-bar`). You can override `agentCommand`, background `forYou.autoReviewCommand`, and firehose batch windows in `~/.config/for-you/config.json` (with `{prompt}` substitution):

```json
{
  "agentCommand": ["xdg-terminal-exec", "agy", "-i", "{prompt}"],
  "forYou": {
    "batchSettleSeconds": 20,
    "batchMaxWaitSeconds": 600,
    "autoReviewAt": 6,
    "autoReviewCommand": ["claude", "-p", "{prompt}"],
    "waitCommand": ["agy", "--mode", "auto", "-p", "{prompt}"]
  }
}
```

Command examples (interactive bar / background `autoReviewCommand`):
- `agy`: `["xdg-terminal-exec", "agy", "-i", "{prompt}"]` / `["agy", "-p", "{prompt}"]`
- `claude`: `["xdg-terminal-exec", "claude", "{prompt}"]` / `["claude", "-p", "{prompt}"]`
- `codex`: `["xdg-terminal-exec", "codex", "{prompt}"]` / `["codex", "exec", "{prompt}"]`
- `ghost`: `["ghost-bar", "--prefill", "{prompt}"]` / `["ghost", "say", "--aside", "-q", "--", "{prompt}"]`

## Security and privacy

- `for-youd` binds `127.0.0.1` only (`7719` by default) under `UMask=0077` (systemd on Linux, LaunchAgent `Umask=63` on macOS) and refuses browser cross-origin requests.
- Every `/api/*` request requires the mode-`0600` bearer token at `$XDG_STATE_HOME/for-you/api-token`.
- Never scans `~/Documents/Notes/` (only optional `~/Documents/Reminders/*.md`, toggleable via `forYou.reminders` / `--no-reminders`).
- Local mode never sends data to Google; cloud decision models require explicit selection.

## License

Apache-2.0 ([LICENSE](LICENSE)).

## More Linux & Omarchy apps

All native Linux and Omarchy apps live at [ferdousbhai.com](https://ferdousbhai.com):

- [Ghost](https://ferdousbhai.com/ghost) ([GitHub](https://github.com/ferdousbhai/ghost)): local-first personal AI assistant for Omarchy, Linux, and Apple Silicon macOS over your mail, chats, calendar, notes, photos, and files, running on local models or your existing AI subscriptions.
- [Cloudmail](https://github.com/ferdousbhai/cloudmail): private custom-domain email with a Screener, native desktop app, web PWA, and CLI on Cloudflare.
- [Messages](https://github.com/ferdousbhai/messages-for-omarchy): WhatsApp, Telegram, Signal, Google Messages, and iMessage in one GTK4 app with a Screener, local plaintext folders, and CLIs.
- [iCloud for Omarchy](https://github.com/ferdousbhai/icloud-for-omarchy): native Linux apps and CLIs for iCloud Mail, Calendar, Contacts, Notes, Reminders, Photos, Find My, and iCloud Drive.
- [Recall](https://github.com/ferdousbhai/recall-for-omarchy): offline Spotlight and semantic search for photos, screenshots, PDFs, audio, video, and code.
- [Omacloud](https://omacloud.computer/) ([GitHub](https://github.com/ferdousbhai/omacloud)): encrypted iCloud alternative, backup, sync, and machine migration for Omarchy files, dotfiles, settings, and keys.
