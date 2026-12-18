---
name: foryou
description: Triage cross-app attention items (mail, WhatsApp, Telegram, Signal, calendar, reminders, GitHub) using the local decision model via the `foryou` CLI (`foryou`, `foryou done`, `foryou snooze`, `foryou act`, `foryou undo`, `foryou add`, `foryou decide`, `foryou setup`). Use when checking what needs attention, reviewing open items, posting worker outcomes, classifying batches with the local 0.8B decision model, or updating the local decision model from owner overrides / Google's decision model.
---

# For you (`foryou`)

Local-first decision-model triage hub (`foryoud` daemon on `127.0.0.1:7719` + `foryou` CLI + Omarchy bar widget). Works with any agent.

## Inspect & triage items

- `foryou` (`--refresh`, `--json`) — list curated urgent items across mail, chats, calendar, due Reminders, and posted worker items.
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
1. Run `foryou --refresh --json` (and inspect due `Reminders/*.md` if relevant).
2. Read the underlying source items (read-only) before proposing actions.
3. Ask the owner to approve actions one decision at a time, showing exact recipient and draft/action before sending, deleting, or archiving.
4. Execute only approved actions, mark handled items `foryou done <id>`, and call `foryou wake --app <cli>` if you mutated a source app.

## Local decision model (`foryou decide`)

Zero-prose calibrated classifier running local `ghost-decision-0.8b` (`127.0.0.1:9932`) or opt-in `google/gemini-decision-1`:
- `foryou decide model [list|local|<provider>/<model>]`
- `foryou decide --question "..." --choice a="desc" --choice b="desc" --state '{"title":"..."}'`
- `foryou decide --batch --spec spec.json < items.jsonl` (streams large batches safely)

## Auditing & updating the local decision model

- `foryou decide audit [--teacher] [--sample 40] [--source <name>]` — inspect real-world triage accuracy, owner corrections (`undone`, `dismissed`, `manual_*`), and optional shadow diff against the latest `google/gemini-decision-1`.
- `foryou decide audit --teacher --export overrides.jsonl` (add `--overrides-only` for owner corrections alone) — export a clean training shard from your overrides and/or latest Google decision model labels.
- Retrain/distill with the repo's `training/` scripts (`build_dataset.py --extra-shard overrides.jsonl` -> `train.py` -> `eval.py`), then install with automatic backup + health-check rollback:
  - `foryou setup --model-file ./updated-Q8_0.gguf --yes`
  - `foryou setup --update-decision --yes` (pull latest published Hugging Face GGUF if newer)
  - `foryou setup --rollback-decision --yes` (restore previous GGUF)
