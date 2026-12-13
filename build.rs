use std::{path::Path, process::Command};

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn main() {
    // A source archive may itself be unpacked in another project's checkout.
    let mut revision = String::from("unknown");
    let mut state = "unknown";
    for input in ["build.rs", "src", "crates", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={input}");
    }
    if Path::new(".git").exists() {
        for name in ["HEAD", "index", "packed-refs"] {
            if let Some(path) =
                git(&["rev-parse", "--git-path", name]).filter(|p| Path::new(p).exists())
            {
                println!("cargo:rerun-if-changed={path}");
            }
        }
        if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
            if let Some(path) = git(&["rev-parse", "--git-path", &branch]) {
                println!("cargo:rerun-if-changed={path}");
            }
        }
        if let Some(head) = git(&["rev-parse", "--verify", "HEAD"])
            .filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            revision = head;
            state = match git(&[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--",
                "src",
                "crates",
                "build.rs",
                "Cargo.toml",
                "Cargo.lock",
            ]) {
                Some(s) if s.is_empty() => "clean",
                Some(_) => "dirty",
                None => "unknown",
            };
        }
    }
    println!("cargo:rustc-env=SOLIDB_BUILD_REVISION={revision}");
    println!("cargo:rustc-env=SOLIDB_BUILD_STATE={state}");
}
