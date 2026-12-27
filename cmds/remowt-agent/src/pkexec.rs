use std::ffi::{OsStr, OsString};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use nix::unistd::{User, getuid};

pub const NAME: &str = "pkexec";
const NOT_RUN: i32 = 127;

#[derive(Debug, PartialEq, Eq)]
struct Request {
	user: String,
	keep_cwd: bool,
	command: Vec<OsString>,
}

pub fn is_asked_for() -> bool {
	std::env::args_os()
		.next()
		.is_some_and(|name| Path::new(&name).file_name() == Some(OsStr::new(NAME)))
}

pub fn run() -> i32 {
	let args: Vec<OsString> = std::env::args_os().skip(1).collect();
	if args.first().is_some_and(|arg| arg == "--version") {
		println!("pkexec of remowt-agent {}", env!("CARGO_PKG_VERSION"));
		return 0;
	}
	match exec(args) {
		Ok(never) => match never {},
		Err(e) => {
			eprintln!("pkexec: {e:#}");
			NOT_RUN
		}
	}
}

fn parse(args: Vec<OsString>) -> anyhow::Result<Request> {
	let mut request = Request {
		user: "root".to_owned(),
		keep_cwd: false,
		command: Vec::new(),
	};
	let mut args = args.into_iter();
	while let Some(arg) = args.next() {
		match arg.to_str() {
			Some("--user" | "-u") => {
				request.user = args
					.next()
					.and_then(|user| user.into_string().ok())
					.ok_or_else(|| anyhow::anyhow!("--user needs a name"))?;
			}
			Some("--keep-cwd") => request.keep_cwd = true,
			Some("--disable-internal-agent") => {}
			Some(option) if option.starts_with('-') => anyhow::bail!("unknown option {option}"),
			_ => {
				request.command.push(arg);
				request.command.extend(args);
				break;
			}
		}
	}
	Ok(request)
}

fn exec(args: Vec<OsString>) -> anyhow::Result<std::convert::Infallible> {
	let path = std::env::var_os("PATH").unwrap_or_default();
	let Some(run0) = find(OsStr::new("run0"), &path) else {
		let Some(real) = find(OsStr::new(NAME), &path) else {
			anyhow::bail!("neither run0 nor pkexec is installed");
		};
		return Err(Command::new(real).args(args).exec().into());
	};
	let mut request = parse(args)?;
	let user = User::from_name(&request.user)?
		.ok_or_else(|| anyhow::anyhow!("no user {}", request.user))?;
	if let Some(program) = request.command.first_mut() {
		let found = find(program, &path)
			.ok_or_else(|| anyhow::anyhow!("no program {}", program.to_string_lossy()))?;
		*program = std::path::absolute(found)?.into_os_string();
	}
	let dir = if request.keep_cwd {
		std::env::current_dir()?
	} else {
		user.dir
	};
	let mut command = Command::new(run0);
	command
		.arg(format!("--user={}", request.user))
		.arg("--chdir")
		.arg(dir)
		.arg("--background=")
		.arg(format!("--setenv=PKEXEC_UID={}", getuid()))
		.arg("--")
		.args(request.command);
	Err(command.exec().into())
}

fn find(program: &OsStr, path: &OsStr) -> Option<PathBuf> {
	let own = std::fs::metadata("/proc/self/exe").ok();
	let runs = |file: &PathBuf| {
		std::fs::metadata(file).is_ok_and(|meta| {
			let same = own
				.as_ref()
				.is_some_and(|own| (own.dev(), own.ino()) == (meta.dev(), meta.ino()));
			meta.is_file() && meta.permissions().mode() & 0o111 != 0 && !same
		})
	};
	if program.as_encoded_bytes().contains(&b'/') {
		return Some(PathBuf::from(program)).filter(runs);
	}
	std::env::split_paths(path)
		.map(|dir| dir.join(program))
		.find(runs)
}

#[cfg(test)]
mod tests {
	use super::{Request, parse};

	fn parsed(args: &[&str]) -> anyhow::Result<Request> {
		parse(args.iter().map(Into::into).collect())
	}

	#[test]
	fn options_end_at_the_program() {
		let request = parsed(&["--user", "bob", "--keep-cwd", "ls", "--user", "-l"]);
		let expected = Request {
			user: "bob".to_owned(),
			keep_cwd: true,
			command: ["ls", "--user", "-l"].map(Into::into).to_vec(),
		};
		assert_eq!(request.expect("parsed"), expected);
		assert_eq!(parsed(&["id"]).expect("parsed").user, "root");
		assert!(parsed(&["--user"]).is_err());
		assert!(parsed(&["--nonsense", "id"]).is_err());
	}
}
