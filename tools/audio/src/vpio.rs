//! The Mac's microphone through VoiceProcessingIO, the only capture path
//! macOS offers its Mic Modes (Control Center → Modo de micrófono: Estándar,
//! Aislamiento de voz, Espectro amplio) to. PulseAudio's own CoreAudio source
//! reads the device through a HAL IOProc, so with it the option never shows.
//!
//! Hand-written FFI to AudioToolbox, CoreAudio and (looked up at run time,
//! only by `voice-probe` and `mic-modes`) AVFoundation: no crates.
#![allow(non_upper_case_globals)]

use std::cell::UnsafeCell;
use std::env;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::Arc;

use crate::voice::{Shared, CHANNELS, RATE};

pub type OSStatus = i32;
type AudioUnit = *mut c_void;
type AudioComponent = *mut c_void;

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

const kAudioUnitType_Output: u32 = fourcc(b"auou");
const kAudioUnitSubType_VoiceProcessingIO: u32 = fourcc(b"vpio");
const kAudioUnitManufacturer_Apple: u32 = fourcc(b"appl");
const kAudioFormatLinearPCM: u32 = fourcc(b"lpcm");
const kAudioFormatFlagIsFloat: u32 = 1 << 0;
const kAudioFormatFlagIsPacked: u32 = 1 << 3;

const kAudioUnitScope_Global: u32 = 0;
const kAudioUnitScope_Input: u32 = 1;
const kAudioUnitScope_Output: u32 = 2;
/// Element 0 is the speaker side of an I/O unit, element 1 the microphone.
const BUS_SPEAKER: u32 = 0;
const BUS_MIC: u32 = 1;

const kAudioUnitProperty_StreamFormat: u32 = 8;
const kAudioUnitProperty_MaximumFramesPerSlice: u32 = 14;
const kAudioUnitProperty_SetRenderCallback: u32 = 23;
const kAudioOutputUnitProperty_EnableIO: u32 = 2003;
const kAudioOutputUnitProperty_SetInputCallback: u32 = 2005;
const kAUVoiceIOProperty_VoiceProcessingEnableAGC: u32 = 2101;
const kAUVoiceIOProperty_OtherAudioDuckingConfiguration: u32 = 2108;
const kAudioUnitRenderAction_OutputIsSilence: u32 = 1 << 4;

const kAUVoiceIOOtherAudioDuckingLevelDefault: u32 = 0;
const kAUVoiceIOOtherAudioDuckingLevelMin: u32 = 10;
const kAUVoiceIOOtherAudioDuckingLevelMid: u32 = 20;
const kAUVoiceIOOtherAudioDuckingLevelMax: u32 = 30;

const kAudioObjectSystemObject: u32 = 1;
const kAudioHardwarePropertyDefaultInputDevice: u32 = fourcc(b"dIn ");
const kAudioObjectPropertyScopeGlobal: u32 = fourcc(b"glob");
const kAudioObjectPropertyElementMain: u32 = 0;

/// The most frames one capture callback may bring (MaximumFramesPerSlice).
const MAX_FRAMES: usize = 4096;

