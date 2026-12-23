"""The complete proxy: ingest from every source, the engine, the native server for the clients,
an upstream link to the public GlobalQuake server, and a small status dashboard.

    python -m gqproxy [--listen-port N] [--http-port N]
"""
from __future__ import annotations

import argparse
import asyncio
import json
import math
import os
import re
import signal
import sys
import threading
import time
import urllib.parse
import uuid as _uuid
from pathlib import Path

from .config import load_config
from .cpuprofile import CpuProbe
from .engine.engine import Engine, EngineThread
from .ingest import Ingestor
from .inventory import Inventory
from .logbook import LogBook
from .loopwatch import LoopWatch
from .memory import MemoryProbe
from .nativeserver import NativeServer, identifier
from .phone_server import PhoneServer
from .discovery import DiscoveryResponder
from .upstream import UpstreamLink
from .usgs import UsgsEvents
from .utils import now_ms, process_memory_mb

PROFILE_SECONDS = float(os.environ.get("GQPROXY_PROFILE_SECONDS", "180"))
# The interpreter hands itself from one thread to another every few milliseconds. A thread that
# calls into compiled code gives it up for the call and queues to get it back, and with the
# locator's Python threads running every call of the picking tick waited for that hand-over:
# 190 times slower with five of them, and a backlog of 190,000 records on 2026-12-10. A short
# interval cuts the wait (measured on the i3: 267x -> 10x with four such threads, 93x -> 3.5x
# with one); the threads themselves are cut to one in the engine's configuration.
sys.setswitchinterval(float(os.environ.get("GQPROXY_SWITCH_INTERVAL", "0.0001")))
MEMORY_LOG_SECONDS = float(os.environ.get("GQPROXY_MEMORY_LOG_SECONDS", "1800"))


def status_json(status: dict, archived: str) -> bytes:
    """The status as JSON, with ``archived`` (a JSON list, already made) as its last member.

    The archived earthquakes are nearly all of the answer (two thousand by now) and were built
    and encoded again for every request: a quarter of a second of the interpreter on the server,
    every three seconds for the alert bridge alone. The archive keeps them as text, made once.
    """
    text = json.dumps(status, ensure_ascii=False, default=str)
    return (text[:-1] + (", " if len(text) > 2 else "") + '"archived": ' + archived + "}").encode("utf-8")


def malloc_trim() -> bool | None:
    """glibc only: hand the allocator's free memory back to the system (None where there is none)."""
    try:
        import ctypes
        return bool(ctypes.CDLL("libc.so.6").malloc_trim(0))
    except (OSError, AttributeError):
        return None


def malloc_account() -> dict | None:
    """glibc's own account, arena by arena: the bytes it obtained from the system and the bytes
    that are in use, as `malloc_stats()` prints them. None where there is no glibc.

    On 2026-12-11 the resident size grew about 100 MB an hour, all of it in the main heap, while
    every count of Python's objects stayed flat. This says which it is: memory the allocator
    holds in use (something keeps allocating without freeing), or free fragments it cannot give
    back (its pieces are too small or too scattered to be reused).

    `malloc_stats` writes to the process's stderr; for the moment of the call stderr is pointed
    at a temporary file, so the text can be returned instead of being lost."""
    try:
        import ctypes
        import tempfile
        libc = ctypes.CDLL("libc.so.6")
        libc.malloc_stats.restype = None
        saved = os.dup(2)
        try:
            with tempfile.TemporaryFile() as sink:
                os.dup2(sink.fileno(), 2)
                try:
                    libc.malloc_stats()
                finally:
                    os.dup2(saved, 2)
                sink.seek(0)
                text = sink.read().decode("utf-8", "replace")
        finally:
            os.close(saved)
    except (OSError, AttributeError, ValueError):
        return None
    arenas: list[dict] = []
    total: dict = {}
    into: dict | None = None          # the figures belong to the arena, or to the total, last named
    for line in text.splitlines():
        if line.startswith("Arena ") and line.rstrip().endswith(":"):
            arenas.append({})
            into = arenas[-1]
        elif line.startswith("Total"):
            into = total
        figure = re.match(r"(system bytes|in use bytes)\s*=?\s*(\d+)", line)
        if figure and into is not None:
            into[figure.group(1)] = int(figure.group(2))
    mb = 2 ** 20
    return {"main_heap_mb": {"system": round(arenas[0].get("system bytes", 0) / mb),
                             "in_use": round(arenas[0].get("in use bytes", 0) / mb)} if arenas else None,
            "arenas": len(arenas),
            "total_mb": {"system": round(total.get("system bytes", 0) / mb),
                         "in_use": round(total.get("in use bytes", 0) / mb)},
            "text": text}


