//! Shared secret-path policy for file tools and both OS shell sandboxes.
pub(crate) const SECRET_NAMES: &[&str] = &[
    ".ssh", ".aws", ".azure", ".gnupg", ".portal-client.json", "connection.json", "connection.json.tmp", "auth.json",
];

pub(crate) fn is_secret_name(name: &str) -> bool {
    let normalized = name.to_ascii_lowercase();
    let normalized = normalized.trim_end_matches(['.', ' ']);
    SECRET_NAMES.contains(&normalized) || normalized.starts_with(".env")
}

pub(crate) fn desktop_profile() -> Option<std::path::PathBuf> {
    let registration = std::env::var_os("HEART_PORTAL_CLIENT_FILE")?;
    Some(std::path::Path::new(&registration).parent()?.to_owned())
}

// These pre-keyring records remain available for Desktop upgrades. A file
// approval or full access to the workspace does not make them task outputs.
pub(crate) fn check_town_pairing(path: &std::path::Path) -> anyhow::Result<()> {
    let Some(profile) = desktop_profile() else { return Ok(()) };
    let protected = path.ancestors().any(|part| {
        let Some(leaf) = part.file_name() else { return false };
        let name = leaf.to_string_lossy().to_ascii_lowercase();
        let name = name.trim_end_matches(['.', ' ']);
        name.starts_with("town-credential")
            && (name.ends_with(".json") || name.ends_with(".json.tmp"))
            && part.parent().is_some_and(|dir| same_file::is_same_file(dir, &profile).unwrap_or(false))
    });
    anyhow::ensure!(!protected, "Desktop owns Town pairings.");
    Ok(())
}
