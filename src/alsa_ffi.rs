#![allow(non_camel_case_types, clippy::missing_safety_doc)]

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_ulong, c_ushort, c_void};
use std::net::SocketAddr;
use std::panic::catch_unwind;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tracing::{debug, error, info, warn};

use crate::convert::{
    NegotiatedStreamSpec, SND_PCM_FORMAT_DSD_U32_BE, SND_PCM_FORMAT_DSD_U32_LE,
    SND_PCM_FORMAT_S16_LE, SND_PCM_FORMAT_S24_3LE, SND_PCM_FORMAT_S24_LE, SND_PCM_FORMAT_S32_LE,
};
use crate::registry::{MAX_VIRTUAL_CARDS, VIRTUAL_CARD_BASE, VirtualOaatCard, registry};
use crate::sender::{OaatStreamHandle, probe_endpoint_capabilities, shared_runtime};

// ---- ALSA C ABI types & constants (verified against S26 alsa-lib 1.2.x headers) ----

pub type snd_pcm_t = c_void;
pub type snd_ctl_t = c_void;
pub type snd_mixer_t = c_void;
pub type snd_config_t = c_void;
pub type snd_output_t = c_void;
pub type snd_pcm_hw_params_t = c_void;
pub type snd_pcm_sw_params_t = c_void;
pub type snd_ctl_card_info_t = c_void;
pub type snd_pcm_info_t = c_void;
pub type snd_ctl_elem_info_t = c_void;
pub type snd_ctl_elem_value_t = c_void;
pub type snd_pcm_chmap_t = c_void;
pub type snd_pcm_chmap_query_t = c_void;

pub type snd_pcm_uframes_t = c_ulong;
pub type snd_pcm_sframes_t = c_long;
pub type snd_pcm_stream_t = c_int;
pub type snd_pcm_state_t = c_int;
pub type snd_pcm_access_t = c_int;
pub type snd_pcm_format_t = c_int;

const SND_PCM_STREAM_PLAYBACK: snd_pcm_stream_t = 0;
const SND_PCM_ACCESS_RW_INTERLEAVED: c_uint = 3;

const SND_PCM_IOPLUG_VERSION: c_uint = (1 << 16) | (0 << 8) | 2;
const SND_PCM_IOPLUG_FLAG_LISTED: c_uint = 1 << 0;
const SND_PCM_IOPLUG_FLAG_MONOTONIC: c_uint = 1 << 1;

const SND_PCM_IOPLUG_HW_ACCESS: c_int = 0;
const SND_PCM_IOPLUG_HW_FORMAT: c_int = 1;
const SND_PCM_IOPLUG_HW_CHANNELS: c_int = 2;
const SND_PCM_IOPLUG_HW_RATE: c_int = 3;
const SND_PCM_IOPLUG_HW_PERIOD_BYTES: c_int = 4;
const SND_PCM_IOPLUG_HW_BUFFER_BYTES: c_int = 5;
const SND_PCM_IOPLUG_HW_PERIODS: c_int = 6;

#[repr(C)]
pub struct snd_pcm_channel_area_t {
    pub addr: *mut c_void,
    pub first: c_uint,
    pub step: c_uint,
}

#[repr(C)]
pub struct snd_pcm_ioplug_t {
    pub version: c_uint,
    pub name: *const c_char,
    pub flags: c_uint,
    pub poll_fd: c_int,
    pub poll_events: c_uint,
    pub mmap_rw: c_uint,
    pub callback: *const snd_pcm_ioplug_callback_t,
    pub private_data: *mut c_void,
    pub pcm: *mut snd_pcm_t,

    pub stream: snd_pcm_stream_t,
    pub state: snd_pcm_state_t,
    pub appl_ptr: snd_pcm_uframes_t,
    pub hw_ptr: snd_pcm_uframes_t,
    pub nonblock: c_int,

    pub access: snd_pcm_access_t,
    pub format: snd_pcm_format_t,
    pub channels: c_uint,
    pub rate: c_uint,
    pub period_size: snd_pcm_uframes_t,
    pub buffer_size: snd_pcm_uframes_t,
}

#[repr(C)]
pub struct snd_pcm_ioplug_callback_t {
    pub start: Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t) -> c_int>,
    pub stop: Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t) -> c_int>,
    pub pointer: Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t) -> snd_pcm_sframes_t>,
    pub transfer: Option<
        unsafe extern "C" fn(
            *mut snd_pcm_ioplug_t,
            *const snd_pcm_channel_area_t,
            snd_pcm_uframes_t,
            snd_pcm_uframes_t,
        ) -> snd_pcm_sframes_t,
    >,
    pub close: Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t) -> c_int>,
    pub hw_params:
        Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t, *mut snd_pcm_hw_params_t) -> c_int>,
    pub hw_free: Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t) -> c_int>,
    pub sw_params:
        Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t, *mut snd_pcm_sw_params_t) -> c_int>,
    pub prepare: Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t) -> c_int>,
    pub drain: Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t) -> c_int>,
    pub pause: Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t, c_int) -> c_int>,
    pub resume: Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t) -> c_int>,
    pub poll_descriptors_count: Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t) -> c_int>,
    pub poll_descriptors: Option<
        unsafe extern "C" fn(*mut snd_pcm_ioplug_t, *mut libc::pollfd, c_uint) -> c_int,
    >,
    pub poll_revents: Option<
        unsafe extern "C" fn(
            *mut snd_pcm_ioplug_t,
            *mut libc::pollfd,
            c_uint,
            *mut c_ushort,
        ) -> c_int,
    >,
    pub dump: Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t, *mut snd_output_t)>,
    pub delay:
        Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t, *mut snd_pcm_sframes_t) -> c_int>,
    pub query_chmaps:
        Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t) -> *mut *mut snd_pcm_chmap_query_t>,
    pub get_chmap: Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t) -> *mut snd_pcm_chmap_t>,
    pub set_chmap:
        Option<unsafe extern "C" fn(*mut snd_pcm_ioplug_t, *const snd_pcm_chmap_t) -> c_int>,
}

unsafe impl Sync for snd_pcm_ioplug_callback_t {}

static IOPLUG_CALLBACKS: snd_pcm_ioplug_callback_t = snd_pcm_ioplug_callback_t {
    start: Some(ioplug_start),
    stop: Some(ioplug_stop),
    pointer: Some(ioplug_pointer),
    transfer: Some(ioplug_transfer),
    close: Some(ioplug_close),
    hw_params: Some(ioplug_hw_params),
    hw_free: Some(ioplug_hw_free),
    sw_params: None,
    prepare: Some(ioplug_prepare),
    drain: Some(ioplug_drain),
    pause: Some(ioplug_pause),
    resume: None,
    poll_descriptors_count: None,
    poll_descriptors: None,
    poll_revents: Some(ioplug_poll_revents),
    dump: None,
    delay: Some(ioplug_delay),
    query_chmaps: None,
    get_chmap: None,
    set_chmap: None,
};

// ---- Real libasound.so.2 function table ----

