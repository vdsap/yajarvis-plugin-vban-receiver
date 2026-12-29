//! Low-latency ALSA audio output:
//! 1) In-process `libasound.so.2` via `dlopen` (zero subprocess, zero pipe, `start_threshold = 1`,
//!    guaranteed `snd_pcm_close` on drop).
//! 2) Fallback `/usr/bin/aplay` subprocess with `F_SETPIPE_SZ(4096)`, `-R 1`, and graceful `SIGINT`.

const APLAY_BIN: &str = "/usr/bin/aplay";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputSpec {
    pub device: String,
    pub rate: u32,
    pub channels: u32,
    pub buffer_us: u32,
}

pub fn aplay_buffer_us(alsa_buffer_ms: u16) -> u32 {
    (alsa_buffer_ms as u32).clamp(20, 300) * 1000
}

pub fn aplay_period_us(buffer_us: u32) -> u32 {
    // Always keep at least 2 periods inside the ALSA buffer to avoid PREPARED deadlock on dmix.
    (buffer_us / 2).clamp(5_000, 20_000)
}

/// Duplicates stereo S16_LE `(L, R)` frames into 4-channel `(L, R, L, R)` for direct `pcm.mixer` (`dmix`).
pub fn stereo_to_quad_s16le(stereo: &[u8]) -> Vec<u8> {
    let frames = stereo.len() / 4;
    let mut out = Vec::with_capacity(frames * 8);
    for frame in stereo.chunks_exact(4) {
        out.extend_from_slice(frame);
        out.extend_from_slice(frame);
    }
    out
}

/// `mini1-pcm` on an Android Station takes mono: mix stereo S16_LE down.
#[cfg(any(target_os = "android", test))]
fn to_mono(stereo: &[u8]) -> Vec<u8> {
    stereo
        .chunks_exact(4)
        .flat_map(|frame| {
            let left = i16::from_le_bytes([frame[0], frame[1]]) as i32;
            let right = i16::from_le_bytes([frame[2], frame[3]]) as i32;
            (((left + right) / 2) as i16).to_le_bytes()
        })
        .collect()
}

pub struct AlsaSink {
    spec: Option<OutputSpec>,
    backend: Option<Backend>,
}

enum Backend {
    #[cfg(target_os = "linux")]
    Direct(direct::DirectPcm),
    Aplay(aplay::AplayProc),
}

impl AlsaSink {
    pub fn new() -> Self {
        Self {
            spec: None,
            backend: None,
        }
    }

    /// Writes stereo S16_LE PCM at `spec.rate`. If `spec.channels == 4`, expands `L,R -> L,R,L,R`.
    /// When `spec.device == "mixer"` fails to open (e.g. non-Midi station), automatically falls back
    /// to `"default"` with 2 channels and returns `Ok(false)` (otherwise `Ok(true)` if direct mixer used).
    pub fn write_stereo(&mut self, desired: &OutputSpec, stereo_pcm: &[u8]) -> Result<bool, String> {
        if stereo_pcm.is_empty() {
            return Ok(self.is_direct_mixer());
        }
        let need_open = self.backend.is_none() || self.spec.as_ref() != Some(desired);
        if need_open {
            self.close();
            match open_backend(desired) {
                Ok(b) => {
                    self.spec = Some(desired.clone());
                    self.backend = Some(b);
                }
                Err(first_err) if desired.device == "mixer" => {
                    eprintln!(
                        "[vban-receiver] direct ALSA 'mixer' unavailable ({first_err}), falling back to 'default'"
                    );
                    let fallback = OutputSpec {
                        device: "default".to_string(),
                        rate: desired.rate,
                        channels: 2,
                        buffer_us: desired.buffer_us,
                    };
                    let b = open_backend(&fallback)?;
                    self.spec = Some(fallback);
                    self.backend = Some(b);
                }
                Err(err) => return Err(err),
            }
        }

        let active_channels = self.spec.as_ref().map(|s| s.channels).unwrap_or(2);
        let quad;
        let payload: &[u8] = if active_channels == 4 {
            quad = stereo_to_quad_s16le(stereo_pcm);
            &quad
        } else {
            stereo_pcm
        };

        let res = match self.backend.as_mut().unwrap() {
            #[cfg(target_os = "linux")]
            Backend::Direct(pcm) => pcm.write_interleaved(payload),
            Backend::Aplay(proc) => proc.write_all(payload),
        };
        if let Err(err) = res {
            self.close();
            return Err(err);
        }
        Ok(self.is_direct_mixer())
    }

