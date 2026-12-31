use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use anyhow::{Result, Context};
use zip::ZipArchive;
use crate::api;
use crate::config::Config;
use crate::models::Mod;

// ── MelonLoader ───────────────────────────────────────────────────────────────

/// Proxy DLL name used on Linux. It has to match the `version=n,b` override in the
/// Steam launch options, otherwise Wine loads its own DLL and MelonLoader never starts.
const PROXY_NAME: &str = "version.dll";

/// Other names MelonLoader's proxy can have. 0.7.4+ ships it as winhttp.dll.
const ALT_PROXY_NAMES: &[&str] = &["winhttp.dll", "winmm.dll", "dinput.dll", "dinput8.dll", "dsound.dll"];

/// 0.7.5+ forwards the proxied functions to this path, which Wine cannot resolve.
const WINDOWS_ONLY_SYSTEM32: &[u8] = br"\\?\GLOBALROOT\SystemRoot\System32\";
/// Same directory in a form Wine understands. Must not be longer than the original.
const WINE_SYSTEM32: &[u8] = br"C:\windows\system32\";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MelonLoaderState {
    Missing,
    /// Files are on disk, but Proton will not load them (see PROXY_NAME / WINDOWS_ONLY_SYSTEM32).
    NeedsRepair,
    Installed,
}

pub fn melon_loader_state(install_dir: &Path) -> MelonLoaderState {
    if !install_dir.join("MelonLoader").exists() {
        return MelonLoaderState::Missing;
    }
    match fs::read(install_dir.join(PROXY_NAME)) {
        Ok(dll) if contains(&dll, WINDOWS_ONLY_SYSTEM32) => MelonLoaderState::NeedsRepair,
        Ok(_) => MelonLoaderState::Installed,
        Err(_) if ALT_PROXY_NAMES.iter().any(|n| is_melon_proxy(&install_dir.join(n))) => {
            MelonLoaderState::NeedsRepair
        }
        Err(_) => MelonLoaderState::Missing,
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// True if the DLL is MelonLoader's proxy, and not another tool's DLL of the same name.
fn is_melon_proxy(path: &Path) -> bool {
    fs::read(path).map(|d| contains(&d, b"MelonLoader")).unwrap_or(false)
}

/// Rewrite the proxy's forwarding paths so Wine can follow them. Strings are replaced in
/// place and padded with NULs, so nothing else in the file moves. No-op for older proxies.
fn make_proxy_wine_compatible(dll: &mut [u8]) -> usize {
    let mut patched = 0;
    let mut i = 0;
    while i + WINDOWS_ONLY_SYSTEM32.len() <= dll.len() {
        if !dll[i..].starts_with(WINDOWS_ONLY_SYSTEM32) { i += 1; continue; }
        let Some(len) = dll[i..].iter().position(|&b| b == 0) else { break };
        let mut new = WINE_SYSTEM32.to_vec();
        new.extend_from_slice(&dll[i + WINDOWS_ONLY_SYSTEM32.len()..i + len]);
        new.resize(len, 0);
        dll[i..i + len].copy_from_slice(&new);
        patched += 1;
        i += len;
    }
    patched
}

/// Read the installed MelonLoader version from the version file it writes on first run,
/// or fall back to reading it from the AssemblyInfo embedded in MelonLoader.dll.
pub fn get_installed_melon_loader_version(install_dir: &Path) -> Option<String> {
    // MelonLoader writes a version file at MelonLoader/Data/MelonLoader.ver on newer builds
    let ver_file = install_dir.join("MelonLoader").join("Data").join("MelonLoader.ver");
    if let Ok(v) = fs::read_to_string(&ver_file) {
        let v = v.trim().to_string();
        if !v.is_empty() { return Some(v); }
    }

    // Fall back: scan MelonLoader.dll for a version string in its PE metadata
    let dll_paths = [
        install_dir.join("MelonLoader").join("net6").join("MelonLoader.dll"),
        install_dir.join("MelonLoader").join("MelonLoader.dll"),
        install_dir.join("MelonLoader").join("Dependencies").join("MelonLoader.dll"),
    ];
    for dll_path in &dll_paths {
        if dll_path.exists() {
            if let Some(ver) = extract_version_from_dll(dll_path) {
                return Some(ver);
            }
        }
    }

    // If installed but version unreadable, return a placeholder
    if melon_loader_state(install_dir) != MelonLoaderState::Missing {
        return Some("(unknown)".to_string());
    }

    None
}

/// Scan a .dll's raw bytes for a version string of the form "X.Y.Z.W" or "vX.Y.Z".
fn extract_version_from_dll(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    // Look for UTF-16LE version strings embedded in PE resources (common in .NET assemblies)
    // Heuristic: find a run of bytes that matches \d+\.\d+\.\d+ when decoded as ASCII
    let s = String::from_utf8_lossy(&bytes);
    // Find "AssemblyVersion" or "AssemblyFileVersion" nearby
    let markers = ["AssemblyVersion(\"", "AssemblyFileVersion(\"", "MelonLoader v"];
    for marker in &markers {
        if let Some(pos) = s.find(marker) {
            let after = &s[pos + marker.len()..];
            let end = after.find(|c: char| !c.is_ascii_digit() && c != '.' && c != 'v').unwrap_or(after.len());
            let ver = after[..end].trim_start_matches('v').to_string();
            if ver.contains('.') && ver.len() < 20 {
                return Some(ver);
            }
        }
    }

    // Generic version pattern scan: find X.Y.Z.W in the string
    let re_simple = regex::Regex::new(r"\b(\d+\.\d+\.\d+(?:\.\d+)?)\b").ok()?;
    // Walk through matches and find ones that look like version numbers (not IP addresses etc.)
    for cap in re_simple.captures_iter(&s) {
        let v = cap[1].to_string();
        let parts: Vec<u64> = v.split('.').filter_map(|p| p.parse().ok()).collect();
        // Plausible MelonLoader version: major < 5, none > 999
        if parts.len() >= 3 && parts[0] < 5 && parts.iter().all(|&n| n < 1000) {
            return Some(v);
        }
    }

    None
}

/// Everything in the game root that belongs to the current MelonLoader install.
fn melon_loader_files(install_dir: &Path) -> Vec<PathBuf> {
    //   version.dll  — the proxy loader (winhttp.dll in 0.7.4+)
    //   dobby.dll    — hooking library (some versions)
    //   MelonLoader/ — all managed assemblies
    let mut files: Vec<PathBuf> = [PROXY_NAME, "dobby.dll", "MelonLoader"].iter()
        .map(|n| install_dir.join(n))
        .filter(|p| p.exists())
        .collect();
    // Other mod tools use these names too, so only claim them if they are MelonLoader's.
    files.extend(ALT_PROXY_NAMES.iter().map(|n| install_dir.join(n)).filter(|p| is_melon_proxy(p)));
    files
}

fn remove_path(path: &Path) -> Result<()> {
    if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) }
        .with_context(|| format!("Failed to remove {:?}", path))
}