#[repr(C)]
struct AudioComponentDescription {
    component_type: u32,
    component_sub_type: u32,
    component_manufacturer: u32,
    component_flags: u32,
    component_flags_mask: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioBuffer {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    number_buffers: u32,
    buffers: [AudioBuffer; 1],
}

type AURenderCallback =
    extern "C" fn(*mut c_void, *mut u32, *const c_void, u32, u32, *mut AudioBufferList) -> OSStatus;

#[repr(C)]
struct AURenderCallbackStruct {
    input_proc: AURenderCallback,
    input_proc_ref_con: *mut c_void,
}

/// AUVoiceIOOtherAudioDuckingConfiguration: { Boolean; UInt32 }.
#[repr(C)]
#[derive(Default)]
struct DuckingConfiguration {
    enable_advanced_ducking: u8,
    ducking_level: u32,
}

#[repr(C)]
struct AudioObjectPropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    fn AudioComponentFindNext(
        component: AudioComponent,
        desc: *const AudioComponentDescription,
    ) -> AudioComponent;
    fn AudioComponentInstanceNew(component: AudioComponent, out: *mut AudioUnit) -> OSStatus;
    fn AudioComponentInstanceDispose(unit: AudioUnit) -> OSStatus;
    fn AudioUnitSetProperty(
        unit: AudioUnit,
        id: u32,
        scope: u32,
        element: u32,
        data: *const c_void,
        size: u32,
    ) -> OSStatus;
    fn AudioUnitGetProperty(
        unit: AudioUnit,
        id: u32,
        scope: u32,
        element: u32,
        data: *mut c_void,
        size: *mut u32,
    ) -> OSStatus;
    fn AudioUnitInitialize(unit: AudioUnit) -> OSStatus;
    fn AudioUnitUninitialize(unit: AudioUnit) -> OSStatus;
    fn AudioOutputUnitStart(unit: AudioUnit) -> OSStatus;
    fn AudioOutputUnitStop(unit: AudioUnit) -> OSStatus;
    fn AudioUnitRender(
        unit: AudioUnit,
        flags: *mut u32,
        timestamp: *const c_void,
        bus: u32,
        frames: u32,
        data: *mut AudioBufferList,
    ) -> OSStatus;
}

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyData(
        object: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
}

#[link(name = "objc")]
extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
}

/// "-10875 ('fmt?')" style text for an OSStatus.
pub fn status_text(status: OSStatus) -> String {
    if status == 0 {
        return "ok".into();
    }
    let bytes = (status as u32).to_be_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        format!("{status} ('{}')", String::from_utf8_lossy(&bytes))
    } else {
        status.to_string()
    }
}

fn client_format() -> AudioStreamBasicDescription {
    let bytes = 4 * CHANNELS;
    AudioStreamBasicDescription {
        sample_rate: RATE as f64,
        format_id: kAudioFormatLinearPCM,
        format_flags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        bytes_per_packet: bytes,
        frames_per_packet: 1,
        bytes_per_frame: bytes,
        channels_per_frame: CHANNELS,
        bits_per_channel: 32,
        reserved: 0,
    }
}

/// How the unit is set up. The speaker side stays enabled and plays
/// silence: with it disabled AudioUnitInitialize fails with -10875
/// (MEASURED on macOS 27.2, `steamarm-audio voice-probe`, 2026-12-08).
/// Environment overrides, for trying things out:
/// STEAMARM_VOICE_DUCKING=default|min|mid|max (min: games' sound is lowered
/// as little as macOS allows while the microphone is open);
/// STEAMARM_VOICE_AGC=0|1 (unset: Apple's default, on).
#[derive(Clone)]
pub struct Options {
    speaker: bool,
    pub ducking: u32,
    pub agc: Option<u32>,
}

impl Options {
    pub fn from_env() -> Options {
        let ducking = match env::var("STEAMARM_VOICE_DUCKING").as_deref() {
            Ok("default") => kAUVoiceIOOtherAudioDuckingLevelDefault,
            Ok("mid") => kAUVoiceIOOtherAudioDuckingLevelMid,
            Ok("max") => kAUVoiceIOOtherAudioDuckingLevelMax,
            _ => kAUVoiceIOOtherAudioDuckingLevelMin,
        };
        Options {
            speaker: true,
            ducking,
            agc: match env::var("STEAMARM_VOICE_AGC").as_deref() {
                Ok("0") => Some(0),
                Ok("1") => Some(1),
                _ => None,
            },
        }
    }
}

/// What the capture callback reaches through its refcon. Only the callback
/// touches `scratch`; nothing here allocates or locks.
struct Capture {
    unit: AtomicPtr<c_void>,
    scratch: UnsafeCell<Box<[f32]>>,
    shared: Arc<Shared>,
    errors: AtomicU64,
}

