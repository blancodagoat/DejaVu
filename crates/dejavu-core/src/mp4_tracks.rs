//! Crash-safe MP4 patching for track names, flags, groups and colour boxes (stage 4, tracks lane).
//!
//! A patch never moves `mdat` and never leaves a file without a valid `moov`. The new
//! `moov` is built in memory and appended at the end of the file; after a flush the old
//! one is renamed to `free` in place (4 bytes) and the file is flushed again. Readers take
//! the first `moov`, so a crash at any point leaves either the old box or the new one
//! first, and chunk offsets stay valid because nothing before them moves. A torn tail
//! from an interrupted append is removed by `repair_tail`.
//!
//! Only our own part files are patched, before their rename. Buffer `aud_` files and
//! renamed `seg_` files or clips are never patched in place.

use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::mp4::{self, Colour, Mp4Error, TrackTable};
use crate::tracks::{Track, TrackKind};

/// What to change in a file's `moov`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrackPatch {
    /// Per audio `trak`, in `trak` order: `Some` sets its `hdlr` name, `None` keeps it.
    pub names: Vec<Option<String>>,
    /// Puts every audio `trak` in `alternate_group` 1, flags 3 (enabled, in movie) on the
    /// first and 2 (in movie, not enabled) on the rest: ffmpeg's own convention, so
    /// ffmpeg-based players mark only track 1 default (spike A, D-A5; with 1 every
    /// enabled track reads as default). The MF source reader still lists every track.
    pub group_audio: bool,
    /// Adds or replaces a `colr nclx` in the video sample entry.
    pub colr: Option<Colour>,
}

/// BT.2020 primaries, PQ transfer, BT.2020 non-constant luminance matrix, limited range.
pub const HDR10: Colour = Colour {
    primaries: 9,
    transfer: 16,
    matrix: 9,
    full_range: false,
};

/// A flush to stable storage. `File` implements it with `File::sync_data`; tests use an
/// in-memory file.
pub trait SyncData {
    fn sync_data(&mut self) -> std::io::Result<()>;
}

impl SyncData for File {
    fn sync_data(&mut self) -> std::io::Result<()> {
        File::sync_data(self)
    }
}

/// Top-level box types that are walked, kept by `repair_tail` and safe to append after:
/// what our writers emit plus the other legal top-level boxes a muxer may add.
const KNOWN_TOP: [&[u8; 4]; 14] = [
    b"ftyp", b"moov", b"mdat", b"free", b"skip", b"moof", b"mfra", b"uuid", b"meta", b"udta",
    b"sidx", b"styp", b"pdin", b"prft",
];
/// The `hdlr` name Media Foundation gives an audio track.
const MF_SOUND_NAME: &str = "SoundHandler";
/// Largest `moov` read into memory, as in `mp4`.
const MAX_MOOV: u64 = 256 << 20;
/// Bytes of a visual sample entry's body before its child boxes.
const VISUAL_ENTRY: usize = 78;
/// Bytes of an `hdlr` body before its name.
const HDLR_FIXED: usize = 24;

/// One top-level box.
#[derive(Debug, Clone, Copy)]
struct Top {
    pos: u64,
    hlen: u64,
    end: u64,
    kind: [u8; 4],
}

impl Top {
    fn known(&self) -> bool {
        KNOWN_TOP.contains(&&self.kind)
    }
}

/// The top-level boxes from offset 0 up to the first one that cannot be walked.
struct Walk {
    boxes: Vec<Top>,
    /// Every box has a known type, a non-zero size and an end inside the file, and
    /// nothing follows the last one.
    clean: bool,
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

fn read_at<R: Read + Seek>(r: &mut R, pos: u64, buf: &mut [u8]) -> Result<(), String> {
    r.seek(SeekFrom::Start(pos)).map_err(io)?;
    r.read_exact(buf).map_err(io)
}

/// Walks the top-level boxes. A box with size 0 (runs to the end of the file in ISO
/// BMFF, which is what a zero-filled tail looks like), a size smaller than its header,
/// an end past `len` or fewer than 8 trailing bytes stop the walk; a box of unknown type
/// with a sane size is walked over but makes the file unclean. The first box must be
/// `ftyp`.
fn walk<R: Read + Seek>(r: &mut R, len: u64) -> Result<Walk, String> {
    let mut boxes = Vec::new();
    let mut clean = true;
    let mut pos = 0u64;
    while pos < len {
        let left = len - pos;
        if left < 8 {
            clean = false;
            break;
        }
        let mut h = [0u8; 8];
        read_at(r, pos, &mut h)?;
        let kind = [h[4], h[5], h[6], h[7]];
        let (size, hlen) = match u32::from_be_bytes([h[0], h[1], h[2], h[3]]) {
            0 => (0, 8),
            1 => {
                if left < 16 {
                    clean = false;
                    break;
                }
                let mut l = [0u8; 8];
                read_at(r, pos + 8, &mut l)?;
                (u64::from_be_bytes(l), 16)
            }
            s => (s as u64, 8),
        };
        if size == 0 || size < hlen || size > left {
            clean = false;
            break;
        }
        let b = Top {
            pos,
            hlen,
            end: pos + size,
            kind,
        };
        if !b.known() {
            clean = false;
        }
        boxes.push(b);
        pos = b.end;
    }
    if boxes.first().map(|b| &b.kind) != Some(b"ftyp") {
        return Err("not an MP4 file".into());
    }
    Ok(Walk { boxes, clean })
}

/// The whole box `b`, header included.
fn read_box<R: Read + Seek>(r: &mut R, b: &Top) -> Result<Vec<u8>, String> {
    let n = b.end - b.pos;
    if n > MAX_MOOV {
        return Err(format!("moov box of {n} bytes is too large"));
    }
    let mut buf = vec![0u8; n as usize];
    read_at(r, b.pos, &mut buf)?;
    Ok(buf)
}

/// One child box of an in-memory body.
struct Child<'a> {
    kind: [u8; 4],
    /// Uses a 64-bit `largesize`.
    large: bool,
    body: &'a [u8],
    /// The whole box, header included.
    raw: &'a [u8],
}

/// The children of `b`, strictly: a size 0 box, or one that runs past the parent, is an
/// error. Fewer than 8 trailing bytes are returned as the tail and kept verbatim.
fn children(b: &[u8]) -> Result<(Vec<Child<'_>>, &[u8]), String> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while b.len() - at >= 8 {
        let size = u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        let kind = [b[at + 4], b[at + 5], b[at + 6], b[at + 7]];
        let (size, hlen, large) = match size {
            0 => return Err("a size 0 box inside moov".into()),
            1 => {
                let l = b
                    .get(at + 8..at + 16)
                    .ok_or_else(|| "truncated moov".to_string())?;
                let n = u64::from_be_bytes(l.try_into().expect("8 bytes"));
                (usize::try_from(n).map_err(|_| "truncated moov")?, 16, true)
            }
            s => (s as usize, 8, false),
        };
        let end = at.checked_add(size).ok_or("truncated moov")?;
        if size < hlen || end > b.len() {
            return Err("truncated moov".into());
        }
        out.push(Child {
            kind,
            large,
            body: &b[at + hlen..end],
            raw: &b[at..end],
        });
        at = end;
    }
    Ok((out, &b[at..]))
}