pub fn remove_melon_loader(install_dir: &Path) -> Result<()> {
    for f in melon_loader_files(install_dir) { remove_path(&f)?; }
    Ok(())
}

pub async fn install_melon_loader(install_dir: &Path) -> Result<()> {
    crate::log("INFO", &format!("MelonLoader: downloading {}", api::MELON_LOADER_URL));
    let result = match api::download_to_bytes(api::MELON_LOADER_URL).await {
        Ok(bytes) => install_melon_loader_zip(&bytes, install_dir),
        Err(e) => Err(e.context("Failed to download MelonLoader")),
    };
    match &result {
        Ok(_)  => crate::log("INFO", "MelonLoader: installed"),
        Err(e) => crate::log("ERROR", &format!("MelonLoader: install failed: {:#}", e)),
    }
    result
}

/// Unpack and check the archive in a staging folder first; the current install is only
/// replaced once that worked, and is put back if the swap itself fails.
fn install_melon_loader_zip(bytes: &[u8], install_dir: &Path) -> Result<()> {
    // Inside the game folder so the final moves are renames on the same filesystem.
    let work = tempfile::Builder::new().prefix(".melonloader-install-").tempdir_in(install_dir)
        .context("Failed to create a temporary folder in the game directory")?;
    let staged = work.path().join("new");
    let backup = work.path().join("old");
    fs::create_dir(&staged)?;
    fs::create_dir(&backup)?;

    let mut zip = ZipArchive::new(std::io::Cursor::new(bytes)).context("Failed to read MelonLoader zip")?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let rel = entry.enclosed_name().map(Path::to_path_buf)
            .with_context(|| format!("Unsafe path in MelonLoader zip: {}", entry.name()))?;
        let out_path = staged.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)?;
        } else {
            if let Some(parent) = out_path.parent() { fs::create_dir_all(parent)?; }
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            fs::write(&out_path, &buf)?;
        }
    }
    prepare_proxy(&staged)?;
    if !staged.join("MelonLoader").is_dir() {
        anyhow::bail!("The MelonLoader zip does not contain a MelonLoader folder");
    }

    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    if let Err(e) = swap_in(&staged, &backup, install_dir, &mut moved) {
        for (from, to) in moved.iter().rev() {
            if let Err(undo) = fs::rename(to, from) {
                // Keep the backup on disk rather than letting the temp folder delete it.
                let kept = work.keep();
                return Err(e.context(format!(
                    "Could not restore {:?} ({}). The previous files are in {:?}", from, undo, kept)));
            }
        }
        return Err(e.context("Failed to replace MelonLoader; the previous install was kept"));
    }

    fs::create_dir_all(install_dir.join("Mods"))?;
    fs::create_dir_all(install_dir.join("Plugins"))?;
    Ok(())
}

