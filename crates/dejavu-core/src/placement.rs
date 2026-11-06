//! `window.json`: where the window was, and the player's volume and mute.
//!
//! Geometry is the outer window rect in physical screen pixels (`GetWindowRect`), the
//! restored rect when the window is maximized. A file that holds only some keys still
//! counts: the exe tests write `{ "muted": true }`, and that must keep the player
//! silent. Missing geometry leaves `x`/`y` at [`UNSET`], which [`clamp`] treats as
//! off-screen, so the window ends up centered.

use serde_json::{Map, Number, Value};

/// `x`/`y` when the file has no position.
pub const UNSET: i32 = i32::MIN;
/// The window's default client size, in logical px (the mockup's frame).
pub const DEFAULT_SIZE: (u32, u32) = (1120, 680);
/// How tall a strip at the top of the window has to be reachable to grab and move it.
const GRAB_STRIP: i64 = 40;

#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub maximized: bool,
    pub volume: f64,
    pub muted: bool,
}

impl Default for Placement {
    fn default() -> Placement {
        Placement {
            x: UNSET,
            y: UNSET,
            w: DEFAULT_SIZE.0,
            h: DEFAULT_SIZE.1,
            maximized: false,
            volume: 1.0,
            muted: false,
        }
    }
}

impl Placement {
    /// The file named a position (and so a size worth keeping).
    pub fn has_position(&self) -> bool {
        self.x != UNSET && self.y != UNSET
    }
}

/// `None` for anything that is not a JSON object. Wrong-typed or out-of-range keys
/// fall back to their defaults one by one.
pub fn parse(json: &str) -> Option<Placement> {
    let text = json.trim_start_matches('\u{feff}');
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) else {
        return None;
    };
    let d = Placement::default();
    let int = |k: &str| {
        map.get(k)
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
    };
    let size = |k: &str| {
        map.get(k)
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v > 0)
    };
    let flag = |k: &str| map.get(k).and_then(Value::as_bool);
    // Position and size come as a set: half a rect is no rect.
    let rect = match (int("x"), int("y"), size("w"), size("h")) {
        (Some(x), Some(y), Some(w), Some(h)) if x != UNSET && y != UNSET => Some((x, y, w, h)),
        _ => None,
    };
    let (x, y, w, h) = rect.unwrap_or((d.x, d.y, d.w, d.h));
    let volume = map
        .get("volume")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .map_or(d.volume, |v| v.clamp(0.0, 1.0));
    Some(Placement {
        x,
        y,
        w,
        h,
        maximized: flag("maximized").unwrap_or(d.maximized),
        volume,
        muted: flag("muted").unwrap_or(d.muted),
    })
}

/// Pretty JSON, keys in a fixed order. A placement without a position writes none.
pub fn to_json(p: &Placement) -> String {
    let mut map = Map::new();
    if p.has_position() {
        map.insert("x".into(), Value::from(p.x));
        map.insert("y".into(), Value::from(p.y));
        map.insert("w".into(), Value::from(p.w));
        map.insert("h".into(), Value::from(p.h));
    }
    map.insert("maximized".into(), Value::Bool(p.maximized));
    let volume = if p.volume.is_finite() {
        p.volume.clamp(0.0, 1.0)
    } else {
        1.0
    };
    map.insert(
        "volume".into(),
        Number::from_f64(volume).map_or(Value::from(1), Value::Number),
    );
    map.insert("muted".into(), Value::Bool(p.muted));
    let mut s = serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_default();
    s.push('\n');
    s
}

