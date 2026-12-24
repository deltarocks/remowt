#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::Read as _;
use std::os::fd::AsFd as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use desktop::Desktop;
use display::{Compositor, HEIGHT, STEP, Viewer, WIDTH, shows};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use nix::sys::memfd::{MFdFlags, memfd_create};
use remowt_link_shared::window::{
	Command, Configure, Event, Frame, Patch, Rect, Size, Toplevel, VERSIONS, Versions, Video,
	receive, send,
};
use remowt_video::{CODEC, Decoder, Encoder};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;
use wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase;

#[path = "display/desktop.rs"]
#[allow(dead_code)]
mod desktop;
#[allow(dead_code)]
mod display;

const SLOW: Duration = Duration::from_millis(60);
const SMALL: (usize, usize) = (400, 300);
const LARGE: (usize, usize) = (500, 260);

#[test]
#[ignore = "started by the other test as the viewer's process"]
fn viewer_process() {
	desktop::view();
}

#[test]
#[ignore = "started by the viewer as its decoder"]
fn decoder_process() {
	remowt_viewer::decoder::serve();
}

#[derive(Default)]
struct App {
	configured: bool,
	may_draw: bool,
}

delegate_noop!(App: ignore WlCompositor);
delegate_noop!(App: ignore WlSurface);
delegate_noop!(App: ignore WlBuffer);
delegate_noop!(App: ignore WlShm);
delegate_noop!(App: ignore WlShmPool);
delegate_noop!(App: ignore XdgWmBase);
delegate_noop!(App: ignore XdgToplevel);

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

