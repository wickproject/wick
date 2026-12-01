#!/bin/bash
# install-cef-linux.sh: Install the CEF renderer for Wick on Linux.
#
# Wick is fully open source; this installer fetches the CEF (Chromium Embedded
# Framework) runtime and builds the wick-renderer/wick-helper helpers from
# source. Required once per host to enable JavaScript rendering.
#
# For desktops and most servers, use `wick install cef` instead: it installs
# the prebuilt renderer from the release into ~/.wick/cef without root. This
# script is the system-wide /opt/wick setup for servers that also want
# Xvfb and the residential WireGuard tunnel.
#
# Usage (from a wick checkout):
#   sudo bash scripts/install-cef-linux.sh
#
# Installs to /opt/wick/ with everything CEF needs.
# For residential-IP tunnel setup, run: sudo wick-tunnel init
#   → gives you a token to join from your laptop.

set -euo pipefail

WICK_DIR="/opt/wick"
CEF_VERSION="158.0.6+g23f1736+chromium-158.0.8127.89"
# Optional (legacy Pro builds); set here so every step can test it under
# set -u, also when the wick binary is already installed.
WICK_KEY="${WICK_KEY:-}"
# CEF_PLATFORM (linux64 or linuxarm64) is set from the architecture below.
# Resolve script directory before any cd
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" 2>/dev/null && pwd)" || SCRIPT_DIR=""

red()   { echo -e "\033[0;31m$*\033[0m"; }
green() { echo -e "\033[0;32m$*\033[0m"; }
bold()  { echo -e "\033[1m$*\033[0m"; }

# ── Check prerequisites ───────────────────────────────────────

if [[ "$(uname)" != "Linux" ]]; then
    red "This installer is for Linux servers only."
    echo "For macOS, use: brew tap wickproject/wick && brew trust --formula wickproject/wick/wick && brew install wick"
    exit 1
fi

ARCH=$(uname -m)
case "$ARCH" in
    x86_64)  CRONET_ARCH="linux-amd64"; LIB_DIR="linux_amd64"; CEF_PLATFORM="linux64" ;;
    aarch64) CRONET_ARCH="linux-arm64"; LIB_DIR="linux_arm64"; CEF_PLATFORM="linuxarm64" ;;
    *) red "Unsupported architecture: $ARCH"; exit 1 ;;
esac

if [[ $EUID -ne 0 ]]; then
    red "Run with sudo: curl -fsSL https://releases.getwick.dev/install-pro.sh | sudo bash"
    exit 1
fi

# ── Create install directory ──────────────────────────────────

mkdir -p "$WICK_DIR"
cd "$WICK_DIR"

bold "Installing Wick Pro to $WICK_DIR..."
echo ""

# ── Step 1: Download wick binary ──────────────────────────────

if [[ ! -f "$WICK_DIR/wick" ]]; then
    echo "Downloading wick binary..."
    # Download from getwick.dev with API key (Pro customers)
    if [[ -n "$WICK_KEY" ]] && curl -fL -o wick-pro.tar.gz \
        "https://releases.getwick.dev/releases/${WICK_KEY}/wick-pro-linux-${ARCH}.tar.gz" < /dev/null 2>/dev/null \
        && tar tzf wick-pro.tar.gz &>/dev/null; then
        tar xzf wick-pro.tar.gz
        rm -f wick-pro.tar.gz
        chmod +x wick wick-renderer wick-helper 2>/dev/null || true
        echo "  Downloaded pre-built Wick Pro."
    else
        rm -f wick-pro.tar.gz 2>/dev/null
        # Fallback: build from source if repo checkout exists (developer use)
        if [[ -d /root/wick-pro/rust ]]; then
            echo "  Pre-built not available. Building from source..."
            source ~/.cargo/env 2>/dev/null || true
            if command -v cargo &>/dev/null; then
                cd /root/wick-pro/rust && cargo build --release --features cronet 2>&1 | tail -3
                cp target/release/wick "$WICK_DIR/wick"
                cp lib/${LIB_DIR}/libcronet.so "$WICK_DIR/" 2>/dev/null || true
                strip "$WICK_DIR/wick" "$WICK_DIR/libcronet.so" 2>/dev/null || true
                cd "$WICK_DIR"
            else
                red "cargo not found. Install Rust: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
                exit 1
            fi
        else
            if [[ -z "$WICK_KEY" ]]; then
                red "No API key provided and no local source checkout found."
                echo ""
                echo "  To install Wick Pro, set your API key:"
                echo "    WICK_KEY=wk_yourkey sudo bash install-pro.sh"
                echo ""
                echo "  Contact hello@getwick.dev for an API key."
            else
                red "Download failed. Your API key may be invalid or expired."
                echo "  Contact hello@getwick.dev for help."
            fi
            exit 1
        fi
    fi
