# Animations

Skarn animates what the display shows, never the layout. A window is mapped, moved, resized or
unmapped at once; the keyboard and the pointer go to the new state at once; clients are told
nothing (no extra configure, frame callbacks and presentation feedback unchanged). The animation
is a different way to draw the frames in between.

| What | Effect | Default |
|------|--------|---------|
| A window opens | fades in and grows from 90 % about its centre | 180 ms |
| A window closes | fades out and shrinks to 90 % (a ghost of its last buffer) | 140 ms |
| A workspace is shown | the old windows slide out, the new ones in, the way the numbers go | 260 ms |
| Minimize / restore | the window flies to its task button on the panel and back | 220 ms |
| Maximize, unmaximize, fullscreen, leaving fullscreen | the frame moves to its new place | 200 ms |
| A popup or menu appears | fades in | 100 ms |

Interactive moves and resizes (titlebar, `Super` + drag, client-requested) are direct
manipulation and are not animated, and neither is a raise by the Alt+Tab switcher. Tile snapping
does not exist in Skarn yet.

## Configuration

```toml
[animations]
enabled = true          # master switch; false = everything instant, running ones end on reload
speed = 1.0             # 0 ... 10; 2 halves every duration, 0 = instant
window_open  = { enabled = true, duration_ms = 180, curve = "ease-out" }
window_close = false    # a bool turns a kind off
workspace    = { duration_ms = 300 }          # keys left out keep the defaults
```

Kinds: `window_open`, `window_close`, `workspace`, `minimize`, `maximize`, `popup`. Curves:
`ease-out` (default), `ease-in`, `ease-in-out`, `linear`, `spring` (overshoots a few percent).
`duration_ms` is 0 ... 5000. The table is hot-reloadable: a reload that turns animations off (or
sets `speed = 0`) ends the running ones at once; any other change applies to animations started
afterwards. Every key is in `config.example.toml` and the settings inventory (Effects page).

There is no reduced-motion setting in Skarn yet (none to honour); `enabled = false` is it. A
per-window `animation = false` rule is not implemented.

## Design

`src/anim/` has four parts.

* `engine.rs`: easing curves and `Tween`, a function of a monotonic time (retargetable: a reversal
  continues from the current value). The renderer samples at the **frame's target time**
  (`render_surface`'s `frame_target`, the clock the pacing uses), so 240 Hz, VRR and a late frame
  show where the animation should be and never stretch it.
* `model.rs`: the rules as pure functions and small state machines: `pop` (open/close), `fly`
  (minimize), `slide_direction`, and `FrameAnim`, the frame of a window moving to a new place.
  Because the client resizes asynchronously, the last buffer is drawn scaled into the moving
  frame; when the frame has arrived the animation waits for the client's matching-size commit and
  ends at the latest `CLIENT_GRACE` (250 ms) after the arrival, however the client behaves.
* `mod.rs` (`Anim`): the state: running animations per window, per output (the slide) and the
  **ghosts**. It answers the list builder: which `Xf` map a window is drawn through now, which
  ghosts to add, whether anything moves (`is_active_on(output)`).
* `element.rs`, `render/xform.rs`, `render/frame.rs`: `AnimatedElement` draws another element
  through an `Xf` (a scale about one rectangle onto another, plus an opacity). The map is applied
  to an element's *edges*, rounded, so touching elements still touch at 1.5 scale (no seams). The
  frame state `set_xf` multiplies the draw's opacity and scales rounded-corner clips and shadows.

`hooks.rs` is where the compositor reports events: `on_window_opened`, the xdg `toplevel_destroyed`
and X11 removal (before the unmap), `minimize_window`/`restore_window`, maximize/fullscreen and
their reverses, `apply_workspace_changes` (hide + show on one output = a slide) and `new_popup`.

**Ghosts.** What stays on the display after its window left the layout (closed, minimized, the old
workspace) is the window's list of render elements, built when it left. Smithay's surface elements
hold their own texture and buffer, so the window may be destroyed meanwhile. A ghost is drawn
for the animation and dropped with it, which is when the client's buffer is released; at most
`MAX_GHOSTS` (48) are held. A client that disappears without destroying its surface first has no
buffer left, so a picture is also kept when a window is *asked* to close (`xdg_toplevel.close`,
3 s at most) and used then.

**Direction.** The slide goes by workspace number; a relative step (`+1`, `-1`, `e+1`) decides
the direction itself, so a wrap from the last workspace to the first still moves the same way.
Special workspaces do not slide. Rapid switching continues from where the windows are
(the windows still sliding in become ghosts starting at their offset).

**Idle costs nothing.** With nothing animating, `AnimScene` is not built and the list is the one
it always was. While something animates on an output the render loop asks for another frame at
the refresh (`delay = frame_duration`, the same machinery as cursor animation); the animation is
pruned at the start of the frame whose time is past its end, that frame draws the settled state,
and nothing asks for another. With several outputs, a prune also repaints the others once.

**Damage.** An animated element takes the id of the element it wraps and a commit counter that
changes every frame, so the damage tracker redraws it whole each frame and damages old and new
geometry as it moves; nothing else repaints. It declares no opaque regions.

**Direct scanout.** An animated element has no underlying storage, so a frame that contains one
is composited: scanout is off exactly while an animation touches the window and is back on the
frame after the last one ends. Other windows' animations are not in a covering window's list
(it is the only element), and a covering window that opens fades only (no scale). A window going
fullscreen is drawn with the desktop around it until it arrives (`blocks_cover`), then the list is
the covering one again.

**Blur.** A blurred window's backdrop is left out of its group while it animates and is back at the
end; the other windows' blur is untouched.

**HDR/scRGB and fractional scale.** The wrapped element keeps its `ColorManaged` source; the shader
converts as always and the opacity multiplies premultiplied colour. Rounded clips and shadows go
through the same map.

## Known limitations

* The fade is per element: a window's own layers (titlebar background under a translucent client)
  show through each other while it is partly transparent (brighter corner squares of a rounded
  window during a fade). Group opacity would need an offscreen pass.
* Screen captures draw the final layout while an animation runs, not the animated frame.
* A client that picks another size than the one it was asked for makes the frame snap at the end
  of the grace period.
* No animation for windows moved to another workspace without following, `set-window-geometry`,
  layer-shell surfaces or XWayland override-redirect windows.

## Testing

```sh
cargo test -p skarn --bin skarn -- anim::            # engine, model, state machines, config
cargo build -p skarn -p skarn-e2e
SKARN_E2E=1 cargo test -p skarn-e2e --test animations  # AN-1 ... AN-8, headless
skarn --bench-renderer l-animated --check tests/perf/budgets.toml
SKARN_ANIM_DUMP=/tmp/frames SKARN_E2E=1 cargo test -p skarn-e2e --test animations -- an1
```

The e2e config has animations **off** by default (`SessionBuilder::animations()` turns them on),
so the rest of the suite can read pixels the moment a change shows. The `anim-state` test verb
answers `{active, count, ghosts, started, finished, frames}`. What only a real display can show
is in `docs/ANIM-TTY-CHECKLIST.md`.