    pub fn is_direct_mixer(&self) -> bool {
        self.spec
            .as_ref()
            .is_some_and(|s| s.device == "mixer")
    }

    pub fn close(&mut self) {
        self.backend = None;
        self.spec = None;
    }
}

impl Drop for AlsaSink {
    fn drop(&mut self) {
        self.close();
    }
}

fn open_backend(spec: &OutputSpec) -> Result<Backend, String> {
    #[cfg(target_os = "linux")]
    {
        if let Some(lib) = direct::AlsaLib::load() {
            match direct::DirectPcm::open(lib, spec) {
                Ok(pcm) => return Ok(Backend::Direct(pcm)),
                Err(err) => {
                    eprintln!("[vban-receiver] direct libasound open failed ({err}), trying aplay");
                }
            }
        }
    }
    aplay::AplayProc::spawn(spec).map(Backend::Aplay)
}

#[cfg(target_os = "linux")]
mod direct {
    use super::{aplay_period_us, OutputSpec};
    use libc::{c_char, c_int, c_long, c_uint, c_ulong, c_void};
    use std::{
        ffi::{CStr, CString},
        ptr,
        sync::OnceLock,
    };

    const SND_PCM_STREAM_PLAYBACK: c_int = 0;
    const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;
    const SND_PCM_FORMAT_S16_LE: c_int = 2;

