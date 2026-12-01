#!/bin/bash
# install-cef-mac.sh: Install the CEF renderer for Wick on macOS.
#
# Wick is fully open source; this installer fetches the CEF (Chromium Embedded
# Framework) runtime and builds the wick-renderer/wick-helper helpers from
# source. Required once per machine to enable JavaScript rendering.
#
# Usage (from a wick checkout):
#   bash scripts/install-cef-mac.sh
#
# Usage via `wick install cef`:
#   wick install cef   # runs this script for you
#
# Installs to ~/.wick/cef/ with the full CEF renderer bundle.

set -euo pipefail

WICK_DIR="$HOME/.wick/cef"
CEF_VERSION="158.0.6+g23f1736+chromium-158.0.8127.89"
CEF_PLATFORM="macosarm64"

red()   { echo -e "\033[0;31m$*\033[0m"; }
green() { echo -e "\033[0;32m$*\033[0m"; }
bold()  { echo -e "\033[1m$*\033[0m"; }

if [[ "$(uname)" != "Darwin" ]]; then
    red "This installer is for macOS. For Linux, use install-cef-linux.sh"
    exit 1
fi

ARCH=$(uname -m)
if [[ "$ARCH" != "arm64" ]]; then
    red "Only Apple Silicon (arm64) is currently supported."
    exit 1
fi

# CEF 158 needs macOS 13 or later. Checked before anything is replaced, so
# an older Mac keeps the renderer it has.
MACOS_MAJOR=$(sw_vers -productVersion | cut -d. -f1)
if [[ "$MACOS_MAJOR" -lt 13 ]]; then
    red "The CEF renderer needs macOS 13 or later (this Mac runs $(sw_vers -productVersion))."
    exit 1
fi

# ── Create install directory ──────────────────────────────────

mkdir -p "$WICK_DIR"
cd "$WICK_DIR"

bold "Installing Wick Pro to $WICK_DIR..."
echo ""

# ── Step 0: Ensure yt-dlp for media downloads ────────────────

if ! command -v yt-dlp &>/dev/null; then
    echo "Installing yt-dlp for media downloads..."
    brew install yt-dlp 2>/dev/null || pip3 install yt-dlp 2>/dev/null || true
fi

# ── Step 1: Install wick binary (free tier via Homebrew) ──────
# Skipped in CI / release-build contexts where the wick binary is
# being produced by the same job and isn't on PATH yet.

if [[ -z "${WICK_SKIP_BIN_INSTALL:-}" ]]; then
    if ! command -v wick &>/dev/null; then
        echo "Installing wick via Homebrew..."
        brew tap wickproject/wick 2>/dev/null && brew trust --formula wickproject/wick/wick 2>/dev/null; brew install wick 2>/dev/null || {
            red "Homebrew install failed. Install manually: brew tap wickproject/wick && brew trust --formula wickproject/wick/wick && brew install wick"
            exit 1
        }
    fi
    echo "wick binary: $(which wick)"
fi

CEF_DIR="cef_binary_${CEF_VERSION}_${CEF_PLATFORM}_minimal"
APP_DIR="$WICK_DIR/wick-renderer.app"

# WICK_VERSION pins which ref to fetch source files / prebuilt artifacts
# from. Defaults to "main" for dev use. `wick install cef` passes the
# wick binary's own version.
WICK_VERSION="${WICK_VERSION:-main}"
if [[ "$WICK_VERSION" != "main" && "$WICK_VERSION" != v* ]]; then
    WICK_VERSION="v$WICK_VERSION"
fi
RAW_BASE="https://raw.githubusercontent.com/wickproject/wick/${WICK_VERSION}/rust/cef"

# Force-rebuild when the installed renderer is from a version before the
# current stdin protocol. Each protocol-changing release bumps the marker
# below; install-cef-mac.sh greps the installed binary for it and treats
# a missing marker as "stale, must rebuild" — keeps wick + renderer in
# sync without forcing all users to manually `rm -rf ~/.wick/cef`.
RENDERER_PROTOCOL="v7-chrome-hints"
RENDERER_BIN="$APP_DIR/Contents/MacOS/wick-renderer"
NEEDS_BUILD=0
if [[ ! -f "$RENDERER_BIN" ]]; then
    NEEDS_BUILD=1
elif ! grep -q "WICK_RENDERER_PROTOCOL=${RENDERER_PROTOCOL}" "$RENDERER_BIN" 2>/dev/null; then
    echo "Installed wick-renderer is from a pre-${RENDERER_PROTOCOL} build. Rebuilding..."
    rm -rf "$APP_DIR"
    NEEDS_BUILD=1
fi

