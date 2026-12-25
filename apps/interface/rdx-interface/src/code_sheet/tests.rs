//! The code sheet's rules: which of This PC's blocks it draws, and what it says above them as the
//! hub's code comes, goes, expires or is refused.

use super::{CodeSheet, Line, pairing_section, without_pairing_section};
use rdx_app_chrome::hub::{Act, Block, Control, Progress, Tone};
use rdx_words::app_shell;

fn button(act: Act, is_accent: bool, enabled: bool) -> Control {
    Control::Button {
        act,
        label: "Press".into(),
        is_accent,
        enabled,
        hint: None,
        spoken: None,
    }
}

fn code(code: &str) -> Block {
    Block::Code {
        code: code.into(),
        note: "Type it on the other device.".into(),
        invitation: None,
    }
}

/// The pairing section as This PC gives it, with a code or none and Show Code usable or not.
fn section(shown: Option<&str>, can_ask: bool) -> Vec<Block> {
    let mut blocks: Vec<Block> = shown.map(code).into_iter().collect();
    let mut buttons = vec![button(Act::ResetAttempts, false, can_ask)];
    if shown.is_some() {
        buttons.push(button(Act::HideCode, false, true));
    }
    buttons.push(button(Act::ShowCode, true, can_ask));
    blocks.push(Block::Buttons(buttons));
    blocks
}

fn failure(text: &str) -> Block {
    Block::Paragraph {
        text: text.into(),
        tone: Tone::Failure,
    }
}

#[test]
fn the_sheet_draws_only_this_pcs_pairing_section_or_the_whole_wait() {
    let pairing = section(Some("ABCD-EFGH"), true);
    let mut page = vec![
        Block::Hero {
            title: "Hosting".into(),
            body: "Others can connect.".into(),
        },
        Block::Buttons(vec![button(Act::StopHosting, true, true)]),
        Block::Progress {
            title: "Stopping hosting".into(),
            note: None,
            state: Progress::Working,
            details: Vec::new(),
            expanded: false,
            controls: Vec::new(),
        },
        Block::Heading(app_shell::SECTION_WEB_CONNECT.into()),
        failure("A failure of another section."),
        Block::Heading(app_shell::SECTION_PAIRING.into()),
    ];
    page.extend(pairing.clone());
    page.push(Block::Heading(app_shell::SECTION_SAVED_PAIRINGS.into()));
    page.push(Block::Buttons(vec![button(Act::Refresh, false, true)]));
    assert_eq!(pairing_section(page.clone(), None), pairing);

    // This PC's own page shows the rest, its heading and code left to the sheet: the code is
    // drawn in one place only, and the next section keeps its heading.
    let mut rest = page.clone();
    let at = rest
        .iter()
        .position(
            |block| matches!(block, Block::Heading(text) if text == app_shell::SECTION_PAIRING),
        )
        .expect("the page holds the pairing section");
    rest.drain(at..=at + pairing.len());
    assert_eq!(without_pairing_section(page.clone()), rest);
    let waiting = vec![Block::Loading(app_shell::WORKING.into())];
    assert_eq!(without_pairing_section(waiting.clone()), waiting);

    // The status could not be read again, and the last one is kept: the section's buttons
    // wait, so the sheet says why with the page's own failure line and its Check Again, where
    // the hub drew them (This PC's end), above the section. Another failure is left out.
    let reason = "RDX couldn't reach this computer's host.";
    let stale = [
        failure(&format!("{reason}\nLast updated 2 minutes ago.")),
        Block::Buttons(vec![button(Act::Refresh, false, true)]),
    ];
    let mut failing = page;
    failing.extend(stale.clone());
    let mut said = stale.to_vec();
    said.extend(pairing.clone());
    assert_eq!(pairing_section(failing.clone(), Some(reason)), said);
    assert_eq!(
        pairing_section(failing, Some("Another sentence.")),
        pairing,
        "only the status's own failure"
    );

    // The status not read yet: no heading at all, so the wait, or its failure with its
    // Retry, is drawn whole.
    let waiting = vec![Block::Loading(app_shell::WORKING.into())];
    assert_eq!(pairing_section(waiting.clone(), None), waiting);
    let failed = vec![
        failure(reason),
        Block::Buttons(vec![button(Act::Refresh, false, true)]),
    ];
    assert_eq!(pairing_section(failed.clone(), Some(reason)), failed);

    // Headings, but none of them the pairing section's: nothing of another section is drawn.
    let other = vec![
        Block::Heading(app_shell::SECTION_SAVED_PAIRINGS.into()),
        Block::Buttons(vec![button(Act::Refresh, false, true)]),
    ];
    assert_eq!(pairing_section(other, None), Vec::new());
}

