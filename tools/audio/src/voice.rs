//! `steamarm-audio voice-daemon`: the Mac's microphone for PulseAudio's
//! clients through VoiceProcessingIO, so that macOS offers its Mic Modes
//! (Aislamiento de voz) to games under SteamARM.
//!
//! PulseAudio side (written by `start`, see `voice_config`):
//!
//!   steamarm_voice_input   null sink, 48 kHz mono float32: the daemon plays
//!                          the processed microphone into it (pacat)
//!   steamarm_voice         remap source over its monitor, the default
//!                          source: what games record
//!
//! Not module-pipe-source: on macOS PulseAudio polls through select() and
//! takes a FIONREAD of 0 for a hang-up, and FIONREAD on a FIFO opened
//! O_RDWR (as pipe-source opens it) is always 0 on Darwin, so the source
//! unloads itself ("FIFO shutdown.") as soon as data arrives (MEASURED with
//! PulseAudio 17.0, 2026-12-08). Nor would it keep time: with no writer it
//! posts nothing and recording clients stall. The null sink runs on its own
//! clock and hands out silence whenever the microphone has nothing.
//!
//! The daemon follows the source's state (`pactl subscribe`): the microphone
//! is opened only while some client records steamarm_voice (state RUNNING)
//! and closed a few seconds after the last one stops (STEAMARM_VOICE_LINGER_MS,
//! default 4000), so macOS's orange indicator is off when nobody records.
//! The realtime capture callback only copies into a lock-free ring; a writer
//! thread moves the ring into pacat through a small socket (a backlog beyond
//! it is dropped, never queued up as delay).
//!
//! STEAMARM_VOICE_SOURCE=tone|silent replaces the microphone by a 440 Hz
//! tone or by nothing, for tests that must not open the real microphone.

use std::cell::UnsafeCell;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::Paths;

pub const SOURCE: &str = "steamarm_voice";
pub const SINK: &str = "steamarm_voice_input";
pub const RATE: u32 = 48000;
pub const CHANNELS: u32 = 1;

/// Ring of 2^15 frames (0.68 s): far more than a callback brings.
const RING_FRAMES: usize = 1 << 15;
/// Socket buffer between the daemon and pacat, each side (10 ms).
const SOCKET_BUFFER: i32 = 2048;
/// pacat's own buffer (STEAMARM_VOICE_LATENCY_MSEC). At 20 ms PulseAudio ran
/// the null sink at a 0.5 ms latency and the tone had gaps whenever pacat was
/// a few ms late (MEASURED, tests/audio/run.sh); at 40 ms the sink takes
/// ~10 ms blocks and pacat has ~30 ms of slack.
const PACAT_LATENCY_MSEC: u32 = 40;

/// The PulseAudio modules of the voice path, as `start` loads them.
/// norewinds=1: the null sink renders blocks of at most 50 ms. Otherwise,
/// with nobody asking it for a latency, it renders 2 s at a time, and a game
/// that starts recording got nothing for up to 2 s (1.75 s MEASURED).
pub fn sink_args() -> String {
    format!(
        "sink_name={SINK} norewinds=1 format=float32le rate={RATE} channels={CHANNELS} channel_map=mono \
         sink_properties='device.description=\"SteamARM: voz del micrófono (interno)\"'"
    )
}

pub fn source_args() -> String {
    format!(
        "source_name={SOURCE} master={SINK}.monitor format=float32le rate={RATE} \
         channels={CHANNELS} channel_map=mono master_channel_map=mono remix=no \
         source_properties='device.description=\"Micrófono de macOS (modos de micrófono)\" \
         device.icon_name=audio-input-microphone'"
    )
}

/// Lines for PulseAudio's startup script. `.nofail`: without them the
/// server still starts, with the Mac's microphone as before.
pub fn config() -> String {
    format!(
        ".nofail\nload-module module-null-sink {}\nload-module module-remap-source {}\nset-default-source {SOURCE}\n.fail\n",
        sink_args(),
        source_args()
    )
}