/// Fits `p` to the monitors. `work_areas` are `(left, top, right, bottom)` in physical
/// px, the primary monitor first; `min` is the smallest outer size.
///
/// The window stays where it is when at least half of its top strip (the part one
/// grabs to move it) lies inside one work area. Otherwise it moves to the center of
/// the first area. Either way the size is raised to `min`, then cut to that area,
/// and the rect is shifted to lie inside it. No monitors: `p` comes back unchanged.
pub fn clamp(p: Placement, work_areas: &[(i32, i32, i32, i32)], min: (u32, u32)) -> Placement {
    let Some(&first) = work_areas.first() else {
        return p;
    };
    let strip = strip_of(&p);
    let home = work_areas
        .iter()
        .copied()
        .find(|a| overlap(strip, *a) * 2 >= area(strip) && area(strip) > 0);
    let (area_rect, keep) = match home {
        Some(a) if p.has_position() => (a, true),
        _ => (first, false),
    };
    let (left, top, right, bottom) = area_rect;
    let aw = (i64::from(right) - i64::from(left)).max(1);
    let ah = (i64::from(bottom) - i64::from(top)).max(1);
    let w = i64::from(p.w).max(i64::from(min.0)).min(aw);
    let h = i64::from(p.h).max(i64::from(min.1)).min(ah);
    let (x, y) = if keep {
        (i64::from(p.x), i64::from(p.y))
    } else {
        (
            i64::from(left) + (aw - w) / 2,
            i64::from(top) + (ah - h) / 2,
        )
    };
    let x = x.min(i64::from(right) - w).max(i64::from(left));
    let y = y.min(i64::from(bottom) - h).max(i64::from(top));
    Placement {
        x: x as i32,
        y: y as i32,
        w: w as u32,
        h: h as u32,
        ..p
    }
}

/// The top strip of the window, as `(left, top, right, bottom)` in i64.
fn strip_of(p: &Placement) -> (i64, i64, i64, i64) {
    if !p.has_position() {
        return (0, 0, 0, 0);
    }
    let (x, y) = (i64::from(p.x), i64::from(p.y));
    (x, y, x + i64::from(p.w), y + GRAB_STRIP.min(i64::from(p.h)))
}

fn area(r: (i64, i64, i64, i64)) -> i64 {
    (r.2 - r.0).max(0) * (r.3 - r.1).max(0)
}

