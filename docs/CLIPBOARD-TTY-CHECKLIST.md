# CLIPBOARD TTY checklist

What only a real session with real applications can show for the clipboard: that a copy outlives
its application, that X11 and Wayland applications share it, and that the manager and the IPC show
what real applications put there. Everything else is checked automatically (the selection tests in
`src/selection/tests.rs`, the IPC tests, the helper's store tests, `skarn --ui-preview`, the
headless scenarios CL-1...). The design is in [PANEL.md](PANEL.md) ("Clipboard manager") and
[IPC.md](IPC.md#clipboard-history).

## Before you start

* **Setup.** `[general] panel = true`, `[panel.clipboard]` at its defaults (`persist_max_mib = 32`),
  XWayland on, run from a TTY. Have Firefox, kitty (or another terminal), Dolphin, an X11 application
  (xterm, or any Electron app with `--ozone-platform=x11`), and a password manager if you use one.
  `wl-clip-persist` and `cliphist` must **not** be running.

## Checks

| # | Check | How | Expected |
|---|---|---|---|
| CL1 | Text outlives Firefox | copy a sentence in Firefox, close Firefox, paste in kitty | the sentence pastes |
| CL2 | Text outlives a terminal | `echo hello \| wl-copy --foreground`, kill that `wl-copy`, paste elsewhere | `hello` pastes |
| CL3 | Rich text | copy formatted text in Firefox, close it, paste into a rich editor | the formatting survives (the `text/html` type is kept) |
| CL4 | Images | copy an image in Firefox ("Copy Image"), close it, paste in an image editor | the image pastes |
| CL5 | Files | copy files in Dolphin, close Dolphin, paste in another file manager | the files paste (`text/uri-list`, `x-special/gnome-copied-files`) |
| CL6 | A clear is respected | in an application that clears the clipboard on purpose (a password manager's timeout), wait | the clipboard stays empty; Skarn does not bring it back |
| CL7 | Secrets are not kept | copy a password from the password manager, quit it | the paste is empty; the entry is not in the history |
| CL8 | `ignore_apps` | add an application to `ignore_apps`, copy in it, quit it | not kept, not recorded |
| CL9 | Limit | set `persist_max_mib = 1`, copy a 5 MiB image, close the application | the image is gone (a type over the limit is dropped); text copied with it survives |
| CL10 | Off | set `persist_max_mib = 0`, reload, copy, close the application | the clipboard is empty again |
| CL11 | X11 to Wayland | copy in xterm (select, Ctrl+Shift+C), paste in kitty and Firefox | pastes; the entry is in `Super+C` with the right text |
| CL12 | Wayland to X11 | copy in Firefox, paste in xterm / the X11 application | pastes, including non-ASCII text |
| CL13 | X11 image and files | copy an image in an X11 image editor; copy files in an X11 file manager | paste in Wayland applications; both are in the manager |
| CL14 | Manager entry to X11 | `Super+C`, pick an image and a file list | each pastes in the X11 application |
| CL15 | Big transfer (INCR) | copy a 5 MiB text in an X11 application and in Firefox, paste in the other | complete, no hang |
| CL16 | X11 owner exits | copy in xterm, close xterm, paste in Firefox | pastes |
| CL17 | Super+C | press `Super+C` | the manager opens at the pointer; rows show the application's name and icon and "N minutes ago"; files show their path; images their size |
| CL18 | IPC history | `skarn msg clipboard-history --limit 5` | the same entries, newest first |
| CL19 | IPC fetch | `skarn msg clipboard-entry ID`; `skarn msg clipboard-entry ID -o - > p.png` for a picture | the text; a valid PNG |
| CL20 | IPC copy and set | `skarn msg clipboard-copy ID`; `echo hi \| skarn msg clipboard-set -` | the entry / `hi` pastes; the history reorders |
| CL21 | IPC topic | `skarn msg event-stream clipboard`, then copy | `clipboard-changed` lines with no text |
| CL22 | Panel off | `[general] panel = false`, reload | `skarn msg clipboard-history` says unsupported; CL1 still works |
| CL23 | Class | `allow` without `clipboard` | `permission-denied` for the history; a Flatpak never gets the class |
