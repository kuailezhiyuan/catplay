//! Direct ALSA USB audio playback for `native_usb` (simulated iPhone) mode.
//!
//! Purely event-driven over an unbounded MPSC channel with lock-free atomics
//! on the hot path and no software prebuffer or idle-close timers.
//!
//! Loads `libasound.so.2` dynamically at runtime so development containers
//! without `libasound-dev` still build and unit-test cleanly, while the target
//! Yocto image uses its installed `/usr/lib/libasound.so.2`.

use lycarplay_carlife_audio::{PcmFormat, Resampler};
use serde_json::{Value, json};
use std::{
    ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_ulong, c_void},
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
};
use tokio::sync::mpsc;

const SND_PCM_STREAM_PLAYBACK: c_int = 0;
const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;
const SND_PCM_FORMAT_S16_LE: c_int = 2;
const SND_PCM_NONBLOCK: c_int = 1;

const REQUESTED_PERIOD_FRAMES: c_ulong = 2048;
const REQUESTED_BUFFER_FRAMES: c_ulong = 32768;
const MAX_QUEUED_PACKETS: usize = 32;
const OPEN_RETRY_PACKETS: usize = 16;
const SUPPORTED_RESAMPLER_RATES: [u32; 6] = [8000, 16000, 24000, 32000, 44100, 48000];
const MAX_XRUN_RETRIES: u32 = 3;
const MAX_RESUME_RETRIES: u32 = 10;

pub(crate) type PlayingChangeCallback = Arc<dyn Fn(bool) + Send + Sync>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WriteOutcome {
    pub(crate) frames_written: u64,
    pub(crate) xruns: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AlsaWriteError {
    Disconnected(String),
}

pub(crate) trait AlsaStream: Send {
    fn device_name(&self) -> &str;
    fn sample_rate(&self) -> u32;
    fn write_frames(&mut self, interleaved_s16: &[i16]) -> Result<WriteOutcome, AlsaWriteError>;
    fn drain(&mut self);
    fn drop_pcm(&mut self);
}

pub(crate) trait AlsaBackend: Send + Sync {
    fn probe_rate(&self) -> Option<u32>;
    fn open(&self, requested_rate: u32) -> Result<Box<dyn AlsaStream>, String>;
}

pub(crate) fn choose_preferred_rate(rmin: u32, rmax: u32) -> Option<u32> {
    if rmin == 0 && rmax == 0 {
        return None;
    }
    if rmin == rmax {
        return Some(rmin);
    }
    if rmin <= 44_100 && rmax >= 44_100 && rmax < 48_000 {
        return Some(44_100);
    }
    if rmin <= 48_000 && rmax >= 48_000 {
        return Some(48_000);
    }
    if rmax > 0 { Some(rmax) } else { Some(rmin) }
}

struct LibAsound {
    _handle: *mut c_void,
    snd_card_next: unsafe extern "C" fn(*mut c_int) -> c_int,
    snd_ctl_open: unsafe extern "C" fn(*mut *mut c_void, *const c_char, c_int) -> c_int,
    snd_ctl_close: unsafe extern "C" fn(*mut c_void) -> c_int,
    snd_ctl_pcm_next_device: unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int,
    snd_ctl_pcm_info: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    snd_pcm_info_malloc: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
    snd_pcm_info_free: unsafe extern "C" fn(*mut c_void),
    snd_pcm_info_set_device: unsafe extern "C" fn(*mut c_void, c_uint),
    snd_pcm_info_set_subdevice: unsafe extern "C" fn(*mut c_void, c_uint),
    snd_pcm_info_set_stream: unsafe extern "C" fn(*mut c_void, c_int),
    snd_pcm_open: unsafe extern "C" fn(*mut *mut c_void, *const c_char, c_int, c_int) -> c_int,
    snd_pcm_close: unsafe extern "C" fn(*mut c_void) -> c_int,
    snd_pcm_prepare: unsafe extern "C" fn(*mut c_void) -> c_int,
    snd_pcm_resume: unsafe extern "C" fn(*mut c_void) -> c_int,
    snd_pcm_drop: unsafe extern "C" fn(*mut c_void) -> c_int,
    snd_pcm_drain: unsafe extern "C" fn(*mut c_void) -> c_int,
    snd_pcm_writei: unsafe extern "C" fn(*mut c_void, *const c_void, c_ulong) -> c_long,
    snd_pcm_hw_params_malloc: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
    snd_pcm_hw_params_free: unsafe extern "C" fn(*mut c_void),
    snd_pcm_hw_params_any: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    snd_pcm_hw_params_set_access: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int,
    snd_pcm_hw_params_set_format: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int,
    snd_pcm_hw_params_set_channels: unsafe extern "C" fn(*mut c_void, *mut c_void, c_uint) -> c_int,
    snd_pcm_hw_params_set_rate_near: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_uint, *mut c_int) -> c_int,
    snd_pcm_hw_params_get_rate_min: unsafe extern "C" fn(*const c_void, *mut c_uint, *mut c_int) -> c_int,
    snd_pcm_hw_params_get_rate_max: unsafe extern "C" fn(*const c_void, *mut c_uint, *mut c_int) -> c_int,
    snd_pcm_hw_params_set_period_size_near: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_ulong, *mut c_int) -> c_int,
    snd_pcm_hw_params_set_buffer_size_near: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_ulong) -> c_int,
    snd_pcm_hw_params: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    snd_pcm_sw_params_malloc: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
    snd_pcm_sw_params_free: unsafe extern "C" fn(*mut c_void),
    snd_pcm_sw_params_current: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    snd_pcm_sw_params_set_start_threshold: unsafe extern "C" fn(*mut c_void, *mut c_void, c_ulong) -> c_int,
    snd_pcm_sw_params: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    snd_strerror: unsafe extern "C" fn(c_int) -> *const c_char,
}

