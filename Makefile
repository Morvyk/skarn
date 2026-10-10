# Builds and installs Skarn, its portal backend xdg-desktop-portal-skarn, the portal's file
# dialog skarn-file-chooser, the panel's helper skarn-panel-helper, the authentication helper
# skarn-auth, skarn-settings and its hardware helper, and the lock screen's PAM service skarn-lock.
#
#   make                  release build of the whole workspace
#   make install          installs under $(PREFIX), staged under $(DESTDIR) when given
#   make install-user     only the portal's routing files, for the current user. Optional: the
#                         portal installs its own copies there when nothing system-wide provides
#                         them, so `cargo run` is all a development build needs
#   make uninstall, make uninstall-user, make check
#   make e2e              the headless end-to-end suite (e2e/README.md): builds Skarn, the
#                         portal and the helpers (skarn-auth with its test seams), exports the
#                         Quickshell port's `main` and runs every scenario
#
# Packages use PREFIX=/usr LIBEXECDIR=/usr/lib (Arch) or LIBEXECDIR=/usr/libexec
# (Fedora, Debian). The helpers' directory is baked into Skarn and the portal at build time;
# the portal finds the file chooser next to itself there. The PAM service goes to $(PAMDIR),
# /etc/pam.d whatever the PREFIX; packages may set PAMDIR=/usr/lib/pam.d (Linux-PAM's vendor
# directory).
# There is no D-Bus .service file and no systemd unit: the portal needs the privileged Wayland
# connection that only Skarn can hand it, so Skarn starts it. Nor is there one for the panel's
# names (org.freedesktop.Notifications, org.kde.StatusNotifierWatcher): the helper is started by
# Skarn over a socket pair, and an activation file would start it without one.
# Nothing is setuid and nothing carries capabilities: the modes below are the whole story.

PREFIX           ?= /usr/local
BINDIR           ?= $(PREFIX)/bin
LIBEXECDIR       ?= $(PREFIX)/lib
DATADIR          ?= $(PREFIX)/share
SKARN_LIBEXECDIR ?= $(LIBEXECDIR)/skarn
PAMDIR           ?= /etc/pam.d
CARGO            ?= cargo
# Where cargo puts the binaries; set like cargo's own variable.
CARGO_TARGET_DIR ?= target
RELEASE          := $(CARGO_TARGET_DIR)/release
# xdg-desktop-portal looks in $XDG_DATA_HOME before the system directories.
USER_DATADIR     ?= $(or $(XDG_DATA_HOME),$(HOME)/.local/share)

# The end-to-end suite tests the port as committed, never the live directory the user's session
# runs (contract A30): the repository and the branch it is exported from. Setting
# SKARN_E2E_QS_CONFIG (a port worktree, a fixture) tests that directory instead and skips the
# export.
QS_PORT          ?= $(HOME)/.config/quickshell/skarn
QS_BRANCH        ?= main
# Absolute, because cargo runs the tests from e2e/; under the target directory, so each build
# lane has its own copy.
E2E_QS           := $(abspath $(CARGO_TARGET_DIR)/e2e-qs)
E2E_QS_CONFIG    := $(abspath $(or $(SKARN_E2E_QS_CONFIG),$(E2E_QS)))
E2E_THREADS      ?= 4
# Passed to the test binaries after `--`: a name filter, --nocapture, --exact, …
E2E_ARGS         ?=

build:
	SKARN_LIBEXECDIR=$(SKARN_LIBEXECDIR) CARGO_TARGET_DIR=$(CARGO_TARGET_DIR) $(CARGO) build --release --workspace

