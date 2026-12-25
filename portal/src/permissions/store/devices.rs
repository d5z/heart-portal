//! Device settings are independent of file grants and installation switches.
use super::{params, Connection, OptionalExtension, Store};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Deserialize, Serialize, Ord, PartialOrd, Eq, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Capability {
    ScreenCapture,
    InputControl,
    Microphone,
    Camera,
    Calendar,
    Contacts,
    Mail,
    Reminders,
    Notes,
    Photos,
}

#[derive(Clone, Copy, Deserialize, Serialize, Eq, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SiteRule {
    Ask,
    Allow,
    Deny,
}

#[derive(Clone, Copy, Deserialize, Serialize, Eq, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) enum AppOperation {
    Copy,
    Picker,
    Read,
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppGrant {
    pub key: String,
    pub source: Capability,
    pub operation: AppOperation,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    pub rule: SiteRule,
}

#[derive(Deserialize, Serialize, Default, Debug)]
pub(crate) struct Devices {
    pub revision: i64,
    pub enabled: BTreeSet<Capability>,
    pub sites: BTreeMap<String, SiteRule>,
    // Keep the last change even after removal. These clocks are internal,
    // and the key does not retain a removed website's address.
    #[serde(default, skip_serializing)]
    site_versions: BTreeMap<String, i64>,
    #[serde(default, rename = "appGrants")]
    pub app_grants: Vec<AppGrant>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum DeviceChange {
    RememberApp {
        submission: String,
        grant: AppGrant,
    },
    AppRule {
        key: String,
        rule: SiteRule,
    },
    Switch {
        capability: Capability,
        enabled: bool,
    },
    Site {
        original: Option<String>,
        origin: String,
        rule: SiteRule,
    },
    Remove {
        origin: String,
    },
}

impl Store {
    // Task sources are private to this engine and never enter the chat submission
    // registry. A background task must not become a candidate for a chat RPC.
    pub(crate) fn register_device_task(&self, task: &std::sync::Arc<crate::subagent::TaskState>) {
        self.device_tasks.lock().unwrap().insert(task.task_id.clone(), std::sync::Arc::downgrade(task));
    }

    pub(crate) fn end_device_task(&self, id: &str) {
        self.device_tasks.lock().unwrap().remove(id);
    }

    pub(crate) fn device_tasks(&self) -> BTreeMap<String, String> {
        self.device_tasks.lock().unwrap().iter().filter_map(|(id, source)| {
            let task = source.upgrade().filter(|task| !task.is_cancelled())?;
            Some((id.clone(), task.scene_id.clone()?))
        }).collect()
    }

    pub(crate) fn device_source_active(&self, id: &str) -> bool {
        self.chats.active(id) || self.device_tasks().contains_key(id)
    }

    fn read_devices(&self, db: &Connection) -> Result<Devices> {
        let saved: Option<String> = db
            .query_row(
                "SELECT policy FROM device_settings WHERE subject=?",
                [&self.subject],
                |row| row.get(0),
            )
            .optional()?;
        let Some(saved) = saved else { return Ok(Devices::default()) };
        // Ignore only retired switches in stored policies. New switch requests
        // still require a supported capability, and the next save drops them.
        let mut policy: serde_json::Value = serde_json::from_str(&saved)?;
        if let Some(serde_json::Value::Array(enabled)) = policy.get_mut("enabled") {
            enabled.retain(|capability| !matches!(capability.as_str(), Some("browser" | "clipboard")));
        }
        // Existing web grants used the device revision as their scope.
        if policy.get("site_versions").is_none() {
            policy["site_versions"] = serde_json::json!({"": policy["revision"]});
        }
        Ok(serde_json::from_value(policy)?)
    }

    pub(crate) fn devices(&self) -> Result<Devices> {
        self.read_devices(&self.db.lock().unwrap())
    }

