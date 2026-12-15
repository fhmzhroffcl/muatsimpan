//! Engine layer — port of Sources/Musim/Engine/YtDlp.swift.
//! Locates the bundled yt-dlp/ffmpeg/deno binaries, builds yt-dlp argument
//! lists, probes media metadata, and (fallback) installs yt-dlp.exe.

use crate::settings::AppSettings;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::process::Command;

const YTDLP_ASSET: &str = "yt-dlp.exe";

/// Resolved paths for the bundled command-line tools.
#[derive(Clone)]
pub struct Engine {
    /// %APPDATA%\Musim — writable support directory.
    pub support_dir: PathBuf,
    /// Directory holding the bundled binaries (resource dir /binaries).
    pub binaries_dir: PathBuf,
    /// Serialises engine downloads so overlapping triggers (daily check, a
    /// self-heal from several failed downloads at once) share one download.
    update_lock: Arc<tokio::sync::Mutex<()>>,
}

impl Engine {
    pub fn new(support_dir: PathBuf, binaries_dir: PathBuf) -> Self {
        Engine {
            support_dir,
            binaries_dir,
            update_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn resolve(&self, name: &str) -> Option<String> {
        // The auto-updated copy in the support dir wins; the binary bundled in
        // the installer is the offline fallback.
        let candidates = [
            self.support_dir.join(name),
            self.binaries_dir.join(name),
        ];
        candidates
            .into_iter()
            .find(|p| p.exists())
            .map(|p| p.to_string_lossy().to_string())
    }

    pub fn binary_path(&self) -> Option<String> {
        self.resolve("yt-dlp.exe")
    }
    pub fn ffmpeg_path(&self) -> Option<String> {
        self.resolve("ffmpeg.exe")
    }
    pub fn ffprobe_path(&self) -> Option<String> {
        self.resolve("ffprobe.exe")
    }
    pub fn deno_path(&self) -> Option<String> {
        self.resolve("deno.exe")
    }

    /// `--js-runtimes deno:<path>` — lets yt-dlp solve YouTube's JS n-challenge.
    pub fn js_runtime_args(&self) -> Vec<String> {
        match self.deno_path() {
            Some(deno) => vec!["--js-runtimes".to_string(), format!("deno:{deno}")],
            None => vec![],
        }
    }

    /// Directory containing ffmpeg/ffprobe — passed to yt-dlp so post-processing
    /// (merging, thumbnail/metadata embedding) can find both tools.
    pub fn ffmpeg_dir(&self) -> Option<String> {
        self.ffmpeg_path()
            .and_then(|p| Path::new(&p).parent().map(|d| d.to_string_lossy().to_string()))
    }

    pub fn is_ready(&self) -> bool {
        self.binary_path().is_some()
    }

    /// Fallback install — download the official yt-dlp.exe into the support dir.
    pub async fn install_ytdlp(&self) -> Result<(), String> {
        self.download_shared().await
    }

    // MARK: - Engine auto-update

    /// Drop the auto-updated copy when the yt-dlp bundled with the app is newer
    /// (e.g. right after an app update while engine auto-update is off) — the
    /// managed copy always wins in `binary_path`, so a stale one would shadow
    /// the fresher bundled engine forever.
    pub async fn prune_stale_managed(&self) {
        let managed = self.support_dir.join(YTDLP_ASSET);
        let bundled = self.binaries_dir.join(YTDLP_ASSET);
        if !managed.exists() || !bundled.exists() {
            return;
        }
        let (Some(m), Some(b)) = (
            version_of(&managed.to_string_lossy()).await,
            version_of(&bundled.to_string_lossy()).await,
        ) else {
            return;
        };
        if version_newer(&b, &m) {
            let _ = std::fs::remove_file(&managed);
        }
    }

    /// Refresh yt-dlp.exe when the latest release tag has moved past the binary
    /// in use. Throttled to once per day via a marker file. Silent on any
    /// failure — the current binary stays in place. yt-dlp goes stale as sites
    /// rotate their streaming (a stale build starts returning HTTP 403 on video
    /// streams), so Musim keeps it fresh in the background.
    pub async fn update_ytdlp_if_needed(&self, force: bool) {
        let marker = self.support_dir.join(".ytdlp_check");
        if !force {
            if let Ok(age) = std::fs::metadata(&marker)
                .and_then(|m| m.modified())
                .and_then(|t| t.elapsed().map_err(std::io::Error::other))
            {
                if age.as_secs() < 86_400 {
                    return;
                }
            }
        }
        let Some(latest) = latest_tag().await else { return };
        std::fs::create_dir_all(&self.support_dir).ok();
        std::fs::write(&marker, latest.as_bytes()).ok();
        if let Some(current) = self.current_version().await {
            // Same tag, or already ahead (e.g. a nightly build) — nothing to do.
            if !version_newer(&latest, &current) {
                return;
            }
        }
        let _ = self.download_shared().await;
    }

    /// Force an immediate refresh — used to self-heal a failed download.
    pub async fn refresh_ytdlp(&self) -> bool {
        self.download_shared().await.is_ok()
    }

    /// `yt-dlp --version` of whichever binary `binary_path` currently resolves.
    async fn current_version(&self) -> Option<String> {
        version_of(&self.binary_path()?).await
    }

    /// One download at a time: when another refresh is already running, wait
    /// for it and reuse its result instead of fetching the engine twice.
    async fn download_shared(&self) -> Result<(), String> {
        match self.update_lock.try_lock() {
            Ok(_guard) => self.download_latest_ytdlp().await,
            Err(_) => {
                let _guard = self.update_lock.lock().await;
                if self.binary_path().is_some() {
                    Ok(())
                } else {
                    self.download_latest_ytdlp().await
                }
            }
        }
    }

    /// Download the latest yt-dlp.exe into the support dir, verify it against
    /// the release's published SHA-256 checksum, then swap it in.
    async fn download_latest_ytdlp(&self) -> Result<(), String> {
        let base = match latest_tag().await {
            Some(tag) => format!("https://github.com/yt-dlp/yt-dlp/releases/download/{tag}"),
            None => "https://github.com/yt-dlp/yt-dlp/releases/latest/download".to_string(),
        };
        let client = http_client();
        let fetch = |url: String| {
            let client = client.clone();
            async move {
                client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|_| "Simpanan alat media gagal (ralat HTTP)".to_string())?
                    .bytes()
                    .await
                    .map_err(|e| e.to_string())
            }
        };
        let sums = fetch(format!("{base}/SHA2-256SUMS")).await?;
        let expected = expected_sha256(&String::from_utf8_lossy(&sums), YTDLP_ASSET)
            .ok_or_else(|| "yt-dlp checksum missing".to_string())?;
        let bytes = fetch(format!("{base}/{YTDLP_ASSET}")).await?;
        if sha256_hex(&bytes) != expected {
            return Err("yt-dlp checksum mismatch".to_string());
        }

        std::fs::create_dir_all(&self.support_dir).map_err(|e| e.to_string())?;
        let dest = self.support_dir.join(YTDLP_ASSET);
        let tmp = self.support_dir.join("yt-dlp.exe.download");
        std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
        // Windows can't overwrite an .exe that is running (another download may
        // be using it), but it can rename it — move the old copy aside first.
        let old = self.support_dir.join("yt-dlp.exe.old");
        let _ = std::fs::remove_file(&old);
        if dest.exists() {
            let _ = std::fs::rename(&dest, &old);
        }
        if let Err(e) = std::fs::rename(&tmp, &dest) {
            // Put the previous engine back so downloads keep working.
            if old.exists() && !dest.exists() {
                let _ = std::fs::rename(&old, &dest);
            }
            let _ = std::fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        let _ = std::fs::remove_file(&old);
        Ok(())
    }
}

/// `--version` output of a specific yt-dlp binary.
async fn version_of(bin: &str) -> Option<String> {
    let out = command(bin).args(["--version"]).output().await.ok()?;
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!v.is_empty()).then_some(v)
}

/// yt-dlp versions are dotted dates ("2026.12.12", nightlies add a 4th part):
/// compare them numerically, part by part.
fn version_newer(a: &str, b: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> {
        v.trim()
            .split('.')
            .map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0))
            .collect()
    };
    parse(a) > parse(b)
}

