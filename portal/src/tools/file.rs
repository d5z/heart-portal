//! File tools — read, write, list.

use crate::config::PortalConfig;
use anyhow::{Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use tracing::debug;

const UTF8: &str = "utf8";
const UTF8_ALIAS: &str = "utf-8";
const UTF8_SIG: &str = "utf-8-sig";
const BASE64: &str = "base64";
const BOM: &str = "\u{feff}";
pub(super) const WRITE_ENCODINGS: &[&str] = &[UTF8, UTF8_ALIAS, UTF8_SIG, BASE64];

// Serialize mutations of the same canonical file, while unrelated files remain concurrent.
fn mutation_lock(path: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, value| value.strong_count() > 0);
    if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(path.to_path_buf(), Arc::downgrade(&lock));
    lock
}

async fn bounded_bytes(config: &PortalConfig, path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    let path = path.to_path_buf();
    let unrestricted = config.security.permission_mode == crate::config::PermissionMode::FullAccess;
    tokio::task::spawn_blocking(move || if unrestricted {
        crate::bounded_file::read(&path, limit)
    } else { crate::bounded_file::read_single_link(&path, limit) }).await?
}

fn checksum(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn check_revision(arguments: &Value, bytes: &[u8]) -> Result<()> {
    if let Some(expected) = arguments.get("expected_sha256") {
        anyhow::ensure!(
            expected.as_str().is_some_and(|hash| hash.eq_ignore_ascii_case(&checksum(bytes))),
            "file_conflict: File changed since it was read. Read it again and reapply only the intended edits."
        );
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Commit<'a> {
    pub delivery: Option<&'a crate::subagent::ledger::Delivery>,
    pub scope: Option<(&'a crate::permissions::Store, i64)>,
    pub mode_revision: Option<i64>,
    pub chat: Option<&'a crate::permissions::chat::Binding>,
    pub shared: Option<tokio::sync::watch::Receiver<()>>,
}

impl Commit<'_> {
    pub(super) fn check(&self) -> Result<()> {
        anyhow::ensure!(self.shared.as_ref().is_none_or(|grant| grant.has_changed().is_ok()),
            "Shared permission revoked before file submission");
        if let Some((store, revision)) = self.scope {
            anyhow::ensure!(store.current_revision()? == revision
                && self.mode_revision.is_none_or(|expected| expected == store.access_mode().revision)
                && self.chat.is_none_or(|chat| store.chats.current(chat)),
                "Permissions or chat changed before file submission. Review the operation again.");
        }
        Ok(())
    }

    pub(crate) async fn read(&self, config: &PortalConfig, tool: &str, args: Value) -> Result<Value> {
        let operation = async {
            let filter = || self.scope.map(|(store, _)| store.file_filter(
                config.security.permission_mode == crate::config::PermissionMode::FullAccess)).transpose();
            match tool {
                "portal_file_read" => read(config, args).await,
                "portal_file_list" => list(config, args, filter()?).await,
                "portal_search" => super::search::search(config, args, filter()?).await,
                _ => anyhow::bail!("Unsupported file read"),
            }
        };
        let Some((store, revision)) = self.scope else { return operation.await };
        let mode = store.access_mode();
        self.check()?;
        let read = store.guard_read(mode, revision, operation);
        let value = if let Some(mut grant) = self.shared.clone() {
            tokio::select! {
                biased;
                _ = grant.changed() => anyhow::bail!("Shared permission revoked during read"),
                result = read => result?,
            }
        } else { read.await? };
        self.check()?;
        Ok(value)
    }

    async fn claim(&self) -> Result<()> {
        self.check()?;
        if let Some(task) = self.delivery {
            task.claim_existing().await?;
        }
        self.check()
    }
}

async fn atomic_write(path: &Path, bytes: &[u8], reviewed: Option<&ReviewedTarget>, commit: &Commit<'_>) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    struct Temporary(PathBuf);
    impl Drop for Temporary {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let temp =
        Temporary(path.with_file_name(format!(".portal-write-{}.tmp", uuid::Uuid::new_v4())));
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp.0)
        .await?;
    if let Ok(metadata) = tokio::fs::metadata(path).await {
        file.set_permissions(metadata.permissions()).await?;
    }
    file.write_all(bytes).await?;
    file.sync_all().await?;
    drop(file);
    if let Some(reviewed) = reviewed {
        reviewed.check(path).map_err(std::io::Error::other)?;
    }
    commit.claim().await.map_err(std::io::Error::other)?;
    if let Some(reviewed) = reviewed {
        reviewed.check(path).map_err(std::io::Error::other)?;
    }
    tokio::fs::rename(&temp.0, path).await?;
    Ok(())
}

#[cfg(windows)]
fn overwrite_hint(error: &std::io::Error) -> &'static str {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION) =>
            " 目标文件可能正被其他程序占用，请关闭后重试。",
        Some(ERROR_ACCESS_DENIED) =>
            " 请检查目标文件是否已在其他程序中打开，以及是否有权限替换该文件。",
        _ => "",
    }
}

fn write_result(path: &Path, bytes: &[u8], message: String) -> Value {
    let link = url::Url::from_file_path(path)
        .ok()
        .map(|url| format!("[预览文件]({url})"));
    serde_json::json!({
        "content": [{"type":"text", "text": format!("{}{}", message, link.as_ref().map(|link| format!("\n{link}")).unwrap_or_default())}],
        "path": path, "bytes": bytes.len(), "sha256": checksum(bytes), "preview_link": link
    })
}

/// File/search tools are exposed only after `PortalConfig::prepare_workspace`.
/// Reject an unprepared relative root instead of trying to reinterpret it
/// relative to the process working directory and weakening the sandbox.
fn prepared_workspace_root(config: &PortalConfig) -> Result<&Path> {
    let root = config.security.workspace_root.as_path();
    anyhow::ensure!(!root.as_os_str().is_empty(), "workspace root is empty");
    anyhow::ensure!(
        root.is_absolute(),
        "workspace root is not prepared: {}",
        root.display()
    );
    Ok(root)
}

pub(crate) fn canonical_workspace_root(config: &PortalConfig) -> Result<PathBuf> {
    let root = prepared_workspace_root(config)?;
    let canonical = root.canonicalize().map_err(|e| {
        anyhow::anyhow!(
            "workspace root cannot be canonicalized ({}): {}",
            root.display(),
            e
        )
    })?;
    anyhow::ensure!(canonical.is_dir(), "workspace root is not a directory");
    Ok(canonical)
}

/// Resolve a path relative to workspace root. Prevent logical `..` traversal only.
pub(crate) fn resolve_path_logical(config: &PortalConfig, path_str: &str) -> Result<PathBuf> {
    let root = prepared_workspace_root(config)?;
    let path = PathBuf::from(path_str);

    // Build the full path
    let full = if path.is_absolute() {
        path
    } else {
        root.join(path_str)
    };

    // Normalize: resolve . and .. components without requiring the file to exist.
    // This is critical for write operations on new files.
    let mut normalized = PathBuf::new();
    for component in full.components() {
        match component {
            std::path::Component::ParentDir => {
                // Pop the last component (go up one level)
                if !normalized.pop() {
                    anyhow::bail!("Path traversal: cannot go above root: {}", path_str);
                }
            }
            std::path::Component::CurDir => {
                // Skip "." — it's a no-op
            }
            other => {
                normalized.push(other);
            }
        }
    }

    // Verify the normalized path is within workspace root
    if config.security.permission_mode != crate::config::PermissionMode::FullAccess
        && config.security.approved_file.is_none() && !normalized.starts_with(root) {
        anyhow::bail!(
            "Path outside workspace: {} (resolved to {})",
            path_str,
            normalized.display()
        );
    }

    Ok(normalized)
}

