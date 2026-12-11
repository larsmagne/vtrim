PREFIX ?= /usr/local

all: vtrim

vtrim: src/main.rs Cargo.toml Cargo.lock
	cargo build --release --locked
	cp target/release/vtrim $@

install: vtrim
	install -Dm755 vtrim $(DESTDIR)$(PREFIX)/bin/vtrim

clean:
	cargo clean
	rm -f vtrim

.PHONY: all install clean
