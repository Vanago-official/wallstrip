//! wallstrip: a fast wallpaper strip for Wayland (layer shell, software rendered).

mod config;
mod library;
mod preview;
mod thumbs;
mod ui;

use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::fd::AsRawFd,
    path::PathBuf,
    time::Instant,
};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_registry,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            channel::{self, Sender},
            timer::{TimeoutAction, Timer},
            EventLoop, LoopHandle,
        },
        calloop_wayland_source::WaylandSource,
        client::{
            globals::registry_queue_init,
            protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
            Connection, QueueHandle, WEnum,
        },
        protocols::wp::cursor_shape::v1::client::{
            wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
        },
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        pointer::{
            cursor_shape::CursorShapeManager, PointerEvent, PointerEventKind, PointerHandler,
        },
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{
        slot::{Buffer, SlotPool},
        Shm, ShmHandler,
    },
};

use config::Config;
use thumbs::{Job, Store};
use ui::Ui;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

// evdev key codes (linux/input-event-codes.h).
const KEY_ESC: u32 = 1;
const KEY_TAB: u32 = 15;
const KEY_Q: u32 = 16;
const KEY_ENTER: u32 = 28;
const KEY_J: u32 = 36;
const KEY_K: u32 = 37;
const KEY_H: u32 = 35;
const KEY_L: u32 = 38;
const KEY_SPACE: u32 = 57;
const KEY_KPENTER: u32 = 96;
const KEY_HOME: u32 = 102;
const KEY_UP: u32 = 103;
const KEY_PAGEUP: u32 = 104;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_END: u32 = 107;
const KEY_DOWN: u32 = 108;
const KEY_PAGEDOWN: u32 = 109;

/// User data of our wl_keyboard: raw key events, no xkb.
struct Keyboard;

impl smithay_client_toolkit::dispatch2::Dispatch2<wl_keyboard::WlKeyboard, App> for Keyboard {
    fn event(
        &self,
        app: &mut App,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        use wl_keyboard::{Event, KeyState};
        match event {
            Event::Key { key, state: WEnum::Value(KeyState::Pressed), .. } => app.key_press(key),
            Event::Key { .. } | Event::Leave { .. } => app.repeat_gen += 1,
            Event::RepeatInfo { rate, delay } => app.repeat_info = (rate, delay),
            Event::Enter { .. } if debug() => {
                eprintln!("wallstrip: kb enter at {:?}", START.get().map(|t| t.elapsed()));
            }
            _ => {} // the keymap fd is dropped unread
        }
    }
}

struct Buf {
    buffer: Buffer,
    /// Background version this buffer holds outside the strip (None: needs a full paint).
    /// Outside the strip nothing changes until the background does.
    version: Option<u64>,
}

struct App {
    registry: RegistryState,
    seat: SeatState,
    outputs: OutputState,
    shm: Shm,
    layer: LayerSurface,
    pool: SlotPool,
    bufs: Vec<Buf>,
    cursor_shape: Option<CursorShapeManager>,
    pointer: Option<wl_pointer::WlPointer>,
    shape_device: Option<WpCursorShapeDeviceV1>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// Compositor key repeat: (rate per second, delay ms).
    repeat_info: (i32, i32),
    /// Bumped on every press and release: a stale repeat timer sees it changed and stops.
    repeat_gen: u64,
    handle: LoopHandle<'static, App>,
    qh: QueueHandle<App>,
    thumb_tx: Option<Sender<(usize, Option<thumbs::Pixels>)>>,
    preview: Option<preview::Previewer>,
    /// Current wallpaper's preview, decoding since startup: (card, size, thread).
    early: Option<(usize, (u32, u32), std::thread::JoinHandle<Option<thumbs::Pixels>>)>,
    /// Card whose preview was asked for last, and the latest previews (newest last).
    preview_asked: Option<usize>,
    previews: Vec<(usize, ui::Background)>,

    ui: Ui,
    width: u32,
    height: u32,
    configured: bool,
    frame_pending: bool,
    dirty: bool,
    animating: bool,
    shown: bool,
    wheel: i32,
    exit: bool,
}

static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

pub fn debug() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WALLSTRIP_DEBUG").is_some())
}

fn quit(app: &mut App, why: &str) {
    if debug() {
        eprintln!("wallstrip: exit: {why}");
    }
    // Fold and fade out first; draw() exits when that is done.
    app.ui.close();
    app.redraw();
}

