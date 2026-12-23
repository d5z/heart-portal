//! One published capability per tool. The desktop IPC verbs remain private.
use super::{
    desktop_actions,
    device_args::{self, RECORD},
    system_copy, ToolInfo, DESKTOP_ACTION,
};
use crate::permissions::Capability::{self, *};
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(super) struct Route {
    pub name: &'static str,
    pub wire: &'static str,
    pub capability: Capability,
    description: &'static str,
}

const fn route(
    name: &'static str,
    wire: &'static str,
    capability: Capability,
    description: &'static str,
) -> Route {
    Route {
        name,
        wire,
        capability,
        description,
    }
}

const ROUTES: &[Route] = &[
    route("portal_input_control", DESKTOP_ACTION, InputControl, "One approved step in a chosen document. Scroll or page once. clickEditor places the caret at integer xPercent,yPercent from the editor's top left. typeText inserts one reviewed literal line at a collapsed caret. No credentials, commands, shortcuts, buttons or submission."),
    route("portal_screen_capture", DESKTOP_ACTION, ScreenCapture, "Only for an explicit screenshot request. captureRegion lets the user drag a rectangle on screen. Never supply coordinates or substitute an entire screen. captureWindow captures one chosen window. captureDesktop includes ALL displays and requires an explicit whole-desktop request. Never use this to inspect or control an editor."),
    route("portal_device_calendar", DESKTOP_ACTION, Calendar, "Read one selected day of events from a chosen calendar."),
    route("portal_device_reminders", DESKTOP_ACTION, Reminders, "Read incomplete reminders due on one chosen day in one list."),
    route("portal_device_contacts", DESKTOP_ACTION, Contacts, "Pick one email address using the system picker."),
    route("portal_device_photos", DESKTOP_ACTION, Photos, "Pick one still image using the system picker."),
    route("portal_device_mail", DESKTOP_ACTION, Mail, "Read reviewed plain text for one selected message in the open app. No attachments, drafts, edits or sending."),
    route("portal_device_notes", DESKTOP_ACTION, Notes, "Read reviewed plain text for one selected note in the open app. No attachments or edits."),
    route("portal_microphone", RECORD, Microphone, "Ask the user to start and stop one short audio recording from the default microphone."),
    route("portal_camera", RECORD, Camera, "Ask the user to start and stop one short silent video from the default camera."),
    route("portal_pick_calendar_file", system_copy::TOOL, Calendar, "calendar export"),
    route("portal_pick_reminders_file", system_copy::TOOL, Reminders, "reminders export"),
    route("portal_pick_contacts_file", system_copy::TOOL, Contacts, "contacts export"),
    route("portal_pick_mail_file", system_copy::TOOL, Mail, "mail export"),
    route("portal_pick_notes_file", system_copy::TOOL, Notes, "note export"),
    route("portal_pick_photos_file", system_copy::TOOL, Photos, "photo"),
    route("portal_pick_screenshot_file", system_copy::TOOL, ScreenCapture, "existing screenshot"),
];

pub(super) fn find(name: &str) -> Option<&'static Route> {
    ROUTES.iter().find(|route| route.name == name)
}

fn supported(route: &Route) -> bool {
    route.wire != DESKTOP_ACTION
        || desktop_actions()
            .iter()
            .any(|(_, cap)| *cap == route.capability)
}

pub(super) fn catalog(enabled: &BTreeSet<Capability>) -> Vec<ToolInfo> {
    let mut tools = Vec::new();
    for r in ROUTES
        .iter()
        .filter(|r| supported(r) && enabled.contains(&r.capability))
    {
        let choices = match r.wire {
            DESKTOP_ACTION => json!(desktop_actions()
                .iter()
                .filter(|(_, cap)| *cap == r.capability)
                .map(|(action, _)| *action)
                .collect::<Vec<_>>()),
            _ => json!([r.capability]),
        };
        let input_schema = device_args::schema(r.wire, choices);
        let mut description = if r.wire == system_copy::TOOL {
            format!(
                "Ask the user to pick one {} file ({}). No live capture or account access.",
                r.description,
                system_copy::extensions(r.capability).join(", ")
            )
        } else {
            r.description.to_owned()
        };
        if input_schema["properties"].get("permissionOnly").is_some() {
            description.push_str(" Only for an explicit settings request use permissionOnly:true without reading or picking.");
        }
        let disabled: Vec<_> = ROUTES
            .iter()
            .filter(|other| {
                other.wire == r.wire && supported(other) && !enabled.contains(&other.capability)
            })
            .map(|other| other.capability)
            .collect();
        if !disabled.is_empty() {
            description.push_str(&format!(
                " Disabled permissions in this group: {}.",
                json!(disabled)
            ));
        }
        description.push_str(" Only perform the requested operation. If disabled, direct the user to Settings > Permissions. Never substitute or retry a blocked action. Collected content stays in the local draft.");
        tools.push(ToolInfo {
            name: r.name.into(),
            description,
            input_schema,
        });
    }
    tools
}