struct RealAlsa {
    snd_card_next: unsafe extern "C" fn(*mut c_int) -> c_int,
    snd_ctl_open: unsafe extern "C" fn(*mut *mut snd_ctl_t, *const c_char, c_int) -> c_int,
    snd_ctl_close: unsafe extern "C" fn(*mut snd_ctl_t) -> c_int,
    snd_ctl_card_info: unsafe extern "C" fn(*mut snd_ctl_t, *mut snd_ctl_card_info_t) -> c_int,
    snd_ctl_pcm_next_device: unsafe extern "C" fn(*mut snd_ctl_t, *mut c_int) -> c_int,
    snd_ctl_pcm_info: unsafe extern "C" fn(*mut snd_ctl_t, *mut snd_pcm_info_t) -> c_int,
    snd_ctl_elem_info: unsafe extern "C" fn(*mut snd_ctl_t, *mut snd_ctl_elem_info_t) -> c_int,
    snd_ctl_elem_read: unsafe extern "C" fn(*mut snd_ctl_t, *mut snd_ctl_elem_value_t) -> c_int,
    snd_mixer_attach: unsafe extern "C" fn(*mut snd_mixer_t, *const c_char) -> c_int,
    snd_pcm_open:
        unsafe extern "C" fn(*mut *mut snd_pcm_t, *const c_char, snd_pcm_stream_t, c_int) -> c_int,
    snd_pcm_info: unsafe extern "C" fn(*mut snd_pcm_t, *mut snd_pcm_info_t) -> c_int,
    snd_pcm_hw_params_any:
        unsafe extern "C" fn(*mut snd_pcm_t, *mut snd_pcm_hw_params_t) -> c_int,
    snd_pcm_hw_params_test_rate:
        unsafe extern "C" fn(*mut snd_pcm_t, *mut snd_pcm_hw_params_t, c_uint, c_int) -> c_int,
    snd_pcm_hw_params_test_format:
        unsafe extern "C" fn(*mut snd_pcm_t, *mut snd_pcm_hw_params_t, snd_pcm_format_t) -> c_int,
    snd_pcm_hw_params_get_format:
        unsafe extern "C" fn(*const snd_pcm_hw_params_t, *mut snd_pcm_format_t) -> c_int,
    snd_pcm_hw_params_get_rate:
        unsafe extern "C" fn(*const snd_pcm_hw_params_t, *mut c_uint, *mut c_int) -> c_int,

    snd_pcm_ioplug_create:
        unsafe extern "C" fn(*mut snd_pcm_ioplug_t, *const c_char, snd_pcm_stream_t, c_int) -> c_int,
    snd_pcm_ioplug_delete: unsafe extern "C" fn(*mut snd_pcm_ioplug_t) -> c_int,
    snd_pcm_ioplug_set_param_list:
        unsafe extern "C" fn(*mut snd_pcm_ioplug_t, c_int, c_uint, *const c_uint) -> c_int,
    snd_pcm_ioplug_set_param_minmax:
        unsafe extern "C" fn(*mut snd_pcm_ioplug_t, c_int, c_uint, c_uint) -> c_int,

    // Optional config helpers for `_snd_pcm_oaat_open` in /etc/asound.conf
    snd_config_search:
        Option<unsafe extern "C" fn(*const snd_config_t, *const c_char, *mut *mut snd_config_t) -> c_int>,
    snd_config_get_string:
        Option<unsafe extern "C" fn(*const snd_config_t, *mut *const c_char) -> c_int>,
}

static REAL_ALSA: OnceLock<RealAlsa> = OnceLock::new();

unsafe fn load_sym(lib: *mut c_void, name: &[u8]) -> *mut c_void {
    unsafe {
        let p = libc::dlsym(libc::RTLD_NEXT, name.as_ptr() as *const c_char);
        if !p.is_null() {
            return p;
        }
        if !lib.is_null() {
            let p2 = libc::dlsym(lib, name.as_ptr() as *const c_char);
            if !p2.is_null() {
                return p2;
            }
        }
        panic!(
            "oaat-alsa-driver: required libasound symbol missing: {}",
            String::from_utf8_lossy(name)
        );
    }
}

unsafe fn load_opt_sym(lib: *mut c_void, name: &[u8]) -> *mut c_void {
    unsafe {
        let p = libc::dlsym(libc::RTLD_NEXT, name.as_ptr() as *const c_char);
        if !p.is_null() {
            return p;
        }
        if !lib.is_null() {
            return libc::dlsym(lib, name.as_ptr() as *const c_char);
        }
        std::ptr::null_mut()
    }
}

fn real_alsa() -> &'static RealAlsa {
    REAL_ALSA.get_or_init(|| unsafe {
        let lib = libc::dlopen(
            b"libasound.so.2\0".as_ptr() as *const c_char,
            libc::RTLD_LAZY | libc::RTLD_GLOBAL,
        );
        macro_rules! sym {
            ($n:literal) => {
                std::mem::transmute(load_sym(lib, concat!($n, "\0").as_bytes()))
            };
        }
        let search_ptr = load_opt_sym(lib, b"snd_config_search\0");
        let get_str_ptr = load_opt_sym(lib, b"snd_config_get_string\0");

        RealAlsa {
            snd_card_next: sym!("snd_card_next"),
            snd_ctl_open: sym!("snd_ctl_open"),
            snd_ctl_close: sym!("snd_ctl_close"),
            snd_ctl_card_info: sym!("snd_ctl_card_info"),
            snd_ctl_pcm_next_device: sym!("snd_ctl_pcm_next_device"),
            snd_ctl_pcm_info: sym!("snd_ctl_pcm_info"),
            snd_ctl_elem_info: sym!("snd_ctl_elem_info"),
            snd_ctl_elem_read: sym!("snd_ctl_elem_read"),
            snd_mixer_attach: sym!("snd_mixer_attach"),
            snd_pcm_open: sym!("snd_pcm_open"),
            snd_pcm_info: sym!("snd_pcm_info"),
            snd_pcm_hw_params_any: sym!("snd_pcm_hw_params_any"),
            snd_pcm_hw_params_test_rate: sym!("snd_pcm_hw_params_test_rate"),
            snd_pcm_hw_params_test_format: sym!("snd_pcm_hw_params_test_format"),
            snd_pcm_hw_params_get_format: sym!("snd_pcm_hw_params_get_format"),
            snd_pcm_hw_params_get_rate: sym!("snd_pcm_hw_params_get_rate"),
            snd_pcm_ioplug_create: sym!("snd_pcm_ioplug_create"),
            snd_pcm_ioplug_delete: sym!("snd_pcm_ioplug_delete"),
            snd_pcm_ioplug_set_param_list: sym!("snd_pcm_ioplug_set_param_list"),
            snd_pcm_ioplug_set_param_minmax: sym!("snd_pcm_ioplug_set_param_minmax"),
            snd_config_search: if search_ptr.is_null() {
                None
            } else {
                Some(std::mem::transmute(search_ptr))
            },
            snd_config_get_string: if get_str_ptr.is_null() {
                None
            } else {
                Some(std::mem::transmute(get_str_ptr))
            },
        }
    })
}

