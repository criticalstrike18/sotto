// desktop/src/startup.rs
//! Windows Startup Registry integration for Sotto.
//!
//! Automatically registers or unregisters Sotto in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//! with the `--startup` flag so it boots cleanly into background tray without popping the studio suite.

use std::path::{Path, PathBuf};

#[cfg(target_os = "windows")]
fn encode_wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Extracts the executable path from a Windows Run command string such as
/// `"C:\Program Files\Sotto\sotto.exe" --startup` or `C:\Sotto\sotto.exe --startup`.
pub(crate) fn extract_registered_exe_path(raw_cmd: &str) -> Option<String> {
    let trimmed = raw_cmd.trim().trim_end_matches('\0').trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let path = rest[..end].trim();
        return (!path.is_empty()).then(|| path.to_string());
    }
    let first_tok = trimmed.split_whitespace().next()?.trim();
    (!first_tok.is_empty()).then(|| first_tok.to_string())
}

fn normalize_path_str(path: &Path) -> String {
    let s = path.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    if cfg!(windows) {
        stripped.replace('/', "\\").to_ascii_lowercase()
    } else {
        stripped.to_string()
    }
}

pub(crate) fn paths_match(a: &Path, b: &Path) -> bool {
    normalize_path_str(a) == normalize_path_str(b)
}

pub(crate) fn is_dev_build_exe(path: &Path) -> bool {
    let norm = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    norm.contains("/target/debug/") || norm.contains("/target/release/")
}

pub(crate) fn should_reconcile_missing_startup_target(
    registered_exe: Option<&Path>,
    registered_exists: bool,
    current_exe: &Path,
) -> bool {
    let Some(reg) = registered_exe else {
        return false;
    };
    !is_dev_build_exe(current_exe) && !paths_match(reg, current_exe) && !registered_exists
}

#[cfg(target_os = "windows")]
fn read_registered_startup_exe() -> Option<PathBuf> {
    unsafe {
        use windows_sys::Win32::System::Registry::{
            RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_SZ,
        };

        let subkey = encode_wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
        let val_name = encode_wide("Sotto");
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }

        let mut val_type: u32 = 0;
        let mut data_len: u32 = 0;
        let probe_res = RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            std::ptr::null_mut(),
            &mut val_type,
            std::ptr::null_mut(),
            &mut data_len,
        );
        if probe_res != 0 || data_len == 0 || data_len > 65_536 || val_type != REG_SZ {
            RegCloseKey(hkey);
            return None;
        }

        let mut buf: Vec<u16> = vec![0u16; (data_len as usize).div_ceil(2) + 1];
        let mut read_len = (buf.len() * std::mem::size_of::<u16>()) as u32;
        let read_res = RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            std::ptr::null_mut(),
            &mut val_type,
            buf.as_mut_ptr() as *mut u8,
            &mut read_len,
        );
        RegCloseKey(hkey);
        if read_res != 0 {
            return None;
        }

        let u16_len = (read_len as usize / 2).min(buf.len());
        let raw = String::from_utf16_lossy(&buf[..u16_len]);
        extract_registered_exe_path(&raw).map(PathBuf::from)
    }
}

#[cfg(not(target_os = "windows"))]
fn read_registered_startup_exe() -> Option<PathBuf> {
    None
}

/// Checks if this Sotto executable is registered to launch on Windows startup in HKCU Run.
/// Returns `false` if the registry value is missing, points to a deleted binary, or
/// points to a different executable path (e.g. a prior version in another folder).
pub fn is_startup_enabled() -> bool {
    #[cfg(target_os = "windows")]
    {
        let Some(reg_exe) = read_registered_startup_exe() else {
            return false;
        };
        if !reg_exe.is_file() {
            return false;
        }
        let Ok(cur_exe) = std::env::current_exe() else {
            return false;
        };
        paths_match(&reg_exe, &cur_exe)
    }
    #[cfg(not(target_os = "windows"))]
    false
}

