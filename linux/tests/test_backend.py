import json
import os
import pty
import select
import struct
import subprocess
import sys
import threading
import time
import unittest
import urllib.error
import urllib.request

from solar_monitor.modbus import ProtocolError, Reader, crc16, frame
from solar_monitor.service import LiveState, collect, make_server
from solar_monitor.telemetry import BLOCKS, check_identity, decode, identify, poll


def registers():
    values = {address: 0 for start, count in BLOCKS for address in range(start, start + count)}
    values.update({
        20000: 0x5056, 20001: 1800, 20002: 12, 20003: 34,
        20004: 10100, 20005: 20500, 20006: 10415,
        15201: 2, 15202: 1, 15205: 1805, 15206: 512, 15207: 235,
        15208: 1200, 25201: 2, 25203: 5200, 25205: 512,
        25206: 2301, 25207: 2298, 25214: (-350) & 0xFFFF,
        25215: 1600, 25216: 31, 25225: 5001, 25226: 5000,
        25233: 42, 25274: (-12) & 0xFFFF, 25277: 5200,
    })
    return values


class InverterEmulator:
    """Independent PTY peer; tests use the actual Linux serial implementation."""

    def __init__(self, mode="normal"):
        self.master, self.slave = pty.openpty()
        self.path = os.ttyname(self.slave)
        self.mode = mode
        self.requests = []
        self.errors = []
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def run(self):
        pending = b""
        while not self.stop.is_set():
            if not select.select([self.master], [], [], 0.05)[0]:
                continue
            try:
                pending += os.read(self.master, 1024)
            except OSError:
                continue
            while len(pending) >= 8:
                request, pending = pending[:8], pending[8:]
                self.requests.append(request)
                if crc16(request) or request[1] != 3:
                    self.errors.append(request.hex())
                    continue
                slave, _, address, count = struct.unpack(">BBHH", request[:6])
                if self.mode == "silent":
                    continue
                if self.mode == "exception":
                    response = frame(bytes([slave, 0x83, 2]))
                else:
                    source = registers()
                    body = struct.pack(f">{count}H", *(source.get(address + i, 0) for i in range(count)))
                    function = 4 if self.mode == "function" else 3
                    reply_slave = slave + 1 if self.mode == "slave" else slave
                    byte_count = len(body) - 2 if self.mode == "count" else len(body)
                    response = frame(bytes([reply_slave, function, byte_count]) + body)
                    if self.mode == "crc":
                        response = response[:-1] + bytes([response[-1] ^ 1])
                    if self.mode == "truncated":
                        response = response[:4]
                    if self.mode == "traffic":
                        # Prefix a partial frame, a read request echo, an
                        # unrelated reply, and a bad-CRC matching reply.
                        unrelated = frame(bytes([slave, 3, 2, 0xAA, 0xBB]))
                        corrupted = response[:-1] + bytes([response[-1] ^ 1])
                        response = b"\x20\x04\x03\x0e" + request + unrelated + corrupted + response
                # Force fragmented serial reads, as USB transfers may arrive in chunks.
                os.write(self.master, response[:2])
                time.sleep(0.005)
                os.write(self.master, response[2:])

    def close(self):
        self.stop.set()
        self.thread.join(timeout=1)
        os.close(self.master)
        os.close(self.slave)