else
    echo "wick binary already installed."
fi

# ── Step 2: Download libcronet ────────────────────────────────

if [[ ! -f "$WICK_DIR/libcronet.so" ]]; then
    # Copy from repo if building from source
    if [[ -f /root/wick-pro/rust/lib/${LIB_DIR}/libcronet.so ]]; then
        cp /root/wick-pro/rust/lib/${LIB_DIR}/libcronet.so "$WICK_DIR/"
        echo "Copied Cronet from repo."
    else
        echo "  Note: libcronet.so not found. Will use reqwest fallback (works but detectable TLS)."
    fi
else
    echo "libcronet.so already installed."
fi

# ── Step 3: Download CEF (Chromium Embedded Framework) ────────

CEF_DIR="cef_binary_${CEF_VERSION}_${CEF_PLATFORM}_minimal"

# The SDK for this CEF version: its headers build the renderer, and its
# Release/ and Resources/ files are the runtime. (Always from upstream: the
# keyed R2 runtime's URL names no CEF version, and it has no headers.)
if [[ ! -f "$CEF_DIR/Release/libcef.so" ]]; then
    echo "Downloading CEF ${CEF_VERSION%%+*} from upstream (~340MB)..."
    curl -fL --progress-bar -o cef.tar.bz2 \
        "https://cef-builds.spotifycdn.com/cef_binary_${CEF_VERSION}_${CEF_PLATFORM}_minimal.tar.bz2"
    tar xjf cef.tar.bz2
    rm -f cef.tar.bz2
fi

# The runtime beside the renderer, replaced when it is another CEF version
# (an older install). The stamp is written only once it's in place. The new
# runtime needs a renderer built against it, so without a compiler nothing
# is replaced and the installed renderer keeps working.
RUNTIME_STALE=0
if [[ ! -f "$WICK_DIR/libcef.so" || "$(cat "$WICK_DIR/.cef-version" 2>/dev/null)" != "$CEF_VERSION" ]]; then
    RUNTIME_STALE=1
fi
if [[ "$RUNTIME_STALE" -eq 1 && -f "$WICK_DIR/libcef.so" ]] && ! command -v gcc &>/dev/null; then
    red "Updating to CEF ${CEF_VERSION%%+*} needs gcc to rebuild the renderer: apt install build-essential. Nothing was changed."
    exit 1
fi
if [[ "$RUNTIME_STALE" -eq 1 ]]; then
    echo "Setting up CEF runtime files..."
    cp -f "$CEF_DIR/Release/libcef.so" .
    cp -f "$CEF_DIR/Release/libEGL.so" . 2>/dev/null || true
    cp -f "$CEF_DIR/Release/libGLESv2.so" . 2>/dev/null || true
    cp -f "$CEF_DIR/Release/libvk_swiftshader.so" . 2>/dev/null || true
    cp -f "$CEF_DIR/Release/libvulkan.so.1" . 2>/dev/null || true
    cp -f "$CEF_DIR/Release/v8_context_snapshot.bin" .
    cp -f "$CEF_DIR/Resources/icudtl.dat" .
    cp -f "$CEF_DIR/Resources/resources.pak" .
    cp -f "$CEF_DIR/Resources/chrome_100_percent.pak" .
    cp -f "$CEF_DIR/Resources/chrome_200_percent.pak" .
    cp -rf "$CEF_DIR/Resources/locales" .
    strip libcef.so libEGL.so libGLESv2.so libvk_swiftshader.so libvulkan.so.1 2>/dev/null || true
    echo "$CEF_VERSION" > "$WICK_DIR/.cef-version"
    echo "  CEF ${CEF_VERSION%%+*} runtime installed."
