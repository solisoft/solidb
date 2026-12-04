use std::fs;
use std::path::Path;

const GITHUB_API_RELEASES: &str = "https://api.github.com/repos/solisoft/solidb/releases";

/// What [`execute_with`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Updated {
    /// The latest release is not newer than this one: nothing was touched.
    AlreadyCurrent,
    /// These binaries were replaced, with the version installed.
    To(String, Vec<String>),
}

/// Update the binaries next to this one from the latest release.
/// `SOLIDB_UPDATE_URL` names another releases listing (a mirror, or a test
/// server: card #1187) than GitHub's.
pub fn execute() -> anyhow::Result<()> {
    let api =
        std::env::var("SOLIDB_UPDATE_URL").unwrap_or_else(|_| GITHUB_API_RELEASES.to_string());
    let current_exe = std::env::current_exe()?;
    let exe_dir = current_exe
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Cannot determine executable directory"))?;
    execute_with(&api, env!("CARGO_PKG_VERSION"), exe_dir).map(|_| ())
}

/// `x.y.z` as numbers, a pre-release suffix (`-rc1`) ignored; `None` when
/// it is not a version.
fn version_parts(v: &str) -> Option<Vec<u64>> {
    let v = v.strip_prefix('v').unwrap_or(v);
    let core = v.split(['-', '+']).next()?;
    core.split('.').map(|p| p.parse().ok()).collect()
}

/// Whether `latest` is a newer version than `current`. A version that does
/// not parse is newer only when it differs, as before.
fn is_newer(latest: &str, current: &str) -> bool {
    match (version_parts(latest), version_parts(current)) {
        (Some(l), Some(c)) => l > c,
        _ => latest != current,
    }
}

/// [`execute`] from the releases listing at `api`, for a binary of
/// `current_version` whose siblings live in `exe_dir`.
pub fn execute_with(api: &str, current_version: &str, exe_dir: &Path) -> anyhow::Result<Updated> {
    println!("Current version: v{}", current_version);
    println!("Checking for updates...");

    let client = reqwest::blocking::Client::builder()
        .user_agent("solidb-updater")
        .build()?;

    let releases: Vec<serde_json::Value> = client.get(api).send()?.error_for_status()?.json()?;

    let latest_release = releases
        .first()
        .ok_or_else(|| anyhow::anyhow!("No releases found"))?;

    let tag = latest_release["tag_name"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Could not read tag_name from release"))?;

    let latest_version = tag.strip_prefix('v').unwrap_or(tag);

    // Only forward: a build newer than the latest release (a build of main)
    // used to be "updated" to that older release (card #1187).
    if !is_newer(latest_version, current_version) {
        println!("Already up to date (v{}).", current_version);
        return Ok(Updated::AlreadyCurrent);
    }

    let is_prerelease = latest_release["prerelease"].as_bool().unwrap_or(false);
    if is_prerelease {
        println!(
            "Warning: Latest version v{} is a pre-release",
            latest_version
        );
    } else {
        println!("New version available: v{}", latest_version);
    }

    let asset_name = get_asset_name()?;
    let download_url = latest_release["assets"]
        .as_array()
        .and_then(|assets| {
            assets.iter().find_map(|a| {
                if a["name"].as_str() == Some(&asset_name) {
                    a["browser_download_url"].as_str().map(|s| s.to_string())
                } else {
                    None
                }
            })
        })
        .ok_or_else(|| {
            anyhow::anyhow!("No release asset found for this platform ({})", asset_name)
        })?;

    println!("Downloading {}...", asset_name);

    let response = client.get(&download_url).send()?.error_for_status()?;
    let bytes = response.bytes()?;

    let decoder = flate2::read::GzDecoder::new(&bytes[..]);
    let mut archive = tar::Archive::new(decoder);

    let tmp_dir = tempfile::tempdir_in(exe_dir)?;

    // Extract all binaries to temp dir
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let file_name = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("Invalid entry in archive"))?
            .to_owned();
        let dest = tmp_dir.path().join(&file_name);
        entry.unpack(&dest)?;
    }

    // Replace binaries
    let binaries = ["solidb", "solidb-dump", "solidb-restore"];
    let mut updated = Vec::new();
    for name in &binaries {
        let src = tmp_dir.path().join(name);
        if !src.exists() {
            continue;
        }
        let dest = exe_dir.join(name);
        replace_binary(&src, &dest)?;
        println!("  Updated {}", name);
        updated.push(name.to_string());
    }
    if updated.is_empty() {
        anyhow::bail!(
            "The release archive {} holds none of the binaries",
            asset_name
        );
    }

    println!("Successfully updated to v{}!", latest_version);
    Ok(Updated::To(latest_version.to_string(), updated))
}

fn get_asset_name() -> anyhow::Result<String> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;

    let os_str = match os {
        "linux" => "linux",
        "macos" => "darwin",
        _ => anyhow::bail!("Unsupported OS: {}", os),
    };

    let arch_str = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => anyhow::bail!("Unsupported architecture: {}", arch),
    };

    Ok(format!("solidb-{}-{}.tar.gz", os_str, arch_str))
}

