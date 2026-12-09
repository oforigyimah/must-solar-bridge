use must_solar_bridge::telemetry;
use serde_json::Value;
use std::collections::BTreeMap;

#[test]
fn rust_matches_the_python_hardware_sample_for_every_decoded_field() {
    let sample: Value =
        serde_json::from_str(include_str!("fixtures/python-live-sample.json")).unwrap();
    let raw: BTreeMap<u16, u16> = sample["raw_registers"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.parse().unwrap(), v.as_u64().unwrap() as u16))
        .collect();
    let (values, original) = telemetry::decode(&raw).unwrap();
    assert_eq!(Value::Object(values), sample["values"]);
    assert_eq!(Value::Object(original), sample["original_values"]);
    let words: Vec<u16> = (20000..20007)
        .map(|a| {
            sample["identity"]["raw_registers"][a.to_string()]
                .as_u64()
                .unwrap() as u16
        })
        .collect();
    let identity = telemetry::identity_from_words(&words).unwrap();
    assert_eq!(serde_json::to_value(identity).unwrap(), sample["identity"]);
}
