//! Shell file operations for clip actions: move to the Recycle Bin, delete permanently,
//! put files on the clipboard, select a file in Explorer, and free space on a volume.
//!
//! `IFileOperation` works only in a single-threaded apartment, so `recycle` checks the
//! calling thread's apartment and refuses an MTA. The app runs it on its `DejaVu file
//! ops` STA worker.
//!
//! Only "this volume has no Recycle Bin" may lead to the permanent-delete question.
//! `recycle` makes sure the shell never answers that question itself: with
//! `FOF_NOCONFIRMATION` it could otherwise delete a file it can't recycle, so a progress
//! sink vetoes any delete that is not a recycle.

use std::cell::Cell;
use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use dejavu_core::log;
use windows::Win32::Foundation::{E_ABORT, GlobalFree, HANDLE, HGLOBAL, HWND, POINT};
use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumePathNameW};
use windows::Win32::System::Com::{
    APTTYPE, APTTYPE_MAINSTA, APTTYPE_STA, APTTYPEQUALIFIER, CLSCTX_ALL, CoCreateInstance,
    CoGetApartmentType,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT, DROPEFFECT_COPY};
use windows::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows::Win32::UI::Shell::{
    CFSTR_PREFERREDDROPEFFECT, COPYENGINE_E_RECYCLE_BIN_NOT_FOUND, COPYENGINE_E_RECYCLE_FORCE_NUKE,
    COPYENGINE_E_RECYCLE_SIZE_TOO_BIG, DROPFILES, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
    FOFX_EARLYFAILURE, FOFX_RECYCLEONDELETE, FileOperation, IFileOperation,
    IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem,
    SHCreateItemFromParsingName, SHQUERYRBINFO, SHQueryRecycleBinW, TSF_DELETE_RECYCLE_IF_POSSIBLE,
};
use windows::core::{BOOL, Error, HRESULT, HSTRING, PCWSTR, Ref, Result as WinResult, implement};

/// Why a clip did not go to the Recycle Bin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecycleError {
    /// The volume has no Recycle Bin, or the shell would have deleted the file instead
    /// of recycling it. Nothing was touched; only this may lead to the permanent-delete
    /// question.
    NoRecycleBin(String),
    /// Anything else: a locked file, access denied, not found, a cancel. Never offers
    /// permanent delete.
    Failed(String),
}

/// What a recycle saw, for the gated tests.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecycleTrace {
    /// `PostDeleteItem` reported the item's new place in the bin.
    pub landed_in_bin: bool,
    /// `PostDeleteItem` reported success with no new item: it was deleted outright.
    pub deleted_permanently: bool,
}

/// Maps a failed `IFileOperation` result. Only the shell's recycle-specific codes
/// (no bin on the volume, forced nuke, too big for the bin) are `NoRecycleBin`.
pub fn classify(hr: HRESULT, op_aborted: bool) -> RecycleError {
    if [
        COPYENGINE_E_RECYCLE_BIN_NOT_FOUND,
        COPYENGINE_E_RECYCLE_FORCE_NUKE,
        COPYENGINE_E_RECYCLE_SIZE_TOO_BIG,
    ]
    .contains(&hr)
    {
        return RecycleError::NoRecycleBin(hr_text(hr));
    }
    if hr.is_ok() && op_aborted {
        return RecycleError::Failed("the operation was cancelled".into());
    }
    RecycleError::Failed(hr_text(hr))
}

fn hr_text(hr: HRESULT) -> String {
    let msg = Error::from_hresult(hr).message();
    let msg = msg.trim();
    let code = hr.0 as u32;
    if msg.is_empty() {
        format!("error 0x{code:08X}")
    } else {
        format!("{msg} (0x{code:08X})")
    }
}

/// Moves `path` to the Recycle Bin. STA threads only: an MTA gets `Err(Failed)` and the
/// file is not touched.
pub fn recycle(path: &Path) -> Result<(), RecycleError> {
    recycle_traced(path).map(|_| ())
}

