# SolarPowerMonitor Linux backend

This is the earlier Python implementation. The current backend is
[implemented in Rust](../rust/README.md); this directory is retained as a
reference and rollback option.

A headless, read-only implementation of the live telemetry backend from
SolarPowerMonitor 2.2.81, targeting your MUST **PV1800 PRO over USB**. It uses
the PH18/PV18 register map recovered from this directory's installer.

The software is tested against a Linux serial-port emulator and your USB-connected
PV1800 PRO. Its identity reports 5200 W, software 2.32.04 and protocol 1.04.14.
Live battery/grid/load readings have been retrieved; they have not yet been
compared with the inverter's display. See [recovery notes](docs/recovery.md) and
the [listen-mode hardware test results](docs/hardware-validation-listen.json).

## Run

From this `linux` directory, install once:

```sh
uv venv .venv
uv pip install --python .venv/bin/python -e .
```

Alternatively, use `python3 -m venv .venv` and
`.venv/bin/python -m pip install -e .` if Python's venv/pip packages are installed.

Connect the inverter's supplied USB data cable, then list the available ports:

```sh
.venv/bin/solar-monitor ports
ls -l /dev/serial/by-id/
```

Prefer the stable `/dev/serial/by-id/...` path. `/dev/ttyUSB0` also works if
that is your inverter's port. Read the identity first, then a live sample:

```sh
.venv/bin/solar-monitor identify --port /dev/ttyUSB0
.venv/bin/solar-monitor read --port /dev/ttyUSB0
```

The original program's defaults are **19200 baud, 8N1, slave address 4**;
flow control, DTR and RTS are disabled. Override with `--baud`, `--slave`,
and `--timeout` if your device is configured differently.

To run the live JSON API on this USB connection:

```sh
.venv/bin/solar-monitor serve --port /dev/ttyUSB0 --mode listen
```

The default `--mode auto` first listens for five seconds. If it sees existing
Modbus read requests, it uses listen mode; otherwise it switches to active
polling. This inverter's USB connection already carries complete identity and
status exchanges, so **listen mode is recommended here**. It sends no commands
and correlates the observed requests with their CRC-validated replies. A reply
containing 80 inverter words is sliced to the 79 words used by this decoder.

`--mode poll` forces active function-03 requests for a quiet adapter or an
independent RS485 link. Active polling alongside the existing USB exchanges
caused the earlier timeout warnings. `--listen-timeout 20` sets how long to wait
for a fresh observed block. Initial identification can take one device cycle.

In another terminal:

```sh
curl http://127.0.0.1:8080/api/live
curl http://127.0.0.1:8080/health
```

The API binds to localhost. `--http-port 8081` changes its port; `--interval 2`
changes the polling interval. Stop it with Ctrl+C. There is no authentication;
use a protected reverse proxy if you deliberately expose it beyond localhost
with `--host`.

## Output

`read` prints a single JSON sample. `/api/live` returns that sample in a status
envelope:

```json
{
  "live": true,
  "age_seconds": 0.2,
  "error": null,
  "sample": {
    "timestamp": "2026-12-09T12:00:00+00:00",
    "profile": "solarpowermonitor-2.2.81-ph18",
    "transport_mode": "listen",
    "identity": {},
    "values": {
      "battery_voltage_v": 51.2,
      "pv_voltage_v": 180.5,
      "solar_charge_current_a": 23.5,
      "solar_charge_power_w": 1200,
      "output_voltage_v": 230.1,
      "load_power_w": 1600,
      "grid_power_w": -350,
      "work_state": "OffGrid"
    },
    "original_values": {},
    "raw_registers": {}
  }
}
```

This example is illustrative; the real response includes more fields and all
100 raw words in the two live blocks. `original_values` retains the Windows
application's property names and scaling, including status and error bitmasks.
`values` provides commonly used readings with units in their names. Battery
current at register 25274 uses **1 A per count**, matching this installer;
solar charger current at 15207 uses **0.1 A per count**. Battery current's
positive direction is discharge in the original program.

A sample is published only after both live blocks have been received and
validated. Its timestamp represents the older of those two observations.
The blocks are collected sequentially, rather than as an instantaneous
hardware snapshot. Listen mode requires a new observed response for each
block before publishing another sample; an old cached block is not republished
with a new timestamp.
Communication failures return HTTP **503**, `live: false`, and an error. The
last successful sample may still be included, with its age, but is not marked
live. `/health` has the same status and freshness fields without the sample.
The service reconnects and rereads the identity after failures. Stalled
readings also become stale after the longer of three poll intervals or
three response timeouts plus one interval. For auto/listen mode, this threshold
also includes the listen timeout plus one interval when it is longer.

In listen mode, each response is associated with the address and count in its
preceding CRC-valid request. Orphan responses, mismatched lengths and expired
request/reply pairs are discarded. An intervening write or exception invalidates
an outstanding read correlation. Observed write frames are ignored; the listener
does not reproduce them. The source of the existing USB traffic is still unknown.

The identity check accepts numeric machine type 1800 and rejects the EP
branch. The original PH18 and protocol-10414 classes have identical definitions
for all 61 fields included here, so both are accepted.
It identifies a map family, not your exact hardware revision. No SOC estimate,
history database, cloud connection or device-setting commands are implemented.
Listen mode transmits nothing. Poll mode transmits only Modbus function
**03 (read holding registers)**.

## If USB does not work

- On this Ubuntu system, `cp210x` and `ch341` drivers are already installed.
  Check `lsusb` and `sudo dmesg --follow` while plugging in the cable.
- For `Permission denied`, check `ls -l /dev/ttyUSB0` and `id`. On Ubuntu,
  access is normally through the `dialout` group. Add your login user with
  `sudo usermod -aG dialout "$USER"`, then log out and in again.
- Close SolarPowerMonitor, terminal programs, or other services using this
  serial port. Only one process should poll the inverter.
- A timeout means no valid reply arrived with those settings. Confirm the
  USB data cable and selected port, then try `identify` using the baud rate
  and slave address configured for your device. There is no automatic scan.
- For the unexpected byte-count/function warnings on this USB connection,
  stop the old process and restart with `--mode listen`.
- If opening the port fails with `Input/output error` and the kernel reports
  CH340 control-transfer errors (`-71`), unplug/reconnect the USB cable. This
  occurred after the computer resumed during testing; reconnecting restored access.
- If `identify` works but `read` reports an unsupported map, retain its JSON
  and the model/firmware details so the decoder can be matched to that branch.
- Compare battery voltage, PV voltage, output voltage and load power with
  the inverter display before relying on further readings. Raw words are
  included to diagnose firmware differences.

## Tests and service deployment

```sh
.venv/bin/python -m unittest discover -s tests -v
```

The tests use real Linux pseudo-terminals and pySerial. They cover fragmented
responses, signed/scaled readings, exact request addresses, CRC corruption,
wrong slave/function/length, Modbus exceptions, truncated replies, timeouts,
reconnection, interleaved USB traffic, CLI output, and serial-to-HTTP freshness/recovery.
Listener tests also verify request/reply correlation, matching by register
address when reply lengths coincide, stale source timestamps, cancellation,
automatic mode selection, and zero backend transmissions on a streaming PTY.

[deploy/solar-monitor.service](deploy/solar-monitor.service) is an optional
systemd template. It has **not** been installed or enabled. For deployment,
copy this project into `/opt/solar-monitor`, create and install its venv there,
replace `USER` and the USB adapter path in the unit, then install the unit in
`/etc/systemd/system/` and enable it with `systemctl enable --now solar-monitor`.
Use `journalctl -u solar-monitor -f` for logs.
