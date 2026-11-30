PREFIX ?= $(HOME)/.local
BINDIR ?= $(PREFIX)/bin
CARGO ?= cargo
CARGO_TARGET_DIR ?= target

.PHONY: release install
release:
	"$(CARGO)" build --locked --release --target-dir "$(CARGO_TARGET_DIR)" -p paper-cli -p paper-daemon

install: release
	set -eu; \
	dir="$(DESTDIR)$(BINDIR)"; \
	mkdir -p -- "$$dir"; \
	stage=$$(mktemp -d -- "$$dir/.paper-install.XXXXXXXX"); \
	trap 'rm -f -- "$$stage/paper" "$$stage/paperd"; rmdir -- "$$stage"' EXIT; \
	trap 'exit 1' HUP INT TERM; \
	for binary in paper paperd; do \
		install -m 0755 -- "$(CARGO_TARGET_DIR)/release/$$binary" "$$stage/$$binary"; \
	done; \
	for binary in paper paperd; do \
		mv -fT -- "$$stage/$$binary" "$$dir/$$binary"; \
	done