pub(super) const STOP: &str = "Device request stopped. Do not retry or substitute another operation. Wait for a new user request.";
const MISMATCH: &str =
    "Device operation does not match the request. Do not use a substitute or retry.";

// Only explicit protocol identifiers count. Never infer intent from localized
// keywords, model output or an arbitrary mention of an app or device.
fn requested(source: &str) -> Vec<(&'static Route, Option<&'static str>)> {
    // The chat editor escapes underscores in plain-text tool names as Markdown.
    source
        .replace(r"\_", "_")
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|token| !token.is_empty())
        .filter_map(|token| {
            if let Some(route) = find(token).filter(|r| supported(r)) {
                return Some((route, None));
            }
            let &(action, owner) = desktop_actions().iter().find(|(name, _)| *name == token)?;
            let route = ROUTES
                .iter()
                .find(|r| r.wire == DESKTOP_ACTION && r.capability == owner)?;
            Some((route, Some(action)))
        })
        .collect()
}

// A disabled tool is absent from discovery, so there may never be a tool call.
// Report the missing permissions locally, without reading any device or sending
// the source, policy or a synthetic tool result to the model.
pub(crate) fn disabled_for(
    source: &str,
    store: &crate::permissions::Store,
) -> BTreeSet<Capability> {
    let mut requested: BTreeSet<_> = requested(source)
        .into_iter()
        .map(|(r, _)| r.capability)
        .collect();
    if !requested.is_empty() {
        let Ok(policy) = store.devices() else {
            return BTreeSet::new();
        };
        requested.retain(|cap| !policy.enabled.contains(cap));
    }
    requested
}

fn check_request(
    summary: &str,
    route: &Route,
    args: &Value,
    enabled: &BTreeSet<Capability>,
) -> Result<()> {
    let requested = requested(summary);
    let mut matched = requested.is_empty();
    let mut actions = Vec::new();
    for (named, action) in requested {
        require_enabled(named.capability, enabled)?;
        if named.name == route.name {
            matched = true;
            if let Some(name) = action {
                actions.push(name);
            }
        }
    }
    ensure!(matched && (actions.is_empty() || actions.iter().any(|name| args["action"] == *name)), MISMATCH);
    require_enabled(route.capability, enabled)
}

fn require_enabled(cap: Capability, enabled: &BTreeSet<Capability>) -> Result<()> {
    ensure!(enabled.contains(&cap), "Device access disabled: {}. Name the disabled permission and tell the user to enable it in Settings > Permissions. Do not substitute another action or retry.", json!(cap).as_str().unwrap());
    Ok(())
}

