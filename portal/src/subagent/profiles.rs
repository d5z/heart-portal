//! Desktop names a saved profile or the shared Being gateway. Only the current
//! worker receives its route and key. Receipts keep just the selection.
use super::{ModelChoice, ModelConfigUpdate};
use crate::config::{SubagentCatalog, SubagentModelConfig};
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

impl SubagentCatalog {
    pub(super) fn resolve(self, selection: Option<&ModelSelection>) -> Result<ModelChoice> {
        let unavailable =
            "Selected subagent model is unavailable. Refresh the saved models and select again.";
        let is_gateway = |route: &SubagentModelConfig| {
            route.provider.as_deref() == Some("portal-custom")
                && route.api.as_deref() == Some("openai-completions")
                && route.api_key.as_deref().is_some_and(|key| !key.is_empty())
        };
        let gateway = selection.filter(|s| s.provider == "self-hosted");
        let (route, self_hosted) = if let Some(selected) = gateway {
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
                is_gateway(&route)
                    && !selected.model.is_empty()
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
                heart_env: self_hosted.then(|| {
                    match std::env::var("HEART_PORTAL_MODEL_ENV").as_deref() {
                        Ok("cn") => "cn",
                        _ => "pre",
                    }
                }),
            }),
        })
    }
}
