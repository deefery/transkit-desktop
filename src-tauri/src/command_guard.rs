//! Input checks for native commands that touch programs, files and URLs on behalf of the front end
//! (roadmap S1): plugin programs, backup archives and Aliyun Drive transfers.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Component, Path, PathBuf};
use zip::read::ZipArchive;

/// Plugin folders under `<config>/plugins/`.
pub const PLUGIN_TYPES: [&str; 5] = ["translate", "recognize", "tts", "collection", "ai"];

/// Plugin folder names look like `plugin.com.example.name`.
pub fn valid_plugin_name(name: &str) -> bool {
    name.starts_with("plugin")
        && name.len() <= 128
        && !name.contains("..")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn check_plugin_ids(plugin_type: &str, plugin_name: &str) -> Result<(), String> {
    if !PLUGIN_TYPES.contains(&plugin_type) {
        return Err(format!("Unknown plugin type: {plugin_type}"));
    }
    if !valid_plugin_name(plugin_name) {
        return Err(format!("Invalid plugin name: {plugin_name}"));
    }
    Ok(())
}

/// Finds the program a plugin asked to run, the way `cmd /c` used to with the plugin folder as the
/// working directory: a path with separators is taken relative to the plugin folder; a bare name
/// is looked up in the plugin folder, then in `PATH`; a name without an extension tries each
/// `PATHEXT` extension. The program is then started directly, so arguments are never parsed by a
/// shell (Rust escapes them for `.bat` / `.cmd` files, or refuses ones it cannot escape).
pub fn resolve_program(cmd: &str, plugin_dir: &Path, path_var: Option<&OsStr>, pathext: &[String]) -> Option<PathBuf> {
    let program = Path::new(cmd);
    let bases: Vec<PathBuf> = if program.is_absolute() {
        vec![program.to_path_buf()]
    } else if cmd.contains('/') || cmd.contains('\\') {
        vec![plugin_dir.join(program)]
    } else {
        let mut dirs = vec![plugin_dir.to_path_buf()];
        if let Some(path) = path_var {
            dirs.extend(std::env::split_paths(path));
        }
        dirs.into_iter().map(|dir| dir.join(program)).collect()
    };
    for base in bases {
        if program.extension().is_some() {
            if base.is_file() {
                return Some(base);
            }
            continue;
        }
        for ext in pathext {
            let mut candidate = base.clone().into_os_string();
            candidate.push(ext);
            let candidate = PathBuf::from(candidate);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// `PATHEXT` as a list (`.COM;.EXE;.BAT;.CMD` when unset).
pub fn pathext_list(value: Option<&OsStr>) -> Vec<String> {
    let value = value.and_then(|v| v.to_str()).unwrap_or(".COM;.EXE;.BAT;.CMD");
    value.split(';').filter(|e| e.starts_with('.')).map(|e| e.to_ascii_lowercase()).collect()
}

/// A backup archive the user picked: an absolute path to a `.zip` file.
pub fn check_backup_zip_path(path: &str) -> Result<PathBuf, String> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err("Backup path must be absolute".into());
    }
    let is_zip = path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("zip")).unwrap_or(false);
    if !is_zip {
        return Err("Backup file must be a .zip archive".into());
    }
    Ok(path.to_path_buf())
}

/// The Aliyun backup uploads the archive the app just wrote directly inside its config folder.
pub fn check_aliyun_upload_path(path: &str, config_dir: &Path) -> Result<PathBuf, String> {
    let file = check_backup_zip_path(path)?;
    let parent = file.parent().ok_or("Invalid backup path")?;
    let same = match (parent.canonicalize(), config_dir.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same {
        return Err("Only the app's own backup archive can be uploaded".into());
    }
    Ok(file)
}

/// Hosts Aliyun Drive (alipan) hands out upload and download URLs on.
const ALIYUN_HOST_SUFFIXES: [&str; 5] = ["aliyundrive.net", "aliyundrive.com", "alipan.com", "alicloudccp.com", "aliyuncs.com"];

pub fn check_aliyun_url(url: &str) -> Result<reqwest::Url, String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("Invalid URL: {e}"))?;
    if parsed.scheme() != "https" {
        return Err("Aliyun Drive URLs must use https".into());
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let allowed = ALIYUN_HOST_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")));
    if !allowed {
        return Err(format!("Not an Aliyun Drive host: {host}"));
    }
    Ok(parsed)
}

/// Entries a backup archive may restore: `config.json`, `history.db` and the `plugins/` tree.
pub fn backup_entry_allowed(name: &Path) -> bool {
    let mut components = name.components();
    match components.next() {
        Some(Component::Normal(first)) if first == "plugins" => true,
        Some(Component::Normal(first)) if first == "config.json" || first == "history.db" => components.next().is_none(),
        _ => false,
    }
}

/// An archive entry name as a relative path. Backups made on Windows store `plugins\...`, so
/// backslashes count as separators on every platform. `None` for names that could leave the
/// destination (absolute, drive prefix, `..`) or contain NUL.
pub fn backup_entry_path(raw: &str) -> Option<PathBuf> {
    if raw.contains('\0') {
        return None;
    }
    let path = PathBuf::from(raw.replace('\\', "/"));
    let mut normal = 0;
    for component in path.components() {
        match component {
            Component::Normal(_) => normal += 1,
            Component::CurDir => {}
            _ => return None,
        }
    }
    (normal > 0).then_some(path)
}

/// Restores a backup archive into `dest`, writing only the entries `backup_entry_allowed` accepts
/// (and only paths that stay inside `dest`). Returns how many entries were skipped.
pub fn extract_backup<R: Read + Seek>(zip: &mut ZipArchive<R>, dest: &Path) -> Result<usize, crate::error::Error> {
    let mut skipped = 0;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        let Some(name) = backup_entry_path(entry.name()) else {
            skipped += 1;
            continue;
        };
        if !backup_entry_allowed(&name) {
            log::warn!("[backup] skipped unexpected entry {:?}", name);
            skipped += 1;
            continue;
        }
        let out = dest.join(&name);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = File::create(&out)?;
        std::io::copy(&mut entry, &mut file)?;
    }
    Ok(skipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("transkit-guard-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn plugin_ids_are_checked() {
        assert!(check_plugin_ids("recognize", "plugin.com.pot-app.paddle").is_ok());
        assert!(check_plugin_ids("translate", "plugin_my-tool.v2").is_ok());
        assert!(check_plugin_ids("other", "plugin.x").is_err());
        assert!(check_plugin_ids("tts", "../../x").is_err());
        assert!(check_plugin_ids("tts", "plugin..x").is_err());
        assert!(check_plugin_ids("tts", "plugin/x").is_err());
        assert!(check_plugin_ids("tts", "notaplugin").is_err());
    }

    #[test]
    fn programs_resolve_like_cmd_did() {
        let dir = temp_dir("resolve");
        let plugin = dir.join("plugin.x");
        let bin = dir.join("bin");
        std::fs::create_dir_all(plugin.join("sub")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        for f in [plugin.join("ocr.exe"), plugin.join("sub").join("tool.exe"), bin.join("uv.exe"), bin.join("npx.cmd")] {
            std::fs::write(f, "x").unwrap();
        }
        let path = std::env::join_paths([&bin]).unwrap();
        let ext = pathext_list(None);
        let r = |cmd: &str| resolve_program(cmd, &plugin, Some(path.as_os_str()), &ext);

        assert_eq!(r("ocr.exe"), Some(plugin.join("ocr.exe")));
        assert_eq!(r("ocr"), Some(plugin.join("ocr.exe")));
        assert_eq!(r("./sub/tool.exe"), Some(plugin.join("./sub/tool.exe")));
        assert_eq!(r(plugin.join("ocr.exe").to_str().unwrap()), Some(plugin.join("ocr.exe")));
        assert_eq!(r("uv"), Some(bin.join("uv.exe")));
        assert_eq!(r("npx"), Some(bin.join("npx.cmd")));
        assert_eq!(r("missing"), None);
        assert_eq!(r("sub/missing.exe"), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn backup_paths_and_urls_are_checked() {
        let dir = temp_dir("backup");
        let inside = dir.join("2026-12-01.zip");
        assert!(check_backup_zip_path(inside.to_str().unwrap()).is_ok());
        assert!(check_backup_zip_path(dir.join("a.ZIP").to_str().unwrap()).is_ok());
        assert!(check_backup_zip_path(dir.join("a.exe").to_str().unwrap()).is_err());
        assert!(check_backup_zip_path("relative.zip").is_err());

        assert!(check_aliyun_upload_path(inside.to_str().unwrap(), &dir).is_ok());
        let other = temp_dir("backup-other");
        assert!(check_aliyun_upload_path(other.join("x.zip").to_str().unwrap(), &dir).is_err());
        assert!(check_aliyun_upload_path(dir.join("config.json").to_str().unwrap(), &dir).is_err());

        assert!(check_aliyun_url("https://cn-beijing-data.aliyundrive.net/upload?x=1").is_ok());
        assert!(check_aliyun_url("https://bj29.cn-beijing.data.alicloudccp.com/f").is_ok());
        assert!(check_aliyun_url("https://openapi.alipan.com/adrive").is_ok());
        assert!(check_aliyun_url("http://cn-beijing-data.aliyundrive.net/x").is_err());
        assert!(check_aliyun_url("https://evil-aliyundrive.net/x").is_err());
        assert!(check_aliyun_url("https://aliyundrive.net.example.com/x").is_err());
        assert!(check_aliyun_url("file:///C:/x.zip").is_err());
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&other).ok();
    }

    #[test]
    fn restore_writes_only_backup_entries() {
        let dir = temp_dir("extract");
        let zip_path = dir.join("b.zip");
        {
            let mut zip = zip::ZipWriter::new(File::create(&zip_path).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            for (name, body) in [
                ("config.json", "{}"),
                ("history.db", "db"),
                ("plugins/translate/plugin.x/main.js", "js"),
                ("other.txt", "no"),
                ("logs/app.log", "no"),
                ("config.json/nested", "no"),
                ("plugins\\tts\\plugin.y\\main.js", "js"),
                ("..\\evil.txt", "no"),
                ("/abs.txt", "no"),
            ] {
                zip.start_file(name, opts).unwrap();
                zip.write_all(body.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();
        let mut archive = ZipArchive::new(File::open(&zip_path).unwrap()).unwrap();
        let skipped = extract_backup(&mut archive, &dest).unwrap();
        assert_eq!(skipped, 5);
        assert!(dest.join("plugins").join("tts").join("plugin.y").join("main.js").is_file());
        assert!(!dir.join("evil.txt").exists());
        assert!(dest.join("config.json").is_file());
        assert!(dest.join("history.db").is_file());
        assert!(dest.join("plugins/translate/plugin.x/main.js").is_file());
        assert!(!dest.join("other.txt").exists());
        assert!(!dest.join("logs").exists());
        std::fs::remove_dir_all(&dir).ok();
    }
}
