#!/usr/bin/env bash
# GQ-Proxy Docker installer — pull the published image and start everything.
#
#   ./install.sh
#   GQPROXY_IMAGE=ghcr.io/xdfkenny/gq-proxy:1.0.0 ./install.sh
#   GQPROXY_DIR=/opt/gqproxy GQPROXY_HTTP_PORT=8720 ./install.sh
set -euo pipefail

IMAGE="${GQPROXY_IMAGE:-ghcr.io/xdfkenny/vrem-proxy:latest}"
PORT="${GQPROXY_HTTP_PORT:-8720}"
DIR="${GQPROXY_DIR:-gqproxy}"

command -v docker >/dev/null 2>&1 || { echo "docker is required: https://docs.docker.com/get-docker/" >&2; exit 1; }

mkdir -p "$DIR/data" "$DIR/stations" "$DIR/tools"
cd "$DIR"

if [ ! -f docker-compose.yml ]; then
  echo "docker-compose.yml is missing — extract the release bundle first" >&2
  exit 1
fi
if [ ! -f config.docker.json ]; then
  echo "config.docker.json is missing — extract the release bundle first" >&2
  exit 1
fi
if [ ! -f tools/discord_alerts.py ]; then
  echo "tools/discord_alerts.py is missing — extract the release bundle first" >&2
  exit 1
fi

if [ ! -f .env ]; then
  cp .env.example .env 2>/dev/null || true
  cat >> .env <<EOF
GQPROXY_IMAGE=$IMAGE
GQPROXY_HTTP_PORT=$PORT
EOF
fi

echo "→ pulling $IMAGE"
docker pull "$IMAGE"

echo "→ starting GQ-Proxy on http://localhost:$PORT"
if docker compose version >/dev/null 2>&1; then
  docker compose up -d
else
  docker-compose up -d
fi

echo "→ waiting for dashboard/API health (up to 90 s)"
for _ in $(seq 1 45); do
  if curl -fsS -m 2 "http://127.0.0.1:$PORT/api/status" >/dev/null 2>&1; then
    echo "GQ-Proxy is up:"
    echo "  Dashboard/API   http://localhost:$PORT/"
    echo "  Native protocol localhost:${GQPROXY_NATIVE_PORT:-38000}"
    echo "  Phone ingest    ws://localhost:${GQPROXY_PHONE_PORT:-8721}"
    exit 0
  fi
  sleep 2
done
echo "containers started; health not ready yet — run: docker compose logs -f gqproxy" >&2
exit 1
