//! What the block renderer decides without a window: each control's place and identity (which
//! keeps its focus across a redraw), where focus goes when the focused control went away, what a
//! press sends to the hub, when a pairing code is told drawn, which blocks a now mark folds
//! together, and the armed block's rules: the keyboard to its Cancel as it appears, back to its
//! first press as it goes, and its Cancel sent when the keyboard leaves it while it stands; and
//! a form a press opens, whose first field takes the keyboard and whose going gives it back.
//! No rule moves the keyboard onto a second press or Reset Pairing Attempts by itself.

use rdx_app_chrome::hub::{Act, Block, Control, Field};
use zeroize::Zeroizing;

/// Where a control stands on its surface: its block, its place among that block's controls, and
/// for a menu the choice (0 for any other control).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    pub block: usize,
    pub control: usize,
    pub option: usize,
}

/// A control's identity across redraws: its place and its act with the state a switch or a
/// menu carries taken out, so turning a switch or choosing in a menu keeps the control (and its
/// focus), and another control at the same place is another control.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ControlKey {
    pub place: Place,
    act: Act,
}

impl ControlKey {
    fn of(place: Place, act: &Act) -> Self {
        Self {
            place,
            act: act.turned(false).chosen(0),
        }
    }
}

/// One thing a surface's controls give the keyboard: a switch, a button, or one choice of a menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stop {
    pub key: ControlKey,
    /// Tab reaches it: an enabled control, and of a menu only its choice.
    pub is_tab_stop: bool,
}

/// The controls a block holds, if it is one that holds them.
pub fn controls_of(block: &Block) -> &[Control] {
    match block {
        Block::Card { controls, .. }
        | Block::Buttons(controls)
        | Block::Progress { controls, .. } => controls,
        Block::Armed(armed) => &armed.controls,
        _ => &[],
    }
}

pub fn stops(blocks: &[Block]) -> Vec<Stop> {
    let mut stops = Vec::new();
    for (block, shown) in blocks.iter().enumerate() {
        let mut push_control = |control: usize, item: &Control| {
            let place = |option| Place {
                block,
                control,
                option,
            };
            match item {
                Control::Switch { act, enabled, .. } | Control::Button { act, enabled, .. } => {
                    stops.push(Stop {
                        key: ControlKey::of(place(0), act),
                        is_tab_stop: *enabled,
                    })
                }
                Control::Menu {
                    act,
                    items,
                    selected,
                    enabled,
                } => stops.extend((0..items.len()).map(|option| Stop {
                    key: ControlKey::of(place(option), act),
                    is_tab_stop: *enabled && option == *selected,
                })),
            }
        };
        if let Block::List { rows, .. } = shown {
            let mut control = 0;
            for row in rows {
                for item in &row.controls {
                    push_control(control, item);
                    control += 1;
                }
            }
        } else {
            for (control, item) in controls_of(shown).iter().enumerate() {
                push_control(control, item);
            }
        }
    }
    stops
}

/// Where focus goes once the control at `lost` went away with its block, among the controls Tab
/// reaches in the block that now stands at that place: the first at or after the lost one's
/// place, else the block's first. None: the surface's heading takes it. What [`is_kept_off`]
/// names is passed over; Tab still reaches it.
pub fn focus_after(lost: Place, now: &[Stop]) -> Option<Place> {
    let mut in_block = now
        .iter()
        .filter(|stop| {
            stop.is_tab_stop && !is_kept_off(&stop.key.act) && stop.key.place.block == lost.block
        })
        .map(|stop| stop.key.place);
    let first = in_block.clone().next();
    in_block
        .find(|place| place.control >= lost.control)
        .or(first)
}

/// What no rule moves the keyboard onto by itself, where a stray Space or Enter would press it:
/// Reset Pairing Attempts, which gives the host back its daily attempts, and an armed block's
/// second press, which does what the arm asked (so an armed block that slid into a lost place
/// gives the keyboard its Cancel).
fn is_kept_off(act: &Act) -> bool {
    matches!(
        act,
        Act::ResetAttempts | Act::ConfirmHost(_) | Act::ConfirmRestart
    )
}

