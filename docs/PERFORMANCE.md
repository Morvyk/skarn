# Renderer performance

The goal: the renderer is never the bottleneck. At 3840x2160 @ 240 Hz a frame has 4.17 ms; the compositor
should use a sliver of it on the GPU and on the CPU, so that what limits a game is the game. This document is
the measurement that says where Skarn is, how to repeat it, what was changed because of it, what was looked at
and left alone, and what only the real display can show.

**Summary.** On the RTX 5090 every scenario below costs the GPU **0.3 ms or less per frame at scale 1.5 (0.44 ms for
a full redraw at scale 2), the full-screen windowed game 0.06 ms** (0.04 ms in SDR), a cursor-only frame 0.006 ms
and an idle frame nothing (no render, no submit).
The compositor's CPU time is 0.02 to 0.14 ms per frame. The windowed-game composite runs at about 90 % of the
card's memory bandwidth: it is at its physical floor, and only direct scanout (no composite at all) is cheaper.
Two things were worth changing and were changed (shm uploads, the pipeline cache); everything else the
numbers looked at was already at its floor, and no change was made for its own sake.

## What is measured, and what is not

Measured here, on the real renderer and the real GPU, with no display: **GPU time** (Vulkan timestamp queries
around every frame the compositor submits: the frame, the scene pass of every blur, every blur chain),
**CPU time** (`Instant` around the element list and the blur jobs, `build`; around damage tracking, command
recording, `vkQueueSubmit` and the fence export, `render`) and **latency** (`build + render + the wait until the
GPU is done`, i.e. from the start of a frame's list to its completion). Frames run one at a time, each waited
for, so each figure is that frame's own.

Not measured, because it needs the real KMS path: the atomic commit, scanout and the plane assignments, VRR,
the display's own latency, a game's own behaviour, and clock/power-state behaviour under a real load (below).
The checks for those are `FRAMES-TTY-CHECKLIST.md` F9 and F10.

Machine of the numbers: NVIDIA GeForce RTX 5090 (32 GB GDDR7, 1792 GB/s and 96 MB of L2 by the spec sheet),
driver 615.71.09, Ryzen 9 9950X3D, Linux 7.2.9, Vulkan through `/dev/dri/renderD128`. Release profile (fat LTO),
no validation layer. The GPU was in the middle of the user's desktop session, power state P5 when idle; **no
clock was locked and no setting changed**, so the figures include whatever clocks the driver picks for a
light load (a game keeps the GPU in a higher state, where the same frames are no slower). The CPU columns move by
up to a factor of two from run to run (frequency scaling and wake-up latency of a thread that sleeps between
frames): the rows whose code did not change differ by that much between the baseline and the after runs.

## How to run it

```sh
unset DISPLAY WAYLAND_DISPLAY SKARN_SOCKET            # it never touches a display, but be sure
cargo build --release -p skarn
target/release/skarn --bench-renderer --list         # the scenarios
target/release/skarn --bench-renderer all             # all of them, HDR and SDR, scale 1.5, 1000 frames each
target/release/skarn --bench-renderer b-desktop e-blur --frames 2000 --scale 1,1.5,2 --format hdr
target/release/skarn --bench-renderer all --passes    # + the GPU time per kind of draw (slightly slower frames)
target/release/skarn --bench-renderer all --cpu-only  # no timestamps: the CPU columns without their cost
target/release/skarn --bench-renderer all --json out.json
target/release/skarn --bench-renderer all --scale 1.5,2 --check tests/perf/budgets.toml
RUST_LOG=error ...                                    # the renderer's debug lines are on by default
```

The whole `all` run takes about 25 s and keeps the GPU mostly idle between its small frames. Use the release build
for timing (a dev build records commands slower), and do not run it while something else heavy uses the GPU.

Reading the table (every figure is ms per frame): `gpu` is everything the compositor submitted for the frame,
`cpu` is `build + render`, `lat` is `build + render + wait`, `upl` is the CPU time the compositor spent taking
a shm client's commit into the renderer (outside `cpu`: it happens when the client commits), `draws` and `Mpx`
are the quads and the pixels their scissors covered (a pixel drawn under three layers counts three times), `chn`
the blur chains and `drawn` the frames that drew anything. The program also prints the capture session's added
time for the `j-` scenarios, and, if the first frame took over half a millisecond, how long it took.

What the scenes are made of: the compositor's own render elements (`ColorManaged`, `PhysicalTexture`,
`ShadowElement`, `BackdropElement`: rounded corners, shadows, blurred backdrops, the HDR/SDR conversions) drawn
by Smithay's `OutputDamageTracker` into a 3840x2160 target, the path a headless output takes. Game and browser
windows are GBM dma-bufs (with the queue-family ownership transfers a foreign buffer needs), terminals and the
bar are shm buffers the compositor uploads into. What the clients cost to produce their pixels is outside the
clock. The target is FP16 PQ/BT.2020 (`hdr`) or 8-bit sRGB (`sdr`).