/// A code that leaves the screen by itself has expired; one the person put away with Done has
/// not, and neither has one that left with the hub's own sentence of why.
#[test]
fn a_code_that_leaves_by_itself_is_said_expired_and_no_other() {
    let shown = section(Some("ABCD-EFGH"), true);
    let gone = section(None, true);

    let mut sheet = CodeSheet::default();
    sheet.open();
    assert_eq!(sheet.line(&shown), Line::None);
    assert_eq!(sheet.line(&gone), Line::Expired);
    assert_eq!(sheet.line(&gone), Line::Expired, "it stays said");
    sheet.pressed(&Act::ShowCode, &gone);
    assert_eq!(sheet.line(&section(None, false)), Line::Asking);

    let mut done = CodeSheet::default();
    done.open();
    done.line(&shown);
    done.pressed(&Act::HideCode, &shown);
    assert_eq!(done.line(&gone), Line::None);

    // The hub withdrew the code and said why: its sentence, told before or after the drawing
    // without the code, and never Expired.
    let refused = "The code could not be shown on this computer.";
    let mut told_first = CodeSheet::default();
    told_first.open();
    told_first.line(&shown);
    told_first.told(refused.into(), false);
    assert_eq!(told_first.line(&gone), Line::Failed(refused.into()));
    let mut told_after = CodeSheet::default();
    told_after.open();
    told_after.line(&shown);
    told_after.line(&gone);
    told_after.told(refused.into(), false);
    assert_eq!(told_after.line(&gone), Line::Failed(refused.into()));

    // A sheet that closed and opened again knows nothing of the code before.
    sheet.close();
    sheet.open();
    assert_eq!(sheet.line(&gone), Line::None);
}

/// Asking lasts until the hub answers: a new code, its sentence, or Show Code usable again (an
/// ask the hub did not take). A refusal is the hub's sentence; a new ask clears it.
#[test]
fn an_ask_lasts_until_the_hub_answers_and_a_refusal_is_its_sentence() {
    let mut sheet = CodeSheet::default();
    sheet.open();
    let old = section(Some("ABCD-EFGH"), true);
    sheet.line(&old);
    sheet.pressed(&Act::ShowCode, &old);
    assert_eq!(
        sheet.line(&section(Some("ABCD-EFGH"), false)),
        Line::Asking,
        "New Code: the old code stays while the new one is asked for"
    );
    assert_eq!(sheet.line(&section(Some("JKMN-PQRS"), true)), Line::None);

    let mut refused = CodeSheet::default();
    refused.open();
    let none = section(None, true);
    refused.line(&none);
    refused.pressed(&Act::ShowCode, &none);
    assert_eq!(refused.line(&section(None, false)), Line::Asking);
    refused.told("This computer isn't hosting.".into(), false);
    assert_eq!(
        refused.line(&none),
        Line::Failed("This computer isn't hosting.".into())
    );
    refused.pressed(&Act::ShowCode, &none);
    assert_eq!(refused.line(&section(None, false)), Line::Asking);

    let mut untaken = CodeSheet::default();
    untaken.open();
    untaken.pressed(&Act::ShowCode, &none);
    assert_eq!(untaken.line(&none), Line::None, "Show Code is usable again");

    let mut reset = CodeSheet::default();
    reset.open();
    reset.pressed(&Act::ResetAttempts, &none);
    reset.told("Attempts reset.".into(), true);
    assert_eq!(reset.line(&none), Line::Said("Attempts reset.".into()));
}
