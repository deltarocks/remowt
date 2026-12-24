fn main() {
	println!("cargo:rerun-if-changed=src/vpx.c");
	let vpx = pkg_config::Config::new()
		.atleast_version("1.13")
		.cargo_metadata(false)
		.probe("vpx")
		.expect("libvpx is installed");
	cc::Build::new()
		.file("src/vpx.c")
		.includes(&vpx.include_paths)
		.opt_level(2)
		.compile("remowt_vpx");
	pkg_config::Config::new()
		.atleast_version("1.13")
		.probe("vpx")
		.expect("libvpx is installed");
}
