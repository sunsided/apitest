//! The key map: one table, from which the key bar and the help screen are
//! generated, so neither lists a key the build doesn't handle.

use ratatui::crossterm::event::KeyCode;

/// One entry of the key map.
#[derive(Debug)]
pub(crate) struct Binding {
    /// The keys, as shown.
    pub(crate) keys: &'static str,
    /// Its label in the key bar; `None` keeps it to the help screen.
    pub(crate) bar: Option<&'static str>,
    /// What it does, for the help screen.
    pub(crate) help: &'static str,
}

/// The key map of the Run tab, in the design's order.
pub(crate) const RUN_TAB: &[Binding] = &[
    Binding {
        keys: "r",
        bar: Some("rerun"),
        help: "Rerun the selected test, or the shown tests of the selected suite",
    },
    Binding {
        keys: "f",
        bar: Some("failed"),
        help: "Rerun the tests that failed in their latest run",
    },
    Binding {
        keys: "a",
        bar: Some("all"),
        help: "Run everything again",
    },
    Binding {
        keys: "x",
        bar: Some("stop"),
        help: "Stop the current run; cleanups still run (under --cargo, cargo is interrupted)",
    },
    Binding {
        keys: "w",
        bar: Some("watch"),
        help: "Watch mode on or off: rerun when a suite file, apitest.nova, a .env file or a spec changes",
    },
    Binding {
        keys: "/",
        bar: Some("filter"),
        help: "Filter the tree by test name, like --only (Enter keeps it, Esc clears it)",
    },
    Binding {
        keys: "t",
        bar: Some("timings"),
        help: "Cycle the right pane: detail, waterfall, slowest, percentiles per operation",
    },
    Binding {
        keys: "b",
        bar: Some("baseline"),
        help: "Pin the shown run, or in the runs pane the selected one, as the baseline; again unpins",
    },
    Binding {
        keys: "e",
        bar: Some("edit"),
        help: "Open the selected suite's file in $VISUAL or $EDITOR",
    },
    Binding {
        keys: "↑ ↓",
        bar: None,
        help: "Move in the tree or the runs pane, or scroll the detail pane",
    },
    Binding {
        keys: "Tab",
        bar: None,
        help: "Move between the tree, the detail pane and the runs pane",
    },
    Binding {
        keys: "← → Enter",
        bar: None,
        help: "Collapse, expand or toggle a suite; Enter in the runs pane opens the run",
    },
    Binding {
        keys: "Esc",
        bar: None,
        help: "Back from an opened run to the live one",
    },
    Binding {
        keys: "1 2 3 4 5",
        bar: None,
        help: "Switch tabs: 1 Run, 2 Call, 3 Contracts, 4 Load, 5 Env",
    },
    Binding {
        keys: "?",
        bar: Some("help"),
        help: "Help",
    },
    Binding {
        keys: "q",
        bar: Some("quit"),
        help: "Quit. During a run it waits for the run to finish",
    },
];

/// The key map of the Call tab.
pub(crate) const CALL_TAB: &[Binding] = &[
    Binding {
        keys: "s",
        bar: Some("send"),
        help: "Send the request; Esc cancels it while it is in flight",
    },
    Binding {
        keys: "S",
        bar: Some("save as step"),
        help: "Add the shown call to the suite in the form's last row, as a test with the call as its step, \
               expecting its status; refused while the call holds a credential",
    },
    Binding {
        keys: "↑ ↓",
        bar: None,
        help: "Move in the form, the response or the history",
    },
    Binding {
        keys: "← →",
        bar: None,
        help: "Pick a service, an actor or an operation; fold and unfold the response",
    },
    Binding {
        keys: "Enter",
        bar: Some("edit"),
        help: "Type into a row (Enter keeps it, Esc undoes), edit the body in $VISUAL or $EDITOR, \
               fold a response node, or bring back a call from the history",
    },
    Binding {
        keys: "Tab",
        bar: None,
        help: "Move between the form, the response and the history",
    },
    Binding {
        keys: "1 2 3 4 5",
        bar: None,
        help: "Switch tabs: 1 Run, 2 Call, 3 Contracts, 4 Load, 5 Env",
    },
    Binding {
        keys: "?",
        bar: Some("help"),
        help: "Help",
    },
    Binding {
        keys: "q",
        bar: Some("quit"),
        help: "Quit. During a run it waits for the run to finish",
    },
];

