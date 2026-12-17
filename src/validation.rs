use crate::{network::*, platform, store::*};
use anyhow::{ensure, Result};
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn real_client() -> Result<()> {
    let mut s = Store::load(None)?;
    let c = s.catalog();
    let id = s.current().selected;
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
    let active = Session::prepare(&s, &s.catalog(), g.selected).await?;
    update(&mut g, Some(active.port)).await?;
    let mut updated = s.clone();
    updated.groups[updated.group] = g.clone();
    let cat = updated.catalog();
    let test = Session::prepare(&updated, &cat, g.selected).await?;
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
    println!(
        "protocol counts {}/{}/{}",
        g.nodes.iter().filter(|n| n.info.kind == "REALITY").count(),
        g.nodes.iter().filter(|n| n.info.kind == "WS").count(),
        g.nodes.iter().filter(|n| n.hy()).count()
    );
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
    let id = s.current().selected;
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
