//! Subscription links and v2rayN rows share one validated Xray outbound builder.
//! Errors use constant strings only. Raw links, server names and credentials stay private.
use crate::catalog::{self, Info, Node};
use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
    Engine,
};
use serde_json::{json, Value as V};
use url::Url;

pub type Parsed<T> = Result<T, &'static str>;
const BAD_HOST: &str = "地址或端口无效";
const BAD_VM: &str = "VMess 链接格式或 UUID 无效";
const BAD_SS: &str = "Shadowsocks 地址或密钥无效";
const BAD_TJ: &str = "Trojan 缺少密码或地址";
pub fn decode64(s: &str) -> Option<String> {
    [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD]
        .iter()
        .find_map(|e| e.decode(s).ok())
        .and_then(|v| String::from_utf8(v).ok())
}
pub fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}
fn decode(s: &str) -> Parsed<String> {
    percent_encoding::percent_decode_str(s)
        .decode_utf8()
        .map(|x| x.into_owned())
        .map_err(|_| "链接字符编码无效")
}
fn text(v: &V) -> String {
    match v {
        V::String(s) => s.trim().to_owned(),
        V::Number(n) => n.to_string(),
        _ => String::new(),
    }
}
fn host(u: &Url) -> Parsed<String> {
    Ok(u.host_str()
        .ok_or(BAD_HOST)?
        .trim_matches(['[', ']'])
        .to_owned())
}

#[derive(Default)]
struct Profile {
    title: String,
    address: String,
    port: u16,
    secret: String,
    cipher: String,
    net: String,
    tls: String,
    sni: String,
    fp: String,
    alpn: String,
    host: String,
    path: String,
    header: String,
    insecure: bool,
    mode: String,
}

