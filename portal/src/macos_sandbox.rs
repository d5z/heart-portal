//! Per-command Seatbelt policy, inherited by descendants. Never runs a host fallback.
use crate::config::PortalConfig;
use anyhow::{Context, Result};
use std::{os::unix::fs::MetadataExt, path::Path};
use tokio::process::Command;

// Avoid broad /System or /private grants: they contain aliases to user data.
const POLICY: &str = r#"
(version 1)
(deny default)
(allow process-exec process-fork)
(allow signal (target same-sandbox))
(allow process-info* (target same-sandbox))
(allow sysctl-read)
(allow file-read-metadata)
(allow file-read*
    (literal "/")
    (subpath "/bin") (subpath "/sbin")
    (subpath "/usr/bin") (subpath "/usr/sbin")
    (subpath "/usr/lib") (subpath "/usr/libexec") (subpath "/usr/share")
    (subpath "/System/Library") (subpath "/Library/Apple")
    (subpath "/Library/Developer/CommandLineTools")
    (subpath "/Library/Frameworks/Python.framework")
    (subpath "/private/var/db/dyld") (subpath "/private/var/db/timezone")
    (literal "/private/etc/localtime")
    ; Python mimetypes probes this public system table during pip/ensurepip.
    (literal "/private/etc/apache2/mime.types")
    (literal "/dev/random") (literal "/dev/urandom")
    (subpath "/opt/homebrew/bin") (subpath "/opt/homebrew/lib")
    (subpath "/opt/homebrew/Cellar") (subpath "/opt/homebrew/opt") (subpath "/opt/homebrew/share")
    (subpath "/usr/local/bin") (subpath "/usr/local/lib")
    (subpath "/usr/local/Cellar") (subpath "/usr/local/opt") (subpath "/usr/local/share")
    (subpath (param "WORKSPACE")))
(allow file-read* file-write-data (literal "/dev/null") (literal "/dev/zero"))
(allow file-read-data file-write-data (subpath "/dev/fd"))
(allow file-write* (subpath (param "WORKSPACE")))
; A new alias must not make an outside or protected inode writable/readable.
(deny file-link)
"#;

fn insensitive(name: &str) -> String {
    name.chars().map(|c| {
        if c.is_ascii_alphabetic() { format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase()) }
        else if c == '.' { "[.]".into() } else { c.to_string() }
    }).collect()
}

fn escape_path(path: &str) -> String {
    path.chars().map(|c| {
        if r".[]{}()^$*+?|\".contains(c) { format!("\\{c}") } else { c.to_string() }
    }).collect()
}

