use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    fs,
    os::windows::ffi::OsStrExt,
    path::PathBuf,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    Networking::WinInet::*,
    Security::Cryptography::*,
    Storage::FileSystem::*,
    System::{Registry::*, Threading::*},
};

pub fn home() -> PathBuf {
    std::env::var_os("PULSEDESK_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap()).join("PulseDesk")
        })
}
pub fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}
fn protect(src: &[u8], encode: bool) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: src.len().try_into()?,
        pbData: src.as_ptr() as _,
    };
    unsafe {
        let mut out = std::mem::zeroed();
        let ok = if encode {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        ensure!(ok != 0, "当前 Windows 账户无法读写加密配置");
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData as _);
        Ok(bytes)
    }
}
pub fn save(key: &str, data: &impl Serialize) -> Result<()> {
    let buf = protect(&serde_json::to_vec(data)?, true)?;
    fs::create_dir_all(home())?;
    let dst = home().join(key);
    let tmp = home().join(format!("{key}.{}.new", std::process::id()));
    fs::write(&tmp, &buf)?;
    ensure!(
        unsafe {
            MoveFileExW(
                wide(&tmp).as_ptr(),
                wide(&dst).as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } != 0,
        "无法替换本地配置"
    );
    Ok(())
}
pub fn read<T: DeserializeOwned>(key: &str) -> Result<T> {
    Ok(serde_json::from_slice(&protect(
        &fs::read(home().join(key))?,
        false,
    )?)?)
}

const INET: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
const NAMES: [&str; 4] = [
    "ProxyEnable",
    "ProxyServer",
    "ProxyOverride",
    "AutoConfigURL",
];
const RECOVERY: &str = "system-proxy.dpapi";
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Entry(u32, Vec<u8>);
type Snapshot = Vec<Option<Entry>>;
struct Reg(HKEY);
impl Drop for Reg {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}
fn value(s: &str) -> Entry {
    Entry(
        REG_SZ,
        wide(s).into_iter().flat_map(u16::to_le_bytes).collect(),
    )
}
impl Reg {
    fn open(path: &str, write: bool) -> Result<Self> {
        let mut h = null_mut();
        let access = KEY_QUERY_VALUE | if write { KEY_SET_VALUE } else { 0 };
        ensure!(
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wide(path).as_ptr(), 0, access, &mut h) }
                == 0,
            "Windows 代理设置不可用"
        );
        Ok(Self(h))
    }
    fn snapshot(&self) -> Result<Snapshot> {
        let mut vals = vec![];
        for key in NAMES {
            let mut bytes = vec![0u8; 131072];
            let mut n = bytes.len() as u32;
            let mut ty = 0;
            let rc = unsafe {
                RegGetValueW(
                    self.0,
                    null(),
                    wide(key).as_ptr(),
                    RRF_RT_ANY | RRF_NOEXPAND,
                    &mut ty,
                    bytes.as_mut_ptr() as _,
                    &mut n,
                )
            };
            if rc == ERROR_FILE_NOT_FOUND {
                vals.push(None);
                continue;
            }
            ensure!(rc == 0, "无法读取 Windows 代理字段 {key}");
            bytes.truncate(n as usize);
            vals.push(Some(Entry(ty, bytes)));
        }
        Ok(vals)
    }
    fn apply(&self, state: &Snapshot, notify: bool) -> Result<()> {
        ensure!(state.len() == 4, "代理快照损坏");
        for i in [1, 2, 3, 0] {
            let name = wide(NAMES[i]);
            let rc = unsafe {
                match &state[i] {
                    Some(v) => RegSetValueExW(
                        self.0,
                        name.as_ptr(),
                        0,
                        v.0,
                        v.1.as_ptr(),
                        v.1.len() as u32,
                    ),
                    None => RegDeleteValueW(self.0, name.as_ptr()),
                }
            };
            ensure!(
                rc == 0 || (rc == ERROR_FILE_NOT_FOUND && state[i].is_none()),
                "无法设置 {}",
                NAMES[i]
            );
        }
        if notify {
            unsafe {
                InternetSetOptionW(null(), INTERNET_OPTION_SETTINGS_CHANGED, null(), 0);
                InternetSetOptionW(null(), INTERNET_OPTION_REFRESH, null(), 0);
            }
        }
        Ok(())
    }
}
#[derive(Serialize, Deserialize)]
struct Lease {
    previous: Snapshot,
    ours: Snapshot,
    pid: u32,
}
fn desired(port: u16, bypass: &str) -> Snapshot {
    vec![
        Some(Entry(REG_DWORD, 1u32.to_le_bytes().to_vec())),
        Some(value(&format!("127.0.0.1:{port}"))),
        Some(value(bypass)),
        None,
    ]
}
pub fn local_proxy() -> Option<u16> {
    let values = Reg::open(INET, false).ok()?.snapshot().ok()?;
    if values[0] != Some(Entry(REG_DWORD, 1u32.to_le_bytes().to_vec())) {
        return None;
    }
    let raw = &values[1].as_ref()?.1;
    let s = String::from_utf16(
        &raw.chunks_exact(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .collect::<Vec<_>>(),
    )
    .ok()?;
    let address = s
        .trim_end_matches('\0')
        .parse::<std::net::SocketAddr>()
        .ok()?;
    (address.ip() == std::net::Ipv4Addr::LOCALHOST && address.port() != 0).then_some(address.port())
}
pub fn owned() -> bool {
    let Ok(l) = read::<Lease>(RECOVERY) else {
        return false;
    };
    l.pid == std::process::id()
        && Reg::open(INET, false)
            .and_then(|x| x.snapshot())
            .is_ok_and(|v| v == l.ours)
}
pub fn enable(port: u16, bypass: &str) -> Result<()> {
    use std::os::windows::process::CommandExt;
    if owned() {
        return Ok(());
    }
    let reg = Reg::open(INET, true)?;
    let l = Lease {
        previous: reg.snapshot()?,
        ours: desired(port, bypass),
        pid: std::process::id(),
    };
    save(RECOVERY, &l)?;
    let _guard = std::process::Command::new(std::env::current_exe()?)
        .args(["--watch", &l.pid.to_string()])
        .creation_flags(crate::catalog::HIDDEN)
        .spawn()
        .context("无法启动代理恢复进程")?;
    if reg.apply(&l.ours, true).is_err() || !owned() {
        reg.apply(&l.previous, true)?;
        let _ = fs::remove_file(home().join(RECOVERY));
        bail!("写入未生效，已回退系统代理")
    }
    Ok(())
}
pub fn restore(pid: Option<u32>) -> Result<()> {
    if !home().join(RECOVERY).exists() {
        return Ok(());
    }
    let l = read::<Lease>(RECOVERY)?;
    if pid.is_some_and(|x| x != l.pid) {
        return Ok(());
    }
    let reg = Reg::open(INET, true)?;
    let cur = reg.snapshot()?;
    if cur == l.ours {
        reg.apply(&l.previous, true)?
    } else if cur[1] == l.ours[1] {
        // Another app changed individual fields. Preserve those edits.
        let merged = cur
            .iter()
            .enumerate()
            .map(|(i, v)| {
                if *v == l.ours[i] {
                    l.previous[i].clone()
                } else {
                    v.clone()
                }
            })
            .collect();
        reg.apply(&merged, true)?;
    }
    if read::<Lease>(RECOVERY).is_ok_and(|a| a.pid == l.pid) {
        let _ = fs::remove_file(home().join(RECOVERY));
    }
    Ok(())
}
pub fn watch(pid: u32) {
    if !read::<Lease>(RECOVERY).is_ok_and(|s| s.pid == pid) {
        return;
    }
    unsafe {
        let h = OpenProcess(0x00100000, 0, pid);
        if !h.is_null() {
            loop {
                if WaitForSingleObject(h, 1500) == WAIT_OBJECT_0 {
                    break;
                }
                if !home().join(RECOVERY).exists() {
                    CloseHandle(h);
                    return;
                }
            }
            CloseHandle(h);
        }
    }
    let _ = restore(Some(pid));
}
pub struct Single(HANDLE);
impl Drop for Single {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
pub fn lock() -> Result<Single> {
    unsafe {
        let h = CreateMutexW(null(), 0, wide(r"Local\PulseDesk.Gui.2").as_ptr());
        ensure!(!h.is_null(), "无法创建实例锁");
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(h);
            bail!("PulseDesk 已在运行，请查看任务栏或托盘。")
        }
        Ok(Single(h))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secrets() {
        let b = protect(b"demo secret", true).unwrap();
        assert_ne!(b, b"demo secret");
        assert_eq!(protect(&b, false).unwrap(), b"demo secret");
    }
    #[test]
    fn proxy_roundtrip() {
        let path = format!(r"Software\PulseDesk-RegistryTest-{}", std::process::id());
        let mut h = null_mut();
        unsafe {
            assert_eq!(
                RegCreateKeyW(HKEY_CURRENT_USER, wide(&path).as_ptr(), &mut h),
                0
            );
            RegCloseKey(h);
        }
        let k = Reg::open(&path, true).unwrap();
        let before = vec![
            None,
            Some(value("original")),
            None,
            Some(value("https://example.invalid/pac")),
        ];
        let applied = desired(10818, "<local>;127.*");
        k.apply(&before, false).unwrap();
        let snapshot = k.snapshot().unwrap();
        assert_eq!(snapshot, before);
        k.apply(&applied, false).unwrap();
        assert_eq!(k.snapshot().unwrap(), applied);
        k.apply(&snapshot, false).unwrap();
        assert_eq!(k.snapshot().unwrap(), before);
        drop(k);
        unsafe {
            RegDeleteKeyW(HKEY_CURRENT_USER, wide(&path).as_ptr());
        }
    }
}