/// `recycle`, also returning what the progress sink saw.
#[doc(hidden)]
pub fn recycle_traced(path: &Path) -> Result<RecycleTrace, RecycleError> {
    if !in_sta() {
        return Err(RecycleError::Failed(
            "the Recycle Bin can only be used from a single-threaded apartment".into(),
        ));
    }
    let root = volume_root(path)
        .ok_or_else(|| RecycleError::Failed(format!("no volume for {}", path.display())))?;
    // Check first: a volume without a bin is reported before anything is touched.
    let mut info = SHQUERYRBINFO {
        cbSize: size_of::<SHQUERYRBINFO>() as u32,
        ..Default::default()
    };
    if let Err(e) = unsafe { SHQueryRecycleBinW(&HSTRING::from(root.as_str()), &mut info) } {
        return Err(RecycleError::NoRecycleBin(format!(
            "{root} has no Recycle Bin ({})",
            hr_text(e.code())
        )));
    }

    let op: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }
        .map_err(|e| RecycleError::Failed(hr_text(e.code())))?;
    unsafe {
        op.SetOperationFlags(
            FOFX_RECYCLEONDELETE
                | FOF_NOCONFIRMATION
                | FOF_SILENT
                | FOF_NOERRORUI
                | FOFX_EARLYFAILURE,
        )
    }
    .map_err(|e| RecycleError::Failed(hr_text(e.code())))?;
    let item: IShellItem =
        unsafe { SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None) }
            .map_err(|e| RecycleError::Failed(hr_text(e.code())))?;

    let sink = windows::core::ComObject::new(Sink::default());
    let sink_if: IFileOperationProgressSink = sink.to_interface();
    let cookie =
        unsafe { op.Advise(&sink_if) }.map_err(|e| RecycleError::Failed(hr_text(e.code())))?;
    let queued = unsafe { op.DeleteItem(&item, None) };
    let performed = queued.and_then(|_| unsafe { op.PerformOperations() });
    let aborted = unsafe { op.GetAnyOperationsAborted() }.is_ok_and(BOOL::as_bool);
    let _ = unsafe { op.Unadvise(cookie) };

    let trace = RecycleTrace {
        landed_in_bin: sink.landed.get(),
        deleted_permanently: sink.nuked.get(),
    };
    if trace.deleted_permanently {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        log::write(&format!("recycle deleted permanently: {name}"));
    }
    if sink.vetoed.get() {
        return Err(RecycleError::NoRecycleBin(
            "the shell would have deleted the clip instead of recycling it".into(),
        ));
    }
    let item_hr = sink.post_hr.get().filter(|h| h.is_err());
    match (performed, item_hr) {
        (Err(e), _) => Err(classify(item_hr.unwrap_or(e.code()), aborted)),
        (Ok(()), Some(hr)) => Err(classify(hr, aborted)),
        (Ok(()), None) if aborted => Err(classify(HRESULT(0), true)),
        (Ok(()), None) if path.exists() => {
            Err(RecycleError::Failed("the clip is still there".into()))
        }
        (Ok(()), None) => Ok(trace),
    }
}

/// Watches the delete: vetoes one that would not recycle, and records how it ended.
#[implement(IFileOperationProgressSink)]
#[derive(Default)]
struct Sink {
    vetoed: Cell<bool>,
    landed: Cell<bool>,
    nuked: Cell<bool>,
    post_hr: Cell<Option<HRESULT>>,
}