fn overlap(r: (i64, i64, i64, i64), a: (i32, i32, i32, i32)) -> i64 {
    let l = r.0.max(i64::from(a.0));
    let t = r.1.max(i64::from(a.1));
    let rr = r.2.min(i64::from(a.2));
    let b = r.3.min(i64::from(a.3));
    area((l, t, rr, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Placement {
        Placement {
            x: 100,
            y: 80,
            w: 1120,
            h: 680,
            maximized: false,
            volume: 0.8,
            muted: false,
        }
    }

    #[test]
    fn round_trips_and_rejects_non_objects() {
        let p = base();
        assert_eq!(parse(&to_json(&p)), Some(p.clone()));
        let max = Placement {
            maximized: true,
            muted: true,
            x: -1900,
            ..p
        };
        assert_eq!(parse(&to_json(&max)), Some(max.clone()));
        assert_eq!(parse("{"), None);
        assert_eq!(parse("[]"), None);
        assert_eq!(parse(""), None);
        assert_eq!(parse("3"), None);
    }

    #[test]
    fn clamp_matches_the_plan() {
        let p = base();
        let work = [(0, 0, 2560, 1400)];
        // Off-screen: centered.
        assert_eq!(
            clamp(
                Placement {
                    x: 5000,
                    ..p.clone()
                },
                &work,
                (960, 600)
            )
            .x,
            (2560 - 1120) / 2
        );
        // The minimum size.
        assert_eq!(
            clamp(
                Placement {
                    w: 400,
                    h: 300,
                    ..p.clone()
                },
                &work,
                (960, 600)
            )
            .w,
            960
        );
        // Cut to the area.
        assert_eq!(
            clamp(
                Placement {
                    w: 4000,
                    ..p.clone()
                },
                &work,
                (960, 600)
            )
            .w,
            2560
        );
        // No monitors: unchanged.
        assert_eq!(clamp(p.clone(), &[], (960, 600)), p);
    }

    #[test]
    fn a_partial_file_keeps_its_flags_and_centers_the_window() {
        // The exe tests' window.json.
        let got = parse(r#"{ "muted": true }"#).unwrap();
        assert!(got.muted);
        assert!(!got.has_position());
        assert_eq!((got.w, got.h), DEFAULT_SIZE);
        assert_eq!(got.volume, 1.0);
        let work = [(0, 0, 1920, 1040)];
        let c = clamp(got, &work, (960, 600));
        assert_eq!((c.x, c.y), ((1920 - 1120) / 2, (1040 - 680) / 2));
        assert!(c.muted);
    }

    #[test]
    fn bad_values_fall_back_one_by_one() {
        let got =
            parse(r#"{ "x": "a", "y": 5, "w": 0, "h": 9, "volume": 7, "maximized": 1 }"#).unwrap();
        assert!(!got.has_position(), "half a rect is no rect");
        assert_eq!(got.volume, 1.0, "clamped to 1");
        assert!(!got.maximized);
        let got = parse(r#"{ "volume": -3 }"#).unwrap();
        assert_eq!(got.volume, 0.0);
        let bom = "\u{feff}{ \"muted\": true }";
        assert!(parse(bom).unwrap().muted);
        // A position at UNSET reads as no position.
        let unset = format!(r#"{{ "x": {UNSET}, "y": 0, "w": 900, "h": 700 }}"#);
        assert!(!parse(&unset).unwrap().has_position());
    }

    #[test]
    fn without_a_position_nothing_is_written_for_it() {
        let json = to_json(&Placement::default());
        assert!(!json.contains("\"x\""), "{json}");
        assert_eq!(parse(&json), Some(Placement::default()));
    }

    #[test]
    fn a_window_half_on_a_second_monitor_stays_there() {
        let work = [(0, 0, 1920, 1040), (1920, 0, 4480, 1400)];
        // Left half of its strip on the primary, right half on the second: kept.
        let p = Placement {
            x: 1920 - 560,
            y: 100,
            ..base()
        };
        let got = clamp(p.clone(), &work, (960, 600));
        assert_eq!(got.y, 100);
        // Fully on the second monitor: untouched.
        let second = Placement { x: 2500, ..base() };
        assert_eq!(clamp(second.clone(), &work, (960, 600)), second);
        // A strip mostly above every monitor: centered on the primary.
        let above = Placement { y: -30, ..base() };
        let got = clamp(above, &work, (960, 600));
        assert_eq!((got.x, got.y), ((1920 - 1120) / 2, (1040 - 680) / 2));
    }

    #[test]
    fn kept_windows_are_pulled_inside_their_area() {
        let work = [(0, 0, 2560, 1400)];
        // Bottom edge past the area, strip still inside: moved up to fit.
        let got = clamp(Placement { y: 1000, ..base() }, &work, (960, 600));
        assert_eq!(got.y, 1400 - 680);
        assert_eq!(got.x, 100);
        // Too wide: cut and shifted to the left edge.
        let got = clamp(Placement { w: 4000, ..base() }, &work, (960, 600));
        assert_eq!((got.x, got.w), (0, 2560));
    }

    #[test]
    fn an_area_smaller_than_the_minimum_wins() {
        let work = [(0, 0, 800, 500)];
        let got = clamp(base(), &work, (960, 600));
        assert_eq!((got.w, got.h), (800, 500));
        assert_eq!((got.x, got.y), (0, 0));
    }

    #[test]
    fn maximized_and_audio_survive_clamping() {
        let work = [(0, 0, 2560, 1400)];
        let p = Placement {
            maximized: true,
            volume: 0.3,
            muted: true,
            x: 9000,
            ..base()
        };
        let got = clamp(p, &work, (960, 600));
        assert!(got.maximized && got.muted);
        assert_eq!(got.volume, 0.3);
    }
}