fn main() {
    let t0 = *START.get_or_init(Instant::now);
    match std::env::args().nth(1).as_deref() {
        None => {}
        Some("--warm") => return warm(),
        Some(_) => {
            println!(
                "wallstrip: wallpaper strip\n\n  wallstrip          open (again: close)\n  \
                 wallstrip --warm   make missing thumbnails now, without the UI\n\nconfig: {}",
                Config::path().display()
            );
            return;
        }
    }
    let _lock = single_instance();
    let cfg = Config::load();
    let entries = library::scan(&cfg.folder, cfg.depth);
    if entries.is_empty() {
        eprintln!(
            "wallstrip: no images in {} (set `folder` in {})",
            cfg.folder.display(),
            Config::path().display()
        );
    }
    // The daemon may show our screen-size copy: map it back by its key.
    let current = library::current_wallpaper().and_then(|p| {
        let key = p
            .file_stem()
            .filter(|_| p.extension().is_some_and(|x| x == "jpg"))
            .and_then(|s| u64::from_str_radix(&s.to_string_lossy(), 16).ok());
        entries.iter().position(|e| e.path == p || Some(e.key) == key)
    });
    // Decode the current wallpaper's preview while Wayland starts: it covers the
    // windows from the first frame on, so no workspace switch is needed.
    let early = current.zip(preview::last_size()).map(|(i, (w, h))| {
        let (key, dim) = (entries[i].key, cfg.dim);
        let t = std::thread::spawn(move || {
            preview::load_raw(key, w, h).or_else(|| {
                let px = preview::cached(&preview::dir(w, h), key, w, h, dim)?;
                preview::save_raw(key, w, h, &px);
                Some(px.into())
            })
        });
        (i, (w, h), t)
    });

    let conn = Connection::connect_to_env().expect("wallstrip: no Wayland display");
    let (globals, queue) = registry_queue_init::<App>(&conn).expect("wallstrip: registry");
    let qh = queue.handle();
    let mut event_loop: EventLoop<App> = EventLoop::try_new().expect("event loop");
    let handle = event_loop.handle();
    WaylandSource::new(conn.clone(), queue).insert(handle.clone()).expect("wayland source");

    let compositor = CompositorState::bind(&globals, &qh).expect("wl_compositor");
    let layer_shell = LayerShell::bind(&globals, &qh).expect("layer shell");
    let shm = Shm::bind(&globals, &qh).expect("wl_shm");

    let surface = compositor.create_surface(&qh);
    let layer =
        layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("wallstrip"), None);
    layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    layer.set_size(0, 0);
    layer.commit();

    let (tx, rx) = channel::channel::<(usize, Option<thumbs::Pixels>)>();
    handle
        .insert_source(rx, |ev, _, app: &mut App| {
            if let channel::Event::Msg((i, Some(data))) = ev {
                app.ui.set_thumb(i, data);
                app.redraw();
            }
        })
        .expect("thumb channel");

    let mut app = App {
        registry: RegistryState::new(&globals),
        seat: SeatState::new(&globals, &qh),
        outputs: OutputState::new(&globals, &qh),
        pool: shm_pool(&shm, preview::last_size().unwrap_or((1366, 768))),
        shm,
        layer,
        bufs: Vec::new(),
        cursor_shape: CursorShapeManager::bind(&globals, &qh).ok(),
        pointer: None,
        shape_device: None,
        keyboard: None,
        repeat_info: (25, 600),
        repeat_gen: 0,
        handle,
        qh: qh.clone(),
        thumb_tx: Some(tx),
        early,
        preview: None,
        preview_asked: None,
        previews: Vec::new(),
        ui: Ui::new(cfg, entries, current),
        width: 0,
        height: 0,
        configured: false,
        frame_pending: false,
        dirty: false,
        animating: false,
        shown: false,
        wheel: 0,
        exit: false,
    };

    if debug() {
        eprintln!("wallstrip: setup {:?}", t0.elapsed());
    }
    while !app.exit {
        event_loop.dispatch(None, &mut app).expect("event loop");
    }
    // Workers may be mid-decode: do not wait for them.
    let _ = conn.flush();
    std::process::exit(0);
}

