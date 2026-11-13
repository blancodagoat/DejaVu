//! The buffer segments a save in flight still reads. Since 2.0 a save resumes recording
//! before it stitches its segments, so new segments arrive (and old ones are pruned)
//! while the remux reads the picked ones. A pinned segment is never pruned. Counted per
//! name: two saves that picked the same segment both keep it until the last one is done.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;

use crate::naming::prune_victims;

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

    /// The pinned names (lowercase), sorted. For tests and the log.
    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<_> = self.counts.keys().cloned().collect();
        v.sort();
        v
    }
}

/// What a prune deletes: `prune_victims` without the segments a save in flight pinned.
pub fn prune_victims_pinned(
    segs: &[(PathBuf, NaiveDateTime)],
    keep: usize,
    span_secs: i64,
    pins: &SegmentPins,
) -> Vec<PathBuf> {
    pins.unpinned(prune_victims(segs, keep, span_secs))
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
    fn a_prune_spares_pinned_segments_and_takes_the_rest() {
        let t = |s: u32| {
            chrono::NaiveDate::from_ymd_opt(2026, 11, 13)
                .unwrap()
                .and_hms_opt(12, 0, s)
                .unwrap()
        };
        let segs: Vec<_> = (0..6)
            .map(|i| (p(&format!("seg_{i}.mp4")), t(i * 2)))
            .collect();
        let mut pins = SegmentPins::default();
        // Nothing pinned: the two oldest go.
        assert_eq!(
            prune_victims_pinned(&segs, 4, 0, &pins),
            vec![p("seg_1.mp4"), p("seg_0.mp4")]
        );
        // A save picked the oldest three: only its unpinned victim goes.
        pins.pin(&[p("seg_0.mp4"), p("seg_1.mp4"), p("seg_2.mp4")]);
        assert_eq!(
            prune_victims_pinned(&segs, 4, 0, &pins),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            prune_victims_pinned(&segs, 0, 0, &pins),
            vec![p("seg_5.mp4"), p("seg_4.mp4"), p("seg_3.mp4")]
        );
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
