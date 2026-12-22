//! vrem-eew — native single-station EEW sidecar for VREM-Proxy.
//!
//! Implements the HTTP contract used by `gqproxy/e3ws.py`:
//!   GET  /health   service metadata
//!   POST /source   base64 little-endian int32 acceleration window around a P pick
//!
//! Unlike the Python E3WS sidecar, this binary ships no model files and runs on
//! the Rust math in `eew_math.rs`: forced-pick 3 s window -> Pd/PGV/PGA/tau_c/
//! tau_p + 3C polarization -> magnitude, hypocentral/epicentral distance,
//! back-azimuth and epicentre. The magnitude is always uncalibrated and depth
//! is assumed; both flags ride in the response.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Value};

use vrem_eew::eew_math::{analyze_from_pick, EewConfig, StationInfo};

const SERVICE: &str = "vrem-eew";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const MODEL_REF: &str = "vrem-eew-e3ws-physics@2";
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos;
            break;
        }
        if buf.len() > 64 * 1024 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "headers too large"));
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("GET").to_string();
    let path = first.next().unwrap_or("/").split('?').next().unwrap_or("/").to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    if content_length > MAX_BODY_BYTES {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "body too large"));
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    Ok(Some(Request { method, path, body }))
}

fn write_response(stream: &mut TcpStream, status: u16, payload: &Value) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        _ => "Internal Server Error",
    };
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

fn decode_axis(value: &Value, key: &str) -> Result<Vec<f64>, String> {
    let encoded = value
        .get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("missing string field {key}"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .map_err(|e| format!("{key}: invalid base64: {e}"))?;
    if bytes.len() % 4 != 0 {
        return Err(format!("{key}: byte length is not a multiple of 4"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        let raw = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        out.push(raw as f64 / 1_000_000.0);
    }
    Ok(out)
}

fn handle_source(body: &[u8]) -> (u16, Value) {
    let started = Instant::now();
    let value: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return (400, json!({"error": format!("invalid JSON: {e}")})),
    };
    let rate = value.get("rate").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let start_ms = value.get("start_ms").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let p_ms = value.get("p_ms").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let lat = value.get("lat").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let lon = value.get("lon").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let station = value
        .get("station")
        .and_then(|v| v.as_str())
        .unwrap_or("VR.NODE")
        .to_string();
    if !(rate.is_finite() && rate >= 1.0 && rate <= 10_000.0) {
        return (400, json!({"error": "rate must be in [1, 10000] Hz"}));
    }
    if !(p_ms.is_finite() && start_ms.is_finite()) || p_ms < start_ms {
        return (400, json!({"error": "p_ms must be >= start_ms"}));
    }
    // The proxy sends east=x, north=y, vertical=z as int32 micro-m/s^2.
    let east = match decode_axis(&value, "x") {
        Ok(v) => v,
        Err(e) => return (400, json!({"error": e})),
    };
    let north = match decode_axis(&value, "y") {
        Ok(v) => v,
        Err(e) => return (400, json!({"error": e})),
    };
    let vertical = match decode_axis(&value, "z") {
        Ok(v) => v,
        Err(e) => return (400, json!({"error": e})),
    };
    let pick_s = (p_ms - start_ms) / 1000.0;
    let cfg = EewConfig {
        station: Some(StationInfo {
            id: Some(station.clone()),
            latitude: lat,
            longitude: lon,
        }),
        min_pd_cm: 0.0,
        depth_assumed_km: 15.0,
        ..EewConfig::default()
    };
    let Some(est) = analyze_from_pick(&vertical, &north, &east, rate, pick_s, cfg) else {
        return (
            422,
            json!({"error": "could not estimate source from the supplied window"}),
        );
    };
    let baz = if est.back_azimuth_deg > 180.0 {
        est.back_azimuth_deg - 360.0
    } else {
        est.back_azimuth_deg
    };
    let took_ms = started.elapsed().as_secs_f64() * 1000.0;
    (
        200,
        json!({
            "magnitude": (est.magnitude * 100.0).round() / 100.0,
            "distance_km": (est.epicentral_distance_km * 10.0).round() / 10.0,
            "depth_km": est.depth_km,
            "baz_deg": (baz * 10.0).round() / 10.0,
            "lat": est.epicenter_latitude,
            "lon": est.epicenter_longitude,
            "p_ms": p_ms as i64,
            "pick_prob": (est.confidence * 100.0).round() / 100.0,
            "features": 10,
            "took_ms": (took_ms * 10.0).round() / 10.0,
            "method": est.magnitude_method,
            "model_ref": MODEL_REF,
            "magnitude_uncalibrated": true,
            "depth_assumed": true,
            "hypocentral_distance_km": est.hypocentral_distance_km,
            "epicentral_distance_km": est.epicentral_distance_km,
            "tau_c_s": est.tau_c_s,
            "pd_cm": est.pd_cm,
            "pga_gal": est.pga_gal,
            "back_azimuth_deg": est.back_azimuth_deg,
            "back_azimuth_ambiguous": est.back_azimuth_ambiguous,
        }),
    )
}

fn respond(stream: &mut TcpStream, status: u16, payload: &Value) {
    let _ = write_response(stream, status, payload);
}

fn handle(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let req = match read_request(&mut stream) {
        Ok(Some(r)) => r,
        Ok(None) => return,
        Err(e) => {
            let _ = write_response(&mut stream, 400, &json!({"error": e.to_string()}));
            return;
        }
    };
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => respond(
            &mut stream,
            200,
            &json!({
                "status": "ok",
                "service": SERVICE,
                "version": VERSION,
                "model_ref": MODEL_REF,
                "native": true,
                "magnitude_uncalibrated": true,
                "depth_assumed": true,
            }),
        ),
        ("GET", "/") => respond(
            &mut stream,
            200,
            &json!({
                "service": SERVICE,
                "version": VERSION,
                "model_ref": MODEL_REF,
                "endpoints": ["GET /health", "POST /source"],
            }),
        ),
        ("POST", "/source") => {
            let (status, payload) = handle_source(&req.body);
            respond(&mut stream, status, &payload)
        }
        ("GET", _) => respond(&mut stream, 404, &json!({"error": "not found"})),
        _ => respond(&mut stream, 405, &json!({"error": "method not allowed"})),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{SERVICE} {VERSION} ({MODEL_REF})");
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{SERVICE} {VERSION}\n\nUsage: vrem-eew [--host 0.0.0.0] [--port 8799]\nEndpoints: GET /health, POST /source");
        return;
    }
    let mut host = "0.0.0.0".to_string();
    let mut port: u16 = 8799;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" if i + 1 < args.len() => {
                host = args[i + 1].clone();
                i += 2;
            }
            "--port" if i + 1 < args.len() => {
                port = args[i + 1].parse().unwrap_or(8799);
                i += 2;
            }
            _ => i += 1,
        }
    }
    let listener = match TcpListener::bind((host.as_str(), port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{SERVICE}: cannot bind {host}:{port}: {e}");
            std::process::exit(1);
        }
    };
    println!("{SERVICE} {VERSION} listening on {host}:{port} ({MODEL_REF})");
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                thread::spawn(move || handle(s));
            }
            Err(e) => eprintln!("{SERVICE}: accept error: {e}"),
        }
    }
}
