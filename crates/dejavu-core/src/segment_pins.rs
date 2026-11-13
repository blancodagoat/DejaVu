//! The buffer segments a save in flight still reads. Since 2.0 a save resumes recording
//! before it stitches its segments, so new segments arrive (and old ones are pruned)
//! while the remux reads the picked ones. A pinned segment is never pruned. Counted per
//! name: two saves that picked the same segment both keep it until the last one is done.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Pin counts keyed by file name (lowercase): one buffer directory, and Windows names
/// are case-insensitive.
#[derive(Debug, Default)]
pub struct SegmentPins {
    counts: HashMap<String, usize>,
}

fn key(p: &Path) -> Option<String> {
    p.file_name().map(|n| n.to_string_lossy().to_lowercase())
}

impl SegmentPins {
    /// Pins every segment of `segs` once more.
    pub fn pin(&mut self, segs: &[PathBuf]) {
        for k in segs.iter().filter_map(|p| key(p)) {
            *self.counts.entry(k).or_insert(0) += 1;
        }
    }

    /// Releases one pin of every segment of `segs`, as `pin` took them. A name that was
    /// never pinned is ignored.
    pub fn unpin(&mut self, segs: &[PathBuf]) {
        for k in segs.iter().filter_map(|p| key(p)) {
            if let Some(n) = self.counts.get_mut(&k) {
                *n -= 1;
                if *n == 0 {
                    self.counts.remove(&k);
                }
            }
        }
    }

    pub fn is_pinned(&self, p: &Path) -> bool {
        key(p).is_some_and(|k| self.counts.contains_key(&k))
    }

    pub fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }

    /// `victims` without the pinned ones, in their order.
    pub fn unpinned(&self, victims: Vec<PathBuf>) -> Vec<PathBuf> {
        victims.into_iter().filter(|v| !self.is_pinned(v)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(format!(r"C:\buf\{s}"))
    }

    #[test]
    fn a_pinned_segment_is_no_victim_until_released() {
        let mut pins = SegmentPins::default();
        let picked = vec![p("seg_a.mp4"), p("seg_b.mp4")];
        pins.pin(&picked);
        let victims = vec![p("seg_a.mp4"), p("seg_b.mp4"), p("seg_c.mp4")];
        assert_eq!(pins.unpinned(victims.clone()), vec![p("seg_c.mp4")]);
        pins.unpin(&picked);
        assert!(pins.is_empty());
        assert_eq!(pins.unpinned(victims.clone()), victims);
    }

    #[test]
    fn two_saves_sharing_a_segment_keep_it_until_both_are_done() {
        let mut pins = SegmentPins::default();
        let first = vec![p("seg_a.mp4"), p("seg_b.mp4")];
        let second = vec![p("seg_b.mp4"), p("seg_c.mp4")];
        pins.pin(&first);
        pins.pin(&second);
        pins.unpin(&first);
        assert!(!pins.is_pinned(&p("seg_a.mp4")));
        assert!(
            pins.is_pinned(&p("seg_b.mp4")),
            "the second save still reads it"
        );
        assert!(pins.is_pinned(&p("seg_c.mp4")));
        pins.unpin(&second);
        assert!(pins.is_empty());
    }

    #[test]
    fn names_match_whatever_the_case_or_directory_spelling() {
        let mut pins = SegmentPins::default();
        pins.pin(&[p("seg_A.mp4")]);
        assert!(pins.is_pinned(Path::new(r"c:\BUF\SEG_a.MP4")));
    }

    #[test]
    fn an_unknown_release_changes_nothing() {
        let mut pins = SegmentPins::default();
        pins.pin(&[p("seg_a.mp4")]);
        pins.unpin(&[p("seg_x.mp4")]);
        pins.unpin(&[]);
        assert!(pins.is_pinned(&p("seg_a.mp4")));
    }
}
