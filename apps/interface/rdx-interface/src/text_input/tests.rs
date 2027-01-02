use super::a11y::{A11yTextRuns, RUN_CHARACTERS};
use super::blink::{CursorBlink, compute_blink_delay};
use super::buffer::{MASK_CHAR, TextBuffer};
use super::compute_scroll_x;
use gpui::{Bounds, accesskit, point, px, size};
use std::time::Duration;

#[test]
fn basic_insert_backspace_delete_and_single_line_sanitization() {
    let mut buf = TextBuffer::new(false);
    assert!(buf.replace_range(None, "hello\r\nworld"));
    assert_eq!(buf.text(), "helloworld");
    assert_eq!(buf.selected_range(), 10..10);

    assert!(buf.move_home());
    assert_eq!(buf.cursor_offset(), 0);
    assert!(!buf.backspace());
    assert!(buf.delete());
    assert_eq!(buf.text(), "elloworld");

    assert!(buf.move_end());
    assert!(!buf.delete());
    assert!(buf.backspace());
    assert_eq!(buf.text(), "elloworl");
}

#[test]
fn grapheme_cursor_navigation_and_utf16_conversion() {
    let mut buf = TextBuffer::new(false);
    let sample = "a\u{0301}👨‍👩‍👧‍👦é";
    buf.set_value(sample);
    assert_eq!(buf.cursor_offset(), sample.len());

    assert!(buf.move_left());
    let before_e_acute = sample.len() - "é".len();
    assert_eq!(buf.cursor_offset(), before_e_acute);

    assert!(buf.move_left());
    let before_family = "a\u{0301}".len();
    assert_eq!(buf.cursor_offset(), before_family);

    assert!(buf.move_left());
    assert_eq!(buf.cursor_offset(), 0);

    assert!(buf.select_right());
    assert_eq!(buf.selected_range(), 0..before_family);
    assert!(!buf.is_selection_reversed());

    let utf16_range = buf.range_to_utf16(&buf.selected_range());
    assert_eq!(utf16_range, 0..2);
    assert_eq!(buf.range_from_utf16(&utf16_range), 0..before_family);
    assert_eq!(buf.len_utf16(), sample.encode_utf16().count());

    assert!(buf.backspace());
    assert_eq!(buf.text(), "👨‍👩‍👧‍👦é");
}

#[test]
fn selection_reversing_and_word_navigation() {
    let mut buf = TextBuffer::new(false);
    buf.set_value("alpha   beta-gamma");

    assert!(buf.move_word_left());
    assert_eq!(buf.cursor_offset(), 13);
    assert!(buf.move_word_left());
    assert_eq!(buf.cursor_offset(), 12);
    assert!(buf.move_word_left());
    assert_eq!(buf.cursor_offset(), 8);
    assert!(buf.move_word_left());
    assert_eq!(buf.cursor_offset(), 0);

    assert!(buf.select_word_right());
    assert_eq!(buf.selected_range(), 0..5);
    assert_eq!(buf.selection_endpoints(), (0, 5));

    assert!(buf.select_to_end());
    assert_eq!(buf.selected_range(), 0..18);

    assert!(buf.move_to(12));
    assert!(buf.select_word_left());
    assert_eq!(buf.selected_range(), 8..12);
    assert!(buf.is_selection_reversed());
    assert_eq!(buf.selection_endpoints(), (12, 8));

    assert!(buf.select_right());
    assert_eq!(buf.selected_range(), 9..12);
    assert!(buf.is_selection_reversed());

    assert!(buf.select_to_end());
    assert_eq!(buf.selected_range(), 12..18);
    assert!(!buf.is_selection_reversed());
}

#[test]
fn word_range_double_click_and_line_word_deletions() {
    let mut buf = TextBuffer::new(false);
    buf.set_value("hello   world!");
    assert_eq!(buf.word_range_at(2), 0..5);
    assert_eq!(buf.word_range_at(6), 5..8);
    assert_eq!(buf.word_range_at(10), 8..13);
    assert_eq!(buf.word_range_at(13), 13..14);

    buf.move_to(13);
    assert!(buf.delete_previous_word());
    assert_eq!(buf.text(), "hello   !");
    assert!(buf.delete_to_end_of_line());
    assert_eq!(buf.text(), "hello   ");
    assert!(buf.delete_to_beginning_of_line());
    assert_eq!(buf.text(), "");
}

