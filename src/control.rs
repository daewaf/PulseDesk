use crate::{
    catalog::Catalog,
    core::Core,
    engine::SendEvent,
    hot::Pool,
    network::{self, Gateway, Session},
    platform,
    store::{self, Group, Plan, Store},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value as V};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::mpsc::{UnboundedReceiver, UnboundedSender},
    task::{JoinHandle, JoinSet},
};

pub type Publish = Arc<dyn Fn(Arc<Catalog>, V) + Send + Sync>;
pub enum Input {
    Command(V),
    Check(u64, Option<u64>),
    Candidate(u64, Option<usize>),
}
fn number(v: &V) -> Result<usize> {
    v.as_u64().map(|x| x as usize).context("请选择有效项目")
}
fn label(v: &V) -> Result<String> {
    let name = v.as_str().unwrap_or("").trim();
    ensure!(
        !name.is_empty() && name.chars().count() <= 56 && !name.contains("://"),
        "名称应为 1 到 56 个字符"
    );
    Ok(name.into())
}
pub struct Client {
    pub cfg: Store,
    pub gateway: Gateway,
    pub active: Arc<Session>,
    pool: Pool,
    guard: crate::codex::Watch,
    last_stall: Option<Instant>,
    quick: Option<JoinHandle<Option<u64>>>,
    restart: Option<JoinHandle<Result<Session>>>,
    last_hint: Option<Instant>,
    epoch: u64,
    probe_generation: u64,
    tx: UnboundedSender<Input>,
    emit: SendEvent,
    publish: Publish,
    meter: Option<JoinHandle<()>>,
    poll: Option<JoinHandle<()>>,
    failures: u8,
    next: Instant,
    owned: bool,
    latency: Option<u64>,
    in_search: bool,
    next_sub: Instant,
    restart_due: Instant,
}
impl Drop for Client {
    fn drop(&mut self) {
        if let Some(task) = self.meter.take() {
            task.abort()
        }
        self.cancel_check();
        self.reset_pool();
        if self.owned {
            let _ = platform::restore(Some(std::process::id()));
        }
    }
}
impl Client {
    pub async fn start(
        cfg: Store,
        tx: UnboundedSender<Input>,
        emit: SendEvent,
        publish: Publish,
    ) -> Result<Self> {
        let gateway = Gateway::bind(cfg.port, true).await?;
        let cat = cfg.catalog();
        let active = Session::prepare(&cfg, &cat, cfg.selected_id()).await?;
        let active = Arc::new(active);
        gateway.links.enable(cfg.guarding());
        gateway.swap(active.clone());
        let mut me = Self {
            cfg,
            gateway,
            active,
            pool: Pool::default(),
            guard: Default::default(),
            last_stall: None,
            quick: None,
            restart: None,
            last_hint: None,
            epoch: 1,
            probe_generation: 1,
            tx,
            emit,
            publish,
            meter: None,
            poll: None,
            failures: 0,
            latency: None,
            next: Instant::now(),
            owned: false,
            in_search: false,
            next_sub: Instant::now() + Duration::from_secs(60),
            restart_due: Instant::now(),
        };
        me.meter = Some(me.active.meter(me.emit.clone(), me.epoch));
        me.push();
        me.check();
        Ok(me)
    }
    fn push(&self) {
        let mut v = self.cfg.view();
        v["warm"] = self.pool.view();
        v["guard"] = self.guard.view();
        v["actual"] = json!(self.gateway.port);
        v["system"] = json!(self.owned);
        v["epoch"] = json!(self.epoch);
        v["latency"] = json!(self.latency);
        v["failures"] = json!(self.failures);
        v["search"] = json!(self.in_search);
        (self.publish)(Arc::new(self.cfg.catalog()), v);
    }
    fn note(&self, s: &str, error: bool) {
        (self.emit)(json!({"type":"notice","message":s,"bad":error}));
    }
    fn cancel_check(&mut self) {
        self.probe_generation += 1;
        if let Some(t) = self.quick.take() {
            t.abort()
        }
        if let Some(task) = self.poll.take() {
            task.abort()
        }
        self.in_search = false;
    }
    fn check(&mut self) {
        if self.poll.is_some() || self.quick.is_some() {
            return;
        }
        let port = self.active.health;
        if self.cfg.protected() {
            let limit = if self.failures > 0 {
                1700
            } else {
                self.latency
                    .map(|ms| (ms * 2 + 200).clamp(900, 1750))
                    .unwrap_or(1500)
            };
            self.next = Instant::now() + Duration::from_secs(2);
            self.quick = Some(tokio::spawn(network::quick(port, limit)));
            return;
        }
        let tx = self.tx.clone();
        let key = self.probe_generation;
        self.poll = Some(tokio::spawn(async move {
            let _ = tx.send(Input::Check(key, network::healthy(port).await));
        }));
    }
    fn reset_pool(&mut self) {
        self.pool = Pool::default();
        self.guard = Default::default();
        self.gateway.links.enable(self.cfg.guarding());
        if let Some(job) = self.restart.take() {
            job.abort()
        }
        self.restart_due = Instant::now();
        self.last_hint = None;
    }
    fn install(&mut self, new: Arc<Session>, ms: Option<u64>) {
        self.cancel_check();
        if let Some(job) = self.restart.take() {
            job.abort()
        }
        self.guard = Default::default();
        self.gateway.swap(new.clone());
        self.active = new;
        self.epoch += 1;
        if let Some(t) = self
            .meter
            .replace(self.active.meter(self.emit.clone(), self.epoch))
        {
            t.abort()
        }
        self.latency = ms;
        self.failures = 0;
        self.next = Instant::now() + Duration::from_secs(if self.cfg.protected() { 2 } else { 15 });
        if ms.is_none() {
            self.check()
        }
    }
    fn warm_event(&self) {
        (self.emit)(
            json!({"type":"warm","epoch":self.epoch,"warm":self.pool.view(),"guard":self.guard.view()}),
        );
    }
    async fn hot_tick(&mut self) {
        if !self.cfg.protected() {
            return;
        }
        let mut changed = self.pool.step(&self.cfg).await;
        let dead = !self.active.alive();
        // A recovered primary wins over a concurrent standby refresh.
        if !dead && self.quick.as_ref().is_some_and(|t| t.is_finished()) {
            let result = self.quick.take().unwrap().await.ok().flatten();
            self.checked(self.probe_generation, result).await;
        }
        if self.cfg.guarding() && !dead {
            let signals = self.gateway.links.inspect(self.active.port, self.cfg.stall);
            let stalled = signals.blocked
                && self
                    .last_stall
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(120));
            changed |= self.guard.stalled != stalled || self.guard.connected != signals.active;
            self.guard.connected = signals.active;
            self.guard.stalled = stalled;
            changed |= self
                .guard
                .step(
                    self.active.diagnostic,
                    signals.hint || stalled || self.failures > 0,
                )
                .await;
        }
        let selective = self.cfg.guarding() && self.guard.fails >= 2;
        let stalled = self.cfg.guarding() && self.guard.stalled;
        // A generic connectivity check can fail while Codex still works.
        let generic = !self.cfg.guarding() && self.failures > 0;
        let suspect = dead || generic || self.guard.fails > 0 || stalled;
        if suspect && self.pool.incident.is_none() {
            self.pool.suspect();
            changed = true;
        }
        if !suspect && self.pool.incident.is_some() {
            self.pool.recover();
            changed = true;
        }
        if dead && !self.in_search {
            self.cancel_check();
            self.pool.suspect();
            self.failures = 2;
            self.latency = None;
            self.in_search = true;
            changed = true;
            (self.emit)(json!({"type":"health","latency":null,"failures":2,"search":true}));
        }
        if dead || (generic && self.failures >= 2) || selective || stalled {
            if let Some((id, session, ms)) = self.pool.best(dead) {
                let old = self.cfg.selected_id();
                if self.cfg.select_node(id).is_err() {
                    self.reset_pool();
                    return;
                }
                self.pool.promoted(old, id);
                let previous = self.active.port;
                let single = stalled && !dead && !selective;
                self.install(session, Some(ms));
                if self.cfg.guarding() {
                    if single {
                        self.last_stall = Some(Instant::now())
                    }
                    self.gateway
                        .links
                        .reconnect(previous, single, self.cfg.stall);
                    self.guard.verified();
                }
                let saved = self.cfg.save().is_ok();
                self.push();
                self.note(
                    &format!(
                        "{}，热备已接管 · {}{}",
                        if dead {
                            "主内核退出"
                        } else if selective {
                            "Codex 专项检查连续失败"
                        } else if single {
                            "Codex 连接持续发送阻塞"
                        } else {
                            "主节点连续两轮检测失败"
                        },
                        self.cfg.current().nodes[self.cfg.current().selected]
                            .info
                            .name,
                        if saved {
                            ""
                        } else {
                            "（保存失败，仅本次生效）"
                        }
                    ),
                    !saved,
                );
                return;
            }
        }
        if dead {
            if self.restart.as_ref().is_some_and(|t| t.is_finished()) {
                if let Ok(Ok(new)) = self.restart.take().unwrap().await {
                    self.pool.recover();
                    self.install(Arc::new(new), None);
                    self.push();
                    self.note("暂无就绪热备，已重启主内核", false);
                    return;
                }
                self.note("主内核重启失败，继续寻找热备", true);
            }
            if self.restart.is_none() && Instant::now() >= self.restart_due {
                let cfg = self.cfg.clone();
                self.restart_due = Instant::now() + Duration::from_secs(10);
                self.restart = Some(tokio::spawn(async move {
                    Session::prepare(&cfg, &cfg.catalog(), cfg.selected_id()).await
                }));
            }
        } else {
            let hint = self.gateway.take_fault(self.active.port)
                && self
                    .last_hint
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(650));
            if hint {
                self.last_hint = Some(Instant::now());
            }
            if hint || Instant::now() >= self.next {
                self.check()
            }
        }
        if changed {
            self.warm_event()
        }
    }
    // Keep the failover loop running during subscription downloads and slow user actions.
    async fn monitored<T>(&mut self, f: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        if !self.cfg.protected() {
            return f.await;
        }
        let epoch = self.epoch;
        tokio::pin!(f);
        loop {
            tokio::select! {
                result=&mut f=>return result,
                _=tokio::time::sleep(Duration::from_millis(100))=>{
                    self.hot_tick().await;
                    ensure!(self.epoch==epoch,"热备刚刚接管，已保留新线路，请重试本次操作");
                }
            }
        }
    }
    async fn commit(&mut self, mut cfg: Store, reload: bool, verify: bool) -> Result<()> {
        let mut ms = None;
        let session = if reload {
            let cat = cfg.catalog();
            let mut new = self
                .monitored(Session::prepare(&cfg, &cat, cfg.selected_id()))
                .await?;
            if verify {
                ms = self
                    .monitored(async { Ok(network::healthy(new.health).await) })
                    .await?;
                // A new subscription can list an offline endpoint first. Keep the
                // previous route until a server in the requested group is verified.
                if ms.is_none() && !cfg.enabled_groups().any(|i| i == self.cfg.group) {
                    drop(new);
                    let id = self
                        .monitored(async move {
                            tokio::time::timeout(
                                Duration::from_secs(12),
                                find_candidate(Arc::new(cat)),
                            )
                            .await
                            .ok()
                            .flatten()
                            .context("分组首选节点连接失败，暂未找到可用备选，已保留原线路")
                        })
                        .await?;
                    cfg.select_node(id)?;
                    let cat = cfg.catalog();
                    new = self.monitored(Session::prepare(&cfg, &cat, id)).await?;
                    ms = self
                        .monitored(async { Ok(network::healthy(new.health).await) })
                        .await?;
                }
                ensure!(ms.is_some(), "目标节点未通过真连接测试，已保留原线路");
            }
            Some(new)
        } else {
            None
        };
        cfg.save()?;
        // Refresh cached slot IDs and in-flight probes if the pool changes.
        // Adding a subscription alone need not restart the primary session.
        let mode_change = self.cfg.auto != cfg.auto
            || self.cfg.smart != cfg.smart
            || self.cfg.codex != cfg.codex
            || (!reload && self.cfg.catalog().key != cfg.catalog().key);
        self.cfg = cfg;
        if reload || mode_change {
            self.reset_pool();
        }
        if let Some(new) = session {
            self.install(Arc::new(new), ms);
        } else if mode_change {
            self.cancel_check();
            self.failures = 0;
            self.next = Instant::now();
            if self.cfg.auto || self.latency.is_none() {
                self.check()
            }
        }
        self.push();
        Ok(())
    }
    pub async fn command(&mut self, v: V) -> Result<()> {
        let action = v["action"].as_str().unwrap_or("");
        let mut cfg = self.cfg.clone();
        let index = || number(&v["index"]);
        let mut replace = false;
        let mut verify = false;
        let mut msg = "已保存";
        let sub_report;
        match action {
            "load" => {
                self.push();
                return Ok(());
            }
            "check" => {
                self.check();
                return Ok(());
            }
            "system" => {
                if v["value"] == true {
                    ensure!(
                        {
                            let port = self.active.health;
                            self.monitored(async move { Ok(network::healthy(port).await) })
                                .await?
                                .is_some()
                        },
                        "当前节点无法连接，系统代理保持原设置"
                    );
                    platform::enable(self.gateway.port, &self.cfg.bypass)?;
                    self.owned = true;
                    self.note("Windows 系统代理已接管", false);
                } else {
                    platform::restore(Some(std::process::id()))?;
                    self.owned = false;
                    self.note("已恢复接管前的代理设置", false);
                }
                self.push();
                return Ok(());
            }
            "auto" => {
                cfg.auto = v["value"] == true;
                if !cfg.auto {
                    cfg.codex = false;
                    cfg.smart = false;
                }
                msg = if cfg.auto {
                    "标准自动切换已开启"
                } else {
                    "自动切换已关闭，已释放热备"
                };
            }
            "smart" => {
                cfg.smart = v["value"] == true;
                if cfg.smart {
                    cfg.auto = true;
                } else {
                    cfg.codex = false;
                }
                msg = if cfg.smart {
                    "已启用智能无感模式"
                } else {
                    "已恢复标准自动切换"
                };
            }
            "codex" => {
                cfg.codex = v["value"] == true;
                if cfg.codex {
                    cfg.smart = true;
                    cfg.auto = true;
                }
                msg = if cfg.codex {
                    "已开启 Codex 智能保护，正在验证主备线路"
                } else {
                    "已关闭 Codex 智能保护"
                };
            }
            "stall" => {
                cfg.stall = v["value"].as_u64().context("静默时间无效")?;
                ensure!(
                    matches!(cfg.stall, 0 | 10 | 30 | 60 | 90 | 180),
                    "不支持的静默时长"
                );
                msg = "Codex 静默时间已保存";
            }
            "use" => {
                let id = index()?;
                if let Some(key) = v["key"].as_str() {
                    ensure!(key == cfg.catalog().key, "分组已变化，请重新选择")
                }
                cfg.select_node(id)?;
                replace = true;
                verify = true;
                msg = "已验证并切换线路";
            }
            "port" => {
                ensure!(!self.owned, "请先关闭系统代理接管后再改端口或例外");
                let port = u16::try_from(number(&v["port"])?)?;
                ensure!(port >= 1024, "请选择 1024 至 65535 之间的端口");
                let new = if port != self.gateway.port {
                    Some(Gateway::bind(port, false).await?)
                } else {
                    None
                };
                let bypass = v["bypass"].as_str().unwrap_or("");
                ensure!(
                    bypass.len() < 8192 && !bypass.contains('\0'),
                    "例外列表过长"
                );
                cfg.port = port;
                cfg.bypass = bypass.into();
                cfg.save()?;
                if let Some(gw) = new {
                    gw.links.enable(cfg.guarding());
                    gw.swap(self.active.clone());
                    self.gateway = gw
                }
                self.cfg = cfg;
                self.push();
                self.note("本地监听与例外设置已更新", false);
                return Ok(());
            }
            "plan" => {
                let n = index()?;
                ensure!(n < cfg.plans.len(), "方案不存在");
                cfg.plan = n;
                replace = true;
                msg = "分流方案已生效";
            }
            "savePlan" => {
                let p: Plan = serde_json::from_value(v["data"].clone()).context("规则格式错误")?;
                label(&json!(p.name))?;
                ensure!(p.rules.len() <= 500, "规则数量过多");
                network::rules(&p)?;
                let n = index()?;
                ensure!(n <= cfg.plans.len(), "方案不存在");
                if n == cfg.plans.len() {
                    cfg.plans.push(p)
                } else {
                    cfg.plans[n] = p
                }
                cfg.plan = n;
                replace = true;
                msg = "规则已通过内核检查并应用";
            }
            "deletePlan" => {
                let n = index()?;
                ensure!(n < cfg.plans.len() && n != cfg.plan, "请切换方案后再移除");
                cfg.plans.remove(n);
                if n < cfg.plan {
                    cfg.plan -= 1
                }
            }
            "dns" => {
                ensure!(
                    v["data"].is_object() || v["data"].is_null(),
                    "DNS 配置需为对象或 null"
                );
                cfg.dns = v["data"].clone();
                replace = true;
                msg = "DNS 配置已应用";
            }
            "group" | "groups" => {
                let ids = if action == "group" {
                    vec![index()?]
                } else {
                    serde_json::from_value(v["indices"].clone()).context("请选择要使用的订阅")?
                };
                cfg.set_groups(ids)?;
                replace = cfg.group != self.cfg.group;
                verify = replace;
                sub_report = format!(
                    "已启用 {} 个订阅，共 {} 个节点",
                    cfg.enabled.len(),
                    cfg.catalog().nodes.iter().filter(|n| !n.info.note).count()
                );
                msg = &sub_report;
            }
            "addSub" | "editSub" | "updateSub" => {
                let add = action == "addSub";
                let n = if add { cfg.groups.len() } else { index()? };
                ensure!(add || n < cfg.groups.len(), "订阅不存在");
                let mut g = if add {
                    Group {
                        name: String::new(),
                        url: String::new(),
                        agent: String::new(),
                        selected: 0,
                        nodes: vec![],
                        skipped: 0,
                        notice: String::new(),
                        updated: 0,
                        interval: 0,
                    }
                } else {
                    cfg.groups[n].clone()
                };
                let mut download = action == "updateSub" || add;
                if action != "updateSub" {
                    g.name = label(&v["name"])?;
                    g.interval = v["interval"].as_u64().unwrap_or(0);
                    ensure!(
                        matches!(g.interval, 0 | 1 | 6 | 12 | 24 | 48),
                        "不支持的更新周期"
                    );
                    let url = v["url"].as_str().unwrap_or("").trim();
                    if !url.is_empty() {
                        store::check_url(url)?;
                        g.url = url.into();
                        download = true;
                    }
                }
                if download {
                    let proxy = if v["direct"] == true {
                        None
                    } else {
                        Some(self.gateway.port)
                    };
                    self.monitored(store::update(&mut g, proxy)).await?;
                    self.monitored(validate_group(&cfg, &g)).await?;
                    replace = n == cfg.group;
                    verify = replace;
                    sub_report = format!(
                        "已加载 {} 个节点，{} 条套餐提示{}",
                        g.nodes.iter().filter(|n| !n.info.note).count(),
                        g.nodes.iter().filter(|n| n.info.note).count(),
                        if g.notice.is_empty() {
                            String::new()
                        } else {
                            format!(" · {}", g.notice)
                        }
                    );
                    msg = &sub_report;
                }
                if add {
                    cfg.groups.push(g)
                } else {
                    cfg.groups[n] = g
                }
            }
            "deleteSub" => {
                let n = index()?;
                cfg.remove_group(n)?;
                msg = "已移除本地订阅";
            }
            "reimport" => {
                ensure!(!self.owned, "请先关闭系统代理接管");
                let mut v = Store::import(&cfg.origin)?;
                v.auto = cfg.auto;
                v.smart = cfg.smart;
                v.codex = cfg.codex;
                v.stall = cfg.stall;
                v.port = cfg.port;
                cfg = v;
                replace = true;
                verify = true;
                msg = "已重新导入 v2rayN 的配置";
            }
            _ => bail!("未知操作"),
        }
        self.commit(cfg, replace, verify).await?;
        self.note(msg, false);
        Ok(())
    }
    async fn checked(&mut self, token: u64, ms: Option<u64>) {
        if token != self.probe_generation {
            return;
        }
        self.poll = None;
        self.latency = ms;
        self.failures = if ms.is_some() {
            0
        } else {
            self.failures.saturating_add(1)
        };
        if self.cfg.protected() {
            let had_incident = self.pool.incident.is_some();
            if !self.cfg.guarding() {
                if ms.is_none() {
                    self.pool.suspect()
                } else {
                    self.pool.recover()
                }
            }
            self.in_search = !self.cfg.guarding() && self.failures >= 2;
            if self.failures == 1 {
                self.next = Instant::now();
            } else if self.failures > 1 {
                self.next = Instant::now() + Duration::from_secs(2);
            }
            (self.emit)(
                json!({"type":"health","latency":ms,"failures":self.failures,"search":self.in_search}),
            );
            if self.pool.incident.is_some() != had_incident {
                self.warm_event();
            }
            return;
        }
        self.next = Instant::now() + Duration::from_secs(if ms.is_some() { 15 } else { 4 });
        let search = self.cfg.auto && self.failures >= 3;
        (self.emit)(json!({"type":"health","latency":ms,"failures":self.failures,"search":search}));
        if search {
            let cat = Arc::new(self.cfg.catalog());
            let tx = self.tx.clone();
            let key = self.probe_generation;
            self.in_search = true;
            self.poll = Some(tokio::spawn(async move {
                let best = find_candidate(cat).await;
                let _ = tx.send(Input::Candidate(key, best));
            }));
        }
    }
    async fn candidate(&mut self, token: u64, id: Option<usize>) {
        if token != self.probe_generation || !self.cfg.auto || !self.in_search {
            return;
        }
        self.in_search = false;
        self.poll = None;
        self.next = Instant::now() + Duration::from_secs(45);
        if let Some(id) = id {
            let mut cfg = self.cfg.clone();
            if cfg.select_node(id).is_err() {
                return;
            }
            if self.commit(cfg, true, true).await.is_ok() {
                self.next = Instant::now() + Duration::from_secs(30);
                let msg = format!(
                    "原线路连续失败，已自动切换到 {}",
                    self.cfg.current().nodes[self.cfg.current().selected]
                        .info
                        .name
                );
                self.note(&msg, false);
                return;
            }
        }
        self.note("暂未找到可用备选，保留原线路并稍后重试", true);
        (self.emit)(
            json!({"type":"health","latency":null,"failures":self.failures,"search":false}),
        );
    }
    async fn tick(&mut self) {
        if self.owned && !platform::owned() {
            self.owned = false;
            self.push();
            self.note("系统代理已被其他程序修改，已停止接管", true);
        }
        if !self.cfg.protected() && !self.active.alive() && Instant::now() >= self.restart_due {
            self.restart_due = Instant::now() + Duration::from_secs(10);
            if self.commit(self.cfg.clone(), true, false).await.is_err() {
                self.note("内核重启失败，请检查本地配置", true)
            }
        }
        if !self.cfg.protected()
            && self.cfg.auto
            && Instant::now() >= self.next
            && self.poll.is_none()
        {
            self.check()
        }
        if Instant::now() >= self.next_sub {
            self.next_sub = Instant::now() + Duration::from_secs(600);
            let now = store::now();
            let due: Vec<_> = self
                .cfg
                .groups
                .iter()
                .enumerate()
                .filter(|(_, s)| {
                    s.interval > 0
                        && !s.url.is_empty()
                        && now.saturating_sub(s.updated) >= s.interval * 3600
                })
                .map(|(i, _)| i)
                .collect();
            for n in due {
                if let Err(e) = self.command(json!({"action":"updateSub","index":n})).await {
                    self.note(&format!("定时更新失败，{e}"), true)
                }
            }
        }
    }
    async fn run(&mut self, mut rx: UnboundedReceiver<Input>) {
        let mut hot = tokio::time::interval(Duration::from_millis(100));
        hot.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut ticks = tokio::time::interval(Duration::from_secs(2));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _=hot.tick(),if self.cfg.protected()=>self.hot_tick().await,
                _=ticks.tick()=>self.tick().await,
                m=rx.recv()=>match m{
                    Some(Input::Command(v))=>{
                        if let Err(e)=self.command(v).await{self.note(&e.to_string(),true);}
                        (self.emit)(json!({"type":"idle"}));
                    },
                    Some(Input::Check(key,ms))=>self.checked(key,ms).await,
                    Some(Input::Candidate(key,id))=>self.candidate(key,id).await,
                    None=>break
                }
            }
        }
    }
}
async fn validate_group(cfg: &Store, g: &Group) -> Result<()> {
    let mut tmp = cfg.clone();
    tmp.enabled.clear();
    tmp.groups[tmp.group] = g.clone();
    let cat = tmp.catalog();
    for hy in [false, true] {
        let ids: Vec<_> = cat
            .nodes
            .iter()
            .filter(|n| n.hy() == hy)
            .map(|n| n.info.id)
            .collect();
        if !ids.is_empty() {
            let proto = if hy { "sing-box" } else { "Xray" };
            let _core = Core::start(&cat, &ids, false).await.with_context(|| {
                format!("{proto} 无法加载订阅，请核对内核版本和节点参数。原配置未变")
            })?;
        }
    }
    Ok(())
}
async fn find_candidate(cat: Arc<Catalog>) -> Option<usize> {
    let last: V = std::fs::read(crate::cache_file())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let mut ids: Vec<_> = cat
        .nodes
        .iter()
        .filter(|n| !n.info.active && !n.info.note)
        .map(|n| n.info.id)
        .collect();
    ids.sort_by_key(|&id| {
        let ms = if last["key"] == cat.key {
            last["rows"]
                .as_array()
                .and_then(|r| r.iter().find(|v| v["id"] == id))
                .and_then(|v| v["ms"].as_u64())
        } else {
            None
        };
        (ms.unwrap_or(u64::MAX), cat.nodes[id].info.kind != "REALITY")
    });
    for batch in ids.chunks(6) {
        let mut set = JoinSet::new();
        for &id in batch {
            let cat = cat.clone();
            set.spawn(async move {
                let core = Core::start(&cat, &[id], false).await.ok()?;
                network::healthy(core.ports[0].1).await.map(|_| id)
            });
        }
        while let Some(r) = set.join_next().await {
            if let Ok(Some(id)) = r {
                return Some(id);
            }
        }
    }
    None
}
pub struct Service {
    pub tx: UnboundedSender<Input>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Service {
    pub fn start(root: Option<PathBuf>, emit: SendEvent, publish: Publish) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop, end) = tokio::sync::oneshot::channel();
        let sender = tx.clone();
        let thread = std::thread::spawn(move || {
            let work = || -> Result<()> {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(4)
                    .enable_all()
                    .build()?;
                let cfg = Store::load(root.as_deref())?;
                rt.block_on(async{
                    tokio::select!{
                        _=end=>Ok(()),
                        res=async{
                            let mut c=Client::start(cfg,sender,emit.clone(),publish).await?;
                            if std::env::args_os().any(|a|a=="--all-subscriptions"){
                                let ids: Vec<_>=c.cfg.groups.iter().enumerate()
                                    .filter(|(_,g)|g.nodes.iter().any(|n|!n.info.note)).map(|(i,_)|i).collect();
                                if let Err(e)=c.command(json!({"action":"groups","indices":ids})).await{
                                    c.note(&e.to_string(),true);
                                }
                            }
                            if std::env::args_os().any(|a|a=="--system-proxy"){
                                if let Err(e)=c.command(json!({"action":"system","value":true})).await{
                                    c.note(&e.to_string(),true);
                                }
                            }
                            c.run(rx).await;
                            Ok(())
                        }=>res
                    }
                })
            };
            if let Err(e) = work() {
                emit(json!({"type":"error","message":e.to_string()}));
            }
        });
        Self {
            tx,
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(th) = self.thread.take() {
            let _ = th.join();
        }
        let _ = platform::restore(Some(std::process::id()));
    }
}
#[cfg(test)]
mod codex_test;
#[cfg(test)]
mod tests {
    use super::*;
    async fn drive(c: &mut Client, until: impl Fn(&Client) -> bool) -> Result<()> {
        let start = Instant::now();
        while !until(c) {
            ensure!(
                start.elapsed() < Duration::from_secs(35),
                "等待超时 {:?}",
                c.pool.view()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
            c.hot_tick().await;
        }
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn multi_subscription_live() -> Result<()> {
        ensure!(
            std::env::var_os("PULSEDESK_HOME")
                .is_some_and(|s| PathBuf::from(s).ends_with("validation-desk")),
            "请使用隔离目录"
        );
        let mut cfg = Store::load(None)?;
        let groups: Vec<_> = cfg
            .groups
            .iter()
            .enumerate()
            .filter(|(_, g)| g.nodes.iter().any(|n| !n.info.note))
            .map(|(i, _)| i)
            .collect();
        ensure!(groups.len() > 1);
        let original = cfg.group;
        println!(
            "groups={} records={:?} smart={} guard={}",
            groups.len(),
            groups
                .iter()
                .map(|&i| cfg.groups[i].nodes.len())
                .collect::<Vec<_>>(),
            cfg.protected(),
            cfg.guarding()
        );
        cfg.port = 18934;
        cfg.smart = false;
        cfg.auto = false;
        cfg.codex = false;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut c = Client::start(cfg, tx, Arc::new(|_| {}), Arc::new(|_, _| {})).await?;
        let before = c.epoch;
        c.command(json!({"action":"groups","indices":groups}))
            .await?;
        assert_eq!(c.epoch, before);
        assert_eq!(c.cfg.group, original);
        ensure!(c
            .command(json!({"action":"groups","indices":[]}))
            .await
            .is_err());
        let saved = Store::load(None)?;
        ensure!(saved.enabled == groups && saved.selected_id() == c.cfg.selected_id());
        let cat = Arc::new(saved.catalog());
        let ids = cat
            .nodes
            .iter()
            .filter(|n| !n.info.note)
            .map(|n| n.info.id)
            .collect();
        let r = crate::engine::Run {
            mode: "latency".into(),
            cat: cat.clone(),
            ids,
            emit: Arc::new(|_| {}),
        }
        .execute()
        .await?;
        println!(
            "latency tested={} passed={} elapsed={}",
            r["count"], r["ok"], r["elapsed"]
        );
        let mut ok = r["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| Some((row["ms"].as_u64()?, row["id"].as_u64()? as usize)))
            .collect::<Vec<_>>();
        ok.sort_unstable();
        for &g in &groups {
            let count = ok
                .iter()
                .filter(|(_, id)| saved.source(*id).unwrap().0 == g)
                .count();
            println!("group passes={count}");
            ensure!(count > 0);
        }
        let mut switched = false;
        for (_, id) in ok
            .into_iter()
            .filter(|(_, id)| saved.source(*id).unwrap().0 != original)
            .take(5)
        {
            if c.command(json!({"action":"use","index":id,"key":cat.key}))
                .await
                .is_ok()
            {
                ensure!(
                    c.cfg.group != original
                        && c.cfg.selected_id() == id
                        && Store::load(None)?.selected_id() == id
                );
                switched = true;
                break;
            }
        }
        ensure!(switched);
        ensure!(network::healthy(c.gateway.port).await.is_some());
        println!("cross-subscription switch and HTTPS passed");
        c.command(json!({"action":"smart","value":true})).await?;
        drive(&mut c, |c| c.pool.ready().len() == 2).await?;
        let diverse = c
            .pool
            .ready()
            .iter()
            .any(|v| c.cfg.source(v.0).unwrap().0 != c.cfg.group);
        let before = c.epoch;
        let start = Instant::now();
        c.active.core.simulate_exit();
        drive(&mut c, |c| c.epoch != before).await?;
        let elapsed = start.elapsed().as_millis();
        ensure!(network::healthy(c.gateway.port).await.is_some() && !c.owned);
        ensure!(Store::load(None)?.selected_id() == c.cfg.selected_id());
        println!("standbys=2 diverse={diverse} failover_ms={elapsed} HTTPS=ok");
        let selected = c.cfg.group;
        c.command(json!({"action":"groups","indices":[selected]}))
            .await?;
        ensure!(
            c.cfg.catalog().nodes.len() == c.cfg.current().nodes.len() && c.pool.ready().is_empty()
        );
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn smart_live() -> Result<()> {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::{TcpListener, TcpStream},
        };
        ensure!(
            std::env::var_os("PULSEDESK_HOME")
                .is_some_and(|s| PathBuf::from(s).ends_with("validation-desk")),
            "需要隔离测试目录"
        );
        let original = Store::load(None)?;
        let restore = original.clone();
        let test = async {
            let mut s = original.clone();
            s.auto = false;
            s.smart = false;
            s.plans[s.plan]
                .rules
                .insert(0, json!({"Ip":["127.0.0.1/32"],"OutboundTag":"direct"}));
            let (tx, _) = tokio::sync::mpsc::unbounded_channel();
            let mut c = Client::start(s, tx, Arc::new(|_| {}), Arc::new(|_, _| {})).await?;
            let port = c.gateway.port;
            let start = Instant::now();
            c.command(json!({"action":"smart","value":true})).await?;
            assert!(Store::load(None)?.protected());
            let full = |c: &Client| c.pool.ready().len() == 2;
            drive(&mut c, full).await?;
            let initial = c.cfg.selected_id();
            println!(
                "ready {:?} {:?} primary {}",
                start.elapsed(),
                c.pool.view(),
                initial
            );
            let before = c.epoch;
            c.cancel_check();
            c.checked(c.probe_generation, None).await;
            assert!(c.pool.best(false).is_none());
            c.checked(c.probe_generation, Some(100)).await;
            assert_eq!(before, c.epoch);
            let first = c.pool.ready()[0].0;
            c.pool.ready()[0].1.core.simulate_exit();
            drive(&mut c, |c| {
                full(c) && c.pool.ready().iter().all(|v| v.0 != first)
            })
            .await?;
            assert_eq!(before, c.epoch);
            println!("standby replaced {:?}", c.pool.view());
            let spares = c.pool.ready();
            let lost = Instant::now();
            c.active.core.simulate_exit();
            let pending = tokio::spawn(async move { network::healthy(port).await });
            drive(&mut c, |c| c.epoch != before).await?;
            let takeover = lost.elapsed();
            assert!(spares.iter().any(|v| Arc::ptr_eq(&v.1, &c.active)));
            assert!(pending.await?.is_some());
            println!(
                "local exit -> takeover {:?}, same-port HTTPS complete {:?}",
                takeover,
                lost.elapsed()
            );
            drop(spares);
            drive(&mut c, full).await?;
            assert!(c.pool.ready().iter().all(|v| v.0 != initial));
            println!("refill {:?} {:?}", lost.elapsed(), c.pool.view());
            // Only the test session points to a silent loopback TCP listener.
            let silent = TcpListener::bind(("127.0.0.1", 0)).await?;
            let mut cat = c.cfg.catalog();
            let id = c.cfg.selected_id();
            let n = &mut cat.nodes[id];
            ensure!(!n.hy(), "故障注入需要 Xray 主节点");
            let key = n.xray_server_key();
            n.outbound["settings"][key][0]["address"] = json!("127.0.0.1");
            n.outbound["settings"][key][0]["port"] = json!(silent.local_addr()?.port());
            c.install(
                Arc::new(Session::prepare(&c.cfg, &cat, id).await?),
                Some(100),
            );
            let spares = c.pool.ready();
            let before = c.epoch;
            let old = Arc::downgrade(&c.active);
            let lost = Instant::now();
            // An existing direct stream through the old session must outlive the handover.
            let echo = TcpListener::bind(("127.0.0.1", 0)).await?;
            let mut a = TcpStream::connect(("127.0.0.1", port)).await?;
            let p = echo.local_addr()?.port().to_be_bytes();
            a.write_all(&[5, 1, 0]).await?;
            let mut buf = [0u8; 2];
            a.read_exact(&mut buf).await?;
            assert_eq!(buf, [5, 0]);
            a.write_all(&[5, 1, 0, 1, 127, 0, 0, 1, p[0], p[1]]).await?;
            let mut rep = [0u8; 10];
            a.read_exact(&mut rep).await?;
            assert_eq!(rep[1], 0);
            a.write_all(b"ok").await?;
            let (mut b, _) = echo.accept().await?;
            b.read_exact(&mut buf).await?;
            assert_eq!(&buf, b"ok");
            drive(&mut c, |c| c.failures == 1 || c.epoch != before).await?;
            ensure!(c.epoch == before, "单轮故障不应换线");
            println!("silent first failure {:?}", lost.elapsed());
            drive(&mut c, |c| c.epoch != before).await?;
            let takeover = lost.elapsed();
            assert!(spares.iter().any(|v| Arc::ptr_eq(&v.1, &c.active)));
            assert_eq!(port, c.gateway.port);
            assert!(network::healthy(port).await.is_some());
            println!(
                "silent -> takeover {:?}, same-port HTTPS complete {:?}",
                takeover,
                lost.elapsed()
            );
            drop(spares);
            drive(&mut c, full).await?;
            tokio::time::sleep(Duration::from_millis(5100)).await;
            b.write_all(b"go").await?;
            a.read_exact(&mut buf).await?;
            assert_eq!(&buf, b"go");
            drop((a, b));
            drive(&mut c, |_| old.upgrade().is_none()).await?;
            println!("old stream continued after 5s and released");
            c.command(json!({"action":"smart","value":false})).await?;
            assert!(c.cfg.auto && !c.cfg.smart && c.pool.ready().is_empty());
            c.command(json!({"action":"smart","value":true})).await?;
            c.hot_tick().await;
            c.command(json!({"action":"auto","value":false})).await?;
            assert!(!c.cfg.auto && !c.cfg.smart && c.pool.view()["slots"] == json!([]));
            Ok::<_, anyhow::Error>(())
        };
        let result = tokio::time::timeout(Duration::from_secs(105), test).await;
        restore.save()?;
        result??;
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_failover() -> Result<()> {
        ensure!(
            std::env::var_os("PULSEDESK_HOME")
                .is_some_and(|s| PathBuf::from(s).ends_with("validation-desk")),
            "需要隔离测试目录"
        );
        let original = Store::load(None)?;
        let mut s = original.clone();
        let id = s.selected_id();
        let local = s.current().selected;
        let n = &mut s.groups[s.group].nodes[local];
        ensure!(!n.hy(), "此场景需要 Xray 主节点");
        let key = n.xray_server_key();
        n.outbound["settings"][key][0]["address"] = json!("127.0.0.1");
        n.outbound["settings"][key][0]["port"] = json!(1);
        s.auto = false;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut c = Client::start(s, tx, Arc::new(|_| {}), Arc::new(|_, _| {})).await?;
        let p = c.gateway.port;
        if let Some(Input::Check(key, ms)) = rx.recv().await {
            assert!(ms.is_none());
            c.checked(key, ms).await;
        }
        c.checked(c.probe_generation, None).await;
        c.checked(c.probe_generation, None).await;
        assert!(!c.in_search);
        println!("disabled: stayed on selected {}", id);
        c.command(json!({"action":"auto","value":true})).await?;
        for n in 1..=3 {
            c.check();
            if let Some(Input::Check(key, ms)) = rx.recv().await {
                assert!(ms.is_none());
                c.checked(key, ms).await;
            }
            assert_eq!(c.in_search, n == 3);
        }
        let Some(Input::Candidate(key, best)) = rx.recv().await else {
            bail!("missing candidate")
        };
        ensure!(best.is_some(), "no healthy candidate");
        c.candidate(key, best).await;
        let switched = c.cfg.selected_id();
        println!("enabled: {} -> {} on {}", id, switched, p);
        assert_ne!(switched, id);
        assert_eq!(c.gateway.port, p);
        assert!(network::healthy(p).await.is_some());
        let failed = c.command(json!({"action":"use","index":id})).await;
        assert!(failed.is_err());
        assert_eq!(c.cfg.selected_id(), switched);
        let mut restore = original.clone();
        restore.auto = false;
        c.commit(restore, true, true).await?;
        assert_eq!(c.cfg.selected_id(), id);
        assert!(network::healthy(p).await.is_some());
        original.save()?;
        Ok(())
    }
}
