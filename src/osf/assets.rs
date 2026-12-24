//! Files the built-in tracker needs and where they come from.
//!
//! * ONNX Runtime (`onnxruntime.dll` on Windows, `libonnxruntime.so` on Linux,
//!   `libonnxruntime.dylib` on macOS; MIT): next to the exe, `<data>/Tracker/`, or the
//!   copy inside a VTube Studio install; otherwise downloaded from Microsoft's GitHub
//!   release (a zip on Windows, a `.tgz` on Linux and macOS).
//! * OpenSeeFace models (BSD-2-Clause): `models/` next to the exe, `<data>/Tracker/models`,
//!   or VTube Studio's copy; otherwise downloaded from the OpenSeeFace repository.
//!
//! Both licences allow redistribution, so a release zip may simply ship these files.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};

use crate::i18n::tr;

use super::tracker::{landmark_model, DETECTION_MODEL, GAZE_MODEL};

const ORT_VERSION: &str = "1.17.3";
/// The OpenSeeFace repository pinned to a commit, and the same files on mirrors: GitHub's raw
/// host is blocked or unreachable on some networks.
const OSF_URLS: [&str; 3] = [
    "https://raw.githubusercontent.com/emilianavt/OpenSeeFace/50c09741897010faad721a218b2bbe14ecad6251/",
    "https://cdn.jsdelivr.net/gh/emilianavt/OpenSeeFace@50c09741897010faad721a218b2bbe14ecad6251/",
    "https://github.com/emilianavt/OpenSeeFace/raw/50c09741897010faad721a218b2bbe14ecad6251/",
];
/// SHA-256 of what we download: mirrors are only trusted for the exact same bytes.
const SHA256: [(&str, &str); 8] = [
    ("lm_model0_opt.onnx", "43c9c58f03701cc15b8423c49b78af348a6397334d348887e0fda59013275c29"),
    ("lm_model1_opt.onnx", "5bec42b298a24142cdb249a7256d65bc3fc0fbc673fa1752a64f4d7164719c9f"),
    ("lm_model2_opt.onnx", "16b33ba7d854a0643875ab3da3a620b4b650f2a7f032dd6f634f881cac108304"),
    ("lm_model3_opt.onnx", "5aa0ab2594acaf2e1d3916a8de592cffeb1f1a7a7f778cad2f37948bff6549d1"),
    ("lm_model4_opt.onnx", "2aae9c99a700f756e71781f114ebeac87cdf635f9275a71df80456388c29ceef"),
    (DETECTION_MODEL, "0e8e4806766d85ab067a52c7af0dcb59eb7f9dfe580b44f20a8e6ab712d89809"),
    (GAZE_MODEL, "1d49e9675cfda0cc26a2e7758af2105c50141753c6e538f0dbafcf651a03a6c0"),
    ("onnxruntime.dll", "55ea84749510ee412a3e41b5b41eefd4e2bb05d3f14e5cdb865ae8deb9d1d267"),
];

fn check_hash(name: &str, data: &[u8]) -> Result<()> {
    use sha2::{Digest, Sha256};
    let Some((_, want)) = SHA256.iter().find(|h| h.0 == name) else { return Ok(()) };
    let got: String = Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect();
    if got != *want {
        bail!("{name}: {}", tr("файл скачался с ошибкой или подменён (контрольная сумма не совпала)"));
    }
    Ok(())
}

/// Writes through a temporary file, so an interrupted write never leaves half a file under
/// the real name (it would look installed and never be downloaded again).
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".part");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, data).and_then(|_| {
        #[cfg(windows)]
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        std::fs::rename(&tmp, path)
    }).with_context(|| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot write {}", path.display())
    })
}

#[cfg(windows)]
pub const ORT_FILE: &str = "onnxruntime.dll";
#[cfg(target_os = "linux")]
pub const ORT_FILE: &str = "libonnxruntime.so";
#[cfg(target_os = "macos")]
pub const ORT_FILE: &str = "libonnxruntime.dylib";
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub const ORT_FILE: &str = "libonnxruntime.so";

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_default()
}

pub fn tracker_dir(data: &Path) -> PathBuf {
    data.join("Tracker")
}

