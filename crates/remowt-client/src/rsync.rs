use std::collections::VecDeque;

use anyhow::{Context as _, Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use remowt_endpoints::fs::{EntryKind, FileRead, FsClient, WriteSpec};
use remowt_link_shared::BifConfig;
use tokio::io::AsyncWriteExt as _;
use tracing::warn;

use crate::{Remowt, WriteOptions};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SyncStats {
	pub files: u64,
	pub bytes: u64,
}

#[cfg(unix)]
fn local_mode(meta: &std::fs::Metadata) -> Option<u32> {
	use std::os::unix::fs::PermissionsExt as _;
	Some(meta.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn local_mode(_meta: &std::fs::Metadata) -> Option<u32> {
	None
}

#[cfg(unix)]
async fn set_local_mode(file: &tokio::fs::File, mode: Option<u32>) -> Result<()> {
	use std::os::unix::fs::PermissionsExt as _;
	if let Some(mode) = mode {
		file.set_permissions(std::fs::Permissions::from_mode(mode))
			.await?;
	}
	Ok(())
}

#[cfg(not(unix))]
async fn set_local_mode(_file: &tokio::fs::File, _mode: Option<u32>) -> Result<()> {
	Ok(())
}

impl Remowt {
	/// Open a remote regular file for streaming through a unidirectional `pipe(write)`.
	pub async fn read_file(
		&self,
		path: Utf8PathBuf,
	) -> Result<(FileRead, crate::PipeReadStream)> {
		let fs: FsClient<BifConfig> = self.endpoints();
		let (writer, accept) = self.write_pipe(false, "read_file").await?;
		let file = fs
			.read_file(path.clone(), writer)
			.await
			.map_err(|e| anyhow!("agent refused to read {path}: {e}"))?;
		let stream = accept.accept().await?;
		Ok((file, stream))
	}

	/// Copy a single regular file directly from `self` to `dst`.
	///
	/// This invoker creates a unidirectional rendezvous pair `(PipeWriter, PipeReader)`
	/// on the shared `Network`, hands `PipeWriter` to `self.read_file` and `PipeReader`
	/// to `dst.write_file`. When both agents are peered over iroh, file bytes flow
	/// directly between the two hosts without passing through this invoker process.
	pub async fn copy_file_to(
		&self,
		src_path: &Utf8Path,
		dst: &Remowt,
		dst_path: &Utf8Path,
	) -> Result<u64> {
		if self.0.id != dst.0.id
			&& std::sync::Arc::ptr_eq(&self.0.net.0, &dst.0.net.0)
			&& let Err(e) = self.peer(dst).await
		{
			warn!("direct iroh peering unavailable, falling back to relayed pipe: {e:#}");
		}
		let src_fs: FsClient<BifConfig> = self.endpoints();
		let dst_fs: FsClient<BifConfig> = dst.endpoints();
		let (writer, reader) = self.0.rpc.uni_pipe_pair("rsync");
		let file = src_fs
			.read_file(src_path.to_owned(), writer)
			.await
			.map_err(|e| anyhow!("reading {src_path} on source agent: {e}"))?;
		let write = dst_fs
			.write_file(
				WriteSpec {
					path: dst_path.to_owned(),
					mode: file.mode,
					parents: Some(0o755),
				},
				reader,
			)
			.await
			.map_err(|e| anyhow!("opening {dst_path} on destination agent: {e}"))?;
		write
			.finish(file.len)
			.await
			.map_err(|e| anyhow!("committing {dst_path} on destination agent: {e}"))?;
		Ok(file.len)
	}

	/// Synchronize a file or directory tree directly from `self` to `dst`,
	/// bypassing this invoker process for file payloads.
	pub async fn sync_to(
		&self,
		src_path: &Utf8Path,
		dst: &Remowt,
		dst_path: &Utf8Path,
	) -> Result<SyncStats> {
		if self.0.id != dst.0.id
			&& std::sync::Arc::ptr_eq(&self.0.net.0, &dst.0.net.0)
			&& let Err(e) = self.peer(dst).await
		{
			warn!("direct iroh peering unavailable, falling back to relayed pipe: {e:#}");
		}

		let src_fs: FsClient<BifConfig> = self.endpoints();
		let dst_fs: FsClient<BifConfig> = dst.endpoints();
		let src_entry = src_fs
			.stat(src_path.to_owned())
			.await
			.map_err(|e| anyhow!("stat {src_path} on source agent: {e}"))?;

		match src_entry.kind {
			EntryKind::File(_) => {
				let target = match dst_fs.stat(dst_path.to_owned()).await {
					Ok(e) if matches!(e.kind, EntryKind::Dir) => {
						let name = src_path
							.file_name()
							.ok_or_else(|| anyhow!("{src_path} has no file name"))?;
						dst_path.join(name)
					}
					_ => dst_path.to_owned(),
				};
				let bytes = self.copy_file_to(src_path, dst, &target).await?;
				Ok(SyncStats { files: 1, bytes })
			}
			EntryKind::Dir => {
				let mut stats = SyncStats::default();
				let mut queue = VecDeque::new();
				queue.push_back((src_path.to_owned(), dst_path.to_owned()));
				while let Some((cur_src, cur_dst)) = queue.pop_front() {
					let entries = src_fs
						.list_dir(cur_src.clone())
						.await
						.map_err(|e| anyhow!("reading dir {cur_src} on source agent: {e}"))?;
					for entry in entries {
						let s = cur_src.join(&entry.name);
						let d = cur_dst.join(&entry.name);
						match entry.kind {
							EntryKind::File(_) => {
								let bytes = self.copy_file_to(&s, dst, &d).await?;
								stats.files += 1;
								stats.bytes += bytes;
							}
							EntryKind::Dir => {
								queue.push_back((s, d));
							}
							EntryKind::Other => {}
						}
					}
				}
				Ok(stats)
			}
			EntryKind::Other => bail!("{src_path} is neither a regular file nor a directory"),
		}
	}

	/// Synchronize a local file or directory tree to this remote agent.
	pub async fn sync_from_local(
		&self,
		local_src: &Utf8Path,
		dst_path: &Utf8Path,
	) -> Result<SyncStats> {
		let meta = tokio::fs::metadata(local_src)
			.await
			.with_context(|| format!("stat local path {local_src}"))?;
		let dst_fs: FsClient<BifConfig> = self.endpoints();

		if meta.is_file() {
			let target = match dst_fs.stat(dst_path.to_owned()).await {
				Ok(e) if matches!(e.kind, EntryKind::Dir) => {
					let name = local_src
						.file_name()
						.ok_or_else(|| anyhow!("{local_src} has no file name"))?;
					dst_path.join(name)
				}
				_ => dst_path.to_owned(),
			};
			let file = tokio::fs::File::open(local_src)
				.await
				.with_context(|| format!("opening {local_src}"))?;
			self.write_file(
				WriteOptions {
					path: target,
					mode: local_mode(&meta),
					parents: Some(0o755),
				},
				file,
			)
			.await?;
			return Ok(SyncStats {
				files: 1,
				bytes: meta.len(),
			});
		}

		if !meta.is_dir() {
			bail!("{local_src} is neither a regular file nor a directory");
		}

		let mut stats = SyncStats::default();
		let mut queue = VecDeque::new();
		queue.push_back((local_src.to_owned(), dst_path.to_owned()));
		while let Some((cur_src, cur_dst)) = queue.pop_front() {
			let mut dir = tokio::fs::read_dir(&cur_src)
				.await
				.with_context(|| format!("reading local dir {cur_src}"))?;
			while let Some(entry) = dir.next_entry().await? {
				let name = Utf8PathBuf::try_from(entry.file_name())
					.map_err(|_| anyhow!("non-utf8 entry in {cur_src}"))?;
				let s = cur_src.join(&name);
				let d = cur_dst.join(&name);
				let emeta = entry.metadata().await?;
				if emeta.is_file() {
					let file = tokio::fs::File::open(&s)
						.await
						.with_context(|| format!("opening {s}"))?;
					self.write_file(
						WriteOptions {
							path: d,
							mode: local_mode(&emeta),
							parents: Some(0o755),
						},
						file,
					)
					.await?;
					stats.files += 1;
					stats.bytes += emeta.len();
				} else if emeta.is_dir() {
					queue.push_back((s, d));
				}
			}
		}
		Ok(stats)
	}

	/// Synchronize a remote file or directory tree from this agent to the local filesystem.
	pub async fn sync_to_local(
		&self,
		src_path: &Utf8Path,
		local_dst: &Utf8Path,
	) -> Result<SyncStats> {
		let src_fs: FsClient<BifConfig> = self.endpoints();
		let src_entry = src_fs
			.stat(src_path.to_owned())
			.await
			.map_err(|e| anyhow!("stat {src_path} on source agent: {e}"))?;

		match src_entry.kind {
			EntryKind::File(_) => {
				let target = match tokio::fs::metadata(local_dst).await {
					Ok(m) if m.is_dir() => {
						let name = src_path
							.file_name()
							.ok_or_else(|| anyhow!("{src_path} has no file name"))?;
						local_dst.join(name)
					}
					_ => local_dst.to_owned(),
				};
				let bytes = self.download_file(src_path, &target).await?;
				Ok(SyncStats { files: 1, bytes })
			}
			EntryKind::Dir => {
				let mut stats = SyncStats::default();
				let mut queue = VecDeque::new();
				queue.push_back((src_path.to_owned(), local_dst.to_owned()));
				while let Some((cur_src, cur_dst)) = queue.pop_front() {
					let entries = src_fs
						.list_dir(cur_src.clone())
						.await
						.map_err(|e| anyhow!("reading dir {cur_src} on source agent: {e}"))?;
					for entry in entries {
						let s = cur_src.join(&entry.name);
						let d = cur_dst.join(&entry.name);
						match entry.kind {
							EntryKind::File(_) => {
								let bytes = self.download_file(&s, &d).await?;
								stats.files += 1;
								stats.bytes += bytes;
							}
							EntryKind::Dir => {
								queue.push_back((s, d));
							}
							EntryKind::Other => {}
						}
					}
				}
				Ok(stats)
			}
			EntryKind::Other => bail!("{src_path} is neither a regular file nor a directory"),
		}
	}

	async fn download_file(&self, src_path: &Utf8Path, local_dst: &Utf8Path) -> Result<u64> {
		if let Some(parent) = local_dst.parent()
			&& !parent.as_str().is_empty()
		{
			tokio::fs::create_dir_all(parent)
				.await
				.with_context(|| format!("creating local dir {parent}"))?;
		}
		let (file, mut from) = self.read_file(src_path.to_owned()).await?;
		let mut out = tokio::fs::File::create(local_dst)
			.await
			.with_context(|| format!("creating local file {local_dst}"))?;
		let copied = tokio::io::copy(&mut from, &mut out).await?;
		out.flush().await?;
		set_local_mode(&out, file.mode).await?;
		if copied != file.len {
			bail!(
				"truncated download for {src_path}: expected {} bytes, got {copied}",
				file.len
			);
		}
		Ok(copied)
	}
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use std::os::unix::fs::PermissionsExt as _;
	use std::path::PathBuf;
	use std::time::Duration;

	use camino::Utf8PathBuf;
	use tokio::time::timeout;

	use super::SyncStats;
	use crate::{AgentBundle, Network, Remowt};

	async fn two_local_agents() -> (Remowt, Remowt, tempfile::TempDir) {
		let agent = std::env::var_os("REMOWT_TEST_AGENT")
			.map(PathBuf::from)
			.unwrap_or_else(|| {
				PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/remowt-agent")
			});
		assert!(agent.is_file(), "build remowt-agent first");
		let dir = tempfile::tempdir().expect("tempdir");
		let arch = std::env::consts::ARCH;
		std::fs::write(dir.path().join("hashes"), format!("{arch} test\n")).expect("hashes");
		std::os::unix::fs::symlink(&agent, dir.path().join(format!("remowt-agent-{arch}")))
			.expect("symlink");
		let bundle = AgentBundle::from_dir(dir.path()).expect("bundle");
		let net = Network::new();
		let a = Remowt::connect_local_in(&net, &bundle, "test-a".to_owned())
			.await
			.expect("agent a");
		let b = Remowt::connect_local_in(&net, &bundle, "test-b".to_owned())
			.await
			.expect("agent b");
		(a, b, dir)
	}

	#[tokio::test]
	async fn direct_host_to_host_sync_transfers_files_and_dirs_preserving_modes() {
		let (src_host, dst_host, _bundle_dir) = two_local_agents().await;
		let tmp = tempfile::tempdir().expect("tempdir");
		let src_root = Utf8PathBuf::try_from(tmp.path().join("src")).expect("utf8");
		let dst_root = Utf8PathBuf::try_from(tmp.path().join("dst")).expect("utf8");
		std::fs::create_dir_all(src_root.join("nested")).expect("mkdir");

		let payload = vec![0x5au8; 256 * 1024];
		std::fs::write(src_root.join("blob.bin"), &payload).expect("write blob");
		std::fs::set_permissions(
			src_root.join("blob.bin"),
			std::fs::Permissions::from_mode(0o640),
		)
		.expect("chmod");
		std::fs::write(src_root.join("nested/script.sh"), b"#!/bin/sh\necho hi\n")
			.expect("write script");
		std::fs::set_permissions(
			src_root.join("nested/script.sh"),
			std::fs::Permissions::from_mode(0o755),
		)
		.expect("chmod");

		let stats = timeout(
			Duration::from_secs(20),
			src_host.sync_to(&src_root, &dst_host, &dst_root),
		)
		.await
		.expect("in time")
		.expect("synced");

		assert_eq!(
			stats,
			SyncStats {
				files: 2,
				bytes: payload.len() as u64 + b"#!/bin/sh\necho hi\n".len() as u64,
			}
		);
		assert_eq!(std::fs::read(dst_root.join("blob.bin")).unwrap(), payload);
		assert_eq!(
			std::fs::metadata(dst_root.join("blob.bin"))
				.unwrap()
				.permissions()
				.mode()
				& 0o777,
			0o640
		);
		assert_eq!(
			std::fs::read(dst_root.join("nested/script.sh")).unwrap(),
			b"#!/bin/sh\necho hi\n"
		);
		assert_eq!(
			std::fs::metadata(dst_root.join("nested/script.sh"))
				.unwrap()
				.permissions()
				.mode()
				& 0o777,
			0o755
		);
	}
}
