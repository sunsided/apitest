//! Which tests of the loaded suites a run runs: all, those whose name contains
//! a filter (`--only`), or exactly a set of harness ids (reruns).

use std::collections::BTreeSet;

use anyhow::{Result, bail};

use super::RunConfig;
use crate::suite::{Suite, TestCase};

/// Which tests a run selects ([`RunConfig::select`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Selection {
    /// Every test.
    #[default]
    All,
    /// Tests whose name contains one of these substrings, like `--only`.
    /// No substrings select no test.
    Matching(Vec<String>),
    /// Exactly the tests with these harness ids ([`Suite::test_id`]), so
    /// `create` doesn't also select `create_invoice_twice`. Ids no test has
    /// select nothing.
    Exact(BTreeSet<String>),
}

impl Selection {
    /// Whether `test` of `suite` is selected.
    #[must_use]
    pub fn selects(&self, suite: &Suite, test: &TestCase) -> bool {
        match self {
            Selection::All => true,
            Selection::Matching(filters) => filters.iter().any(|f| test.name.contains(f.as_str())),
            Selection::Exact(ids) => ids.contains(&suite.test_id(test)),
        }
    }
}

impl RunConfig {
    /// The run's selection: [`RunConfig::select`], or [`RunConfig::only`] as
    /// [`Selection::Matching`] if it is set.
    ///
    /// # Errors
    ///
    /// Fails when both are set: neither silently wins.
    pub fn selection(&self) -> Result<Selection> {
        match (&self.select, self.only.is_empty()) {
            (select, true) => Ok(select.clone()),
            (Selection::All, false) => Ok(Selection::Matching(self.only.clone())),
            _ => bail!("both `only` and `select` choose the tests of the run; set one of them"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A suite with a test whose name is a prefix of another's, and one with an
    /// explicit harness id.
    fn suite() -> Suite {
        let mut s = Suite::new("invoices")
            .test("create", |_cx| async { Ok(()) })
            .test("create_invoice_twice", |_cx| async { Ok(()) });
        s.add_test_with_id(
            "api::invoices::delete",
            "delete",
            crate::suite::TestOpts::default(),
            std::sync::Arc::new(|_cx| Box::pin(async { Ok(()) })),
        );
        s
    }

    /// The names of the tests `selection` selects.
    fn selected(selection: &Selection) -> Vec<String> {
        let s = suite();
        s.tests
            .iter()
            .filter(|t| selection.selects(&s, t))
            .map(|t| t.name.clone())
            .collect()
    }

    /// A set of harness ids.
    fn ids(ids: &[&str]) -> Selection {
        Selection::Exact(ids.iter().map(|&i| i.to_string()).collect())
    }

    #[test]
    fn all_selects_every_test() {
        assert_eq!(selected(&Selection::All).len(), 3);
    }

    #[test]
    fn matching_selects_by_substring() {
        let m = Selection::Matching(vec!["create".into()]);
        assert_eq!(selected(&m), ["create", "create_invoice_twice"]);
        assert_eq!(selected(&Selection::Matching(vec![])), Vec::<String>::new());
    }

    #[test]
    fn exact_selects_only_the_named_ids() {
        assert_eq!(selected(&ids(&["invoices::create"])), ["create"]);
        assert_eq!(selected(&ids(&["api::invoices::delete"])), ["delete"]);
        // An explicit id replaces `suite::name`, and a bare name is no id.
        let none = ids(&["invoices::delete", "create", "invoices::crea"]);
        assert_eq!(selected(&none), Vec::<String>::new());
    }

    #[test]
    fn only_becomes_matching_and_conflicts_with_select() {
        let mut c = RunConfig::default();
        assert_eq!(c.selection().unwrap(), Selection::All);

        c.only = vec!["create".into()];
        assert_eq!(
            c.selection().unwrap(),
            Selection::Matching(vec!["create".into()])
        );

        c.select = ids(&["invoices::create"]);
        assert!(c.selection().is_err());

        c.only = vec![];
        assert_eq!(c.selection().unwrap(), ids(&["invoices::create"]));
    }
}
