fn main() {
    if !tauri_build::is_dev() {
        tauri_build::build();
        return;
    }

    // Local development bypasses the release workflow. Windows embeds an ICO
    // at build time, while generate_context! reads the PNG and macOS ICNS.
    let windows = tauri_build::WindowsAttributes::new().window_icon_path("icons/dev/icon.ico");
    tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows))
        .expect("build Tauri development resources");
    let mut config: serde_json::Value = std::env::var("TAURI_CONFIG")
        .map(|json| serde_json::from_str(&json).expect("valid Tauri configuration"))
        .unwrap_or_default();
    if config["bundle"]["icon"].is_null() {
        config["bundle"]["icon"] = serde_json::json!(["icons/dev/icon.png", "icons/dev/icon.icns"]);
        println!("cargo:rustc-env=TAURI_CONFIG={config}");
    }
}
