use crate::{catalog::Catalog, core::Core};
use anyhow::{ensure, Result};
use reqwest::{
    header::{CONTENT_RANGE, RANGE},
    redirect::Policy,
    Client, Proxy,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::Semaphore, task::JoinSet, time::sleep};

pub const PING: &str = "https://www.google.com/generate_204";
pub const FILE: &str = "https://cachefly.cachefly.net/50mb.test";
const LIMIT: usize = 1_048_576;
const PING_MS: u64 = 4000;
const DOWN_MS: u64 = 5000;
pub type SendEvent = Arc<dyn Fn(Value) + Send + Sync>;
#[derive(Clone, Copy, Serialize, Default)]
pub struct Measure {
    pub id: usize,
    pub ms: Option<u64>,
    pub cold: Option<u64>,
    pub speed: Option<f64>,
    pub bytes: usize,
    pub error: Option<&'static str>,
    pub download: bool,
}
#[derive(Clone)]
pub struct Run {
    pub cat: Arc<Catalog>,
    pub ids: Vec<usize>,
    pub mode: String,
    pub emit: SendEvent,
}
pub fn client(port: u16) -> Result<Client, &'static str> {
    let p = Proxy::all(format!("socks5h://127.0.0.1:{port}")).map_err(|_| "代理参数错误")?;
    Client::builder()
        .no_proxy()
        .proxy(p)
        .redirect(Policy::none())
        .http1_only()
        .user_agent(concat!("PulseDesk/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| "TLS 初始化失败")
}
fn ms(t: Instant) -> u64 {
    (t.elapsed().as_millis() as u64).max(1)
}
fn describe(e: reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "请求超时"
    } else if e.is_connect() {
        "连接失败"
    } else {
        "网络错误"
    }
}
async fn delay(id: usize, port: u16, old: bool, emit: &SendEvent) -> Measure {
    emit(json!({"type":"busy","id":id,"stage":"ping"}));
    let mut m = Measure {
        id,
        ..Default::default()
    };
    let r = tokio::time::timeout(Duration::from_millis(PING_MS), async {
        let c = client(port)?;
        let mut best = u64::MAX;
        for i in 0..2 {
            let t = Instant::now();
            let res = c.get(PING).send().await.map_err(describe)?;
            if res.status().as_u16() != 204 {
                return Err("响应非 204");
            }
            drop(res);
            let time = ms(t);
            if i == 0 {
                m.cold = Some(time);
            }
            best = best.min(time);
            if old {
                sleep(Duration::from_millis(100)).await;
            }
        }
        Ok(best)
    })
    .await;
    match r {
        Ok(Ok(v)) => m.ms = Some(v),
        Ok(Err(e)) => m.error = Some(e),
        Err(_) => m.error = Some("延迟超时"),
    }
    emit(json!({"type":"row","data":m}));
    m
}

async fn download(mut m: Measure, port: u16, emit: &SendEvent) -> Measure {
    emit(json!({"type":"busy","id":m.id,"stage":"speed"}));
    m.download = true;
    let r = tokio::time::timeout(Duration::from_millis(DOWN_MS), async {
        let c = client(port)?;
        let start = Instant::now();
        let mut res = c
            .get(FILE)
            .header(RANGE, format!("bytes=0-{}", LIMIT - 1))
            .send()
            .await
            .map_err(describe)?;
        if res.status().as_u16() == 429 {
            return Err("测速源限流");
        }
        let expected = format!("bytes 0-{}/", LIMIT - 1);
        if res.status().as_u16() != 206
            || !res
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|s| s.starts_with(&expected))
        {
            return Err("分段响应异常");
        }
        while m.bytes < LIMIT {
            let Some(chunk) = res.chunk().await.map_err(describe)? else {
                break;
            };
            m.bytes += chunk.len().min(LIMIT - m.bytes);
        }
        if m.bytes != LIMIT {
            return Err("下载未完成");
        }
        Ok(m.bytes as f64 / 1_000_000.0 / start.elapsed().as_secs_f64().max(0.001))
    })
    .await;
    match r {
        Ok(Ok(v)) => m.speed = Some((v * 100.0).round() / 100.0),
        Ok(Err(e)) => m.error = Some(e),
        Err(_) => m.error = Some("下载超时"),
    }
    emit(json!({"type":"row","data":m}));
    m
}

