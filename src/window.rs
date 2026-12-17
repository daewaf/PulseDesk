use crate::{
    cache_file,
    control::{Input, Service},
    tray::Tray,
    write_report, Catalog, Run,
};
use anyhow::Result;
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};
use tao::platform::windows::{IconExtWindows, WindowBuilderExtWindows, WindowExtWindows};
use tao::{
    dpi::{LogicalSize, PhysicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::{Icon, WindowBuilder},
};
use tokio::sync::oneshot;
use wry::{WebContext, WebViewBuilder};

enum Ui {
    Request(Value),
    Deliver(Value),
    Ready(Arc<Catalog>, Value),
}
// Windows uses ICON_SMALL for the caption/tray and ICON_BIG for the taskbar.
fn icon(size: u32) -> Option<Icon> {
    Icon::from_resource(1, Some(PhysicalSize::new(size, size))).ok()
}
fn run_worker(req: Run, mut stop: oneshot::Receiver<()>) -> Result<Value> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(6)
        .build()?;
    rt.block_on(async {
        tokio::select! {
            biased;
            _=&mut stop=>Ok(json!({"type":"stopped"})),
            result=req.execute()=>result,
        }
    })
}
pub fn open(root: Option<PathBuf>) -> Result<()> {
    let el = EventLoopBuilder::<Ui>::with_user_event().build();
    let monitor = el.primary_monitor();
    let scale = monitor.as_ref().map_or(1.0, |m| m.scale_factor());
    let size = monitor
        .map(|monitor| {
            let screen = monitor.size().to_logical::<f64>(monitor.scale_factor());
            LogicalSize::new(
                (screen.width - 48.).clamp(820., 1200.),
                (screen.height - 126.).clamp(520., 828.),
            )
        })
        .unwrap_or_else(|| LogicalSize::new(1140., 798.));
    let win = WindowBuilder::new()
        .with_title(crate::tray::TITLE)
        .with_window_icon(icon((16.0 * scale).round() as u32))
        .with_taskbar_icon(icon((32.0 * scale).round() as u32))
        .with_inner_size(size)
        .with_min_inner_size(LogicalSize::new(820., 520.))
        .build(&el)?;
    let mut tray = Tray::add(win.hwnd());
    let page = include_str!("../ui/index.html")
        .replace("<!-- logo -->", include_str!("../assets/PulseDesk.svg"))
        .replace("/* style */", include_str!("../ui/style.css"))
        .replace("<!-- desk -->", include_str!("../ui/desk.html"))
        .replace("/* desk-style */", include_str!("../ui/desk.css"))
        .replace("/* desk-script */", include_str!("../ui/desk.js"))
        .replace("/* script */", include_str!("../ui/app.js"));
    let ipc = el.create_proxy();
    let mut ctx = WebContext::new(cache_file().parent().map(|p| p.join("webview")));
    let view = WebViewBuilder::new_with_web_context(&mut ctx)
        .with_html(page)
        .with_navigation_handler(|url| url == "about:blank" || url.starts_with("data:text/html"))
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .with_devtools(false)
        .with_ipc_handler(move |r| {
            if let Ok(v) = serde_json::from_str(r.body()) {
                let _ = ipc.send_event(Ui::Request(v));
            }
        })
        .build(&win)?;
    // Release WebView2 on its UI thread before the parent HWND or WebContext.
    let mut webview = Some(view);
    let proxy = el.create_proxy();
    let mut cat: Option<Arc<Catalog>> = None;
    let mut cancel: Option<oneshot::Sender<()>> = None;
    let mut service: Option<Service> = None;
    el.run(move |event, _, cf| {
        *cf = ControlFlow::Wait;
        let _ = (&win, &ctx);
        let send = |v: Value| {
            if let Some(view) = &webview {
                let _ = view.evaluate_script(&format!("window.receive({v})"));
            }
        };
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if let Some(c) = cancel.take() {
                    let _ = c.send(());
                }
                drop(service.take());
                drop(tray.take());
                *cf = ControlFlow::Exit;
                drop(webview.take());
            }
            Event::UserEvent(Ui::Ready(c, desk)) => {
                let mut v = c.overview();
                v["type"] = json!("catalog");
                v["desk"] = desk;
                if let Ok(bytes) = std::fs::read(cache_file()) {
                    if let Ok(last) = serde_json::from_slice::<Value>(&bytes) {
                        if last["key"] == c.key && last["rows"].is_array() {
                            v["last"] = last;
                        }
                    }
                }
                if cat.as_ref().is_some_and(|old| old.key != c.key) {
                    if let Some(task) = cancel.take() {
                        let _ = task.send(());
                    }
                }
                cat = Some(c);
                send(v);
            }
            Event::UserEvent(Ui::Request(v)) => match v["action"].as_str() {
                Some("tray") => {
                    if tray.is_some() {
                        win.set_visible(false)
                    } else {
                        win.set_minimized(true)
                    }
                }
                Some("load")
                    if service.is_none() || service.as_ref().is_some_and(|s| s.tx.is_closed()) =>
                {
                    let p = proxy.clone();
                    let p2 = proxy.clone();
                    let emit = Arc::new(move |v| {
                        let _ = p.send_event(Ui::Deliver(v));
                    });
                    let publish = Arc::new(move |c, v| {
                        let _ = p2.send_event(Ui::Ready(c, v));
                    });
                    service = Some(Service::start(root.clone(), emit, publish));
                }
                Some("stop") => {
                    if let Some(c) = cancel.as_mut() {
                        let (tx, _) = oneshot::channel();
                        let _ = std::mem::replace(c, tx).send(());
                    }
                }
                Some("run") if cancel.is_none() && cat.is_some() => {
                    let c = cat.clone().unwrap();
                    let mut ids: Vec<usize> =
                        serde_json::from_value(v["ids"].clone()).unwrap_or_default();
                    ids.sort_unstable();
                    ids.dedup();
                    let mode = v["mode"].as_str().unwrap_or("").to_owned();
                    if !matches!(mode.as_str(), "smart" | "latency" | "full") {
                        return;
                    }
                    let (tx, rx) = oneshot::channel();
                    cancel = Some(tx);
                    let p = proxy.clone();
                    let done = proxy.clone();
                    let emit = Arc::new(move |v| {
                        let _ = p.send_event(Ui::Deliver(v));
                    });
                    std::thread::spawn(move || {
                        let mut result = run_worker(
                            Run {
                                cat: c.clone(),
                                mode,
                                ids,
                                emit,
                            },
                            rx,
                        )
                        .unwrap_or_else(|e| json!({"type":"error","message":e.to_string()}));
                        if result["type"] == "done" {
                            crate::quality::benchmark(&c, &result);
                        }
                        if result["type"] == "done" && write_report(&cache_file(), &result).is_err()
                        {
                            result["unsaved"] = json!(true);
                        }
                        let _ = done.send_event(Ui::Deliver(result));
                    });
                }
                _ => {
                    if let Some(s) = &service {
                        let _ = s.tx.send(Input::Command(v));
                    }
                }
            },
            Event::UserEvent(Ui::Deliver(v)) => {
                if matches!(v["type"].as_str(), Some("done" | "error" | "stopped")) {
                    cancel = None;
                }
                send(v);
            }
            _ => {}
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_icons_load_at_windows_display_scales() {
        for pixels in [16, 20, 24, 28, 32, 36, 40, 48, 56, 64, 72, 80, 96, 128, 256] {
            assert!(
                icon(pixels).is_some(),
                "missing {pixels}px application icon"
            );
        }
    }
}