    #[derive(Clone, Copy)]
    pub struct AlsaLib {
        pcm_open: unsafe extern "C" fn(*mut *mut c_void, *const c_char, c_int, c_int) -> c_int,
        pcm_close: unsafe extern "C" fn(*mut c_void) -> c_int,
        pcm_drop: unsafe extern "C" fn(*mut c_void) -> c_int,
        pcm_prepare: unsafe extern "C" fn(*mut c_void) -> c_int,
        pcm_writei: unsafe extern "C" fn(*mut c_void, *const c_void, c_ulong) -> c_long,
        pcm_recover: unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int,
        hw_malloc: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
        hw_free: unsafe extern "C" fn(*mut c_void),
        hw_any: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
        hw_set_access: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int,
        hw_set_format: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int,
        hw_set_channels: unsafe extern "C" fn(*mut c_void, *mut c_void, c_uint) -> c_int,
        hw_set_rate_near:
            unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_uint, *mut c_int) -> c_int,
        hw_set_buffer_time_near:
            unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_uint, *mut c_int) -> c_int,
        hw_set_period_time_near:
            unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_uint, *mut c_int) -> c_int,
        hw_params: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
        sw_malloc: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
        sw_free: unsafe extern "C" fn(*mut c_void),
        sw_current: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
        sw_set_start_threshold: unsafe extern "C" fn(*mut c_void, *mut c_void, c_ulong) -> c_int,
        sw_set_avail_min: unsafe extern "C" fn(*mut c_void, *mut c_void, c_ulong) -> c_int,
        sw_params: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
        strerror: unsafe extern "C" fn(c_int) -> *const c_char,
    }

    static ALSA_LIB: OnceLock<Option<AlsaLib>> = OnceLock::new();

    unsafe fn sym<T: Copy>(handle: *mut c_void, name: &[u8]) -> Option<T> {
        let ptr = libc::dlsym(handle, name.as_ptr() as *const c_char);
        if ptr.is_null() {
            return None;
        }
        Some(std::mem::transmute_copy(&ptr))
    }

    impl AlsaLib {
        pub fn load() -> Option<Self> {
            *ALSA_LIB.get_or_init(|| unsafe {
                let candidates = [
                    b"/usr/lib/libasound.so.2\0".as_slice(),
                    b"libasound.so.2\0".as_slice(),
                ];
                let mut handle = ptr::null_mut();
                for path in candidates {
                    handle = libc::dlopen(
                        path.as_ptr() as *const c_char,
                        libc::RTLD_LAZY | libc::RTLD_LOCAL,
                    );
                    if !handle.is_null() {
                        break;
                    }
                }
                if handle.is_null() {
                    return None;
                }
                Some(AlsaLib {
                    pcm_open: sym(handle, b"snd_pcm_open\0")?,
                    pcm_close: sym(handle, b"snd_pcm_close\0")?,
                    pcm_drop: sym(handle, b"snd_pcm_drop\0")?,
                    pcm_prepare: sym(handle, b"snd_pcm_prepare\0")?,
                    pcm_writei: sym(handle, b"snd_pcm_writei\0")?,
                    pcm_recover: sym(handle, b"snd_pcm_recover\0")?,
                    hw_malloc: sym(handle, b"snd_pcm_hw_params_malloc\0")?,
                    hw_free: sym(handle, b"snd_pcm_hw_params_free\0")?,
                    hw_any: sym(handle, b"snd_pcm_hw_params_any\0")?,
                    hw_set_access: sym(handle, b"snd_pcm_hw_params_set_access\0")?,
                    hw_set_format: sym(handle, b"snd_pcm_hw_params_set_format\0")?,
                    hw_set_channels: sym(handle, b"snd_pcm_hw_params_set_channels\0")?,
                    hw_set_rate_near: sym(handle, b"snd_pcm_hw_params_set_rate_near\0")?,
                    hw_set_buffer_time_near: sym(
                        handle,
                        b"snd_pcm_hw_params_set_buffer_time_near\0",
                    )?,
                    hw_set_period_time_near: sym(
                        handle,
                        b"snd_pcm_hw_params_set_period_time_near\0",
                    )?,
                    hw_params: sym(handle, b"snd_pcm_hw_params\0")?,
                    sw_malloc: sym(handle, b"snd_pcm_sw_params_malloc\0")?,
                    sw_free: sym(handle, b"snd_pcm_sw_params_free\0")?,
                    sw_current: sym(handle, b"snd_pcm_sw_params_current\0")?,
                    sw_set_start_threshold: sym(
                        handle,
                        b"snd_pcm_sw_params_set_start_threshold\0",
                    )?,
                    sw_set_avail_min: sym(handle, b"snd_pcm_sw_params_set_avail_min\0")?,
                    sw_params: sym(handle, b"snd_pcm_sw_params\0")?,
                    strerror: sym(handle, b"snd_strerror\0")?,
                })
            })
        }

        fn err_str(&self, code: c_int) -> String {
            unsafe {
                let p = (self.strerror)(code);
                if p.is_null() {
                    format!("ALSA error {code}")
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            }
        }
    }

    pub struct DirectPcm {
        lib: AlsaLib,
        handle: *mut c_void,
        frame_bytes: usize,
    }

    unsafe impl Send for DirectPcm {}

    impl DirectPcm {
        pub fn open(lib: AlsaLib, spec: &OutputSpec) -> Result<Self, String> {
            let dev_c = CString::new(spec.device.as_str()).map_err(|_| "invalid ALSA device")?;
            let mut handle: *mut c_void = ptr::null_mut();
            let rc = unsafe { (lib.pcm_open)(&mut handle, dev_c.as_ptr(), SND_PCM_STREAM_PLAYBACK, 0) };
            if rc < 0 || handle.is_null() {
                return Err(format!("snd_pcm_open({}): {}", spec.device, lib.err_str(rc)));
            }

            let pcm = Self {
                lib,
                handle,
                frame_bytes: (spec.channels as usize) * 2,
            };

            let mut hw: *mut c_void = ptr::null_mut();
            let mut sw: *mut c_void = ptr::null_mut();
            let setup = (|| -> Result<(u32, u32, u32), String> {
                let check = |rc: c_int, step: &str| -> Result<(), String> {
                    if rc < 0 {
                        Err(format!("{step}: {}", lib.err_str(rc)))
                    } else {
                        Ok(())
                    }
                };
                unsafe {
                    check((lib.hw_malloc)(&mut hw), "hw_malloc")?;
                    check((lib.hw_any)(pcm.handle, hw), "hw_any")?;
                    check(
                        (lib.hw_set_access)(pcm.handle, hw, SND_PCM_ACCESS_RW_INTERLEAVED),
                        "hw_set_access",
                    )?;
                    check(
                        (lib.hw_set_format)(pcm.handle, hw, SND_PCM_FORMAT_S16_LE),
                        "hw_set_format",
                    )?;
                    check(
                        (lib.hw_set_channels)(pcm.handle, hw, spec.channels as c_uint),
                        "hw_set_channels",
                    )?;
                    let mut rate = spec.rate as c_uint;
                    let mut dir: c_int = 0;
                    check(
                        (lib.hw_set_rate_near)(pcm.handle, hw, &mut rate, &mut dir),
                        "hw_set_rate_near",
                    )?;
                    let mut buf_us = spec.buffer_us as c_uint;
                    dir = 0;
                    let _ = (lib.hw_set_buffer_time_near)(pcm.handle, hw, &mut buf_us, &mut dir);
                    let mut per_us = aplay_period_us(buf_us) as c_uint;
                    dir = 0;
                    let _ = (lib.hw_set_period_time_near)(pcm.handle, hw, &mut per_us, &mut dir);
                    check((lib.hw_params)(pcm.handle, hw), "hw_params")?;

                    check((lib.sw_malloc)(&mut sw), "sw_malloc")?;
                    check((lib.sw_current)(pcm.handle, sw), "sw_current")?;
                    // Start immediately on the first written frame (zero start_threshold delay).
                    check((lib.sw_set_start_threshold)(pcm.handle, sw, 1), "sw_start_threshold")?;
                    let avail_min = ((rate as u64) * (per_us as u64) / 1_000_000).max(1) as c_ulong;
                    let _ = (lib.sw_set_avail_min)(pcm.handle, sw, avail_min);
                    check((lib.sw_params)(pcm.handle, sw), "sw_params")?;
                    check((lib.pcm_prepare)(pcm.handle), "pcm_prepare")?;
                    Ok((rate, buf_us, per_us))
                }
            })();

            unsafe {
                if !hw.is_null() {
                    (lib.hw_free)(hw);
                }
                if !sw.is_null() {
                    (lib.sw_free)(sw);
                }
            }

            let (actual_rate, actual_buf_us, actual_per_us) = setup?;
            eprintln!(
                "[vban-receiver] direct libasound opened '{}' ({}ch {}Hz, buf={}ms, per={}ms, start_threshold=1)",
                spec.device,
                spec.channels,
                actual_rate,
                actual_buf_us / 1000,
                actual_per_us / 1000,
            );
            Ok(pcm)
        }

        pub fn write_interleaved(&mut self, data: &[u8]) -> Result<(), String> {
            let total_frames = data.len() / self.frame_bytes;
            let mut offset_frames = 0usize;
            while offset_frames < total_frames {
                let ptr = unsafe { data.as_ptr().add(offset_frames * self.frame_bytes) as *const c_void };
                let rem = (total_frames - offset_frames) as c_ulong;
                let written = unsafe { (self.lib.pcm_writei)(self.handle, ptr, rem) };
                if written >= 0 {
                    offset_frames += written as usize;
                } else {
                    let recovered = unsafe { (self.lib.pcm_recover)(self.handle, written as c_int, 1) };
                    if recovered < 0 {
                        return Err(format!(
                            "snd_pcm_writei: {}",
                            self.lib.err_str(recovered)
                        ));
                    }
                }
            }
            Ok(())
        }
    }

    impl Drop for DirectPcm {
        fn drop(&mut self) {
            unsafe {
                let _ = (self.lib.pcm_drop)(self.handle);
                let _ = (self.lib.pcm_close)(self.handle);
            }
        }
    }
}