else
    echo "CEF already installed."
fi

# ── Step 4: Build CEF renderer ────────────────────────────────

# Force-rebuild when the installed renderer is from a version before the
# current stdin protocol. Mirror of the macOS installer logic — keeps
# wick + renderer in sync without manual cleanup.
RENDERER_PROTOCOL="v7-chrome-hints"
RENDERER_NEEDS_BUILD=0
if [[ ! -f "$WICK_DIR/wick-renderer" ]]; then
    RENDERER_NEEDS_BUILD=1
elif ! grep -q "WICK_RENDERER_PROTOCOL=${RENDERER_PROTOCOL}" "$WICK_DIR/wick-renderer" 2>/dev/null; then
    echo "Installed wick-renderer is from a pre-${RENDERER_PROTOCOL} build. Rebuilding..."
    rm -f "$WICK_DIR/wick-renderer"
    RENDERER_NEEDS_BUILD=1
fi

if [[ "$RENDERER_NEEDS_BUILD" -eq 1 ]]; then
    if command -v gcc &>/dev/null; then
        echo "Building CEF renderer..."

        # WICK_VERSION pins which ref to fetch source files from when
        # running via curl|bash (no local checkout). Defaults to "main".
        WICK_VERSION="${WICK_VERSION:-main}"
        if [[ "$WICK_VERSION" != "main" && "$WICK_VERSION" != v* ]]; then
            WICK_VERSION="v$WICK_VERSION"
        fi
        RAW_BASE="https://raw.githubusercontent.com/wickproject/wick/${WICK_VERSION}/rust/cef"

        # Check if source files exist (from git clone)
        RENDERER_SRC=""
        # A cached source from an older install (without the current
        # protocol marker) would rebuild the old renderer; fetch instead.
        for src_dir in "$WICK_DIR/src" "${SCRIPT_DIR:+$SCRIPT_DIR/../rust/cef}"; do
            if [[ -f "$src_dir/renderer_linux.c" ]] && \
               grep -q "WICK_RENDERER_PROTOCOL=${RENDERER_PROTOCOL}" "$src_dir/renderer_linux.c"; then
                RENDERER_SRC="$src_dir"
                break
            fi
        done

        # Fall back to fetching sources from the wick repo at WICK_VERSION.
        if [[ -z "$RENDERER_SRC" ]]; then
            echo "  No local source found. Fetching from ${RAW_BASE}..."
            RENDERER_SRC="$WICK_DIR/src"
            mkdir -p "$RENDERER_SRC"
            SRC_OK=1
            for f in renderer_linux.c helper_linux.c stealth.h; do
                curl -fsSL -o "$RENDERER_SRC/$f" "$RAW_BASE/$f" || {
                    echo "  Failed to fetch $f" >&2
                    SRC_OK=0
                    break
                }
            done
            if [[ "$SRC_OK" -ne 1 ]]; then
                RENDERER_SRC=""
                echo "  Fetch failed. Falling back to any prebuilt binary in GitHub releases..."
                curl -fL --progress-bar -o wick-renderer \
                    "https://github.com/wickproject/wick/releases/latest/download/wick-renderer-linux-$ARCH" \
                    2>/dev/null || echo "  Prebuilt renderer not available either. Clone the repo and rerun."
                curl -fL --progress-bar -o wick-helper \
                    "https://github.com/wickproject/wick/releases/latest/download/wick-helper-linux-$ARCH" \
                    2>/dev/null || true
            fi
        fi

        if [[ -n "$RENDERER_SRC" ]]; then
            gcc -o wick-renderer "$RENDERER_SRC/renderer_linux.c" \
                -DCEF_API_VERSION=15800 \
                -I"$CEF_DIR" \
                -I"$RENDERER_SRC" \
                -L. -lcef \
                -Wl,-rpath,'$ORIGIN' \
                -pthread

            gcc -o wick-helper "$RENDERER_SRC/helper_linux.c" \
                -DCEF_API_VERSION=15800 \
                -I"$CEF_DIR" \
                -I"$RENDERER_SRC" \
                -L. -lcef \
                -Wl,-rpath,'$ORIGIN' \
                -pthread 2>/dev/null || true

            strip wick-renderer wick-helper 2>/dev/null || true
            echo "  Built wick-renderer and wick-helper."
        fi
    else
        echo "  gcc not found. Install build-essential: apt install build-essential"
    fi
    chmod +x wick-renderer 2>/dev/null || true
    chmod +x wick-helper 2>/dev/null || true
