//! The fuzzy finder `rdx stream` shows in a terminal when no application was named: the list
//! the host gave, narrowed and ranked as the person types, in an inline area of the terminal
//! (the screen is not taken over). `Picker` holds what is typed and selected and knows
//! nothing of the terminal; `run` draws it and feeds it keys.

use crate::list_live::Raw;
use crate::stream_args::is_bundle_identifier;
use crate::tui::palette::score;
use ratatui::{
    backend::CrosstermBackend,
    crossterm::{
        event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
        terminal,
    },
    layout::{Constraint, Layout, Position},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
    Frame, Terminal, TerminalOptions, Viewport,
};
use rdx_ops::installed_viewer::{Answer, MAX_ANSWER};
use rdx_session::HostApp;
use rdx_words::stream as words;
use std::io;
use std::panic::{self, AssertUnwindSafe};

/// The most applications in view at once.
const LIST_ROWS: usize = 12;
/// The heading, the hint and the line typed in.
const FIXED_LINES: u16 = 3;
/// What is drawn before an application that is not selected, and before the selected one.
const UNMARKED: &str = "  ";
const MARKED: &str = "> ";

/// What the person did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Backspace,
    Up,
    Down,
    Enter,
    Cancel,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Picker {
    apps: Vec<HostApp>,
    query: String,
    /// Indexes into `apps`, best fit first.
    shown: Vec<usize>,
    selected: usize,
    /// The first of `shown` that is in view.
    offset: usize,
    rows: usize,
}

impl Picker {
    /// A picker of `apps` that shows at most `rows` of them at a time.
    pub fn new(apps: &[HostApp], rows: usize) -> Self {
        let mut picker = Self {
            apps: apps.to_vec(),
            query: String::new(),
            shown: Vec::new(),
            selected: 0,
            offset: 0,
            rows: rows.max(1),
        };
        picker.narrow();
        picker
    }

