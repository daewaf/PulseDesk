//! Per-outbound history. Catalog positions and display labels can change on every update.
use crate::{
    catalog::{Catalog, Node},
    platform,
    store::now,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Mutex,
};

const FILE: &str = "node-health.dpapi";
const RETAIN: u64 = 7 * 86400;
static WRITE: Mutex<()> = Mutex::new(());

pub fn key(node: &Node) -> u64 {
    let mut outbound = node.outbound.clone();
    if let Some(v) = outbound.as_object_mut() {
        v.remove("tag");
    }
    let mut h = DefaultHasher::new();
    outbound.to_string().hash(&mut h);
    h.finish()
}

#[derive(Default, Clone, Copy, Serialize, Deserialize)]
pub struct Sample {
    net: Option<u16>,
    codex: Option<u16>,
    delay: u64,
    jitter: u64,
    checked: u64,
    ws_checked: u64,
    passed: bool,
}
fn update(rate: Option<u16>, pass: bool) -> u16 {
    (rate.unwrap_or(500) * 2 + if pass { 1000 } else { 0 }) / 3
}
impl Sample {
    fn observe(&mut self, at: u64, ms: Option<u64>, ws: Option<bool>) {
        if at < self.checked {
            return;
        }
        if at.saturating_sub(self.checked) > 86400 {
            *self = Self::default();
        }
        self.checked = at;
        self.passed = ms.is_some();
        self.net = Some(update(self.net, self.passed));
        if let Some(ms) = ms {
            if self.delay > 0 {
                self.jitter = (self.jitter * 2 + self.delay.abs_diff(ms)) / 3;
                self.delay = (self.delay * 2 + ms) / 3;
            } else {
                self.delay = ms;
            }
        }
        if let Some(pass) = ws {
            self.codex = Some(update(self.codex, pass));
            self.ws_checked = at;
        }
    }
    // 35% Codex, 30% reachability, 20% latency, 10% stability, 5% diversity.
    // An old success is never sufficient for admission to the standby pool.
    pub fn score(&self, guard: bool, at: u64, diversity: u64, live: Option<u64>) -> u64 {
        let recent = at.saturating_sub(self.checked) < 3600;
        let net = if recent { self.net.unwrap_or(500) } else { 500 };
        let ws = if guard && at.saturating_sub(self.ws_checked) < 3600 {
            self.codex.unwrap_or(500)
        } else {
            500
        };
        let ms = live.unwrap_or(if recent && self.delay > 0 {
            self.delay
        } else {
            1500
        });
        let latency = 1_000_000 / (1000 + ms.min(60_000));
        let stability = if recent && self.delay > 0 {
            1_000_000 / (1000 + self.jitter.min(60_000))
        } else {
            500
        };
        let bias = if recent && self.passed && at.saturating_sub(self.checked) < 900 {
            100_000
        } else {
            0
        };
        bias + 35 * ws as u64 + 30 * net as u64 + 20 * latency + 10 * stability + 5 * diversity
    }
}
#[derive(Default, Serialize, Deserialize)]
pub struct History(HashMap<u64, Sample>);
impl History {
    pub fn load() -> Self {
        platform::read(FILE).unwrap_or_default()
    }
    pub fn get(&self, id: u64) -> Sample {
        self.0.get(&id).copied().unwrap_or_default()
    }
    pub fn record(&mut self, id: u64, ms: Option<u64>, ws: Option<bool>) {
        self.0.entry(id).or_default().observe(now(), ms, ws);
    }
    pub fn flush(&mut self) {
        let Ok(_guard) = WRITE.lock() else { return };
        let at = now();
        let other = Self::load();
        for (id, sample) in other.0 {
            if sample.checked > self.get(id).checked {
                self.0.insert(id, sample);
            }
        }
        self.0.retain(|_, s| at.saturating_sub(s.checked) < RETAIN);
        let _ = platform::save(FILE, self);
    }
}
pub fn benchmark(cat: &Catalog, last: &Value) {
    if last["key"] != cat.key {
        return;
    }
    let Some(at) = last["time"].as_u64() else {
        return;
    };
    if now().saturating_sub(at) > RETAIN {
        return;
    }
    let Ok(_guard) = WRITE.lock() else { return };
    let mut scores = History::load();
    let mut changed = false;
    for row in last["rows"].as_array().into_iter().flatten() {
        let Some(node) = row["id"].as_u64().and_then(|id| cat.nodes.get(id as usize)) else {
            continue;
        };
        if node.info.note {
            continue;
        }
        let item = scores.0.entry(key(node)).or_default();
        if at > item.checked {
            item.observe(at, row["ms"].as_u64(), None);
            changed = true;
        }
    }
    if changed {
        scores
            .0
            .retain(|_, s| now().saturating_sub(s.checked) < RETAIN);
        let _ = platform::save(FILE, &scores);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_across_groups_but_not_changes() {
        let a = crate::protocol::link("trojan", "demo@example.org:443#A", 3).unwrap();
        let b = crate::protocol::link("trojan", "demo@example.org:443#B", 90).unwrap();
        let c = crate::protocol::link("trojan", "demo@example.org:444#A", 3).unwrap();
        assert_eq!(key(&a), key(&b));
        assert_ne!(key(&a), key(&c));
    }
    #[test]
    fn recent_success_precedes_diversity() {
        let mut a = Sample::default();
        let mut b = Sample::default();
        let at = now();
        a.observe(at, Some(1500), Some(true));
        b.observe(at, None, None);
        assert!(a.score(true, at, 0, None) > b.score(true, at, 1000, None));
        let mut c = a;
        c.observe(at, Some(1500), Some(false));
        assert!(a.score(true, at, 0, None) > c.score(true, at, 0, None));
        assert_eq!(
            a.score(true, at + 7200, 0, None),
            b.score(true, at + 7200, 0, None)
        );
    }
}