/// Make every missing thumbnail at the size the UI used last, then exit.
fn warm() {
    let cfg = Config::load();
    let entries = library::scan(&cfg.folder, cfg.depth);
    let Some(spec) = Store::last_spec() else {
        eprintln!("wallstrip: open wallstrip once first, so the card size is known");
        std::process::exit(1);
    };
    let store = Store::new(spec);
    let jobs: Vec<Job> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| !store.has(e.key))
        .map(|(i, e)| Job { idx: i, path: e.path.clone(), key: e.key })
        .collect();
    let total = jobs.len();
    if total == 0 {
        eprintln!("wallstrip: all {} thumbnails are cached", entries.len());
    }
    let done = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get());
    for t in thumbs::run(store.clone(), jobs, threads, move |_, d| {
        let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if d.is_none() {
            eprintln!("wallstrip: cannot decode one image");
        }
        eprint!("\rwallstrip: {n}/{total}");
        true
    }) {
        let _ = t.join();
    }
    eprintln!();
    store.prune(&entries.iter().map(|e| e.key).collect::<Vec<_>>());

    // Full-screen previews, at the screen size the UI used last.
    let size = preview::last_size();
    if let Some((w, h)) = size {
        let dir = preview::dir(w, h);
        let todo: Vec<_> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !preview::file(&dir, e.key).exists())
            .map(|(i, e)| preview::Request { idx: i, path: e.path.clone(), key: e.key, ahead: Vec::new() })
            .collect();
        let total = todo.len();
        let queue = std::sync::Mutex::new(todo.into_iter());
        let done = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|sc| {
            for _ in 0..threads {
                sc.spawn(|| {
                    while let Some(r) = { let x = queue.lock().unwrap().next(); x } {
                        preview::make(&dir, &r, w, h);
                        let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        eprint!("\rwallstrip: previews {n}/{total}");
                    }
                });
            }
        });
        if total > 0 {
            eprintln!();
        }
    }
}

/// Shared memory for two screen-size buffers, the first faulted in ahead of time.
///
/// Touching fresh shared memory costs a page fault per 4 KiB (5-20 ms for one
/// screen-size buffer here), which used to land on the first frames. A helper thread
/// populates the pool while Wayland is still starting up, in small steps: each step
/// holds the address-space lock, which the main thread needs for its own mmaps.
/// (No huge pages: with THP defrag on madvise they can stall for compaction when memory
/// is short.)
fn shm_pool(shm: &Shm, (w, h): (u32, u32)) -> SlotPool {
    let len = w as usize * h as usize * 4 * 2;
    let mut pool = SlotPool::new(len, shm).expect("shm pool");
    if let Ok(slot) = pool.new_slot(len) {
        let mem = pool.raw_data_mut(&slot);
        let start = mem.as_mut_ptr() as usize;
        // Hyprland lets go of a buffer as soon as it has copied it, so one buffer is
        // nearly always enough; the second is there in case it is not.
        let len = (mem.len() / 2) & !4095;
        // Only faults pages in, never changes the contents, so it may race the painting.
        // A failure (an old kernel) just leaves the faults to the first frames.
        std::thread::spawn(move || {
            const STEP: usize = 64 << 10;
            for off in (0..len).step_by(STEP) {
                let p = (start + off) as *mut libc::c_void;
                unsafe { libc::madvise(p, STEP.min(len - off), libc::MADV_POPULATE_WRITE) };
            }
        });
    }
    pool
}

/// One instance only; starting a second one closes the first (a toggle).
fn single_instance() -> Option<File> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let path = dir.join("wallstrip.lock");
    let mut f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).ok()?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let mut s = String::new();
        let _ = f.read_to_string(&mut s);
        if let Ok(pid) = s.trim().parse::<i32>() {
            if pid > 0 {
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        std::process::exit(0);
    }
    let _ = f.set_len(0);
    let _ = write!(f, "{}", std::process::id());
    Some(f)
}

impl App {
    /// Paint now if the compositor is ready for a frame, else on the next frame callback.
    fn redraw(&mut self) {
        self.dirty = true;
        if self.configured && !self.frame_pending {
            self.draw();
        }
    }

