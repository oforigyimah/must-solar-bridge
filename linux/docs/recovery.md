# Recovery and protocol provenance

The input was the local `SolarPowerMonitor.exe`, version 2.2.81, shipped with
`CP210x_VCP_Win7_8.exe` and `CH341SER.EXE`. The Windows installer was never run.

## Recovering the payload

The executable is an Advanced Installer self-extractor ending in
`ADVINSTSFX`. Its footer contains UTF-16 payload names and their sizes and
offsets. The first 512 bytes of the MSI and CAB payloads are XORed with 0xFF.
Recovering those bytes reveals standard MSI and CAB signatures. The CAB
contains 92 application files, including managed assemblies and debug symbols.

To reproduce the extraction from this directory:

```sh
python3 tools/extract_installer.py ../SolarPowerMonitor.exe --output recovered --sevenzip /path/to/7z
```

Without `--sevenzip`, the script just recovers `msi.msi`, `msi1.cab` and a
SHA-256 manifest. Extraction uses neither Wine nor a Windows installation.

SHA-256 identifiers for the inspected files:

| File | SHA-256 |
| --- | --- |
| SolarPowerMonitor.exe | `846eebb8ff3d2a397c9e78c223cf933c32d15feab19b926b10a472de14651144` |
| msi.msi | `a4f9fe7714e8b7227362668234eab5f1747b41773fcd68b648b7ce90c7d17011` |
| msi1.cab | `e578de17ba558752d7c8f3de1e3306c74b12606191dace7ee7e66dfc47c97685` |
| Domin.dll | `c3d5ce33f85cbff284e4388a124a3e8e7c3d45e6fd4b84430b8bfdf0538c5fb3` |
| Infrastructure.dll | `a8b8fea06c2cc44a3853fe014bcf00cc41572e22e532e80c16a9b1358ddae67d` |
| SolarPowerMonitor.db3 | `8e7268d53ea6b6d73122fd0eaca8f539b897b6339a5e0a4c96004942d61ffc78` |

## What was recovered

ILSpy CLI 9.1.0.7988 with .NET SDK 8.0.428 was used to inspect `Domin.dll`,
`Infrastructure.dll` and `Services.dll`. The original GUI uses WPF/Prism;
the backend uses System.IO.Ports, Modbus RTU and SQLite/Entity Framework.

Relevant original classes:

- `Infrastructure.Concrete.ModbusReader`: sends slave, function 03, big-endian
  16-bit start address and count, then CRC16/Modbus low byte first. Register
  addresses are sent directly, without subtracting one.
- `Infrastructure.Concrete.ModbusDataHandler`: CRC polynomial 0xA001,
  seed 0xFFFF; register values are big-endian words.
- `Domin.Entities.Ph1800M`: per-property `Modbus(address, coefficient,
  signed)` attributes provide the included register map. Its work-state
  strings supply the work-state labels. The class also explicitly references
  PV1800 behavior.
- `Services.Concrete.DeviceSizer.DistinguishCdy`: chooses EP1800 when the
  prefix is `ep`, another model for protocol 10414, and PV3500 for machine
  type 3500. The remaining PH18 branch uses `Ph1800M`.
- `CommParams` and `InfoOfGetDatas` in `SolarPowerMonitor.db3`: protocol
  `Ph18Series` (enum 4) uses slave 4, 19200 baud, 8N1 and disabled handshake,
  DTR and RTS. Its live blocks are **15201/count 21** and **25201/count 79**.
  The Windows scan reads **20000/count 7**, which this port uses for identity.

`solar_monitor/registers.json` contains the 61 non-cumulative live fields
in those blocks, retaining each original property name, scale and signed flag.
It was generated from the `Ph1800M` attributes and compared with `Cdy10414M`;
all 61 names, addresses, scales and signed flags match, as do the work-state
labels and the polling blocks. Both 1800 variants are accepted. The cumulative counters are
kept as raw words only: this live-only port does not reproduce the old
program's questionable cumulative-counter expressions or overlapping address
mapping for accumulated buy/grid-charge energy.

Important mappings:

