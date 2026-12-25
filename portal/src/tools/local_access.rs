//! Desktop-managed local applications. Inventory is metadata only; no discovery
//! handshake or process start is needed to review or change a choice.
use super::{CustomToolHost, ToolHost};
use crate::{
    kits::{
        loader::{self, KitScan},
        manager::KitManager,
    },
    mcp::McpServerConfig,
    permissions::{identity, ToolChange, ToolChoice, ToolUpdate},
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};

// Bound to one reviewed call. The installation stamp and schema stay in the engine.
#[derive(Debug, PartialEq)]
pub(super) struct LocalOperation {
    pub kit: bool,
    pub app: String,
    pub tool: super::ToolInfo,
    pub permit: String,
}

fn hash(value: impl serde::Serialize) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&value)?)))
}

fn choice(subject: &str, slot: String, contract: impl serde::Serialize) -> Result<ToolChoice> {
    Ok(ToolChoice {
        id: hash((subject, &slot, contract))?,
        slot,
        tools: BTreeMap::new(),
        enabled: true,
        revision: 0,
    })
}

fn location(path: &Path) -> Result<(std::path::PathBuf, String)> {
    let path = path.canonicalize()?;
    Ok((path.clone(), identity(&path)?))
}

impl ToolHost {
    pub(crate) async fn initialize_local_tools(&mut self) -> bool {
        if self.client_handler.permissions().is_none() {
            return self.config.kits_enabled;
        }
        self.legacy_tools = Some((
            self.config.kits_enabled,
            self.config.tools.custom_tools_enabled,
        ));
        self.config.kits_enabled = true;
        self.config.tools.custom_tools_enabled = true;
        // Never retain an unfiltered registry on migration failure.
        self.kits = KitManager::new(vec![]);
        if self.refresh_kits(false).await.is_err() {
            tracing::warn!("Kit permissions unavailable");
        }
        if self.configured_servers(None).await.is_err() {
            tracing::warn!("Custom tool permissions unavailable");
        }
        true
    }

    pub(super) fn kit_choices(
        &self,
        scan: &mut KitScan,
        update: ToolUpdate<'_>,
    ) -> Result<Vec<ToolChoice>> {
        let Some((legacy, _)) = self.legacy_tools else {
            return Ok(vec![]);
        };
        let store = self
            .client_handler
            .permissions()
            .context("Missing tool permission store")?;
        let dir = loader::kits_dir(&self.config);
        let catalog = hash(("kit", &dir))?;
        let mut choices = vec![];
        for kit in &scan.kits {
            let (path, object) = location(&kit.kit_dir)?;
            let slot = hash((&catalog, &kit.kit_dir))?;
            let receipt = kit.kit_dir.join(".beings-install.json");
            let source = if receipt.try_exists()? {
                Some(hash(crate::bounded_file::text(&receipt, 1024 * 1024)?)?)
            } else {
                None
            };
            let mut item = choice(
                store.subject(),
                slot,
                (path, object, source, &kit.manifest, &kit.command),
            )?;
            item.tools = kit
                .manifest
                .tools
                .iter()
                .map(|tool| (tool.name.clone(), true))
                .collect();
            choices.push(item);
        }
        store.tool_choices(
            &catalog,
            legacy,
            scan.invalid_dirs.is_empty(),
            &mut choices,
            update,
        )?;
        for (kit, item) in scan.kits.iter_mut().zip(&choices) {
            kit.permit = item.enabled.then(|| item.permit());
        }
        Ok(choices)
    }

    // Derive the executable registry from the same choices displayed in settings.
    // Keep the full manifest for identity checks and for restoring disabled tools.
    pub(super) fn apply_kit_tools(scan: &mut KitScan, choices: &[ToolChoice]) {
        for (kit, item) in scan.kits.iter_mut().zip(choices) {
            kit.manifest.tools.retain(|tool| item.tools[&tool.name]);
        }
        scan.kits
            .retain(|kit| kit.permit.is_some() && !kit.manifest.tools.is_empty());
    }

    async fn configured_servers(
        &self,
        update: ToolUpdate<'_>,
    ) -> Result<(Vec<McpServerConfig>, Vec<ToolChoice>)> {
        let root = self.config.security.workspace_root.clone();
        let configs =
            tokio::task::spawn_blocking(move || CustomToolHost::configured(&root)).await??;
        let Some((_, legacy)) = self.legacy_tools else {
            return Ok((configs, vec![]));
        };
        let store = self
            .client_handler
            .permissions()
            .context("Missing tool permission store")?;
        let catalog = hash(("custom", &self.config.security.workspace_root))?;
        let mut choices = vec![];
        for cfg in &configs {
            let folder = location(cfg.cwd.as_deref().context("Missing tools directory")?)?;
            let env: BTreeMap<_, _> = cfg.env.iter().collect();
            let slot = hash((&catalog, &cfg.name))?;
            choices.push(choice(store.subject(), slot, (folder, &cfg.command, env))?);
        }
        store.tool_choices(&catalog, legacy, true, &mut choices, update)?;
        Ok((configs, choices))
    }

