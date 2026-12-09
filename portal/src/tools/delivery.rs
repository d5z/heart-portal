use crate::{bounded_file, config::PortalConfig, tools::file};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Component, Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

const FILE_LIMIT: usize = 32 * 1024 * 1024; // Work collector's per-file limit.

// In old runs the model used a compound cmd.exe command to archive previous
// evidence. The middle copies can succeed even when cd and the final dir fail.
#[cfg(windows)]
pub(super) fn legacy_archive_command(args: &Value) -> bool {
    if !matches!(args["shell"].as_str(), None | Some("default" | "cmd")) {
        return false;
    }
    let Some(command) = args["command"].as_str() else {
        return false;
    };
    let mut manifest_backup = false;
    let mut listing = false;
    for segment in command
        .split('&')
        .filter(|segment| !segment.trim().is_empty())
    {
        let mut words = segment.split_whitespace();
        let Some(verb) = words.next() else {
            return false;
        };
        match verb.to_ascii_lowercase().as_str() {
            "copy" => {
                let source = words.next().unwrap_or("").trim_matches('"');
                let target = words.next().unwrap_or("").trim_matches('"').to_ascii_lowercase();
                manifest_backup |= source.eq_ignore_ascii_case("manifest.json") && target.starts_with("archive_manifest_");
            }
            "dir" => listing = true,
            "cd" | "mkdir" | "md" => (),
            _ => return false,
        }
    }
    manifest_backup && listing
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    report: String,
    files: Vec<String>,
}

pub(super) async fn publish(
    config: &PortalConfig,
    run: &(String, u64),
    args: Value,
) -> Result<Value> {
    let submission: Submission = serde_json::from_value(args)?;
    ensure!(
        !submission.report.trim().is_empty() && submission.report.len() <= 100_000,
        "Expected a nonempty report of at most 100000 bytes"
    );
    ensure!(
        submission.files.len() <= 16,
        "Submit at most 16 evidence files"
    );
    let config = config.clone();
    let (id, started_ms) = run.clone();
    tokio::task::spawn_blocking(move || archive(&config, &id, started_ms, submission)).await?
}