/// Only enable virtual card enumeration inside `RAATServer` (or when `OAAT_FORCE_SHIM=1` is set
/// for CLI tests), keeping `sh`, `RoonServer`, and `RoonAppliance` completely untouched.
fn is_shim_active_for_process() -> bool {
    static ACTIVE: OnceLock<bool> = OnceLock::new();
    *ACTIVE.get_or_init(|| {
        if std::env::var("OAAT_FORCE_SHIM")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        {
            crate::init_logging();
            return true;
        }
        let comm = std::fs::read_to_string("/proc/self/comm").unwrap_or_default();
        let trimmed = comm.trim();
        let active = trimmed.starts_with("RAATServer");
        if active {
            crate::init_logging();
            info!(comm = trimmed, pid = std::process::id(), "OAAT RAATServer ALSA shim active");
        }
        active
    })
}

// ---- Virtual CTL & PCM Handle Tracking ----

struct VirtualCtl {
    card: VirtualOaatCard,
}

#[derive(Clone)]
struct VirtualPcmMeta {
    card: VirtualOaatCard,
}

fn open_ctls() -> &'static Mutex<HashSet<usize>> {
    static SET: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn open_pcms() -> &'static Mutex<HashMap<usize, VirtualPcmMeta>> {
    static MAP: OnceLock<Mutex<HashMap<usize, VirtualPcmMeta>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

unsafe fn write_c_field(base: *mut u8, offset: usize, cap: usize, text: &str) {
    unsafe {
        let dst = std::slice::from_raw_parts_mut(base.add(offset), cap);
        dst.fill(0);
        let bytes = text.as_bytes();
        let n = bytes.len().min(cap.saturating_sub(1));
        dst[..n].copy_from_slice(&bytes[..n]);
    }
}

// ---- Virtual ALSA ioplug PCM Engine ----

struct IoplugContext {
    io: snd_pcm_ioplug_t,
    c_name: CString,
    card: VirtualOaatCard,
    timer_fd: c_int,
    play_delay_ms: u64,
    stream: OaatStreamHandle,
    spec: Option<NegotiatedStreamSpec>,
    running: bool,
    draining: bool,
    written_frames: u64,
    played_frames_f64: f64,
    clock_anchor_ns: u64,
}

impl IoplugContext {
    /// Sub-sample f64 hardware pointer progression locked directly to `oaat_core::time::now_ns()`
    /// (the exact monotonic clock domain shared with `ClockResponder` and packet `pts_ns`).
    ///
    /// Note: Do NOT trim rate based on `StreamStats.buffer_frames` — Linux `tune-bridge`
    /// (`AlsaDirectOutput`) hardcodes `buffer_frames = 0`, which would falsely drive a permanent
    /// +0.15% clock overdrive, while macOS/Windows `CpalOutput` already runs an endpoint-side
    /// `PtsTracker` drift servo slaved to our controller clock.
    fn current_played_frames(&mut self, now_ns: u64) -> u64 {
        if !self.running || self.io.rate == 0 {
            return self.played_frames_f64.floor() as u64;
        }
        let elapsed_ns = now_ns.saturating_sub(self.clock_anchor_ns);
        if elapsed_ns == 0 {
            return self.played_frames_f64.floor() as u64;
        }
        self.clock_anchor_ns = now_ns;

        let delta_f = (elapsed_ns as f64 * self.io.rate as f64) / 1_000_000_000.0;
        self.played_frames_f64 += delta_f;
        let max_f = self.written_frames as f64;
        if self.played_frames_f64 >= max_f {
            self.played_frames_f64 = max_f;
        }
        self.played_frames_f64.floor() as u64
    }

    fn arm_timer(&self, interval_ns: u64) {
        let clamped_ns = interval_ns.clamp(1_000_000, 5_000_000);
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: clamped_ns as c_long,
            },
            // Fire 1 ns from now so initial buffer pre-fill in SND_PCM_STATE_PREPARED never blocks
            it_value: libc::timespec {
                tv_sec: 0,
                tv_nsec: 1,
            },
        };
        unsafe {
            libc::timerfd_settime(self.timer_fd, 0, &spec, std::ptr::null_mut());
        }
    }

    fn disarm_timer(&self) {
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
        };
        unsafe {
            libc::timerfd_settime(self.timer_fd, 0, &spec, std::ptr::null_mut());
            let mut exp: u64 = 0;
            let _ = libc::read(self.timer_fd, &mut exp as *mut u64 as *mut c_void, 8);
        }
    }
}

fn create_oaat_ioplug_pcm(
    pcmp: *mut *mut snd_pcm_t,
    alsa_name: &str,
    card: VirtualOaatCard,
    stream_dir: snd_pcm_stream_t,
    mode: c_int,
) -> c_int {
    if stream_dir != SND_PCM_STREAM_PLAYBACK {
        return -libc::EINVAL;
    }

    let alsa = real_alsa();
    let rt = shared_runtime();

    let timer_fd =
        unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC) };
    if timer_fd < 0 {
        return -libc::ENOMEM;
    }

    let c_name =
        CString::new(alsa_name).unwrap_or_else(|_| CString::new("oaat").expect("static cstr"));
    let stream_handle = OaatStreamHandle::spawn(card.addr, card.card_name.clone());

    let mut ctx = Box::new(IoplugContext {
        io: unsafe { std::mem::zeroed() },
        c_name,
        card: card.clone(),
        timer_fd,
        play_delay_ms: rt.driver_config.play_delay_ms,
        stream: stream_handle,
        spec: None,
        running: false,
        draining: false,
        written_frames: 0,
        played_frames_f64: 0.0,
        clock_anchor_ns: 0,
    });

    ctx.io.version = SND_PCM_IOPLUG_VERSION;
    ctx.io.name = ctx.c_name.as_ptr();
    ctx.io.flags = SND_PCM_IOPLUG_FLAG_LISTED | SND_PCM_IOPLUG_FLAG_MONOTONIC;
    ctx.io.poll_fd = timer_fd;
    ctx.io.poll_events = libc::POLLIN as c_uint;
    ctx.io.mmap_rw = 0;
    ctx.io.callback = &IOPLUG_CALLBACKS;

    // Transfer ownership to a raw pointer BEFORE `snd_pcm_ioplug_create` so if a subsequent
    // step calls `snd_pcm_ioplug_delete` (which invokes `ioplug_close`), `ctx` and `timer_fd`
    // are freed exactly once.
    let raw_ctx = Box::into_raw(ctx);
    unsafe {
        (*raw_ctx).io.private_data = raw_ctx as *mut c_void;
        let rc = (alsa.snd_pcm_ioplug_create)(
            &mut (*raw_ctx).io,
            (*raw_ctx).c_name.as_ptr(),
            stream_dir,
            mode,
        );
        if rc < 0 {
            libc::close((*raw_ctx).timer_fd);
            drop(Box::from_raw(raw_ctx));
            return rc;
        }

        if let Err(err_rc) = setup_ioplug_constraints(alsa, &mut (*raw_ctx).io, &(*raw_ctx).card) {
            // `snd_pcm_ioplug_delete` invokes `ioplug_close`, freeing `raw_ctx` and closing `timer_fd`.
            (alsa.snd_pcm_ioplug_delete)(&mut (*raw_ctx).io);
            return err_rc;
        }

        let pcm_ptr = (*raw_ctx).io.pcm;
        if card.card_num >= 0 {
            registry().mark_stream_active(card.addr);
            open_pcms()
                .lock()
                .unwrap()
                .insert(pcm_ptr as usize, VirtualPcmMeta { card });
        }

        // Arm timer so even an immediate poll before prepare returns cleanly
        (*raw_ctx).arm_timer(2_000_000);
        *pcmp = pcm_ptr;
    }
    0
}