fn replace_binary(src: &Path, dest: &Path) -> anyhow::Result<()> {
    let backup = dest.with_extension("old");

    // Move current binary out of the way (if it exists)
    if dest.exists() {
        fs::rename(dest, &backup)?;
    }

    // Move new binary into place
    match fs::rename(src, dest) {
        Ok(()) => {
            // Clean up backup
            let _ = fs::remove_file(&backup);
        }
        Err(e) => {
            // Restore backup on failure
            if backup.exists() {
                let _ = fs::rename(&backup, dest);
            }
            return Err(e.into());
        }
    }

    // Ensure executable permissions on Unix
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dest, fs::Permissions::from_mode(0o755))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// A release server on a free port: `/releases` lists one release of
    /// `tag` whose asset for this platform is `/asset.tar.gz`, holding
    /// `files`. Serves `requests` requests, then stops.
    fn release_server(
        tag: &str,
        files: &[(&str, &[u8])],
        asset: Option<&str>,
        requests: usize,
    ) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut archive = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut archive, flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            for (name, body) in files {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                // A name `tar::Builder` would refuse (`..`) is written raw.
                header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
                header.set_cksum();
                tar.append(&header, *body).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
        }
        let asset = asset
            .map(str::to_string)
            .unwrap_or_else(|| get_asset_name().unwrap());
        let listing = serde_json::json!([{
            "tag_name": tag,
            "prerelease": false,
            "assets": [{"name": asset, "browser_download_url": format!("{base}/asset.tar.gz")}],
        }])
        .to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(requests) {
                let mut stream = stream.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let body: Vec<u8> = if request.starts_with("GET /asset.tar.gz") {
                    archive.clone()
                } else {
                    listing.clone().into_bytes()
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        format!("{base}/releases")
    }

    #[test]
    fn versions_compare_by_number() {
        assert!(is_newer("3.4.0", "3.3.0"));
        assert!(is_newer("v3.10.0", "3.9.9"));
        assert!(!is_newer("3.3.0", "3.3.0"));
        assert!(!is_newer("3.2.9", "3.3.0"));
        assert!(is_newer("3.4.0-rc1", "3.3.0"));
        assert!(is_newer("nightly", "3.3.0"));
        assert!(!is_newer("nightly", "nightly"));
    }

    /// A newer release replaces the binaries it holds, executable, and
    /// nothing outside the directory: an entry named `../x` lands inside.
    #[test]
    fn a_newer_release_replaces_the_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let bin = outside.join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("solidb"), b"old server").unwrap();
        std::fs::write(bin.join("solidb-dump"), b"old dump").unwrap();
        let api = release_server(
            "v99.0.0",
            &[
                ("solidb", b"new server"),
                ("solidb-dump", b"new dump"),
                ("../escaped", b"x"),
            ],
            None,
            2,
        );
        let done = execute_with(&api, "3.3.0", &bin).unwrap();
        assert_eq!(
            done,
            Updated::To("99.0.0".into(), vec!["solidb".into(), "solidb-dump".into()])
        );
        assert_eq!(std::fs::read(bin.join("solidb")).unwrap(), b"new server");
        assert_eq!(std::fs::read(bin.join("solidb-dump")).unwrap(), b"new dump");
        assert!(
            !outside.join("escaped").exists(),
            "an entry escaped the directory"
        );
        assert!(!bin.join("solidb.old").exists(), "the backup is removed");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(bin.join("solidb"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }

    /// The same or an older release touches nothing: a build newer than the
    /// latest release is not taken back to it.
    #[test]
    fn an_older_or_equal_release_touches_nothing() {
        for (tag, current) in [("v3.3.0", "3.3.0"), ("v3.2.0", "3.3.0")] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("solidb"), b"mine").unwrap();
            let api = release_server(tag, &[("solidb", b"theirs")], None, 1);
            assert_eq!(
                execute_with(&api, current, dir.path()).unwrap(),
                Updated::AlreadyCurrent
            );
            assert_eq!(std::fs::read(dir.path().join("solidb")).unwrap(), b"mine");
        }
    }

    /// No asset for this platform, or an archive without a binary: an
    /// error, and nothing replaced.
    #[test]
    fn a_release_without_what_is_needed_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("solidb"), b"mine").unwrap();
        let api = release_server(
            "v99.0.0",
            &[("solidb", b"theirs")],
            Some("solidb-plan9-mips.tar.gz"),
            1,
        );
        let err = execute_with(&api, "3.3.0", dir.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("No release asset"), "{err}");
        let api = release_server("v99.0.0", &[("README", b"hello")], None, 2);
        let err = execute_with(&api, "3.3.0", dir.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("none of the binaries"), "{err}");
        assert_eq!(std::fs::read(dir.path().join("solidb")).unwrap(), b"mine");
    }
}
