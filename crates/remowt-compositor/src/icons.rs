use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions, read_link};
use std::io::{self, Read as _};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use nix::fcntl::{OFlag, OpenHow, ResolveFlag, openat2};
use remowt_link_shared::window::Image;
use smithay::reexports::calloop::channel::Sender as EventSender;
use smithay::reexports::wayland_server::backend::ClientId;
use tracing::error;

use crate::toplevel_icon::Own;

pub const SIZE: u32 = 64;
pub const MAX_FILE: u64 = 256 << 10;
const MAX_THEMES: usize = 16;
const COMMON_THEMES: [&str; 3] = ["hicolor", "breeze", "Adwaita"];
const COMMON_DIRS: [&str; 3] = [
	"/run/current-system/sw/share",
	"/usr/local/share",
	"/usr/share",
];
const PLAIN_SIZES: [u32; 9] = [64, 72, 96, 128, 256, 48, 32, 24, 16];
const TYPES: [(&str, &str); 2] = [("svg", "image/svg+xml"), ("png", "image/png")];

#[derive(Debug, Clone, PartialEq)]
pub struct Wanted {
	pub client: Option<ClientId>,
	pub pid: Option<i32>,
	pub app_id: String,
	pub own: Arc<Own>,
}

pub struct Found {
	pub window: u32,
	pub wanted: Arc<Wanted>,
	pub image: Option<Image>,
}

pub type Finder = Sender<(u32, Arc<Wanted>)>;

pub fn start(found: EventSender<Found>) -> Finder {
	let (finder, wanted) = channel();
	std::thread::spawn(move || find_all(&wanted, &found));
	finder
}

fn find_all(wanted: &Receiver<(u32, Arc<Wanted>)>, found: &EventSender<Found>) {
	while let Ok(first) = wanted.recv() {
		let mut latest = HashMap::from([first]);
		latest.extend(wanted.try_iter());
		for (window, wanted) in latest {
			let image = find(&wanted);
			let found = found.send(Found {
				window,
				wanted,
				image,
			});
			if found.is_err() {
				return;
			}
		}
	}
}

fn find(wanted: &Wanted) -> Option<Image> {
	let Wanted {
		pid, app_id, own, ..
	} = wanted;
	let place = pid
		.and_then(|pid| Place::of(&pid.to_string()).ok())
		.or_else(|| {
			Place::of("self")
				.inspect_err(|e| error!("looking for icons failed: {e}"))
				.ok()
		});
	let named = |name: &str| place.as_ref()?.themed(name);
	own.name
		.as_deref()
		.and_then(named)
		.or_else(|| own.pixels.as_ref()?.png())
		.or_else(|| place.as_ref()?.of_entry(app_id))
		.or_else(|| named(app_id))
}

fn is_name(name: &str) -> bool {
	!name.is_empty() && !name.contains(['/', '\0'])
}

#[derive(Default)]
struct Ini(HashMap<String, HashMap<String, String>>);

impl Ini {
	fn parse(text: &str) -> Self {
		let mut groups: HashMap<String, HashMap<String, String>> = HashMap::new();
		let mut group = String::new();
		for line in text.lines().map(str::trim) {
			if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
				name.clone_into(&mut group);
			} else if let Some((key, value)) = line.split_once('=')
				&& !line.starts_with('#')
			{
				let group = groups.entry(group.clone()).or_default();
				group
					.entry(key.trim().to_owned())
					.or_insert_with(|| value.trim().to_owned());
			}
		}
		Self(groups)
	}

	fn get(&self, group: &str, key: &str) -> Option<&str> {
		let value = self.0.get(group)?.get(key)?;
		(!value.is_empty()).then_some(value)
	}

	fn list(&self, group: &str, key: &str) -> impl Iterator<Item = &str> {
		let list = self.get(group, key).unwrap_or_default().split(',');
		list.map(str::trim).filter(|item| !item.is_empty())
	}
}

struct Place {
	root: Option<OwnedFd>,
	data: Vec<PathBuf>,
	config: Option<PathBuf>,
}

