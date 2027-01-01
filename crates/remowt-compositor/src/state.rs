use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::{Bind as _, Offscreen as _};
use smithay::desktop::space::render_output;
use smithay::desktop::utils::send_frames_surface_tree;
use smithay::desktop::{PopupManager, Space, Window};
use smithay::input::{Seat, SeatState};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use smithay::reexports::pixman::Image;
use smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration_manager::Mode as KdeMode;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Display, DisplayHandle};
use smithay::utils::{Logical, Point, SERIAL_COUNTER, Transform};
use smithay::wayland::compositor::{CompositorClientState, CompositorState};
use smithay::wayland::dmabuf::{DmabufFeedbackBuilder, DmabufState};
use smithay::wayland::fractional_scale::FractionalScaleManagerState;
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::pointer_constraints::PointerConstraintsState;
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::selection::data_device::DataDeviceState;
use smithay::wayland::shell::kde::decoration::KdeDecorationState;
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shell::xdg::decoration::XdgDecorationState;
use smithay::wayland::shm::ShmState;
use smithay::wayland::socket::ListeningSocketSource;
use smithay::wayland::viewporter::ViewporterState;
use tracing::{error, info, warn};

use crate::gpu::Gpu;
use crate::icons::Finder;
use crate::keymap::{add_keyboard, keymap_text};
use crate::renderer::CpuRenderer;
use crate::rfb::{Cursor, Rect, ToViewer, Update, ViewerId};
use crate::toplevel_icon;
use crate::windows::Windows;

const FRAME: Duration = Duration::from_millis(16);
const FRAME_WHILE_SENDING: Duration = Duration::from_millis(100);
const FRAME_UNWATCHED: Duration = Duration::from_secs(1);
const MAX_DAMAGE: usize = 24;
const BACKGROUND: [f32; 4] = [0.09, 0.1, 0.12, 1.0];

#[derive(Default)]
pub struct ClientState {
	pub compositor: CompositorClientState,
}

impl ClientData for ClientState {
	fn initialized(&self, _: ClientId) {}
	fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

pub struct Viewer {
	pub to: std::sync::mpsc::Sender<ToViewer>,
	pub wants_frame: bool,
	pub damage: Vec<Rect>,
	pub cursor_changed: bool,
	pub knows_relative: bool,
	pub at: Option<(u16, u16)>,
}

pub struct State {
	pub handle: LoopHandle<'static, State>,
	pub display: DisplayHandle,
	pub socket_name: OsString,
	pub started: Instant,

	pub compositor: CompositorState,
	pub xdg_shell: XdgShellState,
	pub shm: ShmState,
	pub seats: SeatState<State>,
	pub data_device: DataDeviceState,
	_outputs: OutputManagerState,
	_decorations: XdgDecorationState,
	pub kde_decorations: KdeDecorationState,
	pub decorated_here: Arc<AtomicBool>,
	_viewporter: ViewporterState,
	pub dmabuf: DmabufState,
	_fractional: FractionalScaleManagerState,
	_constraints: PointerConstraintsState,
	_relative_pointers: RelativePointerManagerState,

	pub seat: Seat<State>,
	pub space: Space<Window>,
	pub popups: PopupManager,
	pub output: Output,

	pub renderer: CpuRenderer,
	framebuffer: Image<'static, 'static>,
	damage: OutputDamageTracker,
	drawn: Option<Instant>,
	next_frame: Option<(RegistrationToken, Instant)>,