#[test]
fn masked_mode_hides_clipboard_and_maps_display_offsets_by_grapheme() {
    let mut buf = TextBuffer::new(true);
    buf.set_value("a😀é");
    let expected_display: String = std::iter::repeat_n(MASK_CHAR, 3).collect();
    assert_eq!(buf.display_text().as_ref(), expected_display.as_str());

    assert!(buf.select_all());
    assert_eq!(buf.copyable_selection(), None);

    let bullet_bytes = MASK_CHAR.len_utf8();
    assert_eq!(buf.byte_to_display_offset(0), 0);
    assert_eq!(buf.byte_to_display_offset(1), bullet_bytes);
    assert_eq!(buf.byte_to_display_offset(1 + "😀".len()), 2 * bullet_bytes);
    assert_eq!(buf.byte_to_display_offset("a😀é".len()), 3 * bullet_bytes);

    assert_eq!(buf.display_to_byte_offset(0), 0);
    assert_eq!(buf.display_to_byte_offset(bullet_bytes), 1);
    assert_eq!(buf.display_to_byte_offset(2 * bullet_bytes), 1 + "😀".len());
    assert_eq!(buf.display_to_byte_offset(3 * bullet_bytes), "a😀é".len());

    assert_eq!(buf.word_range_at(1), 0.."a😀é".len());
    assert_eq!(buf.previous_word_boundary("a😀é".len()), 0);
    assert_eq!(buf.next_word_boundary(0), "a😀é".len());
}

#[test]
fn ime_marked_text_and_undo_redo() {
    let mut buf = TextBuffer::new(false);
    assert!(buf.replace_range(None, "hi "));
    assert!(buf.replace_and_mark(None, "ni", Some(0..2)));
    assert_eq!(buf.text(), "hi ni");
    assert_eq!(buf.marked_range(), Some(3..5));
    assert_eq!(buf.selected_range(), 3..5);

    assert!(buf.replace_range(None, "你"));
    assert_eq!(buf.text(), "hi 你");
    assert_eq!(buf.marked_range(), None);
    assert_eq!(buf.cursor_offset(), "hi 你".len());

    assert!(buf.undo());
    assert_eq!(buf.text(), "hi ni");
    assert!(buf.undo());
    assert_eq!(buf.text(), "hi ");
    assert!(buf.redo());
    assert_eq!(buf.text(), "hi ni");
    assert!(buf.redo());
    assert_eq!(buf.text(), "hi 你");
}

#[test]
fn horizontal_scroll_tracks_caret_and_clamps_on_delete() {
    let caret = px(1.);
    let viewport = px(100.);
    assert_eq!(
        compute_scroll_x(px(0.), px(50.), px(80.), viewport, caret),
        px(0.)
    );
    assert_eq!(
        compute_scroll_x(px(0.), px(150.), px(150.), viewport, caret),
        px(51.)
    );
    assert_eq!(
        compute_scroll_x(px(51.), px(20.), px(150.), viewport, caret),
        px(20.)
    );
    assert_eq!(
        compute_scroll_x(px(51.), px(40.), px(40.), viewport, caret),
        px(0.)
    );
}

#[test]
fn a11y_text_runs_empty_field_emits_caret_run() {
    let runs = A11yTextRuns::capture("", (0, 0), 2.0, |_| None).expect("empty field run");
    let (nodes, selection) = runs.build_nodes(|i| accesskit::NodeId((i + 1) as u64));
    assert_eq!(nodes.len(), 1);
    let (id, node) = &nodes[0];
    assert_eq!(node.role(), accesskit::Role::TextRun);
    assert_eq!(node.value(), Some(""));
    assert_eq!(node.character_lengths(), &[] as &[u8]);
    assert_eq!(node.word_starts(), &[] as &[u8]);
    assert_eq!(selection.anchor.node, *id);
    assert_eq!(selection.anchor.character_index, 0);
    assert_eq!(selection.focus.node, *id);
    assert_eq!(selection.focus.character_index, 0);
}