unsafe impl Sync for Capture {}

/// Realtime thread: pull the processed microphone block and hand it on.
extern "C" fn capture_proc(
    refcon: *mut c_void,
    flags: *mut u32,
    timestamp: *const c_void,
    bus: u32,
    frames: u32,
    _data: *mut AudioBufferList,
) -> OSStatus {
    let capture = unsafe { &*(refcon as *const Capture) };
    let unit = capture.unit.load(Ordering::Acquire);
    let scratch = unsafe { &mut *capture.scratch.get() };
    let samples = frames as usize * CHANNELS as usize;
    if unit.is_null() || samples > scratch.len() {
        capture.errors.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    let mut list = AudioBufferList {
        number_buffers: 1,
        buffers: [AudioBuffer {
            number_channels: CHANNELS,
            data_byte_size: (samples * 4) as u32,
            data: scratch.as_mut_ptr() as *mut c_void,
        }],
    };
    let status = unsafe { AudioUnitRender(unit, flags, timestamp, bus, frames, &mut list) };
    if status == 0 {
        let got = (list.buffers[0].data_byte_size as usize / 4).min(samples);
        capture.shared.deliver(&scratch[..got]);
    } else {
        capture.errors.fetch_add(1, Ordering::Relaxed);
    }
    0
}

/// Realtime thread: the speaker side plays nothing.
extern "C" fn silence_proc(
    _refcon: *mut c_void,
    flags: *mut u32,
    _timestamp: *const c_void,
    _bus: u32,
    _frames: u32,
    data: *mut AudioBufferList,
) -> OSStatus {
    unsafe {
        if !data.is_null() {
            let list = &mut *data;
            let buffers = std::slice::from_raw_parts_mut(
                list.buffers.as_mut_ptr(),
                list.number_buffers as usize,
            );
            for buffer in buffers {
                if !buffer.data.is_null() {
                    ptr::write_bytes(buffer.data as *mut u8, 0, buffer.data_byte_size as usize);
                }
            }
        }
        if !flags.is_null() {
            *flags |= kAudioUnitRenderAction_OutputIsSilence;
        }
    }
    0
}

fn set<T>(unit: AudioUnit, id: u32, scope: u32, element: u32, value: &T) -> OSStatus {
    unsafe {
        AudioUnitSetProperty(
            unit,
            id,
            scope,
            element,
            value as *const T as *const c_void,
            size_of::<T>() as u32,
        )
    }
}

fn get<T: Default>(unit: AudioUnit, id: u32, scope: u32, element: u32) -> Result<T, OSStatus> {
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    let status = unsafe {
        AudioUnitGetProperty(
            unit,
            id,
            scope,
            element,
            &mut value as *mut T as *mut c_void,
            &mut size,
        )
    };
    if status == 0 {
        Ok(value)
    } else {
        Err(status)
    }
}

/// One VoiceProcessingIO instance. Dropping it stops the microphone.
pub struct Vpio {
    unit: AudioUnit,
    capture: Box<Capture>,
    initialized: bool,
    running: bool,
}

unsafe impl Send for Vpio {}

impl Vpio {
    /// Find, instantiate and configure the unit; nothing is opened yet.
    /// `report` hears every step and its status.
    fn create(
        shared: Arc<Shared>,
        options: &Options,
        report: &mut dyn FnMut(&str, OSStatus),
    ) -> Result<Vpio, String> {
        let description = AudioComponentDescription {
            component_type: kAudioUnitType_Output,
            component_sub_type: kAudioUnitSubType_VoiceProcessingIO,
            component_manufacturer: kAudioUnitManufacturer_Apple,
            component_flags: 0,
            component_flags_mask: 0,
        };
        let component = unsafe { AudioComponentFindNext(ptr::null_mut(), &description) };
        if component.is_null() {
            report("AudioComponentFindNext(vpio)", -1);
            return Err("no VoiceProcessingIO audio unit on this Mac".into());
        }
        report("AudioComponentFindNext(vpio)", 0);
        let mut unit: AudioUnit = ptr::null_mut();
        let status = unsafe { AudioComponentInstanceNew(component, &mut unit) };
        report("AudioComponentInstanceNew", status);
        if status != 0 || unit.is_null() {
            return Err(format!(
                "AudioComponentInstanceNew: {}",
                status_text(status)
            ));
        }
        let vpio = Vpio {
            unit,
            capture: Box::new(Capture {
                unit: AtomicPtr::new(ptr::null_mut()),
                scratch: UnsafeCell::new(
                    vec![0.0; MAX_FRAMES * 2 * CHANNELS as usize].into_boxed_slice(),
                ),
                shared,
                errors: AtomicU64::new(0),
            }),
            initialized: false,
            running: false,
        };
        let format = client_format();
        let one: u32 = 1;
        let speaker: u32 = options.speaker.into();
        let capture = AURenderCallbackStruct {
            input_proc: capture_proc,
            input_proc_ref_con: &*vpio.capture as *const Capture as *mut c_void,
        };
        let silence = AURenderCallbackStruct {
            input_proc: silence_proc,
            input_proc_ref_con: ptr::null_mut(),
        };
        let max_frames = MAX_FRAMES as u32;
        // (step, status, required)
        let mut steps: Vec<(&str, OSStatus, bool)> = vec![
            (
                "EnableIO input (bus 1) = 1",
                set(
                    unit,
                    kAudioOutputUnitProperty_EnableIO,
                    kAudioUnitScope_Input,
                    BUS_MIC,
                    &one,
                ),
                true,
            ),
            (
                if options.speaker {
                    "EnableIO output (bus 0) = 1 (silence)"
                } else {
                    "EnableIO output (bus 0) = 0"
                },
                set(
                    unit,
                    kAudioOutputUnitProperty_EnableIO,
                    kAudioUnitScope_Output,
                    BUS_SPEAKER,
                    &speaker,
                ),
                false,
            ),
            (
                "StreamFormat bus 1 output scope: 48000 Hz mono float32",
                set(
                    unit,
                    kAudioUnitProperty_StreamFormat,
                    kAudioUnitScope_Output,
                    BUS_MIC,
                    &format,
                ),
                true,
            ),
        ];
        if options.speaker {
            steps.push((
                "StreamFormat bus 0 input scope: 48000 Hz mono float32",
                set(
                    unit,
                    kAudioUnitProperty_StreamFormat,
                    kAudioUnitScope_Input,
                    BUS_SPEAKER,
                    &format,
                ),
                true,
            ));
            steps.push((
                "SetRenderCallback bus 0 (silence)",
                set(
                    unit,
                    kAudioUnitProperty_SetRenderCallback,
                    kAudioUnitScope_Input,
                    BUS_SPEAKER,
                    &silence,
                ),
                true,
            ));
        }
        steps.push((
            "MaximumFramesPerSlice = 4096",
            set(
                unit,
                kAudioUnitProperty_MaximumFramesPerSlice,
                kAudioUnitScope_Global,
                0,
                &max_frames,
            ),
            false,
        ));
        steps.push((
            "SetInputCallback",
            set(
                unit,
                kAudioOutputUnitProperty_SetInputCallback,
                kAudioUnitScope_Global,
                0,
                &capture,
            ),
            true,
        ));
        if let Some(agc) = options.agc {
            steps.push((
                "VoiceProcessingEnableAGC",
                set(
                    unit,
                    kAUVoiceIOProperty_VoiceProcessingEnableAGC,
                    kAudioUnitScope_Global,
                    0,
                    &agc,
                ),
                false,
            ));
        }
        steps.push((
            "OtherAudioDuckingConfiguration (advanced off, level min)",
            vpio.set_ducking(options),
            false,
        ));
        for (step, status, required) in steps {
            report(step, status);
            if required && status != 0 {
                return Err(format!("{step}: {}", status_text(status)));
            }
        }
        vpio.capture.unit.store(unit, Ordering::Release);
        Ok(vpio)
    }

    /// Games' sound is not lowered while the microphone is open (macOS 14:
    /// without this, VoiceProcessingIO ducks every other sound on the Mac).
    fn set_ducking(&self, options: &Options) -> OSStatus {
        let ducking = DuckingConfiguration {
            enable_advanced_ducking: 0,
            ducking_level: options.ducking,
        };
        set(
            self.unit,
            kAUVoiceIOProperty_OtherAudioDuckingConfiguration,
            kAudioUnitScope_Global,
            0,
            &ducking,
        )
    }

    fn ducking(&self) -> Result<DuckingConfiguration, OSStatus> {
        get(
            self.unit,
            kAUVoiceIOProperty_OtherAudioDuckingConfiguration,
            kAudioUnitScope_Global,
            0,
        )
    }

    fn initialize(&mut self) -> OSStatus {
        let status = unsafe { AudioUnitInitialize(self.unit) };
        self.initialized = status == 0;
        status
    }

    /// Create, initialize and start: the microphone is open when this returns.
    pub fn start(
        shared: Arc<Shared>,
        options: &Options,
        log: &mut dyn FnMut(String),
    ) -> Result<Vpio, String> {
        let mut vpio = Vpio::create(shared, options, &mut |step, status| {
            if status != 0 {
                log(format!("{step}: {}", status_text(status)));
            }
        })?;
        let status = vpio.initialize();
        if status != 0 {
            return Err(format!("AudioUnitInitialize: {}", status_text(status)));
        }
        // Again once initialized: harmless when it held, and the unit may
        // only take it now.
        let status = vpio.set_ducking(options);
        if status != 0 {
            log(format!("ducking after initialize: {}", status_text(status)));
        }
        let status = unsafe { AudioOutputUnitStart(vpio.unit) };
        if status != 0 {
            return Err(format!("AudioOutputUnitStart: {}", status_text(status)));
        }
        vpio.running = true;
        Ok(vpio)
    }

    pub fn errors(&self) -> u64 {
        self.capture.errors.load(Ordering::Relaxed)
    }
}

impl Drop for Vpio {
    fn drop(&mut self) {
        unsafe {
            if self.running {
                AudioOutputUnitStop(self.unit);
            }
            if self.initialized {
                AudioUnitUninitialize(self.unit);
            }
            self.capture.unit.store(ptr::null_mut(), Ordering::Release);
            AudioComponentInstanceDispose(self.unit);
        }
    }
}

/// The Mac's default input device (0: none or unknown).
pub fn default_input_device() -> u32 {
    let address = AudioObjectPropertyAddress {
        selector: kAudioHardwarePropertyDefaultInputDevice,
        scope: kAudioObjectPropertyScopeGlobal,
        element: kAudioObjectPropertyElementMain,
    };
    let mut device: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject,
            &address,
            0,
            ptr::null(),
            &mut size,
            &mut device as *mut u32 as *mut c_void,
        )
    };
    if status == 0 {
        device
    } else {
        0
    }
}