/// Make sure the staged proxy is named PROXY_NAME and can be loaded by Wine.
fn prepare_proxy(staged: &Path) -> Result<()> {
    let target = staged.join(PROXY_NAME);
    if !target.exists() {
        let shipped = ALT_PROXY_NAMES.iter().map(|n| staged.join(n)).find(|p| is_melon_proxy(p))
            .context("The MelonLoader zip does not contain a known proxy DLL")?;
        crate::log("INFO", &format!("MelonLoader: installing proxy {:?} as {}",
            shipped.file_name().unwrap_or_default(), PROXY_NAME));
        fs::rename(&shipped, &target)?;
    }
    let mut dll = fs::read(&target)?;
    let patched = make_proxy_wine_compatible(&mut dll);
    if patched > 0 {
        crate::log("INFO", &format!("MelonLoader: made {} proxy forwards Wine-compatible", patched));
        fs::write(&target, &dll)?;
    }
    Ok(())
}

/// Move the old install to `backup` and the staged one into place, recording each rename.
fn swap_in(staged: &Path, backup: &Path, install_dir: &Path, moved: &mut Vec<(PathBuf, PathBuf)>) -> Result<()> {
    let mut rename = |from: PathBuf, to: PathBuf| -> Result<()> {
        fs::rename(&from, &to).with_context(|| format!("Failed to move {:?} to {:?}", from, to))?;
        moved.push((from, to));
        Ok(())
    };
    let mut old = melon_loader_files(install_dir);
    let mut new = Vec::new();
    for entry in fs::read_dir(staged)? {
        let entry = entry?;
        let dest = install_dir.join(entry.file_name());
        // Loose files from the archive (e.g. a notice) may exist without being listed above.
        if dest.exists() && !old.contains(&dest) { old.push(dest.clone()); }
        new.push((entry.path(), dest));
    }
    for path in old {
        let to = backup.join(path.file_name().context("Invalid file name")?);
        rename(path, to)?;
    }
    for (from, to) in new { rename(from, to)?; }
    Ok(())
}

// ── Mod install / update / uninstall ─────────────────────────────────────────

/// The result of a quarantine operation on a single mod.
#[derive(Debug)]
pub struct QuarantineResult {
    pub mod_name: String,
    pub from: PathBuf,
    pub to: PathBuf,
}

