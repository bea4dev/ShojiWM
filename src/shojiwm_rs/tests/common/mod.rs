//! A compositor built from a Rust config, with no backend, and a real
//! Wayland client connected to its listening socket, both driven from the
//! test's thread.

#![allow(dead_code)]

pub mod keyboard;
pub mod mouse;
pub mod tablet;

use std::{
    fs::File,
    os::{fd::AsFd, unix::net::UnixStream},
    path::PathBuf,
    time::Duration,
};

use shojiwm_lib::state::ShojiWM;
use shojiwm_rs::{ConfigBuilder, RuntimeBoot, cli::CommonArgs};
use smithay::{
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{calloop::EventLoop, wayland_server::Display},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    protocol::{
        wl_buffer, wl_compositor, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_v1,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

pub struct Session {
    pub event_loop: EventLoop<'static, ShojiWM>,
    pub state: ShojiWM,
    pub connection: Connection,
    pub queue: EventQueue<Client>,
    pub client: Client,
    pub registry: wl_registry::WlRegistry,
    /// Backing files of shm buffers; their fds must outlive the requests.
    files: Vec<File>,
    _runtime_dir: PathBuf,
}

impl Session {
    pub fn new(setup: fn()) -> Self {
        // One directory per test binary; tests in a binary run on threads of
        // one process, so XDG_RUNTIME_DIR is shared and set once.
        let runtime_dir =
            std::env::temp_dir().join(format!("shoji-session-{}", std::process::id()));
        std::fs::create_dir_all(&runtime_dir).unwrap();
        // SAFETY: every test sets the same value before reading it.
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir) };

        let mut event_loop: EventLoop<ShojiWM> = EventLoop::try_new().unwrap();
        let display: Display<ShojiWM> = Display::new().unwrap();
        let args = CommonArgs::parse(&[], &[]);
        let boot = RuntimeBoot::new(Box::new(ConfigBuilder::new(setup)), &args);
        let mut state = ShojiWM::new(&mut event_loop, display, &boot);
        let output = Output::new(
            "TEST-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
                serial_number: String::new(),
            },
        );
        let mode = Mode {
            size: (1024, 768).into(),
            refresh: 60_000,
        };
        output.change_current_state(Some(mode), None, None, Some((0, 0).into()));
        output.set_preferred(mode);
        state.create_output_global(&output);
        state.space.map_output(&output, (0, 0));
        state.enable_initial_decoration_runtime();

        let socket = UnixStream::connect(runtime_dir.join(&state.socket_name)).unwrap();
        let connection = Connection::from_socket(socket).unwrap();
        let queue = connection.new_event_queue();
        let registry = connection.display().get_registry(&queue.handle(), ());
        let mut session = Self {
            event_loop,
            state,
            connection,
            queue,
            client: Client::default(),
            registry,
            files: Vec::new(),
            _runtime_dir: runtime_dir,
        };
        session.roundtrip();
        session
    }

    /// A few passes: the listener accepts the client on one, its requests are
    /// read on the next.
    pub fn roundtrip(&mut self) {
        for _ in 0..5 {
            self.connection.flush().unwrap();
            self.event_loop
                .dispatch(Some(Duration::from_millis(5)), &mut self.state)
                .unwrap();
            self.state.display_handle.flush_clients().unwrap();
            if let Some(guard) = self.queue.prepare_read() {
                let _ = guard.read();
            }
            self.queue.dispatch_pending(&mut self.client).unwrap();
        }
    }

    pub fn bind<I>(&self, interface: &str, version: u32) -> I
    where
        I: Proxy + 'static,
        Client: Dispatch<I, ()>,
    {
        self.registry.bind::<I, _, _>(
            self.client.global(interface),
            version,
            &self.queue.handle(),
            (),
        )
    }

    /// Maps an xdg toplevel. ShojiWM maps it into the space as soon as the
    /// role exists, before any buffer.
    pub fn map_toplevel(&mut self) -> wl_surface::WlSurface {
        let qh = self.queue.handle();
        let compositor: wl_compositor::WlCompositor = self.bind("wl_compositor", 1);
        let shell: xdg_wm_base::XdgWmBase = self.bind("xdg_wm_base", 1);
        let surface = compositor.create_surface(&qh, ());
        let xdg = shell.get_xdg_surface(&surface, &qh, ());
        xdg.get_toplevel(&qh, ());
        surface.commit();
        self.roundtrip();
        surface
    }

    pub fn bind_global<I>(&self, name: u32, version: u32) -> I
    where
        I: Proxy + 'static,
        Client: Dispatch<I, ()>,
    {
        self.registry
            .bind::<I, _, _>(name, version, &self.queue.handle(), ())
    }

    /// Maps an xdg toplevel with `app_id` and a `width`x`height` buffer, so
    /// the pointer can land on it.
    pub fn map_toplevel_with_buffer(
        &mut self,
        app_id: &str,
        width: i32,
        height: i32,
    ) -> wl_surface::WlSurface {
        self.map_toplevel_with_xdg_surface(app_id, width, height).0
    }

    /// `map_toplevel_with_buffer`, also returning the xdg surface that
    /// popups of the window take as their parent.
    pub fn map_toplevel_with_xdg_surface(
        &mut self,
        app_id: &str,
        width: i32,
        height: i32,
    ) -> (wl_surface::WlSurface, xdg_surface::XdgSurface) {
        let qh = self.queue.handle();
        let compositor: wl_compositor::WlCompositor = self.bind("wl_compositor", 1);
        let shell: xdg_wm_base::XdgWmBase = self.bind("xdg_wm_base", 1);
        let surface = compositor.create_surface(&qh, ());
        let xdg = shell.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg.get_toplevel(&qh, ());
        toplevel.set_app_id(app_id.into());
        surface.commit();
        self.roundtrip();
        self.attach_buffer(&surface, width, height);
        (surface, xdg)
    }

    /// `map_toplevel_with_buffer`, also returning the xdg toplevel, for
    /// requests such as `set_fullscreen`.
    pub fn map_toplevel_with_toplevel(
        &mut self,
        app_id: &str,
        width: i32,
        height: i32,
    ) -> (wl_surface::WlSurface, xdg_toplevel::XdgToplevel) {
        let qh = self.queue.handle();
        let compositor: wl_compositor::WlCompositor = self.bind("wl_compositor", 1);
        let shell: xdg_wm_base::XdgWmBase = self.bind("xdg_wm_base", 1);
        let surface = compositor.create_surface(&qh, ());
        let xdg = shell.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg.get_toplevel(&qh, ());
        toplevel.set_app_id(app_id.into());
        surface.commit();
        self.roundtrip();
        self.attach_buffer(&surface, width, height);
        (surface, toplevel)
    }

    /// Maps a layer surface across the top of the first output.
    pub fn map_layer(&mut self, namespace: &str) -> wl_surface::WlSurface {
        self.map_layer_on(namespace, None)
    }

    /// Maps a layer surface across the top of `output`, or of the first
    /// output.
    pub fn map_layer_on(
        &mut self,
        namespace: &str,
        output: Option<&wl_output::WlOutput>,
    ) -> wl_surface::WlSurface {
        let qh = self.queue.handle();
        let compositor: wl_compositor::WlCompositor = self.bind("wl_compositor", 1);
        let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = self.bind("zwlr_layer_shell_v1", 1);
        let surface = compositor.create_surface(&qh, ());
        let layer = shell.get_layer_surface(
            &surface,
            output,
            zwlr_layer_shell_v1::Layer::Top,
            namespace.into(),
            &qh,
            (),
        );
        layer.set_anchor(
            zwlr_layer_surface_v1::Anchor::Top
                | zwlr_layer_surface_v1::Anchor::Left
                | zwlr_layer_surface_v1::Anchor::Right,
        );
        layer.set_size(0, 40);
        surface.commit();
        self.roundtrip();
        surface
    }

    /// Attaches and commits a `width`x`height` shm buffer to `surface`.
    pub fn attach_buffer(&mut self, surface: &wl_surface::WlSurface, width: i32, height: i32) {
        let qh = self.queue.handle();
        let shm: wl_shm::WlShm = self.bind("wl_shm", 1);
        let stride = width * 4;
        let file = tempfile("shm");
        file.set_len((stride * height) as u64).unwrap();
        let pool = shm.create_pool(file.as_fd(), stride * height, &qh, ());
        let buffer =
            pool.create_buffer(0, width, height, stride, wl_shm::Format::Argb8888, &qh, ());
        self.files.push(file);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage(0, 0, width, height);
        surface.commit();
        self.roundtrip();
    }

    /// Maps a layer surface with `keyboard_interactivity` and a buffer
    /// across the top of the first output.
    pub fn map_keyboard_layer(
        &mut self,
        namespace: &str,
        keyboard_interactivity: zwlr_layer_surface_v1::KeyboardInteractivity,
    ) -> (
        wl_surface::WlSurface,
        zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    ) {
        let qh = self.queue.handle();
        let compositor: wl_compositor::WlCompositor = self.bind("wl_compositor", 1);
        let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = self.bind("zwlr_layer_shell_v1", 4);
        let surface = compositor.create_surface(&qh, ());
        let layer = shell.get_layer_surface(
            &surface,
            None,
            zwlr_layer_shell_v1::Layer::Top,
            namespace.into(),
            &qh,
            (),
        );
        layer.set_anchor(
            zwlr_layer_surface_v1::Anchor::Top
                | zwlr_layer_surface_v1::Anchor::Left
                | zwlr_layer_surface_v1::Anchor::Right,
        );
        layer.set_size(0, 40);
        layer.set_keyboard_interactivity(keyboard_interactivity);
        surface.commit();
        self.roundtrip();
        self.attach_buffer(&surface, 1024, 40);
        (surface, layer)
    }

    /// Opens an xdg popup with a grab on `layer` and maps it with a buffer.
    pub fn open_grabbing_layer_popup(
        &mut self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    ) -> (wl_surface::WlSurface, xdg_popup::XdgPopup) {
        self.open_grabbing_popup(None, |popup| layer.get_popup(popup))
    }

    /// Opens an xdg popup with a grab on the window of `parent` and maps it
    /// with a buffer, as a menu of the window.
    pub fn open_grabbing_window_popup(
        &mut self,
        parent: &xdg_surface::XdgSurface,
    ) -> (wl_surface::WlSurface, xdg_popup::XdgPopup) {
        self.open_grabbing_popup(Some(parent), |_| {})
    }

    fn open_grabbing_popup(
        &mut self,
        parent: Option<&xdg_surface::XdgSurface>,
        assign_parent: impl FnOnce(&xdg_popup::XdgPopup),
    ) -> (wl_surface::WlSurface, xdg_popup::XdgPopup) {
        let qh = self.queue.handle();
        let compositor: wl_compositor::WlCompositor = self.bind("wl_compositor", 1);
        let wm_base: xdg_wm_base::XdgWmBase = self.bind("xdg_wm_base", 1);
        let seat: wl_seat::WlSeat = self.bind("wl_seat", 1);
        let surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
        let positioner = wm_base.create_positioner(&qh, ());
        positioner.set_size(200, 100);
        positioner.set_anchor_rect(0, 0, 40, 40);
        let popup = xdg_surface.get_popup(parent, &positioner, &qh, ());
        assign_parent(&popup);
        popup.grab(&seat, 0);
        surface.commit();
        self.roundtrip();
        self.attach_buffer(&surface, 200, 100);
        (surface, popup)
    }

    /// Locks the session with ext-session-lock. It stays locked until the
    /// returned lock is unlocked.
    pub fn lock_session(&mut self) -> ext_session_lock_v1::ExtSessionLockV1 {
        let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 =
            self.bind("ext_session_lock_manager_v1", 1);
        let lock = manager.lock(&self.queue.handle(), ());
        self.roundtrip();
        lock
    }
}

