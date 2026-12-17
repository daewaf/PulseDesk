use crate::{
    catalog::{Catalog, Node},
    network::{self, Session},
    store::Store,
};
use serde_json::{json, Value as V};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::task::JoinHandle;

const REFRESH: Duration = Duration::from_secs(10);
const COOLDOWN: Duration = Duration::from_secs(60);

fn fresh(
    checked: Instant,
    completed: Instant,
    incident: Option<Instant>,
    local_exit: bool,
    now: Instant,
) -> bool {
    if local_exit {
        now.duration_since(completed) <= REFRESH + Duration::from_secs(2)
    } else {
        incident.is_some_and(|t| checked >= t)
            && now.duration_since(completed) < Duration::from_secs(4)
    }
}
struct Verified {
    session: Arc<Session>,
    ms: u64,
    checked: Instant,
    completed: Instant,
    websocket: Option<Instant>,
}
struct Slot {
    id: usize,
    ready: Option<Verified>,
    work: Option<JoinHandle<Option<Verified>>>,
}
impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(t) = self.work.take() {
            t.abort()
        }
    }
}
async fn verify(session: Arc<Session>, guard: bool, prior: Option<Instant>) -> Option<Verified> {
    let checked = Instant::now();
    let ms = network::quick(session.health, 2200).await?;
    let websocket = if guard {
        let full = prior.is_none_or(|t| t.elapsed() >= crate::codex::TTL);
        if crate::codex::probe(session.diagnostic, full).await != crate::codex::Verdict::Good {
            return None;
        }
        if full {
            Some(Instant::now())
        } else {
            prior
        }
    } else {
        None
    };
    session.alive().then_some(Verified {
        session,
        ms,
        checked,
        completed: Instant::now(),
        websocket,
    })
}
#[cfg(test)]
pub async fn accept_guarded(session: Arc<Session>) -> bool {
    verify(session, true, None).await.is_some()
}
impl Slot {
    fn new(id: usize, cfg: Arc<Store>, cat: Arc<Catalog>) -> Self {
        let work = tokio::spawn(async move {
            let session = Session::prepare(&cfg, &cat, id).await;
            #[cfg(test)]
            if let Err(e) = &session {
                eprintln!("prepare {id}: {e}");
            }
            let checked = verify(Arc::new(session.ok()?), cfg.guarding(), None).await;
            #[cfg(test)]
            println!(
                "candidate {id} {} {:?}",
                cat.nodes[id].info.kind,
                checked.as_ref().map(|x| x.ms)
            );
            checked
        });
        Self {
            id,
            ready: None,
            work: Some(work),
        }
    }
    fn refresh(&mut self, incident: Option<Instant>) {
        if self.work.is_some() {
            return;
        }
        if let Some(v) = &self.ready {
            let interval = if incident.is_some() {
                Duration::from_secs(5)
            } else {
                REFRESH
            };
            if v.completed.elapsed() >= interval || incident.is_some_and(|t| v.checked < t) {
                self.work = Some(tokio::spawn(verify(
                    v.session.clone(),
                    v.websocket.is_some(),
                    if incident.is_some() {
                        None
                    } else {
                        v.websocket
                    },
                )));
            }
        }
    }
}

fn endpoint(n: &Node) -> (&str, &V) {
    let v = &n.outbound;
    if n.hy() {
        let port = if v["server_port"].is_null() {
            &v["server_ports"]
        } else {
            &v["server_port"]
        };
        (v["server"].as_str().unwrap_or(""), port)
    } else {
        let addr = &v["settings"][n.xray_server_key()][0];
        (addr["address"].as_str().unwrap_or(""), &addr["port"])
    }
}
fn region(name: &str) -> String {
    let flag: String = name
        .chars()
        .filter(|c| ('\u{1f1e6}'..='\u{1f1ff}').contains(c))
        .take(2)
        .collect();
    if flag.chars().count() == 2 {
        return flag;
    }
    name.split(['|', '｜', '·'])
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches(|c: char| c.is_ascii_digit() || c == '-' || c.is_whitespace())
        .to_lowercase()
}

