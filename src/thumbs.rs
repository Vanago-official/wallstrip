//! Thumbnails: raw premultiplied BGRA files in the cache, made once per image and size.
//!
//! A cached thumbnail is read straight into the pixel buffer the cards are drawn from, with
//! no decoding at all. Missing ones are made by background threads at low priority.

use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
};

use fast_image_resize as fr;
use image::DynamicImage;

/// Premultiplied BGRA pixels: made in memory, or a read-only map of a cache file.
///
/// A mapped cache file costs no copy and no fresh memory: the pages are the page
/// cache's own, and they are all mapped in up front (no faults while painting).
/// Cache files are only ever replaced by rename or removed, never rewritten in place,
/// so a mapping stays valid for as long as it lives.
pub enum Pixels {
    Heap(Vec<u32>),
    Map { base: *mut libc::c_void, size: usize, px: *const u32, len: usize },
}

// SAFETY: the mapping is private, read-only and owned by this value.
unsafe impl Send for Pixels {}
unsafe impl Sync for Pixels {}

impl Pixels {
    /// Map `len` pixels at byte `offset` (a multiple of 4) of `path`, if the file is
    /// exactly that long.
    pub fn map(path: &Path, offset: usize, len: usize) -> Option<Pixels> {
        use std::os::fd::AsRawFd;
        let f = fs::File::open(path).ok()?;
        let size = offset + len * 4;
        if f.metadata().ok()?.len() != size as u64 || len == 0 {
            return None;
        }
        // SAFETY: a fresh private read-only mapping of the whole file.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ,
                libc::MAP_PRIVATE | libc::MAP_POPULATE,
                f.as_raw_fd(),
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return None;
        }
        let px = unsafe { base.cast::<u8>().add(offset).cast::<u32>() };
        Some(Pixels::Map { base, size, px, len })
    }
}

impl From<Vec<u32>> for Pixels {
    fn from(v: Vec<u32>) -> Pixels {
        Pixels::Heap(v)
    }
}

impl std::ops::Deref for Pixels {
    type Target = [u32];
    fn deref(&self) -> &[u32] {
        match self {
            Pixels::Heap(v) => v,
            // SAFETY: the mapping holds `len` aligned pixels and lives as long as self;
            // u32 has no invalid bit patterns, and the file holds little-endian BGRA.
            Pixels::Map { px, len, .. } => unsafe { std::slice::from_raw_parts(*px, *len) },
        }
    }
}

impl Drop for Pixels {
    fn drop(&mut self) {
        if let Pixels::Map { base, size, .. } = *self {
            unsafe { libc::munmap(base, size) };
        }
    }
}

/// Bump when the file layout or the look of thumbnails changes.
const VERSION: u32 = 3;

#[derive(Clone)]
pub struct Job {
    pub idx: usize,
    pub path: PathBuf,
    pub key: u64,
}

/// Size of the cached pictures: every card shows a window into one of these.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Spec {
    pub w: u32,
    pub h: u32,
}

impl Spec {
    pub fn bytes(&self) -> usize {
        (self.w * self.h * 4) as usize
    }

    fn name(&self) -> String {
        format!("v{VERSION}-{}x{}", self.w, self.h)
    }

    fn parse(name: &str) -> Option<Spec> {
        let (w, h) = name.strip_prefix(&format!("v{VERSION}-"))?.split_once('x')?;
        Some(Spec { w: w.parse().ok()?, h: h.parse().ok()? })
    }
}

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    dir: PathBuf,
    pub spec: Spec,
}

impl Store {
    pub fn new(spec: Spec) -> Store {
        let root = crate::config::cache_root().join("wallstrip");
        let dir = root.join(spec.name());
        let _ = fs::create_dir_all(&dir);
        Store { root, dir, spec }
    }

    /// The spec of the newest cache folder, i.e. what the UI used last.
    pub fn last_spec() -> Option<Spec> {
        let root = crate::config::cache_root().join("wallstrip");
        fs::read_dir(root)
            .ok()?
            .flatten()
            .filter_map(|d| {
                let spec = Spec::parse(&d.file_name().into_string().ok()?)?;
                Some((d.metadata().ok()?.modified().ok()?, spec))
            })
            .max_by_key(|(t, _)| *t)
            .map(|(_, s)| s)
    }

    fn file(&self, key: u64) -> PathBuf {
        self.dir.join(format!("{key:016x}"))
    }

    pub fn has(&self, key: u64) -> bool {
        self.file(key).exists()
    }

    /// Map a cached thumbnail straight in as pixels: no conversion, no copy.
    pub fn load(&self, key: u64) -> Option<Pixels> {
        Pixels::map(&self.file(key), 0, self.spec.bytes() / 4)
    }

