# Settings: real-display acceptance checklist

The automated tests use a private headless compositor, fake brightness devices and simulated
physical input. The items below are **not yet verified on real hardware**. Run them only in an
explicitly authorised disposable Skarn session with a separate configuration, with a recovery TTY
available. Back up that session's config first. Do not run power/logout actions to test their forms.

## Displays and rendering

- [ ] Start Settings on a real 3840×2160 display at scale 1.5; check text, hit targets and resizing.
- [ ] Drag two or more monitors to each edge and corner; check logical coordinates, no overlap,
      connected layout, rotated/flipped sizes, snapping guides, zoom/pan and keyboard nudges.
- [ ] Identify all outputs; verify labels remain legible on SDR/HDR and never enter captures.
- [ ] Preview real mode/refresh/scale/rotation changes. Keep once, Revert once, wait for timeout
      once, and terminate Settings once. Check previous runtime overrides are restored.
- [ ] Repeat while a modeset fails, a monitor is disconnected, a dock reconnects, and the session
      locks. Verify the remaining display stays usable and errors are visible.
- [ ] Check connected-but-disabled outputs can be enabled; the last lit output stays enabled.
      Hardware connectors without an allocated CRTC may not appear in the current backend inventory.
- [ ] Test mixed SDR/HDR, auto-HDR fullscreen entry/exit, SDR white and transfer, EDID luminance
      fallbacks, real VRR activation and unsupported VRR explanations.
- [ ] At 5%, 50% and 100% software brightness, inspect gradients, translucent windows and cursor;
      confirm captures remain undimmed and direct scanout resumes at 100% where eligible.
- [ ] Inspect real DRM rollback failures. Headless tests cover the lease lifecycle; asynchronous
      KMS rollback failures are not independently certified by those tests.

## Input and application integration

- [ ] Capture Super+L, Alt+Tab, modified mouse buttons and media keys on physical keyboards;
      check modifier-only progress, Esc, Delete, timeout and cancellation on unplug or VT switch.
- [ ] Check release-triggered shortcuts fire once, including releasing modifiers first.
- [ ] Exercise conflicts with a real application's registered shortcut and portal shortcut.
- [ ] Navigate by Tab, Shift+Tab and Ctrl+F, including a small window and fractional scaling.
- [ ] Open portal file/directory/save dialogs, cancel them, and test a missing/unavailable portal.
- [ ] Verify installed desktop entry/icon, font/theme discovery, file editor launch, light/dark
      presets and locale/weather results. Weather tests use fixtures; live geocoding is not a test.

## Hardware brightness

- [ ] Test a laptop backlight, including permission denial and device removal during a write.
- [ ] Test DDC/CI with a supported external display, a sleeping display, unsupported VCP 0x10,
      missing ddcutil, permission denial and an unplugged device during discovery/write.
- [ ] Drag rapidly and confirm writes are coalesced, readback reflects actual values, discovery
      stays responsive and no helper/subprocess remains after closing Settings.

## File safety and final evidence

- [ ] Use a disposable handwritten config with comments, symlinks and an external editor.
      Check first-save backup, invalid values, concurrent edits and ordered-rule conflicts.
- [ ] Confirm per-field wildcard inheritance on an existing multi-output config; add explicit
      connector overrides for any wildcard values that were previously ignored.
- [ ] Record GPU/driver, connector topology, monitor models, scale/HDR/VRR states, keyboard,
      Skarn revision, commands and outcomes. Attach relevant logs with personal paths redacted.

Automated evidence and reproducible commands are in [SETTINGS.md](SETTINGS.md) and the
[implementation record](design/settings/01-design.md). This checklist is intentionally unchecked;
headless results do not establish physical modeset, HDR, VRR, DDC or backlight behavior.
