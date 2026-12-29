//! Follows the keyboard's modifiers while a switch-key gesture is held.
//!
//! sway reports a key binding when its key goes down, but no binding fires
//! when the modifiers of a chord come up. The client with the keyboard focus
//! is told about them, though. So while a gesture lasts, the daemon maps a
//! 1×1 transparent layer-shell surface that takes the keyboard exclusively
//! and follows the `modifiers` events it gets. sway still runs its bindings
//! for the keys pressed in the meantime: the surface sees the modifiers, the
//! daemon sees the bindings over IPC. Once the surface is destroyed, sway
//! gives the focus back to what had it before.

use log::{debug, info};
use std::error::Error;
use std::io::ErrorKind;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use wayland_client::{
    backend::WaylandError,
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{
        wl_buffer::WlBuffer,
        wl_compositor::WlCompositor,
        wl_keyboard::{self, WlKeyboard},
        wl_registry::WlRegistry,
        wl_seat::{self, WlSeat},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

/// What the watch reports.
#[derive(Debug, PartialEq, Eq)]
pub enum Seen {
    /// The modifiers held down, as an XKB modifier mask, while the surface
    /// has the keyboard focus. The first report follows the focus.
    Modifiers(u32),
    /// The surface lost the keyboard focus, or sway closed it.
    Lost,
}

struct Surface {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    focused: bool,
}

struct State {
    /// A transparent pixel, the surface's content.
    buffer: WlBuffer,
    surface: Option<Surface>,
    keyboard: Option<WlKeyboard>,
    seen: Vec<Seen>,
}

pub struct ModifierWatch {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    compositor: WlCompositor,
    layer_shell: ZwlrLayerShellV1,
}

impl ModifierWatch {
    /// Connect to the compositor of `WAYLAND_DISPLAY`. Fails without one, or
    /// when it lacks a global the watch needs.
    pub fn connect() -> Result<ModifierWatch, Box<dyn Error>> {
        let connection = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
        let qh = queue.handle();
        let compositor: WlCompositor = globals.bind(&qh, 1..=4, ())?;
        let layer_shell: ZwlrLayerShellV1 = globals.bind(&qh, 1..=4, ())?;
        let shm: WlShm = globals.bind(&qh, 1..=1, ())?;
        let _seat: WlSeat = globals.bind(&qh, 1..=5, ())?;

        let name = b"regolith-inputd\0";
        // SAFETY: `name` is NUL-terminated; memfd_create returns a new
        // descriptor or -1.
        let fd = unsafe { libc::memfd_create(name.as_ptr().cast(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: the descriptor was just created and is owned here only.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: a valid descriptor; four zero bytes are a transparent pixel.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), 4) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let pool = shm.create_pool(fd.as_fd(), 4, &qh, ());
        let buffer = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &qh, ());
        pool.destroy();

        let mut state = State {
            buffer,
            surface: None,
            keyboard: None,
            seen: Vec::new(),
        };
        // The seat's capabilities, so its keyboard is there when needed.
        queue.roundtrip(&mut state)?;
        info!("Following the keyboard's modifiers through the compositor");
        Ok(ModifierWatch {
            connection,
            queue,
            state,
            compositor,
            layer_shell,
        })
    }

    /// The connection's descriptor, to poll for events.
    pub fn fd(&self) -> RawFd {
        self.connection.backend().poll_fd().as_raw_fd()
    }

    /// Map the surface, unless it is mapped already. The modifiers are
    /// reported once it has the keyboard focus.
    pub fn show(&mut self) -> Result<(), Box<dyn Error>> {
        if self.state.surface.is_some() {
            return Ok(());
        }
        let qh = self.queue.handle();
        let surface = self.compositor.create_surface(&qh, ());
        let layer = self.layer_shell.get_layer_surface(
            &surface,
            None,
            Layer::Overlay,
            String::from("regolith-inputd"),
            &qh,
            (),
        );
        layer.set_size(1, 1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        // The first commit has no content: sway answers with a configure.
        surface.commit();
        self.state.surface = Some(Surface {
            surface,
            layer,
            focused: false,
        });
        self.queue.flush()?;
        Ok(())
    }

    /// Destroy the surface, and wait until the compositor has handled it:
    /// the keyboard focus is back where it was when this returns.
    pub fn hide(&mut self) -> Result<(), Box<dyn Error>> {
        if let Some(Surface { surface, layer, .. }) = self.state.surface.take() {
            layer.destroy();
            surface.destroy();
            self.queue.roundtrip(&mut self.state)?;
            self.state.seen.clear();
        }
        Ok(())
    }

    /// Read and handle what the compositor sent; return what was seen.
    pub fn dispatch(&mut self) -> Result<Vec<Seen>, Box<dyn Error>> {
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        self.queue.flush()?;
        Ok(std::mem::take(&mut self.state.seen))
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            let has_keyboard = capabilities.contains(wl_seat::Capability::Keyboard);
            match state.keyboard.take() {
                None if has_keyboard => state.keyboard = Some(seat.get_keyboard(qh, ())),
                Some(keyboard) if !has_keyboard => {
                    if keyboard.version() >= 3 {
                        keyboard.release();
                    }
                }
                keyboard => state.keyboard = keyboard,
            }
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(mapped) = state.surface.as_mut() else {
            return;
        };
        match event {
            wl_keyboard::Event::Enter { surface, .. } if surface == mapped.surface => {
                debug!("Switch-key surface has the keyboard focus");
                mapped.focused = true;
            }
            wl_keyboard::Event::Leave { surface, .. } if surface == mapped.surface => {
                if mapped.focused {
                    mapped.focused = false;
                    state.seen.push(Seen::Lost);
                }
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } if mapped.focused => {
                state.seen.push(Seen::Modifiers(mods_depressed));
            }
            // The keymap's descriptor is closed as it is dropped.
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(mapped) = state.surface.as_ref().filter(|s| &s.layer == layer) else {
            return;
        };
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer.ack_configure(serial);
                mapped.surface.attach(Some(&state.buffer), 0, 0);
                mapped.surface.commit();
            }
            zwlr_layer_surface_v1::Event::Closed => state.seen.push(Seen::Lost),
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ZwlrLayerShellV1);