impl Profile {
    fn stream(&self, trojan: bool) -> Parsed<V> {
        let net = match self.net.to_ascii_lowercase().as_str() {
            "" | "tcp" | "raw" => "tcp",
            "ws" => "ws",
            "grpc" => "grpc",
            "httpupgrade" => "httpupgrade",
            _ => return Err("不支持的传输方式"),
        };
        let security = match self.tls.to_ascii_lowercase().as_str() {
            "" if trojan => "tls",
            "" | "none" => "none",
            "tls" => "tls",
            _ => return Err("不支持的传输安全选项"),
        };
        if [
            self.host.as_str(),
            &self.path,
            &self.sni,
            &self.fp,
            &self.alpn,
        ]
        .iter()
        .any(|s| s.chars().any(char::is_control))
        {
            return Err("传输参数无效");
        }
        let mut stream = json!({"network":net,"security":security});
        if security == "tls" {
            let sni = if !self.sni.is_empty() {
                &self.sni
            } else if !self.host.is_empty() && net != "grpc" {
                &self.host
            } else {
                &self.address
            };
            let mut t = json!({"serverName":sni,"allowInsecure":self.insecure});
            if !self.fp.is_empty() {
                t["fingerprint"] = json!(self.fp)
            }
            let alpn: Vec<_> = self
                .alpn
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if !alpn.is_empty() {
                t["alpn"] = json!(alpn)
            }
            stream["tlsSettings"] = t;
        }
        match net {
            "ws" | "httpupgrade" => {
                let key = if net == "ws" {
                    "wsSettings"
                } else {
                    "httpupgradeSettings"
                };
                stream[key] = json!({"host":self.host,"path":self.path});
            }
            "grpc" => {
                stream["grpcSettings"] = json!({"serviceName":self.path,"authority":self.host,
                "multiMode":self.mode=="multi"||self.header=="multi"})
            }
            _ => match self.header.as_str() {
                "http" => {
                    let mut req = json!({});
                    if !self.host.is_empty() {
                        req["headers"] = json!({"Host":self.host.split(',').collect::<Vec<_>>()})
                    }
                    if !self.path.is_empty() {
                        req["path"] = json!(self.path.split(',').collect::<Vec<_>>())
                    }
                    stream["tcpSettings"] = json!({"header":{"type":"http","request":req}});
                }
                "" | "none" => (),
                _ => return Err("不支持的 TCP 伪装"),
            },
        }
        Ok(stream)
    }
    fn finish(self, kind: &'static str, id: usize) -> Parsed<Node> {
        if self.address.is_empty()
            || self.port == 0
            || self.address.contains(['/', '\\', '@', '#', '?'])
            || self
                .address
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(BAD_HOST);
        }
        if self.secret.is_empty() || self.secret.chars().any(char::is_control) {
            return Err("节点缺少有效凭据");
        }
        let mut server = json!({"address":self.address,"port":self.port});
        let mut out = match kind {
            "Trojan" => {
                server["password"] = json!(self.secret);
                json!({"protocol":"trojan","settings":{"servers":[server]},"streamSettings":self.stream(true)?})
            }
            "VMess" => {
                if !uuid(&self.secret) {
                    return Err(BAD_VM);
                }
                let cipher = self.cipher.to_ascii_lowercase();
                let cipher = match cipher.as_str() {
                    "" => "auto",
                    "auto" | "aes-128-gcm" | "chacha20-poly1305" | "none" | "zero" => {
                        cipher.as_str()
                    }
                    _ => return Err("VMess 加密方式不支持"),
                };
                server["users"] = json!([{"id":self.secret,"security":cipher}]);
                json!({"protocol":"vmess","settings":{"vnext":[server]},"streamSettings":self.stream(false)?})
            }
            "SS" => {
                let method = self.cipher.to_ascii_lowercase();
                let keysize = match method.as_str() {
                    "aes-128-gcm"
                    | "aes-256-gcm"
                    | "chacha20-ietf-poly1305"
                    | "chacha20-poly1305"
                    | "xchacha20-ietf-poly1305"
                    | "xchacha20-poly1305" => 0,
                    "2022-blake3-aes-128-gcm" => 16,
                    "2022-blake3-aes-256-gcm" | "2022-blake3-chacha20-poly1305" => 32,
                    _ => return Err("Shadowsocks 加密方式不支持"),
                };
                if keysize != 0
                    && self
                        .secret
                        .split(':')
                        .any(|s| STANDARD.decode(s).map_or(true, |b| b.len() != keysize))
                {
                    return Err("Shadowsocks 2022 密钥长度或编码无效");
                }
                server["method"] = json!(method);
                server["password"] = json!(self.secret);
                json!({"protocol":"shadowsocks","settings":{"servers":[server]}})
            }
            _ => return Err("未知协议"),
        };
        out["tag"] = json!(format!("out-{id}"));
        let name = catalog::label(&self.title, id, &self.secret);
        let note = catalog::is_note(&name);
        Ok(Node {
            info: Info {
                id,
                name,
                kind: kind.into(),
                note,
                active: false,
            },
            outbound: out,
        })
    }
}

pub fn from_db(ty: i64, id: usize, port: u16, s: impl Fn(&str) -> String) -> Parsed<Node> {
    let kind = match ty {
        1 => "VMess",
        3 => "SS",
        6 => "Trojan",
        _ => return Err("未知协议"),
    };
    if ty == 1 && !matches!(s("AlterId").as_str(), "" | "0") {
        return Err("VMess 仅支持 AEAD（alterId 为 0）");
    }
    let p = Profile {
        title: s("Remarks"),
        address: s("Address").trim_matches(['[', ']']).to_owned(),
        port,
        secret: s("Id"),
        cipher: s("Security"),
        net: s("Network"),
        tls: s("StreamSecurity"),
        sni: s("Sni"),
        fp: s("Fingerprint"),
        alpn: s("Alpn"),
        host: s("RequestHost"),
        path: s("Path"),
        header: s("HeaderType"),
        insecure: s("AllowInsecure").eq_ignore_ascii_case("true"),
        ..Default::default()
    };
    if kind == "SS"
        && (!matches!(p.net.as_str(), "" | "tcp" | "raw") || !matches!(p.tls.as_str(), "" | "none"))
    {
        return Err("Shadowsocks 传输方式不支持");
    }
    p.finish(kind, id)
}

