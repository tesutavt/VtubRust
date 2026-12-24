//! Webcam capture for the built-in tracker (Windows: Media Foundation source reader with
//! the built-in video processor, so MJPG / YUY2 / NV12 cameras all arrive as RGB32; Linux:
//! V4L2 with MJPG / YUYV / UYVY / NV12 / RGB conversion).

use anyhow::Result;

/// A camera mode: `index` is its position in the device's native type list.
#[derive(Clone, Debug)]
pub struct Mode {
    pub index: u32,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub format: String,
}

pub struct Frame {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
}

#[cfg(windows)]
mod imp {
    use super::*;
    use anyhow::{anyhow, Context};
    use windows::core::{GUID, PWSTR};
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

    const STREAM: u32 = 0xFFFF_FFFC; // MF_SOURCE_READER_FIRST_VIDEO_STREAM

    fn init() -> Result<()> {
        unsafe {
            // Already initialised with another model on this thread is fine.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup")?;
        }
        Ok(())
    }

    unsafe fn devices() -> Result<Vec<IMFActivate>> {
        let mut attr: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attr, 1)?;
        let attr = attr.ok_or_else(|| anyhow!("MFCreateAttributes"))?;
        attr.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFEnumDeviceSources(&attr, &mut list, &mut count)?;
        let mut out = Vec::new();
        if !list.is_null() {
            for i in 0..count as usize {
                if let Some(a) = (*list.add(i)).take() {
                    out.push(a);
                }
            }
            CoTaskMemFree(Some(list as *const _));
        }
        Ok(out)
    }

    unsafe fn name_of(a: &IMFActivate) -> String {
        let mut s = PWSTR::null();
        let mut len = 0u32;
        if a.GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut s, &mut len)
            .is_ok()
            && !s.is_null()
        {
            let name = s.to_string().unwrap_or_default();
            CoTaskMemFree(Some(s.0 as *const _));
            return name;
        }
        String::new()
    }

    pub fn list() -> Vec<(i32, String)> {
        if init().is_err() {
            return Vec::new();
        }
        unsafe {
            devices()
                .map(|d| {
                    d.iter()
                        .enumerate()
                        .map(|(i, a)| (i as i32, name_of(a)))
                        .collect()
                })
                .unwrap_or_default()
        }
    }

    fn fourcc(g: &GUID) -> String {
        if *g == MFVideoFormat_RGB32 {
            return "RGB32".into();
        }
        if *g == MFVideoFormat_RGB24 {
            return "RGB24".into();
        }
        let b = g.data1.to_le_bytes();
        if b.iter().all(|c| c.is_ascii_graphic()) {
            String::from_utf8_lossy(&b).into_owned()
        } else {
            format!("{:08X}", g.data1)
        }
    }

    unsafe fn reader_for(camera: i32) -> Result<IMFSourceReader> {
        let devs = devices()?;
        let dev = devs
            .get(camera.max(0) as usize)
            .ok_or_else(|| anyhow!("camera #{camera} not found ({} connected)", devs.len()))?;
        let source: IMFMediaSource = dev
            .ActivateObject()
            .context("cannot open the camera (busy in another app?)")?;
        let mut attr: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attr, 2)?;
        let attr = attr.ok_or_else(|| anyhow!("MFCreateAttributes"))?;
        attr.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        Ok(MFCreateSourceReaderFromMediaSource(&source, &attr)?)
    }

    unsafe fn modes_of(reader: &IMFSourceReader) -> Vec<Mode> {
        let mut out = Vec::new();
        for i in 0..512u32 {
            let Ok(t) = reader.GetNativeMediaType(STREAM, i) else {
                break;
            };
            let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let rate = t.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
            let (num, den) = ((rate >> 32) as f32, (rate & 0xFFFF_FFFF) as f32);
            let sub = t.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
            out.push(Mode {
                index: i,
                width: (size >> 32) as u32,
                height: (size & 0xFFFF_FFFF) as u32,
                fps: if den > 0.0 { num / den } else { 0.0 },
                format: fourcc(&sub),
            });
        }
        out
    }

    pub fn modes(camera: i32) -> Vec<Mode> {
        if init().is_err() {
            return Vec::new();
        }
        unsafe { reader_for(camera).map(|r| modes_of(&r)).unwrap_or_default() }
    }

    pub struct Camera {
        reader: IMFSourceReader,
        pub width: usize,
        pub height: usize,
        /// Rows arrive bottom-up.
        flip: bool,
    }

    // Used from the tracker thread only.
    unsafe impl Send for Camera {}

    impl Camera {
        /// Opens the camera in the native mode `mode` (or the closest to the wanted size / fps).
        pub fn open(
            camera: i32,
            mode: Option<u32>,
            width: u32,
            height: u32,
            fps: u32,
        ) -> Result<Camera> {
            init()?;
            unsafe {
                let reader = reader_for(camera)?;
                let modes = modes_of(&reader);
                let pick = mode
                    .and_then(|m| modes.iter().find(|x| x.index == m))
                    .or_else(|| {
                        modes.iter().min_by_key(|m| {
                            let d = (m.width as i64 - width as i64).abs()
                                + (m.height as i64 - height as i64).abs();
                            // Prefer modes that reach the wanted frame rate.
                            d * 4
                                + if m.fps + 0.5 >= fps as f32 { 0 } else { 2000 }
                                + (m.fps - fps as f32).abs() as i64
                        })
                    })
                    .cloned();
                if let Some(m) = &pick {
                    if let Ok(t) = reader.GetNativeMediaType(STREAM, m.index) {
                        let _ = reader.SetCurrentMediaType(STREAM, None, &t);
                    }
                }
                let out = MFCreateMediaType()?;
                out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
                reader
                    .SetCurrentMediaType(STREAM, None, &out)
                    .context("camera cannot deliver RGB frames")?;
                let cur = reader.GetCurrentMediaType(STREAM)?;
                let size = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
                let (w, h) = ((size >> 32) as usize, (size & 0xFFFF_FFFF) as usize);
                if w == 0 || h == 0 {
                    return Err(anyhow!("camera reported an empty frame size"));
                }
                // A negative default stride means bottom-up rows.
                let flip = cur
                    .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                    .map(|s| (s as i32) < 0)
                    .unwrap_or(false);
                Ok(Camera {
                    reader,
                    width: w,
                    height: h,
                    flip,
                })
            }
        }

        /// Blocks until the next frame (None on a stream gap).
        pub fn read(&mut self) -> Result<Option<Frame>> {
            unsafe {
                let (mut actual, mut flags, mut ts) = (0u32, 0u32, 0i64);
                let mut sample: Option<IMFSample> = None;
                self.reader
                    .ReadSample(
                        STREAM,
                        0,
                        Some(&mut actual),
                        Some(&mut flags),
                        Some(&mut ts),
                        Some(&mut sample),
                    )
                    .context("camera read failed (unplugged?)")?;
                // MF_SOURCE_READERF_ERROR = 1, ENDOFSTREAM = 2.
                if flags & 3 != 0 {
                    return Err(anyhow!("camera stream ended"));
                }
                let Some(sample) = sample else {
                    return Ok(None);
                };
                let buf = sample.ConvertToContiguousBuffer()?;
                let mut ptr = std::ptr::null_mut();
                let mut len = 0u32;
                buf.Lock(&mut ptr, None, Some(&mut len))?;
                let (w, h) = (self.width, self.height);
                let mut rgb = vec![0u8; w * h * 3];
                if (len as usize) >= w * h * 4 && !ptr.is_null() {
                    let src = std::slice::from_raw_parts(ptr, w * h * 4);
                    for y in 0..h {
                        let sy = if self.flip { h - 1 - y } else { y };
                        let (row, out) = (
                            &src[sy * w * 4..(sy + 1) * w * 4],
                            &mut rgb[y * w * 3..(y + 1) * w * 3],
                        );
                        for x in 0..w {
                            // BGRA → RGB.
                            out[x * 3] = row[x * 4 + 2];
                            out[x * 3 + 1] = row[x * 4 + 1];
                            out[x * 3 + 2] = row[x * 4];
                        }
                    }
                }
                let _ = buf.Unlock();
                Ok(Some(Frame { w, h, rgb }))
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use anyhow::{anyhow, bail, Context};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{sync_channel, Receiver};
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::Duration;

    use v4l::buffer::Type;
    use v4l::capability::Flags as CapFlags;
    use v4l::frameinterval::FrameIntervalEnum;
    use v4l::framesize::FrameSizeEnum;
    use v4l::io::traits::CaptureStream;
    use v4l::prelude::*; // Device, MmapStream
    use v4l::video::{capture::Parameters, Capture};
    use v4l::{Format, FourCC};

    fn supported(f: &FourCC) -> bool {
        matches!(
            &f.repr,
            b"MJPG" | b"YUYV" | b"UYVY" | b"NV12" | b"RGB3" | b"BGR3"
        )
    }

    fn capture_devices() -> Vec<(PathBuf, String)> {
        let mut v: Vec<(usize, PathBuf, String)> = Vec::new();
        for node in v4l::context::enum_devices() {
            let Ok(dev) = Device::with_path(node.path()) else {
                continue;
            };
            let Ok(caps) = dev.query_caps() else { continue };
            if !caps.capabilities.contains(CapFlags::VIDEO_CAPTURE) {
                continue;
            }
            if caps.driver.to_lowercase().contains("loopback") {
                continue;
            }
            // metadata-нода может репортить VIDEO_CAPTURE, но форматов у неё нет
            if dev.enum_formats().map(|f| f.is_empty()).unwrap_or(true) {
                continue;
            }
            v.push((node.index(), node.path().to_path_buf(), caps.card));
        }
        v.sort_by_key(|(i, _, _)| *i);
        v.into_iter().map(|(_, p, n)| (p, n)).collect()
    }

    pub fn list() -> Vec<(i32, String)> {
        capture_devices()
            .iter()
            .enumerate()
            .map(|(i, (_, name))| (i as i32, name.clone()))
            .collect()
    }

    #[derive(Clone)]
    struct NativeMode {
        fourcc: FourCC,
        width: u32,
        height: u32,
        fps: f32,
    }

    fn native_modes(dev: &Device) -> Vec<NativeMode> {
        let mut out = Vec::new();
        let Ok(formats) = dev.enum_formats() else {
            return out;
        };
        for f in formats {
            if !supported(&f.fourcc) {
                continue;
            }
            let Ok(sizes) = dev.enum_framesizes(f.fourcc) else {
                continue;
            };
            for sz in sizes {
                let dims: Vec<(u32, u32)> = match sz.size {
                    FrameSizeEnum::Discrete(d) => vec![(d.width, d.height)],
                    FrameSizeEnum::Stepwise(s) => {
                        let mut v = Vec::new();
                        for (w, h) in [(640, 480), (800, 600), (1280, 720), (1920, 1080)] {
                            if w >= s.min_width
                                && w <= s.max_width
                                && h >= s.min_height
                                && h <= s.max_height
                            {
                                v.push((w, h));
                            }
                        }
                        v.push((s.min_width, s.min_height));
                        v.push((s.max_width, s.max_height));
                        v.sort();
                        v.dedup();
                        v
                    }
                };
                for (w, h) in dims {
                    let mut fpss: Vec<f32> = Vec::new();
                    if let Ok(intervals) = dev.enum_frameintervals(f.fourcc, w, h) {
                        for iv in intervals {
                            match iv.interval {
                                FrameIntervalEnum::Discrete(fr) => {
                                    if fr.numerator > 0 {
                                        fpss.push(fr.denominator as f32 / fr.numerator as f32);
                                    }
                                }
                                FrameIntervalEnum::Stepwise(st) => {
                                    if st.min.numerator > 0 {
                                        fpss.push(
                                            st.min.denominator as f32 / st.min.numerator as f32,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    if fpss.is_empty() {
                        fpss.push(30.0);
                    }
                    fpss.sort_by(|a, b| b.partial_cmp(a).unwrap());
                    fpss.dedup();
                    for fps in fpss {
                        out.push(NativeMode {
                            fourcc: f.fourcc,
                            width: w,
                            height: h,
                            fps,
                        });
                        if out.len() >= 512 {
                            return out;
                        }
                    }
                }
            }
        }
        out
    }

    pub fn modes(camera: i32) -> Vec<Mode> {
        let devs = capture_devices();
        let Some((path, _)) = devs.get(camera.max(0) as usize) else {
            return Vec::new();
        };
        let Ok(dev) = Device::with_path(path) else {
            return Vec::new();
        };
        native_modes(&dev)
            .iter()
            .enumerate()
            .map(|(i, m)| Mode {
                index: i as u32,
                width: m.width,
                height: m.height,
                fps: m.fps,
                format: m.fourcc.str().unwrap_or("?").to_string(),
            })
            .collect()
    }

    pub struct Camera {
        pub width: usize,
        pub height: usize,
        rx: Option<Receiver<Result<Frame>>>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Camera {
        pub fn open(
            camera: i32,
            mode: Option<u32>,
            width: u32,
            height: u32,
            fps: u32,
        ) -> Result<Camera> {
            let devs = capture_devices();
            let (path, _) = devs
                .get(camera.max(0) as usize)
                .ok_or_else(|| anyhow!("camera #{camera} not found ({} connected)", devs.len()))?;
            let dev = Device::with_path(path).with_context(|| {
                format!("cannot open {} (busy in another app?)", path.display())
            })?;

            let modes = native_modes(&dev);
            if modes.is_empty() {
                bail!("camera exposes no usable modes");
            }
            let pick = mode
                .and_then(|m| modes.get(m as usize).cloned())
                .unwrap_or_else(|| {
                    modes
                        .iter()
                        .min_by_key(|m| {
                            let d = (m.width as i64 - width as i64).abs()
                                + (m.height as i64 - height as i64).abs();
                            d * 4
                                + if m.fps + 0.5 >= fps as f32 { 0 } else { 2000 }
                                + (m.fps - fps as f32).abs() as i64
                        })
                        .cloned()
                        .unwrap()
                });

            let fmt = dev
                .set_format(&Format::new(pick.width, pick.height, pick.fourcc))
                .context("cannot set camera format")?;
            let selected_fps = pick.fps.round().clamp(1.0, 240.0) as u32;
            dev.set_params(&Parameters::with_fps(selected_fps))
                .with_context(|| format!("cannot set camera FPS to {selected_fps}"))?;
            let (w, h) = (fmt.width as usize, fmt.height as usize);
            if w == 0 || h == 0 {
                bail!("camera reported an empty frame size");
            }
            let fourcc = fmt.fourcc;
            let tight = match &fourcc.repr {
                b"RGB3" | b"BGR3" => w * 3,
                b"NV12" => w,
                _ => w * 2, // YUYV / UYVY
            };
            let stride = if fmt.stride > 0 {
                fmt.stride as usize
            } else {
                tight
            };

            let (tx, rx) = sync_channel::<Result<Frame>>(2);
            let stop = Arc::new(AtomicBool::new(false));
            let stop2 = stop.clone();

            let thread = std::thread::Builder::new()
                .name("camera-v4l".into())
                .spawn(move || {
                    let mut stream = match MmapStream::with_buffers(&dev, Type::VideoCapture, 4) {
                        Ok(s) => s,
                        Err(e) => {
                            let _ = tx.send(Err(anyhow!("REQBUFS/STREAMON failed: {e}")));
                            return;
                        }
                    };
                    // Чтобы поток не висел вечно в DQBUF при отключении камеры / закрытии.
                    stream.set_timeout(Duration::from_millis(500));

                    // Some cameras (especially cheap USB webcams) return one uninitialised
                    // buffer right after STREAMON. Skip undecodable frames, but report an
                    // error if the stream never recovers.
                    let mut bad = 0u32;
                    while !stop2.load(Ordering::Relaxed) {
                        match stream.next() {
                            Ok((data, meta)) => {
                                // The mapped buffer is larger than the frame. For MJPEG the
                                // driver reports the exact size, so decode only that part.
                                let used = meta.bytesused as usize;
                                let data = if &fourcc.repr == b"MJPG" && used > 0 && used <= data.len()
                                {
                                    &data[..used]
                                } else {
                                    data
                                };
                                match convert(data, w, h, stride, fourcc) {
                                    Ok(frame) => {
                                        bad = 0;
                                        if tx.send(Ok(frame)).is_err() {
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        bad += 1;
                                        if bad >= 30 {
                                            let _ = tx.send(Err(e.context(
                                                "camera produced no decodable frames",
                                            )));
                                            break;
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                if stop2.load(Ordering::Relaxed) {
                                    break;
                                }
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                                ) {
                                    continue; // timeout poll — just keep waiting
                                }
                                let _ =
                                    tx.send(Err(anyhow!("camera read failed (unplugged?): {e}")));
                                break;
                            }
                        }
                    }
                })?;

            Ok(Camera {
                width: w,
                height: h,
                rx: Some(rx),
                stop,
                thread: Some(thread),
            })
        }

        pub fn read(&mut self) -> Result<Option<Frame>> {
            let Some(rx) = self.rx.as_ref() else {
                return Err(anyhow!("camera stream ended"));
            };
            match rx.recv() {
                Ok(Ok(f)) => Ok(Some(f)),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(anyhow!("camera stream ended")),
            }
        }
    }

    impl Drop for Camera {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            // Drop the receiver first: the capture thread may be blocked sending
            // into the full channel, and joining it before this point would hang.
            self.rx.take();
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    #[inline]
    fn yuv2rgb(yy: i32, u: i32, v: i32) -> [u8; 3] {
        // BT.601 limited range
        let c = yy - 16;
        let d = u - 128;
        let e = v - 128;
        [
            ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8,
            ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8,
            ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8,
        ]
    }

    fn packed_yuv(data: &[u8], w: usize, h: usize, stride: usize, uyvy: bool) -> Vec<u8> {
        let mut rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            let row = &data[y * stride..y * stride + w * 2];
            let out = &mut rgb[y * w * 3..(y + 1) * w * 3];
            for x in (0..w).step_by(2) {
                let i = x * 2;
                let (y0, u, y1, v) = if uyvy {
                    (
                        row[i + 1] as i32,
                        row[i] as i32,
                        row[i + 3] as i32,
                        row[i + 2] as i32,
                    )
                } else {
                    (
                        row[i] as i32,
                        row[i + 1] as i32,
                        row[i + 2] as i32,
                        row[i + 3] as i32,
                    )
                };
                out[x * 3..x * 3 + 3].copy_from_slice(&yuv2rgb(y0, u, v));
                out[(x + 1) * 3..(x + 1) * 3 + 3].copy_from_slice(&yuv2rgb(y1, u, v));
            }
        }
        rgb
    }

    fn nv12(data: &[u8], w: usize, h: usize, stride: usize) -> Vec<u8> {
        let mut rgb = vec![0u8; w * h * 3];
        let uv_off = stride * h;
        for y in 0..h {
            let yrow = &data[y * stride..y * stride + w];
            let uvrow = &data[uv_off + (y / 2) * stride..uv_off + (y / 2) * stride + w];
            let out = &mut rgb[y * w * 3..(y + 1) * w * 3];
            for x in 0..w {
                let ui = (x / 2) * 2;
                out[x * 3..x * 3 + 3].copy_from_slice(&yuv2rgb(
                    yrow[x] as i32,
                    uvrow[ui] as i32,
                    uvrow[ui + 1] as i32,
                ));
            }
        }
        rgb
    }

    fn rgb_copy(data: &[u8], w: usize, h: usize, stride: usize, bgr: bool) -> Vec<u8> {
        let mut rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            let row = &data[y * stride..y * stride + w * 3];
            let out = &mut rgb[y * w * 3..(y + 1) * w * 3];
            if bgr {
                for x in 0..w {
                    out[x * 3] = row[x * 3 + 2];
                    out[x * 3 + 1] = row[x * 3 + 1];
                    out[x * 3 + 2] = row[x * 3];
                }
            } else {
                out.copy_from_slice(row);
            }
        }
        rgb
    }

    fn convert(data: &[u8], w: usize, h: usize, stride: usize, fourcc: FourCC) -> Result<Frame> {
        let rgb = match &fourcc.repr {
            b"MJPG" => {
                let img = image::load_from_memory_with_format(data, image::ImageFormat::Jpeg)
                    .context("MJPEG decode")?
                    .to_rgb8();
                let img = if img.width() as usize != w || img.height() as usize != h {
                    image::imageops::resize(
                        &img,
                        w as u32,
                        h as u32,
                        image::imageops::FilterType::Triangle,
                    )
                } else {
                    img
                };
                img.into_raw()
            }
            b"YUYV" => packed_yuv(data, w, h, stride, false),
            b"UYVY" => packed_yuv(data, w, h, stride, true),
            b"NV12" => nv12(data, w, h, stride),
            b"RGB3" => rgb_copy(data, w, h, stride, false),
            b"BGR3" => rgb_copy(data, w, h, stride, true),
            _ => bail!(
                "unsupported camera pixel format '{}'",
                fourcc.str().unwrap_or("?")
            ),
        };
        Ok(Frame { w, h, rgb })
    }
}

#[cfg(all(not(windows), not(target_os = "linux")))]
mod imp {
    use super::*;

    pub fn list() -> Vec<(i32, String)> {
        Vec::new()
    }

    pub fn modes(_camera: i32) -> Vec<Mode> {
        Vec::new()
    }

    /// No native capture off Windows yet: `RIGRS_CAMERA_IMAGE` (a photo) stands in for the
    /// camera, which is what the Linux tests and demos use.
    pub struct Camera {
        pub width: usize,
        pub height: usize,
        rgb: Vec<u8>,
        n: u32,
    }

    impl Camera {
        pub fn open(
            _camera: i32,
            _mode: Option<u32>,
            _width: u32,
            _height: u32,
            _fps: u32,
        ) -> Result<Camera> {
            let path = std::env::var("RIGRS_CAMERA_IMAGE")
                .map_err(|_| anyhow::anyhow!("camera capture is only implemented on Windows"))?;
            let img = image::open(path)?.to_rgb8();
            Ok(Camera {
                width: img.width() as usize,
                height: img.height() as usize,
                rgb: img.into_raw(),
                n: 0,
            })
        }

        pub fn read(&mut self) -> Result<Option<Frame>> {
            std::thread::sleep(std::time::Duration::from_millis(33));
            // Sway the picture a little so the tracker output moves.
            self.n += 1;
            let (w, h) = (self.width, self.height);
            let dx = ((self.n as f32 * 0.15).sin() * 12.0) as i64;
            let mut rgb = vec![0u8; w * h * 3];
            for y in 0..h {
                for x in 0..w {
                    let sx = x as i64 + dx;
                    if sx >= 0 && (sx as usize) < w {
                        let (s, d) = ((y * w + sx as usize) * 3, (y * w + x) * 3);
                        rgb[d..d + 3].copy_from_slice(&self.rgb[s..s + 3]);
                    }
                }
            }
            Ok(Some(Frame { w, h, rgb }))
        }
    }
}

pub use imp::{list, modes, Camera};

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Hardware smoke test: `cargo test lists_and_reads_camera -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn lists_and_reads_camera() {
        let cams = list();
        println!("cameras: {cams:?}");
        if cams.is_empty() {
            return;
        }
        let mut cam = Camera::open(0, None, 640, 360, 30).unwrap();
        let mut got = 0;
        for _ in 0..30 {
            if let Some(f) = cam.read().unwrap() {
                assert_eq!(f.rgb.len(), f.w * f.h * 3);
                got += 1;
                if got == 5 {
                    println!("frame {}x{}, {} bytes", f.w, f.h, f.rgb.len());
                    return;
                }
            }
        }
        panic!("camera produced only {got} frames");
    }
}
