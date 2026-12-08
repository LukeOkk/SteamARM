mod voice;
#[cfg(target_os = "macos")]
mod vpio;

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

#[derive(Clone)]
struct Paths {
    repo: PathBuf,
    pa: PathBuf,
    session: PathBuf,
    settings: PathBuf,
    dir: PathBuf,
    socket: PathBuf,
    log: PathBuf,
    conf: PathBuf,
    daemon_conf: PathBuf,
    server_file: PathBuf,
    binary_file: PathBuf,
    voice_lock: PathBuf,
    voice_state: PathBuf,
    voice_log: PathBuf,
}

fn selected(home: &Path, env_name: &str, name: &str) -> PathBuf {
    if let Some(path) = env::var_os(env_name).filter(|s| !s.is_empty()) {
        return PathBuf::from(path);
    }
    let preferred = home.join("Developer").join(name);
    let older = home.join(name);
    if preferred.is_dir() || !older.is_dir() {
        preferred
    } else {
        older
    }
}

fn paths() -> Paths {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let repo = env::var_os("STEAMARM_PROJECT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    let state = selected(&home, "STEAMARM_STATE", "SteamARM-roots");
    let build = selected(&home, "STEAMARM_BUILD", "SteamARM-build");
    let own_pa = build.join("pulseaudio/out/bin");
    let pa = if own_pa.join("pulseaudio").is_file()
        && env::var("STEAMARM_BREW_PULSE").as_deref() != Ok("1")
    {
        own_pa
    } else {
        PathBuf::from(env::var_os("BREW").unwrap_or_else(|| "/opt/homebrew".into()))
            .join("opt/pulseaudio/bin")
    };
    let root = env::var_os("LXRT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/lxrt-steamroot"));
    let dir = root.join("tmp/pulse");
    let launcher = state.join("launcher");
    Paths {
        repo: repo.clone(),
        pa,
        session: env::var_os("STEAMARM_SESSION_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| repo.join("build/steamarm-session")),
        settings: env::var_os("STEAMARM_SETTINGS_ENV_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| repo.join("build/steamarm-settings-env")),
        socket: dir.join("native"),
        dir,
        log: state.join("logs/pulseaudio.log"),
        conf: launcher.join("pulse.pa"),
        daemon_conf: launcher.join("pulse-daemon.conf"),
        server_file: launcher.join("pulse.socket"),
        binary_file: launcher.join("pulse.bin"),
        voice_lock: launcher.join("voice.lock"),
        voice_state: launcher.join("voice.state"),
        voice_log: state.join("logs/voice.log"),
    }
}

fn live(paths: &Paths, socket: &Path) -> bool {
    if !fs::metadata(socket).is_ok_and(|m| m.file_type().is_socket()) {
        return false;
    }
    Command::new(paths.pa.join("pactl"))
        .args(["-s", &format!("unix:{}", socket.display()), "info"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn server(paths: &Paths) -> Option<PathBuf> {
    let saved = fs::read_to_string(&paths.server_file)
        .ok()
        .map(|s| PathBuf::from(s.trim()));
    if let Some(saved) = saved.filter(|s| live(paths, s)) {
        return Some(saved);
    }
    live(paths, &paths.socket).then(|| paths.socket.clone())
}

fn pactl(paths: &Paths, args: &[&str]) -> io::Result<std::process::Output> {
    let socket = server(paths).ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotConnected, "PulseAudio socket is not live")
    })?;
    Command::new(paths.pa.join("pactl"))
        .args(["-s", &format!("unix:{}", socket.display())])
        .args(args)
        .output()
}

fn running(paths: &Paths) -> bool {
    server(paths).is_some()
}

fn command_capture(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn server_pid(paths: &Paths) -> Option<i32> {
    let pattern = format!("pulseaudio.*-F {}", paths.conf.display());
    command_capture("pgrep", &["-f", &pattern])?
        .lines()
        .find_map(|s| s.trim().parse().ok())
}

fn ps_command(pid: i32) -> Option<String> {
    command_capture("ps", &["-o", "command=", "-p", &pid.to_string()])
}

fn client_count(paths: &Paths) -> usize {
    pactl(paths, &["list", "clients", "short"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| !l.contains("pactl"))
                .count()
        })
        .unwrap_or(usize::MAX)
}

fn modules(paths: &Paths) -> Vec<PathBuf> {
    let Ok(output) = pactl(paths, &["list", "modules", "short"]) else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            if !line.contains("module-native-protocol-unix") {
                return None;
            }
            line.split_whitespace()
                .find_map(|word| word.strip_prefix("socket="))
                .filter(|socket| Path::new(socket) != paths.socket)
                .map(PathBuf::from)
        })
        .collect()
}

