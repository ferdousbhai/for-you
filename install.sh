#!/usr/bin/env bash
# Install `for-you` + `for-youd`, enable the user daemon (systemd on Linux,
# LaunchAgent on macOS), install the Omarchy bar plugin (on Linux/Omarchy) and
# agent skill, and walk through optional decision-model + app setup.
#
# Works for both humans (interactive wizard) and AI agents (non-interactive JSON):
#   bash install.sh
#   bash install.sh --non-interactive --status --json
#   bash install.sh --non-interactive --decision google --apps gmail,github --yes --json
#   bash install.sh --non-interactive --decision local --apps ready --yes --json
set -euo pipefail

REPO_URL="${FOR_YOU_REPO_URL:-https://github.com/ferdousbhai/for-you.git}"
BIN_DIR="${FOR_YOU_BIN_DIR:-$HOME/.local/bin}"
SRC_DIR="${FOR_YOU_SRC_DIR:-$HOME/.local/src/for-you}"
CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
OS="$(uname -s)"

NON_INTERACTIVE=0
SKIP_SETUP=0
SKIP_PLUGIN=0
SKIP_SKILL=0
SKIP_SERVICE=0
WANT_JSON=0
SETUP_ARGS=()

usage() {
  cat <<'EOF'
Usage: install.sh [installer flags] [for-you setup flags...]

Installer flags:
  --bin-dir <dir>      Install binaries into <dir> (default: ~/.local/bin)
  --non-interactive    Never prompt; pass setup flags or print setup status
  --no-setup           Install binaries/service/plugin/skill without running `for-you setup`
  --no-plugin          Skip installing the Omarchy bar plugin (Linux/Omarchy only)
  --no-skill           Skip installing ~/.agents/skills/for-you/SKILL.md
  --no-service         Skip enabling/starting for-youd (systemd on Linux, LaunchAgent on macOS)
  -h, --help           Show this help

All other flags (e.g. --status, --plan, --decision local|google|none,
--apps <list|ready|all|none>, --reminders, --no-reminders, --import-ghost,
--gemini-key-file <path>, --yes, --json, -q) are forwarded to `for-you setup`.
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
    printf '[for-you-install] %s\n' "$*" >&2
  else
    printf '%s\n' "$*"
  fi
}

# Resolve source directory: use current checkout if invoked from inside the repo.
SCRIPT_DIR=""
if [[ -n "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]}" ]]; then
  SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
fi

if [[ -n "$SCRIPT_DIR" && -f "$SCRIPT_DIR/Cargo.toml" && ( -f "$SCRIPT_DIR/contrib/for-youd.service" || -f "$SCRIPT_DIR/contrib/launchd/com.ferdousbhai.for-youd.plist" ) ]]; then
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
  if [[ "$OS" == "Darwin" ]]; then
    echo "install.sh: Rust toolchain (cargo) is required to build from source. Install via \`brew install rust\`, or use the prebuilt aarch64-apple-darwin release archive / Homebrew formula." >&2
  else
    echo "install.sh: Rust toolchain (cargo) is required. On Omarchy install it with: omarchy pkg add rust" >&2
  fi
  exit 1
fi

log "Building for-you and for-youd (release)..."
(cd -- "$BUILD_DIR" && cargo build --release --locked >&2)

log "Installing binaries to $BIN_DIR..."
mkdir -p "$BIN_DIR"
install -m755 "$BUILD_DIR/target/release/for-you" "$BIN_DIR/for-you"
install -m755 "$BUILD_DIR/target/release/for-youd" "$BIN_DIR/for-youd"
export PATH="$BIN_DIR:$PATH"