/// Existing path: follow symlinks and ensure the real path stays under workspace.
pub(crate) fn resolve_existing_path(config: &PortalConfig, path_str: &str) -> Result<PathBuf> {
    let logical = resolve_path_logical(config, path_str)?;
    let root_canon = canonical_workspace_root(config)?;
    if !logical.exists() {
        anyhow::bail!("Path does not exist: {}", path_str);
    }
    let c = logical.canonicalize().map_err(|e| {
        anyhow::anyhow!(
            "path cannot be canonicalized ({}): {}",
            logical.display(),
            e
        )
    })?;
    if !path_authorized(config, &c, &root_canon) {
        anyhow::bail!(
            "Path outside workspace: {} (resolved to {})",
            logical.display(),
            c.display()
        );
    }
    Ok(c)
}

/// Write path: walk each path component; if a prefix exists, canonicalize it before creating parents
/// (prevents `create_dir_all` from following a symlink that escapes the workspace).
pub(crate) fn resolve_write_path(config: &PortalConfig, path_str: &str) -> Result<PathBuf> {
    let logical = resolve_path_logical(config, path_str)?;
    if config.security.permission_mode == crate::config::PermissionMode::FullAccess || config.security.approved_file.is_some() {
        // Canonicalize the nearest existing ancestor before creating any parents.
        // A broken symlink is an error, not a new directory to follow later.
        let mut ancestor = logical.as_path();
        let mut suffix = Vec::new();
        loop {
            match std::fs::symlink_metadata(ancestor) {
                Ok(_) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    suffix.push(ancestor.file_name().ok_or_else(|| anyhow::anyhow!("Invalid file path"))?.to_owned());
                    ancestor = ancestor.parent().ok_or_else(|| anyhow::anyhow!("Invalid file path"))?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let mut resolved = ancestor.canonicalize()?;
        for part in suffix.into_iter().rev() { resolved.push(part); }
        anyhow::ensure!(path_authorized(config, &resolved, &canonical_workspace_root(config)?), "File target changed after approval");
        return Ok(resolved);
    }
    let root = prepared_workspace_root(config)?;
    let root_canon = canonical_workspace_root(config)?;
    let rel = logical
        .strip_prefix(root)
        .map_err(|_| anyhow::anyhow!("Path outside workspace: {}", path_str))?;
    let mut cur = root_canon.clone();
    for comp in rel.components() {
        cur.push(comp);
        if cur.exists() {
            let c = cur.canonicalize().map_err(|e| {
                anyhow::anyhow!("path cannot be canonicalized ({}): {}", cur.display(), e)
            })?;
            if !c.starts_with(&root_canon) {
                anyhow::bail!(
                    "Path outside workspace: {} (resolved to {})",
                    logical.display(),
                    c.display()
                );
            }
            cur = c;
        }
    }
    Ok(cur)
}

fn path_authorized(config: &PortalConfig, path: &Path, root: &Path) -> bool {
    if let Some(approved) = &config.security.approved_file { return path == approved; }
    config.security.permission_mode == crate::config::PermissionMode::FullAccess || path.starts_with(root)
}

/// Resolve an approval target without granting access or performing any writes.
pub(crate) fn approval_target(config: &PortalConfig, path: &str, create: bool) -> Result<PathBuf> {
    let mut probe = config.clone();
    probe.security.permission_mode = crate::config::PermissionMode::FullAccess;
    probe.security.approved_file = None;
    let target = if create { resolve_write_path(&probe, path)? } else { resolve_existing_path(&probe, path)? };
    crate::sensitive_paths::check_town_pairing(&target)?;
    Ok(target)
}

pub(crate) fn sensitive_read(config: &PortalConfig, path: &Path) -> Result<bool> {
    let root = canonical_workspace_root(config)?;
    let relative = path.strip_prefix(&root).unwrap_or(path);
    let secret = relative.components().any(|part|
        crate::sensitive_paths::is_secret_name(&part.as_os_str().to_string_lossy()));
    Ok(secret || config.config_path.as_ref().map(|p| p.canonicalize()).transpose()?.as_deref() == Some(path))
}

pub(crate) fn validate_write_components(relative: &Path) -> Result<()> {
    for part in relative.components() {
        let raw = part.as_os_str().to_string_lossy().to_ascii_lowercase();
        let name = raw.trim_end_matches(['.', ' ']);
        anyhow::ensure!(!name.contains(':') && !matches!(name, ".git" | ".codex" | ".agents" | "portal.toml" | "desktop-portal.toml" | "mcp.toml") && !crate::sensitive_paths::is_secret_name(name),
            "Protected configuration cannot be changed in supervised mode");
    }
    Ok(())
}

/// Keep the selected root's own name and everything below it. For an
/// unrelated target only the filesystem prefix is outside the check.
fn validate_location_components(root: &Path, target: &Path) -> Result<()> {
    let prefix = root.parent().filter(|_| target.starts_with(root))
        .unwrap_or_else(|| target.ancestors().last().unwrap());
    validate_write_components(target.strip_prefix(prefix)?)
}

/// Desktop resolves the current Being's registered project. Its root only
/// bounds the component check; it never grants access or changes the cwd.
pub(crate) async fn registered_project_location(client: &dyn super::client::ClientHandler, target: &Path) -> bool {
    // A proposed file and its parents may not exist yet. Query a real
    // directory, then check the entire resolved target including the suffix.
    let Some(dir) = target.ancestors().find(|path| path.is_dir()) else { return false };
    let Ok(args) = serde_json::to_string(dir) else { return false };
    let Ok(response) = client.handle_client_command("workdir-check", &args, None).await else { return false };
    let Ok(reply) = serde_json::from_str::<Value>(&response) else { return false };
    let Some(project) = reply["projectRoot"].as_str().filter(|_| reply["allowed"] == true) else { return false };
    let Ok(root) = Path::new(project).canonicalize() else { return false };
    dir.starts_with(&root) && validate_location_components(&root, target).is_ok()
}

/// Main chat and Pi can check an external project selected during a call.
/// Keep the original protections inside the active workspace or task root.
pub(crate) async fn validate_desktop_location(
    config: &PortalConfig, target: &Path, projects: Option<&dyn super::client::ClientHandler>,
) -> Result<()> {
    let root = canonical_workspace_root(config)?;
    let inside = target.starts_with(&root);
    anyhow::ensure!(!config.security.protected_workdir || !inside, "Protected task directory");
    let check = validate_location_components(&root, target);
    if let (Err(_), Some(client)) = (&check, projects) {
        if !inside && registered_project_location(client, target).await {
            return Ok(());
        }
    }
    check
}

pub(crate) fn authorize_write(config: &PortalConfig, path: &Path) -> Result<()> {
    use crate::config::PermissionMode;
    crate::sensitive_paths::check_town_pairing(path)?;
    anyhow::ensure!(config.security.permission_mode != PermissionMode::ReadOnly, "Read-only permission mode");
    if config.security.approved_file.as_deref() == Some(path) {
        // A single-file consent must not replace Desktop's policy, including
        // restoring a previously valid full-access decision.
        if let Some(registration) = std::env::var_os("HEART_PORTAL_CLIENT_FILE") {
            let profile = Path::new(&registration).parent().context("Missing Desktop profile directory")?;
            for name in ["connection.json", "connection.json.tmp", "work-agent-connections.json", "work-agent-connections.json.tmp"] {
                let in_profile = path.ancestors().any(|part|
                    part.file_name().is_some_and(|leaf| leaf.to_string_lossy().eq_ignore_ascii_case(name))
                    && part.parent().is_some_and(|parent| same_file::is_same_file(parent, profile).unwrap_or(false)));
                anyhow::ensure!(!in_profile && !same_file::is_same_file(path, profile.join(name)).unwrap_or(false),
                    "Change Desktop permissions through the Desktop settings");
            }
        }
        return Ok(());
    }
    if config.security.permission_mode == PermissionMode::FullAccess { return Ok(()); }
    let root = canonical_workspace_root(config)?;
    let relative = path.strip_prefix(&root)?;
    validate_write_components(relative)?;
    if let Some(config_path) = &config.config_path {
        let canonical = config_path.canonicalize()?;
        anyhow::ensure!(path != canonical, "Cannot change active Portal configuration in supervised mode");
    }
    Ok(())
}

// Append mutates the existing file object; canonical paths do not reveal other
// hard links to protected configuration or files outside the workspace. Inspect
// the actual opened handle before writing, rather than performing another lookup.
async fn authorize_append(config: &PortalConfig, file: &tokio::fs::File) -> Result<()> {
    if config.security.permission_mode == crate::config::PermissionMode::FullAccess {
        return Ok(());
    }
    #[cfg(unix)]
    let links = {
        use std::os::unix::fs::MetadataExt;
        file.metadata().await?.nlink()
    };
    #[cfg(windows)]
    let links = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        info.nNumberOfLinks as u64
    };
    #[cfg(not(any(unix, windows)))]
    let links = 0;
    anyhow::ensure!(links == 1, "Cannot append to a hard-linked file in supervised mode");
    Ok(())
}

/// Convert literal backslash escape sequences to their byte values.
/// Compensates for upstream DSL parsers that consume backslashes during JSON serialization.
pub(crate) fn unescape_backslash_sequences(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => result.push('\n'),
                Some('t') => result.push('\t'),
                Some('r') => result.push('\r'),
                Some('\\') => result.push('\\'),
                Some('0') => result.push('\0'),
                Some(other) => {
                    result.push('\\');
                    result.push(other);
                }
                None => result.push('\\'),
            }
        } else {
            result.push(c);
        }
    }
    result
}