#[derive(Default)]
pub struct Client {
    globals: Vec<(String, u32)>,
    /// Layer surfaces the compositor sent `closed`.
    pub closed_layers: usize,
    /// Width and height of every layer surface configure, in order.
    pub layer_configures: Vec<(u32, u32)>,
    /// Current modes announced on bound wl_outputs: the output's protocol
    /// id, width and height.
    pub output_modes: Vec<(u32, i32, i32)>,
}

impl Client {
    /// Names of the globals of `interface` advertised and not removed.
    pub fn globals_of(&self, interface: &str) -> Vec<u32> {
        self.globals
            .iter()
            .filter(|(candidate, _)| candidate == interface)
            .map(|(_, name)| *name)
            .collect()
    }

    fn global(&self, interface: &str) -> u32 {
        self.globals
            .iter()
            .find(|(name, _)| name == interface)
            .unwrap_or_else(|| panic!("{interface} not advertised"))
            .1
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(
        client: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } => client.globals.push((interface, name)),
            wl_registry::Event::GlobalRemove { name } => {
                client.globals.retain(|(_, global)| *global != name);
            }
            _ => {}
        }
    }
}

/// An unlinked file for shared memory or a keymap.
pub fn tempfile(purpose: &str) -> File {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("shoji-test-{purpose}-{}-{n}", std::process::id()));
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    file
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Client {
    fn event(
        _: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
    fn event(
        _: &mut Self,
        shell: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for Client {
    fn event(
        client: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                client.layer_configures.push((width, height));
                layer.ack_configure(serial);
            }
            zwlr_layer_surface_v1::Event::Closed => client.closed_layers += 1,
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Client {
    fn event(
        client: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode {
            flags: wayland_client::WEnum::Value(flags),
            width,
            height,
            ..
        } = event
            && flags.contains(wl_output::Mode::Current)
        {
            client
                .output_modes
                .push((output.id().protocol_id(), width, height));
        }
    }
}

macro_rules! ignore_events {
    ($($proxy:ty),*) => {$(
        impl Dispatch<$proxy, ()> for Client {
            fn event(_: &mut Self, _: &$proxy, _: <$proxy as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}

ignore_events!(
    wl_compositor::WlCompositor,
    wl_surface::WlSurface,
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_buffer::WlBuffer,
    xdg_toplevel::XdgToplevel,
    xdg_positioner::XdgPositioner,
    xdg_popup::XdgPopup,
    ext_session_lock_manager_v1::ExtSessionLockManagerV1,
    ext_session_lock_v1::ExtSessionLockV1,
    zwlr_layer_shell_v1::ZwlrLayerShellV1,
    wl_seat::WlSeat,
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1
);
