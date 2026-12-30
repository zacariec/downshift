fn main() {
    println!("cargo:rerun-if-changed=resources/app.manifest");
    println!("cargo:rerun-if-changed=resources/app.ico");
    println!("cargo:rerun-if-changed=../../ui/app.slint");
    println!("cargo:rerun-if-changed=../../ui/theme.slint");
    println!("cargo:rerun-if-changed=../../ui/types.slint");
    println!("cargo:rerun-if-changed=../../ui/components.slint");
    println!("cargo:rerun-if-changed=../../ui/tray.slint");
    println!("cargo:rerun-if-changed=../../ui/dashboard.slint");

    slint_build::compile("../../ui/app.slint").expect("Failed to compile Slint UI");

    println!("cargo:rerun-if-env-changed=PS_BUILD_SHA");
    println!("cargo:rustc-env=PS_GITHUB_REPO=zacariec/downshift");
    let build_sha = std::env::var("PS_BUILD_SHA")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::process::Command::new("git")
                .args(["rev-parse", "--short", "HEAD"])
                .output()
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "local".to_string());
    println!("cargo:rustc-env=PS_BUILD_SHA={build_sha}");

    #[cfg(windows)]
    {
        let ver = env!("CARGO_PKG_VERSION");
        let win_ver = format!("{ver}.0");
        let mut res = winresource::WindowsResource::new();
        res.set_manifest_file("resources/app.manifest");
        let local_icon = std::path::Path::new("resources/app.ico");
        let fallback_icon = std::path::Path::new("../../../src/app.ico");
        let icon_path = if local_icon.exists() {
            Some(local_icon)
        } else if fallback_icon.exists() {
            Some(fallback_icon)
        } else {
            None
        };
        if let Some(p) = icon_path {
            if let Some(s) = p.to_str() {
                res.set_icon(s);
            }
        }
        res.set("ProductName", "Downshift");
        res.set("InternalName", "Downshift");
        res.set("OriginalFilename", "Downshift.exe");
        res.set(
            "FileDescription",
            "Downshift — Adaptive GPU & Workload Tuner",
        );
        res.set("FileVersion", &win_ver);
        res.set("ProductVersion", &win_ver);
        res.compile().expect("Failed to compile Windows resources");
    }
}
