#![cfg_attr(not(any(windows, test)), allow(dead_code))]

#[cfg(any(windows, test))]
use std::ffi::OsString;
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

#[cfg(any(windows, test))]
use crate::service::{Layout, ShareCommands, push};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Backing {
	pub server: String,
	pub port: Option<u16>,
	pub share: String,
	pub user: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ShareLayout {
	pub root: String,
	pub backing: Backing,
	pub owned: Vec<String>,
}

const MAX_OWNED: usize = 64;
const MAX_PATH_CHARS: usize = 240;
const MAX_SECRET_BYTES: usize = 1024;
const RESERVED_NAMES: [&str; 24] = [
	"CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM1", "COM2", "COM3", "COM4", "COM5",
	"COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8",
	"LPT9",
];
const SYSTEM_DIRS: [&str; 8] = [
	"windows",
	"program files",
	"program files (x86)",
	"programdata",
	"$recycle.bin",
	"system volume information",
	"recovery",
	"boot",
];

fn component(name: &str, what: &str) -> Result<(), String> {
	if name.is_empty() {
		return Err(format!("{what} has an empty path component"));
	}
	if name == "." || name == ".." {
		return Err(format!("{what} has a {name:?} component"));
	}
	if let Some(c) = name
		.chars()
		.find(|c| c.is_control() || r#"<>:"/\|?*"#.contains(*c))
	{
		return Err(format!("{what} has {c:?} in {name:?}"));
	}
	if name.ends_with([' ', '.']) {
		return Err(format!(
			"{what} has {name:?}, which ends in a space or a dot"
		));
	}
	let stem = name.split('.').next().unwrap_or(name).trim_end();
	if RESERVED_NAMES
		.iter()
		.any(|reserved| reserved.eq_ignore_ascii_case(stem))
	{
		return Err(format!("{what} has {name:?}, a reserved device name"));
	}
	Ok(())
}

fn checked_root(root: &str) -> Result<String, String> {
	let root = root.replace('/', "\\");
	let mut chars = root.chars();
	let (Some(drive), Some(':'), Some('\\')) = (chars.next(), chars.next(), chars.next()) else {
		return Err(format!(
			"the root {root:?} is not an absolute path on a local drive, such as D:\\ws\\project"
		));
	};
	if !drive.is_ascii_alphabetic() {
		return Err(format!(
			"the root {root:?} does not start with a drive letter"
		));
	}
	let rest = chars.as_str();
	if rest.is_empty() {
		return Err(format!(
			"the root {root:?} is a drive; it must be a directory below one"
		));
	}
	if root.chars().count() > MAX_PATH_CHARS {
		return Err(format!(
			"the root is longer than {MAX_PATH_CHARS} characters"
		));
	}
	for name in rest.split('\\') {
		component(name, "the root")?;
	}
	let first = rest.split('\\').next().unwrap_or_default();
	if SYSTEM_DIRS
		.iter()
		.any(|dir| dir.eq_ignore_ascii_case(first))
	{
		return Err(format!(
			"the root {root:?} lies in {first:?}, which belongs to the system"
		));
	}
	Ok(format!("{}:\\{rest}", drive.to_ascii_uppercase()))
}

fn checked_owned(root: &str, owned: Vec<String>) -> Result<Vec<String>, String> {
	if owned.len() > MAX_OWNED {
		return Err(format!(
			"{} owned directories, at most {MAX_OWNED} are allowed",
			owned.len()
		));
	}
	let mut out: Vec<String> = Vec::with_capacity(owned.len());
	for path in owned {
		let path = path.replace('/', "\\");
		if path.starts_with('\\') {
			return Err(format!(
				"the owned directory {path:?} is not relative to the root"
			));
		}
		for name in path.split('\\') {
			component(name, "an owned directory")?;
		}
		if root.chars().count() + 1 + path.chars().count() > MAX_PATH_CHARS {
			return Err(format!(
				"the owned directory {path:?} makes a path longer than {MAX_PATH_CHARS} characters"
			));
		}
		let lower = path.to_lowercase();
		for other in &out {
			let other_lower = other.to_lowercase();
			if other_lower == lower {
				return Err(format!("the owned directory {path:?} is listed twice"));
			}
			if lower.starts_with(&format!("{other_lower}\\"))
				|| other_lower.starts_with(&format!("{lower}\\"))
			{
				return Err(format!(
					"the owned directories {other:?} and {path:?} lie in each other"
				));
			}
		}
		out.push(path);
	}
	Ok(out)
}

fn checked_server(server: &str) -> Result<(), String> {
	if server.parse::<Ipv4Addr>().is_ok() {
		return Ok(());
	}
	let valid = !server.is_empty()
		&& server.len() <= 253
		&& server.split('.').all(|label| {
			!label.is_empty()
				&& label.len() <= 63
				&& !label.starts_with('-')
				&& !label.ends_with('-')
				&& label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
		});
	if valid {
		Ok(())
	} else {
		Err(format!(
			"the server {server:?} is neither an IPv4 address nor a host name"
		))
	}
}

fn checked_name(name: &str, what: &str, max: usize, forbidden: &str) -> Result<(), String> {
	if name.is_empty() || name.chars().count() > max {
		return Err(format!("the {what} must have 1 to {max} characters"));
	}
	if name.trim() != name {
		return Err(format!("the {what} {name:?} starts or ends with a space"));
	}
	if name == "." || name == ".." {
		return Err(format!("the {what} cannot be {name:?}"));
	}
	if let Some(c) = name
		.chars()
		.find(|c| c.is_control() || forbidden.contains(*c))
	{
		return Err(format!("the {what} {name:?} has {c:?}"));
	}
	Ok(())
}

fn checked_backing(backing: &Backing) -> Result<(), String> {
	checked_server(&backing.server)?;
	if backing.port == Some(0) {
		return Err("the port cannot be 0".to_owned());
	}
	checked_name(&backing.share, "share name", 80, r#"\/:*?"<>|"#)?;
	checked_name(&backing.user, "user name", 64, r#""/\[]:;|=,+*?<>@"#)
}

pub(crate) fn checked_secret(secret: &str) -> Result<(), String> {
	if secret.is_empty() || secret.len() > MAX_SECRET_BYTES {
		return Err(format!(
			"the secret must have 1 to {MAX_SECRET_BYTES} bytes"
		));
	}
	if secret.contains('\0') {
		return Err("the secret has a NUL character".to_owned());
	}
	Ok(())
}

impl ShareLayout {
	pub(crate) fn checked(
		root: &str,
		backing: Backing,
		owned: Vec<String>,
	) -> Result<Self, String> {
		let root = checked_root(root)?;
		let owned = checked_owned(&root, owned)?;
		checked_backing(&backing)?;
		Ok(Self {
			root,
			backing,
			owned,
		})
	}

	pub(crate) fn unc(&self) -> String {
		format!(r"\\{}\{}", self.backing.server, self.backing.share)
	}

	#[cfg(any(windows, test))]
	fn layout_args(&self, verb: &str) -> Vec<OsString> {
		let mut args = vec![OsString::from(verb)];
		push(&mut args, "root", &self.root);
		push(&mut args, "backing", self.unc());
		for owned in &self.owned {
			push(&mut args, "owned", owned);
		}
		args
	}

	#[cfg(any(windows, test))]
	fn share_args(&self, verb: &str) -> Vec<OsString> {
		let mut args = vec![OsString::from(verb)];
		push(&mut args, "server", &self.backing.server);
		push(&mut args, "share", &self.backing.share);
		if let Some(port) = self.backing.port {
			push(&mut args, "port", port.to_string());
		}
		push(&mut args, "user", &self.backing.user);
		args
	}

	#[cfg(any(windows, test))]
	pub(crate) fn layout(&self, program: &Path) -> Layout {
		let mut watch = self.layout_args("watch");
		watch.insert(1, OsString::from("--apply"));
		Layout {
			program: program.to_owned(),
			share: Some(ShareCommands {
				map: self.share_args("map"),
				unmap: self.share_args("unmap"),
			}),
			watch,
			remove: self.layout_args("remove"),
			backing: Some(PathBuf::from(self.unc())),
		}
	}
}

const STORED_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Stored {
	version: u32,
	#[serde(flatten)]
	layout: ShareLayout,
}

pub(crate) struct LayoutStore {
	path: PathBuf,
}

impl LayoutStore {
	pub(crate) fn new(path: PathBuf) -> Self {
		Self { path }
	}

	#[cfg(windows)]
	pub(crate) fn system() -> Self {
		let data = std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
		Self::new(PathBuf::from(data).join("remowt").join("share-layout.json"))
	}

	pub(crate) fn path(&self) -> &Path {
		&self.path
	}

	pub(crate) fn load(&self) -> Option<ShareLayout> {
		let text = match secure::read(&self.path) {
			Ok(Some(text)) => text,
			Ok(None) => {
				debug!(path = %self.path.display(), "no share layout was kept");
				return None;
			}
			Err(e) => {
				warn!(path = %self.path.display(), "the kept share layout is not used: {e}");
				return None;
			}
		};
		let stored: Stored = match serde_json::from_str(&text) {
			Ok(stored) => stored,
			Err(e) => {
				warn!(path = %self.path.display(), "the kept share layout is not used, it does not parse: {e}");
				return None;
			}
		};
		if stored.version != STORED_VERSION {
			warn!(
				path = %self.path.display(),
				version = stored.version,
				"the kept share layout is not used, its version is unknown"
			);
			return None;
		}
		let layout = stored.layout;
		match ShareLayout::checked(&layout.root, layout.backing.clone(), layout.owned.clone()) {
			Ok(checked) if checked == layout => Some(checked),
			Ok(_) => {
				warn!(path = %self.path.display(), "the kept share layout is not used, it is not in its checked form");
				None
			}
			Err(e) => {
				warn!(path = %self.path.display(), "the kept share layout is not used: {e}");
				None
			}
		}
	}

	pub(crate) fn save(&self, layout: &ShareLayout) -> io::Result<()> {
		let text = serde_json::to_string_pretty(&Stored {
			version: STORED_VERSION,
			layout: layout.clone(),
		})
		.map_err(io::Error::other)?;
		secure::write(&self.path, text.as_bytes())
	}
}

#[cfg(not(windows))]
mod secure {
	use std::io;
	use std::path::Path;

	pub(super) fn read(path: &Path) -> io::Result<Option<String>> {
		match std::fs::read_to_string(path) {
			Ok(text) => Ok(Some(text)),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(e) => Err(e),
		}
	}

	pub(super) fn write(path: &Path, data: &[u8]) -> io::Result<()> {
		if let Some(dir) = path.parent() {
			std::fs::create_dir_all(dir)?;
		}
		let partial = path.with_extension("partial");
		std::fs::write(&partial, data)?;
		std::fs::rename(&partial, path)
	}
}

#[cfg(windows)]
mod secure {
	use std::ffi::c_void;
	use std::fs::File;
	use std::io::{self, Read as _, Write as _};
	use std::os::windows::ffi::OsStrExt as _;
	use std::os::windows::fs::OpenOptionsExt as _;
	use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
	use std::path::Path;
	use std::ptr::null_mut;

	use windows_sys::Win32::Foundation::{
		ERROR_ALREADY_EXISTS, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree,
	};
	use windows_sys::Win32::Security::Authorization::{
		ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
		SE_FILE_OBJECT,
	};
	use windows_sys::Win32::Security::{
		ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce, IsWellKnownSid,
		OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
		WinBuiltinAdministratorsSid, WinLocalSystemSid,
	};
	use windows_sys::Win32::Storage::FileSystem::{
		CREATE_ALWAYS, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL,
		MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, READ_CONTROL,
	};

	const DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
	const FILE_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";
	const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
	const ACCESS_DENIED_ACE_TYPE: u8 = 1;
	const SYSTEM_AUDIT_ACE_TYPE: u8 = 2;
	const SYSTEM_ALARM_ACE_TYPE: u8 = 3;
	const WRITE_RIGHTS: u32 =
		0x0002
			| 0x0004 | 0x0010
			| 0x0100 | 0x0001_0000
			| 0x0004_0000
			| 0x0008_0000
			| 0x1000_0000
			| 0x4000_0000;

	fn wide(path: &Path) -> Vec<u16> {
		path.as_os_str().encode_wide().chain(Some(0)).collect()
	}

	struct Descriptor(PSECURITY_DESCRIPTOR);

	impl Descriptor {
		fn from_sddl(sddl: &str) -> io::Result<Self> {
			let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
			let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
			let converted = unsafe {
				ConvertStringSecurityDescriptorToSecurityDescriptorW(
					sddl.as_ptr(),
					SDDL_REVISION_1,
					&mut descriptor,
					null_mut(),
				)
			};
			if converted == 0 {
				return Err(io::Error::last_os_error());
			}
			Ok(Self(descriptor))
		}

		fn attributes(&self) -> SECURITY_ATTRIBUTES {
			SECURITY_ATTRIBUTES {
				nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
				lpSecurityDescriptor: self.0,
				bInheritHandle: 0,
			}
		}
	}

	impl Drop for Descriptor {
		fn drop(&mut self) {
			unsafe { LocalFree(self.0 as *mut c_void) };
		}
	}

	fn trusted(sid: PSID) -> bool {
		unsafe {
			IsWellKnownSid(sid, WinLocalSystemSid) != 0
				|| IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
		}
	}

	fn check(file: &File) -> io::Result<()> {
		let mut owner: PSID = null_mut();
		let mut dacl: *mut ACL = null_mut();
		let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
		let status = unsafe {
			GetSecurityInfo(
				file.as_raw_handle() as _,
				SE_FILE_OBJECT,
				OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
				&mut owner,
				null_mut(),
				&mut dacl,
				null_mut(),
				&mut descriptor,
			)
		};
		if status != 0 {
			return Err(io::Error::from_raw_os_error(status as i32));
		}
		let descriptor = Descriptor(descriptor);
		if owner.is_null() || !trusted(owner) {
			return Err(io::Error::other(
				"its owner is neither SYSTEM nor Administrators",
			));
		}
		if dacl.is_null() {
			return Err(io::Error::other("it has no DACL, so everyone may write it"));
		}
		let count = unsafe { (*dacl).AceCount };
		for index in 0..u32::from(count) {
			let mut ace: *mut c_void = null_mut();
			if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
				return Err(io::Error::last_os_error());
			}
			let kind = unsafe { (*(ace as *const ACE_HEADER)).AceType };
			match kind {
				ACCESS_DENIED_ACE_TYPE | SYSTEM_AUDIT_ACE_TYPE | SYSTEM_ALARM_ACE_TYPE => {}
				ACCESS_ALLOWED_ACE_TYPE => {
					let allowed = ace as *const ACCESS_ALLOWED_ACE;
					let mask = unsafe { (*allowed).Mask };
					let sid = unsafe { &raw const (*allowed).SidStart } as PSID;
					if mask & WRITE_RIGHTS != 0 && !trusted(sid) {
						return Err(io::Error::other(
							"its DACL lets someone other than SYSTEM and Administrators write it",
						));
					}
				}
				other => {
					return Err(io::Error::other(format!(
						"its DACL has an entry of type {other}, which is not checked"
					)));
				}
			}
		}
		drop(descriptor);
		Ok(())
	}

	pub(super) fn read(path: &Path) -> io::Result<Option<String>> {
		let mut file = match std::fs::OpenOptions::new()
			.read(true)
			.access_mode(GENERIC_READ | READ_CONTROL)
			.open(path)
		{
			Ok(file) => file,
			Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
			Err(e) => return Err(e),
		};
		check(&file)?;
		let mut text = String::new();
		file.read_to_string(&mut text)?;
		Ok(Some(text))
	}

	pub(super) fn write(path: &Path, data: &[u8]) -> io::Result<()> {
		if let Some(dir) = path.parent() {
			let descriptor = Descriptor::from_sddl(DIR_SDDL)?;
			let attributes = descriptor.attributes();
			if unsafe { CreateDirectoryW(wide(dir).as_ptr(), &attributes) } == 0 {
				let error = io::Error::last_os_error();
				if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
					return Err(error);
				}
			}
		}
		let partial = path.with_extension("partial");
		let descriptor = Descriptor::from_sddl(FILE_SDDL)?;
		let attributes = descriptor.attributes();
		let handle = unsafe {
			CreateFileW(
				wide(&partial).as_ptr(),
				GENERIC_WRITE | READ_CONTROL,
				0,
				&attributes,
				CREATE_ALWAYS,
				FILE_ATTRIBUTE_NORMAL,
				null_mut(),
			)
		};
		if handle == INVALID_HANDLE_VALUE {
			return Err(io::Error::last_os_error());
		}
		let mut file = File::from(unsafe { OwnedHandle::from_raw_handle(handle as _) });
		file.write_all(data)?;
		file.sync_all()?;
		check(&file)?;
		drop(file);
		let moved = unsafe {
			MoveFileExW(
				wide(&partial).as_ptr(),
				wide(path).as_ptr(),
				MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
			)
		};
		if moved == 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn backing() -> Backing {
		Backing {
			server: "192.168.49.1".to_owned(),
			port: Some(8457),
			share: "project".to_owned(),
			user: "remowt".to_owned(),
		}
	}

	fn owned(names: &[&str]) -> Vec<String> {
		names.iter().map(|n| (*n).to_owned()).collect()
	}

	fn refused(root: &str, backing: Backing, names: &[&str], needle: &str) {
		match ShareLayout::checked(root, backing, owned(names)) {
			Err(message) => assert!(message.contains(needle), "{message:?} lacks {needle:?}"),
			Ok(layout) => panic!("{layout:?} was accepted, expected {needle:?}"),
		}
	}

	#[test]
	fn a_layout_is_normalized_and_turned_into_the_guestfs_commands() {
		let layout = ShareLayout::checked(
			"d:/ws/project",
			backing(),
			owned(&["target", "crates/app/target"]),
		)
		.expect("valid");
		assert_eq!(layout.root, r"D:\ws\project");
		assert_eq!(layout.owned, [r"target", r"crates\app\target"]);
		let commands = layout.layout(Path::new(r"C:\sbx\sbx-guestfs.exe"));
		let strings = |args: &[OsString]| -> Vec<String> {
			args.iter()
				.map(|a| a.to_string_lossy().into_owned())
				.collect()
		};
		assert_eq!(
			strings(&commands.watch),
			[
				"watch",
				"--apply",
				r"--root=D:\ws\project",
				r"--backing=\\192.168.49.1\project",
				"--owned=target",
				r"--owned=crates\app\target",
			]
		);
		assert_eq!(
			strings(&commands.remove),
			[
				"remove",
				r"--root=D:\ws\project",
				r"--backing=\\192.168.49.1\project",
				"--owned=target",
				r"--owned=crates\app\target",
			]
		);
		let share = commands.share.expect("share commands");
		assert_eq!(
			strings(&share.map),
			[
				"map",
				"--server=192.168.49.1",
				"--share=project",
				"--port=8457",
				"--user=remowt"
			]
		);
		assert_eq!(strings(&share.unmap)[0], "unmap");
		assert_eq!(
			commands.backing,
			Some(PathBuf::from(r"\\192.168.49.1\project"))
		);
		let without_port = ShareLayout::checked(
			r"D:\p",
			Backing {
				port: None,
				..backing()
			},
			vec![],
		)
		.expect("valid")
		.layout(Path::new("g"));
		assert!(
			!strings(&without_port.share.expect("share").map)
				.iter()
				.any(|a| a.starts_with("--port"))
		);
	}

	#[test]
	fn roots_that_are_not_a_local_directory_below_a_drive_are_refused() {
		for (root, needle) in [
			(r"\\server\share\x", "not an absolute path"),
			(r"\\?\D:\x", "not an absolute path"),
			(r"relative\x", "not an absolute path"),
			("D:", "not an absolute path"),
			(r"D:\", "is a drive"),
			(r"1:\x", "drive letter"),
			(r"D:\ws\..\x", "\"..\""),
			(r"D:\ws\.\x", "\".\""),
			(r"D:\ws\\x", "empty path component"),
			(r"D:\ws\", "empty path component"),
			(r"D:\ws\a:b", "':'"),
			(r"D:\ws\a*b", "'*'"),
			("D:\\ws\\a\u{1}b", "'\\u{1}'"),
			(r"D:\ws\name.", "ends in a space or a dot"),
			(r"D:\ws\name ", "ends in a space or a dot"),
			(r"D:\ws\CON", "reserved device name"),
			(r"D:\ws\nul.txt", "reserved device name"),
			(r"D:\ws\com1", "reserved device name"),
			(r"C:\Windows\x", "belongs to the system"),
			(r"C:\program files\x", "belongs to the system"),
			(r"D:\ProgramData", "belongs to the system"),
		] {
			refused(root, backing(), &[], needle);
		}
		let long = format!(r"D:\{}", "a".repeat(MAX_PATH_CHARS));
		refused(&long, backing(), &[], "longer than");
		assert!(ShareLayout::checked(r"D:\console\x", backing(), vec![]).is_ok());
		assert!(ShareLayout::checked(r"E:\my project\src", backing(), vec![]).is_ok());
	}

	#[test]
	fn owned_directories_must_be_distinct_names_inside_the_root() {
		for (names, needle) in [
			(&[r"\target"][..], "not relative"),
			(&["/target"][..], "not relative"),
			(&["../target"][..], "\"..\""),
			(&["a//b"][..], "empty path component"),
			(&["C:target"][..], "':'"),
			(&["target", "Target"][..], "listed twice"),
			(&["target", "target/debug"][..], "lie in each other"),
			(&["a/b", "a"][..], "lie in each other"),
			(&["aux"][..], "reserved device name"),
		] {
			refused(r"D:\ws", backing(), names, needle);
		}
		let many: Vec<String> = (0..=MAX_OWNED).map(|n| format!("t{n}")).collect();
		let names: Vec<&str> = many.iter().map(String::as_str).collect();
		refused(r"D:\ws", backing(), &names, "at most");
		assert!(
			ShareLayout::checked(
				r"D:\ws",
				backing(),
				owned(&["target", "targets", "a/target"])
			)
			.is_ok()
		);
	}

	#[test]
	fn the_backing_must_name_a_server_share_and_user_smb_takes() {
		let with = |change: fn(&mut Backing)| {
			let mut b = backing();
			change(&mut b);
			b
		};
		for (b, needle) in [
			(with(|b| b.server = String::new()), "neither"),
			(with(|b| b.server = "-bad.example".to_owned()), "neither"),
			(with(|b| b.server = "a_b".to_owned()), "neither"),
			(with(|b| b.server = "fe80::1".to_owned()), "neither"),
			(
				with(|b| b.server = format!("{}.x", "a".repeat(64))),
				"neither",
			),
			(with(|b| b.port = Some(0)), "port"),
			(with(|b| b.share = String::new()), "1 to 80"),
			(with(|b| b.share = "a/b".to_owned()), "'/'"),
			(with(|b| b.share = " s".to_owned()), "space"),
			(with(|b| b.share = "..".to_owned()), "cannot be"),
			(with(|b| b.user = "a@b".to_owned()), "'@'"),
			(with(|b| b.user = "u".repeat(65)), "1 to 64"),
			(with(|b| b.user = "u\n".to_owned()), "space"),
		] {
			refused(r"D:\ws", b, &[], needle);
		}
		for server in ["host", "host.example", "10.0.2.2", "a-b.c-d"] {
			assert!(
				ShareLayout::checked(r"D:\ws", with_server(server), vec![]).is_ok(),
				"{server}"
			);
		}
	}

	fn with_server(server: &str) -> Backing {
		Backing {
			server: server.to_owned(),
			..backing()
		}
	}

	#[test]
	fn a_secret_is_some_bytes_without_nul() {
		assert!(checked_secret("hunter2").is_ok());
		assert!(checked_secret("").is_err());
		assert!(checked_secret("a\0b").is_err());
		assert!(checked_secret(&"x".repeat(MAX_SECRET_BYTES)).is_ok());
		assert!(checked_secret(&"x".repeat(MAX_SECRET_BYTES + 1)).is_err());
	}

	#[test]
	fn the_store_keeps_a_layout_without_a_secret_and_refuses_what_it_did_not_write() {
		let dir = tempfile::tempdir().expect("tempdir");
		let store = LayoutStore::new(dir.path().join("remowt").join("share-layout.json"));
		assert_eq!(store.load(), None);
		let layout = ShareLayout::checked(r"D:\ws", backing(), owned(&["target"])).expect("valid");
		store.save(&layout).expect("saved");
		assert_eq!(store.load(), Some(layout.clone()));
		let text = std::fs::read_to_string(store.path()).expect("read");
		assert!(text.contains("\"version\": 1"), "{text}");
		assert!(!text.contains("secret"), "{text}");
		for bad in [
			"not json",
			r#"{"version":2,"root":"D:\\ws","backing":{"server":"s","port":null,"share":"p","user":"u"},"owned":[]}"#,
			r#"{"version":1,"root":"C:\\Windows\\x","backing":{"server":"s","port":null,"share":"p","user":"u"},"owned":[]}"#,
			r#"{"version":1,"root":"d:/ws","backing":{"server":"s","port":null,"share":"p","user":"u"},"owned":[]}"#,
		] {
			std::fs::write(store.path(), bad).expect("write");
			assert_eq!(store.load(), None, "{bad}");
		}
	}
}