    /// The applications the finder was given, in the host's order.
    pub fn apps(&self) -> &[HostApp] {
        &self.apps
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// The applications in view, best fit first, and whether each is the selected one.
    pub fn visible(&self) -> Vec<(&HostApp, bool)> {
        self.shown
            .iter()
            .enumerate()
            .skip(self.offset)
            .take(self.rows)
            .map(|(place, index)| (&self.apps[*index], place == self.selected))
            .collect()
    }

    /// None while the person has settled on nothing yet.
    pub fn press(&mut self, key: Key) -> Option<Answer> {
        match key {
            Key::Char(letter) if !letter.is_control() => {
                if self.query.len() < MAX_ANSWER as usize {
                    self.query.push(letter);
                    self.narrow();
                }
            }
            Key::Char(_) => {}
            Key::Backspace => {
                self.query.pop();
                self.narrow();
            }
            Key::Up => self.select(self.selected.saturating_sub(1)),
            Key::Down => self.select(self.selected + 1),
            Key::Enter => return Some(self.entered()),
            Key::Cancel => return Some(Answer::Cancelled),
        }
        None
    }

    fn entered(&self) -> Answer {
        let typed = self.query.trim();
        // A bundle identifier is taken as typed, not as the nearest fuzzy fit: "com.a.Foo" must
        // not open "com.a.Foobar". Only a listed id spelled the same opens that application.
        if is_bundle_identifier(typed) {
            return match self
                .apps
                .iter()
                .find(|app| app.id.eq_ignore_ascii_case(typed))
            {
                Some(app) => Answer::Open(app.id.clone()),
                None => Answer::Typed(typed.to_owned()),
            };
        }
        if let Some(index) = self.shown.get(self.selected) {
            return Answer::Open(self.apps[*index].id.clone());
        }
        match typed {
            "" => Answer::Cancelled,
            typed => Answer::Typed(typed.to_owned()),
        }
    }

    /// Moves the selection to `place` where there is one, and keeps it in view.
    fn select(&mut self, place: usize) {
        if place >= self.shown.len() {
            return;
        }
        self.selected = place;
        if place < self.offset {
            self.offset = place;
        } else if place >= self.offset + self.rows {
            self.offset = place + 1 - self.rows;
        }
    }

    /// Lists the applications that fit what is typed, best first and the host's order among
    /// equals, with the best selected.
    fn narrow(&mut self) {
        let typed = self.query.trim();
        let mut fits: Vec<(i32, usize)> = self
            .apps
            .iter()
            .enumerate()
            .filter_map(|(index, app)| {
                score(typed, &app.name)
                    .max(score(typed, &app.id))
                    .map(|fit| (fit, index))
            })
            .collect();
        fits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        self.shown = fits.into_iter().map(|(_, index)| index).collect();
        self.selected = 0;
        self.offset = 0;
    }
}

/// The key a terminal event stands for, if it stands for one the finder uses.
pub fn key_of(event: KeyEvent) -> Option<Key> {
    if event.kind == KeyEventKind::Release {
        return None;
    }
    // AltGr reaches Windows as control and alt together and types a character; a control chord
    // is control alone.
    let is_control = event.modifiers.contains(KeyModifiers::CONTROL)
        && !event.modifiers.contains(KeyModifiers::ALT);
    match event.code {
        KeyCode::Char(letter) if is_control => match letter.to_ascii_lowercase() {
            'c' | 'd' => Some(Key::Cancel),
            'p' => Some(Key::Up),
            'n' => Some(Key::Down),
            _ => None,
        },
        KeyCode::Char(letter) => {
            let is_altgr = event.modifiers.contains(KeyModifiers::CONTROL);
            (is_altgr || !event.modifiers.contains(KeyModifiers::ALT)).then_some(Key::Char(letter))
        }
        KeyCode::Esc => Some(Key::Cancel),
        KeyCode::Enter => Some(Key::Enter),
        KeyCode::Up => Some(Key::Up),
        KeyCode::Down => Some(Key::Down),
        KeyCode::Backspace => Some(Key::Backspace),
        _ => None,
    }
}

/// How many lines the note under a list that was cut short takes in `width` columns, word
/// by word.
fn more_lines(has_more: bool, width: u16) -> u16 {
    if !has_more {
        return 0;
    }
    let width = usize::from(width).max(1);
    let (mut lines, mut used) = (1, 0);
    for word in words::MORE_APPS.split_whitespace() {
        let length = word.chars().count();
        if used > 0 && used + 1 + length > width {
            lines += 1;
            used = 0;
        }
        used += length + usize::from(used > 0);
    }
    lines
}

/// How tall the area is, and how many applications it shows: all of them up to a cap, fitted
/// to the screen as far as the fixed lines and one application allow; a screen shorter than
/// that gets that many lines anyway.
fn area_for(app_count: usize, has_more: bool, width: u16, screen_height: u16) -> (u16, usize) {
    let fixed = FIXED_LINES + more_lines(has_more, width);
    let room = usize::from(screen_height.saturating_sub(fixed)).max(1);
    let rows = app_count.clamp(1, LIST_ROWS).min(room);
    (fixed + rows as u16, rows)
}

fn draw(frame: &mut Frame, picker: &Picker, has_more: bool) {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let area = frame.area();
    let [heading, list, more, hint, query] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(picker.rows as u16),
        Constraint::Length(more_lines(has_more, area.width)),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    frame.render_widget(
        Line::styled(
            words::LIST_HEADING,
            Style::new().add_modifier(Modifier::BOLD),
        ),
        heading,
    );
    let mut rows = Vec::new();
    let visible = picker.visible();
    if visible.is_empty() {
        rows.push(Line::styled(words::NO_MATCH, dim));
    }
    for (app, is_selected) in visible {
        let id_style = if is_selected { Style::new() } else { dim };
        let mut spans = vec![
            Span::raw(if is_selected { MARKED } else { UNMARKED }),
            Span::raw(app.name.as_str()),
            Span::styled(format!("  {}", app.id), id_style),
        ];
        if app.is_running {
            spans.push(Span::raw(format!(" {}", words::RUNNING)));
        }
        let row = Line::from(spans);
        rows.push(if is_selected {
            row.style(Style::new().add_modifier(Modifier::REVERSED))
        } else {
            row
        });
    }
    frame.render_widget(Paragraph::new(rows), list);
    if has_more {
        frame.render_widget(
            Paragraph::new(words::MORE_APPS).wrap(Wrap { trim: true }),
            more,
        );
    }
    frame.render_widget(Line::styled(words::FIND_HINT, dim), hint);
    let prompt = Line::from(vec![
        Span::raw(words::FIND_PROMPT),
        Span::raw(picker.query()),
    ]);
    let cursor_x = (query.x + prompt.width() as u16).min(query.right().saturating_sub(1));
    frame.render_widget(prompt, query);
    frame.set_cursor_position(Position::new(cursor_x, query.y));
}

/// Shows `apps` in the terminal until the person opens one, types something that is no
/// listed application, or cancels. The terminal is the person's again, with the area
/// cleared, on every way out.
pub fn run(apps: &[HostApp], has_more: bool) -> io::Result<Answer> {
    let (width, screen_height) = terminal::size()?;
    let (height, rows) = area_for(apps.len(), has_more, width, screen_height);
    let _raw = Raw::on(&mut io::stdout())?;
    let mut screen = Terminal::with_options(
        CrosstermBackend::new(io::stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(height),
        },
    )?;
    // A panic in `ask` would otherwise leave the area on screen: only `Raw` is dropped.
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        ask(&mut screen, &mut Picker::new(apps, rows), has_more)
    }));
    let origin = screen.get_frame().area().as_position();
    let left = screen
        .clear()
        .and_then(|()| screen.set_cursor_position(origin));
    let outcome = match outcome {
        Ok(outcome) => outcome?,
        Err(panic) => panic::resume_unwind(panic),
    };
    left?;
    Ok(outcome)
}

