use anyhow::Result;
use std::path::Path;

#[cfg(target_os = "windows")]
pub const INNO_APP_ID_UNINSTALL_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{8F4B9A2C-7E1D-4C3A-9B52-6A1E3D8F4C20}_is1";

/// Holds the named mutex checked by the Windows Inno Setup installer (`AppMutex`)
/// so upgrades and uninstalls know when aerodrop is running.
pub struct InstanceMutex {
    #[cfg(target_os = "windows")]
    handle: *mut core::ffi::c_void,
}

#[cfg(target_os = "windows")]
unsafe impl Send for InstanceMutex {}

impl InstanceMutex {
    pub fn acquire() -> Self {
        #[cfg(target_os = "windows")]
        {
            use windows_sys::Win32::System::Threading::CreateMutexW;
            let name: Vec<u16> = "Local\\aerodrop-desktop-running\0".encode_utf16().collect();
            let handle = unsafe { CreateMutexW(core::ptr::null(), 0, name.as_ptr()) };
            Self { handle }
        }
        #[cfg(not(target_os = "windows"))]
        {
            Self {}
        }
    }
}

impl Drop for InstanceMutex {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        if !self.handle.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
            self.handle = core::ptr::null_mut();
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn format_windows_autostart_cmd(exe: &Path) -> String {
    format!("\"{}\" --minimized", exe.display())
}

#[cfg(any(target_os = "windows", test))]
fn format_windows_context_menu_cmd(exe: &Path) -> String {
    format!("\"{}\" --send \"%1\"", exe.display())
}

#[cfg(any(not(target_os = "windows"), test))]
fn format_linux_autostart_entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=aerodrop\nExec=\"{}\" --minimized\nX-GNOME-Autostart-enabled=true\n",
        exe.display()
    )
}

#[cfg(any(not(target_os = "windows"), test))]
fn format_linux_desktop_entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=aerodrop\nComment=Send with aerodrop\nExec=\"{}\" --send %F\nIcon=aerodrop\nTerminal=false\nCategories=Network;FileTransfer;\nMimeType=application/octet-stream;inode/directory;\n",
        exe.display()
    )
}

pub fn is_autostart_enabled() -> bool {
    #[cfg(target_os = "windows")]
    {
        use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        hkcu.open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Run", KEY_READ)
            .and_then(|k| k.get_value::<String, _>("aerodrop"))
            .is_ok()
    }
    #[cfg(not(target_os = "windows"))]
    {
        dirs::config_dir()
            .map(|d| d.join("autostart").join("aerodrop.desktop").is_file())
            .unwrap_or(false)
    }
}

pub fn set_autostart_enabled(enabled: bool) -> Result<()> {
    let exe = std::env::current_exe()?;
    #[cfg(target_os = "windows")]
    {
        use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if enabled {
            let (key, _) = hkcu.create_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")?;
            key.set_value("aerodrop", &format_windows_autostart_cmd(&exe))?;
        } else if let Ok(key) =
            hkcu.open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Run", KEY_SET_VALUE)
        {
            let _ = key.delete_value("aerodrop");
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let dir = dirs::config_dir()
            .ok_or_else(|| anyhow::anyhow!("could not resolve XDG config directory"))?
            .join("autostart");
        let path = dir.join("aerodrop.desktop");
        if enabled {
            std::fs::create_dir_all(&dir)?;
            std::fs::write(&path, format_linux_autostart_entry(&exe))?;
        } else if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }
}

pub fn is_context_menu_enabled() -> bool {
    #[cfg(target_os = "windows")]
    {
        use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        hkcu.open_subkey_with_flags(r"Software\Classes\*\shell\Aerodrop", KEY_READ)
            .is_ok()
    }
    #[cfg(not(target_os = "windows"))]
    {
        dirs::data_local_dir()
            .map(|d| d.join("applications").join("aerodrop.desktop").is_file())
            .unwrap_or(false)
    }
}

pub fn set_context_menu_enabled(enabled: bool) -> Result<()> {
    let exe = std::env::current_exe()?;
    #[cfg(target_os = "windows")]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let bases = [
            r"Software\Classes\*\shell\Aerodrop",
            r"Software\Classes\Directory\shell\Aerodrop",
        ];
        if enabled {
            let icon_val = format!("\"{}\",0", exe.display());
            let cmd_val = format_windows_context_menu_cmd(&exe);
            for base in bases {
                let (key, _) = hkcu.create_subkey(base)?;
                key.set_value("", &"Send with aerodrop")?;
                key.set_value("Icon", &icon_val)?;
                let (cmd_key, _) = hkcu.create_subkey(format!(r"{base}\command"))?;
                cmd_key.set_value("", &cmd_val)?;
            }
        } else {
            for base in bases {
                let _ = hkcu.delete_subkey_all(base);
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let data_dir = dirs::data_local_dir()
            .ok_or_else(|| anyhow::anyhow!("could not resolve XDG data directory"))?;
        let apps_dir = data_dir.join("applications");
        let desktop_path = apps_dir.join("aerodrop.desktop");
        let icon_dir = data_dir.join("icons/hicolor/128x128/apps");
        let icon_path = icon_dir.join("aerodrop.png");
        if enabled {
            std::fs::create_dir_all(&apps_dir)?;
            std::fs::create_dir_all(&icon_dir)?;
            std::fs::write(&icon_path, crate::icons::BRAND_PNG)?;
            std::fs::write(&desktop_path, format_linux_desktop_entry(&exe))?;
        } else {
            if desktop_path.exists() {
                std::fs::remove_file(&desktop_path)?;
            }
            if icon_path.exists() {
                let _ = std::fs::remove_file(&icon_path);
            }
        }
        Ok(())
    }
}

/// Keeps Windows Apps & Features `DisplayVersion` in sync after an in-app self-update.
pub fn sync_installed_display_version(version: &str) {
    #[cfg(target_os = "windows")]
    {
        use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if let Ok(key) = hkcu.open_subkey_with_flags(INNO_APP_ID_UNINSTALL_KEY, KEY_SET_VALUE) {
            let _ = key.set_value("DisplayVersion", &version);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = version;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_and_desktop_entry_formatting() {
        let win_exe = Path::new(r"C:\Users\Alice\AppData\Local\Programs\aerodrop\aerodrop.exe");
        assert_eq!(
            format_windows_autostart_cmd(win_exe),
            r#""C:\Users\Alice\AppData\Local\Programs\aerodrop\aerodrop.exe" --minimized"#
        );
        assert_eq!(
            format_windows_context_menu_cmd(win_exe),
            r#""C:\Users\Alice\AppData\Local\Programs\aerodrop\aerodrop.exe" --send "%1""#
        );

        let linux_exe = Path::new("/opt/aerodrop/aerodrop");
        let auto = format_linux_autostart_entry(linux_exe);
        assert!(auto.contains("Exec=\"/opt/aerodrop/aerodrop\" --minimized"));
        let entry = format_linux_desktop_entry(linux_exe);
        assert!(entry.contains("Exec=\"/opt/aerodrop/aerodrop\" --send %F"));
        assert!(entry.contains("MimeType=application/octet-stream;inode/directory;"));
    }
}
