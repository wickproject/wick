#!/bin/bash
# Download prebuilt libcronet.so for Linux from the SagerNet/cronet-go 'go'
# branch, built from Chromium 154 (naiveproxy 154.0.8037.49). Pinned to a
# commit and verified by SHA-256, like the macOS library.
set -euo pipefail

COMMIT="2767273ce7ab"

ARCH=$(uname -m)
case "$ARCH" in
    x86_64)  DIR="linux_amd64"; SHA256="fcc7c263c15e4276a315dc094f584f8737874387d06830fd9c29e3acf7a44aa9" ;;
    aarch64) DIR="linux_arm64"; SHA256="9633c2d0e1e4a41d9ba5da72810d87d6211e12cb6ce126ed5043f288023196b9" ;;
    *)       echo "Error: unsupported architecture: $ARCH"; exit 1 ;;
esac

DEST="lib/${DIR}"
mkdir -p "$DEST"

verify() { echo "$SHA256  $DEST/libcronet.so" | sha256sum -c --status 2>/dev/null; }

if [ -f "$DEST/libcronet.so" ]; then
    if verify; then
        echo "libcronet.so already exists at $DEST/ (checksum OK)"
        exit 0
    fi
    echo "Checksum mismatch on the existing libcronet.so; re-downloading."
    rm -f "$DEST/libcronet.so"
fi

echo "Downloading libcronet.so for Linux ${ARCH}..."
curl -fL --progress-bar -o "$DEST/libcronet.so" \
    "https://raw.githubusercontent.com/SagerNet/cronet-go/${COMMIT}/lib/${DIR}/libcronet.so"
if ! verify; then
    echo "Error: SHA256 checksum verification failed!"
    echo "Expected: $SHA256"
    echo "Got:      $(sha256sum "$DEST/libcronet.so" | cut -d' ' -f1)"
    rm -f "$DEST/libcronet.so"
    exit 1
fi
echo "Saved to $DEST/libcronet.so (checksum OK)"