/// If `HKCU\...\Run\Sotto` points to a moved/deleted executable from an older install
/// and the running process is not a Cargo `target/` dev build, re-points it here.
pub fn reconcile_startup_registration() {
    #[cfg(target_os = "windows")]
    {
        let Some(reg_exe) = read_registered_startup_exe() else {
            return;
        };
        let Ok(cur_exe) = std::env::current_exe() else {
            return;
        };
        if should_reconcile_missing_startup_target(Some(&reg_exe), reg_exe.is_file(), &cur_exe) {
            match set_startup_enabled(true) {
                Ok(()) => println!(
                    "[Startup] Repaired stale HKCU Run entry (missing {:?}) -> {:?}",
                    reg_exe, cur_exe
                ),
                Err(e) => eprintln!("[Startup Warning] Failed repairing stale HKCU Run entry: {}", e),
            }
        }
    }
}

/// Sets or removes Sotto's launch-on-startup registry entry in HKCU Run.
pub fn set_startup_enabled(enabled: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::System::Registry::{
            RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
            KEY_WRITE, REG_SZ,
        };

        let wide_exe_cmd = if enabled {
            let exe_path = std::env::current_exe()
                .map_err(|e| format!("Failed to get current executable path: {}", e))?;
            let cmd = format!("\"{}\" --startup", exe_path.to_string_lossy());
            Some((cmd.clone(), encode_wide(&cmd)))
        } else {
            None
        };

        let subkey = encode_wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
        let val_name = encode_wide("Sotto");
        let mut hkey: HKEY = std::ptr::null_mut();
        let open_res = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_WRITE, &mut hkey);
        if open_res != 0 {
            return Err(format!("Failed to open Run registry key: error code {}", open_res));
        }

        let res = if let Some((cmd, wide_cmd)) = wide_exe_cmd {
            let bytes_len = (wide_cmd.len() * std::mem::size_of::<u16>()) as u32;
            let set_res = RegSetValueExW(
                hkey,
                val_name.as_ptr(),
                0,
                REG_SZ,
                wide_cmd.as_ptr() as *const u8,
                bytes_len,
            );
            if set_res == 0 {
                println!("[Startup] Successfully registered in HKCU Run: {}", cmd);
                Ok(())
            } else {
                Err(format!("Failed to write registry value: error code {}", set_res))
            }
        } else {
            let del_res = RegDeleteValueW(hkey, val_name.as_ptr());
            // Error code 2 = ERROR_FILE_NOT_FOUND (already unregistered)
            if del_res == 0 || del_res == 2 {
                println!("[Startup] Successfully unregistered from HKCU Run");
                Ok(())
            } else {
                Err(format!("Failed to delete registry value: error code {}", del_res))
            }
        };

        RegCloseKey(hkey);
        res
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = enabled;
        Err("Launch on startup is not yet implemented for non-Windows platforms".to_string())
    }
}

/// Returns whether launch-on-startup integration is implemented on the current OS.
pub fn is_supported() -> bool {
    cfg!(target_os = "windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_quoted_and_unquoted_exe_paths() {
        assert_eq!(
            extract_registered_exe_path(r#""C:\Users\Alice\AppData\Local\Sotto\sotto-windows.exe" --startup"#),
            Some(r"C:\Users\Alice\AppData\Local\Sotto\sotto-windows.exe".to_string())
        );
        assert_eq!(
            extract_registered_exe_path("C:\\Sotto\\sotto.exe --startup\0"),
            Some(r"C:\Sotto\sotto.exe".to_string())
        );
        assert_eq!(extract_registered_exe_path("   \0 "), None);
    }

    #[test]
    fn reconcile_heals_missing_old_exe_but_skips_dev_or_existing_side_by_side() {
        let installed = Path::new(r"C:\Users\Alice\AppData\Local\Sotto\sotto-windows.exe");
        let missing_old = Path::new(r"C:\Old\sotto-windows.exe");
        let dev_build = Path::new(r"D:\whiper-mobile\desktop\target\debug\sotto-windows.exe");

        // Missing old exe + real installed exe -> heal to installed exe.
        assert!(should_reconcile_missing_startup_target(
            Some(missing_old),
            false,
            installed
        ));
        // Existing side-by-side exe -> do not silently hijack another active install.
        assert!(!should_reconcile_missing_startup_target(
            Some(missing_old),
            true,
            installed
        ));
        // Cargo target/ dev build -> never hijack Run\Sotto.
        assert!(!should_reconcile_missing_startup_target(
            Some(missing_old),
            false,
            dev_build
        ));
        // Already pointing to current_exe -> no-op.
        assert!(!should_reconcile_missing_startup_target(
            Some(installed),
            false,
            installed
        ));
    }
}
