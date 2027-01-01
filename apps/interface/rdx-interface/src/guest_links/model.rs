//! What the Guest Links page draws and where the keyboard goes as it changes, decided apart from
//! GPUI from what the hub says ([`rdx_app_chrome::hub::Hub::guest_view`]; the arming model is
//! the module doc of `rdx_app_chrome::hub::guest`).
//!
//! Creating a link opens this screen to whoever holds it, and turning one off or revoking it
//! disconnects whoever uses it, so the page's buttons send only the hub's two-press acts for
//! them: a first press arms (`ArmCreate`, `ArmTurnOff`, `ArmRevoke`), the armed block's second
//! button confirms (`ConfirmCreate`, `ConfirmTurnOff`, `ConfirmRevoke`) and is enabled only
//! once the hub says the arm has settled, and Cancel takes the arm away (`CancelGuestArm`). No
//! button sends `CreateLink`, `Revoke` or `TurnOffLink`. An act the hub's view names that is not
//! one of the page's is not drawn at all.
//!
//! A stop that has gone unanswered for long (`LinkView::Stopping { is_stalled: true }`) gets no
//! Retry, only the words that it is still going: the stop is used up by its first send, which
//! closed the bridge's input, and the link's thread ends the link once the bridge ends, so
//! sending it again could not help.
//!
//! The link's address is its bearer secret: nothing here holds it. The page draws it from the
//! view, and its accessible name is `GUEST_LINK_ADDRESS`, never the address.

use crate::kit::Voice;
use crate::told::voice_of;
use rdx_app_chrome::hub::{
    Act, ArmTarget, ArmView, GuestGate, GuestStatus, GuestView, LinkRow, LinkView, Mark, Reading,
    Toast,
};
use rdx_words::{app, app_shell as words, interface};

/// A control of the page that takes the keyboard. The page keeps a focus handle for each for
/// its life.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Control {
    /// Retry beside the page's status line.
    Retry,
    CopyLink,
    /// "Turn Off Link…", the first press.
    TurnOffArm,
    /// The armed block's two buttons; one arm stands at a time.
    Cancel,
    Confirm,
    /// Sign In or See Plans, beside why creating waits.
    Gate,
    Duration(usize),
    Pointer,
    Sound,
    Mic,
    /// "Create Link…", the first press.
    CreateArm,
    /// Retry beside the list's line.
    ListRetry,
    /// "Revoke…" of the listed link of this id.
    Revoke(String),
}

/// A heading of the page, which takes the keyboard from code only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Heading {
    Page,
    Create,
    Links,
}

/// Where the keyboard goes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Control(Control),
    Heading(Heading),
    /// The listed link of this id, a Tab stop that reads its name and state: where the keyboard
    /// waits while that link's revoke is under way, since its disabled Revoke… cannot hold it,
    /// and where it lands once a revoke that went through leaves no Revoke… to keep it.
    Row(String),
    Paste,
}

/// A button as drawn: its control, its words, what a press sends (None: drawn disabled, out of
/// the Tab order), and whether it takes the accent. `spoken` is its accessible name where that
/// says more than its label (Revoke… names its link); None: the label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
    pub control: Control,
    pub label: String,
    pub spoken: Option<String>,
    pub act: Option<Act>,
    pub is_accent: bool,
}

impl Button {
    /// The name a screen reader says for the button.
    pub fn name(&self) -> &str {
        self.spoken.as_deref().unwrap_or(&self.label)
    }
}

/// A status line: its square mark, its words, and whether it is a live region.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub mark: Mark,
    pub words: String,
    pub is_live: bool,
}

/// An inline confirmation card for a destructive guest-link action: question, effect, and
/// Cancel / Confirm buttons right below.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Armed {
    pub question: String,
    pub effect: String,
    pub announcement: String,
    pub cancel: Button,
    pub confirm: Button,
}

/// A line of the page or the list with its retry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub line: Line,
    pub retry: Option<Button>,
}

/// The page's one inverted block, while a link is up, coming up or being turned off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Now {
    pub line: Line,
    /// The address is drawn (from the view) with its note under it.
    pub has_address: bool,
    pub copy: Option<Button>,
    /// "Turn Off Link…", or the stop sent again; None where the armed block stands.
    pub turn_off: Option<Button>,
    pub armed: Option<Armed>,
    /// HOST-SUPPLIED: the host's last line.
    pub host_line: Option<String>,
}

