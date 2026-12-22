//! Full-screen preview of the focused wallpaper, shown behind the strip.
//!
//! Previews are cached as screen-size JPEGs (small, ~10 ms to decode). One background
//! thread makes them; it only ever works on the newest request, so scrolling fast
//! through many wallpapers never builds a queue.

use std::{
    fs,
    io::BufWriter,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    thread,
};

use image::{codecs::jpeg::JpegEncoder, ExtendedColorType};

use crate::thumbs::{cover, Pixels};

const VERSION: u32 = 2;

#[derive(Clone)]
pub struct Request {
    pub idx: usize,
    pub path: PathBuf,
    pub key: u64,
    /// Keys of the neighbours: their cached files are read ahead into the page cache.
    pub ahead: Vec<u64>,
}

pub struct Previewer {
    slot: Arc<(Mutex<Option<Request>>, Condvar)>,
}

pub fn dir(w: u32, h: u32) -> PathBuf {
    crate::config::cache_root().join("wallstrip").join(format!("p{VERSION}-{w}x{h}"))
}

impl Previewer {
    /// `done` gets (index, opaque premultiplied BGRA pixels with `dim` applied).
    pub fn start<F>(w: u32, h: u32, dim: f32, done: F) -> Previewer
    where
        F: Fn(usize, Vec<u32>) -> bool + Send + 'static,
    {
        let slot: Arc<(Mutex<Option<Request>>, Condvar)> = Arc::default();
        let s = slot.clone();
        let dir = dir(w, h);
        let _ = fs::create_dir_all(&dir);
        thread::spawn(move || {
            unsafe { libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as _, 5) };
            loop {
                let req = {
                    let mut g = s.0.lock().unwrap();
                    loop {
                        if let Some(r) = g.take() {
                            break r;
                        }
                        g = s.1.wait(g).unwrap();
                    }
                };
                if let Some(px) = load(&dir, &req, w, h, dim)
                    && !done(req.idx, px)
                {
                    break;
                }
                read_ahead(&dir, &req.ahead);
            }
        });
        Previewer { slot }
    }

    /// Replace any waiting request with this one.
    pub fn request(&self, r: Request) {
        *self.slot.0.lock().unwrap() = Some(r);
        self.slot.1.notify_one();
    }
}

/// Opaque BGRA pixels from RGB, darkened by `dim`.
pub fn pixels(rgb: &[u8], dim: f32) -> Vec<u32> {
    let k = ((1.0 - dim) * 256.0) as u32;
    rgb.chunks_exact(3)
        .map(|c| {
            let f = |v: u8| (v as u32 * k) >> 8;
            0xff00_0000 | (f(c[0]) << 16) | (f(c[1]) << 8) | f(c[2])
        })
        .collect()
}

/// Screen size of the newest preview cache, i.e. what the UI used last.
pub fn last_size() -> Option<(u32, u32)> {
    let root = crate::config::cache_root().join("wallstrip");
    let prefix = format!("p{VERSION}-");
    fs::read_dir(root).ok()?.flatten().find_map(|d| {
        let name = d.file_name().into_string().ok()?;
        let (w, h) = name.strip_prefix(&prefix)?.split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    })
}

/// Start reading these cached previews into the page cache (without waiting), so the
/// next step's preview is a decode only, not a disk read.
pub fn read_ahead(dir: &std::path::Path, keys: &[u64]) {
    use std::os::fd::AsRawFd;
    for &k in keys {
        if let Ok(f) = fs::File::open(file(dir, k)) {
            unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_WILLNEED) };
        }
    }
}

pub fn file(dir: &std::path::Path, key: u64) -> PathBuf {
    dir.join(format!("{key:016x}.jpg"))
}

/// The current wallpaper's preview as raw pixels: read in a few ms at startup.
fn raw_file(w: u32, h: u32) -> PathBuf {
    crate::config::cache_root().join("wallstrip").join(format!("current-{w}x{h}.bgra"))
}

/// Raw preview of the wallpaper with this key, if it is the one saved last.
pub fn load_raw(key: u64, w: u32, h: u32) -> Option<Pixels> {
    let px = Pixels::map(&raw_file(w, h), 8, (w * h) as usize)?;
    // The 8-byte key sits just before the pixels.
    let Pixels::Map { base, .. } = px else { return None };
    let head = unsafe { std::ptr::read_unaligned(base.cast::<u64>()) };
    (u64::from_le(head) == key).then_some(px)
}

/// Save the raw preview of the wallpaper with this key (written whole, then renamed).
pub fn save_raw(key: u64, w: u32, h: u32, px: &[u32]) {
    use std::io::Write;
    let file = raw_file(w, h);
    let tmp = file.with_extension("tmp");
    let bytes = unsafe { std::slice::from_raw_parts(px.as_ptr().cast::<u8>(), px.len() * 4) };
    let ok = fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(&key.to_le_bytes()).and_then(|_| f.write_all(bytes)))
        .is_ok();
    if ok {
        let _ = fs::rename(&tmp, &file);
    }
}

/// Pixels of a cached preview, if there is one of this size: decoded straight to
/// opaque BGRA (no RGB pass, no conversion), darkened by `dim`.
pub fn cached(dir: &std::path::Path, key: u64, w: u32, h: u32, dim: f32) -> Option<Vec<u32>> {
    use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
    let data = fs::read(file(dir, key)).ok()?;
    let opts = DecoderOptions::default()
        .set_strict_mode(false)
        .set_max_width(usize::MAX)
        .set_max_height(usize::MAX)
        .jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut dec = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(&data[..]), opts);
    dec.decode_headers().ok()?;
    if dec.dimensions()? != (w as usize, h as usize) {
        return None;
    }
    let mut px = vec![0u32; (w * h) as usize];
    // u32 has no invalid bit patterns; BGRA bytes are little-endian ARGB8888.
    let bytes = unsafe { std::slice::from_raw_parts_mut(px.as_mut_ptr().cast::<u8>(), px.len() * 4) };
    dec.decode_into(bytes).ok()?;
    let k = ((1.0 - dim) * 256.0) as u32;
    if k < 256 {
        for p in &mut px {
            let f = |v: u32| ((((*p >> v) & 0xff) * k) >> 8) << v;
            *p = 0xff00_0000 | f(16) | f(8) | f(0);
        }
    }
    Some(px)
}

/// Pixels of the screen-size preview, from the cache or made now.
pub fn load(dir: &std::path::Path, req: &Request, w: u32, h: u32, dim: f32) -> Option<Vec<u32>> {
    cached(dir, req.key, w, h, dim).or_else(|| Some(pixels(&make(dir, req, w, h)?, dim)))
}

/// Make and cache the screen-size preview; returns its RGB pixels.
pub fn make(dir: &std::path::Path, req: &Request, w: u32, h: u32) -> Option<Vec<u8>> {
    let file = file(dir, req.key);
    // cover() gives premultiplied BGRA; previews are opaque, so just reorder.
    let bgra = cover(&req.path, w, h)?;
    let rgb: Vec<u8> = bgra.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
    let tmp = dir.join(format!("{:016x}.{}.tmp", req.key, std::process::id()));
    if let Ok(f) = fs::File::create(&tmp) {
        let ok = JpegEncoder::new_with_quality(BufWriter::new(f), 95)
            .encode(&rgb, w, h, ExtendedColorType::Rgb8)
            .is_ok();
        if ok {
            let _ = fs::rename(&tmp, &file);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
    Some(rgb)
}
