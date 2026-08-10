.PHONY: dev build test check fmt clean link

# `herdr plugin link` does not run [[build]] — only `herdr plugin install` does.
# Forgetting the build yields a plugin whose commands fail to exec rather than
# anything self-explanatory, so this target does both halves.
dev: build
	@echo "linked binary at bin/paddock — now run: herdr plugin link ."

build:
	cargo build --release --locked --bin paddock
	@mkdir -p bin
	# Never `cp` over the existing binary. macOS caches an executable's code
	# signature against its vnode, so overwriting one in place makes the kernel
	# SIGKILL every later run of it — an upgrade would leave a plugin whose
	# commands die with signal 9 and no message. A sibling temp plus `mv` gives
	# the new binary its own inode.
	cp target/release/paddock bin/.paddock.new
	mv -f bin/.paddock.new bin/paddock

test:
	cargo test

check:
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings
	cargo test

fmt:
	cargo fmt

link: dev
	herdr plugin link .

clean:
	cargo clean
	rm -rf bin