| scenario | what it is |
|---|---|
| `a-game-windowed` | a full-width opaque dma-buf window changing every frame under the floating bar (blurred, static) |
| `b-desktop` | six overlapping windows (two translucent blurred kitty, a browser playing a video, dolphin, an editor, an image viewer), bar, shadows, rounded corners, pointer: a typical frame (the video and a cursor blink change) |
| `b-desktop-full` | the same, every pixel redrawn (a workspace switch, the first frame) |
| `c-cursor` | the desktop, only the composited pointer moves |
| `d-idle` | the desktop, nothing changes |
| `e-blur-video` | a blurred window and the bar over a fullscreen video: two blur chains every frame |
| `f-hdr-mix` | a PQ client (identity), an scRGB client and SDR clients on one HDR output |
| `g-popup` | the desktop with a panel popup (shadow, rounded) whose hover row moves |
| `h-worst` | eight overlapping windows, three translucent, all changing completely every frame |
| `i-switcher` | the Alt+Tab switcher: 20 thumbnails and a card over the dimmed desktop, the selection moving |
| `l-animated` | four windows with shadows, each drawn through an animation's map (scale, fade, slide, grow) every frame: 0.16 ms GPU p95 HDR, 0.08 SDR (docs/ANIMATIONS.md) |
| `j-capture-a`, `j-capture-b` | scenarios a and b (b without blur) with a screen capture session copying every frame |

## Results

Baseline (the benchmark on the tree before any optimisation, `skarn-base`) against after, as the median of three
runs of 1000 frames at scale 1.5 on the machine above; one figure where the two agree to within noise (5 %),
`before -> after` where they do not. ms per frame.

### FP16 PQ output (HDR)

| scenario | GPU p50 | p95 | p99 | max | CPU p50 | p95 | p99 | latency p50 | p95 | upload p50 | draws | Mpx |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| a-game-windowed | 0.063 | 0.064 | 0.065 | 0.079 -> 0.068 | 0.026 | 0.027 -> 0.069 | 0.050 -> 0.073 | 0.099 | 0.106 -> 0.114 | 0.000 | 14 | 8.71 |
| b-desktop | 0.067 -> 0.063 | 0.068 -> 0.063 | 0.069 -> 0.064 | 0.071 | 0.124 -> 0.054 | 0.138 -> 0.071 | 0.214 -> 0.101 | 0.162 -> 0.118 | 0.188 -> 0.135 | 0.052 -> 0.002 | 24 | 2.72 |
| b-desktop-full | 0.283 | 0.300 | 0.312 | 0.318 | 0.158 -> 0.135 | 0.217 -> 0.173 | 0.247 | 0.357 | 0.418 -> 0.391 | 4.220 -> 2.133 | 192 | 43.66 |
| c-cursor | 0.006 | 0.006 | 0.007 | 0.010 -> 0.007 | 0.020 | 0.024 -> 0.027 | 0.028 -> 0.030 | 0.046 | 0.052 -> 0.055 | 0.000 | 10 | 0.00 |
| d-idle | 0.000 | 0.000 | 0.000 | 0.000 | 0.006 | 0.006 | 0.007 | 0.006 | 0.006 | 0.000 | 0 | 0.00 |
| e-blur-video | 0.120 | 0.123 | 0.125 | 0.149 -> 0.133 | 0.093 -> 0.072 | 0.109 -> 0.090 | 0.121 -> 0.136 | 0.192 -> 0.182 | 0.208 -> 0.194 | 0.000 | 36 | 14.96 |
| f-hdr-mix | 0.075 -> 0.070 | 0.076 -> 0.071 | 0.076 -> 0.071 | 0.085 -> 0.074 | 0.228 -> 0.023 | 0.239 -> 0.024 | 0.265 -> 0.026 | 0.322 -> 0.114 | 0.340 -> 0.127 | 0.926 -> 0.177 | 57 | 11.10 |
| g-popup | 0.007 | 0.007 | 0.007 | 0.011 -> 0.007 | 0.086 -> 0.023 | 0.092 -> 0.024 | 0.121 -> 0.025 | 0.109 -> 0.046 | 0.123 -> 0.054 | 0.070 -> 0.009 | 6 | 0.08 |
| h-worst | 0.285 | 0.286 | 0.288 | 0.300 | 0.035 -> 0.033 | 0.043 -> 0.035 | 0.045 -> 0.043 | 0.337 | 0.345 | 0.000 | 123 | 41.22 |
| i-switcher | 0.009 | 0.009 | 0.010 | 0.011 | 0.096 | 0.099 | 0.103 | 0.122 | 0.130 | 0.000 | 42 | 0.42 |
| j-capture-a | 0.064 | 0.066 | 0.066 | 0.070 | 0.043 -> 0.036 | 0.058 -> 0.080 | 0.064 -> 0.104 | 0.106 | 0.127 -> 0.157 | 0.000 | 14 | 8.71 |
| j-capture-b | 0.010 | 0.010 | 0.010 | 0.011 | 0.026 -> 0.022 | 0.052 -> 0.035 | 0.054 -> 0.037 | 0.052 | 0.080 -> 0.072 | 0.052 -> 0.002 | 9 | 0.78 |

### 8-bit sRGB output (SDR)