/// Walk all installed mods and move any that the API marks as broken into
/// `Mods/~Broken/` (or `Plugins/~Broken/`), creating the directory if needed.
///
/// Returns a list of moves that were performed so the UI can report them.
pub fn quarantine_broken_mods(
    mods: &[Mod],
    install_dir: &Path,
) -> Vec<QuarantineResult> {
    let mut results = Vec::new();

    for m in mods {
        let version = match m.versions.first() {
            Some(v) => v,
            None => continue,
        };

        // Only act on mods that are installed AND now marked broken by the API
        if !version.is_broken() { continue; }
        let installed_path = match &m.installed_file_path {
            Some(p) => PathBuf::from(p),
            None => continue,
        };

        // If the installed version is higher than the latest API version the mod
        // has likely been patched locally — leave it alone.
        if let (Some(installed_ver), Some(api_ver)) = (
            m.installed_version.as_deref(),
            version.mod_version.as_deref(),
        ) {
            if crate::api::is_newer_version(api_ver, installed_ver) {
                Config::log(&format!(
                    "Skipping quarantine of broken mod '{}': installed {} > api {} (locally patched?)",
                    version.name, installed_ver, api_ver
                ), "info");
                continue;
            }
        }

        // If the file is already inside a Broken/ subdirectory, leave it alone
        let path_str = installed_path.to_string_lossy().to_lowercase();
        if path_str.contains("/~broken/") || path_str.contains("\\~broken\\") {
            continue;
        }

        // Determine target Broken/ folder (Mods/Broken or Plugins/Broken)
        let subdir = if version.is_plugin() { "Plugins" } else { "Mods" };
        let broken_dir = install_dir.join(subdir).join("~Broken");
        if let Err(e) = fs::create_dir_all(&broken_dir) {
            Config::log(&format!("Could not create Broken dir {:?}: {}", broken_dir, e), "warn");
            continue;
        }

        let filename = match installed_path.file_name() {
            Some(f) => f,
            None => continue,
        };
        let dest = broken_dir.join(filename);

        match fs::rename(&installed_path, &dest) {
            Ok(_) => {
                let name = version.name.clone();
                Config::log(&format!("Quarantined broken mod '{}': {:?} → {:?}", name, installed_path, dest), "info");
                results.push(QuarantineResult {
                    mod_name: name,
                    from: installed_path,
                    to: dest,
                });
            }
            Err(e) => {
                // rename can fail across filesystems — fall back to copy+delete
                if let Ok(_) = fs::copy(&installed_path, &dest) {
                    let _ = fs::remove_file(&installed_path);
                    let name = version.name.clone();
                    Config::log(&format!("Quarantined (copy) broken mod '{}': {:?} → {:?}", name, installed_path, dest), "info");
                    results.push(QuarantineResult {
                        mod_name: name,
                        from: installed_path,
                        to: dest,
                    });
                } else {
                    Config::log(&format!("Failed to quarantine {:?}: {}", installed_path, e), "warn");
                }
            }
        }
    }

    results
}

/// Walk all installed mods and move any that the API marks as retired into
/// `Mods/~Retired/` (or `Plugins/~Retired/`), creating the directory if needed.
pub fn quarantine_retired_mods(
    mods: &[Mod],
    install_dir: &Path,
) -> Vec<QuarantineResult> {
    let mut results = Vec::new();

    for m in mods {
        let version = match m.versions.first() {
            Some(v) => v,
            None => continue,
        };

        if !version.is_retired() { continue; }
        let installed_path = match &m.installed_file_path {
            Some(p) => PathBuf::from(p),
            None => continue,
        };

        // If the installed version is higher than the latest API version the mod
        // has likely been patched locally — leave it alone.
        if let (Some(installed_ver), Some(api_ver)) = (
            m.installed_version.as_deref(),
            version.mod_version.as_deref(),
        ) {
            if crate::api::is_newer_version(api_ver, installed_ver) {
                Config::log(&format!(
                    "Skipping quarantine of retired mod '{}': installed {} > api {} (locally patched?)",
                    version.name, installed_ver, api_ver
                ), "info");
                continue;
            }
        }

        // Already in a Retired/ subdirectory — leave it alone
        let path_str = installed_path.to_string_lossy().to_lowercase();
        if path_str.contains("/~retired/") || path_str.contains("\\~retired\\") {
            continue;
        }

        let subdir = if version.is_plugin() { "Plugins" } else { "Mods" };
        let retired_dir = install_dir.join(subdir).join("~Retired");
        if let Err(e) = fs::create_dir_all(&retired_dir) {
            Config::log(&format!("Could not create Retired dir {:?}: {}", retired_dir, e), "warn");
            continue;
        }

        let filename = match installed_path.file_name() {
            Some(f) => f,
            None => continue,
        };
        let dest = retired_dir.join(filename);

        let moved = if fs::rename(&installed_path, &dest).is_ok() {
            true
        } else {
            fs::copy(&installed_path, &dest).is_ok() && fs::remove_file(&installed_path).is_ok()
        };

        if moved {
            let name = version.name.clone();
            Config::log(&format!("Moved retired mod '{}': {:?} → {:?}", name, installed_path, dest), "info");
            results.push(QuarantineResult {
                mod_name: name,
                from: installed_path,
                to: dest,
            });
        } else {
            Config::log(&format!("Failed to move retired mod {:?}", installed_path), "warn");
        }
    }

    results
}


