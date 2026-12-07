//! Native Wayland layer-shell recording HUD for `borg capture`.
//!
//! Displays a non-focus-stealing overlay while capturing/dictating with:
//! - Live recording pulse, elapsed timer, and real-time microphone level meter
//! - Rounded thumbnail of the captured frame(s)
//! - Target session preview (title, status, latest user/agent messages)
//! - Mouse-wheel and click switching when multiple sessions match

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HudPhase {
    Recording,
    Transcribing,
    Sending,
    Sent,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HudStatusKind {
    Idle,
    Running,
    Attention,
    Detached,
}

#[derive(Debug, Clone)]
pub(crate) struct HudSessionItem {
    pub workspace_label: String,
    pub title: String,
    pub status_label: &'static str,
    pub status_kind: HudStatusKind,
    pub latest_prompt: Option<String>,
    pub latest_response: Option<String>,
    pub was_last_focused: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct HudThumbnail {
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA8 pixels ready to composite into a `tiny-skia` pixmap.
    pub rgba: Vec<u8>,
}

impl HudThumbnail {
    /// Decode `path` and build a crisp rounded 88×50 premultiplied-RGBA thumbnail.
    pub(crate) fn from_path(path: &Path) -> Option<Arc<Self>> {
        const THUMB_W: u32 = 88;
        const THUMB_H: u32 = 50;
        const RADIUS: f32 = 6.0;

        let img = image::open(path).ok()?;
        let cropped = img.resize_to_fill(THUMB_W, THUMB_H, image::imageops::FilterType::Triangle);
        let rgba_img = cropped.to_rgba8();
        let mut out = Vec::with_capacity((THUMB_W * THUMB_H * 4) as usize);
        let w = THUMB_W as f32;
        let h = THUMB_H as f32;
        for (x, y, px) in rgba_img.enumerate_pixels() {
            let mask = rounded_rect_coverage(x as f32 + 0.5, y as f32 + 0.5, w, h, RADIUS);
            let a = ((f32::from(px[3]) / 255.0) * mask).clamp(0.0, 1.0);
            let r = (f32::from(px[0]) * a).round() as u8;
            let g = (f32::from(px[1]) * a).round() as u8;
            let b = (f32::from(px[2]) * a).round() as u8;
            let a_u8 = (a * 255.0).round() as u8;
            out.extend_from_slice(&[r, g, b, a_u8]);
        }
        Some(Arc::new(Self {
            width: THUMB_W,
            height: THUMB_H,
            rgba: out,
        }))
    }
}

fn rounded_rect_coverage(px: f32, py: f32, w: f32, h: f32, r: f32) -> f32 {
    let cx = if px < r {
        r - px
    } else if px > w - r {
        px - (w - r)
    } else {
        0.0
    };
    let cy = if py < r {
        r - py
    } else if py > h - r {
        py - (h - r)
    } else {
        0.0
    };
    if cx <= 0.0 || cy <= 0.0 {
        return 1.0;
    }
    let dist = (cx * cx + cy * cy).sqrt();
    (r + 0.5 - dist).clamp(0.0, 1.0)
}

#[derive(Debug, Clone)]
pub(crate) struct HudState {
    pub phase: HudPhase,
    pub started_at: Instant,
    pub capture_summary: String,
    pub frame_badge: Option<String>,
    pub context_badge: Option<String>,
    pub thumbnail: Option<Arc<HudThumbnail>>,
    pub sessions: Vec<HudSessionItem>,
    pub selected_index: usize,
    pub scroll_switch_enabled: bool,
    pub scroll_hint: String,
    pub action_hint: String,
    pub transcript_preview: Option<String>,
    pub error_message: Option<String>,
    pub audio_path: Option<PathBuf>,
}

struct SharedHud {
    state: Mutex<HudState>,
    revision: AtomicU64,
    selected_index: AtomicUsize,
    pointer_over_hud: AtomicBool,
    close_requested: AtomicBool,
    cancel_tx: Mutex<Option<watch::Sender<bool>>>,
    on_switch: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl SharedHud {
    fn step_selection(&self, delta: isize) -> Option<usize> {
        let mut guard = self.state.lock().ok()?;
        let len = guard.sessions.len();
        if len <= 1 || !matches!(guard.phase, HudPhase::Recording) {
            return None;
        }
        let cur = guard.selected_index.min(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        if next == guard.selected_index {
            return Some(next);
        }
        guard.selected_index = next;
        drop(guard);
        self.selected_index.store(next, Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
        if let Some(cb) = self.on_switch.lock().ok().and_then(|g| g.clone()) {
            cb();
        }
        Some(next)
    }

    fn select_index(&self, idx: usize) -> Option<usize> {
        let mut guard = self.state.lock().ok()?;
        let len = guard.sessions.len();
        if idx >= len || !matches!(guard.phase, HudPhase::Recording) {
            return None;
        }
        if idx == guard.selected_index {
            return Some(idx);
        }
        guard.selected_index = idx;
        drop(guard);
        self.selected_index.store(idx, Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
        if let Some(cb) = self.on_switch.lock().ok().and_then(|g| g.clone()) {
            cb();
        }
        Some(idx)
    }

    fn trigger_cancel(&self) {
        if let Ok(guard) = self.cancel_tx.lock()
            && let Some(tx) = guard.as_ref()
        {
            let _ = tx.send(true);
        }
    }
}

pub(crate) struct CaptureHudHandle {
    shared: Arc<SharedHud>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CaptureHudHandle {
    /// Attempt to start the native Wayland layer-shell recording HUD.
    /// Returns `None` gracefully if Wayland or `zwlr_layer_shell_v1` is unavailable.
    pub(crate) fn start(
        initial: HudState,
        cancel_tx: watch::Sender<bool>,
        on_switch: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            let initial_idx = initial.selected_index;
            let shared = Arc::new(SharedHud {
                state: Mutex::new(initial),
                revision: AtomicU64::new(1),
                selected_index: AtomicUsize::new(initial_idx),
                pointer_over_hud: AtomicBool::new(false),
                close_requested: AtomicBool::new(false),
                cancel_tx: Mutex::new(Some(cancel_tx)),
                on_switch: Mutex::new(on_switch),
            });
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<bool>(1);
            let thread_shared = Arc::clone(&shared);
            let thread = std::thread::Builder::new()
                .name("borg-capture-hud".to_string())
                .spawn(move || {
                    wayland::run_hud_thread(thread_shared, ready_tx);
                })
                .ok()?;
            match ready_rx.recv_timeout(Duration::from_millis(2500)) {
                Ok(true) => Some(Self {
                    shared,
                    thread: Some(thread),
                }),
                _ => {
                    shared.close_requested.store(true, Ordering::Release);
                    let _ = thread.join();
                    None
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (initial, cancel_tx, on_switch);
            None
        }
    }

    pub(crate) fn update(&self, f: impl FnOnce(&mut HudState)) {
        if let Ok(mut guard) = self.shared.state.lock() {
            f(&mut guard);
            let clamped = if guard.sessions.is_empty() {
                0
            } else {
                guard.selected_index.min(guard.sessions.len() - 1)
            };
            guard.selected_index = clamped;
            self.shared.selected_index.store(clamped, Ordering::Release);
            self.shared.revision.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub(crate) fn step_selection(&self, delta: isize) -> Option<usize> {
        self.shared.step_selection(delta)
    }

    pub(crate) fn selected_index(&self) -> usize {
        self.shared.selected_index.load(Ordering::Acquire)
    }

    pub(crate) fn pointer_over_hud(&self) -> bool {
        self.shared.pointer_over_hud.load(Ordering::Acquire)
    }

    pub(crate) fn close(mut self) {
        self.shared.close_requested.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CaptureHudHandle {
    fn drop(&mut self) {
        self.shared.close_requested.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Sample the tail of a 16 kHz mono 16-bit little-endian WAV file to estimate
/// instantaneous microphone RMS loudness in `[0.0, 1.0]`.
fn sample_wav_rms(path: &Path, last_len: &mut u64) -> Option<f32> {
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom};

    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= 44 || len <= *last_len {
        return None;
    }
    *last_len = len;
    const WINDOW_BYTES: u64 = 1280; // ~40 ms at 16 kHz mono s16le
    let data_bytes = len - 44;
    let to_read = data_bytes.min(WINDOW_BYTES) & !1;
    if to_read < 64 {
        return None;
    }
    let start = len - to_read;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = [0u8; WINDOW_BYTES as usize];
    let n = file.read(&mut buf[..to_read as usize]).ok()?;
    let samples = n / 2;
    if samples == 0 {
        return None;
    }
    let mut sum_sq = 0.0f64;
    for chunk in buf[..samples * 2].as_chunks::<2>().0 {
        let s = f64::from(i16::from_le_bytes([chunk[0], chunk[1]])) / 32768.0;
        sum_sq += s * s;
    }
    let rms = (sum_sq / samples as f64).sqrt() as f32;
    // Perceptual boost so normal conversational speech fills ~40–85% of the meter.
    Some((rms * 6.5).sqrt().clamp(0.0, 1.0))
}

#[cfg(target_os = "linux")]
mod wayland {
    use std::collections::HashSet;
    use std::fs::File;
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::SyncSender;
    use std::time::{Duration, Instant};

    use cosmic_text::{
        Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache,
        Weight, Wrap,
    };
    use tiny_skia::{
        Color, FillRule, Paint, Path, PathBuilder, Pixmap, PremultipliedColorU8, Stroke, Transform,
    };
    use wayland_client::protocol::{
        wl_buffer, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    };
    use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
    use wayland_protocols_wlr::layer_shell::v1::client::{
        zwlr_layer_shell_v1, zwlr_layer_surface_v1,
    };

    use super::{
        HudPhase, HudSessionItem, HudState, HudStatusKind, HudThumbnail, SharedHud, sample_wav_rms,
    };

    const SHADOW_PAD: f32 = 12.0;
    const CARD_W: f32 = 456.0;
    const SURFACE_W: u32 = (CARD_W + SHADOW_PAD * 2.0) as u32;
    const CARD_RADIUS: f32 = 16.0;
    const PAD_X: f32 = 16.0;
    const MAX_VISIBLE_OTHER_SESSIONS: usize = 3;

    #[derive(Debug, Clone, Copy)]
    pub(super) struct HitRect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    }

    impl HitRect {
        fn contains(self, px: f32, py: f32) -> bool {
            px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
        }
    }

    #[derive(Debug, Default, Clone)]
    pub(super) struct HudLayout {
        pub(super) cancel_rect: Option<HitRect>,
        pub(super) session_rects: Vec<(usize, HitRect)>,
    }

    #[derive(Debug, Default, Clone, Copy)]
    pub(super) struct RenderAnim {
        pub(super) elapsed_secs: f32,
        pub(super) mic_level: f32,
        pub(super) hover_cancel: bool,
        pub(super) hover_session: Option<usize>,
    }

    struct ShmSlot {
        _file: File,
        ptr: *mut u8,
        byte_len: usize,
        width: u32,
        height: u32,
        pool: wl_shm_pool::WlShmPool,
        buffer: wl_buffer::WlBuffer,
        busy: bool,
    }

    impl ShmSlot {
        fn create(
            shm: &wl_shm::WlShm,
            qh: &QueueHandle<WaylandApp>,
            width: u32,
            height: u32,
            slot_idx: usize,
        ) -> Option<Self> {
            let stride = width.checked_mul(4)?;
            let byte_len = (stride as usize).checked_mul(height as usize)?;
            let fd = create_memfd()?;
            let file = File::from(fd);
            file.set_len(byte_len as u64).ok()?;
            // SAFETY: Mapping an owned anonymous memfd of `byte_len` bytes.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    byte_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return None;
            }
            let pool = shm.create_pool(file.as_fd(), byte_len as i32, qh, ());
            let buffer = pool.create_buffer(
                0,
                width as i32,
                height as i32,
                stride as i32,
                wl_shm::Format::Argb8888,
                qh,
                slot_idx,
            );
            Some(Self {
                _file: file,
                ptr: ptr.cast::<u8>(),
                byte_len,
                width,
                height,
                pool,
                buffer,
                busy: false,
            })
        }

        fn write_pixmap(&mut self, pixmap: &Pixmap) {
            let src = pixmap.data();
            let len = src.len().min(self.byte_len);
            // SAFETY: `self.ptr` is mapped for `self.byte_len` bytes and the
            // compositor has released this buffer before reuse.
            let dst = unsafe { std::slice::from_raw_parts_mut(self.ptr, len) };
            // `tiny-skia` stores premultiplied RGBA; Wayland `Argb8888` on
            // little-endian expects premultiplied BGRA.
            for (s, d) in src[..len]
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
        }
    }

    impl Drop for ShmSlot {
        fn drop(&mut self) {
            self.buffer.destroy();
            self.pool.destroy();
            if !self.ptr.is_null() {
                // SAFETY: `self.ptr` was returned by `mmap` with length `self.byte_len`.
                unsafe {
                    libc::munmap(self.ptr.cast(), self.byte_len);
                }
            }
        }
    }

    fn create_memfd() -> Option<OwnedFd> {
        let name = c"borg-capture-hud";
        // SAFETY: Valid NUL-terminated static string and standard Linux flags.
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        // SAFETY: `fd` is a newly created valid file descriptor.
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    struct WaylandApp {
        shared: Arc<SharedHud>,
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
        seat: Option<wl_seat::WlSeat>,
        pointer: Option<wl_pointer::WlPointer>,
        scale: i32,
        configured: bool,
        closed: bool,
        slots: [Option<ShmSlot>; 2],
        layout: HudLayout,
        pointer_x: f32,
        pointer_y: f32,
        pointer_inside: bool,
        hover_cancel: bool,
        hover_session: Option<usize>,
        // Per-frame scroll accumulators (prevents double-stepping when
        // AxisValue120 / AxisDiscrete and Axis all arrive in one wl_pointer frame).
        scroll_accum_120: i32,
        scroll_accum_px: f64,
        frame_saw_discrete: bool,
        frame_discrete_steps: i32,
        frame_axis_px: f64,
        dirty: bool,
    }

    impl WaylandApp {
        fn new(shared: Arc<SharedHud>) -> Self {
            Self {
                shared,
                compositor: None,
                shm: None,
                layer_shell: None,
                seat: None,
                pointer: None,
                scale: 1,
                configured: false,
                closed: false,
                slots: [None, None],
                layout: HudLayout::default(),
                pointer_x: -1.0,
                pointer_y: -1.0,
                pointer_inside: false,
                hover_cancel: false,
                hover_session: None,
                scroll_accum_120: 0,
                scroll_accum_px: 0.0,
                frame_saw_discrete: false,
                frame_discrete_steps: 0,
                frame_axis_px: 0.0,
                dirty: true,
            }
        }

        fn update_hover(&mut self) {
            let (new_cancel, new_session) = if self.pointer_inside {
                let cancel = self
                    .layout
                    .cancel_rect
                    .is_some_and(|r| r.contains(self.pointer_x, self.pointer_y));
                let session = if cancel {
                    None
                } else {
                    self.layout
                        .session_rects
                        .iter()
                        .find(|(_, r)| r.contains(self.pointer_x, self.pointer_y))
                        .map(|(idx, _)| *idx)
                };
                (cancel, session)
            } else {
                (false, None)
            };
            if new_cancel != self.hover_cancel || new_session != self.hover_session {
                self.hover_cancel = new_cancel;
                self.hover_session = new_session;
                self.dirty = true;
            }
        }

        fn flush_scroll_frame(&mut self) {
            let mut steps = 0isize;
            if self.frame_saw_discrete {
                steps += self.frame_discrete_steps as isize;
                while self.scroll_accum_120 >= 120 {
                    steps += 1;
                    self.scroll_accum_120 -= 120;
                }
                while self.scroll_accum_120 <= -120 {
                    steps -= 1;
                    self.scroll_accum_120 += 120;
                }
            } else if self.frame_axis_px.abs() > f64::EPSILON {
                self.scroll_accum_px += self.frame_axis_px;
                while self.scroll_accum_px >= 14.0 {
                    steps += 1;
                    self.scroll_accum_px -= 14.0;
                }
                while self.scroll_accum_px <= -14.0 {
                    steps -= 1;
                    self.scroll_accum_px += 14.0;
                }
            }
            self.frame_saw_discrete = false;
            self.frame_discrete_steps = 0;
            self.frame_axis_px = 0.0;
            if steps != 0 {
                let allow_scroll = self
                    .shared
                    .state
                    .lock()
                    .map(|s| s.scroll_switch_enabled)
                    .unwrap_or(false);
                if allow_scroll {
                    self.shared.step_selection(steps);
                    self.dirty = true;
                }
            }
        }
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for WaylandApp {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_compositor" if state.compositor.is_none() => {
                        state.compositor = Some(registry.bind(name, version.min(4), qh, ()));
                    }
                    "wl_shm" if state.shm.is_none() => {
                        state.shm = Some(registry.bind(name, 1, qh, ()));
                    }
                    "zwlr_layer_shell_v1" if state.layer_shell.is_none() => {
                        state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()));
                    }
                    "wl_seat" if state.seat.is_none() => {
                        state.seat = Some(registry.bind(name, version.min(8), qh, ()));
                    }
                    "wl_output" => {
                        let _output: wl_output::WlOutput =
                            registry.bind(name, version.min(4), qh, ());
                    }
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<wl_compositor::WlCompositor, ()> for WaylandApp {
        fn event(
            _: &mut Self,
            _: &wl_compositor::WlCompositor,
            _: wl_compositor::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_shm::WlShm, ()> for WaylandApp {
        fn event(
            _: &mut Self,
            _: &wl_shm::WlShm,
            _: wl_shm::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_shm_pool::WlShmPool, ()> for WaylandApp {
        fn event(
            _: &mut Self,
            _: &wl_shm_pool::WlShmPool,
            _: wl_shm_pool::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_region::WlRegion, ()> for WaylandApp {
        fn event(
            _: &mut Self,
            _: &wl_region::WlRegion,
            _: wl_region::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_surface::WlSurface, ()> for WaylandApp {
        fn event(
            _: &mut Self,
            _: &wl_surface::WlSurface,
            _: wl_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_output::WlOutput, ()> for WaylandApp {
        fn event(
            state: &mut Self,
            _: &wl_output::WlOutput,
            event: wl_output::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_output::Event::Scale { factor } = event
                && (1..=4).contains(&factor)
                && factor > state.scale
            {
                state.scale = factor;
                state.dirty = true;
            }
        }
    }

    impl Dispatch<wl_buffer::WlBuffer, usize> for WaylandApp {
        fn event(
            state: &mut Self,
            _: &wl_buffer::WlBuffer,
            event: wl_buffer::Event,
            slot_idx: &usize,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_buffer::Event::Release = event
                && let Some(Some(slot)) = state.slots.get_mut(*slot_idx)
            {
                slot.busy = false;
            }
        }
    }

    impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for WaylandApp {
        fn event(
            _: &mut Self,
            _: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
            _: zwlr_layer_shell_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for WaylandApp {
        fn event(
            state: &mut Self,
            surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
            event: zwlr_layer_surface_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                    surface.ack_configure(serial);
                    state.configured = true;
                    state.dirty = true;
                }
                zwlr_layer_surface_v1::Event::Closed => {
                    state.closed = true;
                }
                _ => {}
            }
        }
    }

    impl Dispatch<wl_seat::WlSeat, ()> for WaylandApp {
        fn event(
            state: &mut Self,
            seat: &wl_seat::WlSeat,
            event: wl_seat::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(caps),
            } = event
                && caps.contains(wl_seat::Capability::Pointer)
                && state.pointer.is_none()
            {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }

    impl Dispatch<wl_pointer::WlPointer, ()> for WaylandApp {
        fn event(
            state: &mut Self,
            _: &wl_pointer::WlPointer,
            event: wl_pointer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            const BTN_LEFT: u32 = 0x110;
            const BTN_RIGHT: u32 = 0x111;

            match event {
                wl_pointer::Event::Enter {
                    surface_x,
                    surface_y,
                    ..
                } => {
                    state.pointer_inside = true;
                    state.pointer_x = surface_x as f32;
                    state.pointer_y = surface_y as f32;
                    state.shared.pointer_over_hud.store(true, Ordering::Release);
                    state.update_hover();
                }
                wl_pointer::Event::Leave { .. } => {
                    state.pointer_inside = false;
                    state
                        .shared
                        .pointer_over_hud
                        .store(false, Ordering::Release);
                    state.update_hover();
                }
                wl_pointer::Event::Motion {
                    surface_x,
                    surface_y,
                    ..
                } => {
                    state.pointer_x = surface_x as f32;
                    state.pointer_y = surface_y as f32;
                    state.update_hover();
                }
                wl_pointer::Event::Button {
                    button,
                    state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                    ..
                } => {
                    if button == BTN_RIGHT {
                        state.shared.trigger_cancel();
                    } else if button == BTN_LEFT {
                        if state.hover_cancel {
                            state.shared.trigger_cancel();
                        } else if let Some(idx) = state.hover_session {
                            state.shared.select_index(idx);
                            state.dirty = true;
                        }
                    }
                }
                wl_pointer::Event::AxisValue120 {
                    axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                    value120,
                } => {
                    state.frame_saw_discrete = true;
                    state.scroll_accum_120 += value120;
                }
                wl_pointer::Event::AxisDiscrete {
                    axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                    discrete,
                } => {
                    if !state.frame_saw_discrete {
                        state.frame_saw_discrete = true;
                        state.frame_discrete_steps += discrete;
                    }
                }
                wl_pointer::Event::Axis {
                    axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                    value,
                    ..
                } => {
                    state.frame_axis_px += value;
                }
                wl_pointer::Event::Frame => {
                    state.flush_scroll_frame();
                }
                _ => {}
            }
        }
    }

    pub(super) fn run_hud_thread(shared: Arc<SharedHud>, ready_tx: SyncSender<bool>) {
        let Ok(conn) = Connection::connect_to_env() else {
            let _ = ready_tx.send(false);
            return;
        };
        let display = conn.display();
        let mut event_queue = conn.new_event_queue::<WaylandApp>();
        let qh = event_queue.handle();
        display.get_registry(&qh, ());

        let mut app = WaylandApp::new(Arc::clone(&shared));
        if event_queue.roundtrip(&mut app).is_err() {
            let _ = ready_tx.send(false);
            return;
        }
        // Second roundtrip delivers wl_seat capabilities and wl_output scale.
        let _ = event_queue.roundtrip(&mut app);

        let (Some(compositor), Some(shm), Some(layer_shell)) = (
            app.compositor.clone(),
            app.shm.clone(),
            app.layer_shell.clone(),
        ) else {
            let _ = ready_tx.send(false);
            return;
        };

        let mut font_system = build_hud_font_system();
        let mut swash_cache = SwashCache::new();

        let initial_snapshot = match shared.state.lock() {
            Ok(g) => g.clone(),
            Err(_) => {
                let _ = ready_tx.send(false);
                return;
            }
        };
        let initial_height = compute_logical_height(&initial_snapshot);

        let surface = compositor.create_surface(&qh, ());
        let layer_surface = layer_shell.get_layer_surface(
            &surface,
            None,
            zwlr_layer_shell_v1::Layer::Overlay,
            "borg-capture-hud".to_string(),
            &qh,
            (),
        );
        layer_surface.set_anchor(zwlr_layer_surface_v1::Anchor::Top);
        layer_surface.set_margin(10, 0, 0, 0);
        layer_surface
            .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
        layer_surface.set_exclusive_zone(0);
        layer_surface.set_size(SURFACE_W, initial_height);
        set_card_input_region(&compositor, &surface, &qh, initial_height);
        surface.commit();

        let deadline = Instant::now() + Duration::from_millis(2000);
        while !app.configured && !app.closed && Instant::now() < deadline {
            if event_queue.roundtrip(&mut app).is_err() {
                let _ = ready_tx.send(false);
                return;
            }
        }
        if !app.configured || app.closed {
            layer_surface.destroy();
            surface.destroy();
            let _ = ready_tx.send(false);
            return;
        }

        let _ = ready_tx.send(true);

        let mut current_height = initial_height;
        let mut last_rev = 0u64;
        let mut last_wav_len = 0u64;
        let mut smooth_mic = 0.0f32;
        let mut last_frame = Instant::now() - Duration::from_secs(1);

        while !app.closed && !shared.close_requested.load(Ordering::Acquire) {
            let rev = shared.revision.load(Ordering::Acquire);
            let snapshot = match shared.state.lock() {
                Ok(g) => g.clone(),
                Err(_) => break,
            };

            let animating = matches!(snapshot.phase, HudPhase::Recording | HudPhase::Transcribing);
            let frame_due = animating && last_frame.elapsed() >= Duration::from_millis(33);

            if rev != last_rev || app.dirty || frame_due {
                if matches!(snapshot.phase, HudPhase::Recording) {
                    if let Some(path) = snapshot.audio_path.as_deref()
                        && let Some(raw) = sample_wav_rms(path, &mut last_wav_len)
                    {
                        if raw > smooth_mic {
                            smooth_mic = smooth_mic * 0.42 + raw * 0.58;
                        } else {
                            smooth_mic = smooth_mic * 0.78 + raw * 0.22;
                        }
                    } else {
                        smooth_mic *= 0.86;
                    }
                } else {
                    smooth_mic = 0.0;
                    last_wav_len = 0;
                }

                let desired_height = compute_logical_height(&snapshot);
                if desired_height != current_height {
                    current_height = desired_height;
                    layer_surface.set_size(SURFACE_W, current_height);
                    set_card_input_region(&compositor, &surface, &qh, current_height);
                }

                let scale = app.scale.max(1) as u32;
                let anim = RenderAnim {
                    elapsed_secs: snapshot.started_at.elapsed().as_secs_f32(),
                    mic_level: smooth_mic,
                    hover_cancel: app.hover_cancel,
                    hover_session: app.hover_session,
                };
                if let Some((pixmap, layout)) =
                    render_hud_pixmap(&snapshot, scale, anim, &mut font_system, &mut swash_cache)
                {
                    let phys_w = pixmap.width();
                    let phys_h = pixmap.height();
                    app.layout = layout;
                    app.update_hover();

                    let slot_idx = app
                        .slots
                        .iter()
                        .position(|s| s.as_ref().is_none_or(|slot| !slot.busy))
                        .unwrap_or(0);
                    let needs_alloc = app.slots[slot_idx]
                        .as_ref()
                        .is_none_or(|s| s.width != phys_w || s.height != phys_h);
                    if needs_alloc {
                        app.slots[slot_idx] = ShmSlot::create(&shm, &qh, phys_w, phys_h, slot_idx);
                    }
                    if let Some(slot) = app.slots[slot_idx].as_mut() {
                        slot.write_pixmap(&pixmap);
                        slot.busy = true;
                        surface.set_buffer_scale(scale as i32);
                        surface.attach(Some(&slot.buffer), 0, 0);
                        surface.damage_buffer(0, 0, phys_w as i32, phys_h as i32);
                        surface.commit();
                    }
                }

                last_rev = rev;
                app.dirty = false;
                last_frame = Instant::now();
            }

            if event_queue.flush().is_err() {
                break;
            }
            if let Some(guard) = event_queue.prepare_read() {
                let fd = guard.connection_fd().as_raw_fd();
                let timeout_ms = if animating { 28 } else { 40 };
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: Polling a single valid Wayland connection fd.
                let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
                if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                    if guard.read().is_err() {
                        break;
                    }
                } else {
                    drop(guard);
                }
            }
            if event_queue.dispatch_pending(&mut app).is_err() {
                break;
            }
        }

        if let Some(pointer) = app.pointer.take() {
            pointer.release();
        }
        layer_surface.destroy();
        surface.destroy();
        let _ = conn.flush();
    }

    fn set_card_input_region(
        compositor: &wl_compositor::WlCompositor,
        surface: &wl_surface::WlSurface,
        qh: &QueueHandle<WaylandApp>,
        surface_h: u32,
    ) {
        let region = compositor.create_region(qh, ());
        let pad = SHADOW_PAD as i32;
        let card_h = (surface_h as i32 - pad * 2).max(1);
        region.add(pad, pad, CARD_W as i32, card_h);
        surface.set_input_region(Some(&region));
        region.destroy();
    }

    /// Compute the list of session indices to display (sliding window of up to 4
    /// items centered on `selected` so scrolling feels spatial and intuitive).
    fn visible_session_window(total: usize, selected: usize) -> (Vec<usize>, usize) {
        if total == 0 {
            return (Vec::new(), 0);
        }
        let max_rows = (1 + MAX_VISIBLE_OTHER_SESSIONS).min(total);
        if total <= max_rows {
            return ((0..total).collect(), 0);
        }
        let half = max_rows / 2;
        let mut start = selected.saturating_sub(half);
        if start + max_rows > total {
            start = total - max_rows;
        }
        let rows: Vec<usize> = (start..start + max_rows).collect();
        let hidden = total.saturating_sub(rows.len());
        (rows, hidden)
    }

    fn selected_card_height(item: &HudSessionItem) -> f32 {
        let mut h: f32 = 38.0; // top pad + title row + bottom pad
        if item.latest_prompt.is_some() {
            h += 17.0;
        }
        if item.latest_response.is_some() {
            h += 17.0;
        }
        h.max(48.0)
    }

    pub(super) fn compute_logical_height(state: &HudState) -> u32 {
        let mut card_h = 46.0; // header

        if state.thumbnail.is_some() || !state.capture_summary.is_empty() {
            card_h += 68.0;
        }

        match state.phase {
            HudPhase::Sent => {
                card_h += if state.transcript_preview.is_some() {
                    82.0
                } else {
                    54.0
                };
            }
            HudPhase::Error => {
                card_h += 64.0;
            }
            HudPhase::Recording | HudPhase::Transcribing | HudPhase::Sending => {
                if !state.sessions.is_empty() {
                    card_h += 24.0;
                    let sel = state.selected_index.min(state.sessions.len() - 1);
                    let show_list =
                        matches!(state.phase, HudPhase::Recording) && state.sessions.len() > 1;
                    if show_list {
                        let (rows, hidden) = visible_session_window(state.sessions.len(), sel);
                        for (i, idx) in rows.iter().enumerate() {
                            if i > 0 {
                                card_h += 6.0;
                            }
                            if *idx == sel {
                                card_h += selected_card_height(&state.sessions[*idx]);
                            } else {
                                card_h += 38.0;
                            }
                        }
                        if hidden > 0 {
                            card_h += 20.0;
                        }
                    } else {
                        card_h += selected_card_height(&state.sessions[sel]);
                    }
                    card_h += 14.0;
                } else {
                    card_h += 14.0;
                }
            }
        }

        (card_h + SHADOW_PAD * 2.0).ceil() as u32
    }

    pub(super) fn render_hud_pixmap(
        state: &HudState,
        scale: u32,
        anim: RenderAnim,
        font_system: &mut FontSystem,
        swash_cache: &mut SwashCache,
    ) -> Option<(Pixmap, HudLayout)> {
        let logical_h = compute_logical_height(state);
        let phys_w = SURFACE_W.checked_mul(scale)?;
        let phys_h = logical_h.checked_mul(scale)?;
        let mut pixmap = Pixmap::new(phys_w, phys_h)?;
        let s = scale as f32;
        let mut layout = HudLayout {
            cancel_rect: None,
            session_rects: Vec::new(),
        };

        let card_x = SHADOW_PAD;
        let card_y = SHADOW_PAD;
        let card_h = logical_h as f32 - SHADOW_PAD * 2.0;

        // Smooth 6-layer soft drop shadow around the floating glass card.
        for (spread, y_off, alpha) in [
            (9.5f32, 4.5f32, 7u8),
            (7.2, 3.4, 10),
            (5.2, 2.5, 13),
            (3.5, 1.7, 17),
            (2.0, 1.0, 22),
            (0.9, 0.5, 28),
        ] {
            fill_rounded_rect(
                &mut pixmap,
                (card_x - spread) * s,
                (card_y - spread + y_off) * s,
                (CARD_W + spread * 2.0) * s,
                (card_h + spread * 2.0) * s,
                (CARD_RADIUS + spread * 0.45) * s,
                Color::from_rgba8(0, 0, 0, alpha),
            );
        }

        // Main frosted-slate card fill.
        fill_rounded_rect(
            &mut pixmap,
            card_x * s,
            card_y * s,
            CARD_W * s,
            card_h * s,
            CARD_RADIUS * s,
            Color::from_rgba8(17, 20, 27, 242),
        );

        // Subtle outer border.
        stroke_rounded_rect(
            &mut pixmap,
            (card_x + 0.5) * s,
            (card_y + 0.5) * s,
            (CARD_W - 1.0) * s,
            (card_h - 1.0) * s,
            CARD_RADIUS * s,
            1.0 * s,
            Color::from_rgba8(255, 255, 255, 34),
        );

        // ---- Header Row ----
        let header_y = card_y + 11.0;
        let (pill_bg, dot_col, label_col, phase_label) = match state.phase {
            HudPhase::Recording => (
                Color::from_rgba8(239, 68, 68, 42),
                Color::from_rgba8(239, 68, 68, 255),
                TextColor::rgba(252, 165, 165, 255),
                "REC",
            ),

            HudPhase::Transcribing => (
                Color::from_rgba8(56, 189, 248, 42),
                Color::from_rgba8(56, 189, 248, 255),
                TextColor::rgba(125, 211, 252, 255),
                "TRANSCRIBING",
            ),
            HudPhase::Sending => (
                Color::from_rgba8(129, 140, 248, 44),
                Color::from_rgba8(129, 140, 248, 255),
                TextColor::rgba(199, 210, 254, 255),
                "SENDING",
            ),
            HudPhase::Sent => (
                Color::from_rgba8(34, 197, 94, 44),
                Color::from_rgba8(34, 197, 94, 255),
                TextColor::rgba(134, 239, 172, 255),
                "SENT",
            ),
            HudPhase::Error => (
                Color::from_rgba8(244, 63, 94, 46),
                Color::from_rgba8(244, 63, 94, 255),
                TextColor::rgba(253, 164, 175, 255),
                "ERROR",
            ),
        };

        let label_w = measure_text_width(font_system, phase_label, 11.0, Weight::BOLD);
        let pill_w = (22.0 + label_w + 11.0).ceil();
        let pill_x = card_x + PAD_X;
        fill_rounded_rect(
            &mut pixmap,
            pill_x * s,
            header_y * s,
            pill_w * s,
            24.0 * s,
            12.0 * s,
            pill_bg,
        );

        let dot_cx = pill_x + 12.0;
        let dot_cy = header_y + 12.0;
        let pulse = 0.5 + 0.5 * (anim.elapsed_secs * std::f32::consts::TAU * 1.15).sin();
        if matches!(state.phase, HudPhase::Recording | HudPhase::Transcribing) {
            let halo_r = 4.5 + pulse * 3.2;
            let halo_alpha = (110.0 * (1.0 - pulse * 0.65)).round() as u8;
            fill_circle(
                &mut pixmap,
                dot_cx * s,
                dot_cy * s,
                halo_r * s,
                Color::from_rgba8(
                    (dot_col.red() * 255.0) as u8,
                    (dot_col.green() * 255.0) as u8,
                    (dot_col.blue() * 255.0) as u8,
                    halo_alpha,
                ),
            );
        }
        fill_circle(&mut pixmap, dot_cx * s, dot_cy * s, 4.0 * s, dot_col);

        draw_text(
            &mut pixmap,
            font_system,
            swash_cache,
            phase_label,
            (pill_x + 22.0) * s,
            (header_y + 4.5) * s,
            (pill_w - 26.0) * s,
            15.0 * s,
            11.0 * s,
            14.0 * s,
            Weight::BOLD,
            label_col,
            false,
        );

        let timer_text = if matches!(state.phase, HudPhase::Recording) {
            let secs = anim.elapsed_secs.max(0.0) as u64;
            format!("{}:{:02}", secs / 60, secs % 60)
        } else {
            String::new()
        };
        if !timer_text.is_empty() {
            draw_text(
                &mut pixmap,
                font_system,
                swash_cache,
                &timer_text,
                (pill_x + pill_w + 10.0) * s,
                (header_y + 3.5) * s,
                96.0 * s,
                18.0 * s,
                12.5 * s,
                16.0 * s,
                Weight::SEMIBOLD,
                TextColor::rgba(226, 232, 240, 235),
                false,
            );
        }

        let show_cancel = matches!(state.phase, HudPhase::Recording);
        let right_edge = card_x + CARD_W - PAD_X;
        let cancel_left = if show_cancel {
            let cx = right_edge - 24.0;
            let cy = header_y;
            layout.cancel_rect = Some(HitRect {
                x: cx - 4.0,
                y: cy - 4.0,
                w: 32.0,
                h: 32.0,
            });
            let bg = if anim.hover_cancel {
                Color::from_rgba8(239, 68, 68, 72)
            } else {
                Color::from_rgba8(255, 255, 255, 16)
            };
            fill_rounded_rect(
                &mut pixmap,
                cx * s,
                cy * s,
                24.0 * s,
                24.0 * s,
                12.0 * s,
                bg,
            );
            let x_col = if anim.hover_cancel {
                Color::from_rgba8(254, 202, 202, 255)
            } else {
                Color::from_rgba8(148, 163, 184, 220)
            };
            draw_close_icon(
                &mut pixmap,
                (cx + 12.0) * s,
                (cy + 12.0) * s,
                4.0 * s,
                1.5 * s,
                x_col,
            );
            cx - 12.0
        } else {
            right_edge
        };

        if matches!(state.phase, HudPhase::Recording) {
            const BARS: usize = 7;
            let bar_w = 3.0f32;
            let bar_gap = 3.0f32;
            let total_w = BARS as f32 * bar_w + (BARS - 1) as f32 * bar_gap;
            let start_x = cancel_left - total_w;
            let mid_y = header_y + 12.0;
            let weights = [0.45f32, 0.72, 0.92, 1.0, 0.92, 0.72, 0.45];
            for (i, w_fac) in weights.iter().enumerate() {
                let wave = 0.5 + 0.5 * (anim.elapsed_secs * 7.5 + i as f32 * 0.95).sin();
                let active_amp = anim.mic_level * w_fac * (0.65 + 0.35 * wave);
                let idle_amp = 0.14 * w_fac * (0.5 + 0.5 * wave);
                let amp = active_amp.max(idle_amp).clamp(0.10, 1.0);
                let bar_h = 4.0 + amp * 15.0;
                let bx = start_x + i as f32 * (bar_w + bar_gap);
                let by = mid_y - bar_h * 0.5;
                let bar_col = if anim.mic_level > 0.08 {
                    Color::from_rgba8(248, 113, 113, (150.0 + anim.mic_level * 105.0) as u8)
                } else {
                    Color::from_rgba8(148, 163, 184, 120)
                };
                fill_rounded_rect(
                    &mut pixmap,
                    bx * s,
                    by * s,
                    bar_w * s,
                    bar_h * s,
                    1.5 * s,
                    bar_col,
                );
            }
        } else if matches!(state.phase, HudPhase::Transcribing) {
            let bar_w = 68.0f32;
            let bx = cancel_left - bar_w;
            let by = header_y + 10.0;
            fill_rounded_rect(
                &mut pixmap,
                bx * s,
                by * s,
                bar_w * s,
                4.0 * s,
                2.0 * s,
                Color::from_rgba8(255, 255, 255, 22),
            );
            let t = (anim.elapsed_secs * 1.4).fract();
            let seg_w = 24.0f32;
            let sx = bx + t * (bar_w - seg_w);
            fill_rounded_rect(
                &mut pixmap,
                sx * s,
                by * s,
                seg_w * s,
                4.0 * s,
                2.0 * s,
                Color::from_rgba8(56, 189, 248, 220),
            );
        }

        let mut cur_y = card_y + 46.0;

        // ---- Capture Preview Strip ----
        if state.thumbnail.is_some() || !state.capture_summary.is_empty() {
            fill_rounded_rect(
                &mut pixmap,
                (card_x + PAD_X) * s,
                cur_y * s,
                (CARD_W - PAD_X * 2.0) * s,
                1.0 * s,
                0.5 * s,
                Color::from_rgba8(255, 255, 255, 18),
            );

            let strip_y = cur_y + 9.0;
            let mut text_x = card_x + PAD_X;
            if let Some(thumb) = state.thumbnail.as_deref() {
                blit_thumbnail(&mut pixmap, thumb, text_x, strip_y, scale);
                stroke_rounded_rect(
                    &mut pixmap,
                    text_x * s,
                    strip_y * s,
                    thumb.width as f32 * s,
                    thumb.height as f32 * s,
                    6.0 * s,
                    1.0 * s,
                    Color::from_rgba8(255, 255, 255, 36),
                );
                if let Some(badge) = state.frame_badge.as_deref() {
                    let bw = 28.0f32;
                    let bh = 15.0f32;
                    let bx = text_x + thumb.width as f32 - bw - 3.0;
                    let by = strip_y + thumb.height as f32 - bh - 3.0;
                    fill_rounded_rect(
                        &mut pixmap,
                        bx * s,
                        by * s,
                        bw * s,
                        bh * s,
                        4.0 * s,
                        Color::from_rgba8(10, 12, 18, 215),
                    );
                    draw_text(
                        &mut pixmap,
                        font_system,
                        swash_cache,
                        badge,
                        (bx + 5.0) * s,
                        (by + 1.5) * s,
                        (bw - 8.0) * s,
                        13.0 * s,
                        10.0 * s,
                        12.0 * s,
                        Weight::BOLD,
                        TextColor::rgba(253, 224, 71, 255),
                        false,
                    );
                }
                text_x += thumb.width as f32 + 12.0;
            }

            let text_w = (card_x + CARD_W - PAD_X - text_x).max(80.0);
            let title_line = match state.context_badge.as_deref() {
                Some(ctx) => format!("{}  ·  {ctx}", state.capture_summary),
                None => state.capture_summary.clone(),
            };
            draw_text(
                &mut pixmap,
                font_system,
                swash_cache,
                &truncate_chars(&title_line, 46),
                text_x * s,
                (strip_y + 5.0) * s,
                text_w * s,
                18.0 * s,
                13.0 * s,
                17.0 * s,
                Weight::SEMIBOLD,
                TextColor::rgba(241, 245, 249, 250),
                false,
            );
            draw_text(
                &mut pixmap,
                font_system,
                swash_cache,
                &truncate_chars(&state.action_hint, 54),
                text_x * s,
                (strip_y + 26.0) * s,
                text_w * s,
                18.0 * s,
                11.5 * s,
                15.0 * s,
                Weight::NORMAL,
                TextColor::rgba(148, 163, 184, 235),
                false,
            );
            cur_y += 68.0;
        }

        // ---- Body Section ----
        let inner_x = card_x + PAD_X;
        let inner_w = CARD_W - PAD_X * 2.0;

        match state.phase {
            HudPhase::Sent => {
                let card_body_h = if state.transcript_preview.is_some() {
                    68.0
                } else {
                    40.0
                };
                fill_rounded_rect(
                    &mut pixmap,
                    inner_x * s,
                    cur_y * s,
                    inner_w * s,
                    card_body_h * s,
                    10.0 * s,
                    Color::from_rgba8(34, 197, 94, 26),
                );
                stroke_rounded_rect(
                    &mut pixmap,
                    inner_x * s,
                    cur_y * s,
                    inner_w * s,
                    card_body_h * s,
                    10.0 * s,
                    1.0 * s,
                    Color::from_rgba8(74, 222, 128, 86),
                );
                fill_rounded_rect(
                    &mut pixmap,
                    (inner_x + 4.0) * s,
                    (cur_y + 9.0) * s,
                    3.0 * s,
                    (card_body_h - 18.0) * s,
                    1.5 * s,
                    Color::from_rgba8(34, 197, 94, 245),
                );
                let target_line = state
                    .sessions
                    .get(
                        state
                            .selected_index
                            .min(state.sessions.len().saturating_sub(1)),
                    )
                    .map(|sess| format!("Sent to {} · {}", sess.workspace_label, sess.title))
                    .unwrap_or_else(|| "Delivered to session".to_string());
                draw_text(
                    &mut pixmap,
                    font_system,
                    swash_cache,
                    &truncate_chars(&target_line, 52),
                    (inner_x + 12.0) * s,
                    (cur_y + 10.0) * s,
                    (inner_w - 22.0) * s,
                    18.0 * s,
                    12.5 * s,
                    16.0 * s,
                    Weight::SEMIBOLD,
                    TextColor::rgba(187, 247, 208, 255),
                    false,
                );
                if let Some(preview) = state.transcript_preview.as_deref() {
                    let quoted = format!("“{}”", truncate_chars(preview, 92));
                    draw_text(
                        &mut pixmap,
                        font_system,
                        swash_cache,
                        &quoted,
                        (inner_x + 12.0) * s,
                        (cur_y + 30.0) * s,
                        (inner_w - 22.0) * s,
                        32.0 * s,
                        11.5 * s,
                        15.0 * s,
                        Weight::NORMAL,
                        TextColor::rgba(226, 232, 240, 235),
                        true,
                    );
                }
            }
            HudPhase::Error => {
                let err_h = 50.0;
                fill_rounded_rect(
                    &mut pixmap,
                    inner_x * s,
                    cur_y * s,
                    inner_w * s,
                    err_h * s,
                    10.0 * s,
                    Color::from_rgba8(244, 63, 94, 30),
                );
                stroke_rounded_rect(
                    &mut pixmap,
                    inner_x * s,
                    cur_y * s,
                    inner_w * s,
                    err_h * s,
                    10.0 * s,
                    1.0 * s,
                    Color::from_rgba8(251, 113, 133, 90),
                );
                let msg = state.error_message.as_deref().unwrap_or("Capture failed");
                draw_text(
                    &mut pixmap,
                    font_system,
                    swash_cache,
                    &truncate_chars(msg, 110),
                    (inner_x + 12.0) * s,
                    (cur_y + 9.0) * s,
                    (inner_w - 24.0) * s,
                    34.0 * s,
                    12.0 * s,
                    15.5 * s,
                    Weight::MEDIUM,
                    TextColor::rgba(254, 205, 211, 250),
                    true,
                );
            }
            HudPhase::Recording | HudPhase::Transcribing | HudPhase::Sending => {
                if !state.sessions.is_empty() {
                    let total = state.sessions.len();
                    let sel = state.selected_index.min(total - 1);

                    draw_text(
                        &mut pixmap,
                        font_system,
                        swash_cache,
                        "SEND TO",
                        inner_x * s,
                        (cur_y + 4.0) * s,
                        100.0 * s,
                        15.0 * s,
                        10.0 * s,
                        13.0 * s,
                        Weight::BOLD,
                        TextColor::rgba(148, 163, 184, 195),
                        false,
                    );
                    if total > 1 && matches!(state.phase, HudPhase::Recording) {
                        let right_hint = if state.scroll_switch_enabled {
                            format!("{} / {}  ·  {}", sel + 1, total, state.scroll_hint)
                        } else {
                            format!("{} / {}  ·  Click to switch", sel + 1, total)
                        };
                        let hint_w =
                            measure_text_width(font_system, &right_hint, 10.5, Weight::SEMIBOLD)
                                .min(inner_w - 80.0);
                        let hint_x = inner_x + inner_w - hint_w;
                        draw_text(
                            &mut pixmap,
                            font_system,
                            swash_cache,
                            &right_hint,
                            hint_x * s,
                            (cur_y + 3.5) * s,
                            (hint_w + 4.0) * s,
                            15.0 * s,
                            10.5 * s,
                            13.0 * s,
                            Weight::SEMIBOLD,
                            TextColor::rgba(165, 180, 252, 235),
                            false,
                        );
                    }
                    cur_y += 24.0;

                    let show_list = matches!(state.phase, HudPhase::Recording) && total > 1;
                    let (rows, hidden) = if show_list {
                        visible_session_window(total, sel)
                    } else {
                        (vec![sel], 0)
                    };

                    for (pos, idx) in rows.iter().enumerate() {
                        if pos > 0 {
                            cur_y += 6.0;
                        }
                        let item = &state.sessions[*idx];
                        let is_selected = *idx == sel;
                        let is_hovered = anim.hover_session == Some(*idx);
                        let row_h = if is_selected {
                            selected_card_height(item)
                        } else {
                            38.0
                        };

                        if show_list {
                            layout.session_rects.push((
                                *idx,
                                HitRect {
                                    x: inner_x,
                                    y: cur_y,
                                    w: inner_w,
                                    h: row_h,
                                },
                            ));
                        }

                        draw_session_card(
                            &mut pixmap,
                            font_system,
                            swash_cache,
                            item,
                            inner_x,
                            cur_y,
                            inner_w,
                            row_h,
                            s,
                            is_selected,
                            is_hovered,
                        );
                        cur_y += row_h;
                    }

                    if hidden > 0 {
                        draw_text(
                            &mut pixmap,
                            font_system,
                            swash_cache,
                            &format!("+{hidden} more open session(s) — keep scrolling"),
                            (inner_x + 4.0) * s,
                            (cur_y + 5.0) * s,
                            inner_w * s,
                            14.0 * s,
                            10.5 * s,
                            13.0 * s,
                            Weight::NORMAL,
                            TextColor::rgba(148, 163, 184, 175),
                            false,
                        );
                    }
                }
            }
        }

        Some((pixmap, layout))
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_session_card(
        pixmap: &mut Pixmap,
        font_system: &mut FontSystem,
        swash_cache: &mut SwashCache,
        item: &HudSessionItem,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        s: f32,
        is_selected: bool,
        is_hovered: bool,
    ) {
        let (bg, border) = if is_selected {
            (
                Color::from_rgba8(99, 102, 241, 38),
                Color::from_rgba8(129, 140, 248, 148),
            )
        } else if is_hovered {
            (
                Color::from_rgba8(35, 41, 56, 215),
                Color::from_rgba8(255, 255, 255, 42),
            )
        } else {
            (
                Color::from_rgba8(24, 28, 38, 195),
                Color::from_rgba8(255, 255, 255, 18),
            )
        };

        fill_rounded_rect(pixmap, x * s, y * s, w * s, h * s, 10.0 * s, bg);
        stroke_rounded_rect(
            pixmap,
            (x + 0.5) * s,
            (y + 0.5) * s,
            (w - 1.0) * s,
            (h - 1.0) * s,
            10.0 * s,
            (if is_selected { 1.2 } else { 0.8 }) * s,
            border,
        );

        if is_selected {
            fill_rounded_rect(
                pixmap,
                (x + 4.0) * s,
                (y + 8.0) * s,
                3.0 * s,
                (h - 16.0).max(10.0) * s,
                1.5 * s,
                Color::from_rgba8(129, 140, 248, 255),
            );
        }

        let status_dot = match item.status_kind {
            HudStatusKind::Idle => Color::from_rgba8(52, 211, 153, 255),
            HudStatusKind::Running => Color::from_rgba8(251, 191, 36, 255),
            HudStatusKind::Attention => Color::from_rgba8(251, 146, 60, 255),
            HudStatusKind::Detached => Color::from_rgba8(148, 163, 184, 210),
        };
        let status_text_col = match item.status_kind {
            HudStatusKind::Idle => TextColor::rgba(110, 231, 183, 235),
            HudStatusKind::Running => TextColor::rgba(253, 224, 71, 235),
            HudStatusKind::Attention => TextColor::rgba(253, 186, 116, 240),
            HudStatusKind::Detached => TextColor::rgba(148, 163, 184, 210),
        };

        let left_pad = if is_selected { 16.0 } else { 13.0 };
        let dot_y = if is_selected { y + 16.0 } else { y + 12.5 };
        fill_circle(pixmap, (x + left_pad) * s, dot_y * s, 3.5 * s, status_dot);

        let badge_text = if item.was_last_focused && is_selected {
            format!("{} · focused", item.status_label)
        } else {
            item.status_label.to_string()
        };
        let badge_text_w = measure_text_width(font_system, &badge_text, 9.8, Weight::SEMIBOLD);
        let badge_w = (badge_text_w + 15.0).ceil();
        let badge_x = x + w - badge_w - 10.0;
        let badge_y = if is_selected { y + 7.5 } else { y + 4.5 };

        fill_rounded_rect(
            pixmap,
            badge_x * s,
            badge_y * s,
            badge_w * s,
            17.0 * s,
            8.5 * s,
            Color::from_rgba8(255, 255, 255, 15),
        );
        draw_text(
            pixmap,
            font_system,
            swash_cache,
            &badge_text,
            (badge_x + (badge_w - badge_text_w) * 0.5) * s,
            (badge_y + 2.0) * s,
            (badge_text_w + 4.0) * s,
            14.0 * s,
            9.8 * s,
            12.5 * s,
            Weight::SEMIBOLD,
            status_text_col,
            false,
        );

        let title_x = x + left_pad + 10.0;
        let title_w = (badge_x - title_x - 8.0).max(90.0);
        let title_str = format!("{} · {}", item.workspace_label, item.title);
        let max_title_chars = ((title_w / 6.7) as usize).max(16);

        if is_selected {
            draw_text(
                pixmap,
                font_system,
                swash_cache,
                &truncate_chars(&title_str, max_title_chars),
                title_x * s,
                (y + 8.5) * s,
                title_w * s,
                17.0 * s,
                12.5 * s,
                16.0 * s,
                Weight::SEMIBOLD,
                TextColor::rgba(248, 250, 252, 255),
                false,
            );

            let mut line_y = y + 29.0;
            let preview_w = w - left_pad - 12.0;
            let max_preview_chars = ((preview_w / 5.9) as usize).max(24);
            if let Some(prompt) = item.latest_prompt.as_deref() {
                draw_text(
                    pixmap,
                    font_system,
                    swash_cache,
                    &truncate_chars(&format!("You: {prompt}"), max_preview_chars),
                    (x + left_pad) * s,
                    line_y * s,
                    preview_w * s,
                    15.0 * s,
                    11.0 * s,
                    14.5 * s,
                    Weight::NORMAL,
                    TextColor::rgba(203, 213, 225, 235),
                    false,
                );
                line_y += 17.0;
            }
            if let Some(reply) = item.latest_response.as_deref() {
                draw_text(
                    pixmap,
                    font_system,
                    swash_cache,
                    &truncate_chars(&format!("Borg: {reply}"), max_preview_chars),
                    (x + left_pad) * s,
                    line_y * s,
                    preview_w * s,
                    15.0 * s,
                    11.0 * s,
                    14.5 * s,
                    Weight::NORMAL,
                    TextColor::rgba(148, 163, 184, 210),
                    false,
                );
            }
        } else {
            draw_text(
                pixmap,
                font_system,
                swash_cache,
                &truncate_chars(&title_str, max_title_chars),
                title_x * s,
                (y + 5.0) * s,
                title_w * s,
                15.0 * s,
                11.5 * s,
                14.5 * s,
                Weight::MEDIUM,
                TextColor::rgba(203, 213, 225, 225),
                false,
            );
            let snippet = item
                .latest_prompt
                .as_deref()
                .map(|p| format!("You: {p}"))
                .or_else(|| {
                    item.latest_response
                        .as_deref()
                        .map(|r| format!("Borg: {r}"))
                });
            if let Some(snip) = snippet {
                let preview_w = w - left_pad - 12.0;
                let max_chars = ((preview_w / 5.7) as usize).max(24);
                draw_text(
                    pixmap,
                    font_system,
                    swash_cache,
                    &truncate_chars(&snip, max_chars),
                    (x + left_pad) * s,
                    (y + 21.0) * s,
                    preview_w * s,
                    14.0 * s,
                    10.5 * s,
                    13.5 * s,
                    Weight::NORMAL,
                    TextColor::rgba(148, 163, 184, 185),
                    false,
                );
            }
        }
    }

    fn blit_thumbnail(
        pixmap: &mut Pixmap,
        thumb: &HudThumbnail,
        dst_x: f32,
        dst_y: f32,
        scale: u32,
    ) {
        let pw = pixmap.width() as i32;
        let ph = pixmap.height() as i32;
        let pixels = pixmap.pixels_mut();
        let ox = (dst_x * scale as f32).round() as i32;
        let oy = (dst_y * scale as f32).round() as i32;
        let tw = thumb.width;
        let th = thumb.height;
        let out_w = (tw * scale) as i32;
        let out_h = (th * scale) as i32;

        for dy in 0..out_h {
            let py = oy + dy;
            if py < 0 || py >= ph {
                continue;
            }
            let sy = (dy as u32 / scale).min(th - 1);
            for dx in 0..out_w {
                let px = ox + dx;
                if px < 0 || px >= pw {
                    continue;
                }
                let sx = (dx as u32 / scale).min(tw - 1);
                let src_idx = ((sy * tw + sx) * 4) as usize;
                let sr = thumb.rgba[src_idx];
                let sg = thumb.rgba[src_idx + 1];
                let sb = thumb.rgba[src_idx + 2];
                let sa = thumb.rgba[src_idx + 3];
                if sa == 0 {
                    continue;
                }
                let dst_idx = (py * pw + px) as usize;
                let dst = pixels[dst_idx];
                if sa == 255 {
                    pixels[dst_idx] =
                        PremultipliedColorU8::from_rgba(sr, sg, sb, 255).unwrap_or(dst);
                } else {
                    let inv = 255u16 - u16::from(sa);
                    let r = (u16::from(sr) + (u16::from(dst.red()) * inv) / 255).min(255) as u8;
                    let g = (u16::from(sg) + (u16::from(dst.green()) * inv) / 255).min(255) as u8;
                    let b = (u16::from(sb) + (u16::from(dst.blue()) * inv) / 255).min(255) as u8;
                    let a = (u16::from(sa) + (u16::from(dst.alpha()) * inv) / 255).min(255) as u8;
                    pixels[dst_idx] = PremultipliedColorU8::from_rgba(r, g, b, a).unwrap_or(dst);
                }
            }
        }
    }

    fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
        let k = r * 0.552_284_8;
        let mut pb = PathBuilder::new();
        pb.move_to(x + r, y);
        pb.line_to(x + w - r, y);
        pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
        pb.line_to(x + w, y + h - r);
        pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
        pb.line_to(x + r, y + h);
        pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
        pb.line_to(x, y + r);
        pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
        pb.close();
        pb.finish()
    }

    fn fill_rounded_rect(
        pixmap: &mut Pixmap,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        color: Color,
    ) {
        if let Some(path) = rounded_rect_path(x, y, w, h, r) {
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = true;
            pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_rounded_rect(
        pixmap: &mut Pixmap,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        width: f32,
        color: Color,
    ) {
        if let Some(path) = rounded_rect_path(x, y, w, h, r) {
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = true;
            let stroke = Stroke {
                width,
                ..Stroke::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Color) {
        if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = true;
            pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    fn draw_close_icon(pixmap: &mut Pixmap, cx: f32, cy: f32, half: f32, width: f32, color: Color) {
        let mut pb = PathBuilder::new();
        pb.move_to(cx - half, cy - half);
        pb.line_to(cx + half, cy + half);
        pb.move_to(cx + half, cy - half);
        pb.line_to(cx - half, cy + half);
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = true;
            let stroke = Stroke {
                width,
                line_cap: tiny_skia::LineCap::Round,
                ..Stroke::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    fn measure_text_width(
        font_system: &mut FontSystem,
        text: &str,
        font_size: f32,
        weight: Weight,
    ) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let mut buffer = Buffer::new(font_system, Metrics::new(font_size, font_size * 1.25));
        buffer.set_wrap(font_system, Wrap::None);
        buffer.set_size(font_system, None, None);
        let attrs = Attrs::new().family(Family::SansSerif).weight(weight);
        buffer.set_text(font_system, text, &attrs, Shaping::Advanced);
        buffer.shape_until_scroll(font_system, false);
        buffer
            .layout_runs()
            .map(|run| run.line_w)
            .fold(0.0f32, f32::max)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        pixmap: &mut Pixmap,
        font_system: &mut FontSystem,
        swash_cache: &mut SwashCache,
        text: &str,
        x: f32,
        y: f32,
        max_w: f32,
        max_h: f32,
        font_size: f32,
        line_height: f32,
        weight: Weight,
        color: TextColor,
        wrap: bool,
    ) {
        if text.is_empty() || max_w <= 1.0 || max_h <= 1.0 {
            return;
        }
        let mut buffer = Buffer::new(font_system, Metrics::new(font_size, line_height));
        buffer.set_wrap(
            font_system,
            if wrap { Wrap::WordOrGlyph } else { Wrap::None },
        );
        buffer.set_size(font_system, Some(max_w), Some(max_h));
        let attrs = Attrs::new().family(Family::SansSerif).weight(weight);
        buffer.set_text(font_system, text, &attrs, Shaping::Advanced);
        buffer.shape_until_scroll(font_system, false);

        let pw = pixmap.width() as i32;
        let ph = pixmap.height() as i32;
        let ox = x.round() as i32;
        let oy = y.round() as i32;
        let clip_r = (x + max_w).ceil() as i32;
        let clip_b = (y + max_h).ceil() as i32;
        let pixels = pixmap.pixels_mut();

        buffer.draw(font_system, swash_cache, color, |gx, gy, gw, gh, c| {
            let a = c.a();
            if a == 0 {
                return;
            }
            let sr = u16::from(c.r());
            let sg = u16::from(c.g());
            let sb = u16::from(c.b());
            let sa = u16::from(a);
            let pr = (sr * sa + 127) / 255;
            let pg = (sg * sa + 127) / 255;
            let pb = (sb * sa + 127) / 255;
            let inv = 255u16 - sa;

            for dy in 0..gh as i32 {
                let py = oy + gy + dy;
                if py < oy || py >= clip_b || py < 0 || py >= ph {
                    continue;
                }
                for dx in 0..gw as i32 {
                    let px = ox + gx + dx;
                    if px < ox || px >= clip_r || px < 0 || px >= pw {
                        continue;
                    }
                    let idx = (py * pw + px) as usize;
                    let dst = pixels[idx];
                    let r = (pr + (u16::from(dst.red()) * inv + 127) / 255).min(255) as u8;
                    let g = (pg + (u16::from(dst.green()) * inv + 127) / 255).min(255) as u8;
                    let b = (pb + (u16::from(dst.blue()) * inv + 127) / 255).min(255) as u8;
                    let na = (sa + (u16::from(dst.alpha()) * inv + 127) / 255).min(255) as u8;
                    pixels[idx] = PremultipliedColorU8::from_rgba(r, g, b, na).unwrap_or(dst);
                }
            }
        });
    }

    fn truncate_chars(text: &str, max_chars: usize) -> String {
        let mut chars = text.chars();
        let taken: String = chars.by_ref().take(max_chars).collect();
        if chars.next().is_some() {
            let trimmed = taken.trim_end();
            format!("{trimmed}…")
        } else {
            taken
        }
    }

    /// Build a lightweight `FontSystem` containing only the sans-serif weights
    /// the HUD renders, avoiding `FontSystem::new()`'s full-system font scan
    /// (which can read >1 GB of fonts and trip the Wayland HUD startup timeout).
    pub(super) fn build_hud_font_system() -> FontSystem {
        let mut db = cosmic_text::fontdb::Database::new();
        let mut loaded_paths = HashSet::<PathBuf>::new();
        let mut primary_family: Option<String> = None;

        fn load_file(
            db: &mut cosmic_text::fontdb::Database,
            loaded_paths: &mut HashSet<PathBuf>,
            primary_family: &mut Option<String>,
            path: PathBuf,
        ) {
            if !path.is_file() || !loaded_paths.insert(path.clone()) {
                return;
            }
            if db.load_font_file(&path).is_ok() && primary_family.is_none() {
                *primary_family = db
                    .faces()
                    .next()
                    .and_then(|face| face.families.first())
                    .map(|(name, _)| name.clone());
            }
        }

        for pattern in [
            "sans-serif:weight=regular",
            "sans-serif:weight=medium",
            "sans-serif:weight=semibold",
            "sans-serif:weight=bold",
            "DejaVu Sans:weight=regular",
        ] {
            if let Ok(output) = Command::new("fc-match")
                .args(["-f", "%{file}\n", pattern])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                && output.status.success()
            {
                let raw = String::from_utf8_lossy(&output.stdout);
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    load_file(
                        &mut db,
                        &mut loaded_paths,
                        &mut primary_family,
                        PathBuf::from(trimmed),
                    );
                }
            }
        }

        if db.is_empty() {
            for candidate in [
                "/usr/share/fonts/noto/NotoSans-Regular.ttf",
                "/usr/share/fonts/noto/NotoSans-Medium.ttf",
                "/usr/share/fonts/noto/NotoSans-SemiBold.ttf",
                "/usr/share/fonts/noto/NotoSans-Bold.ttf",
                "/usr/share/fonts/TTF/DejaVuSans.ttf",
                "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
                "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
                "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
                "/usr/share/fonts/liberation/LiberationSans-Bold.ttf",
            ] {
                load_file(
                    &mut db,
                    &mut loaded_paths,
                    &mut primary_family,
                    PathBuf::from(candidate),
                );
            }
        }

        if db.is_empty() {
            return FontSystem::new();
        }
        if let Some(family) = primary_family {
            db.set_sans_serif_family(family);
        }
        FontSystem::new_with_locale_and_db("en-US".to_string(), db)
    }

    #[cfg(test)]
    pub(super) fn render_preview_png(
        state: &HudState,
        scale: u32,
        anim: RenderAnim,
        out_path: &std::path::Path,
    ) -> anyhow::Result<HudLayout> {
        let mut fs = build_hud_font_system();
        let mut sc = SwashCache::new();
        let (pixmap, layout) = render_hud_pixmap(state, scale, anim, &mut fs, &mut sc)
            .ok_or_else(|| anyhow::anyhow!("failed to render HUD pixmap"))?;
        pixmap.save_png(out_path)?;
        Ok(layout)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn sample_sessions() -> Vec<HudSessionItem> {
        vec![
            HudSessionItem {
                workspace_label: "abundance".to_string(),
                title: "Fix waterfall shader & specular aliasing".to_string(),
                status_label: "idle",
                status_kind: HudStatusKind::Idle,
                latest_prompt: Some(
                    "the water near the bridge looks too plastic at dusk".to_string(),
                ),
                latest_response: Some(
                    "Lowered fresnel roughness floor in water_pass.wgsl and softened dusk skybox reflection."
                        .to_string(),
                ),
                was_last_focused: true,
            },
            HudSessionItem {
                workspace_label: "abundance".to_string(),
                title: "FPS profiling & GPU pass budgets".to_string(),
                status_label: "running",
                status_kind: HudStatusKind::Running,
                latest_prompt: Some(
                    "improve fps and general performance without compromising fidelity".to_string(),
                ),
                latest_response: Some(
                    "Shadow cascade pass dropped from 3.4ms to 1.8ms; benchmarking foliage culling next."
                        .to_string(),
                ),
                was_last_focused: false,
            },
            HudSessionItem {
                workspace_label: "abundance".to_string(),
                title: "Terrain LOD seams on steep cliffs".to_string(),
                status_label: "idle",
                status_kind: HudStatusKind::Idle,
                latest_prompt: Some("cliff chunks pop when strafing near ridge".to_string()),
                latest_response: Some("Added skirt vertex blending along chunk borders.".to_string()),
                was_last_focused: false,
            },
        ]
    }

    #[test]
    fn hud_font_system_loads_targeted_sans_fonts_not_full_system_db() {
        let fs = wayland::build_hud_font_system();
        assert!(
            !fs.db().is_empty(),
            "HUD font system must load at least one face"
        );
        assert!(
            fs.db().len() <= 32,
            "HUD font system loaded {} faces; expected targeted sans-serif subset",
            fs.db().len()
        );
    }

    #[test]
    fn hud_renders_multi_session_recording_and_sent_states() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_dir = dir.path().to_path_buf();
        // Create a tiny synthetic landscape gradient image to verify rounded thumbnail compositing.
        let thumb_src = dir.path().join("sample.png");
        let mut img = image::RgbaImage::new(176, 100);
        for (x, y, px) in img.enumerate_pixels_mut() {
            let r = (36 + (x * 80 / 176)) as u8;
            let g = (84 + (y * 90 / 100)) as u8;
            let b = (118 + (x * 60 / 176)) as u8;
            *px = image::Rgba([r, g, b, 255]);
        }
        img.save(&thumb_src).expect("save sample thumb");
        let thumbnail = HudThumbnail::from_path(&thumb_src);
        assert!(thumbnail.is_some());

        let recording_state = HudState {
            phase: HudPhase::Recording,
            started_at: Instant::now(),
            capture_summary: "Screenshot captured".to_string(),
            frame_badge: None,
            context_badge: Some("+ game state".to_string()),
            thumbnail,
            sessions: sample_sessions(),
            selected_index: 0,
            scroll_switch_enabled: true,
            scroll_hint: "Scroll to switch".to_string(),
            action_hint: "Click MouseForward to send · Right-click / × to cancel".to_string(),
            transcript_preview: None,
            error_message: None,
            audio_path: None,
        };
        let rec_png = out_dir.join("hud-recording.png");
        let layout = wayland::render_preview_png(
            &recording_state,
            2,
            wayland::RenderAnim {
                elapsed_secs: 4.2,
                mic_level: 0.68,
                hover_cancel: false,
                hover_session: Some(1),
            },
            &rec_png,
        )
        .expect("render recording HUD");
        assert!(layout.cancel_rect.is_some());
        assert_eq!(layout.session_rects.len(), 3);
        assert!(rec_png.exists());

        let mut sent_state = recording_state;
        sent_state.phase = HudPhase::Sent;
        sent_state.action_hint = "Delivered to abundance".to_string();
        sent_state.transcript_preview = Some(
            "the shadow on that cliff rock flickers whenever I strafe past the river".to_string(),
        );
        let sent_png = out_dir.join("hud-sent.png");
        wayland::render_preview_png(&sent_state, 2, wayland::RenderAnim::default(), &sent_png)
            .expect("render sent HUD");
        assert!(sent_png.exists());
    }
}