fn start(paths: &Paths, requested_volume: Option<&str>) -> Result<(), String> {
    let daemon = paths.pa.join("pulseaudio");
    if !daemon.is_file() {
        return Err(format!(
            "PulseAudio not installed at {} (install Homebrew pulseaudio)",
            daemon.display()
        ));
    }
    let voice_on = voice_enabled(paths);
    let mut restore = Vec::new();
    if running(paths) {
        if let Some(pid) = server_pid(paths) {
            let mut binary =
                ps_command(pid).and_then(|s| s.split_whitespace().next().map(PathBuf::from));
            if let Ok(saved) = fs::read_to_string(&paths.binary_file) {
                binary = Some(PathBuf::from(saved.trim()));
            }
            if let Some(binary) = binary {
                if binary != daemon && client_count(paths) == 0 {
                    restore = modules(paths);
                    let _ = Command::new("kill").arg(pid.to_string()).status();
                    for _ in 0..50 {
                        if !Command::new("kill")
                            .args(["-0", &pid.to_string()])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .is_ok_and(|s| s.success())
                        {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    let _ = fs::remove_file(&paths.socket);
                }
            }
        }
    }
    if !live(paths, &paths.socket) {
        fs::create_dir_all(&paths.dir)
            .map_err(|e| format!("create {}: {e}", paths.dir.display()))?;
        fs::create_dir_all(paths.log.parent().ok_or("invalid PulseAudio log path")?)
            .map_err(|e| format!("create log directory: {e}"))?;
        fs::create_dir_all(
            paths
                .conf
                .parent()
                .ok_or("invalid PulseAudio config path")?,
        )
        .map_err(|e| format!("create config directory: {e}"))?;
        let _ = fs::remove_file(&paths.socket);
        if running(paths) {
            let result = pactl(
                paths,
                &[
                    "load-module",
                    "module-native-protocol-unix",
                    &format!("socket={} auth-anonymous=1", paths.socket.display()),
                ],
            )
            .map_err(|e| format!("add PulseAudio socket: {e}"))?;
            if !result.status.success() {
                return Err(format!("cannot add socket at {}", paths.socket.display()));
            }
        } else {
            // The Mac's microphone through VoiceProcessingIO (voice.rs):
            // its sink and source load before the native socket, so a game
            // never sees the server without them.
            let voice = if voice_on {
                voice::config()
            } else {
                String::new()
            };
            fs::write(&paths.conf, format!(
                "load-module module-coreaudio-detect\n{voice}load-module module-native-protocol-unix socket={} auth-anonymous=1\nload-module module-always-sink\nload-module module-suspend-on-idle timeout=3\n",
                paths.socket.display()))
                .map_err(|e| format!("write PulseAudio config: {e}"))?;
            fs::write(&paths.daemon_conf,
                "default-sample-format = float32le\ndefault-sample-rate = 48000\nalternate-sample-rate = 44100\nresample-method = soxr-hq\navoid-resampling = yes\nflat-volumes = no\ndefault-fragments = 4\ndefault-fragment-size-msec = 20\n")
                .map_err(|e| format!("write PulseAudio daemon config: {e}"))?;
            let _ = fs::remove_file(&paths.log);
            let child = Command::new(&paths.session)
                .arg("detach")
                .arg(&daemon)
                .args([
                    "--daemonize=no",
                    "--exit-idle-time=-1",
                    "--use-pid-file=no",
                    "--disallow-exit",
                    "--disable-shm=yes",
                    "-n",
                    "-F",
                ])
                .arg(&paths.conf)
                .arg(format!("--log-target=file:{}", paths.log.display()))
                .env("PULSE_CONFIG", &paths.daemon_conf)
                .env("PYTHONCOERCECLOCALE", "0")
                .env("STEAMARM_SESSION_PY", "1")
                .current_dir(&paths.repo)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("start PulseAudio session: {e}"))?;
            drop(child);
            fs::write(&paths.server_file, format!("{}\n", paths.socket.display()))
                .map_err(|e| format!("write PulseAudio socket state: {e}"))?;
            fs::write(&paths.binary_file, format!("{}\n", daemon.display()))
                .map_err(|e| format!("write PulseAudio binary state: {e}"))?;
        }
        for i in 0..200 {
            if live(paths, &paths.socket) {
                break;
            }
            if i >= 19 && server_pid(paths).is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if !live(paths, &paths.socket) {
            let tail = command_capture("tail", &["-3", &paths.log.to_string_lossy()]);
            if let Some(tail) = tail {
                eprintln!("{tail}");
            }
            return Err(format!(
                "PulseAudio did not start: no socket at {} (log {})",
                paths.socket.display(),
                paths.log.display()
            ));
        }
    }
    for socket in restore {
        let _ = fs::remove_file(&socket);
        let _ = pactl(
            paths,
            &[
                "load-module",
                "module-native-protocol-unix",
                &format!("socket={} auth-anonymous=1", socket.display()),
            ],
        );
    }
    let modules = pactl(paths, &["list", "modules", "short"])
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("module-suspend-on-idle"))
        .unwrap_or(false);
    if !modules {
        let _ = pactl(
            paths,
            &["load-module", "module-suspend-on-idle", "timeout=3"],
        );
    }
    ensure_voice(paths, voice_on);
    follow_default(paths);
    if let Some(volume) = requested_volume.filter(|v| !v.is_empty()) {
        set_volume(paths, volume);
    }
    Ok(())
}

fn follow_default(paths: &Paths) {
    if !paths.settings.is_file() {
        return;
    }
    let Some(wanted) = command_capture(
        paths.settings.to_str().unwrap_or_default(),
        &["--default-output"],
    )
    .filter(|s| !s.is_empty()) else {
        return;
    };
    let Ok(output) = pactl(paths, &["list", "sinks"]) else {
        return;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut name = String::new();
    let mut selected = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(value) = trimmed
            .strip_prefix("Name:")
            .or_else(|| trimmed.strip_prefix("Nombre:"))
        {
            name = value.trim().to_owned();
        }
        if trimmed.contains(&format!("device.description = \"{wanted}\"")) && !name.is_empty() {
            selected = Some(name.clone());
            break;
        }
    }
    if let Some(sink) = selected {
        let _ = pactl(paths, &["set-default-sink", &sink]);
    }
}

/// Games record the Mac's microphone through VoiceProcessingIO (voice.rs),
/// so that macOS offers its Mic Modes to them. On unless
/// STEAMARM_VOICE_PROCESSING=0 or the setting voiceProcessing is false:
/// then PulseAudio's own CoreAudio source, as before.
fn voice_enabled(paths: &Paths) -> bool {
    if cfg!(not(target_os = "macos")) {
        return false;
    }
    if let Ok(value) = env::var("STEAMARM_VOICE_PROCESSING") {
        if !value.is_empty() {
            return !matches!(
                value.to_ascii_lowercase().as_str(),
                "0" | "off" | "false" | "no"
            );
        }
    }
    if paths.settings.is_file() {
        if let Some(value) = command_capture(
            paths.settings.to_str().unwrap_or_default(),
            &["--voice-processing"],
        ) {
            return value != "off";
        }
    }
    true
}

/// Index of the loaded module `name` whose arguments name `object`.
fn module_index(modules: &str, name: &str, object: &str) -> Option<String> {
    modules.lines().find_map(|line| {
        let cols = line.split('\t').collect::<Vec<_>>();
        (cols.get(1) == Some(&name)
            && cols
                .get(2)
                .is_some_and(|args| args.split_whitespace().any(|w| w == object)))
        .then(|| cols[0].to_owned())
    })
}

/// The voice sink and source on a running server (loaded at runtime into a
/// server that an older steamarm-audio started, unloaded when turned off),
/// and the daemon that feeds them.
fn ensure_voice(paths: &Paths, enabled: bool) {
    let modules = pactl(paths, &["list", "modules", "short"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let sink = module_index(
        &modules,
        "module-null-sink",
        &format!("sink_name={}", voice::SINK),
    );
    let source = module_index(
        &modules,
        "module-remap-source",
        &format!("source_name={}", voice::SOURCE),
    );
    if !enabled {
        stop_voice_helper(paths);
        for index in [source, sink].into_iter().flatten() {
            let _ = pactl(paths, &["unload-module", &index]);
        }
        return;
    }
    let loaded =
        |result: io::Result<std::process::Output>| result.is_ok_and(|o| o.status.success());
    let mut added = false;
    if sink.is_none() {
        if !loaded(pactl(
            paths,
            &["load-module", "module-null-sink", &voice::sink_args()],
        )) {
            eprintln!(
                "audio: cannot add the voice sink; games record the Mac's microphone directly"
            );
            return;
        }
        added = true;
    }
    if source.is_none() {
        if !loaded(pactl(
            paths,
            &["load-module", "module-remap-source", &voice::source_args()],
        )) {
            eprintln!(
                "audio: cannot add the voice source; games record the Mac's microphone directly"
            );
            return;
        }
        added = true;
    }
    if added {
        let _ = pactl(paths, &["set-default-source", voice::SOURCE]);
    }
    spawn_voice_helper(paths);
}

/// The voice daemon's pid while it runs (it holds the lock for its life).
fn voice_helper_pid(paths: &Paths) -> Option<i32> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&paths.voice_lock)
        .ok()?;
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            None
        }
        Err(fs::TryLockError::WouldBlock) => fs::read_to_string(&paths.voice_lock)
            .ok()?
            .trim()
            .parse()
            .ok(),
        Err(fs::TryLockError::Error(_)) => None,
    }
}

