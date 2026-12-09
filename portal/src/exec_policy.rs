//! Shared shell exec policy: allowlist validation and environment for shell execution.

use crate::config::PortalConfig;
use anyhow::Result;
use tokio::process::Command;

#[cfg(test)]
#[path = "exec_policy_windows_tests.rs"]
mod windows_tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExecShell {
    Default,
    #[cfg(windows)]
    PowerShell,
}

impl ExecShell {
    pub(crate) fn parse(value: Option<&serde_json::Value>) -> Result<Self> {
        match value {
            None => Ok(Self::Default),
            Some(serde_json::Value::String(value)) if value == "default" => Ok(Self::Default),
            #[cfg(windows)]
            Some(serde_json::Value::String(value)) if value == "powershell" => Ok(Self::PowerShell),
            _ => anyhow::bail!(
                "shell must be 'default' or 'powershell' (PowerShell requires Windows)"
            ),
        }
    }

    pub(crate) fn program(self) -> &'static str {
        match self {
            Self::Default => shell_program(),
            #[cfg(windows)]
            Self::PowerShell => "powershell.exe",
        }
    }
}

#[cfg(any(windows, test))]
fn windows_argument(command: &str) -> Option<(&str, &str)> {
    let command = command.trim_start();
    let first = command.chars().next()?;
    if matches!(first, '"' | '\'') {
        command[1..].split_once(first)
    } else {
        Some(command.split_at(command.find(char::is_whitespace).unwrap_or(command.len())))
    }
}

#[cfg(any(windows, test))]
fn powershell_args(command: &str) -> Option<&str> {
    let (token, args) = windows_argument(command)?;
    let executable = token.rsplit(['\\', '/']).next().unwrap_or(token);
    ["powershell", "powershell.exe", "pwsh", "pwsh.exe"].iter()
        .any(|name| executable.eq_ignore_ascii_case(name)).then_some(args)
}

/// A nested PowerShell process inherits cmd.exe's legacy console code page on
/// many Windows hosts. Require the dedicated shell mode, which transports the
/// script losslessly and explicitly configures UTF-8 for redirected output.
pub(crate) fn validate_shell_command(shell: ExecShell, command: &str) -> Result<ExecShell> {
    #[cfg(windows)]
    {
        let command = command.trim_start();
        let ps = shell == ExecShell::PowerShell;
        if !ps && powershell_args(command).is_some() {
            anyhow::bail!(
                "PowerShell commands require shell='powershell'; pass the script directly. To run a .ps1 file, use & 'path to/script.ps1' followed by its arguments.");
        }
        match foreign_shell_syntax(ps, command, false) {
            Some(WindowsShellIssue::Invalid(reason)) => anyhow::bail!(reason),
            Some(WindowsShellIssue::UsePowerShell) => {
                if let Some(WindowsShellIssue::Invalid(reason)) = foreign_shell_syntax(true, command, true) {
                    anyhow::bail!(reason);
                }
                return Ok(ExecShell::PowerShell);
            }
            None => {}
        }
    }
    #[cfg(not(windows))]
    let _ = command;
    Ok(shell)
}

#[cfg(any(windows, test))]
#[derive(Debug, PartialEq)]
enum WindowsShellIssue {
    UsePowerShell,
    Invalid(String),
}

#[cfg(any(windows, test))]
fn nested_powershell_script(command: &str) -> bool {
    let mut invocation = command.trim_start();
    if let Some((program, mut switches)) = windows_argument(invocation) {
        let exe = program.rsplit(['/', '\\']).next().unwrap_or(program);
        if ["cmd", "cmd.exe"].iter().any(|s| exe.eq_ignore_ascii_case(s)) {
            while let Some((arg, rest)) = windows_argument(switches) {
                if !arg.starts_with('/') { break; }
                if arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k") {
                    invocation = rest.trim();
                    if let Some(inner) = invocation.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                        invocation = inner;
                    }
                    break;
                }
                switches = rest;
            }
        }
    }
    let Some(mut args) = powershell_args(invocation) else { return false };
    while let Some((arg, rest)) = windows_argument(args) {
        args = rest;
        match arg.to_ascii_lowercase().as_str() {
            "-command" | "-c" => return true,
            "-file" | "-f" => break,
            "-executionpolicy" | "-ep" | "-windowstyle" | "-inputformat" | "-outputformat" |
            "-workingdirectory" | "-wd" | "-configurationname" | "-settingsfile" | "-version" => {
                if let Some((_, remaining)) = windows_argument(args) { args = remaining; }
            }
            _ if arg.starts_with('-') => {}
            _ => break,
        }
    }
    false
}

