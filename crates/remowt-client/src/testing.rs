use std::path::PathBuf;

use crate::{AgentBundle, Remowt};

pub(crate) async fn local() -> (Remowt, tempfile::TempDir) {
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
	let remowt = Remowt::connect_local(&bundle, "test".to_owned())
		.await
		.expect("local agent");
	(remowt, dir)
}