#[test]
fn a11y_text_runs_graphemes_word_starts_geometry_and_reversed_selection() {
    let text = "hi  é😀";
    let anchor = text.len();
    let focus = "hi  ".len();
    let runs = A11yTextRuns::capture(text, (anchor, focus), 2.0, |range| {
        let x = (range.start as f32) * 10.0;
        let w = (range.len() as f32) * 10.0;
        Some(Bounds::new(point(px(x), px(5.0)), size(px(w), px(16.0))))
    })
    .expect("captured runs");
    let (nodes, selection) = runs.build_nodes(|i| accesskit::NodeId((i + 10) as u64));
    assert_eq!(nodes.len(), 1);
    let (id, node) = &nodes[0];
    assert_eq!(node.role(), accesskit::Role::TextRun);
    assert_eq!(node.value(), Some(text));
    assert_eq!(node.character_lengths(), &[1, 1, 1, 1, 2, 4]);
    assert_eq!(node.word_starts(), &[4]);
    assert_eq!(
        node.bounds(),
        Some(accesskit::Rect {
            x0: 0.0,
            y0: 10.0,
            x1: 200.0,
            y1: 42.0,
        })
    );
    assert_eq!(
        node.character_positions(),
        Some(&[0.0, 20.0, 40.0, 60.0, 80.0, 120.0][..])
    );
    assert_eq!(
        node.character_widths(),
        Some(&[20.0, 20.0, 20.0, 20.0, 40.0, 80.0][..])
    );
    assert_eq!(selection.anchor.node, *id);
    assert_eq!(selection.anchor.character_index, 6);
    assert_eq!(selection.focus.node, *id);
    assert_eq!(selection.focus.character_index, 4);
}

#[test]
fn a11y_text_runs_chunks_at_255_characters_and_maps_selection_across_runs() {
    let text: String = "a".repeat(RUN_CHARACTERS + 10);
    let runs = A11yTextRuns::capture(&text, (RUN_CHARACTERS, RUN_CHARACTERS + 10), 1.0, |_| None)
        .expect("chunked runs");
    let (nodes, selection) = runs.build_nodes(|i| accesskit::NodeId((i + 1) as u64));
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0].1.character_lengths().len(), RUN_CHARACTERS);
    assert_eq!(nodes[1].1.character_lengths().len(), 10);
    assert_eq!(selection.anchor.node, nodes[1].0);
    assert_eq!(selection.anchor.character_index, 0);
    assert_eq!(selection.focus.node, nodes[1].0);
    assert_eq!(selection.focus.character_index, 10);

    let exact_full: String = "b".repeat(RUN_CHARACTERS);
    let exact_runs =
        A11yTextRuns::capture(&exact_full, (RUN_CHARACTERS, RUN_CHARACTERS), 1.0, |_| None)
            .expect("exact 255 run");
    let (exact_nodes, exact_selection) =
        exact_runs.build_nodes(|i| accesskit::NodeId((i + 1) as u64));
    assert_eq!(exact_nodes.len(), 1);
    assert_eq!(exact_selection.anchor.node, exact_nodes[0].0);
    assert_eq!(exact_selection.anchor.character_index, RUN_CHARACTERS);
}

#[test]
fn a11y_text_runs_rejects_oversized_grapheme() {
    let mut oversized = String::from("a");
    for _ in 0..130 {
        oversized.push('\u{0301}');
    }
    assert!(A11yTextRuns::capture(&oversized, (0, 0), 1.0, |_| None).is_none());
}

#[test]
fn cursor_blink_policy_and_schedule_timing() {
    let policy =
        CursorBlink::blinking(Duration::from_millis(500)).with_idle_timeout(Duration::from_secs(5));
    assert_eq!(policy.interval(), Some(Duration::from_millis(500)));
    assert_eq!(policy.idle_timeout(), Some(Duration::from_secs(5)));
    assert!(!policy.is_steady());

    assert_eq!(
        compute_blink_delay(policy, false, Duration::ZERO),
        Some(Duration::from_millis(500))
    );
    assert_eq!(
        compute_blink_delay(policy, true, Duration::from_millis(100)),
        Some(Duration::from_millis(200))
    );
    assert_eq!(
        compute_blink_delay(policy, false, Duration::from_millis(4_800)),
        Some(Duration::from_millis(200))
    );
    assert_eq!(
        compute_blink_delay(policy, false, Duration::from_secs(5)),
        None
    );

    let steady = CursorBlink::blinking(Duration::ZERO).with_idle_timeout(Duration::from_secs(5));
    assert!(steady.is_steady());
    assert_eq!(steady.interval(), None);
    assert_eq!(steady.idle_timeout(), None);
    assert_eq!(steady.normalized(), CursorBlink::steady());
    assert_eq!(compute_blink_delay(steady, false, Duration::ZERO), None);
}