// SAFETY: libasound handle lives for the process lifetime and holds only C function pointers.
unsafe impl Send for LibAsound {}
unsafe impl Sync for LibAsound {}

unsafe fn load_sym<T: Copy>(handle: *mut c_void, name: &CStr) -> Result<T, String> {
    assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
    let ptr = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if ptr.is_null() {
        return Err(format!("missing symbol {}", name.to_string_lossy()));
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

impl LibAsound {
    fn load() -> Result<&'static Self, String> {
        static LIB: OnceLock<Result<LibAsound, String>> = OnceLock::new();
        LIB.get_or_init(|| unsafe {
            let soname = c"libasound.so.2";
            let handle = libc::dlopen(soname.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if handle.is_null() {
                let err = libc::dlerror();
                let msg = if err.is_null() {
                    "dlopen failed".to_string()
                } else {
                    CStr::from_ptr(err).to_string_lossy().into_owned()
                };
                return Err(format!("load libasound.so.2: {msg}"));
            }
            Ok(Self {
                _handle: handle,
                snd_card_next: load_sym(handle, c"snd_card_next")?,
                snd_ctl_open: load_sym(handle, c"snd_ctl_open")?,
                snd_ctl_close: load_sym(handle, c"snd_ctl_close")?,
                snd_ctl_pcm_next_device: load_sym(handle, c"snd_ctl_pcm_next_device")?,
                snd_ctl_pcm_info: load_sym(handle, c"snd_ctl_pcm_info")?,
                snd_pcm_info_malloc: load_sym(handle, c"snd_pcm_info_malloc")?,
                snd_pcm_info_free: load_sym(handle, c"snd_pcm_info_free")?,
                snd_pcm_info_set_device: load_sym(handle, c"snd_pcm_info_set_device")?,
                snd_pcm_info_set_subdevice: load_sym(handle, c"snd_pcm_info_set_subdevice")?,
                snd_pcm_info_set_stream: load_sym(handle, c"snd_pcm_info_set_stream")?,
                snd_pcm_open: load_sym(handle, c"snd_pcm_open")?,
                snd_pcm_close: load_sym(handle, c"snd_pcm_close")?,
                snd_pcm_prepare: load_sym(handle, c"snd_pcm_prepare")?,
                snd_pcm_resume: load_sym(handle, c"snd_pcm_resume")?,
                snd_pcm_drop: load_sym(handle, c"snd_pcm_drop")?,
                snd_pcm_drain: load_sym(handle, c"snd_pcm_drain")?,
                snd_pcm_writei: load_sym(handle, c"snd_pcm_writei")?,
                snd_pcm_hw_params_malloc: load_sym(handle, c"snd_pcm_hw_params_malloc")?,
                snd_pcm_hw_params_free: load_sym(handle, c"snd_pcm_hw_params_free")?,
                snd_pcm_hw_params_any: load_sym(handle, c"snd_pcm_hw_params_any")?,
                snd_pcm_hw_params_set_access: load_sym(handle, c"snd_pcm_hw_params_set_access")?,
                snd_pcm_hw_params_set_format: load_sym(handle, c"snd_pcm_hw_params_set_format")?,
                snd_pcm_hw_params_set_channels: load_sym(handle, c"snd_pcm_hw_params_set_channels")?,
                snd_pcm_hw_params_set_rate_near: load_sym(handle, c"snd_pcm_hw_params_set_rate_near")?,
                snd_pcm_hw_params_get_rate_min: load_sym(handle, c"snd_pcm_hw_params_get_rate_min")?,
                snd_pcm_hw_params_get_rate_max: load_sym(handle, c"snd_pcm_hw_params_get_rate_max")?,
                snd_pcm_hw_params_set_period_size_near: load_sym(handle, c"snd_pcm_hw_params_set_period_size_near")?,
                snd_pcm_hw_params_set_buffer_size_near: load_sym(handle, c"snd_pcm_hw_params_set_buffer_size_near")?,
                snd_pcm_hw_params: load_sym(handle, c"snd_pcm_hw_params")?,
                snd_pcm_sw_params_malloc: load_sym(handle, c"snd_pcm_sw_params_malloc")?,
                snd_pcm_sw_params_free: load_sym(handle, c"snd_pcm_sw_params_free")?,
                snd_pcm_sw_params_current: load_sym(handle, c"snd_pcm_sw_params_current")?,
                snd_pcm_sw_params_set_start_threshold: load_sym(handle, c"snd_pcm_sw_params_set_start_threshold")?,
                snd_pcm_sw_params: load_sym(handle, c"snd_pcm_sw_params")?,
                snd_strerror: load_sym(handle, c"snd_strerror")?,
            })
        })
        .as_ref()
        .map_err(Clone::clone)
    }

    fn strerror(&self, err: c_int) -> String {
        unsafe {
            let ptr = (self.snd_strerror)(err);
            if ptr.is_null() {
                format!("ALSA error {err}")
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }

    fn find_first_playback_pcm(&self) -> Option<String> {
        let mut card: c_int = -1;
        while unsafe { (self.snd_card_next)(&mut card) } == 0 && card >= 0 {
            let ctl_name = CString::new(format!("hw:{card}")).ok()?;
            let mut ctl: *mut c_void = ptr::null_mut();
            if unsafe { (self.snd_ctl_open)(&mut ctl, ctl_name.as_ptr(), 0) } < 0 || ctl.is_null() {
                continue;
            }
            let _ctl_guard = CtlGuard { lib: self, ptr: ctl };
            let mut dev: c_int = -1;
            while unsafe { (self.snd_ctl_pcm_next_device)(ctl, &mut dev) } == 0 && dev >= 0 {
                let mut info: *mut c_void = ptr::null_mut();
                if unsafe { (self.snd_pcm_info_malloc)(&mut info) } < 0 || info.is_null() {
                    continue;
                }
                let _info_guard = PcmInfoGuard { lib: self, ptr: info };
                unsafe {
                    (self.snd_pcm_info_set_device)(info, dev as c_uint);
                    (self.snd_pcm_info_set_subdevice)(info, 0);
                    (self.snd_pcm_info_set_stream)(info, SND_PCM_STREAM_PLAYBACK);
                    if (self.snd_ctl_pcm_info)(ctl, info) == 0 {
                        return Some(format!("hw:{card},{dev}"));
                    }
                }
            }
        }
        None
    }
}

struct CtlGuard<'a> {
    lib: &'a LibAsound,
    ptr: *mut c_void,
}
impl Drop for CtlGuard<'_> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.lib.snd_ctl_close)(self.ptr) };
        }
    }
}