// AVFoundation, loaded only by the commands that need it (it is large and
// the voice daemon never does).

struct Av {
    handle: *mut c_void,
    class: *mut c_void,
}

fn av() -> Option<Av> {
    unsafe {
        let handle = dlopen(
            c"/System/Library/Frameworks/AVFoundation.framework/AVFoundation".as_ptr(),
            1, /* RTLD_LAZY */
        );
        if handle.is_null() {
            return None;
        }
        let class = objc_getClass(c"AVCaptureDevice".as_ptr());
        (!class.is_null()).then_some(Av { handle, class })
    }
}

fn sel(name: &CStr) -> *mut c_void {
    unsafe { sel_registerName(name.as_ptr()) }
}

impl Av {
    fn responds(&self, selector: &CStr) -> bool {
        let send: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> u8 =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        send(self.class, sel(c"respondsToSelector:"), sel(selector)) != 0
    }

    fn integer(&self, selector: &CStr) -> Option<isize> {
        if !self.responds(selector) {
            return None;
        }
        let send: extern "C" fn(*mut c_void, *mut c_void) -> isize =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        Some(send(self.class, sel(selector)))
    }

    /// AVAuthorizationStatus for audio: 0 not asked yet, 1 restricted,
    /// 2 denied, 3 allowed. Asking it shows no prompt.
    fn microphone_authorization(&self) -> Option<isize> {
        let selector = c"authorizationStatusForMediaType:";
        if !self.responds(selector) {
            return None;
        }
        unsafe {
            let media = dlsym(self.handle, c"AVMediaTypeAudio".as_ptr()) as *const *mut c_void;
            if media.is_null() || (*media).is_null() {
                return None;
            }
            let send: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> isize =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            Some(send(self.class, sel(selector), *media))
        }
    }
}

