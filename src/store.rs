use crate::{
    catalog::{self, Catalog, Info, Node},
    platform,
};
use anyhow::{bail, ensure, Context, Result};
#[cfg(test)]
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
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
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Group {
    pub name: String,
    pub url: String,
    pub agent: String,
    pub nodes: Vec<Node>,
    pub selected: usize,
    pub skipped: usize,
    #[serde(default)]
    pub notice: String,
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
    // group/selected stay local to the source subscription. Empty means legacy single mode.
    pub group: usize,
    #[serde(default)]
    pub enabled: Vec<usize>,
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
    crate::cores::root()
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
            return platform::read(FILE);
        }
        let cfg = Self::import(root.context("请先启动 PulseDesk，添加订阅或导入配置")?)?;
        cfg.save()?;
        Ok(cfg)
    }
    pub fn standalone(group: Group) -> Self {
        Self {
            origin: PathBuf::new(),
            groups: vec![group],
            group: 0,
            enabled: vec![],
            plans: vec![
                Plan {
                    name: "局域网直连".into(),
                    strategy: "AsIs".into(),
                    rules: vec![
                        json!({"Enabled":true,"OutboundTag":"direct","Ip":["geoip:private"]}),
                        json!({"Enabled":true,"OutboundTag":"direct","Domain":["domain:localhost","domain:local"]}),
                    ],
                },
                Plan {
                    name: "全局代理".into(),
                    strategy: "AsIs".into(),
                    rules: vec![],
                },
            ],
            plan: 0,
            dns: V::Null,
            auto: false,
            smart: false,
            codex: false,
            stall: default_stall(),
            bypass: std::iter::once("<local>;localhost;127.*;10.*;192.168.*".to_owned())
                .chain((16..=31).map(|n| format!("172.{n}.*")))
                .collect::<Vec<_>>()
                .join(";"),
            port: 10808,
            inbound: json!({}),
        }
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
                notice: String::new(),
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
                notice: String::new(),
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
            enabled: Vec::new(),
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
    pub fn enabled_groups(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.groups.len()).filter(|&i| i == self.group || self.enabled.contains(&i))
    }
    pub fn set_groups(&mut self, mut ids: Vec<usize>) -> Result<()> {
        ids.sort_unstable();
        ids.dedup();
        ensure!(!ids.is_empty(), "请至少选择一个订阅");
        for &i in &ids {
            let g = self.groups.get(i).context("订阅列表已变化，请重新选择")?;
            ensure!(
                g.nodes.iter().any(|n| !n.info.note),
                "所选订阅中有空分组，请先更新或取消勾选"
            );
        }
        if !ids.contains(&self.group) {
            self.group = ids[0];
            let g = &mut self.groups[self.group];
            if g.nodes.get(g.selected).is_none_or(|n| n.info.note) {
                g.selected = g
                    .nodes
                    .iter()
                    .position(|n| !n.info.note)
                    .context("订阅没有可用节点")?;
            }
        }
        self.enabled = ids;
        Ok(())
    }
    pub fn remove_group(&mut self, index: usize) -> Result<()> {
        ensure!(
            index < self.groups.len() && !self.enabled_groups().any(|i| i == index),
            "请先取消勾选并应用，再移除订阅"
        );
        self.groups.remove(index);
        if self.group > index {
            self.group -= 1
        }
        for id in &mut self.enabled {
            if *id > index {
                *id -= 1
            }
        }
        Ok(())
    }
    // Catalog order never depends on which subscription currently supplies the primary.
    pub fn selected_id(&self) -> usize {
        self.enabled_groups()
            .take_while(|&i| i < self.group)
            .map(|i| self.groups[i].nodes.len())
            .sum::<usize>()
            + self.current().selected
    }
    pub fn source(&self, mut id: usize) -> Option<(usize, usize)> {
        for group in self.enabled_groups() {
            let len = self.groups[group].nodes.len();
            if id < len {
                return Some((group, id));
            }
            id -= len;
        }
        None
    }
    pub fn select_node(&mut self, id: usize) -> Result<()> {
        let (group, local) = self.source(id).context("节点不存在")?;
        ensure!(
            !self.groups[group].nodes[local].info.note,
            "套餐提示不能作为代理节点"
        );
        self.group = group;
        self.groups[group].selected = local;
        Ok(())
    }
    pub fn catalog(&self) -> Catalog {
        let mut nodes = Vec::new();
        let mut skipped = 0;
        let mut hash = DefaultHasher::new();
        for i in self.enabled_groups() {
            let group = &self.groups[i];
            if self.enabled.len() > 1 {
                group.nodes.len().hash(&mut hash);
            }
            skipped += group.skipped;
            for (local, mut n) in group.nodes.iter().cloned().enumerate() {
                let id = nodes.len();
                n.info.id = id;
                n.info.active = i == self.group && local == group.selected;
                n.outbound["tag"] = json!(format!("out-{id}"));
                n.info.name.hash(&mut hash);
                n.outbound.to_string().hash(&mut hash);
                nodes.push(n);
            }
        }
        Catalog {
            root: runtime(),
            nodes,
            key: format!("{:016x}", hash.finish()),
            skipped,
        }
    }
    pub fn view(&self) -> V {
        let groups: Vec<_> = self
            .groups
            .iter()
            .map(|g| {
                json!({"name":g.name,"count":g.nodes.len(),"usable":g.nodes.iter().filter(|n|!n.info.note).count(),"updated":g.updated,
            "interval":g.interval,"canUpdate":!g.url.is_empty(),"skipped":g.skipped,"notice":g.notice})
            })
            .collect();
        json!({"groups":groups,"group":self.group,"enabled":self.enabled_groups().collect::<Vec<_>>(),"selected":self.selected_id(),"plans":self.plans,"plan":self.plan,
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
    let note = catalog::is_note(&name);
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
            if !crate::protocol::uuid(&user) {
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
struct Feed {
    nodes: Vec<Node>,
    skipped: usize,
    notice: String,
}
fn parse(body: &str) -> Result<Feed> {
    let raw = body.trim().trim_start_matches('\u{feff}').trim();
    ensure!(!raw.is_empty(), "订阅返回空内容，请检查套餐是否有效");
    let decoded;
    let lines =
        if raw.contains("://") || raw.starts_with(['<', '{', '[']) || raw.contains("proxies:") {
            raw
        } else {
            let flat: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
            decoded = crate::protocol::decode64(&flat)
                .context("订阅内容无法解码。请确认链接有效，选择 Base64 或逐行分享链接")?;
            decoded.trim_start_matches('\u{feff}').trim()
        };
    if lines.starts_with('<') {
        bail!("订阅返回网页，请检查登录状态、订阅地址或网站验证")
    }
    if lines.starts_with(['{', '[']) {
        bail!("订阅返回 JSON，请检查套餐或选择通用分享链接格式")
    }
    if lines
        .lines()
        .any(|l| l.trim_start().starts_with("proxies:"))
    {
        bail!("当前是 Clash YAML，请在服务商页面选择通用或 v2rayN 订阅")
    }
    let mut nodes = vec![];
    let mut reasons = std::collections::BTreeMap::<&'static str, usize>::new();
    let mut tls_flags = 0;
    for line in lines
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
    {
        let (scheme, raw) = line.split_once("://").unwrap_or(("", ""));
        let scheme = scheme.to_ascii_lowercase();
        let n = match scheme.as_str() {
            "trojan" | "ss" | "vmess" => crate::protocol::link(&scheme, raw, nodes.len()),
            "vless" => parse_link(line, nodes.len()).ok_or("VLESS 参数无效或传输不支持"),
            "hy2" | "hysteria2" => parse_link(line, nodes.len()).ok_or("Hysteria2 参数无效"),
            "ssr" => Err("不支持 SSR"),
            "tuic" => Err("不支持 TUIC"),
            "anytls" => Err("不支持 AnyTLS"),
            "hysteria" => Err("不支持 Hysteria 1"),
            "" => Err("格式不正确"),
            _ => Err("其他未支持的协议"),
        };
        match n {
            Ok(n) => {
                if matches!(
                    scheme.as_str(),
                    "trojan" | "vmess" | "vless" | "hysteria2" | "hy2"
                ) && raw.split_once('?').is_some_and(|(_, q)| {
                    url::form_urlencoded::parse(q.split('#').next().unwrap_or("").as_bytes()).any(
                        |(k, v)| {
                            matches!(
                                k.to_ascii_lowercase().as_str(),
                                "allowinsecure" | "insecure" | "skip-cert-verify"
                            ) && matches!(v.as_ref(), "1" | "true")
                        },
                    )
                }) {
                    tls_flags += 1;
                }
                nodes.push(n);
            }
            Err(reason) => *reasons.entry(reason).or_default() += 1,
        }
        ensure!(
            nodes.len() <= 512,
            "识别到超过 512 条节点，请在订阅端分组后重试"
        );
    }
    let skipped = reasons.values().sum();
    let mut counts: Vec<_> = reasons.into_iter().collect();
    counts.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let mut notice = counts
        .iter()
        .take(3)
        .map(|(k, n)| format!("{k} × {n}"))
        .collect::<Vec<_>>()
        .join("，");
    if counts.len() > 3 {
        notice.push_str(" 等")
    }
    if nodes.is_empty() {
        if notice.is_empty() {
            bail!("订阅中没有节点，请检查订阅地址和套餐状态")
        }
        bail!("没有可导入节点（跳过 {skipped} 条）。{notice}。请检查链接格式或选择其他订阅类型")
    }
    ensure!(
        nodes.iter().any(|n| !n.info.note),
        "订阅只有流量或到期提示，请检查套餐是否有效"
    );
    if skipped > 0 {
        notice = format!("已跳过 {skipped} 条：{notice}")
    }
    if tls_flags > 0 {
        if !notice.is_empty() {
            notice.push_str(" · ")
        }
        notice.push_str(&format!("{tls_flags} 条请求跳过证书校验，已保留校验"));
    }
    Ok(Feed {
        nodes,
        skipped,
        notice,
    })
}
pub fn check_url(raw: &str) -> Result<Url> {
    ensure!(!raw.trim().is_empty(), "请填写 HTTPS 订阅链接");
    ensure!(
        !raw.chars().any(char::is_whitespace),
        "订阅链接中包含空格或换行，请只粘贴一条完整链接"
    );
    let url = Url::parse(raw).map_err(|_| anyhow::anyhow!("订阅链接格式错误"))?;
    ensure!(
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "请使用不含用户名和密码的 HTTPS 订阅链接"
    );
    Ok(url)
}
pub async fn update(group: &mut Group, proxy: Option<u16>) -> Result<()> {
    download(group, proxy, "socks5h").await
}
pub async fn first(group: &mut Group, direct: bool) -> Result<()> {
    download(
        group,
        if direct {
            None
        } else {
            platform::local_proxy()
        },
        "http",
    )
    .await
}
async fn download(group: &mut Group, proxy: Option<u16>, scheme: &str) -> Result<()> {
    let url = check_url(&group.url)?;
    let mut b = reqwest::Client::builder()
        .no_proxy()
        .referer(false)
        .timeout(Duration::from_secs(22))
        .redirect(reqwest::redirect::Policy::custom(|a| {
            if a.previous().len() < 4 && a.url().scheme() == "https" {
                a.follow()
            } else {
                a.stop()
            }
        }));
    if let Some(p) = proxy {
        b = b.proxy(reqwest::Proxy::all(format!("{scheme}://127.0.0.1:{p}"))?);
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
        let status = res.status().as_u16();
        let advice = match status {
            401 | 403 => "访问被拒绝，请核对订阅凭据、套餐或更新方式",
            404 | 410 => "链接不存在或已失效，请重新获取订阅链接",
            429 => "请求过于频繁，请稍后再试",
            500..=599 => "订阅服务异常，请稍后再试",
            300..=399 => "重定向过多或目标非 HTTPS，请检查订阅链接",
            _ => "请检查订阅链接和套餐状态",
        };
        bail!("订阅源返回 HTTP {status}，{advice}")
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
    let Feed {
        nodes,
        skipped,
        notice,
    } = parse(std::str::from_utf8(&bytes).context("订阅编码无效")?)?;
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
    group.notice = notice;
    group.updated = now();
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn combined_groups_keep_source_and_local_selection() -> Result<()> {
        let group = |name: &str| {
            Group {
            name:name.into(),url:String::new(),agent:String::new(),
            nodes:parse(&format!("trojan://demo@{name}.example.org:443#A\ntrojan://demo@{name}.example.org:444#B\ntrojan://demo@{name}.example.org:445#剩余流量")).unwrap().nodes,
            selected:1,skipped:1,notice:String::new(),updated:0,interval:0
        }
        };
        let mut s = Store {
            origin: PathBuf::new(),
            groups: vec![group("a"), group("b"), group("c")],
            group: 2,
            enabled: vec![],
            plans: vec![],
            plan: 0,
            dns: V::Null,
            auto: false,
            smart: false,
            codex: false,
            stall: 10,
            bypass: String::new(),
            port: 10808,
            inbound: V::Null,
        };
        let mut legacy = serde_json::to_value(&s)?;
        legacy.as_object_mut().unwrap().remove("enabled");
        s = serde_json::from_value(legacy)?;
        assert_eq!(s.catalog().nodes.len(), 3);
        assert_eq!(s.selected_id(), 1);
        s.set_groups(vec![2, 0, 2])?;
        assert_eq!(s.enabled, vec![0, 2]);
        let cat = s.catalog();
        assert_eq!((cat.nodes.len(), cat.skipped), (6, 2));
        assert_eq!(s.selected_id(), 4);
        assert_eq!(s.view()["selected"], 4);
        assert_eq!(cat.nodes.iter().filter(|n| n.info.active).count(), 1);
        for (id, node) in cat.nodes.iter().enumerate() {
            assert_eq!(node.info.id, id);
            assert_eq!(node.outbound["tag"], format!("out-{id}"));
        }
        assert!(s.set_groups(vec![]).is_err() && s.set_groups(vec![8]).is_err());
        assert!(s.select_node(2).is_err() && s.select_node(6).is_err());
        assert!(s.remove_group(0).is_err());
        s.select_node(0)?;
        assert_eq!((s.group, s.current().selected), (0, 0));
        assert_eq!(s.catalog().key, cat.key);
        s.select_node(4)?;
        s.remove_group(1)?;
        assert_eq!((s.group, s.source(4)), (1, Some((1, 1))));
        s.groups[0].nodes.pop();
        assert_eq!(s.selected_id(), 3);
        assert!(s.catalog().nodes[3].info.active);
        let mut saved: Store = serde_json::from_slice(&serde_json::to_vec(&s)?)?;
        assert_eq!(saved.view()["enabled"], json!([0, 1]));
        saved.set_groups(vec![0])?;
        assert_eq!((saved.selected_id(), saved.catalog().nodes.len()), (0, 2));
        Ok(())
    }
    #[test]
    fn mixed_subscription() {
        let vm = json!({"ps":"demo","add":"example.org","port":"443","id":"11111111-1111-1111-1111-111111111111","scy":"auto","aid":0,"net":"ws","tls":"tls","path":"/ws","host":"ws.example.org"});
        let body = format!("trojan://test%40demo%3Axyz@example.org:8443?peer=example.com&sni=t.example.org&allowInsecure=1&alpn=h2,http%2F1.1#Test%20TLS\nss://{}@[::1]:7890/#demo\nvmess://{}\nssr://omitted\ntuic://omitted",URL_SAFE_NO_PAD.encode("aes-128-gcm:demo:pw"),STANDARD.encode(vm.to_string()));
        for input in [
            body.clone(),
            STANDARD.encode(&body),
            URL_SAFE_NO_PAD.encode(&body),
        ] {
            let Feed {
                nodes,
                skipped,
                notice,
            } = parse(&input).unwrap();
            assert_eq!((nodes.len(), skipped), (3, 2));
            assert!(
                notice.contains("SSR") && notice.contains("TUIC") && notice.contains("保留校验")
            );
            let t = &nodes[0].outbound;
            assert_eq!(nodes[0].info.name, "Test TLS");
            assert_eq!(t["settings"]["servers"][0]["password"], "test@demo:xyz");
            assert_eq!(t["streamSettings"]["security"], "tls");
            let tls = &t["streamSettings"]["tlsSettings"];
            assert_eq!(tls["serverName"], "t.example.org");
            assert_eq!(tls["allowInsecure"], false);
            assert_eq!(tls["alpn"], json!(["h2", "http/1.1"]));
            let ss = &nodes[1].outbound["settings"]["servers"][0];
            assert_eq!(ss["address"], "::1");
            assert_eq!(ss["password"], "demo:pw");
            let vm = &nodes[2].outbound;
            assert_eq!(vm["tag"], "out-2");
            assert_eq!(vm["settings"]["vnext"][0]["port"], 443);
            assert_eq!(vm["streamSettings"]["wsSettings"]["path"], "/ws");
            assert_eq!(
                vm["streamSettings"]["tlsSettings"]["serverName"],
                "ws.example.org"
            );
        }
    }
    #[test]
    fn ss_formats_and_vmess_uri() {
        for ss in [
            STANDARD.encode("aes-256-gcm:a@b:c@example.org:8080"),
            format!("{}@example.org:8080", STANDARD.encode("aes-256-gcm:a@b:c")),
            "aes-256-gcm:a%40b%3Ac@example.org:8080".into(),
        ] {
            let feed = parse(&format!("ss://{ss}#demo")).unwrap();
            assert_eq!(
                feed.nodes[0].outbound["settings"]["servers"][0]["password"],
                "a@b:c"
            );
        }
        let key = STANDARD.encode([1; 16]);
        let feed=parse(&format!("ss://2022-blake3-aes-128-gcm:{key}@example.org:8080\nvmess://11111111-1111-1111-1111-111111111111@example.org:443?type=grpc&security=tls&serviceName=demo&mode=multi")).unwrap();
        assert_eq!(
            feed.nodes[0].outbound["settings"]["servers"][0]["method"],
            "2022-blake3-aes-128-gcm"
        );
        let grpc = &feed.nodes[1].outbound["streamSettings"]["grpcSettings"];
        assert_eq!(grpc["serviceName"], "demo");
        assert_eq!(grpc["multiMode"], true);
    }
    #[test]
    fn subscription_faults_keep_credentials_private() {
        for (body, hint) in [
            ("<html>private-example</html>", "网页"),
            ("proxies:\n - private-example", "YAML"),
            ("{\"message\":\"private-example\"}", "JSON"),
            ("garbage:private-example", "解码"),
            (
                "ss://aes-128-gcm:private-example@example.org:80?plugin=x",
                "外部插件",
            ),
            (
                "ss://2022-blake3-aes-128-gcm:private-example@example.org:80",
                "密钥",
            ),
            ("vmess://private-example", "VMess"),
            (
                "trojan://private-example@example.org:443?type=unknown",
                "传输",
            ),
            ("trojan://private-example@example.org:443#剩余流量", "套餐"),
            ("tuic://private-example\ntuic://private-example", "TUIC × 2"),
        ] {
            let msg = parse(body).err().unwrap().to_string();
            assert!(msg.contains(hint), "{msg}");
            assert!(!msg.contains("private-example") && !msg.contains("example.org"));
        }
    }
    #[test]
    fn links() {
        let input="hy2://secret@example.org:443?mport=3000-4000#SG\nvless://11111111-1111-1111-1111-111111111111@example.org:443?security=tls&type=ws&path=%2Ftest#US\nbad";
        for s in [
            input.to_string(),
            STANDARD.encode(input),
            URL_SAFE_NO_PAD.encode(input),
        ] {
            let Feed {
                nodes: v,
                skipped: n,
                ..
            } = parse(&s).unwrap();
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
