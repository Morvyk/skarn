//! The animation state, driven by plain numbers for windows and unit ghosts.

use std::time::Duration;

use super::*;

type Test = Anim<u32, ()>;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

const FRAME: Rect = Rect::new(100.0, 100.0, 400.0, 300.0);
const SIZE: (i32, i32) = (400, 300);

fn alive(_: &u32) -> Option<(i32, i32)> {
    Some(SIZE)
}

fn instant() -> AnimConfig {
    AnimConfig {
        enabled: false,
        ..AnimConfig::default()
    }
}

#[test]
fn nothing_animates_while_nothing_was_started() {
    let mut anim = Test::default();
    assert!(!anim.is_active());
    assert!(!anim.is_active_on("A"));
    assert_eq!(anim.count(), 0);
    assert!(!anim.prune(ms(10_000), alive));
    assert_eq!(anim.stats(), Stats::default());
}

#[test]
fn an_opening_window_is_active_until_its_end_and_not_a_moment_after() {
    let mut anim = Test::default();
    assert!(anim.window_opened(1, "A", false, ms(1000)));
    assert!(anim.is_active_on("A") && !anim.is_active_on("B"));
    assert!(!anim.prune(ms(1100), alive), "still running");
    assert!(anim.is_active());
    assert!(anim.prune(ms(1180), alive), "180 ms later it ended");
    assert!(!anim.is_active());
    assert_eq!(anim.stats().started, 1);
    assert_eq!(anim.stats().finished, 1);
}

#[test]
fn a_window_through_its_opening_goes_from_small_and_clear_to_exactly_its_place() {
    let mut anim = Test::default();
    anim.window_opened(1, "A", false, ms(0));
    let xf = anim.window_xf(&1, "A", ms(0), FRAME, (0.0, 0.0), 1.5, 3840.0).expect("it is animated");
    assert_eq!(xf.alpha, 0.0);
    assert!((xf.dst.size.w - 400.0 * 1.5 * 0.9).abs() < 1e-9);
    // Its place is where the layout has it, in physical pixels of the output.
    assert_eq!(xf.src.loc.x, 150.0);
    let late = anim.window_xf(&1, "A", ms(180), FRAME, (0.0, 0.0), 1.5, 3840.0);
    assert!(late.is_none(), "settled: drawn as it is");
}

#[test]
fn a_window_on_another_output_is_measured_from_that_outputs_corner() {
    let mut anim = Test::default();
    anim.window_opened(1, "B", false, ms(0));
    let frame = Rect::new(2020.0, 100.0, 400.0, 300.0);
    let xf = anim.window_xf(&1, "B", ms(90), frame, (1920.0, 0.0), 1.0, 1920.0).unwrap();
    assert_eq!(xf.src.loc.x, 100.0);
}

#[test]
fn nothing_is_started_when_animations_are_off_or_the_kind_is_instant() {
    let mut anim = Test::new(instant());
    assert!(!anim.window_opened(1, "A", false, ms(0)));
    assert!(!anim.window_closed(1, "A", 1.0, (), FRAME, false, ms(0)));
    assert!(!anim.slide("A", 1, ms(0)));
    assert!(!anim.is_active());
    let mut config = AnimConfig::default();
    config.window_open.enabled = false;
    let mut anim = Test::new(config);
    assert!(!anim.window_opened(1, "A", false, ms(0)));
    assert!(anim.window_closed(1, "A", 1.0, (), FRAME, false, ms(0)));
}

#[test]
fn turning_animations_off_mid_flight_ends_them_all() {
    let mut anim = Test::default();
    anim.window_opened(1, "A", false, ms(0));
    anim.window_closed(2, "A", 1.0, (), FRAME, false, ms(0));
    anim.stash(Pending { window: 3, output: "A".into(), scale: 1.0, elements: (), frame: FRAME, offset: 0.0 });
    anim.slide("A", 1, ms(10));
    assert!(anim.count() >= 3);
    assert!(anim.set_config(instant()), "the display has to be redrawn");
    assert!(!anim.is_active());
    assert!(!anim.has_pending("A"));
    // Nothing to cut: no redraw asked.
    assert!(!anim.set_config(AnimConfig::default()));
    let slower = AnimConfig {
        speed: 0.5,
        ..AnimConfig::default()
    };
    anim.window_opened(1, "A", false, ms(0));
    assert!(!anim.set_config(slower), "a changed speed lets the running ones finish");
    assert!(anim.is_active());
}