/// Image extensions → MIME type mapping.
fn image_mime_type(ext: &str) -> Option<&'static str> {
    match ext.to_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

/// Max image file size for base64 encoding (10MB — screenshots can be 4-6MB).
const MAX_IMAGE_SIZE: usize = 10 * 1024 * 1024;

pub async fn read(config: &PortalConfig, arguments: Value) -> Result<Value> {
    let path_str = arguments
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Missing 'path' argument"))?;

    let path = resolve_existing_path(config, path_str)?;
    debug!("file_read: {}", path.display());

    // Check if this is an image file
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    // SVG is text: apply the same output budget, partial reads and revision hash.
    if let Some(mime) = image_mime_type(ext).filter(|mime| *mime != "image/svg+xml") {
        // Binary read + base64 for images
        let bytes = bounded_bytes(config, &path, MAX_IMAGE_SIZE.min(config.security.max_file_size))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to read {}: {}", path.display(), e))?;

        if bytes.len() > MAX_IMAGE_SIZE {
            anyhow::bail!(
                "Image too large: {} bytes (max: {})",
                bytes.len(),
                MAX_IMAGE_SIZE
            );
        }

        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);

        debug!(
            "file_read: returning image ({}, {} bytes)",
            mime,
            bytes.len()
        );
        return Ok(serde_json::json!({
            "content": [
                { "type": "text", "text": format!("[Image: {} ({} bytes)]", path.display(), bytes.len()) },
                { "type": "image", "data": b64, "mimeType": mime }
            ]
        }));
    }

    // Text file path
    let content = String::from_utf8(bounded_bytes(config, &path, config.security.max_file_size).await?)
        .map_err(|e| anyhow::anyhow!("File is not UTF-8 text ({}): {}", path.display(), e))?;

    if content.len() > config.security.max_file_size {
        anyhow::bail!(
            "File too large: {} bytes (max: {})",
            content.len(),
            config.security.max_file_size
        );
    }

    // Truncate large responses to avoid flooding the being's context
    let max_response_bytes = arguments
        .get("max_bytes")
        .and_then(super::value_as_u64)
        .unwrap_or(100_000)
        .clamp(1, 100_000) as usize;
    let sha256 = checksum(content.as_bytes());

    // Line-based partial read
    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len();

    let offset = arguments
        .get("offset")
        .and_then(super::value_as_u64)
        .map(|v| usize::try_from(v).unwrap_or(usize::MAX))
        .unwrap_or(0); // 0-based line number

    let limit = arguments
        .get("limit")
        .and_then(super::value_as_u64)
        .map(|v| usize::try_from(v).unwrap_or(usize::MAX));

    let (text, truncated) = if offset > 0 || limit.is_some() {
        let start = offset.min(total_lines);
        let end = limit
            .map(|l| start.saturating_add(l).min(total_lines))
            .unwrap_or(total_lines);
        let mut slice = String::new();
        let mut clipped = false;
        for (index, line) in lines[start..end].iter().enumerate() {
            let separator = if index == 0 { "" } else { "\n" };
            if slice.len() + separator.len() + line.len() > max_response_bytes {
                let remaining = max_response_bytes.saturating_sub(slice.len() + separator.len());
                if remaining > 0 {
                    slice.push_str(separator);
                    slice.push_str(super::text::byte_prefix(line, remaining));
                }
                clipped = true;
                break;
            }
            slice.push_str(separator);
            slice.push_str(line);
        }
        let header = if start == end {
            format!("[no lines at offset {offset} with the requested limit; {total_lines} total]\n")
        } else {
            format!("[requested lines {}-{} of {}]\n", start + 1, end, total_lines)
        };
        let notice = if clipped {
            "\n(truncated by max_bytes; narrow offset/limit or increase max_bytes up to 100000.)"
        } else {
            ""
        };
        (
            format!("{}{}{}", header, slice, notice),
            clipped || start > 0 || end < total_lines,
        )
    } else {
        // Existing truncation logic for full read
        if content.len() > max_response_bytes {
            let prefix = super::text::byte_prefix(&content, max_response_bytes);
            (
                format!("{}...\n\n(truncated: showing {}/{} bytes. Use offset/limit to read specific sections.)",
                    prefix, prefix.len(), content.len()),
                true
            )
        } else {
            (content, false)
        }
    };

    let text = if arguments.get("include_metadata").and_then(super::value_as_bool) == Some(true) {
        serde_json::to_string(&serde_json::json!({ "text": text, "sha256": sha256, "total_lines": total_lines, "truncated": truncated }))?
    } else { text };

    Ok(serde_json::json!({
        "content": [{ "type": "text", "text": text }],
        "truncated": truncated,
        "path": path, "sha256": sha256, "total_lines": total_lines
    }))
}

pub(super) fn destination(config: &PortalConfig, source: &Path, args: &Value, copy: bool) -> Result<PathBuf> {
    let destination = match args.get("destination") {
        Some(Value::String(path)) if !path.trim().is_empty() => path.clone(),
        None if copy => format!(
            "inputs/{}",
            source.file_name().unwrap_or_default().to_string_lossy()
        ),
        _ => anyhow::bail!("Missing destination"),
    };
    let mut target_config = config.clone();
    target_config.security.approved_file = None;
    // Copy always stages inside the workspace. A move binds both paths to the approval.
    if copy {
        target_config.security.permission_mode = crate::config::PermissionMode::Supervised;
        if config.security.approved_file.is_some() {
            // ToolHost passes the canonical destination back after approval. On Windows
            // it has a verbatim prefix, unlike the workspace used for user input.
            target_config.security.workspace_root = canonical_workspace_root(config)?;
        }
    } else {
        let resolved = approval_target(config, &destination, true)?;
        if config.security.approved_file.is_some() {
            anyhow::ensure!(
                resolved == Path::new(&destination),
                "Move destination changed after approval"
            );
        }
        target_config.security.approved_file = Some(resolved);
    }
    let target = resolve_write_path(&target_config, &destination)?;
    if copy && config.security.approved_file.is_some() {
        anyhow::ensure!(target == Path::new(&destination), "Copy destination changed after approval");
    }
    authorize_write(&target_config, &target)?;
    Ok(target)
}

