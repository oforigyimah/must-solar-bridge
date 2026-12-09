# Validation

MUST Solar Bridge was validated on a USB-connected MUST PV1800 PRO rated at
5200 W, using a CH340 adapter at 19200 baud, 8N1, Modbus slave address 4.
The inverter reported hardware 1.01.01, software 2.32.04, protocol 1.04.14.

## Automated checks

The Rust suite contains 17 tests covering:

- CRC vectors, fragmented frames and unsolicited traffic.
- Request/reply correlation by address, including replies with equal lengths.
- Rejection of orphan, expired, corrupt and mismatched replies.
- Signed values, scaling, missing fields and unsupported models.
- Linux serial-port reads, exclusive ownership and automatic mode selection.
- Zero host transmissions in listen mode and exact function-03 poll requests.
- CLI JSON output, invalid configuration and read-error recovery.
- HTTP startup, live data, loss/recovery, routing and SIGTERM.
- Retry backoff when the serial device is unavailable.
- Field-for-field comparison with an anonymized Python hardware sample.

`cargo test`, `cargo clippy --all-targets -- -D warnings`, and `cargo fmt --check`
are the required local checks. Tests use pseudo-terminals and need no inverter.

## Hardware evidence

A 65.18-second Rust API run in listen mode produced:

| Check | Result |
| --- | --- |
| Distinct fresh samples | 7 |
| API requests checked | 130 |
| Time to first live sample | 9.54 seconds |
| Read failures after startup | 0 |
| Warning log entries | 0 |
| Final health | Live |

Both live blocks were complete: 100 raw words and 61 decoded original fields.
Battery, grid, load, PV and temperature readings were retrieved. Comparison
against the inverter's physical display remains a separate verification step.
Other models and firmware revisions have not been hardware-validated here.

The USB stream on the tested device already carried identity/configuration
and live-status request/reply pairs. Adding active polling caused conflicts;
passive listening resolved the observed Modbus timeout warnings. The source
of those existing exchanges was not identified.

Detailed raw captures and machine-specific reports remain local and are
excluded from Git. The committed test fixture contains no local paths or
identifying device serial number.