/// A box with `body`; 64-bit when `large` or when it would not fit 32 bits.
fn make_box(kind: &[u8; 4], body: &[u8], large: bool) -> Vec<u8> {
    let small = body.len() as u64 + 8;
    let mut v = Vec::with_capacity(body.len() + 16);
    if large || small > u32::MAX as u64 {
        v.extend_from_slice(&1u32.to_be_bytes());
        v.extend_from_slice(kind);
        v.extend_from_slice(&(body.len() as u64 + 16).to_be_bytes());
    } else {
        v.extend_from_slice(&(small as u32).to_be_bytes());
        v.extend_from_slice(kind);
    }
    v.extend_from_slice(body);
    v
}

/// Rebuilds a container body: `f` returns a replacement for a child or `None` to copy it.
fn rebuild<'a>(
    body: &'a [u8],
    mut f: impl FnMut(&Child<'a>) -> Result<Option<Vec<u8>>, String>,
) -> Result<Vec<u8>, String> {
    let (kids, tail) = children(body)?;
    let mut out = Vec::with_capacity(body.len() + 64);
    for c in &kids {
        match f(c)? {
            Some(b) => out.extend(b),
            None => out.extend_from_slice(c.raw),
        }
    }
    out.extend_from_slice(tail);
    Ok(out)
}

/// The handler type of a `trak` body, from `mdia/hdlr`.
fn trak_handler(trak: &[u8]) -> Result<[u8; 4], String> {
    for m in children(trak)?.0.iter().filter(|c| &c.kind == b"mdia") {
        for h in children(m.body)?.0.iter().filter(|c| &c.kind == b"hdlr") {
            if let Some(t) = h.body.get(8..12) {
                return Ok(t.try_into().expect("4 bytes"));
            }
        }
    }
    Ok([0; 4])
}

/// What to change in one `trak`.
struct TrakEdit<'a> {
    name: Option<&'a str>,
    flags: Option<u32>,
    colr: Option<Colour>,
}

fn patch_trak(c: &Child, e: &TrakEdit) -> Result<Vec<u8>, String> {
    let mut colr_done = e.colr.is_none();
    let body = rebuild(c.body, |k| match &k.kind {
        b"tkhd" => match e.flags {
            Some(flags) => patch_tkhd(k, flags).map(Some),
            None => Ok(None),
        },
        b"mdia" => {
            let b = rebuild(k.body, |m| match &m.kind {
                b"hdlr" => match e.name {
                    Some(n) => patch_hdlr(m, n).map(Some),
                    None => Ok(None),
                },
                b"minf" => match e.colr {
                    Some(colr) => {
                        let b = rebuild(m.body, |s| {
                            if &s.kind != b"stbl" {
                                return Ok(None);
                            }
                            let b = rebuild(s.body, |d| {
                                if &d.kind != b"stsd" || colr_done {
                                    return Ok(None);
                                }
                                colr_done = true;
                                patch_stsd(d, colr).map(Some)
                            })?;
                            Ok(Some(make_box(b"stbl", &b, s.large)))
                        })?;
                        Ok(Some(make_box(b"minf", &b, m.large)))
                    }
                    None => Ok(None),
                },
                _ => Ok(None),
            })?;
            Ok(Some(make_box(b"mdia", &b, k.large)))
        }
        _ => Ok(None),
    })?;
    if !colr_done {
        return Err("the video track has no sample description".into());
    }
    Ok(make_box(b"trak", &body, c.large))
}

/// `tkhd` with these flags and `alternate_group` 1, either version.
fn patch_tkhd(c: &Child, flags: u32) -> Result<Vec<u8>, String> {
    let mut b = c.body.to_vec();
    let group_at = match b.first() {
        Some(1) => 46,
        Some(0) => 34,
        _ => return Err("unknown tkhd version".into()),
    };
    if b.len() < group_at + 2 {
        return Err("truncated tkhd".into());
    }
    b[1..4].copy_from_slice(&flags.to_be_bytes()[1..]);
    b[group_at..group_at + 2].copy_from_slice(&1u16.to_be_bytes());
    Ok(make_box(b"tkhd", &b, c.large))
}

/// `hdlr` with this NUL-terminated UTF-8 name.
fn patch_hdlr(c: &Child, name: &str) -> Result<Vec<u8>, String> {
    if name.contains('\0') {
        return Err("a track name holds a NUL".into());
    }
    let fixed = c.body.get(..HDLR_FIXED).ok_or("truncated hdlr")?;
    let mut b = fixed.to_vec();
    b.extend_from_slice(name.as_bytes());
    b.push(0);
    Ok(make_box(b"hdlr", &b, c.large))
}

/// `stsd` whose first entry, a video sample entry, carries `colr` right after its codec
/// configuration box; any `colr nclx` it had is dropped.
fn patch_stsd(c: &Child, colr: Colour) -> Result<Vec<u8>, String> {
    let head = c.body.get(..8).ok_or("truncated stsd")?;
    let (entries, tail) = children(&c.body[8..])?;
    let first = entries.first().ok_or("empty stsd")?;
    if !matches!(&first.kind, b"av01" | b"hvc1" | b"avc1") {
        return Err(format!(
            "no colour box for a {} sample entry",
            String::from_utf8_lossy(&first.kind)
        ));
    }
    let fields = first
        .body
        .get(..VISUAL_ENTRY)
        .ok_or("truncated video sample entry")?;
    let (kids, kid_tail) = children(&first.body[VISUAL_ENTRY..])?;
    let mut nclx = b"nclx".to_vec();
    nclx.extend_from_slice(&colr.primaries.to_be_bytes());
    nclx.extend_from_slice(&colr.transfer.to_be_bytes());
    nclx.extend_from_slice(&colr.matrix.to_be_bytes());
    nclx.push(if colr.full_range { 0x80 } else { 0 });
    let colr_box = make_box(b"colr", &nclx, false);

    let mut entry = fields.to_vec();
    let mut placed = false;
    for k in &kids {
        let is_nclx = &k.kind == b"colr" && matches!(k.body.get(..4), Some(b"nclx" | b"nclc"));
        if is_nclx {
            continue;
        }
        entry.extend_from_slice(k.raw);
        if !placed && matches!(&k.kind, b"av1C" | b"hvcC" | b"avcC") {
            entry.extend_from_slice(&colr_box);
            placed = true;
        }
    }
    if !placed {
        return Err("the video sample entry has no codec configuration box".into());
    }
    entry.extend_from_slice(kid_tail);

    let mut b = head.to_vec();
    b.extend(make_box(&first.kind, &entry, first.large));
    for e in &entries[1..] {
        b.extend_from_slice(e.raw);
    }
    b.extend_from_slice(tail);
    Ok(make_box(b"stsd", &b, c.large))
}

