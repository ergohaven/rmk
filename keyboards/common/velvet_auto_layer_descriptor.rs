//! Build-time descriptor fields common to both Velvet hosts.

const TIMEOUTS_MS: [u32; 20] = include!("velvet_auto_layer_timeouts.in");

pub(crate) fn apply(definition: &mut json::JsonValue) {
    let auto = definition["settings"]
        .members_mut()
        .find(|group| group["name"] == "Auto layer")
        .expect("Velvet auto-layer owner");
    let timeout = auto["fields"]
        .members_mut()
        .find(|field| field["qsid"].as_u16() == Some(324))
        .expect("Velvet timeout owner");
    timeout["variants"] = TIMEOUTS_MS
        .iter()
        .map(|ms| format!("{ms} ms"))
        .collect::<Vec<_>>()
        .into();
    auto["fields"]
        .push(json::object! {
            "type": "integer", "title": "Auto layer threshold", "qsid": 339,
            "width": 1, "min": 0, "max": 100
        })
        .unwrap();
    auto["fields"]
        .push(json::object! {
            "type": "boolean", "title": "Auto layer deactivate on key", "qsid": 335, "bit": 0
        })
        .unwrap();
}
