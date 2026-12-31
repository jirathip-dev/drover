use crate::config::{Config, RepoConfig};
use crate::ratchet::check::Lab;
use crate::ratchet::invariants::LawListChange;
use crate::ratchet::lower_counts::Names;
use crate::ratchet::measure::BaseOnly;
use crate::ratchet::recipe::{parse, Metric, Resolved};
use anyhow::{Context, Result};
use std::collections::BTreeMap;

#[derive(Default)]
pub struct FakeLab {
    pub recipes: BTreeMap<String, String>,
    pub values: BTreeMap<String, (f64, f64)>,
    pub changed: Vec<String>,
    pub measured: Vec<String>,
    /// Doors that fail: `"base"`, `"changed"`, `"before"` for a measure that fails at the base only, `"both"`, `"stopped"` for a stop during any measurement, and `"files:<metric>"` for a host without free files.
    pub broken: Vec<&'static str>,
    pub law_change: Option<LawListChange>,
}

impl FakeLab {
    /// A PR that touches the guards of `bug-tests`. Each of `values` is a guard with its value at the base and at the head.
    pub fn guards(values: &[(&str, f64, f64)], broken: &[&'static str]) -> Self {
        let recipe = |(name, ..): &(&str, f64, f64)| {
            format!(
                "[[metric]]\nname = \"{name}\"\nunit = \"bugs\"\nbetter = \"higher\"\nmeasure = \"true\"\n\
                 guard = \"pr\"\npaths = [\"tests/*.rs\"]\n\n"
            )
        };
        Self {
            recipes: [("bug-tests".to_string(), values.iter().map(recipe).collect())].into(),
            values: values.iter().map(|(name, b, h)| (name.to_string(), (*b, *h))).collect(),
            changed: vec!["tests/a.rs".into()],
            broken: broken.to_vec(),
            ..Self::default()
        }
    }

    fn door(&self, name: &str) -> Result<()> {
        if self.broken.contains(&name) {
            anyhow::bail!("{name} is broken");
        }
        Ok(())
    }

    fn measure(&mut self, what: String) -> Result<()> {
        self.measured.push(what);
        crate::process::go_on(Some(&|| self.broken.contains(&"stopped")))
    }
}

impl Lab for FakeLab {
    fn base_sha(&mut self) -> Result<String> {
        self.door("base")?;
        Ok("base1".into())
    }
    fn host(&self) -> String {
        "mini".into()
    }
    fn mask(&self, text: &str) -> String {
        text.replace("before", "***").replace("earlier", "***")
    }
    fn resolve(&mut self, job: &str) -> Result<Resolved> {
        Ok(match self.recipes.get(job) {
            Some(text) => {
                let parsed = parse(text, job)?;
                Resolved::Recipe {
                    from: crate::ratchet::recipe::Source::Repo,
                    metrics: parsed.metrics,
                }
            }
            None => Resolved::Skip("no recipe".into()),
        })
    }
    fn changed_files(&mut self) -> Result<Vec<String>> {
        self.door("changed")?;
        Ok(self.changed.clone())
    }
    fn ab(&mut self, metric: &Metric) -> Result<(Vec<f64>, Vec<f64>)> {
        self.measure(metric.name.clone())?;
        let files = format!("files:{}", metric.name);
        if self.broken.iter().any(|door| *door == files) {
            return Err(std::io::Error::from_raw_os_error(24)).context("reading base/tests");
        }
        self.door("both")?;
        self.door("before").context(BaseOnly)?;
        let (b, h) = self.values.get(&metric.name).copied().unwrap_or((1.0, 1.0));
        Ok((vec![b], vec![h]))
    }
    fn names(&mut self, metric: &Metric) -> Result<Option<Names>> {
        let (base, head) = self.values.get(&metric.name).copied().unwrap_or((1.0, 1.0));
        let lost = (1_u32..).take_while(|n| f64::from(*n) <= base - head);
        let gone = lost.map(|n| format!("{} {n}", metric.name)).collect();
        Ok(Some(Names { gone, new: vec![] }))
    }
    fn law_list_change(&mut self) -> Result<Option<LawListChange>> {
        Ok(self.law_change.clone())
    }
    fn compare_with(&mut self, _: &str) -> Result<()> {
        Ok(())
    }
}

pub fn tool_test_config() -> Config {
    let mut cfg = Config::default();
    cfg.repo.insert(
        "app".into(),
        RepoConfig {
            slug: "org/app".into(),
            ..RepoConfig::default()
        },
    );
    cfg.repo.insert(
        "gatekeeper".into(),
        RepoConfig {
            slug: "org/gatekeeper".into(),
            ..RepoConfig::default()
        },
    );
    cfg
}
