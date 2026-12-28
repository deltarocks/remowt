use std::borrow::Cow;
use std::env;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{BufRead, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, KeyInit, Mac};
use russh::keys::{Error, PublicKey, PublicKeyBase64 as _, parse_public_key_base64};
use sha1::Sha1;
use tracing::debug;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
	Known,
	Unknown,
	Revoked,
}

/// Check whether `pubkey` is trusted for `host:port` in `~/.ssh/known_hosts`.
pub fn check_known_hosts(host: &str, port: u16, pubkey: &PublicKey) -> Result<Trust, Error> {
	check_known_hosts_path(host, port, pubkey, known_hosts_path()?)
}

/// Check whether `pubkey` is trusted for `host:port` in `path`.
///
/// Follows OpenSSH's `hostfile.c` matching semantics:
/// - Globs (`*`, `?`), `!` negation, comma-separated host lists, and `|1|salt|hash` entries.
/// - Fields separated by any run of whitespace (spaces or tabs).
/// - Unparsable lines and unknown `@` markers are skipped.
/// - A matching `@revoked` entry for the key always rejects it.
/// - Any matching plain entry accepts the key, even if a stale entry for the same host and
///   algorithm appears elsewhere in the file.
/// - Only when no line matches, and a same-algorithm entry holds a different key, is
///   `Error::KeyChanged { line }` returned (with the 1-based file line number).
pub fn check_known_hosts_path<P: AsRef<Path>>(
	host: &str,
	port: u16,
	pubkey: &PublicKey,
	path: P,
) -> Result<Trust, Error> {
	let Ok(file) = File::open(path) else {
		return Ok(Trust::Unknown);
	};

	let host_port = host_port(host, port);
	debug!("known_hosts lookup for {host_port:?}");

	let mut matched = false;
	let mut changed_line = None;

	for (idx, line) in BufReader::new(file).lines().enumerate() {
		let line = line?;
		let line_no = idx + 1;

		let Some(entry) = parse_line(&line) else {
			continue;
		};
		if !host_matches(&host_port, entry.hosts) {
			continue;
		}
		if entry.revoked {
			if same_key(&entry.public_key, pubkey) {
				return Ok(Trust::Revoked);
			}
			continue;
		}
		if same_key(&entry.public_key, pubkey) {
			matched = true;
		} else if entry.public_key.algorithm() == pubkey.algorithm() {
			changed_line.get_or_insert(line_no);
		}
	}

	if matched {
		return Ok(Trust::Known);
	}
	match changed_line {
		Some(line) => Err(Error::KeyChanged { line }),
		None => Ok(Trust::Unknown),
	}
}

/// Adds `pubkey` for `host:port` to `path`, or to `~/.ssh/known_hosts`.
pub fn learn(host: &str, port: u16, pubkey: &PublicKey, path: Option<&Path>) -> Result<(), Error> {
	let path = match path {
		Some(path) => path.to_owned(),
		None => known_hosts_path()?,
	};
	if let Some(dir) = path.parent() {
		DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
	}
	let mut file = OpenOptions::new()
		.create(true)
		.read(true)
		.append(true)
		.mode(0o600)
		.open(&path)?;
	let mut line = String::new();
	if file.seek(SeekFrom::End(0))? > 0 {
		file.seek(SeekFrom::End(-1))?;
		let mut last = [0];
		file.read_exact(&mut last)?;
		if last != *b"\n" {
			line.push('\n');
		}
	}
	line.push_str(&format!(
		"{} {} {}\n",
		host_port(host, port),
		pubkey.algorithm(),
		pubkey.public_key_base64()
	));
	file.write_all(line.as_bytes())?;
	Ok(())
}

fn host_port(host: &str, port: u16) -> Cow<'_, str> {
	if port == 22 {
		Cow::Borrowed(host)
	} else {
		Cow::Owned(format!("[{host}]:{port}"))
	}
}

fn known_hosts_path() -> Result<PathBuf, Error> {
	env::home_dir()
		.map(|home| home.join(".ssh").join("known_hosts"))
		.ok_or(Error::NoHomeDir)
}

fn same_key(a: &PublicKey, b: &PublicKey) -> bool {
	a.algorithm() == b.algorithm() && a.key_data() == b.key_data()
}

struct ParsedLine<'a> {
	revoked: bool,
	hosts: &'a str,
	public_key: PublicKey,
}

fn parse_line(line: &str) -> Option<ParsedLine<'_>> {
	let line = line.trim();
	if line.is_empty() || line.starts_with('#') {
		return None;
	}

	let mut fields = line.split_whitespace();
	let first = fields.next()?;
	let (revoked, hosts) = if first.starts_with('@') {
		if first != "@revoked" {
			return None;
		}
		(true, fields.next()?)
	} else {
		(false, first)
	};

	let _key_type = fields.next()?;
	let b64 = fields.next()?;
	let public_key = parse_public_key_base64(b64).ok()?;

	Some(ParsedLine {
		revoked,
		hosts,
		public_key,
	})
}

