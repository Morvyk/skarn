# The UI kit and the shell host

For people who write or change what Skarn draws itself: the S1 dialogs and the S2 panel (bar,
popups, menus, tooltips, toasts, wallpaper, lock screen). The user's guide to the panel is
`docs/PANEL.md`; the design and its reasons are `docs/design/panel/`. This file describes what the
code does.

There are three layers, from the bottom:

| Layer | Where | What it does |
|-------|-------|--------------|
| The kit | `src/ui/kit/` | Lays widgets out into a `Frame` (a display list plus what input needs), paints a frame into render elements, measures text, tweens, keeps time |
| The host | `src/panel/host.rs`, `src/panel/host/` | Places kit-drawn **shell surfaces** in bands of the scene, routes the pointer and the keyboard to them, wakes for what moves |
| The panel | `src/panel/` (`component.rs`, `apply.rs`, one module per component) | The components that fill the host's surfaces and turn input into effects |

The dialogs (screencast picker, shortcuts dialog, screenshot tool) use the kit through the modal
manager (`src/ui/mod.rs`) and never touch the host.

## 1. The kit's model

A dialog or surface is a pure function of its model, a `WidgetState` and a `Theme`:

```
model + WidgetState + Theme  ->  layout  ->  Frame  ->  Painter  ->  render elements
```

* A `Frame` (`kit/mod.rs`) is card-local: `prims` (what to draw, back to front), `hits` (what the
  pointer acts on), `stops` (what the keyboard focuses, in tab order), `scrolls`, `drags` and
  `virtuals`. Widgets are functions that append to it: `widgets::button(frame, ctx, id, rect, ..)`.
* `WidgetState` is what the user is doing: `hover`, `pressed`, `focused`, `focus_visible`,
  `scroll` offsets and the `selected` index of each virtual list. It compares with `==`, so the host
  lays a surface out again exactly when the state changed.
* `Ctx { theme, state }` is what widgets draw with. A panel layout gets a `LayoutCx` on top
  (section 5).
* Everything in a frame is **whole logical pixels**, relative to the card's top-left corner. The
  painter places the card on the output and converts with the output's (possibly fractional) scale,
  rounding both corners of every rectangle as decorations do, so neighbours meet without seams.
* Widget identity is `widget_id("button/share")`, a const FNV-1a hash of a stable key. Give every
  widget a key of its own: the same key must give the same id in every frame and every run, because
  the painter's element identity, the anchors (section 8) and the host's hover and focus all hang on
  it. A primitive is keyed `(WidgetId, part)`; each widget fixes its part numbers (`PART_*`).

### 1.1 Primitives

`Prim` has ten kinds: `Fill` (solid, rounded), `Text` (one line, ellipsised), `Icon` (a theme or
window icon), `Glyph` (a line glyph of the S1 set), `Thumb` (a live capture picture), `Image` (a
picture of the image store), `Paragraph` (wrapped rich text), `Dots` (a secret), `Shape` (a vector
shape) and `Shadow`. Each has an optional `clip`, the scroll viewport it is cut to (a rounded corner
keeps its whole rectangle, so a half scrolled tile keeps its shape).

* **Fill** and **Shadow** are not textures: the GPU draws them analytically at any scale. **Text,
  icons, glyphs and shapes** are rasterised on the CPU once and cached by what they show (text,
  font, colour, width, scale...), drawn 1:1 on whole physical pixels.
* **Paragraph** wraps at word boundaries to its rectangle, keeps at most `max_lines` and ellipsises
  the last. It takes `RichText`, a list of `Span`s (bold, italic, link). There is no markup parser in
  the kit: notification bodies arrive as spans from the helper (contract A9). Layout asks
  `TextMeasure::paragraph` how many lines that is and where the links are (`ParagraphMetrics`), so
  the owner sizes the card and adds a hit per link box.
* **Dots** is how a secret is drawn: `len` dots (at most `text::MAX_DOTS`), never the text. No
  text cache, texture key or `Debug` output ever holds a password.
* **Shape** (`kit/shape.rs`): `Arc`, `Line`, `Disc`, `Stroke` (a rounded outline) and `Gradient`,
  with `Paint::Solid` or `Paint::Linear` (up to four stops, `SmallStops`). tiny-skia rasterises them
  at the exact physical size, cached by every number quantised to 1/64, so an animating dial makes
  one texture per visible step and none for a smaller change.
* **Image** draws an `ImageKey` with a `Fit` (`Cover`, `Contain`, `Stretch`), corner radii, an
  optional `RoundClip` (a picture larger than its card, cut to a rounded rectangle), an opacity and
  a `placeholder` colour shown while the picture is unknown, evicted or still uploading.
* **Shadow** is the soft shadow of a rounded box: blurred by sigma `blur`, grown by `spread`, moved
  by `offset`. It reaches 3 sigma past the box, is not cut out under the card (a translucent card
  darkens it by about 2 %), and the blur is at least half a physical pixel. `Frame::shadow` is for
  cards *inside* a surface; a surface's own shadow is the host's (section 6.4).

### 1.2 Pictures

`kit/image.rs` owns the pictures that are not text, glyphs or icons.

* **Helper images** arrive decoded from the panel helper as sealed memfds of premultiplied
  `ARGB8888` (memory order B, G, R, A, the kit's own format). `ImageStore::define` validates the
  seals, size, stride and length against the use's `ImageLimit` (`Icon`, `Picture`, `Wallpaper`) and
  maps the file read-only; nothing is copied on the main thread. Any violation is an `ImageError`
  the caller treats as a protocol error.
* A picture becomes a GPU texture the first time it is drawn (or earlier: `prefetch`), filled in
  bands of at most `BAND_BUDGET` (4 MiB) per frame counting everything else the frame uploads. It is
  drawn only when complete; until then its slot shows the placeholder. The host starts each painted
  frame with `ImageStore::begin_frame(renderer)` so the last frame's uploads are submitted.
* Helper images share `HELPER_BUDGET` (96 MiB, CPU and GPU together), least recently drawn evicted
  first; evictions are queued for `take_releases`, which the core sends to the helper as
  `ImageRelease`. Wallpapers are held apart, never evicted, and dropped when their owner calls
  `forget`.
* **Bundled SVGs** (`ImageSource::BundledSvg`, `ImageKey::bundled(name)`) are rasterised at the
  slot's pixel size, within `RASTER_BUDGET` (32 MiB). **In-process pixels** (`ImageSource::Memory`,
  previews and stand-ins) are never evicted.
* A picture drawn below half its size in both directions is drawn from a box-filtered copy made on
  the raster thread once it is there. `Painter::pending()` says something is still on its way; the
  owner paints again next frame.