/// Why creating waits, with what it offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gate {
    pub sentence: String,
    pub button: Option<Button>,
}

/// A radio or a switch as drawn: its button (what choosing it sends) and whether it is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub button: Button,
    pub is_on: bool,
}

/// The create section, while no link is up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Create {
    /// How the last link ended.
    pub ended: Option<Line>,
    pub gate: Option<Gate>,
    pub durations: Vec<Choice>,
    pub pointer: Choice,
    pub pointer_note: Option<&'static str>,
    pub sound: Choice,
    pub mic: Option<Choice>,
    /// "Create Link" primary action button.
    pub arm: Button,
}

/// One listed link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    /// HOST-SUPPLIED: the computer it shares.
    pub computer: String,
    pub detail: String,
    /// The row's accessible name: its computer, its status and what it grants and when.
    pub spoken: String,
    pub status: Line,
    /// "Revoke…" of a live link, drawn disabled while it cannot be armed; None where the armed
    /// block stands or the link is not live.
    pub revoke: Option<Button>,
    pub armed: Option<Armed>,
}

/// The "Your links" section.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Links {
    pub rows: Vec<Row>,
    /// The list read and holds none.
    pub is_empty: bool,
    /// A wait or a failure, under the rows.
    pub said: Option<Said>,
    /// HOST-SUPPLIED: what `rdx` said under the list.
    pub lines: Vec<String>,
}

/// What the page draws under its title, top to bottom.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    pub status: Option<Said>,
    pub now: Option<Now>,
    pub create: Option<Create>,
    pub links: Links,
}

impl Create {
    /// The duration Tab reaches, as a radio group has it: the one chosen where it can be
    /// chosen, else the first that can be. None where none can (they are drawn disabled and
    /// out of the Tab order). The others are reached with the arrow keys.
    pub fn tab_stop(&self) -> Option<usize> {
        let can_be_chosen = |choice: &Choice| choice.button.act.is_some();
        self.durations
            .iter()
            .position(|choice| choice.is_on && can_be_chosen(choice))
            .or_else(|| self.durations.iter().position(can_be_chosen))
    }
}

impl Shown {
    /// The page for `view`.
    pub fn of(view: &GuestView) -> Self {
        let is_up = !matches!(view.link, LinkView::Idle { .. });
        Self {
            status: status(&view.status),
            now: is_up.then(|| now(view)),
            create: (!is_up).then(|| create(view)),
            links: links(view),
        }
    }

    /// Every button the page draws, in screen order.
    pub fn every_button(&self) -> Vec<&Button> {
        let mut buttons: Vec<&Button> = Vec::new();
        buttons.extend(self.status.iter().filter_map(|said| said.retry.as_ref()));
        if let Some(now) = &self.now {
            buttons.extend(now.copy.iter().chain(now.turn_off.iter()));
            buttons.extend(armed_buttons(&now.armed));
        }
        if let Some(create) = &self.create {
            buttons.extend(create.gate.iter().filter_map(|gate| gate.button.as_ref()));
            buttons.extend(create.durations.iter().map(|choice| &choice.button));
            buttons.extend([&create.pointer.button, &create.sound.button]);
            buttons.extend(create.mic.iter().map(|choice| &choice.button));
            buttons.push(&create.arm);
        }
        for row in &self.links.rows {
            buttons.extend(row.revoke.iter());
            buttons.extend(armed_buttons(&row.armed));
        }
        buttons.extend(
            self.links
                .said
                .iter()
                .filter_map(|said| said.retry.as_ref()),
        );
        buttons
    }

    /// Whether `control` is drawn and can be pressed.
    pub fn is_enabled(&self, control: &Control) -> bool {
        self.every_button()
            .iter()
            .any(|button| button.control == *control && button.act.is_some())
    }

    /// The armed block that stands, if one does.
    pub fn armed(&self) -> Option<&Armed> {
        let now = self.now.as_ref().and_then(|now| now.armed.as_ref());
        let row = self.links.rows.iter().find_map(|row| row.armed.as_ref());
        now.or(row)
    }

