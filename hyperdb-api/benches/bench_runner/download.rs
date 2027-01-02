// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Downloads, SHA-256 verification, path normalization, datasets, and PyPI `hyperd` resolution.

use std::collections::BTreeSet;
use std::env;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::config::{
    CliArgs, EffectiveRunConfig, HyperdSpec, SuiteConfig, resolve_dataset_entry_filename,
};
use crate::report::first_line;

const HASH_CHUNK_BYTES: usize = 64 * 1024;

pub(crate) fn is_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

pub(crate) fn url_basename(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let base = without_query
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("download.bin");
    let sanitized = sanitize_filename(base);
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "download.bin".to_string()
    } else {
        sanitized
    }
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

pub(crate) fn compute_sha256(path: &Path) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|e| format!("failed to open '{}' for hashing: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; HASH_CHUNK_BYTES];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed to read '{}' for hashing: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

pub(crate) fn verify_sha256(path: &Path, expected: &str) -> Result<(), String> {
    let expected = expected.trim().to_ascii_lowercase();
    if expected.is_empty() {
        return Ok(());
    }
    let actual = compute_sha256(path)?;
    if actual != expected {
        return Err(format!(
            "SHA-256 mismatch for '{}': expected {expected}, got {actual}",
            path.display()
        ));
    }
    Ok(())
}

pub(crate) fn download_file(
    url: &str,
    dest: &Path,
    expected_sha256: &str,
    license_notice: &str,
) -> Result<(), String> {
    if !license_notice.is_empty() {
        eprintln!("NOTICE: {license_notice}");
    }
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory '{}': {e}", parent.display()))?;
    }
    let part_path = dest.with_file_name(format!(
        "{}.part",
        dest.file_name().and_then(|s| s.to_str()).unwrap_or("file")
    ));
    // Recover cleanly if a previous run finished downloading .part before renaming.
    if part_path.is_file()
        && !expected_sha256.trim().is_empty()
        && verify_sha256(&part_path, expected_sha256).is_ok()
    {
        println!(
            "Reusing verified partial download '{}' -> {}",
            part_path.display(),
            dest.display()
        );
    } else {
        println!("Downloading {url} -> {}", dest.display());
        let status = Command::new("curl")
            .args([
                "-fSL",
                "-C",
                "-",
                "--proto",
                "=http,https",
                "--proto-redir",
                "=http,https",
                "-o",
            ])
            .arg(&part_path)
            .arg("--")
            .arg(url)
            .status()
            .map_err(|e| format!("failed to run curl for {url}: {e}"))?;
        if !status.success() {
            let hint = match status.code() {
                Some(22 | 33 | 36) => {
                    format!(
                        "; if resuming is stuck, delete '{}' and retry",
                        part_path.display()
                    )
                }
                _ => format!(
                    "; partial file left at '{}' for resume",
                    part_path.display()
                ),
            };
            return Err(format!(
                "curl failed downloading {url} (exit {status}){hint}"
            ));
        }
        if !expected_sha256.trim().is_empty() {
            println!("Verifying SHA-256 of {} ...", dest.display());
            if let Err(e) = verify_sha256(&part_path, expected_sha256) {
                let _ = fs::remove_file(&part_path);
                return Err(e);
            }
        }
    }
    #[cfg(windows)]
    if dest.exists() {
        fs::remove_file(dest)
            .map_err(|e| format!("failed to replace '{}': {e}", dest.display()))?;
    }
    fs::rename(&part_path, dest).map_err(|e| {
        format!(
            "failed to move '{}' to '{}': {e}",
            part_path.display(),
            dest.display()
        )
    })?;
    Ok(())
}

pub(crate) fn resolve_sql_file(
    spec: &str,
    expected_sha256: &str,
    default_filename: &str,
    suite_dir: &Path,
    sql_dir: &Path,
    allow_download: bool,
    license_notice: &str,
) -> Result<PathBuf, String> {
    if is_url(spec) {
        let dest = sql_dir.join(default_filename);
        if !dest.is_file() {
            if !allow_download {
                return Err(format!(
                    "remote SQL not yet downloaded: {}\n  Pass --download to fetch it into '{}'.",
                    spec,
                    dest.display()
                ));
            }
            download_file(spec, &dest, expected_sha256, license_notice)?;
        } else if !expected_sha256.trim().is_empty() {
            verify_sha256(&dest, expected_sha256)?;
        }
        return Ok(dest);
    }

    let raw = Path::new(spec);
    let path = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        suite_dir.join(raw)
    };
    if !path.is_file() {
        return Err(format!("SQL file not found: {}", path.display()));
    }
    if !expected_sha256.trim().is_empty() {
        verify_sha256(&path, expected_sha256)?;
    }
    Ok(path)
}