fi

# ── Step 5: Build bindwg.so for WireGuard routing ─────────────

if [[ ! -f /usr/local/lib/bindwg.so ]] && command -v gcc &>/dev/null; then
    echo "Building WireGuard routing helper..."
    cat > /tmp/bindwg.c << 'CEOF'
#define _GNU_SOURCE
#include <dlfcn.h>
#include <sys/socket.h>
#include <netinet/in.h>
#include <arpa/inet.h>
int connect(int fd, const struct sockaddr *a, socklen_t l) {
    static int (*real)(int, const struct sockaddr *, socklen_t) = 0;
    if (!real) real = dlsym(RTLD_NEXT, "connect");
    if (a->sa_family == AF_INET) {
        struct sockaddr_in b = {.sin_family = AF_INET};
        inet_pton(AF_INET, "10.99.0.1", &b.sin_addr);
        bind(fd, (struct sockaddr *)&b, sizeof(b));
    }
    return real(fd, a, l);
}
CEOF
    gcc -shared -fPIC -o /usr/local/lib/bindwg.so /tmp/bindwg.c -ldl
    rm -f /tmp/bindwg.c
    echo "  Built /usr/local/lib/bindwg.so"
fi

# ── Step 6: Install wick-tunnel script ─────────────────────────

if [[ -n "$SCRIPT_DIR" ]] && [[ -f "$SCRIPT_DIR/wick-tunnel" ]]; then
    cp "$SCRIPT_DIR/wick-tunnel" /usr/local/bin/wick-tunnel
    chmod +x /usr/local/bin/wick-tunnel
    echo "  Installed wick-tunnel to /usr/local/bin/"
fi

# ── Step 7: Create wrapper script ─────────────────────────────
# This wrapper auto-sets LD_LIBRARY_PATH and LD_PRELOAD for
# WireGuard routing, so 'wick' just works.

WRAPPER_PATH="/usr/local/bin/wick"

# Only replace the file if it's a Wick-managed symlink or file.
# Refuse to delete an unrelated binary that happens to share the name.
if [[ -e "$WRAPPER_PATH" || -L "$WRAPPER_PATH" ]]; then
    if [[ -L "$WRAPPER_PATH" ]]; then
        EXISTING_TARGET="$(readlink "$WRAPPER_PATH" || true)"
        if [[ "$EXISTING_TARGET" == "/opt/wick/"* || "$EXISTING_TARGET" == "$WICK_DIR/"* ]]; then
            rm -f "$WRAPPER_PATH"
        else
            echo "Refusing to remove existing symlink at $WRAPPER_PATH (target: $EXISTING_TARGET)." >&2
            echo "Please move or remove it manually, then rerun the installer." >&2
            exit 1
        fi
    else
        # Regular file — only remove if it looks like our wrapper script.
        if head -5 "$WRAPPER_PATH" 2>/dev/null | grep -q "wick-managed"; then
            rm -f "$WRAPPER_PATH"
        else
            echo "Refusing to overwrite existing file at $WRAPPER_PATH." >&2
            echo "Please move or remove it manually, then rerun the installer." >&2
            exit 1
        fi
    fi