impl Place {
	fn of(pid: &str) -> io::Result<Self> {
		let process = Path::new("/proc").join(pid);
		let mut env = HashMap::new();
		let mut environ = Vec::new();
		File::open(process.join("environ"))?.read_to_end(&mut environ)?;
		for variable in environ.split(|byte| *byte == 0) {
			if let Some(at) = variable.iter().position(|byte| *byte == b'=') {
				let value = OsString::from_vec(variable[at + 1..].to_vec());
				env.insert(variable[..at].to_vec(), value);
			}
		}
		let get = |key: &str| env.get(key.as_bytes()).filter(|value| !value.is_empty());
		let paths = |key| get(key).into_iter().flat_map(std::env::split_paths);
		let home = |key, inside| {
			let own = get(key).map(PathBuf::from);
			own.or_else(|| Some(Path::new(get("HOME")?).join(inside)))
		};

		let same = |link: &str| {
			let theirs = read_link(process.join(link));
			theirs.ok() == read_link(Path::new("/proc/self").join(link)).ok()
		};
		let root = if same("ns/mnt") && same("root") {
			None
		} else {
			Some(File::open(process.join("root"))?.into())
		};

		let program = read_link(process.join("exe")).unwrap_or_default();
		let beside = program.ancestors().skip(1).map(|dir| dir.join("share"));
		let installed = paths("PATH").filter_map(|dir| Some(dir.parent()?.join("share")));
		let mut seen = HashSet::new();
		let data = home("XDG_DATA_HOME", ".local/share")
			.into_iter()
			.chain(beside)
			.chain(installed)
			.chain(paths("XDG_DATA_DIRS"))
			.chain(COMMON_DIRS.map(PathBuf::from))
			.filter(|dir| dir.is_absolute() && seen.insert(dir.clone()))
			.collect();
		Ok(Self {
			root,
			data,
			config: home("XDG_CONFIG_HOME", ".config"),
		})
	}

	fn open(&self, path: &Path) -> io::Result<File> {
		let flags = OFlag::O_NONBLOCK | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
		match &self.root {
			Some(root) => {
				let how = OpenHow::new()
					.flags(flags)
					.resolve(ResolveFlag::RESOLVE_IN_ROOT);
				Ok(openat2(root, path, how)?.into())
			}
			None => OpenOptions::new()
				.read(true)
				.custom_flags(flags.bits())
				.open(path),
		}
	}

	fn read(&self, path: &Path) -> Option<Vec<u8>> {
		let file = self.open(path).ok()?;
		let about = file.metadata().ok()?;
		if !about.is_file() || about.len() > MAX_FILE {
			return None;
		}
		let mut data = Vec::new();
		file.take(MAX_FILE + 1).read_to_end(&mut data).ok()?;
		(data.len() as u64 <= MAX_FILE).then_some(data)
	}

	fn ini(&self, path: &Path) -> Option<Ini> {
		let text = self.read(path)?;
		Some(Ini::parse(&String::from_utf8_lossy(&text)))
	}

	fn image(&self, path: &Path) -> Option<Image> {
		let extension = path.extension()?;
		let (_, mime_type) = TYPES.iter().find(|(known, _)| extension == *known)?;
		let data = self.read(path)?;
		let sound = match *mime_type {
			"image/png" => data.starts_with(b"\x89PNG\r\n\x1a\n"),
			_ => data.windows(4).any(|part| part == b"<svg"),
		};
		sound.then(|| Image {
			mime_type: (*mime_type).to_owned(),
			data,
		})
	}

	fn of_entry(&self, app_id: &str) -> Option<Image> {
		if !is_name(app_id) {
			return None;
		}
		let entry = [app_id.to_owned(), app_id.to_lowercase()]
			.iter()
			.find_map(|name| {
				let file = format!("applications/{name}.desktop");
				self.data.iter().find_map(|dir| self.ini(&dir.join(&file)))
			})?;
		let icon = entry.get("Desktop Entry", "Icon")?;
		if icon.starts_with('/') {
			return self.image(Path::new(icon));
		}
		let bare = TYPES
			.iter()
			.find_map(|(extension, _)| icon.strip_suffix(extension)?.strip_suffix('.'));
		self.themed(bare.unwrap_or(icon))
	}

	fn chosen_themes(&self) -> Vec<String> {
		let settings = [
			("kdeglobals", "Icons", "Theme"),
			("gtk-4.0/settings.ini", "Settings", "gtk-icon-theme-name"),
			("gtk-3.0/settings.ini", "Settings", "gtk-icon-theme-name"),
		];
		let Some(config) = &self.config else {
			return Vec::new();
		};
		settings
			.iter()
			.filter_map(|(file, group, key)| {
				let settings = self.ini(&config.join(file))?;
				settings.get(group, key).map(str::to_owned)
			})
			.collect()
	}