fn archive(
    config: &PortalConfig,
    id: &str,
    started_ms: u64,
    submission: Submission,
) -> Result<Value> {
    let root = file::canonical_workspace_root(config)?;
    let parent = root.join("work-deliveries");
    fs::create_dir_all(&parent)?;
    ensure!(
        parent.canonicalize()? == parent,
        "Delivery directory must be inside the workspace without redirects"
    );
    let destination = parent.join(id);
    let stage = parent.join(format!(".staging-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&stage)?;
    let result = (|| -> Result<Value> {
        let mut evidence = Vec::new();
        let mut names = vec![String::from("report.md"), String::from("manifest.json")];
        let started = httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_millis(started_ms));
        let report = format!(
            "# 任务交付报告\n\n任务 `{id}` · 本轮开始时间 {started}\n\n{}\n",
            submission.report.trim()
        );
        fs::write(stage.join("report.md"), &report)?;

        let mut inputs = submission.files;
        // Retain the legacy hand-written index separately. A run never replaces
        // the project's manifest or another run's published evidence.
        let legacy = root.join("manifest.json").try_exists()?;
        if legacy {
            inputs.push(String::from("manifest.json"));
        }
        for (index, source) in inputs.iter().enumerate() {
            let relative = Path::new(source);
            ensure!(
                !source.contains(':')
                    && relative
                        .components()
                        .all(|p| matches!(p, Component::Normal(_))),
                "Expected a workspace-relative evidence path: {source}"
            );
            let path = root.join(relative);
            ensure!(
                path.canonicalize()
                    .with_context(|| format!("Missing evidence: {source}"))?
                    == path
                    && !file::sensitive_read(config, &path)?,
                "Evidence must be a regular, non-sensitive workspace file: {source}"
            );
            let bytes = bounded_file::read_single_link(&path, FILE_LIMIT)
                .with_context(|| format!("Read evidence {source}"))?;
            let name = if legacy && index + 1 == inputs.len() {
                String::from("previous-manifest.json")
            } else {
                ensure!(!["report.md", "manifest.json", "previous-manifest.json"].iter().any(|name| source.eq_ignore_ascii_case(name)),
                    "Reserved delivery filename: {source}. The previous manifest is included automatically.");
                source.replace('\\', "/")
            };
            let target = stage.join(&name);
            fs::create_dir_all(target.parent().context("Missing evidence parent")?)?;
            ensure!(!target.exists(), "Duplicate or reserved delivery filename: {name}");
            fs::write(&target, &bytes)?;
            let digest = Sha256::digest(&bytes);
            ensure!(
                Sha256::digest(bounded_file::read_single_link(&target, FILE_LIMIT)?) == digest,
                "Evidence verification failed: {source}"
            );
            evidence.push(json!({"source":source,"file":name,"bytes":bytes.len(),"sha256":format!("{digest:x}")}));
            names.push(name);
        }
        let manifest = serde_json::to_vec_pretty(&json!({
            "task_id":id, "started_ms":started_ms, "report":"report.md",
            "report_sha256":format!("{:x}", Sha256::digest(report.as_bytes())), "files":evidence
        }))?;
        fs::write(stage.join("manifest.json"), &manifest)?;
        if let Err(error) = fs::rename(&stage, &destination) {
            if !destination.is_dir() {
                return Err(error.into());
            }
            ensure!(
                destination.canonicalize()? == destination,
                "Unexpected delivery directory"
            );
            for name in &names {
                ensure!(
                    bounded_file::read_single_link(&destination.join(name), FILE_LIMIT)?
                        == bounded_file::read_single_link(&stage.join(name), FILE_LIMIT)?,
                    "Run already published with different content: {name}"
                );
            }
        }
        let mut text = format!("本轮交付已归档。\nmanifest_sha256: {:x}\n", Sha256::digest(&manifest));
        for name in names {
            let path: PathBuf = destination.join(&name);
            let url = url::Url::from_file_path(path)
                .map_err(|_| anyhow::anyhow!("Invalid archive URL"))?;
            let label = name
                .replace('\\', "\\\\")
                .replace('[', "\\[")
                .replace(']', "\\]");
            text.push_str(&format!("\n- [{label}](<{url}>)"));
        }
        Ok(json!({"content":[{"type":"text","text":text}]}))
    })();
    // Only this invocation's exclusively created staging directory is discarded.
    if stage.exists() {
        fs::remove_dir_all(&stage)?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn refuses_partial_december_9_shell_archive() {
        let command = r"cd /d D:\test\being\arco-text-save-test & copy manifest.json archive_manifest_round4.json >nul & copy measurements.md archive_measurements_round4.md >nul & dir archive_*.* /b";
        assert!(legacy_archive_command(&json!({"command":command})));
        assert!(!legacy_archive_command(&json!({"command":"copy input.png working.png && dir working.png"})));
        assert!(!legacy_archive_command(
            &json!({"shell":"cmd", "command":"dir evidence_round5 /b"})
        ));
    }

    #[tokio::test]
    async fn publishes_december_9_evidence_once_and_preserves_previous_round() {
        let root = std::env::temp_dir().join(format!("portal-delivery-{}", uuid::Uuid::new_v4()));
        let mut config = PortalConfig::default();
        config.security.workspace_root = root.clone();
        config.prepare_workspace().unwrap();
        let evidence = "evidence_round5/09_reopened_full.png";
        fs::create_dir(root.join("evidence_round5")).unwrap();
        fs::write(root.join(evidence), b"reopened").unwrap();
        fs::write(root.join("manifest.json"), b"{\"round\":4}").unwrap();
        fs::write(root.join("measurements_round5.md"), b"358x211").unwrap();
        let run = ("sub_round5".to_owned(), 1796775299000);
        let args =
            json!({"report":"Reopened successfully.","files":[evidence,"measurements_round5.md"]});
        let result = publish(&config, &run, args.clone()).await.unwrap();
        let dir = root.join("work-deliveries/sub_round5");
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["started_ms"], run.1);
        assert_eq!(fs::read(dir.join(evidence)).unwrap(), b"reopened");
        assert_eq!(
            manifest["files"][0]["sha256"],
            format!("{:x}", Sha256::digest(b"reopened"))
        );
        assert_eq!(
            fs::read(dir.join("previous-manifest.json")).unwrap(),
            fs::read(root.join("manifest.json")).unwrap()
        );
        assert!(result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("/sub_round5/report.md"));
        assert_eq!(publish(&config, &run, args.clone()).await.unwrap(), result);
        fs::write(root.join(evidence), b"changed").unwrap();
        assert!(publish(&config, &run, args).await.is_err());
        assert_eq!(
            fs::read(dir.join(evidence)).unwrap(),
            b"reopened"
        );
        let next = ("sub_next".to_owned(), run.1 + 1);
        for invalid in ["missing.png", "../outside.png"] {
            assert!(publish(
                &config,
                &next,
                json!({"report":"test","files":[evidence,invalid]})
            )
            .await
            .is_err());
            assert!(!root.join("work-deliveries/sub_next").exists());
        }
        assert_eq!(
            fs::read_dir(root.join("work-deliveries")).unwrap().count(),
            1
        );
        fs::remove_dir_all(root).unwrap();
    }
}
