"""Modbus RTU function 03 only. Addresses are sent exactly as stored in the app."""

import struct
import time
from datetime import datetime, timezone

import serial


class ProtocolError(Exception):
    pass


class ReadCancelled(Exception):
    pass


def crc16(data: bytes) -> int:
    crc = 0xFFFF
    for byte in data:
        crc ^= byte
        for _ in range(8):
            crc = (crc >> 1) ^ (0xA001 if crc & 1 else 0)
    return crc


def frame(payload: bytes) -> bytes:
    return payload + struct.pack("<H", crc16(payload))


class Reader:
    transport_mode = "poll"

    def __init__(self, port: str, baudrate=19200, slave=4, timeout=2.0, gap=0.2):
        if not 1 <= slave <= 247:
            raise ValueError("slave must be between 1 and 247")
        if baudrate <= 0 or timeout <= 0 or gap < 0:
            raise ValueError("baudrate/timeout must be positive and gap nonnegative")
        self.port = port
        self.baudrate = baudrate
        self.slave = slave
        self.timeout = timeout
        self.gap = max(gap, 3.5 * 11 / baudrate)
        self.connection = None
        self.last_transaction = 0.0
        self.last_read_at = None
        self.cancelled = False

    def cancel(self):
        self.cancelled = True
        if self.connection is not None:
            try:
                self.connection.cancel_read()
            except (serial.SerialException, OSError):
                pass

    def _check_cancelled(self):
        if self.cancelled:
            raise ReadCancelled()

    def open(self):
        if self.connection is None:
            connection = serial.Serial(
                port=None, baudrate=self.baudrate, timeout=self.timeout,
                write_timeout=self.timeout, exclusive=True,
            )
            connection.dtr = False
            connection.rts = False
            connection.port = self.port
            connection.open()
            self.connection = connection

    def close(self):
        if self.connection is not None:
            self.connection.close()
            self.connection = None

    def _wait_for_quiet(self):
        # Opening the USB adapter may expose a frame already in progress.
        # Drain it and wait for a quiet interval before sending a request.
        deadline = time.monotonic() + self.timeout
        while time.monotonic() < deadline:
            self._check_cancelled()
            self.connection.timeout = min(0.05, max(0.001, deadline - time.monotonic()))
            if not self.connection.read(256):
                return
        raise ProtocolError("USB stream did not become quiet before request")

    def _read_response(self, address, count, deadline):
        # The physical USB stream can contain echoed requests and unrelated
        # traffic. Search for a complete, CRC-valid response for this slave,
        # function and count instead of assuming the first byte starts it.
        data = bytearray()
        problem = None
        checked_header = False
        expected_size = count * 2 + 5
        while time.monotonic() < deadline:
            self._check_cancelled()
            self.connection.timeout = max(0.001, deadline - time.monotonic())
            chunk = self.connection.read(max(1, min(self.connection.in_waiting, 256)))
            if not chunk:
                break
            data.extend(chunk)
            if not checked_header and len(data) >= 3:
                checked_header = True
                if data[0] != self.slave:
                    problem = f"Unexpected slave address {data[0]}"
                elif data[1] not in (3, 0x83):
                    problem = f"Unexpected function {data[1]:02x}"
                elif data[1] == 3 and data[2] != count * 2:
                    problem = f"Unexpected byte count {data[2]} (expected {count * 2})"
            for start in range(max(0, len(data) - 4)):
                if data[start] != self.slave or data[start + 1] not in (3, 0x83):
                    continue
                exception = data[start + 1] == 0x83
                if not exception and data[start + 2] != count * 2:
                    continue
                size = 5 if exception else expected_size
                if len(data) - start < size:
                    continue
                candidate = bytes(data[start:start + size])
                if crc16(candidate) != 0:
                    problem = "Response CRC mismatch"
                    continue
                if exception:
                    raise ProtocolError(f"Modbus exception 0x{candidate[2]:02x} at register {address}")
                return candidate
            # Keep enough bytes for any partial Modbus response; bound memory
            # even if the adapter continuously produces unrelated traffic.
            if len(data) > 512:
                del data[:-260]
        detail = f": {problem}" if problem else ""
        raise ProtocolError(f"Response timeout without a valid frame{detail}")

    def read_registers(self, address: int, count: int) -> list[int]:
        if not 1 <= count <= 125 or not 0 <= address <= 65536 - count:
            raise ValueError("invalid register address or count")
        self._check_cancelled()
        self.open()
        time.sleep(max(0, self.last_transaction + self.gap - time.monotonic()))
        try:
            self._wait_for_quiet()
            self._check_cancelled()
            request = frame(struct.pack(">BBHH", self.slave, 3, address, count))
            if self.connection.write(request) != len(request):
                raise ProtocolError("Incomplete serial write")
            deadline = time.monotonic() + self.timeout
            response = self._read_response(address, count, deadline)
            self.last_read_at = datetime.now(timezone.utc)
            return list(struct.unpack(f">{count}H", response[3:-2]))
        except (ProtocolError, serial.SerialException, OSError):
            # Discard the connection after a failed transaction; never reuse partial data.
            self.close()
            raise
        finally:
            self.last_transaction = time.monotonic()