pub(crate) fn resolve_dataset_file(
    suite: &SuiteConfig,
    cli: &CliArgs,
    eff: &EffectiveRunConfig,
) -> Result<(Option<PathBuf>, bool), String> {
    // Returns (optional_path, was_downloaded_this_run).
    if let Some(override_path) = &cli.data_override {
        if !override_path.is_file() {
            return Err(format!(
                "--data file not found: {}",
                override_path.display()
            ));
        }
        return Ok((Some(override_path.clone()), false));
    }

    if !suite.dataset.path.is_empty() {
        let raw = Path::new(&suite.dataset.path);
        let p = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            eff.suite_dir.join(raw)
        };
        if !p.is_file() {
            return Err(format!("dataset file not found: {}", p.display()));
        }
        if !suite.dataset.sha256.trim().is_empty() {
            verify_sha256(&p, &suite.dataset.sha256)?;
        }
        return Ok((Some(p), false));
    }

    if !suite.dataset.url.is_empty() {
        let fname = if suite.dataset.filename.is_empty() {
            url_basename(&suite.dataset.url)
        } else {
            suite.dataset.filename.clone()
        };
        let dest = eff.data_dir.join(fname);
        if dest.is_file() {
            if !suite.dataset.sha256.trim().is_empty() {
                verify_sha256(&dest, &suite.dataset.sha256)?;
            }
            return Ok((Some(dest), false));
        }
        if !cli.download {
            return Err(format!(
                "dataset not yet downloaded: {}\n  Pass --download to fetch it into '{}', or provide --data <PATH>.",
                suite.dataset.url,
                dest.display()
            ));
        }
        download_file(
            &suite.dataset.url,
            &dest,
            &suite.dataset.sha256,
            &suite.meta.license_notice,
        )?;
        return Ok((Some(dest), true));
    }

    Ok((None, false))
}

pub(crate) fn path_to_str(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("non-UTF-8 path is not supported: {}", path.display()))
}

pub(crate) fn path_for_hyperd(canonical: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = canonical.to_str() {
            let normalized = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                format!("//{}", rest.replace('\\', "/"))
            } else {
                let stripped = s.strip_prefix(r"\\?\").unwrap_or(s);
                stripped.replace('\\', "/")
            };
            return PathBuf::from(normalized);
        }
    }
    canonical
}

pub(crate) fn detect_hyperd_version(path: &Path) -> String {
    match Command::new(path).arg("--version").output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = match first_line(&stdout) {
                "" => first_line(&stderr),
                l => l,
            };
            if line.is_empty() {
                "unknown".to_string()
            } else {
                line.strip_prefix("Hyper version ")
                    .unwrap_or(line)
                    .to_string()
            }
        }
        Err(err) => format!("unknown ({err})"),
    }
}

pub(crate) fn resolve_hyperd_path(spec: &HyperdSpec) -> Result<PathBuf, String> {
    let p = &spec.path;
    if p.is_dir() {
        let exe = if cfg!(windows) {
            "hyperd.exe"
        } else {
            "hyperd"
        };
        let candidate = p.join(exe);
        if candidate.is_file() {
            return Ok(candidate);
        }
        return Err(format!(
            "directory '{}' does not contain {exe}",
            p.display()
        ));
    }
    if p.is_file() {
        return Ok(p.clone());
    }
    Err(format!("hyperd binary not found: {}", p.display()))
}

pub(crate) fn default_hyperd_spec() -> Result<HyperdSpec, String> {
    if let Ok(env_path) = env::var("HYPERD_PATH")
        && !env_path.is_empty()
    {
        return Ok(HyperdSpec {
            label: None,
            path: resolve_hyperd_path(&HyperdSpec {
                label: None,
                path: PathBuf::from(env_path),
            })?,
        });
    }
    let cwd = env::current_dir().map_err(|e| e.to_string())?;
    let exe = if cfg!(windows) {
        "hyperd.exe"
    } else {
        "hyperd"
    };
    let mut dir = cwd.as_path();
    loop {
        let candidate = dir.join(".hyperd").join("current").join(exe);
        if candidate.is_file() {
            return Ok(HyperdSpec {
                label: None,
                path: candidate,
            });
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break,
        }
    }
    Err("could not locate hyperd; pass --hyperd <PATH> or set HYPERD_PATH".to_string())
}