struct PcmInfoGuard<'a> {
    lib: &'a LibAsound,
    ptr: *mut c_void,
}
impl Drop for PcmInfoGuard<'_> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.lib.snd_pcm_info_free)(self.ptr) };
        }
    }
}

struct HwParamsGuard<'a> {
    lib: &'a LibAsound,
    ptr: *mut c_void,
}
impl Drop for HwParamsGuard<'_> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.lib.snd_pcm_hw_params_free)(self.ptr) };
        }
    }
}

struct SwParamsGuard<'a> {
    lib: &'a LibAsound,
    ptr: *mut c_void,
}
impl Drop for SwParamsGuard<'_> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.lib.snd_pcm_sw_params_free)(self.ptr) };
        }
    }
}

struct LibAsoundStream {
    lib: &'static LibAsound,
    pcm: *mut c_void,
    device: String,
    rate: u32,
}

// SAFETY: `snd_pcm_t` is exclusively owned by `LibAsoundStream` and accessed only on the single playback worker thread.
unsafe impl Send for LibAsoundStream {}

impl Drop for LibAsoundStream {
    fn drop(&mut self) {
        if !self.pcm.is_null() {
            unsafe { (self.lib.snd_pcm_close)(self.pcm) };
            self.pcm = ptr::null_mut();
        }
    }
}

impl AlsaStream for LibAsoundStream {
    fn device_name(&self) -> &str {
        &self.device
    }
    fn sample_rate(&self) -> u32 {
        self.rate
    }

