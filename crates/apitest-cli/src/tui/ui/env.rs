//! The Env tab: the variable check's problems, then every variable with
//! its value, its source and the sources it hides.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};

use super::run::truncate;
use crate::tui::app::App;
use crate::tui::env_tab::{State, Var};

/// The widest a value is shown.
const VALUE_COLS: usize = 40;

/// Draws the Env tab of `app` into `area`.
pub(super) fn draw(f: &mut Frame, area: Rect, app: &App) {
    let env = &app.env;
    let red = Style::new().fg(Color::Red);
    let mut lines = vec![];
    if let Some(problem) = &env.problem {
        lines.extend(problem.lines().map(|l| Line::styled(l.to_string(), red)));
        let hint = match app.watch {
            Some(true) => "Nothing runs until they resolve: set them, and watch mode reloads.",
            Some(false) => {
                "Nothing runs until they resolve: set them, then w turns on watch mode to reload."
            }
            None => "Nothing runs until they resolve: set them and start again.",
        };
        lines.push(Line::from(hint).yellow());
        lines.push(Line::default());
    }

    let name_cols = env.vars.iter().map(|v| v.name.len()).max().unwrap_or(0);
    let value_cols = env.vars.iter().map(|v| shown_value(v).len());
    let value_cols = value_cols.max().unwrap_or(0).min(VALUE_COLS);
    lines.extend(env.vars.iter().map(|v| row(v, name_cols, value_cols)));
    if env.vars.is_empty() {
        lines.push(Line::from("The configuration uses no variables.").dim());
    }

    app.hits.list(area, crate::tui::mouse::Pane::Env, |_| None);
    let block = Block::bordered().title(" Variables ");
    let text = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((env.scroll, 0));
    f.render_widget(text, area);
}

/// `v`'s value as shown: the value, or what is wrong with it.
fn shown_value(v: &Var) -> String {
    match v.state {
        State::Set => v.value.clone(),
        State::Empty => "(empty)".into(),
        State::Missing => "(missing)".into(),
        State::Untrusted => "(untrusted command)".into(),
        State::Unreadable => "(not valid UTF-8)".into(),
    }
}