/// Returns (path, md5_hash, Option<MelonInfo>) for every .dll found.
/// Recursively scans all subdirectories inside Mods/ and Plugins/.
/// Subdirectories beginning with '~' (e.g. ~Broken, ~Retired) are scanned but
/// their contents are tagged as quarantined by their path.
pub fn scan_installed_mods(install_dir: &Path) -> Vec<(PathBuf, String, Option<crate::melon_dll::MelonInfo>)> {
    let mut found = Vec::new();
    crate::log("INFO", &format!("scan_installed_mods: scanning {}", install_dir.display()));

    for subdir in &["Mods", "Plugins"] {
        let base = install_dir.join(subdir);
        if !base.exists() { continue; }
        scan_dir_recursive(&base, &mut found);
    }

    crate::log("INFO", &format!("scan_installed_mods: {} files found", found.len()));
    found
}

fn scan_dir_recursive(
    dir: &Path,
    out: &mut Vec<(PathBuf, String, Option<crate::melon_dll::MelonInfo>)>,
) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => { crate::log("WARN", &format!("  can't read dir {}: {}", dir.display(), e)); return; }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // Recurse into all subdirectories (including ~Broken, ~Retired, and any
            // user-created subdirs). MelonLoader itself recurses all non-~-prefixed dirs.
            scan_dir_recursive(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("dll") {
            let hash = match calculate_md5(&path) {
                Some(h) => h,
                None => { crate::log("WARN", &format!("  can't hash: {}", path.display())); continue; }
            };
            let info = crate::melon_dll::read_melon_info(&path);
            crate::log("INFO", &format!("  found: {}  md5={}  melon={:?}",
                path.display(), &hash[..8], info.as_ref().map(|i| format!("{} v{}", i.name, i.version))));
            out.push((path, hash, info));
        }
    }
}

/// Returns true if the installed version is older than the latest API version
/// AND the mod is in the active (non-quarantined) mods directory.
/// Mods in Broken/ or Retired/ subdirectories are never considered as needing
/// an update — they have been intentionally quarantined.
pub fn mod_has_update(mod_info: &Mod) -> bool {
    // Must be installed
    let installed_path = match &mod_info.installed_file_path {
        Some(p) => p.as_str(),
        None => return false,
    };

    // Mods in Broken/ or Retired/ are quarantined — not eligible for updates
    let path_lower = installed_path.to_lowercase();
    if path_lower.contains("/~broken/") || path_lower.contains("/~retired/") {
        return false;
    }

    // Must have a known installed version to compare
    let installed_ver = match &mod_info.installed_version {
        Some(v) if !v.is_empty() => v.as_str(),
        _ => return false,
    };
    let api_ver = match mod_info.versions.first().and_then(|v| v.mod_version.as_deref()) {
        Some(v) if !v.is_empty() => v,
        _ => return false,
    };

    api::is_newer_version(installed_ver, api_ver)
}

/// Alias kept for call-site compatibility — same logic as mod_has_update.
pub fn mod_version_outdated(mod_info: &Mod) -> bool {
    mod_has_update(mod_info)
}

/// Check that a download really is the DLL that CVRMG lists. `hash` is a base64 SHA-256.
fn verify_mod_download(bytes: &[u8], hash: Option<&str>) -> Result<()> {
    if !bytes.starts_with(b"MZ") {
        anyhow::bail!("the server did not return a DLL");
    }
    let expected = hash.unwrap_or("").trim();
    if expected.is_empty() { return Ok(()); }
    let mut sha = glib::Checksum::new(glib::ChecksumType::Sha256).context("SHA-256 is unavailable")?;
    sha.update(bytes);
    let actual = glib::base64_encode(&sha.digest());
    if actual != expected {
        anyhow::bail!("its hash does not match CVRMG's (expected {}, got {})", expected, actual);
    }
    Ok(())
}