// Restrict the resolved Desktop profile in the OS, not the command text.
// This rule also applies to Python, Node and background shell descendants.
fn protect_town(command: &mut Command, policy: &mut String, profile: &Path) -> Result<()> {
    let profile = profile.canonicalize().context("Resolve Desktop profile")?;
    let root = escape_path(profile.to_str().context("Desktop profile must be UTF-8")?);
    let prefix = insensitive("town-credential");
    let json = insensitive(".json");
    let tmp = insensitive(".tmp");
    command.arg("-D").arg(format!("TOWN_PAIRING=^{root}/{prefix}[^/]*{json}({tmp})?(/|$)"));
    policy.push_str(r#"(deny file-read-data file-write* (regex (param "TOWN_PAIRING")))"#);
    policy.push('\n');
    Ok(())
}

pub fn host_shell(program: &str) -> Result<Command> {
    let Some(profile) = crate::sensitive_paths::desktop_profile() else {
        return Ok(Command::new(program));
    };
    let mut command = Command::new("/usr/bin/sandbox-exec");
    let mut policy = String::from("(version 1)\n(allow default)\n");
    protect_town(&mut command, &mut policy, &profile)?;
    command.args(["-p", &policy, program]);
    Ok(command)
}

pub fn shell_command(config: &PortalConfig, source: &str, workdir: &str) -> Result<Command> {
    let root = config.security.workspace_root.canonicalize().context("Resolve sandbox workspace")?;
    let cwd = Path::new(workdir).canonicalize().context("Resolve sandbox workdir")?;
    anyhow::ensure!(root.parent().is_some() && root.is_dir(), "Sandbox requires a workspace directory, not the filesystem root");
    anyhow::ensure!(cwd.starts_with(&root), "Sandbox workdir must be inside the workspace");
    // Seatbelt checks paths, not inode ownership. Refuse existing hardlinks instead
    // of allowing an alias to a credential or an outside file. No symlink traversal.
    for (index, entry) in walkdir::WalkDir::new(&root).follow_links(false).into_iter().enumerate() {
        anyhow::ensure!(index < 20_000, "Sandbox workspace exceeds 20,000 entries; choose a smaller workspace");
        let entry = entry.context("Inspect sandbox workspace")?;
        let metadata = entry.metadata().context("Inspect sandbox workspace entry")?;
        anyhow::ensure!(!metadata.is_file() || metadata.nlink() == 1,
            "Sandbox workspace contains a hardlinked file; remove the alias before running commands");
    }
    let environment = crate::task_environment::prepare(config, &cwd)?;
    let mut policy = POLICY.to_owned();
    let mut command = Command::new("/usr/bin/sandbox-exec");
    if let Some(profile) = crate::sensitive_paths::desktop_profile() {
        protect_town(&mut command, &mut policy, &profile)?;
    }
    let root_text = root.to_str().context("Sandbox workspace must be UTF-8")?;
    command.arg("-D").arg(format!("WORKSPACE={root_text}"));
    if let Some(runtime) = &environment.runtime {
        anyhow::ensure!(!runtime.root.starts_with(&root), "Bundled runtime must be outside the writable workspace");
        command.arg("-D").arg(format!("RUNTIME={}", runtime.root.to_str().context("Runtime path must be UTF-8")?));
        policy.push_str("(allow file-read* (subpath (param \"RUNTIME\")))\n");
    }
    // Match reserved components relative to the selected workspace. A checkout
    // underneath ~/.codex/worktrees must still be writable. Pass regexes as data.
    let escaped_root = escape_path(root_text);
    for (index, (operation, names)) in [
        ("file-write*", &[".git", ".codex", ".agents", "portal.toml", "desktop-portal.toml", "mcp.toml"][..]),
        ("file-read* file-write*", crate::sensitive_paths::SECRET_NAMES),
    ].into_iter().enumerate() {
        let key = format!("PROTECTED_{index}");
        let names = names.iter().map(|name| insensitive(name)).collect::<Vec<_>>().join("|");
        command.arg("-D").arg(format!("{key}=^{escaped_root}/(.*/)?({names})(/|$)"));
        policy.push_str(&format!("(deny {operation} (regex (param \"{key}\")))\n"));
    }
    command.arg("-D").arg(format!("ENV_FILES=^{escaped_root}/(.*/)?{}[^/]*(/|$)", insensitive(".env")));
    policy.push_str("(deny file-read* file-write* (regex (param \"ENV_FILES\")))\n");
    // Protect a custom active config even when its filename is not reserved.
    // Also prevent moving an ancestor and escaping the literal path restriction.
    if let Some(config_path) = &config.config_path {
        let protected = config_path.canonicalize().context("Resolve protected sandbox config")?;
        command.arg("-D").arg(format!("CONFIG={}", protected.to_str().context("Sandbox config path must be UTF-8")?));
        policy.push_str("(deny file-read* file-write* (literal (param \"CONFIG\")))\n");
        for (index, ancestor) in protected.ancestors().skip(1).take_while(|p| p.starts_with(&root)).enumerate() {
            let key = format!("CONFIG_PARENT_{index}");
            command.arg("-D").arg(format!("{key}={}", ancestor.to_str().context("Sandbox path must be UTF-8")?));
            policy.push_str(&format!("(deny file-write-unlink (literal (param \"{key}\")))\n"));
        }
    }
    command.args(["-p", &policy, "/bin/sh", "-c", source]).current_dir(&cwd).env_clear().envs(environment.variables);
    Ok(command)
}

#[cfg(test)]
#[path = "macos_sandbox_tests.rs"]
mod tests;