# skarn-auth's test seams (the `test-seams` feature, 04 D8) let the environment steer where a
# password goes, so a binary built with them is refused before anything is installed.
install: build
	@$(RELEASE)/skarn-auth --build-info | grep -q ' test-seams=no$$' || \
		{ echo "make install: $(RELEASE)/skarn-auth was built with test seams (or does not run)" >&2; exit 1; }
	install -Dm755 $(RELEASE)/skarn                    $(DESTDIR)$(BINDIR)/skarn
	install -Dm755 $(RELEASE)/skarn-settings           $(DESTDIR)$(BINDIR)/skarn-settings
	install -Dm755 $(RELEASE)/skarn-settings-hardware  $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-settings-hardware
	install -Dm755 $(RELEASE)/xdg-desktop-portal-skarn $(DESTDIR)$(SKARN_LIBEXECDIR)/xdg-desktop-portal-skarn
	install -Dm755 $(RELEASE)/skarn-file-chooser       $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-file-chooser
	install -Dm755 $(RELEASE)/skarn-panel-helper       $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-panel-helper
	install -Dm755 $(RELEASE)/skarn-auth               $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-auth
	install -Dm644 data/pam/skarn-lock             $(DESTDIR)$(PAMDIR)/skarn-lock
	install -Dm644 data/skarn.portal               $(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals/skarn.portal
	install -Dm644 data/skarn-portals.conf         $(DESTDIR)$(DATADIR)/xdg-desktop-portal/skarn-portals.conf
	install -Dm644 data/skarn.desktop              $(DESTDIR)$(DATADIR)/wayland-sessions/skarn.desktop
	# The file chooser is not on PATH: its entry (for its app id's icon and name) runs it where
	# it is.
	sed 's|^Exec=.*|Exec=$(SKARN_LIBEXECDIR)/skarn-file-chooser|' data/skarn-file-chooser.desktop | \
		install -Dm644 /dev/stdin $(DESTDIR)$(DATADIR)/applications/skarn-file-chooser.desktop
	install -Dm644 data/skarn-settings.desktop     $(DESTDIR)$(DATADIR)/applications/skarn-settings.desktop
	install -Dm644 data/skarn-settings.svg         $(DESTDIR)$(DATADIR)/icons/hicolor/scalable/apps/skarn-settings.svg

install-user:
	install -Dm644 data/skarn.portal       $(USER_DATADIR)/xdg-desktop-portal/portals/skarn.portal
	install -Dm644 data/skarn-portals.conf $(USER_DATADIR)/xdg-desktop-portal/skarn-portals.conf

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/skarn $(DESTDIR)$(BINDIR)/skarn-settings \
	      $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-settings-hardware \
	      $(DESTDIR)$(DATADIR)/applications/skarn-settings.desktop \
	      $(DESTDIR)$(DATADIR)/icons/hicolor/scalable/apps/skarn-settings.svg \
	      $(DESTDIR)$(SKARN_LIBEXECDIR)/xdg-desktop-portal-skarn \
	      $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-file-chooser \
	      $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-panel-helper $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-auth \
	      $(DESTDIR)$(PAMDIR)/skarn-lock \
	      $(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals/skarn.portal \
	      $(DESTDIR)$(DATADIR)/xdg-desktop-portal/skarn-portals.conf \
	      $(DESTDIR)$(DATADIR)/wayland-sessions/skarn.desktop \
	      $(DESTDIR)$(DATADIR)/applications/skarn-file-chooser.desktop
	-rmdir $(DESTDIR)$(SKARN_LIBEXECDIR)

uninstall-user:
	rm -f $(USER_DATADIR)/xdg-desktop-portal/portals/skarn.portal \
	      $(USER_DATADIR)/xdg-desktop-portal/skarn-portals.conf

check:
	$(CARGO) test --workspace

# Builds first, so the harness's stale-binary guard (04 TD15) only trips on a source changed
# during the run. A debug build, next to the test executables, where the harness looks for it.
# The suite is gated behind SKARN_E2E=1 (contract A32), which only this target sets; S1's exit
# criterion runs it with SKARN_E2E_VALIDATION=1 in the environment. skarn-auth is built with its
# test seams (04 D8), which the panel scenarios steer; `make install` refuses such a binary.
e2e: e2e-build e2e-qs
	SKARN_E2E=1 SKARN_E2E_QS_CONFIG='$(E2E_QS_CONFIG)' CARGO_TARGET_DIR=$(CARGO_TARGET_DIR) \
		$(CARGO) test -p skarn-e2e -- --test-threads=$(E2E_THREADS) $(E2E_ARGS)

e2e-build:
	CARGO_TARGET_DIR=$(CARGO_TARGET_DIR) $(CARGO) build -p skarn -p xdg-desktop-portal-skarn \
		-p skarn-panel-helper -p skarn-e2e
	CARGO_TARGET_DIR=$(CARGO_TARGET_DIR) $(CARGO) build -p skarn-auth --features test-seams

# A fresh export of the port's branch, so files deleted there do not linger in the copy. The
# archive goes through a file rather than a pipe, so a failed `git archive` fails the target.
e2e-qs:
ifndef SKARN_E2E_QS_CONFIG
	@git -C '$(QS_PORT)' rev-parse -q --verify '$(QS_BRANCH)^{commit}' >/dev/null 2>&1 || { \
		echo "make e2e: '$(QS_PORT)' has no branch '$(QS_BRANCH)': set QS_PORT and QS_BRANCH, or SKARN_E2E_QS_CONFIG" >&2; \
		exit 1; }
	rm -rf '$(E2E_QS)' '$(E2E_QS).tar'
	mkdir -p '$(E2E_QS)'
	git -C '$(QS_PORT)' archive --format=tar -o '$(E2E_QS).tar' '$(QS_BRANCH)'
	tar -x -f '$(E2E_QS).tar' -C '$(E2E_QS)'
	rm -f '$(E2E_QS).tar'
else
	@echo "make e2e: testing the port at $(E2E_QS_CONFIG) (SKARN_E2E_QS_CONFIG)"
endif

.PHONY: build install install-user uninstall uninstall-user check e2e e2e-build e2e-qs