/// Syntax that always fails in the selected Windows shell. Only text outside
/// quotes and here-string bodies is inspected, so quoted scripts are not judged.
#[cfg(any(windows, test))]
fn foreign_shell_syntax(powershell: bool, command: &str, switching_from_cmd: bool) -> Option<WindowsShellIssue> {
    use WindowsShellIssue::{Invalid, UsePowerShell};
    let mut outside = String::with_capacity(command.len());
    let mut quote = None;
    let mut here_end: Option<&str> = None;
    for line in command.lines() {
        let line = if let Some(close) = here_end {
            let Some(rest) = line.strip_prefix(close) else { continue };
            here_end = None;
            rest
        } else { line };
        let mut chars = line.char_indices();
        let mut start = if quote.is_none() { Some(0) } else { None };
        let mut end = line.len();
        while let Some((index, c)) = chars.next() {
            match quote {
                Some('"') if powershell && c == '`' => { chars.next(); }
                Some(q) if c == q => quote = None,
                Some(_) => {}
                None if c == '@' && matches!(line[index+1..].trim_end(), "'" | "\"") => {
                    if !powershell {
                        return Some(UsePowerShell);
                    }
                    here_end = Some(if line[index+1..].starts_with('\'') { "'@" } else { "\"@" });
                    end = index;
                    break;
                }
                None if c == '"' || (powershell && c == '\'') => quote = Some(c),
                None if c == (if powershell { '`' } else { '^' }) => { chars.next(); outside.push(' '); }
                None if powershell && c == '#' && (index == 0 || line[..index].ends_with(char::is_whitespace)) => { end = index; break; }
                None if powershell && c == '=' && start.is_some_and(|s| line[s..index].trim_start().starts_with('$')) => {
                    start = Some(index + 1);
                    outside.push(c);
                }
                None if matches!(c, '&' | '|' | '(' | ')') || powershell && matches!(c, ';' | '{' | '}') => {
                    let segment = start.map(|s| line[s..index].trim()).unwrap_or("");
                    if switching_from_cmd && c == '&' && !line[index..].starts_with("&&") && !segment.ends_with(['>', '=', ',']) &&
                        !segment.is_empty() && !["return", "throw", "exit", "in"].iter().any(|s| segment.eq_ignore_ascii_case(s)) {
                        return Some(Invalid("Windows PowerShell 5.1 cannot separate commands with '&'. Use ';' between statements, or '&' before a command to invoke it.".into()));
                    }
                    if nested_powershell_script(segment) {
                        return Some(Invalid(NESTED_POWERSHELL_MESSAGE.into()));
                    }
                    start = Some(index + 1);
                    outside.push(c);
                }
                None => outside.push(c),
            }
        }
        if start.is_some_and(|s| nested_powershell_script(&line[s..end])) {
            return Some(Invalid(NESTED_POWERSHELL_MESSAGE.into()));
        }
        outside.push('\n');
    }
    let commands = |separators: &[char]| outside.split(separators)
        .map(|segment| segment.split_whitespace().collect::<Vec<_>>()).collect::<Vec<_>>();
    if powershell {
        if outside.contains("<<") {
            return Some(Invalid("PowerShell has no heredoc (<<). Pipe a here-string instead: @'...'@ | python3 -".into()));
        }
        if outside.contains("&&") || outside.contains("||") {
            return Some(Invalid("Windows PowerShell 5.1 does not support '&&' or '||'. Separate commands with ';' or use if ($?) { ... }.".into()));
        }
        if outside.contains("/dev/null") {
            return Some(Invalid("PowerShell has no /dev/null. Use 2>$null or | Out-Null.".into()));
        }
        if let Some(switch) = commands(&['\n', ';', '|']).iter()
            .filter(|words| words.first().is_some_and(|word| word.eq_ignore_ascii_case("dir")))
            .find_map(|words| words[1..].iter().find(|word| word.len() == 2 && word.starts_with('/'))) {
            return Some(Invalid(format!("In PowerShell, dir is Get-ChildItem and does not accept cmd switches such as '{switch}'. Use Get-ChildItem parameters (-Name, -Recurse, -Force) or the default shell.")));
        }
        return None;
    }
    if outside.contains("<<") {
        return Some(UsePowerShell);
    }
    if outside.contains("/dev/null") {
        return Some(Invalid("cmd.exe (the default shell on Windows) has no /dev/null. Redirect to NUL instead.".into()));
    }
    if outside.char_indices().any(|(index, c)| c == ';' && outside[index + 1..].starts_with(char::is_whitespace)) {
        return Some(UsePowerShell);
    }
    let cmdlet = |word: &str| word.split_once('-').is_some_and(|(verb, noun)| {
        let titled = |part: &str| part.len() > 1 && part.starts_with(|c: char| c.is_ascii_uppercase()) && part.chars().all(|c| c.is_ascii_alphabetic());
        titled(verb) && verb[1..].chars().all(|c| c.is_ascii_lowercase()) && titled(noun)
    });
    commands(&['\n', '&', '|', '(']).iter().filter_map(|words| words.first()).find(|word| cmdlet(word))
        .map(|_| UsePowerShell)
}

#[cfg(any(windows, test))]
const NESTED_POWERSHELL_MESSAGE: &str = "Use shell='powershell'. Pass the script body directly in command, without a nested powershell -Command or pwsh -Command.";

