use crate::catalog::{Catalog, HIDDEN};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value as V};
use std::{
    io::Write,
    net::{Ipv4Addr, TcpListener},
    os::windows::{io::AsRawHandle, process::CommandExt},
    process::{Child, Command, Stdio},
    ptr::null,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::JobObjects::*,
};

// Child processes never outlive the app, even on a forced window close.
struct Job(isize);
impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0 as HANDLE);
        }
    }
}
impl Job {
    fn new() -> Result<Self> {
        unsafe {
            let h = CreateJobObjectW(null(), null());
            ensure!(!h.is_null(), "无法创建内核作业");
            let job = Job(h as isize);
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            ensure!(
                SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    &limits as *const _ as _,
                    std::mem::size_of_val(&limits) as u32
                ) != 0,
                "无法设置作业"
            );
            Ok(job)
        }
    }
}
pub struct Core {
    child: Child,
    _job: Job,
    pub ports: Vec<(usize, u16)>,
}
impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn config(cat: &Catalog, ports: &[(usize, u16)], hy: bool) -> V {
    let (mut ins, mut outs, mut rules) = (vec![], vec![], vec![]);
    for &(id, port) in ports {
        let a = format!("in-{id}");
        let b = format!("out-{id}");
        if hy {
            ins.push(json!({"type":"socks","tag":a,"listen":"127.0.0.1","listen_port":port}));
            rules.push(json!({"inbound":[a],"outbound":b,"action":"route"}));
        } else {
            ins.push(json!({"protocol":"socks","tag":a,"listen":"127.0.0.1","port":port,"settings":{"auth":"noauth","udp":false}}));
            rules.push(json!({"type":"field","inboundTag":[a],"outboundTag":b}));
        }
        outs.push(cat.nodes[id].outbound.clone());
    }
    if hy {
        json!({"log":{"disabled":true},"inbounds":ins,"outbounds":outs,"route":{"rules":rules}})
    } else {
        json!({"log":{"loglevel":"none"},"inbounds":ins,"outbounds":outs,"routing":{"domainStrategy":"AsIs","rules":rules}})
    }
}
impl Core {
    pub async fn start(cat: &Catalog, ids: &[usize], reference: bool) -> Result<Self> {
        let hy = cat.nodes[ids[0]].hy();
        ensure!(ids.iter().all(|i| cat.nodes[*i].hy() == hy), "内核分组错误");
        let (exe, args): (&str, &[&str]) = if hy {
            ("bin/sing_box/sing-box.exe", &["run", "-c", "stdin"])
        } else {
            (
                "bin/xray/xray.exe",
                &["run", "-format", "json", "-c", "stdin:"],
            )
        };
        let path = cat.root.join(exe);
        ensure!(path.is_file(), "缺少内核 {exe}");
        let mut guards = Vec::new();
        let mut ports = Vec::new();
        for &id in ids {
            let g = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("无法分配本机端口")?;
            ports.push((id, g.local_addr()?.port()));
            guards.push(g);
        }
        let cfg = config(cat, &ports, hy);
        Self::spawn(&cat.root, exe, args, ports, guards, cfg, reference).await
    }
    pub fn alive(&self) -> bool {
        use windows_sys::Win32::{
            Foundation::WAIT_TIMEOUT, System::Threading::WaitForSingleObject,
        };
        unsafe { WaitForSingleObject(self.child.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }
    #[cfg(test)]
    pub fn simulate_exit(&self) {
        use windows_sys::Win32::System::Threading::TerminateProcess;
        assert_ne!(
            unsafe { TerminateProcess(self.child.as_raw_handle(), 1) },
            0
        );
    }
    pub async fn spawn(
        root: &std::path::Path,
        exe: &str,
        args: &[&str],
        ports: Vec<(usize, u16)>,
        guards: Vec<TcpListener>,
        cfg: V,
        reference: bool,
    ) -> Result<Self> {
        let path = root.join(exe);
        let data = serde_json::to_vec(&cfg)?;
        let job = Job::new()?;
        let mut child = Command::new(&path)
            .args(args)
            .env("XRAY_LOCATION_ASSET", root.join("bin"))
            .current_dir(path.parent().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(HIDDEN)
            .spawn()
            .with_context(|| format!("无法启动 {exe}"))?;
        let mut input = child.stdin.take().unwrap();
        let mut core = Self {
            child,
            _job: job,
            ports,
        };
        ensure!(
            unsafe { AssignProcessToJobObject(core._job.0 as HANDLE, core.child.as_raw_handle()) }
                != 0,
            "无法管理临时内核进程"
        );
        drop(guards);
        input.write_all(&data).context("内核配置传输失败")?;
        drop(input);
        if reference {
            sleep(Duration::from_millis(500)).await;
        }
        let started = Instant::now();
        for &(_, port) in core.ports.iter() {
            loop {
                ensure!(
                    core.child.try_wait()?.is_none(),
                    "{exe} 提前退出，请检查协议和版本"
                );
                ensure!(
                    started.elapsed() < Duration::from_secs(5),
                    "{exe} 未在 5 秒内就绪"
                );
                if let Ok(Ok(_)) = timeout(
                    Duration::from_millis(20),
                    TcpStream::connect((Ipv4Addr::LOCALHOST, port)),
                )
                .await
                {
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
        }
        Ok(core)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Info, Node};
    #[test]
    fn distinct_routes() {
        for hy in [false, true] {
            let nodes = (0..3)
                .map(|id| Node {
                    info: Info {
                        id,
                        name: String::new(),
                        kind: if hy { "HY2" } else { "WS" }.into(),
                        active: false,
                        note: false,
                    },
                    outbound: json!({"tag":format!("out-{id}")}),
                })
                .collect();
            let c = Catalog {
                root: Default::default(),
                nodes,
                key: String::new(),
                skipped: 0,
            };
            let v = config(&c, &[(2, 23002), (0, 23000)], hy);
            let route = if hy { "route" } else { "routing" };
            for (idx, id) in [(0, 2), (1, 0)] {
                let r = &v[route]["rules"][idx];
                assert_eq!(
                    r[if hy { "outbound" } else { "outboundTag" }],
                    v["outbounds"][idx]["tag"]
                );
                assert_eq!(
                    r[if hy { "inbound" } else { "inboundTag" }][0],
                    format!("in-{id}")
                );
                assert_eq!(v["inbounds"][idx]["listen"], "127.0.0.1");
            }
        }
    }
}