    fn write_frames(&mut self, interleaved_s16: &[i16]) -> Result<WriteOutcome, AlsaWriteError> {
        let total_frames = interleaved_s16.len() / 2;
        let mut offset = 0usize;
        let mut outcome = WriteOutcome::default();
        let mut xrun_retries = 0u32;

        while offset < total_frames {
            let remaining = (total_frames - offset) as c_ulong;
            let ptr = unsafe { interleaved_s16.as_ptr().add(offset * 2) } as *const c_void;
            let written = unsafe { (self.lib.snd_pcm_writei)(self.pcm, ptr, remaining) };
            if written > 0 {
                let n = written as usize;
                offset += n;
                outcome.frames_written += n as u64;
                xrun_retries = 0;
            } else if written == -(libc::EPIPE as c_long) {
                outcome.xruns += 1;
                xrun_retries += 1;
                if xrun_retries > MAX_XRUN_RETRIES {
                    return Err(AlsaWriteError::Disconnected(format!(
                        "{}: repeated underrun ({xrun_retries})",
                        self.device
                    )));
                }
                let rc = unsafe { (self.lib.snd_pcm_prepare)(self.pcm) };
                if rc < 0 {
                    return Err(AlsaWriteError::Disconnected(format!(
                        "{}: snd_pcm_prepare after EPIPE failed: {}",
                        self.device,
                        self.lib.strerror(rc)
                    )));
                }
            } else if written == -(libc::ESTRPIPE as c_long) {
                let mut rc = 0;
                for _ in 0..MAX_RESUME_RETRIES {
                    rc = unsafe { (self.lib.snd_pcm_resume)(self.pcm) };
                    if rc != -(libc::EAGAIN) {
                        break;
                    }
                    thread::yield_now();
                }
                if rc < 0 {
                    let prep = unsafe { (self.lib.snd_pcm_prepare)(self.pcm) };
                    if prep < 0 {
                        return Err(AlsaWriteError::Disconnected(format!(
                            "{}: resume/prepare after ESTRPIPE failed: {}",
                            self.device,
                            self.lib.strerror(prep)
                        )));
                    }
                }
            } else if written == -(libc::EINTR as c_long) {
                continue;
            } else {
                let code = if written == 0 {
                    -(libc::EIO)
                } else {
                    written as c_int
                };
                return Err(AlsaWriteError::Disconnected(format!(
                    "{}: snd_pcm_writei failed: {}",
                    self.device,
                    self.lib.strerror(code)
                )));
            }
        }
        Ok(outcome)
    }

    fn drain(&mut self) {
        if !self.pcm.is_null() {
            unsafe { (self.lib.snd_pcm_drain)(self.pcm) };
        }
    }

    fn drop_pcm(&mut self) {
        if !self.pcm.is_null() {
            unsafe { (self.lib.snd_pcm_drop)(self.pcm) };
        }
    }
}

struct LibAsoundBackend;

impl AlsaBackend for LibAsoundBackend {
    fn probe_rate(&self) -> Option<u32> {
        let lib = LibAsound::load().ok()?;
        let device = lib.find_first_playback_pcm()?;
        let c_dev = CString::new(device).ok()?;
        let mut pcm: *mut c_void = ptr::null_mut();
        if unsafe { (lib.snd_pcm_open)(&mut pcm, c_dev.as_ptr(), SND_PCM_STREAM_PLAYBACK, SND_PCM_NONBLOCK) } < 0 || pcm.is_null() {
            return None;
        }
        let stream = LibAsoundStream {
            lib,
            pcm,
            device: String::new(),
            rate: 0,
        };
        let mut hw: *mut c_void = ptr::null_mut();
        if unsafe { (lib.snd_pcm_hw_params_malloc)(&mut hw) } < 0 || hw.is_null() {
            return None;
        }
        let _hw_guard = HwParamsGuard { lib, ptr: hw };
        if unsafe { (lib.snd_pcm_hw_params_any)(stream.pcm, hw) } < 0 {
            return None;
        }
        let mut rmin: c_uint = 0;
        let mut rmax: c_uint = 0;
        let mut dir: c_int = 0;
        let ok_min = unsafe { (lib.snd_pcm_hw_params_get_rate_min)(hw, &mut rmin, &mut dir) } == 0;
        let ok_max = unsafe { (lib.snd_pcm_hw_params_get_rate_max)(hw, &mut rmax, &mut dir) } == 0;
        drop(_hw_guard);
        drop(stream);
        if ok_min && ok_max {
            choose_preferred_rate(rmin, rmax)
        } else {
            None
        }
    }