def memory_report(trim: bool, stats: bool = False) -> dict:
    """The process's memory, and the blocks Python holds; with ``trim``, the same again once the
    allocator has given back what it was keeping; with ``stats``, the allocator's own account.

        GET /api/memory            the figures
        GET /api/memory?trim       ...after handing back what can be handed back
        GET /api/memory?stats      ...and with what the allocator holds (see malloc_account)
    """
    resident, committed = process_memory_mb()
    report = {"resident_mb": round(resident), "committed_mb": round(committed), "blocks": sys.getallocatedblocks()}
    if trim:
        worked = malloc_trim()
        after_resident, after_committed = process_memory_mb()
        report["trim"] = {"worked": worked, "resident_mb_after": round(after_resident),
                          "committed_mb_after": round(after_committed), "handed_back_mb": round(resident - after_resident)}
    if stats:
        report["allocator"] = malloc_account()
    return report


async def amain() -> None:
    parser = argparse.ArgumentParser(prog="gqproxy", allow_abbrev=False)
    parser.add_argument("--listen-port", type=int, default=0, help="native protocol port (default 38000)")
    parser.add_argument("--http-port", type=int, default=0, help="dashboard port (default 8720)")
    parser.add_argument("--seedlink", action="append", default=[], metavar="NAME",
                        help="only this SeedLink server (repeatable)")
    parser.add_argument("--no-shake", action="store_true", help="skip RaspberryShake")
    parser.add_argument("--no-upstream", action="store_true", help="skip the public GlobalQuake server")
    parser.add_argument("--seconds", type=float, default=0, help="exit after N seconds (tests)")
    args, _unknown = parser.parse_known_args()

    config = load_config()
    if args.listen_port:
        config["listen"]["port"] = args.listen_port
    if args.http_port:
        config["http"]["port"] = args.http_port
    if args.seedlink:
        for source in config["seedlink"]:
            source["enabled"] = source["name"] in args.seedlink
    if args.no_shake:
        config["raspberryshake"]["enabled"] = False
    if args.no_upstream:
        config["upstream"]["enabled"] = False

    # the same lines also go to data/logs/engine.log: the container's own log dies with the
    # container, and the proxy is redeployed several times on a working day
    book = LogBook(Path(config["_root"]) / "data" / "logs" / "engine.log")

    def log(message: str) -> None:
        line = f"[{time.strftime('%H:%M:%S')}] {message}"
        print(line, flush=True)
        book(line)

    watch = LoopWatch(log)                  # says in the log where the loop stands when it stops turning
    cpu = CpuProbe(log)                      # and, on request, where each engine thread spends its time
    engine = Engine(config["engine"])
    engine.sink = book                       # the engine's own lines, too
    thread = EngineThread(engine)
    thread.start()

    started = time.time()
    status = {"requests": 0, "status_requests": 0, "status_seconds": 0.0}
    inventory = Inventory(Path(config["_root"]) / "stations" / "inventory.json", config["inventory"]["sources"],
                          config["inventory"].get("refresh_hours", 24.0))
    log(f"inventory cache: {inventory.load()} channels")
    ingest = Ingestor(engine, inventory, config, log=log)
    server = NativeServer(engine, ingest, config, log=log)
    upstream = UpstreamLink(engine, ingest, config, log=log)
    usgs = UsgsEvents(engine, config, log=log)

    # the client-facing port opens first: the client can connect the moment it starts,
    # while the sources settle in the background (the station list grows and the client
    # re-requests it whenever the indexing UUID changes)
    watch_task = asyncio.ensure_future(watch.run())
    await server.start()
    phone = PhoneServer(engine, ingest, config, log=log)
    await phone.start()
    engine.add_listener(phone.on_engine_event)     # a pick or a quake near a node: it records
    discovery = DiscoveryResponder(log=log)
    await discovery.start()
    await upstream.start()
    await ingest.start()
    await usgs.start()

    async def adopt_upstream_stations() -> None:
        """Stations only the public server serves: register them so local clients see the union.
        Their identifiers use "--" for an empty location like the client does."""
        known = {s.identifier for s in engine.stations}
        added = 0
        a = config.get("analysis") or {}
        max_km = float(a.get("max_km") or 0)
        from .engine.geo import great_circle_distance as _gcd
        for identifier_name, meta in upstream.stations.items():
            if identifier_name in known:
                continue
            if max_km > 0:
                try:
                    if _gcd(float(a.get("home_lat", 10.48304)), float(a.get("home_lon", -66.88477)),
                            float(meta["lat"]), float(meta["lon"])) > max_km:
                        continue
                except (KeyError, TypeError, ValueError):
                    pass
            engine.add_station(meta["net"], meta["sta"], meta["cha"], meta["loc"], meta["lat"], meta["lon"],
                               meta["alt"], meta["sensitivity"], meta["input"], "upstream")
            added += 1
        if added:
            engine.request_rebuild()
            log(f"[upstream] {added} of its {len(upstream.stations)} stations added to the local list")

    def adopt_from_loop():
        asyncio.get_running_loop().create_task(adopt_upstream_stations())

    upstream.on_station_list = lambda: loop.call_soon_threadsafe(adopt_from_loop)
    upstream.on_quake = lambda fields: loop.call_soon_threadsafe(
        server.relay_upstream_quake, fields)
    upstream.on_quake_remove = lambda quake_uuid: loop.call_soon_threadsafe(
        server.relay_upstream_quake_remove, quake_uuid)
    upstream.on_record = lambda request_uuid, index, data: loop.call_soon_threadsafe(
        server.relay_upstream_record, request_uuid, index, data)
    upstream.on_packet = lambda name, fields: loop.call_soon_threadsafe(
        server.relay_upstream_packet, name, fields)
    server.upstream = upstream

    # a tiny status HTTP server, stdlib only
    import http.server

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_OPTIONS(self):
            self.send_response(204)
            self.send_header("Access-Control-Allow-Origin", "*")
            self.send_header("Access-Control-Allow-Methods", "GET, OPTIONS")
            self.send_header("Access-Control-Allow-Headers", "Content-Type")
            self.end_headers()

        def do_GET(self):
            status["requests"] += 1
            try:                                    # built first: a mistake in here is ours and gets reported
                if self.path.startswith("/__proxy_status"):
                    body, kind = _api_status_json(), "json"
                elif self.path.startswith("/__live_feed"):
                    query = urllib.parse.parse_qs(urllib.parse.urlsplit(self.path).query)
                    since = int(query.get("sinceRev", ["-1"])[0] or "-1")
                    body, kind = json.dumps(_api_live_feed(since), default=str).encode("utf-8"), "json"
                elif self.path.startswith("/__discover_proxy"):
                    body, kind = json.dumps({"found": "127.0.0.1:8720", "reachable": True}).encode("utf-8"), "json"
                elif self.path.startswith("/api/phone_events"):
                    body, kind = json.dumps({"records": phone.records()}, default=str).encode("utf-8"), "json"
                elif self.path.startswith("/api/phone_trigger"):
                    query = urllib.parse.parse_qs(urllib.parse.urlsplit(self.path).query)
                    node = (query.get("node") or [""])[0].upper()
                    reason = (query.get("reason") or ["test"])[0]
                    if not phone.trigger(node, {"type": "trigger", "reason": reason, "t_ms": now_ms()}):
                        raise ValueError(f"node {node!r} is not connected")
                    body, kind = f"asked {node} to record ({reason})".encode("utf-8"), "text"
                elif self.path.startswith("/api/sources"):
                    # per-source health: which stations are actually delivering
                    body, kind = json.dumps(_api_sources(), ensure_ascii=False, default=str).encode("utf-8"), "json"
                elif self.path.startswith("/api/profile"):
                    seconds = float(urllib.parse.parse_qs(urllib.parse.urlsplit(self.path).query).get("seconds", ["0"])[0])
                    if seconds:
                        if not cpu.start(seconds):          # ValueError outside 1..600 lands in the 500 below
                            raise ValueError("a profile is already running: ask again without parameters")
                        body = f"profile started for {seconds:g} s; ask again without parameters for the report".encode("utf-8")
                    else:
                        body = cpu.last.encode("utf-8")
                    kind = "text"
                elif self.path.startswith("/api/memory"):
                    query = urllib.parse.parse_qs(urllib.parse.urlsplit(self.path).query, keep_blank_values=True)
                    body, kind = json.dumps(memory_report("trim" in query, "stats" in query), default=str).encode("utf-8"), "json"
                elif self.path.startswith("/api/status"):
                    clock = time.perf_counter()
                    body, kind = _api_status_json(), "json"
                    status["status_requests"] += 1
                    status["status_seconds"] += time.perf_counter() - clock
                else:
                    page = (Path(config["_root"]) / "gqproxy" / "dashboard.html").read_bytes()
                    body, kind = page.replace(b"__UPTIME__", str(int(time.time() - started)).encode()), "html"
            except Exception as e:  # noqa: BLE001
                log(f"[http] {self.path}: {e!r}")
                try:
                    self.send_error(500, str(e)[:200])
                except OSError:
                    pass
                return
            try:
                self.send_response(200)
                self.send_header("Content-Type", "application/json; charset=utf-8" if kind == "json"
                                 else "text/plain; charset=utf-8" if kind == "text" else "text/html; charset=utf-8")
                if self.path.startswith("/__") or self.path.startswith("/api/"):
                    self.send_header("Access-Control-Allow-Origin", "*")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            except (ConnectionError, OSError):
                pass                                # the browser or the poller went away: nothing to answer

        def log_message(self, *_a):  # quiet
            pass

    container = http.server.ThreadingHTTPServer((config["http"]["host"], int(config["http"]["port"])), Handler)
    threading.Thread(target=container.serve_forever, daemon=True).start()

    def _api_sources() -> dict:
        health = ingest.health()
        health["engine_recent"] = engine.recent()
        health["banks"] = engine.bank_health()
        health["ingest_dropped"] = dict(ingest.dropped)
        health["native"] = server.health()
        return health

    def _api_status_json() -> bytes:
        return status_json(_api_status(), engine.archive.status_text())

    def _finite(value, fallback: float = 0.0) -> float:
        """Coerce a snapshot float to a JSON-safe finite value (inf/NaN poison the whole feed)."""
        try:
            number = float(value)
        except (TypeError, ValueError):
            return fallback
        return number if math.isfinite(number) else fallback

    def _api_live_feed(since_rev: int) -> dict:
        """Browser/PWA equivalent of the Node Vite middleware's /__live_feed."""
        snap = engine.snapshot or {}
        stations = snap.get("stations") or []
        ratio = snap.get("ratio")
        event_mode = snap.get("event_mode")
        displayable = snap.get("displayable")
        now = int(snap.get("time_ms") or now_ms())
        rev = now // 1000
        clusters = []
        for cluster in snap.get("clusters") or []:
            clusters.append({
                "uuid": str(cluster.uuid), "lat": _finite(cluster.anchor_lat),
                "lon": _finite(cluster.anchor_lon), "level": int(cluster.level),
                "updated_ms": now,
            })
        quakes = []
        for eq in snap.get("earthquakes") or []:
            info = engine.quake_info(eq)
            quakes.append({
                "uuid": str(info.get("uuid", "")), "lat": _finite(info.get("lat")), "lon": _finite(info.get("lon")),
                "depth": _finite(info.get("depth")), "origin": _finite(info.get("origin")),
                "magnitude": _finite(info.get("magnitude")), "region": info.get("region") or "",
                "revision": info.get("revision"), "last_update": _finite(info.get("last_update")),
                "max_pga": _finite(info.get("max_pga")), "source": getattr(eq, "source", "local"),
            })
        active = 0
        arr = []
        if ratio is not None:
            for station in stations:
                idx = getattr(station, "index", None)
                if idx is None or idx < 0 or idx >= len(ratio):
                    continue
                lon = float(station.lon)
                lat = float(station.lat)
                if not (math.isfinite(lon) and math.isfinite(lat)):
                    continue
                raw_ratio = float(ratio[idx])
                if not math.isfinite(raw_ratio):
                    # A non-finite STA/LTA ratio (e.g. silence division) is an extreme
                    # activation, not a serialization failure for the whole station list.
                    raw_ratio = 1_000_000.0 if raw_ratio > 0 else 0.0
                has = bool(displayable[idx]) if displayable is not None and idx < len(displayable) else bool(raw_ratio > 0)
                if has:
                    active += 1
                flags = (1 if event_mode is not None and event_mode[idx] else 0) | (2 if has else 0)
                loc = f".{station.loc}" if station.loc else ""
                arr.append([round(lon, 3), round(lat, 3), round(raw_ratio * 100) / 100, flags,
                            f"{station.net}.{station.sta}{loc}"])
        out = {
            "connected": True, "host": "127.0.0.1", "port": 38000, "error": None,
            "stations_rev": rev, "station_count": len(stations), "active_stations": active,
            "clusters": clusters, "quakes": quakes,
        }
        if since_rev != rev:
            out["stations"] = arr
        return out

    def _api_status() -> dict:
        resident, commit = process_memory_mb()
        return {
            "time_ms": now_ms(),
            "uptime_s": round(time.time() - started, 0),
            "memory_mb": {"resident": round(resident), "committed": round(commit)},
            "sources": [s.snapshot() for s in ingest.sources.values()],
            "stations": len(ingest.registry),
            "stations_with_data": sum(1 for s in ingest.registry.values() if s.has_data(now_ms())),
            "earthquakes": [engine.quake_info(eq) | {"source": eq.source} for eq in engine.earthquakes],
            "http": {"requests": status["requests"], "status_requests": status["status_requests"],
                     "status_seconds": round(status["status_seconds"], 1)},
            "detector": engine.bank_for(100.0).native if engine.banks else False,
            "engine": dict(engine.stats),
            "ingest_dropped": dict(ingest.dropped),
            "engine_recent": engine.recent(),
            "upstream": upstream.status(),
            "usgs": usgs.status(),
            "archive_by_source": {s: sum(1 for a in engine.archive.quakes if a.source == s)
                                  for s in ("local", "upstream", "usgs", "rshake")},
            "loop_lag_ms": {"since_last": watch.lag_ms(), "worst": watch.worst_ms},
            "banks": len(engine.banks),
        }

    log(f"ready: native protocol on {config['listen']['host']}:{config['listen']['port']}, "
        f"dashboard on http://{config['http']['host']}:{config['http']['port']}/")

    stop = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        try:
            loop.add_signal_handler(sig, stop.set)
        except (NotImplementedError, RuntimeError):
            pass

    # Memory on request (see memory.py), and the figures in the log every half hour: a leak is a
    # curve, and the curve is what tells how long the proxy has before the server starts swapping.
    probe = MemoryProbe(log)
    for name, action in (("SIGUSR1", lambda: probe.window(PROFILE_SECONDS)), ("SIGUSR2", probe.census)):
        sig = getattr(signal, name, None)
        if sig is None:
            continue
        try:
            loop.add_signal_handler(sig, action)
        except (NotImplementedError, RuntimeError, ValueError):
            pass

    async def memory_log() -> None:
        # Every line says what grew since the one before, so that the log alone tells whether
        # the rise is a Python object (a type that only goes up) or something outside them.
        loop = asyncio.get_running_loop()
        while True:
            resident, footprint = process_memory_mb()
            # counting is a walk over every tracked object, a moment on the i3: on a worker
            grown = await loop.run_in_executor(None, probe.growth)
            log(f"[mem] {time.time() - started:,.0f} s up: resident {resident:,.0f} MB, "
                f"with swap {footprint:,.0f} MB; since the last line: {grown}")
            await asyncio.sleep(MEMORY_LOG_SECONDS)

    memory_task = asyncio.ensure_future(memory_log())
    try:
        if args.seconds:
            await asyncio.sleep(args.seconds)
        else:
            await stop.wait()
    except KeyboardInterrupt:
        pass
    finally:
        memory_task.cancel()
        watch_task.cancel()
        log("stopping...")
        await upstream.stop()
        await usgs.stop()
        await server.stop()
        await ingest.stop()
        container.shutdown()
        thread.stop()
        thread.join(5)
        engine.archive.flush(now_ms())
        book.close()
        log("stopped")


def main() -> None:
    try:
        asyncio.run(amain())
    except KeyboardInterrupt:
        sys.exit(0)


if __name__ == "__main__":
    main()
