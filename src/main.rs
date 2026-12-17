#![windows_subsystem = "windows"]
mod catalog;
mod codex;
mod control;
mod core;
mod cores;
mod engine;
mod flows;
mod hot;
mod network;
mod platform;
mod protocol;
mod quality;
mod store;
mod tray;
#[cfg(test)]
mod validation;
mod window;

use anyhow::Result;
use catalog::Catalog;
use engine::Run;
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

fn option(k: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == k {
            return args.next();
        }
    }
    None
}
fn cache_file() -> PathBuf {
    platform::home().join("last.json")
}
fn write_report(file: &std::path::Path, report: &Value) -> Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?
    }
    std::fs::write(file, serde_json::to_vec_pretty(report)?)?;
    Ok(())
}
fn run_cli(mode: String, root: Option<PathBuf>) -> Result<()> {
    anyhow::ensure!(cores::complete(), "请先打开 PulseDesk 图形界面完成内核安装");
    let cat = Arc::new(if root.is_none() {
        store::Store::load(None)?.catalog()
    } else {
        let mut cat = Catalog::read(root.as_deref())?;
        cat.root = store::runtime();
        cat
    });
    let mut ids = cat
        .nodes
        .iter()
        .filter(|n| !n.info.note)
        .map(|n| n.info.id)
        .collect::<Vec<_>>();
    if let Some(s) = option("--ids") {
        ids = s
            .split(',')
            .map(|x| x.parse())
            .collect::<std::result::Result<_, _>>()?;
        ids.sort_unstable();
        ids.dedup();
    }
    if let Some(n) = option("--limit") {
        ids.truncate(n.parse()?);
    }
    let emit: engine::SendEvent = Arc::new(|v| {
        if v["type"] == "phase" {
            println!("{v}")
        }
    });
    let req = Run {
        mode,
        cat: cat.clone(),
        ids,
        emit,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(6)
        .enable_all()
        .build()?;
    let mut result = rt.block_on(req.execute())?;
    for row in result["rows"].as_array_mut().unwrap() {
        let i = row["id"].as_u64().unwrap() as usize;
        row["kind"] = serde_json::json!(cat.nodes[i].info.kind);
    }
    if let Some(path) = option("--out") {
        write_report(std::path::Path::new(&path), &result)?
    }
    if std::env::args().any(|s| s == "--remember") {
        quality::benchmark(&cat, &result);
        write_report(&cache_file(), &result)?
    }
    result.as_object_mut().unwrap().remove("rows");
    println!("{}", result);
    Ok(())
}
fn main() {
    if let Some(pid) = option("--watch").and_then(|s| s.parse().ok()) {
        platform::watch(pid);
        return;
    }
    let root = option("--root").map(PathBuf::from);
    if let Some(mode) = option("--mode") {
        if let Err(e) = run_cli(mode, root) {
            eprintln!("{e:#}");
            std::process::exit(1);
        }
    } else {
        let Ok(_lock) = platform::lock() else {
            tray::restore_window();
            return;
        };
        if let Err(e) = platform::restore(None).and_then(|_| window::open(root)) {
            tray::message(&e.to_string());
        }
    }
}
