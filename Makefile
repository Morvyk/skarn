# Builds and installs Skarn, its portal backend xdg-desktop-portal-skarn, and the portal's file
# dialog, skarn-file-chooser.
#
#   make                  release build of the whole workspace
#   make install          installs under $(PREFIX), staged under $(DESTDIR) when given
#   make install-user     only the portal's routing files, for the current user. Optional: the
#                         portal installs its own copies there when nothing system-wide provides
#                         them, so `cargo run` is all a development build needs
#   make uninstall, make uninstall-user, make check
#
# Packages use PREFIX=/usr LIBEXECDIR=/usr/lib (Arch) or LIBEXECDIR=/usr/libexec
# (Fedora, Debian). The helpers' directory is baked into Skarn and the portal at build time;
# the portal finds the file chooser next to itself there.
# There is no D-Bus .service file and no systemd unit: the portal needs the privileged Wayland
# connection that only Skarn can hand it, so Skarn starts it.

PREFIX           ?= /usr/local
BINDIR           ?= $(PREFIX)/bin
LIBEXECDIR       ?= $(PREFIX)/lib
DATADIR          ?= $(PREFIX)/share
SKARN_LIBEXECDIR ?= $(LIBEXECDIR)/skarn
CARGO            ?= cargo
# Where cargo puts the binaries; set like cargo's own variable.
CARGO_TARGET_DIR ?= target
RELEASE          := $(CARGO_TARGET_DIR)/release
# xdg-desktop-portal looks in $XDG_DATA_HOME before the system directories.
USER_DATADIR     ?= $(or $(XDG_DATA_HOME),$(HOME)/.local/share)

build:
	SKARN_LIBEXECDIR=$(SKARN_LIBEXECDIR) CARGO_TARGET_DIR=$(CARGO_TARGET_DIR) $(CARGO) build --release --workspace

install: build
	install -Dm755 $(RELEASE)/skarn                    $(DESTDIR)$(BINDIR)/skarn
	install -Dm755 $(RELEASE)/xdg-desktop-portal-skarn $(DESTDIR)$(SKARN_LIBEXECDIR)/xdg-desktop-portal-skarn
	install -Dm755 $(RELEASE)/skarn-file-chooser       $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-file-chooser
	install -Dm644 data/skarn.portal               $(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals/skarn.portal
	install -Dm644 data/skarn-portals.conf         $(DESTDIR)$(DATADIR)/xdg-desktop-portal/skarn-portals.conf
	install -Dm644 data/skarn.desktop              $(DESTDIR)$(DATADIR)/wayland-sessions/skarn.desktop
	install -Dm644 data/skarn-file-chooser.desktop $(DESTDIR)$(DATADIR)/applications/skarn-file-chooser.desktop

install-user:
	install -Dm644 data/skarn.portal       $(USER_DATADIR)/xdg-desktop-portal/portals/skarn.portal
	install -Dm644 data/skarn-portals.conf $(USER_DATADIR)/xdg-desktop-portal/skarn-portals.conf

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/skarn $(DESTDIR)$(SKARN_LIBEXECDIR)/xdg-desktop-portal-skarn \
	      $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-file-chooser \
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

.PHONY: build install install-user uninstall uninstall-user check