/// Exit statuses that answer the request instead of reporting a failure, for the
/// command whose status the shell returns: a simple invocation or the final stage of a pipeline.
/// The caller applies this only with an empty stderr: findstr also exits 1 when
/// it cannot open its input, and reports that on stderr.
pub(crate) fn informative_exit(shell: ExecShell, command: &str, code: i32) -> Option<&'static str> {
    #[cfg(windows)]
    if shell == ExecShell::PowerShell {
        // Windows PowerShell reports any failed native command as exit code 1.
        return None;
    }
    #[cfg(not(windows))]
    let _ = shell;
    let mut last = command;
    let mut quote = None;
    let mut chars = command.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if quote.is_none() && ((cfg!(windows) && c == '^') || (!cfg!(windows) && c == '\\')) {
            chars.next();
        } else if Some(c) == quote {
            quote = None;
        } else if quote.is_none() {
            match c {
                '"' => quote = Some(c),
                '\'' if !cfg!(windows) => quote = Some(c),
                '|' if !matches!(chars.peek(), Some((_, '|'))) => last = &command[i + 1..],
                '|' | '&' | ';' | '\n' | '(' | ')' => return None,
                _ => {}
            }
        } else if !cfg!(windows) && quote == Some('"') && c == '\\' {
            chars.next();
        }
    }
    if quote.is_some() { return None; }
    let program = last.split_whitespace().next()?.trim_matches('"').rsplit(['\\', '/']).next()?.to_ascii_lowercase();
    let program = program.strip_suffix(".exe").unwrap_or(&program);
    match (program, code) {
        #[cfg(windows)]
        ("findstr" | "find", 1) => Some("没有找到匹配项"),
        #[cfg(windows)]
        ("fc", 1) => Some("两个文件内容不同"),
        #[cfg(windows)]
        ("robocopy", 1..=7) => Some("robocopy 已完成，1–7 表示复制成功或无需复制的不同情况"),
        #[cfg(not(windows))]
        ("grep" | "egrep" | "fgrep" | "rg", 1) => Some("没有找到匹配项"),
        #[cfg(not(windows))]
        ("diff" | "cmp", 1) => Some("两个文件内容不同"),
        _ => None,
    }
}

#[cfg(any(windows, test))]
pub(crate) fn powershell_encoded_command(command: &str) -> String {
    use base64::Engine;
    // -EncodedCommand transports source as UTF-16LE; the launched shell's
    // redirected output and common text cmdlets use UTF-8 explicitly.
    // Fresh Windows PowerShell sessions serialize module-loading progress to
    // CLIXML on stderr. Suppress progress only; retain warnings and errors.
    // The setup shares the caller's first line so reported line numbers match its script.
    // End the source line so Write-Error prints its diagnostic on a separate line from the script.
    let script = format!(
        "{POWERSHELL_SETUP} \
         $OutputEncoding = [Console]::OutputEncoding = [Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false); \
         $PSDefaultParameterValues['Get-Content:Encoding'] = 'UTF8'; \
         $PSDefaultParameterValues['Set-Content:Encoding'] = 'UTF8'; \
         $PSDefaultParameterValues['Add-Content:Encoding'] = 'UTF8'; \
         $PSDefaultParameterValues['Out-File:Encoding'] = 'UTF8'; \
         {POWERSHELL_SOURCE_MARK}{command}\n"
    );
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(any(windows, test))]
const POWERSHELL_SETUP: &str = "$ProgressPreference = 'SilentlyContinue';";
/// Inline comment directly before the caller's source on the shared first line.
#[cfg(any(windows, test))]
pub(crate) const POWERSHELL_SOURCE_MARK: &str = "<#portal-source#>";

