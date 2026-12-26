use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=swift/extract.swift");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR missing"));
    let lib_path = out_dir.join("libmnemo_extract.a");

    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "arm64".into());
    let swift_arch = match target_arch.as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        other => other,
    };
    let swift_target = format!("{swift_arch}-apple-macosx14.0");

    let sdk = Command::new("xcrun")
        .args(["--sdk", "macosx", "--show-sdk-path"])
        .output()
        .expect("failed to query macOS SDK via xcrun");
    assert!(sdk.status.success(), "xcrun --show-sdk-path failed");
    let sdk_path = String::from_utf8(sdk.stdout).expect("non-utf8 sdk path");
    let sdk_path = sdk_path.trim();

    let status = Command::new("swiftc")
        .args([
            "-O",
            "-parse-as-library",
            "-static",
            "-emit-library",
            "-module-name",
            "MnemoExtract",
            "-target",
            &swift_target,
            "-sdk",
            sdk_path,
            "-o",
            lib_path.to_str().expect("non-utf8 lib path"),
            "swift/extract.swift",
        ])
        .status()
        .expect("failed to execute swiftc");
    assert!(
        status.success(),
        "swiftc failed to build libmnemo_extract.a"
    );

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=mnemo_extract");

    // Link macOS system frameworks used by swift/extract.swift
    for fw in [
        "Foundation",
        "PDFKit",
        "Vision",
        "AppKit",
        "AVFoundation",
        "CoreGraphics",
        "CoreMedia",
        "UniformTypeIdentifiers",
    ] {
        println!("cargo:rustc-link-lib=framework={fw}");
    }

    // Add Swift runtime library search paths dynamically
    if let Ok(info) = Command::new("swiftc").arg("-print-target-info").output()
        && info.status.success()
        && let Ok(text) = String::from_utf8(info.stdout)
    {
        for line in text.lines() {
            let trimmed = line.trim().trim_matches([',', '"']);
            if trimmed.contains("/usr/lib/swift") {
                println!("cargo:rustc-link-search=native={trimmed}");
            }
        }
    }
    println!("cargo:rustc-link-search=native=/usr/lib/swift");
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
}