fn authorization_text(status: Option<isize>) -> &'static str {
    match status {
        Some(0) => "not asked yet",
        Some(1) => "restricted",
        Some(2) => "denied",
        Some(3) => "allowed",
        _ => "unknown",
    }
}

fn mode_text(mode: Option<isize>) -> &'static str {
    match mode {
        Some(0) => "Estándar",
        Some(1) => "Espectro amplio",
        Some(2) => "Aislamiento de voz",
        _ => "desconocido",
    }
}

/// `steamarm-audio voice-probe [--capture SECONDS]`: every VoiceProcessingIO
/// setup step this tool takes, short of AudioOutputUnitStart (which opens
/// the microphone). AudioUnitInitialize runs only when the microphone
/// permission is already decided, so no permission prompt can appear.
/// --capture also starts the unit for that long (the microphone opens) and
/// reports what came, nothing kept.
pub fn probe(capture: Option<f64>) -> i32 {
    let pool = unsafe { objc_autoreleasePoolPush() };
    let authorization = av().and_then(|av| av.microphone_authorization());
    unsafe { objc_autoreleasePoolPop(pool) };
    println!(
        "microphone permission for this process: {}",
        authorization_text(authorization)
    );
    let may_initialize = matches!(authorization, Some(1..=3))
        || env::var("STEAMARM_VOICE_PROBE_INIT").as_deref() == Ok("1");
    println!("default input device: {}", default_input_device());
    let mut failed = false;
    for speaker in [true, false] {
        let options = Options {
            speaker,
            ..Options::from_env()
        };
        println!(
            "== VoiceProcessingIO, speaker side {}",
            if speaker {
                "fed silence (what voice-daemon uses)"
            } else {
                "disabled"
            }
        );
        let shared = Arc::new(Shared::new());
        let mut vpio = match Vpio::create(shared, &options, &mut |step, status| {
            println!("  {step}: {}", status_text(status))
        }) {
            Ok(vpio) => vpio,
            Err(error) => {
                println!("  failed: {error}");
                failed |= speaker;
                continue;
            }
        };
        match vpio.ducking() {
            Ok(d) => println!(
                "  ducking read back: advanced {}, level {}",
                d.enable_advanced_ducking, d.ducking_level
            ),
            Err(status) => println!("  ducking read back: {}", status_text(status)),
        }
        if may_initialize {
            let status = vpio.initialize();
            println!("  AudioUnitInitialize: {}", status_text(status));
            failed |= speaker && status != 0;
            if status == 0 {
                match get::<AudioStreamBasicDescription>(
                    vpio.unit,
                    kAudioUnitProperty_StreamFormat,
                    kAudioUnitScope_Output,
                    BUS_MIC,
                ) {
                    Ok(f) => println!(
                        "  bus 1 output format: {} Hz, {} ch, flags {:#x}, {} bits",
                        f.sample_rate, f.channels_per_frame, f.format_flags, f.bits_per_channel
                    ),
                    Err(status) => println!("  bus 1 output format: {}", status_text(status)),
                }
                match vpio.ducking() {
                    Ok(d) => println!(
                        "  ducking after initialize: advanced {}, level {}",
                        d.enable_advanced_ducking, d.ducking_level
                    ),
                    Err(status) => println!("  ducking after initialize: {}", status_text(status)),
                }
            }
        } else {
            println!(
                "  AudioUnitInitialize: skipped (permission not decided yet: it could ask; STEAMARM_VOICE_PROBE_INIT=1 forces it)"
            );
        }
        match capture.filter(|_| speaker && vpio.initialized) {
            Some(seconds) => failed |= capture_check(&mut vpio, &options, seconds),
            None => println!("  AudioOutputUnitStart: not called (it opens the microphone)"),
        }
        drop(vpio);
    }
    i32::from(failed)
}