fi

# Save WICK_KEY for runtime use (CAPTCHA solving, updates)
if [[ -n "$WICK_KEY" ]]; then
    echo "$WICK_KEY" > /opt/wick/.wick-key
    chmod 600 /opt/wick/.wick-key
fi

# Ensure yt-dlp for media downloads
if ! command -v yt-dlp &>/dev/null; then
    echo "Installing yt-dlp for media downloads..."
    pip3 install yt-dlp 2>/dev/null || apt-get install -y yt-dlp 2>/dev/null || true
fi

# Ensure Xvfb is installed (needed for WebGL in headless CEF)
if ! command -v Xvfb &>/dev/null; then
    echo "Installing Xvfb for WebGL support..."
    apt-get install -y xvfb 2>/dev/null || yum install -y xorg-x11-server-Xvfb 2>/dev/null || true
fi

cat > "$WRAPPER_PATH" << 'WRAPPER'
#!/bin/bash
# wick-managed: generated by install-cef-linux.sh — do not edit.
export LD_LIBRARY_PATH="/opt/wick:${LD_LIBRARY_PATH:-}"

# Load API key for CAPTCHA solving proxy
if [[ -f /opt/wick/.wick-key ]]; then
    export WICK_KEY="$(cat /opt/wick/.wick-key)"
fi

# Timezone must match residential IP geolocation.
# Cache the timezone lookup (refreshed on tunnel reconnect).
if [[ -f /opt/wick/.wick-tz ]]; then
    export TZ="$(cat /opt/wick/.wick-tz)"
elif [[ -d /sys/class/net/wg-wick ]]; then
    # Look up timezone from residential IP via free geo API
    _TZ=$(curl -fsS --interface 10.99.0.1 --connect-timeout 3 --retry 1 https://worldtimeapi.org/api/ip 2>/dev/null | grep -oE '"timezone":"[^"]*"' | cut -d'"' -f4)
    if [[ -n "$_TZ" ]]; then
        echo "$_TZ" > /opt/wick/.wick-tz
        export TZ="$_TZ"
    fi
fi
export TZ="${TZ:-America/Denver}"

# Auto-route through WireGuard if tunnel is active
if [[ -d /sys/class/net/wg-wick ]] && [[ -f /usr/local/lib/bindwg.so ]]; then
    export LD_PRELOAD="/usr/local/lib/bindwg.so${LD_PRELOAD:+:$LD_PRELOAD}"
fi

exec /opt/wick/wick "$@"
WRAPPER
chmod +x /usr/local/bin/wick

# ── Step 9: Create systemd service ────────────────────────────

cat > /etc/systemd/system/wick.service << 'SERVICE'
[Unit]
Description=Wick Pro - Browser-grade web access for AI agents
After=network-online.target wg-quick@wg-wick.service
Wants=network-online.target

[Service]
Type=simple
ExecStart=/usr/local/bin/wick serve --mcp
Environment=HOME=/root
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
SERVICE

systemctl daemon-reload

# ── Done ──────────────────────────────────────────────────────

echo ""
green "=== Wick Pro Installed ==="
echo ""
echo "  Binary:    $WICK_DIR/wick"
echo "  Renderer:  $WICK_DIR/wick-renderer"
echo "  Wrapper:   /usr/local/bin/wick (auto-configures library paths)"
echo ""
bold "Next step: Set up residential IP routing"
echo ""
echo "  On this server:    sudo wick-tunnel init"
echo "                     → copy the token it prints"
echo ""
echo "  On your laptop:    sudo wick-tunnel join <token>"
echo "                     → your residential IP is now available"
echo ""
echo "  Then test:         wick fetch https://www.reddit.com/r/technology/ --no-robots"
echo ""
