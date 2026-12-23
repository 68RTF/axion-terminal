use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};
use wayland_client::backend::WaylandError;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};

use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::presentation_time::client::{wp_presentation, wp_presentation_feedback};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1, zwp_primary_selection_device_v1,
    zwp_primary_selection_offer_v1, zwp_primary_selection_source_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use xkbcommon::xkb;

use crate::input::Modifiers;
use crate::telemetry::now_ns;

#[derive(Clone, Copy, Debug)]
pub struct PresentationEvent {
    pub commit_ns: u64,
    pub presented_ns: u64,
    pub latency_us: u64,
    pub refresh_ns: u32,
    pub flags: u32,
}

pub const MAX_PRESENTATION_SAMPLES: usize = 16_384;

#[derive(Clone, Debug)]
pub struct KeyEvent {
    pub sym: xkb::Keysym,
    pub fallback_sym: xkb::Keysym,
    pub utf8: String,
    pub mods: Modifiers,
    pub pressed: bool,
    pub repeatable: bool,
    pub keycode: u32,
    pub recv_ns: u64,
}

#[derive(Clone, Copy, Debug)]
pub enum PointerEvent {
    Motion { x: f64, y: f64 },
    Button { button: u32, pressed: bool, serial: u32, time_ms: u32 },
    AxisVertical { value: f64 },
    Cancel,
}

#[derive(Clone, Debug)]
pub enum InputEvent {
    Key(KeyEvent),
    Pointer(PointerEvent, Modifiers),
}

pub struct WaylandState {
    pub compositor: Option<wl_compositor::WlCompositor>,
    pub shm: Option<wl_shm::WlShm>,
    pub xdg_wm_base: Option<xdg_wm_base::XdgWmBase>,
    pub seat: Option<wl_seat::WlSeat>,
    seat_global: Option<u32>,
    pub keyboard: Option<wl_keyboard::WlKeyboard>,
    pub pointer: Option<wl_pointer::WlPointer>,
    pub data_dev_mgr: Option<wl_data_device_manager::WlDataDeviceManager>,
    pub data_device: Option<wl_data_device::WlDataDevice>,
    pub primary_mgr: Option<zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1>,
    pub primary_dev: Option<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1>,
    pub presentation: Option<wp_presentation::WpPresentation>,
    pub presentation_clock_id: Option<u32>,
    pub fractional_mgr: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    pub viewporter: Option<wp_viewporter::WpViewporter>,
    pub deco_mgr: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,

    pub surface: Option<wl_surface::WlSurface>,
    pub xdg_surface: Option<xdg_surface::XdgSurface>,
    pub xdg_toplevel: Option<xdg_toplevel::XdgToplevel>,
    pub fractional_scale: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    pub viewport: Option<wp_viewport::WpViewport>,
    pub decoration: Option<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>,

    pub configured: bool,
    pub closed: bool,
    pub focused: bool,
    pub focus_changed: Option<bool>,
    pub pending_logical_w: u32,
    pub pending_logical_h: u32,
    pub logical_w: u32,
    pub logical_h: u32,
    pub resized: bool,
    pub scale_120: u32,
    pub scale_changed: bool,

    pub frame_callback_pending: bool,
    pub frame_done_count: u64,
    pub last_present_ns: u64,
    pub last_refresh_ns: u32,

    pub repeat_cancelled: bool,
    pub repeat_rate: u32,
    pub repeat_delay_ms: u64,
    pub last_serial: u32,

    pub presentations: VecDeque<PresentationEvent>,
    pub trace_presentations: bool,
    pub invalid_presentations: u64,
    pub trace_discards: bool,
    pub discarded_commits: Vec<u64>,
    pub discarded_presentations: u64,
    pub input_events: VecDeque<InputEvent>,

    // Clipboard & Primary Selection state
    pub clipboard_offer: Option<wl_data_offer::WlDataOffer>,
    transfers: Transfers,
    pub clipboard_source: Option<wl_data_source::WlDataSource>,
    pub primary_offer: Option<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1>,
    pub primary_source: Option<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1>,

    xkb_ctx: xkb::Context,
    xkb_keymap: Option<xkb::Keymap>,
    xkb_state: Option<xkb::State>,
    pub modifiers: Modifiers,
}

