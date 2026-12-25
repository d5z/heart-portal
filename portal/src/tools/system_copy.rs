//! Only the authenticated desktop can supply the native picker's path.
//! This private response never enters the tool result or the model request.
use crate::{
    config::PortalConfig,
    permissions::{Capability, Decision, Impact, Store},
};
use anyhow::{ensure, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::path::Path;

pub(super) const TOOL: &str = "portal_system_file";

pub(super) fn extensions(app: Capability) -> &'static [&'static str] {
    match app {
        Capability::Calendar | Capability::Reminders => &["ics"],
        Capability::Contacts => &["vcf"],
        Capability::Mail => &["eml"],
        Capability::Notes => &["txt", "md"],
        Capability::Photos | Capability::ScreenCapture => &["jpg", "jpeg", "png"],
        Capability::InputControl | Capability::Microphone | Capability::Camera => &[],
    }
}

pub(super) fn source(value: &Value) -> Result<Capability> {
    let app = serde_json::from_value(value.clone()).context(super::device_args::INVALID)?;
    ensure!(!extensions(app).is_empty(), "Invalid device arguments: source");
    Ok(app)
}

pub(crate) fn read(
    store: &Store,
    config: &PortalConfig,
    id: &str,
    revision: i64,
    app: Capability,
    path: &Path,
) -> Result<Value> {
    let validate = || -> Result<()> {
        let policy = store.devices()?;
        ensure!(
            store.device_source_active(id) && policy.revision == revision && policy.can_pick_copy(app),
            "Selection expired"
        );
        Ok(())
    };
    validate()?;
    ensure!(path.is_absolute() && path.is_file(), "Select a local file");
    let entry = store.inspect(path)?;
    let ext = entry
        .path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    ensure!(
        extensions(app).contains(&ext.as_str()),
        "Unsupported export format"
    );
    let files = store.current_revision()?;
    ensure!(
        store.evaluate(&entry.path, Impact::Read)? != Some(Decision::Deny)
            && !super::file::sensitive_read(config, &entry.path)?,
        "File access prohibited"
    );
    let bytes = crate::bounded_file::read_single_link_checked(
        &entry.path,
        config.security.max_file_size,
        |file| {
            if crate::permissions::file_identity(file).map_err(std::io::Error::other)?
                != entry.object
            {
                return Err(std::io::Error::other("Selection changed"));
            }
            Ok(())
        },
    )?;
    ensure!(!bytes.is_empty(), "Empty file");
    let mime = match ext.as_str() {
        "jpg" | "jpeg" if bytes.starts_with(&[0xff, 0xd8, 0xff]) => "image/jpeg",
        "png" if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => "image/png",
        "ics" | "vcf" => {
            let text = std::str::from_utf8(&bytes)?;
            let kind = match app {
                Capability::Contacts => "VCARD",
                Capability::Calendar => "VEVENT",
                Capability::Reminders => "VTODO",
                _ => anyhow::bail!("Unsupported source"),
            };
            let mut items = text
                .trim_start_matches('\u{feff}')
                .lines()
                .filter_map(|line| {
                    let (marker, component) = line.split_once(':')?;
                    if !(marker.eq_ignore_ascii_case("BEGIN") || marker.eq_ignore_ascii_case("END"))
                    {
                        return None;
                    }
                    if ["VCALENDAR", "VTIMEZONE", "STANDARD", "DAYLIGHT", "VALARM"]
                        .iter()
                        .any(|tag| component.eq_ignore_ascii_case(tag))
                    {
                        return None;
                    }
                    Some((marker, component))
                });
            for marker in ["BEGIN", "END"] {
                ensure!(
                    items
                        .next()
                        .is_some_and(|(action, component)| action.eq_ignore_ascii_case(marker)
                            && component.eq_ignore_ascii_case(kind)),
                    "Select a single exported item"
                );
            }
            ensure!(items.next().is_none(), "Select a single exported item");
            if app == Capability::Contacts {
                "text/vcard"
            } else {
                "text/calendar"
            }
        }
        "eml" => "message/rfc822",
        "txt" | "md" => {
            let text = std::str::from_utf8(&bytes)?;
            ensure!(!text.contains('\0'), "Invalid text");
            if ext == "txt" {
                "text/plain"
            } else {
                "text/markdown"
            }
        }
        _ => anyhow::bail!("Invalid image"),
    };
    validate()?;
    ensure!(
        files == store.current_revision()? && store.inspect(path)?.object == entry.object,
        "File permissions changed"
    );
    Ok(
        json!({"name":entry.path.file_name().and_then(|s|s.to_str()).context("Invalid file name")?,
        "mime":mime,"data":base64::engine::general_purpose::STANDARD.encode(bytes)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        kits::tests::TestKits,
        permissions::{DeviceChange, Rule},
    };
    #[test]
    fn formats_are_scoped_to_the_enabled_app_and_active_chat() {
        let dir = TestKits::new();
        let profile = dir.0.join("config");
        std::fs::create_dir(&profile).unwrap();
        let store = Store::open(&profile.join("client"), "e".repeat(64)).unwrap();
        let mut config = PortalConfig::default();
        config.security.workspace_root = dir.0.clone();
        let id = store.chats.begin("other".into(), "pick".into()).unwrap();
        let mut revision = 0;
        for (app, ext, content, mime) in [
            (
                Capability::Contacts,
                "VCF",
                "BEGIN:VCARD\r\nFN:Name\r\nEND:VCARD",
                "text/vcard",
            ),
            (
                Capability::Reminders,
                "ics",
                "BEGIN:VCALENDAR\nBEGIN:VTODO\nEND:VTODO\nEND:VCALENDAR",
                "text/calendar",
            ),
            (
                Capability::Mail,
                "eml",
                "Subject: test\r\n\r\nmessage",
                "message/rfc822",
            ),
            (Capability::Notes, "md", "# 备忘录", "text/markdown"),
            (Capability::Photos, "png", "", "image/png"),
        ] {
            let path = dir.0.join(format!("copy.{ext}"));
            let bytes = if app == Capability::Photos {
                b"\x89PNG\r\n\x1a\n".as_slice()
            } else {
                content.as_bytes()
            };
            std::fs::write(&path, bytes).unwrap();
            let get = |key: &str, rev| read(&store, &config, key, rev, app, &path);
            assert!(get(&id, revision).is_err());
            revision = store
                .change_device(
                    revision,
                    DeviceChange::Switch {
                        capability: app,
                        enabled: true,
                    },
                )
                .unwrap()
                .revision;
            assert!(get("unknown", revision).is_err());
            let copy = get(&id, revision).unwrap();
            assert_eq!(copy["mime"], mime);
            assert_eq!(
                copy["data"],
                base64::engine::general_purpose::STANDARD.encode(bytes)
            );
            if app == Capability::Photos {
                std::fs::write(&path, "not an image").unwrap();
                assert!(get(&id, revision).is_err());
            }
        }
    }
    #[test]
    fn chooser_scope_and_file_denials() {
        let dir = TestKits::new();
        let profile = dir.0.join("profile");
        std::fs::create_dir(&profile).unwrap();
        let store = Store::open(&profile.join("client"), "c".repeat(64)).unwrap();
        let mut config = PortalConfig::default();
        config.security.workspace_root = dir.0.clone();
        let path = dir.0.join("selected.ics");
        let id = store.chats.begin("scene".into(), "request".into()).unwrap();
        let app = Capability::Calendar;
        let get = |rev| read(&store, &config, &id, rev, app, &path);
        std::fs::write(
            &path,
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:item\r\nEND:VEVENT\r\nEND:VCALENDAR",
        )
        .unwrap();
        assert!(get(0).is_err());
        let toggle = |enabled| DeviceChange::Switch {
            capability: app,
            enabled,
        };
        let enabled = store.change_device(0, toggle(true)).unwrap();
        assert_eq!(
            super::super::device_tools::catalog(&enabled.enabled).into_iter().find(|t| t.name == "portal_pick_calendar_file").unwrap().input_schema["properties"]["source"]["enum"],
            json!(["calendar"])
        );
        assert!(super::super::device_args::normalize(TOOL, json!({"source":"calendar","path":"other"}), "test").is_err());
        assert!(source(&json!("browser")).is_err());
        assert_eq!(get(1).unwrap()["mime"], "text/calendar");
        store.change_device(1, toggle(false)).unwrap();
        store.change_device(2, toggle(true)).unwrap();
        assert!(get(1).is_err());
        std::fs::write(&path, "BEGIN:VTODO").unwrap();
        assert!(get(3).is_err());
        std::fs::write(&path, "BEGIN:VEVENT\nBEGIN:VEVENT").unwrap();
        assert!(get(3).is_err());
        std::fs::write(&path, "BEGIN:VEVENT\nEND:VEVENT").unwrap();
        let mut parent = store.inspect(&dir.0).unwrap();
        parent.rule = Some(Rule::Deny);
        store
            .save(store.current_revision().unwrap(), &[parent])
            .unwrap();
        assert!(get(3).is_err());
        store.chats.end(&id);
        assert!(!store.chats.active(&id));
    }
}