// A canonical name alone does not distinguish a replacement at the same path.
// For a new file, pin the nearest existing directory and the missing suffix.
#[derive(PartialEq)]
pub(crate) enum ReviewedTarget {
    File(same_file::Handle, std::time::SystemTime, u64),
    Directory(same_file::Handle),
    New(PathBuf, same_file::Handle),
}

impl ReviewedTarget {
    pub(crate) fn capture(path: &Path, create: bool) -> Result<Self> {
        if create {
            let mut parent = path.parent().context("Missing destination directory")?;
            while !parent.try_exists()? {
                parent = parent.parent().context("Missing destination directory")?;
            }
            anyhow::ensure!(parent.canonicalize()? == parent && parent.is_dir(), "Invalid destination directory");
            return Ok(Self::New(parent.to_owned(), same_file::Handle::from_path(parent)?));
        }
        let metadata = path.symlink_metadata()?;
        anyhow::ensure!(metadata.is_file() || metadata.is_dir(), "Expected a regular file or directory");
        let handle = same_file::Handle::from_path(path)?;
        Self::from_handle(handle)
    }

    fn from_handle(handle: same_file::Handle) -> Result<Self> {
        let info = handle.as_file().metadata()?;
        if info.is_dir() { return Ok(Self::Directory(handle)); }
        anyhow::ensure!(info.is_file(), "Expected an existing regular file");
        Ok(Self::File(handle, info.modified()?, info.len()))
    }

    pub(super) fn check(&self, path: &Path) -> Result<()> {
        anyhow::ensure!(self == &Self::capture(path, matches!(self, Self::New(..)))?,
            "File or directory changed while awaiting confirmation. Review it again.");
        Ok(())
    }
}

async fn create_file(path: &Path, bytes: &[u8], reviewed: Option<&ReviewedTarget>, commit: &Commit<'_>) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let parent = path.parent().context("Missing destination directory")?;
    commit.check()?;
    let delivery = commit.delivery;
    if let Some(task) = delivery {
        task.begin(path, checksum(bytes)).await?;
    }
    let open = async {
        if let Some(reviewed) = reviewed { reviewed.check(path)?; }
        tokio::fs::create_dir_all(parent).await?;
        anyhow::ensure!(parent.canonicalize()? == parent, "File target changed after approval");
        commit.check()?;
        Ok::<_, anyhow::Error>(tokio::fs::OpenOptions::new().write(true).create_new(true).open(path).await?)
    };
    let mut file = match open.await {
        Ok(file) => file,
        Err(error) => {
            if let Some(task) = delivery { task.finish(path, false).await?; }
            return Err(error).context("Could not create a new file. No existing file was replaced");
        }
    };
    // An error after creation leaves the result uncertain. Do not unlink a path
    // which may now refer to somebody else's file, or report a successful save.
    file.write_all(bytes).await?;
    file.sync_all().await?;
    if let Some(task) = delivery { task.finish(path, true).await?; }
    Ok(())
}

pub(crate) async fn copy(config: &PortalConfig, arguments: Value, approved_target: Option<&Path>, reviewed: Option<&ReviewedTarget>, commit: &Commit<'_>) -> Result<Value> {
    let source = arguments.get("path").and_then(Value::as_str).context("Missing source path")?;
    let source = resolve_existing_path(config, source)?;
    let target = destination(config, &source, &arguments, true)?;
    let lock = mutation_lock(&target);
    let _guard = lock.lock().await;
    anyhow::ensure!(approved_target.is_none_or(|p| p == target), "Copy destination changed after approval");
    let bytes = bounded_bytes(config, &source, 128 * 1024 * 1024).await?;
    create_file(&target, &bytes, reviewed, commit).await?;
    Ok(write_result(&target, &bytes, "Input file staged in workspace".into()))
}

#[cfg(test)]
async fn write(config: &PortalConfig, arguments: Value) -> Result<Value> {
    write_content(config, arguments, &Commit::default(), None).await
}

pub(crate) fn validate_creation(arguments:&Value, max_size:usize) -> Result<()> {
    let (bytes, encoding, _) = decode_write(arguments)?;
    let extra = if encoding == UTF8_SIG && !bytes.starts_with(BOM.as_bytes()) { BOM.len() } else { 0 };
    anyhow::ensure!(bytes.len() + extra <= max_size, "Content too large");
    Ok(())
}

fn decode_write(arguments: &Value) -> Result<(Vec<u8>, &str, bool)> {
    let raw_content = arguments
        .get("content")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Missing 'content' argument"))?;

    let unescape = arguments
        .get("unescape")
        .and_then(super::value_as_bool)
        .unwrap_or(false);

    let encoding = match arguments.get("encoding") {
        None => UTF8,
        Some(value) => value.as_str().context("encoding must be a string")?,
    };

    // Decode content based on encoding
    let bytes = match encoding {
        BASE64 => {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(raw_content)
                .map_err(|e| anyhow::anyhow!("Invalid base64 content: {}", e))?
        }
        UTF8 | UTF8_ALIAS | UTF8_SIG => {
            let text = if unescape {
                unescape_backslash_sequences(raw_content)
            } else {
                raw_content.to_string()
            };
            text.into_bytes()
        }
        _ => anyhow::bail!("Unsupported encoding {encoding:?}. Expected one of: {}", WRITE_ENCODINGS.join(", ")),
    };

    Ok((bytes, encoding, unescape))
}