    fn draw(&mut self) {
        self.dirty = false;
        let animating = self.ui.tick();
        if self.ui.closed() {
            self.exit = true;
            return;
        }
        self.animating = animating;
        let (w, h) = (self.width as i32, self.height as i32);
        let surface = self.layer.wl_surface().clone();

        let free = self.bufs.iter().position(|b| b.buffer.canvas(&mut self.pool).is_some());
        let idx = match free {
            Some(i) => Some(i),
            None if self.bufs.len() < 3 => self
                .pool
                .create_buffer(w, h, w * 4, wl_shm::Format::Argb8888)
                .ok()
                .map(|(buffer, _)| {
                    if debug() {
                        eprintln!("wallstrip: new buffer {}", self.bufs.len() + 1);
                    }
                    self.bufs.push(Buf { buffer, version: None });
                    self.bufs.len() - 1
                }),
            None => None,
        };
        if let Some(i) = idx {
            let buf = &mut self.bufs[i];
            let full = buf.version != Some(self.ui.bg_version);
            if let Some(canvas) = buf.buffer.canvas(&mut self.pool) {
                let tp = Instant::now();
                let whole = self.ui.paint(canvas, full);
                if debug() {
                    eprintln!("wallstrip: paint whole={whole} {:?} at {:?}", tp.elapsed(), START.get().map(|t| t.elapsed()));
                }
                buf.version = (!self.ui.fading()).then_some(self.ui.bg_version);
                if whole {
                    surface.damage_buffer(0, 0, w, h);
                } else {
                    let (x, y, rw, rh) = self.ui.band_rect();
                    surface.damage_buffer(x, y, rw, rh);
                }
                let _ = buf.buffer.attach_to(&surface);
            }
        } else {
            self.dirty = true; // every buffer is still with the compositor
        }
        if animating || self.dirty {
            surface.frame(&self.qh, FrameCallbackData(surface.clone()));
            self.frame_pending = true;
        }
        self.layer.commit();
        if debug() && !self.shown {
            self.shown = true;
            eprintln!("wallstrip: first frame {:?}", START.get().map(|t| t.elapsed()));
        }
    }

    fn start_preview(&mut self) {
        let (tx, rx) = channel::channel::<(usize, Vec<u32>)>();
        let _ = self.handle.insert_source(rx, |ev, _, app: &mut App| {
            if let channel::Event::Msg((i, px)) = ev {
                let bg: ui::Background = std::sync::Arc::new(px.into());
                app.previews.retain(|(j, _)| *j != i);
                app.previews.push((i, bg.clone()));
                if app.previews.len() > 6 {
                    app.previews.remove(0);
                }
                if i == app.ui.focus {
                    app.ui.set_background(Some(bg));
                    app.redraw();
                }
            }
        });
        self.preview = Some(preview::Previewer::start(self.width, self.height, self.ui.cfg.dim, move |i, px| {
            tx.send((i, px)).is_ok()
        }));
    }

    /// Show the focused wallpaper behind the strip (the real desktop for the current one).
    fn update_preview(&mut self) {
        let f = self.ui.focus;
        if self.preview_asked == Some(f) || f >= self.ui.entries.len() {
            return;
        }
        self.preview_asked = Some(f);
        if let Some((_, bg)) = self.previews.iter().find(|(j, _)| *j == f) {
            self.ui.set_background(Some(bg.clone()));
            return;
        }
        if let Some(p) = &self.preview {
            let e = &self.ui.entries[f];
            let ahead = self.neighbours();
            p.request(preview::Request { idx: f, path: e.path.clone(), key: e.key, ahead });
        }
    }

    /// Keys of the wallpapers next to the focused one whose previews are not in memory.
    fn neighbours(&self) -> Vec<u64> {
        let fs = self.ui.fslot;
        [fs + 1, fs - 1, fs + 2, fs - 2]
            .into_iter()
            .map(|s| self.ui.entry(s))
            .filter(|&i| i != self.ui.focus && !self.previews.iter().any(|(j, _)| *j == i))
            .map(|i| self.ui.entries[i].key)
            .collect()
    }

