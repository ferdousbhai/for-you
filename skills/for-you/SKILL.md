---
name: for-you
description: Set up and triage cross-app attention items (Gmail/Calendar, unified iCloud & macOS Apple apps, HEY, Cloudmail, WhatsApp, Telegram, Signal, Google Messages, iMessage, GitHub, optional local Reminders) using a local 0.8B or Google decision model via `for-you` and its WAL `~/.local/share/for-you/state.sqlite` database. Use when checking what needs attention, reviewing open items, running reversible actions/undo, posting worker outcomes, classifying batches, or configuring optional apps and decision models.
---

# For you (`for-you`)

Local-first attention hub (`for-youd` on `127.0.0.1:7719` + `for-you` CLI + WAL `~/.local/share/for-you/state.sqlite`) for Linux/Omarchy and Apple Silicon macOS.

## Quick Reference

| Task | Command | Notes |
|---|---|---|
| List urgent items | `for-you [--refresh] [--limit 20] [--json]` | Default cap `20` in text; `--refresh` re-polls + rescores |
| Post worker outcome | `for-you add "<title>" [--source S] [--from W] [--snippet T] [--url U] [--id ID]` | Surfaces script/agent result in feed |
| Open item locally | `for-you open <id>` | Opens native app, deep link, browser, or `Reminders/*.md` |
| Mark handled | `for-you done <id> [--undo]` | Ticks `Reminders/*.md` checkbox or clears by fingerprint |
| Snooze / dismiss | `for-you snooze <id> [--hours 24] [--undo]` / `for-you dismiss <id> [--undo]` | `1–720` h snooze; dismiss hides until content changes |
| Source action & undo | `for-you act <id> <archive\|spam\|trash\|block\|handle\|urgent\|not_urgent>` / `for-you undo <action-id>` | Reversible; `urgent`/`not_urgent` tune immediate alerts |
| Wake pollers | `for-you wake [--source S] [--app A] [--subcommand C]` | Wake pollers after mutating mail/chats/issues |
| Wait for X, do Y | `for-you wait add "<when X>" --do "<do Y>" [--agent agy\|claude\|codex\|ghost] [--model M] [--expires D] [--source S] [--match K] [--cwd D]` | Decision-gated trigger (`-- <cmd...>` for raw argv, `remove <id> [--undo]`, `test <id>`) |
| Turn context | `for-you context "<prompt>" [--mark-reviewed]` | Bounded `<for-you>` / `<inbox>` block |
| Health & setup | `for-you status [--json]` / `for-you setup --status --json` | Read-only status; never blocks off a TTY |
| Classify / batch | `for-you decide --question "..." --choice a="desc" --choice b="desc" --state '{...}'` | Add `--batch --spec spec.json < items.jsonl` for streams |
| Model & teacher export | `for-you decide model [local\|google/gemini-decision-2]` / `for-you decide audit [--teacher] [--overrides-only] [--export f.jsonl]` | Supports `google/gemini-decision-*` & `--clear` |
| Personal memory | `for-you learn [--now\|--undo\|--key <sg_live_...>] [--json]` | Updates or rolls back personal `ghost-decision-0.8b` memory |
| Install skill | `for-you skill install` | Writes `~/.agents/skills/for-you/SKILL.md` + harness symlinks |

## Read State Directly via SQLite (`~/.local/share/for-you/state.sqlite`)

Instead of custom read/log/list wrappers, query the WAL database read-only with `sqlite3 -readonly -json ~/.local/share/for-you/state.sqlite`:

- **Action ledger (for `for-you undo <id>`):** `SELECT id, source, action, from_who, title, dry_run, undone, at FROM actions ORDER BY pos ASC LIMIT 20`
- **Raw watcher arrivals:** `SELECT source, id, from_who, line, at FROM inbox ORDER BY pos ASC LIMIT 20`
- **Wait rules:** `SELECT id, status, when_cond, repeat, fire_count, expires_at FROM waits ORDER BY pos ASC`
- **Decision audit & overrides:** `SELECT source, outcome, from_address, at FROM decision_overrides ORDER BY at DESC LIMIT 40`

## Review & Safety Workflow

1. Run `for-you --refresh --json` and inspect underlying source items read-only first.
2. Ask the owner to confirm before sending, deleting, or archiving (show exact recipient/target).
3. Separate true positives from false positives for the `ghost-decision-0.8b` flywheel: use `for-you done <id>` ONLY for true positives you actually handled; for false positives (auto-receipts, cold pitches, FYI noise, group chatter not for the owner), use `for-you dismiss <id>` (hide) or `for-you act <id> <archive|spam|trash|block>` (source action) so `decision_audit` records `owner_override` training targets. Run `for-you wake --app <cli>` after external CLI mutations.
4. Reversible by default: `for-you undo <action-id>` reverses logged actions (and logs an `"undone"` false-negative override); `for-you done --undo`, `snooze --undo`, `dismiss --undo` restore items.

## Setup & Optional Apps

Every app is optional; never install unused tools or ask for passwords, QR codes, OAuth tokens, or API keys in chat.

1. Inspect read-only: `for-you setup --status --json` (if `ghostImportAvailable.available` is `true`, offer `for-you setup --import-ghost`).
2. Preview plan: `for-you setup --apps <csv|ready|none> --decision <local|google|google/gemini-decision-*|none> --plan --json`.
3. Apply: re-run with `--yes --json` (add `--no-reminders` to skip `~/Documents/Reminders/*.md`; `~/Documents/Notes/` is never auto-scanned). For any `pendingInstallTerminalCommand`, `needsAuth[].terminalAuthCommand`, or Google AI Studio key (`~/.config/for-you/gemini-api-key`, mode `0600`), let the owner complete it in a terminal, then re-run `for-you setup --apps <csv> --yes --json`.
- **Apps:** `gmail` (`gwscli`), `icloud` (Linux Mail/Calendar/Reminders/Notes), `apple-mail` / `apple-reminders` / `apple-calendar` (macOS unified `icloud`), `hey`, `cloudmail`, `whatsapp` (`wacli`) / `telegram` (`tgcli`) / `signal` (`sigcli`) / `google-messages` (`gmsgcli`) / `imessage` (`imsgcli`), `github` (`gh`).
- **Decision models:** local `ghost-decision-0.8b` (`774 MiB` CPU via `omarchy-local-ai` or `LLAMA_DECISION_BASE_URL`, private/offline; manage with `--decision update` / `--decision remove`), cloud `google/gemini-decision-2` (zero download/RAM, free AI Studio tier, sends item previews to Google), or `none` (unfiltered).
- **Config (`~/.config/for-you/config.json`):** `forYou.batchSettleSeconds` (`20`), `forYou.batchMaxWaitSeconds` (`600`), `agentCommand`, `forYou.autoReviewAt`, `forYou.autoReviewCommand`, `forYou.waitCommand` (`{prompt}` substitution).
