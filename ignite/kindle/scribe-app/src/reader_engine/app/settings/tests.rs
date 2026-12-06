use super::*;

fn geometry() -> FbGeometry {
    FbGeometry {
        xres: 1860,
        yres: 2480,
        xres_virtual: 1872,
        yres_virtual: 4960,
        xoffset: 0,
        yoffset: 0,
        bits_per_pixel: 8,
        line_length: 1872,
        smem_len: 1872 * 4960,
    }
}

fn center(rect: Rect) -> UiPoint {
    UiPoint {
        x: rect.x + rect.w / 2,
        y: rect.y + rect.h / 2,
    }
}

#[test]
fn every_option_is_a_distinct_reachable_target() {
    let geo = geometry();
    let layout = SettingsLayout::new(&geo).unwrap();
    let controls = layout.controls();
    // 3 commands + 8 sizes + 3 fonts + 4 spacings + 3 alignments + 4 margins + 2 + 2 toggles.
    assert_eq!(controls.len(), 3 + 8 + 3 + 4 + 3 + 4 + 2 + 2);
    let panel = SettingsPanel::new(ReadingPreferences::default());
    for (index, (rect, action, label)) in controls.iter().enumerate() {
        assert!(!label.is_empty());
        assert!(
            rect.w >= 100 && rect.h >= 100,
            "{label} is too small: {rect:?}"
        );
        assert!(rect.right() <= geo.xres && rect.bottom() <= geo.yres);
        assert_eq!(panel.hit(&geo, center(*rect)), Some(*action), "{label}");
        for (other, _, _) in &controls[index + 1..] {
            assert!(!rect.intersects(other), "{label} overlaps another control");
        }
    }
    // Labels and gaps are not targets.
    assert_eq!(panel.hit(&geo, UiPoint { x: 5, y: 5 }), None);
    assert_eq!(panel.hit(&geo, UiPoint { x: 100, y: 400 }), None);
}

#[test]
fn draft_edits_reset_cancel_and_apply() {
    let current = ReadingPreferences {
        invert_comics: true,
        ..ReadingPreferences::default()
    };
    let mut panel = SettingsPanel::new(current);
    for action in [
        SettingsAction::Font(FontSize::Huge),
        SettingsAction::Family(FontFamily::Sans),
        SettingsAction::Spacing(LineSpacing::Normal),
        SettingsAction::Align(TextAlign::Left),
        SettingsAction::Margins(Margins::Narrow),
        SettingsAction::BookStyles(false),
        SettingsAction::InvertComics(false),
    ] {
        assert_eq!(panel.apply(action), SettingsOutcome::Edited);
        assert!(panel.selected(action));
    }
    let edited = panel.draft();
    assert_eq!(edited.font, FontSize::Huge);
    assert_eq!(edited.family, FontFamily::Sans);
    assert_eq!(edited.line_spacing, LineSpacing::Normal);
    assert_eq!(edited.align, TextAlign::Left);
    assert_eq!(edited.margins, Margins::Narrow);
    assert!(!edited.book_styles && !edited.invert_comics);
    assert_eq!(
        panel.apply(SettingsAction::Apply),
        SettingsOutcome::Apply(edited)
    );
    assert_eq!(panel.apply(SettingsAction::Reset), SettingsOutcome::Edited);
    assert_eq!(panel.draft(), ReadingPreferences::default());
    assert_eq!(panel.apply(SettingsAction::Cancel), SettingsOutcome::Cancel);
}

#[test]
fn panel_paints_whole_screen_and_marks_selection() {
    let geo = geometry();
    let mut fb = vec![0x5a; geo.smem_len as usize];
    let mut panel = SettingsPanel::new(ReadingPreferences::default());
    panel.set_error(true);
    {
        let mut canvas = Canvas::new(&mut fb, &geo).unwrap();
        panel.paint(&mut canvas, &geo).unwrap();
    }
    for row in 0..geo.yres as usize {
        let start = row * geo.line_length as usize;
        assert!(
            !fb[start..start + geo.xres as usize].contains(&0x5a),
            "the panel covers the screen (row {row})"
        );
    }
    let layout = SettingsLayout::new(&geo).unwrap();
    let (selected, _, _) = layout
        .controls()
        .into_iter()
        .find(|(_, action, _)| *action == SettingsAction::Font(FontSize::Normal))
        .unwrap();
    let probe = (selected.y + 6) as usize * geo.line_length as usize + selected.x as usize + 6;
    assert_eq!(fb[probe], BLACK, "selected option is filled");
}
