#!/usr/bin/env bash
# Install `foryou` + `foryoud`, enable the user daemon, install the Omarchy bar
# plugin and agent skill, and walk through optional decision-model + app setup.
#
# Works for both humans (interactive wizard) and AI agents (non-interactive JSON):
#   curl -fsSL https://raw.githubusercontent.com/ferdousbhai/foryou/main/install.sh | bash
#   bash install.sh --non-interactive --status --json
#   bash install.sh --non-interactive --decision google --apps gmail,github --yes --json
#   bash install.sh --non-interactive --decision local --apps ready --yes --json
set -euo pipefail

REPO_URL="${FORYOU_REPO_URL:-https://github.com/ferdousbhai/foryou.git}"
BIN_DIR="${FORYOU_BIN_DIR:-$HOME/.local/bin}"
SRC_DIR="${FORYOU_SRC_DIR:-$HOME/.local/src/foryou}"
CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"

NON_INTERACTIVE=0
SKIP_SETUP=0
SKIP_PLUGIN=0
SKIP_SKILL=0
SKIP_SERVICE=0
WANT_JSON=0
SETUP_ARGS=()

usage() {
  cat <<'EOF'
Usage: install.sh [installer flags] [foryou setup flags...]

Installer flags:
  --bin-dir <dir>      Install binaries into <dir> (default: ~/.local/bin)
  --non-interactive    Never prompt; pass setup flags or print setup status
  --no-setup           Install binaries/service/plugin/skill without running `foryou setup`
  --no-plugin          Skip installing the Omarchy bar plugin
  --no-skill           Skip installing ~/.agents/skills/foryou/SKILL.md
  --no-service         Skip enabling/starting systemd user service `foryoud.service`
  -h, --help           Show this help

All other flags (e.g. --status, --plan, --decision local|google|none,
--apps <list|ready|all|none>, --reminders, --no-reminders, --import-ghost,
--gemini-key-file <path>, --yes, --json, -q) are forwarded to `foryou setup`.
EOF
}

while (($# > 0)); do
  case "$1" in
    --bin-dir)
      [[ $# -ge 2 ]] || { echo "install.sh: --bin-dir requires a path" >&2; exit 2; }
      BIN_DIR="$2"
      shift 2
      ;;
    --non-interactive)
      NON_INTERACTIVE=1
      shift
      ;;
    --no-setup)
      SKIP_SETUP=1
      shift
      ;;
    --no-plugin)
      SKIP_PLUGIN=1
      shift
      ;;
    --no-skill)
      SKIP_SKILL=1
      shift
      ;;
    --no-service)
      SKIP_SERVICE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --json)
      WANT_JSON=1
      SETUP_ARGS+=("$1")
      shift
      ;;
    *)
      SETUP_ARGS+=("$1")
      shift
      ;;
  esac
done

log() {
  if ((WANT_JSON)); then
    printf '[foryou-install] %s\n' "$*" >&2
  else
    printf '%s\n' "$*"
  fi
}

# Resolve source directory: use current checkout if invoked from inside the repo.
SCRIPT_DIR=""
if [[ -n "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]}" ]]; then
  SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
fi

if [[ -n "$SCRIPT_DIR" && -f "$SCRIPT_DIR/Cargo.toml" && -f "$SCRIPT_DIR/contrib/foryoud.service" ]]; then
  BUILD_DIR="$SCRIPT_DIR"
else
  command -v git >/dev/null || { echo "install.sh: git is required" >&2; exit 1; }
  if [[ -d "$SRC_DIR/.git" ]]; then
    log "Updating $SRC_DIR..."
    git -C "$SRC_DIR" pull --ff-only >&2 || true
  else
    log "Cloning $REPO_URL into $SRC_DIR..."
    mkdir -p "$(dirname -- "$SRC_DIR")"
    git clone --depth 1 "$REPO_URL" "$SRC_DIR" >&2
  fi
  BUILD_DIR="$SRC_DIR"
fi