pub(crate) async fn write_content(config: &PortalConfig, arguments: Value, commit: &Commit<'_>, reviewed: Option<ReviewedTarget>) -> Result<Value> {
    let create_only = arguments.get("create_only").and_then(super::value_as_bool).unwrap_or(false);
    let path_str = arguments
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Missing 'path' argument"))?;

    let append = arguments
        .get("append")
        .and_then(super::value_as_bool)
        .unwrap_or(false);

    let (mut bytes, encoding, unescape) = decode_write(&arguments)?;

    let path = resolve_write_path(config, path_str)?;
    authorize_write(config, &path)?;
    anyhow::ensure!(config.security.approved_file.as_deref().is_none_or(|p| p == path), "File target changed after approval");
    let lock = mutation_lock(&path);
    let _guard = lock.lock().await;
    commit.check()?;
    if !create_only {
        if let Some(reviewed) = &reviewed { reviewed.check(&path)?; }
    }
    if encoding == UTF8_SIG {
        // Decide under the same lock as the append, including the first append to a new file.
        let needs_bom = if append && !create_only {
            match tokio::fs::metadata(&path).await {
                Ok(metadata) => metadata.len() == 0,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                Err(e) => return Err(e.into()),
            }
        } else {
            true
        };
        match (needs_bom, bytes.starts_with(BOM.as_bytes())) {
            (true, false) => { bytes.splice(..0, BOM.bytes()); }
            (false, true) => { bytes.drain(..BOM.len()); }
            _ => {}
        }
    }

    if bytes.len() > config.security.max_file_size {
        anyhow::bail!(
            "Content too large: {} bytes (max: {})",
            bytes.len(),
            config.security.max_file_size
        );
    }

    let write_error = |error: std::io::Error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            return anyhow::anyhow!("file_conflict: destination already exists");
        }
        #[cfg(windows)]
        let hint = if append { "" } else { overwrite_hint(&error) };
        #[cfg(not(windows))]
        let hint = "";
        anyhow::anyhow!("Failed to write {}: {error}{hint}", path.display())
    };
    let create_only = arguments.get("create_only").and_then(super::value_as_bool) == Some(true);
    let mut append_hash = (append && create_only).then(||checksum(&bytes));
    if arguments.get("expected_sha256").is_some() {
        let current = bounded_bytes(config, &path, config.security.max_file_size)
            .await
            .map_err(write_error)?;
        check_revision(&arguments, &current)?;
        if append {
            append_hash = Some(format!("{:x}", Sha256::new().chain_update(&current).chain_update(&bytes).finalize()));
        }
    }
    let mode_label = if append { "append" } else { "write" };
    debug!(
        "file_{}: {} ({} bytes, unescape={}, encoding={})",
        mode_label,
        path.display(),
        bytes.len(),
        unescape,
        encoding
    );

    if create_only {
        create_file(&path, &bytes, reviewed.as_ref(), commit).await?;
        return Ok(write_result(&path, &bytes, "Created new file".into()));
    }
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(write_error)?;
    }

    if append {
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::OpenOptions::new()
            .create(reviewed.is_none())
            .append(true)
            .open(&path)
            .await
            .map_err(write_error)?;
        authorize_append(config, &file).await?;
        if let Some(expected) = &reviewed {
            let opened = file.try_clone().await?.into_std().await;
            let actual = ReviewedTarget::from_handle(same_file::Handle::from_file(opened)?)?;
            anyhow::ensure!(expected == &actual, "Append target changed after approval");
        }
        commit.claim().await?;
        file.write_all(&bytes)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to append to {}: {}", path.display(), e))?;
        // Tokio can finish write_all while the blocking file write is still pending.
        // Complete it before releasing the path lock or reporting success.
        file.flush()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to flush {}: {}", path.display(), e))?;
    } else {
        atomic_write(&path, &bytes, reviewed.as_ref(), commit).await.map_err(write_error)?;
    }

    let verb = if append { "Appended" } else { "Written" };
    if append {
        return Ok(
            serde_json::json!({"content":[{"type":"text","text":format!("{} {} bytes to {}",verb,bytes.len(),path.display())}],"path":path,"bytes_written":bytes.len(),"sha256":append_hash}),
        );
    }
    Ok(write_result(
        &path,
        &bytes,
        format!("{} {} bytes to {}", verb, bytes.len(), path.display()),
    ))
}

pub async fn list(config: &PortalConfig, arguments: Value, filter: Option<crate::permissions::ReadFilter>) -> Result<Value> {
    let path_str = arguments
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| {
            debug!("Missing path argument in file_list, using current directory");
            "."
        });

    let path = resolve_existing_path(config, path_str)?;
    debug!("file_list: {}", path.display());

    let mut entries = Vec::new();
    let mut dir = tokio::fs::read_dir(&path)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to list {}: {}", path.display(), e))?;

    while let Some(entry) = dir.next_entry().await? {
        if filter.as_ref().is_some_and(|f| !f.includes(&entry.path())) { continue; }
        let name = entry.file_name().to_string_lossy().to_string();
        let meta = entry.metadata().await?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        entries.push(serde_json::json!({
            "name": name,
            "size": meta.len(),
            "is_dir": meta.is_dir(),
            "modified": modified
        }));
    }

    entries.sort_by(|a, b| {
        let na = a.get("name").and_then(|v| v.as_str()).unwrap_or_else(|| {
            debug!("Missing or invalid name field in directory entry");
            ""
        });
        let nb = b.get("name").and_then(|v| v.as_str()).unwrap_or_else(|| {
            debug!("Missing or invalid name field in directory entry");
            ""
        });
        na.cmp(nb)
    });

    let text = serde_json::to_string(&entries)?;
    Ok(serde_json::json!({
        "content": [{ "type": "text", "text": text }]
    }))
}

#[cfg(test)]
async fn edit(config: &PortalConfig, arguments: Value) -> Result<Value> {
    edit_content(config, arguments, None, &Commit::default()).await
}

pub(crate) async fn edit_content(config: &PortalConfig, arguments: Value, reviewed: Option<ReviewedTarget>, commit: &Commit<'_>) -> Result<Value> {
    let path_str = arguments
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Missing 'path' argument"))?;
    let path = resolve_existing_path(config, path_str)?;
    authorize_write(config, &path)?;
    anyhow::ensure!(config.security.approved_file.as_deref().is_none_or(|p| p == path), "File target changed after approval");
    let lock = mutation_lock(&path);
    let _guard = lock.lock().await;
    commit.check()?;
    if let Some(reviewed) = &reviewed { reviewed.check(&path)?; }
    let bytes = bounded_bytes(config, &path, config.security.max_file_size).await?;
    check_revision(&arguments, &bytes)?;
    let (content, changed_line, replaced, edit_count) = apply_edits(config, &arguments, bytes)?;
    atomic_write(&path, content.as_bytes(), reviewed.as_ref(), commit).await?;
    let start = changed_line.saturating_sub(4);
    let mut context = String::new();
    for (index, line) in content.lines().enumerate().skip(start).take(8) {
        let line = format!("{:4}| {}\n", index + 1, line);
        context.push_str(super::text::byte_prefix(
            &line,
            8000usize.saturating_sub(context.len()),
        ));
        if context.len() >= 7996 {
            break;
        }
    }
    Ok(write_result(
        &path,
        content.as_bytes(),
        format!(
            "Applied {} edit(s), replaced {} occurrence(s) in {} ({} bytes)\n{}",
            edit_count,
            replaced,
            path.display(),
            content.len(),
            context
        ),
    ))
}


fn apply_edits(config: &PortalConfig, arguments: &Value, bytes: Vec<u8>) -> Result<(String, usize, usize, usize)> {
    let mut content = String::from_utf8(bytes)?;
    let edits = match arguments.get("edits") {
        Some(Value::Array(edits)) if !edits.is_empty() && edits.len() <= 64 => {
            edits.iter().collect::<Vec<_>>()
        }
        Some(_) => anyhow::bail!("edits must contain between 1 and 64 exact-text replacements"),
        None => vec![arguments],
    };
    let mut replaced = 0usize;
    let mut changed_line = 1usize;
    for (index, edit) in edits.iter().enumerate() {
        let old = edit
            .get("old_text")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("Edit {} missing old_text", index + 1))?;
        let new = edit
            .get("new_text")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("Edit {} missing new_text", index + 1))?;
        let unescape = edit
            .get("unescape")
            .or_else(|| arguments.get("unescape"))
            .and_then(super::value_as_bool)
            .unwrap_or(false);
        let old = if unescape {
            unescape_backslash_sequences(old)
        } else {
            old.to_string()
        };
        let new = if unescape {
            unescape_backslash_sequences(new)
        } else {
            new.to_string()
        };
        anyhow::ensure!(
            !old.is_empty(),
            "Edit {} old_text must not be empty",
            index + 1
        );
        let count = edit
            .get("count")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .unwrap_or(1);
        anyhow::ensure!(
            count == -1 || count > 0,
            "count must be -1 or a positive integer"
        );
        let matches = content.matches(&old).count();
        anyhow::ensure!(
            matches > 0,
            "Edit {} text not found; no edits were written",
            index + 1
        );
        anyhow::ensure!(count != 1 || matches == 1, "Edit {} multiple matches found — be more specific ({} occurrences). Use count=-1 for all.", index + 1, matches);
        let n = if count == -1 {
            matches
        } else {
            usize::try_from(count).unwrap_or(usize::MAX).min(matches)
        };
        let size = content
            .len()
            .saturating_sub(old.len().saturating_mul(n))
            .saturating_add(new.len().saturating_mul(n));
        anyhow::ensure!(
            size <= config.security.max_file_size,
            "Edited file exceeds max_file_size; no edits were written"
        );
        changed_line = content[..content.find(&old).unwrap()]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1;
        content = content.replacen(&old, &new, n);
        replaced += n;
    }
    Ok((content, changed_line, replaced, edits.len()))
}

