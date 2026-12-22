# GQ-Proxy

A local replacement for the GlobalQuake public server, with its own ingestion,
detection engine, native protocol server and dashboard. It ingests public
seismic sources, runs a Python/C port of GlobalQuake's detection stack, and
serves standard GlobalQuake clients on the same wire protocol as
`server.globalquake.net:38000`.

```
SeedLink servers (48) ───┐
Raspberry Shake CAPS ────┤ ingest ─→ engine ─→ native server :38000 ─→ GlobalQuake client
public GlobalQuake link ─┘             │
                                       └→ archive + dashboard/status :8720
```

## Features

- **Ingest** — public SeedLink servers, Raspberry Shake CAPS over WebSocket,
  FDSN station metadata, USGS and StationView catalogue feeds, an upstream
  GlobalQuake server link, optional phone-node ingest and a native Rust
  single-station EEW sidecar (E3WS-inspired math, included in the Docker image).
- **Detection engine** — a port of GlobalQuake 0.11's detection stack with
  numpy reference implementations and optional C accelerators. The test suite
  checks the detector sample-by-sample against reference traces and verifies
  full synthetic event location, magnitude and archive behaviour.
- **Native protocol server** — Java-serialisation compatible with GlobalQuake
  clients (compat 15): handshake, station list, intensity packets, hypocentres,
  clusters, archive and station monitor streams.
- **Dashboard and JSON API** — `http://127.0.0.1:8720/` and `/api/status` show
  sources, stations, live earthquakes, archive and memory.
- **Discord alert bridge** — optional service in `tools/discord_alerts.py` with
  configurable MMI/magnitude gates, deduplication, cooldowns and test-alert
  commands. See [OPERATIONS.md](OPERATIONS.md).

## Quick start

Requires Python 3.11+ (Docker image uses 3.12) and `numpy`.

```bash
python -m venv .venv
# Windows: .venv\Scripts\activate
# Linux/macOS: source .venv/bin/activate
pip install -r requirements.txt
python -m gqproxy
```

Then point a GlobalQuake client at `127.0.0.1:38000`. The dashboard is at
`http://127.0.0.1:8720/`.

Useful flags:

```bash
python -m gqproxy --no-shake                 # skip Raspberry Shake CAPS
python -m gqproxy --no-upstream              # skip the public GlobalQuake server
python -m gqproxy --seedlink "GEONET (New Zealand)"   # only this source (repeatable)
python -m gqproxy --listen-port 38000 --http-port 8720
```

### Docker Compose

```bash
docker compose up -d --build
docker compose logs -f gqproxy
```

#### Prebuilt release image

Stable releases publish a multi-arch image (`linux/amd64` + `linux/arm64`) and
an installer bundle (`vrem-proxy-docker-<tag>.tar.gz`) on the GitHub releases page:

```bash
docker pull ghcr.io/xdfkenny/vrem-proxy:latest
```

Extract the release bundle and run `./install.sh`, or use the bundled
`docker-compose.yml` with `GQPROXY_IMAGE=ghcr.io/xdfkenny/vrem-proxy:<version>`.
The bundle ships `config.docker.json`, `tools/discord_alerts.py`, `.env.example`
and the compose file with the published ports already configured.

The compose file starts the proxy plus the optional alert bridge, exposes
ports 8720 (dashboard), 8721 (phone ingest), 38000 (native protocol) and
8730/udp (phone discovery), and mounts `./config.docker.json` with the
listeners bound to `0.0.0.0`. Runtime data and logs are stored in `./data`
(ignored by git).

To compile the optional native accelerators locally:

```bash
python tools/build_native.py
```

Without them, the pure-Python/numpy fallbacks are used automatically.

## Native Rust single-station EEW (`native/vrem_eew`)

The release image also contains `vrem-eew`, a dependency-light Rust HTTP
service implementing the same `/source` contract as `e3ws/e3ws_service.py`
(`GET /health`, `POST /source`). It computes, from the 3 s after the P pick:
Pd/PGV/PGA/τc/τp, 3-component polarization for back-azimuth, magnitude from
τc, hypocentral distance from the shared PGA attenuation, and a geodesic
epicentre. Magnitude is always marked `magnitude_uncalibrated` and depth
`depth_assumed`; no Python ML runtime or 150 MB joblib models are needed.