fn advertised_alsa_formats(
    endpoint_max_bits: u8,
    config_max_bits: u8,
    has_dsd: bool,
) -> Vec<c_uint> {
    let effective_max_bits = endpoint_max_bits.min(config_max_bits);
    let mut formats = vec![SND_PCM_FORMAT_S16_LE as c_uint];
    if effective_max_bits >= 24 {
        formats.push(SND_PCM_FORMAT_S24_LE as c_uint);
        formats.push(SND_PCM_FORMAT_S24_3LE as c_uint);
    }
    if effective_max_bits >= 32 {
        formats.push(SND_PCM_FORMAT_S32_LE as c_uint);
    }
    if has_dsd {
        formats.push(SND_PCM_FORMAT_DSD_U32_BE as c_uint);
        formats.push(SND_PCM_FORMAT_DSD_U32_LE as c_uint);
    }
    formats
}

fn setup_ioplug_constraints(
    alsa: &RealAlsa,
    io: &mut snd_pcm_ioplug_t,
    card: &VirtualOaatCard,
) -> Result<(), c_int> {
    let accesses = [SND_PCM_ACCESS_RW_INTERLEAVED];
    let rc = unsafe {
        (alsa.snd_pcm_ioplug_set_param_list)(
            io,
            SND_PCM_IOPLUG_HW_ACCESS,
            accesses.len() as c_uint,
            accesses.as_ptr(),
        )
    };
    if rc < 0 {
        return Err(rc);
    }

    let config_max_bits = shared_runtime().driver_config.max_pcm_bits;
    let formats =
        advertised_alsa_formats(card.pcm_max_bits, config_max_bits, card.dsd_max_rate.is_some());
    let rc = unsafe {
        (alsa.snd_pcm_ioplug_set_param_list)(
            io,
            SND_PCM_IOPLUG_HW_FORMAT,
            formats.len() as c_uint,
            formats.as_ptr(),
        )
    };
    if rc < 0 {
        return Err(rc);
    }

    let all_rates: [c_uint; 10] = [
        44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
    ];
    let dsd_alsa_max: u32 = card
        .dsd_max_rate
        .map(|m| ((m as u32) * 44_100) / 32)
        .unwrap_or(0);
    let max_rate = card.pcm_max_rate.max(dsd_alsa_max).max(44_100);
    let mut rates: Vec<c_uint> = all_rates
        .iter()
        .copied()
        .filter(|&r| r <= max_rate)
        .collect();
    if rates.is_empty() {
        rates.push(44_100);
        rates.push(48_000);
    }
    let rc = unsafe {
        (alsa.snd_pcm_ioplug_set_param_list)(
            io,
            SND_PCM_IOPLUG_HW_RATE,
            rates.len() as c_uint,
            rates.as_ptr(),
        )
    };
    if rc < 0 {
        return Err(rc);
    }

    let max_ch = (card.channels_max.max(2)) as c_uint;
    for &(param, min, max) in &[
        (SND_PCM_IOPLUG_HW_CHANNELS, 2, max_ch),
        (SND_PCM_IOPLUG_HW_PERIOD_BYTES, 256, 262_144),
        (SND_PCM_IOPLUG_HW_BUFFER_BYTES, 1024, 2_097_152),
        (SND_PCM_IOPLUG_HW_PERIODS, 2, 64),
    ] {
        let rc = unsafe { (alsa.snd_pcm_ioplug_set_param_minmax)(io, param, min, max) };
        if rc < 0 {
            return Err(rc);
        }
    }

    Ok(())
}

// ---- ioplug C Callbacks ----

unsafe extern "C" fn ioplug_hw_params(
    io: *mut snd_pcm_ioplug_t,
    _params: *mut snd_pcm_hw_params_t,
) -> c_int {
    catch_unwind(|| unsafe {
        let ctx = &mut *((*io).private_data as *mut IoplugContext);
        let Some(spec) =
            NegotiatedStreamSpec::from_alsa((*io).format, (*io).rate, (*io).channels as u8)
        else {
            return -libc::EINVAL;
        };
        if let Some(req_dsd) = spec.dsd_rate {
            match ctx.card.dsd_max_rate {
                Some(max_dsd) if req_dsd <= max_dsd => {}
                _ => return -libc::EINVAL,
            }
        } else if spec.wire_sample_rate > ctx.card.pcm_max_rate {
            return -libc::EINVAL;
        }
        ctx.spec = Some(spec);
        0
    })
    .unwrap_or(-libc::EIO)
}

unsafe extern "C" fn ioplug_hw_free(io: *mut snd_pcm_ioplug_t) -> c_int {
    catch_unwind(|| unsafe {
        let ctx = &mut *((*io).private_data as *mut IoplugContext);
        ctx.running = false;
        ctx.disarm_timer();
        ctx.stream.stop(false);
        0
    })
    .unwrap_or(0)
}

unsafe extern "C" fn ioplug_prepare(io: *mut snd_pcm_ioplug_t) -> c_int {
    catch_unwind(|| unsafe {
        let ctx = &mut *((*io).private_data as *mut IoplugContext);
        let Some(spec) =
            NegotiatedStreamSpec::from_alsa((*io).format, (*io).rate, (*io).channels as u8)
        else {
            return -libc::EINVAL;
        };
        if let Some(req_dsd) = spec.dsd_rate {
            match ctx.card.dsd_max_rate {
                Some(max_dsd) if req_dsd <= max_dsd => {}
                _ => return -libc::EINVAL,
            }
        } else if spec.wire_sample_rate > ctx.card.pcm_max_rate {
            return -libc::EINVAL;
        }
        ctx.spec = Some(spec);

        if let Err(e) = ctx.stream.prepare(spec) {
            let msg = e.to_string();
            let gone = msg.contains("Connection refused")
                || msg.contains("os error 111")
                || msg.contains("Connection reset")
                || msg.contains("Host is unreachable")
                || msg.contains("Network is unreachable");
            error!(error = %msg, "ioplug_prepare: OAAT endpoint negotiation failed");
            // Back off so ALSA callers cannot spin-loop thousands of TCP connects/sec
            // while an endpoint is shutting down; return -ENODEV so Roon cleanly tears down.
            std::thread::sleep(std::time::Duration::from_millis(200));
            return if gone { -libc::ENODEV } else { -libc::EIO };
        }

        ctx.running = false;
        ctx.draining = false;
        ctx.written_frames = 0;
        ctx.played_frames_f64 = 0.0;
        ctx.clock_anchor_ns = oaat_core::time::now_ns();

        let rate = ((*io).rate as u64).max(44_100);
        let period = ((*io).period_size as u64).max(256);
        let half_period_ns = (period * 1_000_000_000) / (rate * 2);
        ctx.arm_timer(half_period_ns);
        0
    })
    .unwrap_or(-libc::EIO)
}