#[test]
fn a_closing_window_leaves_a_ghost_that_fades_and_shrinks_then_goes() {
    let mut anim = Test::default();
    anim.window_closed(7, "A", 1.0, (), FRAME, false, ms(0));
    assert_eq!(anim.ghost_count(), 1);
    let start = anim.ghosts("A", ms(0), 1.0, 1920.0);
    assert_eq!(start.len(), 1);
    assert_eq!(start[0].1.alpha, 1.0);
    let mid = anim.ghosts("A", ms(70), 1.0, 1920.0);
    assert!(mid[0].1.alpha < 1.0 && mid[0].1.alpha > 0.0);
    assert!(mid[0].1.dst.size.w < 400.0 && mid[0].1.dst.size.w > 360.0);
    assert!(anim.prune(ms(140), alive));
    assert_eq!(anim.ghost_count(), 0);
}

#[test]
fn a_ghost_made_at_another_scale_is_not_drawn() {
    let mut anim = Test::default();
    anim.window_closed(7, "A", 1.0, (), FRAME, false, ms(0));
    assert!(anim.ghosts("A", ms(10), 1.5, 1920.0).is_empty());
    assert!(anim.ghosts("B", ms(10), 1.0, 1920.0).is_empty());
}

#[test]
fn only_so_many_ghosts_are_kept_and_the_oldest_give_way() {
    let mut anim = Test::default();
    for n in 0..(MAX_GHOSTS as u32 + 10) {
        anim.window_closed(n, "A", 1.0, (), FRAME, false, ms(0));
    }
    assert_eq!(anim.ghost_count(), MAX_GHOSTS);
    let kept: Vec<u32> = anim.ghosts("A", ms(0), 1.0, 100.0).iter().map(|(g, _)| g.window).collect();
    assert_eq!(kept.first(), Some(&10));
}

#[test]
fn a_minimizing_window_flies_to_its_button_and_back() {
    let mut anim = Test::default();
    let button = Rect::new(900.0, 1040.0, 40.0, 32.0);
    anim.window_minimized(5, "A", 1.0, (), FRAME, button, ms(0));
    let end = anim.ghosts("A", ms(219), 1.0, 1920.0)[0].1;
    assert!((end.dst.loc.x + end.dst.size.w / 2.0 - 920.0).abs() < 8.0);
    assert!(anim.prune(ms(220), alive));
    // Restoring: the live window starts at the button and ends at its place.
    anim.window_restored(5, "A", button, ms(1000));
    let start = anim.window_xf(&5, "A", ms(1000), FRAME, (0.0, 0.0), 1.0, 1920.0).unwrap();
    assert!((start.dst.size.w - 40.0).abs() < 1e-6);
    assert!(start.alpha < 0.2);
    assert!(anim.window_xf(&5, "A", ms(1220), FRAME, (0.0, 0.0), 1.0, 1920.0).is_none());
}

#[test]
fn a_maximize_waits_for_the_client_but_never_for_long() {
    let mut anim = Test::default();
    let to = Rect::new(0.0, 0.0, 1920.0, 1080.0);
    assert!(anim.frame_changed(&1, "A", FRAME, to, (1920, 1050), ms(0)));
    let committed = std::cell::Cell::new((400, 300));
    let size = |_: &u32| Some(committed.get());
    assert!(!anim.prune(ms(100), size), "running");
    assert!(anim.blocks_cover(&1));
    // The frame is there at 200 ms, the client has not answered: the animation holds the last frame.
    assert!(!anim.prune(ms(300), size));
    let held = anim.window_xf(&1, "A", ms(300), Rect::new(0.0, 0.0, 400.0, 300.0), (0.0, 0.0), 1.0, 1920.0).unwrap();
    assert_eq!(held.dst.size.w, 1920.0, "the old buffer is stretched to the final frame");
    // The matching size arrives: done.
    committed.set((1920, 1050));
    assert!(anim.prune(ms(310), size));
    assert!(!anim.blocks_cover(&1));
    // A client that never answers: gone at the hard timeout.
    anim.frame_changed(&2, "A", FRAME, to, (1920, 1050), ms(1000));
    assert!(!anim.prune(ms(1449), |_| Some((400, 300))));
    assert!(anim.prune(ms(1450), |_| Some((400, 300))));
    assert!(!anim.is_active());
}