/// The new `moov` body.
fn patch_moov(body: &[u8], p: &TrackPatch) -> Result<Vec<u8>, String> {
    let mut audio = 0usize;
    let mut video_done = p.colr.is_none();
    let out = rebuild(body, |c| {
        if &c.kind != b"trak" {
            return Ok(None);
        }
        match &trak_handler(c.body)? {
            b"soun" => {
                let i = audio;
                audio += 1;
                let e = TrakEdit {
                    name: p.names.get(i).and_then(|n| n.as_deref()),
                    flags: p.group_audio.then_some(if i == 0 { 3 } else { 2 }),
                    colr: None,
                };
                if e.name.is_none() && e.flags.is_none() {
                    return Ok(None);
                }
                patch_trak(c, &e).map(Some)
            }
            b"vide" if !video_done => {
                video_done = true;
                let e = TrakEdit {
                    name: None,
                    flags: None,
                    colr: p.colr,
                };
                patch_trak(c, &e).map(Some)
            }
            _ => Ok(None),
        }
    })?;
    if p.names.len() > audio {
        return Err(format!(
            "{} track names for {audio} audio tracks",
            p.names.len()
        ));
    }
    if !video_done {
        return Err("no video track for the colour box".into());
    }
    Ok(out)
}

/// The tracks of a lone `moov` box, read as `mp4::read_tracks` reads a file.
fn tables_of(moov_box: &[u8]) -> Result<Vec<TrackTable>, String> {
    let mut file = b"\0\0\0\x08ftyp".to_vec();
    file.extend_from_slice(moov_box);
    mp4::read_tracks(&mut Cursor::new(file)).map_err(|e| e.to_string())
}

/// The new `moov` must describe the same samples at the same offsets as the old one.
fn same_media(old: &[u8], new: &[u8]) -> Result<(), String> {
    let (a, b) = (tables_of(old)?, tables_of(new)?);
    let same = a.len() == b.len()
        && a.iter().zip(&b).all(|(x, y)| {
            x.track_id == y.track_id
                && x.handler == y.handler
                && x.timescale == y.timescale
                && x.edits == y.edits
                && x.asc == y.asc
                && x.av1c == y.av1c
                && x.samples == y.samples
        });
    if same {
        Ok(())
    } else {
        Err("the patched moov does not describe the same samples".into())
    }
}

/// A failed patch; `appended` means bytes may have been written after `len` while the
/// old `moov` was still first, so cutting the file back to `len` is safe.
struct Failed {
    msg: String,
    appended: bool,
}

fn first_moov(w: &Walk) -> Result<Top, String> {
    w.boxes
        .iter()
        .find(|b| &b.kind == b"moov")
        .copied()
        .ok_or_else(|| "no moov box".to_string())
}

fn is_fragmented(moov_box: &[u8], hlen: u64) -> Result<bool, String> {
    let (kids, _) = children(&moov_box[hlen as usize..])?;
    Ok(kids.iter().any(|c| &c.kind == b"mvex"))
}

fn patch_inner<F: Read + Write + Seek + SyncData>(
    f: &mut F,
    len: u64,
    p: &TrackPatch,
) -> Result<(), Failed> {
    let fail = |msg: String| Failed {
        msg,
        appended: false,
    };
    let real = f.seek(SeekFrom::End(0)).map_err(|e| fail(io(e)))?;
    if real != len {
        return Err(fail(format!("the file is {real} bytes, not {len}")));
    }
    let w = walk(f, len).map_err(fail)?;
    let moov = first_moov(&w).map_err(fail)?;
    let old = read_box(f, &moov).map_err(fail)?;
    if is_fragmented(&old, moov.hlen).map_err(fail)? {
        return Ok(());
    }
    if !w.clean {
        return Err(fail(
            "the file ends in a torn, empty or unknown box; repair its tail first".into(),
        ));
    }
    let large = moov.hlen == 16;
    let body = patch_moov(&old[moov.hlen as usize..], p).map_err(fail)?;
    let new = make_box(b"moov", &body, large);
    same_media(&old, &new).map_err(fail)?;
    if new == old {
        return Ok(());
    }

    let free = |f: &mut F, at: u64| -> std::io::Result<()> {
        f.seek(SeekFrom::Start(at + 4))?;
        f.write_all(b"free")
    };
    // A later moov is what an interrupted earlier patch left: readers never see it while
    // the first one stands, but it would become first once that one is freed.
    let stale: Vec<u64> = w
        .boxes
        .iter()
        .filter(|b| &b.kind == b"moov" && b.pos != moov.pos)
        .map(|b| b.pos)
        .collect();
    if !stale.is_empty() {
        for &at in &stale {
            free(f, at).map_err(|e| fail(io(e)))?;
        }
        f.sync_data().map_err(|e| fail(io(e)))?;
    }
    // (1) append, (2) flush.
    let appended = |e: std::io::Error| Failed {
        msg: io(e),
        appended: true,
    };
    f.seek(SeekFrom::Start(len)).map_err(appended)?;
    f.write_all(&new).map_err(appended)?;
    f.sync_data().map_err(appended)?;
    // (3) retire the old moov, (4) flush. From here the file is never cut back.
    free(f, moov.pos).map_err(|e| fail(io(e)))?;
    f.sync_data().map_err(|e| fail(io(e)))?;
    Ok(())
}

/// Patches the `moov` of an open file of `len` bytes (see the module docs). Refuses
/// (`Err`, file unchanged) when the top level holds a box of unknown type, a size 0 box,
/// a box past the end or trailing bytes; fragmented files are left as they are.
pub fn patch<F: Read + Write + Seek + SyncData>(
    f: &mut F,
    len: u64,
    patch: &TrackPatch,
) -> Result<(), String> {
    patch_inner(f, len, patch).map_err(|e| e.msg)
}

/// Patches the part file `path`: a fragmented file is left untouched, a torn tail is
/// repaired first, and a failed append is cut back off.
pub fn patch_file(path: &Path, patch: &TrackPatch) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(io)?;
    if meta.permissions().readonly() {
        return Err("the file is read-only".into());
    }
    {
        let mut f = File::open(path).map_err(io)?;
        let w = walk(&mut f, meta.len())?;
        if let Ok(moov) = first_moov(&w)
            && is_fragmented(&read_box(&mut f, &moov)?, moov.hlen)?
        {
            return Ok(());
        }
    }
    repair_tail(path)?;
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(io)?;
    let len = f.metadata().map_err(io)?.len();
    match patch_inner(&mut f, len, patch) {
        Ok(()) => Ok(()),
        Err(e) => {
            if e.appended {
                // The old moov is still first; best effort, repair_tail covers the rest.
                let _ = f.set_len(len).and_then(|_| f.sync_data());
            }
            Err(e.msg)
        }
    }
}

/// Truncates `path` to the end of the last top-level box with a known type, a non-zero
/// size and an end inside the file. `true` when it truncated. Refuses (`Err`, file
/// unchanged) when no `moov` would be left, so an unfinished recording is never emptied,
/// or when the first `moov` has a sample past the cut.
/// Our own files only.
pub fn repair_tail(path: &Path) -> Result<bool, String> {
    let mut f = File::open(path).map_err(io)?;
    let len = f.metadata().map_err(io)?.len();
    let w = walk(&mut f, len)?;
    let good = w
        .boxes
        .iter()
        .filter(|b| b.known())
        .map(|b| b.end)
        .max()
        .unwrap_or(0);
    if good == len {
        return Ok(false);
    }
    if !w.boxes.iter().any(|b| &b.kind == b"moov" && b.end <= good) {
        return Err("no moov box before the torn tail".into());
    }
    // A moov written before its mdat survives a torn mdat; cutting would then delete
    // media that moov still points at.
    let moov = first_moov(&w)?;
    let mb = read_box(&mut f, &moov)?;
    if !is_fragmented(&mb, moov.hlen)? {
        let past = tables_of(&mb)?
            .iter()
            .flat_map(|t| &t.samples)
            .any(|s| s.offset.saturating_add(s.size as u64) > good);
        if past {
            return Err("the moov points at samples in the torn tail".into());
        }
    }
    drop(f);
    if std::fs::metadata(path)
        .map_err(io)?
        .permissions()
        .readonly()
    {
        return Err("the file is read-only".into());
    }
    let f = OpenOptions::new().write(true).open(path).map_err(io)?;
    f.set_len(good).map_err(io)?;
    f.sync_data().map_err(io)?;
    Ok(true)
}

