#!/usr/bin/env bash
# Install `for-you` + `for-youd`, enable the user daemon (systemd on Linux,
# LaunchAgent on macOS), install the Omarchy bar plugin (on Linux/Omarchy) and
# agent skill, and walk through optional decision-model + app setup.
#
# On Omarchy / Arch Linux it installs the signed package (sudo asks for your
# password), so `omarchy update` brings later versions. Elsewhere, from a clone,
# or with --bin-dir it builds from source. Run it as your own user, not root.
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
RELEASES="${FOR_YOU_RELEASES:-https://github.com/ferdousbhai/for-you/releases/latest/download}"
SIGNING_KEY_FINGERPRINT=52130299581DAD685226900CA89CA1A6A1E74251

NON_INTERACTIVE=0
SKIP_SETUP=0
SKIP_PLUGIN=0
SKIP_SKILL=0
SKIP_SERVICE=0
WANT_JSON=0
SETUP_ARGS=()
FROM_SOURCE=0
[[ -z ${FOR_YOU_BIN_DIR:-} ]] || FROM_SOURCE=1

usage() {
  cat <<'EOF'
Usage: install.sh [installer flags] [for-you setup flags...]

Installer flags:
  --bin-dir <dir>      Build from source and install binaries into <dir>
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
      FROM_SOURCE=1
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

install_from_source() {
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
  PLUGIN_SRC="$BUILD_DIR/plugin"
}

TMPFILES=()
trap 'for f in ${TMPFILES[@]+"${TMPFILES[@]}"}; do [[ ! -e $f ]] || sudo rm -f -- "$f"; done' EXIT

# --- add_signed_repo (shared) ---
# Trust a project's package-signing key (checked against the pinned
# fingerprint), add its signed pacman repository, and keep the repository
# across `omarchy refresh pacman`, which rewrites /etc/pacman.conf from
# Omarchy's defaults and then runs the user's pre-refresh-pacman hooks.
# Works as root (`sudo bash`) or as a desktop user (sudo inside). Other
# installers carry copies, each pinned by its repository's test; a copy
# is only as safe as its last port, so carry a change to every one.
write_signed_repo_conf() {
  local name="$1" release="$2"
  local conf="/etc/pacman.d/$name.conf" sudo='' conf_tmp
  (( EUID == 0 )) || sudo=sudo
  conf_tmp="$($sudo mktemp "$conf.XXXXXX")"
  TMPFILES+=("$conf_tmp")
  printf '[%s]\nSigLevel = Required DatabaseRequired\nServer = %s\n' "$name" "$release" | $sudo tee "$conf_tmp" >/dev/null
  $sudo chmod 644 "$conf_tmp"
  $sudo mv -f "$conf_tmp" "$conf"
}

add_signed_repo() {
  local name="$1" release="$2" fingerprint="$3"
  local include="Include = /etc/pacman.d/$name.conf"
  local sudo='' key user home uid='' hook_dir
  local -a as_user=()
  (( EUID == 0 )) || sudo=sudo
  key="$(mktemp)"
  TMPFILES+=("$key")
  if ! curl -fsSL "$release/$name-signing-key.asc" -o "$key"; then
    rm -f "$key"
    echo "Could not download the package-signing key from $release." >&2
    return 1
  fi
  # Exactly one primary key, and it is the pinned one: a subkey with the
  # pinned fingerprint, or a second primary bundled alongside, is refused.
  if ! gpg --batch --with-colons --show-keys "$key" 2>/dev/null | awk -F: -v pin="$fingerprint" '
    $1 == "fpr" && after_pub { primary = $10 }
    { after_pub = 0 }
    $1 == "pub" { pubs++; after_pub = 1 }
    END { exit !(pubs == 1 && primary == pin) }
  '; then
    rm -f "$key"
    echo "The downloaded key does not match the pinned fingerprint $fingerprint; nothing was changed." >&2
    return 1
  fi
  $sudo pacman-key --add "$key"
  $sudo pacman-key --lsign-key "$fingerprint"
  rm -f "$key"
  write_signed_repo_conf "$name" "$release"
  # ARM updates replace [omarchy] and everything below its header up to
  # the next section. Keep our Include before repository sections so it
  # cannot be mistaken for part of [omarchy], even on an existing install.
  # Runs in a subshell so its EXIT trap is self-contained when serialized into
  # the hook and never replaces the installer's own trap.
  restore_repo_include() (
    local repo_include=$1 temporary='' new='' run_sudo=''
    (( EUID == 0 )) || run_sudo=sudo
    trap '[[ -z $temporary ]] || rm -f "$temporary" 2>/dev/null || true; [[ -z $new || ( ! -e $new && ! -L $new ) ]] || $run_sudo rm -f "$new" 2>/dev/null || true' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    temporary=$(mktemp)
    awk -v repo_include="$repo_include" '
      $0 == repo_include { next }
      !added && /^[[:space:]]*\[/ && !/^[[:space:]]*\[options\]/ {
        print repo_include
        added = 1
      }
      { print }
      END { if (!added) print repo_include }
    ' /etc/pacman.conf > "$temporary"
    if ! cmp -s "$temporary" /etc/pacman.conf; then
      # Whole or not at all: a new file beside it, preserving ownership and
      # permissions, renamed over it. A symlink (a managed dotfile) or a
      # bind-mounted pacman.conf is written in place instead.
      if [[ ! -L /etc/pacman.conf ]] && new="$($run_sudo mktemp /etc/pacman.conf.XXXXXX 2>/dev/null)"; then
        if $run_sudo tee "$new" < "$temporary" >/dev/null 2>&1 \
          && $run_sudo chown --reference=/etc/pacman.conf "$new" 2>/dev/null \
          && $run_sudo chmod --reference=/etc/pacman.conf "$new" 2>/dev/null \
          && $run_sudo mv -f "$new" /etc/pacman.conf 2>/dev/null; then
          exit 0
        fi
        $run_sudo rm -f "$new" 2>/dev/null || true
      fi
      $run_sudo tee /etc/pacman.conf < "$temporary" >/dev/null
    fi
  )
  restore_repo_include "$include"
  user="${SUDO_USER:-${USER:-$(id -un)}}"
  home="$(getent passwd -- "$user" | cut -d: -f6)" || home=''   # no such account: no hook
  if [[ -n $home && -d $home/.config/omarchy ]]; then
    # The home is the user's: write there as them, so a symlink in it cannot
    # turn root's write onto a system file.
    if (( EUID == 0 )); then
      uid="$(id -u -- "$user" 2>/dev/null)" || uid=''
      [[ -z $uid || $uid == 0 ]] || as_user=(runuser -u "$user" --)
    fi
    if (( EUID != 0 )) || [[ -n $uid ]]; then
      hook_dir="$home/.config/omarchy/hooks/pre-refresh-pacman.d"
      "${as_user[@]}" mkdir -p "$hook_dir"
      # The user's shell reads the pipe it inherits (root's pipe cannot be
      # reopened by path once runuser drops privileges), and mv replaces the
      # hook file, never writing through a link there.
      {
        printf '%s\n' '#!/bin/bash' 'set -euo pipefail' \
          "# Restore the [$name] repository before Omarchy's ARM source rewrite."
        declare -f restore_repo_include
        printf 'restore_repo_include %q\n' "$include"
      } | "${as_user[@]}" bash -c 'set -euo pipefail; umask 022; t=$(mktemp "$1.XXXXXX"); trap '\''rm -f "$t"'\'' EXIT; cat >"$t" && chmod 755 "$t" && mv -fT "$t" "$1"' _ "$hook_dir/$name"
    fi
  fi
  $sudo pacman -Sy
}
# --- end add_signed_repo ---

# The signed package. What an earlier installer built in the home folder would hide it, so that goes.
install_package() {
  local repo=for-you install=(-Syu)
  [[ $(uname -m) == x86_64 ]] || repo=for-you-aarch64
  # stdin may be this script, piped into bash: nothing here may read it.
  add_signed_repo "$repo" "$RELEASES" "$SIGNING_KEY_FINGERPRINT" </dev/null >&2
  # Omarchy keeps full upgrades to `omarchy update`; elsewhere a partial one is unsafe.
  ! command -v omarchy-pkg-add >/dev/null || install=(-S)
  sudo pacman "${install[@]}" --needed --noconfirm "$repo/for-you" </dev/null >&2
  if [[ -f $CONFIG_HOME/systemd/user/for-youd.service ]]; then
    systemctl --user disable --now for-youd.service >&2 || true
    rm -f "$CONFIG_HOME/systemd/user/for-youd.service" "$CONFIG_HOME/systemd/user/graphical-session.target.wants/for-youd.service"
  fi
  rm -f "$BIN_DIR/for-you" "$BIN_DIR/for-youd"
  hash -r
  BIN_DIR=/usr/bin
  PLUGIN_SRC=/usr/share/for-you/omarchy-plugin
}

if (( ! FROM_SOURCE )) && [[ $OS == Linux && ! -f ${SCRIPT_DIR:-/nonexistent}/Cargo.toml ]] && command -v pacman >/dev/null; then
  (( EUID != 0 )) || { echo "install.sh: run as your own user, without sudo" >&2; exit 1; }
  PACKAGED=1
  install_package
else
  PACKAGED=0
  install_from_source
fi

if (( ! SKIP_SERVICE )); then
  if (( PACKAGED )); then
    log "Enabling and starting for-youd.service..."
    systemctl --user daemon-reload >&2 || true
    systemctl --user enable for-youd.service >&2
    systemctl --user restart for-youd.service >&2 || log "Start it from your desktop session: systemctl --user start for-youd"
  elif [[ "$OS" == "Darwin" ]] && [[ -f "$BUILD_DIR/contrib/launchd/com.ferdousbhai.for-youd.plist" ]]; then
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

if (( ! SKIP_PLUGIN )) && [[ "$OS" != "Darwin" ]] && [[ -d "$CONFIG_HOME/omarchy" || -n "$(command -v omarchy 2>/dev/null || true)" ]]; then
  PLUGIN_DST="$CONFIG_HOME/omarchy/plugins/ferdousbhai.for-you"
  mkdir -p "$(dirname -- "$PLUGIN_DST")"
  rm -rf -- "$PLUGIN_DST"
  if (( PACKAGED )); then
    ln -s "$PLUGIN_SRC" "$PLUGIN_DST"
  else
    cp -R "$PLUGIN_SRC" "$PLUGIN_DST"
  fi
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
