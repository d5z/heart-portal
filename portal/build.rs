use std::{env, path::PathBuf, process::Command};

fn build_mac_computer() {
    let src = "src/computer/macos";
    println!("cargo:rerun-if-changed={src}");
    println!("cargo:rerun-if-env-changed=DEVELOPER_DIR");
    let mut files: Vec<_> = std::fs::read_dir(src)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|file| file.extension().is_some_and(|ext| ext == "swift"))
        .collect();
    files.sort();
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        arch => panic!("Unsupported macOS architecture: {arch}"),
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    // Target 11 so the standalone Portal can load without ScreenCaptureKit.
    // The Swift entry requires macOS 13 before starting either capture path.
    let compiler = Command::new("xcrun")
        .args(["--find", "swiftc"])
        .output()
        .expect("locate swiftc");
    assert!(
        compiler.status.success(),
        "swiftc missing from the active macOS toolchain"
    );
    let swiftc = PathBuf::from(String::from_utf8(compiler.stdout).unwrap().trim());
    let status = Command::new("xcrun")
        .args([
            "--sdk",
            "macosx",
            "swiftc",
            "-swift-version",
            "5",
            "-target",
            &format!("{arch}-apple-macosx11.0"),
            "-parse-as-library",
            "-module-name",
            "PortalComputer",
            "-emit-library",
            "-static",
            "-O",
            "-whole-module-optimization",
        ])
        .args(files)
        .arg("-o")
        .arg(out.join("libportal_computer.a"))
        .status()
        .expect("compile the macOS computer driver with swiftc");
    assert!(status.success(), "macOS computer driver build failed");

    // swiftc normally supplies its compatibility archives at the final link.
    // Here rustc drives that link, so provide the matching toolchain directory.
    let libraries = swiftc
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("lib/swift/macosx");
    println!("cargo:rustc-link-search=native={}", libraries.display());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=portal_computer");
    println!("cargo:rustc-link-search=native=/usr/lib/swift");
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
}

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        return build_mac_computer();
    }
    println!("cargo:rerun-if-changed=src/windows_background.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // Embed a GUI launcher: single-exe installs need no VBScript or compiler.
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("portal-background-v1.exe");
    let mut compiler = Command::new(env::var_os("RUSTC").unwrap());
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        compiler.args(["-C", "target-feature=+crt-static"]);
    }
    if let Ok(linker) = env::var("RUSTC_LINKER") {
        compiler.arg("-C").arg(format!("linker={linker}"));
    }
    let status = compiler
        .args([
            "--edition=2021",
            "--crate-name",
            "portal_background",
            "--target",
        ])
        .arg(env::var_os("TARGET").unwrap())
        .args([
            "-C",
            "opt-level=s",
            "-C",
            "panic=abort",
            "-C",
            "strip=symbols",
        ])
        .arg("src/windows_background.rs")
        .arg("-o")
        .arg(output)
        .status()
        .expect("compile the Windows background launcher");
    assert!(status.success(), "Windows background launcher build failed");
}