    pub(super) async fn verify_installation(&self, kit: Option<&str>, permit: &str) -> Result<()> {
        let valid = if let Some(owner) = kit {
            let _guard = self.kit_refresh_lock.lock().await;
            let mut scan = self.scan_local_kits().await?;
            self.kit_choices(&mut scan, None)?;
            scan.kits.iter().any(|kit| {
                kit.manifest.name == owner
                    && kit.permit.as_deref() == Some(permit)
                    && kit.configuration_error().is_none()
                    && loader::command_binary_exists(&kit.command)
            })
        } else {
            self.reload_scope()
                .await?
                .iter()
                .any(|current| current == permit)
        };
        ensure!(valid, "Local installation or permission changed");
        Ok(())
    }

    pub(super) async fn scan_local_kits(&self) -> Result<KitScan> {
        let dir = loader::kits_dir(&self.config);
        tokio::task::spawn_blocking(move || loader::scan_kits_from_dir(&dir)).await?
    }

    pub(super) async fn reload_scope(&self) -> Result<Vec<String>> {
        let (_, choices) = self.configured_servers(None).await?;
        Ok(choices
            .into_iter()
            .filter(|item| item.enabled)
            .map(|item| item.permit())
            .collect())
    }

    pub(super) async fn start_custom(&self, expected: Option<&[String]>) -> Result<usize> {
        let mut changed = self.custom_changes.subscribe();
        let (mut configs, choices) = self.configured_servers(None).await?;
        let mut permits = std::collections::HashMap::new();
        if self.legacy_tools.is_some() {
            let current: Vec<_> = choices
                .iter()
                .filter(|item| item.enabled)
                .map(|item| item.permit())
                .collect();
            ensure!(
                Some(current.as_slice()) == expected,
                "Configured tools changed since approval"
            );
            let mut decisions = choices.into_iter();
            configs.retain(|config| {
                let Some(item) = decisions.next().filter(|item| item.enabled) else {
                    return false;
                };
                permits.insert(config.name.clone(), item.permit());
                true
            });
        }
        self.custom.shutdown().await;
        tokio::select! {
            biased;
            _=changed.changed()=>anyhow::bail!("Custom tool settings changed during startup"),
            result=self.custom.load(configs, permits)=>result,
        }
    }

    pub(crate) async fn local_tools(&self, kind: &str, update: ToolUpdate<'_>) -> Result<Value> {
        ensure!(self.legacy_tools.is_some(), "Missing tool permission store");
        let mut rows = vec![];
        match kind {
            "kit" => {
                let _guard = self.kit_refresh_lock.lock().await;
                let mut scan = self.scan_local_kits().await?;
                let choices = self.kit_choices(&mut scan, update)?;
                for (kit, item) in scan.kits.iter().zip(&choices) {
                    if update.is_some_and(|(id, _, change)| {
                        id == item.id && matches!(change, ToolChange::App(false))
                    }) {
                        self.kits.disable(&kit.manifest.name).await;
                    }
                    let ready = kit.configuration_error().is_none()
                        && loader::command_binary_exists(&kit.command);
                    let tools: Vec<_> = kit
                        .manifest
                        .tools
                        .iter()
                        .map(|t| json!({"name":t.name,"description":t.description,"enabled":item.tools[&t.name]}))
                        .collect();
                    rows.push(json!({"kind":kind,"choice":item,"name":kit.manifest.name,"directory":kit.kit_dir,
                        "version":kit.manifest.version,"available":ready,"tools":tools}));
                }
                if update.is_some() {
                    Self::apply_kit_tools(&mut scan, &choices);
                    self.kits.refresh_kits_target(scan, false, None).await;
                    self.notify_tools_changed();
                }
            }
            "custom" => {
                let (configs, choices) = self.configured_servers(update).await?;
                if update.is_some() {
                    self.custom_changes.send_replace(());
                }
                for (config, item) in configs.iter().zip(&choices) {
                    if update.is_some_and(|(id, _, change)| {
                        id == item.id && matches!(change, ToolChange::App(false))
                    }) {
                        self.custom.disable(&config.name).await;
                        self.notify_tools_changed();
                    }
                    let tools: Vec<_> = self
                        .custom
                        .registered(&config.name, &item.permit())
                        .await
                        .iter()
                        .map(|t| json!({"name":t.name,"description":t.description}))
                        .collect();
                    rows.push(json!({"kind":kind,"choice":item,"name":config.name,
                        "available":!tools.is_empty(),"tools":tools}));
                }
            }
            _ => anyhow::bail!("Unknown local tool kind"),
        }
        Ok(Value::Array(rows))
    }

