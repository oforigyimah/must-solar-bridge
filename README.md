# MUST Solar Bridge

An independent Rust backend for reading live telemetry from MUST solar
inverters on Linux. Validated on a **MUST PV1800 PRO, 5.2 kW**, connected over
USB with a CH340 serial interface.

MUST Solar Bridge turns inverter registers into a local JSON API for battery,
solar, grid, load and temperature readings. It uses the PH18/PV18 register map
recovered from SolarPowerMonitor 2.2.81.

## Features

- Native Rust executable with an embedded register map.
- USB listen mode that receives existing Modbus exchanges without transmitting.
- Automatic mode detection and function-03 polling for quiet serial links.
- Live JSON API with explicit freshness, error and reconnect handling.
- 61 decoded original fields and 100 raw live-status registers per sample.
- CLI commands for listing ports, identifying an inverter, and reading a sample.

## Quick start

```sh
git clone https://github.com/oforigyimah/must-solar-bridge.git
cd must-solar-bridge
cargo build --release --locked --manifest-path rust/Cargo.toml

rust/target/release/must-solar-bridge ports
rust/target/release/must-solar-bridge serve --port /dev/ttyUSB0 --mode listen
```

Read the API in another terminal:

```sh
curl http://127.0.0.1:8080/api/live
curl http://127.0.0.1:8080/health
```

Prefer `/dev/serial/by-id/...` for a stable adapter path. On Ubuntu, serial
access normally requires the `dialout` group; log out and back in after adding
your user:

```sh
sudo usermod -aG dialout "$USER"
```

Run only one monitor on a serial port. The API defaults to localhost.

## Choosing a connection mode

The tested inverter's USB stream already carries complete identity and status
exchanges. **Use `--mode listen` for that connection**: it matches CRC-valid
replies to the preceding requests and sends no commands. First data may take
approximately one device cycle, around ten seconds.

The default `--mode auto` listens for existing requests before selecting listen
mode or active polling. Use `--mode poll` for an independent serial link that
requires requests. Polling transmits only Modbus function 03; device-setting
writes are not implemented.

Defaults are **19200 baud, 8N1, slave address 4**. The hardware-tested profile
is PV1800 PRO with protocol 1.04.14. Compatibility with other PH18/PV18 devices
must be verified against their firmware and display.

## API

`GET /api/live` returns `live`, `age_seconds`, `error`, and `sample`. A sample
includes device identity, readings with units in their names, original field
names, and raw registers. `GET /health` returns freshness without the sample.

Fresh data returns HTTP 200. Startup, failed reads and stale data return HTTP
503 with `live: false`. A cached sample can remain available for inspection
without being presented as live. No battery state-of-charge estimate is made.

## Development

```sh
cargo test --locked --manifest-path rust/Cargo.toml
cargo clippy --locked --manifest-path rust/Cargo.toml --all-targets -- -D warnings
cargo fmt --manifest-path rust/Cargo.toml -- --check
```

The 17 Rust tests cover protocol decoding, serial communication through Linux
pseudo-terminals, read-only behavior, HTTP delivery, failures, recovery and
shutdown. A hardware run produced seven fresh samples in 65 seconds with no
warnings or errors. See the [validation summary](docs/validation.md).

## Documentation

- [Rust CLI, API and deployment guide](rust/README.md)
- [Systemd service template](rust/deploy/must-solar-bridge.service)
- [Protocol recovery notes](linux/docs/recovery.md)
- [Earlier Python reference implementation](linux/README.md)

The Windows installers, extracted vendor binaries, build artifacts and local
runtime captures are excluded from this repository. The Python version is
retained as a reference; the current backend is implemented in Rust.