/// `osf_exe`: the configured `facetracker.exe` (its folder holds VTube Studio's copies).
pub fn find_runtime(data: &Path, osf_exe: &Path) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RIGRS_ORT").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(p);
    }
    let mut dirs = vec![exe_dir(), exe_dir().join("OpenSeeFace"), tracker_dir(data)];
    if let Some(d) = osf_exe.parent() {
        dirs.push(d.to_path_buf());
    }
    dirs.into_iter().map(|d| d.join(ORT_FILE)).find(|p| p.is_file())
}

/// Official ONNX Runtime archive for this OS and CPU.
fn runtime_url() -> Result<String> {
    let v = ORT_VERSION;
    #[cfg(windows)]
    {
        if std::env::consts::ARCH != "x86_64" {
            bail!("ONNX Runtime {v} is not available for windows-{}", std::env::consts::ARCH);
        }
        Ok(format!("https://github.com/microsoft/onnxruntime/releases/download/v{v}/onnxruntime-win-x64-{v}.zip"))
    }
    #[cfg(target_os = "linux")]
    {
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "aarch64",
            other => bail!("ONNX Runtime {v} is not available for linux-{other}"),
        };
        Ok(format!("https://github.com/microsoft/onnxruntime/releases/download/v{v}/onnxruntime-linux-{arch}-{v}.tgz"))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(format!("https://github.com/microsoft/onnxruntime/releases/download/v{v}/onnxruntime-osx-universal2-{v}.tgz"))
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        bail!("automatic ONNX Runtime download is not supported on this platform")
    }
}

fn is_runtime_lib(name: &str) -> bool {
    #[cfg(windows)]
    {
        name.eq_ignore_ascii_case("onnxruntime.dll")
    }
    #[cfg(target_os = "linux")]
    {
        name == "libonnxruntime.so" || name.starts_with("libonnxruntime.so.")
    }
    #[cfg(target_os = "macos")]
    {
        name.starts_with("libonnxruntime") && name.ends_with(".dylib")
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

fn model_files(model_type: i32) -> [&'static str; 3] {
    [landmark_model(model_type), GAZE_MODEL, DETECTION_MODEL]
}

/// The smallest model is 568 KB; anything tiny is a broken download.
fn model_present(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_file() && m.len() >= 100_000).unwrap_or(false)
}

pub fn find_models(data: &Path, osf_exe: &Path, model_type: i32) -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(p) = std::env::var_os("RIGRS_OSF_MODELS") {
        dirs.push(PathBuf::from(p));
    }
    // Release zips are flat (the updater copies plain files), so the exe folder itself counts.
    dirs.extend([exe_dir(), exe_dir().join("models"), exe_dir().join("OpenSeeFace").join("models"), tracker_dir(data).join("models")]);
    if let Some(d) = osf_exe.parent() {
        dirs.push(d.join("models"));
    }
    dirs.into_iter().find(|d| model_files(model_type).iter().all(|f| model_present(&d.join(f))))
}

/// The quality level to run: the requested one, or the nearest level whose model is
/// installed (a release zip or an old download may hold only some of them).
pub fn find_models_any(data: &Path, osf_exe: &Path, model_type: i32) -> Option<(PathBuf, i32)> {
    let mut order = vec![model_type];
    for d in 1..=4 {
        order.extend([model_type - d, model_type + d]);
    }
    order.into_iter().filter(|m| (0..=4).contains(m) || *m == model_type).find_map(|m| find_models(data, osf_exe, m).map(|p| (p, m)))
}

pub fn ready(data: &Path, osf_exe: &Path, model_type: i32) -> bool {
    find_runtime(data, osf_exe).is_some() && find_models(data, osf_exe, model_type).is_some()
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Idle,
    /// What is being downloaded, bytes received, total (0 = unknown).
    Downloading(String, u64, u64),
    Done,
    Failed(String),
}

#[derive(Clone)]
pub struct Downloader {
    state: Arc<Mutex<State>>,
}

impl Default for Downloader {
    fn default() -> Self {
        Downloader { state: Arc::new(Mutex::new(State::Idle)) }
    }
}