// Keep the reviewed version local to this invocation. The preview never goes to the model.
pub(super) async fn review(
    config: &PortalConfig,
    path: &Path,
    name: &str,
    args: &Value,
) -> Result<(Value, Value)> {
    let mut guarded = args.clone();
    let previous = match bounded_bytes(config, path, config.security.max_file_size).await {
        Ok(bytes) => {
            if args.get("expected_sha256").is_none() {
                guarded["expected_sha256"] = checksum(&bytes).into();
            } else {
                check_revision(args, &bytes)?;
            }
            bytes
        }
        Err(error) if name == "portal_file_write" && error.kind() == std::io::ErrorKind::NotFound => {
            anyhow::ensure!(
                args.get("expected_sha256").is_none(),
                "file_conflict: file no longer exists"
            );
            guarded["create_only"] = true.into();
            Vec::new()
        }
        Err(error) => return Err(error.into()),
    };
    let mut preview = guarded.clone();
    if name == "portal_file_manage" {
        return Ok((guarded, preview));
    }
    let replacement = if name == "portal_file_edit" {
        // Invalid matches must never reveal file contents before consent.
        apply_edits(config, args, previous.clone())
            .ok()
            .map(|edit| edit.0)
    } else if args["encoding"] != BASE64 {
        args["content"].as_str().map(|text| {
            if args.get("unescape").and_then(super::value_as_bool) == Some(true) {
                unescape_backslash_sequences(text)
            } else {
                text.to_owned()
            }
        })
    } else {
        None
    };
    if let (Ok(old), Some(new)) = (std::str::from_utf8(&previous), replacement) {
        let append =
            name == "portal_file_write" && args.get("append").and_then(super::value_as_bool) == Some(true);
        let old = if append { "" } else { old };
        let offset = old
            .split_inclusive('\n')
            .zip(new.split_inclusive('\n'))
            .take_while(|(a, b)| a == b)
            .count();
        let excerpt = |text: &str| {
            let start = text
                .split_inclusive('\n')
                .take(offset)
                .map(str::len)
                .sum::<usize>();
            let rest = &text[start..];
            let head = super::text::byte_prefix(rest, 2000);
            if head.len() == rest.len() {
                head.to_owned()
            } else {
                format!("{head}… [truncated]")
            }
        };
        preview["diff"] = serde_json::json!({"line":offset+1, "before":excerpt(old),"after":excerpt(&new)});
    }
    if serde_json::to_vec(&preview)?.len() > 14000 {
        // Preserve the digest of the entire immutable call, including edits outside the excerpt.
        preview = serde_json::json!({"path":path,"diff":preview["diff"],"truncated":true,
            "append":args["append"],"encoding":args["encoding"],"create_only":guarded["create_only"],
            "expected_sha256":guarded["expected_sha256"], "arguments_sha256":checksum(&serde_json::to_vec(&guarded)?)});
    }
    Ok((guarded, preview))
}