fn hyperd_executable_name() -> &'static str {
    if cfg!(windows) {
        "hyperd.exe"
    } else {
        "hyperd"
    }
}

fn find_cached_hyperd_version(version: &str, work_dir: &Path) -> Option<PathBuf> {
    let exe = hyperd_executable_name();
    if let Ok(cwd) = env::current_dir() {
        let mut dir = cwd.as_path();
        loop {
            let candidate = dir.join(".hyperd").join(version).join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
            match dir.parent() {
                Some(parent) => dir = parent,
                None => break,
            }
        }
    }
    let work_candidate = work_dir.join("hyperd").join(version).join(exe);
    if work_candidate.is_file() {
        return Some(work_candidate);
    }
    None
}

fn wheel_matches_platform(filename: &str, os: &str, arch: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    if !Path::new(&lower)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("whl"))
    {
        return false;
    }
    match (os, arch) {
        ("macos", "aarch64") => lower.contains("macosx_") && lower.contains("arm64"),
        ("macos", "x86_64") => lower.contains("macosx_") && lower.contains("x86_64"),
        ("linux", "x86_64") => lower.contains("linux") && lower.contains("x86_64"),
        ("linux", "aarch64") => lower.contains("linux") && lower.contains("aarch64"),
        ("windows", "x86_64") => lower.contains("win_amd64"),
        _ => false,
    }
}

fn select_pypi_wheel_for_platform(
    pypi_json: &str,
    os: &str,
    arch: &str,
) -> Result<(String, String, String), String> {
    let parsed: serde_json::Value = serde_json::from_str(pypi_json)
        .map_err(|e| format!("failed to parse PyPI JSON response: {e}"))?;
    let urls = parsed
        .get("urls")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "PyPI JSON response missing 'urls' array".to_string())?;
    for entry in urls {
        let Some(filename) = entry.get("filename").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if !wheel_matches_platform(filename, os, arch) {
            continue;
        }
        let url = entry
            .get("url")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("PyPI entry for '{filename}' missing 'url'"))?;
        let sha256 = entry
            .get("digests")
            .and_then(|d| d.get("sha256"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("PyPI entry for '{filename}' missing 'digests.sha256'"))?;
        return Ok((filename.to_string(), url.to_string(), sha256.to_string()));
    }
    Err(format!(
        "no matching wheel found on PyPI for platform {os}-{arch}"
    ))
}

fn strip_hyper_wheel_prefix(path: &Path) -> Option<PathBuf> {
    let mut comps = path.components();
    let first = comps.next()?;
    let (a, b) = if first.as_os_str() == "lib" || first.as_os_str() == "bin" {
        (first, comps.next()?)
    } else {
        (comps.next()?, comps.next()?)
    };
    if (a.as_os_str() == "lib" || a.as_os_str() == "bin") && b.as_os_str() == "hyper" {
        Some(comps.as_path().to_path_buf())
    } else {
        None
    }
}

fn extract_hyperd_wheel(whl_path: &Path, dest_dir: &Path) -> Result<(), String> {
    let file = File::open(whl_path)
        .map_err(|e| format!("failed to open wheel '{}': {e}", whl_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("failed to read wheel zip '{}': {e}", whl_path.display()))?;
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("failed to create '{}': {e}", dest_dir.display()))?;

    let mut found_hyperd = false;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("failed to read zip entry {i}: {e}"))?;
        let Some(enclosed) = entry.enclosed_name() else {
            continue;
        };
        let Some(rel) = strip_hyper_wheel_prefix(&enclosed) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let out_path = dest_dir.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("failed to create '{}': {e}", out_path.display()))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create '{}': {e}", parent.display()))?;
        }
        let mut out = File::create(&out_path)
            .map_err(|e| format!("failed to create '{}': {e}", out_path.display()))?;
        std::io::copy(&mut entry, &mut out)
            .map_err(|e| format!("failed to extract '{}': {e}", out_path.display()))?;

        let is_exe = rel
            .file_name()
            .is_some_and(|n| n == "hyperd" || n == "hyperd.exe");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = entry.unix_mode() {
                let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode));
            } else if is_exe {
                let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(0o755));
            }
        }
        if is_exe {
            found_hyperd = true;
        }
    }

    if !found_hyperd {
        return Err(format!(
            "wheel '{}' did not contain a hyperd executable under lib/hyper or bin/hyper",
            whl_path.display()
        ));
    }
    Ok(())
}

