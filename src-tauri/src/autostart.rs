use winreg::enums::*;
use winreg::RegKey;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "NASDriveUI";

pub fn is_enabled() -> bool {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(key) = hkcu.open_subkey(RUN_KEY) else {
        return false;
    };
    key.get_value::<String, _>(VALUE_NAME).is_ok()
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let cmd = format!("\"{}\" --minimized", exe.display());
        let (key, _) = hkcu
            .create_subkey(RUN_KEY)
            .map_err(|e| format!("Registry open failed: {e}"))?;
        key.set_value(VALUE_NAME, &cmd)
            .map_err(|e| format!("Registry write failed: {e}"))?;
    } else if let Ok(key) = hkcu.open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE) {
        let _ = key.delete_value(VALUE_NAME);
    }
    Ok(())
}
