use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, ensure};
use bifrostlink::Resource;
use camino::{Utf8Path, Utf8PathBuf};
use remowt_endpoints::fs::FsClient;
use remowt_link_shared::BifConfig;
use remowt_ui_prompt::Prompter;
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::time::timeout;
use tracing::{debug, error, warn};

use self::filter::Access;
use self::keys::parse_secret_keys;
use crate::{ExposedUnix, Remowt, WriteOptions, sh_quote};

mod filter;
mod keys;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

const PROBE: &str = "command -v gpg && command -v gpgconf && printf %s \"$PATH\"";
const IMPORT_REMOTE_KEYRING: &str = r#"
home=$("$2" --list-dirs homedir) && [ -d "$home" ] || exit 0
"$1" --batch --export | GNUPGHOME="$3" "$1" --batch --quiet --import
"$1" --batch --export-ownertrust | GNUPGHOME="$3" "$1" --batch --quiet --import-ownertrust
exit 0
"#;

pub struct ForwardedGpg {
	remowt: Remowt,
	home: Utf8PathBuf,
	path: String,
	agent: ExposedUnix,
	dir: Resource<Utf8PathBuf>,
}

impl ForwardedGpg {
	pub fn path(&self) -> &str {
		&self.path
	}

	pub async fn close(self) {
		drop(self.agent);
		let removed = timeout(
			CLOSE_TIMEOUT,
			self.remowt
				.gpg_tool("gpgconf", &self.home, &["--remove-socketdir"]),
		)
		.await;
		match removed {
			Ok(Ok(_)) => {}
			Ok(Err(e)) => warn!("removing the forwarded gpg socket directory failed: {e:#}"),
			Err(_) => warn!("removing the forwarded gpg socket directory timed out"),
		}
		drop(self.dir);
	}
}

impl Remowt {
	pub async fn forward_gpg(&self, prompter: impl Prompter + 'static) -> Result<ForwardedGpg> {
		self.forward_gpg_from(None, prompter).await
	}

	async fn forward_gpg_from(
		&self,
		local_home: Option<&Path>,
		prompter: impl Prompter + 'static,
	) -> Result<ForwardedGpg> {
		let home = local_dir("homedir", local_home).await?;
		ensure!(home.is_dir(), "no local gpg home at {}", home.display());
		let listing = local_gpg(
			"gpg",
			local_home,
			&["--batch", "--with-colons", "--with-keygrip", "-K"],
		)
		.await?;
		let secret = parse_secret_keys(&String::from_utf8_lossy(&listing));
		ensure!(
			!secret.by_grip.is_empty(),
			"the local gpg has no secret keys"
		);
		let mut export = vec!["--batch", "--export"];
		export.extend(secret.primaries.iter().map(String::as_str));
		let public = local_gpg("gpg", local_home, &export).await?;
		let trust = local_gpg("gpg", local_home, &["--batch", "--export-ownertrust"]).await?;
		let trust = own_trust(&String::from_utf8_lossy(&trust), &secret.primaries);

		local_gpg("gpgconf", local_home, &["--launch", "gpg-agent"]).await?;
		let socket = local_dir("agent-extra-socket", local_home).await?;
		UnixStream::connect(&socket).await.with_context(|| {
			format!(
				"connecting to the local gpg-agent's extra socket {}",
				socket.display()
			)
		})?;

		let mut probe = self.cmd("sh");
		probe.args(["-c", PROBE]);
		let probed = probe
			.run_string()
			.await
			.context("looking for gpg on the remote")?;
		let mut lines = probed.splitn(3, '\n');
		let (Some(gpg), Some(gpgconf), Some(remote_path)) =
			(lines.next(), lines.next(), lines.next())
		else {
			return Err(anyhow!("unexpected answer to the gpg lookup: {probed:?}"));
		};

		let fs: FsClient<BifConfig> = self.endpoints();
		let dir = fs
			.mktemp_dir()
			.await
			.map_err(|e| anyhow!("agent failed to create a directory: {e}"))?;
		let home = dir.join("gnupg");
		let bin = dir.join("bin");
		let keyring = dir.join("keys.gpg");
		let ownertrust = dir.join("ownertrust");
		let shim = |program: &str| {
			format!(
				"#!/bin/sh\nGNUPGHOME={} exec {} \"$@\"\n",
				sh_quote(&home),
				sh_quote(program)
			)
		};
		for (path, mode, data) in [
			(home.join("gpg.conf"), 0o600, b"no-autostart\n".to_vec()),
			(bin.join("gpg"), 0o700, shim(gpg).into_bytes()),
			(bin.join("gpgconf"), 0o700, shim(gpgconf).into_bytes()),
			(keyring.clone(), 0o600, public),
			(ownertrust.clone(), 0o600, trust.into_bytes()),
		] {
			self.write_file(
				WriteOptions {
					path,
					mode: Some(mode),
					parents: Some(0o700),
				},
				data.as_slice(),
			)
			.await?;
		}
		self.gpg_tool(
			gpg,
			&home,
			&["--batch", "--quiet", "--import", keyring.as_str()],
		)
		.await
		.context("importing the public keys on the remote")?;
		let mut import = self.cmd("sh");
		import.args([
			"-c",
			IMPORT_REMOTE_KEYRING,
			"sh",
			gpg,
			gpgconf,
			home.as_str(),
		]);
		import
			.run()
			.await
			.context("importing the remote's own public keys")?;
		for args in [
			&[
				"--batch",
				"--quiet",
				"--import-ownertrust",
				ownertrust.as_str(),
			][..],
			&["--batch", "--quiet", "--check-trustdb"],
		] {
			self.gpg_tool(gpg, &home, args)
				.await
				.context("importing the owner trust on the remote")?;
		}

		let remote_socket = self
			.gpg_tool(gpgconf, &home, &["--list-dirs", "agent-socket"])
			.await?;
		let access = Arc::new(Access::new(prompter, secret.by_grip));
		let agent = self
			.expose_unix(
				Utf8Path::new(remote_socket.trim_end_matches('\n')),
				move |client| {
					let access = access.clone();
					let socket = socket.clone();
					async move {
						let agent = match UnixStream::connect(&socket).await {
							Ok(agent) => agent,
							Err(e) => {
								error!("connecting to the local gpg-agent failed: {e}");
								return;
							}
						};
						if let Err(e) = access.serve(client, agent).await {
							debug!("forwarded gpg-agent connection ended: {e}");
						}
					}
				},
			)
			.await?;

		Ok(ForwardedGpg {
			remowt: self.clone(),
			home,
			path: format!("{bin}:{remote_path}"),
			agent,
			dir,
		})
	}