if (( ! SKIP_SERVICE )); then
  if [[ "$OS" == "Darwin" ]] && [[ -f "$BUILD_DIR/contrib/launchd/com.ferdousbhai.for-youd.plist" ]]; then
    AGENTS_DIR="$HOME/Library/LaunchAgents"
    PLIST_DST="$AGENTS_DIR/com.ferdousbhai.for-youd.plist"
    mkdir -p "$AGENTS_DIR"
    PLIST_PATH="/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
    case ":$PLIST_PATH:" in
      *":$BIN_DIR:"*) ;;
      *) PLIST_PATH="$BIN_DIR:$PLIST_PATH" ;;
    esac
    sed \
      -e "s|<string>/opt/homebrew/bin/for-youd</string>|<string>$BIN_DIR/for-youd</string>|" \
      -e "s|<string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string>|<string>$PLIST_PATH</string>|" \
      "$BUILD_DIR/contrib/launchd/com.ferdousbhai.for-youd.plist" > "$PLIST_DST"
    chmod 644 "$PLIST_DST"
    if command -v launchctl >/dev/null 2>&1 && launchctl print "gui/$(id -u)" >/dev/null 2>&1; then
      log "Loading LaunchAgent com.ferdousbhai.for-youd..."
      launchctl bootout "gui/$(id -u)" "$PLIST_DST" >/dev/null 2>&1 || true
      launchctl bootstrap "gui/$(id -u)" "$PLIST_DST" >&2 || true
    else
      log "Installed $PLIST_DST (start with: launchctl bootstrap gui/\$(id -u) $PLIST_DST)."
    fi
  elif [[ "$OS" != "Darwin" ]] && [[ -f "$BUILD_DIR/contrib/for-youd.service" ]]; then
    UNIT_DIR="$CONFIG_HOME/systemd/user"
    mkdir -p "$UNIT_DIR"
    sed "s|^ExecStart=.*|ExecStart=$BIN_DIR/for-youd|" "$BUILD_DIR/contrib/for-youd.service" > "$UNIT_DIR/for-youd.service"
    if command -v systemctl >/dev/null && systemctl --user show-environment >/dev/null 2>&1; then
      log "Enabling and starting for-youd.service..."
      systemctl --user daemon-reload >&2 || true
      systemctl --user enable --now for-youd.service >&2 || true
    else
      log "Installed $UNIT_DIR/for-youd.service (start with: systemctl --user enable --now for-youd.service)."
    fi
  fi
fi

if (( ! SKIP_PLUGIN )) && [[ "$OS" != "Darwin" ]] && [[ -d "$BUILD_DIR/plugin" ]] && [[ -d "$CONFIG_HOME/omarchy" || -n "$(command -v omarchy 2>/dev/null || true)" ]]; then
  PLUGIN_DST="$CONFIG_HOME/omarchy/plugins/ferdousbhai.for-you"
  mkdir -p "$PLUGIN_DST/i18n"
  install -m644 "$BUILD_DIR/plugin/manifest.json" "$PLUGIN_DST/manifest.json"
  install -m644 "$BUILD_DIR/plugin/Widget.qml" "$PLUGIN_DST/Widget.qml"
  install -m644 "$BUILD_DIR/plugin/Card.qml" "$PLUGIN_DST/Card.qml"
  install -m644 "$BUILD_DIR/plugin/i18n/en.json" "$PLUGIN_DST/i18n/en.json"
  if command -v omarchy >/dev/null 2>&1; then
    SHELL_CFG="$CONFIG_HOME/omarchy/shell.json"
    if [[ ! -f "$SHELL_CFG" ]] || ! grep -q '"ferdousbhai\.for-you"' "$SHELL_CFG" 2>/dev/null; then
      omarchy-shell -q shell rescanPlugins >&2 || true
      omarchy bar put ferdousbhai.for-you >&2 || true
    fi
  fi
  log "Installed Omarchy bar plugin to $PLUGIN_DST."
fi

if (( ! SKIP_SKILL )); then
  log "Installing agent skill to ~/.agents/skills/for-you/SKILL.md..."
  "$BIN_DIR/for-you" skill install -q >&2 || true
fi

if (( SKIP_SETUP )); then
  log "Install complete. Run \`for-you setup\` anytime to pick your decision model and optional apps."
  exit 0
fi

# Determine whether we can run the interactive wizard for a human.
HAS_SETUP_FLAGS=0
(( ${#SETUP_ARGS[@]} > 0 )) && HAS_SETUP_FLAGS=1

if (( ! NON_INTERACTIVE && ! HAS_SETUP_FLAGS && ! WANT_JSON )); then
  if [[ -t 0 && -t 1 ]]; then
    exec "$BIN_DIR/for-you" setup
  elif [[ -t 1 && -r /dev/tty && -w /dev/tty ]]; then
    # Allow interactive setup when stdin is redirected while /dev/tty is available.
    exec "$BIN_DIR/for-you" setup </dev/tty >/dev/tty
  fi
fi

# Non-interactive or explicit setup flags (AI agent / scripted flow).
if (( HAS_SETUP_FLAGS )); then
  exec "$BIN_DIR/for-you" setup "${SETUP_ARGS[@]}"
else
  exec "$BIN_DIR/for-you" setup --status
fi