class BackendTests(unittest.TestCase):
    def setUp(self):
        self.emulator = InverterEmulator()
        self.reader = Reader(self.emulator.path, timeout=0.15, gap=0.005)

    def tearDown(self):
        self.reader.close()
        self.emulator.close()

    def test_known_modbus_crc_vector(self):
        self.assertEqual(frame(bytes.fromhex("01030000000a")).hex(), "01030000000ac5cd")

    def test_linux_serial_identity_live_values_and_exact_addresses(self):
        identity = identify(self.reader)
        check_identity(identity)
        sample = poll(self.reader, identity)
        values = sample["values"]
        self.assertEqual(values["battery_voltage_v"], 51.2)
        self.assertEqual(values["pv_voltage_v"], 180.5)
        self.assertEqual(values["solar_charge_current_a"], 23.5)
        self.assertEqual(values["grid_power_w"], -350)
        self.assertEqual(values["battery_current_a"], -12)
        self.assertEqual(values["output_frequency_hz"], 50.01)
        self.assertEqual(values["work_state"], "OffGrid")
        self.assertEqual(len(sample["raw_registers"]), 100)
        self.assertEqual([
            struct.unpack(">HH", request[2:6]) for request in self.emulator.requests
        ], [(20000, 7), (15201, 21), (25201, 79)])
        self.assertFalse(self.emulator.errors)

    def test_protocol_errors_are_rejected_and_connection_reopens(self):
        for mode, message in [
            ("crc", "CRC"), ("slave", "slave"), ("count", "byte count"),
            ("function", "function"), ("exception", "exception 0x02"),
            ("truncated", "timeout"), ("silent", "timeout"),
        ]:
            with self.subTest(mode=mode):
                self.emulator.mode = mode
                with self.assertRaisesRegex(ProtocolError, message):
                    self.reader.read_registers(20000, 7)
                self.assertIsNone(self.reader.connection)
                time.sleep(0.02)
                self.emulator.mode = "normal"
                self.assertEqual(identify(self.reader)["machine_type"], 1800)

    def test_interleaved_usb_traffic_is_resynchronized(self):
        self.emulator.mode = "traffic"
        identity = identify(self.reader)
        check_identity(identity)
        sample = poll(self.reader, identity)
        self.assertEqual(sample["values"]["battery_voltage_v"], 51.2)
        self.assertEqual(sample["values"]["load_power_w"], 1600)
        self.assertEqual(len(sample["raw_registers"]), 100)

    def test_unknown_models_and_incomplete_samples(self):
        for identity in [
            {"machine_type": 3500, "machine_prefix": "PV", "protocol_version_raw": 10415},
            {"machine_type": 1800, "machine_prefix": "EP", "protocol_version_raw": 10415},
        ]:
            with self.assertRaises(ProtocolError):
                check_identity(identity)
        with self.assertRaisesRegex(ProtocolError, "Missing register"):
            decode({25205: 512})
        check_identity({"machine_type": 1800, "machine_prefix": "PV", "protocol_version_raw": 10414})

    def test_invalid_arguments_never_transmit(self):
        for address, count in [(-1, 1), (65535, 2), (0, 0), (0, 126)]:
            with self.assertRaises(ValueError):
                self.reader.read_registers(address, count)
        self.assertEqual(self.emulator.requests, [])

    def test_cli_read_over_usb_serial_emulator(self):
        result = subprocess.run([
            sys.executable, "-m", "solar_monitor", "read", "--port", self.emulator.path,
            "--mode", "poll",
        ], capture_output=True, text=True, timeout=5)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["values"]["load_power_w"], 1600)
        self.assertTrue(all(request[1] == 3 for request in self.emulator.requests))

    def test_api_serial_to_http_failure_and_recovery(self):
        state = LiveState(stale_after=2)
        stop = threading.Event()
        worker = threading.Thread(target=collect, args=(self.reader, state, stop, 0.1))
        server = make_server("127.0.0.1", 0, state)
        http = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        url = f"http://127.0.0.1:{server.server_port}"

        def get(path):
            try:
                response = urllib.request.urlopen(url + path, timeout=2)
            except urllib.error.HTTPError as exc:
                response = exc
            with response:
                return response.status, json.load(response)

        def wait_for(predicate):
            deadline = time.monotonic() + 3
            while time.monotonic() < deadline:
                if predicate():
                    return
                time.sleep(0.02)
            self.fail("Timed out waiting for state transition")

        http.start()
        try:
            self.assertEqual(get("/health")[0], 503)
            worker.start()
            wait_for(lambda: state.snapshot()["live"])
            code, body = get("/api/live")
            self.assertEqual(code, 200)
            self.assertEqual(body["sample"]["values"]["load_power_w"], 1600)
            self.emulator.mode = "silent"
            wait_for(lambda: not state.snapshot()["live"])
            code, body = get("/api/live")
            self.assertEqual(code, 503)
            self.assertFalse(body["live"])
            self.assertIsNotNone(body["sample"])
            self.assertIn("timeout", body["error"])
            self.emulator.mode = "normal"
            wait_for(lambda: state.snapshot()["live"])
            self.assertEqual(get("/health")[0], 200)
            self.assertNotIn("sample", get("/health")[1])
            self.assertEqual(get("/missing")[0], 404)
        finally:
            stop.set()
            if worker.ident is not None:
                worker.join(timeout=2)
            server.shutdown()
            server.server_close()
            http.join(timeout=2)

    def test_installed_service_cli_and_sigterm(self):
        # Reserve an OS-selected port, then launch the complete service command.
        import socket

        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
        process = subprocess.Popen([
            sys.executable, "-m", "solar_monitor", "serve", "--port", self.emulator.path,
            "--http-port", str(port), "--interval", "0.1", "--mode", "poll",
        ], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            deadline = time.monotonic() + 4
            while time.monotonic() < deadline:
                try:
                    with urllib.request.urlopen(f"http://127.0.0.1:{port}/api/live", timeout=0.2) as response:
                        body = json.load(response)
                        self.assertEqual(body["sample"]["values"]["battery_voltage_v"], 51.2)
                        break
                except (urllib.error.URLError, TimeoutError):
                    time.sleep(0.03)
            else:
                self.fail("Service did not produce a live sample")
        finally:
            process.terminate()
            try:
                stdout, stderr = process.communicate(timeout=4)
            except subprocess.TimeoutExpired:
                process.kill()
                process.communicate()
                self.fail("Service did not stop on SIGTERM")
        self.assertEqual(process.returncode, 0, stderr)
        self.assertNotIn("Traceback", stderr)

    def test_stale_sample_is_not_live(self):
        state = LiveState(stale_after=0.01)
        state.success({"values": {"load_power_w": 1600}})
        time.sleep(0.02)
        self.assertFalse(state.snapshot()["live"])
        self.assertEqual(state.snapshot()["error"], "Reading is stale")


if __name__ == "__main__":
    unittest.main()