# Ensure cargo is available (checking ~/.cargo/bin too).
command -v cargo >/dev/null || PATH="$HOME/.cargo/bin:$PATH"
if ! command -v cargo >/dev/null; then
  echo "install.sh: Rust toolchain (cargo) is required. On Omarchy install it with: omarchy pkg add rust" >&2
  exit 1
fi

log "Building foryou and foryoud (release)..."
(cd -- "$BUILD_DIR" && cargo build --release --locked >&2)

log "Installing binaries to $BIN_DIR..."
install -Dm755 "$BUILD_DIR/target/release/foryou" "$BIN_DIR/foryou"
install -Dm755 "$BUILD_DIR/target/release/foryoud" "$BIN_DIR/foryoud"
export PATH="$BIN_DIR:$PATH"

if (( ! SKIP_SERVICE )) && [[ -f "$BUILD_DIR/contrib/foryoud.service" ]]; then
  UNIT_DIR="$CONFIG_HOME/systemd/user"
  mkdir -p "$UNIT_DIR"
  sed "s|^ExecStart=.*|ExecStart=$BIN_DIR/foryoud|" "$BUILD_DIR/contrib/foryoud.service" > "$UNIT_DIR/foryoud.service"
  if command -v systemctl >/dev/null && systemctl --user show-environment >/dev/null 2>&1; then
    log "Enabling and starting foryoud.service..."
    systemctl --user daemon-reload >&2 || true
    systemctl --user enable --now foryoud.service >&2 || true
  else
    log "Installed $UNIT_DIR/foryoud.service (start with: systemctl --user enable --now foryoud.service)."
  fi
fi

if (( ! SKIP_PLUGIN )) && [[ -d "$BUILD_DIR/plugin" ]] && [[ -d "$CONFIG_HOME/omarchy" || -n "$(command -v omarchy 2>/dev/null || true)" ]]; then
  PLUGIN_DST="$CONFIG_HOME/omarchy/plugins/ferdousbhai.foryou"
  mkdir -p "$PLUGIN_DST/i18n"
  install -Dm644 "$BUILD_DIR/plugin/manifest.json" "$PLUGIN_DST/manifest.json"
  install -Dm644 "$BUILD_DIR/plugin/Widget.qml" "$PLUGIN_DST/Widget.qml"
  install -Dm644 "$BUILD_DIR/plugin/Card.qml" "$PLUGIN_DST/Card.qml"
  install -Dm644 "$BUILD_DIR/plugin/i18n/en.json" "$PLUGIN_DST/i18n/en.json"
  log "Installed Omarchy bar plugin to $PLUGIN_DST."
fi

if (( ! SKIP_SKILL )); then
  log "Installing agent skill to ~/.agents/skills/foryou/SKILL.md..."
  "$BIN_DIR/foryou" skill install -q >&2 || true
fi

if (( SKIP_SETUP )); then
  log "Install complete. Run \`foryou setup\` anytime to pick your decision model and optional apps."
  exit 0
fi

# Determine whether we can run the interactive wizard for a human.
HAS_SETUP_FLAGS=0
(( ${#SETUP_ARGS[@]} > 0 )) && HAS_SETUP_FLAGS=1

if (( ! NON_INTERACTIVE && ! HAS_SETUP_FLAGS && ! WANT_JSON )); then
  if [[ -t 0 && -t 1 ]]; then
    exec "$BIN_DIR/foryou" setup
  elif [[ -t 1 && -r /dev/tty && -w /dev/tty ]]; then
    # Supports `curl -fsSL .../install.sh | bash` interactively for humans.
    exec "$BIN_DIR/foryou" setup </dev/tty >/dev/tty
  fi
fi

# Non-interactive or explicit setup flags (AI agent / scripted flow).
if (( HAS_SETUP_FLAGS )); then
  exec "$BIN_DIR/foryou" setup "${SETUP_ARGS[@]}"
else
  exec "$BIN_DIR/foryou" setup --status
fi
