//! Endpoint probes and the authenticated, network-only Codex CLI diagnostic.
//! No token handling, no inference requests, no writes to Codex configuration.
use crate::catalog::HIDDEN;
use serde_json::{json, Value as V};
use std::{
    io::Read,
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
    time::sleep,
};

const RESPONSES: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const TTL: Duration = Duration::from_secs(75);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Good,
    Bad,
    Unclear,
    Missing,
}
fn locate() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(p) = std::env::var_os("TEST_CODEX_EXE") {
        return Some(p.into());
    }
    type Installation = Option<(Instant, Option<PathBuf>)>;
    static PATH: OnceLock<Mutex<Installation>> = OnceLock::new();
    let mut cache = PATH.get_or_init(Default::default).lock().ok()?;
    if let Some((at, file)) = cache.as_ref() {
        if file.as_ref().is_some_and(|p| p.is_file()) || at.elapsed() < Duration::from_secs(60) {
            return file.clone();
        }
    }
    let shell = PathBuf::from(std::env::var_os("SystemRoot")?)
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let out=Command::new(shell).args(["-NoProfile","-NonInteractive","-Command",
        "[Console]::OutputEncoding=[Text.Encoding]::UTF8; (Get-AppxPackage -Name OpenAI.Codex | Where-Object PackageFamilyName -eq 'OpenAI.Codex_2p2nqsd0c76g0' | Select-Object -First 1).InstallLocation"])
        .creation_flags(HIDDEN).stdin(Stdio::null()).output().ok()?;
    let root = PathBuf::from(
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .trim_start_matches('\u{feff}'),
    );
    let exe = root.join(r"app\resources\codex.exe");
    let result = (root.is_absolute() && exe.is_file()).then_some(exe);
    *cache = Some((Instant::now(), result.clone()));
    result
}
fn classify(v: &V) -> Verdict {
    let checks = &v["checks"];
    let http = &checks["network.provider_reachability"];
    let ws = &checks["network.websocket_reachability"];
    let d = &ws["details"];
    if !d["endpoint"]
        .as_str()
        .is_some_and(|url| url.starts_with("wss://chatgpt.com/"))
    {
        return Verdict::Unclear;
    }
    if http["details"]
        .to_string()
        .to_lowercase()
        .contains("http 429")
    {
        return Verdict::Unclear;
    }
    if http["status"] == "ok"
        && ws["status"] == "ok"
        && d["handshake result"]
            .as_str()
            .is_some_and(|s| s.starts_with("HTTP 101 "))
    {
        return Verdict::Good;
    }
    let diagnostic = format!(
        "{} {} {} {}",
        d["handshake result"], ws["summary"], http["details"], ws["remediation"]
    )
    .to_lowercase();
    if [
        "http 401",
        "http 403",
        "http 429",
        "http 5",
        "unauthorized",
        "rate limit",
        "quota",
        "sign in",
        "not logged",
        "authentication failed",
    ]
    .iter()
    .any(|k| diagnostic.contains(k))
    {
        return Verdict::Unclear;
    }
    if http["status"] == "fail" || ws["status"] == "warning" || ws["status"] == "fail" {
        Verdict::Bad
    } else {
        Verdict::Unclear
    }
}
struct Owned(Child);
impl Drop for Owned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
async fn full(port: u16) -> Option<Verdict> {
    let Some(exe) = tokio::task::spawn_blocking(locate).await.ok().flatten() else {
        return Some(Verdict::Missing);
    };
    // Count actual loopback connections. Never accept a successful system-proxy fallback.
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.ok()?;
    let proxy = format!("http://{}", listener.local_addr().ok()?);
    let mut cmd = Command::new(exe);
    cmd.args([
        "doctor",
        "--network-only",
        "--json",
        "--disable",
        "respect_system_proxy",
        "--disable",
        "system_proxy_fallback",
    ])
    .creation_flags(HIDDEN)
    .env("NO_PROXY", "localhost,127.0.0.1,::1")
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    for k in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "WS_PROXY",
        "WSS_PROXY",
    ] {
        cmd.env(k, &proxy);
    }
    let mut proc = Owned(cmd.spawn().ok()?);
    let out = proc.0.stdout.take()?;
    let mut reader = tokio::task::spawn_blocking(move || {
        let mut data = Vec::new();
        out.take(1024 * 1024).read_to_end(&mut data).ok()?;
        serde_json::from_slice::<V>(&data).ok()
    });
    let mut relay = JoinSet::new();
    let mut count = 0;
    let deadline = sleep(Duration::from_millis(5000));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _=&mut deadline=>return Some(if count>=2{Verdict::Bad}else{Verdict::Unclear}),
            res=&mut reader=>{
                let v=res.ok().flatten()?;
                return Some(if count>=2{classify(&v)}else{Verdict::Unclear});
            }
            incoming=listener.accept(), if count<12=>{
                let (mut a,_)=incoming.ok()?;
                count+=1;
                relay.spawn(async move {
                    if let Ok(mut b)=TcpStream::connect(("127.0.0.1",port)).await {
                        let _=tokio::io::copy_bidirectional(&mut a,&mut b).await;
                    }
                });
            }
        }
    }
}
pub async fn probe(port: u16, ws: bool) -> Verdict {
    if ws {
        return full(port).await.unwrap_or(Verdict::Unclear);
    }
    let Ok(client) = crate::engine::client(port) else {
        return Verdict::Unclear;
    };
    match client
        .get(RESPONSES)
        .timeout(Duration::from_millis(2300))
        .send()
        .await
    {
        Ok(r) => match r.status().as_u16() {
            200..=299 | 401 | 405 => Verdict::Good,
            403 | 429 | 500..=599 => Verdict::Unclear,
            _ => Verdict::Bad,
        },
        Err(_) => Verdict::Bad,
    }
}
pub struct Watch {
    task: Option<JoinHandle<(bool, Verdict)>>,
    pub fails: u8,
    last_ws: Option<Instant>,
    next: Instant,
    last_forced: Option<Instant>,
    review: bool,
    pub state: &'static str,
    pub connected: bool,
    pub stalled: bool,
}
impl Default for Watch {
    fn default() -> Self {
        Self {
            task: None,
            fails: 0,
            last_ws: None,
            next: Instant::now(),
            last_forced: None,
            review: false,
            state: "checking",
            connected: false,
            stalled: false,
        }
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(job) = self.task.take() {
            job.abort()
        }
    }
}
impl Watch {
    pub fn view(&self) -> V {
        json!({"state":self.state,"connected":self.connected,"stalled":self.stalled})
    }
    pub fn verified(&mut self) {
        self.fails = 0;
        self.last_ws = Some(Instant::now());
        self.next = Instant::now() + Duration::from_secs(5);
        self.state = "ok";
    }
    fn record(&mut self, ws: bool, v: Verdict) {
        let now = Instant::now();
        match v {
            Verdict::Good => {
                if ws {
                    self.verified()
                }
                self.next = now + Duration::from_secs(5);
            }
            Verdict::Bad if !ws => {
                // A lightweight GET is a prompt to verify, never a vote to switch.
                self.state = "recheck";
                self.next = now;
            }
            Verdict::Bad => {
                self.fails = (self.fails + 1).min(2);
                self.state = if self.fails >= 2 { "failed" } else { "recheck" };
                self.next = now + Duration::from_secs(if self.fails == 1 { 0 } else { 5 });
            }
            Verdict::Unclear | Verdict::Missing => {
                self.fails = 0;
                self.state = if v == Verdict::Missing {
                    "missing"
                } else {
                    "uncertain"
                };
                self.next = now + Duration::from_secs(if v == Verdict::Missing { 60 } else { 12 });
            }
        }
    }
    pub async fn step(&mut self, port: u16, hint: bool) -> bool {
        let before = (self.fails, self.state);
        if self.task.as_ref().is_some_and(|t| t.is_finished()) {
            let (ws, v) = self
                .task
                .take()
                .unwrap()
                .await
                .unwrap_or((false, Verdict::Unclear));
            self.record(ws, v);
        }
        self.review |= hint;
        let demand = self.review
            && self
                .last_forced
                .is_none_or(|t| t.elapsed() > Duration::from_secs(5));
        if self.task.is_none() && (demand || Instant::now() >= self.next) {
            let ws = demand
                || self.fails != 0
                || self.state != "ok"
                || self
                    .last_ws
                    .is_none_or(|x| x.elapsed() >= Duration::from_secs(60));
            if ws {
                self.review = false;
                self.last_forced = Some(Instant::now());
            }
            self.task = Some(tokio::spawn(async move { (ws, probe(port, ws).await) }));
        }
        before != (self.fails, self.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_consecutive_full_failures_count() {
        let mut w = Watch::default();
        w.verified();
        w.record(false, Verdict::Bad);
        assert_eq!((w.fails, w.state), (0, "recheck"));
        w.record(true, Verdict::Bad);
        assert_eq!(w.fails, 1);
        w.record(true, Verdict::Good);
        assert_eq!((w.fails, w.state), (0, "ok"));
        w.record(true, Verdict::Bad);
        w.record(true, Verdict::Unclear);
        assert_eq!(w.fails, 0);
        w.record(true, Verdict::Bad);
        w.record(true, Verdict::Bad);
        assert_eq!((w.fails, w.state), (2, "failed"));
    }
    #[test]
    fn authority_and_authentication() {
        let mut v = json!({"checks":{"network.provider_reachability":{"status":"ok"},"network.websocket_reachability":{"status":"ok","details":{"endpoint":"wss://chatgpt.com/backend-api/x","handshake result":"HTTP 101 Switching Protocols"}}}});
        assert_eq!(classify(&v), Verdict::Good);
        v["checks"]["network.websocket_reachability"]["details"]["endpoint"] =
            json!("wss://chatgpt.com.example.invalid/");
        assert_eq!(classify(&v), Verdict::Unclear);
        v["checks"]["network.websocket_reachability"] = json!({"status":"warning","details":{"endpoint":"wss://chatgpt.com/path","handshake result":"HTTP 429"}});
        assert_eq!(classify(&v), Verdict::Unclear);
        for status in ["HTTP 401", "HTTP 403", "HTTP 500", "HTTP 503"] {
            v["checks"]["network.websocket_reachability"]["details"]["handshake result"] =
                json!(status);
            assert_eq!(classify(&v), Verdict::Unclear);
        }
        v["checks"]["network.websocket_reachability"]["details"]["handshake result"] =
            json!("connection refused");
        assert_eq!(classify(&v), Verdict::Bad);
    }
}
