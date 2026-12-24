//! Normalize the model/relay envelope before either chat or Pi requests device consent.
//! The desktop receives only the fields for the chosen operation.
use super::{desktop_actions, system_copy, DESKTOP_ACTION};
use crate::permissions::Capability;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

pub(super) const RECORD: &str = "portal_record";
const COORDINATES: [&str; 2] = ["xPercent", "yPercent"];
const MAX_PERCENT: u64 = 99;
pub(super) const INVALID: &str = "Invalid device arguments";

fn selector(tool: &str) -> &'static str {
    match tool {
        RECORD | system_copy::TOOL => "source",
        _ => "action",
    }
}

// The advertised schema is the union of the enabled actions. Required values
// depend on the selected action, not on the number of keys sent by a model.
fn fields(tool: &str, choice: &str) -> &'static [&'static str] {
    match (tool, choice) {
        (DESKTOP_ACTION, "clickEditor") => &COORDINATES,
        (DESKTOP_ACTION, "typeText") => &["text"],
        (DESKTOP_ACTION, "contactEmail" | "pickPhoto") => &["permissionOnly"],
        (system_copy::TOOL, "screenCapture") => &[],
        (system_copy::TOOL, _) => &["permissionOnly"],
        _ => &[],
    }
}

pub(super) fn schema(tool: &str, choices: Value) -> Value {
    let key = selector(tool);
    let mut props = json!({
        (key): {"type":"string"},
        "place": {"type":"string","description":"Reserved for routing. Omit from tool arguments."}
    });
    if let Some(options) = choices.as_array() {
        for option in options.iter().filter_map(Value::as_str) {
            for &field in fields(tool, option) {
                props[field] = match field {
                    "permissionOnly" => json!({"type":"boolean"}),
                    "text" => json!({"type":"string","description":"Only for typeText. Omit for other actions."}),
                    // Pi would coerce null to 0 for a plain integer schema.
                    _ => json!({"type":["integer","null"],"minimum":0,"maximum":MAX_PERCENT,
                        "description":"Only for clickEditor. Omit for other actions."}),
                };
            }
        }
        props[key]["enum"] = choices;
    }
    json!({"type":"object", "properties":props, "required":[key], "additionalProperties":false})
}

pub(super) fn normalize(tool: &str, mut args: Value, portal: &str) -> Result<(Capability, Value)> {
    let key = selector(tool);
    let map = args.as_object_mut().context(INVALID)?;
    // A relay may retain its routing label. It cannot select a different device.
    if let Some(place) = map.remove("place") {
        ensure!(
            place.is_null() || place == "" || place == portal,
            "{INVALID}: place"
        );
    }
    let choice = map.get(key).and_then(Value::as_str).context(INVALID)?;
    let expected = fields(tool, choice);
    let capability = match tool {
        DESKTOP_ACTION => {
            desktop_actions()
                .iter()
                .find(|(name, _)| *name == choice)
                .context("Invalid device arguments: action")?
                .1
        }
        RECORD => match choice {
            "microphone" => Capability::Microphone,
            "camera" => Capability::Camera,
            _ => anyhow::bail!("{INVALID}: source"),
        },
        system_copy::TOOL => system_copy::source(&map[key])?,
        _ => anyhow::bail!("{INVALID}: tool"),
    };
    // Only discard unused placeholders from this tool's optional parameters.
    // Zero is a real coordinate. Unknown fields (including paths and handles)
    // and conflicting, populated parameters must never be silently discarded.
    map.retain(|name, value| {
        let name = name.as_str();
        if expected.contains(&name) {
            return name != "permissionOnly" || !value.is_null();
        }
        let optional = match name {
            "text" => tool == DESKTOP_ACTION,
            "permissionOnly" => matches!(tool, DESKTOP_ACTION | system_copy::TOOL),
            _ => tool == DESKTOP_ACTION && COORDINATES.contains(&name),
        };
        !(optional && (value.is_null() || value == "" || (name == "permissionOnly" && value == false)))
    });
    ensure!(
        map.keys().all(|k| k == key || expected.contains(&k.as_str())),
        "{INVALID}: unexpected field"
    );
    for &field in expected {
        let value = &args[field];
        let valid = match field {
            "permissionOnly" => value.is_null() || value.is_boolean(),
            "text" => value.as_str().is_some_and(|s| {
                !s.trim().is_empty() && !s.chars().any(char::is_control)
            }),
            _ => value.as_u64().is_some_and(|n| n <= MAX_PERCENT),
        };
        ensure!(valid, "{INVALID}: {field}");
    }
    Ok((capability, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_device_tools_accept_only_the_local_route() {
        for (tool, raw, clean) in [
            (
                RECORD,
                json!({"source":"microphone"}),
                json!({"source":"microphone"}),
            ),
            (
                system_copy::TOOL,
                json!({"source":"notes","permissionOnly":true}),
                json!({"source":"notes","permissionOnly":true}),
            ),
        ] {
            let mut request = raw;
            request["place"] = json!("local");
            assert_eq!(normalize(tool, request.clone(), "local").unwrap().1, clean);
            assert!(normalize(tool, request.clone(), "other").is_err());
            request["path"] = Value::Null;
            assert!(normalize(tool, request, "local").is_err());
        }
    }

    #[test]
    fn invalid_requests_cannot_select_an_additional_effect() {
        for (tool, args) in [
            ("portal_clipboard", json!({"action":"paste"})),
            ("portal_clipboard", json!({"action":"copy","text":"sample"})),
            (RECORD, json!({"source":"camera","audio":true})),
            (RECORD, json!({"source":"clipboard"})),
            (
                system_copy::TOOL,
                json!({"source":"screenCapture","permissionOnly":true}),
            ),
            (
                system_copy::TOOL,
                json!({"source":"notes","permissionOnly":"true"}),
            ),
        ] {
            assert!(normalize(tool, args, "local").is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn empty_optional_fields_never_supply_required_values() {
        let point = json!({"action":"clickEditor","xPercent":0,"yPercent":99});
        let mut request = point.clone();
        request["text"] = Value::Null;
        assert_eq!(
            normalize(DESKTOP_ACTION, request.clone(), "local").unwrap().1,
            point
        );
        for invalid in [
            json!(null),
            json!(""),
            json!(-1),
            json!(0.5),
            json!(100),
            json!("50"),
        ] {
            request["yPercent"] = invalid;
            assert!(normalize(DESKTOP_ACTION, request.clone(), "local").is_err());
        }
        for invalid in [
            json!({"action":"typeText","text":"  "}),
            json!({"action":"typeText","text":"a\nb"}),
            json!({"action":"typeText","text":"abc","xPercent":0}),
            json!({"action":"captureDesktop","handle":null}),
            json!({"action":"captureWindow","permissionOnly":true}),
        ] {
            assert!(normalize(DESKTOP_ACTION, invalid, "local").is_err());
        }
    }
}