fn get(agent: &ureq::Agent, url: &str, what: &str, st: &Arc<Mutex<State>>, limit: u64) -> Result<Vec<u8>> {
    let resp = agent.get(url).call().map_err(|e| anyhow!("{url}: {e}"))?;
    let total: u64 = resp.header("Content-Length").and_then(|s| s.parse().ok()).unwrap_or(0);
    let mut r = resp.into_reader().take(limit);
    let mut out = Vec::with_capacity(total as usize);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = r.read(&mut buf).context("download interrupted")?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        *st.lock().unwrap() = State::Downloading(what.to_string(), out.len() as u64, total);
    }
    if total > 0 && (out.len() as u64) < total {
        bail!("{what}: download incomplete");
    }
    Ok(out)
}

/// Tries the addresses in turn until one delivers a file that passes `accept`.
fn get_any<T>(agent: &ureq::Agent, urls: &[String], what: &str, st: &Arc<Mutex<State>>, limit: u64, accept: impl Fn(Vec<u8>) -> Result<T>) -> Result<T> {
    let mut errors = Vec::new();
    for url in urls {
        *st.lock().unwrap() = State::Downloading(what.to_string(), 0, 0);
        match get(agent, url, what, st, limit).and_then(&accept) {
            Ok(v) => return Ok(v),
            Err(e) => errors.push(format!("{e:#}")),
        }
    }
    bail!("{} {what}. {}\n{}", tr("Не удалось скачать"), tr("Проверьте интернет, VPN, антивирус и попробуйте ещё раз."), errors.join("\n"))
}

/// Takes the runtime library and its licence files out of the official release archive.
/// Windows ships a zip, Linux and macOS a tar.gz; both are detected by content.
pub fn extract_runtime(archive: &[u8], dir: &Path) -> Result<PathBuf> {
    if archive.starts_with(&[0x1f, 0x8b]) {
        extract_runtime_tgz(archive, dir)
    } else {
        extract_runtime_zip(archive, dir)
    }
}

fn extract_runtime_zip(zip_bytes: &[u8], dir: &Path) -> Result<PathBuf> {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).context("not a zip archive")?;
    std::fs::create_dir_all(dir)?;
    let mut found = None;
    for i in 0..z.len() {
        let mut f = z.by_index(i)?;
        let name = f.name().replace('\\', "/");
        let base = name.rsplit('/').next().unwrap_or("").to_string();
        let out = match base.as_str() {
            _ if is_runtime_lib(&base) && (name.contains("/lib/") || name == "runtimes/win-x64/native/onnxruntime.dll") => dir.join(ORT_FILE),
            "LICENSE" => dir.join("onnxruntime-LICENSE.txt"),
            "ThirdPartyNotices.txt" => dir.join("onnxruntime-ThirdPartyNotices.txt"),
            _ => continue,
        };
        let runtime = out == dir.join(ORT_FILE);
        let mut data = Vec::new();
        f.read_to_end(&mut data)?;
        check_hash(&base, &data)?;
        write_atomic(&out, &data)?;
        if runtime {
            found = Some(out);
        }
    }
    found.ok_or_else(|| anyhow!("{ORT_FILE} not found in the archive"))
}

fn extract_runtime_tgz(bytes: &[u8], dir: &Path) -> Result<PathBuf> {
    let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(std::io::Cursor::new(bytes)));
    std::fs::create_dir_all(dir)?;
    let mut found = None;
    for entry in ar.entries().context("not a tar.gz archive")? {
        let mut e = entry?;
        // The release archives also contain symlinks (libonnxruntime.so -> .so.1.17.3):
        // only the real file has data.
        if !e.header().entry_type().is_file() {
            continue;
        }
        let path = e.path()?.to_string_lossy().replace('\\', "/");
        let base = path.rsplit('/').next().unwrap_or("").to_string();
        let out = match base.as_str() {
            _ if is_runtime_lib(&base) && path.contains("/lib/") => dir.join(ORT_FILE),
            "LICENSE" => dir.join("onnxruntime-LICENSE.txt"),
            "ThirdPartyNotices.txt" => dir.join("onnxruntime-ThirdPartyNotices.txt"),
            _ => continue,
        };
        let runtime = out == dir.join(ORT_FILE);
        let mut data = Vec::new();
        e.read_to_end(&mut data)?;
        check_hash(&base, &data)?;
        write_atomic(&out, &data)?;
        if runtime {
            found = Some(out);
        }
    }
    found.ok_or_else(|| anyhow!("{ORT_FILE} not found in the archive"))
}

