//! The wallpaper list, the current wallpaper and applying a new one.

use std::{
    cmp::Ordering,
    ffi::OsString,
    fs,
    hash::Hasher,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::UNIX_EPOCH,
};

use crate::config::{cache_root, home, Config};

const EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp"];

pub struct Entry {
    pub path: PathBuf,
    /// Hash of path, size and mtime: names the cached thumbnail.
    pub key: u64,
}

/// FNV-1a: tiny, fast, stable across builds (std's hasher is not).
pub struct Fnv(u64);

impl Fnv {
    pub fn new() -> Self {
        Fnv(0xcbf29ce484222325)
    }
}

impl Hasher for Fnv {
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 ^ *b as u64).wrapping_mul(0x100000001b3);
        }
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

pub fn scan(folder: &Path, depth: u32) -> Vec<Entry> {
    let mut found: Vec<(String, Entry)> = Vec::with_capacity(256);
    walk(folder, depth, &mut found);
    found.sort_unstable_by(|a, b| natural_cmp(&a.0, &b.0));
    found.into_iter().map(|(_, e)| e).collect()
}

fn walk(dir: &Path, depth: u32, out: &mut Vec<(String, Entry)>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for de in rd.flatten() {
        let name = de.file_name();
        if name.as_bytes().first() == Some(&b'.') {
            continue;
        }
        let Ok(mut ft) = de.file_type() else { continue };
        let path = de.path();
        let meta = if ft.is_symlink() {
            let Ok(m) = fs::metadata(&path) else { continue };
            ft = m.file_type();
            Some(m)
        } else {
            None
        };
        if ft.is_dir() {
            if depth > 0 {
                walk(&path, depth - 1, out);
            }
            continue;
        }
        let ok = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| EXTENSIONS.iter().any(|x| e.eq_ignore_ascii_case(x)));
        if !ok || !ft.is_file() {
            continue;
        }
        let Some(m) = meta.or_else(|| de.metadata().ok()) else { continue };
        let mtime = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        let mut h = Fnv::new();
        h.write(path.as_os_str().as_bytes());
        h.write_u64(m.len());
        h.write_u128(mtime.map_or(0, |d| d.as_nanos()));
        let sort = path.to_string_lossy().to_lowercase();
        out.push((sort, Entry { path, key: h.finish() }));
    }
}

/// "bg_2" before "bg_10".
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (si, sj) = (i, j);
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let x = trim_zeros(&a[si..i]);
            let y = trim_zeros(&b[sj..j]);
            match x.len().cmp(&y.len()).then_with(|| x.cmp(y)) {
                Ordering::Equal => {}
                o => return o,
            }
        } else {
            match a[i].cmp(&b[j]) {
                Ordering::Equal => {}
                o => return o,
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j))
}

fn trim_zeros(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|c| **c == b'0').count();
    &s[n.min(s.len().saturating_sub(1))..]
}

/// The image awww (or swww) shows now: the last NUL-separated field of its newest cache file.
pub fn current_wallpaper() -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for daemon in ["awww", "swww"] {
        let Ok(versions) = fs::read_dir(cache_root().join(daemon)) else { continue };
        for v in versions.flatten() {
            let Ok(files) = fs::read_dir(v.path()) else { continue };
            for f in files.flatten() {
                let Ok(t) = f.metadata().and_then(|m| m.modified()) else { continue };
                if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                    best = Some((t, f.path()));
                }
            }
        }
    }
    let data = fs::read(best?.1).ok()?;
    let last = data.split(|b| *b == 0).rfind(|s| !s.is_empty())?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(last)))
}

/// Set the wallpaper without waiting for anything: the children outlive us.
/// `show` is what the daemon gets (a ready screen-size copy when there is one, so the
/// transition starts at once); `path` is the original, for waypaper and post_command.
pub fn apply(cfg: &Config, path: &Path, show: &Path, x: i32, y: i32) {
    let (xs, ys) = (x.to_string(), y.to_string());
    let args: Vec<OsString> = cfg
        .command
        .split_whitespace()
        .map(|t| {
            if t == "{path}" {
                show.as_os_str().to_owned()
            } else {
                t.replace("{path}", &show.to_string_lossy())
                    .replace("{x}", &xs)
                    .replace("{y}", &ys)
                    .into()
            }
        })
        .collect();
    if let Some((prog, rest)) = args.split_first() {
        let r = Command::new(prog)
            .args(rest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn();
        if let Err(e) = r {
            eprintln!("wallstrip: cannot run {}: {e}", prog.to_string_lossy());
        }
    }
    if cfg.waypaper_sync {
        sync_waypaper(path);
    }
    if !cfg.post_command.is_empty() {
        let _ = Command::new("sh")
            .arg("-c")
            .arg(&cfg.post_command)
            .env("WALLPAPER", path)
            .stdin(Stdio::null())
            .spawn();
    }
}

fn sync_waypaper(path: &Path) {
    let ini = crate::config::expand("~/.config/waypaper/config.ini");
    let Ok(text) = fs::read_to_string(&ini) else { return };
    let shown = match path.strip_prefix(home()) {
        Ok(rel) => format!("~/{}", rel.display()),
        Err(_) => path.display().to_string(),
    };
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.lines() {
        let key = line.split('=').next().unwrap_or("").trim();
        if key == "wallpaper" {
            out.push_str("wallpaper = ");
            out.push_str(&shown);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    let tmp = ini.with_extension("ini.wallstrip");
    if fs::write(&tmp, out).is_ok() {
        let _ = fs::rename(&tmp, &ini);
    }
}
