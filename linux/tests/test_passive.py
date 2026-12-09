from datetime import datetime, timedelta, timezone
import json
import os
import pty
import select
import struct
import subprocess
import sys
import threading
import time
import tty
import unittest

from solar_monitor.modbus import ReadCancelled, frame
from solar_monitor.passive import AutoReader, ExchangeDecoder, PassiveReader
from solar_monitor.service import LiveState
from solar_monitor.telemetry import identify, poll
from test_backend import InverterEmulator, registers


def request(address, count):
    return frame(struct.pack(">BBHH", 4, 3, address, count))


def response(values):
    return frame(bytes([4, 3, len(values) * 2]) + struct.pack(f">{len(values)}H", *values))


class PassiveEmulator:
    def __init__(self):
        self.master, self.slave = pty.openpty()
        tty.setraw(self.slave)
        self.path = os.ttyname(self.slave)
        self.stop = threading.Event()
        self.host_transmissions = bytearray()
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def run(self):
        source = registers()
        while not self.stop.is_set():
            # Reproduce both read exchanges and write traffic observed on USB.
            # These frames originate in the emulator, never in the backend.
            messages = [
                frame(struct.pack(">BBHHBH", 4, 16, 101, 1, 2, 1)),
                frame(struct.pack(">BBHH", 4, 16, 101, 1)),
            ]
            for address, count in [(20000, 9), (15201, 21), (25201, 80), (10101, 24)]:
                messages += [request(address, count), response([source.get(address + i, 0) for i in range(count)])]
            for message in messages:
                if self.stop.is_set():
                    break
                os.write(self.master, message[:3])
                self.stop.wait(0.002)
                os.write(self.master, message[3:])
                if select.select([self.master], [], [], 0)[0]:
                    self.host_transmissions.extend(os.read(self.master, 1024))
                self.stop.wait(0.005)
            self.stop.wait(0.1)

    def close(self):
        self.stop.set()
        self.thread.join(timeout=1)
        os.close(self.master)
        os.close(self.slave)


class DecoderTests(unittest.TestCase):
    def test_orphan_wrong_length_and_bad_crc_are_not_accepted(self):
        decoder = ExchangeDecoder()
        decoder.feed(response([1, 2]))
        self.assertEqual(decoder.blocks, {})
        decoder.feed(request(20000, 2) + response([9]))
        decoder.feed(response([1, 2]))
        self.assertEqual(decoder.blocks, {})
        bad_request = request(20000, 2)[:-1] + b"\x00"
        decoder.feed(bad_request + response([1, 2]))
        self.assertEqual(decoder.blocks, {})

    def test_same_reply_length_is_matched_by_observed_request_address(self):
        decoder = ExchangeDecoder()
        stream = request(20000, 2) + response([1800, 5200]) + request(10000, 2) + response([123, 456])
        for byte in stream:
            decoder.feed(bytes([byte]))
        self.assertEqual(decoder.blocks[20000, 2].values, [1800, 5200])
        self.assertEqual(decoder.blocks[10000, 2].values, [123, 456])

    def test_intervening_write_invalidates_read_and_buffer_is_bounded(self):
        decoder = ExchangeDecoder()
        write = frame(struct.pack(">BBHHBH", 4, 16, 101, 1, 2, 1))
        decoder.feed(request(20000, 2) + write + response([1, 2]))
        self.assertEqual(decoder.blocks, {})
        decoder.feed(b"\x04\x03\xfa" * 4000)
        self.assertLessEqual(len(decoder.buffer), 260)

    def test_expired_request_does_not_correlate(self):
        decoder = ExchangeDecoder(response_timeout=0.001)
        decoder.feed(request(20000, 2))
        time.sleep(0.01)
        decoder.feed(response([1, 2]))
        self.assertEqual(decoder.blocks, {})


class PassiveTests(unittest.TestCase):
    def setUp(self):
        self.emulator = PassiveEmulator()
        self.reader = PassiveReader(self.emulator.path, timeout=0.15, cycle_timeout=1.0)

    def tearDown(self):
        self.reader.close()
        self.emulator.close()

    def test_live_samples_are_fresh_and_never_transmit(self):
        identity = identify(self.reader)
        first = poll(self.reader, identity)
        second = poll(self.reader, identity)
        self.assertEqual(first["identity"]["machine_type"], 1800)
        self.assertEqual(first["values"]["battery_voltage_v"], 51.2)
        self.assertEqual(first["values"]["load_power_w"], 1600)
        self.assertEqual(first["transport_mode"], "listen")
        self.assertEqual(len(first["raw_registers"]), 100)
        self.assertGreater(second["timestamp"], first["timestamp"])
        self.assertEqual(self.emulator.host_transmissions, b"")

    def test_auto_selects_listen_without_transmitting(self):
        reader = AutoReader(self.emulator.path, probe_seconds=0.5, cycle_timeout=1)
        try:
            sample = poll(reader, identify(reader))
            self.assertEqual(sample["transport_mode"], "listen")
            self.assertEqual(sample["values"]["load_power_w"], 1600)
            self.assertEqual(self.emulator.host_transmissions, b"")
        finally:
            reader.close()

    def test_cli_read_auto_and_listen(self):
        for mode in ("auto", "listen"):
            result = subprocess.run([
                sys.executable, "-m", "solar_monitor", "read", "--port", self.emulator.path,
                "--mode", mode, "--listen-timeout", "1",
            ], capture_output=True, text=True, timeout=4)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(result.stdout)["transport_mode"], "listen")
        self.assertEqual(self.emulator.host_transmissions, b"")

    def test_cancel_interrupts_wait_for_missing_block(self):
        cancelled = threading.Event()

        def wait():
            try:
                self.reader.read_registers(40000, 1)
            except ReadCancelled:
                cancelled.set()

        thread = threading.Thread(target=wait)
        thread.start()
        time.sleep(0.05)
        self.reader.cancel()
        thread.join(timeout=1)
        self.assertFalse(thread.is_alive())
        self.assertTrue(cancelled.is_set())


class AutoFallbackTests(unittest.TestCase):
    def test_quiet_adapter_falls_back_to_active_polling(self):
        emulator = InverterEmulator()
        reader = AutoReader(emulator.path, probe_seconds=0.05, timeout=0.15)
        try:
            self.assertEqual(identify(reader)["machine_type"], 1800)
            self.assertEqual(reader.transport_mode, "poll")
            self.assertTrue(emulator.requests)
        finally:
            reader.close()
            emulator.close()

    def test_health_preserves_source_age(self):
        state = LiveState(stale_after=1)
        state.success({"timestamp": (datetime.now(timezone.utc) - timedelta(seconds=10)).isoformat()})
        snapshot = state.snapshot()
        self.assertFalse(snapshot["live"])
        self.assertGreaterEqual(snapshot["age_seconds"], 10)


if __name__ == "__main__":
    unittest.main()