pub(crate) fn resolve_hyperd_version(
    version: &str,
    work_dir: &Path,
    allow_download: bool,
) -> Result<PathBuf, String> {
    if let Some(cached) = find_cached_hyperd_version(version, work_dir) {
        return Ok(cached);
    }
    let hyperd_root = work_dir.join("hyperd");
    let dest_dir = hyperd_root.join(version);
    if !allow_download {
        return Err(format!(
            "hyperd version '{version}' is not cached (checked .hyperd/{version}/ and {}).\n  Pass --download to fetch it from PyPI.",
            dest_dir.display()
        ));
    }

    let api_url = format!("https://pypi.org/pypi/tableauhyperapi/{version}/json");
    println!("Fetching metadata: {api_url}");
    let output = Command::new("curl")
        .args(["-fsSL", &api_url])
        .output()
        .map_err(|e| format!("failed to run curl for '{api_url}': {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "failed to query PyPI for tableauhyperapi {version} (exit {}): {}",
            output.status,
            stderr.trim()
        ));
    }
    let json = String::from_utf8(output.stdout)
        .map_err(|e| format!("non-UTF-8 PyPI JSON response for {version}: {e}"))?;
    let (filename, wheel_url, sha256) =
        select_pypi_wheel_for_platform(&json, env::consts::OS, env::consts::ARCH)?;

    let dl_tmp = TempDir::new().map_err(|e| format!("failed to create download temp dir: {e}"))?;
    let whl_path = dl_tmp.path().join(&filename);
    download_file(&wheel_url, &whl_path, &sha256, "")?;

    fs::create_dir_all(&hyperd_root)
        .map_err(|e| format!("failed to create '{}': {e}", hyperd_root.display()))?;
    let stage = TempDir::new_in(&hyperd_root).map_err(|e| {
        format!(
            "failed to create staging dir in '{}': {e}",
            hyperd_root.display()
        )
    })?;
    println!("Extracting hyperd {version} -> {}", dest_dir.display());
    extract_hyperd_wheel(&whl_path, stage.path())?;

    if dest_dir.exists() {
        fs::remove_dir_all(&dest_dir)
            .map_err(|e| format!("failed to replace '{}': {e}", dest_dir.display()))?;
    }
    let stage_path = stage.keep();
    if let Err(e) = fs::rename(&stage_path, &dest_dir) {
        let _ = fs::remove_dir_all(&stage_path);
        return Err(format!(
            "failed to move extracted hyperd into '{}': {e}",
            dest_dir.display()
        ));
    }

    let exe_path = dest_dir.join(hyperd_executable_name());
    if !exe_path.is_file() {
        return Err(format!(
            "extracted hyperd binary missing at '{}'",
            exe_path.display()
        ));
    }
    Ok(exe_path)
}

pub(crate) fn sanitize_filename(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn write_file_with_dirs(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory '{}': {e}", parent.display()))?;
    }
    fs::write(path, content).map_err(|e| format!("failed to write '{}': {e}", path.display()))
}

