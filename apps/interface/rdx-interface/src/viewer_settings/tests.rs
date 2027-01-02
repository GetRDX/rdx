//! The writer at the files it reads and saves: a folder of the test's own under the system's
//! temporary one, never the installed channel's. No test saves name sharing, which writes the
//! installed channel's choice.

use super::*;
use rdx_app_chrome::settings::SettingsChange;
use std::path::PathBuf;

/// A folder of this test's own under the system's temporary one, removed at the end.
struct Root(PathBuf);

impl Root {
    fn new(name: &str) -> Root {
        let path =
            std::env::temp_dir().join(format!("rdx-interface-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("a folder of the test's own");
        Root(path)
    }

    fn path(&self) -> String {
        self.0.to_str().expect("a UTF-8 path").to_owned()
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs the writer over `writes`, asked in that order, and gives what it told.
fn served(root: Option<String>, saving: Saving, writes: &[Write]) -> Vec<Told> {
    let (queue, queued) = async_channel::unbounded();
    for write in writes {
        queue.send_blocking(*write).expect("the queue is open");
    }
    drop(queue);
    let mut told = Vec::new();
    serve(root, saving, &queued, |said| {
        told.push(said);
        true
    });
    told
}

fn swap(is_on: bool) -> Write {
    Write::Save(Edit::Viewer(SettingsChange::ModifierSwap(is_on)))
}

fn modifier_swap(told: &Told) -> Option<bool> {
    match told {
        Told::Read(read) => Some(read.settings.modifier_swap),
        Told::Saved(Saved::Viewer(record)) => record.map(|record| record.modifier_swap),
        _ => None,
    }
}

/// The writer says first whether it found the folder; then each write is made in the order it
/// was asked, so a read asked after a save reads what the save wrote.
#[test]
fn the_writer_says_the_folder_then_makes_each_write_in_order() {
    let root = Root::new("viewer-settings-order");
    let told = served(
        Some(root.path()),
        Saving::Files,
        &[Write::Load, swap(true), Write::Load],
    );
    assert!(matches!(told.first(), Some(Told::Folder(true))));
    let swaps: Vec<Option<bool>> = told[1..].iter().map(modifier_swap).collect();
    assert_eq!(swaps, [Some(false), Some(true), Some(true)]);
}

/// With no settings folder the writer says so and makes nothing it was asked.
#[test]
fn with_no_folder_the_writer_says_so_and_makes_nothing() {
    let told = served(None, Saving::Files, &[Write::Load, swap(true)]);
    assert_eq!(told.len(), 1);
    assert!(matches!(told[0], Told::Folder(false)));
}

/// Under the save-failed fault every save answers not saved and the files keep what they held.
#[test]
fn a_refused_save_answers_not_saved_and_writes_nothing() {
    let root = Root::new("viewer-settings-refused");
    let told = served(
        Some(root.path()),
        Saving::Refused,
        &[swap(true), Write::Load],
    );
    assert!(matches!(told[1], Told::Saved(Saved::Viewer(None))));
    assert_eq!(modifier_swap(&told[2]), Some(false));
    assert!(!saved(Some(root.path())).modifier_swap);
}

/// `answered` says true exactly where what the page draws changed: the page disarms Reset All
/// on a self-change of the editor, so a missed true leaves a stale arm and a spurious one
/// disarms it for nothing.
#[test]
fn an_answer_says_changed_exactly_where_the_page_draws_something_else() {
    use rdx_app_chrome::settings_sheet::SettingId;
    use rdx_control::app_bridge::Answer;

    let read = || {
        Told::Read(Read {
            settings: rdx_app_chrome::settings::saved(None),
            quality: rdx_viewer_core::facade::DefaultQuality {
                mode: rdx_viewer_core::facade::QualityMode::Manual,
                priority: 2,
            },
            name_sharing: Some(false),
        })
    };
    let hevc = || Told::Codecs(Ok(Answer::DecodableCodecs { decodable: 0b010 }));
    let mut editor = ViewerSettingsEditor::new(Faults::default(), None);

    assert!(
        !editor.answered(Told::Folder(true)),
        "the folder found still draws the waiting face"
    );
    assert!(
        !editor.answered(hevc()),
        "codecs before the first read draw nothing"
    );
    assert!(editor.answered(read()), "the first read");
    assert!(
        !editor.answered(hevc()),
        "the same codecs again change no menu"
    );
    assert!(
        editor.answered(Told::Codecs(Err(rdx_control::app_bridge::Fault::Failed))),
        "codecs narrowing back to H.264 changes the menu"
    );
    assert!(editor.answered(hevc()), "codecs widening the menu");

    let switch = crate::settings::viewer::Press::Switch {
        id: SettingId::ModifierSwap,
        is_on: true,
    };
    assert!(editor.slot.press(&switch).is_some(), "a save is in flight");
    assert!(
        !editor.answered(read()),
        "a read the sheet drops while a save is in flight"
    );
    assert!(
        editor.answered(Told::Saved(Saved::Viewer(None))),
        "a failed save shows its line"
    );
}
