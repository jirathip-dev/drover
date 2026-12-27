use super::{NeedItem, NeedKind, NeedSource, NeedsYou, DISK_ID};
use crate::db::Store;
use crate::service::DroverService;
use crate::webhook::Event;
use anyhow::Result;

pub(crate) const OPENED: &str = "needs_you.opened";
pub(crate) const CLEARED: &str = "needs_you.cleared";

const TRIES: usize = 3;

struct Changes {
    opened: Vec<NeedItem>,
    cleared: Vec<NeedItem>,
}

impl NeedsYou {
    fn may_miss(&self, item: &NeedItem) -> bool {
        let source = match item.kind {
            NeedKind::Ask => NeedSource::Asks,
            NeedKind::StuckLane if item.id == DISK_ID => NeedSource::Queue,
            NeedKind::StuckLane => NeedSource::Lanes,
            NeedKind::Mirror => NeedSource::Mirrors,
            NeedKind::Backup => NeedSource::Backup,
        };
        self.unreadable
            .iter()
            .any(|u| u.source == source && u.repo.as_ref().is_none_or(|repo| *repo == item.repo))
    }

    fn changes(self, told: &[NeedItem]) -> Changes {
        let listed = |items: &[NeedItem], id: &str| items.iter().any(|i| i.id == id);
        let cleared = told
            .iter()
            .filter(|t| !listed(&self.items, &t.id) && !self.may_miss(t))
            .cloned()
            .collect();
        let opened = self.items.into_iter().filter(|i| !listed(told, &i.id)).collect();
        Changes { opened, cleared }
    }
}

impl DroverService {
    pub(crate) fn announce_needs_you(&self) {
        if let Err(err) = self.announce_needs_you_at(Store::now_ts()) {
            let detail = serde_json::json!({ "error": format!("{err:#}") });
            drop(self.append_event("drover", None, "needs-you-events-failed", "drover", &detail));
        }
    }

    pub(crate) fn announce_needs_you_at(&self, now: i64) -> Result<()> {
        let cfg = self.read_cfg()?;
        if !cfg.webhook.iter().any(|h| h.wants(OPENED) || h.wants(CLEARED)) {
            return Ok(());
        }
        for _ in 0..TRIES {
            let told = self.with_store(Store::needs_you_told)?;
            let Changes { opened, cleared } = self.needs_you_at(now)?.changes(&told);
            if opened.is_empty() && cleared.is_empty() {
                return Ok(());
            }
            if self.with_store(|s| s.needs_you_tell(&told, &opened, &cleared))? {
                for item in &opened {
                    self.send_webhooks(&Event::need(OPENED, item));
                }
                for item in &cleared {
                    self.send_webhooks(&Event::need(CLEARED, item));
                }
                return Ok(());
            }
        }
        Ok(())
    }
}