/// A name that says something: empty and Media Foundation's default are not.
fn meaningful(name: &str) -> Option<&str> {
    let n = name.trim();
    (!n.is_empty() && n != MF_SOUND_NAME).then_some(n)
}

/// The `hdlr` name of each audio `trak`, in order: `None` for an empty or MF default
/// name. A fragmented file gives an empty list.
pub fn read_track_names(path: &Path) -> Result<Vec<Option<String>>, String> {
    match mp4::read_tracks_path(path) {
        Err(Mp4Error::Fragmented) => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
        Ok(t) => Ok(t
            .iter()
            .filter(|t| &t.handler == b"soun")
            .map(|t| meaningful(&t.name).map(str::to_string))
            .collect()),
    }
}

/// The tracks a file's audio names describe. An unnamed first track is the mix; a later
/// unnamed one is a device track `Output N` (N its 1-based position), never a known
/// role. A title already taken gets ` (N)`, so every title is distinct. The Mix copy is
/// the last track only: a `Mix (copy)` anywhere else is a device.
pub fn audio_tracks(names: &[Option<String>]) -> Vec<Track> {
    audio_tracks_flagged(names, None)
}

/// `audio_tracks`, and with the audio `tkhd` flags a last `Mix (copy)` track must also
/// carry flags 2 (enabled, not in the first group slot) to be the Mix copy.
pub fn audio_tracks_flagged(names: &[Option<String>], flags: Option<&[u32]>) -> Vec<Track> {
    let mut out: Vec<Track> = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        let pos = i + 1;
        let mut t = match name.as_deref().and_then(meaningful) {
            Some(n) => Track::from_title(n),
            None if i == 0 => Track::mix(),
            None => Track::device(&format!("Output {pos}")),
        };
        if t.kind == TrackKind::MixCopy {
            let last = i + 1 == names.len();
            let flagged = flags.is_none_or(|f| f.get(i) == Some(&2));
            if !(last && flagged) {
                t.kind = TrackKind::Device;
            }
        }
        if out.iter().any(|o| o.title == t.title) {
            let base = t.title.clone();
            let mut n = pos;
            let title = loop {
                let candidate = format!("{base} ({n})");
                if !out.iter().any(|o| o.title == candidate) {
                    break candidate;
                }
                n += 1;
            };
            t = Track {
                kind: TrackKind::Device,
                title,
                app: None,
            };
        }
        out.push(t);
    }
    out
}