	fn themed(&self, name: &str) -> Option<Image> {
		if !is_name(name) {
			return None;
		}
		let mut waiting = self.chosen_themes();
		waiting.extend(COMMON_THEMES.map(str::to_owned));
		waiting.reverse();
		let mut seen = HashSet::new();
		while let Some(theme) = waiting.pop() {
			if !is_name(&theme) || seen.len() == MAX_THEMES || !seen.insert(theme.clone()) {
				continue;
			}
			let bases: Vec<PathBuf> = self
				.data
				.iter()
				.map(|dir| dir.join("icons").join(&theme))
				.filter(|base| self.open(base).is_ok())
				.collect();
			let index = bases
				.iter()
				.find_map(|base| self.ini(&base.join("index.theme")));
			if let Some(image) = self.in_theme(&bases, index.as_ref(), name) {
				return Some(image);
			}
			let parents = index.iter().flat_map(|i| i.list("Icon Theme", "Inherits"));
			let parents: Vec<String> = parents
				.filter(|parent| *parent != "hicolor")
				.map(str::to_owned)
				.collect();
			waiting.extend(parents.into_iter().rev());
		}
		TYPES.iter().find_map(|(extension, _)| {
			let file = format!("pixmaps/{name}.{extension}");
			self.data
				.iter()
				.find_map(|dir| self.image(&dir.join(&file)))
		})
	}

	fn in_theme(&self, bases: &[PathBuf], index: Option<&Ini>, name: &str) -> Option<Image> {
		let directories = index.map_or_else(plain_directories, directories);
		directories.iter().find_map(|(directory, extension)| {
			let file = format!("{directory}/{name}.{extension}");
			bases.iter().find_map(|base| self.image(&base.join(&file)))
		})
	}
}

type Directories = Vec<(String, &'static str)>;

fn plain_directories() -> Directories {
	let sizes = PLAIN_SIZES.map(|size| (format!("{size}x{size}/apps"), "png"));
	std::iter::once(("scalable/apps".to_owned(), "svg"))
		.chain(sizes)
		.collect()
}

fn directories(index: &Ini) -> Directories {
	let theme = "Icon Theme";
	let names = index
		.list(theme, "Directories")
		.chain(index.list(theme, "ScaledDirectories"));
	let mut ranked = Vec::new();
	for name in names {
		let number = |key| index.get(name, key).and_then(|n| n.parse::<u32>().ok());
		let Some(size) = number("Size") else {
			continue;
		};
		let scale = number("Scale").unwrap_or(1);
		let (min, max) = match index.get(name, "Type") {
			Some("Fixed") => (size, size),
			Some("Scalable") => (
				number("MinSize").unwrap_or(size),
				number("MaxSize").unwrap_or(size),
			),
			_ => {
				let threshold = number("Threshold").unwrap_or(2);
				(
					size.saturating_sub(threshold),
					size.saturating_add(threshold),
				)
			}
		};
		let (min, max) = (min.saturating_mul(scale), max.saturating_mul(scale));
		let distance = min.saturating_sub(SIZE).max(SIZE.saturating_sub(max));
		for (extension, _) in TYPES {
			let blurred = extension == "png" && max < SIZE;
			ranked.push(((blurred, distance, scale), (name.to_owned(), extension)));
		}
	}
	ranked.sort_by_key(|(rank, _)| *rank);
	ranked.into_iter().map(|(_, place)| place).collect()
}

#[cfg(test)]
mod tests {
	use super::{Ini, directories};

	#[test]
	fn the_closest_directory_of_a_theme_comes_first() {
		let index = Ini::parse(
			"[Icon Theme]\nDirectories=16,48,128,any\n\
			 [16]\nSize=16\nType=Fixed\n\
			 [48]\nSize=48\nType=Fixed\n\
			 [128]\nSize=128\nType=Fixed\n\
			 [any]\nSize=128\nMinSize=8\nMaxSize=512\nType=Scalable\n",
		);
		let found = directories(&index);
		let found: Vec<String> = found
			.iter()
			.map(|(dir, ext)| format!("{dir}.{ext}"))
			.collect();
		let order = [
			"any.svg", "any.png", "48.svg", "16.svg", "128.svg", "128.png", "48.png", "16.png",
		];
		assert_eq!(found, order);
	}
}