/// The daemon, detached like the server (its own session, so a stop of the
/// app's process group leaves it), its log in logs/voice.log.
fn spawn_voice_helper(paths: &Paths) {
    if voice_helper_pid(paths).is_some() {
        return;
    }
    let Ok(exe) = env::current_exe() else {
        return;
    };
    if let Some(dir) = paths.voice_log.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let Ok(log) = File::create(&paths.voice_log) else {
        return;
    };
    let Ok(err) = log.try_clone() else {
        return;
    };
    let child = Command::new(&paths.session)
        .arg("detach")
        .arg(exe)
        .arg("voice-daemon")
        .current_dir(&paths.repo)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(err)
        .spawn();
    match child {
        Ok(child) => drop(child),
        Err(e) => eprintln!("audio: cannot start the voice daemon: {e}"),
    }
}

extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
    fn getpgid(pid: i32) -> i32;
}

fn stop_voice_helper(paths: &Paths) {
    if let Some(pid) = voice_helper_pid(paths).filter(|pid| *pid > 1) {
        // It leads its own process group: its pacat and pactl go with it.
        const SIGTERM: i32 = 15;
        unsafe {
            if getpgid(pid) == pid {
                kill(-pid, SIGTERM);
            } else {
                kill(pid, SIGTERM);
            }
        }
        for _ in 0..30 {
            if voice_helper_pid(paths).is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    let _ = fs::remove_file(&paths.voice_state);
}

fn voice_status(paths: &Paths) -> String {
    if !voice_enabled(paths) {
        return "voice: off (STEAMARM_VOICE_PROCESSING=0 or voiceProcessing false)".into();
    }
    let state = pactl(paths, &["list", "short", "sources"])
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout).lines().find_map(|line| {
                let cols = line.split('\t').collect::<Vec<_>>();
                (cols.get(1) == Some(&voice::SOURCE))
                    .then(|| cols.last().copied().unwrap_or_default().to_owned())
            })
        });
    let Some(state) = state else {
        return format!(
            "voice: no {} source on the server (run start)",
            voice::SOURCE
        );
    };
    let daemon = match voice_helper_pid(paths) {
        Some(pid) => format!(
            "daemon {pid}, micrófono {}",
            fs::read_to_string(&paths.voice_state)
                .map(|s| s.trim().to_owned())
                .unwrap_or_else(|_| "?".into())
        ),
        None => "daemon not running".into(),
    };
    format!("voice: {} {state}, {daemon}", voice::SOURCE)
}