impl IFileOperationProgressSink_Impl for Sink_Impl {
    fn StartOperations(&self) -> WinResult<()> {
        Ok(())
    }
    fn FinishOperations(&self, _hr: HRESULT) -> WinResult<()> {
        Ok(())
    }
    fn PreRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> WinResult<()> {
        Ok(())
    }
    fn PostRenameItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> WinResult<()> {
        Ok(())
    }
    fn PreMoveItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
    ) -> WinResult<()> {
        Ok(())
    }
    fn PostMoveItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> WinResult<()> {
        Ok(())
    }
    fn PreCopyItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
    ) -> WinResult<()> {
        Ok(())
    }
    fn PostCopyItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> WinResult<()> {
        Ok(())
    }
    fn PreDeleteItem(&self, flags: u32, _: Ref<IShellItem>) -> WinResult<()> {
        if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
            // The shell would delete it outright: never without the user's own yes.
            self.vetoed.set(true);
            return Err(E_ABORT.into());
        }
        Ok(())
    }
    fn PostDeleteItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        hr: HRESULT,
        newly_created: Ref<IShellItem>,
    ) -> WinResult<()> {
        self.post_hr.set(Some(hr));
        if hr.is_ok() {
            if newly_created.is_null() {
                self.nuked.set(true);
            } else {
                self.landed.set(true);
            }
        }
        Ok(())
    }
    fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> WinResult<()> {
        Ok(())
    }
    fn PostNewItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> WinResult<()> {
        Ok(())
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> WinResult<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> WinResult<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> WinResult<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> WinResult<()> {
        Ok(())
    }
}

/// Whether this thread is in a single-threaded apartment.
fn in_sta() -> bool {
    let mut kind = APTTYPE::default();
    let mut qualifier = APTTYPEQUALIFIER::default();
    unsafe { CoGetApartmentType(&mut kind, &mut qualifier) }.is_ok()
        && (kind == APTTYPE_STA || kind == APTTYPE_MAINSTA)
}

/// The mount point holding `path`, such as `C:\` or `\\server\share\`.
fn volume_root(path: &Path) -> Option<String> {
    let mut buf = [0u16; 1024];
    unsafe { GetVolumePathNameW(&HSTRING::from(path.as_os_str()), &mut buf) }.ok()?;
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    (n > 0).then(|| String::from_utf16_lossy(&buf[..n]))
}

/// Deletes `path` outright. Only after the user said yes to the second question.
pub fn delete_permanently(path: &Path) -> Result<(), String> {
    std::fs::remove_file(path).map_err(|e| e.to_string())
}

/// Puts `paths` on the clipboard as a file copy (`CF_HDROP` plus `Preferred DropEffect`),
/// as Explorer's Copy does. `owner` is the window that owns the clipboard; it must be a
/// real window (a message-only one is fine).
pub fn copy_files_to_clipboard(paths: &[PathBuf], owner: isize) -> Result<(), String> {
    if paths.is_empty() {
        return Err("no files to copy".into());
    }
    if owner == 0 {
        return Err("no clipboard owner window".into());
    }
    let drop = hdrop_bytes(paths);
    let effect = DROPEFFECT_COPY.0.to_le_bytes();
    let effect_format = unsafe { RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) };
    if effect_format == 0 {
        return Err(format!(
            "register clipboard format: {}",
            Error::from_thread()
        ));
    }

    open_clipboard(HWND(owner as *mut _))?;
    let result = (|| {
        unsafe { EmptyClipboard() }.map_err(|e| format!("empty the clipboard: {e}"))?;
        set_clipboard(u32::from(CF_HDROP.0), &drop)?;
        set_clipboard(effect_format, &effect)
    })();
    let _ = unsafe { CloseClipboard() };
    result
}