    pub(crate) fn change_device(&self, revision: i64, change: DeviceChange) -> Result<Devices> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let mut settings = self.read_devices(&tx)?;
        ensure!(revision == settings.revision, "Device permissions changed");
        match change {
            DeviceChange::RememberApp { submission, grant } => {
                use Capability::*;
                ensure!(self.device_source_active(&submission), "Task expired");
                ensure!(settings.enabled.contains(&grant.source), "App disabled");
                let dated = grant.operation == AppOperation::Read
                    && matches!(grant.source, Calendar | Reminders);
                ensure!(
                    match grant.operation {
                        AppOperation::Copy => matches!(
                            grant.source,
                            Calendar | Reminders | Mail | Notes | Photos | Contacts
                        ),
                        AppOperation::Picker => matches!(grant.source, Photos | Contacts),
                        AppOperation::Read => dated || matches!(grant.source, Mail | Notes),
                    } && grant.key.len() == 64
                        && grant.key.bytes().all(|b| b.is_ascii_hexdigit())
                        && (grant.operation == AppOperation::Read) == !grant.label.is_empty()
                        && if dated {
                            grant.day.as_deref().is_some_and(|day| !day.is_empty())
                                && grant.zone.as_deref().is_some_and(|zone| !zone.is_empty())
                        } else {
                            grant.day.is_none() && grant.zone.is_none()
                        },
                    "Invalid system app scope"
                );
                ensure!(
                    grant.rule != SiteRule::Ask
                        && !settings.app_grants.iter().any(|g| g.key == grant.key),
                    "Duplicate or empty grant"
                );
                settings.app_grants.push(grant);
            }
            DeviceChange::AppRule { key, rule } => {
                let index = settings
                    .app_grants
                    .iter()
                    .position(|g| g.key == key)
                    .ok_or_else(|| anyhow::anyhow!("Unknown app grant"))?;
                ensure!(
                    settings
                        .enabled
                        .contains(&settings.app_grants[index].source),
                    "App disabled"
                );
                if rule == SiteRule::Ask {
                    settings.app_grants.remove(index);
                } else {
                    settings.app_grants[index].rule = rule;
                }
            }
            DeviceChange::Switch {
                capability,
                enabled,
            } => {
                ensure!(
                    if enabled {
                        settings.enabled.insert(capability)
                    } else {
                        settings.enabled.remove(&capability)
                    },
                    "Switch already changed"
                );
            }
            DeviceChange::Site {
                original,
                origin,
                rule,
            } => {
                let url = url::Url::parse(&origin)?;
                ensure!(
                    matches!(url.scheme(), "http" | "https")
                        && url.origin().ascii_serialization() == origin,
                    "Expected an exact HTTP origin"
                );
                if let Some(old) = original {
                    ensure!(settings.sites.remove(&old).is_some(), "Unknown website");
                    settings.mark_site_changed(&old);
                }
                settings.mark_site_changed(&origin);
                ensure!(
                    settings.sites.insert(origin, rule).is_none(),
                    "Duplicate website"
                );
            }
            DeviceChange::Remove { origin } => {
                ensure!(settings.sites.remove(&origin).is_some(), "Website unavailable");
                settings.mark_site_changed(&origin);
            }
        }
        settings.revision += 1;
        let mut policy = serde_json::to_value(&settings)?;
        policy["site_versions"] = serde_json::to_value(&settings.site_versions)?;
        tx.execute(
            "INSERT OR REPLACE INTO device_settings(subject,policy) VALUES(?,?)",
            params![self.subject, serde_json::to_string(&policy)?],
        )?;
        tx.commit()?;
        Ok(settings)
    }

    pub(crate) fn check_web(
        &self,
        value: &serde_json::Value,
        reviewed: Option<i64>,
    ) -> Result<Devices> {
        let policy = self.devices()?;
        if reviewed.is_some() || policy.sites.values().any(|rule| *rule == SiteRule::Deny) {
            policy.web_targets(value, &mut BTreeMap::new(), reviewed)?;
        }
        Ok(policy)
    }
}