```bash
cd native/vrem_eew
cargo test --locked -- --nocapture   # includes the 72-case synthetic grid
```

Latest grid result: **72/72 = 100 % alert accuracy** (detected, |ΔM| ≤ 0.5 or
large-M saturation ≥ 6.4, distance within 40 %, azimuth within 30°); strict
magnitude 60/72; MAE M 0.153; MAE azimuth < 10°; relative distance error
11.9 %. In the Docker image the `eew` service runs this binary on port 8799
and `config.docker.json` points `e3ws.url` at `http://eew:8799`.

## Configuration

`config.json` is loaded from the repository root (defaults are in
`gqproxy/config.py`). Important sections:

| Section | Purpose |
| --- | --- |
| `listen` / `http` | Native protocol and dashboard bind addresses/ports |
| `upstream` | Public GlobalQuake server to mirror |
| `seedlink` | SeedLink sources; `"enabled": false` disables one |
| `inventory` | FDSN station metadata services used for station coordinates/sensitivity |
| `raspberryshake` | CAPS WebSocket ingest, or set `"enabled": false` |
| `usgs` | USGS + StationView archive feeds |
| `e3ws` | Single-station fast path. The Docker image enables the native Rust sidecar at `http://eew:8799`; the Python E3WS model sidecar (`e3ws/README.md`) remains available as an alternative. |
| `phone` | Optional phone-node ingest |
| `engine` | Log length, archive size, worker threads |

`config.json` listens on loopback by default. `config.docker.json` is the
container variant with public bind addresses.

For a custom setup, copy `config.json` and edit it. The config file contains no
secrets.

## Tests

The tests are standalone Python scripts (no pytest required). Fixtures for
byte-exact protocol and engine comparisons live in `tests/fixtures/`.

```bash
python tests/test_golden.py          # protocol codec vs reference captures
python tests/test_mseed.py           # miniSEED decoding vs reference records
python tests/test_detector.py        # detector vs original Java analysis traces
python tests/test_detector_modes.py  # compiled and numpy detectors agree
python tests/test_engine_math.py     # filters, travel times, geodesy, intensity
python tests/test_engine_sim.py      # synthetic M5 end-to-end location/alarm
python tests/test_locator.py         # locator/magnitude selection
python tests/test_archive_on_remove.py
python tests/test_usgs.py
python tests/test_discord_alerts.py
```

Or run the core offline suite:

```bash
for f in tests/test_*.py; do python "$f" || break; done
```

`test_golden.py`, `test_mseed.py`, `test_detector.py`, `test_engine_math.py` and
`test_locator.py` use the checked-in fixtures. Tests that open live network
connections or exercise external sidecars are standalone utilities and may
need network access or additional dependencies.

## Layout

```
gqproxy/               proxy package
  __main__.py          orchestration: ingest, engine, native/http servers
  engine/              GlobalQuake-compatible detector, locator, archive, geo
  jser.py, gqwire.py   Java serialization + GlobalQuake wire codec
  ingest.py, caps.py, seedlink.py, inventory.py, usgs.py, upstream.py
  nativeserver.py, phone_server.py, e3ws.py, three_axis.py
  dashboard.html       built-in status dashboard
  _native/             optional compiled accelerators (built locally; not committed)
native/                C accelerator sources
tools/                 alert bridge, native build, ingest/simulation utilities
e3ws/                  optional Python E3WS sidecar
native/                C accelerators and native Rust vrem_eew EEW service
tests/                 standalone verification scripts and fixtures
data/                  checked-in derived tables (travel table, geo polygon cache)
config.json            local loopback configuration
config.docker.json     container configuration (0.0.0.0 binds)
```

## Privacy and data use

The default configuration consumes public seismic streams. It does not
redistribute Raspberry Shake's real-time CAPS streams; keep those for local
display and detection in line with their terms of service. Before exposing the
dashboard or native server to the internet, add authentication or firewall
rules: the bundled server has no authentication layer.

## Attribution and license

MIT License — see [LICENSE](LICENSE). GQ-Proxy is an independent
reimplementation and is not affiliated with the GlobalQuake project. Detection
logic, travel-time tables and geographic caches derive from GlobalQuake
(MIT, Copyright (c) 2023 xspanger3770). See [NOTICE](NOTICE) for third-party
attribution.
