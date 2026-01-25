dev: dev-build dev-install

dev-install:
	mkdir -p ./target/libexec
	ln -sf ./target/x86_64-unknown-linux-musl/release/remowt-agent ./target/libexec/remowt-x86_64-linux

dev-build:
	cargo build --release --target=x86_64-unknown-linux-musl -p remowt-agent

dev-deploy: dev-build dev-install
	ssh edgeworth2 mkdir -p /home/lach/.remowt
	rsync -arv ./target/x86_64-unknown-linux-musl/release/remowt-agent edgeworth2:/home/lach/.remowt/remowt-agent

dev-ssh: dev-deploy
	cargo run -p remowt-ssh