    /// Remove other sizes (after a config change): they are dead weight.
    pub fn prune_other_specs(&self) {
        let Ok(rd) = fs::read_dir(&self.root) else { return };
        for d in rd.flatten() {
            let thumbs = d.file_name().to_string_lossy().starts_with('v');
            if thumbs && d.path() != self.dir {
                let _ = fs::remove_dir_all(d.path());
            }
        }
    }

    pub fn load_or_make(&self, job: &Job) -> Option<Pixels> {
        if let Some(d) = self.load(job.key) {
            return Some(d);
        }
        let data = make(&job.path, self.spec)?;
        // Write then rename: a reader never sees half a file.
        let tmp = self.dir.join(format!("{:016x}.{}.tmp", job.key, std::process::id()));
        if fs::write(&tmp, &data).is_ok() {
            let _ = fs::rename(&tmp, self.file(job.key));
        }
        let px: Vec<u32> = data.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        Some(px.into())
    }

    /// Remove thumbnails of images that are gone or changed.
    pub fn prune(&self, keep: &[u64]) {
        let keep: std::collections::HashSet<String> =
            keep.iter().map(|k| format!("{k:016x}")).collect();
        let Ok(rd) = fs::read_dir(&self.dir) else { return };
        for f in rd.flatten() {
            if !keep.contains(f.file_name().to_string_lossy().as_ref()) {
                let _ = fs::remove_file(f.path());
            }
        }
    }
}

/// Run `jobs` in order on `threads` low-priority threads; `done` gets each result.
pub fn run<F>(store: Store, jobs: Vec<Job>, threads: usize, done: F) -> Vec<thread::JoinHandle<()>>
where
    F: Fn(usize, Option<Pixels>) -> bool + Send + Sync + 'static,
{
    let queue = Arc::new(Mutex::new(VecDeque::from(jobs)));
    let done = Arc::new(done);
    (0..threads)
        .map(|_| {
            let (queue, done, store) = (queue.clone(), done.clone(), store.clone());
            thread::spawn(move || {
                // Stay out of the way of the UI thread and the rest of the desktop.
                unsafe { libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as _, 10) };
                loop {
                    let Some(job) = queue.lock().unwrap().pop_front() else { break };
                    let t = std::time::Instant::now();
                    let data = store.load_or_make(&job);
                    if crate::debug() {
                        eprintln!("wallstrip: thumb {:?} {}", t.elapsed(), job.path.display());
                    }
                    if !done(job.idx, data) {
                        break;
                    }
                }
            })
        })
        .collect()
}

fn make(path: &Path, spec: Spec) -> Option<Vec<u8>> {
    cover(path, spec.w, spec.h)
}

/// Decode and cover-crop to w×h, as premultiplied BGRA.
pub fn cover(path: &Path, w: u32, h: u32) -> Option<Vec<u8>> {
    let mut reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    reader.no_limits();
    let img = reader.decode().ok()?;
    let (sw, sh) = (img.width(), img.height());
    if sw == 0 || sh == 0 {
        return None;
    }
    let s = (w as f64 / sw as f64).max(h as f64 / sh as f64);
    let (cw, ch) = (w as f64 / s, h as f64 / s);
    let opts = fr::ResizeOptions::new()
        .crop((sw as f64 - cw) / 2.0, (sh as f64 - ch) / 2.0, cw, ch)
        .resize_alg(fr::ResizeAlg::SuperSampling(fr::FilterType::CatmullRom, 2));
    let mut resizer = fr::Resizer::new();
    let mut out = vec![0u8; (w * h * 4) as usize];
    match img {
        // Most wallpapers: resize as RGB, never expand the full-size image to RGBA.
        DynamicImage::ImageRgb8(buf) => {
            let src = fr::images::ImageRef::new(sw, sh, buf.as_raw(), fr::PixelType::U8x3).ok()?;
            let mut dst = fr::images::Image::new(w, h, fr::PixelType::U8x3);
            resizer.resize(&src, &mut dst, &opts).ok()?;
            for (o, i) in out.chunks_exact_mut(4).zip(dst.buffer().chunks_exact(3)) {
                o.copy_from_slice(&[i[2], i[1], i[0], 255]);
            }
        }
        other => {
            let buf = other.into_rgba8();
            let src = fr::images::ImageRef::new(sw, sh, buf.as_raw(), fr::PixelType::U8x4).ok()?;
            let mut dst = fr::images::Image::new(w, h, fr::PixelType::U8x4);
            resizer.resize(&src, &mut dst, &opts.use_alpha(true)).ok()?;
            for (o, i) in out.chunks_exact_mut(4).zip(dst.buffer().chunks_exact(4)) {
                let a = i[3] as u32;
                let m = |c: u8| ((c as u32 * a + 127) / 255) as u8;
                o.copy_from_slice(&[m(i[2]), m(i[1]), m(i[0]), i[3]]);
            }
        }
    }
    Some(out)
}