/// Redirected Windows PowerShell serializes its error, warning and verbose
/// streams as CLIXML. Return the text a console shows, keeping raw native stderr.
/// Write-Error first echoes the whole submitted script, wrapped at console width,
/// then " : message"; that echo is Portal's setup plus the caller's own source.
#[cfg(any(windows, test))]
pub(crate) fn readable_powershell_stderr(stderr: &str) -> String {
    if !stderr.contains("#< CLIXML") {
        return stderr.to_owned();
    }
    let mut text = String::with_capacity(stderr.len());
    let mut rest = stderr;
    while let Some(start) = rest.find("<Objs") {
        text.push_str(&rest[..start]);
        let end = rest[start..].find("</Objs>").map_or(rest.len(), |end| start + end + "</Objs>".len());
        for record in rest[start..end].split("<S S=\"").skip(1) {
            let Some((stream, value)) = record.split_once("\">") else { continue };
            let value = unescape_clixml(value.split("</S>").next().unwrap_or(value));
            // An AppContainer cannot read the ancestors of its working directory,
            // so startup fails to place the drive there before the script runs on Workspace:.
            if stream == "Error" && value.contains("InitializeDefaultDrives") {
                continue;
            }
            if stream == "Error" {
                text.push_str(&value);
            } else {
                text.push_str(&format!("{}: {value}\n", stream.to_ascii_uppercase()));
            }
        }
        rest = &rest[end..];
    }
    text.push_str(rest);
    let mut text = text.replace("#< CLIXML\r\n", "").replace("#< CLIXML\n", "").replace("\r\n", "\n");
    let mut from = 0;
    while let Some(found) = text[from..].find(POWERSHELL_SETUP).map(|index| from + index) {
        from = found + POWERSHELL_SETUP.len();
        if found != 0 && !text[..found].ends_with('\n') {
            continue;
        }
        let Some(message) = text[found..].find("\n : ") else { break };
        text.replace_range(found..found + message + "\n : ".len(), "");
        from = found;
    }
    // A first-line excerpt shows Portal's setup; align it, its carets and the
    // column on the preceding position line with the caller's own source.
    let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    for index in 0..lines.len() {
        let Some(mark) = lines[index].strip_prefix("+ ").and_then(|excerpt| excerpt.rfind(POWERSHELL_SOURCE_MARK)) else { continue };
        let setup = 2 + mark + POWERSHELL_SOURCE_MARK.len();
        let width = lines[index][2..setup].chars().count();
        lines[index].replace_range(2..setup, "");
        let Some(carets) = lines.get_mut(index + 1).filter(|line| line.starts_with("+ ")) else { continue };
        if carets[2..].chars().take(width).any(|c| c != ' ') {
            continue;
        }
        carets.replace_range(2..2 + width, "");
        let Some(column) = carets.find('~').map(|caret| caret - 1) else { continue };
        if let Some(position) = index.checked_sub(1).map(|previous| &mut lines[previous]) {
            if let Some(end) = position.rfind(|c: char| c.is_ascii_digit()) {
                let start = position[..end].rfind(|c: char| !c.is_ascii_digit()).map_or(0, |before| before + 1);
                position.replace_range(start..=end, &column.to_string());
            }
        }
    }
    lines.join("\n")
}

#[cfg(any(windows, test))]
fn unescape_clixml(value: &str) -> String {
    let value = value.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&");
    // _xHHHH_ carries one UTF-16 code unit, so surrogate pairs span two escapes.
    let mut units = Vec::with_capacity(value.len());
    let mut rest = value.as_str();
    while let Some(start) = rest.find("_x") {
        units.extend(rest[..start].encode_utf16());
        let code = rest.get(start + 2..start + 6)
            .filter(|hex| hex.chars().all(|c| c.is_ascii_hexdigit()) && rest.get(start + 6..).is_some_and(|tail| tail.starts_with('_')))
            .and_then(|hex| u16::from_str_radix(hex, 16).ok());
        match code {
            Some(code) => { units.push(code); rest = &rest[start + 7..]; }
            None => { units.extend("_x".encode_utf16()); rest = &rest[start + 2..]; }
        }
    }
    units.extend(rest.encode_utf16());
    String::from_utf16_lossy(&units)
}

#[cfg(unix)]
pub(crate) fn shell_program() -> &'static str {
    "sh"
}

#[cfg(windows)]
pub(crate) fn shell_program() -> &'static str {
    "cmd"
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn shell_program() -> &'static str {
    "sh"
}

#[cfg(unix)]
fn shell_arg_flag() -> &'static str {
    "-c"
}

#[cfg(not(any(unix, windows)))]
fn shell_arg_flag() -> &'static str {
    "-c"
}

/// Shell metacharacters that can chain or subshell commands (beyond a single argv[0]).
fn has_subshell_or_backtick(command: &str) -> bool {
    command.contains('`') || command.contains("$(")
}

/// `;` `|` `&` split shell pipelines / command lists (allowlist must cover each segment's command).
fn has_chain_metachars(command: &str) -> bool {
    command.contains(';') || command.contains('|') || command.contains('&')
}

fn split_chain_segments(command: &str) -> impl Iterator<Item = &str> {
    command
        .split(';')
        .flat_map(|c| c.split('|'))
        .flat_map(|p| p.split('&'))
}

/// When an exec allowlist is configured, reject command injection via metacharacters.
pub(crate) fn validate_exec_allowlist(command: &str, allowlist: &[String]) -> Result<()> {
    if allowlist.is_empty() {
        return Ok(());
    }

    let cmd_first = command.split_whitespace().next().unwrap_or("");
    if !allowlist.iter().any(|a| a == cmd_first) {
        anyhow::bail!("Command '{}' not in exec allowlist", cmd_first);
    }

    if has_subshell_or_backtick(command) {
        anyhow::bail!("Command contains shell metacharacters with non-allowlisted commands");
    }

    if has_chain_metachars(command) {
        for segment in split_chain_segments(command) {
            let seg = segment.trim();
            if seg.is_empty() {
                continue;
            }
            let word = seg.split_whitespace().next().unwrap_or("");
            if word.is_empty() {
                continue;
            }
            if !allowlist.iter().any(|a| a == word) {
                anyhow::bail!(
                    "Command contains shell metacharacters with non-allowlisted commands"
                );
            }
        }
    }

    Ok(())
}