fn ask(
    screen: &mut Terminal<CrosstermBackend<io::Stdout>>,
    picker: &mut Picker,
    has_more: bool,
) -> io::Result<Answer> {
    loop {
        screen.draw(|frame| draw(frame, picker, has_more))?;
        if let Event::Key(event) = event::read()? {
            let Some(key) = key_of(event) else { continue };
            if let Some(answer) = picker.press(key) {
                return Ok(answer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn app(id: &str, name: &str) -> HostApp {
        HostApp {
            id: id.to_owned(),
            name: name.to_owned(),
            is_running: false,
        }
    }

    fn apps() -> Vec<HostApp> {
        vec![
            app("z.reminders", "Reminders"),
            app("z.MobileSMS", "Messages"),
            app("z.maps", "Maps"),
            app("z.calculator", "Calculator"),
        ]
    }

    fn type_in(picker: &mut Picker, text: &str) {
        for letter in text.chars() {
            assert_eq!(picker.press(Key::Char(letter)), None);
        }
    }

    fn names(picker: &Picker) -> Vec<&str> {
        picker
            .visible()
            .into_iter()
            .map(|(app, _)| app.name.as_str())
            .collect()
    }

    /// Nothing typed keeps the host's order with the first selected; typing narrows the list to
    /// what fits in order and puts the best fit first, which is what Enter opens.
    #[test]
    fn typing_ranks_the_fit_and_enter_opens_the_best() {
        let apps = apps();
        let mut picker = Picker::new(&apps, 10);
        assert_eq!(
            names(&picker),
            ["Reminders", "Messages", "Maps", "Calculator"]
        );
        type_in(&mut picker, "me");
        // "Reminders" holds an m then an e too, but "Messages" starts with them.
        assert_eq!(names(&picker), ["Messages", "Reminders"]);
        assert_eq!(
            picker.press(Key::Enter),
            Some(Answer::Open("z.MobileSMS".into()))
        );
    }

    /// The bundle identifier is searched as well as the name: "sms" is in no name here.
    #[test]
    fn the_bundle_identifier_is_searched_too() {
        let apps = apps();
        let mut picker = Picker::new(&apps, 10);
        type_in(&mut picker, "sms");
        assert_eq!(names(&picker), ["Messages"]);
    }

    /// The selection moves within the list without wrapping, goes back to the best fit when
    /// the typing changes, and so never points past a list that shrank.
    #[test]
    fn the_selection_stays_inside_a_list_that_shrinks() {
        let apps = apps();
        let mut picker = Picker::new(&apps, 10);
        picker.press(Key::Up);
        assert!(picker.visible()[0].1);
        for _ in 0..9 {
            picker.press(Key::Down);
        }
        assert_eq!(
            picker.visible().last().map(|(_, is_selected)| *is_selected),
            Some(true)
        );
        type_in(&mut picker, "ma");
        assert_eq!(names(&picker), ["Maps", "Messages"]);
        assert_eq!(
            picker.press(Key::Enter),
            Some(Answer::Open("z.maps".into()))
        );
    }

    /// A list longer than the area scrolls to keep the selection in view, and back up again.
    #[test]
    fn a_long_list_scrolls_with_the_selection() {
        let apps: Vec<HostApp> = (0..6)
            .map(|number| app(&format!("com.example.app{number}"), &format!("App{number}")))
            .collect();
        let mut picker = Picker::new(&apps, 3);
        assert_eq!(names(&picker), ["App0", "App1", "App2"]);
        for _ in 0..4 {
            picker.press(Key::Down);
        }
        assert_eq!(names(&picker), ["App2", "App3", "App4"]);
        assert!(picker.visible()[2].1);
        for _ in 0..3 {
            picker.press(Key::Up);
        }
        assert_eq!(names(&picker), ["App1", "App2", "App3"]);
        assert!(picker.visible()[0].1);
    }

    /// With nothing that fits, Enter hands back what was typed for the caller to place (a
    /// number) or open as a bundle identifier; with nothing typed it picks nothing. A bundle
    /// identifier that is only a fuzzy fit of a listed one is handed back too, but one that
    /// is a listed id in other letters opens that application. Backspace undoes.
    #[test]
    fn enter_with_no_fit_hands_back_what_was_typed() {
        let apps = apps();
        let mut picker = Picker::new(&apps, 10);
        type_in(&mut picker, "com.example.Editor");
        assert!(names(&picker).is_empty());
        assert_eq!(
            picker.press(Key::Enter),
            Some(Answer::Typed("com.example.Editor".into()))
        );
        for _ in 0.."com.example.Editor".len() {
            picker.press(Key::Backspace);
        }
        assert_eq!(picker.query(), "");
        assert_eq!(names(&picker).len(), 4);
        type_in(&mut picker, "2");
        assert_eq!(picker.press(Key::Enter), Some(Answer::Typed("2".into())));
        picker.press(Key::Backspace);
        type_in(&mut picker, "z.map");
        assert_eq!(names(&picker), ["Maps"]);
        assert_eq!(
            picker.press(Key::Enter),
            Some(Answer::Typed("z.map".into()))
        );
        type_in(&mut picker, "S");
        assert_eq!(
            picker.press(Key::Enter),
            Some(Answer::Open("z.maps".into()))
        );
        let none: [HostApp; 0] = [];
        assert_eq!(
            Picker::new(&none, 10).press(Key::Enter),
            Some(Answer::Cancelled)
        );
    }

    /// The area shows the list as `rdx stream` prints it without a terminal, then what the keys
    /// do and what is typed, and is no taller than a cap or than the screen.
    #[test]
    fn the_area_shows_the_list_the_hint_and_the_query() {
        let mut apps = apps();
        apps[1].is_running = true;
        let mut picker = Picker::new(&apps, 4);
        type_in(&mut picker, "me");
        let mut screen = Terminal::new(TestBackend::new(90, 8)).unwrap();
        screen.draw(|frame| draw(frame, &picker, true)).unwrap();
        let buffer = screen.backend().buffer();
        let lines: Vec<String> = (0..8)
            .map(|y| {
                let line: String = (0..90).map(|x| buffer[(x, y)].symbol()).collect();
                line.trim_end().to_owned()
            })
            .collect();
        assert_eq!(lines[0], words::LIST_HEADING);
        assert_eq!(lines[1], "> Messages  z.MobileSMS (running)");
        assert_eq!(lines[2], "  Reminders  z.reminders");
        assert_eq!(lines[3], "");
        assert_eq!(lines[4], "");
        assert_eq!(lines[5], words::MORE_APPS);
        assert_eq!(lines[6], words::FIND_HINT);
        assert_eq!(lines[7], format!("{}me", words::FIND_PROMPT));
        assert_eq!(area_for(100, true, 90, 50), (16, 12));
        assert_eq!(area_for(100, false, 90, 10), (10, 7));
        assert_eq!(area_for(0, false, 90, 2), (4, 1));
        // A narrow screen wraps the note under the list onto more lines.
        assert_eq!(area_for(100, true, 40, 50), (17, 12));
    }

    #[test]
    fn the_keys_of_a_terminal_move_and_cancel() {
        let press = |code, modifiers| key_of(KeyEvent::new(code, modifiers));
        let none = KeyModifiers::NONE;
        assert_eq!(press(KeyCode::Char('m'), none), Some(Key::Char('m')));
        assert_eq!(
            press(KeyCode::Char('P'), KeyModifiers::SHIFT),
            Some(Key::Char('P'))
        );
        assert_eq!(
            press(KeyCode::Char('p'), KeyModifiers::CONTROL),
            Some(Key::Up)
        );
        assert_eq!(
            press(KeyCode::Char('n'), KeyModifiers::CONTROL),
            Some(Key::Down)
        );
        assert_eq!(
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Some(Key::Cancel)
        );
        assert_eq!(press(KeyCode::Char('x'), KeyModifiers::CONTROL), None);
        // AltGr arrives on Windows as control and alt together, and types the character.
        assert_eq!(
            press(
                KeyCode::Char('@'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            ),
            Some(Key::Char('@'))
        );
        assert_eq!(press(KeyCode::Esc, none), Some(Key::Cancel));
        assert_eq!(press(KeyCode::Tab, none), None);
        let mut released = KeyEvent::new(KeyCode::Enter, none);
        released.kind = KeyEventKind::Release;
        assert_eq!(key_of(released), None);
    }
}
