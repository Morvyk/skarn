//! The capture engine's tests (03 §16.1 "screenshot (state)", §16.2): the policy, limits and
//! deliveries on the CPU; stills, display copies, physical textures, crops, compositions and
//! strip readbacks on the GPU; and whole screenshots on a compositor in this process (the seat
//! harness of `src/input/seat_tests.rs` with a GPU added), through `Skarn::screenshot` and the
//! `screenshot` arm of `run_action`.
//!
//! The GPU tests need a Vulkan device (`cargo test -- --ignored`), as every GPU test does.

use std::{
    cell::RefCell,
    os::fd::OwnedFd,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use rustix::event::{poll, PollFd, PollFlags};
use skarn_ipc::{
    action::{ScreenshotAction, ShotTarget},
    model::{Peer, Rect},
    Action, ClassSet, ErrorCode,
};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{solid::SolidColorRenderElement, texture::TextureRenderElement, Id, Kind},
            utils::CommitCounter,
            Color32F, ExportMem, ImportMem, Renderer,
        },
    },
    utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use super::{
    compose::{self, ExportGrid, GridOutput, Readback},
    freeze::render_scene_into,
    *,
};
use crate::{
    backend::{
        device::Device,
        render_elements::{ColorManaged, PhysicalTexture, SkarnRenderElement},
    },
    capture::{policy::CapturePolicy, scene::CaptureScene},
    color::{math, HdrToSdr, ImageDescription, Luminance, OutputColorState, SdrTransfer, TransferFunction},
    input::seat_tests::Harness,
    ipc::{
        actions::{ActionContext, ActionOrigin, ActionStart},
        ConnId,
    },
    render::{VulkanRenderer, VulkanTexture},
    screenshot::config::PathTemplate,
};

/*
 * The CPU half: who may, how often, what is delivered
 */

fn peer(class: ClientClass) -> Requester {
    Requester::Ipc(IpcPeer {
        connection: 3,
        pid: Some(4711),
        program: Some("grim".into()),
        class,
    })
}

#[test]
fn the_policy_table() {
    use CapturePolicy::{Portal, Unsandboxed};
    let regular = peer(ClientClass::Regular);
    // (requester, interactive, policy) → allowed.
    let rows = [
        (Requester::Bind, false, Unsandboxed, true),
        (Requester::Bind, true, Unsandboxed, true),
        (Requester::Bind, false, Portal, true),
        (Requester::Bind, true, Portal, true),
        (regular.clone(), false, Unsandboxed, true),
        (regular.clone(), true, Unsandboxed, true),
        (regular.clone(), false, Portal, false),
        (regular.clone(), true, Portal, true),
    ];
    for (requester, interactive, policy, allowed) in rows {
        let result = may_screenshot(&requester, interactive, policy);
        assert_eq!(
            result.is_ok(),
            allowed,
            "{requester} interactive={interactive} {policy:?}"
        );
        if let Err(err) = result {
            assert_eq!(err.code, ErrorCode::CaptureDenied);
        }
    }
    // Anything but a regular client is refused, with the editor or without.
    for class in [
        ClientClass::Portal,
        ClientClass::Dialog,
        ClientClass::Sandboxed,
        ClientClass::Denied,
    ] {
        for interactive in [false, true] {
            let err = may_screenshot(&peer(class), interactive, Unsandboxed).unwrap_err();
            assert_eq!(err.code, ErrorCode::CaptureDenied, "{class:?}");
        }
    }
}

#[test]
fn a_connection_takes_two_at_once_then_two_a_second() {
    let start = Instant::now();
    let mut bucket = TokenBucket::new(start);
    assert!(bucket.take(start));
    assert!(bucket.take(start));
    assert!(!bucket.take(start), "the burst is 2");
    assert!(!bucket.take(start + Duration::from_millis(499)));
    assert!(
        bucket.take(start + Duration::from_millis(500)),
        "a token comes back every 500 ms"
    );
    assert!(!bucket.take(start + Duration::from_millis(500)));
    assert!(bucket.take(start + Duration::from_millis(1000)));
    // Idle for long, the bucket is full again, never fuller.
    let later = start + Duration::from_secs(60);
    assert!(bucket.take(later) && bucket.take(later));
    assert!(!bucket.take(later));
}

/// A job in `stage` for `requester`, as `Skarn::screenshot` keeps them.
fn job(requester: Requester, stage: Stage) -> Job {
    Job {
        requester,
        target: TakenTarget::AllOutputs,
        deliveries: Deliveries::default(),
        stage,
        action: FinishAction::Done,
        annotations: Vec::new(),
        cancel: Arc::new(AtomicBool::new(false)),
        reply: None,
        region: Rectangle::default(),
        scale: 1.0,
        width: 1,
        height: 1,
        hdr_content: false,
        taken: SystemTime::now(),
        timer: None,
        clipboard: None,
        hdr: None,
    }
}

#[test]
fn the_limits() {
    let now = Instant::now();
    let mut state = ScreenshotState::new(&ScreenshotConfig::default());
    let ipc = peer(ClientClass::Regular);

    // One interactive screenshot at a time.
    state.interactive = Some(ScreenshotId(1));
    assert_eq!(
        state.admit(&Requester::Bind, true, now).unwrap_err().code,
        ErrorCode::Busy
    );
    assert!(state.admit(&Requester::Bind, false, now).is_ok(), "stills still go");
    state.interactive = None;

    // One in flight per connection, whatever its stage; other connections and binds go on.
    state.jobs.insert(ScreenshotId(2), job(ipc.clone(), Stage::Worker));
    assert_eq!(state.admit(&ipc, false, now).unwrap_err().code, ErrorCode::Busy);
    let other = Requester::Ipc(IpcPeer {
        connection: 4,
        ..match &ipc {
            Requester::Ipc(peer) => peer.clone(),
            Requester::Bind => unreachable!(),
        }
    });
    assert!(state.admit(&other, false, now).is_ok());
    assert!(state.admit(&Requester::Bind, false, now).is_ok());
    state.jobs.clear();

    // Two a second per connection, not for binds or the editor.
    assert!(state.admit(&ipc, false, now).is_ok());
    assert!(state.admit(&ipc, false, now).is_ok(), "a burst of two");
    assert_eq!(state.admit(&ipc, false, now).unwrap_err().code, ErrorCode::RateLimited);
    assert!(state.admit(&ipc, true, now).is_ok(), "the editor is not rate-limited");
    for _ in 0..5 {
        assert!(state.admit(&Requester::Bind, false, now).is_ok());
    }
    assert!(state.admit(&ipc, false, now + TokenBucket::REFILL).is_ok());

    // The worker's queue.
    for id in 10..10 + worker::QUEUE as u64 {
        state.jobs.insert(ScreenshotId(id), job(Requester::Bind, Stage::Worker));
    }
    assert_eq!(
        state.admit(&Requester::Bind, false, now).unwrap_err().code,
        ErrorCode::Busy
    );
}

