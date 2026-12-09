"""Read complete Modbus exchanges already present on the inverter USB stream."""

from dataclasses import dataclass
from datetime import datetime, timezone
import logging
import time

from .modbus import ProtocolError, ReadCancelled, Reader, crc16


@dataclass
class ObservedBlock:
    address: int
    values: list[int]
    sequence: int
    monotonic_time: float
    received_at: datetime


class ExchangeDecoder:
    """Correlate CRC-valid requests and replies; never infer addresses from length."""

    def __init__(self, slave=4, response_timeout=2.0):
        self.slave = slave
        self.response_timeout = response_timeout
        self.buffer = bytearray()
        self.pending = None
        self.blocks = {}
        self.sequence = 0
        self.valid_frames = 0
        self.read_requests = 0

    def _accept(self, message, kind):
        self.valid_frames += 1
        now = time.monotonic()
        function = message[1]
        if function == 3 and kind == "request":
            address = int.from_bytes(message[2:4], "big")
            count = int.from_bytes(message[4:6], "big")
            self.pending = address, count, now
            self.read_requests += 1
        elif function == 3:
            pending, self.pending = self.pending, None
            if pending is None:
                return
            address, count, sent_at = pending
            if message[2] != count * 2 or now - sent_at > self.response_timeout:
                return
            self.sequence += 1
            values = [int.from_bytes(message[i:i + 2], "big") for i in range(3, len(message) - 2, 2)]
            self.blocks[address, count] = ObservedBlock(
                address, values, self.sequence, now, datetime.now(timezone.utc),
            )
        else:
            # Writes/exceptions invalidate any outstanding read correlation.
            # They are observed only; this module never transmits commands.
            self.pending = None

    def feed(self, data):
        self.buffer.extend(data)
        offset = 0
        keep = None
        while offset + 2 <= len(self.buffer):
            if self.buffer[offset] != self.slave:
                offset += 1
                continue
            available = len(self.buffer) - offset
            function = self.buffer[offset + 1]
            candidates = []
            if function == 3:
                candidates.append((8, "request"))
                if available >= 3:
                    size = self.buffer[offset + 2]
                    if 2 <= size <= 250 and size % 2 == 0:
                        candidates.append((size + 5, "response"))
            elif function == 16:
                candidates.append((8, "acknowledgement"))
                if available >= 7:
                    count = int.from_bytes(self.buffer[offset + 4:offset + 6], "big")
                    byte_count = self.buffer[offset + 6]
                    if 1 <= count <= 123 and byte_count == count * 2:
                        candidates.append((9 + byte_count, "write"))
            elif function == 6:
                candidates.append((8, "write"))
            elif function in (0x83, 0x86, 0x90):
                candidates.append((5, "exception"))
            accepted = False
            for size, kind in candidates:
                if available < size:
                    continue
                message = bytes(self.buffer[offset:offset + size])
                if crc16(message) != 0:
                    continue
                if kind == "request":
                    address = int.from_bytes(message[2:4], "big")
                    count = int.from_bytes(message[4:6], "big")
                    if not 1 <= count <= 125 or address + count > 65536:
                        continue
                self._accept(message, kind)
                del self.buffer[:offset + size]
                offset, keep, accepted = 0, None, True
                break
            if not accepted:
                if any(size > available for size, _ in candidates):
                    keep = offset if keep is None else keep
                offset += 1
        discard = keep if keep is not None else max(0, len(self.buffer) - 1)
        del self.buffer[:discard]
        if len(self.buffer) > 260:
            del self.buffer[:-260]


class PassiveReader(Reader):
    transport_mode = "listen"

    def __init__(self, *args, cycle_timeout=20.0, **kwargs):
        super().__init__(*args, **kwargs)
        self.cycle_timeout = cycle_timeout
        self.decoder = ExchangeDecoder(self.slave, self.timeout)
        self.delivered = {}
        self.last_read_at = None

    def close(self):
        super().close()
        self.decoder = ExchangeDecoder(self.slave, self.timeout)
        self.delivered.clear()

    def receive(self, deadline):
        self._check_cancelled()
        self.open()
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return
        self.connection.timeout = min(0.1, remaining)
        data = self.connection.read(max(1, min(self.connection.in_waiting, 256)))
        self.decoder.feed(data)

    def read_registers(self, address, count):
        if not 1 <= count <= 125 or not 0 <= address <= 65536 - count:
            raise ValueError("invalid register address or count")
        self.open()
        deadline = time.monotonic() + self.cycle_timeout
        while time.monotonic() < deadline:
            self._check_cancelled()
            previous = self.delivered.get((address, count), 0)
            blocks = [block for block in self.decoder.blocks.values()
                      if block.address <= address
                      and address + count <= block.address + len(block.values)
                      and block.sequence > previous
                      and time.monotonic() - block.monotonic_time <= self.cycle_timeout]
            if blocks:
                block = max(blocks, key=lambda item: item.sequence)
                self.delivered[address, count] = block.sequence
                self.last_read_at = block.received_at
                start = address - block.address
                return block.values[start:start + count]
            self.receive(deadline)
        raise ProtocolError(
            f"No fresh observed request/reply for registers {address}..{address + count - 1} "
            f"within {self.cycle_timeout:g}s (listen mode sends no requests)"
        )


class AutoReader:
    """Listen when an existing master is visible; otherwise use active reads."""

    def __init__(self, *args, probe_seconds=5.0, cycle_timeout=20.0, **kwargs):
        self.args, self.kwargs = args, kwargs
        self.probe_seconds = probe_seconds
        self.cycle_timeout = cycle_timeout
        self.selected = None
        self.probing = None
        self.cancelled = False
        Reader(*self.args, **self.kwargs)  # Validate configuration before starting a worker.

    def cancel(self):
        self.cancelled = True
        for reader in (self.selected, self.probing):
            if reader is not None:
                reader.cancel()

    @property
    def last_read_at(self):
        return getattr(self.selected, "last_read_at", None)

    @property
    def transport_mode(self):
        return getattr(self.selected, "transport_mode", "poll")

    def _select(self):
        if self.cancelled:
            raise ReadCancelled()
        listener = PassiveReader(*self.args, cycle_timeout=self.cycle_timeout, **self.kwargs)
        self.probing = listener
        try:
            deadline = time.monotonic() + self.probe_seconds
            while time.monotonic() < deadline:
                listener.receive(deadline)
                if listener.decoder.read_requests:
                    self.selected = listener
                    self.probing = None
                    logging.info("Existing Modbus requests detected; using listen mode without transmitting")
                    return
        except BaseException:
            listener.close()
            self.probing = None
            raise
        listener.close()
        self.probing = None
        if self.cancelled:
            raise ReadCancelled()
        self.selected = Reader(*self.args, **self.kwargs)
        logging.info("No existing Modbus requests detected; using poll mode")

    def read_registers(self, address, count):
        if self.cancelled:
            raise ReadCancelled()
        if self.selected is None:
            self._select()
        if self.cancelled:
            self.selected.cancel()
            raise ReadCancelled()
        return self.selected.read_registers(address, count)

    def close(self):
        if self.probing is not None:
            self.probing.close()
            self.probing = None
        if self.selected is not None:
            self.selected.close()
            self.selected = None
