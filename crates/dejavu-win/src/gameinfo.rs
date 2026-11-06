//! A game's name and icon from its exe, with no network: the version resource's
//! FileDescription and ProductName, and the exe's first icon as RGBA pixels.
//!
//! Every failure (a missing, locked or 16-bit exe, no version resource, no icon) gives
//! `None` fields; nothing here panics on what an exe contains.

use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;

use windows::Win32::Foundation::S_OK;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    GetDIBits, GetObjectW, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::UI::Shell::SHDefExtractIconW;
use windows::Win32::UI::WindowsAndMessaging::{GetIconInfo, HICON, ICONINFO};
use windows::core::{HSTRING, Owned};

use crate::imaging::Rgba;

/// The icon size `read` extracts: shown at 16 to 32 logical px, sharp at 200 %.
pub const ICON_SIZE: u32 = 64;

/// The largest icon side accepted from GDI (Windows icons top out at 256).
const MAX_ICON_SIDE: i32 = 1024;

/// What the exe says about itself. Empty strings are `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameInfo {
    pub file_description: Option<String>,
    pub product_name: Option<String>,
    pub icon: Option<Rgba>,
}

/// Version strings and a [`ICON_SIZE`] icon of `exe`.
pub fn read(exe: &Path) -> GameInfo {
    let (file_description, product_name) = version_strings(exe);
    GameInfo {
        file_description,
        product_name,
        icon: icon_rgba(exe, ICON_SIZE),
    }
}

/// `(FileDescription, ProductName)` from the exe's version resource.
fn version_strings(exe: &Path) -> (Option<String>, Option<String>) {
    let Some(block) = version_block(exe) else {
        return (None, None);
    };
    let mut description = None;
    let mut product = None;
    for code in lang_codes(&translations(&block)) {
        if description.is_none() {
            description = query_string(&block, &code, "FileDescription");
        }
        if product.is_none() {
            product = query_string(&block, &code, "ProductName");
        }
        if description.is_some() && product.is_some() {
            break;
        }
    }
    (description, product)
}

/// The whole version-info block, in a `u32` buffer so every offset VerQueryValueW
/// hands back is aligned.
fn version_block(exe: &Path) -> Option<Vec<u32>> {
    let name = HSTRING::from(exe.as_os_str());
    let size = unsafe { GetFileVersionInfoSizeW(&name, None) };
    if size == 0 {
        return None;
    }
    let mut block = vec![0u32; (size as usize).div_ceil(4)];
    unsafe { GetFileVersionInfoW(&name, None, size, block.as_mut_ptr().cast()) }.ok()?;
    Some(block)
}

/// The value at `sub` as bytes inside `block`, or `None` if it is absent or the
/// pointer the API returns falls outside the block.
fn query<'a>(block: &'a [u32], sub: &str, unit: usize) -> Option<&'a [u8]> {
    let sub = HSTRING::from(sub);
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let mut len = 0u32;
    let ok = unsafe { VerQueryValueW(block.as_ptr().cast(), &sub, &mut ptr, &mut len) };
    if !ok.as_bool() || ptr.is_null() || len == 0 {
        return None;
    }
    let base = block.as_ptr() as usize;
    let bytes = (len as usize).checked_mul(unit)?;
    let start = (ptr as usize).checked_sub(base)?;
    let total = size_of_val(block);
    if start.checked_add(bytes)? > total {
        return None;
    }
    // In bounds and inside a live borrow of `block`, checked above.
    let all = unsafe { std::slice::from_raw_parts(block.as_ptr().cast::<u8>(), total) };
    Some(&all[start..start + bytes])
}

/// `\VarFileInfo\Translation`: `(language, code page)` pairs.
fn translations(block: &[u32]) -> Vec<(u16, u16)> {
    // The length of a binary value is in bytes.
    let Some(bytes) = query(block, r"\VarFileInfo\Translation", 1) else {
        return Vec::new();
    };
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| {
            (
                u16::from_le_bytes([c[0], c[1]]),
                u16::from_le_bytes([c[2], c[3]]),
            )
        })
        .collect()
}