#[test]
fn deliveries_follow_the_request_or_the_config() {
    let config = ScreenshotConfig {
        save: true,
        clipboard: false,
        notify: true,
        ..ScreenshotConfig::default()
    };
    // A bind, or the IPC without deliveries: `[screenshot]`.
    let bind = resolve_deliveries(None, &config);
    assert_eq!(bind.save, SaveTarget::Template);
    assert!(!bind.clipboard && bind.notify && bind.fd.is_none() && !bind.memory);
    // The IPC's own, as given.
    let own = resolve_deliveries(
        Some(Deliveries {
            save: SaveTarget::Path {
                path: "/tmp/a.png".into(),
                overwrite: true,
            },
            ..Deliveries::default()
        }),
        &config,
    );
    assert!(matches!(own.save, SaveTarget::Path { overwrite: true, .. }));
    assert!(!own.notify);
}

#[test]
fn what_cannot_be_delivered_is_refused() {
    let code = |deliveries: Deliveries| check_deliveries(deliveries).map(|_| ()).map_err(|err| err.code);
    assert_eq!(
        code(Deliveries::default()),
        Err(ErrorCode::InvalidParams),
        "nothing to deliver"
    );
    let notify_only = Deliveries {
        notify: true,
        ..Deliveries::default()
    };
    assert_eq!(code(notify_only), Err(ErrorCode::InvalidParams));
    let path = |path: &str| Deliveries {
        save: SaveTarget::Path {
            path: path.into(),
            overwrite: false,
        },
        ..Deliveries::default()
    };
    assert_eq!(code(path("/tmp/a.png")), Ok(()));
    assert_eq!(code(path("relative.png")), Err(ErrorCode::InvalidParams));
    assert_eq!(
        code(path(&format!("/{}", "a".repeat(MAX_PATH)))),
        Err(ErrorCode::InvalidParams)
    );
    assert_eq!(code(path("/tmp/a\0b.png")), Err(ErrorCode::InvalidParams));
    // The clipboard is a delivery of its own, alone or with more.
    let clipboard = Deliveries {
        clipboard: true,
        ..Deliveries::default()
    };
    assert_eq!(code(clipboard), Ok(()));
    let both = check_deliveries(Deliveries {
        clipboard: true,
        save: SaveTarget::Template,
        ..Deliveries::default()
    })
    .unwrap();
    assert!(both.clipboard && both.save == SaveTarget::Template);
    // Pixels in memory deliver nothing else.
    let memory = check_deliveries(Deliveries {
        memory: true,
        save: SaveTarget::Template,
        notify: true,
        ..Deliveries::default()
    })
    .unwrap();
    assert!(memory.memory && memory.save == SaveTarget::No && !memory.notify);
}

#[test]
fn error_codes_are_kebab_case_on_the_wire() {
    for (code, wire) in [
        (ErrorCode::CaptureDenied, "capture-denied"),
        (ErrorCode::RateLimited, "rate-limited"),
        (ErrorCode::SessionInactive, "session-inactive"),
        (ErrorCode::NoSuchOutput, "no-such-output"),
        (ErrorCode::NoSuchWindow, "no-such-window"),
        (ErrorCode::InvalidRegion, "invalid-region"),
        (ErrorCode::OutputsChanged, "outputs-changed"),
        (ErrorCode::RenderFailed, "render-failed"),
        (ErrorCode::FdWriteFailed, "fd-write-failed"),
        (ErrorCode::Locked, "locked"),
    ] {
        let error = action_reply(Err(ScreenshotError::new(code, "no"))).unwrap_err();
        assert_eq!(serde_json::to_value(&error).unwrap()["code"], wire);
    }
}

