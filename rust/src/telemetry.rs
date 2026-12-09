use crate::{
    protocol::Observation,
    reader::{ReadError, Registers, Result},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, sync::OnceLock, time::Instant};

pub const PROFILE: &str = "solarpowermonitor-2.2.81-ph18";
pub const BLOCKS: [(u16, u16); 2] = [(15201, 21), (25201, 79)];
const STATES: [&str; 7] = [
    "PowerOn",
    "SelfTest",
    "OffGrid",
    "Grid-Tie",
    "ByPass",
    "Stop",
    "Grid charging",
];

#[derive(Deserialize)]
struct Field {
    address: u16,
    scale: f64,
    signed: bool,
    original_name: String,
}
fn fields() -> &'static [Field] {
    static FIELDS: OnceLock<Vec<Field>> = OnceLock::new();
    FIELDS.get_or_init(|| {
        serde_json::from_str(include_str!("../resources/registers.json"))
            .expect("embedded register map is valid")
    })
}

const NAMES: [(&str, &str); 28] = [
    ("BatteryVoltage", "battery_voltage_v"),
    ("InverterVoltage", "output_voltage_v"),
    ("GridVoltage", "grid_voltage_v"),
    ("BusVoltage", "bus_voltage_v"),
    ("InverterCurrent", "output_current_a"),
    ("GridCurrent", "grid_current_a"),
    ("LoadCurrent", "load_current_a"),
    ("PInverter", "inverter_power_w"),
    ("PGrid", "grid_power_w"),
    ("PLoad", "load_power_w"),
    ("LoadPercent", "load_percent"),
    ("Sload", "load_apparent_power_va"),
    ("InverterFrequency", "output_frequency_hz"),
    ("GridFrequency", "grid_frequency_hz"),
    ("AcRadiatorTemp", "inverter_temperature_c"),
    ("TransformerTemp", "transformer_temperature_c"),
    ("DcRadiatorTemp", "dc_temperature_c"),
    ("BattPower", "battery_power_w"),
    ("BattCurrent", "battery_current_a"),
    ("PvVoltage", "pv_voltage_v"),
    ("ChrBatteryVoltage", "charger_battery_voltage_v"),
    ("ChargerCurrent", "solar_charge_current_a"),
    ("ChargerPower", "solar_charge_power_w"),
    ("RadiatorTemp", "charger_temperature_c"),
    ("ExternalTemp", "external_temperature_c"),
    ("RatedPowerW", "rated_power_w"),
    ("RatedPower", "rated_apparent_power_va"),
    ("WorkStateNo", "work_state_code"),
];

#[derive(Clone, Debug, Serialize)]
pub struct Identity {
    pub machine_prefix: String,
    pub machine_type: u16,
    pub serial_words: [u16; 2],
    pub hardware_version_raw: u16,
    pub software_version_raw: u16,
    pub protocol_version_raw: u16,
    pub raw_registers: BTreeMap<String, u16>,
}

pub fn identity_from_words(words: &[u16]) -> Result<Identity> {
    if words.len() < 7 {
        return Err(ReadError::Other("Incomplete identity response".into()));
    }
    let prefix = words[0]
        .to_be_bytes()
        .into_iter()
        .map(|b| {
            if b.is_ascii() {
                char::from(b)
            } else {
                '\u{fffd}'
            }
        })
        .collect();
    Ok(Identity {
        machine_prefix: prefix,
        machine_type: words[1],
        serial_words: [words[2], words[3]],
        hardware_version_raw: words[4],
        software_version_raw: words[5],
        protocol_version_raw: words[6],
        raw_registers: words[..7]
            .iter()
            .enumerate()
            .map(|(i, &v)| ((20000 + i).to_string(), v))
            .collect(),
    })
}

pub fn identify(reader: &mut impl Registers) -> Result<Identity> {
    identity_from_words(&reader.read_registers(20000, 7)?.values)
}

pub fn check_identity(identity: &Identity) -> Result<()> {
    if identity.machine_type != 1800 || identity.machine_prefix.eq_ignore_ascii_case("ep") {
        return Err(ReadError::Other("Device is outside the recovered PH18/PV18 profile. Use identify and check the model label.".into()));
    }
    Ok(())
}

