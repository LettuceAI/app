#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemIdentity {
    pub os_name: String,
    pub os_version: String,
    /// Empty when the system reports none.
    pub locale: String,
}

#[must_use]
pub fn system_identity() -> SystemIdentity {
    SystemIdentity {
        os_name: os_name(),
        os_version: sysinfo::System::os_version().unwrap_or_default(),
        locale: sys_locale::get_locale().unwrap_or_default(),
    }
}

fn os_name() -> String {
    if cfg!(target_os = "windows") {
        "Windows".to_owned()
    } else if cfg!(target_os = "macos") {
        "macOS".to_owned()
    } else if cfg!(target_os = "ios") {
        "iOS".to_owned()
    } else if cfg!(target_os = "android") {
        "Android".to_owned()
    } else if std::env::var_os("FLATPAK_ID").is_some() {
        "Flatpak".to_owned()
    } else {
        sysinfo::System::name().unwrap_or_else(|| "Linux".to_owned())
    }
}