/// Open the microphone for `seconds`: frames per second, peak and RMS.
fn capture_check(vpio: &mut Vpio, options: &Options, seconds: f64) -> bool {
    let shared = vpio.capture.shared.clone();
    shared.set_recording(true);
    let _ = vpio.set_ducking(options);
    let status = unsafe { AudioOutputUnitStart(vpio.unit) };
    println!("  AudioOutputUnitStart: {}", status_text(status));
    if status != 0 {
        return true;
    }
    vpio.running = true;
    let start = std::time::Instant::now();
    let (mut frames, mut peak, mut energy) = (0u64, 0f32, 0f64);
    while start.elapsed().as_secs_f64() < seconds {
        std::thread::sleep(std::time::Duration::from_millis(50));
        shared.drain(|block| {
            frames += block.len() as u64;
            for s in block {
                peak = peak.max(s.abs());
                energy += f64::from(*s) * f64::from(*s);
            }
        });
    }
    unsafe { AudioOutputUnitStop(vpio.unit) };
    vpio.running = false;
    let elapsed = start.elapsed().as_secs_f64();
    let rms = if frames > 0 {
        (energy / frames as f64).sqrt()
    } else {
        0.0
    };
    println!(
        "  captured {frames} frames in {elapsed:.2} s ({:.0}/s), peak {peak:.4}, rms {rms:.5}, {} render errors",
        frames as f64 / elapsed,
        vpio.errors()
    );
    frames == 0
}

/// `steamarm-audio mic-modes [--status]`: the mode chosen in Control Center
/// and, without --status, Control Center's Mic Mode panel.
pub fn mic_modes(status_only: bool) -> i32 {
    let pool = unsafe { objc_autoreleasePoolPush() };
    let code = (|| {
        let Some(av) = av() else {
            eprintln!("audio: AVFoundation not available");
            return 1;
        };
        println!(
            "modo de micrófono elegido: {}; activo: {}",
            mode_text(av.integer(c"preferredMicrophoneMode")),
            mode_text(av.integer(c"activeMicrophoneMode"))
        );
        if status_only {
            return 0;
        }
        let selector = c"showSystemUserInterface:";
        if !av.responds(selector) {
            eprintln!("audio: this macOS has no Mic Mode panel");
            return 1;
        }
        let send: extern "C" fn(*mut c_void, *mut c_void, isize) =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        send(
            av.class,
            sel(selector),
            2, /* AVCaptureSystemUserInterfaceMicrophoneModes */
        );
        // The call returns at once; let its message reach Control Center.
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.5, 0) };
        0
    })();
    unsafe { objc_autoreleasePoolPop(pool) };
    code
}
