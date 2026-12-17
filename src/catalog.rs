use anyhow::{bail, ensure, Context, Result};
use rusqlite::{Connection, OpenFlags, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as V};
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

pub const HIDDEN: u32 = 0x08000000;
#[derive(Clone)]
pub struct Catalog {
    pub root: PathBuf,
    pub nodes: Vec<Node>,
    pub skipped: usize,
    pub key: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Node {
    pub info: Info,
    pub outbound: V,
}
#[derive(Serialize, Clone, Deserialize)]
pub struct Info {
    pub id: usize,
    pub name: String,
    pub kind: String,
    pub active: bool,
    pub note: bool,
}
impl Node {
    pub fn xray_server_key(&self) -> &'static str {
        if self.outbound["settings"]["servers"].is_array() {
            "servers"
        } else {
            "vnext"
        }
    }
    pub fn hy(&self) -> bool {
        self.info.kind == "HY2"
    }
}
impl Catalog {
    pub fn overview(&self) -> V {
        json!({"items":self.nodes.iter().map(|v|&v.info).collect::<Vec<_>>(),"skipped":self.skipped,"key":self.key})
    }
    pub fn read(dir: Option<&Path>) -> Result<Self> {
        let root = match dir {
            Some(dir) => dir.to_path_buf(),
            None => locate()?,
        };
        let gui = root.join("guiConfigs");
        let txt =
            std::fs::read_to_string(gui.join("guiNConfig.json")).context("无法读取 v2rayN 配置")?;
        let cfg: V = serde_json::from_str(txt.trim_start_matches('\u{feff}'))
            .context("v2rayN 配置格式无效")?;
        let group = cfg["SubIndexId"].as_str().unwrap_or("");
        Self::group(&root, &cfg, group)
    }
    pub fn group(path: &Path, cfg: &V, group: &str) -> Result<Self> {
        let root = path.to_path_buf();
        let gui = path.join("guiConfigs");
        let current = cfg["IndexId"].as_str().unwrap_or("");
        let conn = Connection::open_with_flags(
            gui.join("guiNDB.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .context("无法只读打开 guiNDB.db")?;
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        let mut query = conn.prepare(
            "SELECT p.* FROM ProfileItem p LEFT JOIN ProfileExItem e ON p.IndexId=e.IndexId
         WHERE (?1='' OR p.Subid=?1) ORDER BY e.Sort, p.rowid",
        )?;
        let mut rows = query.query([group])?;
        let mut nodes = vec![];
        let mut skipped = 0;
        let mut hash = DefaultHasher::new();
        while let Some(row) = rows.next()? {
            let s = |key: &str| field(row, key);
            let ty: i64 = row.get("ConfigType")?;
            let port: i64 = row.get("Port")?;
            if matches!(ty, 1 | 3 | 6) {
                match u16::try_from(port)
                    .ok()
                    .and_then(|p| crate::protocol::from_db(ty, nodes.len(), p, s).ok())
                {
                    Some(mut n) => {
                        n.info.active = s("IndexId") == current;
                        s("IndexId").hash(&mut hash);
                        n.info.name.hash(&mut hash);
                        n.outbound.to_string().hash(&mut hash);
                        nodes.push(n);
                    }
                    None => skipped += 1,
                }
                continue;
            }
            let net = s("Network");
            let sec = s("StreamSecurity");
            let kind = match (ty, net.as_str(), sec.as_str()) {
                (5, "tcp" | "raw" | "", "reality") => "REALITY",
                (5, "ws", "tls") => "WS",
                (7, _, _) => "HY2",
                _ => {
                    skipped += 1;
                    continue;
                }
            };
            let addr = s("Address");
            let auth = s("Id");
            if !(1..=65535).contains(&port) || auth.trim().is_empty() || addr.is_empty() {
                skipped += 1;
                continue;
            }
            let id = nodes.len();
            let name = label(&s("Remarks"), id, &auth);
            let note = is_note(&name);
            let info = Info {
                id,
                name,
                kind: kind.to_string(),
                active: s("IndexId") == current,
                note,
            };
            let insecure = s("AllowInsecure").eq_ignore_ascii_case("true");
            let mut sni = s("Sni");
            if sni.is_empty() {
                sni = if s("RequestHost").is_empty() {
                    addr.clone()
                } else {
                    s("RequestHost")
                };
            }
            let alpn = split(&s("Alpn"));
            let mut fp = s("Fingerprint");
            let tag = format!("out-{id}");
            let outbound = if kind == "HY2" {
                let mut out = json!({"type":"hysteria2","tag":tag,"server":addr,"password":auth,
                    "tls":{"enabled":true,"server_name":sni,"insecure":insecure}});
                let h = &cfg["HysteriaItem"];
                for (src, dst) in [("UpMbps", "up_mbps"), ("DownMbps", "down_mbps")] {
                    if h[src].as_u64().unwrap_or(0) > 0 {
                        out[dst] = h[src].clone()
                    }
                }
                if !alpn.is_empty() {
                    out["tls"]["alpn"] = json!(alpn)
                }
                let ports = split(&s("Ports").replace('-', ":"));
                if ports.is_empty() {
                    out["server_port"] = json!(port)
                } else {
                    out["server_ports"] = json!(ports);
                    let hop = h["HopInterval"].as_u64().unwrap_or(0);
                    if hop > 0 {
                        out["hop_interval"] = json!(format!("{hop}s"))
                    }
                }
                if !s("Path").is_empty() {
                    out["obfs"] = json!({"type":"salamander","password":s("Path")})
                }
                out
            } else {
                let mut stream = json!({"network":if kind=="WS"{"ws"}else{"tcp"},"security":sec});
                if kind == "REALITY" {
                    if fp.is_empty() {
                        fp = "chrome".into()
                    }
                    stream["realitySettings"] = json!({"serverName":sni,"fingerprint":fp,"publicKey":s("PublicKey"),"shortId":s("ShortId"),"spiderX":s("SpiderX")});
                } else {
                    stream["tlsSettings"] = json!({"serverName":sni,"allowInsecure":insecure});
                    if !fp.is_empty() {
                        stream["tlsSettings"]["fingerprint"] = json!(fp)
                    }
                    if !alpn.is_empty() {
                        stream["tlsSettings"]["alpn"] = json!(alpn)
                    }
                    stream["wsSettings"] = json!({"path":s("Path"),"host":s("RequestHost")});
                }
                json!({"protocol":"vless","tag":tag,"settings":{"vnext":[{"address":addr,"port":port,
                    "users":[{"id":auth,"encryption":"none","flow":s("Flow")}]}]},"streamSettings":stream})
            };
            s("IndexId").hash(&mut hash);
            info.name.hash(&mut hash);
            outbound.to_string().hash(&mut hash);
            nodes.push(Node { info, outbound });
        }
        ensure!(
            !nodes.is_empty(),
            "当前分组没有兼容的节点，请在 v2rayN 选择订阅分组。"
        );
        ensure!(
            nodes.len() <= 512,
            "当前分组超过 512 条，请先在 v2rayN 选择较小的分组。"
        );
        Ok(Self {
            root,
            nodes,
            skipped,
            key: format!("{:016x}", hash.finish()),
        })
    }
}
fn field(row: &Row<'_>, key: &str) -> String {
    row.get::<_, Option<String>>(key)
        .ok()
        .flatten()
        .unwrap_or_default()
        .trim()
        .to_string()
}
fn split(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_string)
        .collect()
}
pub fn is_note(name: &str) -> bool {
    [
        "剩余流量",
        "套餐到期",
        "到期时间",
        "距离下次重置",
        "流量重置",
        "下次重置",
    ]
    .iter()
    .any(|t| name.starts_with(t))
}
pub fn label(s: &str, id: usize, auth: &str) -> String {
    if s.is_empty()
        || s.contains("://")
        || s.contains('@')
        || s.contains(auth)
        || s.split_whitespace().any(|p| p.is_ascii() && p.len() > 30)
    {
        return format!("节点 {:02}", id + 1);
    }
    s.chars().filter(|c| !c.is_control()).take(100).collect()
}
pub fn locate() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("PULSEBENCH_V2RAYN") {
        return Ok(dir.into());
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join("guiConfigs/guiNDB.db").exists() {
                return Ok(dir.into());
            }
        }
    }
    let ps = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let res=Command::new(ps).creation_flags(HIDDEN).args(["-NoProfile","-NonInteractive","-Command",
        "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); (Get-Process -Name v2rayN -ErrorAction SilentlyContinue | Select-Object -First 1).Path"]).output()?;
    let s = String::from_utf8_lossy(&res.stdout);
    if let Some(dir) = Path::new(s.trim()).parent() {
        if dir.join("guiConfigs/guiNDB.db").exists() {
            return Ok(dir.to_path_buf());
        }
    }
    bail!("未找到 v2rayN。请先打开 v2rayN 再刷新，或使用 --root 指定目录。")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scrub_names() {
        assert_eq!(label("vless://foo@host", 0, "foo"), "节点 01");
        assert_eq!(label("新加坡", 1, "abc"), "新加坡");
    }
    #[test]
    fn new_protocols_from_v2rayn() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "pd-fixture-{}-{}",
            std::process::id(),
            crate::store::now()
        ));
        std::fs::create_dir(&dir)?;
        let gui = dir.join("guiConfigs");
        std::fs::create_dir(&gui)?;
        let db = Connection::open(gui.join("guiNDB.db"))?;
        db.execute_batch("CREATE TABLE ProfileItem(IndexId TEXT, Subid TEXT, ConfigType INTEGER, Port INTEGER, Address TEXT, Id TEXT, Security TEXT, Network TEXT,StreamSecurity TEXT,Remarks TEXT);
            CREATE TABLE ProfileExItem(IndexId TEXT, Sort INTEGER);
            INSERT INTO ProfileItem VALUES
            ('n1','g',1,443,'example.org','11111111-1111-1111-1111-111111111111','auto','ws','tls','One'),
            ('n2','g',3,80,'example.org','demo','aes-128-gcm','tcp','','Two'),
            ('n3','g',6,443,'example.org','demo','','tcp','tls','Three'),
            ('n4','g',3,80,'example.org','demo','unsupported','tcp','','Four');")?;
        drop(db);
        let cat = Catalog::group(&dir, &json!({"IndexId":"n2"}), "g");
        std::fs::remove_file(gui.join("guiNDB.db"))?;
        std::fs::remove_dir(gui)?;
        std::fs::remove_dir(dir)?;
        let cat = cat?;
        assert_eq!(cat.skipped, 1);
        assert_eq!(
            cat.nodes
                .iter()
                .map(|n| n.info.kind.as_str())
                .collect::<Vec<_>>(),
            ["VMess", "SS", "Trojan"]
        );
        assert!(cat.nodes[1].info.active);
        Ok(())
    }
    #[test]
    fn ranges() {
        assert_eq!(split(" 35000:45000, , 55"), vec!["35000:45000", "55"]);
    }
}
