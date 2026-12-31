//! Desktop names a saved profile or the shared Being gateway. Only the current
//! worker receives its route and key. Receipts keep just the selection.
use super::{ModelChoice, ModelConfigUpdate};
use crate::config::{SubagentCatalog, SubagentConfig, SubagentModelConfig};
use crate::relay_client::{Connection, RelayAuth};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelSelection {
    pub provider: String,
    pub model: String,
}

/// An omitted field follows the parent, an explicit null returns to the default.
#[derive(Default, Deserialize)]
#[serde(untagged)]
pub(crate) enum RequestedModel {
    Profile(ModelSelection),
    CurrentDefault,
    #[default]
    #[serde(skip)]
    Inherit,
}

impl RequestedModel {
    pub(super) fn resolve(self, parent: Option<&ModelSelection>) -> Option<ModelSelection> {
        match self {
            Self::Profile(selection) => Some(selection),
            Self::CurrentDefault => None,
            Self::Inherit => parent.cloned(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProfileRoute {
    base_url: Option<String>,
    api: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    heart_env: Option<&'static str>,
}

/// Only the built-in Pi worker may receive this process's Being credential.
/// The opaque Heart directory identifies the catalog, not the gateway route.
pub(crate) struct RelayModels {
    endpoint: String,
    gateway: String,
    env: &'static str,
    auth: reqwest::header::HeaderValue,
}

impl RelayModels {
    pub(crate) fn prepare(
        relay: &Connection,
        config: &mut SubagentConfig,
        catalog: SubagentCatalog,
        requested: bool,
        env: Option<&str>,
    ) -> Option<Self> {
        // Never initialize a daemon or a tool host with a saved gateway key.
        config.model = Default::default();
        config.enabled &= requested;
        if !config.enabled {
            return None;
        }
        let binding = match (
            relay.host.as_str(),
            env,
            &relay.auth,
            &relay.client_endpoint,
        ) {
            ("api.beings.global", Some("cn"), RelayAuth::Header(auth), Some(endpoint))
            | ("echo.beings.town", Some("pre"), RelayAuth::Header(auth), Some(endpoint))
                if relay.being_id.len() <= 128 =>
            {
                Self {
                    endpoint: endpoint.clone(),
                    gateway: format!("https://101.132.86.87/llm/{}/v1", relay.being_id),
                    env: if relay.host == "api.beings.global" {
                        "cn"
                    } else {
                        "pre"
                    },
                    auth: auth.clone(),
                }
            }
            _ => {
                config.enabled = false;
                return None;
            }
        };
        let Ok(default) = binding.resolve(config, catalog, None) else {
            config.enabled = false;
            return None;
        };
        // Status only needs the public selection. Every task resolves its own
        // profile from disk, including after a live edit or an approval wait.
        config.model.provider = default.provider;
        config.model.model = default.model;
        config.model.thinking = default.thinking;
        config.eager = false;
        config.auto_install = false;
        Some(binding)
    }

    pub(super) fn resolve(
        &self,
        config: &SubagentConfig,
        catalog: SubagentCatalog,
        selection: Option<&ModelSelection>,
    ) -> Result<ModelChoice> {
        anyhow::ensure!(
            config.enabled
                && config.inherit_model
                && config.command.is_none()
                && catalog.inherited_from.as_ref() == Some(&self.endpoint)
                && catalog.validated_at.is_some_and(|stamp| stamp > 0)
                && catalog.default_profile.is_some(),
            "No verified Desktop model catalog for this Relay connection"
        );
        catalog.resolve_with(selection, Some(self))
    }
}

impl SubagentCatalog {
    pub(super) fn resolve(self, selection: Option<&ModelSelection>) -> Result<ModelChoice> {
        self.resolve_with(selection, None)
    }

    fn resolve_with(
        self,
        selection: Option<&ModelSelection>,
        relay: Option<&RelayModels>,
    ) -> Result<ModelChoice> {
        let unavailable =
            "Selected subagent model is unavailable. Refresh the saved models and select again.";
        let is_gateway = |route: &SubagentModelConfig| {
            route.provider.as_deref() == Some("portal-custom")
                && route.api.as_deref() == Some("openai-completions")
                && route.api_key.as_deref().is_some_and(|key| !key.is_empty())
        };
        let gateway = selection.filter(|s| s.provider == "self-hosted");
        let (mut route, self_hosted) = if let Some(selected) = gateway {
            // Only a Desktop-managed gateway may accept a different model ID.
            // A custom profile, even the default, must always match exactly.
            let mut route = self
                .profiles
                .into_iter()
                .filter(|p| p.self_hosted)
                .max_by_key(|p| {
                    (
                        p.model.model.as_ref() == Some(&selected.model),
                        self.default_profile.as_ref() == Some(&p.id),
                    )
                })
                .map(|p| p.model)
                .or(self.self_hosted_gateway)
                .context(unavailable)?;
            anyhow::ensure!(
                !selected.model.is_empty()
                    // Match the Desktop catalog’s JavaScript string length limit.
                    && selected.model.encode_utf16().count() <= 256
                    && !selected.model.chars().any(char::is_control),
                unavailable
            );
            route.model = Some(selected.model.clone());
            (route, true)
        } else {
            let id = match selection {
                Some(model) => &model.provider,
                None => self
                    .default_profile
                    .as_ref()
                    .context("Missing default model profile")?,
            };
            let mut profiles = self.profiles.into_iter().filter(|p| p.id == *id);
            let profile = profiles.next().context(unavailable)?;
            let model_id = profile.model.model.as_deref().context(unavailable)?;
            anyhow::ensure!(
                !profile.id.is_empty()
                    && profile.id.is_ascii()
                    && profiles.next().is_none()
                    && selection.is_none_or(|selected| selected.model == model_id),
                unavailable
            );
            (profile.model, profile.self_hosted)
        };
        if let Some(binding) = relay.filter(|_| self_hosted) {
            anyhow::ensure!(
                route.base_url.as_ref() == Some(&binding.gateway)
                    && route.provider.as_deref() == Some("portal-custom")
                    && route.api.as_deref() == Some("openai-completions"),
                unavailable
            );
            route.api_key = Some(binding.auth.to_str()?.to_owned());
        }
        anyhow::ensure!(gateway.is_none() || is_gateway(&route), unavailable);
        // Only the saved gateway default may ask the server to choose a model.
        let managed_default = selection.is_none() && self_hosted && is_gateway(&route);
        anyhow::ensure!(
            managed_default || route.model.as_deref() != Some(""),
            unavailable
        );
        let model = ModelConfigUpdate::default().apply_to_route(&route, managed_default)?;
        let provider = model
            .provider
            .context("Missing provider in selected model profile")?;
        anyhow::ensure!(
            provider == "portal-custom" || (model.base_url.is_none() && model.api.is_none()),
            "Custom model profiles require provider portal-custom"
        );
        Ok(ModelChoice {
            managed_default,
            provider: Some(provider),
            model: model.model,
            thinking: model.thinking,
            api_key: model.api_key,
            profile: Some(ProfileRoute {
                base_url: model.base_url,
                api: model.api,
                heart_env: self_hosted.then(|| match relay {
                    Some(binding) => binding.env,
                    None => match std::env::var("HEART_PORTAL_MODEL_ENV").as_deref() {
                        Ok("cn") => "cn",
                        _ => "pre",
                    },
                }),
            }),
        })
    }
}
