generate:
	pnpm --filter @deltarocks/remowt run generate

test: generate
	cargo build -p remowt-agent
	cargo test --workspace
	deno test --allow-run --allow-read --allow-write --allow-env --allow-net ts/remowt/
