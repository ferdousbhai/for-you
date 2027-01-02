# for-you

Standalone local-first attention and decision daemon (`for-youd`), CLI (`for-you`), Omarchy bar plugin (`plugin/`), and agent skill (`skills/for-you/SKILL.md`). The local decision-model training pipeline and recursive flywheel live in [ferdousbhai/ghost-models](https://github.com/ferdousbhai/ghost-models) (`decision/`).

## Layout

| Path | Owns |
|---|---|
| `src/server.rs`, `src/http.rs`, `src/token.rs`, `src/client.rs` | Loopback-only authenticated HTTP server (`127.0.0.1:7719`), mode-`0600` bearer token, CLI client |
| `src/host.rs`, `src/daemon.rs`, `src/config.rs` | Runtime coordinator, `state.json` publisher (`$XDG_RUNTIME_DIR/for-you/state.json`), config & Ghost migration |
| `src/for_you.rs`, `src/sources_poll.rs`, `src/inbox.rs` | Cross-app snapshot pollers, event watchers, `Reminders/` inotify, decision triage, reversible action & Undo ledger |
| `src/decision.rs`, `src/decision_client.rs`, `src/calibration.rs`, `src/learn.rs`, `src/setup.rs` | Decision API (`omarchy-local-ai` / `llama-server` `/v1/systemone` + Google `/v1beta/decisions`), `<2 ms` Empirical-Bayes personal calibration prior, `ghost-decision-0.8b` `--lora` consolidation + rollback, guided setup & `omarchy-local-ai` delegation |
| `src/cli/` | `for-you` CLI (`list`, `add`, `open`, `done`, `snooze`, `dismiss`, `act`, `undo`, `learn`, `log`, `inbox`, `context`, `wake`, `decide`, `setup`, `skill`, `status`) |
| `install.sh` | Cross-platform installer (signed package on Arch/Omarchy, source build elsewhere, macOS LaunchAgent) for humans (guided `for-you setup`) and AI agents (`--non-interactive --status --json`) |
| `contrib/launchd/`, `contrib/homebrew/` | macOS LaunchAgent (`com.ferdousbhai.for-youd.plist`) and Homebrew formula template (`for-you.rb`, rendered with `SHA256SUMS` by `.github/workflows/release.yml`) |
| `packaging/` | Arch `PKGBUILD`, its container build (`build-package`), signed repositories (`build-repo`), installer test (`test-install`) |
| `plugin/` | Omarchy bar widget & immediate edge-glow service `ferdousbhai.for-you` (`Widget.qml`, `Card.qml`, `Glow.qml`; reads `$XDG_RUNTIME_DIR/for-you/state.json` + calls `for-you` CLI) |
| `skills/for-you/SKILL.md` | Agent skill installed by `for-you skill install` |

## Rules

1. **Never touch live services or state**: never test against `~/.local/share/for-you`, `~/.config/for-you`, port `7719`, or live port `9932` (`LLAMA_DECISION_BASE_URL=http://127.0.0.1:1` in tests).
2. **Never commit weights or personal data**: `.gguf`, `.tar.gz`, and exported audit JSONLs are gitignored.
3. **Security boundary**: `for-youd` binds `127.0.0.1` only, requires the `0600` bearer token on every route, and refuses browser `Origin`/`Sec-Fetch-Site: cross-site` requests.
4. **Reversibility**: every write/action (`done`, `act`, `snooze`, `dismiss`) has an explicit undo path.
5. **Subtractive UI & clean copy**: keep QML `plugin/`, CLI output, and docs concise; cut redundant labels, restating captions, and duplicate links/CTAs, and pass `slop-detector --max-warnings=0`.
6. **Ship straight to `main`**: commit and push `main`, watch all GitHub Actions runs green (`gh run watch`), and note if locally installed binaries or running `for-youd.service` lag `HEAD` without restarting live services unexpectedly.

## Verification

`bin/check` runs everything: script syntax, the README's install command, dependency budget, format, clippy, tests, release build and the plugin's manifest.

## Releasing

`bin/release X.Y.Z` does all of it: bumps the versions and the README's install command, runs `bin/check`, tags, waits for `release.yml` to build, test and draft the packages and archives, signs the packages with the maintainer's key and publishes. `omarchy update` then brings it, and `verify-release.yml` installs it on both architectures. If it stops, run the same command again.
