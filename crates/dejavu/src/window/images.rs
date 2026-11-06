//! Poster and icon loading for the window. JPEG and PNG files are decoded with WIC on
//! the `DejaVu images` MTA worker, scaled down to the size asked for, and handed back
//! on the Slint thread as a `SharedPixelBuffer` (a `slint::Image` is not `Send`, so the
//! Image is made there). The caches of decoded images live with their views.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, Sender};

use dejavu_core::panic;
use dejavu_win::com::spawn_mta;
use dejavu_win::imaging::{self, Rgba};
use slint::{Rgba8Pixel, SharedPixelBuffer};

pub type Pixels = SharedPixelBuffer<Rgba8Pixel>;
type Done = Box<dyn FnOnce(Option<Pixels>) + Send>;

struct Request {
    path: PathBuf,
    max: (u32, u32),
    done: Done,
}

/// The decode worker. Requests are served in order; a request whose file is missing
/// or unreadable answers `None`.
pub struct Images {
    tx: Sender<Request>,
}

impl Images {
    pub fn start() -> Images {
        let (tx, rx) = mpsc::channel::<Request>();
        spawn_mta("DejaVu images", move || {
            for req in rx {
                let Request { path, max, done } = req;
                let pixels = panic::contained("image decode", || load(&path, max)).flatten();
                // A loop that is gone drops the answer; nothing waits on it.
                let _ = slint::invoke_from_event_loop(move || done(pixels));
            }
        });
        Images { tx }
    }

    /// Decodes `path` to at most `max` (aspect kept) off the UI thread; `done` runs on
    /// the Slint thread. Never blocks.
    pub fn request(
        &self,
        path: PathBuf,
        max: (u32, u32),
        done: impl FnOnce(Option<Pixels>) + Send + 'static,
    ) {
        let _ = self.tx.send(Request {
            path,
            max,
            done: Box::new(done),
        });
    }
}

/// A load whose answer runs on the calling (Slint) thread, and so may hold `Rc`s.
pub type Loader = Rc<LoadFn>;
/// What a `Loader` calls with the decoded image, or `None`.
pub type Answer = Box<dyn FnOnce(Option<Pixels>)>;
pub type LoadFn = dyn Fn(PathBuf, (u32, u32), Answer);

thread_local! {
    /// Answers waiting for the worker, by request id. Slint thread only.
    static WAITING: RefCell<HashMap<u64, Answer>> =
        RefCell::new(HashMap::new());
    static NEXT: Cell<u64> = const { Cell::new(0) };
}

impl Images {
    /// A `Loader` on this worker: the answer is parked here, keyed by id, and the
    /// worker's `Send` callback only carries the id back.
    pub fn loader(self) -> Loader {
        Rc::new(move |path, max, done| {
            let id = NEXT.with(|n| {
                n.set(n.get() + 1);
                n.get()
            });
            WAITING.with(|w| w.borrow_mut().insert(id, done));
            self.request(path, max, move |pixels| {
                let done = WAITING.with(|w| w.borrow_mut().remove(&id));
                if let Some(done) = done {
                    done(pixels);
                }
            });
        })
    }
}

fn load(path: &Path, max: (u32, u32)) -> Option<Pixels> {
    let img = imaging::decode_file(path).ok()?;
    let img = shrink(&img, max);
    let mut buf = Pixels::new(img.width, img.height);
    buf.make_mut_bytes().copy_from_slice(&img.pixels);
    Some(buf)
}

/// `img` scaled down by box filtering to fit in `max` with its aspect kept. An image
/// that already fits comes back unchanged.
pub fn shrink(img: &Rgba, max: (u32, u32)) -> Rgba {
    let (w, h) = (img.width, img.height);
    if w == 0 || h == 0 || max.0 == 0 || max.1 == 0 || (w <= max.0 && h <= max.1) {
        return img.clone();
    }
    // The tighter side decides; at least 1 px each way.
    let scale = (max.0 as f64 / w as f64).min(max.1 as f64 / h as f64);
    let nw = ((w as f64 * scale).round() as u32).clamp(1, max.0);
    let nh = ((h as f64 * scale).round() as u32).clamp(1, max.1);
    let mut out = vec![0u8; (nw * nh * 4) as usize];
    for y in 0..nh {
        let y0 = (y as u64 * h as u64 / nh as u64) as u32;
        let y1 = (((y + 1) as u64 * h as u64).div_ceil(nh as u64) as u32).max(y0 + 1);
        for x in 0..nw {
            let x0 = (x as u64 * w as u64 / nw as u64) as u32;
            let x1 = (((x + 1) as u64 * w as u64).div_ceil(nw as u64) as u32).max(x0 + 1);
            let mut sum = [0u64; 4];
            for sy in y0..y1.min(h) {
                let row = (sy * w) as usize * 4;
                for sx in x0..x1.min(w) {
                    let i = row + sx as usize * 4;
                    for (acc, &v) in sum.iter_mut().zip(&img.pixels[i..i + 4]) {
                        *acc += v as u64;
                    }
                }
            }
            let n = ((y1.min(h) - y0) * (x1.min(w) - x0)) as u64;
            let o = ((y * nw + x) * 4) as usize;
            for (dst, acc) in out[o..o + 4].iter_mut().zip(sum) {
                *dst = (acc / n.max(1)) as u8;
            }
        }
    }
    Rgba {
        width: nw,
        height: nh,
        pixels: out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, rgba: [u8; 4]) -> Rgba {
        Rgba {
            width: w,
            height: h,
            pixels: rgba.repeat((w * h) as usize),
        }
    }

    #[test]
    fn shrink_fits_and_keeps_the_aspect() {
        let img = solid(480, 270, [10, 20, 30, 255]);
        let out = shrink(&img, (240, 240));
        assert_eq!((out.width, out.height), (240, 135));
        assert_eq!(&out.pixels[..4], &[10, 20, 30, 255]);
        assert_eq!(out.pixels.len(), 240 * 135 * 4);
    }

    #[test]
    fn shrink_leaves_a_small_image_alone() {
        let img = solid(16, 16, [1, 2, 3, 4]);
        assert_eq!(shrink(&img, (32, 32)), img);
    }

    #[test]
    fn shrink_averages() {
        // Two columns, black and white, into one pixel: mid grey.
        let img = Rgba {
            width: 2,
            height: 1,
            pixels: vec![0, 0, 0, 255, 255, 255, 255, 255],
        };
        let out = shrink(&img, (1, 1));
        assert_eq!(out.pixels, vec![127, 127, 127, 255]);
    }
}
