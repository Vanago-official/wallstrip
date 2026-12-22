//! Config: a tiny `key = value` file, plus an optional shell-style colors file.

use std::{
    env, fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq)]
pub enum Position {
    Top,
    Center,
    Bottom,
}

pub struct Config {
    pub folder: PathBuf,
    /// How many levels of subfolders to include (0 = only the folder itself).
    pub depth: u32,
    pub card_height: u32,
    pub gap: u32,
    /// Horizontal shift of a card's top edge, as a share of its height.
    pub slant: f32,
    /// Share of the strip's width taken by the focused card (0..1).
    pub focus_share: f32,
    /// Empty margin at each screen side, as a share of the screen width.
    pub margin: f32,
    pub position: Position,
    /// Opacity of the black veil over the screen.
    pub dim: f32,
    pub accent: [u8; 3],
    pub bg: [u8; 3],
    pub fg: [u8; 3],
    /// Command run to set the wallpaper. Tokens: {path}, {x}, {y} (y counted from the bottom).
    pub command: String,
    /// Optional `sh -c` command run after applying, with $WALLPAPER set.
    pub post_command: String,
    /// Keep waypaper's config.ini in step, so `waypaper --restore` keeps the choice.
    pub waypaper_sync: bool,
}

pub const DEFAULT: &str = r#"# wallstrip config. Lines are `key = value`; # starts a comment.

# Folder with wallpapers and how many levels of subfolders to include.
folder = ~/Pictures/Wallpapers
depth = 1

# Look. Sizes are logical pixels.
card_height = 300
gap = 10
slant = 0.3              # top edge shift, share of the card height (0 = upright)
focus_share = 0.4        # share of the strip taken by the focused card
margin = -0.07           # side margin, share of the screen width (negative: cards run off screen)
position = center        # top | center | bottom
dim = 0                  # dark veil over the screen, 0..1

# Colors: a shell file with ACCENT= BG= FG= hex values, and/or explicit values.
# Explicit values win over the file.
# theme_file = ~/.config/theme/colors.sh
# accent = f363a6
# bg = 1a2038
# fg = cfeaf6

# How to set the wallpaper. {path} = image, {x} {y} = card centre (y from the bottom).
command = awww img {path} --transition-type grow --transition-pos {x},{y} --transition-duration 0.7 --transition-fps 60 --transition-step 90

# Update ~/.config/waypaper/config.ini so `waypaper --restore` keeps the choice.
waypaper_sync = false

# Run after applying, through sh -c, with $WALLPAPER set.
# post_command = notify-send "Wallpaper" "$WALLPAPER"
"#;

impl Default for Config {
    fn default() -> Self {
        Config {
            folder: home().join("Pictures/Wallpapers"),
            depth: 1,
            card_height: 300,
            gap: 10,
            slant: 0.3,
            focus_share: 0.4,
            margin: -0.07,
            position: Position::Center,
            dim: 0.0,
            accent: [0x89, 0xb4, 0xfa],
            bg: [0x1e, 0x1e, 0x2e],
            fg: [0xcd, 0xd6, 0xf4],
            command: "awww img {path} --transition-type grow --transition-pos {x},{y} \
                      --transition-duration 0.7 --transition-fps 60 --transition-step 90"
                .into(),
            post_command: String::new(),
            waypaper_sync: false,
        }
    }
}

pub fn home() -> PathBuf {
    env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    match env::var_os(var) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(fallback),
    }
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("wallstrip")
}

pub fn cache_root() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache")
}

pub fn expand(s: &str) -> PathBuf {
    match s.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if s == "~" => home(),
        None => PathBuf::from(s),
    }
}

fn hex(s: &str) -> Option<[u8; 3]> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(s, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

/// `key = value` pairs; quotes around the value are dropped, `#` comments ignored.
fn pairs(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines().filter_map(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (k, v) = line.split_once('=')?;
        let mut v = v.trim();
        if v.len() >= 2
            && ((v.starts_with('"') && v.ends_with('"'))
                || (v.starts_with('\'') && v.ends_with('\'')))
        {
            v = &v[1..v.len() - 1];
        } else if let Some(i) = v.find(" #") {
            v = v[..i].trim_end();
        }
        Some((k.trim(), v))
    })
}

fn num<T: std::str::FromStr>(v: &str, k: &str, slot: &mut T) {
    match v.parse() {
        Ok(x) => *slot = x,
        Err(_) => eprintln!("wallstrip: bad value for {k}: {v}"),
    }
}

impl Config {
    pub fn path() -> PathBuf {
        config_dir().join("config")
    }

    pub fn load() -> Config {
        let path = Self::path();
        let text = fs::read_to_string(&path).unwrap_or_else(|_| {
            let _ = fs::create_dir_all(config_dir());
            let _ = fs::write(&path, DEFAULT);
            DEFAULT.to_string()
        });
        let mut c = Config::default();
        let (mut theme, mut accent, mut bg, mut fg) = (None, None, None, None);
        for (k, v) in pairs(&text) {
            match k {
                "folder" => c.folder = expand(v),
                "depth" => num(v, k, &mut c.depth),
                "card_height" => num(v, k, &mut c.card_height),
                "gap" => num(v, k, &mut c.gap),
                "slant" => num(v, k, &mut c.slant),
                "focus_share" => num(v, k, &mut c.focus_share),
                "margin" => num(v, k, &mut c.margin),
                "dim" => num(v, k, &mut c.dim),
                "position" => {
                    c.position = match v {
                        "top" => Position::Top,
                        "bottom" => Position::Bottom,
                        _ => Position::Center,
                    }
                }
                "theme_file" => theme = Some(expand(v)),
                "accent" => accent = hex(v),
                "bg" => bg = hex(v),
                "fg" => fg = hex(v),
                "command" => c.command = v.to_string(),
                "post_command" => c.post_command = v.to_string(),
                "waypaper_sync" => c.waypaper_sync = matches!(v, "true" | "yes" | "1"),
                _ => eprintln!("wallstrip: unknown key {k}"),
            }
        }
        if let Some(t) = theme {
            read_theme(&t, &mut accent, &mut bg, &mut fg);
        }
        c.accent = accent.unwrap_or(c.accent);
        c.bg = bg.unwrap_or(c.bg);
        c.fg = fg.unwrap_or(c.fg);
        c.card_height = c.card_height.clamp(40, 1000);
        c.gap = c.gap.min(400);
        c.slant = c.slant.clamp(-2.0, 2.0);
        c.focus_share = c.focus_share.clamp(0.1, 0.9);
        c.margin = c.margin.clamp(-0.5, 0.3);
        c.dim = c.dim.clamp(0.0, 1.0);
        c
    }
}

/// Fill colors that are still unset from a file of `export ACCENT="f363a6"` lines.
fn read_theme(path: &Path, a: &mut Option<[u8; 3]>, b: &mut Option<[u8; 3]>, f: &mut Option<[u8; 3]>) {
    let Ok(text) = fs::read_to_string(path) else {
        eprintln!("wallstrip: cannot read theme_file {}", path.display());
        return;
    };
    for (k, v) in pairs(&text) {
        let slot = match k.strip_prefix("export ").unwrap_or(k).trim() {
            "ACCENT" => &mut *a,
            "BG" => &mut *b,
            "FG" => &mut *f,
            _ => continue,
        };
        if slot.is_none() {
            *slot = hex(v);
        }
    }
}