unsafe extern "C" fn ioplug_start(io: *mut snd_pcm_ioplug_t) -> c_int {
    catch_unwind(|| unsafe {
        let ctx = &mut *((*io).private_data as *mut IoplugContext);
        ctx.clock_anchor_ns = oaat_core::time::now_ns();
        ctx.running = true;
        0
    })
    .unwrap_or(-libc::EIO)
}

unsafe extern "C" fn ioplug_stop(io: *mut snd_pcm_ioplug_t) -> c_int {
    catch_unwind(|| unsafe {
        let ctx = &mut *((*io).private_data as *mut IoplugContext);
        let now = oaat_core::time::now_ns();
        let _ = ctx.current_played_frames(now);
        ctx.running = false;
        ctx.disarm_timer();
        if !ctx.draining {
            ctx.stream.stop(false);
        }
        0
    })
    .unwrap_or(0)
}

unsafe extern "C" fn ioplug_drain(io: *mut snd_pcm_ioplug_t) -> c_int {
    catch_unwind(|| unsafe {
        let ctx = &mut *((*io).private_data as *mut IoplugContext);
        ctx.draining = true;
        // 1. Transmit any remaining `< 1344`-byte tail frames in `wire_accum` over UDP immediately
        //    BEFORE waiting for playback completion.
        ctx.stream.drain_tail();

        // 2. Wait for both locally queued frames AND the remote PTS play_delay_ms cushion to play out.
        let now = oaat_core::time::now_ns();
        let played = ctx.current_played_frames(now);
        let rem_frames = ctx.written_frames.saturating_sub(played);
        if ctx.written_frames > 0 && (*io).rate > 0 {
            let local_ms = (rem_frames * 1000) / (*io).rate as u64;
            let wait_ms = (local_ms + ctx.play_delay_ms).min(2500);
            if wait_ms > 0 {
                std::thread::sleep(Duration::from_millis(wait_ms));
            }
        }
        ctx.played_frames_f64 = ctx.written_frames as f64;
        ctx.running = false;
        ctx.disarm_timer();
        ctx.stream.stop(true);
        ctx.draining = false;
        0
    })
    .unwrap_or(0)
}

unsafe extern "C" fn ioplug_pause(io: *mut snd_pcm_ioplug_t, enable: c_int) -> c_int {
    catch_unwind(|| unsafe {
        let ctx = &mut *((*io).private_data as *mut IoplugContext);
        let now = oaat_core::time::now_ns();
        if enable != 0 {
            let _ = ctx.current_played_frames(now);
            ctx.running = false;
            ctx.disarm_timer();
            ctx.stream.pause(true);
        } else {
            ctx.clock_anchor_ns = now;
            ctx.running = true;
            let rate = ((*io).rate as u64).max(44_100);
            let period = ((*io).period_size as u64).max(256);
            ctx.arm_timer((period * 1_000_000_000) / (rate * 2));
            ctx.stream.pause(false);
        }
        0
    })
    .unwrap_or(0)
}

unsafe extern "C" fn ioplug_pointer(io: *mut snd_pcm_ioplug_t) -> snd_pcm_sframes_t {
    catch_unwind(|| unsafe {
        let ctx = &mut *((*io).private_data as *mut IoplugContext);
        if ctx.running && ctx.stream.is_aborted() {
            return -libc::EIO as snd_pcm_sframes_t;
        }
        let buf_size = (*io).buffer_size as u64;
        if buf_size == 0 {
            return 0;
        }
        let played = ctx.current_played_frames(oaat_core::time::now_ns());
        (played % buf_size) as snd_pcm_sframes_t
    })
    .unwrap_or(0)
}

unsafe extern "C" fn ioplug_delay(
    io: *mut snd_pcm_ioplug_t,
    delayp: *mut snd_pcm_sframes_t,
) -> c_int {
    catch_unwind(|| unsafe {
        if delayp.is_null() {
            return -libc::EINVAL;
        }
        let ctx = &mut *((*io).private_data as *mut IoplugContext);
        if ctx.stream.is_aborted() {
            return -libc::EIO;
        }
        let played = ctx.current_played_frames(oaat_core::time::now_ns());
        // Report only the local ALSA ring buffer occupancy (0..buffer_size), matching standard
        // ALSA `hw:` card semantics so Roon RAATServer does not inflate `min_offset` and clip
        // ~250-300 ms of initial audio when resuming from Pause.
        let local_buffered = ctx.written_frames.saturating_sub(played) as snd_pcm_sframes_t;
        *delayp = local_buffered;
        0
    })
    .unwrap_or(0)
}

unsafe extern "C" fn ioplug_poll_revents(
    io: *mut snd_pcm_ioplug_t,
    _pfds: *mut libc::pollfd,
    _nfds: c_uint,
    revents: *mut c_ushort,
) -> c_int {
    catch_unwind(|| unsafe {
        if revents.is_null() {
            return 0;
        }
        let ctx = &mut *((*io).private_data as *mut IoplugContext);
        if ctx.stream.is_aborted() {
            *revents = (libc::POLLERR | libc::POLLOUT) as c_ushort;
            return 0;
        }
        let played = ctx.current_played_frames(oaat_core::time::now_ns());
        let buffered = ctx.written_frames.saturating_sub(played);
        let buf_size = ((*io).buffer_size as u64).max(1);
        let period_size = ((*io).period_size as u64).max(1);
        let avail = buf_size.saturating_sub(buffered);

        if avail >= period_size || (!ctx.running && avail > 0) {
            // Keep timerfd unread (level-triggered ready) while space >= 1 period so initial
            // buffer fill and burst writes proceed with zero artificial poll latency.
            *revents = libc::POLLOUT as c_ushort;
        } else {
            // Buffer is full: drain timerfd so poll() sleeps peacefully until the next tick.
            let mut exp: u64 = 0;
            let _ = libc::read(ctx.timer_fd, &mut exp as *mut u64 as *mut c_void, 8);
            *revents = 0;
        }
        0
    })
    .unwrap_or(0)
}

