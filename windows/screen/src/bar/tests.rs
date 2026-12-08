use super::*;
use std::time::Instant;

const HIDES: Situation = Situation { kept: false, fullscreen: false, has_picture: true, menu_open: false };

#[test]
fn a_kept_bar_always_shows_and_a_hiding_one_until_the_picture_comes() {
    let bar = Bar::default();
    assert!(bar.shown(Situation { kept: true, ..HIDES }));
    assert!(!bar.shown(HIDES));
    assert!(bar.shown(Situation { has_picture: false, ..HIDES }));
    assert!(!bar.shown(Situation { kept: true, fullscreen: true, ..HIDES }), "fullscreen always hides it");
}

#[test]
fn resting_at_the_top_edge_calls_it_and_moving_below_sends_it_away() {
    let start = Instant::now();
    let mut bar = Bar::default();
    assert!(!bar.pointer_at(3, 56, HIDES, start));
    assert_eq!(bar.next_tick(), Some(start + REST));
    assert!(!bar.tick(HIDES, start + REST / 2), "not rested long enough");
    assert!(bar.tick(HIDES, start + REST));
    assert!(bar.shown(HIDES));
    assert!(!bar.pointer_at(40, 56, HIDES, start + REST), "still over the bar");
    assert!(bar.pointer_at(80, 56, HIDES, start + REST), "below it");
    assert!(!bar.shown(HIDES));
}

#[test]
fn moving_off_the_edge_before_the_rest_is_over_cancels_it() {
    let start = Instant::now();
    let mut bar = Bar::default();
    bar.pointer_at(2, 56, HIDES, start);
    bar.pointer_at(30, 56, HIDES, start + REST / 2);
    assert!(!bar.tick(HIDES, start + REST * 2));
    assert_eq!(bar.next_tick(), None);
}

#[test]
fn leaving_the_window_sends_it_away_later_but_not_in_fullscreen_or_with_the_menu_open() {
    let start = Instant::now();
    let mut bar = Bar::default();
    bar.pointer_at(0, 56, HIDES, start);
    bar.tick(HIDES, start + REST);
    bar.pointer_left(start + REST);
    assert!(!bar.tick(Situation { menu_open: true, ..HIDES }, start + REST + LEFT));
    assert!(bar.tick(HIDES, start + REST + LEFT));
    let fullscreen = Situation { fullscreen: true, ..HIDES };
    bar.pointer_at(0, 56, fullscreen, start);
    assert!(bar.shown(fullscreen), "the very top calls it at once in fullscreen");
    bar.pointer_left(start);
    assert!(!bar.tick(fullscreen, start + LEFT * 2));
    assert!(bar.shown(fullscreen));
    assert_eq!(bar.next_tick(), None, "nothing left to wait for, so the loop sleeps");
}

#[test]
fn the_pill_is_centred_and_its_buttons_are_hit() {
    let layout = Layout::new(1600.0, 1.0, 40.0, 300.0);
    let inner = 40.0 + 4.0 + 300.0 + 4.0 + 9.0 + 4.0 + 5.0 * 36.0 + 4.0 * 4.0;
    assert_eq!(layout.pill.width(), inner + 10.0);
    assert_eq!(layout.pill.left, ((1600.0 - layout.pill.width()) / 2.0).round());
    assert_eq!((layout.pill.top, layout.bottom()), (10.0, 56.0));
    let (hit, close) = layout.buttons[4];
    assert_eq!(hit, Hit::Close);
    assert_eq!(layout.hit(close.left + 1.0, close.top + 1.0), Some(Hit::Close));
    assert_eq!(layout.hit(layout.name.left + 1.0, 20.0), Some(Hit::Drag));
    assert_eq!(layout.hit(5.0, 5.0), None);
}

#[test]
fn edges_and_corners() {
    assert_eq!(edge(0, 500, 1600, 900), Some(Edge::Left));
    assert_eq!(edge(1599, 500, 1600, 900), Some(Edge::Right));
    assert_eq!(edge(500, 0, 1600, 900), Some(Edge::Top));
    assert_eq!(edge(10, 0, 1600, 900), Some(Edge::TopLeft), "within 14 of the corner along the top");
    assert_eq!(edge(1599, 890, 1600, 900), Some(Edge::BottomRight));
    assert_eq!(edge(500, 500, 1600, 900), None);
}

#[test]
fn the_setting_is_kept_per_machine_and_hidden_until_kept() {
    let folder = std::env::temp_dir().join(format!("guesthouse-bar-{}", std::process::id()));
    assert!(!read_kept(&folder, "win 11"));
    write_kept(&folder, "win 11", true).unwrap();
    assert!(read_kept(&folder, "win 11"));
    assert!(!read_kept(&folder, "gpudesk"));
    assert!(folder.join("viewer-win_11.bar").exists());
    write_kept(&folder, "win 11", false).unwrap();
    assert!(!read_kept(&folder, "win 11"));
    let _ = std::fs::remove_dir_all(&folder);
}
