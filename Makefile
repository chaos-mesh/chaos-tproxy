build: 
	cargo build --all
fmt:
	cargo fmt
run: 
	RUST_LOG=trace ./target/debug/chaos-tproxy $(config)
test:
	cargo test --all
coverage:
	cargo llvm-cov --locked --workspace --ignore-filename-regex '(^|/)test-support/'
lint:
	cargo clippy --all-targets -- -D warnings
image:
	DOCKER_BUILDKIT=1 docker build --build-arg HTTP_PROXY --build-arg HTTPS_PROXY . -t chaos-mesh/tproxy
release: image
	docker run -v "$(CURDIR):/opt/mount:z" --rm --entrypoint cp chaos-mesh/tproxy /tproxy /opt/mount/tproxy