| scenario | GPU p50 | p95 | p99 | max | CPU p50 | p95 | p99 | latency p50 | p95 | upload p50 | draws | Mpx |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| a-game-windowed | 0.041 | 0.041 | 0.041 | 0.043 | 0.042 -> 0.050 | 0.045 -> 0.065 | 0.047 -> 0.084 | 0.086 -> 0.096 | 0.094 -> 0.110 | 0.000 | 14 | 8.71 |
| b-desktop | 0.065 -> 0.061 | 0.066 -> 0.061 | 0.066 -> 0.062 | 0.080 -> 0.064 | 0.144 -> 0.068 | 0.238 -> 0.103 | 0.272 -> 0.125 | 0.187 -> 0.122 | 0.275 -> 0.145 | 0.055 -> 0.002 | 24 | 2.72 |
| b-desktop-full | 0.249 | 0.255 | 0.272 -> 0.298 | 0.286 -> 0.302 | 0.168 -> 0.156 | 0.219 -> 0.167 | 0.260 -> 0.220 | 0.333 | 0.384 -> 0.353 | 4.239 -> 2.177 | 192 | 43.66 |
| c-cursor | 0.004 | 0.005 | 0.006 | 0.010 -> 0.007 | 0.021 | 0.027 -> 0.024 | 0.031 -> 0.025 | 0.046 -> 0.054 | 0.054 -> 0.060 | 0.000 | 10 | 0.00 |
| d-idle | 0.000 | 0.000 | 0.000 | 0.000 | 0.006 | 0.006 | 0.007 | 0.006 | 0.006 | 0.000 | 0 | 0.00 |
| e-blur-video | 0.092 | 0.093 | 0.098 -> 0.093 | 0.283 -> 0.105 | 0.081 -> 0.066 | 0.091 -> 0.080 | 0.112 -> 0.095 | 0.157 -> 0.146 | 0.168 -> 0.152 | 0.000 | 36 | 14.96 |
| f-hdr-mix | 0.046 -> 0.043 | 0.056 -> 0.043 | 0.056 -> 0.044 | 0.058 -> 0.048 | 0.230 -> 0.022 | 0.243 -> 0.023 | 0.274 -> 0.024 | 0.298 -> 0.083 | 0.317 -> 0.089 | 0.939 -> 0.169 | 57 | 11.10 |
| g-popup | 0.006 | 0.006 | 0.006 | 0.011 -> 0.006 | 0.086 -> 0.023 | 0.092 -> 0.024 | 0.124 -> 0.031 | 0.108 -> 0.044 | 0.123 -> 0.053 | 0.070 -> 0.006 | 6 | 0.08 |
| h-worst | 0.165 | 0.166 | 0.167 | 0.183 | 0.036 -> 0.033 | 0.044 -> 0.034 | 0.047 -> 0.036 | 0.216 | 0.222 | 0.000 | 123 | 41.22 |
| i-switcher | 0.007 | 0.007 | 0.008 | 0.008 | 0.096 | 0.100 | 0.103 -> 0.114 | 0.122 | 0.127 | 0.000 | 42 | 0.42 |
| j-capture-a | 0.041 | 0.041 | 0.041 | 0.044 -> 0.049 | 0.037 -> 0.058 | 0.040 -> 0.077 | 0.042 -> 0.085 | 0.093 -> 0.105 | 0.096 -> 0.121 | 0.000 | 14 | 8.71 |
| j-capture-b | 0.007 | 0.007 | 0.008 | 0.008 | 0.025 -> 0.019 | 0.026 -> 0.034 | 0.031 -> 0.037 | 0.045 -> 0.037 | 0.055 -> 0.061 | 0.053 -> 0.002 | 9 | 0.78 |

Rows whose CPU columns differ without a change in the code behind them (`a-game-windowed`, `j-capture-a`) show
the noise of the CPU columns, not an effect. The changes that are real are in the rows with shm clients
(`b-desktop`, `b-desktop-full`, `f-hdr-mix`, `g-popup`, `j-capture-b`): see "What was changed".

The largest `cpu max` of every row is about 2 ms and the same everywhere: one in every 1024 `vkQueueSubmit2` calls
takes 1.8 ms inside the NVIDIA driver (the frame index of the stall is a multiple of 1024 in every scenario,
and the time is inside the submit call). It is below the 4.17 ms budget and not Skarn's to fix; a session
with two to six submits per frame meets it every 170 to 500 frames.

### GPU time by scale (median p50 / p95, ms; after)

| scenario | HDR scale 1 | HDR 1.5 | HDR 2 | SDR scale 1 | SDR 1.5 | SDR 2 |
|---|---|---|---|---|---|---|
| a-game-windowed | 0.061 / 0.062 | 0.063 / 0.064 | 0.071 / 0.072 | 0.040 / 0.040 | 0.041 / 0.041 | 0.047 / 0.048 |
| b-desktop | 0.049 / 0.049 | 0.063 / 0.063 | 0.096 / 0.097 | 0.049 / 0.051 | 0.061 / 0.061 | 0.091 / 0.093 |
| b-desktop-full | 0.181 / 0.185 | 0.283 / 0.300 | 0.442 / 0.457 | 0.153 / 0.157 | 0.249 / 0.255 | 0.414 / 0.422 |
| c-cursor | 0.005 / 0.006 | 0.006 / 0.006 | 0.005 / 0.006 | 0.005 / 0.006 | 0.004 / 0.005 | 0.005 / 0.006 |
| d-idle | 0.000 / 0.000 | 0.000 / 0.000 | 0.000 / 0.000 | 0.000 / 0.000 | 0.000 / 0.000 | 0.000 / 0.000 |
| e-blur-video | 0.096 / 0.097 | 0.120 / 0.123 | 0.169 / 0.172 | 0.073 / 0.077 | 0.092 / 0.093 | 0.134 / 0.135 |
| f-hdr-mix | 0.059 / 0.060 | 0.070 / 0.071 | 0.075 / 0.083 | 0.034 / 0.034 | 0.043 / 0.043 | 0.054 / 0.056 |
| g-popup | 0.006 / 0.006 | 0.007 / 0.007 | 0.006 / 0.007 | 0.006 / 0.006 | 0.006 / 0.006 | 0.006 / 0.006 |
| h-worst | 0.319 / 0.322 | 0.285 / 0.286 | 0.253 / 0.255 | 0.188 / 0.189 | 0.165 / 0.166 | 0.146 / 0.146 |
| i-switcher | 0.008 / 0.008 | 0.009 / 0.009 | 0.010 / 0.011 | 0.006 / 0.007 | 0.007 / 0.007 | 0.008 / 0.008 |
| j-capture-a | 0.065 / 0.067 | 0.064 / 0.066 | 0.071 / 0.072 | 0.039 / 0.039 | 0.041 / 0.041 | 0.047 / 0.048 |
| j-capture-b | 0.008 / 0.009 | 0.010 / 0.010 | 0.014 / 0.014 | 0.006 / 0.006 | 0.007 / 0.007 | 0.009 / 0.009 |