# ── Prebuilt fast path ────────────────────────────────────────
# Before falling back to "download CEF SDK + clang-build the renderer",
# try fetching a release-built wick-renderer.app bundle that already
# contains everything (renderer binary + CEF framework + helpers).
# Eliminates the SDK download (~120MB) and the clang build step for
# typical users. Only attempts this for tagged releases; main/dev
# users go straight to source build.
PREBUILT_INSTALLED=0
if [[ "$NEEDS_BUILD" -eq 1 && "$WICK_VERSION" != "main" ]]; then
    PREBUILT_URL="https://github.com/wickproject/wick/releases/download/${WICK_VERSION}/wick-renderer-darwin-arm64.tar.gz"
    echo "Looking for prebuilt wick-renderer for ${WICK_VERSION}..."
    TMP_TAR="/tmp/wick-renderer-$$-${WICK_VERSION}.tar.gz"
    if curl -fL --progress-bar -o "$TMP_TAR" "$PREBUILT_URL" 2>/dev/null && [[ -s "$TMP_TAR" ]]; then
        # Tarball contains wick-renderer.app/ at the top level. Extract
        # into WICK_DIR, which becomes ~/.wick/cef/wick-renderer.app.
        rm -rf "$APP_DIR"
        if tar xzf "$TMP_TAR" -C "$WICK_DIR" && [[ -f "$RENDERER_BIN" ]] && \
           grep -q "WICK_RENDERER_PROTOCOL=${RENDERER_PROTOCOL}" "$RENDERER_BIN" 2>/dev/null; then
            # Strip macOS quarantine attribute so Gatekeeper doesn't
            # block the unsigned bundle on first run.
            xattr -dr com.apple.quarantine "$APP_DIR" 2>/dev/null || true
            echo "Installed prebuilt wick-renderer for ${WICK_VERSION}."
            PREBUILT_INSTALLED=1
            NEEDS_BUILD=0
        else
            echo "  Prebuilt tarball was incomplete; falling back to source build."
            rm -rf "$APP_DIR"
        fi
    else
        echo "  No prebuilt found for ${WICK_VERSION}; building from source."
    fi
    rm -f "$TMP_TAR"
fi

# ── Step 2: Download CEF SDK ──────────────────────────────────
# Only when we're going to source-build. The prebuilt bundles CEF
# inside the .app already.

if [[ "$NEEDS_BUILD" -eq 1 && ! -d "$WICK_DIR/$CEF_DIR" ]]; then
    WICK_KEY="${WICK_KEY:-}"
    # Try pre-stripped CEF from R2 first
    if [[ -n "$WICK_KEY" ]] && curl -fL -o cef-runtime.tar.bz2 \
        "https://releases.getwick.dev/releases/${WICK_KEY}/cef-runtime-macos-arm64.tar.bz2" < /dev/null 2>/dev/null \
        && tar tjf cef-runtime.tar.bz2 &>/dev/null; then
        echo "Downloading CEF runtime (pre-stripped)..."
        tar xjf cef-runtime.tar.bz2
        rm -f cef-runtime.tar.bz2
    fi
    # The runtime's URL names no CEF version: use it only if it is this one.
    if [[ ! -d "$WICK_DIR/$CEF_DIR" ]]; then
        rm -f cef-runtime.tar.bz2 2>/dev/null
        echo "Downloading CEF from upstream (~120MB)..."
        curl -fL --progress-bar -o cef.tar.bz2 \
            "https://cef-builds.spotifycdn.com/cef_binary_${CEF_VERSION}_${CEF_PLATFORM}_minimal.tar.bz2" < /dev/null
        tar xjf cef.tar.bz2
        rm -f cef.tar.bz2
    fi
elif [[ "$NEEDS_BUILD" -eq 1 ]]; then
    echo "CEF already downloaded."
fi

# ── Step 3: Build renderer + helpers ──────────────────────────

if [[ "$NEEDS_BUILD" -eq 1 ]]; then
    echo "Building wick-renderer from source..."

    # Check for source files — prefer a local checkout, fall back to
    # fetching from the wick repo at WICK_VERSION.
    RENDERER_SRC=""
    # A cached source from an older install (without the current protocol
    # marker) would rebuild the old renderer; fetch instead.
    for src_dir in "$WICK_DIR/src" "${BASH_SOURCE[0]:+$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../rust/cef}"; do
        if [[ -f "$src_dir/renderer.m" ]] && \
           grep -q "WICK_RENDERER_PROTOCOL=${RENDERER_PROTOCOL}" "$src_dir/renderer.m"; then
            RENDERER_SRC="$src_dir"
            break
        fi
    done

    if [[ -z "$RENDERER_SRC" ]]; then
        echo "  No local source found. Fetching from ${RAW_BASE}..."
        RENDERER_SRC="$WICK_DIR/src"
        mkdir -p "$RENDERER_SRC"
        for f in renderer.m helper.m stealth.h setup-helpers.sh; do
            curl -fsSL -o "$RENDERER_SRC/$f" "$RAW_BASE/$f" || {
                red "Failed to fetch $f from $RAW_BASE"
                echo "  If you're offline or behind a proxy, clone the repo and run:"
                echo "    git clone https://github.com/wickproject/wick.git && cd wick && bash scripts/install-cef-mac.sh"
                exit 1
            }
        done
        chmod +x "$RENDERER_SRC/setup-helpers.sh"
    fi

    # Build renderer
    clang -o /tmp/wick-renderer-build "$RENDERER_SRC/renderer.m" \
        -DCEF_API_VERSION=15800 \
        -I"$WICK_DIR/$CEF_DIR" \
        -F"$WICK_DIR/$CEF_DIR/Release" \
        -framework "Chromium Embedded Framework" \
        -framework Cocoa \
        -rpath "@executable_path/../Frameworks" \
        -fobjc-arc

    # Create .app bundle
    mkdir -p "$APP_DIR/Contents/MacOS"

    # Info.plist for renderer
    cat > "$APP_DIR/Contents/Info.plist" << 'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>wick-renderer</string>
    <key>CFBundleIdentifier</key>
    <string>dev.getwick.renderer</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>LSUIElement</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>LSEnvironment</key>
    <dict>
        <key>MallocNanoZone</key>
        <string>0</string>
    </dict>
