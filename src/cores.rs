//! Versioned Windows x64 runtimes. Only activate a complete, verified pair.
use crate::{engine::SendEvent, platform};
use anyhow::{bail, ensure, Context, Result};
use reqwest::{redirect, Client};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
const INDEX: &str = "cores.dpapi";
const XRAY: &str = "XTLS/Xray-core";
const SING: &str = "SagerNet/sing-box";
const PATHS: [&str; 4] = [
    "bin/xray/xray.exe",
    "bin/sing_box/sing-box.exe",
    "bin/geoip.dat",
    "bin/geosite.dat",
];
const LIMIT: u64 = 128 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
struct Asset {
    tag: String,
    size: u64,
    sha256: String,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
struct Pair {
    xray: Asset,
    sing: Asset,
}
#[derive(Serialize, Deserialize)]
struct Installed {
    set: String,
    pair: Pair,
}
fn pinned() -> Pair {
    serde_json::from_str(include_str!("../assets/cores.lock")).expect("core manifest")
}
fn version(tag: &str) -> Option<[u32; 3]> {
    let fields: Vec<_> = tag.strip_prefix('v')?.split('.').collect();
    if fields.len() != 3
        || fields
            .iter()
            .any(|s| s.is_empty() || s.len() > 6 || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some([
        fields[0].parse().ok()?,
        fields[1].parse().ok()?,
        fields[2].parse().ok()?,
    ])
}
fn filename(repo: &str, tag: &str) -> String {
    if repo == XRAY {
        "Xray-windows-64.zip".into()
    } else {
        format!("sing-box-{}-windows-amd64.zip", tag.trim_start_matches('v'))
    }
}
impl Asset {
    fn valid(&self) -> bool {
        version(&self.tag).is_some()
            && (1..=LIMIT).contains(&self.size)
            && self.sha256.len() == 64
            && self.sha256.bytes().all(|c| c.is_ascii_hexdigit())
    }
    fn verify(&self, bytes: &[u8]) -> Result<()> {
        ensure!(
            self.valid()
                && bytes.len() as u64 == self.size
                && format!("{:x}", Sha256::digest(bytes)).eq_ignore_ascii_case(&self.sha256),
            "安装包长度或 SHA-256 校验失败，已拒绝安装"
        );
        Ok(())
    }
}
fn pair_label(p: &Pair) -> String {
    format!("Xray {} · sing-box {}", p.xray.tag, p.sing.tag)
}
fn installed() -> Option<Installed> {
    platform::read::<Installed>(INDEX).ok().filter(|i| {
        !i.set.is_empty()
            && i.set.bytes().all(|v| v.is_ascii_digit())
            && i.pair.xray.valid()
            && i.pair.sing.valid()
    })
}
fn base() -> PathBuf {
    platform::home().join("runtime")
}
pub fn root() -> PathBuf {
    installed()
        .map(|i| base().join("versions").join(i.set))
        .unwrap_or_else(base)
}
pub fn label() -> String {
    installed()
        .map(|i| pair_label(&i.pair))
        .unwrap_or_else(|| "本地内核 · 可在线更新".into())
}
pub fn complete() -> bool {
    let p = root();
    PATHS.iter().all(|n| {
        p.join(n)
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
    })
}
fn safe_host(url: &url::Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && matches!(
            url.host_str(),
            Some(
                "api.github.com"
                    | "github.com"
                    | "release-assets.githubusercontent.com"
                    | "objects.githubusercontent.com"
                    | "raw.githubusercontent.com"
            )
        )
}
fn http(proxy: Option<u16>) -> Result<Client> {
    let mut b = Client::builder()
        .no_proxy()
        .user_agent(concat!("PulseDesk/", env!("CARGO_PKG_VERSION")))
        .referer(false)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(160))
        .redirect(redirect::Policy::custom(|a| {
            if a.previous().len() < 6 && safe_host(a.url()) {
                a.follow()
            } else {
                a.stop()
            }
        }));
    if let Some(p) = proxy {
        b = b.proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{p}"))?);
    }
    Ok(b.build()?)
}
async fn metadata(c: &Client, url: &str) -> Result<Value> {
    let mut r = c
        .get(url)
        .timeout(Duration::from_secs(16))
        .send()
        .await?
        .error_for_status()?;
    let mut data = vec![];
    while let Some(chunk) = r.chunk().await? {
        ensure!(data.len() + chunk.len() <= 2097152, "版本信息过大");
        data.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&data)?)
}
fn parse_latest(repo: &str, v: &Value) -> Option<Asset> {
    if v["draft"] != false || v["prerelease"] != false {
        return None;
    }
    let tag = v["tag_name"].as_str()?;
    version(tag)?;
    let file = filename(repo, tag);
    let item = v["assets"].as_array()?.iter().find(|a| a["name"] == file)?;
    let a = Asset {
        tag: tag.into(),
        size: item["size"].as_u64()?,
        sha256: item["digest"].as_str()?.strip_prefix("sha256:")?.into(),
    };
    a.valid().then_some(a)
}
async fn latest(c: &Client, repo: &str, current: &Asset) -> Option<Asset> {
    let path = format!("https://api.github.com/repos/{repo}/releases/latest");
    if let Ok(v) = metadata(c, &path).await {
        if let Some(a) = parse_latest(repo, &v) {
            return Some(a);
        }
    }
    // Public API rate limits are common on shared exits. A GitHub redirect can
    // confirm an existing version but can never authorize a new binary.
    let url = format!("https://github.com/{repo}/releases/latest");
    let r = c
        .head(url)
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .ok()?;
    if r.status().is_success()
        && r.url().host_str() == Some("github.com")
        && r.url().path() == format!("/{repo}/releases/tag/{}", current.tag)
    {
        return Some(current.clone());
    }
    None
}
fn newer(old: Asset, new: Asset) -> Asset {
    if version(&new.tag) > version(&old.tag) {
        new
    } else {
        old
    }
}
fn notify(emit: &SendEvent, msg: &str) {
    emit(json!({"type":"cores","message":msg}));
}
async fn download(c: &Client, repo: &str, asset: &Asset, emit: &SendEvent) -> Result<Vec<u8>> {
    ensure!(asset.valid(), "内核版本信息无效");
    let name = filename(repo, &asset.tag);
    let local = platform::home().join("downloads").join(&name);
    if local.is_file() && fs::metadata(&local)?.len() == asset.size {
        let mut data = Vec::new();
        fs::File::open(local)?
            .take(asset.size + 1)
            .read_to_end(&mut data)?;
        if asset.verify(&data).is_ok() {
            emit(json!({"type":"cores","part":if repo==XRAY{"xray"}else{"sing"},"percent":100}));
            return Ok(data);
        }
    }
    let url = format!(
        "https://github.com/{repo}/releases/download/{}/{}",
        asset.tag, name
    );
    let mut data = Vec::with_capacity(asset.size as usize);
    let mut progress = 0;
    let mut reason = String::from("连接中断");
    for attempt in 0..4 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
        }
        let mut req = c.get(&url);
        if !data.is_empty() {
            req = req.header("Range", format!("bytes={}-", data.len()));
        }
        let mut response = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                reason = if e.is_timeout() {
                    "请求超时"
                } else if e.is_connect() {
                    "连接或 TLS 验证失败"
                } else {
                    "连接中断或重定向失败"
                }
                .into();
                continue;
            }
        };
        match response.status().as_u16() {
            200 => data.clear(),
            206 if response
                .headers()
                .get("Content-Range")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|s| s.starts_with(&format!("bytes {}-", data.len()))) => {}
            status => {
                reason = format!("HTTP {status}");
                data.clear();
                if matches!(status, 401 | 403 | 404 | 429) {
                    break;
                }
                continue;
            }
        }
        reason = "下载中断或内容不完整".into();
        while let Ok(Some(chunk)) = response.chunk().await {
            ensure!(
                data.len() + chunk.len() <= asset.size as usize,
                "内核文件大小异常"
            );
            data.extend_from_slice(&chunk);
            let pc = data.len() as u64 * 100 / asset.size;
            if pc > progress {
                progress = pc;
                emit(json!({"type":"cores","part":if repo==XRAY{"xray"}else{"sing"},"percent":pc}));
            }
        }
        if data.len() as u64 == asset.size {
            asset.verify(&data)?;
            return Ok(data);
        }
    }
    bail!("无法下载 {name}（{reason}）。请更换节点或下载方式，或将对应版本的 GitHub 官方压缩包放入 %LOCALAPPDATA%\\PulseDesk\\downloads 后重试")
}
fn extract(data: &[u8], out: &Path, files: &[(&str, &str, u64)]) -> Result<()> {
    let mut zip = zip::ZipArchive::new(Cursor::new(data))?;
    for (source, dest, limit) in files {
        let mut entry = zip.by_name(source).context("官方压缩包缺少必要文件")?;
        ensure!(
            entry.is_file() && !entry.is_symlink() && entry.size() > 0 && entry.size() <= *limit,
            "压缩包文件无效"
        );
        let path = out.join(dest);
        fs::create_dir_all(path.parent().unwrap())?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        ensure!(
            io::copy(&mut entry.by_ref().take(limit + 1), &mut file)? == entry.size(),
            "解压长度不符"
        );
        file.sync_all()?;
    }
    Ok(())
}
pub struct Candidate {
    pub path: PathBuf,
    meta: Installed,
    active: bool,
}
impl Drop for Candidate {
    fn drop(&mut self) {
        if !self.active && self.path.parent() == Some(base().join("versions").as_path()) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}
impl Candidate {
    pub fn activate(mut self) -> Result<()> {
        platform::save(INDEX, &self.meta)?;
        self.active = true;
        Ok(())
    }
    async fn check(&self) -> Result<()> {
        use crate::catalog::{Catalog, Info, Node};
        for hy in [false, true] {
            let node = Node {
                info: Info {
                    id: 0,
                    kind: if hy { "HY2" } else { "SS" }.into(),
                    active: true,
                    note: false,
                    name: "test".into(),
                },
                outbound: if hy {
                    json!({"type":"direct","tag":"out-0"})
                } else {
                    json!({"protocol":"freedom","tag":"out-0"})
                },
            };
            let cat = Catalog {
                root: self.path.clone(),
                nodes: vec![node],
                key: String::new(),
                skipped: 0,
            };
            let core = crate::core::Core::start(&cat, &[0], false)
                .await
                .context("内核启动自检失败，已保留原版本")?;
            ensure!(core.alive(), "内核自检未通过");
        }
        Ok(())
    }
}
pub async fn prepare(
    proxy: Option<u16>,
    online: bool,
    emit: SendEvent,
) -> Result<Option<Candidate>> {
    let current = installed();
    let client = http(proxy)?;
    let mut pair = pinned();
    if let Some(old) = &current {
        pair.xray = newer(pair.xray, old.pair.xray.clone());
        pair.sing = newer(pair.sing, old.pair.sing.clone());
    }
    if online {
        notify(&emit, "正在向 Xray 和 sing-box 官方仓库检查稳定版…");
        let (x, s) = tokio::join!(
            latest(&client, XRAY, &pair.xray),
            latest(&client, SING, &pair.sing)
        );
        let confirmed = x.is_some() && s.is_some();
        if let Some(x) = x {
            pair.xray = newer(pair.xray, x)
        }
        if let Some(s) = s {
            pair.sing = newer(pair.sing, s)
        }
        if complete() && current.as_ref().is_some_and(|i| i.pair == pair) {
            ensure!(
                confirmed,
                "GitHub 暂时无法确认最新版本，请稍后重试。现有内核未变"
            );
            return Ok(None);
        }
    }
    notify(&emit, &format!("正在准备 {}", pair_label(&pair)));
    let (x, s) = tokio::try_join!(
        download(&client, XRAY, &pair.xray, &emit),
        download(&client, SING, &pair.sing, &emit)
    )?;
    notify(&emit, "校验通过，正在解压并启动自检…");
    let candidate = tokio::task::spawn_blocking(move || -> Result<Candidate> {
        let set = SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_nanos()
            .to_string();
        let parent = base().join("versions");
        fs::create_dir_all(&parent)?;
        let path = parent.join(&set);
        fs::create_dir(&path)?;
        let out = Candidate {
            path,
            meta: Installed { set, pair },
            active: false,
        };
        extract(
            &x,
            &out.path,
            &[
                ("xray.exe", PATHS[0], LIMIT),
                ("geoip.dat", PATHS[2], LIMIT),
                ("geosite.dat", PATHS[3], LIMIT),
            ],
        )?;
        let entry = format!(
            "sing-box-{}-windows-amd64/sing-box.exe",
            out.meta.pair.sing.tag.trim_start_matches('v')
        );
        extract(&s, &out.path, &[(&entry, PATHS[1], 256 * 1024 * 1024)])?;
        Ok(out)
    })
    .await??;
    candidate.check().await?;
    Ok(Some(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trusted_manifest_and_metadata() {
        let p = pinned();
        assert!(p.xray.valid() && p.sing.valid());
        assert!(!safe_host(
            &url::Url::parse("https://github.com.example.org/download").unwrap()
        ));
        assert!(!safe_host(
            &url::Url::parse("http://github.com/test").unwrap()
        ));
        let mut meta = json!({"draft":false,"prerelease":false,"tag_name":"v9.1.2","assets":[{"name":"sing-box-9.1.2-windows-amd64.zip","size":23,"digest":format!("sha256:{}","0".repeat(64))}]});
        assert!(parse_latest(SING, &meta).is_some());
        meta["prerelease"] = json!(true);
        assert!(parse_latest(SING, &meta).is_none());
        assert!(version("v1.0.2/../../").is_none());
        assert!(version("v1.0.2-beta").is_none());
    }
    #[test]
    fn refuse_corruption() {
        let good = b"test";
        let a = Asset {
            size: 4,
            sha256: format!("{:x}", Sha256::digest(good)),
            tag: "v1.2.3".into(),
        };
        assert!(a.verify(good).is_ok());
        assert!(a.verify(b"oops").is_err());
        assert!(a.verify(b"test extra").is_err());
    }
}
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn clean_install() -> anyhow::Result<()> {
    ensure!(platform::home().ends_with("validation-desk") && !complete());
    let proxy = platform::local_proxy();
    let emit: SendEvent = std::sync::Arc::new(|_| {});
    let new = prepare(proxy, false, emit.clone())
        .await?
        .context("未下载")?;
    ensure!(!complete());
    new.activate()?;
    ensure!(complete());
    println!("clean install passed, local proxy={}", proxy.is_some());
    let old = root();
    let update = prepare(proxy, true, emit).await?;
    if let Some(new) = update {
        new.activate()?
    }
    ensure!(complete() && old.is_dir());
    println!("update check passed");
    Ok(())
}
