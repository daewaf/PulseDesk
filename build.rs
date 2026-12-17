use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=assets/PulseDesk.ico");
    println!("cargo:rerun-if-changed=assets/PulseDesk.rc");
    let target = env::var("TARGET").unwrap();
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("PulseDesk.res");
    let status = find_msvc_tools::find(&target, "rc.exe")
        .unwrap_or_else(|| Command::new("rc.exe"))
        .args(["/nologo", "/fo"])
        .arg(&output)
        .arg("assets/PulseDesk.rc")
        .status()
        .expect("找不到 Windows SDK 资源编译器 rc.exe");
    assert!(status.success(), "PulseDesk 图标资源编译失败");
    println!("cargo:rustc-link-arg={}", output.display());
}
