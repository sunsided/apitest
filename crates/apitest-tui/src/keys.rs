//! The key map: one table, from which the key bar and the help screen are
//! generated, so neither lists a key the build doesn't handle.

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
        keys: "a",
        bar: Some("all"),
        help: "Run everything again",
    },
    Binding {
        keys: "1",
        bar: None,
        help: "Switch to the Run tab",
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

/// The key bar: `a all · ? help · q quit`.
pub(crate) fn bar(map: &[Binding]) -> String {
    map.iter()
        .filter_map(|b| b.bar.map(|label| format!("{} {label}", b.keys)))
        .collect::<Vec<_>>()
        .join(" · ")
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
