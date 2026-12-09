# MUST Solar Bridge — Rust backend

The native Rust replacement for the Python live telemetry backend. It targets
the MUST PV1800 PRO over USB and embeds the same 61-field register map recovered
from SolarPowerMonitor 2.2.81. The compiled executable needs no Python runtime
or external register-map file.

## Build and run

From the repository directory:

```sh
cargo build --release --locked --manifest-path rust/Cargo.toml
rust/target/release/must-solar-bridge ports
rust/target/release/must-solar-bridge identify --port /dev/ttyUSB0 --mode listen
rust/target/release/must-solar-bridge read --port /dev/ttyUSB0 --mode listen
rust/target/release/must-solar-bridge serve --port /dev/ttyUSB0 --mode listen
```

The live API remains at `http://127.0.0.1:8080/api/live`; readiness/freshness is
available at `http://127.0.0.1:8080/health`. Only run one monitor on a serial port.
Use `/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0` for this adapter's stable path.

On Ubuntu, serial access normally requires membership in `dialout`:

```sh
sudo usermod -aG dialout "$USER"
```

Log out and back in after changing groups, or use the group explicitly:

```sh
sg dialout -c 'rust/target/release/must-solar-bridge serve --port /dev/ttyUSB0 --mode listen'
```

## Connection modes

- `--mode listen` is recommended for this USB connection. It receives existing
  Modbus request/reply exchanges and sends no commands. Each reply is matched
  to the preceding CRC-valid request's address, slave and word count. Existing
  write frames are ignored. The 80-word inverter response supplies the 79 words
  used by the original backend.
- `--mode auto` is the default. It watches for existing read requests for up
  to five seconds, selecting listen mode when requests are visible and polling
  when the connection is quiet.
- `--mode poll` sends only function-03 read requests. Use it for an independent
  serial link that needs polling. Active polling conflicted with the existing
  exchanges on this inverter's USB stream, so use listen mode here.

Defaults: 19200 baud, 8N1, slave 4, response timeout 2 seconds, listen timeout
20 seconds. Override with `--baud`, `--slave`, `--timeout`, `--listen-timeout`.
First identification may take one device cycle, approximately ten seconds.

`serve` also accepts `--host`, `--http-port`, and `--interval` (poll-mode period,
default five seconds). Listen mode keeps receiving and publishes when both
live blocks have new observations. Ctrl+C, SIGTERM and SIGHUP stop acquisition
and release the serial port. Interrupted or unplugged serial connections are
reopened automatically.

## JSON compatibility and freshness

`read` prints the original sample structure: `timestamp`, `transport_mode`,
`profile`, `identity`, `values`, `original_values`, and `raw_registers`.
The normalized value names, units, scales and signed interpretation match the
Python version. `timestamp` is RFC 3339 in UTC; the Rust serializer uses `Z`.

`GET /api/live` wraps that sample in `live`, `age_seconds`, `error`, and `sample`.
`GET /health` omits the sample. A fresh sample returns 200. Before the first
sample, after a failed read, or when a sample becomes stale, the API returns
503 and `live: false`. A previous sample can still be included for inspection.
Unknown paths return 404, and unsupported HTTP methods return 405.

Freshness is measured from the older of the two block observations using a
monotonic clock. Reusing an old block cannot create a new sample timestamp.
The stale threshold is the maximum of three poll periods and three response
timeouts plus one period; auto/listen mode also includes the listen timeout
plus one period. HTTP responses use `Cache-Control: no-store`.

The API binds to localhost and has no authentication. Protect it with a reverse
proxy if deliberately exposing it with `--host`.

## Validation

```sh
cargo test --locked --manifest-path rust/Cargo.toml
cargo clippy --locked --manifest-path rust/Cargo.toml --all-targets -- -D warnings
cargo fmt --manifest-path rust/Cargo.toml -- --check
```

Tests cover CRC framing, fragmented and unsolicited traffic, request/reply
address correlation, signed/scaled values, unsupported models, real Linux PTY
reads, zero listen-mode transmissions, automatic mode selection, active reads,
bad frames, reconnection, the actual CLI/HTTP server, readiness, stale data,
exclusive port ownership, retry backoff for missing devices, and SIGTERM
shutdown. A saved Python hardware sample is checked field-for-field
against the Rust decoder, including all 61 original values and device identity.
The suite contains 17 tests, all implemented in Rust.

See the [validation summary](../docs/validation.md) for test results and hardware coverage.
Machine-specific raw captures and runtime logs are kept locally and excluded from Git.

The map provenance and Windows installer extraction notes remain in
[the recovery document](../linux/docs/recovery.md). The Python implementation
is retained under `linux/` as a reference and rollback option.

## Service deployment

[deploy/must-solar-bridge.service](deploy/must-solar-bridge.service) is an optional
systemd unit template. Copy the release executable to
`/opt/must-solar-bridge/must-solar-bridge`, replace `USER` and the adapter ID in the unit,
then install/enable it through systemd. The template does not install itself.

For CH340 `Input/output error` failures accompanied by kernel USB error `-71`,
reconnect the USB cable. For permission errors, check group membership and
restart the shell after adding `dialout`. For unexpected Modbus frames, confirm
that the running command uses `--mode listen` on this USB connection.