#[test]
fn bind_actions_become_requests() {
    let config = ScreenshotConfig {
        save: true,
        clipboard: true,
        notify: false,
        ..ScreenshotConfig::default()
    };
    let parse = |toml: &str| -> ScreenshotAction {
        match toml.parse::<Action>().unwrap() {
            Action::Screenshot(spec) => spec,
            other => panic!("{other:?}"),
        }
    };
    let request = |toml: &str| request_from_action(&parse(toml), &config, Requester::Bind);
    let cases = [
        (
            r#""screenshot""#,
            ScreenshotTarget::Interactive(InteractiveStart::Region),
        ),
        (
            r#"{"screenshot": "interactive"}"#,
            ScreenshotTarget::Interactive(InteractiveStart::Region),
        ),
        (r#"{"screenshot": "focused-output"}"#, ScreenshotTarget::FocusedOutput),
        (r#"{"screenshot": "focused-window"}"#, ScreenshotTarget::FocusedWindow),
        (r#"{"screenshot": "all-outputs"}"#, ScreenshotTarget::AllOutputs),
        (
            r#"{"screenshot": {"target": {"output": "DP-1"}}}"#,
            ScreenshotTarget::Output("DP-1".into()),
        ),
        (
            r#"{"screenshot": {"target": "focused-output", "edit": true}}"#,
            ScreenshotTarget::Interactive(InteractiveStart::Output),
        ),
        (
            r#"{"screenshot": {"target": "focused-window", "edit": true}}"#,
            ScreenshotTarget::Interactive(InteractiveStart::Window),
        ),
        (
            r#"{"screenshot": {"target": {"region": {"x": 1, "y": 2, "width": 3, "height": 4}}}}"#,
            ScreenshotTarget::Region(Rectangle::new((1, 2).into(), (3, 4).into())),
        ),
    ];
    for (toml, target) in cases {
        let request = request(toml);
        assert_eq!(request.target, target, "{toml}");
        let deliveries = request.deliveries.expect("an action always says");
        assert_eq!(deliveries.save, SaveTarget::Template, "{toml}");
        assert!(deliveries.clipboard && !deliveries.notify, "{toml}");
        assert_eq!(request.requester, Requester::Bind);
        assert!(!request.frame && request.hide_pid.is_none());
    }
    // The table's booleans override `[screenshot]` key by key.
    let request =
        request(r#"{"screenshot": {"target": "all-outputs", "save": false, "notify": true, "cursor": true}}"#);
    let deliveries = request.deliveries.unwrap();
    assert_eq!(deliveries.save, SaveTarget::No);
    assert!(deliveries.clipboard && deliveries.notify);
    assert_eq!(request.cursor, Some(true));
    assert_eq!(request.freeze, None);
}

#[test]
fn the_action_reply_carries_the_screenshot() {
    let done = ScreenshotDone {
        id: ScreenshotId(5),
        requester: Requester::Bind,
        target: TakenTarget::Output("DP-1".into()),
        time_ms: 12,
        action: FinishAction::Done,
        width: 3840,
        height: 2160,
        scale: 1.5,
        region: Rectangle::new((0.0, 0.0).into(), (2560.0, 1440.0).into()),
        path: None,
        hdr_path: None,
        bytes: 100,
        clipboard: None,
        text: None,
        hdr_content: false,
        pixels: None,
    };
    let reply = action_reply(Ok(done.clone())).unwrap();
    assert_eq!(reply.screenshot, Some(done.info()));
    let json = serde_json::to_value(&reply).unwrap();
    assert_eq!(json["screenshot"]["target"], serde_json::json!({"output": "DP-1"}));
    assert_eq!(json.as_object().unwrap().len(), 1, "nothing but the screenshot: {json}");
}

/*
 * The GPU half (03 §16.2)
 */

fn renderer() -> VulkanRenderer {
    let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
    renderer.set_output_color(OutputColorState::SDR);
    renderer
}

/// `texture` read back whole as `fourcc`.
fn read(renderer: &mut VulkanRenderer, texture: &VulkanTexture, fourcc: Fourcc) -> Vec<u8> {
    let size = smithay::backend::renderer::Texture::size(texture);
    let mapping = renderer
        .copy_texture(texture, Rectangle::from_size(size), fourcc)
        .expect("a readback");
    renderer.map_texture(&mapping).expect("mapped").to_vec()
}

/// An RGBA8 (`Abgr8888`) texture of `size` with `pixel(x, y)` in each pixel.
fn rgba_texture(
    renderer: &mut VulkanRenderer,
    (w, h): (i32, i32),
    pixel: impl Fn(i32, i32) -> [u8; 4],
) -> (VulkanTexture, Vec<u8>) {
    let mut bytes = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h {
        for x in 0..w {
            bytes.extend_from_slice(&pixel(x, y));
        }
    }
    let texture = renderer
        .import_memory(&bytes, Fourcc::Abgr8888, (w, h).into(), false)
        .expect("an uploaded texture");
    (texture, bytes)
}

/// `texture` on the physical rectangle `rect`, its pixels tagged `source`, for a target in
/// `state`.
fn physical(
    renderer: &VulkanRenderer,
    texture: &VulkanTexture,
    rect: Rectangle<i32, Physical>,
    source: ImageDescription,
    state: &OutputColorState,
) -> SkarnRenderElement {
    let element = PhysicalTexture::new(Id::new(), renderer.context_id(), texture.clone(), rect, true);
    SkarnRenderElement::Physical(ColorManaged::new(element, source, state))
}

/// A half-float (binary16) with `value`'s bits, rounded to nearest; subnormals flush to zero,
/// which the tests' values never are.
fn to_f16(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exponent = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    if exponent <= 0 {
        return sign;
    }
    let mantissa = bits & 0x7f_ffff;
    let mut half = (u32::from(sign) | ((exponent as u32) << 10) | (mantissa >> 13)) as u16;
    if mantissa & 0x1000 != 0 {
        half += 1;
    }
    half
}

fn from_f16(half: u16) -> f32 {
    let exponent = i32::from((half >> 10) & 0x1f);
    let mantissa = f32::from(half & 0x3ff);
    let value = if exponent == 0 {
        mantissa * 2f32.powi(-24)
    } else {
        (1.0 + mantissa / 1024.0) * 2f32.powi(exponent - 15)
    };
    if half & 0x8000 != 0 {
        -value
    } else {
        value
    }
}

/// An `Abgr16161616f` texture of `size` from `texels` (row by row); returns it and its bits.
fn f16_texture(
    renderer: &mut VulkanRenderer,
    (w, h): (i32, i32),
    texels: &[[f32; 4]],
) -> (VulkanTexture, Vec<[u16; 4]>) {
    let bits: Vec<[u16; 4]> = texels.iter().map(|texel| texel.map(to_f16)).collect();
    let bytes: Vec<u8> = bits.iter().flatten().flat_map(|half| half.to_le_bytes()).collect();
    let texture = renderer
        .import_memory(&bytes, Fourcc::Abgr16161616f, (w, h).into(), false)
        .expect("an uploaded FP16 texture");
    (texture, bits)
}

fn f16_bits(bytes: &[u8]) -> Vec<[u16; 4]> {
    bytes
        .chunks_exact(8)
        .map(|px| {
            let half = |i: usize| u16::from_le_bytes([px[2 * i], px[2 * i + 1]]);
            [half(0), half(1), half(2), half(3)]
        })
        .collect()
}

/// A scene of `elements` (front to back) over `clear`, drawn whole at `scale` into `fourcc`.
fn still(
    renderer: &mut VulkanRenderer,
    elements: Vec<SkarnRenderElement>,
    clear: Color32F,
    fourcc: Fourcc,
    size: (i32, i32),
    scale: f64,
) -> VulkanTexture {
    let scene = CaptureScene::for_test(elements, clear);
    let (texture, sync) =
        render_scene_into(renderer, &scene, false, fourcc, size.into(), Scale::from(scale)).expect("a still");
    sync.wait().expect("the still is drawn");
    texture
}

/// Reads `rect` of `texture` back through [`Readback`], waiting for each strip's fence as the
/// event loop would.
fn read_in_strips(
    renderer: &mut VulkanRenderer,
    texture: &VulkanTexture,
    rect: Rectangle<i32, smithay::utils::Buffer>,
) -> png::RgbaImage {
    let (mut readback, fences) = Readback::start(renderer, texture.clone(), rect, true).expect("a readback");
    for (index, fence) in fences {
        if let Some(fence) = fence {
            let fence: OwnedFd = fence;
            let mut fds = [PollFd::new(&fence, PollFlags::IN)];
            poll(&mut fds, None).expect("the fence signals");
        }
        readback.strip_ready(renderer, index).expect("the strip is copied");
    }
    assert!(readback.is_complete());
    readback.into_image()
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn still_is_the_capture() {
    let mut renderer = renderer();
    let sdr = OutputColorState::SDR;
    // Colours of whole 8-bit steps, so every encoding holds them within its own step.
    let solid = |rect: Rectangle<i32, Physical>, [r, g, b]: [u8; 3]| {
        let color = Color32F::new(f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0, 1.0);
        let element = SolidColorRenderElement::new(Id::new(), rect, CommitCounter::default(), color, Kind::Unspecified);
        SkarnRenderElement::Solid(ColorManaged::new(element, ImageDescription::SDR_SRGB, &sdr))
    };
    let colors = [[255, 0, 0], [0, 255, 0], [51, 102, 204], [17, 34, 238]];
    let elements = || {
        colors
            .iter()
            .enumerate()
            .map(|(i, color)| solid(Rectangle::new((8 * i as i32, 0).into(), (8, 16).into()), *color))
            .collect::<Vec<_>>()
    };
    let clear = Color32F::new(0.2, 0.4, 0.6, 1.0);
    let expected = |x: usize| -> [u8; 3] { colors.get(x / 8).copied().unwrap_or([51, 102, 153]) };

    let texture = still(&mut renderer, elements(), clear, Fourcc::Abgr8888, (40, 16), 1.0);
    let bytes = read(&mut renderer, &texture, Fourcc::Abgr8888);
    for (i, px) in bytes.chunks_exact(4).enumerate() {
        let [r, g, b] = expected(i % 40);
        assert_eq!(px, [r, g, b, 255], "8-bit pixel {i}");
    }

    // The same scene as 10-bit and FP16 views keeps the passthrough values.
    if renderer.offscreen_formats().contains(&Fourcc::Abgr2101010) {
        let texture = still(&mut renderer, elements(), clear, Fourcc::Abgr2101010, (40, 16), 1.0);
        let bytes = read(&mut renderer, &texture, Fourcc::Abgr2101010);
        for (i, px) in bytes.chunks_exact(4).enumerate() {
            let word = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
            let got = [word & 0x3ff, (word >> 10) & 0x3ff, (word >> 20) & 0x3ff];
            let want = expected(i % 40).map(|v| (f64::from(v) / 255.0 * 1023.0).round() as u32);
            for (got, want) in got.iter().zip(want) {
                assert!(got.abs_diff(want) <= 1, "10-bit pixel {i}: {got} vs {want}");
            }
        }
    }
    let texture = still(&mut renderer, elements(), clear, Fourcc::Abgr16161616f, (40, 16), 1.0);
    let bytes = read(&mut renderer, &texture, Fourcc::Abgr16161616f);
    for (i, px) in f16_bits(&bytes).iter().enumerate() {
        let want = expected(i % 40).map(|v| f32::from(v) / 255.0);
        for (got, want) in px.iter().zip(want) {
            assert!(
                (from_f16(*got) - want).abs() <= 1e-3,
                "FP16 pixel {i}: {} vs {want}",
                from_f16(*got)
            );
        }
    }
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn display_copy_is_exact() {
    let mut renderer = renderer();
    let hdr = OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22);
    // PQ codes up to far above reference white (0.58 is 203 cd/m²).
    let texels: Vec<[f32; 4]> = (0..256)
        .map(|i| {
            let v = 0.2 + 0.7 * (i as f32 / 255.0);
            [v, v * 0.9, v * 0.8, 1.0]
        })
        .collect();
    let (source, bits) = f16_texture(&mut renderer, (32, 8), &texels);
    renderer.set_output_color(hdr);
    let rect = Rectangle::from_size((32, 8).into());
    let element = physical(&renderer, &source, rect, hdr.description, &hdr);
    let view = still(
        &mut renderer,
        vec![element],
        Color32F::BLACK,
        Fourcc::Abgr16161616f,
        (32, 8),
        1.0,
    );
    assert_eq!(
        f16_bits(&read(&mut renderer, &view, Fourcc::Abgr16161616f)),
        bits,
        "the display copy keeps its bits"
    );
    // Shown as the frozen screen: a physical texture into the output's own encoding.
    let element = physical(&renderer, &view, rect, hdr.description, &hdr);
    let screen = still(
        &mut renderer,
        vec![element],
        Color32F::BLACK,
        Fourcc::Abgr16161616f,
        (32, 8),
        1.0,
    );
    assert_eq!(
        f16_bits(&read(&mut renderer, &screen, Fourcc::Abgr16161616f)),
        bits,
        "the frozen screen is the screen"
    );
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn physical_texture_one_to_one_at_1_5() {
    let mut renderer = renderer();
    let sdr = OutputColorState::SDR;
    let size = (2560, 1440);
    let (texture, bytes) = rgba_texture(&mut renderer, size, |x, y| {
        let on = (x + y) % 2 == 0;
        [if on { 255 } else { 0 }, (x % 256) as u8, (y % 256) as u8, 255]
    });
    let rect = Rectangle::from_size(size.into());
    let element = physical(&renderer, &texture, rect, ImageDescription::SDR_SRGB, &sdr);
    let drawn = still(
        &mut renderer,
        vec![element],
        Color32F::BLACK,
        Fourcc::Abgr8888,
        size,
        1.5,
    );
    assert!(
        read(&mut renderer, &drawn, Fourcc::Abgr8888) == bytes,
        "every pixel lands 1:1 at 1.5"
    );

    // A texture element can only be 1707 logical pixels wide here, 2561 physical ones: not 1:1.
    let element = TextureRenderElement::from_static_texture(
        Id::new(),
        renderer.context_id(),
        (0.0, 0.0),
        texture.clone(),
        1,
        Transform::Normal,
        None,
        None,
        Some(Size::<i32, Logical>::from((1707, 960))),
        None,
        Kind::Unspecified,
    );
    let element = SkarnRenderElement::Thumbnail(ColorManaged::new(element, ImageDescription::SDR_SRGB, &sdr));
    let drawn = still(
        &mut renderer,
        vec![element],
        Color32F::BLACK,
        Fourcc::Abgr8888,
        size,
        1.5,
    );
    assert!(
        read(&mut renderer, &drawn, Fourcc::Abgr8888) != bytes,
        "a logical size cannot say 2560 px at 1.5"
    );
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn crop_and_compose() {
    let mut renderer = renderer();
    let sdr = OutputColorState::SDR;
    // Two outputs as in 03 §4.3, smaller: A at 1.5 (400 × 300 logical, 600 × 450 px) and B at
    // 1.0 right of it (200 × 150).
    let outputs = [
        GridOutput {
            area: Rectangle::new((0, 0).into(), (400, 300).into()),
            scale: 1.5,
        },
        GridOutput {
            area: Rectangle::new((400, 0).into(), (200, 150).into()),
            scale: 1.0,
        },
    ];
    let pattern = |x: i32, y: i32| [(x % 256) as u8, (y % 256) as u8, ((x * 7 + y * 3) % 256) as u8, 255];
    let (a, _) = rgba_texture(&mut renderer, (600, 450), pattern);
    let (b, _) = rgba_texture(&mut renderer, (200, 150), |x, y| [x as u8, y as u8, 128, 255]);
    // As stills are: offscreen textures drawn from a scene.
    let a = {
        let element = physical(
            &renderer,
            &a,
            Rectangle::from_size((600, 450).into()),
            ImageDescription::SDR_SRGB,
            &sdr,
        );
        still(
            &mut renderer,
            vec![element],
            Color32F::BLACK,
            Fourcc::Abgr8888,
            (600, 450),
            1.5,
        )
    };
    let b = {
        let element = physical(
            &renderer,
            &b,
            Rectangle::from_size((200, 150).into()),
            ImageDescription::SDR_SRGB,
            &sdr,
        );
        still(
            &mut renderer,
            vec![element],
            Color32F::BLACK,
            Fourcc::Abgr8888,
            (200, 150),
            1.0,
        )
    };

    let region = Rectangle::new((350.0, 20.0).into(), (100.0, 80.0).into());
    let grid: ExportGrid = compose::export_grid(region, &outputs, 16384).unwrap();
    assert_eq!(
        (grid.anchor, grid.left, grid.top, grid.size),
        (0, 525, 30, (150, 120).into())
    );
    let (composed, sync) = compose::compose(&mut renderer, &grid, &outputs, &[(0, &a), (1, &b)]).unwrap();
    sync.wait().unwrap();
    let image = read_in_strips(&mut renderer, &composed, Rectangle::from_size((150, 120).into()));
    let at = |x: i32, y: i32| {
        let i = (y as usize * 150 + x as usize) * 4;
        [
            image.pixels[i],
            image.pixels[i + 1],
            image.pixels[i + 2],
            image.pixels[i + 3],
        ]
    };
    // A's part (x < 75) is its still's pixels, bit-exact.
    for y in 0..120 {
        for x in 0..75 {
            assert_eq!(at(x, y), pattern(525 + x, 30 + y), "the anchor's pixel ({x}, {y})");
        }
    }
    // B's part is B scaled 1.5× (linear), within the sampler's tolerance.
    for y in 1..119 {
        for x in 76..149 {
            let bx = (f64::from(x - 75) + 0.5) / 1.5 - 0.5;
            let by = (f64::from(y + 30) + 0.5) / 1.5 - 0.5;
            let [r, g, blue, alpha] = at(x, y);
            assert!((f64::from(r) - bx).abs() <= 1.5, "B's red at ({x}, {y}): {r} vs {bx}");
            assert!((f64::from(g) - by).abs() <= 1.5, "B's green at ({x}, {y}): {g} vs {by}");
            assert_eq!((blue, alpha), (128, 255));
        }
    }

    // A region inside A alone is cropped from its still: in strips, as one copy.
    let crop = Rectangle::new((150, 150).into(), (100, 80).into());
    let strips = read_in_strips(&mut renderer, &a, crop);
    let mapping = renderer.copy_texture(&a, crop, Fourcc::Abgr8888).unwrap();
    assert_eq!(strips.pixels, renderer.map_texture(&mapping).unwrap());
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn readback_strips() {
    let mut renderer = renderer();
    let size = (3840, 2160);
    let (texture, bytes) = rgba_texture(&mut renderer, size, |x, y| {
        [(x % 251) as u8, (y % 241) as u8, ((x ^ y) % 256) as u8, 255]
    });
    let whole = Rectangle::from_size(size.into());
    let (readback, fences) = Readback::start(&mut renderer, texture.clone(), whole, true).unwrap();
    assert_eq!(fences.len(), 4, "546 rows per 8 MiB strip");
    drop(readback);
    let image = read_in_strips(&mut renderer, &texture, whole);
    assert!(image.pixels == bytes, "the strips land on their rows");
    assert_eq!(image.pixels, read(&mut renderer, &texture, Fourcc::Abgr8888));
}

/// The still states of the tone tests: the roll-off at its defaults with the user's display peak,
/// and the clip.
fn tone_states() -> (OutputColorState, OutputColorState) {
    let rolloff = OutputColorState {
        hdr_to_sdr: HdrToSdr::Rolloff {
            knee: 0.9,
            peak_cap: 1015.0,
        },
        ..OutputColorState::SDR
    };
    (rolloff, OutputColorState::SDR)
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn tone_mapped_still() {
    let mut renderer = renderer();
    let mut source = ImageDescription::HDR_PQ_BT2020;
    source.max_cll = Some(1000.0);
    let texels: Vec<[f32; 4]> = (0..1024).map(|i| i as f32 / 1023.0).map(|v| [v, v, v, 1.0]).collect();
    let (texture, bits) = f16_texture(&mut renderer, (64, 16), &texels);
    let sampled: Vec<[f32; 4]> = bits.iter().map(|texel| texel.map(from_f16)).collect();
    let (rolloff, clip) = tone_states();
    let mut draw = |state: OutputColorState| {
        renderer.set_output_color(state);
        let element = physical(
            &renderer,
            &texture,
            Rectangle::from_size((64, 16).into()),
            source,
            &OutputColorState::SDR,
        );
        let drawn = still(
            &mut renderer,
            vec![element],
            Color32F::BLACK,
            Fourcc::Abgr8888,
            (64, 16),
            1.0,
        );
        read(&mut renderer, &drawn, Fourcc::Abgr8888)
    };
    let toned = draw(rolloff);
    let clipped = draw(clip);
    let conversion = math::conversion(&source, &rolloff);
    let tone = conversion.tone.expect("a PQ source is rolled off");
    let quantised =
        |rgba: [f32; 4]| math::convert_pixel(&conversion, rgba).map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8);
    let mut below = 0;
    for (i, texel) in sampled.iter().enumerate() {
        let got = &toned[i * 4..i * 4 + 4];
        let want = quantised(*texel);
        let diff = got.iter().zip(want).map(|(a, b)| a.abs_diff(b)).max().unwrap();
        assert!(diff <= 1, "texel {i}: {got:?} vs {want:?}");
        let rgb = math::decode_rgb(conversion.src_tf, conversion.src_power, [texel[0], texel[1], texel[2]]);
        let m = rgb.iter().fold(0.0f32, |m, v| m.max(*v)) * conversion.src_scale;
        if m < 0.99 * tone.knee * tone.lref {
            below += 1;
            assert_eq!(
                got,
                &clipped[i * 4..i * 4 + 4],
                "below the knee texel {i} is the clip's"
            );
        }
    }
    assert!(below > 100, "{below} texels below the knee");
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn sdr_still_equals_capture() {
    let mut renderer = renderer();
    let described = |transfer, luminance| ImageDescription {
        transfer,
        luminance,
        ..ImageDescription::SDR_SRGB
    };
    let sources = [
        ImageDescription::SDR_SRGB,
        described(TransferFunction::Gamma22, Luminance::SDR),
        described(TransferFunction::Bt1886, Luminance::BT1886),
    ];
    let (texture, _) = rgba_texture(&mut renderer, (64, 64), |x, y| {
        [(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8, 255]
    });
    let (rolloff, clip) = tone_states();
    let mut draw = |state: OutputColorState| {
        renderer.set_output_color(state);
        let elements = sources
            .iter()
            .enumerate()
            .map(|(i, source)| {
                let rect = Rectangle::new((64 * i as i32, 0).into(), (64, 64).into());
                physical(&renderer, &texture, rect, *source, &OutputColorState::SDR)
            })
            .collect();
        let drawn = still(
            &mut renderer,
            elements,
            Color32F::BLACK,
            Fourcc::Abgr8888,
            (192, 64),
            1.0,
        );
        read(&mut renderer, &drawn, Fourcc::Abgr8888)
    };
    let still_bytes = draw(rolloff);
    let capture_bytes = draw(clip);
    assert!(
        still_bytes == capture_bytes,
        "SDR surfaces are bit-exact in a roll-off still"
    );
}

/*
 * Whole screenshots on a compositor in this process
 */

/// The seat harness with a GPU to render on and an output `A` of 640 × 480; `None` (and why,
/// printed) without a render node.
fn compositor() -> Option<Harness> {
    let mut harness = Harness::new()?;
    let node = harness.state.backend.primary_node;
    let device = Device {
        node,
        render_node: node,
        surfaces: Default::default(),
        kms: None,
        renderer: renderer(),
        dmabuf_formats: Default::default(),
    };
    harness.state.backend.devices.insert(node, device);
    harness.add_output("A", (640, 480), (0, 0));
    Some(harness)
}

/// A private directory for the files screenshots write.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join(format!("skarn-shot-tests-{}", std::process::id()))
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

type Outcome = Rc<RefCell<Option<Result<ScreenshotDone, ScreenshotError>>>>;

/// A reply that writes down what it got.
fn recorder() -> (Outcome, ScreenshotReply) {
    let outcome: Outcome = Rc::default();
    let written = outcome.clone();
    (outcome, Box::new(move |_, result| *written.borrow_mut() = Some(result)))
}

/// Runs the loop until `done` or 10 s.
fn run_until(harness: &mut Harness, mut done: impl FnMut(&Harness) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(harness) {
        assert!(Instant::now() < deadline, "the screenshot never finished");
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .expect("the loop dispatches");
    }
}

/// Takes `request` and waits for its reply.
fn take(harness: &mut Harness, request: ScreenshotRequest) -> Result<ScreenshotDone, ScreenshotError> {
    let (outcome, reply) = recorder();
    harness.state.screenshot(request, Some(reply))?;
    run_until(harness, |_| outcome.borrow().is_some());
    let result = outcome.borrow_mut().take().unwrap();
    result
}

fn memory(target: ScreenshotTarget, requester: Requester) -> ScreenshotRequest {
    ScreenshotRequest {
        deliveries: Some(Deliveries {
            memory: true,
            ..Deliveries::default()
        }),
        ..ScreenshotRequest::new(target, requester)
    }
}

/// The only window's client area.
fn client_area(harness: &Harness) -> Rectangle<i32, Logical> {
    let window = harness.state.space.elements().next().expect("a window");
    harness.state.space.element_geometry(window).expect("mapped")
}

const RED: [u8; 4] = [0, 0, 255, 255];

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn memory_returns_the_pixels_of_a_small_region() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let mut app = harness.connect();
    let _window = app.window_filled(&mut harness, 200, 150, RED);
    let area = client_area(&harness);
    let inside = Rectangle::new(area.loc + Point::from((10, 10)), (16, 8).into());
    let done = take(&mut harness, memory(ScreenshotTarget::Region(inside), Requester::Bind)).unwrap();
    assert_eq!((done.width, done.height, done.scale), (16, 8, 1.0));
    assert_eq!(done.target, TakenTarget::Region(inside));
    let pixels = done.pixels.as_ref().expect("the pixels");
    assert_eq!(pixels.len(), 16 * 8 * 4);
    assert!(
        pixels.chunks_exact(4).all(|px| px == [255, 0, 0, 255]),
        "the window's red"
    );
    assert_eq!(done.bytes, 0);
    assert_eq!(done.path, None);

    // Larger than 64 × 64 is refused at once.
    let large = Rectangle::new(area.loc, (65, 10).into());
    let err = harness
        .state
        .screenshot(memory(ScreenshotTarget::Region(large), Requester::Bind), None)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidRegion);
    // So is a region on no output.
    let off = Rectangle::new((5000, 5000).into(), (10, 10).into());
    let err = harness
        .state
        .screenshot(memory(ScreenshotTarget::Region(off), Requester::Bind), None)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidRegion);
    assert!(harness.state.screenshot.jobs.is_empty());
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn hide_pid_leaves_out_the_callers_window() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let mut app = harness.connect();
    let _window = app.window_filled(&mut harness, 200, 150, RED);
    let area = client_area(&harness);
    let inside = Rectangle::new(area.loc + Point::from((20, 20)), (8, 8).into());
    let red = |done: &ScreenshotDone| {
        done.pixels
            .as_ref()
            .unwrap()
            .chunks_exact(4)
            .all(|px| px == [255, 0, 0, 255])
    };

    let shown = take(&mut harness, memory(ScreenshotTarget::Region(inside), Requester::Bind)).unwrap();
    assert!(red(&shown));
    // The test's client is this process: its window goes, the background shows.
    let mut request = memory(ScreenshotTarget::Region(inside), Requester::Bind);
    request.hide_pid = Some(std::process::id() as i32);
    let hidden = take(&mut harness, request).unwrap();
    let pixels = hidden.pixels.unwrap();
    assert!(
        pixels
            .chunks_exact(4)
            .all(|px| px == &pixels[..4] && px != [255, 0, 0, 255]),
        "{:?}",
        &pixels[..4]
    );
    // Another pid hides nothing.
    let mut request = memory(ScreenshotTarget::Region(inside), Requester::Bind);
    request.hide_pid = Some(1);
    assert!(red(&take(&mut harness, request).unwrap()));
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn a_window_with_its_frame_is_the_frame_size() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let mut app = harness.connect();
    let _window = app.window_filled(&mut harness, 200, 150, RED);
    harness.state.capture_refresh();
    let id = harness
        .state
        .capture
        .toplevels()
        .next()
        .expect("listed")
        .identifier
        .to_string();
    let window = harness.state.space.elements().next().unwrap().clone();
    let (frame, _) =
        crate::backend::render_elements::decoration_frame(&harness.state.decorations, &harness.state.space, &window)
            .expect("Skarn decorates the window");
    assert!(frame.size.w > 200 && frame.size.h > 150, "{frame:?}");
    let dir = scratch("frame");

    let save = |name: &str| Deliveries {
        save: SaveTarget::Path {
            path: dir.join(name),
            overwrite: false,
        },
        ..Deliveries::default()
    };
    let mut request = ScreenshotRequest::new(ScreenshotTarget::Window(id.clone()), Requester::Bind);
    request.deliveries = Some(save("client.png"));
    let client = take(&mut harness, request).unwrap();
    assert_eq!((client.width, client.height), (200, 150), "the client area");
    assert_eq!(client.target, TakenTarget::Window(id.clone()));
    assert!(client.bytes > 0 && dir.join("client.png").is_file());

    let mut request = ScreenshotRequest::new(ScreenshotTarget::FocusedWindow, Requester::Bind);
    request.deliveries = Some(save("frame.png"));
    request.frame = true;
    let framed = take(&mut harness, request).unwrap();
    assert_eq!(
        (framed.width, framed.height),
        (frame.size.w as u32, frame.size.h as u32),
        "the frame"
    );
    assert_eq!(framed.region, frame.to_f64());
    let decoded = ::png::Decoder::new(std::io::BufReader::new(
        std::fs::File::open(dir.join("frame.png")).unwrap(),
    ))
    .read_info()
    .unwrap();
    assert_eq!(decoded.info().width, frame.size.w as u32);

    // The frame goes only with a window.
    let mut request = ScreenshotRequest::new(ScreenshotTarget::AllOutputs, Requester::Bind);
    request.deliveries = Some(save("no.png"));
    request.frame = true;
    assert_eq!(
        harness.state.screenshot(request, None).unwrap_err().code,
        ErrorCode::InvalidParams
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn the_arm_answers_pending_and_completes_with_the_screenshot() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let dir = scratch("arm");
    let config = ScreenshotConfig {
        path: PathTemplate::try_from(format!("{}/shot.png", dir.display())).unwrap(),
        clipboard: false,
        notify: false,
        ..ScreenshotConfig::default()
    };
    harness.state.screenshot.apply_config(&config);
    let spec = ScreenshotAction {
        target: ShotTarget::Region(Rect {
            x: 10,
            y: 10,
            width: 100,
            height: 50,
        }),
        ..ScreenshotAction::default()
    };
    let ipc = ActionContext {
        origin: ActionOrigin::Ipc {
            conn: ConnId(77),
            peer: Peer {
                pid: Some(4711),
                program: Some("test".into()),
            },
        },
        allowed: ClassSet::ALL,
    };
    let ActionStart::Pending(job) = harness.state.run_action(&Action::Screenshot(spec.clone()), &ipc) else {
        panic!("an IPC screenshot answers later");
    };
    assert!(harness.state.ipc.jobs.contains_key(&job));
    run_until(&mut harness, |harness| harness.state.screenshot.jobs.is_empty());
    // Completed before the server bound it to its request: the reply waits there.
    let waiting = format!(
        "{:?}",
        harness.state.ipc.jobs.get(&job).expect("the job waits for its request")
    );
    for field in ["screenshot", "shot.png", "\"width\": Number(100)", "4711"] {
        assert!(waiting.contains(field), "{field} in {waiting}");
    }
    assert!(dir.join("shot.png").is_file());

    // A second IPC screenshot from the same connection goes; a third within the second is
    // rate-limited, and answers at once.
    let start = harness.state.run_action(&Action::Screenshot(spec.clone()), &ipc);
    assert!(matches!(start, ActionStart::Pending(_)), "{start:?}");
    run_until(&mut harness, |harness| harness.state.screenshot.jobs.is_empty());
    let start = harness.state.run_action(&Action::Screenshot(spec.clone()), &ipc);
    let ActionStart::Done(Err(err)) = start else {
        panic!("{start:?}");
    };
    assert_eq!(err.code, ErrorCode::RateLimited);

    // A bind answers at once and saves.
    let start = harness
        .state
        .run_action(&Action::Screenshot(spec), &ActionContext::bind());
    assert_eq!(start, ActionStart::Done(Ok(skarn_ipc::ActionReply::default())));
    run_until(&mut harness, |harness| harness.state.screenshot.jobs.is_empty());
    assert!(dir.join("shot-3.png").is_file(), "the template never overwrites");

    // The editor (S1.SHOT.7) answers when the user is done with it; the connection closing
    // cancels it and closes it.
    let editor = ScreenshotAction::default();
    let start = harness.state.run_action(&Action::Screenshot(editor), &ipc);
    assert!(matches!(start, ActionStart::Pending(_)), "{start:?}");
    assert!(harness.state.screenshot_interactive().is_some());
    assert!(harness.state.ui.is_modal(), "the editor shows");
    harness.state.screenshot_connection_closed(77);
    harness.state.ui_apply();
    assert_eq!(harness.state.screenshot_interactive(), None);
    assert!(harness.state.screenshot.jobs.is_empty());
    assert!(!harness.state.ui.is_modal(), "the editor closed");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn outputs_and_all_outputs() {
    let Some(mut harness) = compositor() else {
        return;
    };
    harness.add_output("B", (320, 240), (640, 0));
    let dir = scratch("outputs");
    let save = |name: &str| {
        Some(Deliveries {
            save: SaveTarget::Path {
                path: dir.join(name),
                overwrite: true,
            },
            ..Deliveries::default()
        })
    };
    let mut request = ScreenshotRequest::new(ScreenshotTarget::Output("B".into()), Requester::Bind);
    request.deliveries = save("b.png");
    let b = take(&mut harness, request).unwrap();
    assert_eq!((b.width, b.height), (320, 240));
    assert_eq!(b.target, TakenTarget::Output("B".into()));
    assert_eq!(b.region, Rectangle::new((640.0, 0.0).into(), (320.0, 240.0).into()));

    let mut request = ScreenshotRequest::new(ScreenshotTarget::AllOutputs, Requester::Bind);
    request.deliveries = save("all.png");
    let all = take(&mut harness, request).unwrap();
    assert_eq!((all.width, all.height), (960, 480), "the bounding box, black between");
    assert_eq!(all.target, TakenTarget::AllOutputs);

    let request = ScreenshotRequest::new(ScreenshotTarget::Output("C".into()), Requester::Bind);
    let err = harness.state.screenshot(request, None).unwrap_err();
    assert_eq!(err.code, ErrorCode::NoSuchOutput);
    let request = ScreenshotRequest::new(ScreenshotTarget::Window("nope".into()), Requester::Bind);
    assert_eq!(
        harness.state.screenshot(request, None).unwrap_err().code,
        ErrorCode::NoSuchWindow
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn a_closed_connection_cancels_its_screenshot() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let requester = peer(ClientClass::Regular);
    let (outcome, reply) = recorder();
    let request = memory(
        ScreenshotTarget::Region(Rectangle::new((0, 0).into(), (8, 8).into())),
        requester,
    );
    let id = harness.state.screenshot(request, Some(reply)).unwrap();
    if harness.state.screenshot.jobs.contains_key(&id) {
        harness.state.on_ipc_connection_closed(ConnId(3));
        let result = outcome.borrow_mut().take().expect("answered at once");
        assert_eq!(result.unwrap_err().code, ErrorCode::Cancelled);
        assert!(harness.state.screenshot.jobs.is_empty());
    }
}

/*
 * The clipboard (03 §9.3, §11)
 */

/// Screenshot `id` waiting on the worker for `requester`, wanting the clipboard as `clipboard`
/// says, finished with `action`; its reply is recorded.
fn worker_job(harness: &mut Harness, id: u64, clipboard: bool, action: FinishAction) -> (ScreenshotId, Outcome) {
    let (outcome, reply) = recorder();
    let id = ScreenshotId(id);
    let mut job = job(Requester::Bind, Stage::Worker);
    job.deliveries = Deliveries {
        clipboard,
        save: SaveTarget::Template,
        ..Deliveries::default()
    };
    job.action = action;
    job.reply = Some(reply);
    harness.state.screenshot.jobs.insert(id, job);
    (id, outcome)
}

/// The bytes Skarn's own clipboard selection offers as `mime_type`, if it owns the clipboard.
fn owned_clipboard(harness: &Harness, mime_type: &str) -> Option<Vec<u8>> {
    let selection = harness
        .state
        .owned_selection(smithay::wayland::selection::SelectionTarget::Clipboard)?;
    selection.bytes(mime_type).map(|bytes| bytes.to_vec())
}

#[test]
fn the_fast_png_goes_on_the_clipboard_before_the_job_is_done() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    let png: Arc<[u8]> = Arc::from(&b"\x89PNG not really"[..]);

    // A job that does not want the clipboard leaves it alone.
    let (id, outcome) = worker_job(&mut harness, 1, false, FinishAction::Done);
    harness
        .state
        .screenshot_worker_event(WorkerEvent::ClipboardPng { id, png: png.clone() });
    assert_eq!(owned_clipboard(&harness, "image/png"), None);
    let result = WorkerEvent::Done {
        id,
        result: Ok(WorkerOutput::default()),
    };
    harness.state.screenshot_worker_event(result);
    let done = outcome.borrow_mut().take().unwrap().unwrap();
    assert_eq!(done.clipboard, None);

    // One that does: the PNG is the clipboard at once, and the reply says so.
    let (id, outcome) = worker_job(&mut harness, 2, true, FinishAction::Done);
    harness
        .state
        .screenshot_worker_event(WorkerEvent::ClipboardPng { id, png: png.clone() });
    assert_eq!(owned_clipboard(&harness, "image/png").as_deref(), Some(&png[..]));
    assert!(outcome.borrow().is_none(), "no reply before the job is done");
    let result = WorkerEvent::Done {
        id,
        result: Ok(WorkerOutput::default()),
    };
    harness.state.screenshot_worker_event(result);
    let done = outcome.borrow_mut().take().unwrap().unwrap();
    assert_eq!(done.clipboard, Some(ClipboardContent::Image));
    assert_eq!(done.info().clipboard, Some(skarn_ipc::model::ClipboardContent::Image));

    // A save that fails after the copy leaves the clipboard set (03 §3.5).
    let other: Arc<[u8]> = Arc::from(&b"\x89PNG another"[..]);
    let (id, outcome) = worker_job(&mut harness, 3, true, FinishAction::Copy);
    harness
        .state
        .screenshot_worker_event(WorkerEvent::ClipboardPng { id, png: other.clone() });
    let failed = WorkerEvent::Done {
        id,
        result: Err(ScreenshotError::new(ErrorCode::WriteFailed, "the disk is full")),
    };
    harness.state.screenshot_worker_event(failed);
    let err = outcome.borrow_mut().take().unwrap().unwrap_err();
    assert_eq!(err.code, ErrorCode::WriteFailed);
    assert_eq!(owned_clipboard(&harness, "image/png").as_deref(), Some(&other[..]));

    // The PNG of a screenshot cancelled meanwhile is dropped.
    harness.state.screenshot_worker_event(WorkerEvent::ClipboardPng {
        id: ScreenshotId(9),
        png,
    });
    assert_eq!(owned_clipboard(&harness, "image/png").as_deref(), Some(&other[..]));
}

#[test]
fn ocr_text_goes_on_the_clipboard_unless_there_is_none() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    let text = |text: &str| WorkerOutput {
        text: Some(text.into()),
        ..WorkerOutput::default()
    };

    let (id, outcome) = worker_job(&mut harness, 1, false, FinishAction::Ocr);
    let result = WorkerEvent::Done {
        id,
        result: Ok(text("SKARN 123\nåäö")),
    };
    harness.state.screenshot_worker_event(result);
    let done = outcome.borrow_mut().take().unwrap().unwrap();
    assert_eq!(done.clipboard, Some(ClipboardContent::Text));
    for mime in crate::selection::TEXT_MIME_TYPES {
        let got = owned_clipboard(&harness, mime);
        assert_eq!(got.as_deref(), Some("SKARN 123\nåäö".as_bytes()), "{mime}");
    }
    assert_eq!(owned_clipboard(&harness, "image/png"), None, "the text, not the image");

    // "No text found": the clipboard keeps what it had.
    let (id, outcome) = worker_job(&mut harness, 2, false, FinishAction::Ocr);
    let result = WorkerEvent::Done {
        id,
        result: Ok(text(" \n")),
    };
    harness.state.screenshot_worker_event(result);
    let done = outcome.borrow_mut().take().unwrap().unwrap();
    assert_eq!(done.clipboard, None);
    let kept = owned_clipboard(&harness, "text/plain;charset=utf-8");
    assert_eq!(kept.as_deref(), Some("SKARN 123\nåäö".as_bytes()));

    // Only OCR's text is copied: another job's text (none today) is not.
    let (id, outcome) = worker_job(&mut harness, 3, false, FinishAction::Save);
    let result = WorkerEvent::Done {
        id,
        result: Ok(text("elsewhere")),
    };
    harness.state.screenshot_worker_event(result);
    assert_eq!(outcome.borrow_mut().take().unwrap().unwrap().clipboard, None);
    let kept = owned_clipboard(&harness, "text/plain;charset=utf-8");
    assert_eq!(kept.as_deref(), Some("SKARN 123\nåäö".as_bytes()));
}

/// A PNG's size, colour type and decoded samples.
fn decode(png: &[u8]) -> (u32, u32, ::png::ColorType, Vec<u8>) {
    let mut reader = ::png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    pixels.truncate(info.buffer_size());
    (info.width, info.height, info.color_type, pixels)
}

#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn the_clipboard_holds_the_same_pixels_as_the_file() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let mut app = harness.connect();
    let _window = app.window_filled(&mut harness, 200, 150, RED);
    let area = client_area(&harness);
    let dir = scratch("clipboard");
    let path = dir.join("copied.png");
    let region = Rectangle::new(area.loc - Point::from((10, 10)), (120, 90).into());
    let mut request = ScreenshotRequest::new(ScreenshotTarget::Region(region), Requester::Bind);
    request.deliveries = Some(Deliveries {
        save: SaveTarget::Path {
            path: path.clone(),
            overwrite: false,
        },
        clipboard: true,
        ..Deliveries::default()
    });
    let done = take(&mut harness, request).unwrap();
    assert_eq!(done.clipboard, Some(ClipboardContent::Image));
    let copied = owned_clipboard(&harness, "image/png").expect("the PNG is on the clipboard");
    let file = std::fs::read(&path).unwrap();
    let (width, height, colour, pixels) = decode(&copied);
    assert_eq!((width, height), (done.width, done.height));
    let (_, _, file_colour, file_pixels) = decode(&file);
    assert_eq!(colour, file_colour);
    assert_eq!(pixels, file_pixels, "the clipboard's pixels are the file's");
    // The window's red and the background both made it (an opaque image is RGB).
    let channels = colour.samples();
    assert!(pixels.chunks_exact(channels).any(|px| px[..3] == [255, 0, 0]));
    assert!(pixels.chunks_exact(channels).any(|px| px[..3] != [255, 0, 0]));
    let _ = std::fs::remove_dir_all(dir);
}