impl WaylandState {
    fn new(init_w: u32, init_h: u32) -> Self {
        Self {
            compositor: None,
            shm: None,
            xdg_wm_base: None,
            seat: None,
            seat_global: None,
            keyboard: None,
            pointer: None,
            data_dev_mgr: None,
            data_device: None,
            primary_mgr: None,
            primary_dev: None,
            presentation: None,
            presentation_clock_id: None,
            fractional_mgr: None,
            viewporter: None,
            deco_mgr: None,
            surface: None,
            xdg_surface: None,
            xdg_toplevel: None,
            fractional_scale: None,
            viewport: None,
            decoration: None,
            configured: false,
            closed: false,
            focused: true,
            focus_changed: None,
            pending_logical_w: init_w,
            pending_logical_h: init_h,
            logical_w: init_w,
            logical_h: init_h,
            resized: false,
            scale_120: 120,
            scale_changed: false,
            frame_callback_pending: false,
            frame_done_count: 0,
            last_present_ns: 0,
            last_refresh_ns: 6_944_444,
            repeat_cancelled: false,
            repeat_rate: 25,
            repeat_delay_ms: 400,
            last_serial: 0,
            presentations: VecDeque::with_capacity(256),
            trace_presentations: true,
            invalid_presentations: 0,
            trace_discards: false,
            discarded_commits: Vec::new(),
            discarded_presentations: 0,
            input_events: VecDeque::new(),
            clipboard_offer: None,
            transfers: Transfers::default(),
            clipboard_source: None,
            primary_offer: None,
            primary_source: None,
            xkb_ctx: xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            xkb_keymap: None,
            xkb_state: None,
            modifiers: Modifiers::default(),
        }
    }

    fn cancel_repeat(&mut self) {
        self.repeat_cancelled = true;
        // A leave followed by enter can arrive in the same dispatch batch.
        for event in &mut self.input_events {
            if let InputEvent::Key(ev) = event { ev.repeatable = false; }
        }
    }

    fn queue_pointer(&mut self, event: PointerEvent) {
        self.input_events.push_back(InputEvent::Pointer(event, self.modifiers));
    }

    pub fn pending_release(&self, code: u32) -> bool {
        self.input_events.iter().any(|e| matches!(e, InputEvent::Key(k) if !k.pressed && k.keycode == code))
    }

    fn keyboard_leave(&mut self) {
        self.queue_pointer(PointerEvent::Cancel);
        self.cancel_repeat();
        self.focused = false;
        self.focus_changed = Some(false);
        self.modifiers = Modifiers::default();
    }

    fn remove_keyboard(&mut self) {
        if let Some(keyboard) = self.keyboard.take() {
            self.keyboard_leave();
            self.xkb_state = None;
            self.xkb_keymap = None;
            if keyboard.version() >= 3 {
                keyboard.release();
            }
        }
    }

    #[inline]
    pub fn scale_factor(&self) -> f64 {
        (self.scale_120 as f64) / 120.0
    }

    #[inline]
    pub fn physical_size(&self) -> (u32, u32) {
        let pw = ((self.logical_w as f64) * self.scale_factor()).round().max(1.0) as u32;
        let ph = ((self.logical_h as f64) * self.scale_factor()).round().max(1.0) as u32;
        (pw, ph)
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_wm_base" => {
                    state.xdg_wm_base = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat_global = Some(name);
                    state.seat = Some(registry.bind(name, version.min(7), qh, ()));
                }
                "wl_data_device_manager" => {
                    state.data_dev_mgr = Some(registry.bind(name, version.min(3), qh, ()));
                }
                "zwp_primary_selection_device_manager_v1" => {
                    state.primary_mgr = Some(registry.bind(name, 1, qh, ()));
                }
                "wp_presentation" => {
                    state.presentation = Some(registry.bind(name, version.min(2), qh, ()));
                }
                "wp_fractional_scale_manager_v1" => {
                    state.fractional_mgr = Some(registry.bind(name, 1, qh, ()));
                }
                "wp_viewporter" => {
                    state.viewporter = Some(registry.bind(name, 1, qh, ()));
                }
                "zxdg_decoration_manager_v1" => {
                    state.deco_mgr = Some(registry.bind(name, 1, qh, ()));
                }
                _ => {}
            }
        } else if let wl_registry::Event::GlobalRemove { name } = event {
            if state.seat_global == Some(name) {
                state.seat_global = None;
                state.remove_keyboard();
                if let Some(pointer) = state.pointer.take() {
                    state.queue_pointer(PointerEvent::Cancel);
                    if pointer.version() >= 3 { pointer.release(); }
                }
                if let Some(seat) = state.seat.take() {
                    if seat.version() >= 5 { seat.release(); }
                }
            }
        }
    }
}