/// Write the new DLL completely, move it over `target`, and only then remove the old version.
fn replace_mod_file(bytes: &[u8], target: &Path, existing: Option<&Path>) -> Result<()> {
    let dir = target.parent().context("Mod path has no parent folder")?;
    let mut tmp = tempfile::Builder::new().prefix(".mod-download-")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644))
        .tempfile_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(target)?;

    if let Some(old) = existing.filter(|p| *p != target) {
        // On a case-insensitive folder both names can be the same file: don't delete the new one.
        let id = |p: &Path| fs::symlink_metadata(p).ok().map(|m| (m.dev(), m.ino()));
        if id(old).is_some() && id(old) != id(target) {
            fs::remove_file(old).with_context(|| format!("Failed to remove the old version {:?}", old))?;
        }
    }
    Ok(())
}

/// Download a mod and write it to disk. Returns (target_path, raw_bytes).
/// Does NOT resolve dependencies — use install_mod for the full flow.
async fn download_and_save(mod_info: &Mod, install_dir: &Path) -> Result<(PathBuf, Vec<u8>)> {
    let version = mod_info.versions.first().context("Mod has no versions")?;
    let download_link = version.download_link.as_deref().context("Mod has no download link")?;

    let bytes = crate::api::download_to_bytes(download_link).await
        .with_context(|| format!("Failed to download {}", version.name))?;
    verify_mod_download(&bytes, version.hash.as_deref())
        .with_context(|| format!("Rejected the download of {}", version.name))?;

    // Derive filename from MelonInfoAttribute inside the DLL, fallback to version.name
    let name_from_dll = crate::melon_dll::extract_melon_info(&bytes)
        .map(|i| i.name)
        .filter(|n| !n.trim().is_empty());
    let base_name = name_from_dll.unwrap_or_else(|| version.name.clone());
    let safe: String = base_name.chars().filter(|c| *c != '/' && *c != '\0').collect();
    let safe = safe.trim().to_string();
    let filename = if safe.is_empty() {
        format!("mod_{}.dll", mod_info._id)
    } else if safe.to_lowercase().ends_with(".dll") {
        safe
    } else {
        format!("{}.dll", safe)
    };

    let subdir  = if version.is_plugin() { "Plugins" } else { "Mods" };
    let subdir2 = if version.is_broken() { "~Broken/" }
                  else if version.is_retired() { "~Retired/" }
                  else { "" };
    let target_dir = install_dir.join(subdir).join(subdir2);
    fs::create_dir_all(&target_dir)?;
    let target_path = target_dir.join(&filename);
    replace_mod_file(&bytes, &target_path, mod_info.installed_file_path.as_deref().map(Path::new))
        .with_context(|| format!("Failed to save {}", version.name))?;
    crate::log("INFO", &format!("Saved '{}' → {:?}", version.name, target_path));
    Ok((target_path, bytes))
}