/// The `StringFileInfo` table names to try: each translation, then US English in
/// Unicode and in Windows-1252. No duplicates.
fn lang_codes(translations: &[(u16, u16)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let all = translations
        .iter()
        .map(|&(lang, cp)| format!("{lang:04x}{cp:04x}"))
        .chain(["040904b0".to_owned(), "040904e4".to_owned()]);
    for code in all {
        if !out.contains(&code) {
            out.push(code);
        }
    }
    out
}

fn query_string(block: &[u32], code: &str, key: &str) -> Option<String> {
    // The length of a string value is in UTF-16 units, terminator included.
    let bytes = query(block, &format!(r"\StringFileInfo\{code}\{key}"), 2)?;
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    clean_wide(&units)
}

/// UTF-16 up to the first NUL, trimmed; empty is `None`.
fn clean_wide(units: &[u16]) -> Option<String> {
    let n = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    let s = String::from_utf16_lossy(&units[..n]);
    let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!s.is_empty()).then(|| s.to_owned())
}

/// The exe's first icon at `size` px, as straight-alpha RGBA. `None` when it has none.
pub fn icon_rgba(exe: &Path, size: u32) -> Option<Rgba> {
    if size == 0 || size > MAX_ICON_SIDE as u32 {
        return None;
    }
    let name = HSTRING::from(exe.as_os_str());
    let mut large = HICON::default();
    // The low word is the large icon's size; no small icon is asked for.
    let hr = unsafe { SHDefExtractIconW(&name, 0, 0, Some(&mut large), None, size & 0xFFFF) };
    if hr != S_OK || large.is_invalid() {
        return None;
    }
    // DestroyIcon on every path out.
    let icon = unsafe { Owned::new(large) };
    icon_to_rgba(*icon)
}

fn icon_to_rgba(icon: HICON) -> Option<Rgba> {
    let mut info = ICONINFO::default();
    unsafe { GetIconInfo(icon, &mut info) }.ok()?;
    // GetIconInfo hands back copies of both bitmaps; they are ours to delete.
    let mask = unsafe { Owned::new(info.hbmMask) };
    let color = unsafe { Owned::new(info.hbmColor) };
    let dc = unsafe { CreateCompatibleDC(None) };
    if dc.is_invalid() {
        return None;
    }
    let dc = DcGuard(dc);
    if !color.is_invalid() {
        let (w, h) = bitmap_size(*color)?;
        let bgra = dib_bits(dc.0, *color, w, h)?;
        let mask_bits = if mask.is_invalid() {
            None
        } else {
            dib_bits(dc.0, *mask, w, h)
        };
        let pixels = color_icon_rgba(&bgra, mask_bits.as_deref());
        Some(Rgba {
            width: w as u32,
            height: h as u32,
            pixels,
        })
    } else {
        // A monochrome icon: one bitmap, the AND mask above the XOR image.
        let (w, h2) = bitmap_size(*mask)?;
        let h = h2 / 2;
        if h == 0 {
            return None;
        }
        let both = dib_bits(dc.0, *mask, w, h2)?;
        let half = w as usize * h as usize * 4;
        let pixels = mono_icon_rgba(&both[..half], &both[half..]);
        Some(Rgba {
            width: w as u32,
            height: h as u32,
            pixels,
        })
    }
}

struct DcGuard(HDC);

impl Drop for DcGuard {
    fn drop(&mut self) {
        let _ = unsafe { DeleteDC(self.0) };
    }
}

fn bitmap_size(bm: HBITMAP) -> Option<(i32, i32)> {
    let mut info = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(bm.0),
            size_of::<BITMAP>() as i32,
            Some((&mut info as *mut BITMAP).cast()),
        )
    };
    let (w, h) = (info.bmWidth, info.bmHeight.abs());
    let sane = |v: i32| v > 0 && v <= 2 * MAX_ICON_SIDE;
    (got != 0 && sane(w) && sane(h)).then_some((w, h))
}