</dict>
</plist>
PLIST
    echo -n "APPL????" > "$APP_DIR/Contents/PkgInfo"
    mv /tmp/wick-renderer-build "$APP_DIR/Contents/MacOS/wick-renderer"

    # Build and set up helpers (pass CEF dir via symlink in source dir)
    echo "Building helper bundles..."
    ln -sf "$WICK_DIR/$CEF_DIR" "$RENDERER_SRC/$CEF_DIR" 2>/dev/null || true
    WICK_CEF_DIR="$WICK_DIR/$CEF_DIR" bash "$RENDERER_SRC/setup-helpers.sh" "$APP_DIR/Contents/Frameworks"
    rm -f "$RENDERER_SRC/$CEF_DIR" 2>/dev/null || true

    # Copy CEF framework into bundle (required for code signing)
    if [[ -L "$APP_DIR/Contents/Frameworks/Chromium Embedded Framework.framework" || \
          ! -e "$APP_DIR/Contents/Frameworks/Chromium Embedded Framework.framework/Chromium Embedded Framework" ]]; then
        rm -rf "$APP_DIR/Contents/Frameworks/Chromium Embedded Framework.framework"
        cp -R "$WICK_DIR/$CEF_DIR/Release/Chromium Embedded Framework.framework" "$APP_DIR/Contents/Frameworks/"
    fi

    echo "  Built wick-renderer.app"
    # SDKs of earlier CEF versions are no longer needed.
    for old_sdk in "$WICK_DIR"/cef_binary_*_minimal; do
        if [[ -d "$old_sdk" && "$old_sdk" != "$WICK_DIR/$CEF_DIR" ]]; then
            rm -rf "$old_sdk"
        fi
    done
elif [[ "$PREBUILT_INSTALLED" -ne 1 ]]; then
    echo "wick-renderer.app already installed."
fi

# Each helper .app needs a relative link to the bundled CEF framework.
# Also repair absolute links in existing installs and older prebuilt archives.
for helper in "$APP_DIR/Contents/Frameworks"/wick\ Helper*.app; do
    [[ -d "$helper" ]] || continue
    mkdir -p "$helper/Contents/Frameworks"
    ln -sfn "../../../Chromium Embedded Framework.framework" \
        "$helper/Contents/Frameworks/Chromium Embedded Framework.framework"
done

# ── Step 4: Save API key ──────────────────────────────────────

WICK_KEY="${WICK_KEY:-}"
if [[ -n "$WICK_KEY" ]]; then
    echo "$WICK_KEY" > "$WICK_DIR/.wick-key"
    chmod 600 "$WICK_DIR/.wick-key"
fi

# ── Step 5: Configure wick to find the renderer ───────────────
# The wick binary's cef.rs checks these paths for wick-renderer:
#   1. Next to the wick binary
#   2. ~/.wick/cef/wick-renderer.app/Contents/MacOS/wick-renderer
# Create symlink at path 2

mkdir -p "$HOME/.wick/cef"
ln -sf "$APP_DIR" "$HOME/.wick/cef/wick-renderer.app"

# ── Done ──────────────────────────────────────────────────────

echo ""
green "=== Wick Pro Installed (macOS) ==="
echo ""
echo "  Renderer:  $APP_DIR"
echo "  API key:   ~/.wick/pro/.wick-key"
echo "  Symlink:   ~/.wick/cef/wick-renderer.app"
echo ""
bold "Test it:"
echo ""
echo "  wick fetch https://www.reddit.com/r/Epstein/ --no-robots"
echo ""
echo "For residential IP routing from a cloud server:"
echo "  sudo curl -fsSL https://releases.getwick.dev/wick-tunnel -o /usr/local/bin/wick-tunnel"
echo "  sudo chmod +x /usr/local/bin/wick-tunnel"
echo "  sudo wick-tunnel join <token-from-server>"
echo ""
