use super::*;

fn geometry(width: u32, height: u32, virtual_width: u32, virtual_height: u32) -> Placement {
    Placement {
        x: 0,
        y: 0,
        width,
        height,
        virtual_width,
        virtual_height,
    }
}

/// Walks forward from the start until the page boundary, returning every window origin.
fn walk(geometry: &Placement, direction: ReadingDirection) -> Vec<(u32, u32)> {
    let mut pan = Pan::Start;
    let mut seen = vec![geometry.resolve(pan, direction)];
    loop {
        match step(geometry, pan, direction, true) {
            Step::Pan(next) => {
                pan = next;
                seen.push(geometry.resolve(pan, direction));
            }
            Step::Page { forward } => {
                assert!(forward);
                return seen;
            }
        }
        assert!(seen.len() < 100, "walk did not end");
    }
}

#[test]
fn a_fitted_page_has_nothing_to_walk() {
    let page = Placement::whole(1_000, 1_400);
    assert!(!page.pans());
    for direction in [ReadingDirection::LeftToRight, ReadingDirection::RightToLeft] {
        assert_eq!(
            step(&page, Pan::Start, direction, true),
            Step::Page { forward: true }
        );
        assert_eq!(
            step(&page, Pan::End, direction, false),
            Step::Page { forward: false }
        );
    }
}

#[test]
fn fit_width_walks_down_then_turns_the_page() {
    let page = geometry(1_000, 1_000, 1_000, 2_500);
    assert_eq!(
        walk(&page, ReadingDirection::LeftToRight),
        [(0, 0), (0, 900), (0, 1_500)],
        "overlapping steps, the last one clamped to the bottom"
    );
}

#[test]
fn zoomed_pages_walk_rows_in_reading_order() {
    let page = geometry(1_000, 1_000, 2_000, 2_000);
    assert_eq!(
        walk(&page, ReadingDirection::LeftToRight),
        [
            (0, 0),
            (900, 0),
            (1_000, 0),
            (0, 900),
            (900, 900),
            (1_000, 900),
            (0, 1_000),
            (900, 1_000),
            (1_000, 1_000)
        ]
    );
    let rtl = walk(&page, ReadingDirection::RightToLeft);
    assert_eq!(rtl.first(), Some(&(1_000, 0)), "manga starts top right");
    assert_eq!(rtl[1], (100, 0));
    assert_eq!(rtl.last(), Some(&(0, 1_000)), "and ends bottom left");
    assert_eq!(rtl.len(), 9);
}

#[test]
fn backward_steps_retrace_and_leave_at_the_start() {
    let page = geometry(1_000, 1_000, 2_000, 2_000);
    for direction in [ReadingDirection::LeftToRight, ReadingDirection::RightToLeft] {
        let mut pan = Pan::End;
        let mut steps = 0;
        loop {
            match step(&page, pan, direction, false) {
                Step::Pan(next) => pan = next,
                Step::Page { forward } => {
                    assert!(!forward);
                    break;
                }
            }
            steps += 1;
            assert!(steps < 100);
        }
        assert_eq!(
            page.resolve(pan, direction),
            page.resolve(Pan::Start, direction)
        );
    }
}

#[test]
fn pan_positions_are_clamped_to_the_page() {
    let page = geometry(1_000, 1_000, 1_500, 1_200);
    assert_eq!(
        page.resolve(
            Pan::At { x: 9_999, y: 9_999 },
            ReadingDirection::LeftToRight
        ),
        (500, 200)
    );
    assert_eq!(
        page.resolve(Pan::End, ReadingDirection::RightToLeft),
        (0, 200)
    );
}

#[test]
fn frames_compare_scale_and_report_zoom_bounds() {
    let frame = Frame::FIT;
    assert!(frame.is_plain());
    assert!(frame.can_zoom_in() && !frame.can_zoom_out());
    let zoomed = Frame { zoom: 3, ..frame };
    assert_eq!(zoomed.zoom_percent(), 300);
    assert!(!zoomed.can_zoom_in());
    assert!(!zoomed.is_plain());
    assert!(frame.same_scale(frame.at(Pan::End)));
    assert!(!frame.same_scale(Frame {
        crop: true,
        ..frame
    }));
    let out_of_range = Frame { zoom: 200, ..frame };
    assert_eq!(out_of_range.zoom_percent(), 300);
}