/// Puts a picture on the clipboard as image apps and chat boxes paste it: the PNG file's
/// bytes as the registered `PNG` format, `img` as a `CF_DIB`, and the file itself as a
/// file copy (`CF_HDROP`) for Explorer. `owner` is the window that owns the clipboard.
pub fn copy_image_to_clipboard(
    png: &[u8],
    img: &crate::imaging::Rgba,
    path: &Path,
    owner: isize,
) -> Result<(), String> {
    if owner == 0 {
        return Err("no clipboard owner window".into());
    }
    let dib = dib_bytes(img).ok_or("the picture is too large to copy")?;
    let drop = hdrop_bytes(&[path.to_path_buf()]);
    let png_format = unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) };
    if png_format == 0 {
        return Err(format!(
            "register clipboard format: {}",
            Error::from_thread()
        ));
    }
    open_clipboard(HWND(owner as *mut _))?;
    let result = (|| {
        unsafe { EmptyClipboard() }.map_err(|e| format!("empty the clipboard: {e}"))?;
        set_clipboard(png_format, png)?;
        set_clipboard(u32::from(CF_DIB.0), &dib)?;
        set_clipboard(u32::from(CF_HDROP.0), &drop)
    })();
    let _ = unsafe { CloseClipboard() };
    result
}

/// `img` as a `CF_DIB`: a 40-byte `BITMAPINFOHEADER` (32 bpp, `BI_RGB`, bottom-up), then
/// BGRA rows from the bottom one up. `None` when the size does not fit the header.
pub fn dib_bytes(img: &crate::imaging::Rgba) -> Option<Vec<u8>> {
    let (w, h) = (img.width as usize, img.height as usize);
    let row = w.checked_mul(4)?;
    let size = row.checked_mul(h)?;
    if w == 0 || h == 0 || img.pixels.len() != size {
        return None;
    }
    let width = i32::try_from(w).ok()?;
    let height = i32::try_from(h).ok()?;
    let size32 = u32::try_from(size).ok()?;
    let mut out = Vec::with_capacity(40 + size);
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&size32.to_le_bytes());
    out.extend_from_slice(&[0; 16]); // resolution and palette: unused
    for y in (0..h).rev() {
        for p in img.pixels[y * row..(y + 1) * row].as_chunks::<4>().0 {
            out.extend_from_slice(&[p[2], p[1], p[0], 255]);
        }
    }
    Some(out)
}

/// Puts `text` on the clipboard as `CF_UNICODETEXT`. `owner` is the window that owns the
/// clipboard. The failure-report copy; the caller treats an error as "not copied".
pub fn copy_text_to_clipboard(text: &str, owner: isize) -> Result<(), String> {
    if owner == 0 {
        return Err("no clipboard owner window".into());
    }
    let bytes = unicode_text_bytes(text);
    open_clipboard(HWND(owner as *mut _))?;
    let result = (|| {
        unsafe { EmptyClipboard() }.map_err(|e| format!("empty the clipboard: {e}"))?;
        set_clipboard(u32::from(CF_UNICODETEXT.0), &bytes)
    })();
    let _ = unsafe { CloseClipboard() };
    result
}

/// `text` as NUL-terminated little-endian UTF-16, the `CF_UNICODETEXT` layout.
fn unicode_text_bytes(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// `DROPFILES` followed by each path as wide text with its NUL, then a final NUL.
fn hdrop_bytes(paths: &[PathBuf]) -> Vec<u8> {
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: BOOL(0),
        fWide: BOOL(1),
    };
    // SAFETY: DROPFILES is plain packed data.
    let mut out = unsafe {
        std::slice::from_raw_parts((&raw const header).cast::<u8>(), size_of::<DROPFILES>())
    }
    .to_vec();
    for p in paths {
        for c in p.as_os_str().encode_wide().chain([0]) {
            out.extend_from_slice(&c.to_le_bytes());
        }
    }
    out.extend_from_slice(&[0, 0]);
    out
}

/// `OpenClipboard`, retried 5 times 20 ms apart while another app holds it.
fn open_clipboard(owner: HWND) -> Result<(), String> {
    let mut last = None;
    for attempt in 0..5 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(20));
        }
        match unsafe { OpenClipboard(Some(owner)) } {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    Err(format!(
        "the clipboard is in use by another app ({})",
        last.map(|e| e.message()).unwrap_or_default()
    ))
}