/// Install a mod. After saving, reads the AssemblyRef table from the DLL to find
/// hard dependencies, then automatically downloads any that aren't already on disk.
pub async fn install_mod(mod_info: &Mod, install_dir: &Path, all_mods: &[Mod]) -> Result<PathBuf> {
    let (target_path, bytes) = download_and_save(mod_info, install_dir).await?;

    // ── Auto-resolve dependencies from AssemblyRef table ─────────────────────
    if crate::config::Config::load().auto_install_deps {
        let additional_deps = crate::melon_dll::extract_additional_deps(&bytes);
        if !additional_deps.is_empty() {
            crate::log("INFO", &format!(
                "Mod '{}' has {} dep(s): {:?}",
                mod_info.versions.first().map(|v| v.name.as_str()).unwrap_or("?"),
                additional_deps.len(), additional_deps
            ));
        }

        for dep_name in &additional_deps {
            let already_installed = scan_installed_mods(install_dir)
                .iter()
                .any(|(_, _, info)| {
                    info.as_ref()
                        .map(|i| i.name.eq_ignore_ascii_case(dep_name))
                        .unwrap_or(false)
                });

            if already_installed {
                crate::log("INFO", &format!("  dep '{}' already on disk, skipping", dep_name));
                continue;
            }

            let dep_mod = all_mods.iter().find(|m| {
                m.versions.first()
                    .map(|v| v.name.eq_ignore_ascii_case(dep_name))
                    .unwrap_or(false)
                || m.aliases.iter().any(|a| a.eq_ignore_ascii_case(dep_name))
            });

            match dep_mod {
                Some(dep) => {
                    crate::log("INFO", &format!("  auto-installing dep '{}'", dep_name));
                    if let Err(e) = download_and_save(dep, install_dir).await {
                        crate::log("WARN", &format!(
                            "  failed to auto-install dep '{}': {}", dep_name, e));
                    }
                }
                None => {
                    crate::log("WARN", &format!(
                        "  dep '{}' not found in CVRMG API — install manually", dep_name));
                }
            }
        }
    }

    Ok(target_path)
}

/// (name, path) of every installed mod the user unchecked. `listed` holds the mods that have
/// a row in the list: hidden ones (e.g. quarantined) have no checkbox, so they are kept.
pub fn mods_to_delete(mods: &[Mod], listed: &HashSet<i64>, checked: &HashSet<i64>) -> Vec<(String, String)> {
    let mut seen_paths = HashSet::new();
    mods.iter()
        .filter(|m| listed.contains(&m._id) && !checked.contains(&m._id))
        .filter_map(|m| {
            let path = m.installed_file_path.clone()?;
            if !seen_paths.insert(path.clone()) { return None; }
            let name = m.versions.first().map(|v| v.name.clone()).unwrap_or_else(|| "Unknown".into());
            Some((name, path))
        })
        .collect()
}

pub fn uninstall_mod(file_path: &str) -> Result<()> {
    let p = Path::new(file_path);
    if p.exists() { fs::remove_file(p).with_context(|| format!("Failed to delete {:?}", p))?; }
    Ok(())
}

// ── Utilities ─────────────────────────────────────────────────────────────────

