mod screen;
use crate::{
    catalog::{Catalog, Node},
    network::{self, Session},
    store::Store,
};
use serde_json::{json, Value as V};
use std::{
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
    began: Instant,
    upgrade: bool,
    work: Option<JoinHandle<Check>>,
}
impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(t) = self.work.take() {
            t.abort()
        }
    }
}
#[derive(Default)]
struct Check {
    verified: Option<Verified>,
    ms: Option<u64>,
    ws: Option<bool>,
}
async fn verify(session: Arc<Session>, guard: bool, prior: Option<Instant>) -> Check {
    let checked = Instant::now();
    let Some(ms) = network::quick(session.health, 2200).await else {
        return Check::default();
    };
    let mut result = Check {
        ms: Some(ms),
        ..Default::default()
    };
    let websocket = if guard {
        let full = prior.is_none_or(|t| t.elapsed() >= crate::codex::TTL);
        let verdict = crate::codex::probe(session.diagnostic, full).await;
        if full
            && matches!(
                verdict,
                crate::codex::Verdict::Good | crate::codex::Verdict::Bad
            )
        {
            result.ws = Some(verdict == crate::codex::Verdict::Good);
        }
        if verdict != crate::codex::Verdict::Good {
            return result;
        }
        if full {
            Some(Instant::now())
        } else {
            prior
        }
    } else {
        None
    };
    if session.alive() {
        result.verified = Some(Verified {
            session,
            ms,
            checked,
            completed: Instant::now(),
            websocket,
        });
    }
    result
}
#[cfg(test)]
pub async fn accept_guarded(session: Arc<Session>) -> bool {
    verify(session, true, None).await.verified.is_some()
}
impl Slot {
    fn new(id: usize, cfg: Arc<Store>, cat: Arc<Catalog>) -> Self {
        let work = tokio::spawn(async move {
            let Ok(session) = Session::prepare(&cfg, &cat, id).await else {
                return Check::default();
            };
            verify(Arc::new(session), cfg.guarding(), None).await
        });
        Self {
            id,
            ready: None,
            began: Instant::now(),
            upgrade: false,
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
#[derive(Default)]
pub struct Pool {
    slots: Vec<Slot>,
    plan: Option<screen::Plan>,
    started: Option<Instant>,
    ready_ms: [Option<u64>; 2],
    pub incident: Option<Instant>,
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
            .take(2)
            .map(|s| json!({"id":s.id,"ms":s.ready.as_ref().map(|v|v.ms),"codex":s.ready.as_ref().is_some_and(|v|v.websocket.is_some())}))
            .collect();
        json!({"slots":slots,"checking":self.incident.is_some(),"readyMs":self.ready_ms,
            "reserve":self.plan.as_ref().map_or(0,|p|p.count()),"screening":self.plan.as_ref().is_some_and(|p|p.pending())})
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
    pub fn promoted(&mut self, old: usize, id: usize) {
        self.slots.retain(|s| s.id != id);
        if let Some(plan) = &mut self.plan {
            plan.exclude(old);
        }
        self.incident = None;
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
    // Never wait for a core or a network request on the takeover loop.
    pub async fn step(&mut self, cfg: &Store) -> bool {
        let start = *self.started.get_or_insert_with(Instant::now);
        let plan = self.plan.get_or_insert_with(|| screen::Plan::new(cfg));
        let primary = cfg.selected_id();
        let before = (plan.count(), plan.pending());
        plan.poll(primary, &self.slots);
        let mut changed = false;
        for i in (0..self.slots.len()).rev() {
            let slot = &mut self.slots[i];
            let dead = slot.ready.as_ref().is_some_and(|v| !v.session.alive());
            if !dead && slot.work.as_ref().is_some_and(|task| task.is_finished()) {
                let result = slot.work.take().unwrap().await.unwrap_or_default();
                plan.observe(slot.id, result.ms, result.ws);
                slot.ready = result.verified;
                changed = true;
            }
            if dead || (slot.ready.is_none() && slot.work.is_none()) {
                let id = self.slots.remove(i).id;
                plan.exclude(id);
                changed = true;
            } else {
                slot.refresh(self.incident);
            }
        }
        // Leave two fully checked sessions. A slow finalist can be overtaken
        // by one extra candidate, without relaxing the Codex admission test.
        self.slots.sort_by_key(|s| s.ready.is_none());
        let n = self
            .slots
            .iter()
            .take_while(|s| s.ready.is_some())
            .count()
            .min(2);
        for milestone in self.ready_ms.iter_mut().take(n) {
            milestone.get_or_insert_with(|| start.elapsed().as_millis() as u64);
        }
        if n == 2 {
            if self.slots.len() == 3 && self.slots[2].ready.is_some() && self.incident.is_none() {
                if let Some(i) = plan.replacement(
                    primary,
                    self.slots[0].id,
                    self.slots[1].id,
                    self.slots[2].id,
                ) {
                    self.slots.swap(i, 2);
                }
            }
            // Never evict a healthy standby for an unverified replacement.
            if self.slots.len() == 3
                && (self.slots[2].ready.is_some()
                    || !self.slots[2].upgrade
                    || self.incident.is_some())
            {
                self.slots.truncate(2);
            }
            if self.incident.is_none() {
                if let Some(id) = plan.upgrade(primary, &self.slots) {
                    let mut slot = Slot::new(id, plan.cfg.clone(), plan.cat.clone());
                    slot.upgrade = true;
                    self.slots.push(slot);
                }
            }
        } else {
            let hedge = self
                .slots
                .iter()
                .any(|s| s.ready.is_none() && s.began.elapsed() >= Duration::from_millis(1100));
            let limit = if hedge && self.incident.is_none() {
                3
            } else {
                2
            };
            while self.slots.len() < limit {
                let Some(id) = plan.take(primary, &self.slots) else {
                    break;
                };
                self.slots
                    .push(Slot::new(id, plan.cfg.clone(), plan.cat.clone()));
                changed = true;
            }
        }
        plan.replenish(primary, &self.slots);
        changed || before != (plan.count(), plan.pending())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn empty_pool_never_reports_ready() {
        let p = Pool::default();
        assert_eq!(p.view()["readyMs"], json!([null, null]));
        assert!(p.best(true).is_none());
    }
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn guarded_pool_live() -> anyhow::Result<()> {
    use anyhow::ensure;
    ensure!(crate::platform::home().ends_with("validation-desk"));
    let mut cfg = Store::load(None)?;
    let groups: Vec<_> = cfg
        .groups
        .iter()
        .enumerate()
        .filter(|(_, g)| g.nodes.iter().any(|n| !n.info.note))
        .map(|(i, _)| i)
        .collect();
    ensure!(groups.len() >= 2);
    cfg.smart = true;
    cfg.auto = true;
    cfg.codex = true;
    cfg.group = *groups.last().unwrap();
    for single in [true, false] {
        cfg.set_groups(if single {
            vec![cfg.group]
        } else {
            groups.clone()
        })?;
        let mut pool = Pool::default();
        let t = Instant::now();
        while pool.ready().len() < 2 && t.elapsed() < Duration::from_secs(60) {
            pool.step(&cfg).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        println!(
            "warm timing single={} ready={} ms={:?} reserve={}",
            single,
            pool.ready().len(),
            pool.ready_ms,
            pool.plan.as_ref().unwrap().count()
        );
        ensure!(pool.ready().len() == 2 && pool.ready_ms[1].is_some());
        for slot in pool.slots.iter() {
            ensure!(slot.ready.as_ref().and_then(|r| r.websocket).is_some());
        }
        ensure!(pool.best(false).is_none() && pool.best(true).is_some());
        if !single {
            let failed = pool.ready()[0].0;
            pool.ready()[0].1.core.simulate_exit();
            let t = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                pool.step(&cfg).await;
                if pool.ready().len() == 2 && pool.slots.iter().all(|s| s.id != failed) {
                    break;
                }
                ensure!(t.elapsed() < Duration::from_secs(45));
            }
            ensure!(pool.slots.iter().all(|s| s
                .ready
                .as_ref()
                .and_then(|v| v.websocket)
                .is_some()));
            println!("warm refill_ms={}", t.elapsed().as_millis());
        }
    }
    Ok(())
}
