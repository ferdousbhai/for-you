---
name: foryou
description: Set up and triage cross-app attention items (Gmail/Calendar, iCloud, HEY, Cloudmail, WhatsApp, Telegram, Signal, GitHub, optional local Reminders) using either the local 0.8B decision model or cloud Gemini Decision 2 via the `foryou` CLI (`foryou`, `foryou setup`, `foryou done`, `foryou snooze`, `foryou act`, `foryou undo`, `foryou add`, `foryou decide`). Use when installing or configuring For you and its optional app CLIs, checking what needs attention, reviewing open items, posting worker outcomes, classifying batches, or updating the local decision model from owner overrides / Gemini Decision 2.
---

# For you (`foryou`)

Cross-app attention and decision hub (`foryoud` daemon on `127.0.0.1:7719` + `foryou` CLI + Omarchy bar widget). Works standalone or with any agent.

## First-time setup & connecting optional apps

Every app integration is optional — never install tools the user does not use. Optimize for minimum user effort:

1. Inspect what is already installed, signed in, and wired (read-only):
   - `foryou setup --status --json` (or `bash install.sh --non-interactive --status --json` if installing from source).
   - If `ghostImportAvailable.available` is `true`, offer `foryou setup --import-ghost` first to carry over existing watchers/sources in one command.
2. Ask the user (at most 1–2 concise questions, skipping anything already connected):
   - **Decision model**:
     - **Local `ghost-decision-0.8b`** — runs privately on CPU (`774 MiB` download, ~1.1 GB RAM, free, offline; nothing leaves the machine).
     - **Cloud Gemini Decision 2 (`google/gemini-decision-2`)** — zero download, zero local RAM, frontier accuracy (~$0.10/1M input tokens, free tier at `https://aistudio.google.com/apikey`); sends item previews to Google (great low-effort option if the user already trusts Google with Gmail/Calendar).
     - **Skip** — For you still works unfiltered.
   - **Optional apps they actually use**:
     - Mail & Calendar: `gmail` (Gmail + Google Calendar via `gwscli`), `icloud` (Mail, Calendar, Reminders, Notes), `hey` (HEY Mail), `cloudmail`
     - Chats: `whatsapp` (`wacli`), `telegram` (`tgcli`), `signal` (`sigcli`)
     - Code: `github` (`gh` notifications & PR reviews)
     - Local Markdown: `~/Documents/Reminders/*.md` (optional, toggle via `--reminders` / `--no-reminders`; `~/Documents/Notes/` is never auto-scanned for privacy).
3. Preview the exact batched install & auth plan before mutating anything:
   - `foryou setup --apps <csv|ready|none> --decision <local|google|none> --plan --json`
4. Apply non-interactive steps:
   - `foryou setup --apps <csv|ready|none> --decision <local|google|none> --yes --json` (add `--no-reminders` if opted out).
   - Never ask for passwords, QR codes, OAuth tokens, or API keys in chat. For any returned `pendingInstallTerminalCommand`, `needsAuth[].terminalAuthCommand`, or missing Google API key (`https://aistudio.google.com/apikey` -> mode-`0600` `~/.config/foryou/gemini-api-key`), launch the terminal command so the user completes it directly, then re-run `foryou setup --apps <csv> --yes --json` to connect newly signed-in apps and verify For you live.

## Inspect & triage items

- `foryou` (`--refresh`, `--json`) — list curated urgent items across connected apps, due Reminders, and posted worker items.
- `foryou add <title> [--source <name>] [--from <who>] [--snippet <text>] [--url <https://...>] [--id <id>]` — surface a finished subagent, build, or script result in the owner's bar card.
- `foryou open <id>` — open an item locally in its native app, browser, or editor.
- `foryou done <id> [--undo]` — mark handled (ticks `- [ ]` <-> `- [x]` in `Reminders/<List>.md` or clears by fingerprint; reversible).
- `foryou snooze <id> [--hours <n>] [--undo]` — hide for 1–720 h (default 24 h).
- `foryou dismiss <id> [--undo]` — hide until content changes.
- `foryou act <id> <archive|spam|trash|block>` — execute a configured source action; `foryou log` lists the 200-entry ledger; `foryou undo <action-id>` reverses it and protects that sender.
- `foryou inbox` — inspect raw waiting watcher events.
- `foryou wake [--source <name>] [--app <app>] [--subcommand <sub>]` — wake matching pollers immediately after you mutate mail/chats/issues.
- `foryou context "<prompt>"` — return the bounded `<for-you>` (or `<inbox>`) context block for the current turn.

## Review workflow

When asked to review or handle For you items:
1. Run `foryou --refresh --json`.
2. Read the underlying source items (read-only) before proposing actions.
3. Ask the owner to approve actions one decision at a time, showing exact recipient and draft/action before sending, deleting, or archiving.
4. Execute only approved actions, mark handled items `foryou done <id>`, and call `foryou wake --app <cli>` if you mutated a source app.

## Decision model (`foryou decide`)

Zero-prose calibrated classifier running local `ghost-decision-0.8b` (`127.0.0.1:9932`) or cloud `google/gemini-decision-2`:
- `foryou decide model [list|local|<provider>/<model>]`
- `foryou decide --question "..." --choice a="desc" --choice b="desc" --state '{"title":"..."}'`
- `foryou decide --batch --spec spec.json < items.jsonl` (streams large batches safely)

## Auditing & updating the local decision model

- `foryou decide audit [--teacher] [--sample 40] [--source <name>]` — inspect real-world triage accuracy, owner corrections (`undone`, `dismissed`, `manual_*`), and optional shadow diff against `google/gemini-decision-2` (or `--teacher-model <id>`).
- `foryou decide audit --teacher --export overrides.jsonl` (add `--overrides-only` for owner corrections alone) — export a clean training shard from your overrides and/or latest Google decision model labels.
- Retrain/distill with the repo's `training/` scripts (`build_dataset.py --extra-shard overrides.jsonl` -> `train.py` -> `eval.py`), then install with automatic backup + health-check rollback:
  - `foryou setup --model-file ./updated-Q8_0.gguf --yes`
  - `foryou setup --update-decision --yes` (pull latest published Hugging Face GGUF if newer)
  - `foryou setup --rollback-decision --yes` (restore previous GGUF)
