//! Probe a small batch through shared cores; only finalists get their own Session.
use super::{endpoint, Slot, COOLDOWN};
use crate::{
    catalog::Catalog,
    core::Core,
    network,
    quality::{self, History},
    store::{self, Store},
};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::mpsc::{self, UnboundedReceiver},
    task::{JoinHandle, JoinSet},
};

const BATCH: usize = 16;
const RESERVE: usize = 8;
const MAX_AGE: Duration = Duration::from_secs(90);
struct Batch {
    results: UnboundedReceiver<(usize, Option<u64>)>,
    job: JoinHandle<()>,
}
impl Drop for Batch {
    fn drop(&mut self) {
        self.job.abort();
    }
}
impl Batch {
    fn start(cat: Arc<Catalog>, ids: Vec<usize>) -> Self {
        let (tx, results) = mpsc::unbounded_channel();
        let job = tokio::spawn(async move {
            let mut cores = JoinSet::new();
            for hy in [false, true] {
                let ids = ids
                    .iter()
                    .copied()
                    .filter(|&id| cat.nodes[id].hy() == hy)
                    .collect::<Vec<_>>();
                if ids.is_empty() {
                    continue;
                }
                let cat = cat.clone();
                let tx = tx.clone();
                cores.spawn(async move {
                    let Ok(core) = Core::start(&cat, &ids, false).await else {
                        for id in ids {
                            let _ = tx.send((id, None));
                        }
                        return;
                    };
                    let mut checks = JoinSet::new();
                    for &(id, port) in &core.ports {
                        checks.spawn(async move { (id, network::quick(port, 2000).await) });
                    }
                    while let Some(result) = checks.join_next().await {
                        if let Ok(sample) = result {
                            if tx.send(sample).is_err() {
                                break;
                            }
                        }
                    }
                    drop(core);
                });
            }
            while cores.join_next().await.is_some() {}
        });
        Self { job, results }
    }
}