	async fn gpg_tool(&self, program: &str, home: &Utf8Path, args: &[&str]) -> Result<String> {
		let mut cmd = self.cmd(program);
		cmd.env("GNUPGHOME", home).args(args);
		cmd.run_string().await
	}
}

fn own_trust(ownertrust: &str, primaries: &[String]) -> String {
	ownertrust
		.lines()
		.filter(|line| {
			line.split_once(':')
				.is_some_and(|(fingerprint, _)| primaries.iter().any(|p| p == fingerprint))
		})
		.map(|line| format!("{line}\n"))
		.collect()
}

async fn local_dir(name: &str, home: Option<&Path>) -> Result<PathBuf> {
	let mut path = local_gpg("gpgconf", home, &["--list-dirs", name]).await?;
	if path.last() == Some(&b'\n') {
		path.pop();
	}
	Ok(PathBuf::from(OsString::from_vec(path)))
}

async fn local_gpg(program: &str, home: Option<&Path>, args: &[&str]) -> Result<Vec<u8>> {
	let mut cmd = Command::new(program);
	cmd.args(args).kill_on_drop(true);
	if let Some(home) = home {
		cmd.env("GNUPGHOME", home);
	}
	let output = cmd
		.output()
		.await
		.with_context(|| format!("running local {program}"))?;
	ensure!(
		output.status.success(),
		"local {program} {args:?} failed with {}: {}",
		output.status,
		String::from_utf8_lossy(&output.stderr).trim()
	);
	Ok(output.stdout)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use std::collections::VecDeque;
	use std::path::Path;
	use std::sync::{Arc, Mutex};
	use std::time::Duration;

	use remowt_ui_prompt::{Prompter, Result, Source};
	use tokio::time::{sleep, timeout};

	use super::{ForwardedGpg, local_gpg};
	use crate::Remowt;
	use crate::testing::local;

	const STEP: Duration = Duration::from_secs(60);
	const NO: u32 = 0;
	const YES: u32 = 1;
	const YES_UNTIL_DISCONNECT: u32 = 3;

	#[derive(Clone, Default)]
	struct Scripted {
		answers: Arc<Mutex<VecDeque<u32>>>,
		asked: Arc<Mutex<Vec<(String, String)>>>,
	}

	impl Scripted {
		fn will_answer(&self, answers: &[u32]) {
			self.answers.lock().expect("lock").extend(answers);
		}

		fn take_asked(&self) -> Vec<(String, String)> {
			assert!(self.answers.lock().expect("lock").is_empty());
			std::mem::take(&mut self.asked.lock().expect("lock"))
		}
	}

	impl Prompter for Scripted {
		async fn prompt_enum(
			&self,
			prompt: &str,
			description: &str,
			_variants: &[&str],
			_source: &[Source],
		) -> Result<u32> {
			self.asked
				.lock()
				.expect("lock")
				.push((prompt.to_owned(), description.to_owned()));
			let answer = self.answers.lock().expect("lock").pop_front();
			Ok(answer.expect("a prompt was expected"))
		}

		async fn prompt_text(&self, _: bool, _: &str, _: &str, _: &[Source]) -> Result<String> {
			unreachable!()
		}

		async fn display_text(&self, _: bool, _: &str, _: &[Source]) -> Result<()> {
			unreachable!()
		}
	}

	struct LocalHome(tempfile::TempDir);

	impl LocalHome {
		fn path(&self) -> &Path {
			self.0.path()
		}
	}

	impl Drop for LocalHome {
		fn drop(&mut self) {
			for args in [["--kill", "all"].as_slice(), &["--remove-socketdir"]] {
				let _ = std::process::Command::new("gpgconf")
					.env("GNUPGHOME", self.path())
					.args(args)
					.status();
			}
		}
	}

	async fn run(remowt: &Remowt, gpg: &ForwardedGpg, script: &str) -> anyhow::Result<String> {
		let mut cmd = remowt.cmd("sh");
		cmd.args(["-c", &format!("set -e; cd \"$DIR\"; {script}")])
			.env("PATH", gpg.path())
			.env("DIR", &*gpg.dir);
		timeout(STEP, cmd.run_string()).await.expect("in time")
	}

	#[tokio::test]
	async fn the_remote_gpg_uses_a_local_key_only_when_allowed() {
		let (remowt, _bundle) = local().await;
		let home = LocalHome(tempfile::tempdir().expect("tempdir"));
		local_gpg(
			"gpg",
			Some(home.path()),
			&[
				"--batch",
				"--passphrase",
				"",
				"--quick-gen-key",
				"Signer <signer@example.com>",
				"default",
				"default",
				"never",
			],
		)
		.await
		.expect("key generated");

		let prompter = Scripted::default();
		let gpg = timeout(
			STEP,
			remowt.forward_gpg_from(Some(home.path()), prompter.clone()),
		)
		.await
		.expect("in time")
		.expect("forwarded");
		let remote_dir = gpg.dir.clone();
		let secrets = std::fs::read_dir(gpg.home.join("private-keys-v1.d"))
			.map(|dir| dir.count())
			.unwrap_or(0);
		assert_eq!(secrets, 0);

		let sign = "echo payload > payload; \
			gpg --yes --status-fd=2 -o payload.asc -bsau signer@example.com payload; \
			gpg --status-fd=1 --verify payload.asc payload";

		prompter.will_answer(&[NO]);
		run(&remowt, &gpg, sign).await.expect_err("refused");
		let asked = prompter.take_asked();
		assert_eq!(asked.len(), 1);
		assert_eq!(asked[0].0, "Sign");
		assert!(
			asked[0].1.contains("Signer &lt;signer@example.com&gt;"),
			"{asked:?}"
		);

		for answers in [&[YES][..], &[YES_UNTIL_DISCONNECT], &[]] {
			prompter.will_answer(answers);
			let verified = run(&remowt, &gpg, sign).await.expect("signed");
			assert!(verified.contains("GOODSIG"), "{verified}");
			assert_eq!(prompter.take_asked().len(), answers.len());
		}

		prompter.will_answer(&[YES]);
		let decrypted = run(
			&remowt,
			&gpg,
			"echo secret | gpg --batch -r signer@example.com -e > secret.gpg; \
			gpg --batch -d secret.gpg",
		)
		.await
		.expect("decrypted");
		assert_eq!(decrypted, "secret\n");
		assert_eq!(prompter.take_asked()[0].0, "Decrypt");

		timeout(STEP, gpg.close()).await.expect("in time");
		timeout(STEP, async {
			while remote_dir.exists() {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the remote directory was removed");
	}
}
