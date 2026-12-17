use crate::{network::*, platform, store::*};
use anyhow::{ensure, Result};
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn real_client() -> Result<()> {
    let mut s = Store::load(None)?;
    let c = s.catalog();
    let id = s.selected_id();
    println!(
        "import nodes={} profiles={} selected={} routes={}",
        c.nodes.len(),
        s.plans.len(),
        id,
        s.plans[s.plan].rules.len()
    );
    let g = Gateway::bind(10828, true).await?;
    let active = std::sync::Arc::new(Session::prepare(&s, &c, id).await?);
    assert!(active.alive());
    g.swap(active.clone());
    println!("probe {:?} port {}", healthy(active.health).await, g.port);
    let init = active.totals().await?;
    let c1 = reqwest::Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", g.port))?)
        .timeout(std::time::Duration::from_secs(9))
        .build()?;
    let response = c1.get("https://chatgpt.com/robots.txt").send().await?;
    println!(
        "HTTP {} bytes={}",
        response.status(),
        response.bytes().await?.len()
    );
    ensure!(healthy(g.port).await.is_some(), "SOCKS connection failed");
    let total = active.totals().await?;
    println!("traffic {init:?} -> {total:?}");
    ensure!(total.0 > init.0 && total.1 > init.1, "missing counters");
    for i in 0..s.plans.len() {
        s.plan = i;
        let _other = Session::prepare(&s, &c, id).await?;
        println!("validated profile {i}");
    }
    let reloaded: Store = platform::read(FILE)?;
    assert_eq!(reloaded.catalog().key, c.key);
    Ok(())
}
#[tokio::test]
#[ignore]
async fn subscription_preview() -> Result<()> {
    let s = Store::load(None)?;
    let mut g = s.current().clone();
    let active = Session::prepare(&s, &s.catalog(), s.selected_id()).await?;
    update(&mut g, Some(active.port)).await?;
    let mut updated = s.clone();
    updated.groups[updated.group] = g.clone();
    let cat = updated.catalog();
    let test = Session::prepare(&updated, &cat, updated.selected_id()).await?;
    ensure!(healthy(test.health).await.is_some(), "新订阅节点未通过探测");
    for hy in [false, true] {
        let ids: Vec<_> = cat
            .nodes
            .iter()
            .filter(|n| n.hy() == hy)
            .map(|n| n.info.id)
            .collect();
        if !ids.is_empty() {
            let _core = crate::core::Core::start(&cat, &ids, false).await?;
        }
    }
    for kind in ["REALITY", "WS", "HY2", "Trojan", "SS", "VMess"] {
        println!(
            "{kind}: {}",
            g.nodes.iter().filter(|n| n.info.kind == kind).count()
        );
    }
    println!(
        "in-memory update: {} imported {} skipped",
        g.nodes.len(),
        g.skipped
    );
    Ok(())
}
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn route_probe() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let s = Store::load(None)?;
    let c = s.catalog();
    let id = s.selected_id();
    let private = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = private.local_addr()?;
    let worker = tokio::spawn(async move {
        let (mut stream, _) = private.accept().await.unwrap();
        let mut buf = [0; 2048];
        let _ = stream.read(&mut buf).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
            .await
            .unwrap();
    });
    let session = Session::prepare(&s, &c, id).await?;
    let resp = crate::engine::client(session.port)
        .unwrap()
        .get(format!("http://{addr}/"))
        .timeout(std::time::Duration::from_secs(4))
        .send()
        .await?;
    assert_eq!(resp.text().await?, "OK");
    worker.await?;
    assert_eq!(session.totals().await?, (0, 0));
    println!("private route bypassed; proxy totals stayed at zero");
    let mut blocked = s.clone();
    blocked.plans[s.plan].rules.insert(
        0,
        serde_json::json!({"Domain":["domain:gstatic.com"],"Enabled":true,"OutboundTag":"block"}),
    );
    let test = Session::prepare(&blocked, &c, id).await?;
    assert!(crate::engine::client(test.port)
        .unwrap()
        .get("https://www.gstatic.com/generate_204")
        .timeout(std::time::Duration::from_secs(3))
        .send()
        .await
        .is_err());
    assert_eq!(test.totals().await?, (0, 0));
    println!("priority block rule verified");
    Ok(())
}

// Requires the locally installed Xray runtime. Both ends and the HTTP target
// listen on loopback, with no system proxy changes or external connections.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn protocol_loopback() -> Result<()> {
    use crate::{catalog::Catalog, core::Core, protocol};
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let uuid = "11111111-1111-1111-1111-111111111111";
    for (scheme, kind, settings) in [
        (
            "ss",
            "shadowsocks",
            json!({"method":"aes-256-gcm","password":"fixture-only","network":"tcp"}),
        ),
        ("vmess", "vmess", json!({"clients":[{"id":uuid}]})),
        (
            "trojan",
            "trojan",
            json!({"clients":[{"password":"fixture-only"}]}),
        ),
    ] {
        let guard = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let port = guard.local_addr()?.port();
        // Recent Xray server inbounds deny private destinations by default.
        // Permit only the local HTTP fixture and its random port for this test.
        let target = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = target.local_addr()?;
        let allow =
            json!({"action":"allow","ip":["127.0.0.1/32"],"port":address.port(),"network":"tcp"});
        let config = json!({"log":{"loglevel":"none"},"inbounds":[{"listen":"127.0.0.1","port":port,"protocol":kind,"settings":settings}],"outbounds":[{"protocol":"freedom","settings":{"finalRules":[allow]}}]});
        let _server = Core::spawn(
            &runtime(),
            "bin/xray/xray.exe",
            &["run", "-format", "json", "-c", "stdin:"],
            vec![(0, port)],
            vec![guard],
            config,
            false,
        )
        .await?;
        let raw = match scheme {
            "ss" => format!(
                "{}@127.0.0.1:{port}",
                STANDARD.encode("aes-256-gcm:fixture-only")
            ),
            "vmess" => STANDARD.encode(
                json!({"add":"127.0.0.1","port":port,"id":uuid,"aid":"0","net":"tcp"}).to_string(),
            ),
            _ => format!("fixture-only@127.0.0.1:{port}?security=none"),
        };
        let node = protocol::link(scheme, &raw, 0).map_err(anyhow::Error::msg)?;
        let cat = Catalog {
            nodes: vec![node],
            root: runtime(),
            key: String::new(),
            skipped: 0,
        };
        let client = Core::start(&cat, &[0], false).await?;
        let worker = tokio::spawn(async move {
            let (mut stream, _) = target.accept().await?;
            let mut request = vec![];
            while request.len() < 4096 && !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await?);
            }
            ensure!(request.starts_with(b"GET /check HTTP/1.1"));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
                .await?;
            Ok::<_, anyhow::Error>(())
        });
        let response = crate::engine::client(client.ports[0].1)
            .map_err(anyhow::Error::msg)?
            .get(format!("http://{address}/check"))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await?;
        ensure!(response.text().await? == "OK");
        worker.await??;
        println!("{kind} loopback passed");
    }
    Ok(())
}