unsafe extern "C" fn ioplug_transfer(
    io: *mut snd_pcm_ioplug_t,
    areas: *const snd_pcm_channel_area_t,
    offset: snd_pcm_uframes_t,
    size: snd_pcm_uframes_t,
) -> snd_pcm_sframes_t {
    catch_unwind(|| unsafe {
        if size == 0 || areas.is_null() {
            return 0;
        }
        let ctx = &mut *((*io).private_data as *mut IoplugContext);
        if ctx.stream.is_aborted() {
            return -libc::ENODEV as snd_pcm_sframes_t;
        }
        let Some(spec) = ctx.spec else {
            return -libc::EBADFD as snd_pcm_sframes_t;
        };

        let ch_count = spec.channels as usize;
        let sample_bytes = spec.alsa_bytes_per_sample;
        let sample_bits = (sample_bytes * 8) as c_uint;
        let frame_bytes = spec.alsa_frame_bytes();
        let frame_bits = (frame_bytes * 8) as c_uint;
        let frames = size as usize;

        let area_slice = std::slice::from_raw_parts(areas, ch_count);
        let base_addr = area_slice[0].addr;
        let base_first = area_slice[0].first;
        let is_contiguous = !base_addr.is_null()
            && base_first.is_multiple_of(8)
            && area_slice[0].step == frame_bits
            && area_slice.iter().enumerate().all(|(i, a)| {
                a.addr == base_addr
                    && a.step == frame_bits
                    && a.first == base_first + (i as c_uint) * sample_bits
            });

        let res = if is_contiguous {
            let start_ptr = (base_addr as *const u8)
                .add((base_first / 8) as usize + (offset as usize) * frame_bytes);
            let raw = std::slice::from_raw_parts(start_ptr, frames * frame_bytes);
            ctx.stream.push_audio(raw)
        } else {
            let mut packed = Vec::with_capacity(frames * frame_bytes);
            for f in 0..frames {
                let frame_idx = (offset as usize + f) as c_uint;
                for a in area_slice {
                    let byte_off = ((a.first + frame_idx * a.step) / 8) as usize;
                    let p = (a.addr as *const u8).add(byte_off);
                    packed.extend_from_slice(std::slice::from_raw_parts(p, sample_bytes));
                }
            }
            ctx.stream.push_audio(&packed)
        };

        if let Err(e) = res {
            let msg = e.to_string();
            let gone = ctx.stream.is_aborted()
                || msg.contains("disconnected")
                || msg.contains("Connection refused")
                || msg.contains("Broken pipe");
            warn!(error = %msg, "ioplug_transfer: push_audio failed");
            return if gone {
                -libc::ENODEV as snd_pcm_sframes_t
            } else {
                -libc::EIO as snd_pcm_sframes_t
            };
        }

        ctx.written_frames += size as u64;
        size as snd_pcm_sframes_t
    })
    .unwrap_or(-libc::EIO as snd_pcm_sframes_t)
}

unsafe extern "C" fn ioplug_close(io: *mut snd_pcm_ioplug_t) -> c_int {
    catch_unwind(|| unsafe {
        let pcm_ptr = (*io).pcm;
        if let Some(meta) = open_pcms().lock().unwrap().remove(&(pcm_ptr as usize)) {
            registry().mark_stream_inactive(meta.card.addr);
        }

        let ctx_ptr = (*io).private_data as *mut IoplugContext;
        if !ctx_ptr.is_null() {
            (*io).private_data = std::ptr::null_mut();
            let ctx = Box::from_raw(ctx_ptr);
            ctx.disarm_timer();
            ctx.stream.stop(false);
            libc::close(ctx.timer_fd);
            drop(ctx);
        }
        0
    })
    .unwrap_or(0)
}

// ---- Standard ALSA External Plugin Entry Point (`pcm.oaat { type oaat ... }`) ----