pub(crate) fn resolve_dataset_files(
    suite: &SuiteConfig,
    cli: &CliArgs,
    eff: &EffectiveRunConfig,
) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let mut downloaded = Vec::new();
    let mut seen_names = BTreeSet::new();
    let mut resolved_dir: Option<PathBuf> = cli.data_dir_override.clone();

    let mut check_single_dir = |file_path: &Path, entry_idx: usize| -> Result<(), String> {
        let abs = fs::canonicalize(file_path)
            .map_err(|e| format!("cannot resolve dataset file '{}': {e}", file_path.display()))?;
        let parent = abs
            .parent()
            .ok_or_else(|| format!("dataset file '{}' has no parent directory", abs.display()))?
            .to_path_buf();
        if let Some(prev) = &resolved_dir {
            if prev != &parent {
                return Err(format!(
                    "[[dataset.files]] entry {entry_idx} ('{}') is in '{}', but previous entries are in '{}'; all files must share one directory because {{data_dir}} expands to a single directory",
                    file_path.display(),
                    parent.display(),
                    prev.display()
                ));
            }
        } else {
            resolved_dir = Some(parent);
        }
        Ok(())
    };

    for (i, df) in suite.dataset.files.iter().enumerate() {
        let fname = resolve_dataset_entry_filename(df)
            .ok_or_else(|| format!("dataset.files[{i}] has no resolvable filename"))?;
        if !seen_names.insert(fname.clone()) {
            return Err(format!(
                "duplicate dataset filename '{fname}' in [[dataset.files]] (entry {i})"
            ));
        }

        if let Some(dir_override) = &cli.data_dir_override {
            let p = dir_override.join(&fname);
            if !p.is_file() {
                return Err(format!(
                    "expected dataset file not found under --data-dir: {}",
                    p.display()
                ));
            }
            if !df.sha256.trim().is_empty() {
                verify_sha256(&p, &df.sha256)?;
            }
            continue;
        }

        if !df.path.is_empty() {
            let raw = Path::new(&df.path);
            let p = if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                eff.suite_dir.join(raw)
            };
            if !p.is_file() {
                return Err(format!("dataset file not found: {}", p.display()));
            }
            if !df.sha256.trim().is_empty() {
                verify_sha256(&p, &df.sha256)?;
            }
            check_single_dir(&p, i)?;
            continue;
        }

        let dest = eff.data_dir.join(&fname);
        if dest.is_file() {
            if !df.sha256.trim().is_empty() {
                verify_sha256(&dest, &df.sha256)?;
            }
            check_single_dir(&dest, i)?;
            continue;
        }
        if df.url.is_empty() {
            return Err(format!(
                "dataset file not found: {} (and no url configured)",
                dest.display()
            ));
        }
        if !cli.download {
            return Err(format!(
                "dataset file not yet downloaded: {}\n  Pass --download to fetch it into '{}', or provide --data-dir <DIR>.",
                df.url,
                dest.display()
            ));
        }
        download_file(&df.url, &dest, &df.sha256, &suite.meta.license_notice)?;
        downloaded.push(dest.clone());
        check_single_dir(&dest, i)?;
    }

    Ok((
        resolved_dir.unwrap_or_else(|| eff.data_dir.clone()),
        downloaded,
    ))
}

/// Directory a generator's output is cached in: `<data_dir>/sf<scale_factor>`.
pub(crate) fn generator_output_dir(eff: &EffectiveRunConfig) -> Option<PathBuf> {
    eff.scale_factor
        .as_ref()
        .map(|sf| eff.data_dir.join(format!("sf{sf}")))
}

/// Marker written only after a generator run fully succeeds, so an interrupted
/// run (Ctrl-C, disk full) is never mistaken for a complete cache.
const GENERATOR_MARKER: &str = ".generated";

fn generator_is_cached(dir: &Path, outputs: &[String]) -> bool {
    dir.join(GENERATOR_MARKER).is_file() && outputs.iter().all(|o| dir.join(o).is_file())
}

fn substitute_generator_args(args: &[String], scale_factor: &str, output_dir: &str) -> Vec<String> {
    args.iter()
        .map(|a| {
            a.replace("{scale_factor}", scale_factor)
                .replace("{output_dir}", output_dir)
        })
        .collect()
}

/// Finds `command` on `PATH`, falling back to `$CARGO_HOME/bin` (or
/// `~/.cargo/bin`) because `cargo install` targets often aren't on `PATH`.
fn find_generator_tool(command: &str) -> Option<PathBuf> {
    let direct = Path::new(command);
    if direct.components().count() > 1 {
        return direct.is_file().then(|| direct.to_path_buf());
    }
    let exe = if cfg!(windows) {
        format!("{command}.exe")
    } else {
        command.to_string()
    };
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(ch) = env::var_os("CARGO_HOME") {
        dirs.push(PathBuf::from(ch).join("bin"));
    } else if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
        dirs.push(PathBuf::from(home).join(".cargo").join("bin"));
    }
    dirs.into_iter().map(|d| d.join(&exe)).find(|p| p.is_file())
}