    fn start_thumbnails(&mut self) {
        let Some(tx) = self.thumb_tx.take() else { return };
        let store = Store::new(self.ui.thumb_spec());
        let n = self.ui.entries.len();
        let f = self.ui.focus;

        // Cards on screen now: read cached ones before the first frame, so they never pop in.
        // The focused card and its neighbours: read before the first frame. The rest
        // come from the workers while the intro unfolds left to right.
        let fs = self.ui.fslot;
        let on_screen: Vec<usize> = (fs - 1..=fs + 1).map(|s| self.ui.entry(s)).collect();
        for i in on_screen {
            if self.ui.has_thumb(i) {
                continue;
            }
            if let Some(d) = store.load(self.ui.entries[i].key) {
                self.ui.set_thumb(i, d);
                self.ui.show_now(i);
            }
        }
        let mut order: Vec<usize> = (0..n).filter(|&i| !self.ui.has_thumb(i)).collect();
        // Nearest first, counting around the loop.
        order.sort_by_key(|&i| { let d = i.abs_diff(f); d.min(n - d) });
        // Cached first (fast), then the ones to make, both nearest-first.
        let (cached, missing): (Vec<usize>, Vec<usize>) =
            order.into_iter().partition(|&i| store.has(self.ui.entries[i].key));
        let jobs: Vec<Job> = cached
            .into_iter()
            .chain(missing)
            .map(|i| Job { idx: i, path: self.ui.entries[i].path.clone(), key: self.ui.entries[i].key })
            .collect();
        let keys: Vec<u64> = self.ui.entries.iter().map(|e| e.key).collect();
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).saturating_sub(1).max(1);
        if !jobs.is_empty() {
            thumbs::run(store.clone(), jobs, threads, move |i, d| tx.send((i, d)).is_ok());
        }
        std::thread::spawn(move || {
            unsafe { libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as _, 19) };
            store.prune(&keys);
            store.prune_other_specs();
        });
    }

    fn apply(&mut self, slot: i64) {
        let (x, y) = self.ui.center_of(slot);
        let entry = &self.ui.entries[self.ui.entry(slot)];
        let copy = preview::file(&preview::dir(self.width, self.height), entry.key);
        let show = if copy.exists() { copy } else { entry.path.clone() };
        // Next start shows this one at once from raw pixels.
        let i = self.ui.entry(slot);
        if let Some((_, bg)) = self.previews.iter().find(|(j, _)| *j == i) {
            preview::save_raw(entry.key, self.width, self.height, bg);
        }
        library::apply(&self.ui.cfg, &entry.path, &show, x as i32, (self.ui.g.h - y) as i32);
        if debug() {
            eprintln!("wallstrip: applied");
        }
        // The daemon's transition runs underneath while the overlay fades away.
        self.ui.close();
        self.redraw();
    }

    /// Keys by evdev code: no keymap to load, and the same in every layout.
    /// Returns true for keys that repeat while held.
    fn key(&mut self, code: u32) -> bool {
        let n = self.ui.entries.len() as isize;
        let page = 5;
        match code {
            KEY_ESC | KEY_Q => quit(self, "key"),
            KEY_ENTER | KEY_KPENTER | KEY_SPACE => {
                if self.ui.focus < self.ui.entries.len() {
                    self.apply(self.ui.fslot);
                }
            }
            KEY_LEFT | KEY_UP | KEY_H | KEY_K => self.step(-1),
            KEY_RIGHT | KEY_DOWN | KEY_TAB | KEY_L | KEY_J => self.step(1),
            KEY_PAGEUP => self.step(-page),
            KEY_PAGEDOWN => self.step(page),
            KEY_HOME => self.step(-(self.ui.focus as isize)),
            KEY_END => self.step(n - 1 - self.ui.focus as isize),
            _ => return false,
        }
        !matches!(code, KEY_ESC | KEY_Q | KEY_ENTER | KEY_KPENTER | KEY_SPACE | KEY_HOME | KEY_END)
    }

    fn key_press(&mut self, code: u32) {
        self.repeat_gen += 1;
        if self.ui.is_closing() || !self.key(code) || self.exit {
            return;
        }
        let (rate, delay) = self.repeat_info;
        if rate <= 0 {
            return;
        }
        let id = self.repeat_gen;
        let every = std::time::Duration::from_micros(1_000_000 / rate as u64);
        let timer = Timer::from_duration(std::time::Duration::from_millis(delay.max(0) as u64));
        let _ = self.handle.insert_source(timer, move |_, _, app: &mut App| {
            if app.repeat_gen != id || app.exit || app.ui.is_closing() {
                return TimeoutAction::Drop;
            }
            app.key(code);
            TimeoutAction::ToDuration(every)
        });
    }

    fn step(&mut self, d: isize) {
        self.ui.move_by(d);
        self.update_preview();
        self.redraw();
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending = false;
        if self.dirty || self.animating {
            self.draw();
        }
    }
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        quit(self, "layer closed");
    }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface, c: LayerSurfaceConfigure, _: u32) {
        if debug() { eprintln!("wallstrip: configure at {:?}", START.get().map(|t| t.elapsed())); }
        let (w, h) = c.new_size;
        if w == 0 || h == 0 {
            return;
        }
        if (w, h) != (self.width, self.height) {
            self.width = w;
            self.height = h;
            self.bufs.clear();
            self.ui.resize(w, h);
        }
        if !self.configured {
            self.configured = true;
            self.start_thumbnails();
            self.start_preview();
            if let Some((i, size, t)) = self.early.take() {
                let px = t.join().ok().flatten();
                if let (Some(px), true) = (px, size == (w, h)) {
                    let bg: ui::Background = std::sync::Arc::new(px);
                    self.previews.push((i, bg.clone()));
                    self.ui.set_background_over(Some(bg), ui::OPEN_FADE);
                }
            }
            self.update_preview();
            let (ahead, dir) = (self.neighbours(), preview::dir(w, h));
            std::thread::spawn(move || preview::read_ahead(&dir, &ahead));
            if debug() { eprintln!("wallstrip: thumbs started {:?}", START.get().map(|t| t.elapsed())); }
        }
        self.frame_pending = false;
        self.redraw();
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, cap: Capability) {
        if debug() { eprintln!("wallstrip: cap {cap:?} at {:?}", START.get().map(|t| t.elapsed())); }
        if cap == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = Some(seat.get_keyboard(qh, Keyboard));
        }
        if cap == Capability::Pointer && self.pointer.is_none() {
            if let Ok(p) = self.seat.get_pointer(qh, &seat) {
                self.shape_device = self.cursor_shape.as_ref().map(|m| m.get_shape_device(&p, qh));
                self.pointer = Some(p);
            }
        }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, cap: Capability) {
        if cap == Capability::Keyboard {
            if let Some(k) = self.keyboard.take() {
                k.release();
            }
        }
        if cap == Capability::Pointer {
            if let Some(d) = self.shape_device.take() {
                d.destroy();
            }
            if let Some(p) = self.pointer.take() {
                p.release();
            }
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for App {
    fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        if self.ui.is_closing() {
            return;
        }
        for ev in events {
            let (x, y) = (ev.position.0 as f32, ev.position.1 as f32);
            match ev.kind {
                PointerEventKind::Enter { serial } => {
                    if let Some(d) = &self.shape_device {
                        d.set_shape(serial, Shape::Default);
                    }
                    if self.ui.set_hover(x, y) {
                        self.redraw();
                    }
                }
                PointerEventKind::Motion { .. } => {
                    if self.ui.set_hover(x, y) {
                        self.redraw();
                    }
                }
                PointerEventKind::Leave { .. } => {
                    if self.ui.hover.take().is_some() {
                        self.redraw();
                    }
                }
                PointerEventKind::Press { button: BTN_LEFT, .. } => match self.ui.hit(x, y) {
                    Some(i) => self.apply(i),
                    None => quit(self, "click outside"),
                },
                PointerEventKind::Press { button: BTN_RIGHT, .. } => quit(self, "right click"),
                PointerEventKind::Axis { horizontal, vertical, .. } => {
                    let v120 = horizontal.value120 + vertical.value120;
                    let discrete = horizontal.discrete + vertical.discrete;
                    if v120 != 0 || discrete != 0 {
                        // Mouse wheel: one card per notch, hi-res wheels add up to a notch.
                        self.wheel += if v120 != 0 { v120 } else { discrete * 120 };
                        let steps = self.wheel / 120;
                        if steps != 0 {
                            self.wheel -= steps * 120;
                            self.step(steps as isize);
                        }
                    } else {
                        // Touchpad: the strip follows the fingers.
                        let dx = (horizontal.absolute + vertical.absolute) as f32;
                        let stop = horizontal.stop || vertical.stop;
                        if dx != 0.0 || stop {
                            self.ui.slide(dx, stop);
                            self.ui.set_hover(x, y);
                            self.update_preview();
                            self.redraw();
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_registry!(App);

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

smithay_client_toolkit::delegate_dispatch2!(App);