	pub viewers: HashMap<ViewerId, Viewer>,
	pub windows: Option<Windows>,
	pub cursor: Arc<Cursor>,
	pub cursor_surface: Option<WlSurface>,
	pub size: (u16, u16),
	pub pointer_origin: Point<f64, Logical>,
	pub relative: bool,
	pub keymap: String,
}

impl State {
	pub fn new(
		handle: LoopHandle<'static, State>,
		size: (u16, u16),
		icons: Option<Finder>,
		gpu: &Gpu,
	) -> anyhow::Result<Self> {
		let windows = icons.is_some();
		let display: Display<State> = Display::new()?;
		let dh = display.handle();

		let socket = ListeningSocketSource::new_auto()?;
		let socket_name = socket.socket_name().to_owned();
		handle
			.insert_source(socket, |client, _, state| {
				let data = Arc::new(ClientState::default());
				if let Err(e) = state.display.insert_client(client, data) {
					warn!("accepting an application failed: {e}");
				}
			})
			.map_err(|e| anyhow!("watching the wayland socket: {e}"))?;
		handle
			.insert_source(
				Generic::new(display, Interest::READ, Mode::Level),
				|_, display, state| {
					// SAFETY: the display is not dropped while it is a source.
					if let Err(e) = unsafe { display.get_mut() }.dispatch_clients(state) {
						error!("dispatching the applications failed: {e}");
					}
					Ok(PostAction::Continue)
				},
			)
			.map_err(|e| anyhow!("watching the applications: {e}"))?;

		let (width, height) = (i32::from(size.0), i32::from(size.1));
		let output = Output::new(
			"remowt".to_owned(),
			PhysicalProperties {
				size: (0, 0).into(),
				subpixel: Subpixel::Unknown,
				make: "remowt".to_owned(),
				model: "compositor".to_owned(),
			},
		);
		let mode = OutputMode {
			size: (width, height).into(),
			refresh: 60_000,
		};
		output.create_global::<State>(&dh);
		output.change_current_state(
			Some(mode),
			Some(Transform::Normal),
			None,
			Some((0, 0).into()),
		);
		output.set_preferred(mode);
		let mut space = Space::default();
		space.map_output(&output, (0, 0));

		let mut seats = SeatState::new();
		let mut seat = seats.new_wl_seat(&dh, "remowt");
		add_keyboard(&mut seat)?;
		seat.add_pointer();

		let mut renderer = CpuRenderer::new()?;
		let mut dmabuf = DmabufState::new();
		if let Some(node) = gpu.node() {
			let device = std::fs::metadata(&node)
				.with_context(|| format!("looking at {}", node.display()))?
				.rdev();
			info!(node = %node.display(), "applications can draw with the gpu");
			renderer.copy_with(node);
			let feedback =
				DmabufFeedbackBuilder::new(device, CpuRenderer::gpu_formats()).build()?;
			dmabuf.create_global_with_default_feedback::<State>(&dh, &feedback);
		}
		let framebuffer = renderer.create_buffer(Fourcc::Xrgb8888, (width, height).into())?;

		if windows {
			toplevel_icon::offer(&dh);
		}
		let decorated_here = Arc::new(AtomicBool::new(windows));
		let mut state = Self {
			handle,
			socket_name,
			started: Instant::now(),
			compositor: CompositorState::new::<State>(&dh),
			xdg_shell: XdgShellState::new::<State>(&dh),
			shm: ShmState::new::<State>(&dh, vec![]),
			seats,
			data_device: DataDeviceState::new::<State>(&dh),
			_outputs: OutputManagerState::new_with_xdg_output::<State>(&dh),
			_decorations: XdgDecorationState::new::<State>(&dh),
			kde_decorations: KdeDecorationState::new_with_filter::<State, _>(
				&dh,
				KdeMode::Server,
				{
					let offered = decorated_here.clone();
					move |_| offered.load(Ordering::Relaxed)
				},
			),
			decorated_here,
			_viewporter: ViewporterState::new::<State>(&dh),
			dmabuf,
			_fractional: FractionalScaleManagerState::new::<State>(&dh),
			_constraints: PointerConstraintsState::new::<State>(&dh),
			_relative_pointers: RelativePointerManagerState::new::<State>(&dh),
			display: dh,
			seat,
			space,
			popups: PopupManager::default(),
			damage: OutputDamageTracker::from_output(&output),
			output,
			renderer,
			framebuffer,
			drawn: None,
			next_frame: None,
			viewers: HashMap::new(),
			windows: icons.map(Windows::new),
			cursor: Arc::new(Cursor::arrow()),
			cursor_surface: None,
			size,
			pointer_origin: (0.0, 0.0).into(),
			relative: false,
			keymap: String::new(),
		};
		state.keymap = keymap_text(&mut state);
		Ok(state)
	}

	pub fn pending_frame(&self) -> bool {
		self.next_frame.is_some()
	}

	pub fn time(&self) -> u32 {
		self.started.elapsed().as_millis() as u32
	}

	pub fn window(&self, surface: &WlSurface) -> Option<Window> {
		self.space
			.elements()
			.find(|w| w.toplevel().is_some_and(|t| t.wl_surface() == surface))
			.cloned()
	}

	pub fn activate(&mut self, window: Option<&Window>) {
		if let Some(window) = window {
			self.space.raise_element(window, true);
		}
		for other in self.space.elements() {
			other.set_activated(Some(other) == window);
			if let Some(toplevel) = other.toplevel()
				&& toplevel.is_initial_configure_sent()
			{
				toplevel.send_pending_configure();
			}
		}
		let surface = window
			.and_then(|w| w.toplevel())
			.map(|t| t.wl_surface().clone());
		if let Some(keyboard) = self.seat.get_keyboard() {
			keyboard.set_focus(self, surface, SERIAL_COUNTER.next_serial());
		}
		self.schedule();
	}