/// What a drawing does to the keyboard that one of its surface's controls held as it began.
#[derive(Debug, PartialEq, Eq)]
pub enum Refocus {
    /// The control is still drawn (a disabled one too, which keeps focus it holds).
    Stays,
    /// The control went away: the control at this place takes the keyboard ([`focus_after`]).
    To(Place),
    /// The control went away and no control of the block now at its place can take it: the
    /// surface's own last resort does (a sheet's Close, the Welcome's heading).
    LastResort,
    /// A press opened a form: its first field takes the keyboard ([`form_refocus`]).
    Field(Field),
}

/// What the drawing whose stops are `now` does to the keyboard that `held` held as it began. A
/// control that simply stops being drawn raises no focus-lost event the owner could act on, so
/// each drawing asks this.
pub fn refocus(held: &ControlKey, now: &[Stop]) -> Refocus {
    if now.iter().any(|stop| stop.key == *held) {
        return Refocus::Stays;
    }
    focus_after(held.place, now).map_or(Refocus::LastResort, Refocus::To)
}

/// What Enter in `field` presses: the first
/// enabled accent button of the first row of buttons after the field. None: Enter presses
/// nothing (no such row, or none of its buttons is an enabled accent one).
pub fn enter_presses(blocks: &[Block], field: Field) -> Option<&Control> {
    let at = blocks
        .iter()
        .position(|block| matches!(block, Block::Field { field: drawn, .. } if *drawn == field))?;
    let row = blocks[at + 1..].iter().find_map(|block| match block {
        Block::Buttons(controls) => Some(controls),
        _ => None,
    })?;
    row.iter().find(|control| {
        matches!(
            control,
            Control::Button {
                is_accent: true,
                enabled: true,
                ..
            }
        )
    })
}

/// The choice an arrow key moves to from `at` among a menu's `count`. None: the key is no
/// arrow, or there is nothing to move to.
pub fn arrow_choice(key: &str, at: usize, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    match key {
        "down" | "right" => Some((at + 1) % count),
        "up" | "left" => Some((at + count - 1) % count),
        _ => None,
    }
}

/// The act a press of `control` that sends `sent` stands for, which the surface's owner hears
/// of just before the hub does, whichever of the runner's calls takes it: the act sent, for a
/// press the runner's `act` takes (a switch turned, a choice made), else the control's own.
pub fn pressed_act<'a>(control: &'a Control, sent: &'a Dispatch) -> &'a Act {
    match sent {
        Dispatch::Act(act) => act,
        Dispatch::SetPassword | Dispatch::SaveRename => act_of(control),
    }
}

/// What a press of a control asks of the hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dispatch {
    /// `HubRunner::act`, with what the email and code fields hold at the press.
    Act(Act),
    /// `HubRunner::set_password`, with the two password fields.
    SetPassword,
    /// `HubRunner::set_pairing_name`, with the name field.
    SaveRename,
}

/// What pressing `control` sends (for a menu, choosing `option`). None: the press does nothing,
/// since the control is disabled, or the choice is the one already made or none of the menu's.
pub fn dispatch(control: &Control, option: usize) -> Option<Dispatch> {
    match control {
        Control::Switch { act, on, enabled } => enabled.then(|| Dispatch::Act(act.turned(!on))),
        Control::Menu {
            act,
            items,
            selected,
            enabled,
        } => (*enabled && option < items.len() && option != *selected)
            .then(|| Dispatch::Act(act.chosen(option))),
        Control::Button { act, enabled, .. } => enabled.then(|| match act {
            Act::SetPassword => Dispatch::SetPassword,
            Act::SaveRename => Dispatch::SaveRename,
            other => Dispatch::Act(other.clone()),
        }),
    }
}

/// Which pairing code to tell the hub was drawn: each code once, the first time it is drawn. A
/// drawing with no code keeps what was told, so the same code coming back is not told again.
#[derive(Default)]
pub struct CodeTelling {
    /// SECRET: the code last told.
    told: Option<Zeroizing<String>>,
}

