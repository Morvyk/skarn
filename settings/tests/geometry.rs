use skarn_settings::geometry::{legal, logical_size, place, Rect, Viewport};
use skarn_settings::{
    document::Document,
    monitors::{Layout, Monitor},
};

fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

#[test]
fn adjacency_needs_a_shared_edge_and_concave_layouts_are_valid() {
    assert!(legal(&[
        rect(-100, -100, 100, 100),
        rect(0, -100, 100, 100),
        rect(0, 0, 100, 100)
    ]));
    assert!(!legal(&[rect(-100, -100, 100, 100), rect(0, 0, 100, 100)]));
    assert!(!legal(&[rect(0, 0, 100, 100), rect(99, 0, 100, 100)]));
    assert!(!legal(&[rect(0, 0, 100, 100), rect(101, 0, 100, 100)]));
}

#[test]
fn snaps_overlaps_and_gaps_without_moving_neighbors_or_breaking_a_bridge() {
    let moving = rect(100, 0, 100, 100);
    let stationary = [rect(0, 0, 100, 100), rect(200, 0, 100, 100)];
    for wanted in [[3000, 1000], [0, 0], [-900, 0], [100, 100]] {
        let p = place(moving, wanted, &stationary, 8.0).unwrap();
        assert_eq!(p.rect.x, 100);
        assert!(legal(&[stationary[0], p.rect, stationary[1]]));
    }
    assert!(place(
        moving,
        [100, 0],
        &[rect(0, 0, 100, 100), rect(400, 0, 100, 100)],
        0.0
    )
    .is_none());
    assert_eq!(
        place(moving, [100, 1], &[stationary[0]], 0.0)
            .unwrap()
            .rect
            .y,
        1,
        "one-pixel keyboard nudges must not stick to an alignment guide"
    );
}

#[test]
fn deterministic_random_placements_are_connected_nonoverlapping_and_idempotent() {
    let mut seed = 0x5ca2_1945u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..2000 {
        let width = 80 + (next() % 200) as i32;
        let height = 80 + (next() % 200) as i32;
        let moving = rect(0, 0, width, height);
        let stationary = [
            rect(-200, -100, 200, 300),
            rect(-200, 200, 200, 150),
            rect(-500, 200, 300, 150),
        ];
        let wanted = [(next() % 3000) as i32 - 1500, (next() % 2000) as i32 - 1000];
        let result = place(moving, wanted, &stationary, 8.0).unwrap();
        let mut all = stationary.to_vec();
        all.push(result.rect);
        assert!(legal(&all), "{all:?}");
        assert_eq!(
            place(
                result.rect,
                [result.rect.x, result.rect.y],
                &stationary,
                8.0
            )
            .unwrap()
            .rect,
            result.rect
        );
    }
}

#[test]
fn rotation_fractional_rounding_and_viewport_mapping_agree() {
    for transform in [
        "normal",
        "90",
        "180",
        "270",
        "flipped",
        "flipped-90",
        "flipped-180",
        "flipped-270",
    ] {
        let (size, rounded) = logical_size([2560, 1440], 1.5, transform).unwrap();
        assert!(rounded);
        assert_eq!(
            size,
            if transform.ends_with("90") || transform.ends_with("270") {
                [960, 1707]
            } else {
                [1707, 960]
            }
        );
    }
    assert!(logical_size([1920, 1080], f64::NAN, "normal").is_none());
    let mut view = Viewport::fit(
        &[rect(-1920, 0, 1920, 1080), rect(0, 0, 2560, 1440)],
        [900.0, 330.0],
    );
    let cursor = [431.25, 156.75];
    let before = view.world(cursor);
    view.zoom_at(1.8, cursor);
    let after = view.world(cursor);
    for axis in 0..2 {
        assert!((before[axis] - after[axis]).abs() < 1e-9);
        assert!((view.screen(after)[axis] - cursor[axis]).abs() < 1e-9);
    }
}

fn live(name: &str) -> Monitor {
    Monitor {
        name: name.into(),
        label: name.into(),
        mode: "1920x1080@60".into(),
        rect: Some(rect(0, 0, 1920, 1080)),
        scale: 1.0,
        transform: "normal".into(),
        enabled: true,
        connected: true,
        focused: false,
        pointer: false,
        mirror: None,
    }
}

#[test]
fn hotplug_retains_configured_outputs_and_never_changes_a_selected_identity() {
    let doc = Document::parse("[outputs.\"*\"]\nscale = 1.5\n[outputs.DP-1]\nmode = '2560x1440@59.94'\n[outputs.HDMI-A-1]\nhdr = 'auto'\n").unwrap();
    let mut layout = Layout::configured(&doc);
    assert_eq!(layout.monitors.len(), 2);
    assert_eq!(layout.monitors[0].rect.unwrap().width, 1707);
    assert!(
        layout.monitors[1].rect.is_none(),
        "do not invent a disconnected mode"
    );
    layout.selected = Some("DP-1".into());
    layout.reconcile(&doc, vec![live("DP-1"), live("DP-2")]);
    assert_eq!(layout.selected.as_deref(), Some("DP-1"));
    layout.reconcile(&doc, vec![live("DP-2")]);
    assert_eq!(layout.selected.as_deref(), Some("DP-1"));
    assert!(!layout.selected().unwrap().connected);
    layout.selected = Some("DP-2".into());
    layout.reconcile(&doc, vec![]);
    assert!(layout.selected.is_none());
    layout.reconcile(&doc, vec![]);
    assert!(layout.selected.is_none());
}
