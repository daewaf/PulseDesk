use crate::{
    catalog::{self, Catalog, Info, Node},
    platform,
};
use anyhow::{bail, ensure, Context, Result};
use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
    Engine,
};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as V};
use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use url::Url;

pub const FILE: &str = "profiles.dpapi";
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Group {
    pub name: String,
    pub url: String,
    pub agent: String,
    pub nodes: Vec<Node>,
    pub selected: usize,
    pub skipped: usize,
    pub updated: u64,
    pub interval: u64,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Plan {
    pub name: String,
    pub strategy: String,
    pub rules: Vec<V>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Store {
    pub origin: PathBuf,
    pub groups: Vec<Group>,
    pub group: usize,
    pub plans: Vec<Plan>,
    pub plan: usize,
    pub dns: V,
    pub auto: bool,
    #[serde(default)]
    pub smart: bool,
    #[serde(default)]
    pub codex: bool,
    #[serde(default = "default_stall")]
    pub stall: u64,
    pub bypass: String,
    pub port: u16,
    pub inbound: V,
}
pub fn runtime() -> PathBuf {
    platform::home().join("runtime")
}
fn install(root: &Path) -> Result<()> {
    for f in [
        "bin/xray/xray.exe",
        "bin/sing_box/sing-box.exe",
        "bin/geoip.dat",
        "bin/geosite.dat",
    ] {
        let dest = runtime().join(f);
        if dest.exists() {
            continue;
        }
        fs::create_dir_all(dest.parent().unwrap())?;
        let tmp = dest.with_extension("new");
        fs::copy(root.join(f), &tmp).with_context(|| format!("无法导入 {f}"))?;
        fs::rename(tmp, dest)?;
    }
    Ok(())
}
fn safe(s: &str) -> String {
    catalog::label(s.trim(), 0, "\u{0}")
}
fn default_stall() -> u64 {
    10
}
impl Store {
    pub fn load(root: Option<&Path>) -> Result<Self> {
        if platform::home().join(FILE).exists() {
            let cfg: Self = platform::read(FILE)?;
            install(&cfg.origin)?;
            return Ok(cfg);
        }
        let origin = match root {
            Some(p) => p.to_path_buf(),
            None => catalog::locate()?,
        };
        let cfg = Self::import(&origin)?;
        install(&origin)?;
        cfg.save()?;
        Ok(cfg)
    }
    pub fn import(root: &Path) -> Result<Self> {
        let dir = root.join("guiConfigs");
        let txt = fs::read_to_string(dir.join("guiNConfig.json"))?;
        let cfg: V = serde_json::from_str(txt.trim_start_matches('\u{feff}'))?;
        let db =
            Connection::open_with_flags(dir.join("guiNDB.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(Duration::from_secs(3))?;
        let mut groups = vec![];
        let mut group = 0;
        let mut stmt = db.prepare(
            "select Id,Remarks,Url,UserAgent,AutoUpdateInterval from SubItem order by Sort,rowid",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let url: String = r.get::<_, Option<_>>(2)?.unwrap_or_default();
            let (nodes, skipped) = match Catalog::group(root, &cfg, &id) {
                Ok(c) => (c.nodes, c.skipped),
                Err(e) if e.to_string().starts_with("当前分组没有") => (vec![], 0),
                Err(e) => return Err(e),
            };
            if nodes.is_empty() && url.is_empty() {
                continue;
            }
            let selected = nodes.iter().position(|n| n.info.active);
            if selected.is_some() || cfg["SubIndexId"] == id {
                group = groups.len()
            }
            let current = selected
                .or_else(|| nodes.iter().position(|n| !n.info.note))
                .unwrap_or(0);
            groups.push(Group {
                name: safe(&r.get::<_, String>(1)?),
                url,
                agent: r.get::<_, Option<_>>(3)?.unwrap_or_default(),
                nodes,
                selected: current,
                skipped,
                updated: 0,
                interval: 0,
            });
        }
        if groups.is_empty() {
            let c = Catalog::read(Some(root))?;
            let selected = c.nodes.iter().position(|n| n.info.active).unwrap_or(0);
            groups.push(Group {
                name: "本地节点".into(),
                url: String::new(),
                agent: String::new(),
                nodes: c.nodes,
                selected,
                skipped: c.skipped,
                updated: 0,
                interval: 0,
            });
        }
        if groups[group].nodes.is_empty() {
            group = groups
                .iter()
                .position(|s| !s.nodes.is_empty())
                .context("没有可用订阅")?;
        }
        let base = &cfg["RoutingBasicItem"];
        let mut plan = 0;
        let mut plans = vec![];
        let mut rs=db.prepare("select Id,Remarks,RuleSet,DomainStrategy from RoutingItem where Enabled=1 order by Sort,rowid")?;
        let mut rows = rs.query([])?;
        while let Some(r) = rows.next()? {
            if base["RoutingIndexId"] == r.get::<_, String>(0)? {
                plan = plans.len()
            }
            let strategy = r
                .get::<_, Option<String>>(3)?
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| base["DomainStrategy"].as_str().unwrap_or("AsIs").into());
            let rules = serde_json::from_str(&r.get::<_, String>(2)?)?;
            plans.push(Plan {
                name: safe(&r.get::<_, String>(1)?),
                strategy,
                rules,
            });
        }
        if plans.is_empty() {
            plans.push(Plan {
                name: "全局代理".into(),
                strategy: "AsIs".into(),
                rules: vec![],
            });
        }
        let dns = db
            .query_row(
                "select NormalDNS from DNSItem where CoreType=2 and Enabled=1 limit 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or(V::Null);
        let inbound = cfg["Inbound"][0].clone();
        let port = inbound["LocalPort"].as_u64().unwrap_or(10808) as u16;
        let bypass = format!(
            "{}{}",
            if cfg["SystemProxyItem"]["NotProxyLocalAddress"] == true {
                "<local>;"
            } else {
                ""
            },
            cfg["SystemProxyItem"]["SystemProxyExceptions"]
                .as_str()
                .unwrap_or("localhost;127.*;10.*;192.168.*")
        );
        Ok(Self {
            origin: root.to_owned(),
            groups,
            group,
            plans,
            plan,
            dns,
            auto: false,
            smart: false,
            codex: false,
            stall: default_stall(),
            bypass,
            port,
            inbound,
        })
    }
    pub fn save(&self) -> Result<()> {
        platform::save(FILE, self)
    }
    pub fn current(&self) -> &Group {
        &self.groups[self.group]
    }
    pub fn guarding(&self) -> bool {
        self.protected() && self.codex
    }
    pub fn protected(&self) -> bool {
        self.auto && self.smart
    }
    pub fn catalog(&self) -> Catalog {
        let group = self.current();
        let mut nodes = group.nodes.clone();
        let mut hash = DefaultHasher::new();
        for (id, n) in nodes.iter_mut().enumerate() {
            n.info.id = id;
            n.info.active = id == group.selected;
            n.outbound["tag"] = json!(format!("out-{id}"));
            n.info.name.hash(&mut hash);
            n.outbound.to_string().hash(&mut hash);
        }
        Catalog {
            root: runtime(),
            nodes,
            key: format!("{:016x}", hash.finish()),
            skipped: group.skipped,
        }
    }
    pub fn view(&self) -> V {
        let groups: Vec<_> = self
            .groups
            .iter()
            .map(|g| {
                json!({"name":g.name,"count":g.nodes.len(),"updated":g.updated,
            "interval":g.interval,"canUpdate":!g.url.is_empty(),"skipped":g.skipped})
            })
            .collect();
        json!({"groups":groups,"group":self.group,"selected":self.current().selected,"plans":self.plans,"plan":self.plan,
            "auto":self.auto,"smart":self.smart,"codex":self.guarding(),"stall":self.stall,"port":self.port,"bypass":self.bypass,"dns":self.dns})
    }
}
fn decode(s: &str) -> String {
    percent_encoding::percent_decode_str(s)
        .decode_utf8_lossy()
        .into_owned()
}
fn parse_link(line: &str, id: usize) -> Option<Node> {
    let u = Url::parse(line).ok()?;
    let args = u
        .query_pairs()
        .into_owned()
        .collect::<std::collections::HashMap<_, _>>();
    let q = |s: &str| args.get(s).map(String::as_str).unwrap_or("");
    let host = u.host_str()?.trim_matches(['[', ']']);
    let user = decode(u.username());
    let port = u.port().unwrap_or(443);
    if user.is_empty() || port == 0 {
        return None;
    }
    let title = decode(u.fragment().unwrap_or(""));
    let name = catalog::label(&title, id, &user);
    let note = ["套餐到期", "剩余流量", "到期时间", "距离下次重置"]
        .iter()
        .any(|s| name.starts_with(s));
    let sni = if q("sni").is_empty() {
        if q("host").is_empty() {
            host
        } else {
            q("host")
        }
    } else {
        q("sni")
    };
    let tag = format!("out-{id}");
    let alpn: Vec<_> = q("alpn").split(',').filter(|s| !s.is_empty()).collect();
    let (kind, outbound) = match u.scheme() {
        "vless" => {
            if user.len() != 36 || user.chars().filter(|c| c.is_ascii_hexdigit()).count() != 32 {
                return None;
            }
            let (kind, mut stream) = match (q("type"), q("security")) {
                ("tcp" | "raw" | "", "reality") if !q("pbk").is_empty() => (
                    "REALITY",
                    json!({"network":"tcp","security":"reality","realitySettings":{
                    "publicKey":q("pbk"),"shortId":q("sid"),"serverName":sni,"spiderX":q("spx"),"fingerprint":if q("fp").is_empty(){"chrome"}else{q("fp")}}}),
                ),
                ("ws", "tls") => (
                    "WS",
                    json!({"network":"ws","security":"tls","tlsSettings":{"serverName":sni,"allowInsecure":false},
                    "wsSettings":{"host":q("host"),"path":q("path")}}),
                ),
                _ => return None,
            };
            if kind == "WS" {
                if !q("fp").is_empty() {
                    stream["tlsSettings"]["fingerprint"] = json!(q("fp"));
                }
                if !alpn.is_empty() {
                    stream["tlsSettings"]["alpn"] = json!(alpn);
                }
            }
            (
                kind,
                json!({"protocol":"vless","tag":tag,"settings":{"vnext":[{"address":host,"port":port,"users":[{"id":user,"encryption":"none","flow":q("flow")}]}]},"streamSettings":stream}),
            )
        }
        "hy2" | "hysteria2" => {
            let mut v = json!({"type":"hysteria2","tag":tag,"server":host,"password":user,"tls":{"enabled":true,"server_name":sni,"insecure":false}});
            if !q("mport").is_empty() {
                let ports: Vec<_> = q("mport").split(',').map(|s| s.replace('-', ":")).collect();
                v["server_ports"] = json!(ports);
                v["hop_interval"] = json!("30s");
            } else {
                v["server_port"] = json!(port)
            }
            if !alpn.is_empty() {
                v["tls"]["alpn"] = json!(alpn);
            }
            if q("obfs") == "salamander" {
                v["obfs"] = json!({"type":"salamander","password":q("obfs-password")})
            }
            ("HY2", v)
        }
        _ => return None,
    };
    Some(Node {
        info: Info {
            id,
            name,
            kind: kind.into(),
            active: false,
            note,
        },
        outbound,
    })
}
fn parse(body: &str) -> Result<(Vec<Node>, usize)> {
    let raw = body.trim_start_matches('\u{feff}').trim();
    let decoded;
    let lines = if raw.contains("://") {
        raw
    } else {
        let flat: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
        decoded = [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD]
            .iter()
            .find_map(|e| e.decode(&flat).ok())
            .and_then(|b| String::from_utf8(b).ok())
            .context("订阅需要 Base64 或逐行节点链接")?;
        decoded.as_str()
    };
    let mut nodes = vec![];
    let mut skipped = 0;
    for line in lines.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(n) = parse_link(line, nodes.len()) {
            nodes.push(n)
        } else {
            skipped += 1;
        }
        ensure!(nodes.len() <= 512, "单个订阅超过 512 条");
    }
    ensure!(
        nodes.iter().any(|n| !n.info.note),
        "未识别到可用协议，原订阅已保留"
    );
    Ok((nodes, skipped))
}
pub fn check_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| anyhow::anyhow!("订阅链接格式错误"))?;
    ensure!(
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "请使用 HTTPS 订阅链接"
    );
    Ok(url)
}
pub async fn update(group: &mut Group, proxy: Option<u16>) -> Result<()> {
    let url = check_url(&group.url)?;
    let mut b = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(22))
        .redirect(reqwest::redirect::Policy::custom(|a| {
            if a.previous().len() < 4 && a.url().scheme() == "https" {
                a.follow()
            } else {
                a.stop()
            }
        }));
    if let Some(p) = proxy {
        b = b.proxy(reqwest::Proxy::all(format!("socks5h://127.0.0.1:{p}"))?);
    }
    let ua = if group.agent.is_empty() {
        "v2rayN/7.10.4"
    } else {
        &group.agent
    };
    let client = b
        .user_agent(ua)
        .connect_timeout(Duration::from_secs(7))
        .build()
        .map_err(|_| anyhow::anyhow!("订阅请求参数无效"))?;
    let mut res = match client.get(url.clone()).send().await {
        Ok(r) => r,
        Err(_) => {
            tokio::time::sleep(Duration::from_millis(450)).await;
            client.get(url).send().await.map_err(|e| {
                anyhow::anyhow!(if e.is_timeout() {
                    "订阅请求超时，请切换更新方式"
                } else if e.is_connect() {
                    "订阅源连接失败，请检查网络或证书"
                } else {
                    "订阅响应异常，请稍后再试"
                })
            })?
        }
    };
    if !res.status().is_success() {
        bail!("订阅源返回 HTTP {}", res.status().as_u16())
    }
    let mut bytes = vec![];
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("订阅内容接收失败"))?
    {
        ensure!(
            bytes.len() + chunk.len() <= 4 * 1024 * 1024,
            "订阅超过 4 MiB"
        );
        bytes.extend_from_slice(&chunk);
    }
    let (nodes, skipped) = parse(std::str::from_utf8(&bytes).context("订阅编码无效")?)?;
    let old = group.nodes.get(group.selected);
    let selected = nodes
        .iter()
        .position(|n| {
            old.is_some_and(|s| s.info.name == n.info.name && s.info.kind == n.info.kind)
                && !n.info.note
        })
        .or_else(|| nodes.iter().position(|n| !n.info.note))
        .unwrap_or(0);
    group.nodes = nodes;
    group.selected = selected;
    group.skipped = skipped;
    group.updated = now();
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn links() {
        let input="hy2://secret@example.org:443?mport=3000-4000#SG\nvless://11111111-1111-1111-1111-111111111111@example.org:443?security=tls&type=ws&path=%2Ftest#US\nbad";
        for s in [
            input.to_string(),
            STANDARD.encode(input),
            URL_SAFE_NO_PAD.encode(input),
        ] {
            let (v, n) = parse(&s).unwrap();
            assert_eq!((v.len(), n), (2, 1));
            assert_eq!(v[0].outbound["server_ports"][0], "3000:4000");
            assert_eq!(
                v[1].outbound["streamSettings"]["wsSettings"]["path"],
                "/test"
            );
        }
        assert!(parse("<html>error</html>").is_err());
        assert!(check_url("file:///x").is_err());
    }
}