/// Copies `bytes` into moveable global memory and hands it to the clipboard, which owns
/// it from then on. On failure the memory is freed here.
fn set_clipboard(format: u32, bytes: &[u8]) -> Result<(), String> {
    let mem: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }
        .map_err(|e| format!("allocate clipboard memory: {e}"))?;
    let dst = unsafe { GlobalLock(mem) };
    if dst.is_null() {
        let _ = unsafe { GlobalFree(Some(mem)) };
        return Err(format!("lock clipboard memory: {}", Error::from_thread()));
    }
    // SAFETY: `dst` points at a block of at least `bytes.len()` bytes, locked above.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst.cast::<u8>(), bytes.len()) };
    // Returns an "error" with NO_ERROR when the lock count reaches zero.
    let _ = unsafe { GlobalUnlock(mem) };
    match unsafe { SetClipboardData(format, Some(HANDLE(mem.0))) } {
        Ok(_) => Ok(()),
        Err(e) => {
            let _ = unsafe { GlobalFree(Some(mem)) };
            Err(format!("set clipboard data: {e}"))
        }
    }
}

/// Selects `path` in a new Explorer window. Failures are logged.
pub fn reveal(path: &Path) {
    // By full path: the exe may sit in a game folder, next to anything.
    let mut buf = [0u16; 260];
    let n = unsafe { GetWindowsDirectoryW(Some(&mut buf)) } as usize;
    if n == 0 || n > buf.len() {
        log::write("reveal failed: no Windows folder");
        return;
    }
    let explorer = PathBuf::from(String::from_utf16_lossy(&buf[..n])).join("explorer.exe");
    // Verbatim, as 1.4 passed it: Rust's own argument quoting would wrap the whole
    // `/select,"…"` in a second pair of quotes, which explorer does not parse.
    use std::os::windows::process::CommandExt;
    let mut arg = OsString::from("/select,\"");
    arg.push(path.as_os_str());
    arg.push("\"");
    if let Err(e) = std::process::Command::new(explorer).raw_arg(&arg).spawn() {
        log::write(&format!("reveal failed: {e}"));
    }
}

/// Free and total bytes for this user on a volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskSpace {
    /// Bytes this user may still write (quotas included).
    pub free: u64,
    pub total: u64,
    /// The volume's mount point, such as `D:\`.
    pub root: String,
}

