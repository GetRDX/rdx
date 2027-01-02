use gpui::{Bounds, Pixels, accesskit};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation as _;

pub(crate) const RUN_CHARACTERS: usize = u8::MAX as usize;

struct Run {
    text: String,
    character_lengths: Vec<u8>,
    word_starts: Vec<u8>,
    geometry: Option<(Vec<f32>, Vec<f32>)>,
    bounds: Option<accesskit::Rect>,
}

pub(crate) struct A11yTextRuns {
    runs: Vec<Run>,
    anchor: usize,
    focus: usize,
}

struct Grapheme<'a> {
    text: &'a str,
    is_word_start: bool,
    bounds: Option<Bounds<Pixels>>,
}

impl A11yTextRuns {
    pub(crate) fn capture(
        text: &str,
        selection: (usize, usize),
        scale: f32,
        bounds_of: impl Fn(Range<usize>) -> Option<Bounds<Pixels>>,
    ) -> Option<Self> {
        let graphemes = graphemes(text, &bounds_of);
        if graphemes
            .iter()
            .any(|g| g.text.len() > usize::from(u8::MAX))
        {
            return None;
        }
        let has_geometry = graphemes.iter().all(|g| g.bounds.is_some());
        let mut runs: Vec<Run> = graphemes
            .chunks(RUN_CHARACTERS)
            .map(|chunk| Run::new(chunk, has_geometry, scale))
            .collect();
        if runs.is_empty() {
            runs.push(Run::new(&[], false, scale));
        }
        Some(Self {
            runs,
            anchor: character_index(text, selection.0),
            focus: character_index(text, selection.1),
        })
    }

    pub(crate) fn build_nodes(
        self,
        mut make_id: impl FnMut(usize) -> accesskit::NodeId,
    ) -> (
        Vec<(accesskit::NodeId, accesskit::Node)>,
        accesskit::TextSelection,
    ) {
        let mut built = Vec::with_capacity(self.runs.len());
        let mut ids = Vec::with_capacity(self.runs.len());
        for (index, run) in self.runs.into_iter().enumerate() {
            let id = make_id(index);
            let mut node = accesskit::Node::new(accesskit::Role::TextRun);
            node.set_value(run.text);
            node.set_character_lengths(run.character_lengths);
            node.set_word_starts(run.word_starts);
            if let Some((positions, widths)) = run.geometry {
                node.set_character_positions(positions);
                node.set_character_widths(widths);
            }
            if let Some(bounds) = run.bounds {
                node.set_bounds(bounds);
            }
            built.push((id, node));
            ids.push(id);
        }
        let anchor = position(&ids, self.anchor);
        let focus = position(&ids, self.focus);
        (built, accesskit::TextSelection { anchor, focus })
    }

    pub(crate) fn push(self, builder: &mut gpui::A11ySubtreeBuilder) {
        let (nodes, selection) =
            self.build_nodes(|index| builder.synthetic_node_id(("rdx-text-run", index)));
        for (id, node) in nodes {
            builder.push_child(id, node);
        }
        builder.parent_node().set_text_selection(selection);
    }
}

impl Run {
    fn new(chunk: &[Grapheme<'_>], has_geometry: bool, scale: f32) -> Self {
        let text: String = chunk.iter().map(|g| g.text).collect();
        let character_lengths = chunk.iter().map(|g| g.text.len() as u8).collect();
        let word_starts = chunk
            .iter()
            .enumerate()
            .filter(|(_, g)| g.is_word_start)
            .map(|(index, _)| index as u8)
            .collect();
        let bounds: Option<Vec<Bounds<Pixels>>> =
            has_geometry.then(|| chunk.iter().filter_map(|g| g.bounds).collect());
        let run_bounds = bounds.as_ref().and_then(|all| union(all, scale));
        let geometry = bounds.zip(run_bounds).map(|(all, run)| {
            let positions = all
                .iter()
                .map(|b| f32::from(b.origin.x) * scale - run.x0 as f32)
                .collect();
            let widths = all
                .iter()
                .map(|b| f32::from(b.size.width) * scale)
                .collect();
            (positions, widths)
        });
        Self {
            text,
            character_lengths,
            word_starts,
            geometry,
            bounds: run_bounds,
        }
    }
}

fn graphemes<'a>(
    text: &'a str,
    bounds_of: &impl Fn(Range<usize>) -> Option<Bounds<Pixels>>,
) -> Vec<Grapheme<'a>> {
    let mut was_space = true;
    text.grapheme_indices(true)
        .map(|(start, grapheme)| {
            let is_space = grapheme.chars().all(char::is_whitespace);
            let is_word_start = was_space && !is_space && start != 0;
            was_space = is_space;
            Grapheme {
                text: grapheme,
                is_word_start,
                bounds: bounds_of(start..start + grapheme.len()),
            }
        })
        .collect()
}

fn character_index(text: &str, offset: usize) -> usize {
    text.grapheme_indices(true)
        .take_while(|(start, _)| *start < offset)
        .count()
}

fn position(ids: &[accesskit::NodeId], index: usize) -> accesskit::TextPosition {
    let run = (index / RUN_CHARACTERS).min(ids.len() - 1);
    accesskit::TextPosition {
        node: ids[run],
        character_index: index - run * RUN_CHARACTERS,
    }
}

fn union(all: &[Bounds<Pixels>], scale: f32) -> Option<accesskit::Rect> {
    let first = all.first()?;
    let mut rect = *first;
    for bounds in &all[1..] {
        rect = rect.union(bounds);
    }
    Some(accesskit::Rect {
        x0: f64::from(f32::from(rect.origin.x) * scale),
        y0: f64::from(f32::from(rect.origin.y) * scale),
        x1: f64::from(f32::from(rect.origin.x + rect.size.width) * scale),
        y1: f64::from(f32::from(rect.origin.y + rect.size.height) * scale),
    })
}