impl CodeTelling {
    /// The code of `blocks` to tell once this drawing is painted, if one is new.
    pub fn code_to_tell(&mut self, blocks: &[Block]) -> Option<Zeroizing<String>> {
        let code = blocks.iter().find_map(|block| match block {
            Block::Code { code, .. } if !code.is_empty() => Some(code),
            _ => None,
        })?;
        if self.told.as_deref().is_some_and(|told| told == code) {
            return None;
        }
        self.told = Some(Zeroizing::new(code.clone()));
        Some(Zeroizing::new(code.clone()))
    }
}

/// The armed block a drawing shows (a hub has one arm at most): where it stands, its Cancel's
/// act, its second press's act (which arm it is), and the act of the first press it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmShown {
    pub block: usize,
    pub cancel: Act,
    pub second: Act,
    /// `ArmHost` of the same target, or `ArmRestart`; None for a second press of no known arm.
    pub first: Option<Act>,
}

impl ArmShown {
    /// Whether `other` is the same arm, wherever it stands.
    fn is_same(&self, other: &ArmShown) -> bool {
        self.second == other.second
    }
}

/// The armed block of `blocks`, if one stands.
pub fn arm_shown(blocks: &[Block]) -> Option<ArmShown> {
    blocks.iter().enumerate().find_map(|(block, shown)| {
        let Block::Armed(armed) = shown else {
            return None;
        };
        let [cancel, second] = &armed.controls;
        let second = act_of(second).clone();
        let first = match &second {
            Act::ConfirmHost(target) => Some(Act::ArmHost(target.clone())),
            Act::ConfirmRestart => Some(Act::ArmRestart),
            _ => None,
        };
        Some(ArmShown {
            block,
            cancel: act_of(cancel).clone(),
            second,
            first,
        })
    })
}

/// What `control` stands for.
fn act_of(control: &Control) -> &Act {
    match control {
        Control::Switch { act, .. } | Control::Button { act, .. } | Control::Menu { act, .. } => {
            act
        }
    }
}

/// The Cancel of the armed block that stands in `blocks`: what a look change, the page's tab
/// pressed again or the keyboard leaving the block sends. None: no arm stands.
pub fn cancel_of(blocks: &[Block]) -> Option<Act> {
    arm_shown(blocks).map(|arm| arm.cancel)
}

/// What held the keyboard as a drawing began, among what its surface draws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Held {
    Control(ControlKey),
    /// One of the hub's text fields the surface draws.
    Field,
}

/// What the drawing whose stops are `now` and whose arm is `arm` does to the keyboard that
/// `held` held as it began, where the last drawing showed `before` and `pressed` was pressed
/// since. An arm that appears, or that a press of its own first press re-armed
/// ([`arm_takes_keyboard`]), takes the keyboard to its Cancel, from any control or field of
/// the surface; an arm that goes
/// while the keyboard is in it gives it back to its first press where that is drawn and
/// enabled, else to the surface's last resort; an arm that stands at another place keeps the
/// keyboard on the same control of it. Otherwise [`refocus`] decides for a control, and a field
/// keeps the keyboard; None: nothing of the surface held the keyboard.
pub fn drawing_refocus(
    held: Option<&Held>,
    before: Option<&ArmShown>,
    arm: Option<&ArmShown>,
    now: &[Stop],
    pressed: Option<&Act>,
) -> Option<Refocus> {
    let held = held?;
    if let Some(arm) = arm.filter(|_| arm_takes_keyboard(before, arm, pressed)) {
        return Some(Refocus::To(cancel_place(arm)));
    }
    let Held::Control(key) = held else {
        return Some(Refocus::Stays);
    };
    let was_in = before.filter(|before| before.block == key.place.block);
    let Some(before) = was_in else {
        return Some(refocus(key, now));
    };
    Some(match arm {
        // The same arm, moved: the same control of it.
        Some(arm) if arm.block != before.block => Refocus::To(Place {
            block: arm.block,
            ..key.place
        }),
        Some(_) => refocus(key, now),
        None => first_press(before, now).map_or(Refocus::LastResort, Refocus::To),
    })
}