    /// The first press whose button the standing armed block replaced.
    pub fn armed_by(&self) -> Option<Control> {
        if self.now.as_ref().is_some_and(|now| now.armed.is_some()) {
            return Some(Control::TurnOffArm);
        }
        self.links
            .rows
            .iter()
            .find(|row| row.armed.is_some())
            .map(|row| Control::Revoke(row.id.clone()))
    }
}

/// The armed block's two buttons, where it stands.
fn armed_buttons(armed: &Option<Armed>) -> impl Iterator<Item = &Button> {
    armed
        .iter()
        .flat_map(|armed| [&armed.cancel, &armed.confirm])
}

/// Why the keyboard may have to move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cause {
    /// This control's button was pressed.
    Pressed(Control),
    /// The page is drawn again (an arm ran out, a read landed, the link moved on).
    Redrawn,
}

/// Where the keyboard goes after `cause`, with `at` what holds it (None: nothing of the page),
/// `before` what the page drew before and `now` what it draws after. None: it stays.
pub fn focus_after(
    cause: &Cause,
    at: Option<&Target>,
    before: &Shown,
    now: &Shown,
) -> Option<Target> {
    if let Cause::Pressed(control) = cause
        && let Some(target) = after_press(control, before, now)
    {
        return Some(target);
    }
    // A press the hub did not take is judged as any other drawing.
    match at? {
        Target::Row(id) => after_row(id, before, now),
        Target::Heading(Heading::Page) if before.now.is_some() && now.now.is_none() => {
            Some(fallback(&Control::CreateArm, before, now))
        }
        Target::Heading(_) | Target::Paste => None,
        Target::Control(Control::Cancel | Control::Confirm) if now.armed().is_some() => None,
        Target::Control(Control::Cancel | Control::Confirm) => Some(match before.armed_by() {
            Some(arm) => fallback(&arm, before, now),
            None => Target::Heading(Heading::Page),
        }),
        Target::Control(control) if now.is_enabled(control) => None,
        Target::Control(control) => Some(fallback(control, before, now)),
    }
}

/// Where a press of `control` that the hub took puts the keyboard: into the arm it began, back
/// to what armed it as it is cancelled, and on with the link or the row a confirm sent.
fn after_press(control: &Control, before: &Shown, now: &Shown) -> Option<Target> {
    let is_armed = now.armed().is_some();
    match control {
        Control::CreateArm | Control::TurnOffArm | Control::Revoke(_) if is_armed => {
            Some(Target::Control(Control::Cancel))
        }
        Control::Cancel if !is_armed => Some(fallback(&before.armed_by()?, before, now)),
        Control::Confirm if !is_armed => match before.armed_by()? {
            Control::CreateArm => Some(fallback(&Control::TurnOffArm, before, now)),
            Control::Revoke(id) if is_listed(&id, now) => Some(Target::Row(id)),
            arm => Some(fallback(&arm, before, now)),
        },
        _ => None,
    }
}

/// The keyboard stays on the row of the link `id` for as long as the list holds it, live or
/// not: a read landing, or a revoke that went through, never pulls a person off a row they
/// tabbed to. A row the list no longer holds hands it on.
fn after_row(id: &str, before: &Shown, now: &Shown) -> Option<Target> {
    (!is_listed(id, now)).then(|| after_vanished(id, before, now))
}

fn is_listed(id: &str, now: &Shown) -> bool {
    now.links.rows.iter().any(|row| row.id == id)
}

/// Where the keyboard goes from the row of `id`, which the list no longer holds: the next row
/// after it (in the order drawn before) that the list still holds, else the list's heading.
fn after_vanished(id: &str, before: &Shown, now: &Shown) -> Target {
    before
        .links
        .rows
        .iter()
        .skip_while(|row| row.id != id)
        .skip(1)
        .find(|row| is_listed(&row.id, now))
        .map_or(Target::Heading(Heading::Links), |row| {
            Target::Row(row.id.clone())
        })
}