    fn open(&self, requested_rate: u32) -> Result<Box<dyn AlsaStream>, String> {
        let lib = LibAsound::load()?;
        let device = lib
            .find_first_playback_pcm()
            .ok_or_else(|| "no ALSA playback device found".to_string())?;
        let c_dev = CString::new(device.clone()).map_err(|e| e.to_string())?;
        let mut pcm: *mut c_void = ptr::null_mut();
        let rc = unsafe { (lib.snd_pcm_open)(&mut pcm, c_dev.as_ptr(), SND_PCM_STREAM_PLAYBACK, 0) };
        if rc < 0 || pcm.is_null() {
            return Err(format!("snd_pcm_open({device}) failed: {}", lib.strerror(rc)));
        }
        let mut stream = LibAsoundStream {
            lib,
            pcm,
            device: device.clone(),
            rate: 0,
        };

        let mut hw: *mut c_void = ptr::null_mut();
        let rc = unsafe { (lib.snd_pcm_hw_params_malloc)(&mut hw) };
        if rc < 0 || hw.is_null() {
            return Err(format!("snd_pcm_hw_params_malloc failed: {}", lib.strerror(rc)));
        }
        let _hw_guard = HwParamsGuard { lib, ptr: hw };
        let check = |code: c_int, label: &str| {
            if code < 0 {
                Err(format!("{device}: {label} failed: {}", lib.strerror(code)))
            } else {
                Ok(())
            }
        };

        let mut rate: c_uint = if requested_rate == 0 { 44_100 } else { requested_rate };
        let mut period: c_ulong = REQUESTED_PERIOD_FRAMES;
        let mut buffer: c_ulong = REQUESTED_BUFFER_FRAMES;
        let mut dir: c_int = 0;
        unsafe {
            check((lib.snd_pcm_hw_params_any)(stream.pcm, hw), "hw_params_any")?;
            check(
                (lib.snd_pcm_hw_params_set_access)(stream.pcm, hw, SND_PCM_ACCESS_RW_INTERLEAVED),
                "hw_params_set_access",
            )?;
            check(
                (lib.snd_pcm_hw_params_set_format)(stream.pcm, hw, SND_PCM_FORMAT_S16_LE),
                "hw_params_set_format",
            )?;
            check((lib.snd_pcm_hw_params_set_channels)(stream.pcm, hw, 2), "hw_params_set_channels")?;
            check(
                (lib.snd_pcm_hw_params_set_rate_near)(stream.pcm, hw, &mut rate, &mut dir),
                "hw_params_set_rate_near",
            )?;
            check(
                (lib.snd_pcm_hw_params_set_period_size_near)(stream.pcm, hw, &mut period, &mut dir),
                "hw_params_set_period_size_near",
            )?;
            check(
                (lib.snd_pcm_hw_params_set_buffer_size_near)(stream.pcm, hw, &mut buffer),
                "hw_params_set_buffer_size_near",
            )?;
            check((lib.snd_pcm_hw_params)(stream.pcm, hw), "hw_params")?;
        }
        stream.rate = rate;

        // Rely on ALSA's hardware start threshold instead of a software prebuffer timer.
        let mut threshold: c_ulong = (buffer * 3 / 4).max(period);
        let mut sw: *mut c_void = ptr::null_mut();
        if unsafe { (lib.snd_pcm_sw_params_malloc)(&mut sw) } == 0 && !sw.is_null() {
            let _sw_guard = SwParamsGuard { lib, ptr: sw };
            threshold = (buffer * 3 / 4).max(period);
            let sw_rc = unsafe {
                let mut r = (lib.snd_pcm_sw_params_current)(stream.pcm, sw);
                if r == 0 {
                    r = (lib.snd_pcm_sw_params_set_start_threshold)(stream.pcm, sw, threshold);
                }
                if r == 0 {
                    r = (lib.snd_pcm_sw_params)(stream.pcm, sw);
                }
                r
            };
            if sw_rc < 0 {
                log::warn!("ALSA {device}: start_threshold={threshold} skipped: {}", lib.strerror(sw_rc));
            }
        }
        println!("[ALSA] configured {device} hw_rate={rate}Hz period={period} buffer={buffer} start_threshold={threshold}");
        Ok(Box::new(stream))
    }
}

enum AlsaCommand {
    SetFormat(PcmFormat),
    Data { epoch: u64, bytes: Vec<u8> },
    Pause { epoch: u64 },
    Ended { epoch: u64 },
    Discard { epoch: u64 },
    Shutdown,
}

#[derive(Default)]
struct DeviceMeta {
    device: Option<String>,
    last_error: Option<String>,
}

#[derive(Default)]
struct SharedState {
    queued_packets: AtomicUsize,
    epoch: AtomicU64,
    active: AtomicBool,
    hw_rate: AtomicU32,
    input_rate: AtomicU32,
    frames_written: AtomicU64,
    xruns: AtomicU64,
    overruns: AtomicU64,
    dropped_packets: AtomicU64,
    reopens: AtomicU64,
    meta: Mutex<DeviceMeta>,
}

struct FallbackResampler {
    input_rate: u32,
    output_rate: u32,
    channels: usize,
    phase: u64,
    previous: [f64; 2],
}

impl FallbackResampler {
    fn new(input: PcmFormat, output_rate: u32) -> Self {
        Self {
            input_rate: input.sample_rate.max(1),
            output_rate: output_rate.max(1),
            channels: usize::from(input.channels).max(1),
            phase: u64::from(input.sample_rate.max(1)),
            previous: [0.0; 2],
        }
    }

