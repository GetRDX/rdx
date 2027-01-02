use std::borrow::Cow;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation as _;
use zeroize::Zeroize as _;

pub(crate) const MASK_CHAR: char = '•';
const MAX_UNDO_HISTORY: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CharClass {
    Whitespace,
    Word,
    Punctuation,
}

fn classify_grapheme(grapheme: &str) -> CharClass {
    if grapheme.chars().all(char::is_whitespace) {
        CharClass::Whitespace
    } else if grapheme.chars().any(|ch| ch.is_alphanumeric() || ch == '_') {
        CharClass::Word
    } else {
        CharClass::Punctuation
    }
}

pub(crate) fn sanitize_single_line(text: &str) -> Cow<'_, str> {
    if text.contains(['\r', '\n']) {
        Cow::Owned(text.replace(['\r', '\n'], ""))
    } else {
        Cow::Borrowed(text)
    }
}

#[derive(Clone)]
struct Snapshot {
    text: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
}

pub(crate) struct TextBuffer {
    text: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    masked: bool,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
}

impl Drop for TextBuffer {
    fn drop(&mut self) {
        if self.masked {
            self.zeroize_secrets();
        }
    }
}

impl TextBuffer {
    pub(crate) fn new(masked: bool) -> Self {
        Self {
            text: String::new(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            masked,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    fn zeroize_secrets(&mut self) {
        self.text.zeroize();
        for entry in &mut self.undo_stack {
            entry.text.zeroize();
        }
        for entry in &mut self.redo_stack {
            entry.text.zeroize();
        }
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn is_masked(&self) -> bool {
        self.masked
    }

    pub(crate) fn set_masked(&mut self, masked: bool) {
        if self.masked && !masked {
            for entry in &mut self.undo_stack {
                entry.text.zeroize();
            }
            for entry in &mut self.redo_stack {
                entry.text.zeroize();
            }
            self.undo_stack.clear();
            self.redo_stack.clear();
        }
        self.masked = masked;
    }

    pub(crate) fn selected_range(&self) -> Range<usize> {
        self.selected_range.clone()
    }

    pub(crate) fn is_selection_reversed(&self) -> bool {
        self.selection_reversed
    }

    pub(crate) fn selection_endpoints(&self) -> (usize, usize) {
        if self.selection_reversed {
            (self.selected_range.end, self.selected_range.start)
        } else {
            (self.selected_range.start, self.selected_range.end)
        }
    }

    pub(crate) fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    pub(crate) fn marked_range(&self) -> Option<Range<usize>> {
        self.marked_range.clone()
    }

    pub(crate) fn display_text(&self) -> Cow<'_, str> {
        if !self.masked {
            return Cow::Borrowed(&self.text);
        }
        let count = self.text.graphemes(true).count();
        let mut masked = String::with_capacity(count * MASK_CHAR.len_utf8());
        for _ in 0..count {
            masked.push(MASK_CHAR);
        }
        Cow::Owned(masked)
    }

    pub(crate) fn byte_to_display_offset(&self, byte_offset: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(byte_offset);
        if !self.masked {
            return clamped;
        }
        let graphemes = self
            .text
            .grapheme_indices(true)
            .take_while(|(start, _)| *start < clamped)
            .count();
        graphemes * MASK_CHAR.len_utf8()
    }

    pub(crate) fn display_to_byte_offset(&self, display_offset: usize) -> usize {
        if !self.masked {
            return self.snap_to_grapheme_boundary(display_offset);
        }
        let grapheme_index = display_offset / MASK_CHAR.len_utf8();
        self.text
            .grapheme_indices(true)
            .nth(grapheme_index)
            .map(|(idx, _)| idx)
            .unwrap_or(self.text.len())
    }

    fn clamp_to_char_boundary(&self, offset: usize) -> usize {
        let mut clamped = offset.min(self.text.len());
        while clamped > 0 && !self.text.is_char_boundary(clamped) {
            clamped -= 1;
        }
        clamped
    }

    fn snap_to_grapheme_boundary(&self, offset: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(offset);
        if clamped == self.text.len() {
            return clamped;
        }
        let mut best = 0;
        let mut best_dist = clamped;
        for (idx, grapheme) in self.text.grapheme_indices(true) {
            let start_dist = clamped.abs_diff(idx);
            if start_dist <= best_dist {
                best = idx;
                best_dist = start_dist;
            }
            let end = idx + grapheme.len();
            let end_dist = clamped.abs_diff(end);
            if end_dist < best_dist {
                best = end;
                best_dist = end_dist;
            }
            if idx > clamped {
                break;
            }
        }
        best
    }

    pub(crate) fn previous_grapheme_boundary(&self, offset: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(offset);
        self.text
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < clamped).then_some(idx))
            .unwrap_or(0)
    }

    pub(crate) fn next_grapheme_boundary(&self, offset: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(offset);
        self.text
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > clamped).then_some(idx))
            .unwrap_or(self.text.len())
    }

    pub(crate) fn previous_word_boundary(&self, offset: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(offset);
        if clamped == 0 {
            return 0;
        }
        if self.masked {
            return 0;
        }
        let mut iter = self
            .text
            .grapheme_indices(true)
            .take_while(|(idx, _)| *idx < clamped)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .peekable();
        while let Some(&(_, grapheme)) = iter.peek() {
            if classify_grapheme(grapheme) == CharClass::Whitespace {
                iter.next();
            } else {
                break;
            }
        }
        let Some((mut boundary, first)) = iter.next() else {
            return 0;
        };
        let target_class = classify_grapheme(first);
        for (idx, grapheme) in iter {
            if classify_grapheme(grapheme) == target_class {
                boundary = idx;
            } else {
                break;
            }
        }
        boundary
    }

    pub(crate) fn next_word_boundary(&self, offset: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(offset);
        if clamped >= self.text.len() {
            return self.text.len();
        }
        if self.masked {
            return self.text.len();
        }
        let mut iter = self
            .text
            .grapheme_indices(true)
            .skip_while(|(idx, grapheme)| idx + grapheme.len() <= clamped)
            .peekable();
        while let Some(&(_, grapheme)) = iter.peek() {
            if classify_grapheme(grapheme) == CharClass::Whitespace {
                iter.next();
            } else {
                break;
            }
        }
        let Some((start, first)) = iter.next() else {
            return self.text.len();
        };
        let mut boundary = start + first.len();
        let target_class = classify_grapheme(first);
        for (idx, grapheme) in iter {
            if classify_grapheme(grapheme) == target_class {
                boundary = idx + grapheme.len();
            } else {
                break;
            }
        }
        boundary
    }

    pub(crate) fn word_range_at(&self, offset: usize) -> Range<usize> {
        if self.text.is_empty() {
            return 0..0;
        }
        if self.masked {
            return 0..self.text.len();
        }
        let clamped = self.clamp_to_char_boundary(offset);
        let graphemes: Vec<(usize, &str)> = self.text.grapheme_indices(true).collect();
        let pivot = graphemes
            .iter()
            .position(|(idx, g)| clamped >= *idx && clamped < *idx + g.len())
            .unwrap_or(graphemes.len() - 1);
        let target_class = classify_grapheme(graphemes[pivot].1);
        let mut start_idx = pivot;
        while start_idx > 0 && classify_grapheme(graphemes[start_idx - 1].1) == target_class {
            start_idx -= 1;
        }
        let mut end_idx = pivot;
        while end_idx + 1 < graphemes.len()
            && classify_grapheme(graphemes[end_idx + 1].1) == target_class
        {
            end_idx += 1;
        }
        let start = graphemes[start_idx].0;
        let end = graphemes[end_idx].0 + graphemes[end_idx].1.len();
        start..end
    }

    pub(crate) fn offset_from_utf16(&self, utf16_offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.text.chars() {
            if utf16_count >= utf16_offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    pub(crate) fn offset_to_utf16(&self, utf8_offset: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(utf8_offset);
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.text.chars() {
            if utf8_count >= clamped {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    pub(crate) fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    pub(crate) fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        let start = self.offset_from_utf16(range_utf16.start);
        let end = self.offset_from_utf16(range_utf16.end);
        if start <= end { start..end } else { end..start }
    }

    pub(crate) fn len_utf16(&self) -> usize {
        self.text.encode_utf16().count()
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            text: self.text.clone(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
        }
    }

    fn push_undo(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            let mut removed = self.undo_stack.remove(0);
            if self.masked {
                removed.text.zeroize();
            }
        }
        self.undo_stack.push(self.snapshot());
        if self.masked {
            for entry in &mut self.redo_stack {
                entry.text.zeroize();
            }
        }
        self.redo_stack.clear();
    }

    pub(crate) fn move_to(&mut self, offset: usize) -> bool {
        let target = self.snap_to_grapheme_boundary(offset);
        let changed = self.selected_range != (target..target) || self.selection_reversed;
        self.selected_range = target..target;
        self.selection_reversed = false;
        changed
    }

    pub(crate) fn select_to(&mut self, offset: usize) -> bool {
        let target = self.snap_to_grapheme_boundary(offset);
        let before = (self.selected_range.clone(), self.selection_reversed);
        if self.selection_reversed {
            self.selected_range.start = target;
        } else {
            self.selected_range.end = target;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        if self.selected_range.is_empty() {
            self.selection_reversed = false;
        }
        before != (self.selected_range.clone(), self.selection_reversed)
    }

    pub(crate) fn select_range(&mut self, range: Range<usize>, reversed: bool) -> bool {
        let start = self.clamp_to_char_boundary(range.start);
        let end = self.clamp_to_char_boundary(range.end);
        let normalized = if start <= end { start..end } else { end..start };
        let reversed = reversed && !normalized.is_empty();
        let changed = self.selected_range != normalized || self.selection_reversed != reversed;
        self.selected_range = normalized;
        self.selection_reversed = reversed;
        changed
    }

    pub(crate) fn select_all(&mut self) -> bool {
        self.select_range(0..self.text.len(), false)
    }

    pub(crate) fn move_left(&mut self) -> bool {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_grapheme_boundary(self.cursor_offset()))
        } else {
            self.move_to(self.selected_range.start)
        }
    }

    pub(crate) fn move_right(&mut self) -> bool {
        if self.selected_range.is_empty() {
            self.move_to(self.next_grapheme_boundary(self.cursor_offset()))
        } else {
            self.move_to(self.selected_range.end)
        }
    }

    pub(crate) fn select_left(&mut self) -> bool {
        self.select_to(self.previous_grapheme_boundary(self.cursor_offset()))
    }

    pub(crate) fn select_right(&mut self) -> bool {
        self.select_to(self.next_grapheme_boundary(self.cursor_offset()))
    }

    pub(crate) fn move_word_left(&mut self) -> bool {
        self.move_to(self.previous_word_boundary(self.cursor_offset()))
    }

    pub(crate) fn move_word_right(&mut self) -> bool {
        self.move_to(self.next_word_boundary(self.cursor_offset()))
    }

    pub(crate) fn select_word_left(&mut self) -> bool {
        self.select_to(self.previous_word_boundary(self.cursor_offset()))
    }

    pub(crate) fn select_word_right(&mut self) -> bool {
        self.select_to(self.next_word_boundary(self.cursor_offset()))
    }

    pub(crate) fn move_home(&mut self) -> bool {
        self.move_to(0)
    }

    pub(crate) fn move_end(&mut self) -> bool {
        self.move_to(self.text.len())
    }

    pub(crate) fn select_to_start(&mut self) -> bool {
        self.select_to(0)
    }

    pub(crate) fn select_to_end(&mut self) -> bool {
        self.select_to(self.text.len())
    }

    pub(crate) fn set_value(&mut self, value: &str) {
        let clean = sanitize_single_line(value);
        if self.masked {
            self.zeroize_secrets();
        }
        self.text.clear();
        self.text.push_str(&clean);
        let len = self.text.len();
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.marked_range = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
    }

    pub(crate) fn replace_all(&mut self, value: &str) -> bool {
        let clean = sanitize_single_line(value);
        if self.text == clean.as_ref() && self.marked_range.is_none() {
            let len = self.text.len();
            self.selected_range = len..len;
            self.selection_reversed = false;
            return false;
        }
        self.push_undo();
        if self.masked {
            self.text.zeroize();
        }
        self.text.clear();
        self.text.push_str(&clean);
        let len = self.text.len();
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.marked_range = None;
        true
    }

    pub(crate) fn replace_range(&mut self, range: Option<Range<usize>>, new_text: &str) -> bool {
        let range = range
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        let start = self.clamp_to_char_boundary(range.start);
        let end = self.clamp_to_char_boundary(range.end);
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let clean = sanitize_single_line(new_text);
        let had_mark = self.marked_range.take().is_some();
        if start == end && clean.is_empty() && !had_mark {
            return false;
        }
        self.push_undo();
        self.text.replace_range(start..end, &clean);
        let caret = start + clean.len();
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        true
    }

    pub(crate) fn replace_and_mark(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        new_selected_utf16: Option<Range<usize>>,
    ) -> bool {
        let range = range
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        let start = self.clamp_to_char_boundary(range.start);
        let end = self.clamp_to_char_boundary(range.end);
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let clean = sanitize_single_line(new_text);
        if self.marked_range.is_none() && (start != end || !clean.is_empty()) {
            self.push_undo();
        }
        let old_segment_changed = &self.text[start..end] != clean.as_ref();
        self.text.replace_range(start..end, &clean);
        if clean.is_empty() {
            self.marked_range = None;
        } else {
            self.marked_range = Some(start..start + clean.len());
        }
        let insertion_start_utf16 = self.offset_to_utf16(start);
        let inserted_len_utf16 = clean.encode_utf16().count();
        self.selected_range = new_selected_utf16
            .map(|sel| {
                let s = insertion_start_utf16 + sel.start.min(inserted_len_utf16);
                let e = insertion_start_utf16 + sel.end.min(inserted_len_utf16);
                self.range_from_utf16(&(s..e))
            })
            .unwrap_or_else(|| start + clean.len()..start + clean.len());
        self.selection_reversed = false;
        old_segment_changed
    }

    pub(crate) fn unmark(&mut self) -> bool {
        self.marked_range.take().is_some()
    }

    pub(crate) fn backspace(&mut self) -> bool {
        if self.selected_range.is_empty() {
            let cursor = self.cursor_offset();
            let prev = self.previous_grapheme_boundary(cursor);
            if prev == cursor {
                return false;
            }
            self.selected_range = prev..cursor;
            self.selection_reversed = false;
        }
        self.replace_range(None, "")
    }

    pub(crate) fn delete(&mut self) -> bool {
        if self.selected_range.is_empty() {
            let cursor = self.cursor_offset();
            let next = self.next_grapheme_boundary(cursor);
            if next == cursor {
                return false;
            }
            self.selected_range = cursor..next;
            self.selection_reversed = false;
        }
        self.replace_range(None, "")
    }

    pub(crate) fn delete_to_beginning_of_line(&mut self) -> bool {
        if !self.selected_range.is_empty() {
            return self.replace_range(None, "");
        }
        let cursor = self.cursor_offset();
        if cursor == 0 {
            return false;
        }
        self.replace_range(Some(0..cursor), "")
    }

    pub(crate) fn delete_to_end_of_line(&mut self) -> bool {
        if !self.selected_range.is_empty() {
            return self.replace_range(None, "");
        }
        let cursor = self.cursor_offset();
        let len = self.text.len();
        if cursor >= len {
            return false;
        }
        self.replace_range(Some(cursor..len), "")
    }

    pub(crate) fn delete_previous_word(&mut self) -> bool {
        if !self.selected_range.is_empty() {
            return self.replace_range(None, "");
        }
        let cursor = self.cursor_offset();
        let prev = self.previous_word_boundary(cursor);
        if prev == cursor {
            return false;
        }
        self.replace_range(Some(prev..cursor), "")
    }

    pub(crate) fn delete_next_word(&mut self) -> bool {
        if !self.selected_range.is_empty() {
            return self.replace_range(None, "");
        }
        let cursor = self.cursor_offset();
        let next = self.next_word_boundary(cursor);
        if next == cursor {
            return false;
        }
        self.replace_range(Some(cursor..next), "")
    }

    pub(crate) fn copyable_selection(&self) -> Option<&str> {
        if self.masked || self.selected_range.is_empty() {
            return None;
        }
        Some(&self.text[self.selected_range.clone()])
    }

    pub(crate) fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.redo_stack.push(current);
        if self.masked {
            self.text.zeroize();
        }
        self.text = prev.text;
        self.selected_range = prev.selected_range;
        self.selection_reversed = prev.selection_reversed;
        self.marked_range = None;
        true
    }

    pub(crate) fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.undo_stack.push(current);
        if self.masked {
            self.text.zeroize();
        }
        self.text = next.text;
        self.selected_range = next.selected_range;
        self.selection_reversed = next.selection_reversed;
        self.marked_range = None;
        true
    }
}
