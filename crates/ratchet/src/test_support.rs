use crate::ratchet::check::Lab;
use crate::ratchet::invariants::LawListChange;
use crate::ratchet::measure::NetworkAb;
use crate::ratchet::recipe::{parse, Metric, Network, Resolved};
use anyhow::Result;
use std::collections::BTreeMap;

pub struct FakeLab {
    pub recipes: BTreeMap<String, String>,
    pub values: BTreeMap<String, (f64, f64)>,
    pub changed: Vec<String>,
    pub measured: Vec<String>,
    /// Doors that fail: `"base"`, `"changed"`, `"network"`.
    pub broken: Vec<&'static str>,
    /// Optional pre-baked `[network]` A/B outcome for tests.
    pub network_ab: Option<NetworkAb>,
    pub law_change: Option<LawListChange>,
}

impl FakeLab {
    fn door(&self, name: &str) -> Result<()> {
        if self.broken.contains(&name) {
            anyhow::bail!("{name} is broken");
        }
        Ok(())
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
    fn resolve(&mut self, job: &str) -> Result<Resolved> {
        Ok(match self.recipes.get(job) {
            Some(text) => {
                let parsed = parse(text, job)?;
                Resolved::Recipe {
                    from: crate::ratchet::recipe::Source::Repo,
                    metrics: parsed.metrics,
                    network: parsed.network.map(Box::new),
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
        self.measured.push(metric.name.clone());
        let (b, h) = self.values.get(&metric.name).copied().unwrap_or((1.0, 1.0));
        Ok((vec![b], vec![h]))
    }
    fn ab_network(&mut self, job: &str, _net: &Network) -> Result<NetworkAb> {
        self.measured.push(format!("{job}[network]"));
        self.door("network")?;
        self.network_ab
            .clone()
            .ok_or_else(|| anyhow::anyhow!("no network_ab configured"))
    }
    fn law_list_change(&mut self) -> Result<Option<LawListChange>> {
        Ok(self.law_change.clone())
    }
}