/// One variable: name and value, red unless set, then its source and the
/// sources it hides.
fn row(v: &Var, name_cols: usize, value_cols: usize) -> Line<'static> {
    let style = match v.state {
        State::Set => Style::new(),
        _ => Style::new().fg(Color::Red),
    };
    let value = truncate(&shown_value(v), value_cols);
    let mut spans = vec![
        Span::styled(format!("{:name_cols$}  ", v.name), style.bold()),
        Span::styled(format!("{value:value_cols$}  "), style),
    ];
    if let Some((source, hidden)) = v.sources.split_first() {
        spans.push(Span::raw(source.clone()).cyan());
        if !hidden.is_empty() {
            spans.push(Span::raw(format!("  hides {}", hidden.join(", "))).dim());
        }
    }

    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use apitest::auth::Auth;
    use apitest::runner::{RunConfig, Selection};

    use super::*;
    use crate::tui::app::tests::key;
    use crate::tui::app::{Action, App, Tab};
    use crate::tui::env_tab::EnvTab;

    /// An app whose check of `cfg` failed on `NOPE_APITEST`, and `cfg`.
    fn blocked() -> (App, RunConfig) {
        let cfg = RunConfig::default()
            .actor("a", "svc", Auth::basic("${USER_APITEST}", "${PW_APITEST}"))
            .var("PW_APITEST", "hunter22")
            .var("USER_APITEST", "demo")
            .var_default("USER_APITEST", "nobody");
        let mut app = App::new(Selection::All, std::collections::HashMap::new());
        app.checked(EnvTab::check(&cfg));
        assert_eq!(app.screen, Tab::Run, "a passing check stays on Run");

        let cfg = cfg.actor("b", "svc", Auth::bearer("${NOPE_APITEST}"));
        app.checked(EnvTab::check(&cfg));
        assert_eq!(app.screen, Tab::Env);
        (app, cfg)
    }

    /// A failed check opens the Env tab: the problem, then the variables,
    /// the missing one's name in red, the secret masked and the hidden
    /// source listed.
    #[test]
    fn missing_names_are_red_and_secrets_masked() {
        let (app, _) = blocked();
        let mut t = Terminal::new(TestBackend::new(100, 14)).unwrap();
        t.draw(|f| crate::tui::ui::draw(f, &app, Instant::now()))
            .unwrap();
        let buf = t.backend().buffer();
        let rows: Vec<String> = (0..14)
            .map(|y| (0..100).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        let shown = rows.join("\n");
        for want in [
            " apitest   Run   Call   Contracts   Load  [Env]",
            "NOPE_APITEST (used by actors.b.auth.token)",
            "│NOPE_APITEST  (missing)",
            "│PW_APITEST    ***        --var",
            "│USER_APITEST  demo       --var  hides vars:",
            " a run · ? help · q quit",
        ] {
            assert!(shown.contains(want), "{want:?} not in\n{shown}");
        }
        assert!(!shown.contains("hunter22"), "{shown}");

        let row = |name: &str| rows.iter().position(|r| r.contains(name)).unwrap();
        let fg = |y: usize| buf[(1, u16::try_from(y).unwrap())].fg;
        assert_eq!(fg(row("│NOPE_APITEST")), Color::Red);
        assert_ne!(fg(row("│USER_APITEST")), Color::Red);
    }

    /// A missing declared variable blocks runs like an unresolved one: the
    /// Env tab opens with the hint, lists it as missing, and `a` runs nothing.
    #[test]
    fn missing_required_variables_block_runs_with_the_hint() {
        let cfg = RunConfig {
            requires: apitest::runner::Requires {
                vars: vec!["API_TOKEN_APITEST".into()],
                hint: Some("run through task test".into()),
            },
            ..RunConfig::default()
        };
        let mut app = App::new(Selection::All, std::collections::HashMap::new());
        app.checked(EnvTab::check(&cfg));
        assert_eq!(app.screen, Tab::Env);
        let problem = app.env.problem.clone().unwrap_or_default();
        assert!(
            problem.contains("API_TOKEN_APITEST; hint: run through task test"),
            "{problem}"
        );
        let token = app.env.vars.iter().find(|v| v.name == "API_TOKEN_APITEST");
        assert_eq!(token.map(|v| &v.state), Some(&State::Missing));
        assert_eq!(app.on_key(key('a')), Action::None);

        let mut untrusted = cfg.clone();
        untrusted.skipped_commands.insert(
            "API_TOKEN_APITEST".into(),
            apitest::runner::UNTRUSTED_COMMAND.into(),
        );
        let tab = EnvTab::check(&untrusted);
        let token = tab
            .vars
            .iter()
            .find(|v| v.name == "API_TOKEN_APITEST")
            .unwrap();
        assert_eq!(shown_value(token), "(untrusted command)");
        assert!(tab.problem.unwrap().contains("run `apitest trust`"));

        app.checked(EnvTab::check(&cfg.var("API_TOKEN_APITEST", "t-123456")));
        assert_eq!(app.screen, Tab::Run);
        assert!(app.env.problem.is_none());
    }

    /// On the Env tab `a` runs nothing, `1` and `5` switch tabs and `j`
    /// scrolls; a check that passes again returns to the Run tab.
    #[test]
    fn keys_of_the_env_tab() {
        let (mut app, cfg) = blocked();
        assert_eq!(app.on_key(key('a')), Action::None);
        let notice = app.notice.clone().unwrap_or_default();
        assert!(notice.contains("unresolved variables"), "{notice}");
        app.on_key(key('1'));
        assert_eq!(app.screen, Tab::Run);
        app.on_key(key('5'));
        assert_eq!(app.screen, Tab::Env);
        for _ in 0..20 {
            app.on_key(key('j'));
        }
        assert_eq!(app.env.scroll, app.env.rows() - 1);
        assert_eq!(
            app.env.rows(),
            2 + 2 + 3,
            "problem, hint and blank, variables"
        );
        app.env.scroll = 1;
        app.on_key(key('k'));
        assert_eq!(app.env.scroll, 0);
        assert_eq!(app.on_key(key('w')), Action::None, "no watch mode here");
        app.on_key(key('?'));
        assert!(app.help);

        app.checked(EnvTab::check(&cfg.var("NOPE_APITEST", "token-123")));
        assert_eq!(app.screen, Tab::Run);
    }
}