/// Where the keyboard goes from `control`, which is not offered now: itself where it is again,
/// else what stands nearest it on the page.
fn fallback(control: &Control, before: &Shown, now: &Shown) -> Target {
    let first_enabled = |controls: &[Control]| {
        controls
            .iter()
            .find(|control| now.is_enabled(control))
            .cloned()
            .map(Target::Control)
    };
    let create = || {
        first_enabled(&[Control::CreateArm]).or_else(|| {
            now.create
                .is_some()
                .then_some(Target::Heading(Heading::Create))
        })
    };
    let link = || first_enabled(&[Control::TurnOffArm]);
    let page = Target::Heading(Heading::Page);
    match control {
        Control::Revoke(id) => first_enabled(std::slice::from_ref(control))
            .or_else(|| is_listed(id, now).then(|| Target::Row(id.clone())))
            .unwrap_or_else(|| after_vanished(id, before, now)),
        Control::CopyLink | Control::TurnOffArm => link().or_else(create).unwrap_or(page),
        Control::Gate
        | Control::Duration(_)
        | Control::Pointer
        | Control::Sound
        | Control::Mic
        | Control::CreateArm => create().or_else(link).unwrap_or(page),
        Control::ListRetry => Target::Heading(Heading::Links),
        Control::Retry | Control::Cancel | Control::Confirm => page,
    }
}

fn button(control: Control, label: &str, act: Option<Act>) -> Button {
    Button {
        control,
        label: label.to_owned(),
        spoken: None,
        act,
        is_accent: false,
    }
}

fn line(mark: Mark, words: &str, is_live: bool) -> Line {
    Line {
        mark,
        words: words.to_owned(),
        is_live,
    }
}

/// A retry of `control`, where `act` is the hub's Refresh; any other act it names is not
/// offered.
fn retry(control: Control, act: &Act) -> Option<Button> {
    (*act == Act::Refresh).then(|| button(control, words::RETRY, Some(Act::Refresh)))
}

fn status(status: &GuestStatus) -> Option<Said> {
    let (line, retry) = match status {
        GuestStatus::Quiet | GuestStatus::Read { failure: None } => return None,
        GuestStatus::Waiting => (line(Mark::Progress, words::WORKING, false), None),
        GuestStatus::Still { retry: act } => (
            line(Mark::Progress, words::STILL_LOADING, false),
            retry(Control::Retry, act),
        ),
        GuestStatus::Failed {
            sentence,
            retry: act,
        } => (
            line(Mark::Failure, sentence, true),
            retry(Control::Retry, act),
        ),
        GuestStatus::Read {
            failure: Some(sentence),
        } => (
            line(Mark::Failure, sentence, true),
            retry(Control::Retry, &Act::Refresh),
        ),
    };
    Some(Said { line, retry })
}

/// An inline confirmation card for `target`: Cancel and Confirm (accent), immediately enabled.
fn armed(
    arm: Option<&ArmView>,
    target: &ArmTarget,
    question: String,
    effect: &str,
    (label, confirm): (&str, Act),
) -> Option<Armed> {
    let _ = arm.filter(|arm| arm.target == *target)?;
    Some(Armed {
        announcement: words::armed_announcement(&question, effect, label),
        question,
        effect: effect.to_owned(),
        cancel: button(Control::Cancel, app::CANCEL, Some(Act::CancelGuestArm)),
        confirm: Button {
            is_accent: true,
            ..button(Control::Confirm, label, Some(confirm))
        },
    })
}

fn now(view: &GuestView) -> Now {
    let armed = armed(
        view.arm.as_ref(),
        &ArmTarget::TurnOff,
        words::TURN_OFF_LINK_QUESTION.to_owned(),
        words::TURN_OFF_LINK_EFFECT,
        (words::TURN_OFF_NOW, Act::ConfirmTurnOff),
    );
    let arm = button(
        Control::TurnOffArm,
        words::TURN_OFF_LINK_ARM,
        view.can_arm_turn_off.then_some(Act::ArmTurnOff),
    );
    let (line, has_address, host_line, turn_off) = match &view.link {
        LinkView::Preparing { lines } => (
            line(Mark::Progress, words::LINK_PREPARING, true),
            false,
            lines.last().cloned(),
            arm,
        ),
        LinkView::Live { line: said, .. } => (
            line(Mark::Ok, words::LINK_LIVE, true),
            true,
            said.clone(),
            arm,
        ),
        LinkView::Stopping { is_stalled } => {
            let said = if *is_stalled {
                words::LINK_STILL_STOPPING
            } else {
                words::LINK_STOPPING
            };
            let retry = if *is_stalled {
                button(Control::TurnOffArm, words::RETRY, Some(Act::TurnOffLink))
            } else {
                button(Control::TurnOffArm, words::TURN_OFF_LINK_ARM, None)
            };
            (line(Mark::Progress, said, true), false, None, retry)
        }
        LinkView::Idle { .. } => (line(Mark::Idle, words::LINK_ENDED, false), false, None, arm),
    };
    Now {
        line,
        has_address,
        copy: has_address.then(|| Button {
            is_accent: true,
            ..button(Control::CopyLink, words::COPY_LINK, Some(Act::CopyLink))
        }),
        turn_off: armed.is_none().then_some(turn_off),
        armed,
        host_line,
    }
}