/// Ensures the generator's output for the effective scale factor exists and
/// returns the directory holding it (the `{data_dir}` for setup SQL).
///
/// Cached output is reused offline. Generating — and installing a missing
/// tool with `cargo install --locked` — only happens with `--download`.
pub(crate) fn resolve_generated_dataset(
    suite: &SuiteConfig,
    cli: &CliArgs,
    eff: &EffectiveRunConfig,
) -> Result<PathBuf, String> {
    let g = suite
        .dataset
        .generator
        .as_ref()
        .ok_or("no [dataset.generator] configured")?;
    let sf = eff
        .scale_factor
        .as_deref()
        .ok_or("scale factor not resolved")?;
    let dir = generator_output_dir(eff).ok_or("scale factor not resolved")?;

    if generator_is_cached(&dir, &g.outputs) {
        println!("Using cached generated dataset: {}", dir.display());
        return Ok(dir);
    }
    if !cli.download {
        return Err(format!(
            "generated dataset for scale factor {sf} not found in '{}'.\n  Pass --download to generate it with '{}' (installing the tool if needed), or provide --data-dir <DIR>.",
            dir.display(),
            g.command
        ));
    }

    let tool = match find_generator_tool(&g.command) {
        Some(t) => t,
        None if !g.install_crate.is_empty() => {
            println!(
                "Generator '{}' not found; installing crate '{}' with cargo install --locked ...",
                g.command, g.install_crate
            );
            let status = Command::new("cargo")
                .args(["install", "--locked", &g.install_crate])
                .status()
                .map_err(|e| format!("failed to run cargo install {}: {e}", g.install_crate))?;
            if !status.success() {
                return Err(format!(
                    "cargo install {} failed ({status})",
                    g.install_crate
                ));
            }
            find_generator_tool(&g.command).ok_or_else(|| {
                format!(
                    "installed '{}' but '{}' is still not on PATH or in ~/.cargo/bin",
                    g.install_crate, g.command
                )
            })?
        }
        None => {
            return Err(format!(
                "generator tool '{}' not found on PATH or in ~/.cargo/bin",
                g.command
            ));
        }
    };

    // Start from an empty directory so stale partial output can't leak in.
    if dir.exists() {
        fs::remove_dir_all(&dir)
            .map_err(|e| format!("failed to clear '{}': {e}", dir.display()))?;
    }
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create '{}': {e}", dir.display()))?;
    let dir_str = path_to_str(&dir)?.to_string();
    let args = substitute_generator_args(&g.args, sf, &dir_str);
    println!(
        "Generating dataset (scale factor {sf}): {} {}",
        tool.display(),
        args.join(" ")
    );
    let started = std::time::Instant::now();
    let status = Command::new(&tool)
        .args(&args)
        .status()
        .map_err(|e| format!("failed to run '{}': {e}", tool.display()))?;
    if !status.success() {
        let hint = if g.install_crate.is_empty() {
            String::new()
        } else {
            format!(
                "\n  If '{}' is an incompatible version, run: cargo install --locked --force {}",
                tool.display(),
                g.install_crate
            )
        };
        return Err(format!("generator '{}' failed ({status}){hint}", g.command));
    }
    for o in &g.outputs {
        if !dir.join(o).is_file() {
            return Err(format!(
                "generator finished but expected output '{o}' is missing from '{}'",
                dir.display()
            ));
        }
    }
    write_file_with_dirs(&dir.join(GENERATOR_MARKER), &format!("{sf}\n"))?;
    println!("Generated in {:.1}s", started.elapsed().as_secs_f64());
    Ok(dir)
}