/// Find `<hash>  <name>` in a SHA2-256SUMS file.
fn expected_sha256(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let mut parts = l.split_whitespace();
        let hash = parts.next()?;
        let file = parts.next()?.trim_start_matches('*');
        (file == name && hash.len() == 64).then(|| hash.to_ascii_lowercase())
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// reqwest client with a User-Agent — the GitHub API rejects requests without one.
fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("Musim")
        .build()
        .unwrap_or_default()
}

/// The latest yt-dlp release tag (e.g. "2026.08.19"), or None on any error.
async fn latest_tag() -> Option<String> {
    let resp = http_client()
        .get("https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    // Parse via serde_json (reqwest's `json` feature is not enabled in this build).
    let text = resp.text().await.ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    json.get("tag_name")?.as_str().map(String::from)
}

// MARK: - Media probe types

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbedFormat {
    pub id: String,
    pub height: Option<i64>,
    pub ext: String,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub filesize: Option<i64>,
    pub note: Option<String>,
    pub fps: Option<f64>,
}

impl ProbedFormat {
    pub fn is_video(&self) -> bool {
        self.vcodec.as_deref().unwrap_or("none") != "none"
    }
    #[allow(dead_code)]
    pub fn is_audio_only(&self) -> bool {
        !self.is_video() && self.acodec.as_deref().unwrap_or("none") != "none"
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaProbe {
    pub title: String,
    pub thumbnail: Option<String>,
    pub description: Option<String>,
    pub uploader: Option<String>,
    pub channel: Option<String>,
    pub duration: Option<f64>,
    pub view_count: Option<i64>,
    pub formats: Vec<ProbedFormat>,
    /// Distinct video heights, descending.
    pub heights: Vec<i64>,
}

pub fn height_label(h: i64) -> String {
    match h {
        _ if h >= 4320 => "8K".to_string(),
        _ if h >= 2160 => "4K".to_string(),
        _ if h >= 1440 => "2K".to_string(),
        _ => format!("{h}p"),
    }
}

/// With the bundled Deno runtime yt-dlp's own default YouTube clients are the
/// best choice, so leave them alone. Only when no JS runtime is available drop
/// the `web` client, which YouTube blocks without one.
pub fn youtube_safe_args(url: &str, engine: &Engine) -> Vec<String> {
    let u = url.to_lowercase();
    if (u.contains("youtube.com") || u.contains("youtu.be")) && engine.deno_path().is_none() {
        vec![
            "--extractor-args".to_string(),
            "youtube:player_client=default,-web".to_string(),
        ]
    } else {
        vec![]
    }
}

/// Turns raw yt-dlp stderr into a short, actionable message (bilingual).
pub fn friendly_error(stderr: &str, malay: bool) -> String {
    // Match on yt-dlp's ERROR lines when there are any: the full log also holds
    // normal progress such as "[Cookies] Extracting cookies…", which would
    // otherwise make every failure look like a login problem.
    let errors: Vec<&str> = stderr.lines().filter(|l| l.contains("ERROR")).collect();
    let lower = if errors.is_empty() { stderr.to_lowercase() } else { errors.join("\n").to_lowercase() };
    let has = |s: &str| lower.contains(s);
    if has("log in") || has("logged-in") || has("login required") || has("sign in") || has("private") || has("cookies") {
        return if malay {
            "Pautan ini perlukan log masuk. Hidupkan kuki pelayar dalam Tetapan, kemudian cuba lagi.".into()
        } else {
            "This post needs a login. Turn on browser cookies in Settings, then try again.".into()
        };
    }
    if has("removed by the uploader") || has("has been removed") {
        return if malay {
            "Video ini telah dibuang oleh pemuat naiknya — ia tiada lagi di sumber.".into()
        } else {
            "This video was removed by its uploader — it no longer exists at the source.".into()
        };
    }
    if has("members-only") || has("join this channel") || has("music premium") {
        return if malay {
            "Video ini untuk ahli/langganan sahaja, jadi ia tidak boleh disimpan.".into()
        } else {
            "This video is members-only / subscription-only, so it can’t be saved.".into()
        };
    }
    if has("not available") || has("removed") || has("unavailable") || has("410") || has("404") {
        return if malay {
            "Video ini tidak tersedia. Mungkin sudah dipadam, dikunci wilayah, atau ada sekatan umur.".into()
        } else {
            "This video is unavailable — it may be removed, region-locked, or age-restricted.".into()
        };
    }
    if has("unsupported url") || has("no video") {
        return if malay {
            "Pautan ini bukan video yang boleh disimpan.".into()
        } else {
            "This link doesn't contain media that can be saved.".into()
        };
    }
    if has("timed out") || has("timeout") || has("network") || has("resolve host") || has("connection") {
        return if malay {
            "Masalah rangkaian. Semak sambungan internet dan cuba lagi.".into()
        } else {
            "Network problem — check your connection and try again.".into()
        };
    }
    if let Some(line) = stderr.lines().find(|l| l.contains("ERROR")) {
        let cleaned = line.replace("ERROR: ", "");
        return cleaned.chars().take(160).collect();
    }
    if malay {
        "Tidak dapat baca maklumat video. Pautan mungkin peribadi atau belum disokong.".into()
    } else {
        "Could not read video info — the link may be private or unsupported.".into()
    }
}

// MARK: - Argument builders (port of ArgsBuilder)

pub struct DownloadArgsInput<'a> {
    pub url: &'a str,
    pub media_type: crate::models::MediaType,
    pub quality: crate::models::QualityPreset,
    pub container: crate::models::ContainerOption,
    pub format_selector: Option<&'a str>,
    pub platform: crate::models::Platform,
}

pub fn build_download_args(
    input: &DownloadArgsInput,
    settings: &AppSettings,
    engine: &Engine,
) -> Vec<String> {
    use crate::models::{ContainerOption, MediaType};
    let mut args: Vec<String> = vec![
        input.url.to_string(),
        "--newline".into(),
        "--no-playlist".into(),
        "--progress-template".into(),
        "download:MUSIM|%(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s|%(progress._downloaded_bytes_str)s|%(progress._total_bytes_str)s".into(),
    ];
    args.extend(youtube_safe_args(input.url, engine));
    args.extend(engine.js_runtime_args());

    match input.media_type {
        MediaType::Video => {
            let selector = input
                .format_selector
                .map(|s| s.to_string())
                .unwrap_or_else(|| input.quality.video_selector().to_string());
            args.push("-f".into());
            args.push(selector);
            match input.container {
                ContainerOption::Mp4 => args.extend(["--merge-output-format".into(), "mp4".into()]),
                ContainerOption::Mkv => args.extend(["--merge-output-format".into(), "mkv".into()]),
                ContainerOption::Webm => args.extend(["--merge-output-format".into(), "webm".into()]),
                ContainerOption::Auto => args.extend(["--merge-output-format".into(), "mp4/mkv".into()]),
                ContainerOption::Original => {}
            }
        }
        MediaType::Audio => {
            args.extend([
                "-f".into(),
                "bestaudio/best".into(),
                "-x".into(),
                "--audio-format".into(),
                "mp3".into(),
                "--audio-quality".into(),
                "0".into(),
            ]);
        }
    }

    // Output template (advanced naming composes prefix/date/counter/suffix).
    let mut template = settings.effective_template();
    if settings.channel_subfolders {
        template = format!("%(uploader)s/{template}");
    }
    if settings.organize_by_platform {
        template = format!("{}/{}", input.platform.folder_name(Some(input.url)), template);
    }
    let out_path = Path::new(&settings.download_path).join(&template);
    args.push("-o".into());
    args.push(out_path.to_string_lossy().to_string());

    if settings.auto_naming && settings.advanced_naming && settings.name_counter {
        args.extend(["--autonumber-start".into(), "1".into()]);
    }

    if settings.uses_cookies() {
        args.extend([
            "--cookies-from-browser".into(),
            settings.resolved_cookie_browser(),
        ]);
    }
    if !settings.proxy.is_empty() {
        args.extend(["--proxy".into(), settings.proxy.clone()]);
    }
    if settings.embed_subs && input.media_type == MediaType::Video {
        args.extend([
            "--embed-subs".into(),
            "--sub-langs".into(),
            "en.*,-live_chat".into(),
        ]);
    }
    if settings.embed_thumbnail {
        args.push("--embed-thumbnail".into());
    }
    if settings.embed_metadata {
        args.push("--embed-metadata".into());
    }
    if settings.embed_chapters && input.media_type == MediaType::Video {
        args.push("--embed-chapters".into());
    }
    if let Some(dir) = engine.ffmpeg_dir() {
        args.extend(["--ffmpeg-location".into(), dir]);
    }
    args.extend([
        "--print".into(),
        "after_move:MUSIMFILE|%(filepath)s".into(),
        "--no-simulate".into(),
        "--no-quiet".into(),
    ]);
    args
}

pub fn info_args(url: &str, settings: &AppSettings, engine: &Engine) -> Vec<String> {
    let mut args: Vec<String> = vec![
        url.to_string(),
        "--dump-json".into(),
        "--no-playlist".into(),
        "--no-warnings".into(),
        "--skip-download".into(),
    ];
    args.extend(youtube_safe_args(url, engine));
    args.extend(engine.js_runtime_args());
    if settings.uses_cookies() {
        args.extend([
            "--cookies-from-browser".into(),
            settings.resolved_cookie_browser(),
        ]);
    }
    if !settings.proxy.is_empty() {
        args.extend(["--proxy".into(), settings.proxy.clone()]);
    }
    args
}

// MARK: - Probe execution

pub(crate) fn command(bin: &str) -> Command {
    let mut c = Command::new(bin);
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    force_utf8(&mut c);
    // CREATE_NO_WINDOW — never flash a console window (inherent tokio method).
    #[cfg(windows)]
    c.creation_flags(0x0800_0000);
    c
}

/// Make yt-dlp (Python) write UTF-8 to its pipes. On Windows it otherwise
/// uses the ANSI code page, which mangles non-English titles and file paths.
pub(crate) fn force_utf8(c: &mut Command) {
    c.env("PYTHONIOENCODING", "utf-8").env("PYTHONUTF8", "1");
}

/// Run `yt-dlp --dump-json` and parse metadata + the full format table.
pub async fn probe(url: &str, settings: &AppSettings, engine: &Engine) -> Result<MediaProbe, String> {
    let malay = matches!(settings.language, crate::settings::AppLanguage::Malay);
    let bin = engine
        .binary_path()
        .ok_or_else(|| if malay { "Enjin belum sedia".to_string() } else { "Engine not ready".to_string() })?;

    let mut args: Vec<String> = vec![
        url.to_string(),
        "--dump-json".into(),
        "--no-playlist".into(),
        "--no-warnings".into(),
        "--skip-download".into(),
    ];
    args.extend(youtube_safe_args(url, engine));
    args.extend(engine.js_runtime_args());
    if settings.browser_for_cookies != "none" {
        args.extend([
            "--cookies-from-browser".into(),
            settings.resolved_cookie_browser(),
        ]);
    }
    if !settings.proxy.is_empty() {
        args.extend(["--proxy".into(), settings.proxy.clone()]);
    }

    let output = command(&bin)
        .args(&args)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    let json: serde_json::Value =
        serde_json::from_str(&stdout).map_err(|_| friendly_error(&stderr, malay))?;

    let formats: Vec<ProbedFormat> = json
        .get("formats")
        .and_then(|f| f.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    let id = f.get("format_id")?.as_str()?.to_string();
                    let size = f
                        .get("filesize")
                        .and_then(|v| v.as_i64())
                        .or_else(|| f.get("filesize_approx").and_then(|v| v.as_i64()));
                    Some(ProbedFormat {
                        id,
                        height: f.get("height").and_then(|v| v.as_i64()),
                        ext: f.get("ext").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        vcodec: f.get("vcodec").and_then(|v| v.as_str()).map(String::from),
                        acodec: f.get("acodec").and_then(|v| v.as_str()).map(String::from),
                        filesize: size,
                        note: f.get("format_note").and_then(|v| v.as_str()).map(String::from),
                        fps: f.get("fps").and_then(|v| v.as_f64()),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let mut heights: Vec<i64> = formats
        .iter()
        .filter(|f| f.is_video())
        .filter_map(|f| f.height)
        .collect();
    heights.sort_unstable();
    heights.dedup();
    heights.reverse();

    let s = |k: &str| json.get(k).and_then(|v| v.as_str()).map(String::from);
    Ok(MediaProbe {
        title: s("title").unwrap_or_else(|| url.to_string()),
        thumbnail: s("thumbnail"),
        description: s("description"),
        uploader: s("uploader"),
        channel: s("channel").or_else(|| s("uploader")),
        duration: json.get("duration").and_then(|v| v.as_f64()),
        view_count: json.get("view_count").and_then(|v| v.as_i64()),
        formats,
        heights,
    })
}

/// Full list of yt-dlp extractors, filtered to plain names.
pub async fn list_extractors(engine: &Engine) -> Vec<String> {
    let Some(bin) = engine.binary_path() else {
        return vec![];
    };
    let Ok(output) = command(&bin).args(["--list-extractors"]).output().await else {
        return vec![];
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !l.starts_with('['))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_ytdlp_versions() {
        assert!(version_newer("2026.12.12", "2026.10.21"));
        assert!(version_newer("2026.12.12.234501", "2026.12.12"));
        assert!(!version_newer("2026.12.12", "2026.12.12"));
        assert!(!version_newer("2025.01.01", "2026.01.01"));
    }

    #[test]
    fn finds_checksum_for_asset() {
        let sums = "aaaa  yt-dlp\n4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6  yt-dlp.exe\nbbbb  yt-dlp_x86.exe\n";
        assert_eq!(
            expected_sha256(sums, "yt-dlp.exe").as_deref(),
            Some("4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6")
        );
        assert_eq!(expected_sha256(sums, "missing.exe"), None);
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn friendly_error_ignores_cookie_progress_lines() {
        let log = "[Cookies] Extracting cookies from chrome\nERROR: [youtube] abc: Video unavailable\n";
        assert!(friendly_error(log, false).contains("unavailable"));
    }
}
