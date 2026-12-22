#!/usr/bin/env bash
# Build the GQ-Proxy Docker installer bundle attached to releases.
#   tools/make_release_bundle.sh <tag> [outdir]
# Produces <outdir>/gq-proxy-docker-<tag>.tar.gz and its .sha256.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1

TAG="${1:?usage: make_release_bundle.sh <tag> [outdir]}"
OUT="${2:-dist}"
SAFE_TAG="$(printf '%s' "$TAG" | tr '/' '-')"
VERSION="${TAG#v}"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
PKG="$STAGE/vrem-proxy-$SAFE_TAG"
mkdir -p "$PKG/tools" "$OUT"

cat > "$PKG/docker-compose.yml" <<'YAML'
x-logging: &default-logging
  driver: json-file
  options:
    max-size: "20m"
    max-file: "3"

services:
  gqproxy:
    image: ${GQPROXY_IMAGE:-ghcr.io/xdfkenny/vrem-proxy:latest}
    container_name: gqproxy
    restart: unless-stopped
    working_dir: /app
    user: "1000:1000"
    mem_limit: 6g
    memswap_limit: 6g
    ports:
      - "${GQPROXY_HTTP_PORT:-8720}:8720"
      - "${GQPROXY_PHONE_PORT:-8721}:8721"
      - "${GQPROXY_NATIVE_PORT:-38000}:38000"
      - "${GQPROXY_DISCOVERY_PORT:-8730}:8730/udp"
    volumes:
      - ./data:/app/data
      - ./stations:/app/stations
      - ./config.docker.json:/app/config.json:ro
    environment:
      - PYTHONUNBUFFERED=1
      - PYTHONDONTWRITEBYTECODE=1
      - HOME=/tmp
    depends_on:
      eew:
        condition: service_healthy
    healthcheck:
      test: ["CMD", "python", "-c", "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8720/api/status', timeout=5).read()"]
      interval: 30s
      timeout: 10s
      retries: 3
      start_period: 90s
    logging: *default-logging

  eew:
    image: ${GQPROXY_IMAGE:-ghcr.io/xdfkenny/vrem-proxy:latest}
    container_name: vrem-eew
    restart: unless-stopped
    command: ["vrem-eew", "--host", "0.0.0.0", "--port", "8799"]
    user: "1000:1000"
    mem_limit: 512m
    environment:
      - RUST_BACKTRACE=1
    healthcheck:
      test: ["CMD", "python", "-c", "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8799/health', timeout=5).read()"]
      interval: 30s
      timeout: 5s
      retries: 3
      start_period: 5s
    logging: *default-logging

  alerts:
    image: ${GQPROXY_IMAGE:-ghcr.io/xdfkenny/vrem-proxy:latest}
    container_name: gqproxy-alerts
    restart: unless-stopped
    working_dir: /app
    user: "1000:1000"
    command: ["python", "-u", "tools/discord_alerts.py"]
    depends_on:
      - gqproxy
    volumes:
      - ./tools:/app/tools:ro
      - ./data:/app/data
    environment:
      - PYTHONUNBUFFERED=1
      - PYTHONDONTWRITEBYTECODE=1
      - HOME=/tmp
      - GQPROXY_GQ_HOST=gqproxy
    logging: *default-logging
YAML

cat > "$PKG/.env.example" <<EOF
# Copy to .env and edit if needed.
GQPROXY_IMAGE=ghcr.io/xdfkenny/vrem-proxy:$VERSION
GQPROXY_HTTP_PORT=8720
GQPROXY_PHONE_PORT=8721
GQPROXY_NATIVE_PORT=38000
GQPROXY_DISCOVERY_PORT=8730
EOF

cp docker/install.sh "$PKG/install.sh"
chmod +x "$PKG/install.sh"
cp config.docker.json "$PKG/config.docker.json"
cp tools/discord_alerts.py "$PKG/tools/discord_alerts.py"
cp README.md "$PKG/README.md"
cp OPERATIONS.md "$PKG/OPERATIONS.md"

cat > "$PKG/README.txt" <<EOF
VREM-Proxy (GQ-Proxy) $TAG — Docker bundle
=============================

Requirements: Docker Engine / Docker Desktop with the compose plugin.

Quick start:
  ./install.sh

Or manually:
  cp .env.example .env
  docker compose pull
  docker compose up -d

Then:
  Dashboard/API   http://localhost:8720/
  Native protocol localhost:38000  (point GlobalQuake / VREM EEW clients here)
  Phone ingest    ws://localhost:8721
  Discovery UDP   localhost:8730/udp

Image: ghcr.io/xdfkenny/vrem-proxy:$VERSION (linux/amd64 + linux/arm64)
Data and stations are stored in ./data and ./stations.
Config: ./config.docker.json (bind-mounted at /app/config.json).
The optional Discord alert bridge is the 'alerts' service; configure the
webhook through the GQPROXY_DISCORD_WEBHOOK environment variable or
./data/discord_webhook.txt.
EOF

tar -czf "$OUT/vrem-proxy-docker-$SAFE_TAG.tar.gz" -C "$STAGE" "vrem-proxy-$SAFE_TAG"
( cd "$OUT" && (shasum -a 256 "vrem-proxy-docker-$SAFE_TAG.tar.gz" 2>/dev/null || sha256sum "vrem-proxy-docker-$SAFE_TAG.tar.gz") ) \
  > "$OUT/vrem-proxy-docker-$SAFE_TAG.tar.gz.sha256"
echo "$OUT/vrem-proxy-docker-$SAFE_TAG.tar.gz"