    // Bind the decision to the exact route before asking. A disable/re-enable
    // cycle changes its revision even if the name and the contract are identical.
    pub(super) async fn external_permit(&self, name: &str) -> Result<Option<LocalOperation>> {
        if self.legacy_tools.is_none() || name.replace('-', "_").starts_with("portal_") {
            return Ok(None);
        }
        let kit = self.kits.resolve_tool(name).await;
        let count = self.custom.tool_match_count(name).await + usize::from(kit.is_some());
        ensure!(count == 1, "Unknown, disabled or ambiguous external tool");
        let operation = if let Some((app, operation)) = kit {
            let (permit, tool) = self
                .kits
                .permitted_tool(&app, &operation)
                .await
                .context("Kit disabled")?;
            LocalOperation {
                kit: true,
                app,
                tool,
                permit,
            }
        } else {
            self.custom
                .permitted_tool(name)
                .await
                .context("Custom tool disabled")?
        };
        Ok(Some(operation))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::PortalConfig, kits::tests::TestKits, permissions::Store,
        tools::client::DesktopClientHandler,
    };
    use std::{fs, sync::Arc};

    async fn open(profile: &TestKits, kits: &TestKits, legacy: bool, subject: &str) -> ToolHost {
        let mut config = PortalConfig::default();
        config.kits_enabled = legacy;
        config.tools.custom_tools_enabled = legacy;
        config.kits_dir = Some(kits.0.to_str().unwrap().to_owned());
        config.security.workspace_root = profile.0.clone();
        let file = profile.0.join("registration");
        let permissions = Some(Store::open(&file, subject.repeat(64)).unwrap());
        let mut host = ToolHost::new(&config).with_client_handler(Arc::new(DesktopClientHandler {
            file,
            permissions,
            endpoint: String::new(),
        }));
        host.initialize_local_tools().await;
        host
    }