| Address | Original property | Scale |
| --- | --- | --- |
| 15205 | PvVoltage | 0.1 V |
| 15206 | ChrBatteryVoltage | 0.1 V |
| 15207 | ChargerCurrent | 0.1 A |
| 15208 | ChargerPower | 1 W |
| 25201 | WorkStateNo | enumeration |
| 25205 | BatteryVoltage | 0.1 V |
| 25206 | InverterVoltage | 0.1 V |
| 25207 | GridVoltage | 0.1 V |
| 25214 | PGrid | 1 W, signed |
| 25215 | PLoad | 1 W |
| 25225 | InverterFrequency | 0.01 Hz |
| 25226 | GridFrequency | 0.01 Hz |
| 25273 | BattPower | 1 W, signed |
| 25274 | BattCurrent | 1 A, signed |

This implementation uses the local binary as its protocol source. A secondary
cross-check was the public
[MUST Home Assistant register map](https://github.com/mukaschultze/ha-must-inverter/blob/master/custom_components/must_inverter/const.py),
which also maps battery current at 25274 in whole amps. Serial port behavior
was checked against the [pySerial API](https://pyserial.readthedocs.io/en/latest/pyserial_api.html).
No code from that integration is required at runtime.

## Validation boundary

The serial integration tests emulate these recovered registers; they prove
framing, decoding, command-line behavior and HTTP delivery on Linux.

The USB-connected PV1800 PRO was subsequently tested through the actual CH340
adapter (`1a86:7523`) at 19200 baud, slave 4. Its identity returned machine
prefix `PV`, numeric type 1800, hardware 10101, software 23204 and protocol
10414. Both serial words were 65535, so a unique serial number was not available.
Live reads reported 5200 W rated power and battery voltages from both the
inverter and solar-charger blocks. Comparing displayed units and values with
the inverter's front panel remains a separate verification step.

### USB listen mode

A 12-second capture made while the backend transmitted nothing contained
18 CRC-valid frames. These included read requests and matching replies for:

| Start | Count | Purpose |
| --- | --- | --- |
| 10000 | 9 | Charger identity |
| 20000 | 9 | Inverter identity |
| 10101 | 24 | Charger configuration |
| 20101 | 44 | Inverter configuration |
| 15201 | 21 | Live charger status |
| 25201 | 80 | Live inverter status |

Function-16 request/acknowledgement frames were also observed. No competing
local port holder was found, and the user confirmed only the USB cable was
attached. The origin of the existing exchanges remains unknown. The backend
does not reproduce any observed write commands.

The earlier active reader was adding requests alongside those exchanges,
leading to mismatched frames and timeouts. The USB listener now correlates
each complete CRC-valid reply with its preceding CRC-valid request, including
the actual start address. The 80-word inverter reply is sliced to the original
79-word live map. Orphan replies, expired requests, mismatched lengths and
intervening transactions do not populate the live cache. Repeated samples
require fresh observations of both live blocks. Sample timestamps use the
older block observation, and HTTP freshness retains that age.

`--mode auto` selects this listener when read requests are visible during its
initial five-second probe. `--mode listen` forces it and never transmits.
`--mode poll` retains function-03 polling for quiet, independent connections.
An unresponsive/missing stream still produces an explicit timeout rather than
an indefinitely refreshed cached sample.

The current [validation summary](../../docs/validation.md)
records a 65.25-second run of the default auto service: it selected listen mode,
published seven distinct live samples, served 129 API checks, and logged no
warnings or failures after startup. First live data was available after 8.53
seconds. Final health was live and SIGTERM shut down the service normally.
The unit/integration suite also checks zero backend transmissions on a
streaming pseudo-terminal, automatic polling fallback, cancellation, and
request/address correlation when replies have identical lengths.

The older local `hardware-validation.json` is retained as
evidence of the active-polling problem: nine live samples and five failed poll
cycles in 30 seconds. Smaller active reads did not eliminate the interference.
These earlier warnings motivated the listener implementation.

During development the computer also resumed with CH340 USB control-transfer
errors (`-71`) and port-open I/O errors. Unplugging/reconnecting the USB cable
restored the link before the successful listen-mode run. That USB transport
failure is separate from Modbus request/reply correlation.

Raw hardware captures and the original Windows executables are excluded from the public repository.
The extractor accepts an installer supplied locally by the user.