fn ss(raw: &str, id: usize) -> Parsed<Node> {
    let (body, fragment) = raw.split_once('#').unwrap_or((raw, ""));
    let (base, query) = body.split_once('?').unwrap_or((body, ""));
    if url::form_urlencoded::parse(query.as_bytes()).any(|(k, v)| k == "plugin" && !v.is_empty()) {
        return Err("不支持 Shadowsocks 外部插件");
    }
    // SIP002: split the authority before Base64 decoding so '+' and '/' survive.
    let (credentials, server) = if let Some((part, server)) = base.rsplit_once('@') {
        let user = decode(part)?;
        let pair = if user.contains(':') {
            user
        } else {
            decode64(&user).ok_or(BAD_SS)?
        };
        (pair, server.to_owned())
    } else {
        let decoded = decode64(&decode(base)?).ok_or(BAD_SS)?;
        let (part, server) = decoded.rsplit_once('@').ok_or(BAD_SS)?;
        (part.to_owned(), server.to_owned())
    };
    let (method, key) = credentials.split_once(':').ok_or(BAD_SS)?;
    let u = Url::parse(&format!("ss://{server}")).map_err(|_| BAD_SS)?;
    if !u.username().is_empty() || !matches!(u.path(), "" | "/") {
        return Err(BAD_SS);
    }
    Profile {
        title: decode(fragment)?,
        address: host(&u)?,
        port: u.port().ok_or(BAD_SS)?,
        secret: key.to_owned(),
        cipher: method.to_owned(),
        ..Default::default()
    }
    .finish("SS", id)
}

fn vmess(raw: &str, id: usize) -> Parsed<Node> {
    let (base, fragment) = raw.split_once('#').unwrap_or((raw, ""));
    let data = decode64(&decode(base)?).ok_or(BAD_VM)?;
    let v: V = serde_json::from_str(&data).map_err(|_| BAD_VM)?;
    let s = |key: &str| text(&v[key]);
    if !matches!(s("aid").as_str(), "" | "0") {
        return Err("VMess 仅支持 AEAD（alterId 为 0）");
    }
    Profile {
        title: if fragment.is_empty() {
            s("ps")
        } else {
            decode(fragment)?
        },
        address: s("add").trim_matches(['[', ']']).to_string(),
        port: s("port").parse().map_err(|_| BAD_HOST)?,
        secret: s("id"),
        cipher: s("scy"),
        net: s("net"),
        header: s("type"),
        host: s("host"),
        path: s("path"),
        tls: s("tls"),
        sni: s("sni"),
        alpn: s("alpn"),
        fp: s("fp"),
        ..Default::default()
    }
    .finish("VMess", id)
}

pub fn link(scheme: &str, raw: &str, id: usize) -> Parsed<Node> {
    if scheme == "ss" {
        return ss(raw, id);
    }
    if scheme == "vmess" && !raw.split('#').next().unwrap_or_default().contains('@') {
        return vmess(raw, id);
    }
    let u = Url::parse(&format!("{scheme}://{raw}")).map_err(|_| BAD_HOST)?;
    let q = u
        .query_pairs()
        .into_owned()
        .collect::<std::collections::HashMap<_, _>>();
    let get = |key: &str| q.get(key).cloned().unwrap_or_default();
    let first = |keys: &[&str]| {
        keys.iter()
            .map(|k| get(k))
            .find(|v| !v.is_empty())
            .unwrap_or_default()
    };
    let mut secret = decode(u.username())?;
    if let Some(rest) = u.password() {
        secret.push(':');
        secret.push_str(&decode(rest)?)
    }
    if scheme == "trojan" && secret.is_empty() {
        return Err(BAD_TJ);
    }
    let net = get("type");
    let grpc = net == "grpc";
    Profile {
        title: decode(u.fragment().unwrap_or(""))?,
        address: host(&u)?,
        port: u.port().unwrap_or(443),
        secret,
        cipher: first(&["encryption", "scy"]),
        tls: get("security"),
        net,
        sni: first(&["sni", "peer"]),
        alpn: get("alpn"),
        fp: get("fp"),
        mode: get("mode"),
        header: get("headerType"),
        host: if grpc {
            first(&["authority", "host"])
        } else {
            get("host")
        },
        path: if grpc {
            first(&["serviceName", "path"])
        } else {
            get("path")
        },
        // A remote subscription must not silently turn off certificate verification.
        insecure: false,
    }
    .finish(
        if scheme == "trojan" {
            "Trojan"
        } else {
            "VMess"
        },
        id,
    )
}