/// Space on the volume holding `dir`. `dir` need not exist yet; an unplugged drive or
/// an unreachable share gives `None`.
pub fn disk_space(dir: &Path) -> Option<DiskSpace> {
    if dir.as_os_str().is_empty() {
        return None;
    }
    let root = volume_root(dir)?;
    let (mut free, mut total) = (0u64, 0u64);
    unsafe {
        GetDiskFreeSpaceExW(
            &HSTRING::from(root.as_str()),
            Some(&mut free),
            Some(&mut total),
            None,
        )
    }
    .ok()?;
    Some(DiskSpace { free, total, root })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{
        E_ACCESSDENIED, ERROR_FILE_NOT_FOUND, ERROR_SHARING_VIOLATION,
    };

    #[test]
    fn clipboard_text_is_nul_terminated_utf16() {
        assert_eq!(unicode_text_bytes(""), [0, 0]);
        assert_eq!(
            unicode_text_bytes("a\u{1F600}"),
            [0x61, 0, 0x3D, 0xD8, 0x00, 0xDE, 0, 0]
        );
    }

    #[test]
    fn recycle_specific_codes_mean_no_recycle_bin() {
        for hr in [
            COPYENGINE_E_RECYCLE_BIN_NOT_FOUND,
            COPYENGINE_E_RECYCLE_FORCE_NUKE,
            COPYENGINE_E_RECYCLE_SIZE_TOO_BIG,
        ] {
            for aborted in [false, true] {
                assert!(
                    matches!(classify(hr, aborted), RecycleError::NoRecycleBin(_)),
                    "{hr:?} aborted={aborted}"
                );
            }
        }
    }

    #[test]
    fn other_failures_never_offer_permanent_delete() {
        let sharing = HRESULT::from_win32(ERROR_SHARING_VIOLATION.0);
        let not_found = HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0);
        assert_eq!(sharing.0 as u32, 0x8007_0020);
        assert_eq!(E_ACCESSDENIED.0 as u32, 0x8007_0005);
        assert_eq!(not_found.0 as u32, 0x8007_0002);
        for hr in [sharing, E_ACCESSDENIED, not_found, E_ABORT, HRESULT(0)] {
            for aborted in [false, true] {
                if hr.is_ok() && !aborted {
                    continue;
                }
                assert!(
                    matches!(classify(hr, aborted), RecycleError::Failed(_)),
                    "{hr:?} aborted={aborted}"
                );
            }
        }
    }

    #[test]
    fn failure_text_names_the_code() {
        let RecycleError::Failed(m) = classify(E_ACCESSDENIED, false) else {
            panic!("not Failed");
        };
        assert!(m.contains("0x80070005"), "{m}");
    }

    #[test]
    fn dib_is_bottom_up_bgra_after_its_header() {
        use crate::imaging::Rgba;
        // 2x2: red, green on top; blue, white below.
        let img = Rgba {
            width: 2,
            height: 2,
            pixels: vec![
                255, 0, 0, 255, 0, 255, 0, 255, //
                0, 0, 255, 255, 255, 255, 255, 7,
            ],
        };
        let d = dib_bytes(&img).unwrap();
        assert_eq!(d.len(), 40 + 16);
        let u32_at = |i: usize| u32::from_le_bytes(d[i..i + 4].try_into().unwrap());
        assert_eq!(u32_at(0), 40);
        assert_eq!((u32_at(4), u32_at(8)), (2, 2), "positive height: bottom-up");
        assert_eq!(u16::from_le_bytes([d[12], d[13]]), 1);
        assert_eq!(u16::from_le_bytes([d[14], d[15]]), 32);
        assert_eq!((u32_at(16), u32_at(20)), (0, 16));
        // The bottom row first, as BGRA with opaque alpha.
        assert_eq!(&d[40..48], &[255, 0, 0, 255, 255, 255, 255, 255]);
        assert_eq!(&d[48..56], &[0, 0, 255, 255, 0, 255, 0, 255]);
        let bad = Rgba {
            width: 3,
            height: 2,
            pixels: vec![0; 4],
        };
        assert_eq!(dib_bytes(&bad), None);
    }

    #[test]
    fn hdrop_is_wide_and_double_terminated() {
        let bytes = hdrop_bytes(&[PathBuf::from(r"C:\a.mp4"), PathBuf::from("D:\\é")]);
        let head = size_of::<DROPFILES>();
        assert_eq!(head, 20);
        assert_eq!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()), 20);
        assert_eq!(
            u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
            1,
            "fWide"
        );
        let wide: Vec<u16> = bytes[head..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let want: Vec<u16> = "C:\\a.mp4\0D:\\é\0\0".encode_utf16().collect();
        assert_eq!(wide, want);
    }

    #[test]
    fn disk_space_of_temp_has_room() {
        let d = disk_space(&std::env::temp_dir()).expect("temp is on a volume");
        assert!(d.total > 0 && d.free <= d.total, "{d:?}");
        assert!(d.root.ends_with('\\'), "{d:?}");
    }

    #[test]
    fn disk_space_of_a_missing_folder_is_its_volume() {
        let missing = std::env::temp_dir()
            .join("dejavu-no-such-folder-x")
            .join("y");
        assert!(disk_space(&missing).is_some());
        assert_eq!(disk_space(Path::new("")), None);
    }

    #[test]
    fn copy_without_owner_or_files_is_refused() {
        assert!(copy_files_to_clipboard(&[], 1).is_err());
        assert!(copy_files_to_clipboard(&[PathBuf::from("C:\\x")], 0).is_err());
    }
}
