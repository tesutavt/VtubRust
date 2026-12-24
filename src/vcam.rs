//! App side of the Windows 11 virtual camera "rigrsCam": registers a session virtual camera
//! backed by the rigrs_vcam.dll media source and feeds it frames through shared memory.

use anyhow::{bail, Context, Result};

/// Must match vcam/src/lib.rs.
pub const CLSID_STR: &str = "{7A1F3C2E-5B4D-4E8A-9C61-2F0B8D3E4A17}";
pub const WIDTH: u32 = 1280;
pub const HEIGHT: u32 = 720;
const HEADER: usize = 32;
const MAGIC: u32 = u32::from_le_bytes(*b"RGVC");
const MAP_SIZE: usize = HEADER + (WIDTH * HEIGHT * 4) as usize;

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::core::{w, Interface, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Media::MediaFoundation::{
        IMFVirtualCamera, MFStartup, MFSTARTUP_FULL, MF_VERSION,
    };
    use windows::Win32::System::Memory::*;
    use windows::Win32::System::Registry::*;
    use windows::Win32::System::SystemInformation::GetTickCount64;

    pub fn installed() -> bool {
        let sub = HSTRING::from(format!(
            "Software\\Classes\\CLSID\\{CLSID_STR}\\InprocServer32"
        ));
        let mut key = HKEY::default();
        unsafe {
            let ok = RegOpenKeyExW(HKEY_LOCAL_MACHINE, &sub, 0, KEY_READ, &mut key).is_ok();
            if ok {
                let _ = RegCloseKey(key);
            }
            ok
        }
    }

    type CreateFn = unsafe extern "system" fn(
        i32,
        i32,
        i32,
        PCWSTR,
        PCWSTR,
        *const windows::core::GUID,
        u32,
        *mut *mut core::ffi::c_void,
    ) -> windows::core::HRESULT;

    pub struct Camera {
        cam: IMFVirtualCamera,
        _lib: libloading::Library,
    }

    impl Camera {
        pub fn start() -> Result<Camera> {
            if !installed() {
                bail!("камера rigrsCam не установлена — нажмите «Помощь с установкой»");
            }
            unsafe {
                MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup")?;
                let lib = libloading::Library::new("mfsensorgroup.dll")
                    .context("нужна Windows 11 (mfsensorgroup.dll не найден)")?;
                let create: CreateFn = *lib
                    .get(b"MFCreateVirtualCamera\0")
                    .context("нужна Windows 11 (нет MFCreateVirtualCamera)")?;
                let source = HSTRING::from(CLSID_STR);
                let mut raw = std::ptr::null_mut();
                // SoftwareCameraSource, Session lifetime, CurrentUser access.
                create(
                    0,
                    0,
                    0,
                    w!("rigrsCam"),
                    PCWSTR(source.as_ptr()),
                    std::ptr::null(),
                    0,
                    &mut raw,
                )
                .ok()
                .context("MFCreateVirtualCamera")?;
                let cam = IMFVirtualCamera::from_raw(raw);
                cam.Start(None).context("запуск виртуальной камеры")?;
                Ok(Camera { cam, _lib: lib })
            }
        }
    }

    impl Drop for Camera {
        fn drop(&mut self) {
            unsafe {
                let _ = self.cam.Stop();
                let _ = self.cam.Remove();
                let _ = self.cam.Shutdown();
            }
        }
    }

    /// Writes frames into the block the camera DLL created (exists while a client uses the camera).
    pub struct Writer {
        map: Option<(HANDLE, MEMORY_MAPPED_VIEW_ADDRESS)>,
        last_try: std::time::Instant,
        seq: u64,
        pub connected: bool,
    }

    impl Writer {
        pub fn new() -> Writer {
            Writer {
                map: None,
                last_try: std::time::Instant::now() - std::time::Duration::from_secs(5),
                seq: 0,
                connected: false,
            }
        }

        fn open(&mut self) {
            if self.map.is_some() || self.last_try.elapsed().as_secs_f32() < 1.0 {
                return;
            }
            self.last_try = std::time::Instant::now();
            unsafe {
                for name in [w!("Global\\rigrs_vcam_v1"), w!("Local\\rigrs_vcam_v1")] {
                    if let Ok(h) = OpenFileMappingW(FILE_MAP_WRITE.0, false, name) {
                        let v = MapViewOfFile(h, FILE_MAP_WRITE, 0, 0, MAP_SIZE);
                        if !v.Value.is_null() {
                            self.map = Some((h, v));
                            return;
                        }
                        let _ = CloseHandle(h);
                    }
                }
            }
        }

        /// `data`: rows of `stride` bytes, BGRA (or RGBA when `bgra` is false), straight alpha.
        pub fn write(&mut self, data: &[u8], stride: usize, bgra: bool) {
            self.open();
            let Some((_, v)) = &self.map else {
                self.connected = false;
                return;
            };
            self.connected = true;
            let dst = unsafe { std::slice::from_raw_parts_mut(v.Value as *mut u8, MAP_SIZE) };
            let row = (WIDTH * 4) as usize;
            for y in 0..HEIGHT as usize {
                let s = &data[y * stride..y * stride + row];
                let d = &mut dst[HEADER + y * row..HEADER + (y + 1) * row];
                if bgra {
                    d.copy_from_slice(s);
                } else {
                    for (o, i) in d.chunks_exact_mut(4).zip(s.chunks_exact(4)) {
                        o.copy_from_slice(&[i[2], i[1], i[0], i[3]]);
                    }
                }
            }
            self.seq += 1;
            dst[0..4].copy_from_slice(&MAGIC.to_le_bytes());
            dst[4..8].copy_from_slice(&WIDTH.to_le_bytes());
            dst[8..12].copy_from_slice(&HEIGHT.to_le_bytes());
            dst[16..24].copy_from_slice(&self.seq.to_le_bytes());
            dst[24..32].copy_from_slice(&unsafe { GetTickCount64() }.to_le_bytes());
        }
    }

    impl Drop for Writer {
        fn drop(&mut self) {
            if let Some((h, v)) = self.map.take() {
                unsafe {
                    let _ = UnmapViewOfFile(v);
                    let _ = CloseHandle(h);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use v4l::context;
    use v4l::format::{Colorspace, Quantization};
    use v4l::video::{Output, output::Parameters};
    use v4l::{Device, Format, FourCC};

    const CARD_LABEL: &str = "rigrsCam";

    #[derive(Clone, Copy, PartialEq)]
    enum Fmt {
        Yuyv,
        Bgr32,
        Rgb32,
    }

    impl Fmt {
        fn from_env() -> Fmt {
            match std::env::var("RIGRS_VCAM_FMT").as_deref() {
                Ok("bgra") => Fmt::Bgr32,
                Ok("rgba") => Fmt::Rgb32,
                _ => Fmt::Yuyv,
            }
        }
        fn fourcc(self) -> FourCC {
            match self {
                Fmt::Yuyv => FourCC::new(b"YUYV"),
                Fmt::Bgr32 => FourCC::new(b"BGR4"),
                Fmt::Rgb32 => FourCC::new(b"RGB4"),
            }
        }
        fn bpp(self) -> u32 {
            if self == Fmt::Yuyv {
                2
            } else {
                4
            }
        }
    }

    fn find_device() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("RIGRS_VCAM_DEV") {
            let p = PathBuf::from(p);
            if p.exists() {
                return Some(p);
            }
        }
        context::enum_devices()
            .into_iter()
            .find(|n| n.name().as_deref() == Some(CARD_LABEL))
            .map(|n| n.path().to_path_buf())
    }

    pub fn installed() -> bool {
        find_device().is_some()
    }

    pub struct Camera {
        _path: PathBuf,
    }

    impl Camera {
        pub fn start() -> Result<Camera> {
            let path = find_device().context(
                "rigrsCam camera not found — please install v4l2loopback (click the \"Help with installation\" button)",
            )?;
            Ok(Camera { _path: path })
        }
    }

    pub struct Writer {
        dev: Option<Device>,
        fmt: Fmt,
        frame: Vec<u8>,
        last_try: Instant,
        eagain: u32,
        pub connected: bool,
    }

    impl Writer {
        pub fn new() -> Writer {
            let fmt = Fmt::from_env();
            let frame = vec![0u8; (WIDTH * HEIGHT * fmt.bpp()) as usize];
            Writer {
                dev: None,
                fmt,
                frame,
                last_try: Instant::now() - Duration::from_secs(5),
                eagain: 0,
                connected: false,
            }
        }

        fn open(&mut self) {
            if self.dev.is_some() || self.last_try.elapsed() < Duration::from_secs(1) {
                return;
            }
            self.last_try = Instant::now();
            let Some(path) = find_device() else { return };
            // Device::with_path открывает с O_RDWR | O_NONBLOCK — то, что нужно.
            let dev = match Device::with_path(&path) {
                Ok(d) => d,
                Err(_) => return,
            };

            let mut want = Format::new(WIDTH, HEIGHT, self.fmt.fourcc());
            want.stride = WIDTH * self.fmt.bpp();
            want.size = self.frame.len() as u32;
            want.colorspace = if self.fmt == Fmt::Yuyv {
                Colorspace::SMPTE170M
            } else {
                Colorspace::SRGB
            };
            want.quantization = if self.fmt == Fmt::Yuyv {
                Quantization::LimitedRange
            } else {
                Quantization::FullRange
            };

            match dev.set_format(&want) {
                Ok(got)
                    if got.fourcc == want.fourcc
                        && got.width == WIDTH
                        && got.height == HEIGHT
                        && got.size == want.size =>
                {
                    let fps = std::env::var("RIGRS_VCAM_FPS")
                        .ok()
                        .and_then(|v| v.parse::<u32>().ok())
                        .filter(|&v| (1..=240).contains(&v))
                        .unwrap_or(60);
                    if let Err(e) = dev.set_params(&Parameters::with_fps(fps)) {
                        eprintln!("vcam: failed to set {fps} fps: {e}");
                    }
                    self.dev = Some(dev);
                    self.eagain = 0;
                }
                Ok(got) => eprintln!("vcam: the driver changed the format: {got}"),
                Err(e) => eprintln!("vcam: S_FMT {}: {e}", path.display()),
            }
        }

        fn close(&mut self) {
            self.dev = None;
            self.connected = false;
            self.eagain = 0;
        }

        pub fn write(&mut self, data: &[u8], stride: usize, bgra: bool) {
            self.open();
            let Some(dev) = &mut self.dev else {
                self.connected = false;
                return;
            };

            match self.fmt {
                Fmt::Yuyv => rgba_to_yuyv(data, stride, bgra, &mut self.frame),
                Fmt::Bgr32 | Fmt::Rgb32 => {
                    let want_bgra = self.fmt == Fmt::Bgr32;
                    let row = (WIDTH * 4) as usize;
                    for y in 0..HEIGHT as usize {
                        let s = &data[y * stride..y * stride + row];
                        let d = &mut self.frame[y * row..(y + 1) * row];
                        if bgra == want_bgra {
                            d.copy_from_slice(s);
                        } else {
                            for (o, i) in d.chunks_exact_mut(4).zip(s.chunks_exact(4)) {
                                o.copy_from_slice(&[i[2], i[1], i[0], i[3]]);
                            }
                        }
                    }
                }
            }

            match dev.write(&self.frame) {
                Ok(n) if n == self.frame.len() => {
                    self.eagain = 0;
                    self.connected = true;
                }
                Ok(_) => self.close(),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.eagain += 1;
                    if self.eagain > 60 {
                        self.connected = false;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => self.close(),
            }
        }
    }

    fn rgba_to_yuyv(data: &[u8], stride: usize, bgra: bool, dst: &mut [u8]) {
        let (w, h) = (WIDTH as usize, HEIGHT as usize);
        let (ri, bi) = if bgra { (2, 0) } else { (0, 2) };
        for y in 0..h {
            let s = &data[y * stride..y * stride + w * 4];
            let d = &mut dst[y * w * 2..(y + 1) * w * 2];
            for x in (0..w).step_by(2) {
                let p0 = &s[x * 4..];
                let p1 = &s[x * 4 + 4..];
                let (r0, g0, b0) = (p0[ri] as i32, p0[1] as i32, p0[bi] as i32);
                let (r1, g1, b1) = (p1[ri] as i32, p1[1] as i32, p1[bi] as i32);
                let y0 = (((66 * r0 + 129 * g0 + 25 * b0 + 128) >> 8) + 16).clamp(16, 235);
                let y1 = (((66 * r1 + 129 * g1 + 25 * b1 + 128) >> 8) + 16).clamp(16, 235);
                let (r, g, b) = ((r0 + r1) / 2, (g0 + g1) / 2, (b0 + b1) / 2);
                let u = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240);
                let v = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(16, 240);
                let o = x * 2;
                d[o] = y0 as u8;
                d[o + 1] = u as u8;
                d[o + 2] = y1 as u8;
                d[o + 3] = v as u8;
            }
        }
    }
}

#[cfg(all(not(windows), not(target_os = "linux")))]
mod imp {
    use super::*;
    pub fn installed() -> bool {
        false
    }
    pub struct Camera;
    impl Camera {
        pub fn start() -> Result<Camera> {
            bail!("только Windows 11")
        }
    }
    pub struct Writer {
        pub connected: bool,
    }
    impl Writer {
        pub fn new() -> Writer {
            Writer { connected: false }
        }
        pub fn write(&mut self, _: &[u8], _: usize, _: bool) {}
    }
}

pub use imp::{installed, Camera, Writer};

#[cfg(target_os = "linux")]
pub fn prepare_folder(dir: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    let install = "#!/bin/sh\nset -e\n\
[ \"$(id -u)\" = 0 ] || { echo \"Please run: sudo ./install.sh\"; exit 1; }\n\
found=0\n\
for name in /sys/class/video4linux/video*/name; do\n\
  [ -f \"$name\" ] && [ \"$(cat \"$name\" 2>/dev/null)\" = \"rigrsCam\" ] && found=1\n\
done\n\
if [ \"$found\" = 0 ]; then\n\
  if lsmod | grep -q '^v4l2loopback'; then\n\
    modprobe -r v4l2loopback || { echo \"v4l2loopback is busy; close programs using it and retry\"; exit 1; }\n\
  fi\n\
  modprobe v4l2loopback video_nr=10 card_label=\"rigrsCam\" exclusive_caps=1\n\
fi\n\
echo v4l2loopback > /etc/modules-load.d/rigrs-vcam.conf\n\
echo 'options v4l2loopback video_nr=10 card_label=\"rigrsCam\" exclusive_caps=1' > /etc/modprobe.d/rigrs-vcam.conf\n\
echo 'SUBSYSTEM==\"video4linux\", ATTR{name}==\"rigrsCam\", GROUP=\"video\", MODE=\"0660\", TAG+=\"uaccess\"' > /etc/udev/rules.d/99-rigrs-vcam.rules\n\
udevadm control --reload-rules\n\
udevadm trigger --subsystem-match=video4linux || true\n\
echo \"Done: rigrsCam = /dev/video10. Enable the virtual camera in rigrs settings.\"\n";
    let uninstall = "#!/bin/sh\n\
[ \"$(id -u)\" = 0 ] || { echo \"Please run: sudo ./uninstall.sh\"; exit 1; }\n\
rm -f /etc/modules-load.d/rigrs-vcam.conf /etc/modprobe.d/rigrs-vcam.conf /etc/udev/rules.d/99-rigrs-vcam.rules\n\
udevadm control --reload-rules\n\
modprobe -r v4l2loopback 2>/dev/null || true\n\
echo \"rigrsCam removed.\"\n";
    for (name, body) in [("install.sh", install), ("uninstall.sh", uninstall)] {
        let p = dir.join(name);
        std::fs::write(&p, body)?;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

#[cfg(windows)]
/// Prepares %APPDATA%\rigrs\vcam: the DLL plus install/uninstall scripts.
pub fn prepare_folder(dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let exe_dir = std::env::current_exe()?
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    let dll = exe_dir.join("rigrs_vcam.dll");
    if dll.is_file() {
        let _ = std::fs::copy(&dll, dir.join("rigrs_vcam.dll"));
    }
    let install = "@echo off\r\n\
net session >nul 2>&1\r\n\
if errorlevel 1 (\r\n\
  echo Please run this file as Administrator: right click - Run as administrator.\r\n\
  pause\r\n\
  exit /b 1\r\n\
)\r\n\
if not exist \"%ProgramData%\\rigrs\" mkdir \"%ProgramData%\\rigrs\"\r\n\
regsvr32 /u /s \"%ProgramData%\\rigrs\\rigrs_vcam.dll\" >nul 2>&1\r\n\
copy /Y \"%~dp0rigrs_vcam.dll\" \"%ProgramData%\\rigrs\\rigrs_vcam.dll\" >nul\r\n\
regsvr32 /s \"%ProgramData%\\rigrs\\rigrs_vcam.dll\"\r\n\
if errorlevel 1 (\r\n\
  echo Registration failed.\r\n\
  pause\r\n\
  exit /b 1\r\n\
)\r\n\
echo rigrsCam installed. Enable the virtual camera in rigrs settings.\r\n\
pause\r\n";
    let uninstall = "@echo off\r\n\
regsvr32 /u /s \"%ProgramData%\\rigrs\\rigrs_vcam.dll\"\r\n\
del /Q \"%ProgramData%\\rigrs\\rigrs_vcam.dll\" >nul 2>&1\r\n\
echo rigrsCam removed.\r\n\
pause\r\n";
    std::fs::write(dir.join("install.bat"), install)?;
    std::fs::write(dir.join("uninstall.bat"), uninstall)?;
    if !dll.is_file() {
        bail!(
            "rigrs_vcam.dll не найден рядом с rigrs.exe — соберите проект (cargo build --release)"
        );
    }
    Ok(())
}