#[test]
fn a_frame_turned_around_in_flight_does_not_jump() {
    let mut anim = Test::default();
    let to = Rect::new(0.0, 0.0, 1920.0, 1080.0);
    anim.frame_changed(&1, "A", FRAME, to, (1920, 1050), ms(0));
    let here = |anim: &Test, at| anim.window_xf(&1, "A", ms(at), FRAME, (0.0, 0.0), 1.0, 1920.0).unwrap().dst;
    let before = here(&anim, 80);
    // Turning around: the new move starts from the current frame.
    anim.frame_changed(&1, "A", to, Rect::new(100.0, 100.0, 400.0, 300.0), SIZE, ms(80));
    let after = here(&anim, 80);
    assert!((before.size.w - after.size.w).abs() < 1.0, "{before:?} {after:?}");
}

#[test]
fn a_workspace_switch_slides_the_windows_in_and_the_old_ones_out() {
    let mut anim = Test::default();
    anim.stash(Pending { window: 1, output: "A".into(), scale: 1.0, elements: (), frame: FRAME, offset: 0.0 });
    assert!(anim.has_pending("A"));
    assert!(anim.slide("A", 1, ms(0)));
    assert!(!anim.has_pending("A"));
    assert!(anim.is_sliding("A"));
    // At the start the new windows are one width to the right, the old ones in place.
    let new = anim.window_xf(&9, "A", ms(0), FRAME, (0.0, 0.0), 1.0, 1920.0).unwrap();
    assert_eq!(new.dst.loc.x - new.src.loc.x, 1920.0);
    let old = anim.ghosts("A", ms(0), 1.0, 1920.0)[0].1;
    assert_eq!(old.dst.loc.x, old.src.loc.x);
    // At the end: the old ones one width to the left, the new ones where they belong.
    let old = anim.ghosts("A", ms(259), 1.0, 1920.0)[0].1;
    assert!(old.dst.loc.x - old.src.loc.x < -1900.0);
    assert!(anim.prune(ms(260), alive));
    assert!(anim.window_xf(&9, "A", ms(260), FRAME, (0.0, 0.0), 1.0, 1920.0).is_none());
    assert!(!anim.is_active());
}

#[test]
fn a_window_held_still_does_not_slide_with_its_output() {
    let mut anim = Test::default();
    // Window 7 stays on the output through the switch (it is on every workspace); 8 was held
    // for another output's switch, which does not slide.
    anim.hold_still("A", 7);
    anim.hold_still("B", 8);
    assert!(anim.slide("A", 1, ms(0)));
    assert!(anim.window_xf(&7, "A", ms(0), FRAME, (0.0, 0.0), 1.0, 1920.0).is_none(), "drawn as it is");
    let other = anim.window_xf(&9, "A", ms(0), FRAME, (0.0, 0.0), 1.0, 1920.0).unwrap();
    assert_eq!(other.dst.loc.x - other.src.loc.x, 1920.0);
    // The slide over, it is held no more; the next switch slides it unless it is held again.
    assert!(anim.prune(ms(260), alive));
    anim.discard_pending();
    assert!(anim.slide("A", -1, ms(1000)));
    let later = anim.window_xf(&7, "A", ms(1000), FRAME, (0.0, 0.0), 1.0, 1920.0).unwrap();
    assert_eq!(later.dst.loc.x - later.src.loc.x, -1920.0);
    assert!(anim.slide("B", 1, ms(1000)));
    assert!(anim.window_xf(&8, "B", ms(1000), FRAME, (0.0, 0.0), 1.0, 1920.0).is_some(), "what was discarded holds nothing");
    // A switch that does not slide holds nothing over for the next one.
    anim.prune(ms(2000), alive);
    anim.hold_still("A", 7);
    assert!(!anim.slide("A", 0, ms(2000)));
    assert!(anim.slide("A", 1, ms(2000)));
    assert!(anim.window_xf(&7, "A", ms(2000), FRAME, (0.0, 0.0), 1.0, 1920.0).is_some());
}