impl Run {
    async fn reference(&self) -> Result<Vec<Measure>> {
        // Recreate the 7.10.4 Mixedtest scheduler. The payload and timeouts are shared
        // with the batch path, not the original full-file download.
        let slots = Arc::new(Semaphore::new(5));
        let mut work = JoinSet::new();
        for &id in &self.ids {
            let slot = slots.clone().acquire_owned().await?;
            let cat = self.cat.clone();
            let tx = self.emit.clone();
            work.spawn(async move {
                let _permit = slot;
                let child = Core::start(&cat, &[id], true).await?;
                sleep(Duration::from_millis(500)).await;
                let port = child.ports[0].1;
                let mut m = delay(id, port, true, &tx).await;
                if m.ms.is_some() {
                    m = download(m, port, &tx).await;
                }
                drop(child);
                sleep(Duration::from_millis(300)).await;
                Ok::<_, anyhow::Error>(m)
            });
        }
        let mut rows = vec![];
        while let Some(r) = work.join_next().await {
            rows.push(r??)
        }
        Ok(rows)
    }
    async fn batch(&self) -> Result<(Vec<Measure>, usize, u64)> {
        let t = Instant::now();
        let mut cores = vec![];
        let mut startup = JoinSet::new();
        for hy in [false, true] {
            let cat = self.cat.clone();
            let ids: Vec<_> = self
                .ids
                .iter()
                .copied()
                .filter(|i| cat.nodes[*i].hy() == hy)
                .collect();
            if !ids.is_empty() {
                startup.spawn(async move { Core::start(&cat, &ids, false).await });
            }
        }
        while let Some(r) = startup.join_next().await {
            cores.push(r??)
        }
        let boot = ms(t);
        (self.emit)(json!({"type":"phase","stage":"ping","boot":boot,"cores":cores.len()}));
        let mut ports = vec![0; self.cat.nodes.len()];
        let slots = Arc::new(Semaphore::new(64));
        let mut queue = JoinSet::new();
        for core in &cores {
            for &(id, port) in &core.ports {
                ports[id] = port;
                let tx = self.emit.clone();
                let slot = slots.clone().acquire_owned().await?;
                queue.spawn(async move {
                    let _permit = slot;
                    delay(id, port, false, &tx).await
                });
            }
        }
        let mut rows = vec![];
        while let Some(r) = queue.join_next().await {
            rows.push(r?)
        }
        rows.sort_by_key(|r| (r.ms.unwrap_or(u64::MAX), r.id));
        let max = match self.mode.as_str() {
            "smart" => 10,
            "full" => rows.len(),
            _ => 0,
        };
        let count = max.min(rows.iter().filter(|r| r.ms.is_some()).count());
        if count > 0 {
            (self.emit)(json!({"type":"phase","stage":"speed","count":count}));
            let slots = Arc::new(Semaphore::new(6));
            let mut queue = JoinSet::new();
            for (idx, &m) in rows.iter().take(count).enumerate() {
                let port = ports[m.id];
                let tx = self.emit.clone();
                let slot = slots.clone().acquire_owned().await?;
                queue.spawn(async move {
                    let _permit = slot;
                    (idx, download(m, port, &tx).await)
                });
            }
            while let Some(r) = queue.join_next().await {
                let (idx, row) = r?;
                rows[idx] = row;
            }
        }
        let n = cores.len();
        drop(cores);
        Ok((rows, n, boot))
    }
    pub async fn execute(&self) -> Result<Value> {
        ensure!(
            !self.ids.is_empty() && self.ids.iter().all(|&i| i < self.cat.nodes.len()),
            "请选取至少一个有效节点"
        );
        ensure!(
            matches!(
                self.mode.as_str(),
                "latency" | "smart" | "full" | "reference"
            ),
            "模式无效"
        );
        let t = Instant::now();
        (self.emit)(json!({"type":"start","mode":self.mode,"ids":self.ids}));
        let (mut rows, cores, boot) = if self.mode == "reference" {
            (self.reference().await?, self.ids.len(), 0)
        } else {
            self.batch().await?
        };
        let total = ms(t);
        rows.sort_by_key(|r| r.id);
        let ok = rows.iter().filter(|r| r.ms.is_some()).count();
        let tested = rows.iter().filter(|r| r.download).count();
        let done = rows.iter().filter(|r| r.speed.is_some()).count();
        let bytes = rows.iter().map(|r| r.bytes).sum::<usize>();
        let time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        Ok(
            json!({"type":"done","mode":self.mode,"key":self.cat.key,"time":time,
            "elapsed":total,"boot":boot,"cores":cores,"count":rows.len(),"ok":ok,"tested":tested,"speedOk":done,
            "bytes":bytes,"cap":LIMIT,"pingTimeout":PING_MS,"downTimeout":DOWN_MS,"rows":rows}),
        )
    }
}