/// The key map of the Contracts tab.
pub(crate) const CONTRACTS_TAB: &[Binding] = &[
    Binding {
        keys: "u",
        bar: Some("update lock"),
        help: "Run everything and write the lockfile if the run passes, like --update-lock; asks first",
    },
    Binding {
        keys: "a",
        bar: Some("all"),
        help: "Run everything again, which checks drift again",
    },
    Binding {
        keys: "w",
        bar: Some("watch"),
        help: "Watch mode on or off: rerun when a suite file, apitest.nova, a .env file or a spec changes",
    },
    Binding {
        keys: "↑ ↓ ← →",
        bar: None,
        help: "Select a contract and a drift target; the pane below shows their findings",
    },
    Binding {
        keys: "PgUp PgDn",
        bar: None,
        help: "Scroll the findings",
    },
    Binding {
        keys: "1 2 3 4 5",
        bar: None,
        help: "Switch tabs: 1 Run, 2 Call, 3 Contracts, 4 Load, 5 Env",
    },
    Binding {
        keys: "?",
        bar: Some("help"),
        help: "Help",
    },
    Binding {
        keys: "q",
        bar: Some("quit"),
        help: "Quit. During a run it waits for the run to finish",
    },
];

/// The key map of the Env tab.
pub(crate) const ENV_TAB: &[Binding] = &[
    Binding {
        keys: "a",
        bar: Some("run"),
        help: "Run everything, once the variables resolve",
    },
    Binding {
        keys: "w",
        bar: Some("watch"),
        help: "Watch mode on or off: a saved .env file or apitest.nova reloads the variables",
    },
    Binding {
        keys: "↑ ↓",
        bar: None,
        help: "Scroll",
    },
    Binding {
        keys: "1 2 3 4 5",
        bar: None,
        help: "Switch tabs: 1 Run, 2 Call, 3 Contracts, 4 Load, 5 Env",
    },
    Binding {
        keys: "?",
        bar: Some("help"),
        help: "Help",
    },
    Binding {
        keys: "q",
        bar: Some("quit"),
        help: "Quit. During a run it waits for the run to finish",
    },
];

/// The key map of the Load tab.
pub(crate) const LOAD_TAB: &[Binding] = &[
    Binding {
        keys: "Enter",
        bar: Some("start"),
        help: "Start a load run of the selected test, like apitest load with the profile flags given",
    },
    Binding {
        keys: "x",
        bar: Some("stop"),
        help: "Stop the load run: no new iterations; cleanups and teardown still run",
    },
    Binding {
        keys: "↑ ↓",
        bar: None,
        help: "Select a test",
    },
    Binding {
        keys: "1 2 3 4 5",
        bar: None,
        help: "Switch tabs: 1 Run, 2 Call, 3 Contracts, 4 Load, 5 Env",
    },
    Binding {
        keys: "?",
        bar: Some("help"),
        help: "Help",
    },
    Binding {
        keys: "q",
        bar: Some("quit"),
        help: "Quit. During a load run it stops it first; during a run it waits for the run to finish",
    },
];

/// The keys at the prompt of an interactive test, which takes every key
/// while it is open.
pub(crate) const PROMPT: &[Binding] = &[
    Binding {
        keys: "Enter c y",
        bar: None,
        help: "Continue; at a confirm: yes; at a retry (also r): run the step again",
    },
    Binding {
        keys: "f n",
        bar: None,
        help: "Fail the test, with an optional note (Enter fails, Esc goes back)",
    },
    Binding {
        keys: "s",
        bar: None,
        help: "Skip the test",
    },
    Binding {
        keys: "a",
        bar: None,
        help: "Fail the test and stop the run; cleanups still run",
    },
    Binding {
        keys: "l",
        bar: None,
        help: "Show or hide the last response",
    },
    Binding {
        keys: "Esc",
        bar: None,
        help: "At an ask: from the answer to these keys and back (an ask_secret shows •)",
    },
    Binding {
        keys: "q Ctrl-C",
        bar: None,
        help: "Don't quit while a test waits: answer the prompt, or abort with a",
    },
];

/// The key bar's entries, `r rerun`, `f failed`, …, `q quit`, each with
/// the key a click on it presses. `w` shows whether watch mode is on
/// (`watch`), and is left out without watch mode.
pub(crate) fn bar(map: &[Binding], watch: Option<bool>) -> Vec<(Option<KeyCode>, String)> {
    map.iter()
        .filter_map(|b| {
            match (b.keys, b.bar, watch) {
                ("w", _, None) | (_, None, _) => None,
                ("w", Some(label), Some(on)) => {
                    Some(format!("w {label}: {}", if on { "on" } else { "off" }))
                }
                (keys, Some(label), _) => Some(format!("{keys} {label}")),
            }
            .map(|text| (code(b.keys), text))
        })
        .collect()
}

/// The key `keys` stands for: one character, or `Enter`.
fn code(keys: &str) -> Option<KeyCode> {
    let mut chars = keys.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(KeyCode::Char(c)),
        _ => (keys == "Enter").then_some(KeyCode::Enter),
    }
}

/// The help screen's lines: each key, padded, and what it does.
pub(crate) fn help(map: &[Binding]) -> Vec<String> {
    let width = map
        .iter()
        .map(|b| b.keys.chars().count())
        .max()
        .unwrap_or(0);
    map.iter()
        .map(|b| format!("{:width$}  {}", b.keys, b.help))
        .collect()
}