#[unsafe(no_mangle)]
pub static __snd_pcm_oaat_open_dlsym_pcm_001: u8 = 0;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _snd_pcm_oaat_open(
    pcmp: *mut *mut snd_pcm_t,
    name: *const c_char,
    _root: *mut snd_config_t,
    conf: *mut snd_config_t,
    stream: snd_pcm_stream_t,
    mode: c_int,
) -> c_int {
    catch_unwind(|| unsafe {
        crate::init_logging();
        let alsa = real_alsa();
        let pcm_name = if name.is_null() {
            "oaat"
        } else {
            CStr::from_ptr(name).to_str().unwrap_or("oaat")
        };

        // Optional `target "IP:port"` in /etc/asound.conf
        let mut explicit_target: Option<SocketAddr> = None;
        if !conf.is_null()
            && let (Some(search), Some(get_str)) =
                (alsa.snd_config_search, alsa.snd_config_get_string)
        {
            let mut node: *mut snd_config_t = std::ptr::null_mut();
            if search(conf, b"target\0".as_ptr() as *const c_char, &mut node) >= 0
                && !node.is_null()
            {
                let mut val_ptr: *const c_char = std::ptr::null();
                if get_str(node, &mut val_ptr) >= 0 && !val_ptr.is_null() {
                    if let Ok(s) = CStr::from_ptr(val_ptr).to_str() {
                        explicit_target = s.parse::<SocketAddr>().ok();
                    }
                }
            }
        }

        let reg = registry();
        let card = if let Some(addr) = explicit_target {
            let mut c = VirtualOaatCard {
                card_num: -1,
                card_id: "OAATCLI".into(),
                card_name: format!("OAAT ({addr})"),
                long_name: format!("OAAT Direct ({addr})"),
                addr,
                endpoint_id: None,
                mdns_fullname: None,
                pcm_max_rate: 768_000,
                pcm_max_bits: 32,
                dsd_max_rate: Some(512),
                channels_max: 2,
                probed: false,
                online: true,
                consecutive_failures: 0,
            };
            let rt = shared_runtime();
            let ctrl_cfg = rt.controller_config.clone();
            if let Ok(Ok((ep_id, ep_name, caps))) = rt.rt.block_on(async move {
                tokio::time::timeout(
                    Duration::from_millis(500),
                    probe_endpoint_capabilities(&ctrl_cfg, addr),
                )
                .await
            }) {
                c.apply_capabilities(&caps);
                if !ep_id.trim().is_empty() {
                    c.endpoint_id = Some(ep_id);
                }
                if !ep_name.trim().is_empty() {
                    c.card_name = format!("{} (OAAT)", ep_name.trim());
                }
                c.probed = true;
            }
            c
        } else {
            // Wait up to 2.5s on cold CLI start for mDNS discovery if no static target was configured
            let deadline = std::time::Instant::now() + Duration::from_millis(2500);
            loop {
                if let Some(c) = reg.first_card() {
                    break c;
                }
                if std::time::Instant::now() >= deadline {
                    error!("_snd_pcm_oaat_open: no OAAT endpoints discovered on LAN");
                    return -libc::ENODEV;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        };

        create_oaat_ioplug_pcm(pcmp, pcm_name, card, stream, mode)
    })
    .unwrap_or(-libc::EIO)
}

// ---- RAATServer Virtual Card Enumeration & Interception Hooks (LD_PRELOAD) ----

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_card_next(rcard: *mut c_int) -> c_int {
    let alsa = real_alsa();
    if !is_shim_active_for_process() || rcard.is_null() {
        return unsafe { (alsa.snd_card_next)(rcard) };
    }
    catch_unwind(|| unsafe {
        let cur = *rcard;
        let vcards = registry().list_online_cards();
        let in_oaat_range =
            (VIRTUAL_CARD_BASE..VIRTUAL_CARD_BASE + MAX_VIRTUAL_CARDS).contains(&cur);

        // Chain cleanly with real ALSA AND any upstream/downstream LD_PRELOAD shim (regardless of preload order)
        if !in_oaat_range {
            let rc = (alsa.snd_card_next)(rcard);
            if rc < 0 {
                return rc;
            }
            if *rcard == -1
                && let Some(first) = vcards.first()
            {
                *rcard = first.card_num;
            }
            return 0;
        }

        // Advance to next virtual card after `cur`
        if let Some(next_v) = vcards.iter().find(|c| c.card_num > cur) {
            *rcard = next_v.card_num;
        } else {
            *rcard = -1;
        }
        0
    })
    .unwrap_or(-libc::EIO)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_ctl_open(
    ctlp: *mut *mut snd_ctl_t,
    name: *const c_char,
    mode: c_int,
) -> c_int {
    let alsa = real_alsa();
    if !is_shim_active_for_process() || ctlp.is_null() || name.is_null() {
        return unsafe { (alsa.snd_ctl_open)(ctlp, name, mode) };
    }
    let name_str = match unsafe { CStr::from_ptr(name).to_str() } {
        Ok(s) => s,
        Err(_) => return unsafe { (alsa.snd_ctl_open)(ctlp, name, mode) },
    };

    if let Some(card) = registry().resolve_alsa_name(name_str) {
        let boxed = Box::new(VirtualCtl { card });
        let raw = Box::into_raw(boxed) as *mut snd_ctl_t;
        open_ctls().lock().unwrap().insert(raw as usize);
        unsafe {
            *ctlp = raw;
        }
        return 0;
    }

    unsafe { (alsa.snd_ctl_open)(ctlp, name, mode) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_ctl_close(ctl: *mut snd_ctl_t) -> c_int {
    let alsa = real_alsa();
    if !ctl.is_null() && open_ctls().lock().unwrap().remove(&(ctl as usize)) {
        unsafe {
            drop(Box::from_raw(ctl as *mut VirtualCtl));
        }
        return 0;
    }
    unsafe { (alsa.snd_ctl_close)(ctl) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_ctl_card_info(
    ctl: *mut snd_ctl_t,
    info: *mut snd_ctl_card_info_t,
) -> c_int {
    let alsa = real_alsa();
    if !ctl.is_null()
        && !info.is_null()
        && open_ctls().lock().unwrap().contains(&(ctl as usize))
    {
        return catch_unwind(|| unsafe {
            let vctl = &*(ctl as *const VirtualCtl);
            let base = info as *mut u8;
            // Zero entire snd_ctl_card_info struct (376 bytes in Linux UAPI)
            std::ptr::write_bytes(base, 0, 376);
            // Offsets verified directly against S26 libasound.so.2.0.0:
            // 0x00: card (i32), 0x08: id[16], 0x18: driver[16], 0x28: name[32],
            // 0x48: longname[80], 0xa8: mixername[80], 0xf8: components[128]
            *(base as *mut i32) = vctl.card.card_num;
            write_c_field(base, 0x08, 16, &vctl.card.card_id);
            write_c_field(base, 0x18, 16, "OAAT-Rust");
            write_c_field(base, 0x28, 32, &vctl.card.card_name);
            write_c_field(base, 0x48, 80, &vctl.card.long_name);
            write_c_field(base, 0xa8, 80, "OAAT Bit-Perfect");
            write_c_field(base, 0xf8, 128, "OAAT:Rust");
            0
        })
        .unwrap_or(-libc::EIO);
    }
    unsafe { (alsa.snd_ctl_card_info)(ctl, info) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_ctl_pcm_next_device(
    ctl: *mut snd_ctl_t,
    device: *mut c_int,
) -> c_int {
    let alsa = real_alsa();
    if !ctl.is_null()
        && !device.is_null()
        && open_ctls().lock().unwrap().contains(&(ctl as usize))
    {
        unsafe {
            *device = if *device < 0 { 0 } else { -1 };
        }
        return 0;
    }
    unsafe { (alsa.snd_ctl_pcm_next_device)(ctl, device) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_ctl_pcm_info(
    ctl: *mut snd_ctl_t,
    info: *mut snd_pcm_info_t,
) -> c_int {
    let alsa = real_alsa();
    if !ctl.is_null()
        && !info.is_null()
        && open_ctls().lock().unwrap().contains(&(ctl as usize))
    {
        return catch_unwind(|| unsafe {
            let vctl = &*(ctl as *const VirtualCtl);
            let base = info as *mut u8;
            // Read requested device (0x00), subdevice (0x04), stream (0x08)
            let dev = *(base as *const u32);
            let subdev = *(base.add(0x04) as *const u32);
            let stream = *(base.add(0x08) as *const i32);
            if dev != 0 || subdev != 0 || stream != SND_PCM_STREAM_PLAYBACK {
                return -libc::ENOENT;
            }
            // Zero entire snd_pcm_info struct (272 bytes in Linux UAPI), then restore dev/subdev/stream
            std::ptr::write_bytes(base, 0, 272);
            *(base as *mut u32) = dev;
            *(base.add(0x04) as *mut u32) = subdev;
            *(base.add(0x08) as *mut i32) = stream;
            // Offsets verified against S26 libasound.so.2.0.0:
            // 0x0c: card (i32), 0x10: id[64], 0x50: name[80], 0xa0: subname[32],
            // 0xc8: subdevices_count (u32), 0xcc: subdevices_avail (u32)
            *(base.add(0x0c) as *mut i32) = vctl.card.card_num;
            write_c_field(base, 0x10, 64, "OAAT Network Audio");
            write_c_field(base, 0x50, 80, &vctl.card.card_name);
            write_c_field(base, 0xa0, 32, "Subdevice #0");
            *(base.add(0xc8) as *mut u32) = 1;
            *(base.add(0xcc) as *mut u32) = 1;
            0
        })
        .unwrap_or(-libc::EIO);
    }
    unsafe { (alsa.snd_ctl_pcm_info)(ctl, info) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_ctl_elem_info(
    ctl: *mut snd_ctl_t,
    info: *mut snd_ctl_elem_info_t,
) -> c_int {
    let alsa = real_alsa();
    if !ctl.is_null() && open_ctls().lock().unwrap().contains(&(ctl as usize)) {
        return -libc::ENOENT;
    }
    unsafe { (alsa.snd_ctl_elem_info)(ctl, info) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_ctl_elem_read(
    ctl: *mut snd_ctl_t,
    value: *mut snd_ctl_elem_value_t,
) -> c_int {
    let alsa = real_alsa();
    if !ctl.is_null() && open_ctls().lock().unwrap().contains(&(ctl as usize)) {
        return -libc::ENOENT;
    }
    unsafe { (alsa.snd_ctl_elem_read)(ctl, value) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_mixer_attach(
    mixer: *mut snd_mixer_t,
    name: *const c_char,
) -> c_int {
    let alsa = real_alsa();
    if is_shim_active_for_process()
        && !name.is_null()
        && let Ok(s) = unsafe { CStr::from_ptr(name).to_str() }
        && registry().resolve_alsa_name(s).is_some()
    {
        // Tell RAATServer this endpoint has no hardware ALSA volume mixer (bit-perfect Fixed/DSP volume)
        return -libc::ENOENT;
    }
    unsafe { (alsa.snd_mixer_attach)(mixer, name) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_pcm_open(
    pcmp: *mut *mut snd_pcm_t,
    name: *const c_char,
    stream: snd_pcm_stream_t,
    mode: c_int,
) -> c_int {
    let alsa = real_alsa();
    if is_shim_active_for_process()
        && !pcmp.is_null()
        && !name.is_null()
        && let Ok(name_str) = unsafe { CStr::from_ptr(name).to_str() }
        && let Some(card) = registry().resolve_alsa_name(name_str)
    {
        debug!(alsa_name = name_str, card_id = %card.card_id, addr = %card.addr, "opening virtual OAAT PCM");
        return create_oaat_ioplug_pcm(pcmp, name_str, card, stream, mode);
    }
    unsafe { (alsa.snd_pcm_open)(pcmp, name, stream, mode) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_pcm_info(
    pcm: *mut snd_pcm_t,
    info: *mut snd_pcm_info_t,
) -> c_int {
    let alsa = real_alsa();
    let rc = unsafe { (alsa.snd_pcm_info)(pcm, info) };
    if rc >= 0 && !pcm.is_null() && !info.is_null() {
        let meta_opt = open_pcms().lock().unwrap().get(&(pcm as usize)).cloned();
        if let Some(meta) = meta_opt {
            unsafe {
                let base = info as *mut u8;
                *(base.add(0x0c) as *mut i32) = meta.card.card_num;
                write_c_field(base, 0x10, 64, "OAAT Network Audio");
                write_c_field(base, 0x50, 80, &meta.card.card_name);
            }
        }
    }
    rc
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_pcm_hw_params_any(
    pcm: *mut snd_pcm_t,
    params: *mut snd_pcm_hw_params_t,
) -> c_int {
    let alsa = real_alsa();
    let rc = unsafe { (alsa.snd_pcm_hw_params_any)(pcm, params) };
    // alsa-lib ioplug returns 1 from snd_pcm_hw_params_any(), which causes Roon RAATServer
    // to treat the device as a generic virtual PCM and skip Native DSD format probing.
    if rc > 0
        && !pcm.is_null()
        && open_pcms().lock().unwrap().contains_key(&(pcm as usize))
    {
        return 0;
    }
    rc
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_pcm_hw_params_test_rate(
    pcm: *mut snd_pcm_t,
    params: *mut snd_pcm_hw_params_t,
    val: c_uint,
    dir: c_int,
) -> c_int {
    let alsa = real_alsa();
    if !pcm.is_null() && !params.is_null() {
        let meta_opt = open_pcms().lock().unwrap().get(&(pcm as usize)).cloned();
        if let Some(meta) = meta_opt {
            let mut fmt: snd_pcm_format_t = -1;
            if unsafe { (alsa.snd_pcm_hw_params_get_format)(params, &mut fmt) } == 0 {
                if fmt == SND_PCM_FORMAT_DSD_U32_BE || fmt == SND_PCM_FORMAT_DSD_U32_LE {
                    let req_dsd = match val {
                        88_200 => Some(64u16),
                        176_400 => Some(128u16),
                        352_800 => Some(256u16),
                        705_600 => Some(512u16),
                        _ => None,
                    };
                    match (req_dsd, meta.card.dsd_max_rate) {
                        (Some(r), Some(max_d)) if r <= max_d => {}
                        _ => return -libc::EINVAL,
                    }
                } else if val > meta.card.pcm_max_rate {
                    return -libc::EINVAL;
                }
            } else if val > meta.card.pcm_max_rate {
                // No single format pinned yet (e.g. Roon RAATServer PCM probing after
                // snd_pcm_hw_params_any + snd_pcm_hw_params_test_format; DSD probing calls
                // snd_pcm_hw_params_set_format first): cap PCM rates at pcm_max_rate.
                return -libc::EINVAL;
            }
        }
    }
    unsafe { (alsa.snd_pcm_hw_params_test_rate)(pcm, params, val, dir) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snd_pcm_hw_params_test_format(
    pcm: *mut snd_pcm_t,
    params: *mut snd_pcm_hw_params_t,
    fmt: snd_pcm_format_t,
) -> c_int {
    let alsa = real_alsa();
    if !pcm.is_null() && !params.is_null() {
        let meta_opt = open_pcms().lock().unwrap().get(&(pcm as usize)).cloned();
        if let Some(meta) = meta_opt {
            let effective_max_bits = meta
                .card
                .pcm_max_bits
                .min(shared_runtime().driver_config.max_pcm_bits);
            if fmt == SND_PCM_FORMAT_S32_LE && effective_max_bits < 32 {
                return -libc::EINVAL;
            }
            let mut rate: c_uint = 0;
            let mut dir: c_int = 0;
            if unsafe { (alsa.snd_pcm_hw_params_get_rate)(params, &mut rate, &mut dir) } == 0
                && rate > 0
            {
                if fmt == SND_PCM_FORMAT_DSD_U32_BE || fmt == SND_PCM_FORMAT_DSD_U32_LE {
                    let req_dsd = match rate {
                        88_200 => Some(64u16),
                        176_400 => Some(128u16),
                        352_800 => Some(256u16),
                        705_600 => Some(512u16),
                        _ => None,
                    };
                    match (req_dsd, meta.card.dsd_max_rate) {
                        (Some(r), Some(max_d)) if r <= max_d => {}
                        _ => return -libc::EINVAL,
                    }
                } else if rate > meta.card.pcm_max_rate {
                    return -libc::EINVAL;
                }
            }
        }
    }
    unsafe { (alsa.snd_pcm_hw_params_test_format)(pcm, params, fmt) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertised_formats_respect_max_pcm_bits_and_dsd() {
        let fmts_32 = advertised_alsa_formats(32, 32, true);
        assert!(fmts_32.contains(&(SND_PCM_FORMAT_S32_LE as c_uint)));
        assert!(fmts_32.contains(&(SND_PCM_FORMAT_S24_LE as c_uint)));
        assert!(fmts_32.contains(&(SND_PCM_FORMAT_S24_3LE as c_uint)));
        assert!(fmts_32.contains(&(SND_PCM_FORMAT_DSD_U32_BE as c_uint)));

        // Capping max_pcm_bits=24 omits S32_LE while preserving S24/S24_3LE and Native DSD
        let fmts_24 = advertised_alsa_formats(32, 24, true);
        assert!(!fmts_24.contains(&(SND_PCM_FORMAT_S32_LE as c_uint)));
        assert!(fmts_24.contains(&(SND_PCM_FORMAT_S16_LE as c_uint)));
        assert!(fmts_24.contains(&(SND_PCM_FORMAT_S24_LE as c_uint)));
        assert!(fmts_24.contains(&(SND_PCM_FORMAT_S24_3LE as c_uint)));
        assert!(fmts_24.contains(&(SND_PCM_FORMAT_DSD_U32_BE as c_uint)));
        assert!(fmts_24.contains(&(SND_PCM_FORMAT_DSD_U32_LE as c_uint)));

        // Endpoint capped at 24-bit stays 24-bit even when config allows 32-bit
        let fmts_ep24 = advertised_alsa_formats(24, 32, false);
        assert!(!fmts_ep24.contains(&(SND_PCM_FORMAT_S32_LE as c_uint)));
        assert!(!fmts_ep24.contains(&(SND_PCM_FORMAT_DSD_U32_BE as c_uint)));
    }
}