fn host_matches(host: &str, pattern_field: &str) -> bool {
	let mut matched = false;
	for pattern in pattern_field.split(',') {
		let pattern = pattern.trim();
		if pattern.is_empty() {
			continue;
		}
		if let Some(rest) = pattern.strip_prefix("|1|") {
			if hashed_matches(rest, host) {
				return true;
			}
			continue;
		}
		let (negated, pattern) = match pattern.strip_prefix('!') {
			Some(rest) => (true, rest),
			None => (false, pattern),
		};
		if glob_matches(host, pattern) {
			if negated {
				return false;
			}
			matched = true;
		}
	}
	matched
}

/// OpenSSH `match_pattern`: `*` matches any run (including empty), `?` matches one char,
/// case-sensitive.
fn glob_matches(text: &str, pattern: &str) -> bool {
	let p: Vec<char> = pattern.chars().collect();
	let t: Vec<char> = text.chars().collect();
	let (mut pi, mut ti) = (0usize, 0usize);
	let (mut star, mut mark) = (None, 0usize);

	while ti < t.len() {
		let pc = p.get(pi).copied();
		let tc = t.get(ti).copied();
		if let (Some(pc), Some(tc)) = (pc, tc)
			&& (pc == '?' || pc == tc)
		{
			pi += 1;
			ti += 1;
		} else if pc == Some('*') {
			star = Some(pi);
			mark = ti;
			pi += 1;
		} else if let Some(s) = star {
			pi = s + 1;
			mark += 1;
			ti = mark;
		} else {
			return false;
		}
	}
	while p.get(pi) == Some(&'*') {
		pi += 1;
	}
	pi == p.len()
}

fn hashed_matches(rest: &str, host: &str) -> bool {
	let Some((salt_b64, hash_b64)) = rest.split_once('|') else {
		return false;
	};
	let (Ok(salt), Ok(hash)) = (BASE64.decode(salt_b64), BASE64.decode(hash_b64)) else {
		return false;
	};
	Hmac::<Sha1>::new_from_slice(&salt)
		.map(|hmac| hmac.chain_update(host).verify_slice(&hash).is_ok())
		.unwrap_or(false)
}

#[cfg(test)]
mod tests {
	use std::fs::File;
	use std::io::Write;

	use super::*;

	const KEY_A: &str = "AAAAC3NzaC1lZDI1NTE5AAAAICsMBDhtVmpjA0bCZd/VKZGm+ZlWHaIdTFWca6QP35EN";
	const KEY_B: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";

	fn key(b64: &str) -> PublicKey {
		parse_public_key_base64(b64).expect("valid test key")
	}

	fn trusts(
		host: &str,
		port: u16,
		key: &PublicKey,
		path: impl AsRef<Path>,
	) -> Result<bool, Error> {
		check_known_hosts_path(host, port, key, path).map(|trust| trust == Trust::Known)
	}

	fn fixture(dir: &Path, body: &str) -> PathBuf {
		let path = dir.join("known_hosts");
		File::create(&path)
			.expect("create fixture")
			.write_all(body.as_bytes())
			.expect("write fixture");
		path
	}

	#[test]
	fn standard_hashed_port_and_comment_lines() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = fixture(
			dir.path(),
			&format!(
				"[localhost]:13265 ssh-ed25519 {KEY_B}\n\
				 #pijul.org,37.120.161.53 ssh-ed25519 {KEY_A}\n\
				 pijul.org,37.120.161.53 ssh-ed25519 {KEY_A} comment with spaces\n\
				 |1|O33ESRMWPVkMYIwJ1Uw+n877jTo=|nuuC5vEqXlEZ/8BXQR7m619W6Ak= ssh-ed25519 {KEY_A}\n"
			),
		);