`h-worst` gets cheaper with the scale because fewer windows are in the visible part of the 4K output (the scenes
are in logical pixels). At scale 2 the desktop's full redraw costs 0.44 ms; everything else is below 0.2 ms.

### Where the GPU time goes (`--passes`, HDR, scale 1.5; mean ms per frame)

| scenario | setup | clear | texture | shadow | backdrop | blur chains and the rest |
|---|---|---|---|---|---|---|
| `a-game-windowed` | 0.005 | 0.004 | 0.039 | 0.003 | 0 | 0 |
| `b-desktop` | 0.008 | 0.004 | 0.008 | 0 | 0.001 | 0.04 (two chains, the scene passes) |
| `b-desktop-full` | 0.015 | 0.040 | 0.140 | 0.016 | 0.016 | 0.06 |
| `e-blur-video` | 0.008 | 0.014 | 0.047 | 0.006 | 0.010 | 0.03 |
| `h-worst` | 0.004 | 0 | 0.123 | 0.157 | 0 | 0 |

(`setup` is the target's acquire barrier and the begin of rendering; the per-pass timestamps cost a pipeline drain
each, so the sum is a little above the frame's total in the table above.) The shadow pass is the largest part only
in the synthetic worst case, where three translucent windows show three whole shadows; in the full redraw of the
desktop it is 0.016 ms.

### Screen capture

A capture session draws the scene again into its buffer, in sRGB, through a damage tracker of its own. The
**added cost** of one session on an output (the `capture pass added` lines) is **0.022 ms** for a 4K windowed game
(HDR or SDR output alike: the capture target is 8-bit) and **0.007 to 0.010 ms** for the desktop. It is a second
composite of the damaged part only, so it scales with the damage.

### What the FP16 / PQ conversion costs

The windowed game is 0.063 ms on the HDR output and 0.041 ms on the SDR one. The difference is the 33 MB more the
FP16 target takes to write (8 bytes a pixel against 4: 33 MB at 1792 GB/s is 0.019 ms); the shader's
sRGB-to-PQ arithmetic costs the rest, which is within the noise: **the conversion is free at 4K, the cost is
bandwidth**. Content already in the output's encoding takes the identity path (no arithmetic at all, bit-exact:
the renderer's self test checks it).

### The whole compositor, headless

The benchmark drives the renderer; the same GPU timing is in the real frame loop. `e2e/tests/redraw.rs` RD-5 runs
the shipped `skarn --headless` with a 3840x2160 @ 240 Hz HDR output at scale 1.5 and sweeps the (composited, the
headless output has no planes) pointer for two seconds, and prints the compositor's own lines
(`cargo test -p skarn-e2e --test redraw rd5_ -- --nocapture`):

```text
presented 239 frames a second for 1848 moves
DEBUG skarn::gpu: frames 240 p50 0.005 p95 0.005 p99 0.006 max 0.048 ms
DEBUG skarn::frames: HEADLESS-1: 241 flips/s of 240.0 Hz, 240 renders/s (0 empty, 240 after-flip, 0 deferred), ...
  flip interval avg 4.19 max 4.19 ms, 0 late, 0 throttled vblanks, render cost avg 0.06 max 0.55 ms, ...
```

That is the whole path (the element list, padding, damage tracking, the renderer, the frame callbacks; this
session has no panel): **0.06 ms of CPU and 0.005 ms of GPU per frame at 240 frames a second**, every flip on time. (The
first second of a session shows a render cost max of 134 ms: loading fonts and the first window's textures.) DMG-3b
(`damage.rs`) does the same for a client patching 16x16 pixels of an 800x600 window at 60 Hz: GPU p50 0.004 ms,
render cost avg 0.17 ms.

## What was changed

Each change is kept because the numbers say so, and passes the renderer self test (329 checks) and the previews
with no validation error or synchronisation hazard.

1. **shm uploads stage through persistently mapped chunks, and their command buffers are reused** (`upload.rs`).
   Every upload used to create a buffer, allocate and map its memory, copy, unmap, and, once the GPU had
   passed it, free both and the batch's command buffer. Measured (`--bench-renderer`, same machine, CPU columns
   with timestamps off):

   | | before | after |
   |---|---|---|
   | `b-desktop`: the compositor's CPU per frame (p50) | 0.124 ms | 0.054 ms |
   | `b-desktop`: taking a client's small commit (p50) | 0.052 ms | 0.002 ms |
   | `f-hdr-mix`: CPU per frame | 0.228 ms | 0.023 ms |
   | `f-hdr-mix`: a 3.6 MB commit | 0.93 ms | 0.18 ms |
   | `g-popup`: CPU per frame | 0.086 ms | 0.023 ms |
   | `b-desktop-full`: ~30 MB of commits in one frame | 4.2 ms | 2.1 ms |

   Where the time went (an instrumented dev build): `vkFreeMemory`/`vkDestroyBuffer` of the previous frames' staging
   buffers were done in the next frame's `begin` (57 to 145 microseconds per frame, on the render path), and
   the upload itself paid for `vkAllocateMemory`, `vkMapMemory` and the buffer's creation. The new path
   creates no Vulkan object in steady state (`objects_created` stays put; a unit test checks it).
2. **The pipeline cache is kept on disk** (`pipeline.rs`, `$XDG_CACHE_HOME/skarn/`). With the driver's own shader
   cache warm the first FP16 frame was already fast (0.6 ms); **with it cold (first run after a driver update,
   cleared cache, `__GL_SHADER_DISK_CACHE=0`) the first frame took 84 ms, a 20-frame hitch at 240 Hz; with
   Skarn's cache present it takes 0.6 ms.** Mesa keeps its own cache as well; this one makes the first frame of
   every output format independent of the driver's.
3. **Measurement itself** (not a speed change): `skarn::gpu` (a once-a-second summary of the GPU time of the frames
   and chains), `skarn::frames` now says why a fullscreen window was composited instead of scanned out, and the
   benchmark and its guards.

## What was looked at and not changed

* **Splitting a rounded window into an unclipped opaque interior and the clipped corner squares.** A clipped draw
  blends the whole window; the interior is opaque and could be drawn without blending and without the rounded-rect
  arithmetic. Implemented and measured: `b-desktop-full` 0.296 -> 0.286 ms, `h-worst` 0.292 -> 0.284, 7 % more draws, CPU
  slightly up. The GPU is not bandwidth-starved at these sizes (the 96 MB L2 serves the blend reads), so the saving
  is 3 %: reverted.
* **`LOAD_OP_CLEAR` for a full redraw** (the target is loaded, then cleared by a quad, then drawn over; a lazily begun
  render pass could clear it with the fast-clear path). The most it can save is the read of the target (66 MB,
  under 0.04 ms) on a frame that is already 0.3 ms and rare (a workspace switch): not worth restructuring the
  frame's begin.
* **The shadow shader** (an early-out for pixels deep inside the box). The shadow pass is 0.016 ms in a full redraw
  of the desktop and is only the larger part (0.157 ms) in the synthetic scene of three translucent windows with
  shadows showing through. Not changed.
* **Merging the submits** (the upload batch, every blur's scene pass and chain and the frame are separate
  `vkQueueSubmit2` calls, about 7 microseconds each; a blurred desktop frame makes six of them). Folding them into
  one would save about 35 microseconds of a 54 microsecond frame, 0.8 % of a 240 Hz budget, for a change to how the
  blur sequences its work: no.
* **Descriptor sets per draw** (`vkAllocateDescriptorSets` + update, 0.1 to 0.3 microseconds a call in an
  instrumented dev build), **push constants** (240 bytes per quad: 0.1 microsecond), **colour conversion lookups**
  (cached per source description; no thrash in the mixed scene: 0.03 microsecond), **the dma-buf import cache** (hit
  every frame), **fence export and `vkWaitForFences`** (the export is 0.2 microsecond; nothing waits on the
  CPU in steady state: the benchmark's frames never wait for a slot) and **barriers** (the dma-buf acquire is 0.2 microsecond of
  CPU and the `setup` column above is 5 microseconds of GPU): measured, nothing to gain.
* **Async compute, multiple queues, compute blur**: with a whole blurred desktop at 0.06 ms there is nothing
  for a second queue to overlap with.
* **Memory sub-allocation** (every texture and blur image has its own `vkAllocateMemory`): they are created when a
  surface or a blur region appears or resizes, never per frame, and `objects_created` proves it.
* **Frame pacing** (`LATEST_START = 0.6`): the render now costs 0.1 ms, so a render could start as late as 0.8 of a frame
  to give a client more time to commit before it. That depends on when real clients commit relative to the frame
  callback, which a headless run cannot show; it is left as is and listed under "what to measure".

## The floor

* **GPU**: a full-screen composite is bound by memory bandwidth. The windowed game on the HDR output moves 66 MB
  (the FP16 target) + 33 MB (the game's buffer) = 100 MB: 0.056 ms at the card's 1792 GB/s; it takes 0.063 ms, 89 %
  of the peak. On the SDR output 66 MB: 0.037 ms against 0.041 ms, 90 %. A cursor-only frame is the cost of one
  submit with a few small quads: 0.005 ms. The overdraw-heavy synthetic scenes (40 Mpx of scissored area) take
  0.17 to 0.29 ms, faster than their DRAM floor (0.46 ms) because the L2 absorbs the blend reads. There is nothing
  left to remove from these but pixels, and the only way to draw fewer is not to draw: direct scanout.
* **CPU**: the compositor's own work per frame is the element list (about 5 microseconds an element), Smithay's damage
  tracking, and one `vkQueueSubmit2` per submit (about 7 microseconds, the largest single cost of a frame).
  A frame with only a moving pointer costs 0.02 ms; an idle frame 0.006 ms and no submit.
* **Latency**: once a render starts, the frame is on the screen's path after `lat`: 0.05 to 0.12 ms for the
  frames a user makes (0.1 for a windowed game, 0.04 for a pointer move) and 0.35 ms in the worst case. What decides
  the rest is the pacing (when the render starts after a flip, `pacing.rs`) and the display.

## Direct scanout: what disqualifies it

Not measurable without KMS; what the code decides, from `surface.rs`, `render_elements.rs` and Smithay's DRM
compositor (`ARCHITECTURE.md`, "Backend design" and "Damage and frame accounting"):

* a fullscreen window's list has nothing else in it (no padding is added to a fullscreen output's list, the
  pointer goes to the cursor plane, the windows have no frame and so no rounded corners): it is a candidate;
* `SKARN_DISABLE_DIRECT_SCANOUT=1` and a **display brightness other than 1.0** (the software brightness scene) turn
  every plane off;
* the pixels must be in the output's encoding (`ColorManaged::is_passthrough`): an **SDR game on an HDR output** is
  converted by the shader and so composited (0.04 ms, see above; it is the price of an honest SDR white level),
  **scRGB is always composited** (a test says so), a **PQ/BT.2020 FP16 or 10-bit game on an HDR output** is
  passthrough and, with `ALLOW_PRIMARY_PLANE_SCANOUT_ANY` set in HDR mode, can go on the plane. An 8-bit game on an
  SDR output is passthrough;
* **rounded corners or an opacity other than 1** composite the window (a fullscreen window has neither);
* any element in front of the window (a panel surface, a toast, an overlay) composites it: `covered`;
* the buffer's format and modifier and the plane's test commit are the driver's. The DRM compositor says which
  (`RenderingReason`), and the summary now too: **`plane-format-unsupported`** (the buffer's fourcc and modifier are not
  among the primary plane's: nothing was tested), **`plane-test-failed`** (they are, and the kernel's test commit with
  the buffer on the plane failed) and **`plane-refused`** (neither: no framebuffer could be made of the buffer).
  XR30/AR30 are withheld from the clients' dma-buf feedback (the NVIDIA red/blue swap workaround), so an HDR game
  offers FP16 or 8-bit buffers; whether the plane takes an FP16 buffer is for the real display to say.

`RUST_LOG=skarn::frames=debug` says which of these it was: `fullscreen window composited: colour-conversion=240`
and so on (one count per word per second; `none` while it is on the plane). Each time the reason, the buffer or the
colours change it also writes one line, `a fullscreen window is composited instead of scanned out`, with the
buffer's fourcc, modifier and size, the window's image description, the display's, whether the pixels are in the
output's encoding, the DRM compositor's presentation state for the window and the swapchain's format; the log at
start-up has the primary and overlay planes' 10-bit and FP16 formats and modifiers (`plane formats`, debug level).

### The fullscreen game in HDR, 2026-10-08 (the user's log)

Ark: Survival Ascended (Proton, Wayland, `XB30` 3840x2160 buffers with NVIDIA's block-linear modifier
`216172782120099860`) on the RTX 5090, 4K 240 Hz HDR (FP16 swapchain holding PQ values), VRR on while it is
fullscreen. What `skarn::frames` said while it ran (17:24:31 to 17:25:39 UTC):

| the game's image description | `fullscreen window composited` | flips/s | render cost |
|---|---|---|---|
| `Srgb/sRGB (max 80)` (HDR off in the game) | `colour-conversion` (every frame) | 114 to 152 | 0.13 to 0.27 ms |
| `Pq/BT.2020 (max 10000, ref 203)` (HDR on) | `plane-refused` (every frame) | 88 to 95 | 0.14 to 0.32 ms |

* The sRGB case is by design: an SDR window on an HDR output is converted (sRGB to PQ at the SDR white level),
  which a plane cannot do (Skarn does not use NVIDIA's per-plane colour properties). One draw, 0.04 ms of GPU.
* The PQ case is the one that should be scanned out: `is_passthrough` holds (PQ transfer and BT.2020 primaries equal
  to the output's; the luminance numbers play no part), nothing is in front, no corner, alpha 1, planes allowed. So
  the conditions Skarn can see all hold, and it is the DRM compositor that refuses the plane. The format list is not
  the reason: `modetest -M nvidia-drm -p` (it only reads, no master needed) shows the primary plane (id 59) and the
  overlay plane (id 206) both listing `XB30`, `AB30`, `AB4H` and `XB4H` with the six NVIDIA block-linear modifiers
  `0x300000000606010` to `0x300000000606015` and linear, and the game's modifier `216172782120099860` is
  `0x300000000606014` (height 4, kind 6, gen 2, sector 1, no compression), one of them. So the DRM compositor has
  no `FormatUnsupported` to give, and what remains is its test commit (`plane-test-failed`), or a buffer it could
  not make a framebuffer of (`plane-refused`); before this change the log could not tell which. Two causes are
  likely on NVIDIA and cannot be told apart from here: the test commit with a 10-bit buffer fails because the
  swapchain is FP16 (the display engine wants a modeset to change the plane's pixel format class, and a flip may
  not have one), or the game's buffer is not scanout-capable (the Vulkan driver allocated it for rendering; the
  scanout tranche of the dma-buf feedback is advisory and Wine/DXVK uses the default one). `SKARN_HDR_10BIT=1` tests
  the first: the HDR swapchain is then `AB30` (10-bit PQ, the game's own format), and a PQ game that is scanned out
  with it and not without it says that the FP16-to-10-bit change is what the kernel refuses.
* The planes have NVIDIA's own colour properties (`modetest` lists them): `NV_INPUT_COLORSPACE` (`None`, `scRGB
  Linear FP16`, `BT.2100 PQ`; now `None`), `NV_PLANE_DEGAMMA_TF`, `NV_HDR_STATIC_METADATA`, the TMO and CTM blobs, and
  on the CRTC `NV_CRTC_REGAMMA_TF` (`Default`, `Linear`, `PQ`). Skarn leaves them at their defaults, which pass the
  buffer's values on as they are: PQ in FP16 and PQ in 10 bits look the same on the screen.
* **scRGB (FP16 linear) cannot be scanned out** on the FP16 plane: the plane would show its values as they are, and
  Skarn's FP16 swapchain holds PQ-encoded ones (`is_passthrough` is false, a test pins it). Showing scRGB as it is needs
  `NV_INPUT_COLORSPACE = scRGB Linear FP16` on the plane for that flip, which `DrmCompositor` has no way to set (it
  commits the properties it knows), so it would take a commit of Skarn's own on a primary plane Smithay does not
  drive.
* In both rows the compositor's own cost is a fifth of a millisecond: it is not the CPU. What the game feels is
  GPU sharing (below) and, in the PQ case, that a frame the display could have shown straight from the game's buffer
  goes through a copy that has to wait for the game's GPU work first.

## Sharing the GPU with a game

`skarn --bench-renderer --hog SECONDS` is the other process of a shared GPU: 4K blur chains (six passes, 128 px) one
after the other, never waited for (99 % utilisation, 480 W on the reference machine). Run beside a benchmark it gives
what the compositor's frames cost when the GPU is a game's (RTX 5090, driver 615.71, HDR scale 1.5, 1500 frames; ms):

| scenario | | alone | beside the hog |
|---|---|---|---|
| a-game-windowed | GPU time (p50) | 0.063 | 0.071 |
| | CPU time, build + render (p50 / p95) | 0.025 / 0.028 | 0.046 / 0.085 |
| | **latency, until the GPU has finished (p50 / p95)** | **0.10 / 0.11** | **1.29 / 1.53** |
| c-cursor (cursor frame, 10 quads) | GPU time (p50) | 0.005 | 0.006 |
| | **latency (p50 / p95)** | **0.04 / 0.05** | **1.20 / 1.31** |
| a-game-windowed, SDR | latency (p50 / p95) | 0.07 / 0.09 | 1.25 / 1.71 |

* Nothing blocks the CPU: `vkQueueSubmit2` and the fence export cost the same with and without the hog (the CPU
  columns do not move, apart from noise). The frame's work is the same (the GPU column: its own timestamps).
* What changes is when the frame is *done*: about **1.2 ms later, whatever the frame holds** (a cursor frame is as late
  as a full-screen one). That is the GPU's time slice: the compositor's work waits until the other process's slice
  ends. At 240 Hz that is 29 % of a frame, added to a render that is started `cost * 1.5 + 0.5 ms` before the vblank
  from a cost that counts CPU time only. A game with longer draws may make it longer.
* It does not reproduce a 10 ms stall of the render thread, and nothing in the render path waits on the CPU
  (`render::sync::wait` is only reached when the driver cannot export a fence, which it can). That is why this
  package adds the stage figures below instead of guessing.
* **Queue priority**: the renderer asks for `VK_QUEUE_GLOBAL_PRIORITY_HIGH` (`SKARN_GPU_PRIORITY=default|low|medium|
  high|realtime`, HIGH by default) and falls back to the driver's default when the device refuses. The RTX 5090 with
  driver 615.71 answers `ERROR_NOT_PERMITTED_KHR` to an unprivileged process and lists only `medium` as allowed, so on the
  reference machine this changes nothing until the process has `CAP_SYS_NICE`
  (`sudo setcap cap_sys_nice+ep` on the binary, or `AmbientCapabilities=CAP_SYS_NICE` in a service). The log line
  `created Vulkan device` says `global_priority=` and `supported_priorities=`; the benchmark's header says `queue
  priority`. Whether the NVIDIA scheduler then lets the compositor's work in ahead of the game's slice has to be
  measured with the hog beside the benchmark on a machine that grants it.

## The main thread and the CPU's scheduler

Found on 2026-12-03, on the reference machine (CachyOS, greetd, ananicy-cpp), after frames were dropped at random
while a `cargo build` ran:

* The session's every thread was at **niceness 16**. ananicy's rules put `greetd` in their `Launcher` class (niceness
  16, idle I/O), Skarn is started by greetd's session worker and inherits it, and there is no rule for `skarn` to set
  it back (there is one for `kwin_wayland`, `Hyprland`, `sway` and `niri`: niceness -12).
* The build's 32 jobs were at niceness -4 (inherited from the program that started them). Against niceness 16 the
  scheduler gives such a job about 85 times the weight, so a main thread that woke for a frame waited.
* Every program started from Skarn without an ananicy rule of its own was at niceness 16 as well.

Nothing in the render path was at fault (the stage figures below were as before). Since then the session sets its
main thread's standing itself, `[general] priority` (`src/priority.rs`, "The compositor's priority" in
`docs/GUIDE.md`): `SCHED_RR` at the lowest real-time priority by default, niceness -10 beneath it, and
`SCHED_RESET_ON_FORK`, so that its other threads and the programs it starts begin at niceness 0. KWin, sway and
Hyprland take the same policy; Mutter takes it for its KMS thread through RTKit.

What this does not change is the GPU's own queue (the section above): a real-time thread is on the CPU at once, and
its frame still waits for the GPU's time slice.

## Where a render's time goes (`skarn::frames`)

The once-a-second line ends with `stages avg ms:` (per queued frame) and `max ms:`:

```
stages avg ms: before 0.01 elements 0.12 blur 0.01 compose 1.39 (renderer 1.35: housekeeping 0.00 submit 0.03 export
0.00 slot-wait 0.00 sync-wait 0.00 import 0.00; 0 slot waits on a busy GPU) queue 0.00 after 0.01; max ms: before 0.01
elements 0.13 compose 3.86 queue 0.00 submit 0.05 export 0.00 slot-wait 0.00 sync-wait 0.00 import 0.00
```

* `before`: from the render's timer to its start (the commit-timing barriers, the pointer image); `elements`: the
  pointer, the panel's scene, the windows' element list; `blur`: the blur jobs' CPU side and their submits;
  `compose`: `DrmCompositor::render_frame`, i.e. plane assignment with its test commits **and** the renderer;
  `queue`: `queue_frame`, the atomic commit; `after`: damage accounting and feedback.
* Inside `compose`, `renderer` is what `VulkanFrame` took from `begin` to the end of `finish` (recording, the
  submit and the fence export included): `housekeeping` (garbage, shm uploads), `slot-wait` (the CPU waited for the
  frame slot's previous submit, counted in `slot waits on a busy GPU`), `submit` (`vkQueueSubmit2`), `export`
  (`vkGetFenceFdKHR`), `sync-wait` (the CPU waited for a client's sync point: it should be 0.00), `import` (dma-bufs
  not seen before).
* **`compose` minus `renderer` is the DRM compositor's own time**: the test commits of the plane assignment. `queue` is
  the atomic commit. Either one at 10 ms is the kernel (`strace -f -T -e trace=ioctl -p PID` shows the
  `DRM_IOCTL_MODE_ATOMIC` durations); `elements` at 10 ms is Skarn's.
* A render of 3 ms or more is also written to the log as it happens, at most four times a second:
  `DP-1: a slow render, 10.1 ms: before ... elements ... queue ...`.

## Guards

* **Structural, always on** (`cargo test`; they need the GPU like the capture tests do): `render::bench::tests`.
  An idle frame draws nothing and submits nothing; a cursor-only frame is one submit, at most 24 quads, under
  0.02 Mpx and no blur chain; the steady-state frames of a desktop, a game and a popup create no Vulkan object
  (`VulkanRenderer::objects_created`); the damage tracker and the renderer make 9 heap allocations for an idle
  frame, 17 for a cursor frame and 28 for a desktop frame (a counting allocator in the tests; bounded at 20, 40 and 80);
  the element lists stay under 40 (desktop) and 80 (switcher) elements; a
  blurred desktop frame runs at most two chains; the budgets file names scenarios that exist.
* **Budgets, on demand**: `cargo test --release -- --ignored perf_` or
  `skarn --bench-renderer all --scale 1.5,2 --check tests/perf/budgets.toml`. The 95th percentiles of the GPU time,
  the CPU time and the latency of each scenario against `tests/perf/budgets.toml`: three to six times what the
  reference machine measures, so noise does not break them and a real regression does (the baseline tree breaks
  two of them, `f-hdr-mix` CPU). `SKARN_PERF_SLACK=3` multiplies them for a slower machine. The failure output
  names the scenario, the metric, the figure and the budget.
* **Unit tests** of the timer's quantiles and summary line, of the pipeline cache's file name and atomic
  write, of the scanout refusal's reasons, and `e2e/tests/damage.rs` DMG-3b: a headless session logs
  `skarn::gpu` lines whose medians are under a millisecond.
* **Correctness under validation**: `SKARN_VK_VALIDATION=1 VK_KHRONOS_VALIDATION_VALIDATE_SYNC=true ...` over
  `skarn --test-renderer` and `skarn --bench-renderer all --frames 40`: no VUID, no hazard.

## What to measure on the real display

`RUST_LOG=skarn=info,skarn::frames=debug,skarn::gpu=debug` (`FRAMES-TTY-CHECKLIST.md`, F9 and F10), with a game
windowed and fullscreen, HDR on and off, and send back:

* the `skarn::gpu` lines of the windowed game (expected: p50 around 0.06 ms; anything over 0.5 ms is worth a look);
* the `skarn::frames` lines of the fullscreen game: `fullscreen window composited:` should be `none`, else the word
  says what to fix; `render cost avg/max` is the render's CPU time including the atomic commit, which the
  headless benchmark cannot see; `flips/s` should be the refresh rate;
* `longest wait for a repaint` against the game's commit times, if the game's latency is not what you expect: it is
  the knob `LATEST_START` would tune.
