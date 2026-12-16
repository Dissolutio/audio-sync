//! Private persistent settings and the XDG desktop autostart entry.

use crate::{engine::Role, network::NetworkId};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::Ipv4Addr,
    path::{Component, Path, PathBuf},
};

const AUTOSTART_FLAG: &str = "--autostart";
const AUTOSTART_FILE: &str = "audio-sync.desktop";

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub role: Option<Role>,
    pub key: Option<String>,
    pub host: Option<Ipv4Addr>,
    pub start_on_login: bool,
    /// Networks on which the Host may listen (identified by router MAC).
    pub trusted_networks: Vec<NetworkId>,
    /// Let the Host listen on any network. Off by default.
    pub allow_any_network: bool,
}

impl Settings {
    /// The Host's network policy: `None` allows any network, otherwise the trusted ids.
    pub fn trusted_network_ids(&self) -> Option<Vec<String>> {
        (!self.allow_any_network)
            .then(|| self.trusted_networks.iter().map(|n| n.id.clone()).collect())
    }

    /// Adds (or relabels) a trusted network.
    pub fn trust(&mut self, network: NetworkId) {
        match self
            .trusted_networks
            .iter_mut()
            .find(|n| n.id == network.id)
        {
            Some(existing) => existing.label = network.label,
            None => self.trusted_networks.push(network),
        }
    }
}

fn config_home() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("XDG_CONFIG_HOME") {
        let path = PathBuf::from(path);
        if path.is_absolute() {
            return Ok(path);
        }
    }
    let home = std::env::var_os("HOME").ok_or("HOME is required to locate settings.")?;
    let home = PathBuf::from(home);
    if !home.is_absolute() {
        return Err("HOME must be an absolute path.".into());
    }
    Ok(home.join(".config"))
}

/// Read saved settings. A missing file is treated as first run.
pub fn load() -> Result<Settings, String> {
    load_at(&config_home()?)
}

/// Atomically replace saved settings.
pub fn save(settings: &Settings) -> Result<(), String> {
    save_at(&config_home()?, settings)
}

/// Remove the stored pairing key, leaving the other settings intact.
pub fn forget_key() -> Result<Settings, String> {
    forget_key_at(&config_home()?)
}

fn forget_key_at(home: &Path) -> Result<Settings, String> {
    let mut settings = load_at(home)?;
    settings.key = None;
    save_at(home, &settings)?;
    Ok(settings)
}

/// Install or remove the XDG autostart entry. This does not save settings.
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let executable = if enabled {
        // AppImage's current_exe points inside its transient mount.
        match std::env::var_os("APPIMAGE").map(PathBuf::from) {
            Some(path) if path.is_absolute() => path,
            _ => std::env::current_exe().map_err(|e| e.to_string())?,
        }
    } else {
        PathBuf::new()
    };
    set_autostart_at(&config_home()?, enabled, &executable)
}

/// Whether this process was started by the installed autostart entry.
pub fn is_autostart_launch() -> bool {
    std::env::args_os().skip(1).any(|arg| arg == AUTOSTART_FLAG)
}

fn load_at(home: &Path) -> Result<Settings, String> {
    let dir = home.join("audio-sync");
    ensure_directory(&dir, true)?;
    let path = dir.join("config.json");
    let mut file = match open_private(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Settings::default()),
        Err(e) => return Err(format!("Cannot read settings: {e}")),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| format!("Invalid settings: {e}"))
}

fn save_at(home: &Path, settings: &Settings) -> Result<(), String> {
    let dir = home.join("audio-sync");
    ensure_directory(&dir, true)?;
    let data = serde_json::to_vec(settings).map_err(|e| e.to_string())?;
    atomic_write(&dir.join("config.json"), &data)
}