fn log(message: impl std::fmt::Display) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    eprintln!(
        "{}.{:03} voice: {message}",
        now.as_secs(),
        now.subsec_millis()
    );
}

/// Single-producer single-consumer ring of samples. The producer is the
/// capture callback (or the test tone), the consumer the writer thread.
pub struct Ring {
    buf: Box<[UnsafeCell<f32>]>,
    mask: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
    dropped: AtomicU64,
}

unsafe impl Sync for Ring {}

impl Ring {
    pub fn new(frames: usize) -> Ring {
        let n = frames.next_power_of_two();
        Ring {
            buf: (0..n).map(|_| UnsafeCell::new(0.0)).collect(),
            mask: n - 1,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// Producer only. What does not fit is dropped (and counted).
    pub fn push(&self, data: &[f32]) {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let free = self.buf.len() - head.wrapping_sub(tail);
        let n = data.len().min(free);
        for (i, sample) in data[..n].iter().enumerate() {
            unsafe { *self.buf[head.wrapping_add(i) & self.mask].get() = *sample };
        }
        self.head.store(head.wrapping_add(n), Ordering::Release);
        if n < data.len() {
            self.dropped
                .fetch_add((data.len() - n) as u64, Ordering::Relaxed);
        }
    }

    /// Consumer only.
    pub fn pop(&self, out: &mut [f32]) -> usize {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let n = head.wrapping_sub(tail).min(out.len());
        for (i, slot) in out[..n].iter_mut().enumerate() {
            *slot = unsafe { *self.buf[tail.wrapping_add(i) & self.mask].get() };
        }
        self.tail.store(tail.wrapping_add(n), Ordering::Release);
        n
    }
}

/// The daemon's end of the socket pacat reads. Writes never block: what the
/// socket cannot take is dropped in whole frames, and a write cut short is
/// finished before anything new goes out, so samples stay aligned.
struct Output {
    sock: UnixStream,
    pending: Vec<u8>,
    broken: bool,
    dropped: u64,
}

impl Output {
    fn flush(&mut self) -> bool {
        while !self.pending.is_empty() {
            match (&self.sock).write(&self.pending) {
                Ok(0) => {
                    self.broken = true;
                    return false;
                }
                Ok(n) => {
                    self.pending.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return false,
                Err(_) => {
                    self.broken = true;
                    return false;
                }
            }
        }
        true
    }

    fn send(&mut self, samples: &[f32]) {
        if self.broken {
            return;
        }
        if !self.flush() {
            self.dropped += samples.len() as u64;
            return;
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(samples.as_ptr() as *const u8, samples.len() * 4) };
        loop {
            match (&self.sock).write(bytes) {
                Ok(n) if n < bytes.len() => self.pending.extend_from_slice(&bytes[n..]),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.dropped += samples.len() as u64
                }
                Err(_) => self.broken = true,
            }
            break;
        }
    }
}

#[cfg(target_endian = "big")]
compile_error!("the voice path writes float32le straight from memory");

/// What the capture side, the writer thread and the control loop share.
pub struct Shared {
    ring: Ring,
    recording: AtomicBool,
    quit: AtomicBool,
    base: Instant,
    last_data_ms: AtomicU64,
    frames: AtomicU64,
    writer: OnceLock<Thread>,
    output: Mutex<Option<Output>>,
}

impl Shared {
    pub fn new() -> Shared {
        Shared {
            ring: Ring::new(RING_FRAMES),
            recording: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            base: Instant::now(),
            last_data_ms: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            writer: OnceLock::new(),
            output: Mutex::new(None),
        }
    }

    fn now_ms(&self) -> u64 {
        self.base.elapsed().as_millis() as u64 + 1
    }

    /// Realtime-safe: no allocation, no lock.
    pub fn deliver(&self, samples: &[f32]) {
        self.last_data_ms.store(self.now_ms(), Ordering::Relaxed);
        self.frames
            .fetch_add(samples.len() as u64, Ordering::Relaxed);
        if self.recording.load(Ordering::Relaxed) {
            self.ring.push(samples);
            if let Some(writer) = self.writer.get() {
                writer.unpark();
            }
        }
    }

    pub(crate) fn set_recording(&self, recording: bool) {
        self.recording.store(recording, Ordering::Release);
        if let Some(writer) = self.writer.get() {
            writer.unpark();
        }
    }

    /// Consumer side, for `voice-probe --capture`.
    #[cfg(target_os = "macos")]
    pub(crate) fn drain(&self, mut each: impl FnMut(&[f32])) {
        let mut buf = [0.0f32; 1024];
        loop {
            let n = self.ring.pop(&mut buf);
            if n == 0 {
                break;
            }
            each(&buf[..n]);
        }
    }

    /// Milliseconds since the capture side last brought data.
    fn silent_for_ms(&self) -> u64 {
        let last = self.last_data_ms.load(Ordering::Relaxed);
        if last == 0 {
            u64::MAX
        } else {
            self.now_ms().saturating_sub(last)
        }
    }
}

fn writer_loop(shared: Arc<Shared>) {
    let mut buf = vec![0.0f32; 4096];
    while !shared.quit.load(Ordering::Acquire) {
        let recording = shared.recording.load(Ordering::Acquire);
        thread::park_timeout(Duration::from_millis(if recording { 20 } else { 250 }));
        loop {
            let n = shared.ring.pop(&mut buf);
            if n == 0 {
                break;
            }
            if !shared.recording.load(Ordering::Acquire) {
                continue; // nobody records: never sent, never queued
            }
            if let Ok(mut output) = shared.output.lock() {
                if let Some(output) = output.as_mut() {
                    output.send(&buf[..n]);
                }
            }
        }
    }
}

/// Where the microphone comes from.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Vpio,
    Tone,
    Silent,
}

struct Config {
    kind: Kind,
    linger: Duration,
    latency_msec: u32,
    pacat: PathBuf,
    #[cfg(target_os = "macos")]
    vpio: crate::vpio::Options,
}

impl Config {
    fn from_env(paths: &Paths) -> Config {
        let kind = match env::var("STEAMARM_VOICE_SOURCE").as_deref() {
            Ok("tone") => Kind::Tone,
            Ok("silent") => Kind::Silent,
            _ => Kind::Vpio,
        };
        let linger = env::var("STEAMARM_VOICE_LINGER_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4000);
        Config {
            kind,
            linger: Duration::from_millis(linger),
            latency_msec: env::var("STEAMARM_VOICE_LATENCY_MSEC")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|v| (10..=500).contains(v))
                .unwrap_or(PACAT_LATENCY_MSEC),
            pacat: paths.pa.join("pacat"),
            #[cfg(target_os = "macos")]
            vpio: crate::vpio::Options::from_env(),
        }
    }
}

struct Tone {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Tone {
    fn start(shared: Arc<Shared>) -> Tone {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::spawn(move || {
            let start = Instant::now();
            let mut sent: u64 = 0;
            let mut block = [0.0f32; 480];
            while !flag.load(Ordering::Relaxed) {
                let due = (start.elapsed().as_secs_f64() * RATE as f64) as u64;
                while sent + block.len() as u64 <= due {
                    for (i, s) in block.iter_mut().enumerate() {
                        let t = (sent + i as u64) as f64 / RATE as f64;
                        *s = (0.25 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as f32;
                    }
                    shared.deliver(&block);
                    sent += block.len() as u64;
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
        Tone {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum Producer {
    #[cfg(target_os = "macos")]
    Vpio(crate::vpio::Vpio),
    Tone(#[allow(dead_code)] Tone),
    Silent,
}

/// The microphone open: pacat connected to steamarm_voice_input, and the
/// producer feeding it.
struct Session {
    producer: Producer,
    pacat: Child,
    opened: Instant,
    device: u32,
}

extern "C" {
    fn setsockopt(fd: i32, level: i32, name: i32, value: *const std::ffi::c_void, len: u32) -> i32;
}

fn socket_buffer(fd: i32, name: i32) {
    const SOL_SOCKET: i32 = 0xffff;
    let size = SOCKET_BUFFER;
    unsafe {
        setsockopt(
            fd,
            SOL_SOCKET,
            name,
            &size as *const i32 as *const std::ffi::c_void,
            4,
        )
    };
}

impl Session {
    fn open(config: &Config, shared: &Arc<Shared>, socket: &Path) -> Result<Session, String> {
        const SO_SNDBUF: i32 = 0x1001;
        const SO_RCVBUF: i32 = 0x1002;
        let (ours, theirs) = UnixStream::pair().map_err(|e| format!("socketpair: {e}"))?;
        socket_buffer(ours.as_raw_fd(), SO_SNDBUF);
        socket_buffer(theirs.as_raw_fd(), SO_RCVBUF);
        ours.set_nonblocking(true)
            .map_err(|e| format!("socket: {e}"))?;
        let mut pacat = Command::new(&config.pacat)
            .args([
                "--playback",
                "-s",
                &format!("unix:{}", socket.display()),
                "-d",
                SINK,
                "--raw",
                "--format=float32le",
                &format!("--rate={RATE}"),
                &format!("--channels={CHANNELS}"),
                "--channel-map=mono",
                &format!("--latency-msec={}", config.latency_msec),
                "--process-time-msec=10",
                "--client-name=steamarm-voice",
                "--stream-name=Micrófono (VoiceProcessingIO)",
            ])
            .env("LC_ALL", "C")
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| format!("start {}: {e}", config.pacat.display()))?;
        *shared.output.lock().unwrap_or_else(|e| e.into_inner()) = Some(Output {
            sock: ours,
            pending: Vec::new(),
            broken: false,
            dropped: 0,
        });
        let mut device = 0;
        let producer = match config.kind {
            Kind::Tone => Ok(Producer::Tone(Tone::start(shared.clone()))),
            Kind::Silent => Ok(Producer::Silent),
            #[cfg(target_os = "macos")]
            Kind::Vpio => {
                device = crate::vpio::default_input_device();
                crate::vpio::Vpio::start(shared.clone(), &config.vpio, &mut |m| log(m))
                    .map(Producer::Vpio)
            }
            #[cfg(not(target_os = "macos"))]
            Kind::Vpio => Err("VoiceProcessingIO exists only on macOS".to_owned()),
        };
        match producer {
            Ok(producer) => Ok(Session {
                producer,
                pacat,
                opened: Instant::now(),
                device,
            }),
            Err(error) => {
                *shared.output.lock().unwrap_or_else(|e| e.into_inner()) = None;
                let _ = pacat.kill();
                let _ = pacat.wait();
                Err(error)
            }
        }
    }

    fn close(mut self, shared: &Shared) {
        // The producer first: no callback may run once the socket is gone.
        drop(std::mem::replace(&mut self.producer, Producer::Silent));
        let output = shared
            .output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(output) = &output {
            if output.dropped > 0 {
                log(format!("{} samples dropped (pacat behind)", output.dropped));
            }
        }
        drop(output); // pacat sees the end of its input
        let _ = self.pacat.kill();
        let _ = self.pacat.wait();
    }

    /// Why this session must be made again, if it must.
    fn trouble(&mut self, shared: &Shared, recording: bool) -> Option<String> {
        if let Ok(Some(status)) = self.pacat.try_wait() {
            return Some(format!("pacat ended ({status})"));
        }
        let broken = shared
            .output
            .lock()
            .map(|o| o.as_ref().is_none_or(|o| o.broken))
            .unwrap_or(true);
        if broken {
            return Some("pacat stopped reading".into());
        }
        #[cfg(target_os = "macos")]
        if let Producer::Vpio(vpio) = &self.producer {
            if recording
                && self.opened.elapsed() > Duration::from_secs(3)
                && shared.silent_for_ms() > 2000
            {
                return Some(format!(
                    "no microphone data for {} ms ({} render errors)",
                    shared.silent_for_ms(),
                    vpio.errors()
                ));
            }
            let device = crate::vpio::default_input_device();
            if device != self.device {
                return Some(format!("default input device {} -> {device}", self.device));
            }
        }
        let _ = recording;
        None
    }

    fn name(&self) -> &'static str {
        match self.producer {
            #[cfg(target_os = "macos")]
            Producer::Vpio(_) => "VoiceProcessingIO",
            Producer::Tone(_) => "test tone",
            Producer::Silent => "nothing (test)",
        }
    }
}

enum Event {
    Changed,
    Lost,
}

fn pactl(paths: &Paths, socket: &Path) -> Command {
    let mut command = Command::new(paths.pa.join("pactl"));
    command
        .args(["-s", &format!("unix:{}", socket.display())])
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    command
}

/// `pactl subscribe`: an event about any source or source output is a
/// reason to look at steamarm_voice's state again.
fn monitor(paths: Paths, events: Sender<Event>, child_pid: Arc<AtomicI32>, shared: Arc<Shared>) {
    while !shared.quit.load(Ordering::Acquire) {
        let Some(socket) = crate::server(&paths) else {
            if events.send(Event::Lost).is_err() {
                return;
            }
            thread::sleep(Duration::from_secs(2));
            continue;
        };
        let child = pactl(&paths, &socket)
            .arg("subscribe")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else {
            thread::sleep(Duration::from_secs(2));
            continue;
        };
        child_pid.store(child.id() as i32, Ordering::Release);
        let _ = events.send(Event::Changed);
        if let Some(stdout) = child.stdout.take() {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if line.contains("source") && events.send(Event::Changed).is_err() {
                    let _ = child.kill();
                    break;
                }
            }
        }
        let _ = child.wait();
        child_pid.store(0, Ordering::Release);
        if events.send(Event::Lost).is_err() {
            return;
        }
        thread::sleep(Duration::from_secs(1));
    }
}

/// Ok(None): no steamarm_voice on the server; Ok(Some(true)): recorded.
fn voice_state(paths: &Paths, socket: &Path) -> Result<Option<bool>, ()> {
    let output = pactl(paths, socket)
        .args(["list", "short", "sources"])
        .stderr(Stdio::null())
        .output()
        .map_err(|_| ())?;
    if !output.status.success() {
        return Err(());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.split('\t').collect::<Vec<_>>())
        .find(|cols| cols.get(1) == Some(&SOURCE))
        .map(|cols| cols.last() == Some(&"RUNNING")))
}

fn write_state(paths: &Paths, state: &str) {
    let _ = fs::write(&paths.voice_state, format!("{state}\n"));
}

/// The daemon's lock: held for its whole life (one daemon per server), and
/// its pid inside for `stop`.
fn take_lock(paths: &Paths) -> Option<File> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&paths.voice_lock)
        .ok()?;
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return None,
        Err(fs::TryLockError::Error(e)) => log(format!("no lock ({e}); going on")),
    }
    let _ = file.set_len(0);
    let _ = writeln!(file, "{}", std::process::id());
    Some(file)
}

pub fn daemon(paths: &Paths) -> i32 {
    let Some(_lock) = take_lock(paths) else {
        return 0; // another daemon serves this server
    };
    let config = Config::from_env(paths);
    log(format!(
        "started (pid {}, microphone: {}, closes {} ms after the last recording)",
        std::process::id(),
        match config.kind {
            Kind::Vpio => "VoiceProcessingIO",
            Kind::Tone => "test tone",
            Kind::Silent => "nothing (test)",
        },
        config.linger.as_millis()
    ));
    write_state(paths, "cerrado");
    let shared = Arc::new(Shared::new());
    let writer = {
        let shared = shared.clone();
        thread::Builder::new()
            .name("voice-writer".into())
            .spawn(move || writer_loop(shared))
    };
    let Ok(writer) = writer else {
        log("cannot start the writer thread");
        return 1;
    };
    let _ = shared.writer.set(writer.thread().clone());
    let (events, received) = mpsc::channel();
    let subscriber = Arc::new(AtomicI32::new(0));
    {
        let (paths, subscriber, shared) = (paths.clone(), subscriber.clone(), shared.clone());
        thread::spawn(move || monitor(paths, events, subscriber, shared));
    }

    let mut session: Option<Session> = None;
    let mut socket: Option<PathBuf> = None;
    let mut last_recording: Option<Instant> = None;
    let mut retry_at: Option<Instant> = None;
    let mut absent_since: Option<Instant> = None;
    let mut lost_since: Option<Instant> = None;
    loop {
        let wait = if session.is_some() {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(5)
        };
        match received.recv_timeout(wait) {
            Ok(_) => {
                // A burst of events is one look.
                thread::sleep(Duration::from_millis(20));
                while received.try_recv().is_ok() {}
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        let mut state = socket.as_deref().map_or(Err(()), |s| voice_state(paths, s));
        if state.is_err() {
            socket = crate::server(paths);
            state = socket.as_deref().map_or(Err(()), |s| voice_state(paths, s));
        }
        let recording = match state {
            Ok(Some(running)) => {
                absent_since = None;
                lost_since = None;
                running
            }
            Ok(None) => {
                lost_since = None;
                let since = *absent_since.get_or_insert(now);
                if now.duration_since(since) > Duration::from_secs(15) {
                    log(format!("{SOURCE} is gone from the server: stopping"));
                    break;
                }
                false
            }
            Err(()) => {
                let since = *lost_since.get_or_insert(now);
                if now.duration_since(since) > Duration::from_secs(60) {
                    log("no PulseAudio server for a minute: stopping");
                    break;
                }
                false
            }
        };
        if recording != shared.recording.load(Ordering::Acquire) {
            log(if recording {
                "recording started"
            } else {
                "recording stopped"
            });
        }
        shared.set_recording(recording);
        if recording {
            last_recording = Some(now);
        }

        if let Some(open) = session.as_mut() {
            if let Some(trouble) = open.trouble(&shared, recording) {
                log(format!("{trouble}: closing the microphone"));
                if let Some(open) = session.take() {
                    open.close(&shared);
                }
                write_state(paths, "cerrado");
                retry_at = Some(now + Duration::from_secs(2));
            }
        }
        if recording && session.is_none() && retry_at.is_none_or(|t| now >= t) {
            match socket
                .as_deref()
                .map(|s| Session::open(&config, &shared, s))
            {
                Some(Ok(open)) => {
                    log(format!("microphone open ({})", open.name()));
                    write_state(paths, &format!("abierto ({})", open.name()));
                    session = Some(open);
                    retry_at = None;
                }
                Some(Err(error)) => {
                    log(format!("cannot open the microphone: {error}"));
                    write_state(paths, &format!("error: {error}"));
                    retry_at = Some(now + Duration::from_secs(10));
                }
                None => {}
            }
        }
        if !recording
            && session.is_some()
            && last_recording.is_none_or(|t| now.duration_since(t) >= config.linger)
        {
            if let Some(open) = session.take() {
                open.close(&shared);
            }
            log(format!(
                "microphone closed ({} frames captured, {} dropped in the ring)",
                shared.frames.load(Ordering::Relaxed),
                shared.ring.dropped.load(Ordering::Relaxed)
            ));
            write_state(paths, "cerrado");
        }
    }
    shared.set_recording(false);
    if let Some(open) = session.take() {
        open.close(&shared);
    }
    shared.quit.store(true, Ordering::Release);
    let pid = subscriber.load(Ordering::Acquire);
    if pid > 0 {
        let _ = Command::new("kill").arg(pid.to_string()).status();
    }
    let _ = fs::remove_file(&paths.voice_state);
    log("stopped");
    0
}

#[cfg(test)]
mod tests {
    use super::Ring;

    #[test]
    fn ring_keeps_order_and_drops_overflow() {
        let ring = Ring::new(8);
        ring.push(&[1.0, 2.0, 3.0]);
        let mut out = [0.0; 8];
        assert_eq!(ring.pop(&mut out[..2]), 2);
        assert_eq!(&out[..2], &[1.0, 2.0]);
        ring.push(&[4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0]);
        // 1 left + 7 fit; 11.0 is dropped.
        assert_eq!(ring.pop(&mut out), 8);
        assert_eq!(out, [3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0]);
        assert_eq!(ring.dropped.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(ring.pop(&mut out), 0);
    }
}