### 1.3 The raster thread and the fonts

`skarn-ui-raster` (`kit/raster.rs`) is a lazy thread at nice +5 that does what would block the
compositor: theme icon lookups and decoding, bundled SVGs, box-filter downscales and the local time
offsets (`chrono`'s `Local` stats `/etc/localtime`). Jobs are deduplicated while in flight, results
come back through a calloop channel, and a job that panics answers with a miss. Without a sink (the
previews and unit tests) or when the thread is unusable, callers do the work where they are, so
those stay deterministic.

The fonts load on S1's thread. The shell never joins it: a `TextMeasure` **estimates** until the
fonts are there (0.6 of the size per character, a monospace advance) and says so
(`provisional()`), `Painter::paint` leaves text out and says so, and the owner lays out and paints
again when `Decorations::take_fonts_loaded()` pings. Estimates are never cached. (The dialogs'
`Painter::elements` still waits for the fonts the first time it draws text, as S1 did.)

## 2. The theme

`Theme` (`kit/mod.rs`) has two constructors:

* `Theme::new(&DecorationsConfig, generation)`, the **dialogs'**: `[decorations]` colours with
  opaque cards, radius `corner_radius` clamped to 6..=16, the UI font family.
* `Theme::panel(&PanelTheme, generation)` (or `PanelTheme::kit()`), the **panel's**: every colour
  keeps its alpha, cards are rounded by 6 and buttons and cells by 4 (`control_radius`), every font
  is the panel's family.

Tokens: `card`, `tile`, `text`, `text_dim`, `accent`, `on_accent` (black or white, whichever
contrasts more), `hover`, `danger`, `outline`, `scrim`, `active`, `divider`, `warning`, `positive`,
`shadow`, `radius`, `control_radius`, `font_size`, `bold`, `family`. Fonts come from
`Theme::font(TextStyle)` (`Title`, `Body`, `Strong`, `Caption`, `Heading`) and `Theme::line(style)`
gives the height of one line: the size times 1.25, rounded up, which is exactly the line the text
renderer draws, so reserved and drawn lines agree. The panel's own scale is `PanelTheme::font(PanelText)`
(`Caption` 11, `Body` 13, `Strong`, `Title` 16, `Glyph` 16 in the Nerd family, `GlyphSmall` 14,
`Display(n)`, all at a 13 px font and scaled with `[panel] font_size`, rounded to whole pixels).

`FontFamily` is a choice, not a name (`Ui`, `Panel`, `Glyphs`), so `Font` stays `Copy` and
primitives stay cheap to compare; the names come from the config when text is measured or painted.
`Glyphs` is the panel font when it is a Nerd Font, else the first installed of "Symbols Nerd Font
Mono" and "Symbols Nerd Font", else the panel font anyway.

A theme carries a `generation`; the host lays surfaces out again when it moves, so a config reload
restyles what is open. Colours are straight 8-bit sRGB (`Rgba`).

Two panel colours are held where they must be (`panel/theme.rs`): the popup background is at least
90 % opaque, and `panel_desktop` (the back of the scene) is opaque.

## 3. Widgets

All in `kit/widgets.rs` and `kit/widgets/`; all functions that append to a frame.

* **Dialog set** (`widgets.rs`): `card`, `label`, `section`, `separator`/`vseparator`, `button`
  (`ButtonKind::Primary | Secondary`, 36 px), `switch`, `tile` (a picture slot with a title and a
  check badge), `switch_tile` (the window switcher's: a picture slot, one caption line and an accent
  ring for the selection), `chip`, `icon_button`, `swatch`, `dot`, `badge`, `scroll_view`.
* **Panel buttons and rows** (`row.rs`): `panel_button(frame, ctx, id, rect, &ButtonContent,
  &PanelButton)` is the whole height of the bar for the pointer (the screen's edge counts) with a
  32 px highlight centred in it. `ButtonContent` is `Glyph`, `GlyphCaption`, `Icon`, `Image` or
  `Text`; labels carry their own `Font`. The highlight's colour goes idle, hover, `0x30` stronger
  pressed, `card_active` while open, tweened over 120 ms: the owner keeps a *level* per button
  (`panel_button_anim`, `Motion::BUTTON`) and the widget draws the colour between the two levels
  it is between. `list_row(.., &RowContent)` is a 30 to 64 px row: an optional `RowIcon` (theme
  icon, store image, or glyph), title, optional dimmed subtitle, optional trailing text whose width
  the owner measures (`trailing_width`; widgets do not measure), `selected`, `enabled`, `focusable`.
  `badge_count` draws nothing at 0 (the bell's count is `ButtonContent::GlyphCaption`, not a badge).
* **Tabs** (`tabs.rs`): `tabs(labels, current)` and `tabs_fitted(.., measure, max_w)` return the
  tab rectangles; ids come from `tab_id(group, i)`; `tab_cycle` and `fit_tabs` are the pure parts.
* **Slider** (`slider.rs`): `SliderSpec::new(value)` (step 0.05, track 6, knob 14), a `DragArea`
  underneath. `slider_value(rect, spec, x)`, `slider_step`, `slider_key`, `slider_wheel` turn input
  into values. The knob grows on hover: the owner tweens it with `knob_scale(&mut AnimState, ctx,
  id, now)` (widgets have no clock). The focus ring surrounds the whole slider, since a ring that
  followed the knob damaged two places per drag step.
* **Progress** (`progress.rs`): `progress(frame, ctx, id, rect, fraction, colour)`;
  `progress_fill(width, fraction)` gives the filled pixels, so a line that moves slowly asks for a
  frame only when a physical pixel changes (section 7.3).
* **Entries** (`entry.rs`): `entry(frame, ctx, measure, id, rect, &TextEdit, placeholder, focused)`
  and `secret_entry(.., &SecretEdit, ..)`, 36 px. They take a `&mut TextMeasure` to place the caret,
  and composite over translucent tiles (the launcher's field sits on a translucent card). Text
  wider than the field slides to keep the caret in view. `focused` is the owner's say: the surface
  has the keyboard and the field the focus.
* **Lists and grids** (`grid.rs`, `list.rs`): `VirtualGrid` and `VirtualList` (vertical only) lay
  out only the visible cells of a large collection. Each is **one focus stop**: the keyboard moves
  `WidgetState::selected` by index (the items need not be laid out) and scrolls to show it; an arrow
  that cannot move within it moves the focus out. The frame records a `VirtualArea` per list.
* **Calendar** (`calendar.rs`): `Month`, `month_grid`, `calendar(..)` draws a 42-cell month as one
  focus stop (`cell_id`, `cell_date`, `cell_index`). The weekday headings are English constants and
  the grid is Monday-first; `[panel] first_weekday` is not honoured.
* **Dropdown** (`dropdown.rs`): a 32 px button plus `dropdown_menu(choices, current, width)` and
  `dropdown_place(anchor)`, which opens a `MenuStack` below it (above where there is no room);
  `dropdown_choice(&outcome)` reads the answer.
* **Tooltip** (`tooltip.rs`): `tooltip_size(text, theme, measure, max_w)` and
  `tooltip(frame, ctx, Arc<RichText>)`, up to 360 px and 12 lines.

### 3.1 Rings, hover and the same-elements rule

Focus is a 2 px ring of the text colour at 60 %, 3 px outside the widget, drawn only once the
keyboard has been used (`focus_visible`). Selection is a 3 px ring in the accent. Hover is the
theme's `hover` colour laid over the widget, `0x30` more alpha while pressed. A disabled widget is
drawn at 40 % opacity and is neither a hit nor a stop. Rings are a larger rounded fill behind an
opaque one, the way window border patches are drawn; there is no stroke primitive.

**A widget is made of the same primitives in every state** (L45). The focus ring, selection ring
and hover highlight are always there, transparent while off. `Frame::fill` keeps a transparent fill;
`Frame::shape` and `Frame::image` keep a shape that draws nothing or an image at opacity 0. The
reason is the damage tracker: it damages every element whose place in the element list changes, so
a highlight that came and went would damage everything drawn between the widget it left and the one
it reached. Made of the same elements, a hover change is two colours changing and damages two
widgets.

Components follow the same rule: emit the same elements in every state (transparent when off).
Adding or removing an element damages the whole output once. Two things worth knowing: opening a
popup damages the whole output once, because every element behind it changes z-index (L40); and
every texture primitive draws from a buffer of its own, however many show the same text or icon,
because the tracker follows an element by its buffer's id and forgets where the first of two
elements of one id was (a label that changed then left its old picture on screen, L58).

## 4. Layout with measurement

The dialogs lay out without measuring: text gets the line its style reserves and is fitted into its
rectangle (ellipsised) only when painted. The panel sizes things to their text, so its layouts get a
`LayoutCx<'a, 'm>` (`kit/layout.rs`):

```rust
pub struct LayoutCx<'a, 'm> {
    pub theme: &'a Theme,
    pub state: &'a WidgetState,
    pub measure: &'a mut TextMeasure<'m>,
    pub now: Duration,          // monotonic, the animation clock
    pub host: Size<i32, Logical>, // the host output's logical size
    pub scale: f64,             // only for choices that must land on whole pixels
}
```

* `TextMeasure::width(text, font)` is `ceil(advance) + 1`. The guard pixel means that at any scale
  `s >= 1` the rectangle a text lands in is at least `advance * s` wide, so a label that fits is
  never shortened by rounding. `paragraph` measures one pixel narrower than it lays out, for the
  same reason. Results are cached in a `MeasureCache` the host keeps; `TextMeasure::estimating`
  makes one without fonts (tests).
* `Row` is a one-pass flex row: `Row::new(gap)`, `start(Item)` / `end(Item)`, then
  `layout(area) -> Vec<Rect>` by the index each add returned. `Width` is `Fixed`, `Content` (the
  measured width, shortened when the row overflows) or `Flex(weight)`. When items do not fit,
  flexible items get nothing, then content items shrink (`Item::shrink_first` ones first, then from
  the last back); fixed items never shrink; what still does not fit is cut, so no two ever
  overlap. It is a pure function, tested without fonts.
* Helpers in `kit/mod.rs`: `rect`, `inset`, `grow`, `centred`, `columns`, `grid`, `grid_height`,
  `row_end`, `Column`.

## 5. Animation and time (`kit/time.rs`)

**Everything that animates is a pure function of the monotonic time a frame is laid out at**
(`cx.now`), so a layout is still a function of its inputs and nothing animates on a timer of its
own.

* `Tween` and `Ease` (`Linear`, `OutCubic`, `InOutCubic`). `AnimState::value(key, target, motion,
  now)` starts or retargets a tween when the target changes; a key seen for the first time starts at
  its target, so a widget appearing does not animate. `AnimState::running(now)` says whether the
  surface must be laid out again next frame. It compares by value, so a state whose tweens moved is
  a different state.
* `Motion` presets: `BUTTON` 120 ms, `INDICATOR` 150, `KNOB` 100, `DIAL` 300.
* `Transition` is how a surface opens: it fades in while sliding. `Transition::POPUP` is 110 ms and
  a 6 px rise; `Transition::toast(from_right)` is 150 ms sliding in from the right. The host applies
  it as the paint's opacity and offset, so it needs no layout; closing is immediate.
* `Quantised` / `Tween::next_change(px_per_unit, now)`: a value drawn at some physical pixels per
  unit needs a frame only when the pixel it covers changes. A toast's 2 px line over 570 px for 4 s
  asks for 570 frames, not 240 a second. `ShellSource::next_change` reports the instant.
* `WallClock` wakes the compositor only when what the panel shows can change: the next minute
  boundary, the next second only while a visible surface shows seconds
  (`set_resolution`), and any earlier instant a surface names (`want_at`, an age turning from `1m`
  to `2m`). An idle desktop has no wake-up between minutes. Its timer is a `timerfd` on
  `CLOCK_REALTIME` armed for an absolute instant with `TFD_TIMER_CANCEL_ON_SET`: an instant that
  passed while asleep fires at resume, a clock step (NTP, `date -s`) fails the read with `ECANCELED`
  and ticks at once, and every tick re-reads the clock, so neither drift nor a step is carried over.
  With a `set-wall-clock` override the override's time runs on the monotonic clock and so does its
  timer. `WallTime` carries `provisional` while the zone offset is not known (section 1.3).

## 6. Painting

`Painter` (`kit/paint.rs`) turns a `Frame` into `SkarnRenderElement`s.

* **Identity and damage.** A fill keeps its element (id and commit counter) for as long as its
  `PrimKey` is laid out; the counter moves only when its size or colour changes. A texture is cached
  by what it shows. Laying an unchanged surface out again and painting it therefore damages nothing;
  a hover damages the widget it concerns. After each paint whatever the frame did not use is
  dropped. Two fills with one key would fight over one element: a debug assertion catches it.
* **Pixels.** `physical_rect` rounds both corners. Textures are placed on whole physical pixels and
  drawn 1:1, padded to a size an element can have at that scale (an element's size is whole logical
  pixels, so at 1.5 not every pixel width is possible).
* **Scroll views.** Inside one, every primitive carries the viewport as its clip: a fill is drawn
  over the visible part, a texture over the visible part with the matching part of its source.
* **Groups.** `PaintCx { origin, offset, opacity, scale, renderer, deco, thumbs, output_color }`.
  `opacity` multiplies every fill's colour (the commit moves only when the product does) and every
  texture's alpha; `offset` moves every element by whole physical pixels, so a sliding surface keeps
  its textures 1:1 and damages only the old and new geometry. Since EFX the host sets `opacity`
  to the open transition's factor **times the opacity the surface's effects rules resolve to**
  (`[panel.effects]`, `[[panel_rule]]`, `docs/EFFECTS.md`), so a rule's opacity fades the card, its
  shadow and its text together and a component needs to do nothing for it.
* **Scales.** A painter keeps what one paint used, so `PainterSet::painter(scale, now)` keeps one per
  scale (the display and a capture at another scale), at most three, dropping one idle for 10 s.
* **Icons** are looked up without blocking (`Decorations::icon_async`); one still pending leaves its
  square empty and is looked up again at the next paint.
* **Colour.** Everything the kit draws is tagged `ImageDescription::SDR_SRGB` and converted by the
  shaders on HDR outputs; see section 10 and `docs/HDR.md`.
* `Painter::paint(frame, cx)` never waits for fonts; `Painter::paint_under(under, frame, cx)` paints
  a primitive behind the frame's own (the host's shadow).

## 7. Input on a frame (`kit/nav.rs`)

Everything works on the frame as last laid out and changes only the `WidgetState`; the owner lays
the frame out again if the state changed.

* **Keyboard.** Tab and Shift+Tab walk the stops in tab order. Arrows pick the stop whose centre
  lies in that direction, minimising the distance along plus twice the distance across (spatial
  navigation, as browsers do). Inside a group (`Frame::grouped`, the tiles of a picker) Left and
  Right walk the group in reading order and stop at its ends. Home and End go to the first and the
  last stop; Page Up and Down scroll the focused widget's scroll view by 80 % and keep the focus
  where the widget ends up. Any keyboard navigation shows the focus ring. A virtual list or grid is
  one stop whose selected index the arrows, Home, End and Page keys move.
* **Pointer.** The front-most `Hit` under the pointer is hovered and decides the cursor shape. A
  press focuses the widget (without a ring) and marks it pressed; the release clicks it if the
  pointer is still over it. A `DragArea` captures the pointer while pressed: start, every move
  wherever the pointer goes, end. The wheel scrolls the innermost scroll view of its axis
  (vertical or horizontal).
* `HitOpts { hover_delay, leave_grace, tooltip }` (panel only; the dialogs ignore it): the delay
  before the widget hears `HoverEnter`, the grace before `HoverLeave`, and whether it has a tooltip,
  due after the pointer rested `TOOLTIP_DELAY` (500 ms).
* `kit/text_edit.rs`: `TextEdit` is the text, a caret and a selection. The caret moves by chars, not
  grapheme clusters, so a letter with a combining mark takes two presses to cross; fields are short
  and it needs no new dependency. `TextEdit::field_key` returns `Option<FieldKey { Edit, Paste,
  Copy, Cut }>` (Shift selects, Ctrl+A) and `EditKey::{Select(Motion), SelectAll}` exist for it;
  the screenshot tool's text boxes use `TextEdit::key`, which draws no selection.
* `SecretEdit` (`widgets/entry.rs`) is a password field's model: `SecretEdit::key(&UiKey) ->
  Option<SecretKey>`, `apply`, `clear`, `chars`, and `take(&mut self) -> Result<Secret,
  SecretError>`, which moves the text into a locked `Secret` page (A27). Nothing else ever holds
  the text.

## 8. Menus (`widgets/menu.rs`)

A `MenuModel` (`MenuItem { id, label, kind, .. }`, `MenuKind::{Normal, Check, Radio, Separator,
Submenu(Option<MenuModel>)}`, icons `MenuIcon::{Theme, Image}`) is laid out one card per level:
30 px rows, 9 px separators, 4 px padding, at most 480 px wide, scrolling when taller than the room
it gets. Disabled rows are half opacity; a dangerous action's label is in the danger colour; a
menu card has no border (the shadow draws the edge). `menu(frame, ctx, measure, model, open)` draws a
level.

`MenuStack` is the open levels of one menu on the host: `MenuStack::open(host, model, place,
output, parent, now)` opens the root as a popup-band surface (`SurfaceSpec::menu`), taking the
keyboard at once; `parent` is the popup it belongs to (the launcher's context menu), so closing the
popup closes it.

The owner (the component, or `PanelUi` for it) delegates: it asks the stack for `size`, `layout`,
`revision` and `anchors` of the ids it `owns`, feeds it what the host queued (`MenuInput::{Activation,
Key, Dismissed}` to `event`), and reads `MenuOutcome::{Activated(path), Opened(path), Closed}`.
`set_submenu(path, model)` fills a submenu that arrived late; `replace_model` keeps the levels whose
paths survive (a D-Bus menu that changed), `set_model` closes them all.

Behaviour: a submenu opens after the pointer rested 200 ms on its row (the rows' hover delay,
timed by the host), on a click, or with Right, Enter or Space; it sits to the right of its level
overlapping it by 4 px (to the left where the right has no room), its first row level with the row
it opens from, and appears at once (no fade), as KDE's do. Hovering another row of the level for
200 ms closes it unless the pointer went into it. Left closes a submenu; Escape closes one level,
and the whole menu from the root. Up, Down, Home and End skip separators and disabled rows;
typing a letter goes to the next row starting with it (there are no access keys). A submenu whose
model is not there yet shows one disabled row "...". While a submenu is open the keys go to it
(`ShellHost::key_target`). A click outside closes the menu (the light popup grab).

## 9. The host

`ShellHost` (`src/panel/host.rs`) keeps **shell surfaces**: rectangles of kit-drawn UI that Skarn
places in bands of the scene. A shell surface is not a Wayland surface and no client can reach it.
The host keeps each surface's geometry, widget state and cached frame, and asks a `ShellSource`
for sizes and frames lazily, when it paints a surface whose inputs changed (the modal manager's
`ensure_layout` pattern). It never calls into the components through `&mut Skarn`: what input does
to them it queues for the owner.

### 9.1 Bands

Front to back on an output that shows no fullscreen window: the pointer, the overlays (modal dialogs
and their scrim, then the **secure band**), the **popup band**, the overlay layer, the **toast
band**, the top layer, the **bar band**, the windows, the bottom and background layers, the
**wallpaper band**. `Visible::of(OutputView { lit, fullscreen, locked })` says which show:

| State | Shows |
|-------|-------|
| normal | wallpaper, bar, toast, popup |
| a fullscreen window | popup only (an open popup is drawn over it; the bar, toasts and wallpaper hide) |
| locked | the secure band only, never captured (A10, L3) |
| output off | nothing |

`ShellScene` (`host/scene.rs`) assembles the bands into the display's and the captures' element
lists; `output_elements_except` asks it for each band where the band goes.

### 9.2 Opening surfaces

```rust
let id = host.open(SurfaceSpec::new(Band::Popup, "DP-1", place), now);
host.close(id);   // closes what belongs to it (children first)
```

`SurfaceSpec { band, output, place, keyboard, dismiss, input, shadow, parent, animation, kind,
corner_radii }`, with constructors `bar`, `wallpaper`, `menu`, `tooltip`. The **kind**
(`effects::PanelKind`) is what the effects rules call the surface: `new` derives it from the band
(`Bar`, `Toast`, `Secure` is `lock`, a popup band surface the catch-all `Popup`), `menu` sets
`task_menu` or `tray_menu` from what opened it, `tooltip` sets `tooltip`, and the code that opens a
named popup refines it with `PopupId::kind()` (`panel/apply.rs`); a component never sets it. The
`corner_radii` (logical pixels) are the shape of the surface's blurred backdrop: the shadow
style's radii, 0 for the bar and the covers. `KeyboardMode` is `None`, `OnOpen` (the
launcher) or `OnClick`. `Dismiss::Outside` closes on a click outside its chain; `Explicit` only
its owner does. `input: false` lets the pointer through (tooltips). `parent` ties a surface to
another: closing the parent closes it, and the pointer's chain is the surfaces linked by it. Ids
are allocated in the order surfaces open, which is their stacking order within a band; a tooltip
stacks in front of every other popup (`is_tooltip`). `update`, `invalidate`, `invalidate_all`
change a surface after opening; `dismiss_chains`, `dismiss_output`, `dismiss_all` are the host's
own closings (a lock, a dialog, an output gone), all reported in `dismissed()`.

### 9.3 Placement (`host/place.rs`)

Pure functions of the card's size, the output's rectangle and the bar's strip, output-local logical
pixels. Everything but the bar keeps `MARGIN` (8 px) from the output's edges and stays off the
bar's strip, except what its owner placed itself. A card larger than its room is cut to it: the
source lays it out at the size it was given and its content scrolls.

| `Place` | Where |
|---------|-------|
| `BarStrip` | the bar's strip, which its shape places (`BarShape::strip`): the rows or columns along the output's edge `[panel] position` names, from end to end, `reserved` thick (`height + margin` while it floats). The bar's card is `BarShape::card` of it. `beside_bar` is what the strip leaves of the output: the room of everything else |
| `Anchored { anchor, edge, gap, align }` | on `edge`'s side (`Above`, `Below`, `Left`, `Right`) of a rectangle, `gap` away (negative overlaps), lined up as `CrossAlign::{Centre, Start, End}` says; flips to the side with room, else the asked side cut to what it has. A bar item's popup, menu and tooltip use `Edge::away_from(position)`: the side away from the output's edge |
| `AtPoint { point, offset }` | at a point plus offset, mirrored on an axis that would cross the far edge |
| `Centred` | centred in the work area (the output without the strip) |
| `Fixed(point)` | where the owner computed, never moved (toasts) |
| `Cover` | the whole output whatever size was asked (wallpaper, lock screen, the wallpaper picker) |

`ToastStack::layout(sizes, bounds, bar, edge)` is the toasts' stack, in the corner at the bar's end
and beside the bar: bottom-right above a bar along the bottom, top-right under one along the top
(growing down), bottom-left or bottom-right beside one along the left or the right. 10 px from the
output's side edge and 5 px from the bar (or the output's edge), newest nearest that edge, 8 px
apart, and no taller than three quarters of the output; the oldest that would reach further are
left out (the newest always shows). The owner opens each toast `Place::Fixed` at the origin it gets
and animates moves itself.

### 9.4 The `ShellSource`

One implementation serves the whole panel and dispatches on the id (`PanelUi`, section 11):

```rust
trait ShellSource {
    fn size(&self, id, cx: &mut LayoutCx) -> Size;               // the card's size
    fn layout(&self, id, size, cx: &mut LayoutCx) -> Frame;      // the frame at that size
    fn revision(&self, id) -> u64;                               // bumped when layout reads something new
    fn thumbnail(&self, key, capture) -> Option<ThumbImage>;     // a Prim::Thumb's picture
    fn next_change(&self, id, now, scale) -> Option<Duration>;   // when it changes by itself
    fn wall_wants(&self, id, now: &WallTime) -> WallWants;       // seconds? an instant before the minute?
    fn anchors(&self, id) -> Vec<AnchorSpec>;                    // for tests
}
```

A surface is laid out again when its **layout key** changes: the source's `revision`, the theme's and
the fonts' generations, the host output's size and scale (and the bar's strip on it), and the
`WidgetState`. Layout takes `&self`: sources that tween keep it in a `RefCell` only layouts borrow.
`next_change` is asked after every paint; the host lays the surface out again from that instant and
wakes for it. `wall_wants` is what the wall clock listens to (A15). `NoContent` is the source that
draws nothing but the host's own parts.

### 9.5 What the host draws itself

The bar's card and the wallpaper's backdrop are the host's too. A docked bar is the strip
(`panel_background` plus a 1 px `panel_border` on top); a floating one (`BarShape`, from `[panel]
floating`, `margin`, `radius` through the theme) is the card inset by `margin` at the sides and the
bottom, a 1 px `panel_border` ring round `panel_background`, both rounded by `radius` cut to half
the height, with a `ShadowStyle::bar` shadow (sigma 8, 2 px down) and the blurred backdrop clipped to
the same radii; the host sets the surface's shadow and `corner_radii` at every layout from the theme,
and the surface's rectangle, the pointer's hit region, is the card. The wallpaper's backdrop
(`panel_desktop`), and every surface's **shadow** (`SurfaceSpec::shadow`). The shadow is a
`Prim::Shadow` of the whole card that the painter draws behind the frame's own primitives
(`Painter::paint_under`), so it is the last of the surface's elements, fades and slides with it and
is in every list the surface is in, captures included. The frame the source laid out is left alone:
the shadow is the host's, not the component's. Constants: `ShadowStyle::POPUP` (sigma 12, 4 px down,
black at 40 %, radius 8) and `ShadowStyle::TOAST` (sigma 8). These are *presets*: what is drawn is
the preset under `[shadows]`'s look for the panel (`ShadowLook::of_panel`, applied when the surface
is painted), which scales its blur and offset with `panel_size`, takes the offset away for `"even"`,
sets the colour's alpha from `panel_opacity` and leaves the shadow out for `"off"`; the default look
draws each preset as it is. A card of the kit's frame that wants a shadow of its own inside the
surface uses `Frame::shadow`.

**The backdrop of a blurred surface** is the host's too. A surface whose effects resolve to
`blur = true` (`ShellHost::effects(id)`: `kind`, `matched`, `resolved`, `blur`, `blurred()`,
`opacity()`; the compositor pushes a `PanelRules` snapshot with `set_effects` at every config
apply, and each surface re-resolves at `open`, `update` and on a new snapshot) asks the display's
`BlurScene` for a `BackdropElement` of its card (`laid.frame.bounds()` placed at the surface's
rectangle, rounded by `corner_radii`, in physical pixels). Front to back, a surface is: its frame's
primitives, then its **shadow**, then its **backdrop**: the backdrop is the last element of the
group, so it is behind the shadow (the shadow is not in what the backdrop blurs: with the other
order the blur was about 20 % too dark and re-blurred on every frame of the fade). The backdrop's
alpha is the open transition's opacity only (a rule's opacity fades the fill, not the blur) and it
takes no slide offset (up to 6 px off during the 110 ms rise; applying it would re-blur every
frame). `ShellScene::band` and `paint` take an `Option<&mut BlurScene>`: the secure band, the
fullscreen list and the capture lists pass `None`, so a lock, a fullscreen window and a window
capture never get a backdrop. A hover or a content change in a blurred surface damages its own
rectangle and runs no blur job; a change beneath it runs one. The bar defaults to `blur_xray`, so
its backdrop is shared with the other xray backdrops and costs nothing while windows move.

### 9.6 What the owner hears

Input reaches the components only through queues the owner drains (`Skarn::panel_apply`, after
every input event and in `panel_refresh`):

* `ShellHost::take_events() -> Vec<(ShellId, WidgetId, ShellActivation)>`: `Click { button, double }`,
  `Key(Activation)`, `Wheel`, `DragStart/Move/End` (widget-local), `HoverEnter`, `HoverLeave`;
* `ShellHost::take_keys() -> Vec<(ShellId, UiKey)>`: the keys the kit's navigation left (text a
  field types, Escape, Delete, chords; an arrow with nowhere to go; Home, End, Page Up and Page
  Down that move no focus, which the calendar uses to turn its months);
* `Skarn::take_pastes() -> Vec<(ShellId, String)>`: text pasted into fields (a popup's Ctrl+V or
  Shift+Insert read the selection; `read_selection_text` returns whether it did);
* `ShellHost::dismissed() -> Vec<ShellId>`: the surfaces the host closed.

A typical path: a click on a bar button is `(bar, button, Click)`; the owner opens its popup anchored
to `ShellHost::widget_rect(bar, button)` with `Place::Anchored`, and marks the button's anchor
`open`. Queued items naming a surface that is gone are dropped.

### 9.7 Input (`host/input.rs`, `host/focus.rs`)

* **Pointer target.** `Skarn::pointer_target` asks the host for a `ShellHit` at each band's place in
  the stack (`ShellHost::hit`); a panel surface is no client's, so the client below gets `leave`.
  Before each pointer or key event, surfaces that show and whose layout is stale are laid out
  (`Skarn::panel_ensure_layouts`), so hit testing and navigation run on the frames the next paint
  shows.
* **Buttons.** A press on a surface that takes input is swallowed with its release: neither Smithay
  nor a client sees it, so no window is raised or focused. First, any client grab ends (A26), or an
  `xdg_popup` grab would outlive the press. While a chain that closes on outside clicks is open, a
  press anywhere but on that output's popups or bar closes the chain and is swallowed too (the
  client under it sees the next click). A press on the bar with a popup open reaches the bar, so
  switching popups is one click. The wallpaper band is the bare desktop: its presses reach the
  owner and also do what S1 does on the desktop.
* **Drags** capture the pointer: `DragStart`, `DragMove` on every motion wherever it is, `DragEnd`
  on release or as soon as the surface closes, the session locks or a dialog opens.
* **Wheel.** A notch is 48 px. It scrolls the innermost scroll view under the pointer, else it is a
  `Wheel` for the widget under it.
* **Hover timing** lives in the host's `HostInput`, not in `WidgetState`. Times are monotonic and
  given by the caller, so tests drive a made-up clock; one timer wakes the host for the earliest.
  After 500 ms a hit that opted in (`HitOpts.tooltip`) is named by `ShellHost::tooltip()`; the owner
  draws it (`panel/tooltip.rs`: 5 px above the widget, no input, closes with the bar).
* **Keyboard.** A surface that opens `OnOpen` or is clicked `OnClick` takes the keyboard as
  `KeyboardFocusTarget::Shell`; the host cannot move the focus itself (no `&mut Skarn`, Smithay may
  hold the lock), so `Skarn::panel_focus_refresh` gives it once the seat is free. Focus goes back to
  the recorded target when the surface closes, and when it is taken away instead (a window mapping,
  the lock, a dialog) the chain closes without giving anything back. While a surface has the
  keyboard the key filter hands its keys to the host (`ShellKeys`): binds still fire, except that in
  a text field (`ShellKeys::Text`) every key that types is the field's, and `ShellKeys::Secure`
  applies whenever a secure-band surface is open. Text fields are `Frame::text_stop`. Arrows,
  Backspace and Delete repeat at the keyboard's rate.
* **Synthetic input never reaches the secure band**: its presses and scrolls are dropped, and the
  key filter refuses its keys.

### 9.8 Timers

Nothing runs on a timer while nothing moves. A surface that animates is painted at the display's
own frames; one whose content changes at a later instant names it (`next_change`) and the host
arms one timer for the earliest (the render loop's idle branch folds it in); the wall clock ticks
at the minute; the font loader and the host's flush have pings. Each fire counts in `panel-stats`'
`timer_wakeups` (the pings do not).

### 9.9 Zone

The bar's strip (`BarShape::reserved` tall: the card and, while floating, the gap under it) is
subtracted from the windows' work area in `Skarn::work_area`, the one place every
placement, fit and IPC `outputs` ask (`panel/zone.rs`). `BarZone` keeps a height per output name,
not a rectangle, so a mode or scale change (which has no hook) cannot leave a stale strip. When the
strip changes (panel switched, height, `floating`, `margin` or `outputs` changed, an output added) maximised windows are
fitted again. Layer-shell clients are still arranged by Smithay from the whole output: a client bar
anchored to the bottom is drawn over the panel's strip and both zones are taken from the windows.

## 10. Colour, HDR and translucency

The panel is translucent (the bar's default background is `0xf0`, 94 %; a popup's 96 %; cards 5 %
white; the wallpaper picker's scrim 35 % black), and the kit draws everything as sRGB SDR that the
shaders convert. On an HDR output the fill blends in **PQ**, the output's encoding, so a translucent
panel over a bright desktop looks slightly darker than in SDR mode. `docs/HDR.md` ("Translucent
panels") has the numbers and the limits. Opaque pixels, text glyph interiors and the desktop
backdrop are unaffected. These fills are drawn **over** a blurred surface's backdrop, which is why a
blur only shows through a translucent `panel_background` or `panel_popup_background`; the theme
holds the popup colour at 90 % opaque, or at 40 % while a `[panel.effects]` table blurs popups
(`PanelTheme::from_config`, which reads `PanelConfig::effects`). The backdrop itself is an opaque,
linear-light picture (`docs/HDR.md`, "Blur"), so only the fill's blend with it is in PQ.

## 11. The panel on top: components

`PanelUi` (`src/panel/component.rs`) is the one `ShellSource`. For each surface of the host it
knows what the surface is (a bar, a wallpaper, the open popup, a menu level, a tooltip, a toast, the
lock) and asks the right component.

* A `Component` owns one item of the bar (`Slot`) and whatever it opens: `bar_item`, `draw_bar`,
  `bar_anchors`, `owns(widget)`, `activate`, `tooltip`, `popup(&PopupId, &Cx) -> Option<Box<dyn
  PanelPopup>>`, `button_of`, `menu_outcome`, `helper_events`, `watch`, and the change hooks
  (`wall_changed`, `desk_changed`, `config_changed`, `model_changed`, `panel_event`).
* It reads the **`World`** (wall time, theme, config, the compositor's `DeskView`, `controls`,
  `changed: DomainSet`), never the panel core: what it needs of the helper's model it copies in
  `model_changed(&PanelModel, &World)`, because the host lays out through `&self` of one source that
  cannot reach the core.
* It has no **effects rules** either: opacity and blur are the host's, resolved from the surface's
  kind (`PopupId::kind()`), and a component neither asks for a backdrop nor multiplies its own alpha
  by a rule's.
* It **has no effects**. What the user did comes as a `PanelActivation`; what should happen goes
  back as `Intent`s (`Helper`, `Action`, `Launch`, `TogglePopup`, `ClosePopup`, `Menu`, `Watch`,
  `TrayActivate`, `TrayMenuEvent`, `MenuModel`, `CloseMenu`, `NotifInvoke`, `OpenUrl`,
  `SetControl`, `ReleaseControl`, `Dropdown`, `CopyText`, `WebSearch`). Only `Skarn::panel_apply`
  (`panel/apply.rs`) turns an intent into an effect: a request to the helper, an action, a launch,
  a popup opened. It runs at every host flush, brings the `World` up to date, then drains the four
  queues of section 9.6 in that order.
* A popup is a `PanelPopup`: `size`, `layout`, `activate`, `key(cx, &UiKey) -> (used, intents)` (an
  unused Escape closes it), `paste`, `keyboard`, `anchors`, `next_change`, `take_intents`, `place`
  (`Place::Cover` for the wallpaper picker), `opened`. An `OnOpen` popup focuses its first text
  field.
* Anchors: `PanelUi::anchors(id)` returns a surface's, plus the menu levels' (`menu`,
  `menu:item:<node>`).
* Prefer `Component::watch()` to sending `Intent::Watch` yourself: `panel_apply` joins it with the
  last `Intent::Watch`.

## 12. Anchors and testing

**Anchors** (`host/anchors.rs`) are the places on the panel's surfaces a test names by a stable key
(`launcher`, `pill:2`, `clock`, `toast:<id>:close`). Each side says its half: a source lists a
surface's anchors as `AnchorSpec { key, widget | whole surface, label, state }` (the text drawn
and the states only it knows: `open`, `stale`, ...), and the host finds their rectangles in the
surface's last frame and ORs in what its seat knows (`hover`, `pressed`, `focused`). Rectangles are
output-local logical pixels, the same at every scale. `ShellHost::widget_rect(id, widget)` is the
same lookup for one widget and is how a popup anchors itself to its button. Only bands that show
count, so a toast hidden by a fullscreen window has no anchor. `Skarn::panel_anchors(output)` lays
stale surfaces out first; it is what the harness and the `panel-layout` test verb call. A
component that opens a popup or toast must give it an anchor, because the verb names a popup by the
key of its first surface anchor.

**In-process tests.**

* `PanelHarness` (`panel/testkit.rs`): the whole-compositor seat harness with the panel on, a
  `FakeHelper` and a `FakeAuth` at the far ends of the two links, a fake clock and input by anchor
  (`click(key)`, `hover(key, rest)`, `move_to`, `key("ctrl+v")`, `advance`, `set_wall_clock`,
  `anchors`, `turn`). Skarn's own clock cannot be moved, so the harness's clock counts from the last
  pointer motion and ticks the host's hover timing at exactly that instant. Every wait is bounded.
* The host's own test source (`host/tests.rs`: `TestSource`, `TestSurface::{Bar, Popup, Menu,
  Submenu, Tooltip, Lock, Blank, ..}`) fills surfaces for the host's cases without a component.
* `fixtures.rs` is the panel's stand-in world (the fixture apps, audio, notifications) for scenes and
  tests.

**`skarn --ui-preview <dir>`** renders scenes offscreen on the real Vulkan renderer at scales 1, 1.5
and 2 into an sRGB and an FP16 PQ target and writes `<scene>-<scale>x-<sdr|hdr>.png`. Each render
is checked, not just written:

* **Pixels**: on a grid over the output, the rendered colours must match a CPU model of the fills,
  blended back to front (in PQ for HDR, after converting each colour as the shaders do). Text, icons,
  edges and rounded corners are left out.
* **Damage**: an idle second render damages nothing; a pointer moving damages only the widgets it
  concerns; a minute passing damages only the clock.
* **Shadow**: `render::shadow_coverage` is the CPU model, checked at the middle of a box's edge and 3
  sigma out.

Scene families: S1's dialogs, the kit's own (`paragraphs`, `shapes`, `widgets`; `src/ui/preview.rs`),
the host's (below) and the panel components' (`panel-bar`, `panel-bar-hover`, `panel-tray-menu`,
`panel-task-menu`, `panel-launcher`, `panel-lock`, `panel-mixer`, `panel-wallpaper`, ... in
`src/panel/preview.rs`).

The host's five scenes (`src/panel/host/preview.rs`) use a stand-in source (the test source is
`cfg(test)`) and are painted by the display's scene code:

| Scene | Checks |
|-------|--------|
| `host-bar` | the translucent strip blends over the desktop in the target's encoding; a column clear of widgets shows it on exactly the bottom `round(46 x s)` rows with its 1 px edge on the first and no seam at 1.5 |
| `host-damage` | idle second paint: nothing; pointer from one button to the next: those two; the wall clock set to the next minute: the clock; the progress line reaching its next pixel at the instant the source named: the line |
| `host-popup` | a popup with its shadow above a bar button, faded in; opening damages the whole output once; the card against the model, the shadow against `shadow_coverage`; an idle repaint damages nothing |
| `host-toasts` | three toasts stacked by `ToastStack`, each with the toast shadow; idle repaint damages nothing |
| `host-fullscreen` | a fullscreen window hides the bar and toasts (their bands draw nothing) and a popup opened then is drawn over it |

Each scene prints the time its first layout and paint took.

**The effects scenes** (`src/panel/preview/effects.rs`, EFX.15) draw blur and opacity as the display
builds them: the panel's host, filled by a stand-in source of rectangles, over a wallpaper of known
fills, with `[panel.effects]` tables of a TOML text the scene carries (so the surfaces are resolved
by the real rules), the display's `BlurScene` and the real `BlurContext` (`track` and `execute`
before the frame is drawn, as `render_frame` does). Each render is checked against a CPU model (the
reference blur, then the look, then the working state's conversions, then the fills' blend in the
target's encoding, PQ included; tolerance 2/255 in sRGB, 4e-3 in PQ), against the damage
invariants (an idle second render damages nothing and runs no job; a change of the surface's own
content runs no job; a change beneath it damages exactly the change grown by the blur's reach,
clipped to the shape, and runs one job per blurred surface that saw it; a change above the xray line
runs none) and against goldens. The scenes: `effects-bar-xray` (the bar over a two-colour
wallpaper, a window half under it that the xray blur must not show), `effects-popup-real` (a popup
over a window over the wallpaper), `effects-stack` (two blurred cards), `effects-opacity` (a card
at 0.5 over a gradient), `effects-edge` (a card touching the output's corner), `effects-look` (the
default look and a neutral one over colour bars) and `effects-rounded` (24 px corners).

**The golden suites.** `--ui-preview` keeps two suites of goldens, compared after every SDR render:

| Suite | Directory | Scenes | Gate |
|-------|-----------|--------|------|
| `panel` | `tests/golden/panel/` | the panel's scenes, with text and icons (icon rectangles are left out) | the font digest and the cosmic-text version in `manifest.json`, and the default `[decorations]`: a mismatch skips the comparison with one line, and `SKARN_PREVIEW_STRICT=1` makes the skip a failure |
| `effects` | `tests/golden/effects/` | the `effects-*` scenes: rectangles and gradients only, no text and no icon | the fixture version alone: strict everywhere, a missing or stale manifest fails whether or not `SKARN_PREVIEW_STRICT` is set |

A golden is `<scene>-<scale>x.png` cropped to what the scene draws (the effects crop keeps a 16 px
margin of the sharp wallpaper around a blurred card) and passes when no more than 0.2 % of its
pixels differ by more than 2 per channel and none by more than 48. The effects suite has a budget
of **1 MiB** for all its files together (the run checks it; 278 KiB today). To bless after a change
of the scenes or the rendering, run `skarn --ui-preview <dir> --bless` and **look at the PNGs**; a
bless is its own commit. `SKARN_BLESS_SUITE=effects`, `panel` or `all` (the default) limits
`--bless` to one suite, so a machine with other fonts can bless the effects goldens without
rewriting the panel's (the panel's are font-specific): `SKARN_BLESS_SUITE=effects skarn
--ui-preview out --bless`. `--golden-dir <dir>` moves both suites (the effects one to `<dir>/effects`).

The preview draws with **your** `[decorations]`, so it shows the panel as it will look, and every
colour of the panel is a `[decorations]` key. The panel's goldens are those of the default
`[decorations]`: with a theme of your own (colours picked in the settings, say) every scene would
differ, so the panel suite is skipped with one line that says so, and `--bless` refuses to store
your colours as the reference. To compare or bless, run the preview without your config:
`XDG_CONFIG_HOME=$(mktemp -d) skarn --ui-preview out [--bless]`. The effects scenes bring their own
`[decorations]` and are compared whatever yours is.

With validation on (`SKARN_VK_VALIDATION=1` with `VK_KHRONOS_VALIDATION_VALIDATE_SYNC=true` and the
layer's search paths; `e2e/README.md` lists the variables) the log must show "enabling VK_LAYER_KHRONOS_validation" and no "hazard" or
"VUID-". e2e scenarios `K-1` to `K-5` and `K-7` (`e2e/tests/kit.rs`) run the bar, popups and toasts
on a panel session; `K-7` skips without `SKARN_E2E_VALIDATION=1`.

## 13. Writing a component: a checklist

1. Give every widget a `widget_id("<component>/<thing>")` of its own, and every popup or toast an
   anchor of its own.
2. Lay out from `LayoutCx` and your copy of the model only. Measure with `cx.measure`, never
   assume a width. Whole logical pixels.
3. Draw the same elements in every state. Off means transparent, not absent.
4. Animate from `cx.now` with an `AnimState` in a `RefCell`; return the next instant something
   changes by itself from `next_change`, and `WallWants` for anything that shows the time.
5. Never block and never draw a foreign image yourself: store images by `ImageKey`, hand the
   helper's pictures through the image store, and let a slot show its placeholder.
6. Return intents. Do not reach for the compositor, the core or the helper.
7. Secrets: use `SecretEdit` and `secret_entry`; `take()` it into a `Secret` and never copy text.
8. Test with `PanelHarness` by anchor; add a preview scene when the pixels matter and check the
   damage: idle, hover, the minute.
9. A popup, menu or toast gets its kind from `PopupId::kind()` (add the new id there and to
   `PanelKind` and `[panel.effects]` if it needs a table of its own); draw its background from the
   theme's `popup`/`bar` colours, never an opaque literal, so that a user's blur can show; never
   multiply your own alpha by an effects rule's: the host does.
