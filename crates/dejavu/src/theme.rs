//! Port of SystemTheme.cs and TrayIcons.cs: the shell light/dark setting and the
//! embedded icons that contrast with it.

use std::sync::OnceLock;

use dejavu_core::ui::{RegVal, light_from_reg};
use windows::Win32::Foundation::HINSTANCE;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_DWORD, REG_VALUE_TYPE, RRF_RT_ANY, RegGetValueW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, LoadIconW, LoadImageW,
    SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SYSTEM_METRICS_INDEX,
};
use windows::core::{PCWSTR, w};

/// Resource IDs written by build.rs.
const APP_ICON: u16 = 1;
const TRAY_LIGHT: u16 = 101;
const TRAY_DARK: u16 = 102;
const TRAY_RECORDING_LIGHT: u16 = 103;
const TRAY_RECORDING_DARK: u16 = 104;

/// True when the shell chrome is light, i.e. the tray needs the dark glyph.
pub fn light_taskbar() -> bool {
    light_from_reg(read_dword(
        w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
        w!("SystemUsesLightTheme"),
    ))
}

/// The glyph that contrasts with the taskbar: the pale mark on dark chrome, the
/// near-black mark on light chrome. While buffering it is the recording cut (the dot lit
/// red and enlarged); paused, the plain mark. Cached and shared: callers must never
/// destroy it.
pub fn tray_icon(light_taskbar: bool, recording: bool) -> HICON {
    static ICONS: [OnceLock<isize>; 4] = [const { OnceLock::new() }; 4];
    let (slot, id) = match (light_taskbar, recording) {
        (true, false) => (0, TRAY_DARK),
        (false, false) => (1, TRAY_LIGHT),
        (true, true) => (2, TRAY_RECORDING_DARK),
        (false, true) => (3, TRAY_RECORDING_LIGHT),
    };
    let cached = ICONS[slot].get_or_init(|| load(id, SM_CXSMICON, SM_CYSMICON).0 as isize);
    HICON(*cached as *mut _)
}

/// A fresh window icon per call; the caller owns it.
pub fn window_icon() -> HICON {
    load(APP_ICON, SM_CXICON, SM_CYICON)
}

/// Asking for a specific size picks the matching frame out of the .ico instead of
/// downsampling the 256 px one. A missing resource falls back to the stock icon.
fn load(id: u16, cx: SYSTEM_METRICS_INDEX, cy: SYSTEM_METRICS_INDEX) -> HICON {
    unsafe {
        let module = GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0));
        let (cx, cy) = (GetSystemMetrics(cx), GetSystemMetrics(cy));
        // MAKEINTRESOURCE: an integer ID travels in the name pointer.
        let name = PCWSTR(id as usize as *const u16);
        match LoadImageW(module, name, IMAGE_ICON, cx, cy, LR_DEFAULTCOLOR) {
            Ok(h) => HICON(h.0),
            Err(_) => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
        }
    }
}

/// A HKCU value as `light_from_reg` sees it: `None` when absent or unreadable.
fn read_dword(subkey: PCWSTR, value: PCWSTR) -> Option<RegVal> {
    let mut kind = REG_VALUE_TYPE::default();
    let mut data = [0u8; 16];
    let mut size = data.len() as u32;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey,
            value,
            RRF_RT_ANY,
            Some(&mut kind),
            Some(data.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if err.is_err() {
        // ERROR_MORE_DATA is a present value of some larger type: not a DWORD.
        return (err == windows::Win32::Foundation::ERROR_MORE_DATA).then_some(RegVal::Other);
    }
    if kind == REG_DWORD && size == 4 {
        Some(RegVal::Dword(u32::from_le_bytes([
            data[0], data[1], data[2], data[3],
        ])))
    } else {
        Some(RegVal::Other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_icons_are_embedded_and_cached() {
        let all = [
            tray_icon(true, false),
            tray_icon(false, false),
            tray_icon(true, true),
            tray_icon(false, true),
        ];
        for (i, h) in all.iter().enumerate() {
            assert!(!h.is_invalid(), "{i}");
            // Distinct handles: none fell back to the shared stock icon.
            for other in &all[i + 1..] {
                assert_ne!(h, other);
            }
        }
        assert_eq!(tray_icon(true, false), all[0]);
        assert_eq!(tray_icon(false, true), all[3]);
        assert!(!window_icon().is_invalid());
    }

    #[test]
    fn reads_the_theme_value() {
        // Cross-check against reg.exe: "0x0" means a dark taskbar; absent means light.
        let out = std::process::Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
                "/v",
                "SystemUsesLightTheme",
            ])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let value = text
            .split_whitespace()
            .skip_while(|t| *t != "REG_DWORD")
            .nth(1)
            .and_then(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok());
        let expected = value != Some(0);
        assert_eq!(light_taskbar(), expected, "{text}");
    }
}
