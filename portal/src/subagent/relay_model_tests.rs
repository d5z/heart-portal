use super::*;
use crate::relay_client::Connection;
use std::{ffi::OsStr, fs};

const CN: &str = "https://api.beings.global/Shard/Ab%63/";
const PRE: &str = "https://echo.beings.town/SameID";

fn connection(endpoint: &str, credential: &str) -> Connection {
    Connection::desktop(
        endpoint,
        (endpoint == CN).then_some(OsStr::new("SameID")),
        None,
        credential.as_bytes(),
    )
    .unwrap()
}

fn catalog(endpoint: &str) -> String {
    format!(
        r#"[subagent]
enabled = true
inherit_model = true
inherited_from = "{endpoint}"
validated_at = 1
default_profile = "saved"

[subagent.model]
provider = "portal-custom"
model = "obsolete"
api_key = "old-loom-key"

[[subagent.profiles]]
id = "saved"
self_hosted = true
provider = "portal-custom"
model = ""
base_url = "https://101.132.86.87/llm/SameID/v1"
api = "openai-completions"

[[subagent.profiles]]
id = "custom"
provider = "portal-custom"
model = "local"
api_key = "custom-key"
base_url = "https://example.org/models"
api = "openai-completions"
"#
    )
}

#[tokio::test]
async fn relay_models_bind_each_worker_to_its_own_login_and_reload_live_profiles() {
    let mut managers = vec![];
    for (env, endpoint, key) in [("cn", CN, "current-cn"), ("pre", PRE, "current-pre")] {
        let workspace = tests::temp_workspace(env);
        let original = if env == "cn" {
            catalog(endpoint)
                .replace("model = \"\"", "model = \"default\"")
                .replace(
                    "model = \"obsolete\"\napi_key = \"old-loom-key\"",
                    "model = \"default\"",
                )
        } else {
            catalog(endpoint)
        };
        let file = tests::write_config(&workspace, &original);
        let (mut config, profiles) =
            PortalConfig::load_with_catalog(file.to_str().unwrap()).unwrap();
        config.security.workspace_root = workspace.clone();
        config.kits_enabled = false;
        config.subagent.state_dir = Some(workspace.join("state").display().to_string());
        let models = RelayModels::prepare(
            &connection(endpoint, key),
            &mut config.subagent,
            profiles,
            true,
            Some(env),
        )
        .unwrap();
        assert!(config.subagent.enabled);
        assert!(!config.subagent.auto_install);
        assert_eq!(config.subagent.model.api_key, None);
        assert_eq!(
            config.subagent.model.model.as_deref(),
            Some(if env == "cn" { "default" } else { "" })
        );
        let mut manager = crate::tools::ToolHost::new(&config).subagent;
        Arc::get_mut(&mut manager).unwrap().relay_models = Some(models);
        if std::env::var_os("HEART_PORTAL_RUNTIME_DIR").is_some() {
            manager.initialize().await;
            assert!(manager.is_available() && manager.daemon().has_builtin_runner());
        }
        assert!(!manager.needs_setup());
        assert!(manager.daemon().config().api_key.is_none());
        managers.push((manager, env, workspace, file, original, key));
    }

    let explicit = profiles::ModelSelection {
        provider: "self-hosted".to_owned(),
        model: "another-model".to_owned(),
    };
    for (manager, env, workspace, file, original, key) in managers {
        let default = manager.desktop_model(true, None).await.unwrap().unwrap();
        assert!(default.managed_default);
        assert_eq!(default.api_key.as_deref(), Some(key));
        assert_eq!(json!(default.profile)["heartEnv"], env);
        let public = manager.status(None, None, None).await.unwrap().to_string();
        assert!(!public.contains(key) && !public.contains("old-loom-key"));
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
        assert!(manager.desktop_model(false, None).await.is_err());

        // Simulate a live switch to a custom-only catalog with a legacy saved
        // gateway key. The current login must override that key on selection.
        let edited = original
            .replace(
                "default_profile = \"saved\"",
                "default_profile = \"custom\"",
            )
            .replace(
                "[[subagent.profiles]]\nid = \"saved\"\nself_hosted = true",
                "[subagent.self_hosted_gateway]\napi_key = \"stale-token\"",
            );
        fs::write(&file, &edited).unwrap();
        let custom = manager.desktop_model(true, None).await.unwrap().unwrap();
        assert_eq!(custom.api_key.as_deref(), Some("custom-key"));
        assert!(json!(custom.profile).get("heartEnv").is_none());
        let selected = manager
            .desktop_model(true, Some(&explicit))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(selected.model.as_deref(), Some("another-model"));
        assert_eq!(selected.api_key.as_deref(), Some(key));
        assert_eq!(json!(selected.profile)["heartEnv"], env);
        assert_eq!(fs::read_to_string(&file).unwrap(), edited);
        for invalid in [
            edited.replace("101.132.86.87", "example.org"),
            edited.replace("/SameID/v1", "/other/v1"),
            edited.replace("openai-completions", "openai-responses"),
            edited.replace("inherited_from", "other_endpoint"),
            edited.replace("enabled = true", "enabled = false"),
            edited.replace("inherit_model = true", "inherit_model = false"),
            edited.replace("validated_at = 1", "validated_at = 0"),
            edited.replace("default_profile", "no_selection"),
            "[subagent.model]\napi_key = \"stale-key\"".to_string(),
        ] {
            fs::write(&file, invalid).unwrap();
            assert!(manager.desktop_model(true, Some(&explicit)).await.is_err());
        }
        assert!(manager.desktop_model(true, None).await.is_err());
        manager.shutdown().await;
        fs::remove_dir_all(workspace).unwrap();
    }
}

#[test]
fn relay_models_require_desktop_opt_in_and_a_matching_verified_catalog() {
    let workspace = tests::temp_workspace("relay-disabled");
    let relay = connection(CN, "fixture-secret");
    let valid = catalog(CN);
    for (requested, env, body) in [
        (false, Some("cn"), valid.clone()),
        (true, Some("pre"), valid.clone()),
        (true, None, valid.clone()),
        (true, Some("cn"), catalog(PRE)),
        (
            true,
            Some("cn"),
            valid.replace("enabled = true", "enabled = false"),
        ),
        (
            true,
            Some("cn"),
            valid.replace("validated_at = 1", "command = ['pi']\nvalidated_at = 1"),
        ),
        (true, Some("cn"), valid.replace("validated_at = 1", "")),
        (
            true,
            Some("cn"),
            valid.replace(
                "default_profile = \"saved\"",
                "default_profile = \"missing\"",
            ),
        ),
        (true, Some("cn"), valid.replace("SameID/v1", "another/v1")),
    ] {
        let file = tests::write_config(&workspace, &body);
        let (mut config, profiles) =
            PortalConfig::load_with_catalog(file.to_str().unwrap()).unwrap();
        assert!(
            RelayModels::prepare(&relay, &mut config.subagent, profiles, requested, env).is_none()
        );
        assert!(!config.subagent.enabled && !config.subagent.model.is_configured());
        assert!(config.tools.file && config.tools.exec);
        assert_eq!(fs::read_to_string(file).unwrap(), body);
    }
    fs::remove_dir_all(workspace).unwrap();
}