fn set_autostart_at(home: &Path, enabled: bool, executable: &Path) -> Result<(), String> {
    let dir = home.join("autostart");
    ensure_directory(&dir, false)?;
    let path = dir.join(AUTOSTART_FILE);
    if !enabled {
        reject_nonregular(&path)?;
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        };
    }
    let executable = executable.to_str().ok_or("Executable path is not UTF-8.")?;
    if !Path::new(executable).is_absolute() || executable.contains(['\n', '\r', '\0']) {
        return Err("Invalid autostart executable path.".into());
    }
    // Desktop Entry Exec has its own quoting rules, not shell quoting.
    let mut escaped = String::new();
    for ch in executable.chars() {
        match ch {
            '%' => escaped.push_str("%%"),
            '"' | '`' | '$' => {
                escaped.push_str("\\\\");
                escaped.push(ch);
            }
            '\\' => escaped.push_str("\\\\\\\\"),
            _ => escaped.push(ch),
        }
    }
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=Audio Sync\nExec=\"{escaped}\" {AUTOSTART_FLAG}\nTerminal=false\n"
    );
    atomic_write(&path, entry.as_bytes())
}

fn reject_nonregular(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => Err(format!(
            "{} must be a regular file, not a symlink.",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(unix)]
fn ensure_directory(path: &Path, private: bool) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    if !path.is_absolute() {
        return Err("Configuration path must be absolute.".into());
    }
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => current.push("/"),
            Component::Normal(part) => {
                current.push(part);
                match fs::symlink_metadata(&current) {
                    Ok(meta) if !meta.file_type().is_dir() => {
                        return Err(format!("{} must be a real directory.", current.display()));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        match fs::DirBuilder::new().mode(0o700).create(&current) {
                            Ok(()) => {}
                            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                                let meta =
                                    fs::symlink_metadata(&current).map_err(|e| e.to_string())?;
                                if !meta.file_type().is_dir() {
                                    return Err(format!(
                                        "{} must be a real directory.",
                                        current.display()
                                    ));
                                }
                            }
                            Err(e) => return Err(e.to_string()),
                        }
                    }
                    Err(e) => return Err(e.to_string()),
                }
            }
            _ => return Err("Invalid configuration path.".into()),
        }
    }
    if private {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_directory(_path: &Path, _private: bool) -> Result<(), String> {
    Err("Persistent settings are supported on Unix only.".into())
}

#[cfg(target_os = "linux")]
fn open_private(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    // O_NOFOLLOW prevents following symlinks; O_NONBLOCK avoids hanging on FIFOs.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 | 0x800)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Not a regular file",
        ));
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(not(target_os = "linux"))]
fn open_private(_path: &Path) -> io::Result<File> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "Linux only"))
}

#[cfg(unix)]
fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    reject_nonregular(path)?;
    let dir = path.parent().ok_or("Missing parent directory.")?;
    let id = crate::protocol::random_id()?;
    let suffix: String = id.iter().map(|b| format!("{b:02x}")).collect();
    let temp = dir.join(format!(".audio-sync-{suffix}.tmp"));
    let mut created = false;
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        created = true;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
        file.write_all(data)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        reject_nonregular(path)?;
        fs::rename(&temp, path).map_err(|e| e.to_string())?;
        File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| e.to_string())
    })();
    if result.is_err() && created {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(not(unix))]