pub(crate) fn cleanup_downloaded_datasets(suite: &SuiteConfig, paths: &[PathBuf]) {
    if suite.dataset.keep_downloaded {
        return;
    }
    for p in paths {
        println!("Removing downloaded dataset file: {}", p.display());
        let _ = fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generator_args_substitute_placeholders() {
        let args = vec![
            "-s".to_string(),
            "{scale_factor}".to_string(),
            "--output-dir={output_dir}".to_string(),
        ];
        assert_eq!(
            substitute_generator_args(&args, "10", "/tmp/sf10"),
            ["-s", "10", "--output-dir=/tmp/sf10"]
        );
    }

    #[test]
    fn generator_cache_requires_marker_and_all_outputs() {
        let tmp = tempfile::tempdir().unwrap();
        let outs = vec!["a.parquet".to_string(), "b.parquet".to_string()];
        assert!(!generator_is_cached(tmp.path(), &outs));
        fs::write(tmp.path().join("a.parquet"), b"x").unwrap();
        fs::write(tmp.path().join("b.parquet"), b"x").unwrap();
        // Outputs alone (an interrupted run) must not count as cached.
        assert!(!generator_is_cached(tmp.path(), &outs));
        fs::write(tmp.path().join(GENERATOR_MARKER), b"1").unwrap();
        assert!(generator_is_cached(tmp.path(), &outs));
        fs::remove_file(tmp.path().join("b.parquet")).unwrap();
        assert!(!generator_is_cached(tmp.path(), &outs));
    }

    #[test]
    fn url_basename_rejects_dot_segments() {
        assert_eq!(url_basename("https://example.com/path/.."), "download.bin");
        assert_eq!(url_basename("https://example.com/path/."), "download.bin");
        assert_eq!(
            url_basename("https://example.com/path/q01.sql?v=1#frag"),
            "q01.sql"
        );
    }

    #[test]
    fn select_pypi_wheel_matches_all_five_platforms() {
        let sample_json = r#"{
            "urls": [
                {
                    "filename": "tableauhyperapi-0.0.26479-py3-none-macosx_13_0_arm64.whl",
                    "url": "https://files.example/arm64.whl",
                    "digests": { "sha256": "1111" }
                },
                {
                    "filename": "tableauhyperapi-0.0.26479-py3-none-macosx_10_11_x86_64.whl",
                    "url": "https://files.example/macos_x64.whl",
                    "digests": { "sha256": "2222" }
                },
                {
                    "filename": "tableauhyperapi-0.0.26479-py3-none-manylinux2014_x86_64.whl",
                    "url": "https://files.example/linux_x64.whl",
                    "digests": { "sha256": "3333" }
                },
                {
                    "filename": "tableauhyperapi-0.0.26479-py3-none-manylinux2014_aarch64.whl",
                    "url": "https://files.example/linux_arm64.whl",
                    "digests": { "sha256": "4444" }
                },
                {
                    "filename": "tableauhyperapi-0.0.26479-py3-none-win_amd64.whl",
                    "url": "https://files.example/win_x64.whl",
                    "digests": { "sha256": "5555" }
                }
            ]
        }"#;
        assert_eq!(
            select_pypi_wheel_for_platform(sample_json, "macos", "aarch64")
                .expect("macos-arm64")
                .2,
            "1111"
        );
        assert_eq!(
            select_pypi_wheel_for_platform(sample_json, "macos", "x86_64")
                .expect("macos-x64")
                .2,
            "2222"
        );
        assert_eq!(
            select_pypi_wheel_for_platform(sample_json, "linux", "x86_64")
                .expect("linux-x64")
                .2,
            "3333"
        );
        assert_eq!(
            select_pypi_wheel_for_platform(sample_json, "linux", "aarch64")
                .expect("linux-arm64")
                .2,
            "4444"
        );
        assert_eq!(
            select_pypi_wheel_for_platform(sample_json, "windows", "x86_64")
                .expect("win-x64")
                .2,
            "5555"
        );
        assert!(select_pypi_wheel_for_platform(sample_json, "freebsd", "x86_64").is_err());
    }

    #[test]
    fn strip_hyper_wheel_prefix_matches_bin_and_lib_hyper() {
        assert_eq!(
            strip_hyper_wheel_prefix(Path::new("tableauhyperapi/bin/hyper/hyperd")),
            Some(PathBuf::from("hyperd"))
        );
        assert_eq!(
            strip_hyper_wheel_prefix(Path::new("tableauhyperapi/bin/hyper/sub/lib.so")),
            Some(PathBuf::from("sub/lib.so"))
        );
        assert_eq!(
            strip_hyper_wheel_prefix(Path::new("tableauhyperapi/lib/hyper/hyperd")),
            Some(PathBuf::from("hyperd"))
        );
        assert_eq!(
            strip_hyper_wheel_prefix(Path::new("bin/hyper/hyperd.exe")),
            Some(PathBuf::from("hyperd.exe"))
        );
        assert_eq!(
            strip_hyper_wheel_prefix(Path::new("tableauhyperapi/include/foo.hpp")),
            None
        );
    }
}