#[cfg(unix)]
fn move_exclusive(source: &Path, target: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(source.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(target.as_os_str().as_bytes())?;
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    anyhow::bail!("Exclusive rename is unsupported");
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
#[cfg(windows)]
fn move_exclusive(source: &Path, target: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (from, to) = (wide(source), wide(target));
    if unsafe { windows_sys::Win32::Storage::FileSystem::MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

pub(super) fn prepare_action(args: &mut Value) -> Result<()> {
    if args["action"] == "mkdir" {
        args.as_object_mut().unwrap().retain(|key, value| {
            !matches!(key.as_str(), "destination" | "expected_sha256") || value != ""
        });
    }
    let action = args["action"].as_str().context("Missing action")?;
    anyhow::ensure!(
        args.as_object().unwrap().keys().all(|k| matches!(
            k.as_str(),
            "action" | "path" | "request_id" | "destination" | "expected_sha256"
        )),
        "Unknown file management argument"
    );
    anyhow::ensure!(
        matches!(action, "move" | "mkdir" | "trash"),
        "Expected move, mkdir, trash or status with request_id"
    );
    anyhow::ensure!(
        args["path"].as_str().is_some_and(|p| !p.trim().is_empty()),
        "Missing path"
    );
    anyhow::ensure!(
        (action == "move") == args.get("destination").is_some(),
        "Only move requires destination"
    );
    if action == "move" {
        anyhow::ensure!(
            args["destination"].as_str().is_some_and(|p| !p.trim().is_empty()),
            "Invalid destination"
        );
    }
    if let Some(hash) = args.get("expected_sha256") {
        anyhow::ensure!(
            action != "mkdir"
                && hash
                    .as_str()
                    .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())),
            "Invalid expected_sha256"
        );
    }
    Ok(())
}

pub(super) async fn manage(config: &PortalConfig, args: Value) -> Result<Value> {
    let action = args["action"].as_str().context("Missing action")?;
    let path = args["path"].as_str().context("Missing path")?;
    let source = if action == "mkdir" {
        resolve_write_path(config, path)?
    } else {
        resolve_existing_path(config, path)?
    };
    authorize_write(config, &source)?;
    let target = if action == "move" {
        Some(destination(config, &source, &args, false)?)
    } else {
        None
    };
    let mut paths = vec![&source];
    if let Some(dest) = &target {
        anyhow::ensure!(dest != &source, "Source and destination are identical");
        paths.push(dest);
        paths.sort();
    }
    let mut guards = Vec::new();
    for path in paths {
        guards.push(mutation_lock(path).lock_owned().await);
    }
    if action == "mkdir" {
        tokio::fs::create_dir(&source).await?;
    } else {
        anyhow::ensure!(source.is_file(), "Only regular files can be moved or trashed");
        if args.get("expected_sha256").is_some() {
            check_revision(
                &args,
                &bounded_bytes(config, &source, config.security.max_file_size).await?,
            )?;
        }
        move_exclusive(&source, target.as_ref().context("Missing destination")?)?;
    }
    let receipt =
        serde_json::json!({"action":action,"path":source,"destination":target,"status":"completed"});
    Ok(serde_json::json!({"content":[{"type":"text","text":receipt.to_string()}],"receipt":receipt}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PortalConfig;

    fn test_config() -> PortalConfig {
        let mut config = PortalConfig::default();
        config.security.permission_mode = crate::config::PermissionMode::Supervised;
        config.security.workspace_root = if cfg!(windows) {
            std::path::PathBuf::from(r"C:\workspace")
        } else {
            std::path::PathBuf::from("/workspace")
        };
        config
    }

    #[tokio::test]
    async fn revoke_while_waiting_for_file_lock_prevents_submission() {
        use crate::permissions::{Rule, Store};
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let profile = root.join("profile");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::create_dir(&workspace).unwrap();
        let store = Store::open(&profile.join("client"), "a".repeat(64)).unwrap();
        let mut config = test_config();
        config.security.workspace_root = workspace.canonicalize().unwrap();
        let target = config.security.workspace_root.join("report.txt");
        std::fs::write(&target, "original").unwrap();
        let lock = mutation_lock(&target);
        let revision = store.current_revision().unwrap();
        for shared in [true, false] {
            let held = lock.lock().await;
            let commit = Commit { scope: Some((&store, revision)), shared: shared.then(||store.watch_sandbox("grant")), ..Default::default() };
            let args = serde_json::json!({"path":"report.txt","content":"changed","append":true});
            let write = write_content(&config, args, &commit, None);
            tokio::pin!(write);
            tokio::select! {
                biased;
                result = &mut write => panic!("target was locked: {result:?}"),
                _ = tokio::task::yield_now() => {}
            }
            if shared {
                store.revoke_sandbox("other").await;
                commit.check().unwrap();
                store.revoke_sandbox("grant").await;
            } else {
                let mut entry = store.inspect(&target).unwrap();
                entry.rule = Some(Rule::Deny);
                store.save(revision, &[entry]).unwrap();
            }
            drop(held);
            assert!(write.await.unwrap_err().to_string().contains("before file submission"));
            assert!(atomic_write(&target, b"replacement", None, &commit).await.is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"original");
            assert_eq!(std::fs::read_dir(&workspace).unwrap().count(), 1);
        }
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn expected_path(path: &str) -> PathBuf {
        test_config().security.workspace_root.join(path)
    }

    #[test]
    fn test_resolve_relative_path() {
        let config = test_config();
        let result = resolve_path_logical(&config, "hello.txt").unwrap();
        assert_eq!(result, expected_path("hello.txt"));
    }

    #[test]
    fn test_resolve_nested_path() {
        let config = test_config();
        let result = resolve_path_logical(&config, "subdir/file.md").unwrap();
        assert_eq!(result, expected_path("subdir/file.md"));
    }

    #[test]
    fn test_resolve_dot_path() {
        let config = test_config();
        let result = resolve_path_logical(&config, "./hello.txt").unwrap();
        assert_eq!(result, expected_path("hello.txt"));
    }

    #[test]
    fn test_reject_traversal_dotdot() {
        let config = test_config();
        assert!(resolve_path_logical(&config, "../etc/passwd").is_err());
    }

    #[test]
    fn test_reject_traversal_deep() {
        let config = test_config();
        assert!(resolve_path_logical(&config, "subdir/../../etc/passwd").is_err());
    }

    #[test]
    fn test_reject_absolute_outside() {
        let config = test_config();
        let outside = if cfg!(windows) {
            r"C:\outside\file.txt"
        } else {
            "/etc/passwd"
        };
        assert!(resolve_path_logical(&config, outside).is_err());
    }

    #[test]
    fn test_allow_absolute_inside() {
        let config = test_config();
        let inside = expected_path("file.txt");
        let result = resolve_path_logical(&config, inside.to_str().unwrap()).unwrap();
        assert_eq!(result, inside);
    }

    #[test]
    fn test_reject_traversal_escape() {
        let config = test_config();
        assert!(resolve_path_logical(&config, "a/b/c/../../../../etc/passwd").is_err());
    }

    #[test]
    fn test_reject_unprepared_relative_workspace_root() {
        let mut config = PortalConfig::default();
        config.security.workspace_root = PathBuf::from(".");

        let err = resolve_path_logical(&config, "hello.txt").unwrap_err();
        assert!(err.to_string().contains("workspace root is not prepared"));
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_escape_read_rejected() {
        use std::os::unix::fs::symlink;

        let tmp = std::env::temp_dir().join(format!("portal-file-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let workspace = tmp.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let outside = tmp.join("secret.txt");
        std::fs::write(&outside, "secret").unwrap();
        let link = workspace.join("leak.txt");
        symlink(&outside, &link).unwrap();

        let mut config = test_config();
        config.security.workspace_root = workspace.clone();

        let err = resolve_existing_path(&config, "leak.txt").unwrap_err();
        assert!(
            err.to_string().contains("outside workspace")
                || err.to_string().contains("resolved to"),
            "{}",
            err
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_escape_write_parent_rejected() {
        use std::os::unix::fs::symlink;

        let tmp = std::env::temp_dir().join(format!("portal-file-test2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let workspace = tmp.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let outside_dir = tmp.join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let link_dir = workspace.join("nested");
        std::fs::create_dir_all(&link_dir).unwrap();
        let evil_parent = link_dir.join("evil");
        symlink(&outside_dir, &evil_parent).unwrap();

        let mut config = test_config();
        config.security.workspace_root = workspace.clone();

        let err = resolve_write_path(&config, "nested/evil/x.txt").unwrap_err();
        assert!(
            err.to_string().contains("outside workspace")
                || err.to_string().contains("resolved to"),
            "{}",
            err
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_newline() {
        assert_eq!(
            unescape_backslash_sequences("hello\\nworld"),
            "hello\nworld"
        );
    }

    #[test]
    fn test_tab() {
        assert_eq!(unescape_backslash_sequences("col1\\tcol2"), "col1\tcol2");
    }

    #[test]
    fn test_carriage_return() {
        assert_eq!(unescape_backslash_sequences("line\\rend"), "line\rend");
    }

    #[test]
    fn test_literal_backslash() {
        assert_eq!(unescape_backslash_sequences("path\\\\file"), "path\\file");
    }

    #[test]
    fn test_unknown_sequence_preserved() {
        assert_eq!(unescape_backslash_sequences("test\\xvalue"), "test\\xvalue");
    }

    #[test]
    fn test_no_escapes() {
        assert_eq!(
            unescape_backslash_sequences("plain text 123"),
            "plain text 123"
        );
    }

    #[test]
    fn test_trailing_backslash() {
        assert_eq!(unescape_backslash_sequences("end\\"), "end\\");
    }

    #[test]
    fn test_mixed() {
        assert_eq!(
            unescape_backslash_sequences("line1\\nline2\\ttab\\\\slash"),
            "line1\nline2\ttab\\slash"
        );
    }
}

#[cfg(test)]
mod harness_tests {
    use super::*;
    struct Workspace(PathBuf);
    impl Workspace {
        fn new() -> (Self, PortalConfig) {
            let path =
                std::env::temp_dir().join(format!("portal-harness-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            let path = path.canonicalize().unwrap();
            let mut config = PortalConfig::default();
            config.security.workspace_root = path.clone();
            (Self(path), config)
        }
    }
    impl Drop for Workspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn signed_utf8_appends_one_header_and_counts_the_bytes_written() {
        let (dir, config) = Workspace::new();
        let args = serde_json::json!({"path":"rows.csv","encoding":"utf-8-sig","append":true,"content":"行\n"});
        let (first, second) = tokio::join!(write(&config, args.clone()), write(&config, args));
        let total = first.unwrap()["bytes_written"].as_u64().unwrap()
            + second.unwrap()["bytes_written"].as_u64().unwrap();
        let target = dir.0.join("rows.csv");
        let expected = "\u{feff}行\n行\n";
        assert_eq!(std::fs::read(&target).unwrap(), expected.as_bytes());
        assert_eq!(total, expected.len() as u64);

        let saved = write(&config, serde_json::json!({"path":"rows.csv","encoding":"utf-8-sig","content":"\u{feff}列"})).await.unwrap();
        let expected = "\u{feff}列";
        assert_eq!(std::fs::read(&target).unwrap(), expected.as_bytes());
        assert_eq!(saved["bytes"], expected.len());
        assert_eq!(saved["sha256"], checksum(expected.as_bytes()));
    }

    #[tokio::test]
    async fn utf8_sig_respects_existing_plain_text_and_the_write_limit() {
        let (dir, mut config) = Workspace::new();
        let target = dir.0.join("data.txt");
        config.security.max_file_size = "甲".len();
        write(&config, serde_json::json!({"path":"data.txt","content":"甲"})).await.unwrap();
        let args = serde_json::json!({"path":"data.txt","content":"乙","encoding":"utf-8-sig"});
        assert!(write(&config, args.clone()).await.unwrap_err().to_string().contains("too large"));
        let mut append = args;
        append["append"] = true.into();
        write(&config, append).await.unwrap();
        assert!(write(&config, serde_json::json!({"path":"data.txt","content":"丙","encoding":"invalid"})).await.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), "甲乙".as_bytes());
    }

    #[cfg(windows)]
    #[test]
    fn overwrite_hints_distinguish_windows_errors() {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_DISK_FULL, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
        let hint = |code| overwrite_hint(&std::io::Error::from_raw_os_error(code as i32));
        assert!(hint(ERROR_SHARING_VIOLATION).contains("占用"));
        assert_eq!(hint(ERROR_LOCK_VIOLATION), hint(ERROR_SHARING_VIOLATION));
        assert!(hint(ERROR_ACCESS_DENIED).contains("权限"));
        assert!(hint(ERROR_DISK_FULL).is_empty());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn checked_overwrite_reports_a_sharing_violation_and_retries_after_close() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

        let (dir, config) = Workspace::new();
        let path = dir.0.join("checked.csv");
        std::fs::write(&path, b"original").unwrap();
        let args = serde_json::json!({
            "path": "checked.csv", "content": "updated", "expected_sha256": checksum(b"original")
        });
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        let message = write(&config, args.clone()).await.unwrap_err().to_string();
        let system_error = std::io::Error::from_raw_os_error(ERROR_SHARING_VIOLATION as i32);
        assert!(message.contains(&system_error.to_string()), "{message}");
        assert!(message.contains("checked.csv") && message.contains("占用"), "{message}");
        drop(held);
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        write(&config, args).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"updated");
    }

    #[tokio::test]
    async fn partial_read_obeys_budget_and_handles_large_offsets() {
        let (dir, config) = Workspace::new();
        std::fs::write(dir.0.join("large.html"), "中🙂".repeat(20_000)).unwrap();
        let result = read(
            &config,
            serde_json::json!({"path":"large.html","offset":0,"limit":1000,"max_bytes":1024}),
        )
        .await
        .unwrap();
        assert_eq!(result["truncated"], true);
        assert!(result["content"][0]["text"].as_str().unwrap().len() < 1300);
        assert_eq!(result["sha256"].as_str().unwrap().len(), 64);
        read(
            &config,
            serde_json::json!({"path":"large.html","offset":u64::MAX,"limit":u64::MAX}),
        )
        .await
        .unwrap();
        std::fs::write(dir.0.join("blank.txt"), "\n\nlast").unwrap();
        let result = read(
            &config,
            serde_json::json!({"path":"blank.txt","offset":0,"limit":3}),
        )
        .await
        .unwrap();
        assert!(result["content"][0]["text"]
            .as_str()
            .unwrap()
            .ends_with("\n\n\nlast"));
    }

    #[tokio::test]
    async fn svg_reads_obey_text_budget_and_support_revision_edits() {
        let (dir, config) = Workspace::new();
        let svg = format!("<svg>\n{}\n</svg>", "中".repeat(10_000));
        std::fs::write(dir.0.join("chart.svg"), &svg).unwrap();
        let result = read(&config, serde_json::json!({"path":"chart.svg","max_bytes":512})).await.unwrap();
        assert_eq!(result["truncated"], true);
        assert!(result["content"][0]["text"].as_str().unwrap().len() < 800);
        assert_eq!(result["sha256"], checksum(svg.as_bytes()));
        let partial = read(&config, serde_json::json!({"path":"chart.svg","offset":2,"limit":1,"max_bytes":512})).await.unwrap();
        assert!(partial["content"][0]["text"].as_str().unwrap().ends_with("</svg>"));
    }

    #[tokio::test]
    async fn html_is_created_then_edited_in_one_call_with_a_preview_link() {
        let (dir, config) = Workspace::new();
        let created = write(
            &config,
            serde_json::json!({"path":"page.html","content":"<h1>Old</h1><p>Text</p>"}),
        )
        .await
        .unwrap();
        let result = edit(&config, serde_json::json!({"path":"page.html","expected_sha256":created["sha256"],"edits":[{"old_text":"Old","new_text":"New"},{"old_text":"Text","new_text":"Updated"}]})).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.0.join("page.html")).unwrap(),
            "<h1>New</h1><p>Updated</p>"
        );
        assert!(result["preview_link"].as_str().unwrap().contains("file://"));
        assert_eq!(result["sha256"], checksum(b"<h1>New</h1><p>Updated</p>"));
        assert!(result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("   1|"));
    }

    #[tokio::test]
    async fn revision_accepts_uppercase_edits_and_mixed_case_overwrites() {
        let (dir, config) = Workspace::new();
        let path = dir.0.join("notes.txt");
        std::fs::write(&path, "first").unwrap();
        let edited = edit(&config, serde_json::json!({
            "path": "notes.txt", "old_text": "first", "new_text": "second",
            "expected_sha256": checksum(b"first").to_ascii_uppercase()
        })).await.unwrap();
        assert_eq!(edited["sha256"], checksum(b"second"));

        let mut mixed = edited["sha256"].as_str().unwrap().to_owned();
        let midpoint = mixed.len() / 2;
        mixed[..midpoint].make_ascii_uppercase();
        write(&config, serde_json::json!({
            "path": "notes.txt", "content": "third", "expected_sha256": mixed
        })).await.unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "third");
    }

    #[tokio::test]
    async fn revision_rejects_stale_uppercase_hash_for_edits_and_overwrites() {
        let (dir, config) = Workspace::new();
        let path = dir.0.join("notes.txt");
        std::fs::write(&path, "first").unwrap();
        let stale = checksum(b"first").to_ascii_uppercase();
        std::fs::write(&path, "first plus external changes").unwrap();
        assert!(edit(&config, serde_json::json!({
            "path": "notes.txt", "old_text": "first", "new_text": "second",
            "expected_sha256": stale
        })).await.is_err());
        assert!(write(&config, serde_json::json!({
            "path": "notes.txt", "content": "third", "expected_sha256": stale
        })).await.is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "first plus external changes");
    }

    #[tokio::test]
    async fn invalid_batch_and_stale_revision_never_partially_write() {
        let (dir, config) = Workspace::new();
        std::fs::write(dir.0.join("page.html"), "original").unwrap();
        let result = edit(&config, serde_json::json!({"path":"page.html","edits":[{"old_text":"original","new_text":"changed"},{"old_text":"missing","new_text":"oops"}]})).await;
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(dir.0.join("page.html")).unwrap(),
            "original"
        );
        assert!(edit(&config, serde_json::json!({"path":"page.html","old_text":"original","new_text":"changed","expected_sha256":"stale"})).await.is_err());
        assert!(edit(
            &config,
            serde_json::json!({"path":"page.html","old_text":"","new_text":"oops"})
        )
        .await
        .is_err());
        assert!(edit(&config, serde_json::json!({"path":"page.html","old_text":"original","new_text":"oops","count":0})).await.is_err());
        assert!(write(
            &config,
            serde_json::json!({"path":"page.html","content":"oops","expected_sha256":"stale"})
        )
        .await
        .is_err());
        assert_eq!(
            std::fs::read_to_string(dir.0.join("page.html")).unwrap(),
            "original"
        );
    }

    #[tokio::test]
    async fn concurrent_edits_with_the_same_revision_have_one_winner() {
        let (dir, config) = Workspace::new();
        std::fs::write(dir.0.join("page.html"), "old").unwrap();
        let args = serde_json::json!({"path":"page.html","old_text":"old","new_text":"new","expected_sha256":checksum(b"old")});
        let (a, b) = tokio::join!(edit(&config, args.clone()), edit(&config, args));
        assert_ne!(a.is_ok(), b.is_ok());
        assert_eq!(
            std::fs::read_to_string(dir.0.join("page.html")).unwrap(),
            "new"
        );
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn deleting_first_line_or_all_content_does_not_panic() {
        let (dir, config) = Workspace::new();
        std::fs::write(dir.0.join("page.html"), "remove").unwrap();
        edit(
            &config,
            serde_json::json!({"path":"page.html","old_text":"remove","new_text":""}),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(dir.0.join("page.html")).unwrap(), b"");
    }
}