/// Whether the drawing whose arm is `arm`, where the last showed `before` and `pressed` was
/// pressed since, takes the keyboard to that arm's Cancel: the arm is new, or its first press
/// was pressed again and re-armed it, which is a fresh arm too.
pub fn arm_takes_keyboard(
    before: Option<&ArmShown>,
    arm: Option<&ArmShown>,
    pressed: Option<&Act>,
) -> bool {
    let is_new = arm.is_some_and(|arm| !before.is_some_and(|before| before.is_same(arm)));
    is_new || is_rearmed(before, arm, pressed)
}

/// Where an armed block's Cancel stands.
fn cancel_place(arm: &ArmShown) -> Place {
    Place {
        block: arm.block,
        control: 0,
        option: 0,
    }
}

/// Where the first press an arm came from stands among `now`, while Tab reaches it.
fn first_press(arm: &ArmShown, now: &[Stop]) -> Option<Place> {
    let first = arm.first.as_ref()?;
    now.iter()
        .find(|stop| stop.is_tab_stop && stop.key.act == *first)
        .map(|stop| stop.key.place)
}

/// Whether the keyboard ends the drawing in its armed block: where `refocus` puts it, or where
/// it stays (`held`, the place it held as the drawing began).
pub fn ends_in_arm(refocus: Option<&Refocus>, held: Option<Place>, arm: Option<&ArmShown>) -> bool {
    let Some(arm) = arm else {
        return false;
    };
    match refocus {
        Some(Refocus::To(place)) => place.block == arm.block,
        Some(Refocus::Stays) => held.is_some_and(|held| held.block == arm.block),
        Some(Refocus::LastResort | Refocus::Field(_)) | None => false,
    }
}

/// Whether the keyboard, held by `held` as a drawing begins, is still in the armed block
/// `before` the last drawing showed, where `arm` stands now and `pressed` was pressed since: on
/// a control of that block, or on that arm's first press, pressed again, which re-armed it
/// ([`is_rearmed`]). The keyboard only moved onto the first press has left.
pub fn is_still_in(
    held: Option<&ControlKey>,
    before: Option<&ArmShown>,
    arm: Option<&ArmShown>,
    pressed: Option<&Act>,
) -> bool {
    let Some((key, shown)) = held.zip(before) else {
        return false;
    };
    key.place.block == shown.block
        || (is_rearmed(before, arm, pressed) && shown.first.as_ref() == Some(&key.act))
}

/// Whether `pressed`, pressed since the last drawing, was the first press of the arm that the
/// last drawing showed (`before`) and that stands again (`arm`): the hub re-armed it with a
/// fresh window (`hub::host_arm`).
fn is_rearmed(before: Option<&ArmShown>, arm: Option<&ArmShown>, pressed: Option<&Act>) -> bool {
    match (before, arm, pressed) {
        (Some(before), Some(arm), Some(pressed)) => {
            before.is_same(arm) && arm.first.as_ref() == Some(pressed)
        }
        _ => false,
    }
}

/// The Cancel a drawing sends as it begins, once: the last drawing left the keyboard in the
/// armed block `was_in`, the same arm still stands (`arm`), and the keyboard is now on something
/// else in the window (`is_still_in` false, `is_focused_anywhere` true), however it got there.
pub fn left_arm(
    was_in: Option<&ArmShown>,
    is_still_in: bool,
    arm: Option<&ArmShown>,
    is_focused_anywhere: bool,
) -> Option<Act> {
    let (was_in, arm) = (was_in?, arm?);
    (was_in.is_same(arm) && !is_still_in && is_focused_anywhere).then(|| arm.cancel.clone())
}