impl Downloader {
    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    pub fn busy(&self) -> bool {
        matches!(self.state(), State::Downloading(..))
    }

    pub fn take_done(&self) -> bool {
        let mut g = self.state.lock().unwrap();
        if *g == State::Done {
            *g = State::Idle;
            return true;
        }
        false
    }

    /// Downloads whatever is missing for `model_type` into `<data>/Tracker`.
    pub fn start(&self, data: &Path, osf_exe: &Path, model_type: i32) {
        if self.busy() {
            return;
        }
        *self.state.lock().unwrap() = State::Downloading(String::new(), 0, 0);
        let (st, data, osf_exe) = (self.state.clone(), data.to_path_buf(), osf_exe.to_path_buf());
        std::thread::spawn(move || {
            let r = (|| -> Result<()> {
                let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(15)).timeout_read(Duration::from_secs(60)).user_agent(concat!("rigrs/", env!("CARGO_PKG_VERSION"))).build();
                let dir = tracker_dir(&data);
                if find_models(&data, &osf_exe, model_type).is_none() {
                    let mdir = dir.join("models");
                    std::fs::create_dir_all(&mdir)?;
                    for f in model_files(model_type) {
                        if !model_present(&mdir.join(f)) {
                            let bytes = get_any(&agent, &OSF_URLS.map(|u| format!("{u}models/{f}")), f, &st, 64 << 20, |b| check_hash(f, &b).map(|_| b))?;
                            write_atomic(&mdir.join(f), &bytes)?;
                        }
                    }
                    if let Ok(lic) = get_any(&agent, &OSF_URLS.map(|u| format!("{u}LICENSE")), "LICENSE", &st, 1 << 20, Ok) {
                        let _ = std::fs::write(dir.join("OpenSeeFace-LICENSE.txt"), lic);
                    }
                }
                if find_runtime(&data, &osf_exe).is_none() {
                    let mut urls = vec![runtime_url()?];
                    if cfg!(windows) {
                        // The same dll in Microsoft's NuGet package.
                        urls.push(format!("https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/{ORT_VERSION}/microsoft.ml.onnxruntime.{ORT_VERSION}.nupkg"));
                    }
                    get_any(&agent, &urls, "ONNX Runtime", &st, 200 << 20, |archive| extract_runtime(&archive, &dir))?;
                }
                Ok(())
            })();
            *st.lock().unwrap() = match r {
                Ok(()) => State::Done,
                Err(e) => State::Failed(format!("{e:#}")),
            };
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(windows))]
    use std::io::Write;

