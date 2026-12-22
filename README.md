# wallstrip

A fast wallpaper picker for Wayland. Press a key and a strip of slanted cards
unfolds across the screen, with the focused wallpaper shown full-screen behind it.
Scroll, click, done.

![wallstrip: a strip of slanted wallpaper cards over a full-screen preview of the focused one](docs/screenshot.jpg)

- **Fast to open**: the first frame is on screen in about 10–20 ms on a 2015 laptop CPU.
  No GTK, no Qt, no GPU context, no keymap compilation.
- **Live preview**: the focused wallpaper fills the screen behind the strip and
  cross-fades as you scroll. It also hides your windows while you choose.
- **Endless strip**: scrolling wraps around: after the last wallpaper comes the first.
- **Instant apply**: the wallpaper daemon gets a ready screen-size copy, so its transition
  starts at once, growing from the card you clicked.
- **Themeable**: accent, background and foreground colors, from the config or from a
  shell file of `ACCENT=` `BG=` `FG=` values that your theme script already writes.

## Requirements

- A Wayland compositor with `wlr-layer-shell` (Hyprland, Sway, river, niri, labwc, …).
- A wallpaper daemon to set the image. The default command uses
  [awww](https://codeberg.org/LGFae/awww) (formerly swww); any command works, see `command` below.
- Rust 1.85 or newer to build.

## Build and install

```sh
cargo build --release
install -Dm755 target/release/wallstrip ~/.local/bin/wallstrip
```

`.cargo/config.toml` builds for the CPU of the machine that compiles
(`target-cpu=native`): the pixel loops then use its vector instructions.
To build a binary for other machines, remove that file or override it:
`RUSTFLAGS="-C target-cpu=x86-64-v2" cargo build --release`.

## Use

```sh
wallstrip          # open; running it again while it is open closes it
wallstrip --warm   # make all missing thumbnails and previews now, without the UI
```

| Key / action | Does |
|---|---|
| `←` `→`, `h` `l`, `↑` `↓`, `j` `k`, `Tab`, mouse wheel | previous / next |
| touchpad swipe | the strip follows your fingers |
| `PgUp` `PgDn` | five at a time |
| `Home` `End` | first / last |
| `Enter`, `Space`, click a card | set that wallpaper |
| `Esc`, `q`, right click, click outside the cards | close |

Keys are read by their physical position, so they work in any keyboard layout.
A small dot marks the wallpaper that is set now.

### Hyprland

Bind a key and turn off the compositor's own layer animation (wallstrip animates itself):

```lua
-- hyprland.lua
hl.bind(mainMod .. " + W", hl.dsp.exec_cmd("wallstrip"))
hl.layer_rule({ name = "wallstrip", match = { namespace = "wallstrip" }, no_anim = true })
```

```ini
# hyprland.conf
bind = $mainMod, W, exec, wallstrip
layerrule = noanim, wallstrip
```

Avoid `blur` on this layer: the whole screen would be re-blurred on every frame.

### App launchers

To find it as "Change Wallpaper" in rofi, wofi, fuzzel and the like, save this as
`~/.local/share/applications/wallstrip.desktop`:

```ini
[Desktop Entry]
Type=Application
Name=Change Wallpaper
Keywords=wallpaper;background;wallstrip;
Exec=wallstrip
Icon=preferences-desktop-wallpaper
Terminal=false
```

## Configuration

`~/.config/wallstrip/config` is created with defaults on first run.
Lines are `key = value`; `#` starts a comment.

| Key | Default | Meaning |
|---|---|---|
| `folder` | `~/Pictures/Wallpapers` | where the wallpapers are |
| `depth` | `1` | levels of subfolders to include (0 = only the folder) |
| `card_height` | `300` | card height in pixels; the focused card is 10% taller |
| `gap` | `10` | space between cards |
| `slant` | `0.3` | top edge shift as a share of the card height (0 = upright) |
| `focus_share` | `0.4` | share of the strip taken by the focused card |
| `margin` | `-0.07` | side margin as a share of the screen width; negative runs the cards off screen |
| `position` | `center` | `top`, `center` or `bottom` |
| `dim` | `0` | dark veil over the preview, 0..1 |
| `theme_file` | — | shell file with `ACCENT=` `BG=` `FG=` hex colors |
| `accent` `bg` `fg` | — | hex colors; these win over `theme_file` |
| `command` | `awww img {path} …` | command that sets the wallpaper (see below) |
| `waypaper_sync` | `false` | also write the choice to `~/.config/waypaper/config.ini`, so `waypaper --restore` keeps it |
| `post_command` | — | run through `sh -c` after applying, with `$WALLPAPER` set to the original file |

`command` is split on spaces; these tokens are replaced:
`{path}` the image, `{x}` `{y}` the centre of the chosen card in pixels, with `y` counted
from the bottom of the screen (what `awww --transition-pos` expects).
`{path}` is a screen-size JPEG copy from the cache when one exists, else the original file.

Images: JPEG, PNG, WebP, GIF (first frame), BMP. Hidden files and folders are skipped.
The current wallpaper is read from awww's (or swww's) cache.

## How it is fast

- **Software rendering into shared memory.** Every pixel is written straight into the
  Wayland buffer, in the buffer's own byte order: no copy and no conversion pass.
  Cards are drawn by a small scanline rasterizer: each row copies a run of thumbnail
  pixels, and only the slanted edge pixels are blended.
- **Only what changes is repainted.** A normal frame touches only the rows of the strip.
  The whole screen is repainted only while the background cross-fades.
- **Caches that need no decoding.** Thumbnails are stored as raw pixels and memory-mapped.
  Previews are screen-size JPEGs that decode in a few milliseconds. The current
  wallpaper's preview is also kept as raw pixels, read while the Wayland connection
  starts. Missing ones are made by low-priority background threads.
  Caches live in `~/.cache/wallstrip`.
- **Little startup work.** No toolkit, no keymap: key codes are read raw. The shared
  memory buffer is touched in the background before the first frame needs it.

Run with `WALLSTRIP_DEBUG=1` to print startup and per-frame timings to stderr.

## Limits

- One output: the strip opens on the output the compositor chooses. HiDPI scaling is
  not handled yet (the buffer is drawn at scale 1).
- Thumbnails and previews are cropped to the screen's aspect ratio, like
  `awww --resize crop`.

## License

[MIT](LICENSE)