pub(super) struct Plan {
    pub cat: Arc<Catalog>,
    pub cfg: Arc<Store>,
    sources: Vec<usize>,
    keys: Vec<u64>,
    history: History,
    batch: Option<Batch>,
    reserve: HashMap<usize, (Instant, u64)>,
    retry: HashMap<usize, Instant>,
    background: Instant,
    next_scan: Instant,
    next_upgrade: Instant,
    dirty: bool,
}
impl Plan {
    pub fn new(cfg: &Store) -> Self {
        let cat = Arc::new(cfg.catalog());
        // Reuse matching reports made by older versions, then index by outbound.
        if let Some(last) = std::fs::read(crate::cache_file())
            .ok()
            .and_then(|data| serde_json::from_slice::<serde_json::Value>(&data).ok())
        {
            if last["key"] == cat.key {
                quality::benchmark(&cat, &last);
            } else if cfg.enabled_groups().count() < cfg.groups.len() {
                let mut all = cfg.clone();
                all.enabled = (0..cfg.groups.len()).collect();
                quality::benchmark(&all.catalog(), &last);
            }
        }
        Self::from_catalog(cfg, cat, History::load())
    }
    fn from_catalog(cfg: &Store, cat: Arc<Catalog>, history: History) -> Self {
        let keys = cat.nodes.iter().map(quality::key).collect();
        let sources = cfg
            .enabled_groups()
            .flat_map(|i| std::iter::repeat_n(i, cfg.groups[i].nodes.len()))
            .collect();
        Self {
            cat,
            cfg: Arc::new(cfg.clone()),
            sources,
            keys,
            history,
            batch: None,
            reserve: HashMap::new(),
            retry: HashMap::new(),
            background: Instant::now(),
            next_scan: Instant::now(),
            next_upgrade: Instant::now() + Duration::from_secs(15),
            dirty: false,
        }
    }
    pub fn exclude(&mut self, id: usize) {
        self.retry.insert(id, Instant::now() + COOLDOWN);
        self.reserve.remove(&id);
        self.next_scan = Instant::now();
    }
    pub fn observe(&mut self, id: usize, ms: Option<u64>, ws: Option<bool>) {
        self.history.record(self.keys[id], ms, ws);
        self.dirty = true;
    }
    fn score(&self, id: usize, occupied: &[usize], at: u64) -> u64 {
        let different_host = !occupied
            .iter()
            .any(|&j| endpoint(&self.cat.nodes[j]).0 == endpoint(&self.cat.nodes[id]).0);
        let different_source = !occupied
            .iter()
            .any(|&j| self.sources[j] == self.sources[id]);
        let diversity = u64::from(different_host) * 600 + u64::from(different_source) * 400;
        self.history.get(self.keys[id]).score(
            self.cfg.guarding(),
            at,
            diversity,
            self.reserve.get(&id).map(|v| v.1),
        )
    }
    fn available(&self, id: usize, used: &[usize]) -> bool {
        let n = &self.cat.nodes[id];
        !n.info.note
            && !self.retry.contains_key(&id)
            && !used
                .iter()
                .any(|&j| endpoint(n) == endpoint(&self.cat.nodes[j]))
    }
    pub fn take(&mut self, primary: usize, slots: &[Slot]) -> Option<usize> {
        let used = occupied(primary, slots);
        let at = store::now();
        let id = self
            .reserve
            .keys()
            .copied()
            .filter(|&id| self.available(id, &used))
            .max_by_key(|&id| (self.score(id, &used, at), std::cmp::Reverse(id)))?;
        self.reserve.remove(&id);
        Some(id)
    }
    // Once two verified slots exist, improve diversity only if replacing one
    // would add an independent source/host and the other slot can stay ready.
    fn spread(&self, ids: [usize; 3]) -> u8 {
        let mut points = 0;
        for (i, &id) in ids.iter().enumerate() {
            if ids[..i]
                .iter()
                .all(|&j| self.sources[j] != self.sources[id])
            {
                points += 2;
            }
            if ids[..i]
                .iter()
                .all(|&j| endpoint(&self.cat.nodes[j]).0 != endpoint(&self.cat.nodes[id]).0)
            {
                points += 1;
            }
        }
        points
    }
    pub fn replacement(&self, primary: usize, a: usize, b: usize, id: usize) -> Option<usize> {
        let current = self.spread([primary, a, b]);
        let keep_a = self.spread([primary, a, id]);
        let keep_b = self.spread([primary, b, id]);
        if keep_a.max(keep_b) <= current {
            return None;
        }
        if keep_a == keep_b {
            let now = store::now();
            return Some(usize::from(
                self.score(a, &[primary], now) >= self.score(b, &[primary], now),
            ));
        }
        Some(usize::from(keep_a > keep_b))
    }
    pub fn upgrade(&mut self, primary: usize, slots: &[Slot]) -> Option<usize> {
        if Instant::now() < self.next_upgrade
            || slots.len() != 2
            || slots.iter().any(|s| s.work.is_some())
        {
            return None;
        }
        self.next_upgrade = Instant::now() + Duration::from_secs(60);
        let used = occupied(primary, slots);
        let at = store::now();
        let id = self
            .reserve
            .keys()
            .copied()
            .filter(|&id| {
                self.available(id, &used)
                    && self
                        .replacement(primary, slots[0].id, slots[1].id, id)
                        .is_some()
            })
            .max_by_key(|&id| self.score(id, &used, at))?;
        self.reserve.remove(&id);
        Some(id)
    }
    pub fn pending(&self) -> bool {
        self.batch.is_some()
    }
    pub fn count(&self) -> usize {
        self.reserve.len()
    }
    pub fn poll(&mut self, primary: usize, slots: &[Slot]) {
        let now = Instant::now();
        self.retry.retain(|_, until| *until > now);
        self.reserve
            .retain(|_, (t, _)| now.duration_since(*t) < MAX_AGE);
        let mut finished = false;
        if let Some(scan) = &mut self.batch {
            loop {
                match scan.results.try_recv() {
                    Ok((id, ms)) => {
                        self.history.record(self.keys[id], ms, None);
                        self.dirty = true;
                        if let Some(ms) = ms {
                            self.reserve.insert(id, (now, ms));
                        } else {
                            self.retry.insert(id, now + COOLDOWN);
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        finished = true;
                        break;
                    }
                }
            }
        }
        if finished {
            self.batch = None;
            let used = occupied(primary, slots);
            let at = store::now();
            let mut best = self.reserve.keys().copied().collect::<Vec<_>>();
            best.sort_by_key(|&id| std::cmp::Reverse(self.score(id, &used, at)));
            for id in best.into_iter().skip(RESERVE) {
                self.reserve.remove(&id);
            }
        }
        if self.dirty && self.batch.is_none() {
            self.history.flush();
            self.dirty = false;
        }
    }
    pub fn replenish(&mut self, primary: usize, slots: &[Slot]) {
        let now = Instant::now();
        if self.batch.is_some() || now < self.next_scan {
            return;
        }
        let urgent = slots.len() < 2 && self.reserve.is_empty();
        if !urgent && (now < self.background || self.reserve.len() >= 4) {
            return;
        }
        if !self.dirty {
            self.history = History::load();
        }
        let mut used = occupied(primary, slots);
        used.extend(self.reserve.keys().copied());
        let at = store::now();
        let mut candidates: Vec<_> = (0..self.cat.nodes.len())
            .filter(|&id| self.available(id, &used))
            .collect();
        candidates.sort_by_cached_key(|&id| std::cmp::Reverse(self.score(id, &used, at)));
        // Use some of the coarse probes to explore other subscriptions, even
        // if one subscription filled the entire front of the ranking.
        let mut ids = Vec::new();
        let mut seen = vec![self.sources[primary]];
        for &id in &candidates {
            if !seen.contains(&self.sources[id]) && self.available(id, &ids) {
                seen.push(self.sources[id]);
                ids.push(id);
                if ids.len() >= 4 {
                    break;
                }
            }
        }
        for id in candidates {
            if !self.available(id, &ids) {
                continue;
            }
            ids.push(id);
            if ids.len() == BATCH {
                break;
            }
        }
        if ids.is_empty() {
            self.next_scan = self.retry.values().copied().min().unwrap_or(now + COOLDOWN);
            return;
        }
        self.batch = Some(Batch::start(self.cat.clone(), ids));
        self.background = now + Duration::from_secs(60);
    }
}
fn occupied(primary: usize, slots: &[Slot]) -> Vec<usize> {
    std::iter::once(primary)
        .chain(slots.iter().map(|s| s.id))
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{protocol, store::Group};
    fn fixture() -> Plan {
        let group = |links: Vec<&str>| Group {
            name: "demo".into(),
            url: String::new(),
            agent: String::new(),
            nodes: links
                .into_iter()
                .enumerate()
                .map(|(i, raw)| protocol::link("trojan", raw, i).unwrap())
                .collect(),
            selected: 0,
            skipped: 0,
            notice: String::new(),
            updated: 0,
            interval: 0,
        };
        let cfg = Store {
            origin: Default::default(),
            groups: vec![
                group(vec![
                    "demo@a.example.org:1",
                    "demo@a.example.org:1",
                    "demo@a.example.org:2",
                    "demo@a.example.org:3",
                    "demo@b.example.org:1",
                ]),
                group(vec![
                    "demo@c.example.org:1",
                    "demo@d.example.org:1#剩余流量",
                ]),
            ],
            group: 0,
            enabled: vec![0, 1],
            plans: vec![],
            plan: 0,
            dns: Default::default(),
            auto: true,
            smart: true,
            codex: true,
            stall: 10,
            bypass: String::new(),
            port: 10808,
            inbound: Default::default(),
        };
        Plan::from_catalog(&cfg, Arc::new(cfg.catalog()), History::default())
    }
    #[test]
    fn select_by_health_allow_shared_host_and_isolate_cooldown() {
        let mut p = fixture();
        for id in 0..7 {
            p.reserve.insert(id, (Instant::now(), 100));
        }
        assert!(!p.available(1, &[0]));
        assert!(!p.available(6, &[]));
        p.observe(2, Some(160), Some(true));
        assert_eq!(p.take(0, &[]), Some(2));
        p.exclude(5);
        assert!(!p.available(5, &[]));
        assert_eq!(p.take(0, &[]), Some(4));
        assert_eq!(p.take(0, &[]), Some(3));
        assert_eq!(p.take(0, &[]), None);
        p.retry.insert(5, Instant::now());
        p.dirty = false;
        p.poll(0, &[]);
        assert!(p.available(5, &[]));
    }
    #[test]
    fn only_upgrade_to_better_diversity() {
        let p = fixture();
        assert_eq!(p.replacement(0, 2, 4, 5), Some(0));
        assert_eq!(p.replacement(0, 4, 5, 2), None);
    }
}