#[test]
fn switching_back_to_the_left_slides_the_other_way() {
    let mut anim = Test::default();
    anim.slide("A", -1, ms(0));
    let new = anim.window_xf(&9, "A", ms(0), FRAME, (0.0, 0.0), 1.0, 1000.0).unwrap();
    assert_eq!(new.dst.loc.x - new.src.loc.x, -1000.0);
}

#[test]
fn a_second_switch_during_a_slide_continues_from_where_the_windows_are() {
    let mut anim = Test::default();
    anim.slide("A", 1, ms(0));
    let offset = anim.slide_offset("A", ms(100));
    assert!(offset > 0.0 && offset < 1.0, "{offset}");
    // The windows that were sliding in are hidden by the next switch: they are the stash, starting
    // at their offset.
    anim.stash(Pending { window: 2, output: "A".into(), scale: 1.0, elements: (), frame: FRAME, offset });
    anim.slide("A", 1, ms(100));
    let ghost = anim.ghosts("A", ms(100), 1.0, 1000.0)[0].1;
    assert!((ghost.dst.loc.x - ghost.src.loc.x - offset * 1000.0).abs() < 1e-6, "no jump");
    assert_eq!(anim.slides.len(), 1, "one slide per output");
    // Rapid switching never piles animations up past the cap.
    for n in 0..200 {
        anim.stash(Pending { window: n, output: "A".into(), scale: 1.0, elements: (), frame: FRAME, offset: 0.0 });
        anim.slide("A", 1, ms(100 + u64::from(n)));
    }
    assert!(anim.ghost_count() <= MAX_GHOSTS);
}

#[test]
fn a_switch_without_a_direction_does_not_slide() {
    let mut anim = Test::default();
    anim.stash(Pending { window: 1, output: "A".into(), scale: 1.0, elements: (), frame: FRAME, offset: 0.0 });
    assert!(!anim.slide("A", 0, ms(0)));
    assert!(!anim.is_active());
    assert!(!anim.has_pending("A"), "what was stashed is dropped");
}

#[test]
fn an_unplugged_output_takes_its_animations_with_it() {
    let mut anim = Test::default();
    anim.window_opened(1, "A", false, ms(0));
    anim.window_opened(2, "B", false, ms(0));
    anim.window_closed(3, "A", 1.0, (), FRAME, false, ms(0));
    anim.slide("A", 1, ms(0));
    anim.output_removed("A");
    assert!(!anim.is_active_on("A"));
    assert!(anim.is_active_on("B"));
    assert_eq!(anim.count(), 1);
}

#[test]
fn a_window_that_is_gone_ends_its_frame_animation() {
    let mut anim = Test::default();
    anim.frame_changed(&1, "A", FRAME, Rect::new(0.0, 0.0, 800.0, 600.0), (800, 600), ms(0));
    assert!(anim.prune(ms(10), |_| None));
    assert!(!anim.is_active());
}

#[test]
fn opening_while_another_animation_runs_is_independent() {
    let mut anim = Test::default();
    anim.window_opened(1, "A", false, ms(0));
    anim.window_opened(2, "A", false, ms(90));
    assert!(anim.prune(ms(180), alive));
    assert!(anim.is_animating(&2) && !anim.is_animating(&1));
    assert!(anim.prune(ms(270), alive));
    assert!(!anim.is_active());
}

#[test]
fn frames_are_numbered_so_an_animated_element_never_looks_unchanged() {
    let anim = Test::default();
    let a = anim.next_frame();
    let b = anim.next_frame();
    assert_ne!(a, b);
    assert_eq!(anim.stats().frames, 2);
}