/// The bitmap as 32 bpp top-down BGRA rows, `w * h * 4` bytes.
fn dib_bits(dc: HDC, bm: HBITMAP, w: i32, h: i32) -> Option<Vec<u8>> {
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            // Negative: top-down rows.
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = vec![0u8; w as usize * h as usize * 4];
    let lines = unsafe {
        GetDIBits(
            dc,
            bm,
            0,
            h as u32,
            Some(bits.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    (lines == h).then_some(bits)
}

/// A color icon's BGRA as RGBA. When the color bitmap carries no alpha at all (an
/// old-style icon), alpha comes from the AND mask: a set mask bit is transparent.
fn color_icon_rgba(bgra: &[u8], mask_bgra: Option<&[u8]>) -> Vec<u8> {
    let has_alpha = bgra.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
    let mut out = Vec::with_capacity(bgra.len());
    for (i, p) in bgra.as_chunks::<4>().0.iter().enumerate() {
        let a = if has_alpha {
            p[3]
        } else {
            match mask_bgra.and_then(|m| m.get(i * 4..i * 4 + 3)) {
                Some(m) if m.iter().any(|&v| v != 0) => 0,
                _ => 255,
            }
        };
        out.extend_from_slice(&[p[2], p[1], p[0], a]);
    }
    out
}

/// A monochrome icon from its AND and XOR halves (both BGRA). AND set and XOR clear is
/// transparent; AND clear draws the XOR color; AND and XOR both set (screen inversion,
/// which RGBA cannot express) is drawn black.
fn mono_icon_rgba(and: &[u8], xor: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(and.len());
    for (a, x) in and
        .as_chunks::<4>()
        .0
        .iter()
        .zip(xor.as_chunks::<4>().0.iter())
    {
        let and_set = a[..3].iter().any(|&v| v != 0);
        let xor_set = x[..3].iter().any(|&v| v != 0);
        out.extend_from_slice(&match (and_set, xor_set) {
            (true, false) => [0, 0, 0, 0],
            (true, true) => [0, 0, 0, 255],
            (false, _) => [x[2], x[1], x[0], 255],
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn strings_are_cut_at_nul_and_trimmed() {
        let mut v = wide("  Notepad \t");
        v.extend([0, 'x' as u16]);
        assert_eq!(clean_wide(&v).as_deref(), Some("Notepad"));
        assert_eq!(clean_wide(&wide(" \t ")), None);
        assert_eq!(clean_wide(&[0, 'a' as u16]), None);
        assert_eq!(clean_wide(&[]), None);
        assert_eq!(
            clean_wide(&wide("ELDEN RING™")).as_deref(),
            Some("ELDEN RING™")
        );
    }

    #[test]
    fn translations_come_first_then_us_english_fallbacks() {
        assert_eq!(lang_codes(&[]), ["040904b0", "040904e4"]);
        assert_eq!(
            lang_codes(&[(0x0411, 0x04b0), (0x0409, 0x04b0)]),
            ["041104b0", "040904b0", "040904e4"]
        );
    }

    #[test]
    fn color_icon_keeps_its_alpha() {
        // BGRA in, RGBA out.
        let bgra = [1, 2, 3, 0x80, 4, 5, 6, 0];
        let mask = [255, 255, 255, 0, 0, 0, 0, 0];
        assert_eq!(
            color_icon_rgba(&bgra, Some(&mask)),
            [3, 2, 1, 0x80, 6, 5, 4, 0]
        );
    }

    #[test]
    fn alpha_less_icon_takes_the_mask() {
        let bgra = [1, 2, 3, 0, 4, 5, 6, 0];
        let mask = [255, 255, 255, 0, 0, 0, 0, 0];
        assert_eq!(
            color_icon_rgba(&bgra, Some(&mask)),
            [3, 2, 1, 0, 6, 5, 4, 255]
        );
        // No mask at all: opaque.
        assert_eq!(color_icon_rgba(&bgra, None), [3, 2, 1, 255, 6, 5, 4, 255]);
    }

    #[test]
    fn monochrome_icon_from_and_and_xor() {
        let w = [255u8, 255, 255, 0];
        let k = [0u8, 0, 0, 0];
        let and = [w, w, k, k].concat();
        let xor = [k, w, k, w].concat();
        assert_eq!(
            mono_icon_rgba(&and, &xor),
            [
                [0, 0, 0, 0],
                [0, 0, 0, 255],
                [0, 0, 0, 255],
                [255, 255, 255, 255]
            ]
            .concat()
        );
    }
}