mod aplay {
    use super::{aplay_period_us, OutputSpec, APLAY_BIN};
    use std::{
        io::Write,
        process::{Child, ChildStdin, Command, Stdio},
        time::{Duration, Instant},
    };

    pub struct AplayProc {
        child: Child,
        stdin: Option<ChildStdin>,
    }

    impl AplayProc {
        pub fn spawn(spec: &OutputSpec) -> Result<Self, String> {
            let period_us = aplay_period_us(spec.buffer_us);
            // Android has no aplay: the core installs mini1-pcm (mono S16_LE).
            #[cfg(target_os = "android")]
            let mut cmd = {
                let mut cmd = Command::new("/data/opt/jarvisd/mini1-pcm");
                cmd.arg(spec.rate.to_string());
                cmd
            };
            #[cfg(not(target_os = "android"))]
            let mut cmd = Command::new(APLAY_BIN);
            #[cfg(not(target_os = "android"))]
            cmd.arg("-q")
                .arg("-f")
                .arg("S16_LE")
                .arg("-r")
                .arg(spec.rate.to_string())
                .arg("-c")
                .arg(spec.channels.to_string())
                .arg("-t")
                .arg("raw")
                .arg("-R")
                .arg("1")
                .arg(format!("--buffer-time={}", spec.buffer_us))
                .arg(format!("--period-time={period_us}"));
            #[cfg(not(target_os = "android"))]
            {
                if !spec.device.is_empty() && spec.device != "default" {
                    cmd.arg("-D").arg(&spec.device);
                }
                if spec.device == "mixer" {
                    cmd.arg("--disable-resample")
                        .arg("--disable-channels")
                        .arg("--disable-format");
                }
            }
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit());