fn set_volume(paths: &Paths, input: &str) {
    let volume = input.parse::<u32>().unwrap_or(100).min(100);
    let _ = pactl(
        paths,
        &["set-sink-volume", "@DEFAULT_SINK@", &format!("{volume}%")],
    );
}

fn stop(paths: &Paths) {
    stop_voice_helper(paths);
    if running(paths) {
        let _ = pactl(paths, &["exit"]);
    }
    let pattern = format!("pulseaudio.*{}", paths.conf.display());
    let _ = Command::new("pkill").args(["-f", &pattern]).status();
    for file in [&paths.socket, &paths.server_file, &paths.binary_file] {
        let _ = fs::remove_file(file);
    }
}

fn run() -> Result<(), String> {
    let paths = paths();
    let args = env::args().skip(1).collect::<Vec<_>>();
    match args.first().map(String::as_str).unwrap_or("status") {
        "start" => start(&paths, args.get(1).map(String::as_str)),
        "volume" => {
            if !running(&paths) {
                start(&paths, None)?;
            }
            set_volume(&paths, args.get(1).map(String::as_str).unwrap_or("100"));
            Ok(())
        }
        "stop" => {
            stop(&paths);
            Ok(())
        }
        "follow" => {
            if running(&paths) {
                follow_default(&paths);
            }
            Ok(())
        }
        "status" => {
            if let Some(socket) = server(&paths) {
                let default = pactl(&paths, &["get-default-sink"])
                    .ok()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                    .unwrap_or_default();
                println!(
                    "audio: running ({}){}{}",
                    socket.display(),
                    if default.is_empty() {
                        ""
                    } else {
                        ", default sink "
                    },
                    default
                );
                println!("{}", voice_status(&paths));
            } else {
                println!("audio: stopped");
            }
            Ok(())
        }
        "voice-daemon" => match voice::daemon(&paths) {
            0 => Ok(()),
            _ => Err("voice daemon failed".into()),
        },
        #[cfg(target_os = "macos")]
        "voice-probe" => match vpio::probe(
            (args.get(1).map(String::as_str) == Some("--capture"))
                .then(|| args.get(2).and_then(|s| s.parse().ok()).unwrap_or(2.0)),
        ) {
            0 => Ok(()),
            _ => Err("VoiceProcessingIO setup failed".into()),
        },
        #[cfg(target_os = "macos")]
        "mic-modes" => match vpio::mic_modes(args.get(1).map(String::as_str) == Some("--status")) {
            0 => Ok(()),
            _ => Err("no Mic Mode panel".into()),
        },
        _ => Err("usage: audio.sh start [volume%] | volume N | follow | stop | status | voice-probe [--capture SECONDS] | mic-modes [--status]".into()),
    }
}

fn main() {
    if let Err(message) = run() {
        eprintln!("audio: {message}");
        std::process::exit(1);
    }
}
