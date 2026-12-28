use crate::model::StatusSnapshot;
use std::sync::Arc;

#[cfg(test)]
mod tests;

/// A status and its JSON. Both always have the same `now`.
pub struct StatusJson {
    snap: StatusSnapshot,
    bytes: Arc<[u8]>,
    tail_offset: Option<usize>,
}

impl StatusJson {
    pub fn new(snap: StatusSnapshot) -> serde_json::Result<Self> {
        let bytes: Arc<[u8]> = Arc::from(serde_json::to_vec(&snap)?);
        let prefix = now_prefix(snap.now);
        let tail = bytes.strip_prefix(prefix.as_bytes());
        let tail_offset = tail.filter(|t| t.starts_with(b",")).map(|_| prefix.len());
        Ok(Self {
            snap,
            bytes,
            tail_offset,
        })
    }

    pub fn bytes(&self) -> Arc<[u8]> {
        Arc::clone(&self.bytes)
    }

    /// The JSON of `snap` made from the kept bytes, when only `now` differs. Otherwise `None`, and nothing changes.
    pub fn reuse(&mut self, snap: &mut StatusSnapshot) -> Option<Arc<[u8]>> {
        let now = std::mem::replace(&mut snap.now, self.snap.now);
        let same = self.snap == *snap;
        snap.now = now;
        if !same {
            return None;
        }
        if self.snap.now != now {
            let tail = self.bytes.get(self.tail_offset?..)?;
            let prefix = now_prefix(now);
            let bytes = [prefix.as_bytes(), tail].concat();
            self.tail_offset = Some(prefix.len());
            self.bytes = Arc::from(bytes);
            self.snap.now = now;
        }
        Some(self.bytes())
    }
}

fn now_prefix(now: i64) -> String {
    format!("{{\"now\":{now}")
}