#[derive(Default)]
pub struct Pool {
    slots: Vec<Slot>,
    retry: HashMap<usize, Instant>,
    fill_after: Option<Instant>,
    pub incident: Option<Instant>,
    misses: u8,
}
impl Pool {
    #[cfg(test)]
    pub fn ready(&self) -> Vec<(usize, Arc<Session>)> {
        self.slots
            .iter()
            .filter_map(|s| s.ready.as_ref().map(|v| (s.id, v.session.clone())))
            .collect()
    }
    pub fn view(&self) -> V {
        let slots: Vec<_> = self
            .slots
            .iter()
            .map(|s| json!({"id":s.id,"ms":s.ready.as_ref().map(|v|v.ms),"codex":s.ready.as_ref().is_some_and(|v|v.websocket.is_some())}))
            .collect();
        json!({"slots":slots,"checking":self.incident.is_some()})
    }
    pub fn suspect(&mut self) {
        self.incident.get_or_insert_with(Instant::now);
        for s in &mut self.slots {
            s.refresh(self.incident)
        }
    }
    pub fn recover(&mut self) {
        self.incident = None;
    }
    fn exclude(&mut self, id: usize) {
        self.retry.insert(id, Instant::now() + COOLDOWN);
    }
    pub fn promoted(&mut self, old: usize, id: usize) {
        self.slots.retain(|s| s.id != id);
        self.exclude(old);
        self.fill_after = None;
        self.incident = None;
        self.misses = 0;
    }
    pub fn best(&self, local_exit: bool) -> Option<(usize, Arc<Session>, u64)> {
        self.slots
            .iter()
            .filter_map(|s| {
                let v = s.ready.as_ref()?;
                (fresh(
                    v.checked,
                    v.completed,
                    self.incident,
                    local_exit,
                    Instant::now(),
                ) && v.session.alive()
                    && v.websocket
                        .is_none_or(|t| t.elapsed() < crate::codex::TTL + REFRESH))
                .then(|| (s.id, v.session.clone(), v.ms))
            })
            .min_by_key(|v| v.2)
    }
    fn pick(
        &self,
        cat: &Catalog,
        primary: usize,
        latencies: &HashMap<usize, u64>,
    ) -> Option<usize> {
        let current = &cat.nodes[primary];
        let zone = region(&current.info.name);
        let used: Vec<_> = std::iter::once(primary)
            .chain(self.slots.iter().map(|s| s.id))
            .map(|id| endpoint(&cat.nodes[id]))
            .collect();
        cat.nodes
            .iter()
            .enumerate()
            .filter(|(id, n)| {
                !n.info.note && !self.retry.contains_key(id) && !used.contains(&endpoint(n))
            })
            .min_by_key(|(id, n)| {
                let host = endpoint(n).0;
                (
                    used.iter().any(|(h, _)| *h == host),
                    !latencies.contains_key(id),
                    n.info.kind != current.info.kind && !latencies.contains_key(id),
                    !zone.is_empty() && region(&n.info.name) != zone,
                    latencies.get(id).copied().unwrap_or(u64::MAX),
                    n.info.kind != current.info.kind,
                    *id,
                )
            })
            .map(|(id, _)| id)
    }
    fn fill(&mut self, cfg: &Store) {
        let now = Instant::now();
        self.retry.retain(|_, until| *until > now);
        let cat = Arc::new(cfg.catalog());
        let last: V = std::fs::read(crate::cache_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut latencies = HashMap::new();
        if last["key"] == cat.key {
            for r in last["rows"].as_array().into_iter().flatten() {
                if let (Some(id), Some(ms)) = (r["id"].as_u64(), r["ms"].as_u64()) {
                    latencies.insert(id as usize, ms);
                }
            }
        }
        let cfg = Arc::new(cfg.clone());
        while self.slots.len() < 2 {
            let Some(id) = self.pick(&cat, cfg.current().selected, &latencies) else {
                self.fill_after =
                    Some(self.retry.values().copied().min().unwrap_or(now + COOLDOWN));
                break;
            };
            self.slots.push(Slot::new(id, cfg.clone(), cat.clone()));
        }
    }
    // Only collect completed jobs. Warming up a slow node must never hold up a takeover.
    pub async fn step(&mut self, cfg: &Store) -> bool {
        let mut changed = false;
        for i in (0..self.slots.len()).rev() {
            let slot = &mut self.slots[i];
            let dead = slot.ready.as_ref().is_some_and(|v| !v.session.alive());
            if !dead && slot.work.as_ref().is_some_and(|t| t.is_finished()) {
                slot.ready = slot.work.take().unwrap().await.ok().flatten();
                changed = true;
                if slot.ready.is_some() {
                    self.misses = 0;
                }
            }
            if dead || (slot.ready.is_none() && slot.work.is_none()) {
                let id = self.slots.remove(i).id;
                self.exclude(id);
                self.misses = self.misses.saturating_add(1);
                let delay = if self.misses <= 4 {
                    0
                } else {
                    (self.misses as u64 - 4).min(8)
                };
                self.fill_after = Some(Instant::now() + Duration::from_secs(delay));
                changed = true;
            } else {
                slot.refresh(self.incident)
            }
        }
        if self.slots.len() < 2 && self.fill_after.is_none_or(|t| Instant::now() >= t) {
            let count = self.slots.len();
            self.fill(cfg);
            changed |= count != self.slots.len();
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Info;
    #[test]
    fn distinguish_servers() {
        let a = crate::protocol::link("trojan", "demo@example.org:443", 0).unwrap();
        let b = crate::protocol::link("ss", "aes-256-gcm:demo@example.com:443", 1).unwrap();
        assert_ne!(endpoint(&a), endpoint(&b));
        assert_eq!(endpoint(&a).0, "example.org");
    }
    #[test]
    fn stale_evidence_never_triggers_remote_failover() {
        let t = Instant::now();
        let incident = Some(t + Duration::from_millis(50));
        let now = t + Duration::from_secs(2);
        assert!(!fresh(t, t, None, false, now));
        assert!(!fresh(t, t, incident, false, now));
        assert!(fresh(t, t, incident, true, now));
        assert!(fresh(t + Duration::from_secs(1), now, incident, false, now));
        assert!(!fresh(
            now,
            now,
            incident,
            false,
            now + Duration::from_secs(5)
        ));
        assert!(!fresh(now, now, None, true, now + Duration::from_secs(13)));
    }
    #[test]
    fn diversity_and_cooldown() {
        let mut nodes = vec![];
        for (i, (name, host, port)) in [
            ("🇸🇬 A", "a", 1),
            ("🇸🇬 B", "a", 1),
            ("🇸🇬 C", "a", 2),
            ("🇯🇵 D", "b", 1),
            ("🇸🇬 E", "c", 1),
            ("🇸🇬 note", "d", 1),
        ]
        .into_iter()
        .enumerate()
        {
            nodes.push(Node {
                info: Info {
                    id: i,
                    name: name.into(),
                    kind: "REALITY".into(),
                    note: i == 5,
                    active: i == 0,
                },
                outbound: json!({"settings":{"vnext":[{"address":host,"port":port}]}}),
            });
        }
        let cat = Catalog {
            root: Default::default(),
            nodes,
            skipped: 0,
            key: String::new(),
        };
        let mut pool = Pool::default();
        let l = HashMap::from([(3, 10), (4, 80)]);
        assert_eq!(pool.pick(&cat, 0, &l), Some(4));
        pool.exclude(4);
        assert_eq!(pool.pick(&cat, 0, &l), Some(3));
        pool.exclude(3);
        assert_eq!(pool.pick(&cat, 0, &l), Some(2));
        pool.exclude(2);
        assert_eq!(pool.pick(&cat, 0, &l), None);
    }
}