            let mut child = cmd
                .spawn()
                .map_err(|e| format!("aplay spawn failed ({APLAY_BIN}): {e}"))?;
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| "aplay stdin unavailable".to_string())?;

            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                unsafe {
                    let _ = libc::fcntl(stdin.as_raw_fd(), libc::F_SETPIPE_SZ, 4096);
                }
            }

            eprintln!(
                "[vban-receiver] started {APLAY_BIN} (device: {}, {}ch {}Hz, buf={}ms, per={}ms, -R 1)",
                spec.device,
                spec.channels,
                spec.rate,
                spec.buffer_us / 1000,
                period_us / 1000,
            );
            Ok(Self {
                child,
                stdin: Some(stdin),
            })
        }

        pub fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
            #[cfg(target_os = "android")]
            let data = &super::to_mono(data);
            let stdin = self.stdin.as_mut().ok_or("aplay closed")?;
            stdin
                .write_all(data)
                .map_err(|e| format!("aplay write failed: {e}"))
        }
    }

    impl Drop for AplayProc {
        fn drop(&mut self) {
            self.stdin = None;
            #[cfg(target_os = "linux")]
            unsafe {
                // SIGINT lets aplay call snd_pcm_close() cleanly so dmix SHM (0x400/0x401) is not orphaned.
                let _ = libc::kill(self.child.id() as libc::pid_t, libc::SIGINT);
            }
            let deadline = Instant::now() + Duration::from_millis(250);
            loop {
                if self.child.try_wait().ok().flatten().is_some() {
                    return;
                }
                if Instant::now() >= deadline {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_to_quad_duplicates_channels_correctly() {
        let stereo: Vec<u8> = [100i16, -200, 300, -400]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let quad = stereo_to_quad_s16le(&stereo);
        let samples: Vec<i16> = quad
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(samples, vec![100, -200, 100, -200, 300, -400, 300, -400]);
    }

    #[test]
    fn to_mono_averages_channels() {
        let stereo: Vec<u8> = [100i16, 300, -200, -400]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let mono: Vec<u8> = [200i16, -300].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(to_mono(&stereo), mono);
    }

    #[test]
    fn aplay_buffer_and_period_bounds() {
        assert_eq!(aplay_buffer_us(5), 20_000);
        assert_eq!(aplay_buffer_us(60), 60_000);
        assert_eq!(aplay_buffer_us(500), 300_000);
        assert_eq!(aplay_period_us(20_000), 10_000);
        assert_eq!(aplay_period_us(40_000), 20_000);
        assert_eq!(aplay_period_us(60_000), 20_000);
    }
}