/// Configure shell execution the same way for sync exec and background spawn (HOME, PATH, etc.).
pub(crate) fn configure_shell_command(
    cmd: &mut Command,
    command: &str,
    config: &PortalConfig,
    workdir: &str,
    shell: ExecShell,
) {
    // cmd /S strips exactly one outer pair of quotes. Supply that pair ourselves
    // so a leading quoted executable and its quoted arguments survive intact.
    // Keep raw_arg: C-runtime escaping would break cmd's quotes and operators.
    #[cfg(windows)]
    {
        match shell {
            ExecShell::Default => {
                cmd.raw_arg("/D /S /C").raw_arg(format!("\"{}\"", command));
            }
            ExecShell::PowerShell => {
                cmd.args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-EncodedCommand",
                ])
                .arg(powershell_encoded_command(command));
            }
        }
        cmd.current_dir(workdir);
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW for foreground/background exec
    }
    #[cfg(not(windows))]
    {
        let _ = shell;
        cmd.arg(shell_arg_flag()).arg(command).current_dir(workdir);
    }

    // These describe the supervised Portal, not arbitrary commands it launches.
    cmd.env_remove("HEART_PORTAL_SUPERVISED")
        .env_remove("PORTAL_CONNECT_LINK");

    if std::env::var_os("HOME").is_none() {
        let home = std::env::var("HOME").ok().unwrap_or_else(|| {
            #[cfg(unix)]
            {
                let uid = unsafe { libc::getuid() };
                let pw = unsafe { libc::getpwuid(uid) };
                if !pw.is_null() {
                    let dir = unsafe { std::ffi::CStr::from_ptr((*pw).pw_dir) };
                    if let Ok(s) = dir.to_str() {
                        return s.to_string();
                    }
                }
            }
            #[cfg(windows)]
            {
                if let Ok(profile) = std::env::var("USERPROFILE") {
                    return profile;
                }
            }
            config
                .security
                .workspace_root
                .to_string_lossy()
                .into_owned()
        });
        cmd.env("HOME", home);
    }
    if std::env::var_os("USER").is_none() {
        let user = if config.name.is_empty() {
            "being"
        } else {
            config.name.as_str()
        };
        cmd.env("USER", user);
    }
    #[cfg(windows)]
    cmd.env("PATH", windows_exec_path());
    #[cfg(not(windows))]
    {
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env(
            "PATH",
            format!("/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:{}", path),
        );
    }
    if let Ok(tz) = std::env::var("TZ") {
        cmd.env("TZ", tz);
    }
    // Windows: ensure UTF-8 output from Python and other tools
    #[cfg(windows)]
    {
        cmd.env("PYTHONIOENCODING", "utf-8");
        cmd.env("PYTHONUTF8", "1");
        // This controls .NET CLI console encoding without forcing its UI language.
        cmd.env("DOTNET_CLI_FORCE_UTF8_ENCODING", "1");
    }
}

/// Only accept actual Git layouts. Never search the workdir for Unix tools.
#[cfg(any(windows, test))]
fn git_usr_bin(roots: impl IntoIterator<Item = std::path::PathBuf>) -> Option<std::path::PathBuf> {
    roots.into_iter().find_map(|root| {
        if !root.is_absolute() {
            return None;
        }
        let git_exists = [
            "cmd/git.exe",
            "bin/git.exe",
            "mingw64/bin/git.exe",
            "mingw32/bin/git.exe",
        ]
        .iter()
        .any(|relative| root.join(relative).is_file());
        let tools = root.join("usr/bin");
        (git_exists && tools.join("ls.exe").is_file() && tools.join("bash.exe").is_file())
            .then_some(tools)
    })
}

