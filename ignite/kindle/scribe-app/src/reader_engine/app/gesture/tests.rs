use super::*;
use kindle_platform::{FbGeometry, TouchContact, TouchLift};

fn geometry() -> FbGeometry {
    FbGeometry {
        xres: 1860,
        yres: 2480,
        xres_virtual: 1860,
        yres_virtual: 2480,
        xoffset: 0,
        yoffset: 0,
        bits_per_pixel: 8,
        line_length: 1860,
        smem_len: 1860 * 2480,
    }
}

fn mapping() -> TouchMapping {
    TouchMapping::new((0, 1859), (0, 2479), &geometry()).unwrap()
}

fn point(x: u32, y: u32) -> UiPoint {
    UiPoint { x, y }
}

fn contact(x: i32, y: i32) -> TouchContact {
    TouchContact {
        slot: 0,
        tracking_id: 7,
        x: Some(x),
        y: Some(y),
        palm: false,
    }
}

fn down(c: TouchContact) -> TouchFrame {
    TouchFrame {
        contacts: vec![c],
        ..TouchFrame::default()
    }
}

fn up(c: TouchContact) -> TouchFrame {
    TouchFrame {
        lifts: vec![TouchLift {
            slot: c.slot,
            tracking_id: c.tracking_id,
            x: c.x,
            y: c.y,
        }],
        ..TouchFrame::default()
    }
}

fn tracker() -> Tracker {
    let mut t = Tracker::new(1860);
    t.reset(true);
    t
}

#[test]
fn tap_requires_matching_lift_and_bounded_travel() {
    let map = mapping();
    let mut t = tracker();
    let start = contact(400, 600);
    let end = contact(420, 615);
    assert_eq!(t.frame(&down(start), &map, 10, false), None);
    assert_eq!(
        t.frame(&up(end), &map, 150, false),
        Some(Gesture::Tap {
            start: point(400, 600),
            end: point(420, 615),
        })
    );
    assert_eq!(t.frame(&down(start), &map, 200, false), None);
    let mut wrong = end;
    wrong.tracking_id = 9;
    assert_eq!(t.frame(&up(wrong), &map, 300, false), None);
    assert_eq!(t.frame(&down(start), &map, 400, false), None);
    assert_eq!(t.frame(&up(end), &map, 1200, false), None);
}

#[test]
fn horizontal_swipes_resolve_only_on_lift() {
    let map = mapping();
    for (start, end) in [(1300, 500), (500, 1300)] {
        let mut t = tracker();
        assert_eq!(t.frame(&down(contact(start, 700)), &map, 10, false), None);
        assert_eq!(t.frame(&down(contact(end, 720)), &map, 150, false), None);
        assert_eq!(
            t.frame(&up(contact(end, 720)), &map, 200, false),
            Some(Gesture::Swipe {
                start: point(start as u32, 700),
                end: point(end as u32, 720),
            })
        );
    }
}

#[test]
fn vertical_diagonal_and_out_and_back_travel_are_not_taps_or_swipes() {
    let map = mapping();
    for (middle, end) in [
        (contact(500, 1500), contact(500, 1500)),
        (contact(1200, 1500), contact(1200, 1500)),
        (contact(1300, 700), contact(500, 700)),
    ] {
        let mut t = tracker();
        t.frame(&down(contact(500, 700)), &map, 10, false);
        t.frame(&down(middle), &map, 100, false);
        assert_eq!(t.frame(&up(end), &map, 200, false), None);
    }
}

#[test]
fn palm_multifinger_and_slot_replacement_poison_until_all_up() {
    let map = mapping();
    let start = contact(500, 700);
    let mut palm = start;
    palm.palm = true;
    let mut second = start;
    second.slot = 1;
    second.tracking_id = 8;
    let mut third = second;
    third.slot = 2;
    let mut fourth = second;
    fourth.slot = 3;
    for frame in [
        down(palm),
        down(second),
        TouchFrame {
            contacts: vec![start, second, third, fourth],
            ..TouchFrame::default()
        },
    ] {
        let mut t = tracker();
        t.frame(&down(start), &map, 10, false);
        t.frame(&frame, &map, 50, false);
        t.frame(&down(start), &map, 60, false);
        assert_eq!(t.frame(&up(start), &map, 70, false), None);
        assert!(t.idle());
        t.frame(&down(start), &map, 100, false);
        assert!(matches!(
            t.frame(&up(start), &map, 150, false),
            Some(Gesture::Tap { .. })
        ));
    }
}

#[test]
fn blocked_frames_and_reset_cannot_replay_a_held_contact() {
    let map = mapping();
    let start = contact(500, 700);
    let mut t = tracker();
    t.frame(&down(start), &map, 10, false);
    t.poison_active();
    t.frame(&down(start), &map, 20, false);
    assert_eq!(t.frame(&up(start), &map, 30, false), None);
    t.frame(&down(start), &map, 40, true);
    assert_eq!(t.frame(&up(start), &map, 50, false), None);
    t.reset(false);
    t.frame(&down(start), &map, 60, false);
    assert_eq!(t.frame(&up(start), &map, 70, false), None);
    t.frame(&down(start), &map, 80, false);
    assert_eq!(t.frame(&up(start), &map, 90, true), None);
    t.frame(&down(start), &map, 100, false);
    assert!(t.frame(&up(start), &map, 150, false).is_some());
}

#[test]
fn coordinates_may_arrive_after_contact_but_malformed_report_cancels() {
    let map = mapping();
    let start = contact(500, 700);
    let mut missing = start;
    missing.x = None;
    let mut t = tracker();
    t.frame(&down(missing), &map, 10, false);
    t.frame(&down(start), &map, 20, false);
    assert!(t.frame(&up(start), &map, 40, false).is_some());
    t.frame(&down(start), &map, 50, false);
    t.frame(&down(contact(2000, 700)), &map, 60, false);
    assert_eq!(t.frame(&up(start), &map, 70, false), None);
}
