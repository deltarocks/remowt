pds2 := env("PDS2", "nix run .#bifrostlink-pds2 --")
schema := "crates/remowt-link-shared/schema/remowt.pds"
out := "crates/remowt-link-shared/src/generated"
ts_out := "ts/remowt/generated"

gen:
	rm -rf {{out}} {{ts_out}}
	{{pds2}} compile {{schema}} rust --to {{out}}
	{{pds2}} compile {{schema}} typescript --to {{ts_out}}

check-gen:
	rm -rf target/gen-check
	mkdir -p target/gen-check
	{{pds2}} compile {{schema}} rust --to target/gen-check/rust
	{{pds2}} compile {{schema}} typescript --to target/gen-check/ts
	diff -r {{out}} target/gen-check/rust
	diff -r {{ts_out}} target/gen-check/ts

test:
	cargo build -p remowt-agent
	cargo test --workspace
	deno test --allow-run --allow-read --allow-write --allow-env --allow-net ts/remowt/
