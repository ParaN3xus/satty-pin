ifeq ($(PREFIX),)
    PREFIX := /usr/local
endif

SOURCEDIRS:=src $(wildcard src/*)
SOURCEFILES:=$(foreach d,$(SOURCEDIRS),$(wildcard $(d)/*.rs))

BINDIR:=$(PREFIX)/bin

BASHDIR:=$(PREFIX)/share/bash-completion/completions
ZSHDIR:=$(PREFIX)/share/zsh/site-functions
FISHDIR:=$(PREFIX)/share/fish/vendor_completions.d
ELVDIR:=$(PREFIX)/share/elvish/lib
NUDIR:=$(PREFIX)/share/nushell/completions
FIGDIR:=$(PREFIX)/share/fig/autocomplete

build: target/debug/satty-pin

build-release: target/release/satty-pin

force-build:
	cargo build --features ci-release

force-build-release:
	cargo build --release --features ci-release

target/debug/satty-pin: $(SOURCEFILES) Cargo.lock Cargo.toml
	cargo build --features ci-release

target/release/satty-pin: $(SOURCEFILES) Cargo.lock Cargo.toml
	cargo build --release --features ci-release

clean:
	cargo clean

install: target/release/satty-pin
	install -s -Dm755 target/release/satty-pin -t $(BINDIR)
	install -Dm644 satty-pin.desktop $(PREFIX)/share/applications/satty-pin.desktop
	install -Dm644 assets/satty.svg $(PREFIX)/share/icons/hicolor/scalable/apps/satty-pin.svg
	install -Dm644 LICENSE $(PREFIX)/share/licenses/satty-pin/LICENSE
	install -Dm644 completions/_satty-pin $(ZSHDIR)/_satty-pin
	install -Dm644 completions/satty-pin.bash $(BASHDIR)/satty-pin
	install -Dm644 completions/satty-pin.fish $(FISHDIR)/satty-pin.fish
	install -Dm644 completions/satty-pin.elv $(ELVDIR)/satty-pin.elv
	install -Dm644 completions/satty-pin.nu $(NUDIR)/satty-pin.nu
	install -Dm644 completions/satty-pin.ts $(FIGDIR)/satty-pin.ts
	install -Dm644 man/satty-pin.1 -t $(PREFIX)/share/man/man1

uninstall:
	rm ${BINDIR}/satty
	rmdir -p ${PREFIX}/bin || true

	rm ${PREFIX}/share/applications/satty.desktop
	rmdir -p ${PREFIX}/share/applications || true

	rm ${PREFIX}/share/icons/hicolor/scalable/apps/satty.svg
	rmdir -p ${PREFIX}/share/icons/hicolor/scalable/apps || true

	rm ${PREFIX}/share/licenses/satty/LICENSE
	rmdir -p ${PREFIX}/share/licenses/satty || true

	rm ${PREFIX}/share/man/man1/satty.1

	rm $(ZSHDIR)/_satty
	rmdir -p $(ZSHDIR) || true

	rm $(BASHDIR)/satty
	rmdir -p $(BASHDIR) || true

	rm $(FISHDIR)/satty.fish
	rmdir -p $(FISHDIR) || true

	rm $(ELVDIR)/satty.elv
	rmdir -p $(ELVDIR) || true

	rm $(NUDIR)/satty.nu
	rmdir -p $(NUDIR) || true

	rm $(FIGDIR)/satty.ts
	rmdir -p $(FIGDIR) || true

package: clean build-release
	$(eval TMP := $(shell mktemp -d))
	echo "Temporary folder ${TMP}"
	
	# install to tmp
	PREFIX=${TMP} make install
	
	# create package
	$(eval LATEST_TAG := $(shell git describe --tags --abbrev=0))
	tar -czvf satty-${LATEST_TAG}-x86_64.tar.gz -C ${TMP} .
	
	# clean up
	rm -rf $(TMP)

fix:
	cargo fmt --all
	cargo clippy --fix --allow-dirty --all-targets --all-features -- -D warnings

prepare-zensical: | .venv

.venv:
	python3 -m venv .venv
	. .venv/bin/activate && pip install zensical

build-docs: prepare-zensical
	cp assets/satty.svg assets/usage.mp4 assets/usage.png docs/assets
	. .venv/bin/activate && zensical build

serve-docs: build-docs
	. .venv/bin/activate && zensical serve

# Check the links of the built docs with lychee; links to the site itself,
# including the absolute /Satty/ paths of 404.html, are checked against site/.
# Extra lychee options can be passed with LYCHEE_ARGS, e.g. LYCHEE_ARGS=-vv
SITE_URL:=https://satty-org.github.io/Satty
SITE_DIR:=$(CURDIR)/site
LYCHEE:=lychee --root-dir "$(SITE_DIR)" \
	--remap "file://$(SITE_DIR)/Satty file://$(SITE_DIR)" \
	--remap "$(SITE_URL) file://$(SITE_DIR)" \
	--index-files index.html

check-docs-links: build-docs
	$(LYCHEE) --offline $(LYCHEE_ARGS) site/

check-docs-links-online: build-docs
	$(LYCHEE) $(LYCHEE_ARGS) site/

# generate USAGE.md from the clap definition via clapdown
update-usage:
	cargo run -q -p satty_cli --example usage_markdown > USAGE.md
