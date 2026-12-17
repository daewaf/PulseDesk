use crate::{
    catalog::Catalog,
    core::Core,
    store::{Plan, Store},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value as V};
use std::{
    net::{Ipv4Addr, TcpListener as Reserve},
    sync::{
        atomic::{AtomicU16, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};

const IP: Ipv4Addr = Ipv4Addr::LOCALHOST;
pub fn rules(plan: &Plan) -> Result<Vec<V>> {
    ensure!(
        matches!(
            plan.strategy.as_str(),
            "AsIs" | "IPIfNonMatch" | "IPOnDemand"
        ),
        "域名策略无效"
    );
    let mut list = vec![
        json!({"type":"field","inboundTag":["meter"],"outboundTag":"metrics"}),
        json!({"type":"field","inboundTag":["health"],"outboundTag":"check"}),
    ];
    for (i, item) in plan.rules.iter().enumerate() {
        if item["Enabled"] == false {
            continue;
        }
        let dest = item["OutboundTag"].as_str().unwrap_or("");
        ensure!(
            matches!(dest, "direct" | "proxy" | "block"),
            "规则 {} 的出口无效",
            i + 1
        );
        let mut v = json!({"type":"field","outboundTag":dest});
        for (k, key) in [
            ("Domain", "domain"),
            ("Ip", "ip"),
            ("Port", "port"),
            ("Network", "network"),
            ("Protocol", "protocol"),
            ("SourcePort", "sourcePort"),
            ("Source", "source"),
            ("User", "user"),
            ("InboundTag", "inboundTag"),
        ] {
            let f = &item[k];
            if f.as_array().is_some_and(|a| !a.is_empty())
                || f.as_str().is_some_and(|s| !s.is_empty())
            {
                v[key] = f.clone();
            }
        }
        ensure!(
            v.as_object().unwrap().len() > 2,
            "第 {} 条规则缺少匹配条件",
            i + 1
        );
        list.push(v);
    }
    Ok(list)
}

pub struct Session {
    pub core: Core,
    pub hy: Option<Core>,
    pub port: u16,
    pub health: u16,
    pub diagnostic: u16,
    metrics: u16,
    client: reqwest::Client,
}
impl Session {
    pub async fn prepare(settings: &Store, cat: &Catalog, id: usize) -> Result<Self> {
        let node = cat.nodes.get(id).context("所选节点不存在")?;
        ensure!(!node.info.note, "该条是订阅提示，请选择可用节点");
        let mut hy = None;
        let mut outbound = if node.hy() {
            let child = Core::start(cat, &[id], false).await?;
            let proxy = child.ports[0].1;
            hy = Some(child);
            json!({"protocol":"socks","settings":{"servers":[{"address":"127.0.0.1","port":proxy}]}})
        } else {
            node.outbound.clone()
        };
        outbound["tag"] = json!("proxy");
        let mut probe = outbound.clone();
        probe["tag"] = json!("check");
        let mut guards = vec![];
        let mut alloc = || -> Result<u16> {
            let l = Reserve::bind((IP, 0))?;
            let p = l.local_addr()?.port();
            guards.push(l);
            Ok(p)
        };
        let port = alloc()?;
        let health = alloc()?;
        let diagnostic = alloc()?;
        let metrics = alloc()?;
        let inbound = &settings.inbound;
        let dest: Vec<_> = inbound["DestOverride"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(V::as_str)
            .filter(|x| matches!(*x, "http" | "tls" | "quic" | "fakedns" | "fakedns+others"))
            .collect();
        let plan = &settings.plans[settings.plan];
        let mut routes = rules(plan)?;
        // Mirror application rules, including explicit blocks. Count probes on the check outbound.
        let mut mirror = Vec::new();
        for rule in &routes[2..] {
            if let Some(tags) = rule["inboundTag"].as_array() {
                if !tags.iter().any(|t| t == "socks") {
                    continue;
                }
            } else if let Some(tag) = rule["inboundTag"].as_str() {
                if tag != "socks" {
                    continue;
                }
            }
            let mut check = rule.clone();
            check["inboundTag"] = json!(["diagnostic"]);
            if check["outboundTag"] == "proxy" {
                check["outboundTag"] = json!("check");
            }
            mirror.push(check);
        }
        mirror.push(json!({"type":"field","inboundTag":["diagnostic"],"outboundTag":"check"}));
        routes.splice(2..2, mirror);
        let mut cfg = json!({
            "log":{"loglevel":"none"},
            "stats":{},"metrics":{"tag":"metrics"},"policy":{"system":{"statsOutboundUplink":true,"statsOutboundDownlink":true}},
            "inbounds":[
                {"listen":"127.0.0.1","port":port,"protocol":"socks","tag":"socks","settings":{"auth":"noauth","ip":"127.0.0.1","udp":inbound["UdpEnabled"]==true},
                "sniffing":{"enabled":inbound["SniffingEnabled"]==true,"destOverride":dest,"routeOnly":inbound["RouteOnly"]==true}},
                {"listen":"127.0.0.1","port":health,"protocol":"socks","tag":"health","settings":{"auth":"noauth","udp":false}},
                {"listen":"127.0.0.1","port":diagnostic,"protocol":"socks","tag":"diagnostic","settings":{"auth":"noauth","udp":false}},
                {"listen":"127.0.0.1","port":metrics,"protocol":"dokodemo-door","tag":"meter","settings":{"address":"127.0.0.1"}}],
            "outbounds":[outbound,{"protocol":"freedom","tag":"direct"},{"protocol":"blackhole","tag":"block"},probe],
            "routing":{"domainStrategy":plan.strategy,"rules":routes}
        });
        if settings.dns.is_object() {
            cfg["dns"] = settings.dns.clone();
        }
        let core = Core::spawn(
            &cat.root,
            "bin/xray/xray.exe",
            &["run", "-format", "json", "-c", "stdin:"],
            vec![(id, port), (id, health), (id, diagnostic), (id, metrics)],
            guards,
            cfg,
            false,
        )
        .await?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(850))
            .build()?;
        let s = Self {
            core,
            hy,
            port,
            health,
            diagnostic,
            metrics,
            client,
        };
        s.totals().await.context("流量计数器初始化失败")?;
        Ok(s)
    }
    pub fn alive(&self) -> bool {
        self.core.alive() && self.hy.as_ref().is_none_or(|h| h.alive())
    }
    pub async fn totals(&self) -> Result<(u64, u64)> {
        fetch(&self.client, self.metrics).await
    }
    pub fn meter(&self, emit: crate::engine::SendEvent, epoch: u64) -> JoinHandle<()> {
        let client = self.client.clone();
        let port = self.metrics;
        let start = Instant::now();
        tokio::spawn(async move {
            let mut prev = (0, 0);
            let mut last = start;
            let mut ticks = tokio::time::interval(Duration::from_secs(1));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticks.tick().await;
            loop {
                ticks.tick().await;
                if let Ok(total) = fetch(&client, port).await {
                    let d = last.elapsed().as_secs_f64().max(0.1);
                    emit(
                        json!({"type":"traffic","epoch":epoch,"up":(total.0.saturating_sub(prev.0) as f64/d).round(),"down":(total.1.saturating_sub(prev.1) as f64/d).round(),"sent":total.0,"received":total.1,"seconds":start.elapsed().as_secs()}),
                    );
                    last = Instant::now();
                    prev = total;
                } else {
                    emit(json!({"type":"gap","epoch":epoch}));
                }
            }
        })
    }
}
async fn fetch(client: &reqwest::Client, port: u16) -> Result<(u64, u64)> {
    let url = format!("http://127.0.0.1:{port}/debug/vars");
    let response = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let map: V = serde_json::from_slice(&response)?;
    let proxy = &map["stats"]["outbound"]["proxy"];
    Ok((
        proxy["uplink"].as_u64().context("无上行计数")?,
        proxy["downlink"].as_u64().context("无下行计数")?,
    ))
}
pub struct Gateway {
    pub links: Arc<crate::flows::Links>,
    pub port: u16,
    inner: tokio::sync::watch::Sender<Option<Arc<Session>>>,
    fault: Arc<AtomicU16>,
    #[cfg(test)]
    pub accepted: Arc<std::sync::atomic::AtomicUsize>,
    task: JoinHandle<()>,
}
impl Gateway {
    pub async fn bind(wanted: u16, alternate: bool) -> Result<Self> {
        ensure!(wanted >= 1024, "端口须在 1024 到 65535 之间");
        let listener = match TcpListener::bind((IP, wanted)).await {
            Ok(l) => l,
            Err(_) if alternate => {
                let mut fallback = None;
                for p in 10818..10839 {
                    if let Ok(l) = TcpListener::bind((IP, p)).await {
                        fallback = Some(l);
                        break;
                    }
                }
                fallback.context("没有空闲本地端口")?
            }
            Err(_) => bail!("端口 {wanted} 已被占用，请先关闭占用程序或改用其他端口"),
        };
        let port = listener.local_addr()?.port();
        let (inner, next) = tokio::sync::watch::channel::<Option<Arc<Session>>>(None);
        let fault = Arc::new(AtomicU16::new(0));
        let signal = fault.clone();
        let links = Arc::new(crate::flows::Links::default());
        let tracker = links.clone();
        #[cfg(test)]
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        #[cfg(test)]
        let counter = accepted.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut source, _)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                };
                #[cfg(test)]
                counter.fetch_add(1, Ordering::Relaxed);
                let mut route = next.clone();
                let Some(mut target) = route.borrow_and_update().clone() else {
                    continue;
                };
                let signal = signal.clone();
                let tracker = tracker.clone();
                tokio::spawn(async move {
                    for attempt in 0..2 {
                        let port = target.port;
                        let connect = async {
                            if !target.alive() {
                                return None;
                            }
                            timeout(Duration::from_millis(300), TcpStream::connect((IP, port)))
                                .await
                                .ok()?
                                .ok()
                        };
                        if let Some(mut sink) = connect.await {
                            let _ = source.set_nodelay(true);
                            let _ = sink.set_nodelay(true);
                            let started = Instant::now();
                            let result = tracker.transfer(&mut source, &mut sink, port).await;
                            if started.elapsed() < Duration::from_secs(4)
                                && (result.is_err()
                                    || matches!(result, Ok((sent,received)) if sent>0 && received<64))
                            {
                                signal.store(port, Ordering::Release);
                            }
                            // The stream owns its session until EOF. Never replay application data.
                            drop(target);
                            return;
                        }
                        signal.store(port, Ordering::Release);
                        if attempt != 0
                            || !matches!(
                                timeout(Duration::from_millis(1800), route.changed()).await,
                                Ok(Ok(()))
                            )
                        {
                            return;
                        }
                        let Some(replacement) = route.borrow().clone() else {
                            return;
                        };
                        target = replacement;
                    }
                });
            }
        });
        Ok(Self {
            port,
            links,
            inner,
            fault,
            #[cfg(test)]
            accepted,
            task,
        })
    }
    pub fn swap(&self, session: Arc<Session>) {
        self.inner.send_replace(Some(session));
    }
    pub fn take_fault(&self, port: u16) -> bool {
        self.fault.swap(0, Ordering::AcqRel) == port
    }
}
impl Drop for Gateway {
    fn drop(&mut self) {
        self.task.abort();
    }
}
pub async fn healthy(port: u16) -> Option<u64> {
    probe(port, None).await
}
pub async fn quick(port: u16, limit_ms: u64) -> Option<u64> {
    probe(port, Some(limit_ms)).await
}
async fn probe(port: u16, fast: Option<u64>) -> Option<u64> {
    let client = crate::engine::client(port).ok()?;
    let check = |url: &'static str| {
        let c = client.clone();
        async move {
            let t = Instant::now();
            if c.get(url)
                .timeout(Duration::from_millis(fast.unwrap_or(4000)))
                .send()
                .await
                .is_ok_and(|r| r.status().as_u16() == 204)
            {
                Some(t.elapsed().as_millis().max(1) as u64)
            } else {
                None
            }
        }
    };
    let first = check("https://www.gstatic.com/generate_204");
    let second = check("https://cp.cloudflare.com/generate_204");
    if fast.is_none() {
        if let Some(ms) = first.await {
            return Some(ms);
        }
        return second.await;
    }
    tokio::pin!(first, second);
    tokio::select! {
        result=&mut first=>if result.is_some(){return result}else{return second.await},
        _=tokio::time::sleep(Duration::from_millis(280))=>{}
    }
    tokio::select! {
        result=&mut first=>if result.is_some(){result}else{second.await},
        result=&mut second=>if result.is_some(){result}else{first.await},
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordered_routes() {
        let mut p = Plan {
            name: "case".into(),
            strategy: "AsIs".into(),
            rules: vec![
                json!({"Enabled":false,"OutboundTag":"block"}),
                json!({"Ip":["192.0.2.0/24"],"OutboundTag":"direct"}),
                json!({"Domain":["domain:openai.com"],"Network":"tcp","OutboundTag":"proxy"}),
            ],
        };
        let r = rules(&p).unwrap();
        assert_eq!(r.len(), 4);
        assert_eq!(r[2]["ip"][0], "192.0.2.0/24");
        assert_eq!(r[3]["outboundTag"], "proxy");
        p.rules.push(json!({"OutboundTag":"proxy"}));
        assert!(rules(&p).is_err());
    }
}
