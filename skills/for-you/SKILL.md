---
name: for-you
description: Set up and triage cross-app attention items (Gmail/Calendar, iCloud, HEY, Cloudmail, WhatsApp, Telegram, Signal, GitHub, optional local Reminders) using either a local 0.8B decision model or Google's decision models via the `for-you` CLI (`for-you`, `for-you setup`, `for-you done`, `for-you snooze`, `for-you act`, `for-you undo`, `for-you add`, `for-you decide`). Use when installing or configuring For you and its optional app CLIs, checking what needs attention, reviewing open items, posting worker outcomes, classifying batches, or updating the local decision model from owner overrides / Google decision labels.
---

# For you (`for-you`)

Cross-app attention and decision hub (`for-youd` daemon on `127.0.0.1:7719` + `for-you` CLI + minimalist Omarchy bar widget + macOS LaunchAgent + agent skill) for Arch Linux / Omarchy and macOS (Apple Silicon). Harness-agnostic: works standalone or directly with `agy`, Claude Code, Codex, Ghost, or any custom script.

## First-time setup and connecting optional apps

Every app integration is optional; never install tools the user does not use. Optimize for minimum user effort:

1. Inspect what is already installed, signed in, and wired (read-only):
   - `for-you setup --status --json` (or `bash install.sh --non-interactive --status --json` from a clone; on Apple Silicon macOS you can also install the release `for-you.rb` Homebrew formula or `for-you-<ver>-aarch64-apple-darwin.tar.gz` archive verified against `SHA256SUMS`).
   - If `ghostImportAvailable.available` is `true`, offer `for-you setup --import-ghost` first to carry over existing watchers and sources in one command.
2. Ask the user (at most 1-2 concise questions, skipping anything already connected):
   - Decision model:
     - Local `ghost-decision-0.8b`: runs privately on CPU via `omarchy-local-ai` (`omarchy models use ghost-decision-0.8b`, `774 MiB` download, ~1.5 GB RAM, free, offline; nothing leaves the machine). Requires `omarchy-local-ai` or a running `llama-server` via `LLAMA_DECISION_BASE_URL`.
     - Cloud Google (`google/gemini-decision-2`, or any newer `google/gemini-decision-*`): zero download, zero local RAM, works anywhere without `omarchy-local-ai`, ~$0.10/1M input tokens with a free AI Studio tier (`https://aistudio.google.com/apikey`); sends item previews to Google.
     - Skip: For you still works unfiltered.
   - Optional apps they actually use:
     - Mail & Calendar: `gmail` (Gmail + Google Calendar via `gwscli`), `icloud` (Mail, Calendar, Reminders, Notes), `hey` (HEY Mail), `cloudmail`
     - Chats: `whatsapp` (`wacli`), `telegram` (`tgcli`), `signal` (`sigcli`)
     - Native macOS apps (single signed `ghost-apple` helper): `imessage` (`ghost-apple messages`), `apple-mail` (`ghost-apple mail`), `apple-reminders` (`ghost-apple reminders`), `apple-calendar` (`ghost-apple calendar`)
     - Code: `github` (`gh` notifications & PR reviews)
     - Local Markdown: `~/Documents/Reminders/*.md` (optional, toggle via `--reminders` / `--no-reminders`; `~/Documents/Notes/` is never auto-scanned).
3. Preview the exact batched install and auth plan before mutating anything:
   - `for-you setup --apps <csv|ready|none> --decision <local|google|google/gemini-decision-*|none> --plan --json`
4. Apply non-interactive steps:
   - `for-you setup --apps <csv|ready|none> --decision <local|google|google/gemini-decision-*|none> --yes --json` (add `--no-reminders` if opted out).
   - Never ask for passwords, QR codes, OAuth tokens, or API keys in chat. For any returned `pendingInstallTerminalCommand`, `needsAuth[].terminalAuthCommand`, or missing Google API key (`https://aistudio.google.com/apikey` -> mode-`0600` `~/.config/for-you/gemini-api-key`), launch the terminal command so the user completes it directly, then re-run `for-you setup --apps <csv> --yes --json` to connect newly signed-in apps and verify For you live.

## Inspect and triage items

