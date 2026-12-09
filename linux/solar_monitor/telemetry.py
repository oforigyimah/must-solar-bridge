import json
from datetime import datetime, timezone
from importlib.resources import files

from .modbus import ProtocolError


FIELDS = json.loads(files("solar_monitor").joinpath("registers.json").read_text())
PROFILE = "solarpowermonitor-2.2.81-ph18"
BLOCKS = ((15201, 21), (25201, 79))
STATES = ("PowerOn", "SelfTest", "OffGrid", "Grid-Tie", "ByPass", "Stop", "Grid charging")

# Public names include units. Other recovered fields remain available under original_values.
NAMES = {
    "BatteryVoltage": "battery_voltage_v", "InverterVoltage": "output_voltage_v",
    "GridVoltage": "grid_voltage_v", "BusVoltage": "bus_voltage_v",
    "InverterCurrent": "output_current_a", "GridCurrent": "grid_current_a",
    "LoadCurrent": "load_current_a", "PInverter": "inverter_power_w",
    "PGrid": "grid_power_w", "PLoad": "load_power_w", "LoadPercent": "load_percent",
    "Sload": "load_apparent_power_va", "InverterFrequency": "output_frequency_hz",
    "GridFrequency": "grid_frequency_hz", "AcRadiatorTemp": "inverter_temperature_c",
    "TransformerTemp": "transformer_temperature_c", "DcRadiatorTemp": "dc_temperature_c",
    "BattPower": "battery_power_w", "BattCurrent": "battery_current_a",
    "PvVoltage": "pv_voltage_v", "ChrBatteryVoltage": "charger_battery_voltage_v",
    "ChargerCurrent": "solar_charge_current_a", "ChargerPower": "solar_charge_power_w",
    "RadiatorTemp": "charger_temperature_c", "ExternalTemp": "external_temperature_c",
    "RatedPowerW": "rated_power_w", "RatedPower": "rated_apparent_power_va",
}


def decode(registers):
    original = {}
    for field in FIELDS:
        address = field["address"]
        if address not in registers:
            raise ProtocolError(f"Missing register {address}")
        value = registers[address]
        if field["signed"] and value >= 0x8000:
            value -= 0x10000
        scaled = round(value * field["scale"], 6)
        original[field["original_name"]] = int(scaled) if scaled.is_integer() else scaled
    values = {public: original[name] for name, public in NAMES.items()}
    state = original["WorkStateNo"]
    values["work_state"] = STATES[state] if 0 <= state < len(STATES) else f"Unknown ({state})"
    values["work_state_code"] = state
    return values, original


def identify(reader):
    words = reader.read_registers(20000, 7)
    prefix = words[0].to_bytes(2, "big").decode("ascii", errors="replace")
    return {
        "machine_prefix": prefix, "machine_type": words[1],
        "serial_words": words[2:4], "hardware_version_raw": words[4],
        "software_version_raw": words[5], "protocol_version_raw": words[6],
        "raw_registers": {str(20000 + i): value for i, value in enumerate(words)},
    }


def poll(reader, identity):
    raw = {}
    observed_at = []
    for start, count in BLOCKS:
        raw.update(enumerate(reader.read_registers(start, count), start))
        observed_at.append(getattr(reader, "last_read_at", None) or datetime.now(timezone.utc))
    values, original = decode(raw)
    return {
        "timestamp": min(observed_at).isoformat(),
        "transport_mode": getattr(reader, "transport_mode", "poll"),
        "profile": PROFILE, "identity": identity, "values": values,
        "original_values": original,
        "raw_registers": {str(address): value for address, value in raw.items()},
    }


def check_identity(identity):
    # Ph1800M and Cdy10414M have identical definitions for all 61 included fields.
    if (identity["machine_type"] != 1800
            or identity["machine_prefix"].lower() == "ep"):
        raise ProtocolError(
            "Device is outside the recovered PH18/PV18 profile. "
            "Use the identify command and check the model label before choosing a map."
        )
