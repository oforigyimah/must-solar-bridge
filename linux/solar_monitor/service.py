import json
import logging
import threading
import time
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import serial

from .modbus import ProtocolError, ReadCancelled
from .telemetry import check_identity, identify, poll


class LiveState:
    def __init__(self, stale_after):
        self.stale_after = stale_after
        self.lock = threading.Lock()
        self.sample = None
        self.updated = None
        self.error = "Waiting for first inverter reading"

    def success(self, sample):
        observed_at = datetime.fromisoformat(sample["timestamp"]) if "timestamp" in sample else datetime.now(timezone.utc)
        source_age = max(0, (datetime.now(timezone.utc) - observed_at).total_seconds())
        with self.lock:
            self.sample = sample
            self.updated = time.monotonic() - source_age
            self.error = None

    def failure(self, message):
        with self.lock:
            self.error = message

    def snapshot(self):
        with self.lock:
            age = None if self.updated is None else time.monotonic() - self.updated
            live = self.error is None and age is not None and age <= self.stale_after
            return {
                "live": live, "age_seconds": None if age is None else round(age, 3),
                "error": self.error if self.error else (None if live else "Reading is stale"),
                "sample": self.sample,
            }


def collect(reader, state, stop, interval):
    identity = None
    try:
        while not stop.is_set():
            started = time.monotonic()
            try:
                if identity is None:
                    identity = identify(reader)
                    check_identity(identity)
                state.success(poll(reader, identity))
            except ReadCancelled:
                break
            except (ProtocolError, serial.SerialException, OSError) as exc:
                if stop.is_set():
                    break
                state.failure(str(exc))
                logging.warning("Inverter reading failed: %s", exc)
                reader.close()
                identity = None
            stop.wait(max(0.1, interval - (time.monotonic() - started)))
    finally:
        reader.close()


def make_server(host, port, state):
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path not in ("/health", "/api/live"):
                self.reply(404, {"error": "Use GET /api/live or GET /health"})
                return
            snapshot = state.snapshot()
            if self.path == "/health":
                snapshot.pop("sample")
            self.reply(200 if snapshot["live"] else 503, snapshot)

        def reply(self, code, payload):
            data = json.dumps(payload, allow_nan=False).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, fmt, *args):
            logging.debug(fmt, *args)

    return ThreadingHTTPServer((host, port), Handler)
