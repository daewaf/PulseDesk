//! Isolated test only. Never replace the Windows proxy or terminate a user's process.
use super::*;
use std::{
    io::Read,
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    sync::atomic::Ordering,
};
use tokio::time::{sleep, timeout};

struct Probe {
    http: bool,
    ws: bool,
    millis: u128,
    count: usize,
}
impl Probe {
    fn pass(&self) -> bool {
        self.http && self.ws
    }
}
fn doctor(port: u16, counter: Arc<std::sync::atomic::AtomicUsize>) -> JoinHandle<Result<Probe>> {
    let before = counter.load(Ordering::Relaxed);
    let start = Instant::now();
    tokio::task::spawn_blocking(move || {
        let cli = std::env::var_os("TEST_CODEX_EXE").context("请指定已安装的 codex.exe")?;
        let proxy = format!("http://127.0.0.1:{port}");
        let mut cmd = Command::new(cli);
        cmd.args([
            "doctor",
            "--network-only",
            "--json",
            "--disable",
            "respect_system_proxy",
            "--disable",
            "system_proxy_fallback",
        ])
        .creation_flags(crate::catalog::HIDDEN)
        .env("NO_PROXY", "localhost,127.0.0.1,::1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "WSS_PROXY",
            "WS_PROXY",
        ] {
            cmd.env(name, &proxy);
        }
        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take().context("pipe")?;
        let reader = std::thread::spawn(move || {
            let mut raw = Vec::new();
            stdout.take(1024 * 1024).read_to_end(&mut raw).map(|_| raw)
        });
        while child.try_wait()?.is_none() {
            if start.elapsed() > Duration::from_secs(40) {
                let _ = child.kill();
                let _ = child.wait();
                bail!("Codex 诊断超出 40 秒")
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let bytes = reader.join().map_err(|_| anyhow::anyhow!("reader"))??;
        let doc: V = serde_json::from_slice(&bytes).context("Codex 诊断未返回 JSON")?;
        let checks = &doc["checks"];
        let http = &checks["network.provider_reachability"];
        let ws = &checks["network.websocket_reachability"];
        let count = counter.load(Ordering::Relaxed) - before;
        let ok = ws["status"] == "ok"
            && ws["details"]["handshake result"]
                .as_str()
                .is_some_and(|s| s.starts_with("HTTP 101"));
        let http = http["status"] == "ok";
        let millis = start.elapsed().as_millis();
        println!(
            "doctor port={port} HTTP={} WebSocket={} elapsed_ms={millis} accepted_in_window={count}",
            http,
            if ok { "101" } else { "failed" }
        );
        ensure!(count >= 2, "Codex 诊断未完整进入测试端口");
        Ok(Probe {
            http,
            ws: ok,
            millis,
            count,
        })
    })
}
fn launch(gw: &Gateway) -> JoinHandle<Result<Probe>> {
    doctor(gw.port, gw.accepted.clone())
}
async fn spin(c: &mut Client, until: impl Fn(&Client) -> bool, limit: u64) -> Result<()> {
    let start = Instant::now();
    while !until(c) {
        ensure!(
            start.elapsed() < Duration::from_secs(limit),
            "等待条件超时，epoch={} failures={} warm={}",
            c.epoch,
            c.failures,
            c.pool.view()
        );
        sleep(Duration::from_millis(100)).await;
        c.hot_tick().await;
    }
    Ok(())
}
async fn run_probe(c: &mut Client, other: Option<&Gateway>) -> Result<Probe> {
    let probe = launch(other.unwrap_or(&c.gateway));
    spin(c, |_| probe.is_finished(), 43).await?;
    probe.await?
}
async fn ready(c: &mut Client) -> Result<()> {
    spin(c, |c| c.pool.ready().len() == 2 && c.latency.is_some(), 42).await
}
async fn substitute(c: &mut Client, s: &Store, ms: u64) -> Result<()> {
    let session = Session::prepare(s, &s.catalog(), s.current().selected).await?;
    c.install(Arc::new(session), Some(ms));
    Ok(())
}
async fn start(local: bool) -> Result<Client> {
    let home = crate::platform::home();
    ensure!(
        home.ends_with("codex-link-test/validation-desk") && home.join(store::FILE).is_file(),
        "需要专用隔离目录"
    );
    let mut s = Store::load(None)?;
    ensure!(s.protected(), "配置未启用智能无感");
    if local {
        s.plans[s.plan]
            .rules
            .insert(0, json!({"Ip":["127.0.0.1/32"],"OutboundTag":"direct"}));
    }
    s.port = 18931;
    let (tx, _) = tokio::sync::mpsc::unbounded_channel();
    let mut c = Client::start(s, tx, Arc::new(|_| {}), Arc::new(|_, _| {})).await?;
    c.command(json!({"action":"codex","value":true})).await?;
    ensure!(Store::load(None)?.guarding(), "开关未持久化");
    ready(&mut c).await?;
    spin(&mut c, |c| c.guard.state == "ok", 12).await?;
    ensure!(
        c.pool.view()["slots"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["codex"] == true),
        "未通过 Codex 准入"
    );
    println!(
        "ready port={} primary={} group_size={} warm={}",
        c.gateway.port,
        c.cfg.current().selected,
        c.cfg.current().nodes.len(),
        c.pool.view()
    );
    Ok(c)
}
async fn selective(c: &mut Client) -> Result<()> {
    println!("baseline primary");
    ensure!(run_probe(c, None).await?.pass(), "主节点基线失败");
    let original = c.cfg.clone();
    let spares = c.pool.ready();
    let gw = Gateway::bind(18932, true).await?;
    for (id, s) in &spares {
        gw.swap(s.clone());
        println!("baseline standby {id}");
        ensure!(run_probe(c, Some(&gw)).await?.pass(), "热备基线失败");
    }
    // Only the test primary's application traffic to Codex is unavailable.
    // The health paths and both real standby instances are untouched.
    let mut blocked = original.clone();
    blocked.plans[blocked.plan].rules.insert(
        0,
        json!({"Domain":["domain:chatgpt.com","domain:openai.com"],"OutboundTag":"block"}),
    );
    substitute(c, &blocked, c.latency.unwrap_or(400)).await?;
    // Reproduce failure immediately after a healthy round, without a startup check.
    c.guard.verified();
    let epoch = c.epoch;
    let start = Instant::now();
    let first = run_probe(c, None).await?;
    ensure!(!first.pass(), "主节点的 Codex 阻断未生效");
    ensure!(
        network::quick(c.active.health, 2200).await.is_some(),
        "通用网络同时故障"
    );
    spin(c, |c| c.epoch != epoch, 15).await?;
    let took = start.elapsed().as_millis();
    ensure!(
        spares.iter().any(|(_, s)| Arc::ptr_eq(s, &c.active)),
        "未接管原热备"
    );
    ensure!(run_probe(c, None).await?.pass(), "接管后的 Codex 连接失败");
    println!(
        "codex_only automatic_handoff=true from={} to={} handoff_ms={took} recovered_ms={}",
        original.current().selected,
        c.cfg.current().selected,
        start.elapsed().as_millis()
    );
    drop(spares);
    ready(c).await?;
    // Substitute a standby that passes both generic endpoints but cannot connect to Codex.
    let (bad, _) = c.pool.ready().pop().unwrap();
    let test = Arc::new(Session::prepare(&blocked, &blocked.catalog(), bad).await?);
    ensure!(
        network::quick(test.health, 2200).await.is_some(),
        "反例通用探测应成功"
    );
    ensure!(
        !crate::hot::accept_guarded(test).await,
        "无法访问 Codex 的热备被误判合格"
    );
    println!("bad standby {bad} generic=true codex_eligible=false");
    Ok(())
}
async fn exit_during_handshake(c: &mut Client) -> Result<()> {
    ready(c).await?;
    let primary = c.cfg.current().selected;
    let epoch = c.epoch;
    let spares = c.pool.ready();
    let count = c.gateway.accepted.load(Ordering::Relaxed);
    let in_flight = launch(&c.gateway);
    timeout(Duration::from_secs(4), async {
        while c.gateway.accepted.load(Ordering::Relaxed) < count + 2 {
            sleep(Duration::from_millis(4)).await;
        }
    })
    .await?;
    sleep(Duration::from_millis(70)).await;
    ensure!(!in_flight.is_finished(), "诊断已结束，未能覆盖握手阶段");
    let t = Instant::now();
    c.active.core.simulate_exit();
    spin(c, |c| c.epoch != epoch, 8).await?;
    println!(
        "core_exit from={primary} to={} handoff_ms={}",
        c.cfg.current().selected,
        t.elapsed().as_millis()
    );
    ensure!(
        spares.iter().any(|(_, s)| Arc::ptr_eq(s, &c.active)),
        "未接管热备"
    );
    // Measure separate attempts without confusing them with built-in retries.
    spin(c, |_| in_flight.is_finished(), 43).await?;
    let result = in_flight.await??;
    println!(
        "core_exit in_flight_ok={} attempts_sockets={} request_ms={}",
        result.pass(),
        result.count,
        result.millis
    );
    let next = run_probe(c, None).await?;
    println!(
        "core_exit next_ok={} complete_ms={}",
        next.pass(),
        t.elapsed().as_millis()
    );
    ensure!(next.pass(), "接管后未恢复");
    Ok(())
}
async fn silent(c: &mut Client) -> Result<()> {
    ready(c).await?;
    let spares = c.pool.ready();
    let mut s = c.cfg.clone();
    let id = s.current().selected;
    let n = &mut s.groups[s.group].nodes[id];
    ensure!(!n.hy(), "此场景需要 Xray 主节点");
    let hole = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let key = n.xray_server_key();
    let target = &mut n.outbound["settings"][key][0];
    target["address"] = json!("127.0.0.1");
    target["port"] = json!(hole.local_addr()?.port());
    substitute(c, &s, c.latency.unwrap_or(400)).await?;
    let epoch = c.epoch;
    let t = Instant::now();
    let accepted = c.gateway.accepted.load(Ordering::Relaxed);
    let pending = launch(&c.gateway);
    spin(c, |c| c.epoch != epoch, 18).await?;
    ensure!(
        c.gateway.accepted.load(Ordering::Relaxed) >= accepted + 2,
        "故障期间的两个连接未全部进入隔离端口"
    );
    println!(
        "silent from={id} to={} handoff_ms={}",
        c.cfg.current().selected,
        t.elapsed().as_millis()
    );
    ensure!(
        spares.iter().any(|(_, s)| Arc::ptr_eq(s, &c.active)),
        "未接管热备"
    );
    let next = run_probe(c, None).await?;
    println!(
        "silent next_ok={} complete_ms={}",
        next.pass(),
        t.elapsed().as_millis()
    );
    spin(c, |_| pending.is_finished(), 43).await?;
    let first = pending.await??;
    println!(
        "silent in_flight_ok={} elapsed_ms={}",
        first.pass(),
        first.millis
    );
    ensure!(next.pass(), "静默故障后 Codex 仍不可用");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn codex_network_failover() -> Result<()> {
    let mut client = start(false).await?;
    selective(&mut client).await?;
    exit_during_handshake(&mut client).await?;
    silent(&mut client).await?;
    ready(&mut client).await?;
    println!("end warm={}", client.pool.view());
    client
        .command(json!({"action":"codex","value":false}))
        .await?;
    ensure!(
        !client.cfg.guarding() && client.cfg.protected() && !Store::load(None)?.codex,
        "关闭后未回到智能无感"
    );
    client
        .command(json!({"action":"codex","value":true}))
        .await?;
    client
        .command(json!({"action":"smart","value":false}))
        .await?;
    ensure!(
        !client.cfg.codex && client.cfg.auto,
        "关闭无感未释放专项保护"
    );
    Ok(())
}

async fn playback(c: &mut Client, mode: &'static str) -> Result<()> {
    ready(c).await?;
    let now = c.epoch;
    let port = c.gateway.port;
    let count = c.gateway.accepted.load(Ordering::Relaxed);
    let trigger = crate::platform::home().join(format!("signal-{}-{mode}", std::process::id()));
    ensure!(!trigger.exists(), "同名隔离信号文件已存在");
    let signal = trigger.clone();
    let links = c.gateway.links.clone();
    let python = tokio::task::spawn_blocking(move || {
        let child = Command::new("python")
            .creation_flags(crate::catalog::HIDDEN)
            .arg("tests/codex_stream_fixture.py")
            .arg(port.to_string())
            .arg(signal)
            .arg(mode)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        links.fixture_pid.store(child.id(), Ordering::Relaxed);
        child.wait_with_output()
    });
    spin(c, |_| trigger.exists() || python.is_finished(), 70).await?;

    if trigger.exists() {
        std::fs::remove_file(&trigger)?;
        ensure!(now == c.epoch, "基线主节点变化，本次作废");
        let from = c.cfg.current().selected;
        if mode == "stall" {
            ensure!(
                c.gateway.links.inspect(c.active.port, c.cfg.stall).active,
                "未识别测试转发进程"
            );
            println!(
                "stall mode limit={} generic=true primary_healthy=true",
                c.cfg.stall
            );
        } else {
            c.active.core.simulate_exit();
        }
        let lost = Instant::now();
        spin(c, |c| c.epoch != now, 46).await?;
        if mode == "stall" {
            ensure!(
                c.last_stall.is_some() && lost.elapsed().as_millis() >= 9800,
                "连接未因持续写阻塞转移"
            );
        }
        println!(
            "fixture mode={mode} from={from} to={} handoff_ms={}",
            c.cfg.current().selected,
            lost.elapsed().as_millis()
        );
    }
    spin(c, |_| python.is_finished(), 42).await?;

    let output = python.await??;
    ensure!(
        output.status.success(),
        "本地流式夹具执行失败 {:?}",
        output.status.code()
    );
    let report: V = serde_json::from_slice(&output.stdout)?;
    ensure!(report["exit"] != 124, "模拟流测试超时 {report}");
    let accepted = c.gateway.accepted.load(Ordering::Relaxed) - count;
    println!("fixture socks_connections={accepted} {report}");
    ensure!(
        accepted >= 1 && report["requests"].as_u64().unwrap_or(0) >= 1,
        "测试客户端未通过隔离端口"
    );
    if matches!(mode, "baseline" | "thinking") {
        ensure!(
            report["exactly_once"] == true
                && report["requests"] == 1
                && accepted == 1
                && c.epoch == now,
            "正常回复被打断或发生误切"
        );
        if mode == "thinking" {
            ensure!(
                report["before_first_ms"].as_u64().unwrap_or(0) > 12000
                    && report["events"].as_array().is_some_and(|events| events
                        .iter()
                        .any(|e| e[0] == "completed" && e[1].as_u64().unwrap_or(0) > 12000)),
                "未覆盖首字前后两次长等待"
            );
        }
    } else {
        ensure!(c.epoch != now, "测试故障未触发");
        ensure!(
            report["exactly_once"] == true && report["requests"] == 2 && accepted == 2,
            "未自动重试或答案不唯一"
        );
        if mode == "stall" {
            ensure!(
                report["events"].as_array().is_some_and(|events| events
                    .iter()
                    .any(|e| e[0] == "queue_started")
                    && !events
                        .iter()
                        .any(|e| e[0] == "fixture_timeout" || e[0] == "release_stall")),
                "发送阻塞验证失败"
            );
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn codex_stream_replay() -> Result<()> {
    let mut client = start(true).await?;
    for mode in ["baseline", "ws", "sse"] {
        playback(&mut client, mode).await?;
    }
    Ok(())
}
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn codex_stream_stall() -> Result<()> {
    let mut client = start(true).await?;
    client.command(json!({"action":"stall","value":10})).await?;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    // Retain a second, identified and previously busy connection through both cases.
    let port = client.gateway.port;
    client
        .gateway
        .links
        .fixture_pid
        .store(std::process::id(), Ordering::Relaxed);
    let (mut a, mut b) = timeout(Duration::from_secs(5), async {
        let echo = TcpListener::bind(("127.0.0.1", 0)).await?;
        let mut a = TcpStream::connect(("127.0.0.1", port)).await?;
        let p = echo.local_addr()?.port().to_be_bytes();
        a.write_all(&[5, 1, 0]).await?;
        let mut buf = [0; 2];
        a.read_exact(&mut buf).await?;
        ensure!(buf == [5, 0], "SOCKS greeting");
        a.write_all(&[5, 1, 0, 1, 127, 0, 0, 1, p[0], p[1]]).await?;
        let mut rep = [0; 10];
        a.read_exact(&mut rep).await?;
        ensure!(rep[1] == 0, "SOCKS connect");
        let data = [42u8; 8192];
        let mut read = [0u8; 8192];
        a.write_all(&data).await?;
        let (mut b, _) = echo.accept().await?;
        b.read_exact(&mut read).await?;
        b.write_all(&read).await?;
        a.read_exact(&mut read).await?;
        ensure!(read == data, "echo failed");
        Ok::<_, anyhow::Error>((a, b))
    })
    .await??;
    let start = Instant::now();
    let epoch = client.epoch;
    let idle_port = client.active.port;
    ensure!(
        client.gateway.links.inspect(idle_port, 10).active,
        "未识别空闲连接"
    );
    // Two generic probe failures must not override a working Codex route.
    for _ in 0..2 {
        client.checked(client.probe_generation, None).await;
    }
    ensure!(
        client.pool.incident.is_none() && !client.in_search,
        "通用误报触发切换"
    );
    playback(&mut client, "thinking").await?;
    ensure!(
        client.epoch == epoch
            && client.guard.fails == 0
            && client.gateway.links.inspect(idle_port, 10).active,
        "空闲误切"
    );
    println!(
        "idle_ms={} same_primary=true generic_false_alarm_ignored=true",
        start.elapsed().as_millis()
    );
    playback(&mut client, "stall").await?;
    timeout(Duration::from_secs(3), async {
        a.write_all(b"ok").await?;
        let mut data = [0; 2];
        b.read_exact(&mut data).await?;
        b.write_all(&data).await?;
        a.read_exact(&mut data).await?;
        ensure!(&data == b"ok", "空闲连接无法复用");
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    println!(
        "idle_ms={} same_socket_bidirectional=true",
        start.elapsed().as_millis()
    );
    Ok(())
}
