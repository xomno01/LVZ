use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if kits_bin.is_dir() {
        let mut versions: Vec<PathBuf> = std::fs::read_dir(kits_bin)
            .ok()?
            .filter_map(|e| e.ok())
            .map(|e| e.path().join("x64").join("rc.exe"))
            .filter(|p| p.is_file())
            .collect();
        versions.sort();
        if let Some(latest) = versions.pop() {
            return Some(latest);
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=assets/lvz.rc");
    println!("cargo:rerun-if-changed=assets/lvz.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let rc_exe = find_rc_exe().expect("Could not locate Windows SDK rc.exe to embed assets/lvz.ico");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let res_path = out_dir.join("lvz.res");

    let output = Command::new(&rc_exe)
        .current_dir("assets")
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg("lvz.rc")
        .output()
        .unwrap_or_else(|e| panic!("Failed to invoke {}: {e}", rc_exe.display()));

    if !output.status.success() {
        panic!(
            "rc.exe failed ({})\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}