pub fn open_folder(path: &str) {
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

pub fn calculate_md5(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(format!("{:x}", md5::compute(&bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy(forward: &str) -> Vec<u8> {
        format!("MZ MelonLoader.Bootstrap\0{}version.VerQueryValueA\0tail", forward).into_bytes()
    }
    const NEW_FORWARD: &str = r"\\?\GLOBALROOT\SystemRoot\System32\";

    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in files {
            z.start_file(*name, zip::write::FileOptions::default()).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    fn game_with_old_loader() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("version.dll"), b"MZ old MelonLoader").unwrap();
        fs::create_dir(d.path().join("MelonLoader")).unwrap();
        fs::write(d.path().join("MelonLoader/old.txt"), b"old").unwrap();
        d
    }

    fn no_leftovers(dir: &Path) -> bool {
        fs::read_dir(dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with('.'))
    }

    #[test]
    fn winhttp_release_is_installed_as_a_working_version_dll() {
        let d = game_with_old_loader();
        let z = zip_of(&[("winhttp.dll", &proxy(NEW_FORWARD)), ("MelonLoader/net472/a.dll", b"new")]);
        install_melon_loader_zip(&z, d.path()).unwrap();
        assert_eq!(melon_loader_state(d.path()), MelonLoaderState::Installed);
        assert!(!d.path().join("winhttp.dll").exists());
        assert!(!d.path().join("MelonLoader/old.txt").exists());
        assert!(d.path().join("MelonLoader/net472/a.dll").exists());
        let dll = fs::read(d.path().join("version.dll")).unwrap();
        assert_eq!(dll.len(), proxy(NEW_FORWARD).len());
        assert!(contains(&dll, b"C:\\windows\\system32\\version.VerQueryValueA\0"));
        assert!(dll.ends_with(b"\0tail"));
        assert!(no_leftovers(d.path()));
    }

    #[test]
    fn older_version_dll_release_is_untouched() {
        let d = tempfile::tempdir().unwrap();
        let z = zip_of(&[("version.dll", &proxy("")), ("MelonLoader/a.dll", b"new")]);
        install_melon_loader_zip(&z, d.path()).unwrap();
        assert_eq!(fs::read(d.path().join("version.dll")).unwrap(), proxy(""));
    }

    #[test]
    fn bad_archives_keep_the_current_loader() {
        let p = proxy("");
        for z in [
            b"<html>error</html>".to_vec(),
            zip_of(&[("MelonLoader/a.dll", b"new")]),
            zip_of(&[("version.dll", &p)]),
            zip_of(&[("version.dll", &p), ("MelonLoader/a.dll", b"new"), ("../evil.dll", b"x")]),
        ] {
            let d = game_with_old_loader();
            assert!(install_melon_loader_zip(&z, d.path()).is_err());
            assert_eq!(fs::read(d.path().join("version.dll")).unwrap(), b"MZ old MelonLoader");
            assert!(d.path().join("MelonLoader/old.txt").exists());
            assert!(no_leftovers(d.path()));
        }
    }

    #[test]
    fn unloadable_winhttp_install_is_reported_and_removable() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(melon_loader_state(d.path()), MelonLoaderState::Missing);
        fs::create_dir(d.path().join("MelonLoader")).unwrap();
        fs::write(d.path().join("winhttp.dll"), proxy(NEW_FORWARD)).unwrap();
        fs::write(d.path().join("winmm.dll"), b"MZ some other tool").unwrap();
        assert_eq!(melon_loader_state(d.path()), MelonLoaderState::NeedsRepair);
        remove_melon_loader(d.path()).unwrap();
        assert_eq!(melon_loader_state(d.path()), MelonLoaderState::Missing);
        assert!(!d.path().join("winhttp.dll").exists());
        assert!(d.path().join("winmm.dll").exists());
    }

    #[test]
    fn downloads_are_verified() {
        // printf 'MZtest' | openssl dgst -sha256 -binary | base64
        let good = "0g3ddaQsTbVJzR+oB92fuqow0sAjkVh6LqbSfSlQeV0=";
        assert!(verify_mod_download(b"MZtest", Some(good)).is_ok());
        assert!(verify_mod_download(b"MZtest", None).is_ok());
        assert!(verify_mod_download(b"MZtesT", Some(good)).is_err());
        assert!(verify_mod_download(b"<html>404</html>", None).is_err());
    }

    #[test]
    fn replacing_a_mod_removes_only_the_old_version() {
        let d = tempfile::tempdir().unwrap();
        let (old, new) = (d.path().join("Old.dll"), d.path().join("New.dll"));
        fs::write(&old, b"1").unwrap();
        replace_mod_file(b"2", &new, Some(&old)).unwrap();
        assert!(!old.exists());
        replace_mod_file(b"3", &new, Some(&new)).unwrap();
        assert_eq!(fs::read(&new).unwrap(), b"3");
        assert_eq!(new.metadata().unwrap().mode() & 0o777, 0o644);
        // A failed write leaves the installed version alone
        assert!(replace_mod_file(b"4", &d.path().join("missing/x.dll"), Some(&new)).is_err());
        assert!(new.exists());
        assert!(no_leftovers(d.path()));
    }

    #[test]
    fn hidden_mods_are_never_deleted() {
        let m = |id: i64, path: Option<&str>| -> Mod {
            let mut m: Mod = serde_json::from_value(serde_json::json!({
                "_id": id, "versions": [{ "name": format!("Mod{}", id) }]
            })).unwrap();
            m.installed_file_path = path.map(String::from);
            m
        };
        let mods = [m(1, Some("/Mods/a.dll")), m(2, Some("/Mods/b.dll")), m(3, None),
                    m(4, Some("/Mods/~Broken/c.dll"))];
        let ids = |v: &[i64]| v.iter().copied().collect::<HashSet<i64>>();
        let hidden = mods_to_delete(&mods, &ids(&[1, 2, 3]), &ids(&[1]));
        assert_eq!(hidden, vec![("Mod2".to_string(), "/Mods/b.dll".to_string())]);
        // Shown and unchecked: the user really asked for it.
        assert_eq!(mods_to_delete(&mods, &ids(&[1, 2, 3, 4]), &ids(&[1, 2])).len(), 1);
    }
}