pub(super) fn resolve(
    name: &str,
    args: Value,
    source: &str,
    place: &str,
    enabled: &BTreeSet<Capability>,
) -> Result<(&'static Route, Value)> {
    let Some(route) = find(name) else {
        // A cached mixed-tool call may explain a disabled setting, but never execute.
        let (cap, _) = device_args::normalize(name, args, place)?;
        require_enabled(cap, enabled)?;
        anyhow::bail!("Retired device tool. Do not retry or substitute another action.");
    };
    check_request(source, route, &args, enabled)?;
    let (cap, args) = device_args::normalize(route.wire, args, place)?;
    ensure!(cap == route.capability, MISMATCH);
    Ok((route, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_follow_current_switches_even_when_no_tool_can_run() {
        use crate::permissions::{DeviceChange, Store};
        let dir = crate::kits::tests::TestKits::new();
        let store = Store::open(&dir.0.join("permissions"), "a".repeat(64)).unwrap();
        let missing = |source: &str| disabled_for(source, &store);
        assert!(missing("camera.mjs and unrelated_device").is_empty());
        for r in ROUTES.iter().filter(|r| supported(r)) {
            let escaped = r.name.replace('_', r"\_");
            assert_eq!(missing(r.name), BTreeSet::from([r.capability]));
            assert_eq!(missing(&escaped), missing(r.name));
        }
        for &(action, cap) in desktop_actions() {
            assert_eq!(
                missing(&format!("{DESKTOP_ACTION}，{action}")),
                BTreeSet::from([cap])
            );
        }
        let source = "portal_camera portal_microphone portal_camera";
        assert_eq!(missing(source), BTreeSet::from([Camera, Microphone]));
        store
            .change_device(
                store.devices().unwrap().revision,
                DeviceChange::Switch {
                    capability: Camera,
                    enabled: true,
                },
            )
            .unwrap();
        assert_eq!(missing(source), BTreeSet::from([Microphone]));
        assert!(missing("portal_camera").is_empty());
    }

    #[test]
    fn each_device_tool_has_one_owner_and_one_advertised_scope() {
        assert!(catalog(&BTreeSet::new()).is_empty());
        let mut names = BTreeSet::new();
        for route in ROUTES {
            assert!(names.insert(route.name));
            assert_eq!(find(route.name).unwrap().capability, route.capability);
            let enabled = BTreeSet::from([route.capability]);
            for tool in catalog(&enabled) {
                let bound = find(&tool.name).unwrap();
                assert_eq!(bound.capability, route.capability);
                assert!(!tool.description.contains("portal_system_file"));
                let props = &tool.input_schema["properties"];
                if bound.wire == system_copy::TOOL || bound.wire == RECORD {
                    assert_eq!(props["source"]["enum"], json!([bound.capability]));
                    assert_eq!(
                        device_args::normalize(bound.wire, json!({"source":bound.capability}), "")
                            .unwrap()
                            .0,
                        bound.capability
                    );
                }
            }
        }
    }

    #[test]
    fn named_operations_cannot_be_replaced_or_widened() {
        let audio = find("portal_microphone").unwrap();
        let video = find("portal_camera").unwrap();
        let enabled = BTreeSet::from([Microphone, Camera]);
        assert!(check_request(audio.name, video, &json!({}), &enabled).is_err());
        let escaped = audio.name.replace('_', r"\_");
        assert!(check_request(&escaped, video, &json!({}), &enabled).is_err());
        assert!(check_request(audio.name, audio, &json!({}), &enabled).is_ok());
        for &(action, owner) in desktop_actions() {
            let route = ROUTES
                .iter()
                .find(|r| r.capability == owner && r.wire == DESKTOP_ACTION)
                .unwrap();
            let only = BTreeSet::from([owner]);
            let args = json!({"action":action});
            assert!(check_request(action, route, &args, &only).is_ok());
            assert!(check_request(action, route, &json!({"action":"other"}), &only).is_err());
            assert!(check_request(action, audio, &args, &enabled)
                .unwrap_err()
                .to_string()
                .starts_with("Device access disabled"));
            assert!(
                check_request(action, audio, &args, &BTreeSet::from([owner, Microphone])).is_err()
            );
        }
    }

    #[test]
    fn explicit_actions_and_tools_are_scoped_to_their_own_device() {
        let video = find("portal_camera").unwrap();
        for &(action, owner) in desktop_actions() {
            let route = ROUTES.iter().find(|r| r.wire == DESKTOP_ACTION && r.capability == owner).unwrap();
            let enabled = BTreeSet::from([owner, video.capability]);
            for summary in [format!("{action} {}", video.name), format!("{} {action}", video.name)] {
                check_request(&summary, route, &json!({"action":action}), &enabled).unwrap();
                check_request(&summary, video, &json!({}), &enabled).unwrap();
                assert!(check_request(&summary, route, &json!({"action":"other"}), &enabled).is_err());
                assert!(check_request(&summary, video, &json!({}), &BTreeSet::from([Camera])).is_err());
            }
        }
    }

    #[test]
    fn cached_or_cross_source_calls_cannot_run() {
        let args = json!({"source":"camera"});
        let only_audio = BTreeSet::from([Microphone]);
        let both = BTreeSet::from([Microphone, Camera]);
        assert!(catalog(&only_audio)[0].description.contains("camera"));
        assert!(!catalog(&both)[0].description.contains("camera"));
        let error = resolve(RECORD, args.clone(), "", "", &only_audio)
            .err()
            .unwrap();
        assert!(error
            .to_string()
            .starts_with("Device access disabled: camera"));
        assert!(resolve(RECORD, args.clone(), "", "", &both).is_err());
        assert!(resolve("portal_microphone", args.clone(), "", "", &both).is_err());
        assert!(resolve("portal_camera", args, "", "", &both).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn region_requires_user_selection_and_cannot_expand_to_desktop() {
        let tool = "portal_screen_capture";
        let enabled = BTreeSet::from([ScreenCapture]);
        let request = json!({"action":"captureRegion"});
        assert!(resolve(tool, request.clone(), "", "", &enabled).is_ok());
        assert!(resolve(tool, request, "", "", &BTreeSet::new()).is_err());
        for invalid in [
            json!({"action":"captureRegion","region":"1,2,3,4"}),
            json!({"action":"captureRegion","xPercent":0,"yPercent":10}),
            json!({"action":"captureRegion","path":"image.png"}),
            json!({"action":"captureDesktop"}),
            json!({"action":"captureWindow"}),
        ] {
            assert!(resolve(tool, invalid, "captureRegion", "", &enabled).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn capture_has_no_input_schema_or_substitute_for_disabled_click() {
        let only = BTreeSet::from([ScreenCapture]);
        for tool in catalog(&only) {
            assert!(!tool.description.contains("clickEditor"));
            assert!(!tool.input_schema.to_string().contains("xPercent"));
            let route = find(&tool.name).unwrap();
            let error = check_request(
                "请调用 portal_desktop_action，使用 clickEditor 定位",
                route,
                &json!({"action":"captureWindow"}),
                &only,
            )
            .unwrap_err();
            assert!(error
                .to_string()
                .starts_with("Device access disabled: inputControl"));
        }
        let input = catalog(&BTreeSet::from([InputControl])).pop().unwrap();
        assert!(!input.description.contains("captureWindow"));
        assert!(!input.input_schema.to_string().contains("captureDesktop"));
    }
}