#[cfg(any(windows, test))]
fn windows_exec_path() -> std::ffi::OsString {
    use std::path::PathBuf;
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let entries: Vec<PathBuf> = std::env::split_paths(&inherited).collect();
    let mut roots = Vec::new();
    // Git/cmd, Git/bin and Git/mingw64/bin can all appear on PATH.
    for entry in &entries {
        if entry.is_absolute() && entry.join("git.exe").is_file() {
            roots.extend(entry.ancestors().take(3).map(PathBuf::from));
        }
    }
    for variable in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(value) = std::env::var_os(variable) {
            roots.push(PathBuf::from(value).join("Git"));
        }
    }
    if let Some(value) = std::env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(value).join("Programs/Git"));
    }
    let system =
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()));
    let mut paths = vec![
        system.join("System32"),
        system.clone(),
        system.join("System32/WindowsPowerShell/v1.0"),
    ];
    paths.extend(entries);
    if let Some(tools) = git_usr_bin(roots) {
        // Append as a fallback: do not shadow Windows tools or user-selected apps.
        if !paths.iter().any(|path| {
            path.as_os_str()
                .as_encoded_bytes()
                .eq_ignore_ascii_case(tools.as_os_str().as_encoded_bytes())
        }) {
            paths.push(tools);
        }
    }
    std::env::join_paths(paths).unwrap_or(inherited)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_script_transports_unicode_losslessly() {
        use base64::Engine;
        let command = "Write-Output '中文🙂'; Get-Content -LiteralPath '中文文件.txt'";
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(powershell_encoded_command(command))
            .unwrap();
        let wide: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let script = String::from_utf16(&wide).unwrap();
        assert!(script.ends_with(&format!("{command}\n")));
        assert!(script.starts_with(&format!("{POWERSHELL_SETUP} ")));
        assert!(script.contains("[Console]::OutputEncoding"));
        assert!(script.contains("['Get-Content:Encoding'] = 'UTF8'"));
        let multiline = "$a = 1\n$b = 2\nGet-Item missing";
        let bytes = base64::engine::general_purpose::STANDARD.decode(powershell_encoded_command(multiline)).unwrap();
        let wide: Vec<u16> = bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
        let script = String::from_utf16(&wide).unwrap();
        assert_eq!(script.lines().nth(2), Some("Get-Item missing"), "caller line numbers must not shift");
    }

    #[test]
    fn readable_powershell_stderr_matches_console_text() {
        let objs = |records: &str| format!("#< CLIXML\r\n<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">{records}</Objs>");
        let parameter = objs("<S S=\"Error\">Get-ChildItem : 找不到与参数名称“la”匹配的参数。_x000D__x000A_</S><S S=\"Error\">所在位置 行:1 字符: 4_x000D__x000A_</S><S S=\"Error\">+ ls -la_x000D__x000A_</S>");
        assert_eq!(readable_powershell_stderr(&parameter), "Get-ChildItem : 找不到与参数名称“la”匹配的参数。\n所在位置 行:1 字符: 4\n+ ls -la\n");
        // A wrapped echo of the submitted script precedes each Write-Error message.
        let echo = format!("<S S=\"Error\">{POWERSHELL_SETUP} $OutputEncoding = 'UTF8'; Write-Warning 'careful &lt;here&gt;'; Write-Error 'first' _x000D__x000A_</S><S S=\"Error\">-ErrorAction Continue; Write-Error 'second'_x000D__x000A_</S>");
        let mixed = format!("raw native line\r\n{}", objs(&format!(
            "<S S=\"warning\">careful &lt;here&gt;</S>{echo}<S S=\"Error\"> : first_x000D__x000A_</S><S S=\"Error\">    + FullyQualifiedErrorId : WriteErrorException_x000D__x000A_</S><S S=\"verbose\">v</S>{echo}<S S=\"Error\"> : second_x000D__x000A_</S>")));
        assert_eq!(readable_powershell_stderr(&mixed),
            "raw native line\nWARNING: careful <here>\nfirst\n    + FullyQualifiedErrorId : WriteErrorException\nVERBOSE: v\nsecond\n");
        assert_eq!(readable_powershell_stderr(&objs("<S S=\"Error\">a_x005F_x0041_ b _xD83D__xDE42_ c_x41 &amp;lt;_x000D__x000A_</S>")), "a_x0041_ b 🙂 c_x41 &lt;\n");
        // Only an echo that starts a line is removed; an excerpt keeps its text.
        let excerpt = objs(&format!("<S S=\"Error\">+ {POWERSHELL_SETUP} ... ls -la_x000D__x000A_</S><S S=\"Error\"> : not an echo_x000D__x000A_</S>"));
        assert_eq!(readable_powershell_stderr(&excerpt), format!("+ {POWERSHELL_SETUP} ... ls -la\n : not an echo\n"));
        assert_eq!(readable_powershell_stderr("plain stderr\n"), "plain stderr\n");
        let startup = objs("<S S=\"Error\">尝试对“FileSystem”提供程序执行 InitializeDefaultDrives 操作失败。_x000D__x000A_</S><S S=\"Error\">real error_x000D__x000A_</S>");
        assert_eq!(readable_powershell_stderr(&startup), "real error\n");
        let setup = format!("... TF8'; $PSDefaultParameterValues['Out-File:Encoding'] = 'UTF8'; {POWERSHELL_SOURCE_MARK}");
        let first_line = objs(&format!("<S S=\"Error\">所在位置 行:1 字符: 397_x000D__x000A_</S><S S=\"Error\">+ {setup}ls -la_x000D__x000A_</S><S S=\"Error\">+ {}~~~_x000D__x000A_</S>",
            " ".repeat(setup.chars().count() + 3)));
        assert_eq!(readable_powershell_stderr(&first_line), "所在位置 行:1 字符: 4\n+ ls -la\n+    ~~~\n");
        // The sandbox adds its own setup and mark; the last mark starts the caller's source.
        let setup = "... ::Error.WriteLine($_.ToString()); exit 126 }; &lt;#portal-source#&gt;";
        let sandboxed = objs(&format!("<S S=\"Error\">所在位置 行:1 字符: 796_x000D__x000A_</S><S S=\"Error\">+ {setup}ls -la_x000D__x000A_</S><S S=\"Error\">+ {}~~~_x000D__x000A_</S>",
            " ".repeat(unescape_clixml(setup).chars().count() + 3)));
        assert_eq!(readable_powershell_stderr(&sandboxed), "所在位置 行:1 字符: 4\n+ ls -la\n+    ~~~\n");
    }

    #[test]
    fn invalid_shell_never_falls_back_to_another_interpreter() {
        assert_eq!(ExecShell::parse(None).unwrap(), ExecShell::Default);
        assert!(ExecShell::parse(Some(&serde_json::json!("typo"))).is_err());
        assert!(ExecShell::parse(Some(&serde_json::json!(42))).is_err());
        #[cfg(not(windows))]
        assert!(ExecShell::parse(Some(&serde_json::json!("powershell"))).is_err());
    }

    #[test]
    fn recognizes_direct_windows_powershell_invocations() {
        for command in [
            "powershell -NoProfile -Command echo",
            "PowerShell.EXE -Command echo",
            "pwsh -Command echo",
            r#""C:\Program Files\PowerShell\7\pwsh.exe" -Command echo"#,
            r#"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe -Command echo"#,
        ] {
            assert!(powershell_args(command).is_some(), "{command}");
        }
        for command in ["echo powershell", "powershell-script.cmd", ""] {
            assert!(powershell_args(command).is_none(), "{command}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn default_shell_rejects_nested_powershell() {
        let err = validate_shell_command(
            ExecShell::Default,
            "powershell.exe -NoProfile -Command Write-Output 中文",
        )
        .unwrap_err();
        assert!(err.to_string().contains("shell='powershell'"));

        validate_shell_command(ExecShell::PowerShell, "Write-Output 中文").unwrap();
        for command in ["powershell -NoProfile -Command \"Get-Process\"", "pwsh -WorkingDirectory . -Command Get-Location",
            "pwsh -NoExit -wd 'directory with spaces' -c Get-Location",
            "& 'C:\\Program Files\\PowerShell\\7\\pwsh.exe' -NoProfile -c \"Get-Process\""] {
            assert!(validate_shell_command(ExecShell::PowerShell, command).is_err(), "{command}");
        }
        validate_shell_command(ExecShell::PowerShell, "powershell -File task.ps1 -Command status").unwrap();
        for command in ["dir & powershell.exe -NoProfile -Command echo", "cmd /d /c pwsh -c echo",
            "echo ok|pwsh -Command echo", r#"cmd /c "powershell -Command echo""#] {
            assert!(validate_shell_command(ExecShell::Default, command).is_err(), "{command}");
        }
        for command in ["echo powershell -Command text", r#"echo "dir & powershell -Command x""#,
            "dir & pwsh -File task.ps1 -Command status"] {
            validate_shell_command(ExecShell::Default, command).unwrap();
        }
        for command in ["'pwsh -Command text'", "Write-Output ok # ; pwsh -Command x",
            "Write-Output @'\n; pwsh -Command x\n'@"] {
            validate_shell_command(ExecShell::PowerShell, command).unwrap();
        }
    }

    #[test]
    fn rejects_syntax_the_selected_windows_shell_cannot_run() {
        for command in [
            "pwd; ls -la",
            r"python tools\make-sha256.py; Get-Content SHA256SUMS.txt -TotalCount 6",
            "ls -la .. 2>/dev/null",
            "python - <<'PY'\nprint(1)\nPY",
            "@'\nimport re\n'@ | python -",
            r"Get-Content evidence\tree.txt | Select-Object -Last 40",
            "dir a.txt & Get-Content a.txt",
        ] {
            assert!(foreign_shell_syntax(false, command, false).is_some(), "cmd: {command}");
        }
        for command in [
            r#"dir /a "C:\Users\D5" | findstr /i "portal heart" & echo ===X=== & dir /a"#,
            r#"python -c "import sys; print(sys.version)""#,
            r"set PATH=C:\a;C:\b",
            "git -C repo rev-parse --short HEAD && git status || echo failed",
            "docker-compose up 2>&1",
            "echo 中文",
            r#"findstr /n /c:"a; b" notes.md"#,
        ] {
            assert_eq!(foreign_shell_syntax(false, command, false), None, "cmd: {command}");
        }
        for command in [
            "python3 - <<'PY'\nprint(1)\nPY",
            "dir /b",
            r#"Get-ChildItem; dir /s /b "C:\x""#,
            "npm ci && npm test",
            "cat x.txt 2>/dev/null",
        ] {
            assert!(foreign_shell_syntax(true, command, false).is_some(), "powershell: {command}");
        }
        for command in [
            "Write-Output '中文命令成功'",
            "@'\nprint(1 << 2); x = 'a' and \"b\" or 'it''s'\nprint('&& || /dev/null')\n'@ | python3 -",
            "Write-Output \"a && b\"; Write-Output 'c || d'",
            "Write-Output \"`\"a && b`\"\"",
            r"Get-ChildItem -Name; dir C:\x",
            "$line = [Console]::ReadLine(); Write-Output $line",
            "if ($?) { 'ok' } 2>$null",
        ] {
            assert_eq!(foreign_shell_syntax(true, command, false), None, "powershell: {command}");
        }
    }

    #[test]
    fn informative_exit_reads_the_status_of_the_last_command() {
        if cfg!(windows) {
            assert_eq!(informative_exit(ExecShell::Default, r#"findstr /n "a & b" notes.md"#, 1), Some("没有找到匹配项"));
            assert_eq!(informative_exit(ExecShell::Default, r#"type log.txt | C:\Windows\System32\FINDSTR.EXE error"#, 1), Some("没有找到匹配项"));
            assert_eq!(informative_exit(ExecShell::Default, "cmd /c exit 1 && findstr needle notes.md", 1), None);
            assert_eq!(informative_exit(ExecShell::Default, "fc a.txt b.txt", 1), Some("两个文件内容不同"));
            assert!(informative_exit(ExecShell::Default, "robocopy src dst /E", 3).is_some());
            assert_eq!(informative_exit(ExecShell::Default, "robocopy src dst /E", 8), None);
            assert_eq!(informative_exit(ExecShell::Default, "findstr x a.txt & echo done", 1), None);
            assert_eq!(informative_exit(ExecShell::Default, "findstr x a.txt", 2), None);
        } else {
            assert_eq!(informative_exit(ExecShell::Default, "cat log | grep -n error", 1), Some("没有找到匹配项"));
            assert_eq!(informative_exit(ExecShell::Default, "false && grep x a", 1), None);
            assert_eq!(informative_exit(ExecShell::Default, "diff a b", 1), Some("两个文件内容不同"));
            assert_eq!(informative_exit(ExecShell::Default, "grep x a; ls missing", 1), None);
        }
        assert_eq!(informative_exit(ExecShell::Default, "python check.py", 1), None);
    }

    #[test]
    fn allowlist_empty_skips_metachar_check() {
        let allow: Vec<String> = vec![];
        assert!(validate_exec_allowlist("ls; rm -rf /", &allow).is_ok());
    }

    #[test]
    fn allowlist_blocks_semicolon_injection() {
        let allow = vec!["ls".to_string()];
        let err = validate_exec_allowlist("ls; rm -rf /", &allow).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("not in exec allowlist") || msg.contains("metacharacters"),
            "unexpected error: {}",
            msg
        );
    }

    #[test]
    fn allowlist_allows_simple_ls() {
        let allow = vec!["ls".to_string()];
        assert!(validate_exec_allowlist("ls -la", &allow).is_ok());
    }

    #[test]
    fn allowlist_blocks_subshell() {
        let allow = vec!["echo".to_string()];
        let err = validate_exec_allowlist("echo $(rm -rf /)", &allow).unwrap_err();
        assert!(err
            .to_string()
            .contains("Command contains shell metacharacters with non-allowlisted commands"));
    }

    #[test]
    fn shell_program_matches_target() {
        #[cfg(unix)]
        {
            assert_eq!(shell_program(), "sh");
            assert_eq!(shell_arg_flag(), "-c");
        }
        #[cfg(windows)]
        {
            assert_eq!(shell_program(), "cmd");
        }
        #[cfg(not(any(unix, windows)))]
        {
            assert_eq!(shell_program(), "sh");
            assert_eq!(shell_arg_flag(), "-c");
        }
    }

    #[test]
    fn git_discovery_requires_complete_installation_and_respects_order() {
        let temp = std::env::temp_dir().join(format!("portal-git-test-{}", uuid::Uuid::new_v4()));
        let first = temp.join("custom Git");
        let second = temp.join("Program Files/Git");
        std::fs::create_dir_all(first.join("usr/bin")).unwrap();
        assert!(git_usr_bin([first.clone()]).is_none());
        for root in [&first, &second] {
            std::fs::create_dir_all(root.join("cmd")).unwrap();
            std::fs::create_dir_all(root.join("usr/bin")).unwrap();
            for file in ["cmd/git.exe", "usr/bin/ls.exe", "usr/bin/bash.exe"] {
                std::fs::write(root.join(file), b"fixture").unwrap();
            }
        }
        assert_eq!(
            git_usr_bin([first.clone(), second.clone()]),
            Some(first.join("usr/bin"))
        );
        assert_eq!(
            git_usr_bin([second.clone(), first]),
            Some(second.join("usr/bin"))
        );
        assert!(git_usr_bin([std::path::PathBuf::from("relative/Git")]).is_none());
        std::fs::remove_dir_all(temp).unwrap();
    }
}