/// Whether the link was being turned off in this window, given whether it was when the page
/// last drew and the link it draws now. Only the Turn Off Now press puts the hub's link into
/// `Stopping`, so a link that goes idle with this set ended out of that press; one that goes
/// idle without it ended by itself (it expired, or the host or the relay ended it). A new link
/// clears it, and an idle page keeps it over redraws.
pub fn was_stopping(was_stopping: bool, link: &LinkView) -> bool {
    match link {
        LinkView::Stopping { .. } => true,
        LinkView::Preparing { .. } | LinkView::Live { .. } => false,
        LinkView::Idle { .. } => was_stopping,
    }
}

fn create(view: &GuestView) -> Create {
    let options = &view.options;
    let change = |act: Act| options.can_change.then_some(act);
    let durations = options
        .durations
        .iter()
        .enumerate()
        .map(|(index, words)| Choice {
            button: button(
                Control::Duration(index),
                words,
                change(Act::GuestDuration(index)),
            ),
            is_on: index == options.duration,
        })
        .collect();
    let input_on = options.input && !options.is_host_elevated;
    let ended = match &view.link {
        LinkView::Idle {
            ended: Some((ok, said)),
        } => Some(line(
            if *ok { Mark::Idle } else { Mark::Failure },
            said,
            true,
        )),
        _ => None,
    };
    Create {
        ended,
        gate: view.gate.as_ref().map(gate),
        durations,
        pointer: Choice {
            button: button(
                Control::Pointer,
                words::GUEST_CONTROL,
                (options.can_change && !options.is_host_elevated)
                    .then_some(Act::GuestControl(!input_on)),
            ),
            is_on: input_on,
        },
        pointer_note: options
            .is_host_elevated
            .then_some(words::GUEST_CONTROL_ELEVATED_NOTE),
        sound: Choice {
            button: button(
                Control::Sound,
                words::GUEST_SOUND,
                change(Act::GuestSound(!options.audio)),
            ),
            is_on: options.audio,
        },
        mic: options.mic.map(|mic| {
            let on = input_on && mic;
            Choice {
                button: button(
                    Control::Mic,
                    rdx_words::mic::GUEST_MIC_LABEL,
                    (options.can_change && input_on).then_some(Act::GuestMic(!on)),
                ),
                is_on: on,
            }
        }),
        arm: Button {
            is_accent: true,
            ..button(
                Control::CreateArm,
                words::CREATE_LINK,
                view.can_arm_create.then_some(Act::CreateLink),
            )
        },
    }
}

/// Why creating waits, with an actionable button where a page or browser link can unblock it.
fn gate(gate: &GuestGate) -> Gate {
    let (sentence, offered) = match gate {
        GuestGate::NotOnThisPlatform { sentence } => (*sentence, None),
        GuestGate::NotHosting { sentence, act }
        | GuestGate::NeedsScreenRecording { sentence, act } => (
            *sentence,
            (*act == Act::GoToThisPc).then_some((interface::OPEN_THIS_COMPUTER, Act::GoToThisPc)),
        ),
        GuestGate::SignIn { sentence, act } => (
            *sentence,
            (*act == Act::GoToAccount).then_some((words::SIGN_IN, Act::GoToAccount)),
        ),
        GuestGate::Locked { hint, act } => (
            *hint,
            (*act == Act::SeePlans).then_some((words::SEE_PLANS, Act::SeePlans)),
        ),
    };
    Gate {
        sentence: sentence.to_owned(),
        button: offered.map(|(label, act)| button(Control::Gate, label, Some(act))),
    }
}