    fn process_into(&mut self, input: &[i16], output: &mut Vec<i16>) {
        output.clear();
        for frame in input.chunks_exact(self.channels) {
            let current = if self.channels == 1 {
                [f64::from(frame[0]), f64::from(frame[0])]
            } else {
                [f64::from(frame[0]), f64::from(frame[1])]
            };
            while self.phase <= u64::from(self.output_rate) {
                let frac = self.phase as f64 / f64::from(self.output_rate);
                for ch in 0..2 {
                    let v = self.previous[ch] + frac * (current[ch] - self.previous[ch]);
                    output.push(v.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16);
                }
                self.phase += u64::from(self.input_rate);
            }
            self.phase -= u64::from(self.output_rate);
            self.previous = current;
        }
    }
}

enum MediaConverter {
    Direct,
    Standard(Resampler),
    Fallback(FallbackResampler),
}

struct ConverterCache {
    key: (PcmFormat, u32),
    converter: MediaConverter,
}

impl ConverterCache {
    fn for_formats(input: PcmFormat, hw_rate: u32) -> Self {
        let converter = if input.sample_rate == hw_rate && input.channels == 2 {
            MediaConverter::Direct
        } else if SUPPORTED_RESAMPLER_RATES.contains(&input.sample_rate)
            && SUPPORTED_RESAMPLER_RATES.contains(&hw_rate)
            && (1..=2).contains(&input.channels)
        {
            let target = PcmFormat {
                sample_rate: hw_rate,
                channels: 2,
                sample_bits: 16,
            };
            match Resampler::new(input, target) {
                Ok(resampler) => MediaConverter::Standard(resampler),
                Err(_) => MediaConverter::Fallback(FallbackResampler::new(input, hw_rate)),
            }
        } else {
            MediaConverter::Fallback(FallbackResampler::new(input, hw_rate))
        };
        Self {
            key: (input, hw_rate),
            converter,
        }
    }
}

