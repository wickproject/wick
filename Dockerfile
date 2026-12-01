# Wick MCP server (stdio). Installs the prebuilt Linux release (amd64 or
# arm64, glibc 2.31+), so the image needs no Rust toolchain. arm64 builds
# need WICK_VERSION 0.13.6 or later (the first release with that binary).
#   docker build -t wick .
#   docker run -i --rm wick            # MCP over stdin/stdout
#
# WICK_VERSION is pinned to this commit's release, so an image built from
# a given commit (as Docker's MCP catalog does) always has the same binary.
# The release workflow fails if it doesn't match the tag. Pass
# --build-arg WICK_VERSION=latest for the newest release.
FROM debian:bookworm-slim

ARG WICK_VERSION=0.13.16
# Set by BuildKit to the platform being built (amd64 or arm64).
ARG TARGETARCH
RUN apt-get update \
 && apt-get install -y --no-install-recommends curl ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && mkdir -p /opt/wick \
 && if [ "$WICK_VERSION" = latest ]; then \
      url=https://github.com/wickproject/wick/releases/latest/download/wick-linux-${TARGETARCH:-$(dpkg --print-architecture)}.tar.gz; \
    else \
      url=https://github.com/wickproject/wick/releases/download/v${WICK_VERSION}/wick-linux-${TARGETARCH:-$(dpkg --print-architecture)}.tar.gz; \
    fi \
 && curl -fsSL "$url" | tar xz -C /opt/wick \
 && ln -s /opt/wick/wick /usr/local/bin/wick \
 && useradd --create-home wick

USER wick
# No update checks inside a container; telemetry stays on unless WICK_TELEMETRY=0.
# A container is thrown away after use, so wick_fetch_to_file (its file
# stays in the container) and wick_download (which also needs yt-dlp, not
# in this image) are left out of the MCP server and the HTTP API. With a
# volume mounted, WICK_DISABLE_TOOLS=wick_download keeps wick_fetch_to_file.
ENV WICK_NO_UPDATE_CHECK=1 \
    WICK_DISABLE_TOOLS=wick_fetch_to_file,wick_download
ENTRYPOINT ["wick"]
CMD ["serve", "--mcp"]