fn links(view: &GuestView) -> Links {
    let (rows, said) = match &view.list {
        Reading::Quiet => (None, None),
        Reading::Waiting => (
            None,
            Some((line(Mark::Progress, words::WORKING, false), None)),
        ),
        Reading::Still => (
            None,
            Some((
                line(Mark::Progress, words::STILL_LOADING, false),
                retry(Control::ListRetry, &Act::Refresh),
            )),
        ),
        Reading::Got(rows) => (Some(rows), None),
        Reading::Failed { sentence, stale } => (
            stale.as_ref(),
            Some((
                line(Mark::Failure, sentence, true),
                retry(Control::ListRetry, &Act::Refresh),
            )),
        ),
    };
    Links {
        is_empty: matches!(&view.list, Reading::Got(rows) if rows.is_empty()),
        rows: rows
            .into_iter()
            .flatten()
            .map(|link| listed(link, view.arm.as_ref()))
            .collect(),
        said: said.map(|(line, retry)| Said { line, retry }),
        lines: view.list_lines.clone(),
    }
}

fn listed(link: &LinkRow, arm: Option<&ArmView>) -> Row {
    let armed = armed(
        arm,
        &ArmTarget::Revoke(link.id.clone()),
        words::revoke_link_question(&link.computer),
        words::REVOKE_LINK_EFFECT,
        (words::REVOKE_NOW, Act::ConfirmRevoke(link.id.clone())),
    );
    let revoke = (link.is_live && armed.is_none()).then(|| Button {
        spoken: Some(words::revoke_link_for(&link.computer)),
        ..button(
            Control::Revoke(link.id.clone()),
            words::REVOKE_ARM,
            link.can_arm_revoke.then(|| Act::ArmRevoke(link.id.clone())),
        )
    });
    let spoken = [&link.computer, &link.status, &link.detail]
        .into_iter()
        .filter(|part| !part.is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    Row {
        id: link.id.clone(),
        computer: link.computer.clone(),
        detail: link.detail.clone(),
        spoken,
        status: line(link.mark, &link.status, false),
        revoke,
        armed,
    }
}

/// The page's told line: what the hub told of a press on the page, or what Paste Guest Link or
/// the updater told while the page was on screen. A sentence replaces what was there and stays
/// until the next press on the page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToldLine {
    /// With the live class its words are said in.
    said: Option<(String, Mark, Voice)>,
}

impl ToldLine {
    /// A line of Paste Guest Link or of the updater, which a press asked for.
    pub fn tell(&mut self, words: &str, mark: Mark) {
        self.said = Some((words.to_owned(), mark, Voice::Told));
    }

    /// The hub's toast, in its mark and its live class: an arm that ran out is ambient.
    pub fn tell_toast(&mut self, toast: &Toast) {
        self.said = Some((toast.text.clone(), toast.mark, voice_of(toast.class)));
    }

    /// The live class the line's words are said in.
    pub fn class(&self) -> Voice {
        self.said.as_ref().map_or(Voice::Told, |(.., class)| *class)
    }

    pub fn clear(&mut self) {
        self.said = None;
    }

    /// Paste Guest Link ended: a line of progress goes, since the page may not be on screen
    /// when the end is told. Any other line stays. Whether the line went.
    pub fn end_progress(&mut self) -> bool {
        let is_progress = matches!(self.said, Some((_, Mark::Progress, _)));
        if is_progress {
            self.said = None;
        }
        is_progress
    }

    /// A line of progress whose end is told elsewhere (a check for updates that ends on its
    /// card) goes where the line still says `words`; a later sentence, another's progress
    /// included, stays. Whether the line went.
    pub fn end_progress_if(&mut self, words: &str) -> bool {
        let is_its_own = self.said.as_ref().is_some_and(|(said, ..)| said == words);
        if is_its_own {
            self.said = None;
        }
        is_its_own
    }

    /// The line to draw, a live one with its mark, or nothing while nothing is told.
    pub fn line(&self) -> Option<Line> {
        self.said
            .as_ref()
            .map(|(words, mark, _)| line(*mark, words, true))
    }
}

#[cfg(test)]
mod tests;
