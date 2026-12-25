//! The account card: the email, then the code RDX emails. Sentences wrap inside the card.
use super::modal::centered;
use super::{card, theme::Theme};
use crate::discovery::safe_text;
use crate::tui::account::{SignInCard, Step};
use crate::tui::model::Tone;
use ratatui::{
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Clear, Paragraph, Wrap},
    Frame,
};
use rdx_words::account::sign_in as words;

const WIDTH: u16 = 58;
const TITLE: &str = " Sign in to RDX ";
const ABOUT: &str = "RDX emails you a sign-in code. No password is asked for.";
const SENDING: &str = "Asking RDX to email a code…";
const CHECKING: &str = "Checking the code…";

/// Rows a line takes when wrapped to `columns`.
fn rows(text: &str, columns: usize) -> u16 {
    super::text::width(text).div_ceil(columns.max(1)).max(1) as u16
}

pub fn sign_in(frame: &mut Frame, area: Rect, card_state: &SignInCard, theme: Theme) {
    let width = WIDTH.min(area.width);
    let columns = usize::from(width).saturating_sub(4);
    let cursor = theme.base().add_modifier(Modifier::REVERSED);
    let field = |label: &'static str| {
        let typed = super::text::shown_tail(&card_state.input, columns.saturating_sub(10));
        Line::from(vec![
            Span::styled(label, theme.dim()),
            Span::styled(typed, theme.accent()),
            Span::styled(" ", cursor),
        ])
    };
    let mut text: Vec<(String, Option<Tone>)> = Vec::new();
    let mut lines = match &card_state.step {
        Step::Email => {
            text.push((ABOUT.into(), None));
            vec![field(" Email: ")]
        }
        Step::Sending { .. } => {
            text.push((SENDING.into(), None));
            Vec::new()
        }
        Step::Code { email } => {
            text.push((safe_text(&words::code_sent(email)), None));
            vec![field(" Code: ")]
        }
        Step::Checking { .. } => {
            text.push((CHECKING.into(), None));
            Vec::new()
        }
    };
    if let Some(problem) = &card_state.problem {
        text.push((safe_text(problem), Some(Tone::Warn)));
    }
    let wrapped: u16 = text.iter().map(|(line, _)| rows(line, columns)).sum();
    let mut body: Vec<Line> = Vec::new();
    for (line, tone) in &text {
        let style = tone.map_or(theme.dim(), |tone| theme.tone(tone));
        body.push(Line::styled(format!(" {line}"), style));
    }
    body.push(Line::default());
    body.append(&mut lines);
    let height = wrapped + 3 + u16::from(body.len() > text.len() + 1);
    let card_area = centered(area, width, height);
    frame.render_widget(Clear, card_area);
    frame.render_widget(
        Paragraph::new(body)
            .style(theme.base())
            .wrap(Wrap { trim: false })
            .block(card(Span::styled(TITLE, theme.accent()).into(), theme)),
        card_area,
    );
}

const PASSWORD_TITLE: &str = " Connection password ";
const PASSWORD_ABOUT: &str =
    "A browser that opens this computer from your RDX account's page will need it.";
const PASSWORD_AGAIN: &str = "Type it again.";
const PASSWORD_SAVING: &str = "Saving the password…";

/// The connection password's card: a dot for each character typed, never the characters.
pub fn web_password(
    frame: &mut Frame,
    area: Rect,
    card_state: &crate::tui::web_password::PasswordCard,
    theme: Theme,
) {
    use crate::tui::web_password::Step as PasswordStep;
    let width = WIDTH.min(area.width);
    let columns = usize::from(width).saturating_sub(4);
    let cursor = theme.base().add_modifier(Modifier::REVERSED);
    let dots = "•".repeat(
        card_state
            .input
            .chars()
            .count()
            .min(columns.saturating_sub(14)),
    );
    let field = Line::from(vec![
        Span::styled(" Password: ", theme.dim()),
        Span::styled(dots, theme.accent()),
        Span::styled(" ", cursor),
    ]);
    let mut text: Vec<(String, Option<Tone>)> = Vec::new();
    let mut lines = match card_state.step {
        PasswordStep::First => {
            text.push((PASSWORD_ABOUT.into(), None));
            vec![field]
        }
        PasswordStep::Again => {
            text.push((PASSWORD_AGAIN.into(), None));
            vec![field]
        }
        PasswordStep::Saving => {
            text.push((PASSWORD_SAVING.into(), None));
            Vec::new()
        }
    };
    if let Some(problem) = &card_state.problem {
        text.push((safe_text(problem), Some(Tone::Warn)));
    }
    let wrapped: u16 = text.iter().map(|(line, _)| rows(line, columns)).sum();
    let mut body: Vec<Line> = Vec::new();
    for (line, tone) in &text {
        let style = tone.map_or(theme.dim(), |tone| theme.tone(tone));
        body.push(Line::styled(format!(" {line}"), style));
    }
    body.push(Line::default());
    body.append(&mut lines);
    let height = wrapped + 3 + u16::from(body.len() > text.len() + 1);
    let card_area = centered(area, width, height);
    frame.render_widget(Clear, card_area);
    frame.render_widget(
        Paragraph::new(body)
            .style(theme.base())
            .wrap(Wrap { trim: false })
            .block(card(
                Span::styled(PASSWORD_TITLE, theme.accent()).into(),
                theme,
            )),
        card_area,
    );
}
