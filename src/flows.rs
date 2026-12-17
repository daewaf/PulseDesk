//! Track only the local Codex process. Observe byte counts and timestamps, never TLS plaintext.
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU16, Ordering},
        Arc, Mutex, Weak,
    },
    time::Instant,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::watch,
};
use windows_sys::Win32::{
    Foundation::CloseHandle,
    NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
    },
    System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    },
};

fn owner(peer: u16, local: u16) -> Option<u32> {
    let mut len = 0;
    unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut len,
            0,
            2,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        );
        let mut words = vec![0u32; (len as usize / 4) + 384];
        len = (words.len() * 4) as u32;
        if GetExtendedTcpTable(
            words.as_mut_ptr().cast(),
            &mut len,
            0,
            2,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        ) != 0
        {
            return None;
        }
        let n = words[0] as usize;
        if 4 + n * std::mem::size_of::<MIB_TCPROW_OWNER_PID>() > len as usize {
            return None;
        }
        let rows =
            std::slice::from_raw_parts(words.as_ptr().add(1).cast::<MIB_TCPROW_OWNER_PID>(), n);
        rows.iter()
            .find(|r| {
                r.dwState == 5
                    && r.dwLocalAddr == 0x0100007f
                    && r.dwRemoteAddr == 0x0100007f
                    && u16::from_be(r.dwLocalPort as u16) == peer
                    && u16::from_be(r.dwRemotePort as u16) == local
            })
            .map(|r| r.dwOwningPid)
    }
}
fn is_codex(pid: u32) -> bool {
    let mut name = [0u16; 2048];
    let mut size = name.len() as u32;
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let ok = QueryFullProcessImageNameW(process, 0, name.as_mut_ptr(), &mut size);
        CloseHandle(process);
        if ok == 0 {
            return false;
        }
    }
    let path = String::from_utf16_lossy(&name[..size as usize]);
    Path::new(&path)
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("codex.exe"))
}
struct Activity {
    writing: Option<Instant>,
    pending: Option<Instant>,
    received: u64,
    uploaded: u64,
}
impl Activity {
    fn new() -> Self {
        Self {
            writing: None,
            pending: None,
            received: 0,
            uploaded: 0,
        }
    }
    // Only the proxy-bound write itself can prove backpressure. Waiting for
    // either peer to send the next byte says nothing about forward progress.
    fn begin_write(&mut self) {
        self.writing = Some(Instant::now());
    }
    fn sent(&mut self, n: usize) {
        self.writing = None;
        self.uploaded += n as u64;
        if n >= 128 {
            self.pending.get_or_insert_with(Instant::now);
        }
    }
    fn received(&mut self, n: usize) {
        self.received += n as u64;
        self.pending = None;
        if self.writing.is_some() {
            self.begin_write();
        }
    }
    fn review_due(&mut self, limit: u64) -> bool {
        if limit == 0 {
            self.pending = None;
            return false;
        }
        if self.pending.is_some_and(|t| t.elapsed().as_secs() >= limit) {
            self.pending = None;
            return true;
        }
        false
    }
    fn blocked(&self, limit: u64) -> bool {
        limit > 0 && self.writing.is_some_and(|t| t.elapsed().as_secs() >= limit)
    }
}
struct Flow {
    activity: Mutex<Activity>,
    disconnect: watch::Sender<bool>,
    target: u16,
}
#[derive(Default)]
pub struct Links {
    enabled: AtomicBool,
    flows: Mutex<Vec<Weak<Flow>>>,
    hint: AtomicU16,
    #[cfg(test)]
    pub fixture_pid: std::sync::atomic::AtomicU32,
}
pub struct Signals {
    pub active: bool,
    pub hint: bool,
    pub blocked: bool,
}
impl Links {
    pub fn enable(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
        if !on {
            self.hint.store(0, Ordering::Relaxed);
        }
    }
    fn codex(&self, src: &TcpStream) -> bool {
        if !self.enabled.load(Ordering::Relaxed) {
            return false;
        }
        let (Ok(peer), Ok(local)) = (src.peer_addr(), src.local_addr()) else {
            return false;
        };
        let Some(pid) = owner(peer.port(), local.port()) else {
            return false;
        };
        #[cfg(test)]
        if pid != 0 && self.fixture_pid.load(Ordering::Relaxed) == pid {
            return true;
        }
        is_codex(pid)
    }
    pub fn inspect(&self, port: u16, limit: u64) -> Signals {
        let mut result = Signals {
            active: false,
            hint: self.hint.swap(0, Ordering::Relaxed) == port,
            blocked: false,
        };
        self.flows.lock().unwrap().retain(|w| {
            let Some(f) = w.upgrade() else { return false };
            if f.target == port {
                result.active = true;
                let mut activity = f.activity.lock().unwrap();
                result.hint |= activity.review_due(limit);
                result.blocked |= activity.blocked(limit);
            }
            true
        });
        result
    }
    pub fn reconnect(&self, old: u16, only_blocked: bool, limit: u64) {
        for f in self.flows.lock().unwrap().iter().filter_map(Weak::upgrade) {
            if f.target == old && (!only_blocked || f.activity.lock().unwrap().blocked(limit)) {
                f.disconnect.send_replace(true);
            }
        }
    }
    pub async fn transfer(
        &self,
        a: &mut TcpStream,
        b: &mut TcpStream,
        target: u16,
    ) -> std::io::Result<(u64, u64)> {
        if !self.codex(a) {
            return tokio::io::copy_bidirectional(a, b).await;
        }
        let (disconnect, mut end) = watch::channel(false);
        let flow = Arc::new(Flow {
            target,
            activity: Mutex::new(Activity::new()),
            disconnect,
        });
        {
            let mut flows = self.flows.lock().unwrap();
            flows.retain(|w| w.strong_count() > 0);
            flows.push(Arc::downgrade(&flow));
        }
        let (mut ar, mut aw) = a.split();
        let (mut br, mut bw) = b.split();
        let upload = async {
            let mut buf = vec![0; 16384];
            loop {
                let n = ar.read(&mut buf).await?;
                if n == 0 {
                    return bw.shutdown().await;
                }
                let mut start = 0;
                while start < n {
                    flow.activity.lock().unwrap().begin_write();
                    let count = bw.write(&buf[start..n]).await?;
                    if count == 0 {
                        return Err(std::io::ErrorKind::WriteZero.into());
                    }
                    flow.activity.lock().unwrap().sent(count);
                    start += count;
                }
            }
        };
        let download = async {
            let mut buf = vec![0; 16384];
            loop {
                let n = br.read(&mut buf).await?;
                if n == 0 {
                    return aw.shutdown().await;
                }
                flow.activity.lock().unwrap().received(n);
                aw.write_all(&buf[..n]).await?;
            }
        };
        let result = tokio::select! {
            _=end.changed()=>return Ok((0,0)),
            r=async{tokio::try_join!(upload,download)}=>r
        };
        let state = flow.activity.lock().unwrap();
        if result.is_err() || state.received < 256 {
            self.hint.store(target, Ordering::Relaxed);
        }
        result.map(|_| (state.uploaded, state.received))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn disconnect_only_blocked_codex_on_old_session() {
        let links = Links::default();
        let make = |port, secs| {
            let (disconnect, rx) = watch::channel(false);
            let flow = Arc::new(Flow {
                target: port,
                activity: Mutex::new(Activity {
                    writing: Some(Instant::now() - Duration::from_secs(secs)),
                    ..Activity::new()
                }),
                disconnect,
            });
            links.flows.lock().unwrap().push(Arc::downgrade(&flow));
            (flow, rx)
        };
        let (old, a) = make(3000, 22);
        let (_live, b) = make(3000, 1);
        let (_other, c) = make(4000, 22);
        assert!(!links.inspect(3000, 0).blocked);
        assert!(links.inspect(3000, 10).blocked);
        let (thinking, d) = make(3000, 1);
        {
            let mut a = thinking.activity.lock().unwrap();
            a.sent(6000);
            a.pending = Some(Instant::now() - Duration::from_secs(90));
        }
        assert!(links.inspect(3000, 10).hint);
        assert!(!links.inspect(3000, 10).hint);
        links.reconnect(3000, true, 10);
        assert!(!*d.borrow());
        assert!(*a.borrow() && !*b.borrow() && !*c.borrow());
        drop(old);
        assert!(!links.inspect(3000, 10).blocked);
    }
    #[test]
    fn completed_request_and_keepalive_stay_idle() {
        let mut a = Activity::new();
        a.sent(8192);
        a.received(4096);
        a.sent(10);
        assert!(a.pending.is_none());
        assert!(!a.review_due(10) && !a.blocked(10));
        a.sent(500);
        a.pending = Some(Instant::now() - Duration::from_secs(14));
        a.sent(200);
        a.received(1);
        assert!(!a.review_due(10) && !a.blocked(10));
    }
    #[test]
    fn any_progress_cancels_blockage() {
        let mut a = Activity::new();
        let past = Some(Instant::now() - Duration::from_secs(12));
        a.writing = past;
        assert!(a.blocked(10) && !a.blocked(0));
        a.received(1);
        assert!(!a.blocked(10));
        a.writing = past;
        a.sent(1);
        assert!(!a.blocked(10));
    }
}