impl Devices {
    fn site_key(origin: &str) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(origin.as_bytes()))
    }

    fn mark_site_changed(&mut self, origin: &str) {
        self.site_versions.insert(Self::site_key(origin), self.revision + 1);
    }

    pub(crate) fn site_version(&self, origin: &str) -> i64 {
        self.site_versions.get(&Self::site_key(origin))
            .or_else(|| self.site_versions.get("")).copied().unwrap_or_default()
    }

    pub(crate) fn can_pick_copy(&self, app: Capability) -> bool {
        self.enabled.contains(&app)
            && !self.app_grants.iter().any(|g| {
                g.source == app && g.operation == AppOperation::Copy && g.rule == SiteRule::Deny
            })
    }

    // Cached pages may contain only text. Changing a deny rule invalidates
    // previous cursors even when the upstream result omits the source URL.
    pub(crate) fn web_cache_owner(&self, owner: &str) -> String {
        use sha2::{Digest, Sha256};
        let denied: Vec<_> = self
            .sites
            .iter()
            .filter_map(|(origin, rule)| (*rule == SiteRule::Deny).then_some(origin))
            .collect();
        let key = serde_json::json!([owner, denied]);
        format!("{:x}", Sha256::digest(key.to_string().as_bytes()))
    }

    fn check_targets(&self, value: &serde_json::Value) -> Result<()> {
        self.web_targets(value, &mut BTreeMap::new(), None)
    }

    // Resolve all configured direct targets before asking about any of them.
    pub(crate) fn web_targets(
        &self,
        value: &serde_json::Value,
        targets: &mut BTreeMap<String, SiteRule>,
        reviewed: Option<i64>,
    ) -> Result<()> {
        use serde_json::Value;
        match value {
            Value::Array(items) => {
                for item in items {
                    self.web_targets(item, targets, reviewed)?;
                }
            }
            Value::Object(object) => {
                for (key, item) in object {
                    if key == "text" || key == "highlights" || key == "title" {
                        continue;
                    }
                    self.web_targets(item, targets, reviewed)?;
                }
            }
            Value::String(text) => {
                if let Ok(url) = url::Url::parse(text) {
                    let origin = url.origin().ascii_serialization();
                    ensure!(reviewed.is_none_or(|r| self.site_version(&origin) <= r),
                        "Website permissions changed");
                    if let Some(&rule) = self.sites.get(&origin) {
                        ensure!(rule != SiteRule::Deny, "Website blocked in local permissions");
                        targets.insert(origin, rule);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn check_web_result(
        &self,
        response: &serde_json::Value,
        search: bool,
    ) -> Result<()> {
        if !self.sites.values().any(|rule| *rule == SiteRule::Deny) {
            return Ok(());
        }
        self.check_targets(response)?;
        // Home wraps structured sources in MCP text blocks. References inside
        // the body of an allowed page are not separate read requests.
        for block in response["content"].as_array().into_iter().flatten() {
            let Some(text) = block["text"].as_str() else {
                continue;
            };
            if let Ok(sources) = serde_json::from_str::<serde_json::Value>(text) {
                self.check_targets(&sources)?;
            } else if search {
                static LINKS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
                let links =
                    LINKS.get_or_init(|| regex::Regex::new(r#"(?i)https?://[^\s<>"\\]+"#).unwrap());
                for link in links.find_iter(text) {
                    self.check_targets(&serde_json::Value::from(link.as_str()))?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kits::tests::TestKits;
    use serde_json::json;
    #[test]
    fn system_grants_follow_subject_switch_and_revision() {
        let dir = TestKits::new();
        let path = dir.0.join("client");
        let open = |s: &str| Store::open(&path, s.repeat(64)).unwrap();
        let store = open("b");
        let id = store.chats.begin("scene".into(), "read".into()).unwrap();
        let toggle = |enabled| DeviceChange::Switch {
            capability: Capability::Calendar,
            enabled,
        };
        let key = "c".repeat(64);
        let grant = |submission: String| DeviceChange::RememberApp {
            submission,
            grant: AppGrant {
                key: key.clone(),
                source: Capability::Calendar,
                operation: AppOperation::Copy,
                label: String::new(),
                day: None,
                zone: None,
                rule: SiteRule::Allow,
            },
        };
        let change = |rule| DeviceChange::AppRule {
            key: key.clone(),
            rule,
        };
        assert!(store.change_device(0, grant(id.clone())).is_err());
        store.change_device(0, toggle(true)).unwrap();
        assert!(store.change_device(1, grant("expired".into())).is_err());
        store.change_device(1, grant(id.clone())).unwrap();
        assert!(store.change_device(2, grant(id)).is_err());
        assert!(store.change_device(1, change(SiteRule::Deny)).is_err());
        store.change_device(2, toggle(false)).unwrap();
        assert!(store.change_device(3, change(SiteRule::Ask)).is_err());
        drop(store);
        assert!(open("a").devices().unwrap().app_grants.is_empty());
        let store = open("b");
        let saved = store.change_device(3, toggle(true)).unwrap();
        assert_eq!(saved.app_grants.len(), 1);
        let denied = store.change_device(4, change(SiteRule::Deny)).unwrap();
        assert!(!denied.can_pick_copy(Capability::Calendar));
        assert!(store
            .change_device(5, change(SiteRule::Ask))
            .unwrap()
            .app_grants
            .is_empty());
        let legacy: Devices =
            serde_json::from_value(json!({"revision":1,"sites":{},"enabled":[]})).unwrap();
        assert!(legacy.app_grants.is_empty());
    }

    #[test]
    fn retired_switches_preserve_saved_sites_and_other_devices() {
        let dir = TestKits::new();
        let store = Store::open(&dir.0.join("client"), "b".repeat(64)).unwrap();
        let origin = "https://docs.example:8443";
        let legacy = json!({
            "revision": 7, "enabled": ["browser", "clipboard", "camera"],
            "sites": { (origin): "deny" }
        });
        store.db.lock().unwrap().execute(
            "INSERT INTO device_settings(subject,policy) VALUES(?,?)",
            params![store.subject, legacy.to_string()],
        ).unwrap();
        let current = store.devices().unwrap();
        assert_eq!(current.enabled, BTreeSet::from([Capability::Camera]));
        assert_eq!(current.sites[origin], SiteRule::Deny);
        for retired in ["browser", "clipboard"] {
            assert!(serde_json::from_value::<DeviceChange>(json!({
                "kind": "switch", "capability": retired, "enabled": true
            })).is_err());
        }
        store.change_device(7, DeviceChange::Switch {
            capability: Capability::Camera, enabled: false,
        }).unwrap();
        assert_eq!(store.devices().unwrap().sites, current.sites);
    }

    #[test]
    fn exact_sites_are_independent_of_device_switches_and_subject_scoped() {
        let dir = TestKits::new();
        let path = dir.0.join("client");
        let open = |subject: &str| Store::open(&path, subject.repeat(64)).unwrap();
        let store = open("b");
        let camera = |enabled| DeviceChange::Switch {
            capability: Capability::Camera,
            enabled,
        };
        let site = |s: &str| DeviceChange::Site {
            original: None,
            origin: s.to_string(),
            rule: SiteRule::Deny,
        };
        assert!(store.devices().unwrap().enabled.is_empty());
        store.change_device(0, camera(true)).unwrap();
        for invalid in [
            "https://host.test/path",
            "http://user@host.test",
            "file://host.test",
            "https://host.test:443",
        ] {
            assert!(store.change_device(1, site(invalid)).is_err());
        }
        store.change_device(1, site("https://host.test")).unwrap();
        assert!(store.change_device(2, site("https://host.test")).is_err());
        assert!(store.change_device(1, camera(false)).is_err());
        store.change_device(2, camera(false)).unwrap();
        drop(store);
        let store = open("b");
        let links = json!({"urls":["https://public.test", "https://HOST.test:443/private"]});
        assert!(store.check_web(&links, None).is_err());
        store
            .check_web(&json!([
                "http://host.test",
                "https://host.test:8443",
                "https://sub.host.test"
            ]), None)
            .unwrap();
        let settings = store.devices().unwrap();
        let body = json!({"content":[{"text":"page https://host.test/x"}]});
        assert!(settings.check_web_result(&body, true).is_err());
        settings.check_web_result(&body, false).unwrap();
        let sources = json!({"results":[{"url":"https://host.test/x","text":"example"}]});
        assert!(settings
            .check_web_result(&json!({"content":[{"text":sources.to_string()}]}), false)
            .is_err());
        assert_ne!(settings.web_cache_owner("a"), settings.web_cache_owner("b"));
        assert_ne!(
            settings.web_cache_owner("a"),
            Devices::default().web_cache_owner("a")
        );
        let blocked = "https://host.test".to_owned();
        store.change_device(3, DeviceChange::Remove { origin: blocked.clone() }).unwrap();
        store.check_web(&links, None).unwrap();
        store.change_device(4, site(&blocked)).unwrap();
        store.check_web(&links, None).unwrap_err();
        let edited = store.change_device(5, DeviceChange::Site {
            original: Some(blocked.clone()),
            origin: blocked,
            rule: SiteRule::Allow,
        }).unwrap();
        assert!(edited.enabled.is_empty());
        assert!(store.check_web(&links, Some(settings.revision)).is_err());
        store.check_web(&links, Some(edited.revision)).unwrap();
        store.change_device(6, camera(true)).unwrap();
        store.check_web(&links, Some(edited.revision)).unwrap();
        store.change_device(7, site("https://unrelated.test")).unwrap();
        store.check_web(&links, Some(edited.revision)).unwrap();
        store.change_device(8, DeviceChange::Remove { origin: "https://host.test".into() }).unwrap();
        assert!(store.check_web(&links, Some(edited.revision)).is_err());
        drop(store);
        let other = open("a");
        assert!(other.devices().unwrap().sites.is_empty());
        other.check_web(&links, None).unwrap();
    }
}