pub(crate) struct UsbAlsaMedia {
    tx: mpsc::UnboundedSender<AlsaCommand>,
    shared: Arc<SharedState>,
    backend: Arc<dyn AlsaBackend>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl UsbAlsaMedia {
    pub(crate) fn start_system_with_callback(on_playing_change: PlayingChangeCallback) -> Arc<Self> {
        Self::start_with_backend_and_callback(Arc::new(LibAsoundBackend), Some(on_playing_change))
    }

    #[cfg(test)]
    pub(crate) fn start_with_backend(backend: Arc<dyn AlsaBackend>) -> Arc<Self> {
        Self::start_with_backend_and_callback(backend, None)
    }

    pub(crate) fn start_with_backend_and_callback(
        backend: Arc<dyn AlsaBackend>,
        on_playing_change: Option<PlayingChangeCallback>,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(SharedState::default());
        let worker_shared = shared.clone();
        let worker_backend = backend.clone();
        let handle = thread::Builder::new()
            .name("usb-alsa-media".into())
            .spawn(move || run_worker(rx, worker_shared, worker_backend, on_playing_change))
            .expect("spawn usb-alsa-media worker");
        Arc::new(Self {
            tx,
            shared,
            backend,
            worker: Mutex::new(Some(handle)),
        })
    }

    pub(crate) fn probe_rate(&self) -> Option<u32> {
        if self.shared.active.load(Ordering::Acquire) {
            let rate = self.shared.hw_rate.load(Ordering::Acquire);
            if rate > 0 {
                return Some(rate);
            }
        }
        self.backend.probe_rate()
    }

    pub(crate) fn set_format(&self, format: PcmFormat) {
        self.shared.input_rate.store(format.sample_rate, Ordering::Release);
        let _ = self.tx.send(AlsaCommand::SetFormat(format));
    }

    pub(crate) fn push_pcm(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let queued = self
            .shared
            .queued_packets
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_QUEUED_PACKETS).then_some(n + 1)
            });
        if queued.is_err() {
            self.shared.overruns.fetch_add(1, Ordering::Relaxed);
            self.shared.dropped_packets.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let epoch = self.shared.epoch.load(Ordering::Acquire);
        if self.tx.send(AlsaCommand::Data { epoch, bytes }).is_err() {
            self.shared.queued_packets.fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub(crate) fn pause(&self) {
        let epoch = self.shared.epoch.load(Ordering::Acquire);
        let _ = self.tx.send(AlsaCommand::Pause { epoch });
    }

    pub(crate) fn ended(&self) {
        let epoch = self.shared.epoch.load(Ordering::Acquire);
        let _ = self.tx.send(AlsaCommand::Ended { epoch });
    }

    pub(crate) fn discard(&self) {
        let next = self.shared.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.tx.send(AlsaCommand::Discard { epoch: next });
    }

    pub(crate) fn status_json(&self) -> Value {
        let hw_rate = self.shared.hw_rate.load(Ordering::Acquire);
        let input_rate = self.shared.input_rate.load(Ordering::Acquire);
        let (device, last_error) = {
            let meta = self.shared.meta.lock().expect("usb alsa meta poisoned");
            (meta.device.clone(), meta.last_error.clone())
        };
        json!({
            "active": self.shared.active.load(Ordering::Acquire),
            "device": device,
            "hw_rate": (hw_rate != 0).then_some(hw_rate),
            "input_rate": (input_rate != 0).then_some(input_rate),
            "frames_written": self.shared.frames_written.load(Ordering::Relaxed),
            "xruns": self.shared.xruns.load(Ordering::Relaxed),
            "overruns": self.shared.overruns.load(Ordering::Relaxed),
            "dropped_packets": self.shared.dropped_packets.load(Ordering::Relaxed),
            "reopens": self.shared.reopens.load(Ordering::Relaxed),
            "last_error": last_error,
        })
    }

    pub(crate) fn shutdown(&self) {
        let handle = self
            .worker
            .lock()
            .expect("usb alsa worker mutex poisoned")
            .take();
        if let Some(handle) = handle {
            let _ = self.tx.send(AlsaCommand::Shutdown);
            let _ = handle.join();
        }
    }
}

impl Drop for UsbAlsaMedia {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn record_error(shared: &SharedState, prefix: &str, error: String) {
    let changed = {
        let mut meta = shared.meta.lock().expect("usb alsa meta poisoned");
        let changed = meta.last_error.as_deref() != Some(error.as_str());
        meta.last_error = Some(error.clone());
        changed
    };
    if changed {
        println!("[ALSA] {prefix}: {error}");
    }
}

fn close_stream(
    shared: &SharedState,
    stream: &mut Option<Box<dyn AlsaStream>>,
    cache: &mut Option<ConverterCache>,
    reason: &str,
    drop_immediately: bool,
) {
    let Some(mut handle) = stream.take() else {
        return;
    };
    if drop_immediately {
        handle.drop_pcm();
    }
    let device = handle.device_name().to_string();
    drop(handle);
    *cache = None;
    shared.active.store(false, Ordering::Release);
    let frames = shared.frames_written.load(Ordering::Relaxed);
    let xruns = shared.xruns.load(Ordering::Relaxed);
    let overruns = shared.overruns.load(Ordering::Relaxed);
    println!("[ALSA] closed {device} ({reason}) frames={frames} xruns={xruns} overruns={overruns}");
}

fn set_playing(current: &mut bool, callback: Option<&PlayingChangeCallback>, next: bool) {
    if *current != next {
        *current = next;
        if let Some(cb) = callback {
            cb(next);
        }
    }
}

fn run_worker(
    mut rx: mpsc::UnboundedReceiver<AlsaCommand>,
    shared: Arc<SharedState>,
    backend: Arc<dyn AlsaBackend>,
    on_playing_change: Option<PlayingChangeCallback>,
) {
    let mut stream: Option<Box<dyn AlsaStream>> = None;
    let mut converter: Option<ConverterCache> = None;
    let mut input_format = PcmFormat {
        sample_rate: 44_100,
        channels: 2,
        sample_bits: 16,
    };
    let mut in_samples: Vec<i16> = Vec::new();
    let mut out_samples: Vec<i16> = Vec::new();
    let mut current_epoch = 0u64;
    let mut open_skip_packets = 0usize;
    let mut ever_opened = false;
    let mut media_playing = false;
    let mut last_write_at: Option<std::time::Instant> = None;
    let mut open_at: Option<std::time::Instant> = None;

    // Best-effort bump on the single-core V851S so video/artwork/web spikes
    // do not preempt USB audio playback.
    let prio_rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -10) };
    if prio_rc != 0 {
        log::debug!(
            "usb-alsa-media setpriority(-10) skipped: {}",
            std::io::Error::last_os_error()
        );
    }

    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            AlsaCommand::Shutdown => {
                set_playing(&mut media_playing, on_playing_change.as_ref(), false);
                close_stream(&shared, &mut stream, &mut converter, "shutdown", true);
                return;
            }
            AlsaCommand::Discard { epoch } => {
                current_epoch = epoch;
                open_skip_packets = 0;
                set_playing(&mut media_playing, on_playing_change.as_ref(), false);
                close_stream(&shared, &mut stream, &mut converter, "discard", true);
            }
            AlsaCommand::SetFormat(format) => {
                input_format = format;
                open_skip_packets = 0;
            }
            AlsaCommand::Pause { epoch } | AlsaCommand::Ended { epoch } => {
                if epoch != current_epoch || shared.queued_packets.load(Ordering::Acquire) > 0 {
                    continue;
                }
                let reason = if matches!(cmd, AlsaCommand::Pause { .. }) { "paused" } else { "ended" };
                set_playing(&mut media_playing, on_playing_change.as_ref(), false);
                if let Some(handle) = stream.as_mut() {
                    handle.drain();
                }
                // Closing immediately after drain avoids ALSA SETUP/-EBADFD on resume
                // and releases hw:0,0 promptly without an idle-close timer.
                close_stream(&shared, &mut stream, &mut converter, reason, false);
            }
            AlsaCommand::Data { epoch, bytes } => {
                shared.queued_packets.fetch_sub(1, Ordering::AcqRel);
                if epoch != current_epoch {
                    shared.dropped_packets.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                if stream.is_none() {
                    if open_skip_packets > 0 {
                        open_skip_packets -= 1;
                        shared.dropped_packets.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    match backend.open(input_format.sample_rate) {
                        Ok(opened) => {
                            let device = opened.device_name().to_string();
                            let hw_rate = opened.sample_rate();
                            shared.hw_rate.store(hw_rate, Ordering::Release);
                            shared.input_rate.store(input_format.sample_rate, Ordering::Release);
                            shared.active.store(true, Ordering::Release);
                            {
                                let mut meta = shared.meta.lock().expect("usb alsa meta poisoned");
                                meta.device = Some(device.clone());
                                meta.last_error = None;
                            }
                            if ever_opened {
                                shared.reopens.fetch_add(1, Ordering::Relaxed);
                            }
                            ever_opened = true;
                            open_at = Some(std::time::Instant::now());
                            last_write_at = None;
                            println!(
                                "[ALSA] opened {device} hw_rate={hw_rate}Hz in_rate={}Hz ch={}",
                                input_format.sample_rate, input_format.channels
                            );
                            converter = Some(ConverterCache::for_formats(input_format, hw_rate));
                            stream = Some(opened);
                        }
                        Err(error) => {
                            shared.active.store(false, Ordering::Release);
                            record_error(&shared, "open failed", error);
                            open_skip_packets = OPEN_RETRY_PACKETS;
                            shared.dropped_packets.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    }
                }
                let Some(handle) = stream.as_mut() else {
                    continue;
                };
                let hw_rate = handle.sample_rate();
                if converter.as_ref().is_none_or(|c| c.key != (input_format, hw_rate)) {
                    converter = Some(ConverterCache::for_formats(input_format, hw_rate));
                }
                in_samples.clear();
                in_samples.extend(bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
                let pcm_out: &[i16] = match &mut converter.as_mut().expect("converter cached").converter {
                    MediaConverter::Direct => &in_samples,
                    MediaConverter::Standard(resampler) => {
                        if resampler.process_into(&in_samples, &mut out_samples).is_err() {
                            continue;
                        }
                        &out_samples
                    }
                    MediaConverter::Fallback(resampler) => {
                        resampler.process_into(&in_samples, &mut out_samples);
                        &out_samples
                    }
                };
                if pcm_out.is_empty() {
                    continue;
                }
                // Skip writing if a discard landed while resampling.
                if epoch != shared.epoch.load(Ordering::Acquire) {
                    shared.dropped_packets.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let now = std::time::Instant::now();
                let gap_ms = last_write_at.map(|t| now.duration_since(t).as_millis());
                match handle.write_frames(pcm_out) {
                    Ok(outcome) => {
                        let frames_total = shared
                            .frames_written
                            .fetch_add(outcome.frames_written, Ordering::Relaxed)
                            + outcome.frames_written;
                        if outcome.xruns > 0 {
                            let xruns_total = shared.xruns.fetch_add(outcome.xruns, Ordering::Relaxed) + outcome.xruns;
                            let since_open_ms = open_at.map(|t| now.duration_since(t).as_millis()).unwrap_or(0);
                            println!(
                                "[ALSA] xrun #{xruns_total} (+{}) since_open_ms={since_open_ms} gap_ms={gap_ms:?} frames={frames_total}",
                                outcome.xruns
                            );
                        }
                        last_write_at = Some(std::time::Instant::now());
                        if outcome.frames_written > 0 {
                            set_playing(&mut media_playing, on_playing_change.as_ref(), true);
                        }
                    }
                    Err(AlsaWriteError::Disconnected(error)) => {
                        set_playing(&mut media_playing, on_playing_change.as_ref(), false);
                        record_error(&shared, "write failed", error);
                        close_stream(&shared, &mut stream, &mut converter, "disconnected", true);
                        open_skip_packets = OPEN_RETRY_PACKETS;
                    }
                }
            }
        }
    }
    set_playing(&mut media_playing, on_playing_change.as_ref(), false);
    close_stream(&shared, &mut stream, &mut converter, "shutdown", true);
}

#[cfg(test)]
#[path = "../../tests/usb_alsa.rs"]
mod tests;