    #[test]
    fn write_atomic_replaces_existing_file() {
        let path = std::env::temp_dir().join(format!("rigrs-write-atomic-{}", std::process::id()));
        std::fs::write(&path, b"old").unwrap();
        write_atomic(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        let _ = std::fs::remove_file(path);
    }

    #[cfg(not(windows))]
    fn runtime_member(dir: &str) -> String {
        #[cfg(windows)]
        {
            format!("{dir}/lib/onnxruntime.dll")
        }
        #[cfg(target_os = "linux")]
        {
            format!("{dir}/lib/libonnxruntime.so.1.17.3")
        }
        #[cfg(target_os = "macos")]
        {
            format!("{dir}/lib/libonnxruntime.1.17.3.dylib")
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            format!("{dir}/lib/libonnxruntime.so.1.17.3")
        }
    }

    #[cfg(not(windows))]
    fn files(dir: &str) -> Vec<(String, &'static [u8])> {
        vec![
            (runtime_member(dir), b"runtime"),
            (format!("{dir}/LICENSE"), b"lic"),
            (format!("{dir}/ThirdPartyNotices.txt"), b"third"),
            (format!("{dir}/README.md"), b"no"),
        ]
    }

    #[cfg(not(windows))]
    fn check_extracted(p: &Path, dir: &Path) {
        assert_eq!(std::fs::read(p).unwrap(), b"runtime");
        assert!(dir.join("onnxruntime-LICENSE.txt").is_file());
        assert!(dir.join("onnxruntime-ThirdPartyNotices.txt").is_file());
        assert!(!dir.join("README.md").exists());
    }

    #[cfg(not(windows))]
    #[test]
    fn extracts_runtime_zip() {
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default();
        for (n, d) in files("onnxruntime-test") {
            zw.start_file(n, o).unwrap();
            zw.write_all(d).unwrap();
        }
        let zip = zw.finish().unwrap().into_inner();
        let dir = std::env::temp_dir().join(format!("rigrs-ort-zip-{}", std::process::id()));
        let p = extract_runtime(&zip, &dir).unwrap();
        check_extracted(&p, &dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn extracts_runtime_tgz() {
        let mut tb = tar::Builder::new(Vec::new());
        for (n, d) in files("onnxruntime-test") {
            let mut h = tar::Header::new_gnu();
            h.set_size(d.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tb.append_data(&mut h, n, d).unwrap();
        }
        let tar = tb.into_inner().unwrap();
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&tar).unwrap();
        let tgz = enc.finish().unwrap();
        let dir = std::env::temp_dir().join(format!("rigrs-ort-tgz-{}", std::process::id()));
        let p = extract_runtime(&tgz, &dir).unwrap();
        check_extracted(&p, &dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every file from every address, as the app downloads them (network, ~300 MB):
    /// `cargo test real_tracker_download -- --ignored`
    #[test]
    #[ignore]
    fn real_tracker_download() {
        let base = std::env::temp_dir().join(format!("rigrs-trk-{}", std::process::id()));
        let d = Downloader::default();
        d.start(&base, Path::new(""), 3);
        while d.busy() {
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(d.state(), State::Done);
        assert!(ready(&base, Path::new(""), 3));
        let agent = ureq::agent();
        let st = Arc::new(Mutex::new(State::Idle));
        for u in OSF_URLS {
            for (f, _) in &SHA256[..7] {
                check_hash(f, &get(&agent, &format!("{u}models/{f}"), f, &st, 64 << 20).unwrap()).unwrap();
            }
        }
        if cfg!(windows) {
            let nupkg = format!("https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/{ORT_VERSION}/microsoft.ml.onnxruntime.{ORT_VERSION}.nupkg");
            extract_runtime(&get(&agent, &nupkg, "nupkg", &st, 200 << 20).unwrap(), &base.join("nuget")).unwrap();
        }
        // A dead first address falls through to the next one; all dead = a readable error.
        let urls = ["https://raw.githubusercontent.com/emilianavt/OpenSeeFace/master/no-such-file".to_string(), format!("{}LICENSE", OSF_URLS[1])];
        assert!(get_any(&agent, &urls, "LICENSE", &st, 1 << 20, Ok).is_ok());
        assert!(get_any(&agent, &urls[..1], "LICENSE", &st, 1 << 20, Ok).unwrap_err().to_string().contains("404"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_wrong_content() {
        assert!(check_hash("lm_model3_opt.onnx", b"<html>404</html>").is_err());
        assert!(check_hash("LICENSE", b"anything").is_ok());
    }

    /// `RIGRS_ORT_ZIP=onnxruntime-linux-x64-1.17.3.tgz cargo test extract_real_runtime -- --ignored`
    /// (a Windows release zip works too).
    #[test]
    #[ignore]
    fn extract_real_runtime() {
        let zip = std::fs::read(std::env::var("RIGRS_ORT_ZIP").unwrap()).unwrap();
        let dir = std::env::temp_dir().join(format!("rigrs-ort-{}", std::process::id()));
        let p = extract_runtime(&zip, &dir).unwrap();
        assert!(std::fs::metadata(&p).unwrap().len() > 5_000_000);
        assert!(dir.join("onnxruntime-LICENSE.txt").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Real download from GitHub (network): `cargo test real_download -- --ignored`.
    #[test]
    #[ignore]
    fn real_download() {
        let dir = std::env::temp_dir().join(format!("rigrs-tracker-real-{}", std::process::id()));
        let d = Downloader::default();
        d.start(&dir, Path::new(""), 3);
        let t0 = std::time::Instant::now();
        while d.busy() && t0.elapsed() < Duration::from_secs(300) {
            std::thread::sleep(Duration::from_millis(200));
        }
        match d.state() {
            State::Done => {}
            other => panic!("{other:?}"),
        }
        assert!(ready(&dir, Path::new(""), 3));
        let rt = crate::osf::ort::Runtime::load(&find_runtime(&dir, Path::new("")).unwrap()).unwrap();
        println!("onnxruntime {}", rt.version);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
