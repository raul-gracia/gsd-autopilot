.PHONY: build install clean

build:
	cargo build --release

install: build
	cp target/wasm32-wasip1/release/gsd-autopilot.wasm \
		~/dotfiles/tools/.config/zellij/plugins/gsd-autopilot.wasm
	@echo "Installed to ~/.config/zellij/plugins/gsd-autopilot.wasm"

clean:
	cargo clean