- `for-you` (`--refresh`, `--json`): list curated urgent items across connected apps, due Reminders, and posted worker items.
- `for-you add <title> [--source <name>] [--from <who>] [--snippet <text>] [--url <https://...>] [--id <id>]`: surface a finished subagent, build, or script result in the owner's bar card.
- `for-you open <id>`: open an item locally in its native app, browser, or editor.
- `for-you done <id> [--undo]`: mark handled (ticks `- [ ]` <-> `- [x]` in `Reminders/<List>.md` or clears by fingerprint; reversible).
- `for-you snooze <id> [--hours <n>] [--undo]`: hide for 1-720 h (default 24 h).
- `for-you dismiss <id> [--undo]`: hide until content changes.
- `for-you act <id> <archive|spam|trash|block>`: execute a configured source action; `for-you log` lists the 200-entry ledger; `for-you undo <action-id>` reverses it and protects that sender.
- `for-you inbox`: inspect raw waiting watcher events.
- `for-you wake [--source <name>] [--app <app>] [--subcommand <sub>]`: wake matching pollers immediately after you mutate mail, chats, or issues.
- `for-you context "<prompt>"`: return the bounded `<for-you>` (or `<inbox>`) context block for the current turn.

## Review workflow and harness handoff

When asked to review or handle For you items:
1. Run `for-you --refresh --json`.
2. Read the underlying source items (read-only) before proposing actions.
3. Ask the owner to approve actions one decision at a time, showing exact recipient and draft/action before sending, deleting, or archiving.
4. Execute only approved actions, mark handled items `for-you done <id>`, and call `for-you wake --app <cli>` if you mutated a source app.

Install this skill across all detected harnesses (`~/.agents/skills/for-you/SKILL.md` plus symlinks for `~/.claude/skills/for-you` and `~/.codex/skills/for-you` when present) with `for-you skill install`. To tune background firehose batching or connect the bar widget / unattended `forYou.autoReviewAt` to any harness, configure `forYou.batchSettleSeconds` (default `20`), `forYou.batchMaxWaitSeconds` (default `600`), `agentCommand`, and/or `forYou.autoReviewCommand` with `{prompt}` in `~/.config/for-you/config.json` (e.g., `["agy", "-p", "{prompt}"]`, `["claude", "-p", "{prompt}"]`, `["codex", "exec", "{prompt}"]`, or `["ghost", "say", "--aside", "-q", "--", "{prompt}"]`).

## Decision model (`for-you decide`)

Zero-prose calibrated classifier running local `ghost-decision-0.8b` (auto-discovered from `omarchy-local-ai` or `LLAMA_DECISION_BASE_URL` / `:9932`) or cloud `google/gemini-decision-2` (and any newer `google/gemini-decision-*`):
- `for-you decide model [list|local|<provider>/<model>]`
- `for-you decide --question "..." --choice a="desc" --choice b="desc" --state '{"title":"..."}'`
- `for-you decide --batch --spec spec.json < items.jsonl` (streams large batches safely)

## Auditing and updating the local decision model

- `for-you decide audit [--teacher] [--sample 40] [--source <name>]`: inspect real-world triage accuracy, owner corrections (`undone`, `dismissed`, `manual_*`), and optional shadow diff against `google/gemini-decision-2` (or `--teacher-model <id>`).
- `for-you decide audit --teacher --export overrides.jsonl` (add `--overrides-only` for owner corrections alone): export a clean training shard from your overrides and/or latest Google decision model labels.
- Manage the `omarchy-local-ai` local model via `for-you setup`:
  - `for-you setup --decision local --yes` (delegates to `omarchy models use ghost-decision-0.8b`)
  - `for-you setup --update-decision` (delegates to `omarchy-local-ai update ghost-decision-0.8b`)
  - `for-you setup --remove-decision` (delegates to `omarchy-local-ai remove ghost-decision-0.8b` and cleans up legacy standalone files)
- Retrain/distill custom weights with [ghost-models](https://github.com/ferdousbhai/ghost-models) (`decision/flywheel/mine_and_anonymize.py` -> `build_dataset.py` -> `train.py` -> `decision/flywheel/promote.py`).
