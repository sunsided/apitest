//! Run-scoped fixtures: set up once per run, their values put on the run
//! frame of every suite.

use anyhow::{Result, anyhow, bail};
use serde_json::Value;

use super::{RunConfig, make_shared, setup_fixtures};
use crate::context::{Ctx, Scope};
use crate::suite::Suite;

/// The [`Scope::Run`] fixtures of a run, set up: their values, and the
/// context that holds their teardowns until [`RunFixtures::teardown`].
///
/// A run is whatever shares one `RunFixtures`: the whole process under the
/// `cargo test` harness and `apitest run`, a single process under nextest
/// (which runs every test in a process of its own), and one call of
/// [`super::run_suite`] or [`super::run_suites`]. Values are kept in memory
/// only, never in the state directory.
pub struct RunFixtures {
    /// The context the fixtures were set up in; `None` when there are none.
    cx: Option<Ctx>,
    /// Fixture name and value, in setup order.
    values: Vec<(String, Value)>,
}

impl RunFixtures {
    /// A run without run fixtures.
    #[must_use]
    pub fn none() -> Self {
        RunFixtures {
            cx: None,
            values: vec![],
        }
    }

    /// Sets up the run fixtures declared in any of `suites`, in suite order
    /// and then in declaration order. They see the run's configuration, but
    /// no contracts: they send raw requests or act through actors.
    ///
    /// # Errors
    ///
    /// Fails when the run's selection is contradictory
    /// ([`RunConfig::selection`]), when two run fixtures share a name, or when
    /// one fails or times out. The teardowns of the fixtures set up before
    /// then run right away; their failures are part of the error.
    pub async fn setup(suites: &[Suite], cfg: &RunConfig) -> Result<Self> {
        cfg.selection()?;
        let mut run = Suite::new("run");
        for f in suites.iter().flat_map(|s| s.fixtures_for(Scope::Run)) {
            if run.fixtures.iter().any(|g| g.name == f.name) {
                bail!("run fixture '{}' is declared twice", f.name);
            }

            run.fixtures.push(f.clone());
        }

        if run.fixtures.is_empty() {
            return Ok(Self::none());
        }

        let cx = Ctx::root(make_shared(&run, cfg)?);
        if let Err(e) = setup_fixtures(&run, &cx, Scope::Run).await {
            let errors = cx.unwind().await;
            if errors.is_empty() {
                return Err(e);
            }

            return Err(anyhow!("{e:#}\nthen: {}", errors.join("\n")));
        }

        let values = run
            .fixtures
            .iter()
            .map(|f| (f.name.clone(), cx.get(&f.name).unwrap_or(Value::Null)))
            .collect();
        Ok(RunFixtures {
            cx: Some(cx),
            values,
        })
    }

    /// Puts the values on `root`, the run frame of one suite.
    pub(crate) fn apply(&self, root: &Ctx) -> Result<()> {
        for (name, value) in &self.values {
            root.set(name.clone(), value)?;
        }

        Ok(())
    }

    /// Runs the teardowns of the run fixtures, last one first. Returns one
    /// message per failed teardown.
    pub async fn teardown(self) -> Vec<String> {
        match self.cx {
            Some(cx) => cx.unwind().await,
            None => vec![],
        }
    }
}
