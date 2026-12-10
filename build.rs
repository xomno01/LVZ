use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn parse_sdk_version_tuple(name: &str) -> Option<Vec<u32>> {
    let mut parts = Vec::new();
    for seg in name.split('.') {
        let num = seg.parse::<u32>().ok()?;
        parts.push(num);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

fn preferred_rc_arches() -> &'static [&'static str] {
    match env::consts::ARCH {
        "aarch64" => &["arm64", "x64", "x86"],
        "x86" => &["x86", "x64", "arm64"],
        _ => &["x64", "arm64", "x86"],
    }
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let mut kit_roots = Vec::new();
    if let Ok(pf86) = env::var("ProgramFiles(x86)") {
        kit_roots.push(PathBuf::from(pf86).join("Windows Kits").join("10").join("bin"));
    }
    let default_kits = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if !kit_roots.iter().any(|p| p == &default_kits) {
        kit_roots.push(default_kits);
    }

    let arches = preferred_rc_arches();
    let mut candidates: Vec<(Vec<u32>, PathBuf)> = Vec::new();
    for kits_bin in kit_roots {
        if !kits_bin.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&kits_bin) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir_path = entry.path();
            if !dir_path.is_dir() {
                continue;
            }
            let Some(dir_name) = dir_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(ver) = parse_sdk_version_tuple(dir_name) else {
                continue;
            };
            for arch in arches {
                let rc = dir_path.join(arch).join("rc.exe");
                if rc.is_file() {
                    candidates.push((ver, rc));
                    break;
                }
            }
        }
    }

    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    candidates.pop().map(|(_, path)| path)
}

fn main() {
    println!("cargo:rerun-if-changed=assets/lvz.rc");
    println!("cargo:rerun-if-changed=assets/lvz.ico");
    println!("cargo:rerun-if-changed=assets/lvz.manifest");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let rc_exe = find_rc_exe().expect("Could not locate Windows SDK rc.exe to embed assets/lvz.ico");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let res_path = out_dir.join("lvz.res");

    let output = Command::new(&rc_exe)
        .current_dir(Path::new("assets"))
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