impl Dispatch<WlCallback, ()> for App {
	fn event(
		app: &mut Self,
		_: &WlCallback,
		event: wl_callback::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_callback::Event::Done { .. } = event {
			app.may_draw = true;
		}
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

/// Something that moves, and that zlib can't pack well.
fn picture((width, height): (usize, usize), at: usize) -> Vec<u32> {
	let mut random = 0x9e37_79b9u32;
	(0..width * height)
		.map(|i| {
			random = random.wrapping_mul(0x0019_660d).wrapping_add(0x3c6e_f35f);
			let (x, y) = (i % width, i / width);
			let red = (x + at * 4) & 0xff;
			let green = (y + at * 2) & 0xff;
			0xff00_0000 | (red << 16 | green << 8) as u32 | 0x40 | random >> 28
		})
		.collect()
}

/// Draws whenever it may while the size is given, and answers with the last picture when not.
fn application(
	compositor: &Compositor,
	sizes: Receiver<Option<(usize, usize)>>,
	last: Sender<Vec<u32>>,
) {
	let path = compositor.dir.path().join(&compositor.display);
	let connection =
		Connection::from_socket(UnixStream::connect(path).expect("connected")).expect("wayland");
	std::thread::spawn(move || {
		let (globals, mut queue) = registry_queue_init::<App>(&connection).expect("globals");
		let qh = queue.handle();
		let compositor: WlCompositor = globals.bind(&qh, 4..=4, ()).expect("compositor");
		let shell: XdgWmBase = globals.bind(&qh, 1..=1, ()).expect("shell");
		let shm: WlShm = globals.bind(&qh, 1..=1, ()).expect("shm");
		let surface = compositor.create_surface(&qh, ());
		let xdg = shell.get_xdg_surface(&surface, &qh, ());
		xdg.get_toplevel(&qh, ());
		surface.commit();
		let mut app = App::default();
		while !app.configured {
			queue.blocking_dispatch(&mut app).expect("configured");
		}
		let mut size = SMALL;
		for at in 0.. {
			let mut paused = false;
			while let Some(change) = if paused {
				sizes.recv().ok()
			} else {
				sizes.try_recv().ok()
			} {
				paused = change.is_none();
				match change {
					Some(new) => size = new,
					None => last
						.send(picture(size, at - 1))
						.expect("the test waits for it"),
				}
			}
			if paused {
				return;
			}
			let (width, height) = (size.0 as i32, size.1 as i32);
			let bytes: Vec<u8> = picture(size, at)
				.iter()
				.flat_map(|pixel| pixel.to_le_bytes())
				.collect();
			let file =
				std::fs::File::from(memfd_create("picture", MFdFlags::empty()).expect("memfd"));
			file.write_all_at(&bytes, 0).expect("painted");
			let pool = shm.create_pool(file.as_fd(), bytes.len() as i32, &qh, ());
			let buffer = pool.create_buffer(0, width, height, width * 4, Format::Xrgb8888, &qh, ());
			surface.attach(Some(&buffer), 0, 0);
			surface.damage_buffer(0, 0, width, height);
			surface.frame(&qh, ());
			surface.commit();
			pool.destroy();
			app.may_draw = false;
			while !app.may_draw {
				if queue.blocking_dispatch(&mut app).is_err() {
					return;
				}
			}
		}
	});
}

/// A viewer whose link is slow.
struct Slow {
	stream: UnixStream,
	size: (usize, usize),
	pixels: Vec<u32>,
	decoders: HashMap<u32, Decoder>,
	videos: usize,
	starts: usize,
	patches: usize,
}

impl Slow {
	fn connect(compositor: &Compositor, codecs: Option<&str>) -> Self {
		let mut stream = UnixStream::connect(&compositor.socket).expect("connected");
		stream.set_read_timeout(Some(STEP)).expect("timeout");
		let newer = Versions {
			oldest: VERSIONS.oldest,
			newest: VERSIONS.newest + 5,
		};
		send(&mut stream, &Command::Hello(newer)).expect("sent");
		let hello = receive::<Event>(&mut stream).expect("received");
		assert!(matches!(hello, Event::Hello(_)));
		let mut viewer = Self {
			stream,
			size: (0, 0),
			pixels: Vec::new(),
			decoders: HashMap::new(),
			videos: 0,
			starts: 0,
			patches: 0,
		};
		if let Some(codec) = codecs {
			viewer.send(&Command::Codecs(vec!["other".to_owned(), codec.to_owned()]));
		}
		viewer
	}

	fn send(&mut self, command: &Command) {
		send(&mut self.stream, command).expect("sent");
	}

	fn put(&mut self, rect: &Rect, content: &[u32]) {
		let (width, stride) = (rect.width as usize, self.size.0);
		for (row, line) in content.chunks_exact(width).enumerate() {
			let at = (rect.y as usize + row) * stride + rect.x as usize;
			self.pixels[at..at + width].copy_from_slice(line);
		}
	}

	fn step(&mut self) {
		match receive(&mut self.stream).expect("received") {
			Event::Toplevel(toplevel) => self.send(&Command::Configure(Configure {
				id: toplevel.id,
				size: Size {
					width: 0,
					height: 0,
				},
				activated: true,
				maximized: false,
				fullscreen: false,
				resizing: false,
			})),
			Event::Frame(frame) => self.frame(frame),
			_ => {}
		}
	}

	fn frame(&mut self, frame: Frame) {
		let size = (frame.pixels.width as usize, frame.pixels.height as usize);
		if self.size != size {
			assert!(frame.video.is_none(), "a new size starts exactly");
			self.size = size;
			self.pixels = vec![0; size.0 * size.1];
		}
		if let Some(video) = frame.video {
			assert_eq!(video.codec, CODEC);
			self.videos += 1;
			if video.start {
				self.starts += 1;
				let decoder = Decoder::new(video.rect.width, video.rect.height).expect("decoder");
				self.decoders.insert(frame.id, decoder);
			}
			let decoder = self.decoders.get_mut(&frame.id).expect("started");
			let mut pixels = vec![0; video.rect.width as usize * video.rect.height as usize];
			decoder.decode(&video.data, &mut pixels).expect("decoded");
			self.put(&video.rect, &pixels);
		}
		for patch in frame.patches {
			self.patches += 1;
			let mut bytes = Vec::new();
			ZlibDecoder::new(&patch.data[..])
				.read_to_end(&mut bytes)
				.expect("unpacked");
			let pixels: Vec<u32> = bytes
				.as_chunks::<4>()
				.0
				.iter()
				.map(|pixel| u32::from_le_bytes(*pixel))
				.collect();
			self.put(&patch.rect, &pixels);
		}
		std::thread::sleep(SLOW);
		self.send(&Command::FrameShown(frame.id));
	}

	fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
		let deadline = Instant::now() + STEP;
		while !done(self) {
			assert!(Instant::now() < deadline, "{what}");
			self.step();
		}
	}
}

#[test]
fn what_moves_is_video_and_what_stands_still_is_exact() {
	let compositor = Compositor::start(&["--windows"]);
	let (sizes, new_sizes) = channel();
	let (last, last_picture) = channel();
	let mut viewer = Slow::connect(&compositor, Some(CODEC));
	application(&compositor, new_sizes, last);

	viewer.until("a video starts", |viewer| viewer.videos >= 10);
	assert_eq!(viewer.starts, 1);

	sizes.send(Some(LARGE)).expect("the application runs");
	viewer.until("the window changes its size", |viewer| viewer.size == LARGE);
	viewer.until("another video starts", |viewer| viewer.starts == 2);
	let videos = viewer.videos;
	viewer.until("it goes on", |viewer| viewer.videos >= videos + 10);

	sizes.send(None).expect("the application runs");
	let picture = last_picture.recv_timeout(STEP).expect("the last picture");
	let patches = viewer.patches;
	viewer.until("it is made exact", |viewer| viewer.pixels == picture);
	assert!(viewer.patches > patches);
}

#[test]
fn a_viewer_without_the_codec_gets_everything_exactly() {
	for codec in [None, Some("another")] {
		let compositor = Compositor::start(&["--windows"]);
		let (_sizes, new_sizes) = channel();
		let (last, _last_picture) = channel();
		let mut viewer = Slow::connect(&compositor, codec);
		application(&compositor, new_sizes, last);
		viewer.until("many frames", |viewer| viewer.patches > 25);
		assert_eq!(viewer.videos, 0);
	}
}

#[test]
fn a_viewer_can_stop_videos() {
	let compositor = Compositor::start(&["--windows"]);
	let (sizes, new_sizes) = channel();
	let (last, last_picture) = channel();
	let mut viewer = Slow::connect(&compositor, Some(CODEC));
	application(&compositor, new_sizes, last);
	viewer.until("a video starts", |viewer| viewer.videos >= 5);
	viewer.send(&Command::Codecs(Vec::new()));
	let patches = viewer.patches;
	viewer.until("exact frames", |viewer| viewer.patches > patches + 5);
	let videos = viewer.videos;
	viewer.until("exact frames only", |viewer| viewer.patches > patches + 20);
	assert_eq!(viewer.videos, videos);
	sizes.send(None).expect("the application runs");
	let picture = last_picture.recv_timeout(STEP).expect("the last picture");
	viewer.until("it is exact", |viewer| viewer.pixels == picture);
}

const GREEN: u32 = 0xff00_ff00;
const WHITE: u32 = 0xffff_ffff;

fn exact(colour: u32) -> Vec<Patch> {
	use std::io::Write as _;

	let bytes = colour.to_le_bytes().repeat(WIDTH * HEIGHT);
	let mut zlib = ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
	zlib.write_all(&bytes).expect("packed");
	vec![Patch {
		rect: whole(),
		data: zlib.finish().expect("packed"),
	}]
}

fn whole() -> Rect {
	Rect {
		x: 0,
		y: 0,
		width: WIDTH as u32,
		height: HEIGHT as u32,
	}
}

#[test]
fn a_broken_video_leaves_the_viewer_working() {
	let local = Compositor::start(&["--vnc"]);
	let good = {
		let mut encoder = Encoder::new(WIDTH as u32, HEIGHT as u32, 5000).expect("encoder");
		let green = vec![GREEN; WIDTH * HEIGHT];
		encoder
			.encode(&green, 5000, Duration::from_millis(16))
			.expect("encoded")
	};
	let mut wrong = good.clone();
	wrong[3..20].fill(0xff);
	let half = Rect {
		height: HEIGHT as u32 / 2,
		..whole()
	};
	let attacks = [
		(true, whole(), CODEC, wrong),
		(true, whole(), CODEC, Vec::new()),
		(true, half, CODEC, good.clone()),
		(true, whole(), "h264", good.clone()),
		(false, whole(), CODEC, good.clone()),
	];
	for (at, (start, rect, codec, data)) in attacks.into_iter().enumerate() {
		let socket = local.dir.path().join(format!("hostile{at}.sock"));
		let listener = UnixListener::bind(&socket).expect("bound");
		let _desktop = Desktop::view(&socket, &local);
		let (mut host, _) = listener.accept().expect("the viewer connected");
		host.set_read_timeout(Some(STEP)).expect("timeout");
		send(&mut host, &Event::Hello(VERSIONS)).expect("sent");
		let size = Size {
			width: WIDTH as u32,
			height: HEIGHT as u32,
		};
		let unlimited = Size {
			width: 0,
			height: 0,
		};
		let toplevel = Toplevel {
			id: 1,
			parent: None,
			title: "video".to_owned(),
			app_id: "video".to_owned(),
			min: unlimited.clone(),
			max: unlimited,
		};
		send(&mut host, &Event::Toplevel(toplevel)).expect("sent");
		let frame = |video, patches| {
			Event::Frame(Frame {
				id: 1,
				size: size.clone(),
				pixels: size.clone(),
				video,
				patches,
			})
		};
		let video = |start, rect, codec: &str, data| Video {
			rect,
			codec: codec.to_owned(),
			start,
			data,
		};
		let mut viewer = Viewer::connect(&local.socket);
		viewer.request(false);
		viewer.update();
		if start {
			let good = video(true, whole(), CODEC, good.clone());
			send(&mut host, &frame(Some(good), Vec::new())).expect("sent");
			viewer.wait_until("the good video is shown", |pixels| {
				let near = |p: &&u32| **p >> 8 & 0xff > 0xf0 && **p & 0xff < 0x10;
				pixels.iter().filter(near).count() > WIDTH * HEIGHT / 2
			});
		}
		let attack = video(start, rect, codec, data);
		send(&mut host, &frame(Some(attack), Vec::new())).expect("sent");
		let mut announced = 0;
		while announced < 2 {
			if let Command::Codecs(codecs) = receive(&mut host).expect("received") {
				assert_eq!(codecs.is_empty(), announced == 1, "attack {at}");
				announced += 1;
			}
		}
		send(&mut host, &frame(None, exact(WHITE))).expect("sent");
		viewer.wait_until("exact frames are still shown", shows(WHITE & 0xff_ffff));
	}
}