    #[tokio::test]
    async fn kit_tool_choices_are_atomic_and_scoped_to_the_installation_and_being() {
        let root = TestKits::new();
        let kits = TestKits::new();
        let path = kits
            .install("notes", "PORTAL_TEST_KIT_TOKEN=test")
            .join("manifest.json");
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        manifest["tools"].as_array_mut().unwrap().push(json!({
            "name":"edit", "description":"Edit", "params":{"type":"object"}
        }));
        fs::write(&path, manifest.to_string()).unwrap();
        let host = open(&root, &kits, true, "a").await;
        let initial = host.local_tools("kit", None).await.unwrap();
        let id = initial[0]["choice"]["id"].as_str().unwrap();
        let old = host.external_permit("notes_edit").await.unwrap().unwrap();
        let edit = ["edit".to_owned()];
        let disable = ToolChange::Tools(&edit, false);
        let changed = host
            .local_tools("kit", Some((id, 0, disable)))
            .await
            .unwrap();
        assert_eq!(changed[0]["tools"][1]["enabled"], false);
        assert!(host.external_permit("notes_edit").await.is_err());
        assert!(host.external_permit("notes_ping").await.is_ok());
        assert!(host
            .verify_installation(Some("notes"), &old.permit)
            .await
            .is_err());
        assert!(host
            .local_tools("kit", Some((id, 0, ToolChange::App(false))))
            .await
            .is_err());
        let invalid = ["ping".to_owned(), "missing".to_owned()];
        assert!(host
            .local_tools("kit", Some((id, 1, ToolChange::Tools(&invalid, false))))
            .await
            .is_err());
        assert_eq!(host.local_tools("kit", None).await.unwrap(), changed);
        host.local_tools("kit", Some((id, 1, ToolChange::App(false))))
            .await
            .unwrap();
        assert!(host.external_permit("notes_ping").await.is_err());
        drop(host);

        let other = open(&root, &kits, true, "b").await;
        assert!(other.external_permit("notes_edit").await.is_ok());
        assert!(other
            .local_tools("kit", Some((id, 2, disable)))
            .await
            .is_err());
        drop(other);
        let host = open(&root, &kits, true, "a").await;
        host.local_tools("kit", Some((id, 2, ToolChange::App(true))))
            .await
            .unwrap();
        host.refresh_kits(true).await.unwrap();
        assert!(host.external_permit("notes_edit").await.is_err());
        assert!(host.external_permit("notes_ping").await.is_ok());
        let ping = ["ping".to_owned()];
        host.local_tools("kit", Some((id, 3, ToolChange::Tools(&ping, false))))
            .await
            .unwrap();
        assert!(host
            .list_tools()
            .await
            .iter()
            .all(|tool| !tool.name.starts_with("notes_")));
        let all = ["ping".to_owned(), "edit".to_owned()];
        let enable = ToolChange::Tools(&all, true);
        let restored = host
            .local_tools("kit", Some((id, 4, enable)))
            .await
            .unwrap();
        assert_eq!(restored[0]["choice"]["revision"], 5);
        assert!(host.external_permit("notes_edit").await.is_ok());
        assert!(host.external_permit("notes_ping").await.is_ok());
        manifest["version"] = json!("2.0.0");
        fs::write(path, manifest.to_string()).unwrap();
        assert!(host
            .local_tools("kit", Some((id, 5, disable)))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn legacy_disable_is_scoped_and_only_runs_once() {
        let root = TestKits::new();
        let kits = TestKits::new();
        let one = kits.install("first", "PORTAL_TEST_KIT_TOKEN=credential");
        kits.install("second", "PORTAL_TEST_KIT_TOKEN=other");
        let host = open(&root, &kits, false, "a").await;
        let list = host.local_tools("kit", None).await.unwrap();
        assert_eq!(list.as_array().unwrap().len(), 2);
        assert!(!list.to_string().contains("credential"));
        assert!(list
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["choice"]["enabled"] == false));
        let id = list
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "first")
            .unwrap()["choice"]["id"]
            .as_str()
            .unwrap();
        assert!(host.external_permit("first_ping").await.is_err());
        host.local_tools("kit", Some((id, 0, ToolChange::App(true))))
            .await
            .unwrap();
        let permit = host.external_permit("first_ping").await.unwrap().unwrap();
        assert!(permit.kit);
        assert_eq!(permit.app, "first");
        assert_eq!(permit.tool.name, "ping");
        assert!(host.external_permit("second_ping").await.is_err());
        assert!(host
            .local_tools("kit", Some((id, 0, ToolChange::App(false))))
            .await
            .is_err());
        drop(host);
        kits.install("third", "PORTAL_TEST_KIT_TOKEN=another");
        let host = open(&root, &kits, false, "a").await;
        assert!(host.external_permit("third_ping").await.is_ok());
        assert_eq!(
            host.external_permit("first_ping").await.unwrap().unwrap(),
            permit
        );
        host.local_tools("kit", Some((id, 1, ToolChange::App(false))))
            .await
            .unwrap();
        host.local_tools("kit", Some((id, 2, ToolChange::App(true))))
            .await
            .unwrap();
        assert!(host
            .verify_installation(Some("first"), &permit.permit)
            .await
            .is_err());
        let path = one.join("manifest.json");
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        manifest["tools"][0]["params"]["required"] = json!(["another"]);
        fs::write(path, manifest.to_string()).unwrap();
        assert!(host
            .local_tools("kit", Some((id, 3, ToolChange::App(false))))
            .await
            .is_err());
        host.refresh_kits(false).await.unwrap();
        assert!(host.external_permit("first_ping").await.is_err());
        drop(host);
        let host = open(&root, &kits, true, "b").await;
        assert!(host.external_permit("second_ping").await.is_ok());
        assert!(host
            .local_tools("kit", Some((id, 3, ToolChange::App(false))))
            .await
            .is_err());
        drop(host);
        let host = open(&root, &kits, true, "a").await;
        assert!(host.external_permit("second_ping").await.is_err());
    }

    #[tokio::test]
    async fn broken_custom_inventory_never_completes_migration_or_reuses_an_approval() {
        let root = TestKits::new();
        let kits = TestKits::new();
        let dir = root.0.join("tools");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mcp.toml");
        fs::write(&file, "[[").unwrap();
        let host = open(&root, &kits, false, "a").await;
        assert!(host.local_tools("custom", None).await.is_err());
        let text = r#"[[servers]]
name="alpha"
command=["runtime","tool"]
env={ TOKEN="fixture-secret", EXTRA="test" }
[[servers]]
name="other"
command=["other"]
"#;
        fs::write(&file, text).unwrap();
        let list = host.local_tools("custom", None).await.unwrap();
        assert!(!list.to_string().contains("fixture-secret"));
        assert!(host.reload_scope().await.unwrap().is_empty());
        let id = list[0]["choice"]["id"].as_str().unwrap();
        host.local_tools("custom", Some((id, 0, ToolChange::App(true))))
            .await
            .unwrap();
        let scope = host.reload_scope().await.unwrap();
        assert_eq!(scope.len(), 1);
        fs::write(&file, text.replace("runtime", "different")).unwrap();
        assert!(host.reload_scope().await.unwrap().is_empty());
        assert!(host.start_custom(Some(&scope)).await.is_err());
        assert!(host
            .local_tools("custom", Some((id, 1, ToolChange::App(false))))
            .await
            .is_err());
        assert!(host.local_tools("unknown", None).await.is_err());
    }
}