/// The audio tracks of a non-fragmented file as `audio_tracks_flagged` reads them from
/// the `hdlr` names and `tkhd` flags. A fragmented file gives an empty list.
pub fn read_audio_tracks(path: &Path) -> Result<Vec<Track>, String> {
    match mp4::read_tracks_path(path) {
        Err(Mp4Error::Fragmented) => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
        Ok(t) => {
            let soun: Vec<_> = t.iter().filter(|t| &t.handler == b"soun").collect();
            let names: Vec<Option<String>> = soun
                .iter()
                .map(|t| meaningful(&t.name).map(str::to_string))
                .collect();
            let flags: Vec<u32> = soun.iter().map(|t| t.tkhd_flags).collect();
            Ok(audio_tracks_flagged(&names, Some(&flags)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::{Detail, read_info, read_tracks};
    use std::path::PathBuf;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        make_box(kind, body, false)
    }

    fn full(kind: &[u8; 4], v: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut b = vec![v];
        b.extend_from_slice(&flags.to_be_bytes()[1..]);
        b.extend_from_slice(body);
        bx(kind, &b)
    }

    #[derive(Default)]
    struct B(Vec<u8>);
    impl B {
        fn u16(mut self, v: u16) -> Self {
            self.0.extend_from_slice(&v.to_be_bytes());
            self
        }
        fn u32(mut self, v: u32) -> Self {
            self.0.extend_from_slice(&v.to_be_bytes());
            self
        }
        fn u64(mut self, v: u64) -> Self {
            self.0.extend_from_slice(&v.to_be_bytes());
            self
        }
        fn zeros(mut self, n: usize) -> Self {
            self.0.extend(std::iter::repeat_n(0u8, n));
            self
        }
        fn bytes(mut self, b: &[u8]) -> Self {
            self.0.extend_from_slice(b);
            self
        }
    }

    struct T {
        handler: [u8; 4],
        id: u32,
        name: String,
        timescale: u32,
        duration: u32,
        sizes: Vec<u32>,
        delta: u32,
        stss: Option<Vec<u32>>,
        tkhd_v1: bool,
    }

    fn tkhd(t: &T) -> Vec<u8> {
        let b = if t.tkhd_v1 {
            B::default()
                .u64(0)
                .u64(0)
                .u32(t.id)
                .u32(0)
                .u64(t.duration as u64)
        } else {
            B::default().u32(0).u32(0).u32(t.id).u32(0).u32(t.duration)
        };
        let (w, h) = if &t.handler == b"vide" {
            (64, 36)
        } else {
            (0, 0)
        };
        let mut m = B::default().u32(0x10000).zeros(12).u32(0x10000).zeros(12);
        m = m.u32(0x4000_0000);
        let b = b
            .zeros(8)
            .u16(0)
            .u16(0)
            .u16(0x0100)
            .u16(0)
            .bytes(&m.0)
            .u32(w << 16)
            .u32(h << 16);
        full(b"tkhd", t.tkhd_v1 as u8, 3, &b.0)
    }

    fn entry(t: &T) -> Vec<u8> {
        if &t.handler == b"vide" {
            let b = B::default()
                .zeros(6)
                .u16(1)
                .zeros(16)
                .u16(64)
                .u16(36)
                .u32(0x0048_0000)
                .u32(0x0048_0000)
                .u32(0)
                .u16(1)
                .zeros(32)
                .u16(0x18)
                .u16(0xffff)
                .bytes(&bx(b"av1C", &[0x81, 0x00, 0x0c, 0x00]))
                .bytes(&bx(b"pasp", &B::default().u32(1).u32(1).0));
            bx(b"av01", &b.0)
        } else {
            let b = B::default()
                .zeros(6)
                .u16(1)
                .zeros(8)
                .u16(2)
                .u16(16)
                .u16(0)
                .u16(0)
                .u32(48000 << 16);
            bx(b"mp4a", &b.0)
        }
    }

    fn trak(t: &T, chunk: u64) -> Vec<u8> {
        let mdhd = full(
            b"mdhd",
            0,
            0,
            &B::default()
                .u32(0)
                .u32(0)
                .u32(t.timescale)
                .u32(t.duration)
                .u16(0x55c4)
                .u16(0)
                .0,
        );
        let mut name = t.name.as_bytes().to_vec();
        name.push(0);
        let hdlr = full(
            b"hdlr",
            0,
            0,
            &B::default()
                .u32(0)
                .bytes(&t.handler)
                .zeros(12)
                .bytes(&name)
                .0,
        );
        let n = t.sizes.len() as u32;
        let stsd = full(b"stsd", 0, 0, &B::default().u32(1).bytes(&entry(t)).0);
        let stts = full(b"stts", 0, 0, &B::default().u32(1).u32(n).u32(t.delta).0);
        let mut stsz = B::default().u32(0).u32(n);
        for &s in &t.sizes {
            stsz = stsz.u32(s);
        }
        let stsz = full(b"stsz", 0, 0, &stsz.0);
        let stsc = full(b"stsc", 0, 0, &B::default().u32(1).u32(1).u32(n).u32(1).0);
        let stco = full(b"stco", 0, 0, &B::default().u32(1).u32(chunk as u32).0);
        let mut stbl = [stsd, stts].concat();
        if let Some(s) = &t.stss {
            let mut b = B::default().u32(s.len() as u32);
            for &k in s {
                b = b.u32(k);
            }
            stbl.extend(full(b"stss", 0, 0, &b.0));
        }
        stbl.extend([stsz, stsc, stco].concat());
        let minf = bx(b"minf", &bx(b"stbl", &stbl));
        let mdia = bx(b"mdia", &[mdhd, hdlr, minf].concat());
        bx(b"trak", &[tkhd(t), mdia].concat())
    }

    struct Spec {
        names: Vec<&'static str>,
        large_mdat: bool,
        fragmented: bool,
        tkhd_v1: bool,
        /// `ftyp`, `moov`, `mdat`, as `Mp4Writer` lays a file out.
        moov_first: bool,
    }

    impl Default for Spec {
        fn default() -> Self {
            Spec {
                names: vec!["SoundHandler", "SoundHandler"],
                large_mdat: false,
                fragmented: false,
                tkhd_v1: false,
                moov_first: false,
            }
        }
    }

    /// `ftyp`, `mdat` (video then each audio track, one chunk each), `moov`; or `ftyp`,
    /// `moov`, `mdat` with `moov_first`.
    fn build(s: &Spec) -> Vec<u8> {
        let ftyp = bx(b"ftyp", b"isom\0\0\x02\0isomav01");
        let mut tracks = vec![T {
            handler: *b"vide",
            id: 1,
            name: "VideoHandler".into(),
            timescale: 1000,
            duration: 300,
            sizes: vec![10, 8, 8],
            delta: 100,
            stss: Some(vec![1, 3]),
            tkhd_v1: s.tkhd_v1,
        }];
        for (i, n) in s.names.iter().enumerate() {
            tracks.push(T {
                handler: *b"soun",
                id: 2 + i as u32,
                name: n.to_string(),
                timescale: 48000,
                duration: 2048,
                sizes: vec![6, 6],
                delta: 1024,
                stss: None,
                tkhd_v1: s.tkhd_v1,
            });
        }
        let payload: Vec<u8> = (0..tracks
            .iter()
            .map(|t| t.sizes.iter().sum::<u32>())
            .sum::<u32>())
            .map(|i| (i * 7 + 3) as u8)
            .collect();
        let hdr = if s.large_mdat { 16 } else { 8 };
        let make_traks = |base: u64| {
            let mut at = base;
            let mut traks = Vec::new();
            for t in &tracks {
                traks.extend(trak(t, at));
                at += t.sizes.iter().sum::<u32>() as u64;
            }
            traks
        };
        let mvhd = full(
            b"mvhd",
            0,
            0,
            &B::default()
                .u32(0)
                .u32(0)
                .u32(1000)
                .u32(300)
                .u32(0x10000)
                .u16(0x100)
                .zeros(10)
                .zeros(36)
                .zeros(24)
                .u32(10)
                .0,
        );
        let moov_box = |traks: Vec<u8>| {
            let mut moov = [mvhd.clone(), traks].concat();
            if s.fragmented {
                let trex = full(
                    b"trex",
                    0,
                    0,
                    &B::default().u32(1).u32(1).u32(0).u32(0).u32(0).0,
                );
                moov.extend(bx(b"mvex", &trex));
            }
            bx(b"moov", &moov)
        };
        let mdat = make_box(b"mdat", &payload, s.large_mdat);
        if s.moov_first {
            // stco is 32-bit, so the moov's size does not depend on the offsets.
            let len = moov_box(make_traks(0)).len();
            let moov = moov_box(make_traks((ftyp.len() + len + hdr) as u64));
            [ftyp, moov, mdat].concat()
        } else {
            let moov = moov_box(make_traks((ftyp.len() + hdr) as u64));
            [ftyp, mdat, moov].concat()
        }
    }

    fn tops(b: &[u8]) -> Vec<([u8; 4], usize, usize)> {
        let mut c = Cursor::new(b.to_vec());
        walk(&mut c, b.len() as u64)
            .unwrap()
            .boxes
            .iter()
            .map(|t| (t.kind, t.pos as usize, t.end as usize))
            .collect()
    }

    fn mdat_bytes(b: &[u8]) -> Vec<u8> {
        let (_, s, e) = *tops(b).iter().find(|t| &t.0 == b"mdat").unwrap();
        b[s..e].to_vec()
    }

    fn offsets(b: &[u8]) -> Vec<Vec<(u64, u32)>> {
        read_tracks(&mut Cursor::new(b.to_vec()))
            .unwrap()
            .iter()
            .map(|t| t.samples.iter().map(|s| (s.offset, s.size)).collect())
            .collect()
    }

    fn names_of(b: &[u8]) -> Vec<String> {
        read_tracks(&mut Cursor::new(b.to_vec()))
            .unwrap()
            .iter()
            .filter(|t| &t.handler == b"soun")
            .map(|t| t.name.clone())
            .collect()
    }

    fn mix_game() -> TrackPatch {
        TrackPatch {
            names: vec![Some("Mix".into()), Some("Game".into())],
            group_audio: true,
            colr: None,
        }
    }

    /// An in-memory file; writes beyond `write_budget` bytes and syncs beyond
    /// `sync_budget` fail, as a crash at that point would leave it.
    struct Mem {
        data: Vec<u8>,
        pos: u64,
        write_budget: usize,
        sync_budget: usize,
    }

    impl Mem {
        fn new(data: Vec<u8>) -> Self {
            Mem {
                data,
                pos: 0,
                write_budget: usize::MAX,
                sync_budget: usize::MAX,
            }
        }
    }

    impl Read for Mem {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let at = (self.pos as usize).min(self.data.len());
            let n = buf.len().min(self.data.len() - at);
            buf[..n].copy_from_slice(&self.data[at..at + n]);
            self.pos += n as u64;
            Ok(n)
        }
    }

    impl Write for Mem {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.write_budget == 0 {
                return Err(std::io::Error::other("crashed"));
            }
            let n = buf.len().min(self.write_budget);
            self.write_budget -= n;
            let at = self.pos as usize;
            if self.data.len() < at + n {
                self.data.resize(at + n, 0);
            }
            self.data[at..at + n].copy_from_slice(&buf[..n]);
            self.pos += n as u64;
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Seek for Mem {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.pos = match to {
                SeekFrom::Start(p) => p,
                SeekFrom::End(d) => (self.data.len() as i64 + d) as u64,
                SeekFrom::Current(d) => (self.pos as i64 + d) as u64,
            };
            Ok(self.pos)
        }
    }

    impl SyncData for Mem {
        fn sync_data(&mut self) -> std::io::Result<()> {
            if self.sync_budget == 0 {
                return Err(std::io::Error::other("crashed"));
            }
            self.sync_budget -= 1;
            Ok(())
        }
    }

    fn patched(src: &[u8], p: &TrackPatch) -> Vec<u8> {
        let mut m = Mem::new(src.to_vec());
        patch(&mut m, src.len() as u64, p).unwrap();
        m.data
    }

    fn dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("dejavu-mp4tracks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn file_with(name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir(name).join("clip.mp4.part");
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn patch_appends_and_frees_the_old_moov() {
        let src = build(&Spec::default());
        let out = patched(&src, &mix_game());
        let before = tops(&src);
        let after = tops(&out);
        let (_, s, e) = *before.iter().find(|t| &t.0 == b"moov").unwrap();
        assert_eq!(after[2].0, *b"free");
        assert_eq!((after[2].1, after[2].2), (s, e));
        assert_eq!(after.last().unwrap().0, *b"moov");
        assert_eq!(after.last().unwrap().1, src.len());
        assert_eq!(&out[..s + 4], &src[..s + 4]);
        assert_eq!(&out[s + 8..e], &src[s + 8..e]);
        assert_eq!(offsets(&out), offsets(&src));
        assert_eq!(mdat_bytes(&out), mdat_bytes(&src));
    }

    #[test]
    fn audio_tracks_share_a_group() {
        let src = build(&Spec::default());
        let out = patched(&src, &mix_game());
        let t = read_tracks(&mut Cursor::new(out.clone())).unwrap();
        assert_eq!(names_of(&out), ["Mix", "Game"]);
        let soun: Vec<_> = t.iter().filter(|t| &t.handler == b"soun").collect();
        assert_eq!(
            soun.iter()
                .map(|t| (t.tkhd_flags, t.alternate_group))
                .collect::<Vec<_>>(),
            [(3, 1), (2, 1)]
        );
        let vide = t.iter().find(|t| &t.handler == b"vide").unwrap();
        assert_eq!((vide.tkhd_flags, vide.alternate_group), (3, 0));
    }

    #[test]
    fn tkhd_version_1_is_grouped_too() {
        let src = build(&Spec {
            tkhd_v1: true,
            ..Spec::default()
        });
        let out = patched(&src, &mix_game());
        let t = read_tracks(&mut Cursor::new(out)).unwrap();
        let soun: Vec<_> = t
            .iter()
            .filter(|t| &t.handler == b"soun")
            .map(|t| (t.tkhd_flags, t.alternate_group, t.track_id))
            .collect();
        assert_eq!(soun, [(3, 1, 2), (2, 1, 3)]);
    }

    #[test]
    fn patched_file_reads_the_same() {
        let src = build(&Spec::default());
        let out = patched(&src, &mix_game());
        for d in [Detail::Summary, Detail::Keyframes] {
            let a = read_info(&mut Cursor::new(src.clone()), d).unwrap();
            let b = read_info(&mut Cursor::new(out.clone()), d).unwrap();
            assert_eq!(a.duration_100ns, b.duration_100ns);
            assert_eq!(a.frames, b.frames);
            assert_eq!(a.keyframes_100ns, b.keyframes_100ns);
            assert_eq!(b.audio_names, ["Mix", "Game"]);
        }
        let k = read_info(&mut Cursor::new(out), Detail::Keyframes).unwrap();
        assert_eq!(k.keyframes_100ns, [0, 2_000_000]);
        assert_eq!(k.frames, 3);
    }

    #[test]
    fn patching_twice_gives_the_same_names() {
        let src = build(&Spec::default());
        let once = patched(&src, &mix_game());
        let twice = patched(&once, &mix_game());
        assert_eq!(names_of(&twice), ["Mix", "Game"]);
        // The second patch changes nothing, so it writes nothing.
        assert_eq!(twice, once);
        let other = patched(
            &once,
            &TrackPatch {
                names: vec![Some("Mix".into()), Some("Discord".into())],
                group_audio: true,
                colr: None,
            },
        );
        assert_eq!(names_of(&other), ["Mix", "Discord"]);
        assert_eq!(offsets(&other), offsets(&src));
    }

    #[test]
    fn colr_is_added_after_the_codec_config() {
        let src = build(&Spec::default());
        let out = patched(
            &src,
            &TrackPatch {
                names: vec![],
                group_audio: false,
                colr: Some(HDR10),
            },
        );
        let t = read_tracks(&mut Cursor::new(out.clone())).unwrap();
        let v = t.iter().find(|t| &t.handler == b"vide").unwrap();
        assert_eq!(v.colour, Some(HDR10));
        let e = &v.sample_entry;
        let av1c = e.windows(4).position(|w| w == b"av1C").unwrap();
        let colr = e.windows(4).position(|w| w == b"colr").unwrap();
        assert_eq!(colr, av1c + 12);
        assert_eq!(&e[colr + 4..colr + 15], b"nclx\0\x09\0\x10\0\x09\0");
        let f = mp4::video_format(&mut Cursor::new(out.clone()))
            .unwrap()
            .unwrap();
        assert_eq!(f.colour, Some(HDR10));
        assert_eq!(offsets(&out), offsets(&src));
        // Replacing keeps one colr.
        let again = patched(
            &out,
            &TrackPatch {
                colr: Some(Colour {
                    full_range: true,
                    ..HDR10
                }),
                ..TrackPatch::default()
            },
        );
        let t = read_tracks(&mut Cursor::new(again)).unwrap();
        let v = t.iter().find(|t| &t.handler == b"vide").unwrap();
        assert_eq!(
            v.sample_entry.windows(4).filter(|w| w == b"colr").count(),
            1
        );
        assert!(v.colour.unwrap().full_range);
    }

    #[test]
    fn colr_none_keeps_the_sample_entry() {
        let src = build(&Spec::default());
        let out = patched(&src, &mix_game());
        let entry = |b: &[u8]| {
            read_tracks(&mut Cursor::new(b.to_vec()))
                .unwrap()
                .iter()
                .find(|t| &t.handler == b"vide")
                .unwrap()
                .sample_entry
                .clone()
        };
        assert_eq!(entry(&out), entry(&src));
    }

    #[test]
    fn fragmented_file_is_untouched() {
        let src = build(&Spec {
            fragmented: true,
            ..Spec::default()
        });
        let mut m = Mem::new(src.clone());
        patch(&mut m, src.len() as u64, &mix_game()).unwrap();
        assert_eq!(m.data, src);
        // patch_file also leaves a torn fragmented tail alone.
        let mut torn = src.clone();
        torn.extend_from_slice(&[0, 0, 0, 0x40, b'm', b'o', b'o', b'f', 1, 2]);
        let p = file_with("frag", &torn);
        patch_file(&p, &mix_game()).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), torn);
        assert_eq!(read_track_names(&p).unwrap(), Vec::<Option<String>>::new());
    }

    #[test]
    fn largesize_mdat_keeps_its_offsets() {
        let src = build(&Spec {
            large_mdat: true,
            ..Spec::default()
        });
        assert_eq!(u32::from_be_bytes(src[24..28].try_into().unwrap()), 1);
        let out = patched(&src, &mix_game());
        assert_eq!(offsets(&out), offsets(&src));
        assert_eq!(mdat_bytes(&out), mdat_bytes(&src));
        assert_eq!(&out[24..40], &src[24..40]);
        assert_eq!(names_of(&out), ["Mix", "Game"]);
    }

    #[test]
    fn read_track_names_maps_mf_default_to_none() {
        let p = file_with(
            "mfname",
            &build(&Spec {
                names: vec!["SoundHandler"],
                ..Spec::default()
            }),
        );
        assert_eq!(read_track_names(&p).unwrap(), [None]);
        patch_file(
            &p,
            &TrackPatch {
                names: vec![Some("Mix".into())],
                group_audio: true,
                colr: None,
            },
        )
        .unwrap();
        assert_eq!(read_track_names(&p).unwrap(), [Some("Mix".to_string())]);

        let p = file_with("patched", &build(&Spec::default()));
        patch_file(&p, &mix_game()).unwrap();
        assert_eq!(
            read_track_names(&p).unwrap(),
            [Some("Mix".to_string()), Some("Game".to_string())]
        );
        let p = file_with(
            "empty",
            &build(&Spec {
                names: vec![""],
                ..Spec::default()
            }),
        );
        assert_eq!(read_track_names(&p).unwrap(), [None]);
    }

    fn titles(names: &[Option<&str>]) -> Vec<(TrackKind, String)> {
        let names: Vec<Option<String>> = names.iter().map(|n| n.map(str::to_string)).collect();
        audio_tracks(&names)
            .into_iter()
            .map(|t| (t.kind, t.title))
            .collect()
    }

    #[test]
    fn audio_tracks_never_guess_a_role() {
        use TrackKind::*;
        assert_eq!(titles(&[None]), [(Mix, "Mix".into())]);
        assert_eq!(
            titles(&[Some("Mix"), None]),
            [(Mix, "Mix".into()), (Device, "Output 2".into())]
        );
        assert_eq!(
            titles(&[None, None, None]),
            [
                (Mix, "Mix".into()),
                (Device, "Output 2".into()),
                (Device, "Output 3".into())
            ]
        );
        assert_eq!(
            titles(&[Some("Discord"), Some("Chat")]),
            [(Discord, "Discord".into()), (Device, "Chat".into())]
        );
        assert_eq!(
            titles(&[Some("SoundHandler"), Some("")]),
            [(Mix, "Mix".into()), (Device, "Output 2".into())]
        );
    }

    #[test]
    fn audio_tracks_are_distinct() {
        use TrackKind::*;
        assert_eq!(
            titles(&[Some("Mix"), Some("Mix"), Some("Chat"), Some("chat")]),
            [
                (Mix, "Mix".into()),
                (Device, "Mix (2)".into()),
                (Device, "Chat".into()),
                (Device, "chat".into())
            ]
        );
        assert_eq!(
            titles(&[Some("Mix (2)"), Some("Mix"), Some("Mix")]),
            [
                (Device, "Mix (2)".into()),
                (Mix, "Mix".into()),
                (Device, "Mix (3)".into())
            ]
        );
        assert_eq!(
            titles(&[Some("Output 2"), None]),
            [(Device, "Output 2".into()), (Device, "Output 2 (2)".into())]
        );
        let t = audio_tracks(&[Some("Game".into()), Some("Game".into())]);
        assert_eq!(t[1].title, "Game (2)");
        assert_ne!(t[1].kind, TrackKind::Game);
    }

    #[test]
    fn mp4_last_flag2_mix_copy_is_mix_copy() {
        let src = build(&Spec {
            names: vec!["SoundHandler", "SoundHandler", "SoundHandler"],
            ..Spec::default()
        });
        let p = file_with("mix_copy", &src);
        let patch = TrackPatch {
            names: vec![
                Some("Mix".into()),
                Some("Speakers".into()),
                Some("Mix (copy)".into()),
            ],
            group_audio: true,
            colr: None,
        };
        patch_file(&p, &patch).unwrap();
        let t = read_audio_tracks(&p).unwrap();
        let kinds: Vec<_> = t.iter().map(|t| (t.kind, t.title.as_str())).collect();
        assert_eq!(
            kinds,
            [
                (TrackKind::Mix, "Mix"),
                (TrackKind::Device, "Speakers"),
                (TrackKind::MixCopy, "Mix (copy)")
            ]
        );
        // Names alone (a layout from file names) also read the last one as the copy.
        let names: Vec<Option<String>> = ["Mix", "Speakers", "Mix (copy)"]
            .iter()
            .map(|n| Some(n.to_string()))
            .collect();
        assert_eq!(audio_tracks(&names)[2].kind, TrackKind::MixCopy);
        // Not last, or the wrong flags: a device, never a second role.
        let mid: Vec<Option<String>> = ["Mix", "Mix (copy)", "Speakers"]
            .iter()
            .map(|n| Some(n.to_string()))
            .collect();
        assert_eq!(audio_tracks(&mid)[1].kind, TrackKind::Device);
        let wrong = audio_tracks_flagged(&names, Some(&[3, 2, 3]));
        assert_eq!(wrong[2].kind, TrackKind::Device);
    }

    #[test]
    fn truncated_moov_is_refused() {
        let src = build(&Spec::default());
        let cut = src[..src.len() - 10].to_vec();
        let mut m = Mem::new(cut.clone());
        assert!(patch(&mut m, cut.len() as u64, &mix_game()).is_err());
        assert_eq!(m.data, cut);
        let p = file_with("cut", &cut);
        assert!(patch_file(&p, &mix_game()).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), cut);
        // repair_tail would leave no moov, so it refuses too.
        assert!(repair_tail(&p).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), cut);
    }

    #[test]
    fn too_many_names_or_no_video_is_refused() {
        let src = build(&Spec::default());
        let mut m = Mem::new(src.clone());
        let p = TrackPatch {
            names: vec![None, None, Some("Mic".into())],
            ..TrackPatch::default()
        };
        assert!(patch(&mut m, src.len() as u64, &p).is_err());
        let p = TrackPatch {
            names: vec![Some("A\0B".into())],
            ..TrackPatch::default()
        };
        assert!(patch(&mut m, src.len() as u64, &p).is_err());
        assert_eq!(m.data, src);
    }

    fn check_crashed(name: &str, data: Vec<u8>, src: &[u8], want: &[&str]) {
        let p = file_with(name, &data);
        repair_tail(&p).unwrap();
        let fixed = std::fs::read(&p).unwrap();
        let t = mp4::read_tracks_path(&p).unwrap();
        assert!(t.iter().any(|t| &t.handler == b"vide"), "{name}");
        assert_eq!(offsets(&fixed), offsets(src), "{name}");
        assert_eq!(mdat_bytes(&fixed), mdat_bytes(src), "{name}");
        assert_eq!(names_of(&fixed), want, "{name}");
        read_info(&mut Cursor::new(fixed), Detail::Keyframes).unwrap();
    }

    #[test]
    fn patch_is_crash_safe() {
        let src = build(&Spec::default());
        let new_len = patched(&src, &mix_game()).len() - src.len();
        let old = ["SoundHandler", "SoundHandler"];
        // (write budget, sync budget, names readers then see)
        let cases: [(&str, usize, usize, &[&str]); 4] = [
            ("partway-step1", new_len / 2, usize::MAX, &old),
            ("after-step1", new_len, 0, &old),
            ("after-step2", new_len, 1, &old),
            ("after-step3", new_len + 4, 1, &["Mix", "Game"]),
        ];
        for (name, writes, syncs, want) in cases {
            let mut m = Mem::new(src.clone());
            m.write_budget = writes;
            m.sync_budget = syncs;
            assert!(
                patch(&mut m, src.len() as u64, &mix_game()).is_err(),
                "{name}"
            );
            check_crashed(name, m.data, &src, want);
        }
    }

    #[test]
    fn interrupted_patch_then_new_patch_wins() {
        let src = build(&Spec::default());
        // A whole new moov appended, then the crash before the old one was freed.
        let mut m = Mem::new(src.clone());
        m.sync_budget = 0;
        assert!(patch(&mut m, src.len() as u64, &mix_game()).is_err());
        let p = file_with("rerun", &m.data);
        let other = TrackPatch {
            names: vec![Some("Mix".into()), Some("Microphone".into())],
            group_audio: true,
            colr: None,
        };
        patch_file(&p, &other).unwrap();
        let out = std::fs::read(&p).unwrap();
        assert_eq!(names_of(&out), ["Mix", "Microphone"]);
        assert_eq!(tops(&out).iter().filter(|t| &t.0 == b"moov").count(), 1);
        assert_eq!(offsets(&out), offsets(&src));
    }

    #[test]
    fn zero_filled_tails_are_cut() {
        let src = build(&Spec::default());
        let mut m = Mem::new(src.clone());
        m.sync_budget = 0;
        let _ = patch(&mut m, src.len() as u64, &mix_game());
        let step1 = m.data;
        let tails: Vec<(&str, Vec<u8>)> = vec![
            ("zeros", vec![0u8; 4096]),
            (
                "size0-moov",
                [&[0u8, 0, 0, 0][..], b"moov", &[0u8; 100]].concat(),
            ),
            (
                "size0-unknown",
                [&[0u8, 0, 0, 0][..], b"wxyz", &[0u8; 100]].concat(),
            ),
            (
                "unknown",
                [&[0u8, 0, 0, 16][..], b"wxyz", &[0u8; 8]].concat(),
            ),
            ("short", vec![0u8, 0, 0]),
        ];
        let other = TrackPatch {
            names: vec![Some("Mix".into()), Some("Discord".into())],
            group_audio: true,
            colr: None,
        };
        for (name, tail) in tails {
            let data = [step1.clone(), tail].concat();
            let mut m = Mem::new(data.clone());
            assert!(patch(&mut m, data.len() as u64, &other).is_err(), "{name}");
            assert_eq!(m.data, data, "{name}");
            let p = file_with(name, &data);
            assert!(repair_tail(&p).unwrap(), "{name}");
            let fixed = std::fs::read(&p).unwrap();
            assert_eq!(fixed, step1, "{name}");
            assert!(!repair_tail(&p).unwrap(), "{name}");
            let mut m = Mem::new(fixed.clone());
            patch(&mut m, fixed.len() as u64, &other).unwrap();
            assert_eq!(names_of(&m.data), ["Mix", "Discord"], "{name}");
            assert_eq!(offsets(&m.data), offsets(&src), "{name}");
        }
    }

    #[test]
    fn patch_file_repairs_and_cuts_back() {
        let src = build(&Spec::default());
        let mut torn = src.clone();
        torn.extend_from_slice(&[0u8; 512]);
        let p = file_with("repair", &torn);
        patch_file(&p, &mix_game()).unwrap();
        let out = std::fs::read(&p).unwrap();
        assert_eq!(names_of(&out), ["Mix", "Game"]);
        assert!(!repair_tail(&p).unwrap());
    }

    #[test]
    fn read_only_file_is_refused() {
        let src = build(&Spec::default());
        let p = file_with("ro", &src);
        let mut perm = std::fs::metadata(&p).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&p, perm.clone()).unwrap();
        assert!(patch_file(&p, &mix_game()).is_err());
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(&p, perm).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), src);
    }

    #[test]
    fn torn_mdat_after_moov_is_kept() {
        let src = build(&Spec {
            moov_first: true,
            ..Spec::default()
        });
        assert_eq!(tops(&src)[1].0, *b"moov");
        mp4::read_tracks(&mut Cursor::new(src.clone())).unwrap();
        // The mdat's size says more than was written.
        let cut = src[..src.len() - 5].to_vec();
        let p = file_with("moov-first-torn", &cut);
        assert!(repair_tail(&p).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), cut);
        assert!(patch_file(&p, &mix_game()).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), cut);
        // Whole, it patches like any other file.
        let p = file_with("moov-first", &src);
        assert!(!repair_tail(&p).unwrap());
        patch_file(&p, &mix_game()).unwrap();
        let out = std::fs::read(&p).unwrap();
        assert_eq!(names_of(&out), ["Mix", "Game"]);
        assert_eq!(offsets(&out), offsets(&src));
    }

    #[test]
    fn legal_top_level_boxes_are_kept() {
        let src = build(&Spec::default());
        for kind in [b"uuid", b"meta", b"udta", b"sidx", b"prft"] {
            let extra = [&[0u8, 0, 0, 24][..], kind, &[7u8; 16]].concat();
            let name = String::from_utf8_lossy(kind).to_string();
            // Trailing: repair_tail keeps it and the patch goes after it.
            let data = [src.clone(), extra.clone()].concat();
            let p = file_with(&format!("tail-{name}"), &data);
            assert!(!repair_tail(&p).unwrap(), "{name}");
            patch_file(&p, &mix_game()).unwrap();
            let out = std::fs::read(&p).unwrap();
            assert_eq!(&out[src.len()..data.len()], &extra[..], "{name}");
            assert_eq!(names_of(&out), ["Mix", "Game"], "{name}");
            // Mid-file, between ftyp and mdat: the patch is not refused. The offsets
            // then point 24 bytes early, which the patch never reads.
            let ftyp = tops(&src)[0].2;
            let mid = [&src[..ftyp], &extra[..], &src[ftyp..]].concat();
            let mut m = Mem::new(mid.clone());
            patch(&mut m, mid.len() as u64, &mix_game()).unwrap();
            assert_eq!(names_of(&m.data), ["Mix", "Game"], "{name}");
        }
    }

    #[test]
    fn not_an_mp4_is_refused() {
        let p = file_with("junk", b"\0\0\0\x10wxyz0123456789ab");
        assert!(repair_tail(&p).is_err());
        assert!(patch_file(&p, &mix_game()).is_err());
    }
}