	pub fn schedule(&mut self) {
		let mut not_before = None;
		let pace = if let Some(windows) = &self.windows {
			match (windows.watched(), windows.has_ready()) {
				(false, _) => FRAME_UNWATCHED,
				(true, true) => FRAME,
				(true, false) => {
					let next = [windows.settles_at(), windows.next_unseen()];
					not_before = next.into_iter().flatten().min();
					if not_before.is_none() {
						return;
					}
					FRAME
				}
			}
		} else if self.viewers.is_empty() {
			FRAME_UNWATCHED
		} else if self.viewers.values().any(|v| v.wants_frame) {
			FRAME
		} else {
			FRAME_WHILE_SENDING
		};
		let now = Instant::now();
		let at = self.drawn.map_or(now, |drawn| (drawn + pace).max(now));
		let at = not_before.map_or(at, |settled| at.max(settled));
		if let Some((token, planned)) = self.next_frame.take() {
			if planned <= at {
				self.next_frame = Some((token, planned));
				return;
			}
			self.handle.remove(token);
		}
		let timer = Timer::from_deadline(at);
		match self.handle.insert_source(timer, |_, _, state| {
			state.next_frame = None;
			state.draw();
			TimeoutAction::Drop
		}) {
			Ok(token) => self.next_frame = Some((token, at)),
			Err(e) => error!("scheduling a frame failed: {e}"),
		}
	}

	fn draw(&mut self) {
		self.space.refresh();
		self.popups.cleanup();
		let age = usize::from(self.drawn.is_some());
		self.drawn = Some(Instant::now());
		if self.windows.is_some() {
			self.draw_windows();
			self.send_cursor_frame();
			if self.windows.as_ref().is_some_and(Windows::watched) {
				self.schedule();
			}
			return;
		}

		let mut target = match self.renderer.bind(&mut self.framebuffer) {
			Ok(target) => target,
			Err(e) => {
				error!("binding the framebuffer failed: {e}");
				return;
			}
		};
		let changed = match render_output::<_, WaylandSurfaceRenderElement<CpuRenderer>, _, _>(
			&self.output,
			&mut self.renderer,
			&mut target,
			1.0,
			age,
			[&self.space],
			&[],
			&mut self.damage,
			BACKGROUND,
		) {
			Ok(result) => result.damage.cloned().unwrap_or_default(),
			Err(e) => {
				error!("drawing failed: {e}");
				return;
			}
		};
		drop(target);

		for rect in changed {
			let Some(rect) = Rect::clipped(
				(rect.loc.x, rect.loc.y),
				(rect.size.w, rect.size.h),
				self.size,
			) else {
				continue;
			};
			for viewer in self.viewers.values_mut() {
				viewer.damage.push(rect);
			}
		}
		self.send_updates();

		let time = self.started.elapsed();
		for window in self.space.elements() {
			window.send_frame(&self.output, time, Some(Duration::ZERO), |_, _| {
				Some(self.output.clone())
			});
		}
		self.send_cursor_frame();
	}

	fn send_cursor_frame(&self) {
		let time = self.started.elapsed();
		if let Some(cursor) = &self.cursor_surface {
			send_frames_surface_tree(cursor, &self.output, time, Some(Duration::ZERO), |_, _| {
				Some(self.output.clone())
			});
		}
	}

	pub fn send_updates(&mut self) {
		let stride = self.framebuffer.stride() / 4;
		let height = usize::from(self.size.1);
		// SAFETY: the image owns `stride * height` pixels, and nothing draws to it here.
		let pixels =
			unsafe { std::slice::from_raw_parts(self.framebuffer.data(), stride * height) };
		self.viewers.retain(|_, viewer| {
			if !viewer.wants_frame || (viewer.damage.is_empty() && !viewer.cursor_changed) {
				return true;
			}
			if viewer.damage.len() > MAX_DAMAGE {
				let all = viewer.damage.drain(..).reduce(Rect::union);
				viewer.damage.extend(all);
			}
			let update = Update {
				rects: viewer
					.damage
					.drain(..)
					.map(|rect| (rect, rect.copy(pixels, stride)))
					.collect(),
				cursor: viewer.cursor_changed.then(|| self.cursor.clone()),
			};
			viewer.wants_frame = false;
			viewer.cursor_changed = false;
			viewer.to.send(ToViewer::Update(update)).is_ok()
		});
	}

	pub fn set_cursor(&mut self, cursor: Cursor) {
		self.cursor = Arc::new(cursor);
		if let Some(windows) = &self.windows {
			windows.cursor(&self.cursor);
		}
		for viewer in self.viewers.values_mut() {
			viewer.cursor_changed = true;
		}
		self.send_updates();
	}
}