macro_rules! noop_dispatch {
    ($($ty:ty),*) => {
        $(
            impl Dispatch<$ty, ()> for WaylandState {
                fn event(_: &mut Self, _: &$ty, _: <$ty as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
            }
        )*
    };
}

noop_dispatch!(
    wl_compositor::WlCompositor,
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
    wl_data_device_manager::WlDataDeviceManager,
    zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_viewporter::WpViewporter,
    wp_viewport::WpViewport,
    zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1
);

impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for WaylandState {
    fn event(_: &mut Self, _: &wl_buffer::WlBuffer, event: wl_buffer::Event,
             busy: &Arc<AtomicBool>, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = event {
            busy.store(false, Ordering::Release);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for WaylandState {
    fn event(state: &mut Self, _: &wl_callback::WlCallback, event: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = event {
            state.frame_callback_pending = false;
            state.frame_done_count += 1;
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WaylandState {
    fn event(_: &mut Self, wm: &xdg_wm_base::XdgWmBase, event: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for WaylandState {
    fn event(state: &mut Self, surf: &xdg_surface::XdgSurface, event: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            surf.ack_configure(serial);
            state.configured = true;
            if state.pending_logical_w > 0 && state.pending_logical_h > 0 {
                if state.pending_logical_w != state.logical_w || state.pending_logical_h != state.logical_h {
                    state.logical_w = state.pending_logical_w;
                    state.logical_h = state.pending_logical_h;
                    state.resized = true;
                }
            }
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for WaylandState {
    fn event(state: &mut Self, _: &xdg_toplevel::XdgToplevel, event: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                if width > 0 && height > 0 {
                    state.pending_logical_w = width as u32;
                    state.pending_logical_h = height as u32;
                }
            }
            xdg_toplevel::Event::Close => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandState {
    fn event(state: &mut Self, seat: &wl_seat::WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event {
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if !caps.contains(wl_seat::Capability::Keyboard) {
                state.remove_keyboard();
            }
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if !caps.contains(wl_seat::Capability::Pointer) {
                if let Some(pointer) = state.pointer.take() {
                    state.queue_pointer(PointerEvent::Cancel);
                    if pointer.version() >= 3 {
                        pointer.release();
                    }
                }
            }
        }
    }
}

fn load_keymap(ctx: &xkb::Context, fd: OwnedFd, size: u32) -> Option<xkb::Keymap> {
    use std::os::unix::fs::FileExt;
    // Own a bounded copy. The compositor may close or truncate the backing
    // file, and xkbcommon's fd adapter subtracts one from an unchecked size.
    if !(2..=16 * 1024 * 1024).contains(&size) {
        return None;
    }
    let file = std::fs::File::from(fd);
    if file.metadata().ok()?.len() < u64::from(size) {
        return None;
    }
    let mut bytes = vec![0; size as usize];
    file.read_exact_at(&mut bytes, 0).ok()?;
    if bytes.pop() != Some(0) || bytes.contains(&0) {
        return None;
    }
    xkb::Keymap::new_from_string(ctx, String::from_utf8(bytes).ok()?,
        xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS)
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandState {
    fn event(state: &mut Self, keyboard: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if state.keyboard.as_ref() != Some(keyboard) {
            return;
        }
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                state.cancel_repeat();
                state.xkb_state = None;
                state.xkb_keymap = None;
                state.modifiers = Modifiers::default();
                if format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                    if let Some(km) = load_keymap(&state.xkb_ctx, fd, size) {
                        state.xkb_state = Some(xkb::State::new(&km));
                        state.xkb_keymap = Some(km);
                    }
                }
            }
            wl_keyboard::Event::Enter { serial, .. } => {
                state.last_serial = serial;
                state.focused = true;
                state.focus_changed = Some(true);
            }
            wl_keyboard::Event::Leave { serial, .. } => {
                state.last_serial = serial;
                state.keyboard_leave();
            }
            wl_keyboard::Event::Modifiers { mods_depressed, mods_latched, mods_locked, group, .. } => {
                if let Some(st) = &mut state.xkb_state {
                    st.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                    state.modifiers = Modifiers {
                        shift: st.mod_name_is_active(xkb::MOD_NAME_SHIFT, xkb::STATE_MODS_EFFECTIVE),
                        ctrl: st.mod_name_is_active(xkb::MOD_NAME_CTRL, xkb::STATE_MODS_EFFECTIVE),
                        alt: st.mod_name_is_active(xkb::MOD_NAME_ALT, xkb::STATE_MODS_EFFECTIVE),
                        logo: st.mod_name_is_active(xkb::MOD_NAME_LOGO, xkb::STATE_MODS_EFFECTIVE),
                    };
                }
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                if rate <= 0 {
                    state.cancel_repeat();
                }
                state.repeat_rate = rate.max(0) as u32;
                state.repeat_delay_ms = delay.max(0) as u64;
            }
            wl_keyboard::Event::Key { serial, key, state: ks, .. } => {
                let recv_ns = now_ns();
                state.last_serial = serial;
                let pressed = ks == WEnum::Value(wl_keyboard::KeyState::Pressed);
                if let Some(st) = &state.xkb_state {
                    let Some(code) = key.checked_add(8) else { return };
                    let kc = xkb::Keycode::new(code);
                    let sym = st.key_get_one_sym(kc);
                    let fallback_sym = state
                        .xkb_keymap
                        .as_ref()
                        .and_then(|km| km.key_get_syms_by_level(kc, 0, 0).first().copied())
                        .unwrap_or(sym);
                    let utf8 = if pressed { st.key_get_utf8(kc) } else { String::new() };
                    state.input_events.push_back(InputEvent::Key(KeyEvent {
                        sym,
                        fallback_sym,
                        utf8,
                        mods: state.modifiers,
                        pressed,
                        repeatable: pressed && state.focused && state.repeat_rate > 0
                            && state.xkb_keymap.as_ref().is_some_and(|km| km.key_repeats(kc)),
                        keycode: key,
                        recv_ns,
                    }));
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WaylandState {
    fn event(state: &mut Self, _: &wl_pointer::WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_pointer::Event::Leave { .. } => state.queue_pointer(PointerEvent::Cancel),
            wl_pointer::Event::Enter { surface_x, surface_y, .. }
            | wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                state.queue_pointer(PointerEvent::Motion { x: surface_x, y: surface_y });
            }
            wl_pointer::Event::Button { serial, time, button, state: bs } => {
                state.last_serial = serial;
                let pressed = bs == WEnum::Value(wl_pointer::ButtonState::Pressed);
                state.queue_pointer(PointerEvent::Button {
                    button,
                    pressed,
                    serial,
                    time_ms: time,
                });
            }
            wl_pointer::Event::Axis { axis: WEnum::Value(wl_pointer::Axis::VerticalScroll), value, .. } => {
                state.queue_pointer(PointerEvent::AxisVertical { value });
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for WaylandState {
    fn event(state: &mut Self, _: &wl_data_device::WlDataDevice, event: wl_data_device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_data_device::Event::Selection { id } = event {
            if let Some(old) = state.clipboard_offer.take() {
                old.destroy();
            }
            state.clipboard_offer = id;
        }
    }

    wayland_client::event_created_child!(WaylandState, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, OfferedMime::default()),
    ]);
}

const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
pub(crate) const MAX_TRANSFER_BYTES: usize = 8 * 1024 * 1024;
const MAX_TRANSFERS: usize = 4;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct OfferedMime(parking_lot::Mutex<Option<String>>);

impl OfferedMime {
    fn offer(&self, mime: String) {
        let rank = |s: &str| TEXT_MIMES.iter().position(|m| m.eq_ignore_ascii_case(s));
        let Some(priority) = rank(&mime) else { return };
        let mut current = self.0.lock();
        if current.as_deref().and_then(rank).is_none_or(|old| priority < old) {
            *current = Some(mime);
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, OfferedMime> for WaylandState {
    fn event(_: &mut Self, _: &wl_data_offer::WlDataOffer, event: wl_data_offer::Event,
             offered: &OfferedMime, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            offered.offer(mime_type);
        }
    }
}

impl Dispatch<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, OfferedMime> for WaylandState {
    fn event(_: &mut Self, _: &zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1,
             event: zwp_primary_selection_offer_v1::Event, offered: &OfferedMime,
             _: &Connection, _: &QueueHandle<Self>) {
        if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = event {
            offered.offer(mime_type);
        }
    }
}

fn nonblocking(fd: OwnedFd) -> io::Result<File> {
    let raw = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(File::from(fd))
}

struct Paste {
    pipe: File,
    bytes: Vec<u8>,
    deadline: Instant,
}

impl Paste {
    // Limit work per dispatch even when the source keeps the pipe readable.
    fn advance(&mut self, now: Instant) -> io::Result<Option<String>> {
        if now >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut chunk = [0; 16384];
        match self.pipe.read(&mut chunk) {
            Ok(0) => String::from_utf8(std::mem::take(&mut self.bytes))
                .map(Some).map_err(|_| io::ErrorKind::InvalidData.into()),
            Ok(n) if self.bytes.len() + n <= MAX_TRANSFER_BYTES => {
                self.bytes.extend_from_slice(&chunk[..n]);
                Ok(None)
            }
            Ok(_) => Err(io::ErrorKind::InvalidData.into()),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

struct SendText {
    pipe: File,
    text: Arc<String>,
    offset: usize,
    deadline: Instant,
}

impl SendText {
    fn pending(&mut self, now: Instant) -> bool {
        if now >= self.deadline {
            return false;
        }
        let bytes = self.text.as_bytes();
        let end = bytes.len().min(self.offset + 65536);
        match self.pipe.write(&bytes[self.offset..end]) {
            Ok(0) => false,
            Ok(n) => {
                self.offset += n;
                self.offset < bytes.len()
            }
            Err(e) => matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted),
        }
    }
}

#[derive(Default)]
struct Transfers {
    reads: VecDeque<Paste>,
    writes: Vec<SendText>,
    ready: VecDeque<String>,
}

impl Transfers {
    fn receive(&mut self) -> io::Result<OwnedFd> {
        if self.reads.len() + self.ready.len() >= MAX_TRANSFERS {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let mut fds = [-1; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let input = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let output = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        // Do not change the flags on the other client's end of the pipe.
        self.reads.push_back(Paste {
            pipe: nonblocking(input)?, bytes: Vec::new(), deadline: Instant::now() + TRANSFER_TIMEOUT,
        });
        Ok(output)
    }

    fn send(&mut self, mime: &str, fd: OwnedFd, text: &Arc<String>) {
        if !TEXT_MIMES.contains(&mime) || self.writes.len() >= MAX_TRANSFERS || text.len() > MAX_TRANSFER_BYTES {
            return;
        }
        if let Ok(pipe) = nonblocking(fd) {
            self.writes.push(SendText {
                pipe, text: Arc::clone(text), offset: 0, deadline: Instant::now() + TRANSFER_TIMEOUT,
            });
        }
    }

    fn progress(&mut self) {
        let now = Instant::now();
        self.writes.retain_mut(|tx| tx.pending(now));
        // Complete requests in order, never paste a partial or timed-out result.
        if let Some(rx) = self.reads.front_mut() {
            match rx.advance(now) {
                Ok(None) => return,
                Ok(Some(text)) => self.ready.push_back(text),
                Err(e) => eprintln!("clipboard transfer failed: {}", e.kind()),
            }
            self.reads.pop_front();
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, Arc<String>> for WaylandState {
    fn event(state: &mut Self, source: &wl_data_source::WlDataSource, event: wl_data_source::Event,
             text: &Arc<String>, _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => state.transfers.send(&mime_type, fd, text),
            wl_data_source::Event::Cancelled => {
                if state.clipboard_source.as_ref() == Some(source) {
                    state.clipboard_source = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, ()> for WaylandState {
    fn event(state: &mut Self, _: &zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, event: zwp_primary_selection_device_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let zwp_primary_selection_device_v1::Event::Selection { id } = event {
            if let Some(old) = state.primary_offer.take() {
                old.destroy();
            }
            state.primary_offer = id;
        }
    }

    wayland_client::event_created_child!(WaylandState, zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE => (zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, OfferedMime::default()),
    ]);
}

impl Dispatch<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1, Arc<String>> for WaylandState {
    fn event(state: &mut Self, source: &zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
             event: zwp_primary_selection_source_v1::Event, text: &Arc<String>,
             _: &Connection, _: &QueueHandle<Self>) {
        match event {
            zwp_primary_selection_source_v1::Event::Send { mime_type, fd } => state.transfers.send(&mime_type, fd, text),
            zwp_primary_selection_source_v1::Event::Cancelled => {
                if state.primary_source.as_ref() == Some(source) {
                    state.primary_source = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<wp_presentation::WpPresentation, ()> for WaylandState {
    fn event(state: &mut Self, _: &wp_presentation::WpPresentation, event: wp_presentation::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wp_presentation::Event::ClockId { clk_id } = event {
            state.presentation_clock_id = Some(clk_id);
        }
    }
}

fn presentation_ns(clock: Option<u32>, sec: u64, nsec: u32, commit_ns: u64) -> Option<u64> {
    if clock != Some(libc::CLOCK_MONOTONIC as u32) || nsec >= 1_000_000_000 {
        return None;
    }
    let ns = sec.checked_mul(1_000_000_000)?.checked_add(u64::from(nsec))?;
    (ns >= commit_ns).then_some(ns)
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, u64> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        commit_ns: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_presentation_feedback::Event::Presented { tv_sec_hi, tv_sec_lo, tv_nsec, refresh, flags, .. } => {
                let sec = ((tv_sec_hi as u64) << 32) | (tv_sec_lo as u64);
                let Some(pres_ns) = presentation_ns(state.presentation_clock_id, sec, tv_nsec, *commit_ns) else {
                    state.invalid_presentations += 1;
                    return;
                };
                let lat_ns = pres_ns - *commit_ns;
                state.last_present_ns = pres_ns;
                if refresh > 0 {
                    state.last_refresh_ns = refresh;
                }
                if state.trace_presentations {
                    if state.presentations.len() >= MAX_PRESENTATION_SAMPLES {
                        state.presentations.pop_front();
                    }
                    state.presentations.push_back(PresentationEvent {
                        commit_ns: *commit_ns,
                        presented_ns: pres_ns,
                        latency_us: lat_ns / 1000,
                        refresh_ns: refresh,
                        flags: u32::from(flags),
                    });
                }
            }
            wp_presentation_feedback::Event::Discarded => {
                state.discarded_presentations += 1;
                if state.trace_discards {
                    state.discarded_commits.push(*commit_ns);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for WaylandState {
    fn event(state: &mut Self, _: &wp_fractional_scale_v1::WpFractionalScaleV1, event: wp_fractional_scale_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if scale >= 60 && scale <= 480 && scale != state.scale_120 {
                state.scale_120 = scale;
                state.scale_changed = true;
            }
        }
    }
}

pub struct WaylandWindow {
    pub conn: Connection,
    pub queue: EventQueue<WaylandState>,
    pub qh: QueueHandle<WaylandState>,
    pub state: WaylandState,
}

impl WaylandWindow {
    pub fn connect(title: &str, app_id: &str, init_w: u32, init_h: u32) -> Result<Self, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("Wayland connect: {e}"))?;
        let display = conn.display();
        let mut queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let mut state = WaylandState::new(init_w, init_h);

        let _registry = display.get_registry(&qh, ());
        queue.roundtrip(&mut state).map_err(|e| format!("Wayland roundtrip: {e}"))?;

        let comp = state.compositor.as_ref().ok_or("wl_compositor missing")?.clone();
        let wm = state.xdg_wm_base.as_ref().ok_or("xdg_wm_base missing")?.clone();

        let surface = comp.create_surface(&qh, ());
        if let Some(fm) = &state.fractional_mgr {
            state.fractional_scale = Some(fm.get_fractional_scale(&surface, &qh, ()));
        }
        if let Some(vp) = &state.viewporter {
            state.viewport = Some(vp.get_viewport(&surface, &qh, ()));
        }
        let xdg_surf = wm.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surf.get_toplevel(&qh, ());
        toplevel.set_title(title.to_string());
        toplevel.set_app_id(app_id.to_string());
        if let Some(dm) = &state.deco_mgr {
            let deco = dm.get_toplevel_decoration(&toplevel, &qh, ());
            deco.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
            state.decoration = Some(deco);
        }
        if let (Some(seat), Some(ddm)) = (&state.seat, &state.data_dev_mgr) {
            state.data_device = Some(ddm.get_data_device(seat, &qh, ()));
        }
        if let (Some(seat), Some(pm)) = (&state.seat, &state.primary_mgr) {
            state.primary_dev = Some(pm.get_device(seat, &qh, ()));
        }

        surface.commit();
        state.surface = Some(surface);
        state.xdg_surface = Some(xdg_surf);
        state.xdg_toplevel = Some(toplevel);
        let window = Self { conn, queue, qh, state };
        window.flush()?;
        Ok(window)
    }

    pub fn wait_configured(&mut self) -> Result<(), String> {
        while !self.state.configured && !self.state.closed {
            self.poll_fds(&[], -1)?;
        }
        self.apply_viewport();
        Ok(())
    }

    pub fn apply_viewport(&self) {
        if let Some(vp) = &self.state.viewport {
            vp.set_destination(self.state.logical_w as i32, self.state.logical_h as i32);
        } else if let Some(surf) = &self.state.surface {
            if surf.version() >= 3 {
                let int_scale = self.state.scale_factor().round().clamp(1.0, 4.0) as i32;
                surf.set_buffer_scale(int_scale);
            }
        }
    }

    pub fn surface(&self) -> &wl_surface::WlSurface {
        self.state.surface.as_ref().unwrap()
    }

    pub fn shm(&self) -> Option<&wl_shm::WlShm> {
        self.state.shm.as_ref()
    }

    pub fn raw_display_ptr(&self) -> *mut c_void {
        self.conn.backend().display_ptr() as *mut c_void
    }

    pub fn set_title(&self, title: &str) {
        if let Some(tl) = &self.state.xdg_toplevel {
            tl.set_title(title.to_string());
        }
    }

    pub fn set_clipboard(&mut self, text: Arc<String>) -> bool {
        if let (Some(ddm), Some(dd)) = (&self.state.data_dev_mgr, &self.state.data_device) {
            if text.len() > MAX_TRANSFER_BYTES {
                eprintln!("clipboard selection exceeds size limit");
                return false;
            }
            let src = ddm.create_data_source(&self.qh, text);
            for mime in TEXT_MIMES {
                src.offer(mime.into());
            }
            dd.set_selection(Some(&src), self.state.last_serial);
            self.state.clipboard_source = Some(src);
            return true;
        }
        false
    }

    pub fn set_primary_selection(&mut self, text: Arc<String>) {
        if let (Some(pm), Some(pd)) = (&self.state.primary_mgr, &self.state.primary_dev) {
            if text.len() > MAX_TRANSFER_BYTES {
                eprintln!("primary selection exceeds size limit");
                return;
            }
            let src = pm.create_source(&self.qh, text);
            for mime in TEXT_MIMES {
                src.offer(mime.into());
            }
            pd.set_selection(Some(&src), self.state.last_serial);
            self.state.primary_source = Some(src);
        }
    }

    pub fn request_clipboard(&mut self) {
        if let Some(offer) = self.state.clipboard_offer.as_ref() {
            if let Some(mime) = offer.data::<OfferedMime>().and_then(|m| m.0.lock().clone()) {
                match self.state.transfers.receive() {
                    Ok(fd) => offer.receive(mime, fd.as_fd()),
                    Err(e) => eprintln!("clipboard request failed: {}", e.kind()),
                }
            }
        }
    }

    pub fn request_primary_selection(&mut self) {
        if let Some(offer) = self.state.primary_offer.as_ref() {
            if let Some(mime) = offer.data::<OfferedMime>().and_then(|m| m.0.lock().clone()) {
                match self.state.transfers.receive() {
                    Ok(fd) => offer.receive(mime, fd.as_fd()),
                    Err(e) => eprintln!("primary selection request failed: {}", e.kind()),
                }
            }
        }
    }

    pub fn take_paste(&mut self) -> Option<String> {
        self.state.transfers.ready.pop_front()
    }

    pub fn request_frame_callback(&mut self) {
        if !self.state.frame_callback_pending {
            self.surface().frame(&self.qh, ());
            self.state.frame_callback_pending = true;
        }
    }

    pub fn request_presentation_feedback(&self, commit_ns: u64) {
        if let Some(pres) = &self.state.presentation {
            let _ = pres.feedback(self.surface(), &self.qh, commit_ns);
        }
    }

    /// WouldBlock leaves data in the Wayland send buffer. Poll for writability
    /// only in that case, never continuously when the connection is idle.
    fn try_flush(&self) -> Result<bool, String> {
        loop {
            match self.conn.flush() {
                Ok(()) => return Ok(true),
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("Wayland flush: {e}")),
            }
        }
    }

    pub fn flush(&self) -> Result<(), String> {
        self.try_flush().map(|_| ())
    }

    pub fn dispatch_pending_and_read(&mut self) -> Result<usize, String> {
        self.poll_once(&[], 0).map(|(n, _)| n)
    }

    pub fn poll_fds(&mut self, extra_fds: &[RawFd], timeout_ms: i32) -> Result<u32, String> {
        self.poll_once(extra_fds, timeout_ms).map(|(_, mask)| mask)
    }

    fn poll_once(&mut self, extra_fds: &[RawFd], mut timeout_ms: i32) -> Result<(usize, u32), String> {
        if extra_fds.len() > u32::BITS as usize {
            return Err("poll mask exceeds 32 descriptors".into());
        }
        let mut dispatched = self.queue.dispatch_pending(&mut self.state)
            .map_err(|e| format!("dispatch_pending: {e}"))?;
        let Some(guard) = self.conn.prepare_read() else {
            // Events arrived between dispatch and prepare. Never sleep on them.
            dispatched += self.queue.dispatch_pending(&mut self.state)
                .map_err(|e| format!("dispatch before read: {e}"))?;
            self.flush()?;
            self.state.transfers.progress();
            return Ok((dispatched, 0));
        };
        let empty = libc::pollfd { fd: -1, events: 0, revents: 0 };
        let mut fds = [empty; 1 + 32 + 1 + MAX_TRANSFERS];
        fds[0].fd = guard.connection_fd().as_raw_fd();
        fds[0].events = libc::POLLIN;
        if !self.try_flush()? {
            fds[0].events |= libc::POLLOUT;
        }
        for (i, &fd) in extra_fds.iter().enumerate() {
            fds[i+1] = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        }
        let transfers = &self.state.transfers;
        if dispatched > 0 || !transfers.ready.is_empty() {
            timeout_ms = 0;
        }
        let mut n = 1 + extra_fds.len();
        let mut add_transfer = |fd, events, deadline: Instant| {
            fds[n] = libc::pollfd { fd, events, revents: 0 };
            n += 1;
            let ms = deadline.saturating_duration_since(Instant::now()).as_nanos().div_ceil(1_000_000) as i32;
            if timeout_ms < 0 || ms < timeout_ms {
                timeout_ms = ms;
            }
        };
        if let Some(rx) = transfers.reads.front() {
            add_transfer(rx.pipe.as_raw_fd(), libc::POLLIN, rx.deadline);
        }
        for tx in &transfers.writes {
            add_transfer(tx.pipe.as_raw_fd(), libc::POLLOUT, tx.deadline);
        }
        if unsafe { libc::poll(fds.as_mut_ptr(), n as libc::nfds_t, timeout_ms) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                return Ok((dispatched, 0));
            }
            return Err(format!("poll: {e}"));
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err("Wayland connection lost".into());
        }
        if fds[0].revents & libc::POLLIN != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                Err(e) => return Err(format!("Wayland read: {e}")),
            }
            dispatched += self.queue.dispatch_pending(&mut self.state)
                .map_err(|e| format!("dispatch after poll: {e}"))?;
        } else {
            drop(guard);
        }
        if fds[0].revents & libc::POLLOUT != 0 {
            self.flush()?;
        }
        let mut mask = 0u32;
        for (i, pfd) in fds[1..1+extra_fds.len()].iter().enumerate() {
            if pfd.revents & libc::POLLNVAL != 0 {
                return Err("invalid poll descriptor".into());
            }
            if pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                mask |= 1u32 << i;
            }
        }
        if !self.state.transfers.reads.is_empty() || !self.state.transfers.writes.is_empty() {
            self.state.transfers.progress();
        }
        Ok((dispatched, mask))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presentation_requires_valid_monotonic_time() {
        let clock = Some(libc::CLOCK_MONOTONIC as u32);
        assert_eq!(presentation_ns(clock, 1, 123, 0), Some(1_000_000_123));
        assert_eq!(presentation_ns(None, 1, 0, 0), None);
        assert_eq!(presentation_ns(Some(libc::CLOCK_REALTIME as u32), 1, 0, 0), None);
        assert_eq!(presentation_ns(clock, 0, 15, 16), None);
        assert_eq!(presentation_ns(clock, 0, 1_000_000_000, 0), None);
        assert_eq!(presentation_ns(clock, u64::MAX, 0, 0), None);
    }

    #[test]
    fn leaving_cancels_even_queued_repeat() {
        let mut state = WaylandState::new(1, 1);
        state.input_events.push_back(InputEvent::Key(KeyEvent {
            sym: xkb::Keysym::new(97), fallback_sym: xkb::Keysym::new(97), utf8: "a".into(), mods: Modifiers::default(),
            pressed: true, repeatable: true, keycode: 30, recv_ns: 0,
        }));
        state.keyboard_leave();
        assert!(state.repeat_cancelled && !state.focused);
        assert!(matches!(&state.input_events[0], InputEvent::Key(k) if !k.repeatable));
    }

    #[test]
    fn selection_is_bounded_and_self_paste_can_make_progress() {
        let mut transfers = Transfers::default();
        let text = Arc::new("x".repeat(256 * 1024));
        let out = transfers.receive().unwrap();
        transfers.send(TEXT_MIMES[0], out, &text);
        for _ in 0..1024 {
            transfers.progress();
            if !transfers.ready.is_empty() {
                break;
            }
        }
        assert_eq!(transfers.ready.pop_front().as_ref(), Some(text.as_ref()));
        assert!(transfers.reads.is_empty() && transfers.writes.is_empty());

        let mut stalled = File::from(transfers.receive().unwrap());
        stalled.write_all(b"partial").unwrap();
        transfers.progress();
        transfers.reads[0].deadline = Instant::now();
        transfers.progress();
        assert!(transfers.reads.is_empty() && transfers.ready.is_empty());
    }

    #[test]
    fn choose_only_advertised_text_mime() {
        let offer = OfferedMime::default();
        offer.offer("image/png".into());
        assert!(offer.0.lock().is_none());
        offer.offer("text/plain".into());
        offer.offer("text/plain;charset=UTF-8".into());
        offer.offer("UTF8_STRING".into());
        assert_eq!(offer.0.lock().as_deref(), Some("text/plain;charset=UTF-8"));
    }
}