pub fn decode(registers: &BTreeMap<u16, u16>) -> Result<(Map<String, Value>, Map<String, Value>)> {
    let mut original = Map::new();
    for field in fields() {
        let raw = *registers
            .get(&field.address)
            .ok_or_else(|| ReadError::Other(format!("Missing register {}", field.address)))?;
        let value = if field.signed {
            f64::from(raw as i16)
        } else {
            f64::from(raw)
        };
        let scaled = (value * field.scale * 1_000_000.0).round() / 1_000_000.0;
        let number = if scaled.fract() == 0.0 {
            json!(scaled as i64)
        } else {
            json!(scaled)
        };
        original.insert(field.original_name.clone(), number);
    }
    let mut values = Map::new();
    for (name, public) in NAMES {
        values.insert(public.into(), original[name].clone());
    }
    let state = original["WorkStateNo"].as_i64().expect("state is integer");
    values.insert(
        "work_state".into(),
        json!(
            usize::try_from(state)
                .ok()
                .and_then(|i| STATES.get(i))
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("Unknown ({state})"))
        ),
    );
    Ok((values, original))
}

#[derive(Clone, Debug, Serialize)]
pub struct Sample {
    pub timestamp: DateTime<Utc>,
    pub transport_mode: String,
    pub profile: &'static str,
    pub identity: Identity,
    pub values: Map<String, Value>,
    pub original_values: Map<String, Value>,
    pub raw_registers: BTreeMap<String, u16>,
    #[serde(skip)]
    pub observed: Instant,
}

pub fn poll(reader: &mut impl Registers, identity: &Identity) -> Result<Sample> {
    let mut raw = BTreeMap::new();
    let mut observed: Option<Observation> = None;
    for (start, count) in BLOCKS {
        let reading = reader.read_registers(start, count)?;
        if reading.values.len() != usize::from(count) {
            return Err(ReadError::Other("Incomplete live block".into()));
        }
        if observed.is_none_or(|old| reading.observed.instant < old.instant) {
            observed = Some(reading.observed);
        }
        raw.extend(
            reading
                .values
                .into_iter()
                .enumerate()
                .map(|(i, v)| (start + i as u16, v)),
        );
    }
    let (values, original_values) = decode(&raw)?;
    let observed = observed.expect("two live blocks collected");
    Ok(Sample {
        timestamp: observed.wall,
        observed: observed.instant,
        transport_mode: reader.mode().as_str().into(),
        profile: PROFILE,
        identity: identity.clone(),
        values,
        original_values,
        raw_registers: raw.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_scaled_fields_and_unknown_state() {
        let mut raw: BTreeMap<u16, u16> = BLOCKS
            .into_iter()
            .flat_map(|(a, n)| (a..a + n).map(|a| (a, 0)))
            .collect();
        raw.extend([
            (25205, 533),
            (15207, 235),
            (25214, (-350i16) as u16),
            (25274, (-12i16) as u16),
            (25225, 5001),
            (25201, 99),
        ]);
        let (v, original) = decode(&raw).unwrap();
        assert_eq!(v["battery_voltage_v"], 53.3);
        assert_eq!(v["solar_charge_current_a"], 23.5);
        assert_eq!(v["grid_power_w"], -350);
        assert_eq!(v["battery_current_a"], -12);
        assert_eq!(v["output_frequency_hz"], 50.01);
        assert_eq!(v["work_state"], "Unknown (99)");
        assert_eq!(original.len(), 61);
        raw.remove(&25205);
        assert!(decode(&raw).is_err());
    }
    #[test]
    fn identity_checks_keep_supported_10414_branch() {
        let mut id =
            identity_from_words(&[0x5056, 1800, 65535, 65535, 10101, 23204, 10414]).unwrap();
        check_identity(&id).unwrap();
        id.machine_prefix = "EP".into();
        assert!(check_identity(&id).is_err());
        id.machine_prefix = "PV".into();
        id.machine_type = 3500;
        assert!(check_identity(&id).is_err());
        assert!(identity_from_words(&[0]).is_err());
    }
}