		assert!(trusts("localhost", 13265, &key(KEY_B), &path).unwrap());
		assert!(!trusts("localhost", 22, &key(KEY_B), &path).unwrap());
		assert!(trusts("pijul.org", 22, &key(KEY_A), &path).unwrap());
		assert!(trusts("example.com", 22, &key(KEY_A), &path).unwrap());
		assert!(!trusts("other.com", 22, &key(KEY_A), &path).unwrap());
	}

	#[test]
	fn globs_and_negation() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = fixture(
			dir.path(),
			&format!(
				"*.example.com,!bad.example.com ssh-ed25519 {KEY_A}\n\
				 db? ssh-ed25519 {KEY_B}\n"
			),
		);

		assert!(trusts("api.example.com", 22, &key(KEY_A), &path).unwrap());
		assert!(!trusts("bad.example.com", 22, &key(KEY_A), &path).unwrap());
		assert!(trusts("db1", 22, &key(KEY_B), &path).unwrap());
		assert!(!trusts("db10", 22, &key(KEY_B), &path).unwrap());
	}

	#[test]
	fn tabs_and_leading_whitespace() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = fixture(
			dir.path(),
			&format!(
				"tab.example\tssh-ed25519\t{KEY_A}\n\
				    indented.example   ssh-ed25519   {KEY_B}\n"
			),
		);

		assert!(trusts("tab.example", 22, &key(KEY_A), &path).unwrap());
		assert!(trusts("indented.example", 22, &key(KEY_B), &path).unwrap());
	}

	#[test]
	fn stale_entry_does_not_mask_match() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = fixture(
			dir.path(),
			&format!(
				"example.com ssh-ed25519 {KEY_B}\n\
				 example.com ssh-ed25519 {KEY_A}\n"
			),
		);

		assert!(trusts("example.com", 22, &key(KEY_A), &path).unwrap());
	}

	#[test]
	fn key_changed_reports_real_line_number() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = fixture(
			dir.path(),
			&format!(
				"# comment 1\n\
				 \n\
				 example.com ssh-ed25519 {KEY_B}\n"
			),
		);

		let err = trusts("example.com", 22, &key(KEY_A), &path).unwrap_err();
		assert!(matches!(err, Error::KeyChanged { line: 3 }), "got {err:?}");
	}

	#[test]
	fn corrupt_lines_and_unknown_markers_are_skipped() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = fixture(
			dir.path(),
			&format!(
				"junk-with-no-key\n\
				 @cert-authority *.example.com ssh-ed25519 {KEY_B}\n\
				 other.com ssh-ed25519 AAAAcorruptblob!!!!\n\
				 example.com ssh-ed25519 {KEY_A}\n"
			),
		);

		assert!(trusts("example.com", 22, &key(KEY_A), &path).unwrap());
	}

	#[test]
	fn revoked_key_is_rejected_even_when_also_listed() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = fixture(
			dir.path(),
			&format!(
				"example.com ssh-ed25519 {KEY_A}\n\
				 @revoked example.com ssh-ed25519 {KEY_A}\n"
			),
		);

		assert!(!trusts("example.com", 22, &key(KEY_A), &path).unwrap());
	}

	#[test]
	fn comment_on_pubkey_does_not_affect_comparison() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = fixture(dir.path(), &format!("example.com ssh-ed25519 {KEY_A}\n"));
		let mut with_comment = key(KEY_A);
		with_comment.set_comment("someone@laptop");

		assert!(trusts("example.com", 22, &with_comment, &path).unwrap());
	}

	#[test]
	fn missing_file_returns_false() {
		let dir = tempfile::tempdir().expect("tempdir");
		assert!(!trusts("example.com", 22, &key(KEY_A), dir.path().join("nope")).unwrap());
	}

	#[test]
	fn glob_matches_cases() {
		assert!(glob_matches("anything", "*"));
		assert!(glob_matches("", "*"));
		assert!(glob_matches("web1", "web*"));
		assert!(glob_matches("web1", "web?"));
		assert!(glob_matches("a.b.example.com", "*.example.com"));
		assert!(glob_matches("axxbyyc", "a*b*c"));
		assert!(!glob_matches("web12", "web?"));
		assert!(!glob_matches("web2", "web"));
		assert!(!glob_matches("Web1", "web*"));
	}

	#[test]
	fn a_learned_key_is_known_afterwards() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = dir.path().join("ssh/known_hosts");
		learn("web-1", 22, &key(KEY_A), Some(&path)).expect("a new file");
		let file = std::fs::read_to_string(&path).expect("written");
		std::fs::write(&path, file.trim_end()).expect("without its last newline");
		learn("web-1", 2222, &key(KEY_B), Some(&path)).expect("an existing file");

		assert!(trusts("web-1", 22, &key(KEY_A), &path).unwrap());
		assert!(trusts("web-1", 2222, &key(KEY_B), &path).unwrap());
		assert!(!trusts("web-1", 2222, &key(KEY_A), &path).is_ok_and(|trusted| trusted));
	}

	#[test]
	fn a_revoked_key_is_not_just_unknown() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = fixture(dir.path(), &format!("@revoked * ssh-ed25519 {KEY_A}\n"));

		let trust = check_known_hosts_path("web-1", 22, &key(KEY_A), &path).unwrap();
		assert_eq!(trust, Trust::Revoked);
	}
}
