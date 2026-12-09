use super::*;

#[test]
fn unknown_cloak_does_not_hide_a_verified_bound_target_or_establish_uniqueness() {
    let saved = WindowTarget { root: 1, pid: 2, process_started: 3 };
    let other = WindowTarget { root: 4, ..saved };
    let candidates = Candidates { executable: "Arco.exe", windows: vec![saved], unknown_cloak: true };
    assert_eq!(candidates.select(Some(&saved)).unwrap(), saved);
    assert!(candidates.select(Some(&other)).is_err());
    assert!(candidates.select(None).is_err());
}
use crate::{config::PortalConfig, tools::screenshot};
use std::{env, fs, process::Command};

#[tokio::test]
#[ignore = "requires an interactive Windows desktop"]
async fn job_handoff() -> Result<()> {
    if let Ok(mode) = env::var("PORTAL_TEST_HANDOFF_CASE") {
        let ready = format!("managed-{mode}");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !Path::new(&ready).exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        let guard = WindowGuard::new("portal-handoff-target.exe");
        let mut config = PortalConfig::default();
        config.security.workspace_root = env::current_dir()?;
        let path = format!("{mode}.png");
        let args = json!({"region":"full", "path":path});
        let result = screenshot::capture(&config, args, Some(&guard)).await?;
        if mode == "unique" || mode == "minimized" {
            assert_eq!(result["isError"].as_bool(), None, "{result}");
            guard.foreground()?;
            let pinned = WindowGuard::new("portal-handoff-target.exe");
            let mut old = *guard.target.get().unwrap();
            old.process_started ^= 1;
            pinned.target.set(old).unwrap();
            for _ in 0..2 {
                assert!(pinned.begin_capture().await.err().unwrap().to_string().contains("已确认的窗口不同"));
            }
            fs::write(format!("captured-{mode}"), "")?;
            let point_path = format!("point-{mode}");
            tokio::time::timeout(Duration::from_secs(3), async {
                while !Path::new(&point_path).exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await?;
            let point = fs::read_to_string(point_path)?;
            let (x, y) = point.split_once(',').context("missing target pixel")?;
            let token = guard.read_image(&fs::canonicalize(&path)?, &fs::read(&path)?)?;
            guard.input(json!({"screenshot_id":token, "action":"click", "x":x.parse::<i32>()?, "y":y.parse::<i32>()?}))?;
            assert!(
                Path::new(&format!("clicked-{mode}")).exists(),
                "target did not receive click at the sampled pixel"
            );
            fs::write(format!("return-{mode}"), "")?;
            tokio::time::timeout(Duration::from_secs(3), async {
                while guard.foreground().is_ok() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await?;
            if mode == "unique" {
                tokio::time::timeout(Duration::from_secs(3), async {
                    while !Path::new("second-foreground").exists() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }).await?;
                let other = screenshot::capture(&config, json!({"path":"other.png"}), Some(&guard)).await?;
                assert_eq!(other["failure_code"], "unconfirmed_foreground", "{other}");
                assert!(!Path::new("other.png").exists());
                fs::write("second-refused", "")?;
                tokio::time::timeout(Duration::from_secs(3), async {
                    while !Path::new("chat-restored").exists() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }).await?;
            }
            let second =
                screenshot::capture(&config, json!({"path":"later.png"}), Some(&guard)).await?;
            assert_eq!(second["failure_code"], "unconfirmed_foreground");
            assert!(!Path::new("later.png").exists());
        } else {
            assert_eq!(result["failure_code"], "unconfirmed_foreground", "{result}");
            let detail = result["content"][0]["text"].as_str().unwrap();
            let reason = match mode.as_str() {
                "missing" => "0 个",
                "ambiguous" => "2 个",
                "denied" => "Windows 未允许",
                _ => panic!("unexpected mode"),
            };
            assert!(detail.contains(reason), "{detail}");
            assert!(!Path::new(&path).exists());
        }
        return Ok(());
    }

    let dir = env::temp_dir().join(format!("portal-job-handoff-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir)?;
    let chat = dir.join("portal-desktop.exe");
    let csc = PathBuf::from(env::var_os("SystemRoot").unwrap())
        .join("Microsoft.NET/Framework64/v4.0.30319/csc.exe");
    fs::write(
        dir.join("WindowHandoff.cs"),
        include_bytes!("../../../tests/fixtures/WindowHandoff.cs"),
    )?;
    let built = Command::new(csc)
        .current_dir(&dir)
        .args([
            "/nologo",
            "/target:winexe",
            "/out:portal-desktop.exe",
            "/r:System.Windows.Forms.dll",
            "/r:System.Drawing.dll",
        ])
        .arg("WindowHandoff.cs")
        .status()?;
    assert!(built.success());
    fs::copy(&chat, dir.join("portal-handoff-target.exe"))?;
    let output = Command::new(&chat)
        .arg(env::current_exe()?)
        .current_dir(&dir)
        .output()?;
    fs::remove_dir_all(dir)?;
    print!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
