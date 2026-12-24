#![cfg(target_os = "linux")]

use std::fs::{File, OpenOptions};
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _};
use std::os::unix::fs::FileExt as _;
use std::os::unix::net::UnixStream;

use display::{Compositor, HEIGHT, Viewer, WIDTH};
use nix::fcntl::{FcntlArg, SealFlag, fcntl};
use nix::sys::memfd::{MFdFlags, memfd_create};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{
	Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{
	self, Flags, ZwpLinuxBufferParamsV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;
use wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase;

#[allow(dead_code)]
mod display;

const W: usize = 300;
const H: usize = 200;
const STRIDE: usize = 1280;
const OFFSET: usize = 4096;
const MEMORY: usize = (OFFSET + STRIDE * H).next_multiple_of(4096);
const XRGB: u32 = u32::from_le_bytes(*b"XR24");

/// The part of the second picture that the application says has changed: x, y, width, height.
const CHANGED: [usize; 4] = [37, 60, 71, 80];

#[derive(Default)]
struct App {
	configured: bool,
	buffer: Option<Option<WlBuffer>>,
}

delegate_noop!(App: ignore WlCompositor);
delegate_noop!(App: ignore WlSurface);
delegate_noop!(App: ignore WlBuffer);
delegate_noop!(App: ignore XdgWmBase);
delegate_noop!(App: ignore XdgToplevel);
delegate_noop!(App: ignore ZwpLinuxDmabufV1);

impl Dispatch<WlRegistry, GlobalListContents> for App {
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

impl Dispatch<XdgSurface, ()> for App {
	fn event(
		app: &mut Self,
		surface: &XdgSurface,
		event: xdg_surface::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let xdg_surface::Event::Configure { serial } = event {
			surface.ack_configure(serial);
			app.configured = true;
		}
	}
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for App {
	fn event(
		app: &mut Self,
		_: &ZwpLinuxBufferParamsV1,
		event: zwp_linux_buffer_params_v1::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		app.buffer = match event {
			zwp_linux_buffer_params_v1::Event::Created { buffer } => Some(Some(buffer)),
			zwp_linux_buffer_params_v1::Event::Failed => Some(None),
			_ => return,
		};
	}

	event_created_child!(App, ZwpLinuxBufferParamsV1, [
		zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, ()),
	]);
}

fn memory() -> File {
	let file = memfd_create("picture", MFdFlags::MFD_ALLOW_SEALING).expect("memfd");
	let file = File::from(file);
	file.set_len(MEMORY as u64).expect("sized");
	file
}

#[repr(C)]
struct Create {
	memfd: u32,
	flags: u32,
	offset: u64,
	size: u64,
}

nix::ioctl_write_ptr_bad!(
	create_udmabuf,
	nix::request_code_write!(b'u', 0x42, size_of::<Create>()),
	Create
);

fn kernel_buffer(memory: &File) -> Option<File> {
	let maker = OpenOptions::new().write(true).open("/dev/udmabuf").ok()?;
	fcntl(memory, FcntlArg::F_ADD_SEALS(SealFlag::F_SEAL_SHRINK)).expect("sealed");
	let create = Create {
		memfd: memory.as_raw_fd() as u32,
		flags: 1,
		offset: 0,
		size: MEMORY as u64,
	};
	// SAFETY: the structure is the one that the kernel expects, and the result is a new file.
	unsafe {
		let fd = create_udmabuf(maker.as_raw_fd(), &raw const create).expect("udmabuf");
		Some(File::from_raw_fd(fd))
	}
}

fn first(x: usize, y: usize) -> u32 {
	(0x40_0000 | x << 8 | y) as u32
}

fn second(x: usize, y: usize) -> u32 {
	(0x80_0000 | y << 8 | (x & 0xff)) as u32
}

fn paint(memory: &File, colour: impl Fn(usize, usize) -> u32) {
	for y in 0..H {
		let row: Vec<u8> = (0..W).flat_map(|x| colour(x, y).to_le_bytes()).collect();
		memory
			.write_all_at(&row, (OFFSET + y * STRIDE) as u64)
			.expect("painted");
	}
}

struct Client {
	queue: EventQueue<App>,
	app: App,
	dmabuf: ZwpLinuxDmabufV1,
	surface: WlSurface,
}

impl Client {
	fn connect(compositor: &Compositor) -> Self {
		let path = compositor.dir.path().join(&compositor.display);
		let stream = UnixStream::connect(path).expect("connected");
		let connection = Connection::from_socket(stream).expect("wayland");
		let (globals, mut queue) = registry_queue_init::<App>(&connection).expect("globals");
		let qh = queue.handle();
		let wl: WlCompositor = globals.bind(&qh, 1..=4, ()).expect("compositor");
		let shell: XdgWmBase = globals.bind(&qh, 1..=1, ()).expect("shell");
		let dmabuf: ZwpLinuxDmabufV1 = globals.bind(&qh, 3..=3, ()).expect("dmabuf");
		let surface = wl.create_surface(&qh, ());
		let xdg = shell.get_xdg_surface(&surface, &qh, ());
		xdg.get_toplevel(&qh, ());
		surface.commit();
		let mut app = App::default();
		while !app.configured {
			queue.blocking_dispatch(&mut app).expect("configured");
		}
		Self {
			queue,
			app,
			dmabuf,
			surface,
		}
	}

	fn import(&mut self, file: &File) -> Option<WlBuffer> {
		let params = self.dmabuf.create_params(&self.queue.handle(), ());
		params.add(file.as_fd(), 0, OFFSET as u32, STRIDE as u32, 0, 0);
		params.create(W as i32, H as i32, XRGB, Flags::empty());
		loop {
			if let Some(buffer) = self.app.buffer.take() {
				return buffer;
			}
			self.queue
				.blocking_dispatch(&mut self.app)
				.expect("imported");
		}
	}

	fn show(&self, buffer: &WlBuffer, [x, y, w, h]: [usize; 4]) {
		self.surface.attach(Some(buffer), 0, 0);
		self.surface
			.damage_buffer(x as i32, y as i32, w as i32, h as i32);
		self.surface.commit();
		self.queue.flush().expect("sent");
	}
}

fn has_picture(pixels: &[u32], at: usize, colour: impl Fn(usize, usize) -> u32) -> bool {
	(0..H).all(|y| (0..W).all(|x| pixels[at + y * WIDTH + x] == colour(x, y)))
}

fn shows_only_what_changed(gpu: &str) {
	let compositor = Compositor::start(&["--gpu", gpu, "--vnc"]);
	let mut client = Client::connect(&compositor);
	let memory = memory();
	assert!(client.import(&memory).is_none(), "not a buffer of a gpu");

	let Some(file) = kernel_buffer(&memory) else {
		eprintln!("skipped, /dev/udmabuf can't be used");
		return;
	};
	paint(&memory, first);
	let buffer = client.import(&file).expect("accepted");
	client.show(&buffer, [0, 0, W, H]);
	let mut viewer = Viewer::connect(&compositor.socket);
	viewer.request(false);
	viewer.update();
	let corner = |pixels: &[u32]| pixels.iter().position(|p| *p == first(0, 0));
	viewer.wait_until("the window is shown", |pixels| corner(pixels).is_some());
	let at = corner(&viewer.pixels).expect("just seen");
	assert!(at / WIDTH + H <= HEIGHT);
	assert!(has_picture(&viewer.pixels, at, first));

	paint(&memory, second);
	client.show(&buffer, CHANGED);
	let [left, top, width, height] = CHANGED;
	let inside =
		|x: usize, y: usize| (left..left + width).contains(&x) && (top..top + height).contains(&y);
	viewer.wait_until("the change is shown", |pixels| {
		pixels[at + top * WIDTH + left] == second(left, top)
	});
	let mixed = |x, y| {
		if inside(x, y) {
			second(x, y)
		} else {
			first(x, y)
		}
	};
	assert!(has_picture(&viewer.pixels, at, mixed));
}

#[test]
fn a_buffer_read_by_the_processor_is_shown() {
	shows_only_what_changed("/dev/null");
}

#[test]
fn a_buffer_copied_by_the_card_is_shown() {
	let amd = (128..192).find(|n| {
		std::fs::read_link(format!("/sys/class/drm/renderD{n}/device/driver"))
			.is_ok_and(|driver| driver.ends_with("amdgpu"))
	});
	match amd {
		Some(n) => shows_only_what_changed(&format!("/dev/dri/renderD{n}")),
		None => eprintln!("skipped, there is no card with the driver amdgpu"),
	}
}
