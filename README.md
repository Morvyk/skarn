# Skarn

A floating Wayland compositor in Rust, built on [Smithay](https://github.com/Smithay/smithay) with
its own Vulkan renderer. KMS/DRM only, with direct scanout, HDR, VRR, XWayland, a native panel,
a screenshot tool, an xdg-desktop-portal backend and a settings app.

## Install

Arch Linux:

```sh
git clone https://github.com/Morvyk/skarn
cd skarn/packaging/arch && makepkg -si
```

The PKGBUILD builds the latest commit from GitHub.

From source (Rust, clang, mold, shaderc, and the libseat/libinput/libgbm/Vulkan headers):

```sh
make && sudo make install PREFIX=/usr
```

Then pick **Skarn** in your display manager, or run `skarn` from a TTY.

## Configure

Copy `config.example.toml` to `~/.config/skarn/config.toml`, or use `skarn-settings`. The config
is reloaded live.

## Documentation

- [docs/GUIDE.md](docs/GUIDE.md): the full guide (requirements, building, configuration, every feature)
- [docs/](docs/): workspaces, IPC, panel, portal, effects, HDR, architecture

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
