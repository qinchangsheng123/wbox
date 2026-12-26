//! 游戏库系统探测平台实现（P0-1）：winreg / 盘符扫描 / 文件系统读取收口。
//! 规则层 `game_lib.rs` 只通过 `GameLibraryPlatform` trait 访问这些能力。

use super::{DirEntryInfo, GameLibraryPlatform, RegHive};
use std::path::Path;

pub struct WindowsGameLibraryPlatform;

impl WindowsGameLibraryPlatform {
    fn hive(base: RegHive) -> winreg::HKEY {
        match base {
            RegHive::Hkcu => winreg::enums::HKEY_CURRENT_USER,
            RegHive::Hklm => winreg::enums::HKEY_LOCAL_MACHINE,
        }
    }

    fn view_flags(view: Option<u32>) -> u32 {
        match view {
            Some(0x0200) => winreg::enums::KEY_WOW64_32KEY,
            Some(0x0400) => winreg::enums::KEY_WOW64_64KEY,
            _ => 0,
        }
    }

    fn fixed_drive_letters_win() -> Vec<char> {
        use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
        const DRIVE_FIXED: u32 = 3;
        let mask = unsafe { GetLogicalDrives() };
        let mut out = Vec::new();
        for i in 2..26u32 {
            if (mask & (1 << i)) == 0 {
                continue;
            }
            let letter = (b'A' + i as u8) as char;
            let root: Vec<u16> = format!("{}:\\", letter).encode_utf16().chain([0]).collect();
            let dt = unsafe { GetDriveTypeW(windows::core::PCWSTR::from_raw(root.as_ptr())) };
            if dt == DRIVE_FIXED {
                out.push(letter);
            }
        }
        out
    }
}

impl GameLibraryPlatform for WindowsGameLibraryPlatform {
    fn registry_string(
        &self,
        hive: RegHive,
        path: &str,
        value: &str,
        view: Option<u32>,
    ) -> Option<String> {
        use winreg::RegKey;
        let flags = winreg::enums::KEY_READ | Self::view_flags(view);
        let hk = RegKey::predef(Self::hive(hive))
            .open_subkey_with_flags(path, flags)
            .ok()?;
        hk.get_value::<String, _>(value).ok()
    }

    fn registry_subkeys(&self, hive: RegHive, path: &str, view: Option<u32>) -> Vec<String> {
        use winreg::RegKey;
        let flags = winreg::enums::KEY_READ | Self::view_flags(view);
        match RegKey::predef(Self::hive(hive)).open_subkey_with_flags(path, flags) {
            Ok(hk) => hk.enum_keys().filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    fn registry_values(
        &self,
        hive: RegHive,
        path: &str,
        view: Option<u32>,
    ) -> Vec<(String, String)> {
        use winreg::RegKey;
        let flags = winreg::enums::KEY_READ | Self::view_flags(view);
        let hk = match RegKey::predef(Self::hive(hive)).open_subkey_with_flags(path, flags) {
            Ok(h) => h,
            Err(_) => return Vec::new(),
        };
        hk.enum_values()
            .filter_map(|r| r.ok())
            .filter_map(|(name, val)| match val.vtype {
                winreg::enums::RegType::REG_SZ | winreg::enums::RegType::REG_EXPAND_SZ => {
                    Some((name.to_lowercase(), val.to_string()))
                }
                _ => None,
            })
            .collect()
    }

    fn fixed_drive_letters(&self) -> Vec<char> {
        Self::fixed_drive_letters_win()
    }

    fn read_to_string(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn read_dir(&self, path: &Path) -> Vec<DirEntryInfo> {
        let Ok(rd) = std::fs::read_dir(path) else {
            return Vec::new();
        };
        rd.flatten()
            .map(|e| {
                let p = e.path();
                let ft = e.file_type().ok();
                DirEntryInfo {
                    path: p,
                    is_dir: ft.as_ref().map(|f| f.is_dir()).unwrap_or(false),
                    is_file: ft.as_ref().map(|f| f.is_file()).unwrap_or(false),
                    is_symlink: ft.as_ref().map(|f| f.is_symlink()).unwrap_or(false),
                }
            })
            .collect()
    }

    fn metadata_len(&self, path: &Path) -> Option<u64> {
        std::fs::metadata(path).ok().map(|m| m.len())
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }
}

pub fn default_game_library_platform() -> &'static dyn GameLibraryPlatform {
    static PLATFORM: WindowsGameLibraryPlatform = WindowsGameLibraryPlatform;
    &PLATFORM
}
