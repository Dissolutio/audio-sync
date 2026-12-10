use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{Arc, Mutex},
};

fn pactl(args: &[&str]) -> Result<String, String> {
    let output = Command::new("pactl")
        .args(args)
        .output()
        .map_err(|e| format!("Cannot run pactl (install pulseaudio-utils): {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "pactl {}: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn list(kind: &str) -> Result<Vec<Value>, String> {
    serde_json::from_str(&pactl(&["--format=json", "list", kind])?).map_err(|e| e.to_string())
}

pub fn default_sink() -> Result<String, String> {
    let sink = pactl(&["get-default-sink"])?;
    if sink.is_empty() || sink.starts_with("audiosync_") {
        return Err(
            "Select a real output (your headphones) in system audio settings first.".into(),
        );
    }
    Ok(sink)
}

#[derive(Serialize, Deserialize)]
struct Journal {
    original: String,
    virtual_sink: String,
}

pub fn journal_path() -> Result<PathBuf, String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .ok_or("XDG_RUNTIME_DIR is required for safe audio routing recovery.")?;
    let dir = PathBuf::from(runtime).join("audio-sync");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::symlink_metadata(&dir)
            .map_err(|e| e.to_string())?
            .file_type()
            .is_symlink()
        {
            return Err("Audio recovery directory must not be a symlink.".into());
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    }
    Ok(dir.join("routing.json"))
}

fn sink_index(sinks: &[Value], name: &str) -> Option<u64> {
    sinks.iter().find(|s| s["name"].as_str() == Some(name))?["index"].as_u64()
}

fn move_streams(from: u64, to: &str) -> Result<(), String> {
    for input in list("sink-inputs")? {
        if input["sink"].as_u64() == Some(from) {
            let id = input["index"]
                .as_u64()
                .ok_or("Missing PulseAudio stream index.")?;
            if let Err(error) = pactl(&["move-sink-input", &id.to_string(), to]) {
                // Applications may close streams while routing is being restored.
                if list("sink-inputs")?
                    .iter()
                    .any(|i| i["index"].as_u64() == Some(id))
                {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

pub fn recover(path: &Path) -> Result<(), String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let journal: Journal = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if !journal.virtual_sink.starts_with("audiosync_") {
        return Err("Invalid audio recovery journal.".into());
    }
    let sinks = list("sinks")?;
    if let Some(index) = sink_index(&sinks, &journal.virtual_sink) {
        let current = pactl(&["get-default-sink"])?;
        let target = if sink_index(&sinks, &journal.original).is_some() {
            journal.original.clone()
        } else {
            sinks
                .iter()
                .filter_map(|s| s["name"].as_str())
                .find(|name| !name.starts_with("audiosync_"))
                .ok_or("Reconnect an audio output, then turn OFF again to restore routing.")?
                .to_owned()
        };
        if current == journal.virtual_sink {
            pactl(&["set-default-sink", &target])?;
        }
        move_streams(index, &target)?;
        // Resolve by exact resource name; module IDs can be reused after a server restart.
        for line in pactl(&["list", "short", "modules"])?.lines() {
            let columns: Vec<_> = line.split('\t').collect();
            let owns_sink = columns.get(1) == Some(&"module-null-sink")
                && columns
                    .get(2)
                    .unwrap_or(&"")
                    .split_whitespace()
                    .any(|arg| arg == format!("sink_name={}", journal.virtual_sink));
            if owns_sink {
                let id = columns[0].parse::<u32>().map_err(|e| e.to_string())?;
                pactl(&["unload-module", &id.to_string()])?;
            }
        }
        if sink_index(&list("sinks")?, &journal.virtual_sink).is_some() {
            return Err("Virtual sink is still active; audio recovery will be retried.".into());
        }
    }
    fs::remove_file(path).map_err(|e| e.to_string())
}

pub fn route_sender(path: &Path) -> Result<String, String> {
    recover(path)?;
    let original = default_sink()?;
    let index = sink_index(&list("sinks")?, &original).ok_or("Default output disappeared.")?;
    let suffix: String = crate::protocol::random_id()?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let virtual_sink = format!("audiosync_{suffix}");
    let journal = Journal {
        original,
        virtual_sink: virtual_sink.clone(),
    };
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|e| e.to_string())?;
    file.write_all(&serde_json::to_vec(&journal).map_err(|e| e.to_string())?)
        .and_then(|_| file.sync_all())
        .map_err(|e| e.to_string())?;
    let result = (|| {
        pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={virtual_sink}"),
            "rate=48000",
            "channels=2",
            "sink_properties=device.description=AudioSync",
        ])?;
        pactl(&["set-default-sink", &virtual_sink])?;
        move_streams(index, &virtual_sink)?;
        Ok(format!("{virtual_sink}.monitor"))
    })();
    if result.is_err() {
        recover(path)?;
    }
    result
}

#[derive(Default)]
struct Children {
    stopped: bool,
    children: Vec<(&'static str, Child)>,
}

#[derive(Clone, Default)]
pub struct Processes(Arc<Mutex<Children>>);

impl Processes {
    pub fn capture(&self, monitor: &str) -> Result<ChildStdout, String> {
        let mut state = self.0.lock().unwrap();
        if state.stopped {
            return Err("Session has stopped.".into());
        }
        let mut child = Command::new("parec")
            .args([
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
                "--latency-msec=10",
                "--process-time-msec=10",
                &format!("--device={monitor}"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Cannot start parec: {e}"))?;
        let stdout = child.stdout.take().ok_or("Missing capture pipe.")?;
        state.children.push(("parec", child));
        Ok(stdout)
    }

    pub fn playback(&self) -> Result<ChildStdin, String> {
        let mut state = self.0.lock().unwrap();
        if state.stopped {
            return Err("Session has stopped.".into());
        }
        let mut child = Command::new("paplay")
            .args([
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
                "--latency-msec=10",
                "--process-time-msec=10",
                "--client-name=AudioSync",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Cannot start paplay: {e}"))?;
        let stdin = child.stdin.take().ok_or("Missing playback pipe.")?;
        if let Err(error) = Self::bound_playback_pipe(&stdin) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        state.children.push(("paplay", child));
        Ok(stdin)
    }

    pub fn stop_playback(&self) {
        let mut state = self.0.lock().unwrap();
        if let Some(index) = state
            .children
            .iter()
            .position(|(name, _)| *name == "paplay")
        {
            let (_, mut child) = state.children.swap_remove(index);
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub fn check(&self) -> Result<(), String> {
        for (name, child) in self.0.lock().unwrap().children.iter_mut() {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                return Err(format!(
                    "{name} exited ({status}); check the selected audio output."
                ));
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn bound_playback_pipe(stdin: &ChildStdin) -> Result<(), String> {
        use std::os::fd::AsRawFd;
        unsafe extern "C" {
            fn fcntl(fd: std::ffi::c_int, cmd: std::ffi::c_int, ...) -> std::ffi::c_int;
        }
        const F_SETPIPE_SZ: std::ffi::c_int = 1031;
        const PIPE_BYTES: std::ffi::c_int = 4096;
        // Linux rounds to a page; reject larger pipes rather than silently increasing latency.
        let size = unsafe { fcntl(stdin.as_raw_fd(), F_SETPIPE_SZ, PIPE_BYTES) };
        if size != PIPE_BYTES {
            return Err(format!(
                "Cannot bound playback pipe to 4096 bytes (result {size})."
            ));
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn bound_playback_pipe(_: &ChildStdin) -> Result<(), String> {
        Err("Playback requires Linux.".into())
    }

    pub fn stop(&self) {
        let mut state = self.0.lock().unwrap();
        state.stopped = true;
        Self::terminate(&mut state);
    }

    pub fn cleanup(&self) {
        let mut state = self.0.lock().unwrap();
        Self::terminate(&mut state);
    }

    fn terminate(state: &mut Children) {
        for (_, child) in state.children.iter_mut() {
            let _ = child.kill();
        }
        for (_, child) in state.children.iter_mut() {
            let _ = child.wait();
        }
        state.children.clear();
    }
}

impl Drop for Processes {
    fn drop(&mut self) {
        if Arc::strong_count(&self.0) == 1 {
            self.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_sessions_cannot_spawn_orphan_audio_processes() {
        let processes = Processes::default();
        processes.stop();
        assert!(processes.capture("unused.monitor").is_err());
        assert!(processes.playback().is_err());
        processes.stop();
        assert!(processes.0.lock().unwrap().children.is_empty());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn playback_pipe_blocks_after_4096_bytes() {
        use std::{io::Write, thread, time::Duration};
        let mut child = Command::new("sleep")
            .arg("5")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        Processes::bound_playback_pipe(&stdin).unwrap();
        let writer = thread::spawn(move || stdin.write_all(&[0; 8192]));
        thread::sleep(Duration::from_millis(100));
        assert!(!writer.is_finished());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(writer.join().unwrap().is_err());
    }

    #[test]
    #[ignore = "requires a running PulseAudio or pipewire-pulse server"]
    fn routing_restores_default_existing_and_new_streams() {
        let journal = journal_path().unwrap().with_file_name("test-routing.json");
        let original = default_sink().unwrap();
        let processes = Processes::default();
        let mut existing = processes.playback().unwrap();
        use std::{io::Write, thread, time::Duration};
        existing.write_all(&[0; 7680]).unwrap();
        thread::sleep(Duration::from_millis(100));
        let monitor = route_sender(&journal).unwrap();
        let virtual_sink = monitor.strip_suffix(".monitor").unwrap();
        assert_eq!(pactl(&["get-default-sink"]).unwrap(), virtual_sink);
        let mut new_stream = processes.playback().unwrap();
        new_stream.write_all(&[0; 7680]).unwrap();
        thread::sleep(Duration::from_millis(100));
        let index = sink_index(&list("sinks").unwrap(), virtual_sink).unwrap();
        assert!(
            list("sink-inputs")
                .unwrap()
                .iter()
                .filter(|i| i["sink"].as_u64() == Some(index))
                .count()
                >= 2
        );
        recover(&journal).unwrap();
        assert_eq!(default_sink().unwrap(), original);
        assert!(sink_index(&list("sinks").unwrap(), virtual_sink).is_none());
        let index = sink_index(&list("sinks").unwrap(), &original).unwrap();
        assert!(
            list("sink-inputs")
                .unwrap()
                .iter()
                .filter(|i| i["sink"].as_u64() == Some(index))
                .count()
                >= 2
        );
        assert!(!journal.exists());
        recover(&journal).unwrap();
        processes.stop();
    }
}