/// The Cancel a Cancel deferred to the next frame sends, judged by `blocks` as they stand then:
/// that of the armed block whose second press is `second`, where one still stands and its first
/// control is a Cancel. None: that arm went, another stands, or its first control is anything
/// but [`Act::CancelHostArm`] or [`Act::CancelRestart`].
pub fn standing_cancel(blocks: &[Block], second: &Act) -> Option<Act> {
    arm_shown(blocks)
        .filter(|arm| arm.second == *second)
        .map(|arm| arm.cancel)
        .filter(|cancel| matches!(cancel, Act::CancelHostArm | Act::CancelRestart))
}

/// The hub's fields `blocks` draw, in screen order.
pub fn fields_of(blocks: &[Block]) -> Vec<Field> {
    blocks
        .iter()
        .filter_map(|block| match block {
            Block::Field { field, .. } => Some(*field),
            _ => None,
        })
        .collect()
}

/// A form a press opened: the act of that press (Set Password, Change Password, Rename) and
/// the form's first field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Form {
    pub opener: Act,
    pub first: Field,
}

/// What a drawing does with the keyboard for a form, and the form it keeps open after it.
/// `form` is the form the last drawing kept, `held` what held the keyboard as this drawing
/// began, `pressed` the press since the last drawing, `before` and `fields` the fields the last
/// drawing and this one draw, `now` this drawing's stops.
/// - A press on a control that this drawing answers with fields the last did not draw opens
///   a form: its first field takes the keyboard, so the person can type at once.
/// - The drawing in which that form's first field goes, while the keyboard was in the form or on
///   a control this drawing lets go of, gives the keyboard back to the press that opened it,
///   where it is drawn again and Tab reaches it.
///
/// No rule here moves the keyboard onto a second press or Reset Pairing Attempts. None for the
/// keyboard: the other rules decide.
pub fn form_refocus(
    form: Option<&Form>,
    held: Option<&Held>,
    pressed: Option<&Act>,
    before: &[Field],
    fields: &[Field],
    now: &[Stop],
) -> (Option<Form>, Option<Refocus>) {
    let opened = pressed
        .filter(|pressed| !is_kept_off(pressed))
        .filter(|_| matches!(held, Some(Held::Control(_))))
        .zip(fields.iter().find(|field| !before.contains(field)));
    if let Some((opener, first)) = opened {
        let form = Form {
            opener: opener.clone(),
            first: *first,
        };
        return (Some(form), Some(Refocus::Field(*first)));
    }
    // Async step transition (for example Account SendCode -> Field::Code): `pressed` was consumed
    // on the frame while the request was in flight, so focus the newly arrived code field when
    // the surface holds focus and the email field just gave way to it.
    if held.is_some()
        && before.contains(&Field::Email)
        && !before.contains(&Field::Code)
        && fields.contains(&Field::Code)
    {
        return (None, Some(Refocus::Field(Field::Code)));
    }
    let Some(form) = form else {
        return (None, None);
    };
    if fields.contains(&form.first) {
        return (Some(form.clone()), None);
    }
    let is_let_go = match held {
        Some(Held::Field) => true,
        Some(Held::Control(key)) => !now.iter().any(|stop| stop.key == *key),
        None => false,
    };
    let back = now
        .iter()
        .find(|stop| stop.is_tab_stop && stop.key.act == form.opener && !is_kept_off(&form.opener))
        .map(|stop| Refocus::To(stop.key.place));
    (None, back.filter(|_| is_let_go))
}

/// Which blocks a surface with a now mark draws as its one inverted now block: its first Hero
/// (`hero`) and, where it comes right after it, a row of buttons or an armed block (`with`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fold {
    pub hero: usize,
    pub with: Option<usize>,
}

/// The now fold of `blocks`; None where they hold no Hero.
pub fn now_fold(blocks: &[Block]) -> Option<Fold> {
    let hero = blocks
        .iter()
        .position(|block| matches!(block, Block::Hero { .. }))?;
    let with = blocks
        .get(hero + 1)
        .filter(|block| matches!(block, Block::Buttons(_) | Block::Armed(_)))
        .map(|_| hero + 1);
    Some(Fold { hero, with })
}