fn atomic_write(_path: &Path, _data: &[u8]) -> Result<(), String> {
    Err("Persistent settings are supported on Unix only.".into())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct TestHome(PathBuf);

    impl TestHome {
        fn new() -> Self {
            let id: String = crate::protocol::random_id()
                .unwrap()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let path = std::env::current_dir()
                .unwrap()
                .join("target")
                .join(format!("config-test-{id}"));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn older_settings_default_to_trusted_networks_only() {
        // A config.json written before trusted networks existed.
        let settings: Settings =
            serde_json::from_str(r#"{"role":"host","key":null,"host":null,"start_on_login":true}"#)
                .unwrap();
        assert!(!settings.allow_any_network);
        assert_eq!(settings.trusted_network_ids(), Some(vec![]));
    }

    #[test]
    fn trusting_a_network_twice_keeps_one_entry_with_the_new_label() {
        let mut settings = Settings::default();
        let network = |label: &str| NetworkId {
            id: "bc:9a:8e:e7:c8:14".into(),
            label: label.into(),
            name: None,
        };
        settings.trust(network("router 192.168.1.254 via wlo1"));
        settings.trust(network("router 192.168.1.1 via wlo1"));
        assert_eq!(
            settings.trusted_networks,
            vec![network("router 192.168.1.1 via wlo1")]
        );
        assert_eq!(
            settings.trusted_network_ids(),
            Some(vec!["bc:9a:8e:e7:c8:14".to_string()])
        );
        settings.allow_any_network = true;
        assert_eq!(settings.trusted_network_ids(), None);
    }

    #[test]
    fn settings_round_trip_and_forget_key() {
        let home = TestHome::new();
        let default = load_at(&home.0).unwrap();
        assert!(default.key.is_none());
        assert!(!default.start_on_login);
        let settings = Settings {
            role: Some(Role::Sender),
            key: Some("example key".into()),
            host: Some("192.0.2.1".parse().unwrap()),
            start_on_login: true,
            trusted_networks: vec![NetworkId {
                id: "94:83:c4:01:02:03".into(),
                label: "router 192.168.8.1 via wlo1".into(),
                name: None,
            }],
            allow_any_network: false,
        };
        save_at(&home.0, &settings).unwrap();
        let path = home.0.join("audio-sync/config.json");
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let loaded = load_at(&home.0).unwrap();
        assert!(loaded.role == Some(Role::Sender));
        assert_eq!(loaded.host, settings.host);
        assert_eq!(loaded.key, settings.key);
        assert!(loaded.start_on_login);
        assert_eq!(loaded.trusted_networks, settings.trusted_networks);
        let forgotten = forget_key_at(&home.0).unwrap();
        assert!(forgotten.key.is_none());
        assert!(forgotten.role == Some(Role::Sender));
        assert_eq!(forgotten.host, settings.host);
        assert!(forgotten.start_on_login);
        assert!(!fs::read_to_string(path).unwrap().contains("example key"));
    }

    #[test]
    fn missing_fields_default_and_corrupt_json_is_not_overwritten() {
        let home = TestHome::new();
        let dir = home.0.join("audio-sync");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        fs::write(&path, br#"{"role":"host"}"#).unwrap();
        let settings = load_at(&home.0).unwrap();
        assert!(settings.role == Some(Role::Host));
        assert!(settings.key.is_none());
        assert!(!settings.start_on_login);
        fs::write(&path, b"{bad").unwrap();
        assert!(forget_key_at(&home.0).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{bad");
    }

    #[test]
    fn rejects_symlinks_for_settings_and_autostart() {
        let home = TestHome::new();
        let target = home.0.join("other");
        fs::create_dir(&target).unwrap();
        symlink(&target, home.0.join("audio-sync")).unwrap();
        assert!(load_at(&home.0).is_err());
        assert!(save_at(&home.0, &Settings::default()).is_err());
        fs::remove_file(home.0.join("audio-sync")).unwrap();
        fs::create_dir(home.0.join("audio-sync")).unwrap();
        let outside = target.join("data");
        fs::write(&outside, "unchanged").unwrap();
        symlink(&outside, home.0.join("audio-sync/config.json")).unwrap();
        assert!(load_at(&home.0).is_err());
        assert!(save_at(&home.0, &Settings::default()).is_err());
        fs::create_dir(home.0.join("autostart")).unwrap();
        symlink(&outside, home.0.join("autostart").join(AUTOSTART_FILE)).unwrap();
        assert!(set_autostart_at(&home.0, true, Path::new("/usr/bin/audio-sync")).is_err());
        assert!(set_autostart_at(&home.0, false, Path::new("")).is_err());
        assert_eq!(fs::read_to_string(outside).unwrap(), "unchanged");
    }

    #[test]
    fn autostart_entry_quotes_executable_and_can_be_removed() {
        let home = TestHome::new();
        set_autostart_at(&home.0, true, Path::new("/opt/My $App/100% \"sync\"")).unwrap();
        let path = home.0.join("autostart").join(AUTOSTART_FILE);
        let entry = fs::read_to_string(&path).unwrap();
        assert!(entry.contains("Exec=\"/opt/My \\\\$App/100%% \\\\\"sync\\\\\"\" --autostart\n"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        set_autostart_at(&home.0, false, Path::new("")).unwrap();
        set_autostart_at(&home.0, false, Path::new("")).unwrap();
        assert!(!path.exists());
        assert!(set_autostart_at(&home.0, true, Path::new("/bad\npath")).is_err());
    }
}
