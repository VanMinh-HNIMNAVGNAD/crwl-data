use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use log::{info, warn};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;

use crate::binary_manager::BinaryManager;
use crate::cookies::CookieService;
use crate::db::Database;
use crate::settings::SettingsManager;
use crate::system::SystemService;

/// Nguồn cookie truyền cho yt-dlp ở một lượt tải
enum CookieArg {
    None,
    /// File cookie thủ công (Cookie Manager) → `--cookies`
    File(PathBuf),
    /// Trình duyệt người dùng chọn → `--cookies-from-browser`
    Browser(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DownloadOptions {
    pub url: String,
    #[serde(alias = "formatId")]
    pub format_id: Option<String>,
    #[serde(default, alias = "isAudio")]
    pub is_audio: bool,
    #[serde(alias = "audioFormat")]
    pub audio_format: Option<String>,
    #[serde(alias = "audioBitrate")]
    pub audio_bitrate: Option<String>,
    pub title: Option<String>,
    #[serde(alias = "destDir")]
    pub dest_dir: Option<String>,
    pub browser: Option<String>,
    #[serde(default, alias = "deviceId")]
    pub device_id: String,
    #[serde(alias = "startTime")]
    pub start_time: Option<String>,
    #[serde(alias = "endTime")]
    pub end_time: Option<String>,
    #[serde(default, alias = "isMute")]
    pub is_mute: bool,
    #[serde(default, alias = "sponsorBlock")]
    pub sponsor_block: bool,
    #[serde(default, alias = "embedSubs")]
    pub embed_subs: bool,
    /// Ngôn ngữ phụ đề nhúng vào video (đang chọn ở giao diện), gồm cả phụ đề tự động.
    /// Trống thì nhúng mọi phụ đề thủ công như cũ.
    #[serde(default, alias = "embedSubLangs")]
    pub embed_sub_langs: Vec<String>,
    #[serde(default, alias = "embedThumbnail")]
    pub embed_thumbnail: bool,
    #[serde(default, alias = "embedMetadata")]
    pub embed_metadata: bool,
    #[serde(default, alias = "splitChapters")]
    pub split_chapters: bool,
    #[serde(alias = "concurrentFragments")]
    pub concurrent_fragments: Option<u32>,
    #[serde(alias = "proxy")]
    pub proxy: Option<String>,
    #[serde(alias = "referer")]
    pub referer: Option<String>,
    #[serde(alias = "videoFormat")]
    pub video_format: Option<String>,
    /// Mã định danh riêng của tác vụ tải — UI dùng để lọc đúng sự kiện tiến trình
    /// của mình khi có nhiều tệp tải song song.
    #[serde(default, alias = "taskId")]
    pub task_id: Option<String>,
    /// Bật bộ tải ngoài aria2c. Mặc định TẮT. Khi bật, backend parse output định kỳ
    /// từ aria2c summary để hiển thị phần trăm, tốc độ và ETA thật.
    #[serde(default, alias = "useAria2c")]
    pub use_aria2c: bool,
    #[serde(alias = "clientIp")]
    pub client_ip: Option<String>,
    /// Nền tảng do engine bóc tách nhận diện (youtube, tiktok...), để ghi lịch sử.
    #[serde(default)]
    pub platform: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgressPayload {
    /// Trùng với `task_id` của request — UI chỉ nhận sự kiện của tác vụ mình gửi.
    pub id: String,
    pub percent: f64,
    pub speed: String,
    pub eta: String,
    /// preparing | downloading | processing | completed | error | cancelled
    pub status: String,
    /// Mô tả bước đang chạy để UI hiển thị đúng thay vì đoán theo phần trăm
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Báo cho UI biết tiến trình không xác định chính xác % (ví dụ: đang tải qua aria2c, hậu xử lý)
    #[serde(default)]
    pub is_indeterminate: bool,
}

impl DownloadProgressPayload {
    fn new(id: &str, percent: f64, status: &str, phase: &str) -> Self {
        Self {
            id: id.to_string(),
            percent,
            speed: String::new(),
            eta: String::new(),
            status: status.to_string(),
            phase: phase.to_string(),
            file_path: None,
            message: None,
            is_indeterminate: false,
        }
    }

    pub fn indeterminate(id: &str, status: &str, phase: &str) -> Self {
        Self {
            id: id.to_string(),
            percent: 0.0,
            speed: String::new(),
            eta: String::new(),
            status: status.to_string(),
            phase: phase.to_string(),
            file_path: None,
            message: None,
            is_indeterminate: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Aria2cProgress {
    pub percent: f64,
    pub speed: String,
    pub eta: String,
    pub downloaded: String,
    pub total: String,
}

/// Một dòng `download-progress:` do `--progress-template` của yt-dlp in ra.
#[derive(Debug, Clone, PartialEq)]
pub struct YtdlpProgressLine {
    /// `None` khi yt-dlp không biết tổng dung lượng nên phần trăm vô nghĩa
    pub percent: Option<f64>,
    pub speed: String,
    pub eta: String,
    pub format_id: String,
    pub downloaded: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadResult {
    pub success: bool,
    pub file_path: Option<String>,
    pub file_name: Option<String>,
    pub message: String,
}

#[derive(Debug)]
pub struct ActiveTaskState {
    pub pids: Vec<u32>,
    pub dest_dir: Option<PathBuf>,
    pub known_paths: Vec<PathBuf>,
    pub known_dirs: Vec<PathBuf>,
    pub start_time: std::time::SystemTime,
    pub cancel_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

static DOWNLOAD_REGISTRY: OnceLock<AsyncMutex<HashMap<String, ActiveTaskState>>> = OnceLock::new();
/// task_id → thời điểm bấm Huỷ. Giữ thời điểm để dọn các cờ huỷ của tác vụ đã
/// kết thúc từ trước (huỷ muộn) thay vì để chúng nằm trong bộ nhớ mãi mãi.
static CANCELLED_DOWNLOADS: OnceLock<AsyncMutex<HashMap<String, std::time::Instant>>> = OnceLock::new();
/// task_id → (thư mục album, thời điểm cấp phát)
static ALBUM_REGISTRY: OnceLock<AsyncMutex<HashMap<String, (PathBuf, std::time::Instant)>>> = OnceLock::new();
/// Thư mục người dùng đã chọn qua hộp thoại gốc của hệ điều hành trong phiên này.
static APPROVED_DIRS: OnceLock<std::sync::Mutex<HashSet<PathBuf>>> = OnceLock::new();

/// Cờ huỷ của tác vụ không bao giờ đăng ký (huỷ sau khi đã xong) được giữ tối đa chừng này.
const CANCEL_FLAG_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// Thư mục album được nhớ cho các bước nối tiếp (ảnh → video → nén) tối đa chừng này.
const ALBUM_DIR_TTL: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

/// Số lượt tải yt-dlp được chạy CÙNG LÚC trên toàn ứng dụng (cả hai khung tải).
///
/// Mỗi lượt là một tiến trình yt-dlp (Python, ~100 MB RAM) kèm ffmpeg khi ghép tệp.
/// Trước đây không có giới hạn: bấm "Tải về" liên tục ở danh sách nhiều link / lưới
/// tài khoản là vài chục tiến trình chạy song song, máy cạn RAM, giao diện đứng và
/// hệ điều hành có thể giết luôn ứng dụng. Lượt vượt mức nay xếp hàng (huỷ được).
const MAX_CONCURRENT_YTDLP_DOWNLOADS: usize = 3;

/// Trình duyệt yt-dlp giả dạng khi chạy lại sau lỗi trang đã đổi (xem impersonation_target_for).
const IMPERSONATE_TARGET: &str = "firefox";

/// Tham số ffmpeg khi chuyển video sang GIF: bỏ tiếng (`-an`, GIF không có luồng tiếng),
/// 12 khung/giây, rộng tối đa 480px, bảng màu riêng của video. Để mặc định thì một video
/// 1080p60 vài phút ra GIF hàng GB và màu bị vỡ.
const GIF_CONVERT_ARGS: &str = "VideoConvertor:-an -vf \"fps=12,scale=min(480\\,iw):-2:flags=lanczos,split[a][b];[a]palettegen[p];[b][p]paletteuse\"";

static YTDLP_SLOTS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();

fn ytdlp_slots() -> Arc<tokio::sync::Semaphore> {
    Arc::clone(YTDLP_SLOTS.get_or_init(|| {
        Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_YTDLP_DOWNLOADS))
    }))
}

/// Chờ tới lượt chạy. `on_queued` chỉ được gọi khi phải xếp hàng (để báo UI).
/// Trả về None nếu tác vụ bị huỷ trong lúc chờ.
async fn wait_for_download_slot(
    slots: Arc<tokio::sync::Semaphore>,
    cancel_rx: &mut tokio::sync::oneshot::Receiver<()>,
    on_queued: impl FnOnce(),
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    if let Ok(permit) = Arc::clone(&slots).try_acquire_owned() {
        return Some(permit);
    }
    on_queued();
    tokio::select! {
        permit = slots.acquire_owned() => permit.ok(),
        _ = cancel_rx => None,
    }
}

fn get_download_registry() -> &'static AsyncMutex<HashMap<String, ActiveTaskState>> {
    DOWNLOAD_REGISTRY.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

fn get_cancelled_downloads() -> &'static AsyncMutex<HashMap<String, std::time::Instant>> {
    CANCELLED_DOWNLOADS.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

fn get_album_registry() -> &'static AsyncMutex<HashMap<String, (PathBuf, std::time::Instant)>> {
    ALBUM_REGISTRY.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

fn get_approved_dirs() -> &'static std::sync::Mutex<HashSet<PathBuf>> {
    APPROVED_DIRS.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

/// `task_id` có thuộc một tác vụ đã bị huỷ không (chính nó hoặc tác vụ con `<cha>_...`).
fn is_cancelled_in(cancelled: &HashMap<String, std::time::Instant>, task_id: &str) -> bool {
    cancelled
        .keys()
        .any(|parent| task_id == parent || task_id.starts_with(&format!("{parent}_")))
}

fn kill_process_tree(pid: u32) {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .arg("-9")
            .arg(format!("-{pid}"))
            .output();
        let _ = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .output();
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(&["/F", "/T", "/PID", &pid.to_string()])
            .output();
    }
}

/// Bỏ hậu tố định dạng của yt-dlp (`Title [id].f137` → `Title [id]`).
/// Chỉ cắt khi sau ".f" toàn là chữ số, để tiêu đề như "a.film" không bị cắt cụt.
fn strip_format_suffix(stem: &str) -> &str {
    match stem.rfind(".f") {
        Some(idx)
            if stem.len() > idx + 2 && stem[idx + 2..].bytes().all(|b| b.is_ascii_digit()) =>
        {
            &stem[..idx]
        }
        _ => stem,
    }
}

pub fn cleanup_task_files(
    dest_dir: Option<&Path>,
    known_paths: &[PathBuf],
    known_dirs: &[PathBuf],
    start_time: std::time::SystemTime,
) {
    // 1. Xoá toàn bộ các thư mục album / thư mục tạm đã đăng ký
    for dir in known_dirs {
        if dir.exists() {
            info!("Hủy tải: Xoá thư mục album {:?}", dir);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    // 2. Xoá mọi file cụ thể đã được ghi nhận
    let mut candidate_stems: Vec<String> = Vec::new();

    for path in known_paths {
        if path.exists() {
            info!("Hủy tải: Xoá file đã biết {:?}", path);
            let _ = std::fs::remove_file(path);
        }
        let part_file = PathBuf::from(format!("{}.part", path.display()));
        if part_file.exists() {
            let _ = std::fs::remove_file(&part_file);
        }
        let ytdl_file = PathBuf::from(format!("{}.ytdl", path.display()));
        if ytdl_file.exists() {
            let _ = std::fs::remove_file(&ytdl_file);
        }
        let aria2_file = PathBuf::from(format!("{}.aria2", path.display()));
        if aria2_file.exists() {
            let _ = std::fs::remove_file(&aria2_file);
        }

        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            let clean_stem = strip_format_suffix(stem);
            if !clean_stem.is_empty() && !candidate_stems.contains(&clean_stem.to_string()) {
                candidate_stems.push(clean_stem.to_string());
            }
        }
    }

    // 3. Quét dest_dir để dọn các tệp trung gian của yt-dlp (`<stem>.f137.mp4.part`,
    //    `<stem>.webp`, ...). Chỉ khớp đúng `<stem>.` — trước đây `starts_with(stem)`
    //    cộng với việc cắt tại ".f" đầu tiên (vd "a.film [id]" → "a") làm xoá nhầm
    //    tệp khác của người dùng, và luật "mọi .part mới sửa" xoá luôn tệp đang tải
    //    của tác vụ song song khác trong cùng thư mục.
    if let Some(dir) = dest_dir {
        if dir.exists() && !candidate_stems.is_empty() {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let entry_path = entry.path();
                    if !entry_path.is_file() {
                        continue;
                    }
                    let file_name = entry.file_name().to_string_lossy().to_string();

                    let matches_stem = candidate_stems
                        .iter()
                        .any(|st| file_name.starts_with(&format!("{st}.")));

                    let is_recent = entry.metadata().ok()
                        .and_then(|m| m.modified().ok())
                        .map(|t| t >= start_time.checked_sub(std::time::Duration::from_secs(5)).unwrap_or(start_time))
                        .unwrap_or(false);

                    if matches_stem && is_recent {
                        info!("Hủy tải: Xoá tệp tạm/dở dang trong thư mục {:?}", entry_path);
                        let _ = std::fs::remove_file(&entry_path);
                    }
                }
            }
        }
    }
}

pub struct DownloaderService;

impl DownloaderService {
    /// Tìm vị trí binary yt-dlp
    pub fn find_ytdlp() -> Result<PathBuf, String> {
        // Dùng CHUNG cách dò với màn hình Công cụ và engine bóc tách. Trước đây mỗi nơi
        // dò theo thứ tự riêng, nên khi máy có hai bản yt-dlp (vd. apt + pipx) nút
        // "Cập nhật" có thể nâng cấp một bản trong khi lượt tải vẫn dùng bản kia.
        BinaryManager::find_binary("yt-dlp").ok_or_else(|| {
            "Không tìm thấy yt-dlp trên máy. Mở 'Công cụ' để kiểm tra, hoặc cài bằng: pipx install yt-dlp"
                .to_string()
        })
    }

    /// Lấy thư mục tải mặc định
    pub fn get_default_download_dir() -> PathBuf {
        if let Some(custom) = SettingsManager::custom_download_dir() {
            return custom;
        }
        dirs::download_dir().unwrap_or_else(|| {
            dirs::home_dir()
                .map(|h| h.join("Downloads"))
                .unwrap_or_else(|| PathBuf::from("/tmp"))
        })
    }

    fn canonical_download_dir(raw_dir: Option<&str>) -> Result<PathBuf, String> {
        let dir = raw_dir
            .map(PathBuf::from)
            .unwrap_or_else(Self::get_default_download_dir);
        let configured_root = Self::get_default_download_dir();
        std::fs::create_dir_all(&configured_root)
            .map_err(|e| format!("Không tạo được thư mục tải mặc định: {e}"))?;
        let configured_root = std::fs::canonicalize(&configured_root)
            .map_err(|e| format!("Không xác định được thư mục tải mặc định: {e}"))?;
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Không tạo được thư mục tải: {e}"))?;
        let canonical = std::fs::canonicalize(&dir)
            .map_err(|e| format!("Không xác định được thư mục tải: {e}"))?;
        if !canonical.is_dir() {
            return Err("Đường dẫn tải phải là một thư mục".to_string());
        }
        // Chỉ nhận thư mục tải đã cấu hình hoặc thư mục người dùng tự chọn qua hộp
        // thoại của hệ điều hành. Trước đây chỉ nhận thư mục đã cấu hình, nên chọn
        // ~/Videos ở nút 📁 hay ở chế độ "Hỏi trước khi tải" là mọi lượt tải đều lỗi.
        let approved = get_approved_dirs()
            .lock()
            .map(|dirs| dirs.iter().any(|d| canonical.starts_with(d)))
            .unwrap_or(false);
        if !canonical.starts_with(&configured_root) && !approved {
            return Err(
                "Thư mục tải chưa được cho phép. Hãy chọn lại thư mục bằng nút 📁 rồi thử lại.".to_string(),
            );
        }
        Ok(canonical)
    }

    /// Ghi nhận một thư mục người dùng vừa chọn qua hộp thoại gốc là nơi được phép tải về.
    fn approve_dir(path: &Path) -> Result<PathBuf, String> {
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| format!("Không xác định được thư mục đã chọn: {e}"))?;
        if !canonical.is_dir() {
            return Err("Đường dẫn đã chọn không phải thư mục".to_string());
        }
        if let Ok(mut dirs) = get_approved_dirs().lock() {
            dirs.insert(canonical.clone());
        }
        Ok(canonical)
    }

    async fn remember_album_dir(task_id: &str, path: PathBuf) {
        let mut reg = get_album_registry().lock().await;
        reg.retain(|_, (_, at)| at.elapsed() < ALBUM_DIR_TTL);
        reg.insert(task_id.to_string(), (path, std::time::Instant::now()));
    }

    async fn album_dir_for_task(task_id: &str) -> Option<PathBuf> {
        get_album_registry().lock().await.get(task_id).map(|(p, _)| p.clone())
    }

    async fn forget_album_dir(task_id: &str) {
        get_album_registry().lock().await.remove(task_id);
    }

    /// Mở hộp thoại chọn thư mục lưu (Native File Dialog).
    ///
    /// Thư mục được chọn luôn được phép dùng trong phiên hiện tại. `remember = true`
    /// còn lưu nó thành thư mục tải mặc định trong settings.json để giữ qua các lần mở app.
    pub async fn select_directory(remember: bool) -> Result<Option<String>, String> {
        let default_dir = Self::get_default_download_dir();
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Chọn thư mục lưu tệp tải về")
            .set_directory(&default_dir);

        let Some(folder) = dialog.pick_folder().await else {
            return Ok(None);
        };
        let canonical = Self::approve_dir(folder.path())?;
        let path_str = canonical.to_string_lossy().to_string();
        info!("Người dùng đã chọn thư mục tải về: {path_str}");

        if remember {
            let mut settings = SettingsManager::load();
            settings.download_dir = Some(path_str.clone());
            SettingsManager::save(&settings)?;
        }
        Ok(Some(path_str))
    }

    /// Mở thư mục tải về bằng File Manager Linux (Nautilus, Dolphin, Thunar, ...)
    pub fn open_folder(path_str: &str) -> Result<(), String> {
        let path = Path::new(path_str);
        let target = if path.is_file() {
            path.parent().unwrap_or(path)
        } else {
            path
        };

        if !target.exists() {
            return Err(format!("Thư mục không tồn tại: {:?}", target));
        }

        info!("Đang mở thư mục trong File Manager Linux: {:?}", target);
        // `open::that` CHỜ trình mở (xdg-open...) thoát, mà lệnh Tauri đồng bộ chạy
        // trên luồng chính — trình mở chậm là cả giao diện đứng hình theo.
        open::that_detached(target).map_err(|e| format!("Không thể mở thư mục: {e}"))
    }

    /// Nhận diện platform từ URL để chọn đúng cookie file.
    ///
    /// Dùng hostname-based matching (tương tự `dispatcher.py`) thay vì substring
    /// `contains()` để tránh nhầm lẫn giữa các tên miền:
    /// - `fox.com` / `vox.com` KHÔNG khớp với `x.com`
    /// - `evil.com/?ref=youtube.com` KHÔNG khớp với `youtube.com`
    fn detect_platform_from_url(url: &str) -> Option<&'static str> {
        /// Trích hostname từ URL, trả về lowercase không có trailing dot.
        fn hostname_of(url: &str) -> String {
            let raw = url.trim();
            let with_scheme = if raw.starts_with("http://") || raw.starts_with("https://") {
                raw.to_string()
            } else {
                format!("https://{raw}")
            };
            url::Url::parse(&with_scheme)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_lowercase().trim_end_matches('.').to_string()))
                .unwrap_or_default()
        }

        /// hostname == domain hoặc là subdomain của domain.
        fn host_is(hostname: &str, domain: &str) -> bool {
            !hostname.is_empty() && (hostname == domain || hostname.ends_with(&format!(".{domain}")))
        }

        fn host_in(hostname: &str, domains: &[&str]) -> bool {
            domains.iter().any(|d| host_is(hostname, d))
        }

        let host = hostname_of(url);
        if host.is_empty() {
            return None;
        }

        if host_in(&host, &["instagram.com", "instagr.am"]) {
            return Some("instagram");
        }
        if host_is(&host, "tiktok.com") {
            return Some("tiktok");
        }
        if host_in(&host, &["facebook.com", "fb.watch", "fb.com", "fb.me"]) {
            return Some("facebook");
        }
        if host_in(&host, &["twitter.com", "x.com"]) {
            return Some("twitter");
        }
        if host_in(&host, &["youtube.com", "youtu.be"]) {
            return Some("youtube");
        }
        if host_in(&host, &["pinterest.com", "pin.it"]) {
            return Some("pinterest");
        }
        if host_in(&host, &["reddit.com", "redd.it"]) {
            return Some("reddit");
        }
        // Threads chuyển sang threads.com (threads.net chỉ còn chuyển hướng)
        if host_in(&host, &["threads.com", "threads.net"]) {
            return Some("threads");
        }
        if host_is(&host, "linkedin.com") {
            return Some("linkedin");
        }
        if host_in(&host, &["bilibili.com", "b23.tv"]) {
            return Some("bilibili");
        }
        if host_is(&host, "soundcloud.com") {
            return Some("soundcloud");
        }
        if host_in(&host, &["pixiv.net", "pixiv.me"]) {
            return Some("pixiv");
        }
        if host_is(&host, "douyin.com") {
            return Some("douyin");
        }
        if host_is(&host, "tumblr.com") {
            return Some("tumblr");
        }
        None
    }

    /// Nền tảng để ghi lịch sử: giá trị UI gửi lên, nếu không có thì đoán theo URL.
    fn history_platform(explicit: Option<&str>, url: &str) -> String {
        explicit
            .map(str::trim)
            .filter(|p| !p.is_empty() && *p != "auto")
            .map(str::to_string)
            .or_else(|| Self::detect_platform_from_url(url).map(str::to_string))
            .unwrap_or_else(|| "other".to_string())
    }

    pub async fn register_task(
        task_id: &str,
        dest_dir: Option<PathBuf>,
        cancel_tx: tokio::sync::oneshot::Sender<()>,
    ) {
        let already_cancelled = is_cancelled_in(&*get_cancelled_downloads().lock().await, task_id);
        let mut reg = get_download_registry().lock().await;
        reg.insert(
            task_id.to_string(),
            ActiveTaskState {
                pids: Vec::new(),
                dest_dir,
                known_paths: Vec::new(),
                known_dirs: Vec::new(),
                start_time: std::time::SystemTime::now(),
                cancel_tx: Some(cancel_tx),
            },
        );
        if already_cancelled {
            if let Some(mut state) = reg.remove(task_id) {
                if let Some(tx) = state.cancel_tx.take() {
                    let _ = tx.send(());
                }
            }
        }
    }

    pub async fn is_download_cancelled(task_id: &str) -> bool {
        is_cancelled_in(&*get_cancelled_downloads().lock().await, task_id)
    }

    pub async fn register_pid(task_id: &str, pid: u32) {
        let mut reg = get_download_registry().lock().await;
        if let Some(state) = reg.get_mut(task_id) {
            if !state.pids.contains(&pid) {
                state.pids.push(pid);
            }
        }
    }

    pub async fn unregister_pid(task_id: &str, pid: u32) {
        let mut reg = get_download_registry().lock().await;
        if let Some(state) = reg.get_mut(task_id) {
            state.pids.retain(|p| *p != pid);
        }
    }

    pub async fn record_file_path(task_id: &str, path: PathBuf) {
        let mut reg = get_download_registry().lock().await;
        if let Some(state) = reg.get_mut(task_id) {
            if !state.known_paths.contains(&path) {
                state.known_paths.push(path);
            }
        }
    }

    pub async fn record_dir_path(task_id: &str, path: PathBuf) {
        let mut reg = get_download_registry().lock().await;
        if let Some(state) = reg.get_mut(task_id) {
            if !state.known_dirs.contains(&path) {
                state.known_dirs.push(path);
            }
        }
    }

    pub async fn unregister_task(task_id: &str) {
        let mut reg = get_download_registry().lock().await;
        reg.remove(task_id);
        // Dọn cờ huỷ: task đã kết thúc, không cần giữ trong set nữa.
        // Trước đây entry chỉ được insert mà không bao giờ remove, gây rò rỉ
        // bộ nhớ chậm và làm is_download_cancelled() chậm dần theo thời gian.
        drop(reg); // Nhả lock registry trước khi lấy lock cancelled
        get_cancelled_downloads().lock().await.remove(task_id);
    }

    pub async fn cancel_download(task_id: &str) -> Result<bool, String> {
        info!("Yêu cầu hủy tác vụ tải xuống: {task_id}");
        {
            let mut cancelled = get_cancelled_downloads().lock().await;
            // Cờ huỷ của tác vụ đã xong từ lâu (huỷ muộn) không bao giờ được
            // unregister_task() gỡ đi — dọn theo tuổi để không rò rỉ mãi.
            cancelled.retain(|_, at| at.elapsed() < CANCEL_FLAG_TTL);
            cancelled.insert(task_id.to_string(), std::time::Instant::now());
        }
        let prefix = format!("{task_id}_");
        let mut states: Vec<ActiveTaskState> = {
            let mut reg = get_download_registry().lock().await;
            let matching_keys: Vec<String> = reg
                .keys()
                .filter(|k| *k == task_id || k.starts_with(&prefix))
                .cloned()
                .collect();
            matching_keys.iter().filter_map(|k| reg.remove(k)).collect()
        };

        // Chuỗi album nhiều bước (ảnh → video → nén ZIP) dùng chung một task_id nhưng
        // giữa các bước thì thư mục album không thuộc tác vụ nào đang chạy. Huỷ lúc
        // đó (vd. khi đang tải video con `<task>_vid_0`) phải dọn luôn thư mục này.
        let album_dir = get_album_registry()
            .lock()
            .await
            .remove(task_id)
            .map(|(dir, _)| dir);
        if let Some(dir) = album_dir {
            match states.first_mut() {
                Some(state) => state.known_dirs.push(dir),
                None => states.push(ActiveTaskState {
                    pids: Vec::new(),
                    dest_dir: None,
                    known_paths: Vec::new(),
                    known_dirs: vec![dir],
                    start_time: std::time::SystemTime::now(),
                    cancel_tx: None,
                }),
            }
        }

        if states.is_empty() {
            info!("Đánh dấu hủy [{task_id}] trong lúc tác vụ đang khởi tạo");
            return Ok(true);
        }

        for state in &mut states {
            if let Some(tx) = state.cancel_tx.take() {
                let _ = tx.send(());
            }
        }

        // Kill tiến trình và xoá tệp là I/O chặn: chạy ngoài lock registry và ngoài
        // luồng async, nếu không mọi tác vụ tải khác (record_file_path...) đứng chờ.
        let _ = tokio::task::spawn_blocking(move || {
            for state in &states {
                for pid in &state.pids {
                    kill_process_tree(*pid);
                }
                cleanup_task_files(
                    state.dest_dir.as_deref(),
                    &state.known_paths,
                    &state.known_dirs,
                    state.start_time,
                );
            }
        })
        .await;
        Ok(true)
    }

    /// Nguồn cookie cho một lượt tải yt-dlp: ưu tiên 1) file cookie thủ công đã lưu,
    /// 2) cookie của trình duyệt người dùng chọn.
    fn cookie_arg_for(opts: &DownloadOptions) -> CookieArg {
        // Luôn thử dùng file cookie thủ công theo platform (bất kể browser có được chọn hay không)
        if let Some(path) = Self::detect_platform_from_url(&opts.url).and_then(CookieService::get_cookie_file_path) {
            info!("Dùng cookie file thủ công đã lưu: {:?}", path);
            return CookieArg::File(path);
        }
        let Some(browser) = opts.browser.as_deref().map(str::trim) else {
            return CookieArg::None;
        };
        if browser.is_empty() || browser == "none" {
            return CookieArg::None;
        }
        if !SystemService::browser_has_cookie_store(browser) {
            warn!("Trình duyệt '{browser}' không có dữ liệu cookie trên máy — tải không dùng cookie trình duyệt");
            return CookieArg::None;
        }
        CookieArg::Browser(browser.to_string())
    }

    /// yt-dlp thất bại vì KHÔNG ĐỌC ĐƯỢC kho cookie của trình duyệt (không có profile,
    /// DB bị trình duyệt đang chạy khoá, mã hoá DPAPI/app-bound trên Windows...),
    /// chứ không phải vì nội dung cần đăng nhập.
    fn is_browser_cookie_failure(stderr_lines: &[String]) -> bool {
        const MARKERS: &[&str] = &[
            "cookies database",
            "cookie database",
            "failed to decrypt with dpapi",
            "containers.json",
            "firefox container",
            "unsupported browser",
            "does not support profiles",
        ];
        stderr_lines.iter().any(|line| {
            let lower = line.to_lowercase();
            MARKERS.iter().any(|m| lower.contains(m))
        })
    }

    /// Trình duyệt cần giả dạng khi chạy lại yt-dlp sau lỗi `stderr_lines` ở `url`, hoặc None.
    ///
    /// Facebook đang đổi dần cách trả trang video (10/2026, yt-dlp #17906): yt-dlp báo
    /// "Cannot parse data" cho cả reel / watch công khai, kể cả khi đã đăng nhập, và chưa
    /// có bản sửa. Giả dạng Firefox (`--impersonate firefox`: TLS + header của Firefox, cần
    /// thư viện curl_cffi) thì Facebook lại trả trang đầy đủ. Engine Python thử lại y như
    /// vậy ở bước phân tích (`impersonation_target_for` trong core/extractors/ytdlp.py).
    fn impersonation_target_for(url: &str, stderr_lines: &[String]) -> Option<&'static str> {
        let page_changed = stderr_lines
            .iter()
            .any(|l| l.to_lowercase().contains("cannot parse data"));
        (page_changed && Self::detect_platform_from_url(url) == Some("facebook")).then_some(IMPERSONATE_TARGET)
    }

    /// yt-dlp không giả dạng được trình duyệt: Python chạy nó thiếu curl_cffi
    /// (`Impersonate target "firefox" is not available`), hoặc bản quá cũ chưa có `--impersonate`.
    fn is_impersonation_unavailable(stderr_lines: &[String]) -> bool {
        stderr_lines.iter().any(|l| {
            let lower = l.to_lowercase();
            (lower.contains("impersonate target") && lower.contains("is not available"))
                || lower.contains("no such option: --impersonate")
        })
    }

    /// Lỗi khi phải giả dạng Firefox mới tải được mà thiếu curl_cffi — cùng câu với engine
    /// Python (dispatcher._site_changed_error) để giao diện nhận ra cả hai.
    fn impersonation_missing_message(detail: &str) -> String {
        let mut msg = "Facebook vừa thay đổi cách tải dữ liệu: yt-dlp phải giả dạng trình duyệt Firefox mới \
             tải được video này nhưng Python đang chạy yt-dlp thiếu thư viện curl_cffi. Hãy cài: \
             pip install --upgrade curl_cffi (yt-dlp cài bằng pipx: pipx inject yt-dlp curl_cffi) rồi tải lại."
            .to_string();
        if !detail.is_empty() {
            msg.push_str(&format!(" (Chi tiết: {detail})"));
        }
        msg
    }

    /// Dựng lệnh yt-dlp cho một lượt tải (mỗi lần thử cần một `Command` mới).
    /// `recode_container`: lượt thử lại sau khi đổi vỏ sang định dạng đã chọn thất bại
    /// (xem `remux_fallback_container`) — chuyển mã thay vì chỉ đổi vỏ.
    fn build_ytdlp_command(
        ytdlp_path: &Path,
        dest_folder: &Path,
        opts: &DownloadOptions,
        js_runtime: Option<&str>,
        cookies: &CookieArg,
        impersonate: Option<&str>,
        recode_container: bool,
    ) -> Command {
        // Giới hạn cả title và id ngay trong template: yt-dlp mở file trước khi
        // backend có cơ hội đổi tên sau đó, nên chỉ sanitize ở Rust là chưa đủ.
        // Template TƯƠNG ĐỐI + `-P <thư mục tải>`: mọi loại tệp (video, ảnh bìa, phụ
        // đề, tệp tách chương) đều nằm trong thư mục tải. Nếu dùng đường dẫn tuyệt
        // đối trong `-o` thì template "chapter:" mặc định vẫn là tương đối và các tệp
        // tách chương bị ghi ra thư mục làm việc hiện tại của ứng dụng.
        let output_template = "%(title).60s [%(id).50s].%(ext)s";
        let chapter_template =
            "chapter:%(title).50s - %(section_number)03d %(section_title).40s [%(id).50s].%(ext)s";

        // yt-dlp zipapp chạy từ bản giải nén có bytecode (nhanh hơn 0,5-1,5 giây mỗi lượt)
        let mut cmd = BinaryManager::ytdlp_command(ytdlp_path);
        cmd.arg(&opts.url);
        cmd.arg("-P").arg(dest_folder);
        cmd.arg("-o").arg(output_template);
        cmd.arg("-o").arg(chapter_template);
        cmd.arg("--no-playlist");
        cmd.arg("--trim-filenames").arg("140");
        cmd.arg("--newline");
        cmd.arg("--progress-template").arg(
            "download-progress:%(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s|%(info.format_id)s|%(progress._downloaded_bytes_str)s|%(progress.total_bytes,progress.total_bytes_estimate)s",
        );
        // In ra đường dẫn cuối cùng sau khi merge/post-process để UI luôn biết file đã lưu ở đâu.
        cmd.arg("--print").arg("after_move:filepath");
        // `--print` ngầm bật `--quiet`, khiến yt-dlp NUỐT toàn bộ dòng tiến trình và
        // dòng "[download] Destination:". Đó là lý do thanh tiến trình đứng im rồi
        // nhảy phịch lên 100%. Hai cờ dưới đây bật lại các dòng đó.
        cmd.arg("--no-quiet");
        cmd.arg("--progress");

        // Node.js cho YouTube n-sig challenge — chỉ khi bản yt-dlp hiểu tuỳ chọn này
        // (xem BinaryManager::ytdlp_supports_js_runtimes).
        if let Some(runtime) = js_runtime {
            cmd.arg("--js-runtimes").arg(runtime);
        }

        // Chỉ có ở lượt thử lại sau lỗi trang đã đổi (xem impersonation_target_for)
        if let Some(target) = impersonate {
            cmd.arg("--impersonate").arg(target);
        }

        // Số mảnh HLS/DASH tải song song. Tải tuần tự từng mảnh (-N 1) chậm theo độ trễ
        // mạng: đo trên luồng HLS 720p, -N 4 nhanh gấp ~2,9 lần mà CPU trên mỗi MB còn
        // thấp hơn. Không ảnh hưởng tệp tải một lần (YouTube, MP4 trực tiếp).
        let frags = opts.concurrent_fragments.unwrap_or(4).clamp(1, 8);
        cmd.arg("-N").arg(frags.to_string());

        // aria2c: khi người dùng yêu cầu, cấu hình aria2c xuất tiến trình đều đặn
        // mỗi giây qua summary-interval để backend parse và cập nhật thanh tiến trình.
        if opts.use_aria2c {
            if BinaryManager::has_binary("aria2c") {
                info!("Bật bộ tải ngoài aria2c theo yêu cầu (đã kích hoạt parser tiến trình)");
                cmd.arg("--downloader").arg("aria2c");
                cmd.arg("--downloader-args")
                    .arg("aria2c:-s 8 -x 8 -k 1M --summary-interval=1");
            } else {
                warn!("Đã yêu cầu aria2c nhưng chưa cài trên máy — dùng bộ tải mặc định");
            }
        }

        // Cắt clip theo mốc thời gian (Trimmer). Mốc sai đã bị `start_download` từ chối.
        // Chương, phụ đề và đoạn SponsorBlock của yt-dlp tính theo mốc của video GỐC,
        // không dời theo đoạn cắt: clip 10-20s từng mang chương 0-30s, phụ đề lệch 10s,
        // "Tách theo chương" ra tệp 0,1s, còn SponsorBlock bị yt-dlp lặng lẽ bỏ qua
        // ("video appears to be already cut"). Khi cắt thì bỏ hẳn các bước đó.
        let trim = Self::trim_section(opts).ok().flatten();
        let trimmed = trim.is_some();
        if let Some(section) = trim {
            cmd.arg("--download-sections").arg(section);
            // `--embed-metadata` (cả nhánh âm thanh) mặc định nhúng luôn chương
            cmd.arg("--no-embed-chapters");
        }

        // SponsorBlock — tự động bỏ qua intro/sponsor trên YouTube
        if opts.sponsor_block
            && !trimmed
            && (opts.url.contains("youtube.com") || opts.url.contains("youtu.be"))
        {
            cmd.arg("--sponsorblock-remove").arg("default");
        }

        // Proxy: tuỳ chọn riêng của lượt tải, nếu không có thì dùng proxy trong cấu hình
        let proxy = opts
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .or_else(SettingsManager::proxy);
        if let Some(ref proxy) = proxy {
            cmd.arg("--proxy").arg(proxy);
        }

        if let Some(ref referer) = opts.referer {
            if !referer.trim().is_empty() {
                cmd.arg("--referer").arg(referer.trim());
            }
        }

        // Tùy chọn định dạng Video hoặc Audio
        let audio_fid = opts
            .format_id
            .as_deref()
            .filter(|f| Self::is_audio_format_id(f));
        if opts.is_audio || audio_fid.is_some() {
            // Trước đây nhánh `is_audio` bỏ qua format_id nên UI chọn FLAC/WAV/OPUS...
            // (gửi isAudio + formatId "flac_lossless") đều ra MP3. Nay định dạng lấy từ
            // `audio_format` nếu có, nếu không thì suy ra từ format_id.
            let (fmt, quality) = Self::audio_target(
                opts.audio_format.as_deref(),
                opts.audio_bitrate.as_deref(),
                audio_fid,
            );
            cmd.arg("-x");
            cmd.arg("--audio-format").arg(fmt);
            cmd.arg("--audio-quality").arg(&quality);
            cmd.arg("--embed-metadata");
            // yt-dlp báo ERROR (và cả lượt tải thất bại) khi nhúng ảnh bìa vào WAV.
            if Self::container_supports_thumbnail(fmt) {
                cmd.arg("--embed-thumbnail");
            }
        } else if opts.is_mute {
            // Tải video câm (chỉ luồng hình ảnh, không ghép audio)
            if let Some(ref fid) = opts.format_id {
                cmd.arg("-f").arg(fid);
            } else {
                cmd.arg("-f").arg("bestvideo/best");
            }
        } else if let Some(ref fid) = opts.format_id {
            if fid == "thumbnail" {
                // Tải ảnh bìa (thumbnail) cao nhất có thể
                cmd.arg("--write-thumbnail")
                    .arg("--skip-download")
                    .arg("--convert-thumbnails")
                    .arg("jpg");
            } else if fid.starts_with("subtitle:") {
                // Tải phụ đề: format = "subtitle:vi:vtt" -> lang=vi, ext=vtt
                let parts: Vec<&str> = fid.splitn(3, ':').collect();
                let lang = parts.get(1).copied().filter(|l| !l.trim().is_empty()).unwrap_or("en");
                let requested = parts.get(2).copied().unwrap_or("");
                // Danh sách phụ đề trên UI gồm cả phụ đề TỰ ĐỘNG (automatic_captions).
                // Chỉ có --write-subs thì yt-dlp bỏ qua chúng, in "There are no subtitles
                // for the requested languages" và thoát mã 0 mà không ghi tệp nào — app
                // từng báo "Đã lưu phụ đề" kèm tên thư mục. Có cả hai cờ thì yt-dlp vẫn
                // ưu tiên phụ đề thủ công khi ngôn ngữ đó có sẵn.
                cmd.arg("--write-subs")
                    .arg("--write-auto-subs")
                    .arg("--sub-langs")
                    .arg(regex::escape(lang.trim()))
                    .arg("--sub-format")
                    .arg(Self::subtitle_format_preference(requested))
                    .arg("--skip-download");
            } else if fid == "best" {
                cmd.arg("-f").arg("bestvideo+bestaudio/best");
            } else if fid.contains('+') || fid.contains('/') {
                // Biểu thức chọn format phức tạp (như bestvideo[height<=1080]+bestaudio/best[height<=1080])
                cmd.arg("-f").arg(fid);
            } else {
                cmd.arg("-f").arg(format!("{fid}+bestaudio/bestvideo+bestaudio/{fid}/best"));
            }
        } else {
            cmd.arg("-f").arg("bestvideo+bestaudio/best");
        }

        // Tùy chọn chuyển đổi Container Video (MKV, MOV, AVI, WEBM, MP4, GIF)
        let mut chosen_container: Option<String> = None;
        if !opts.is_audio {
            if let Some(ref vfmt) = opts.video_format {
                let vf = vfmt.trim().to_lowercase();
                if vf == "gif" {
                    // yt-dlp chuyển mã với `-map 0` nên giữ cả luồng tiếng mà GIF không
                    // chứa được: ffmpeg báo "Encoder not found" với MỌI video có tiếng.
                    cmd.arg("--recode-video").arg("gif");
                    cmd.arg("--ppa").arg(GIF_CONVERT_ARGS);
                    chosen_container = Some(vf);
                } else if vf == "mkv" || vf == "mov" || vf == "avi" || vf == "webm" || vf == "mp4" {
                    match Self::recode_args(&vf).filter(|_| recode_container) {
                        Some(args) => {
                            cmd.arg("--recode-video").arg(&vf);
                            cmd.arg("--ppa").arg(format!("VideoConvertor:{args}"));
                        }
                        None => {
                            cmd.arg("--remux-video").arg(&vf);
                        }
                    }
                    chosen_container = Some(vf);
                }
            }
            // Tệp fMP4 dán thẳng (.m4s — vd. luồng DASH của Bilibili) được yt-dlp lưu
            // nguyên đuôi .m4s mà trình phát thông thường không mở. Đổi vỏ sang MP4
            // (không mã hoá lại) khi người dùng chưa chọn định dạng.
            if chosen_container.is_none() && Self::is_fmp4_segment_url(&opts.url) {
                cmd.arg("--remux-video").arg("m4s>mp4");
                chosen_container = Some("mp4".to_string());
            }
        }

        // Nhúng phụ đề vào video nếu được bật. Loại `live_chat`: với video từng
        // livestream, yt-dlp coi toàn bộ chat là một "phụ đề" và tải hàng trăm MB
        // JSON, khiến lượt tải kéo dài hàng chục phút hoặc lỗi 429.
        if opts.embed_subs && !opts.is_audio && !trimmed {
            cmd.arg("--embed-subs");
            match Self::embed_sub_langs_arg(&opts.embed_sub_langs) {
                Some(langs) => {
                    // Chỉ `--embed-subs` thì yt-dlp CHỈ lấy phụ đề thủ công: video YouTube
                    // chỉ có phụ đề tự động (đa số) ra tệp không có phụ đề nào. Bật cả hai
                    // loại cho đúng ngôn ngữ đã chọn; `no-keep-subs` để yt-dlp vẫn xoá tệp
                    // .vtt sau khi nhúng (có `--write-subs` thì mặc định nó giữ lại).
                    cmd.arg("--write-subs")
                        .arg("--write-auto-subs")
                        .arg("--sub-langs")
                        .arg(langs)
                        .arg("--compat-options")
                        .arg("no-keep-subs");
                }
                None => {
                    cmd.arg("--sub-langs").arg("all,-live_chat");
                }
            }
            // WebM chỉ nhận WebVTT; json3 (định dạng đầu tiên của YouTube) không nhúng được
            cmd.arg("--sub-format").arg("vtt/srt/best");
        }

        // Nhúng thumbnail vào video nếu bật. yt-dlp chỉ nhúng được vào
        // mp4/m4v/mov/mkv; với webm/avi/gif nó báo ERROR và cả lượt tải bị tính là
        // thất bại dù video đã tải xong.
        let is_video_download = !opts.is_audio
            && !matches!(opts.format_id.as_deref(), Some(f)
                if f == "thumbnail" || f.starts_with("subtitle:") || Self::is_audio_format_id(f));
        if opts.embed_thumbnail && is_video_download {
            match chosen_container.as_deref() {
                Some(c) if !Self::container_supports_thumbnail(c) => {
                    warn!("Bỏ nhúng ảnh bìa: container {c} không hỗ trợ");
                }
                Some(_) => {
                    cmd.arg("--embed-thumbnail");
                }
                None => {
                    // Không chọn container: YouTube hay ghép VP9+Opus thành .webm.
                    // Remux riêng webm sang mkv (không mã hoá lại) để nhúng được ảnh bìa.
                    cmd.arg("--remux-video").arg("webm>mkv");
                    cmd.arg("--embed-thumbnail");
                }
            }
        }

        // Nhúng metadata & chapters (chương của video gốc sai mốc với clip đã cắt)
        if opts.embed_metadata && !opts.is_audio {
            cmd.arg("--embed-metadata");
            if !trimmed {
                cmd.arg("--embed-chapters");
            }
        }

        // Tách theo chapter
        if opts.split_chapters && !trimmed {
            cmd.arg("--split-chapters");
        }

        match cookies {
            CookieArg::File(path) => {
                cmd.arg("--cookies").arg(path);
            }
            CookieArg::Browser(browser) => {
                cmd.arg("--cookies-from-browser").arg(browser);
            }
            CookieArg::None => {}
        }

        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        cmd.kill_on_drop(true);
        cmd
    }

    /// Thực thi tiến trình tải xuống bằng yt-dlp và stream % tiến trình về UI
    pub async fn start_download(
        app_handle: AppHandle,
        db: Arc<Database>,
        opts: DownloadOptions,
    ) -> Result<DownloadResult, String> {
        // Mốc "Cắt đoạn" sai thì báo ngay, không chạy yt-dlp (xem parse_timecode)
        Self::trim_section(&opts)?;
        let ytdlp_path = Self::find_ytdlp()?;
        let dest_folder = Self::canonical_download_dir(opts.dest_dir.as_deref())?;
        let js_runtime = match BinaryManager::find_binary("node") {
            Some(node) if BinaryManager::ytdlp_supports_js_runtimes(&ytdlp_path).await => {
                Some(format!("node:{}", node.to_string_lossy()))
            }
            _ => None,
        };
        let mut cookies = Self::cookie_arg_for(&opts);
        let mut impersonate: Option<&'static str> = None;

        // Mã tác vụ: UI lọc sự kiện tiến trình theo mã này nên nhiều tệp tải
        // song song không còn ghi đè lên nhau trên cùng một thanh tiến trình.
        let task_id = opts
            .task_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let history_platform = Self::history_platform(opts.platform.as_deref(), &opts.url);

        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        Self::register_task(&task_id, Some(dest_folder.clone()), cancel_tx).await;
        if Self::is_download_cancelled(&task_id).await {
            Self::unregister_task(&task_id).await;
            return Err("Tác vụ tải đã bị hủy trong lúc khởi tạo".to_string());
        }
        let start_time = std::time::SystemTime::now();

        // yt-dlp in "Downloading N format(s): 137+140" trước khi tải, nhờ đó biết
        // chính xác sẽ có mấy lượt tải để quy đổi ra phần trăm tổng thể.
        let formats_regex = Regex::new(r"Downloading \d+ format\(s\): (\S+)").map_err(|e| e.to_string())?;

        // Nhận diện dòng tiến trình từ aria2c khi được kích hoạt:
        // Ví dụ: "[#2a3b4c 14.5MiB/45.2MiB(32%) CN:8 DL:2.4MiB ETA:12s]"
        let aria2c_regex = Regex::new(
            r"\[(?:#\w+|===)\s+([\d\.]+[A-Za-z]+)\s*/\s*([\d\.]+[A-Za-z]+)\s*\((\d+(?:\.\d+)?)%\)(?:.*?DL:([\d\.]+[A-Za-z]+))?(?:.*?ETA:([^\s\]]+))?"
        ).map_err(|e| e.to_string())?;

        let progress_emit = |payload: DownloadProgressPayload| {
            let _ = app_handle.emit("download-progress", payload);
        };
        // Chưa cài aria2c thì lượt tải chạy bộ tải mặc định (build_ytdlp_command)
        let starting_phase = if opts.use_aria2c && BinaryManager::has_binary("aria2c") {
            "Đang kết nối qua Aria2c..."
        } else {
            "Đang lấy thông tin tệp..."
        };

        // Ảnh bìa / phụ đề (--skip-download) chỉ chạy vài giây: không bắt chúng xếp
        // hàng sau các video lớn. Mọi lượt tải còn lại giữ một suất tới khi kết thúc.
        let is_side_file = matches!(
            opts.format_id.as_deref(),
            Some(f) if f == "thumbnail" || f.starts_with("subtitle:")
        );
        let _download_slot = if is_side_file {
            None
        } else {
            let slot = wait_for_download_slot(ytdlp_slots(), &mut cancel_rx, || {
                info!("[{task_id}] Đã có {MAX_CONCURRENT_YTDLP_DOWNLOADS} lượt tải đang chạy — xếp hàng chờ");
                progress_emit(DownloadProgressPayload::indeterminate(
                    &task_id,
                    "preparing",
                    &format!(
                        "Đang chờ lượt — {MAX_CONCURRENT_YTDLP_DOWNLOADS} tệp khác đang tải, tệp này sẽ tự bắt đầu ngay sau đó..."
                    ),
                ));
            })
            .await;
            if slot.is_none() {
                info!("Hủy tác vụ tải [{task_id}] khi đang xếp hàng chờ lượt");
                progress_emit(DownloadProgressPayload {
                    message: Some("Đã hủy trước khi bắt đầu tải".to_string()),
                    ..DownloadProgressPayload::new(&task_id, 0.0, "cancelled", "Đã hủy tải xuống")
                });
                Self::unregister_task(&task_id).await;
                return Err("Tác vụ tải đã bị hủy".to_string());
            }
            slot
        };

        progress_emit(DownloadProgressPayload::new(&task_id, 0.0, "preparing", starting_phase));

        // Tối đa 96% dành cho giai đoạn tải, 4% còn lại cho ghép/hậu xử lý
        const DOWNLOAD_SHARE: f64 = 96.0;

        // yt-dlp gọi progress hook sau MỖI khối dữ liệu; với `--newline` trên mạng
        // nhanh là hàng trăm dòng/giây. Mỗi dòng là một sự kiện IPC + một lần React
        // render, nhân với số video tải song song thì UI giật và CPU tăng vọt.
        const PROGRESS_EMIT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);

        // Lượt chạy lại chỉ có khi lượt trước thất bại vì không đọc được cookie của
        // trình duyệt (chạy lại không cookie), hoặc vì trang Facebook đã đổi (chạy lại
        // giả dạng Firefox) — mỗi kiểu tối đa một lần. Trước đây lỗi cookie (trình duyệt
        // "Chưa cài", DB cookie bị trình duyệt đang mở khoá, mã hoá DPAPI trên Windows...)
        // làm MỌI lượt tải thất bại kể cả nội dung công khai, kèm thông báo sai là "cần
        // đăng nhập". Engine bóc tách (Python) vốn đã tự thử lại như vậy.
        // Lỗi của lượt chưa giả dạng: thiếu curl_cffi thì báo lỗi này thay cho traceback.
        // Đổi vỏ sang định dạng đã chọn thất bại (codec không hợp) thì chạy lại một lần với
        // chuyển mã: tệp gốc đã tải xong nên yt-dlp chỉ chạy lại bước hậu xử lý.
        let mut stderr_before_impersonation: Option<Vec<String>> = None;
        let mut recode_container = false;
        let (status, collected_stderr, downloaded_file_path, printed_final_path, overall_percent) = loop {
            let mut cmd = Self::build_ytdlp_command(
                &ytdlp_path,
                &dest_folder,
                &opts,
                js_runtime.as_deref(),
                &cookies,
                impersonate,
                recode_container,
            );

            info!("Bắt đầu tải tệp với yt-dlp [{task_id}]: {}", opts.url);
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    Self::unregister_task(&task_id).await;
                    return Err(format!("Không thể khởi chạy yt-dlp: {e}"));
                }
            };

            let child_pid = child.id();
            if let Some(pid) = child_pid {
                Self::register_pid(&task_id, pid).await;
            }

            let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
                let _ = child.kill().await;
                Self::unregister_task(&task_id).await;
                return Err("Không thể đọc đầu ra của yt-dlp".to_string());
            };

            // stderr PHẢI được đọc song song. Trước đây ống stderr được mở nhưng không
            // ai đọc: yt-dlp ghi đầy bộ đệm ~64KB rồi bị chặn vĩnh viễn — đây là
            // nguyên nhân các luồng tải "đứng hình" và cuối cùng báo lỗi.
            let stderr_lines: Arc<AsyncMutex<Vec<String>>> = Arc::new(AsyncMutex::new(Vec::new()));
            let stderr_sink = Arc::clone(&stderr_lines);
            let stderr_task = tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim().to_string();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let mut buf = stderr_sink.lock().await;
                    // Chỉ giữ phần cuối để thông báo lỗi ngắn gọn và không phình bộ nhớ
                    if buf.len() >= 60 {
                        buf.remove(0);
                    }
                    buf.push(trimmed);
                }
            });

            let mut reader = BufReader::new(stdout).lines();

            // Phần trăm chỉ đi tiến, không bao giờ lùi: trước đây mỗi luồng (video rồi
            // audio) đều chạy 0→100% nên thanh tiến trình tụt về 0 giữa chừng.
            let mut overall_percent = 0.0_f64;
            let mut expected_passes = 1usize;
            let mut pass_index = 0usize;
            let mut current_format: Option<String> = None;
            let mut downloaded_file_path: Option<String> = None;
            let mut printed_final_path: Option<String> = None;
            let mut is_cancelled = false;
            let mut last_progress_emit: Option<std::time::Instant> = None;
            let mut last_emitted_pass = usize::MAX;
            // Tệp ffmpeg đang ghi ở bước đổi vỏ / chuyển mã, khi đó là bước hậu xử lý cuối
            // cùng đã bắt đầu (bước sau chạy tới nghĩa là nó đã xong).
            let mut conversion_output: Option<PathBuf> = None;

            loop {
                tokio::select! {
                    _ = &mut cancel_rx => {
                        info!("Nhận được lệnh hủy tác vụ yt-dlp [{task_id}]");
                        is_cancelled = true;
                        break;
                    }
                    line_res = reader.next_line() => {
                        let line = match line_res {
                            Ok(Some(l)) => l,
                            Ok(None) => break,
                            Err(e) => {
                                warn!("Lỗi đọc stdout của yt-dlp: {e}");
                                break;
                            }
                        };

                        if let Some(rest) = line.strip_prefix("download-progress:") {
                            let p = Self::parse_ytdlp_progress(rest);

                            // Đổi format_id nghĩa là yt-dlp đã chuyển sang lượt tải kế tiếp
                            if !p.format_id.is_empty() {
                                match current_format {
                                    Some(ref f) if f == &p.format_id => {}
                                    Some(_) => {
                                        pass_index = (pass_index + 1).min(expected_passes.saturating_sub(1));
                                        current_format = Some(p.format_id.clone());
                                    }
                                    None => current_format = Some(p.format_id.clone()),
                                }
                            }

                            // Máy chủ không báo dung lượng (thiếu Content-Length) thì yt-dlp vẫn
                            // in "0.0%" suốt lượt tải nên thanh tiến trình đứng im ở 0; nay báo
                            // UI chạy dạng "chưa rõ tiến độ".
                            let percent_known = p.percent.is_some();
                            let pass_percent = p.percent.unwrap_or(0.0);

                            let raw = Self::weighted_percent(pass_index, expected_passes, pass_percent);
                            overall_percent = overall_percent.max(raw).clamp(0.0, DOWNLOAD_SHARE);

                            let due = last_progress_emit
                                .map(|t| t.elapsed() >= PROGRESS_EMIT_INTERVAL)
                                .unwrap_or(true);
                            if !due && pass_percent < 100.0 && last_emitted_pass == pass_index {
                                continue;
                            }
                            last_progress_emit = Some(std::time::Instant::now());
                            last_emitted_pass = pass_index;

                            let mut phase = if expected_passes > 1 {
                                format!("Đang tải luồng {}/{}", pass_index + 1, expected_passes)
                            } else {
                                "Đang tải dữ liệu".to_string()
                            };
                            // Không có phần trăm thì ít nhất cho thấy dữ liệu vẫn đang về
                            if !percent_known && !p.downloaded.is_empty() {
                                phase = format!("{phase} (đã nhận {})", p.downloaded);
                            }

                            progress_emit(DownloadProgressPayload {
                                id: task_id.clone(),
                                percent: overall_percent,
                                speed: p.speed,
                                eta: p.eta,
                                status: "downloading".to_string(),
                                phase,
                                file_path: None,
                                message: None,
                                is_indeterminate: !percent_known,
                            });
                            continue;
                        }

                        // Bắt và parse output tiến trình của aria2c nếu có
                        if let Some(aria_p) = Self::parse_aria2c_progress(&aria2c_regex, &line) {
                            let raw = Self::weighted_percent(pass_index, expected_passes, aria_p.percent);
                            overall_percent = overall_percent.max(raw).clamp(0.0, DOWNLOAD_SHARE);

                            let phase = if expected_passes > 1 {
                                format!(
                                    "Đang tải qua Aria2c luồng {}/{} ({}/{})",
                                    pass_index + 1,
                                    expected_passes,
                                    aria_p.downloaded,
                                    aria_p.total
                                )
                            } else {
                                format!(
                                    "Đang tải qua Aria2c ({}/{})",
                                    aria_p.downloaded, aria_p.total
                                )
                            };

                            progress_emit(DownloadProgressPayload {
                                id: task_id.clone(),
                                percent: overall_percent,
                                speed: aria_p.speed,
                                eta: aria_p.eta,
                                status: "downloading".to_string(),
                                phase,
                                file_path: None,
                                message: None,
                                is_indeterminate: false,
                            });
                            continue;
                        }

                        if let Some(n) = Self::parse_expected_passes(&formats_regex, &line) {
                            expected_passes = n;
                            pass_index = 0;
                            continue;
                        }

                        if let Some(rest) = line.strip_prefix("[download] Destination: ") {
                            let path_str = rest.trim().trim_matches('"').to_string();
                            Self::record_file_path(&task_id, PathBuf::from(&path_str)).await;
                            if opts.use_aria2c && downloaded_file_path.is_some() && pass_index + 1 < expected_passes {
                                pass_index += 1;
                            }
                            downloaded_file_path = Some(path_str);
                            continue;
                        }

                        if let Some(rest) = line.strip_prefix("[ExtractAudio] Destination: ") {
                            let path_str = rest.trim().trim_matches('"').to_string();
                            Self::record_file_path(&task_id, PathBuf::from(&path_str)).await;
                            downloaded_file_path = Some(path_str);
                            continue;
                        }

                        if let Some(rest) = line.strip_prefix("[Merger] Merging formats into ") {
                            let path_str = rest.trim().trim_matches('"').to_string();
                            Self::record_file_path(&task_id, PathBuf::from(&path_str)).await;
                            downloaded_file_path = Some(path_str);
                            overall_percent = overall_percent.max(DOWNLOAD_SHARE);
                            progress_emit(DownloadProgressPayload {
                                id: task_id.clone(),
                                percent: overall_percent,
                                speed: String::new(),
                                eta: String::new(),
                                status: "processing".to_string(),
                                phase: "Đang ghép hình và tiếng qua FFmpeg...".to_string(),
                                file_path: None,
                                message: None,
                                is_indeterminate: false,
                            });
                            continue;
                        }

                        // Các bước hậu xử lý còn lại — báo đúng trạng thái thay vì đoán theo %
                        if let Some(phase) = Self::postprocess_phase(&line) {
                            conversion_output = Self::conversion_destination(&line);
                            overall_percent = overall_percent.max(DOWNLOAD_SHARE);
                            progress_emit(DownloadProgressPayload {
                                id: task_id.clone(),
                                percent: overall_percent,
                                speed: String::new(),
                                eta: String::new(),
                                status: "processing".to_string(),
                                phase: phase.to_string(),
                                file_path: None,
                                message: None,
                                is_indeterminate: false,
                            });
                            continue;
                        }

                        if line.contains("Writing video thumbnail")
                            || line.contains("Writing video subtitles to:")
                            || line.contains("[Thumbnails] Writing thumbnail to:")
                        {
                            if let Some(path) = Self::path_after_to(&line) {
                                Self::record_file_path(&task_id, PathBuf::from(&path)).await;
                                downloaded_file_path = Some(path);
                            }
                            continue;
                        }

                        if let Some(converted) = Self::converted_thumbnail_path(&line) {
                            Self::record_file_path(&task_id, converted.clone()).await;
                            downloaded_file_path = Some(converted.to_string_lossy().to_string());
                            continue;
                        }

                        // Dòng trần còn lại là kết quả của `--print after_move:filepath`,
                        // tức đường dẫn cuối cùng sau khi đã merge/remux xong.
                        let candidate = line.trim().trim_matches('"');
                        if !candidate.is_empty() && Path::new(candidate).is_absolute() {
                            Self::record_file_path(&task_id, PathBuf::from(candidate)).await;
                            printed_final_path = Some(candidate.to_string());
                        }
                    }
                }
            }

            let status = if is_cancelled {
                None
            } else {
                tokio::select! {
                    _ = &mut cancel_rx => {
                        is_cancelled = true;
                        None
                    }
                    res = child.wait() => Some(res),
                }
            };
            let status = match status {
                Some(Err(e)) => {
                    Self::unregister_task(&task_id).await;
                    return Err(format!("Lỗi chờ yt-dlp: {e}"));
                }
                Some(Ok(st)) => Some(st),
                None => None,
            };

            if is_cancelled {
                info!("Hủy tác vụ tải yt-dlp [{task_id}], dừng tiến trình và xoá sạch tệp dở dang...");
                if let Some(pid) = child.id() {
                    kill_process_tree(pid);
                }
                let _ = child.kill().await;
                let _ = child.wait().await;
                let _ = stderr_task.await;

                let mut known = Vec::new();
                // Đọc nốt stdout còn trong ống: dòng "Destination:" của tệp đang tải có
                // thể chưa kịp xử lý lúc bấm Huỷ. Không quét mù mọi .part trong thư mục
                // nữa vì sẽ xoá nhầm tệp của lượt tải song song khác.
                let drain = async {
                    while let Ok(Some(l)) = reader.next_line().await {
                        if let Some(rest) = l.strip_prefix("[download] Destination: ") {
                            known.push(PathBuf::from(rest.trim().trim_matches('"')));
                        }
                    }
                };
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), drain).await;
                if let Some(ref p) = downloaded_file_path {
                    known.push(PathBuf::from(p));
                }
                if let Some(ref p) = printed_final_path {
                    known.push(PathBuf::from(p));
                }
                cleanup_task_files(Some(&dest_folder), &known, &[], start_time);

                progress_emit(DownloadProgressPayload {
                    id: task_id.clone(),
                    percent: 0.0,
                    speed: String::new(),
                    eta: String::new(),
                    status: "cancelled".to_string(),
                    phase: "Đã hủy tải xuống".to_string(),
                    file_path: None,
                    message: Some("Đã hủy tải xuống và xoá sạch tệp dở dang".to_string()),
                    is_indeterminate: false,
                });

                db.record_download_history(
                    &opts.device_id,
                    opts.title.as_deref().unwrap_or("Untitled"),
                    "cancelled_download",
                    &history_platform,
                    None,
                    None,
                    "cancelled",
                    Some("Người dùng đã hủy tải xuống"),
                    opts.client_ip.as_deref(),
                ).await;

                Self::unregister_task(&task_id).await;
                return Err("Tác vụ tải đã bị hủy".to_string());
            }

            let status = status.expect("đã xử lý trường hợp huỷ ở trên");
            let _ = stderr_task.await;
            let collected_stderr = stderr_lines.lock().await.clone();

            if !status.success()
                && matches!(cookies, CookieArg::Browser(_))
                && Self::is_browser_cookie_failure(&collected_stderr)
            {
                warn!(
                    "[{task_id}] yt-dlp không đọc được cookie trình duyệt ({}) — thử lại không dùng cookie",
                    collected_stderr.last().map(String::as_str).unwrap_or("")
                );
                progress_emit(DownloadProgressPayload::new(
                    &task_id,
                    0.0,
                    "preparing",
                    "Không đọc được cookie của trình duyệt — đang thử lại không dùng cookie...",
                ));
                // Tiến trình cũ đã thoát: gỡ PID của nó để lệnh Huỷ sau này không kill
                // nhầm một tiến trình khác được hệ điều hành cấp lại đúng PID đó.
                if let Some(pid) = child_pid {
                    Self::unregister_pid(&task_id, pid).await;
                }
                cookies = CookieArg::None;
                continue;
            }

            if !status.success() && impersonate.is_none() {
                if let Some(target) = Self::impersonation_target_for(&opts.url, &collected_stderr) {
                    warn!(
                        "[{task_id}] yt-dlp không đọc được trang ({}) — thử lại giả dạng trình duyệt {target}",
                        collected_stderr.last().map(String::as_str).unwrap_or("")
                    );
                    progress_emit(DownloadProgressPayload::new(
                        &task_id,
                        0.0,
                        "preparing",
                        "Facebook vừa đổi cách tải dữ liệu — đang thử lại giả dạng trình duyệt Firefox...",
                    ));
                    if let Some(pid) = child_pid {
                        Self::unregister_pid(&task_id, pid).await;
                    }
                    impersonate = Some(target);
                    stderr_before_impersonation = Some(collected_stderr);
                    continue;
                }
            }

            if !status.success() && Self::is_postprocess_failure(&collected_stderr) {
                if let Some(broken) = conversion_output.filter(|p| p.starts_with(&dest_folder)) {
                    // Tệp ffmpeg ghi dở (vài trăm byte, không có luồng nào). Để lại thì lượt
                    // tải sau yt-dlp thấy "has already been downloaded" và app báo xong một
                    // tệp hỏng.
                    let _ = std::fs::remove_file(&broken);
                    if !recode_container {
                        if let Some(container) = Self::remux_fallback_container(&opts) {
                            warn!(
                                "[{task_id}] Không đổi vỏ được sang {container} ({}) — chuyển mã lại",
                                collected_stderr.last().map(String::as_str).unwrap_or("")
                            );
                            progress_emit(DownloadProgressPayload::indeterminate(
                                &task_id,
                                "processing",
                                &format!(
                                    "Codec gốc không đặt được vào {} — đang chuyển mã (mất thêm thời gian)...",
                                    container.to_uppercase()
                                ),
                            ));
                            if let Some(pid) = child_pid {
                                Self::unregister_pid(&task_id, pid).await;
                            }
                            recode_container = true;
                            continue;
                        }
                    }
                }
            }

            break (status, collected_stderr, downloaded_file_path, printed_final_path, overall_percent);
        };

        // Lượt giả dạng không chạy được vì thiếu curl_cffi: lỗi đáng báo là lỗi của trang
        // ở lượt trước, kèm cách cài — không phải traceback "Impersonate target ...".
        let impersonation_missing = !status.success()
            && impersonate.is_some()
            && Self::is_impersonation_unavailable(&collected_stderr);
        let collected_stderr = match stderr_before_impersonation {
            Some(before) if impersonation_missing => before,
            _ => collected_stderr,
        };

        let media_file_exists = printed_final_path
            .as_deref()
            .or(downloaded_file_path.as_deref())
            .map(|p| Path::new(p).is_file())
            .unwrap_or(false);
        let thumbnail_only_failure = !status.success()
            && media_file_exists
            && Self::is_thumbnail_embed_only_failure(&collected_stderr);
        if thumbnail_only_failure {
            warn!("[{task_id}] Tệp đã tải xong nhưng không nhúng được ảnh bìa — vẫn tính là thành công");
        }

        // Tải ảnh bìa / phụ đề (--skip-download): yt-dlp thoát mã 0 cả khi KHÔNG ghi
        // được tệp nào, nên phải kiểm tra tệp thật. Trước đây khi đó app báo "Đã lưu"
        // kèm tên thư mục tải và ghi lịch sử là thành công.
        let side_file_label = match opts.format_id.as_deref() {
            Some("thumbnail") => Some("ảnh bìa"),
            Some(f) if f.starts_with("subtitle:") => Some("phụ đề"),
            _ => None,
        };
        let side_file_written = downloaded_file_path
            .as_deref()
            .map(|p| Path::new(p).is_file())
            .unwrap_or(false);

        let failure = if !status.success() && !thumbnail_only_failure {
            // Báo đúng nguyên nhân từ yt-dlp thay vì một câu chung chung
            let detail = Self::summarize_ytdlp_error(&collected_stderr);
            Some(if impersonation_missing {
                Self::impersonation_missing_message(&detail)
            } else if detail.is_empty() {
                format!("Tải thất bại (yt-dlp kết thúc với mã {})", status.code().unwrap_or(-1))
            } else {
                detail
            })
        } else if let (Some(label), false) = (side_file_label, side_file_written) {
            Some(if label == "phụ đề" {
                "Video không có phụ đề cho ngôn ngữ đã chọn — yt-dlp không ghi được tệp phụ đề nào.".to_string()
            } else {
                "Không tìm thấy ảnh bìa để tải cho liên kết này.".to_string()
            })
        } else {
            None
        };

        if let Some(err_msg) = failure {
            Self::unregister_task(&task_id).await;

            progress_emit(DownloadProgressPayload {
                id: task_id.clone(),
                percent: overall_percent,
                speed: String::new(),
                eta: String::new(),
                status: "error".to_string(),
                phase: "Tải thất bại".to_string(),
                file_path: None,
                message: Some(err_msg.clone()),
                is_indeterminate: false,
            });

            // Ghi nhận lỗi vào DB
            db.record_download_history(
                &opts.device_id,
                opts.title.as_deref().unwrap_or("Untitled"),
                "failed_download",
                &history_platform,
                None,
                None,
                "failed",
                Some(&err_msg),
                opts.client_ip.as_deref(),
            ).await;

            return Err(err_msg);
        }

        // `after_move:filepath` là đường dẫn chuẩn nhất; chỉ lùi về tên file tạm
        // khi yt-dlp không in ra (ví dụ khi dùng --skip-download).
        let final_path = printed_final_path
            .or(downloaded_file_path)
            .unwrap_or_else(|| dest_folder.to_string_lossy().to_string());
        let file_name = Path::new(&final_path)
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_else(|| "media_download".to_string());
        let file_size = std::fs::metadata(&final_path).map(|m| m.len() as i64).ok();

        // Chỉ báo hoàn tất sau khi tiến trình đã kết thúc thành công và có đường dẫn
        progress_emit(DownloadProgressPayload {
            id: task_id.clone(),
            percent: 100.0,
            speed: String::new(),
            eta: String::new(),
            status: "completed".to_string(),
            phase: "Hoàn tất".to_string(),
            file_path: Some(final_path.clone()),
            message: None,
            is_indeterminate: false,
        });

        // Ghi nhận lịch sử tải thành công vào SQLite cục bộ
        db.record_download_history(
            &opts.device_id,
            opts.title.as_deref().unwrap_or(&file_name),
            &file_name,
            &history_platform,
            file_size,
            None,
            "success",
            None,
            opts.client_ip.as_deref(),
        ).await;

        Self::unregister_task(&task_id).await;

        Ok(DownloadResult {
            success: true,
            file_path: Some(final_path),
            file_name: Some(file_name),
            message: "Tải xuống thành công và lưu trực tiếp vào máy tính!".to_string(),
        })
    }

    /// Mốc "Cắt đoạn" → số giây. Nhận "90", "1:30", "01:02:03", "1:30.5"; trống → `Ok(None)`.
    /// Trước đây chuỗi bất kỳ được chuyển thẳng cho yt-dlp: gõ "1p30" nhận lỗi cú pháp
    /// của yt-dlp, còn mốc ngược (30 → 10) ra tệp 0 luồng mà app vẫn báo "Hoàn tất".
    fn parse_timecode(raw: Option<&str>) -> Result<Option<f64>, ()> {
        let s = match raw.map(str::trim) {
            Some(s) if !s.is_empty() => s,
            _ => return Ok(None),
        };
        let parts: Vec<&str> = s.split(':').map(str::trim).collect();
        if parts.len() > 3 {
            return Err(());
        }
        let mut total = 0.0_f64;
        for (i, part) in parts.iter().enumerate() {
            let is_last = i + 1 == parts.len();
            let well_formed = !part.is_empty()
                && part.chars().all(|c| c.is_ascii_digit() || (is_last && c == '.'))
                && part.matches('.').count() <= 1
                && !part.starts_with('.');
            let value: f64 = if well_formed { part.parse().map_err(|_| ())? } else { return Err(()) };
            // Phút / giây sau dấu ":" đầu tiên phải dưới 60 ("1:75" là gõ nhầm)
            if i > 0 && value >= 60.0 {
                return Err(());
            }
            total = total * 60.0 + value;
        }
        Ok(Some(total))
    }

    /// Giá trị `--download-sections` cho mốc "Cắt đoạn" (`*đầu-cuối`, tính bằng giây), hoặc
    /// `Ok(None)` khi không cắt. `Err` là câu báo lỗi cho người dùng.
    fn trim_section(opts: &DownloadOptions) -> Result<Option<String>, String> {
        let invalid = |which: &str, raw: Option<&str>| {
            format!(
                "Mốc {which} \"{}\" không hợp lệ — hãy nhập dạng 90 (giây), 1:30 hoặc 01:02:03.",
                raw.unwrap_or("").trim()
            )
        };
        let start = Self::parse_timecode(opts.start_time.as_deref())
            .map_err(|_| invalid("bắt đầu", opts.start_time.as_deref()))?;
        let end = Self::parse_timecode(opts.end_time.as_deref())
            .map_err(|_| invalid("kết thúc", opts.end_time.as_deref()))?;
        let start_secs = start.unwrap_or(0.0);
        match end {
            Some(e) if e <= start_secs => {
                Err("Mốc kết thúc của đoạn cắt phải sau mốc bắt đầu.".to_string())
            }
            Some(e) => Ok(Some(format!("*{start_secs}-{e}"))),
            // Chỉ có mốc bắt đầu 0 (hoặc không có mốc nào) = tải nguyên video
            None if start_secs > 0.0 => Ok(Some(format!("*{start_secs}-inf"))),
            None => Ok(None),
        }
    }

    /// Container sẽ đổi vỏ (`--remux-video`) mà khi codec gốc không hợp thì phải chuyển mã.
    ///
    /// Đổi vỏ chỉ chép nguyên luồng: WebM không chứa được H.264/AAC (TikTok, Facebook,
    /// Instagram, X... đều là H.264), MOV không chứa được VP9/AV1/Opus (YouTube từ 1080p).
    /// Trước đây cả lượt tải thất bại ở bước cuối với "Error opening output files".
    fn remux_fallback_container(opts: &DownloadOptions) -> Option<String> {
        if opts.is_audio {
            return None;
        }
        let vf = opts.video_format.as_deref()?.trim().to_lowercase();
        Self::recode_args(&vf).map(|_| vf)
    }

    /// Tham số ffmpeg khi phải chuyển mã sang `container`. Mặc định của ffmpeg cho WebM là
    /// VP9 256 kbit/s ở chế độ chậm nhất (mờ và lâu); `yuv420p` để QuickTime / iPhone mở được.
    fn recode_args(container: &str) -> Option<&'static str> {
        match container {
            "webm" => Some("-crf 32 -b:v 0 -deadline realtime -cpu-used 8 -row-mt 1"),
            "mp4" | "mov" => Some("-preset veryfast -crf 20 -pix_fmt yuv420p"),
            _ => None,
        }
    }

    /// `--sub-langs` cho phụ đề nhúng: đúng các ngôn ngữ giao diện gửi (tối đa 4), đã
    /// escape vì yt-dlp coi mỗi mục là regex. None = không chọn ngôn ngữ nào.
    fn embed_sub_langs_arg(langs: &[String]) -> Option<String> {
        let mut picked: Vec<String> = Vec::new();
        for lang in langs.iter().map(|l| l.trim()) {
            if lang.is_empty() || lang == "live_chat" || picked.iter().any(|p| p == &regex::escape(lang)) {
                continue;
            }
            picked.push(regex::escape(lang));
            if picked.len() >= 4 {
                break;
            }
        }
        (!picked.is_empty()).then(|| picked.join(","))
    }

    /// Tệp đích của bước đổi vỏ / chuyển mã video:
    /// `[VideoRemuxer] Remuxing video from mp4 to webm; Destination: <path>`.
    fn conversion_destination(line: &str) -> Option<PathBuf> {
        if !(line.starts_with("[VideoRemuxer]") || line.starts_with("[VideoConvertor]")) {
            return None;
        }
        let (_, path) = line.split_once("; Destination: ")?;
        let path = path.trim().trim_matches('"');
        (!path.is_empty()).then(|| PathBuf::from(path))
    }

    /// yt-dlp thất bại ở bước hậu xử lý (ffmpeg), không phải ở bước tải.
    fn is_postprocess_failure(stderr_lines: &[String]) -> bool {
        stderr_lines
            .iter()
            .any(|l| l.starts_with("ERROR:") && l.to_lowercase().contains("postprocessing"))
    }

    /// Thứ tự ưu tiên `--sub-format`. Định dạng đầu tiên YouTube liệt kê là json3 —
    /// định dạng nội bộ mà trình phát không đọc được — nên chỉ giữ yêu cầu của UI khi
    /// đó là định dạng phụ đề văn bản thông dụng.
    fn subtitle_format_preference(requested: &str) -> String {
        let requested = requested.trim().to_ascii_lowercase();
        match requested.as_str() {
            "vtt" => "vtt/srt/best".to_string(),
            "ass" | "ssa" | "lrc" => format!("{requested}/srt/vtt/best"),
            _ => "srt/vtt/best".to_string(),
        }
    }

    /// Đường dẫn trong dòng "... to: <path>" của yt-dlp ("Writing video subtitles to:",
    /// "Writing video thumbnail 41 to:"). Không dùng ": " cuối cùng vì thư mục tải có
    /// thể chứa dấu hai chấm.
    fn path_after_to(line: &str) -> Option<String> {
        let (_, rest) = line.split_once(" to: ").or_else(|| line.rsplit_once(": "))?;
        let path = rest.trim().trim_matches('"');
        (!path.is_empty()).then(|| path.to_string())
    }

    /// `[ThumbnailsConvertor] Converting thumbnail "<path>.webp" to jpg` → `<path>.jpg`.
    /// yt-dlp xoá tệp gốc sau khi chuyển, nên phải theo đường dẫn mới.
    fn converted_thumbnail_path(line: &str) -> Option<PathBuf> {
        let rest = line.strip_prefix("[ThumbnailsConvertor] Converting thumbnail \"")?;
        let (source, ext) = rest.rsplit_once("\" to ")?;
        let ext = ext.trim();
        if source.is_empty() || ext.is_empty() {
            return None;
        }
        Some(Path::new(source).with_extension(ext))
    }

    /// format_id do UI gửi lên để yêu cầu tách âm thanh (vd "mp3", "flac_best").
    fn is_audio_format_id(fid: &str) -> bool {
        ["mp3", "m4a", "flac", "opus", "ogg", "wav", "alac"]
            .iter()
            .any(|p| fid.starts_with(p))
    }

    /// (--audio-format, --audio-quality) cho một lượt tách âm thanh.
    ///
    /// Ưu tiên giá trị UI gửi riêng, sau đó tới format_id kiểu "mp3_320k",
    /// "flac_lossless", "m4a_aac"... do engine bóc tách trả về. `--audio-quality`
    /// nhận thẳng bitrate ("320K") hoặc mức VBR ("0" = tốt nhất).
    fn audio_target(
        audio_format: Option<&str>,
        audio_bitrate: Option<&str>,
        format_id: Option<&str>,
    ) -> (&'static str, String) {
        let source = audio_format
            .filter(|f| !f.trim().is_empty())
            .or(format_id)
            .unwrap_or("mp3")
            .to_lowercase();
        let fmt = if source.contains("flac") {
            "flac"
        } else if source.contains("opus") {
            "opus"
        } else if source.contains("ogg") || source.contains("vorbis") {
            "vorbis"
        } else if source.contains("wav") {
            "wav"
        } else if source.contains("alac") {
            "alac"
        } else if source.contains("m4a") || source.contains("aac") {
            "m4a"
        } else {
            "mp3"
        };

        // "320", "320k", "320kbps" hoặc phần sau "_" của format_id ("mp3_320k" →
        // 320). Không gom mọi chữ số: "mp3_320k" sẽ thành 3320.
        let bitrate_digits = |raw: &str| -> Option<u32> {
            let tail = raw.rsplit('_').next().unwrap_or(raw).trim();
            let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u32>().ok().filter(|kbps| (32..=512).contains(kbps))
        };
        let kbps = audio_bitrate
            .and_then(bitrate_digits)
            .or_else(|| format_id.and_then(bitrate_digits))
            .or(match format_id {
                Some(f) if f.starts_with("m4a") => Some(256),
                Some(f) if f.starts_with("ogg") => Some(192),
                _ => None,
            });
        let quality = match (fmt, kbps) {
            // Định dạng lossless bỏ qua bitrate
            ("flac" | "wav" | "alac", _) => "0".to_string(),
            (_, Some(k)) => format!("{k}K"),
            _ => "0".to_string(),
        };
        (fmt, quality)
    }

    /// Các container/định dạng yt-dlp nhúng được ảnh bìa (xem EmbedThumbnailPP).
    fn container_supports_thumbnail(ext: &str) -> bool {
        // Không có "mov": yt-dlp báo đã nhúng nhưng tệp MOV ra không có ảnh bìa (mutagen
        // lỗi với brand "qt", ffmpeg bỏ luồng ảnh) — đo với yt-dlp 2026.10.21.
        matches!(
            ext,
            "mp3" | "mkv" | "mka" | "m4a" | "alac" | "mp4" | "m4v" | "ogg" | "vorbis" | "opus" | "flac"
        )
    }

    /// yt-dlp thoát mã lỗi khi CHỈ bước nhúng ảnh bìa hỏng (thiếu mutagen cho
    /// opus/flac/ogg, container không hỗ trợ...) dù tệp media đã tải xong.
    /// Nhận diện trường hợp này để không báo thất bại oan cho người dùng.
    fn is_thumbnail_embed_only_failure(stderr_lines: &[String]) -> bool {
        let errors: Vec<&String> = stderr_lines
            .iter()
            .filter(|l| l.starts_with("ERROR:"))
            .collect();
        !errors.is_empty()
            && errors.iter().all(|l| {
                let lower = l.to_lowercase();
                lower.contains("postprocessing")
                    && (lower.contains("thumbnail") || lower.contains("mutagen"))
            })
    }

    /// Tách phần sau tiền tố `download-progress:` thành các trường:
    /// `phần trăm|tốc độ|ETA|format_id|đã nhận|tổng byte`. yt-dlp in "Unknown",
    /// "N/A" hoặc "NA" cho giá trị chưa đo được, tất cả được quy về chuỗi rỗng.
    ///
    /// Không biết tổng dung lượng thì yt-dlp KHÔNG in "N/A%" mà in "0.0%" (nó
    /// định dạng `False` thành số), nên phải dựa vào trường tổng byte để biết
    /// phần trăm có ý nghĩa hay không. Riêng dòng kết thúc lượt (100%) luôn đúng.
    pub fn parse_ytdlp_progress(rest: &str) -> YtdlpProgressLine {
        let parts: Vec<&str> = rest.split('|').collect();
        let field = |i: usize| {
            let t = parts.get(i).copied().unwrap_or("").trim();
            if t.is_empty() || t.starts_with("Unknown") || t == "N/A" || t == "NA" {
                String::new()
            } else {
                t.to_string()
            }
        };
        let total_known = !field(5).is_empty();
        let percent = parts
            .first()
            .and_then(|v| v.trim().strip_suffix('%'))
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && (total_known || *v >= 100.0))
            .map(|v| v.clamp(0.0, 100.0));

        YtdlpProgressLine {
            percent,
            speed: field(1),
            eta: field(2),
            format_id: field(3),
            downloaded: field(4),
        }
    }

    /// Đọc dòng `[info] ...: Downloading N format(s): 137+140` để biết yt-dlp sẽ
    /// chạy mấy lượt tải. Nhờ đó phần trăm tổng thể phản ánh đúng thực tế thay vì
    /// đoán mò từ tuỳ chọn định dạng.
    fn parse_expected_passes(re: &Regex, line: &str) -> Option<usize> {
        let spec = re.captures(line)?.get(1)?.as_str();
        Some(spec.split('+').filter(|s| !s.is_empty()).count().max(1))
    }

    /// Trích xuất tiến trình tải từ output định kỳ của aria2c:
    /// Ví dụ: "[#2a3b4c 14.5MiB/45.2MiB(32%) CN:8 DL:2.4MiB ETA:12s]"
    pub fn parse_aria2c_progress(regex: &Regex, line: &str) -> Option<Aria2cProgress> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }

        // Nếu line chứa ký tự \r do aria2c in-place console update, lấy mẩu cuối cùng
        let target = line
            .split('\r')
            .map(|s| s.trim())
            .rfind(|s| !s.is_empty())
            .unwrap_or(trimmed);

        let caps = regex.captures(target)?;
        let downloaded = caps.get(1)?.as_str().to_string();
        let total = caps.get(2)?.as_str().to_string();
        let percent: f64 = caps.get(3)?.as_str().parse().ok()?;
        let speed = caps
            .get(4)
            .map(|m| {
                let s = m.as_str();
                if s.ends_with("/s") {
                    s.to_string()
                } else {
                    format!("{s}/s")
                }
            })
            .unwrap_or_default();
        let eta = caps
            .get(5)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();

        Some(Aria2cProgress {
            percent: percent.clamp(0.0, 100.0),
            speed,
            eta,
            downloaded,
            total,
        })
    }

    /// Quy đổi phần trăm của một lượt tải thành phần trăm tổng thể.
    ///
    /// yt-dlp tải video rồi tải audio, mỗi lượt chạy 0→100%. Nếu đưa thẳng lên UI
    /// thì thanh tiến trình đầy rồi tụt về 0. Hàm này trải các lượt lên một dải
    /// chung 0..DOWNLOAD_SHARE, phần còn lại dành cho bước ghép tệp.
    fn weighted_percent(pass_index: usize, expected_passes: usize, pass_percent: f64) -> f64 {
        const DOWNLOAD_SHARE: f64 = 96.0;
        let passes = expected_passes.max(1) as f64;
        let index = (pass_index as f64).min(passes - 1.0);
        let fraction = pass_percent.clamp(0.0, 100.0) / 100.0;
        ((index + fraction) / passes * DOWNLOAD_SHARE).clamp(0.0, DOWNLOAD_SHARE)
    }

    /// Nhận diện bước hậu xử lý của yt-dlp để UI hiển thị đúng việc đang chạy
    fn postprocess_phase(line: &str) -> Option<&'static str> {
        const PHASES: &[(&str, &str)] = &[
            ("[ExtractAudio]", "Đang tách âm thanh..."),
            ("[VideoConvertor]", "Đang chuyển đổi định dạng video..."),
            ("[VideoRemuxer]", "Đang đóng gói lại container..."),
            ("[EmbedThumbnail]", "Đang nhúng ảnh bìa..."),
            ("[Metadata]", "Đang ghi metadata..."),
            ("[EmbedSubtitle]", "Đang nhúng phụ đề..."),
            ("[SponsorBlock]", "Đang xử lý SponsorBlock..."),
            ("[ModifyChapters]", "Đang cắt bỏ đoạn được đánh dấu..."),
            ("[SplitChapters]", "Đang tách theo chương..."),
            ("[FixupM3u8]", "Đang sửa luồng M3U8..."),
            ("[FixupM4a]", "Đang sửa container M4A..."),
            ("[Fixup", "Đang sửa lỗi container..."),
        ];
        PHASES
            .iter()
            .find(|(prefix, _)| line.starts_with(prefix))
            .map(|(_, phase)| *phase)
    }

    /// Rút gọn stderr của yt-dlp thành một thông báo lỗi người dùng hiểu được
    fn summarize_ytdlp_error(stderr_lines: &[String]) -> String {
        let error_line = stderr_lines
            .iter()
            .rev()
            .find(|l| l.starts_with("ERROR:") || l.contains("ERROR:"))
            .or_else(|| stderr_lines.last());

        let raw = match error_line {
            Some(l) => l.trim_start_matches("ERROR:").trim().to_string(),
            None => return String::new(),
        };

        let lower = raw.to_lowercase();
        // Lỗi ĐỌC cookie của trình duyệt (chứ không phải nội dung cần đăng nhập): trước
        // đây rơi vào nhánh "cookies" bên dưới và bảo người dùng đi dán cookie.
        if Self::is_browser_cookie_failure(std::slice::from_ref(&raw)) {
            return format!(
                "Không đọc được cookie từ trình duyệt đã chọn. Hãy chọn đúng trình duyệt bạn đang \
                 đăng nhập ở mục \"Cookies\" trên thanh trên cùng, đóng trình duyệt đó rồi thử lại, \
                 hoặc chọn \"Tắt Cookies\". (Chi tiết: {raw})"
            );
        }
        if lower.contains("login") || lower.contains("sign in") || lower.contains("cookies")
            || lower.contains("private") || lower.contains("403") || lower.contains("401")
        {
            return format!(
                "Nội dung yêu cầu đăng nhập hoặc bị chặn. Hãy mở Cookie Manager (🍪) \
                 để lưu cookie cho nền tảng này rồi thử lại. (Chi tiết: {raw})"
            );
        }
        if lower.contains("ffmpeg") {
            return format!("Thiếu hoặc lỗi ffmpeg khi ghép tệp. (Chi tiết: {raw})");
        }
        if lower.contains("unsupported url") || lower.contains("no video formats") {
            return format!("Liên kết này không có luồng tải được. (Chi tiết: {raw})");
        }
        if raw.chars().count() > 300 {
            return format!("{}...", raw.chars().take(300).collect::<String>());
        }
        raw
    }

    /// Lấy Referer header chuẩn cho URL để chống chặn 403 Forbidden
    pub fn get_referer_for_url(url: &str, custom_referer: Option<&str>) -> String {
        if let Some(r) = custom_referer {
            if !r.trim().is_empty() {
                return r.to_string();
            }
        }
        let lower = url.to_lowercase();
        if lower.contains("instagram.com") || lower.contains("cdninstagram.com") {
            "https://www.instagram.com/".to_string()
        } else if lower.contains("pinterest.com") || lower.contains("pinimg.com") {
            "https://www.pinterest.com/".to_string()
        } else if lower.contains("twitter.com") || lower.contains("twimg.com") || lower.contains("x.com") {
            "https://x.com/".to_string()
        } else if lower.contains("pixiv.net") || lower.contains("pximg.net") {
            "https://www.pixiv.net/".to_string()
        } else if lower.contains("reddit.com") || lower.contains("redd.it") || lower.contains("redditmedia.com") {
            "https://www.reddit.com/".to_string()
        } else if lower.contains("weibo.com") || lower.contains("sinaimg.cn") {
            "https://weibo.com/".to_string()
        } else if lower.contains("tiktok.com") || lower.contains("tiktokcdn.com") {
            "https://www.tiktok.com/".to_string()
        } else if lower.contains("facebook.com") || lower.contains("fbcdn.net") {
            "https://www.facebook.com/".to_string()
        } else if lower.contains("threads.com") || lower.contains("threads.net") {
            "https://www.threads.com/".to_string()
        } else {
            "https://www.google.com/".to_string()
        }
    }

    /// Tải một tệp đơn lẻ trực tiếp (dùng curl kèm Referer và User-Agent)
    pub async fn download_direct_file(
        url: &str,
        file_name: Option<&str>,
        referer: Option<&str>,
        dest_dir: Option<&str>,
        device_id: &str,
        client_ip: Option<&str>,
        platform: Option<&str>,
        task_id: Option<String>,
        db: Arc<Database>,
        cookie_file: Option<&Path>,
    ) -> Result<DownloadResult, String> {
        let dest_folder = Self::canonical_download_dir(dest_dir)?;

        let ext = Self::determine_extension(url, None);
        let initial_name = Self::build_target_filename(url, file_name, None);

        let mut reserved_paths = std::collections::HashSet::new();
        let target_path = Self::resolve_collision_free_path(
            &dest_folder,
            &initial_name,
            ext,
            &mut reserved_paths,
        );
        let referer_header = Self::get_referer_for_url(url, referer);

        // Ảnh gốc đã bị xoá khỏi máy chủ nguồn thì tải bản xem trước của trang vào đây
        // (xem `missing_original_preview`). Chỉ giữ chỗ tên tệp, chưa tạo tệp.
        let preview_path = Self::missing_original_preview(url, 404).map(|_| {
            Self::resolve_collision_free_path(
                &dest_folder,
                &Self::preview_file_name(&target_path),
                "webp",
                &mut reserved_paths,
            )
        });

        let mut cancel_rx_opt = None;
        if let Some(ref tid) = task_id {
            let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
            // Không đăng ký dest_dir: tệp đích đã được ghi nhận chính xác, quét cả
            // thư mục tải về chỉ có nguy cơ xoá nhầm tệp khác của người dùng.
            Self::register_task(tid, None, cancel_tx).await;
            Self::record_file_path(tid, target_path.clone()).await;
            if let Some(ref p) = preview_path {
                Self::record_file_path(tid, p.clone()).await;
            }
            cancel_rx_opt = Some(cancel_rx);
        }

        info!("Đang tải tệp trực tiếp qua curl: {url} -> {:?}", target_path);
        // (đường dẫn tệp đã tải, Content-Type, có phải bản xem trước không)
        let fetch = async {
            let (ok, content_type, status) =
                Self::curl_to_file_status(url, &referer_header, &target_path, cookie_file).await;
            if ok {
                return Some((target_path.clone(), content_type, false));
            }
            let preview = Self::missing_original_preview(url, status)?;
            let preview_dest = preview_path.as_ref()?;
            warn!("Tệp gốc đã bị xoá khỏi máy chủ (HTTP {status}) — tải bản xem trước: {preview}");
            let (ok, content_type, _) =
                Self::curl_to_file_status(&preview, &referer_header, preview_dest, cookie_file).await;
            ok.then(|| (preview_dest.clone(), content_type, true))
        };
        let fetched = if let Some(mut cancel_rx) = cancel_rx_opt {
            tokio::select! {
                _ = &mut cancel_rx => {
                    info!("Hủy tải tệp trực tiếp: Xoá {:?}", target_path);
                    for path in std::iter::once(&target_path).chain(preview_path.as_ref()) {
                        if path.exists() {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                    if let Some(ref tid) = task_id {
                        Self::unregister_task(tid).await;
                    }
                    return Err("Tác vụ tải tệp đã bị người dùng hủy và tệp tạm đã được xoá sạch".to_string());
                }
                res = fetch => res,
            }
        } else {
            fetch.await
        };

        let Some((downloaded_path, content_type, is_preview)) = fetched else {
            if let Some(ref tid) = task_id {
                Self::unregister_task(tid).await;
            }
            return Err(
                "Tải tệp thất bại — liên kết có thể đã hết hạn hoặc bị chặn. Hãy quét lại rồi thử."
                    .to_string(),
            );
        };

        // Priority 1: Nếu trước khi tải chưa có đuôi mở rộng, nhưng HTTP response trả về Content-Type cụ thể
        let final_path = Self::add_extension_from_content_type(downloaded_path, content_type.as_deref());

        let file_size = final_path.metadata().map(|m| m.len() as i64).ok();
        let path_str = final_path.to_string_lossy().to_string();
        let clean_name = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&initial_name)
            .to_string();

        db.record_download_history(
            device_id,
            &clean_name,
            &clean_name,
            &Self::history_platform(platform, url),
            file_size,
            None,
            "success",
            None,
            client_ip,
        ).await;

        if let Some(ref tid) = task_id {
            Self::unregister_task(tid).await;
        }

        let message = if is_preview {
            format!(
                "Đã tải {clean_name} — ảnh gốc đã bị xoá khỏi máy chủ nguồn, đây là bản xem trước \
                 (độ phân giải thấp hơn)."
            )
        } else {
            format!("Đã tải xong {clean_name}")
        };
        Ok(DownloadResult {
            success: true,
            file_path: Some(path_str),
            message,
            file_name: Some(clean_name),
        })
    }

    /// Tải album nhiều ảnh hoặc đóng gói thành file ZIP
    /// Cấp phát thư mục album MỚI, không dùng lại thư mục đã có nội dung.
    ///
    /// Trước đây hàm luôn dùng `base/<Tiêu đề>`: tải lại cùng một album (hoặc hai
    /// album trùng tên) sẽ đổ chung vào một chỗ, và bước nén ZIP `WalkDir` cả thư
    /// mục nên gói luôn tệp thừa của lần trước.
    fn allocate_album_dir(base_dest: &Path, clean_title: &str) -> PathBuf {
        let is_free = |p: &Path| -> bool {
            match std::fs::read_dir(p) {
                Ok(mut entries) => entries.next().is_none(), // tồn tại nhưng rỗng → dùng được
                Err(_) => !p.exists(),
            }
        };

        let first = base_dest.join(clean_title);
        if is_free(&first) {
            return first;
        }
        for counter in 1..10_000u32 {
            let cand = base_dest.join(format!("{clean_title}_{counter}"));
            if is_free(&cand) {
                return cand;
            }
        }
        first
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn download_album_batch(
        app_handle: AppHandle,
        items: Vec<DirectFileItem>,
        album_name: Option<&str>,
        dest_dir: Option<&str>,
        _album_dir: Option<&str>,
        as_zip: bool,
        device_id: &str,
        task_id: Option<String>,
        client_ip: Option<&str>,
        platform: Option<&str>,
        db: Arc<Database>,
        cookie_file: Option<PathBuf>,
    ) -> Result<DownloadResult, String> {
        let base_dest = Self::canonical_download_dir(dest_dir)?;
        let history_platform = Self::history_platform(
            platform,
            items.first().map(|i| i.url.as_str()).unwrap_or(""),
        );

        let raw_title = album_name.unwrap_or("Album_Media");
        let clean_title = Self::sanitize_file_name(raw_title, "Album_Media");

        let task_id = task_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        // Client chỉ được gửi task_id; đường dẫn album luôn do backend cấp phát.
        let target_dir = match Self::album_dir_for_task(&task_id).await {
            Some(path) if path.starts_with(&base_dest) => path,
            Some(_) => return Err("Thư mục album không thuộc thư mục tải đã chọn".to_string()),
            None => {
                let path = Self::allocate_album_dir(&base_dest, &clean_title);
                Self::remember_album_dir(&task_id, path.clone()).await;
                path
            }
        };

        if !target_dir.exists() {
            tokio::fs::create_dir_all(&target_dir)
                .await
                .map_err(|e| format!("Không tạo được thư mục album: {e}"))?;
        }
        let target_dir = std::fs::canonicalize(&target_dir)
            .map_err(|e| format!("Không xác định được thư mục album: {e}"))?;
        if !target_dir.starts_with(&base_dest) {
            return Err("Thư mục album nằm ngoài thư mục tải đã chọn".to_string());
        }

        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        // Thư mục album và tệp ZIP được ghi nhận riêng; không quét cả base_dest.
        Self::register_task(&task_id, None, cancel_tx).await;
        Self::record_dir_path(&task_id, target_dir.clone()).await;

        let emit = |percent: f64, status: &str, phase: String, file_path: Option<String>| {
            let _ = app_handle.emit(
                "download-progress",
                DownloadProgressPayload {
                    id: task_id.clone(),
                    percent,
                    speed: String::new(),
                    eta: String::new(),
                    status: status.to_string(),
                    phase,
                    file_path,
                    message: None,
                    is_indeterminate: false,
                },
            );
        };

        let total = items.len();
        let mut downloaded_files = Vec::new();
        let mut failed = 0;
        // Số tệp gốc đã bị xoá khỏi máy chủ, được thay bằng bản xem trước của trang
        let mut previews = 0usize;

        if total == 0 {
            if !as_zip {
                Self::unregister_task(&task_id).await;
                let dir_str = target_dir.to_string_lossy().to_string();
                return Ok(DownloadResult {
                    success: true,
                    file_path: Some(dir_str),
                    file_name: Some(clean_title),
                    message: "Thư mục album đã sẵn sàng".to_string(),
                });
            }

            // as_zip = true: Thu thập các tệp đã có trong thư mục (ví dụ: video hoặc ảnh đã tải)
            let walker = walkdir::WalkDir::new(&target_dir);
            for entry in walker.into_iter().filter_map(|e| e.ok()) {
                if entry.file_type().is_file() {
                    downloaded_files.push(entry.into_path());
                }
            }

            if downloaded_files.is_empty() {
                // Mọi mục của lượt ZIP đều lỗi: đừng để lại thư mục album rỗng.
                let _ = std::fs::remove_dir(&target_dir);
                Self::forget_album_dir(&task_id).await;
                Self::unregister_task(&task_id).await;
                return Err("Không có tệp nào tải được để nén ZIP".to_string());
            }
        } else {
            emit(0.0, "downloading", format!("Chuẩn bị tải {total} tệp..."), None);

            // Cấp phát trước đường dẫn độc nhất cho từng tệp để tránh race condition và ghi
            // đè khi nhiều tệp có cùng tên hoặc chạy concurrent.
            // Lối dự phòng (curl quá cũ cho chế độ hàng loạt): mỗi tệp một process curl
            // riêng; 5 process đồng thời gây giật mạnh trên các máy 2 nhân khi tải album lớn.
            const MAX_PARALLEL: usize = 2;
            let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_PARALLEL));
            let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut handles = Vec::with_capacity(total);

            let mut reserved_paths = std::collections::HashSet::new();
            let mut planned_items = Vec::with_capacity(total);

            for (idx, item) in items.into_iter().enumerate() {
                let ext = Self::guess_extension(&item.url);
                let raw_fname = item.filename.as_deref().unwrap_or("");
                let initial_fname = if raw_fname.trim().is_empty() {
                    if !ext.is_empty() {
                        format!("{clean_title}_{:03}.{ext}", idx + 1)
                    } else {
                        format!("{clean_title}_{:03}", idx + 1)
                    }
                } else {
                    let safe = Self::sanitize_file_name(raw_fname, &format!("media_{}", idx + 1));
                    // Chỉ bổ sung đuôi khi tên chưa có — không nối chồng thành "anh.jpg.heic"
                    if Self::has_media_extension(&safe) {
                        safe
                    } else if !ext.is_empty() {
                        format!("{safe}.{ext}")
                    } else {
                        safe
                    }
                };

                let dest_file = Self::resolve_collision_free_path(
                    &target_dir,
                    &initial_fname,
                    ext,
                    &mut reserved_paths,
                );
                planned_items.push((item, dest_file));
            }

            let mut is_cancelled = false;
            let share = if as_zip { 90.0 } else { 100.0 };
            if Self::curl_supports_batch().await {
                // Một tiến trình curl cho cả album, dùng lại kết nối (xem curl_batch_to_files)
                let batch: Vec<BatchFileItem> = planned_items
                    .into_iter()
                    .map(|(item, dest)| BatchFileItem {
                        referer: Self::get_referer_for_url(&item.url, item.referer.as_deref()),
                        url: item.url,
                        dest,
                    })
                    .collect();
                let on_done = |done: usize| {
                    emit((done as f64 / total as f64) * share, "downloading", format!("Đã tải {done}/{total} tệp"), None);
                };
                let mut fallbacks: Vec<BatchFileItem> = Vec::new();
                tokio::select! {
                    _ = &mut cancel_rx => {
                        is_cancelled = true;
                    }
                    outcomes = Self::curl_batch_to_files(&batch, cookie_file.as_deref(), on_done) => {
                        for ((ok, content_type, status), file) in outcomes.into_iter().zip(batch) {
                            if ok {
                                downloaded_files.push(Self::add_extension_from_content_type(file.dest, content_type.as_deref()));
                            } else if let Some(preview) = Self::missing_original_preview(&file.url, status) {
                                let name = Self::preview_file_name(&file.dest);
                                let dest = Self::resolve_collision_free_path(&target_dir, &name, "webp", &mut reserved_paths);
                                fallbacks.push(BatchFileItem { url: preview, referer: file.referer, dest });
                            } else {
                                warn!("Không tải được tệp album: {}", file.url);
                            }
                        }
                    }
                }
                if !is_cancelled && !fallbacks.is_empty() {
                    let n = fallbacks.len();
                    warn!("{n} tệp gốc đã bị xoá khỏi máy chủ (HTTP 404) — tải bản xem trước thay thế");
                    emit(share, "downloading", format!("Lấy bản xem trước cho {n} tệp gốc không còn trên máy chủ..."), None);
                    tokio::select! {
                        _ = &mut cancel_rx => {
                            is_cancelled = true;
                        }
                        outcomes = Self::curl_batch_to_files(&fallbacks, cookie_file.as_deref(), |_| {}) => {
                            for ((ok, content_type, _), file) in outcomes.into_iter().zip(fallbacks) {
                                if ok {
                                    downloaded_files.push(Self::add_extension_from_content_type(file.dest, content_type.as_deref()));
                                    previews += 1;
                                } else {
                                    warn!("Không tải được cả bản xem trước: {}", file.url);
                                }
                            }
                        }
                    }
                }
            } else {
                for (item, dest_file) in planned_items {
                    // Giữ chỗ trước tên bản xem trước (cần `reserved_paths`, không dùng được trong task)
                    let preview_plan = Self::missing_original_preview(&item.url, 404).map(|preview| {
                        let name = Self::preview_file_name(&dest_file);
                        (preview, Self::resolve_collision_free_path(&target_dir, &name, "webp", &mut reserved_paths))
                    });
                    let permit_src = Arc::clone(&semaphore);
                    let counter = Arc::clone(&completed);
                    let cookie = cookie_file.clone();

                    handles.push(tokio::spawn(async move {
                        let _permit = match permit_src.acquire_owned().await {
                            Ok(p) => p,
                            Err(_) => return None,
                        };

                        let referer_header = Self::get_referer_for_url(&item.url, item.referer.as_deref());

                        let (ok, content_type, status) =
                            Self::curl_to_file_status(&item.url, &referer_header, &dest_file, cookie.as_deref()).await;
                        if ok {
                            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            return Some((Self::add_extension_from_content_type(dest_file, content_type.as_deref()), false));
                        }
                        if let Some((preview, preview_dest)) = preview_plan {
                            if Self::missing_original_preview(&item.url, status).is_some() {
                                let (ok, content_type, _) =
                                    Self::curl_to_file_status(&preview, &referer_header, &preview_dest, cookie.as_deref()).await;
                                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                if ok {
                                    return Some((Self::add_extension_from_content_type(preview_dest, content_type.as_deref()), true));
                                }
                                warn!("Không tải được cả bản xem trước: {preview}");
                                return None;
                            }
                        }
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        warn!("Không tải được tệp album: {}", item.url);
                        None
                    }));
                }

                for handle in handles.iter_mut() {
                    tokio::select! {
                        _ = &mut cancel_rx => {
                            is_cancelled = true;
                            break;
                        }
                        res = &mut *handle => {
                            if let Ok(Some((path, is_preview))) = res {
                                downloaded_files.push(path);
                                if is_preview {
                                    previews += 1;
                                }
                            }
                            let done = completed.load(std::sync::atomic::Ordering::SeqCst);
                            emit(
                                (done as f64 / total as f64) * share,
                                "downloading",
                                format!("Đã tải {done}/{total} tệp"),
                                None,
                            );
                        }
                    }
                }
                if is_cancelled {
                    for handle in &mut handles {
                        handle.abort();
                    }
                    for handle in std::mem::take(&mut handles) {
                        let _ = handle.await;
                    }
                }
            }

            if is_cancelled {
                Self::forget_album_dir(&task_id).await;
                info!("Hủy album batch: Xoá sạch thư mục {:?}", target_dir);
                if target_dir.exists() {
                    let _ = tokio::fs::remove_dir_all(&target_dir).await;
                }
                emit(0.0, "cancelled", "Đã hủy tải album và xoá tệp".to_string(), None);
                Self::unregister_task(&task_id).await;
                return Err("Tác vụ tải album đã bị người dùng hủy và tệp tạm đã được xoá".to_string());
            }

            if downloaded_files.is_empty() {
                Self::unregister_task(&task_id).await;
                emit(0.0, "error", "Không tải được tệp nào".to_string(), None);
                return Err(format!(
                    "Không tải được tệp nào trong {total} tệp. Liên kết có thể đã hết hạn — hãy quét lại tài khoản."
                ));
            }

            failed = total - downloaded_files.len();
        }

        let mut zip_error: Option<String> = None;
        if as_zip {
            emit(93.0, "processing", "Đang nén thành tệp ZIP...".to_string(), None);
            // File::create() sẽ TRUNCATE tệp cũ: tải lại cùng album hoặc hai album
            // trùng tên từng âm thầm xoá mất ZIP trước đó. Cấp phát tên không đụng độ
            // giống như cách làm với từng tệp lẻ.
            let mut reserved = std::collections::HashSet::new();
            let zip_path = Self::resolve_collision_free_path(
                &base_dest,
                &format!("{clean_title}.zip"),
                "zip",
                &mut reserved,
            );
            let zip_filename = zip_path
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_else(|| format!("{clean_title}.zip"));

            Self::record_file_path(&task_id, zip_path.clone()).await;

            let target_dir_clone = target_dir.clone();
            let zip_path_clone = zip_path.clone();
            // Luồng spawn_blocking không thể bị huỷ từ bên ngoài: cần cờ để vòng nén
            // tự dừng, nếu không nó vẫn đọc/ghi hàng GB sau khi người dùng bấm Huỷ.
            let zip_abort = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let zip_abort_worker = Arc::clone(&zip_abort);

            let mut zip_status = tokio::task::spawn_blocking(move || {
                // move_files: thư mục album vốn bị xoá sau khi nén, nên chuyển dần
                // từng tệp vào ZIP để không cần gấp đôi dung lượng đĩa.
                let res = Self::compress_dir_to_zip_with(
                    &target_dir_clone,
                    &zip_path_clone,
                    Some(&zip_abort_worker),
                    true,
                );
                if let Err(ref f) = res {
                    // Chỉ xoá ZIP dở khi chưa có tệp gốc nào bị chuyển hẳn vào đó
                    if f.moved_files == 0 {
                        let _ = std::fs::remove_file(&zip_path_clone);
                    }
                }
                res
            });

            let mut zip_cancelled = false;
            let zip_res = tokio::select! {
                _ = &mut cancel_rx => {
                    zip_cancelled = true;
                    zip_abort.store(true, std::sync::atomic::Ordering::SeqCst);
                    // Chờ luồng nén dừng hẳn và đóng tệp trước khi xoá (Windows không
                    // cho xoá tệp đang mở).
                    let _ = (&mut zip_status).await;
                    Err("Cancelled".to_string())
                }
                res = &mut zip_status => {
                    match res {
                        Ok(Ok(_)) => Ok(()),
                        Ok(Err(f)) if f.moved_files > 0 => Err(format!(
                            "{} — {} tệp đã được chuyển vào {}, các tệp còn lại vẫn nằm trong thư mục album",
                            f.message, f.moved_files, zip_path.display()
                        )),
                        Ok(Err(f)) => Err(f.message),
                        Err(join_err) => Err(format!("tiến trình nén bị gián đoạn: {join_err}")),
                    }
                }
            };

            // Lượt nén là bước cuối của chuỗi ảnh → video → ZIP: không cần nhớ thư mục nữa.
            Self::forget_album_dir(&task_id).await;

            if zip_cancelled {
                info!("Hủy nén ZIP album: Xoá tệp ZIP và thư mục {:?}", target_dir);
                if zip_path.exists() {
                    let _ = std::fs::remove_file(&zip_path);
                }
                if target_dir.exists() {
                    let _ = tokio::fs::remove_dir_all(&target_dir).await;
                }
                emit(0.0, "cancelled", "Đã hủy nén ZIP và xoá tệp".to_string(), None);
                Self::unregister_task(&task_id).await;
                return Err("Tác vụ nén ZIP đã bị người dùng hủy và tệp tạm đã được xoá".to_string());
            }

            match zip_res {
                Ok(()) => {
                    let zip_size = zip_path.metadata().map(|m| m.len() as i64).ok();
                    let zip_str = zip_path.to_string_lossy().to_string();

                    // Tệp đã được chuyển dần vào ZIP; chỉ còn thư mục rỗng cần dọn
                    let _ = tokio::fs::remove_dir_all(&target_dir).await;

                    db.record_download_history(
                        device_id,
                        &format!("Album ZIP: {clean_title}"),
                        &zip_filename,
                        &history_platform,
                        zip_size,
                        None,
                        "success",
                        None,
                        client_ip,
                    ).await;

                    emit(100.0, "completed", "Hoàn tất".to_string(), Some(zip_str.clone()));
                    Self::unregister_task(&task_id).await;

                    return Ok(DownloadResult {
                        success: true,
                        file_path: Some(zip_str),
                        file_name: Some(zip_filename),
                        message: Self::batch_summary(downloaded_files.len(), failed, previews, "vào tệp ZIP"),
                    });
                }
                Err(err) => {
                    warn!("Nén ZIP thất bại: {err} — giữ nguyên các tệp chưa nén trong thư mục album");
                    zip_error = Some(err);
                }
            }
        }

        let dir_str = target_dir.to_string_lossy().to_string();

        // Người dùng yêu cầu ZIP nhưng nén hỏng: các tệp vẫn còn nguyên trong thư
        // mục, nhưng TUYỆT ĐỐI không được báo "Hoàn tất" như thể đã có ZIP.
        if let Some(reason) = zip_error {
            let msg = format!(
                "Đã tải {} tệp nhưng KHÔNG nén được ZIP ({reason}). Các tệp vẫn nằm trong thư mục: {dir_str}",
                downloaded_files.len()
            );

            db.record_download_history(
                device_id,
                &format!("Album: {clean_title}"),
                &clean_title,
                &history_platform,
                None,
                None,
                "failed",
                Some(&msg),
                client_ip,
            ).await;

            let _ = app_handle.emit(
                "download-progress",
                DownloadProgressPayload {
                    id: task_id.clone(),
                    percent: 100.0,
                    speed: String::new(),
                    eta: String::new(),
                    status: "error".to_string(),
                    phase: "Nén ZIP thất bại".to_string(),
                    file_path: Some(dir_str.clone()),
                    message: Some(msg.clone()),
                    is_indeterminate: false,
                },
            );

            Self::unregister_task(&task_id).await;

            return Ok(DownloadResult {
                success: false,
                file_path: Some(dir_str),
                file_name: Some(clean_title),
                message: msg,
            });
        }

        db.record_download_history(
            device_id,
            &format!("Album: {clean_title}"),
            &clean_title,
            &history_platform,
            None,
            None,
            "success",
            None,
            client_ip,
        ).await;

        emit(100.0, "completed", "Hoàn tất".to_string(), Some(dir_str.clone()));
        Self::unregister_task(&task_id).await;

        Ok(DownloadResult {
            success: true,
            file_path: Some(dir_str),
            file_name: Some(clean_title),
            message: Self::batch_summary(downloaded_files.len(), failed, previews, "vào thư mục album"),
        })
    }

    fn batch_summary(ok: usize, failed: usize, previews: usize, where_to: &str) -> String {
        let mut msg = if failed > 0 {
            format!("Đã tải {ok} tệp {where_to}, {failed} tệp thất bại.")
        } else {
            format!("Đã tải thành công {ok} tệp {where_to}!")
        };
        if previews > 0 {
            msg.push_str(&format!(
                " {previews} tệp gốc đã bị xoá khỏi máy chủ nguồn — đã lấy bản xem trước \
                 (độ phân giải thấp hơn, tên tệp có đuôi \"_preview\")."
            ));
        }
        msg
    }

    /// Ảnh gốc đã bị xoá khỏi máy chủ (404/410) nhưng trang vẫn giữ bản xem trước: trả
    /// về URL bản xem trước để không mất trắng tệp đó.
    ///
    /// cum.st (OnlyHaven) lưu ảnh gốc ở `cdn.cum.st/media/<sha256>/original.<đuôi>` và bản
    /// xem trước (~800px, chính là ảnh trang hiển thị) ở `img.cum.st/thumbnail/<sha256>/
    /// preview.webp`. Một số ảnh gốc trả 404 trên MỌI máy chủ edge của họ (kiểm chứng
    /// 12/2026) — trình duyệt cũng không mở được, chỉ còn bản xem trước.
    /// Chỉ áp dụng cho ẢNH: bản xem trước của video/GIF là ảnh tĩnh, không thay thế được.
    pub(crate) fn missing_original_preview(url: &str, http_status: u16) -> Option<String> {
        static CUMST_ORIGINAL: OnceLock<Regex> = OnceLock::new();
        if !matches!(http_status, 404 | 410) {
            return None;
        }
        let re = CUMST_ORIGINAL.get_or_init(|| {
            Regex::new(r"(?i)^https://(?:cdn|e\d+)\.cum\.st/media/([0-9a-f]{64})/original\.(?:jpe?g|png|webp)(?:[?#].*)?$")
                .expect("regex hợp lệ")
        });
        let sha = re.captures(url)?.get(1)?.as_str().to_ascii_lowercase();
        Some(format!("https://img.cum.st/thumbnail/{sha}/preview.webp"))
    }

    /// `anh.jpg` → `anh_preview.webp` (cùng thư mục)
    fn preview_file_name(dest: &Path) -> String {
        let stem = dest
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "media".to_string());
        format!("{stem}_preview.webp")
    }

    /// Loại bỏ ký tự không hợp lệ trong tên tệp trên Linux và ngăn chặn path traversal
    pub fn sanitize_file_name(raw: &str, fallback: &str) -> String {
        const MAX_FILENAME_BYTES: usize = 120;
        let cleaned: String = raw
            .replace(
                [
                    '/', '\\', '\0', '?', '%', '*', ':', '|', '"', '<', '>', '\n', '\r', '\t',
                    ';', '&', '$', '`', '!',
                ],
                "_",
            )
            .trim()
            .trim_matches('.')
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let cleaned = cleaned.replace("..", "_");
        let trimmed = cleaned.trim().trim_matches('.');
        if trimmed.is_empty() {
            Self::truncate_utf8_bytes(fallback, MAX_FILENAME_BYTES)
        } else {
            Self::truncate_utf8_bytes(trimmed, MAX_FILENAME_BYTES)
        }
    }

    fn truncate_utf8_bytes(value: &str, max_bytes: usize) -> String {
        if value.len() <= max_bytes {
            return value.to_string();
        }

        let mut end = max_bytes;
        while end > 0 && !value.is_char_boundary(end) {
            end -= 1;
        }
        value[..end].trim_end_matches('.').to_string()
    }

    /// Cấp phát đường dẫn đích duy nhất trong thư mục để tránh ghi đè (collision-free & race-safe)
    /// - Không path traversal (chỉ dùng filename)
    /// - Không ghi đè file có sẵn trên đĩa hoặc file đã được cấp phát trong cùng batch
    /// - Nếu trùng tên, tự động đánh số _1, _2, ... trước phần mở rộng
    pub fn resolve_collision_free_path(
        dir: &Path,
        initial_fname: &str,
        default_ext: &str,
        reserved_paths: &mut std::collections::HashSet<PathBuf>,
    ) -> PathBuf {
        let file_name_only = Path::new(initial_fname)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(initial_fname);

        let safe_name = Self::sanitize_file_name(file_name_only, "media");
        let p = Path::new(&safe_name);
        // Dấu chấm trong tiêu đề ("Mr. Bean") không phải đuôi tệp: khi đó cả tên là
        // phần thân, đánh số trùng tên thành "Mr. Bean_1" thay vì "Mr_1. Bean".
        let (stem, ext) = if Self::has_media_extension(&safe_name) {
            (
                p.file_stem().and_then(|s| s.to_str()).unwrap_or("media"),
                p.extension().and_then(|e| e.to_str()).unwrap_or(default_ext),
            )
        } else {
            (safe_name.as_str(), default_ext)
        };

        let initial_cand = if !ext.is_empty() {
            format!("{stem}.{ext}")
        } else {
            stem.to_string()
        };
        let mut cand_path = dir.join(&initial_cand);

        if !reserved_paths.contains(&cand_path) && !cand_path.exists() {
            reserved_paths.insert(cand_path.clone());
            return cand_path;
        }

        let mut counter = 1;
        loop {
            let next_cand = if !ext.is_empty() {
                format!("{stem}_{counter}.{ext}")
            } else {
                format!("{stem}_{counter}")
            };
            cand_path = dir.join(&next_cand);
            if !reserved_paths.contains(&cand_path) && !cand_path.exists() {
                reserved_paths.insert(cand_path.clone());
                return cand_path;
            }
            counter += 1;
        }
    }

    /// Tên tệp đã có đuôi media thật hay chưa.
    ///
    /// `Path::extension()` coi mọi thứ sau dấu chấm CUỐI là đuôi: tiêu đề
    /// "Mr. Bean_123" có "đuôi" " Bean_123", nên ảnh từng bị lưu thiếu .jpg (không mở
    /// được bằng nhấp đúp) và bước đặt đuôi theo Content-Type cũng bị bỏ qua.
    pub(crate) fn has_media_extension(name: &str) -> bool {
        const MEDIA_EXTENSIONS: &[&str] = &[
            "jpg", "jpeg", "png", "webp", "avif", "gif", "svg", "heic", "heif", "bmp", "tif", "tiff", "ico",
            "mp4", "webm", "m4s", "ts", "m3u8", "mpd", "mov", "m4v", "mkv", "avi", "flv", "3gp",
            "mp3", "m4a", "aac", "wav", "flac", "ogg", "opus", "zip",
        ];
        Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| MEDIA_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
            .unwrap_or(false)
    }

    /// Thêm đuôi vào CUỐI tên tệp (không thay thế phần sau dấu chấm như `with_extension`).
    fn append_extension(path: &Path, ext: &str) -> PathBuf {
        let mut raw = path.as_os_str().to_os_string();
        raw.push(".");
        raw.push(ext);
        PathBuf::from(raw)
    }

    /// Tệp đã tải chưa có đuôi media → đặt đuôi theo Content-Type máy chủ trả về.
    fn add_extension_from_content_type(path: PathBuf, content_type: Option<&str>) -> PathBuf {
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if Self::has_media_extension(&name) {
            return path;
        }
        let Some(ext) = content_type.and_then(Self::extension_from_content_type) else {
            return path;
        };
        let candidate = Self::append_extension(&path, ext);
        if !candidate.exists() && std::fs::rename(&path, &candidate).is_ok() {
            candidate
        } else {
            path
        }
    }

    /// Ánh xạ Content-Type HTTP sang phần mở rộng tệp tương ứng
    pub fn extension_from_content_type(content_type: &str) -> Option<&'static str> {
        let mime = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_lowercase();

        match mime.as_str() {
            "image/jpeg" => Some("jpg"),
            "image/png" => Some("png"),
            "image/webp" => Some("webp"),
            "image/avif" => Some("avif"),
            "image/gif" => Some("gif"),
            "image/svg+xml" => Some("svg"),
            "image/heic" | "image/heif" => Some("heic"),
            "image/bmp" | "image/x-ms-bmp" => Some("bmp"),
            "image/tiff" => Some("tiff"),
            "video/mp4" => Some("mp4"),
            "video/webm" => Some("webm"),
            "video/quicktime" => Some("mov"),
            "video/x-matroska" => Some("mkv"),
            "video/x-m4v" => Some("m4v"),
            "video/mp2t" => Some("ts"),
            "video/iso.segment" => Some("m4s"),
            "application/vnd.apple.mpegurl" | "application/x-mpegurl" | "audio/x-mpegurl" => Some("m3u8"),
            "application/dash+xml" => Some("mpd"),
            "audio/mpeg" | "audio/mp3" => Some("mp3"),
            "audio/mp4" | "audio/x-m4a" => Some("m4a"),
            "audio/ogg" | "application/ogg" => Some("ogg"),
            "audio/wav" | "audio/x-wav" => Some("wav"),
            "audio/flac" | "audio/x-flac" => Some("flac"),
            "audio/aac" => Some("aac"),
            _ => None,
        }
    }

    /// Xác định phần mở rộng theo thứ tự ưu tiên:
    /// 1. Content-Type nếu đã có từ HTTP response
    /// 2. URL extension nếu đáng tin cậy
    /// 3. Fallback: không có đuôi (""), tuyệt đối không mặc định ép thành "jpg"
    pub fn determine_extension(url: &str, content_type: Option<&str>) -> &'static str {
        if let Some(ct) = content_type {
            if let Some(ext) = Self::extension_from_content_type(ct) {
                return ext;
            }
        }
        Self::guess_extension(url)
    }

    /// Tạo tên tệp đích an toàn dựa trên URL, tên tuỳ chọn và Content-Type
    pub fn build_target_filename(url: &str, file_name: Option<&str>, content_type: Option<&str>) -> String {
        let ext = Self::determine_extension(url, content_type);
        file_name
            .map(|f| Self::sanitize_file_name(f, ""))
            .filter(|f| !f.is_empty())
            .map(|f| {
                if Self::has_media_extension(&f) {
                    f
                } else if !ext.is_empty() {
                    format!("{f}.{ext}")
                } else {
                    f
                }
            })
            .unwrap_or_else(|| {
                if !ext.is_empty() {
                    format!("media_{}.{ext}", chrono::Utc::now().timestamp())
                } else {
                    format!("media_{}", chrono::Utc::now().timestamp())
                }
            })
    }

    /// Đoán phần mở rộng THẬT của tệp sẽ nhận được từ URL.
    ///
    /// CDN của Instagram/Facebook hay phục vụ URL đuôi `.heic` nhưng kèm tham số
    /// `stp=dst-jpg`, và thứ trả về là JPEG. Đặt tên theo đuôi URL sẽ tạo ra tệp
    /// `.heic` mà máy không mở được, nên phải ưu tiên chỉ dẫn `dst-<fmt>`.
    ///
    /// Nếu không thể nhận diện được phần mở rộng, trả về "" (không có đuôi).
    /// Tuyệt đối không mặc định ép thành "jpg" để tránh làm sai loại file.
    /// URL trỏ thẳng tới tệp fMP4 dạng mảnh luồng (.m4s) — cần đổi vỏ sang MP4 sau khi tải.
    pub(crate) fn is_fmp4_segment_url(url: &str) -> bool {
        Self::guess_extension(url) == "m4s"
    }

    pub fn guess_extension(url: &str) -> &'static str {
        let lower = url.to_lowercase();
        let without_hash = lower.split('#').next().unwrap_or("");
        let mut split = without_hash.splitn(2, '?');
        let path = split.next().unwrap_or("");
        let query = split.next().unwrap_or("");

        for (marker, ext) in [
            ("dst-jpg", "jpg"),
            ("dst-jpeg", "jpg"),
            ("dst-png", "png"),
            ("dst-webp", "webp"),
            ("dst-avif", "avif"),
            ("dst-heic", "heic"),
        ] {
            if query.contains(marker) {
                return ext;
            }
        }

        const KNOWN: &[(&str, &str)] = &[
            (".mp4", "mp4"),
            (".webm", "webm"),
            (".m4s", "m4s"),
            (".ts", "ts"),
            (".m3u8", "m3u8"),
            (".mpd", "mpd"),
            (".mov", "mov"),
            (".m4v", "m4v"),
            (".mkv", "mkv"),
            (".avi", "avi"),
            (".mp3", "mp3"),
            (".m4a", "m4a"),
            (".aac", "aac"),
            (".wav", "wav"),
            (".flac", "flac"),
            (".ogg", "ogg"),
            (".opus", "opus"),
            (".png", "png"),
            (".webp", "webp"),
            (".avif", "avif"),
            (".gif", "gif"),
            (".svg", "svg"),
            (".heic", "heic"),
            (".heif", "heif"),
            (".jpeg", "jpg"),
            (".jpg", "jpg"),
            (".bmp", "bmp"),
            (".tiff", "tiff"),
            (".tif", "tiff"),
            (".ico", "ico"),
        ];
        KNOWN
            .iter()
            .find(|(suffix, _)| path.ends_with(suffix))
            .map(|(_, ext)| *ext)
            .unwrap_or("")
    }

    /// Kiểm tra xem chuỗi byte có khớp với chữ ký (magic bytes) của các định dạng media phổ biến không
    pub(crate) fn is_known_media_bytes(buf: &[u8]) -> bool {
        if buf.len() < 2 {
            return false;
        }

        // JPEG: FF D8 FF
        if buf.len() >= 3 && buf[0] == 0xFF && buf[1] == 0xD8 && buf[2] == 0xFF {
            return true;
        }

        // PNG: 89 50 4E 47 0D 0A 1A 0A
        if buf.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
            return true;
        }

        // GIF: GIF87a hoặc GIF89a
        if buf.starts_with(b"GIF87a") || buf.starts_with(b"GIF89a") {
            return true;
        }

        // WebP: RIFF....WEBP
        if buf.len() >= 12 && &buf[0..4] == b"RIFF" && &buf[8..12] == b"WEBP" {
            return true;
        }

        // MP4 / MOV / M4V / M4A / HEIC / AVIF (ISO Base Media File Format box)
        if buf.len() >= 8 {
            let tag = &buf[4..8];
            if tag == b"ftyp" || tag == b"moov" || tag == b"mdat" || tag == b"wide" || tag == b"free" || tag == b"skip" {
                return true;
            }
        }
        if buf.len() >= 4 && (buf.starts_with(b"moov") || buf.starts_with(b"mdat")) {
            return true;
        }

        // WebM / MKV: 1A 45 DF A3 (EBML)
        if buf.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
            return true;
        }

        // MP3: ID3 header hoặc frame sync 0xFF 0xFB/0xF3/0xF2
        if buf.starts_with(b"ID3") {
            return true;
        }
        if buf.len() >= 2 && buf[0] == 0xFF && (buf[1] & 0xE0) == 0xE0 {
            return true;
        }

        // Ogg: OggS
        if buf.starts_with(b"OggS") {
            return true;
        }

        // FLAC: fLaC
        if buf.starts_with(b"fLaC") {
            return true;
        }

        // WAV / AVI: RIFF....WAVE / RIFF....AVI
        if buf.len() >= 12 && &buf[0..4] == b"RIFF" && (&buf[8..12] == b"WAVE" || &buf[8..12] == b"AVI ") {
            return true;
        }

        // BMP: BM
        if buf.starts_with(b"BM") {
            return true;
        }

        // TIFF
        if buf.starts_with(&[0x49, 0x49, 0x2A, 0x00]) || buf.starts_with(&[0x4D, 0x4D, 0x00, 0x2A]) {
            return true;
        }

        false
    }

    /// Xác thực tệp đã tải về: HTTP status, Content-Type, nội dung phản hồi và extension
    pub(crate) fn validate_downloaded_media(
        dest: &Path,
        http_status: u16,
        content_type: &str,
        url: &str,
    ) -> Result<(), String> {
        // 1. Kiểm tra HTTP Status
        if http_status != 0 && !(200..=299).contains(&http_status) {
            return Err(format!("Mã HTTP phản hồi không hợp lệ ({http_status}) từ {url}"));
        }

        // 2. Kiểm tra Content-Type
        let mime = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_lowercase();

        let is_non_media_mime = mime == "text/html"
            || mime == "application/xhtml+xml"
            || mime == "application/json"
            || mime == "text/json"
            || mime.ends_with("+json")
            || mime == "application/xml"
            || mime == "text/xml"
            || mime == "application/javascript"
            || mime == "text/javascript"
            || mime == "application/x-javascript"
            || mime == "text/css";

        if is_non_media_mime {
            return Err(format!(
                "Content-Type không hợp lệ cho tệp media: '{mime}' (server trả về tài liệu HTML/JSON/script thay vì media) từ {url}"
            ));
        }

        // 3. Kiểm tra sự tồn tại và kích thước tệp
        let metadata = std::fs::metadata(dest)
            .map_err(|e| format!("Không thể kiểm tra tệp tải về {:?}: {e}", dest))?;

        let file_size = metadata.len();
        if file_size == 0 {
            return Err(format!("Tệp tải về rỗng (0 byte) từ {url}"));
        }

        // 4. Đọc mẫu đầu tệp để phân tích nội dung
        let sample = {
            use std::io::Read;
            let f = std::fs::File::open(dest)
                .map_err(|e| format!("Không thể mở tệp {:?} để kiểm tra: {e}", dest))?;
            let mut buf = Vec::with_capacity(8192);
            let mut take = f.take(8192);
            take.read_to_end(&mut buf)
                .map_err(|e| format!("Không thể đọc nội dung tệp {:?}: {e}", dest))?;
            buf
        };

        // Bỏ qua BOM và khoảng trắng đầu dòng
        let mut trimmed = sample.as_slice();
        if trimmed.starts_with(&[0xEF, 0xBB, 0xBF]) {
            trimmed = &trimmed[3..];
        }
        while let Some((first, rest)) = trimmed.split_first() {
            if first.is_ascii_whitespace() {
                trimmed = rest;
            } else {
                break;
            }
        }

        // SVG là ảnh hợp lệ nhưng cũng là XML: nhận nếu server/đuôi tệp nói là SVG
        // và nội dung đúng là một tài liệu <svg>, trước khi các bước chặn HTML/XML
        // bên dưới coi nó là trang lỗi.
        let dest_ext = dest
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if (mime == "image/svg+xml" || dest_ext == "svg")
            && String::from_utf8_lossy(trimmed).to_lowercase().contains("<svg")
            && !String::from_utf8_lossy(trimmed).to_lowercase().contains("<html")
        {
            return Ok(());
        }

        // Kiểm tra HTML/XML tag ở đầu nội dung
        let trimmed_lower_slice = if trimmed.len() > 100 {
            &trimmed[..100]
        } else {
            trimmed
        };
        let trimmed_lower_str = String::from_utf8_lossy(trimmed_lower_slice).to_lowercase();

        if trimmed_lower_str.starts_with("<!doctype")
            || trimmed_lower_str.starts_with("<html")
            || trimmed_lower_str.starts_with("<head")
            || trimmed_lower_str.starts_with("<body")
            || trimmed_lower_str.starts_with("<script")
            || trimmed_lower_str.starts_with("<?xml")
            || trimmed_lower_str.starts_with("<!--")
        {
            return Err(format!(
                "Nội dung tệp là trang web HTML/XML thay vì dữ liệu media từ {url}"
            ));
        }

        // Kiểm tra các dấu hiệu Cloudflare Challenge, anti-bot, WAF, trang đăng nhập hoặc lỗi HTML
        let sample_text = String::from_utf8_lossy(&sample).to_lowercase();

        let challenge_markers = [
            "cloudflare",
            "cf-browser-verification",
            "challenge-platform",
            "cf-turnstile",
            "__cf_chl",
            "cf-chl-",
            "just a moment...",
            "checking your browser",
            "verify you are human",
            "verifying you are human",
            "ddos-guard",
            "bot detection",
            "access denied",
            "attention required!",
            "<title>error",
            "<title>40",
            "<title>50",
            "<title>login",
            "<title>sign in",
            "<title>just a moment",
            "<title>attention required",
            "<title>security check",
            "please enable javascript",
            "g-recaptcha",
            "hcaptcha",
            "window._cf_chl_opt",
        ];

        if sample_text.contains("<html") || sample_text.contains("<!doctype") {
            return Err(format!(
                "Phát hiện cấu trúc HTML trong nội dung tải về từ {url}"
            ));
        }

        for marker in challenge_markers {
            if sample_text.contains(marker) {
                return Err(format!(
                    "Phát hiện nội dung lỗi / chống bot / challenge ('{marker}') từ {url}"
                ));
            }
        }

        // Kiểm tra phản hồi JSON
        if trimmed.starts_with(b"{") || trimmed.starts_with(b"[") {
            if file_size <= 65536 {
                if let Ok(full_bytes) = std::fs::read(dest) {
                    if serde_json::from_slice::<serde_json::Value>(&full_bytes).is_ok() {
                        return Err(format!(
                            "Nội dung tệp là dữ liệu JSON thay vì media từ {url}"
                        ));
                    }
                }
            }
            if sample_text.contains("\"error\"")
                || sample_text.contains("\"message\"")
                || sample_text.contains("\"status\"")
                || sample_text.contains("\"code\"")
                || sample_text.contains("\"detail\"")
            {
                return Err(format!(
                    "Nội dung tệp chứa cấu trúc JSON thông báo lỗi từ {url}"
                ));
            }
        }

        // Kiểm tra thông báo lỗi dạng văn bản thuần
        let is_pure_ascii_text = sample.iter().all(|&b| b == b'\r' || b == b'\n' || b == b'\t' || (32..=126).contains(&b));
        if is_pure_ascii_text && !sample.is_empty() {
            let text_lower = sample_text.trim();
            if text_lower.starts_with("error")
                || text_lower.starts_with("unauthorized")
                || text_lower.starts_with("forbidden")
                || text_lower.starts_with("access denied")
                || text_lower.contains("rate limit")
            {
                return Err(format!(
                    "Nội dung tệp là thông báo lỗi dạng văn bản ('{text_lower}') từ {url}"
                ));
            }
        }

        // 5. Kiểm tra chữ ký số Media và extension
        let has_known_media_magic = Self::is_known_media_bytes(&sample);
        if has_known_media_magic {
            return Ok(());
        }

        let is_media_content_type = mime.starts_with("image/")
            || mime.starts_with("video/")
            || mime.starts_with("audio/");

        let ext = dest
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();

        const STRICT_MEDIA_EXTS: &[&str] = &[
            "jpg", "jpeg", "png", "gif", "webp", "mp4", "webm", "mov", "m4v", "mp3", "m4a", "heic",
        ];

        if STRICT_MEDIA_EXTS.contains(&ext.as_str()) {
            return Err(format!(
                "Tệp có đuôi .{ext} nhưng nội dung không khớp với bất kỳ chữ ký (magic bytes) media nào từ {url}"
            ));
        }

        if !is_media_content_type {
            return Err(format!(
                "Tệp không có Content-Type media (nhận được '{mime}') và không khớp chữ ký media từ {url}"
            ));
        }

        Ok(())
    }

    /// Tải 1 URL về đúng đường dẫn bằng curl, kiểm tra tính hợp lệ của media và trả về true nếu thành công
    #[allow(dead_code)]
    pub(crate) async fn curl_to_file(url: &str, referer: &str, dest: &Path) -> bool {
        Self::curl_to_file_with_meta(url, referer, dest).await.0
    }

    /// URL http(s) trỏ tới địa chỉ công khai (không phải localhost / mạng nội bộ).
    /// DNS được phân giải bất đồng bộ: trước đây `to_socket_addrs()` chặn luồng
    /// của tokio trong lúc chờ DNS, mỗi tệp của album chiếm một luồng runtime.
    /// URL gửi cho curl, đã mã hoá như trình duyệt: dấu cách, chữ có dấu trong đường dẫn /
    /// query → `%XX`, tên miền có dấu → punycode, bỏ `#fragment`. curl từ chối URL thô
    /// ("URL rejected: Malformed input") — trang ghi thẳng `<img src="/ảnh đẹp 1.jpg">`
    /// từng phân tích ra đủ ảnh mà tải tệp nào cũng hỏng. Không đọc được thì giữ nguyên
    /// (`is_public_http_url` sẽ từ chối).
    fn request_url(raw: &str) -> String {
        match url::Url::parse(raw.trim()) {
            Ok(mut parsed) => {
                parsed.set_fragment(None);
                parsed.to_string()
            }
            Err(_) => raw.to_string(),
        }
    }

    async fn is_public_http_url(raw_url: &str) -> bool {
        let parsed = match url::Url::parse(raw_url) {
            Ok(value) if matches!(value.scheme(), "http" | "https") => value,
            _ => return false,
        };
        #[cfg(test)]
        if parsed.host_str().is_some_and(|host| host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1") {
            return true;
        }
        let host = match parsed.host_str() {
            Some(value) if !value.eq_ignore_ascii_case("localhost") => value.to_string(),
            _ => return false,
        };
        let port = parsed.port_or_known_default().unwrap_or(443);
        let addresses: Vec<std::net::SocketAddr> = match tokio::net::lookup_host((host.as_str(), port)).await {
            Ok(value) => value.collect(),
            Err(_) => return false,
        };
        !addresses.is_empty()
            && addresses.iter().all(|address| {
                let ip = address.ip();
                !ip.is_loopback()
                    && !ip.is_unspecified()
                    && !ip.is_multicast()
                    && match ip {
                        std::net::IpAddr::V4(value) => {
                            !value.is_private() && !value.is_link_local() && !value.is_broadcast()
                        }
                        std::net::IpAddr::V6(value) => !value.is_unique_local() && !value.is_unicast_link_local(),
                    }
            })
    }

    /// Tải 1 URL về đường dẫn bằng curl, trả về (kết_quả, Content-Type_nhận_được)
    ///
    /// Redirect được đi theo THỦ CÔNG, tối đa `MAX_REDIRECTS` bước, và mỗi bước đều
    /// kiểm tra lại đích có phải địa chỉ công khai không. Trước đây dùng `-L` kèm
    /// `--max-redirs 0` nên mọi URL có chuyển hướng (CDN TikTok, imgur, Reddit...)
    /// đều thất bại với lỗi curl 47.
    pub(crate) async fn curl_to_file_with_meta(
        url: &str,
        referer: &str,
        dest: &Path,
    ) -> (bool, Option<String>) {
        Self::curl_to_file_with_cookies(url, referer, dest, None).await
    }

    /// Như `curl_to_file_with_meta`, kèm tệp cookie Netscape (`curl -b`) cho tệp nằm
    /// sau đăng nhập (tệp đính kèm diễn đàn, CDN dùng cookie ký). Trước đây bước tải
    /// không gửi cookie nào: bài viết cần đăng nhập bóc tách được nhưng tệp tải về
    /// toàn là trang đăng nhập. curl chỉ gửi mỗi cookie cho đúng tên miền / đường dẫn
    /// của nó, kể cả ở các bước chuyển hướng.
    pub(crate) async fn curl_to_file_with_cookies(
        url: &str,
        referer: &str,
        dest: &Path,
        cookie_file: Option<&Path>,
    ) -> (bool, Option<String>) {
        let (ok, content_type, _) = Self::curl_to_file_status(url, referer, dest, cookie_file).await;
        (ok, content_type)
    }

    /// Như `curl_to_file_with_cookies`, kèm mã HTTP cuối cùng (0 nếu không biết) — để
    /// phân biệt "tệp không còn trên máy chủ" (404/410) với lỗi mạng tạm thời.
    pub(crate) async fn curl_to_file_status(
        url: &str,
        referer: &str,
        dest: &Path,
        cookie_file: Option<&Path>,
    ) -> (bool, Option<String>, u16) {
        const MAX_REDIRECTS: usize = 5;
        const META_MARKER: &str = "---CURL_META---";
        const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
        let proxy = SettingsManager::proxy();

        let mut current = Self::request_url(url);
        let mut hops = 0usize;
        loop {
            if !Self::is_public_http_url(&current).await {
                warn!("Từ chối URL tải không hợp lệ hoặc trỏ vào mạng nội bộ");
                let _ = std::fs::remove_file(dest);
                return (false, None, 0);
            }

            let mut cmd = Command::new("curl");
            #[cfg(windows)]
            {
                #[allow(unused_imports)]
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000);
            }
            // Huỷ tải = drop future này (select!/abort). Không có kill_on_drop, curl vẫn
            // chạy ngầm, tiếp tục ăn băng thông và có thể TẠO LẠI tệp đích ngay sau
            // khi bước dọn dẹp đã xoá nó.
            cmd.kill_on_drop(true);
            cmd.arg("-sS")
                .arg("-f")
                // URL là địa chỉ thật, không phải mẫu: không tắt glob thì "anh[1].jpg"
                // báo "bad range" (curl 3), còn "{a,b}" bị nhân thành hai lượt tải.
                .arg("-g")
                .arg("--proto").arg("=http,https")
                .arg("--retry").arg("2")
                .arg("--retry-delay").arg("1")
                .arg("--connect-timeout").arg("20")
                // Không giới hạn tổng thời gian (video lớn trên mạng chậm cần hơn 5 phút),
                // chỉ bỏ cuộc khi kết nối gần như đứng yên suốt 60 giây.
                .arg("--speed-limit").arg("1024")
                .arg("--speed-time").arg("60")
                .arg("-A").arg(USER_AGENT)
                .arg("-e").arg(referer)
                .arg("-w").arg(format!("\n{META_MARKER}\n%{{http_code}}\n%{{content_type}}\n%{{redirect_url}}\n"));
            if let Some(ref p) = proxy {
                cmd.arg("-x").arg(p);
            }
            // `-b` không có dấu "=" mới được curl hiểu là TÊN TỆP (có "=" là chuỗi cookie)
            if let Some(cookie) = cookie_file.filter(|c| c.is_file() && !c.to_string_lossy().contains('=')) {
                cmd.arg("-b").arg(cookie);
            }
            let output = match cmd.arg(&current).arg("-o").arg(dest).output().await {
                Ok(o) => o,
                Err(e) => {
                    warn!("Không thể thực thi lệnh curl cho {current}: {e}");
                    let _ = std::fs::remove_file(dest);
                    return (false, None, 0);
                }
            };

            // Phần sau dấu mốc có vị trí cố định: mã HTTP, Content-Type, URL chuyển hướng.
            // Không lọc dòng trống vì Content-Type của phản hồi 3xx thường rỗng.
            // curl vẫn in phần này khi `-f` gặp lỗi HTTP (mã thoát 22).
            let stdout_str = String::from_utf8_lossy(&output.stdout);
            let mut http_status = 0u16;
            let mut content_type = String::new();
            let mut redirect_url = String::new();
            if let Some(pos) = stdout_str.rfind(META_MARKER) {
                let mut fields = stdout_str[pos + META_MARKER.len()..].lines().skip(1);
                http_status = fields.next().unwrap_or("").trim().parse::<u16>().unwrap_or(0);
                content_type = fields.next().unwrap_or("").trim().to_string();
                redirect_url = fields.next().unwrap_or("").trim().to_string();
            }

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                warn!("curl thất bại khi tải {current} (code {:?}): {}", output.status.code(), stderr.trim());
                let _ = std::fs::remove_file(dest);
                return (false, None, http_status);
            }

            if (300..400).contains(&http_status) && !redirect_url.is_empty() {
                hops += 1;
                if hops > MAX_REDIRECTS {
                    warn!("Quá {MAX_REDIRECTS} lần chuyển hướng khi tải {url}");
                    let _ = std::fs::remove_file(dest);
                    return (false, None, 0);
                }
                current = redirect_url;
                continue;
            }

            if let Err(reason) = Self::validate_downloaded_media(dest, http_status, &content_type, &current) {
                warn!("Tải tệp media không hợp lệ: {reason}");
                let _ = std::fs::remove_file(dest);
                return (false, None, http_status);
            }

            let opt_ct = if content_type.is_empty() { None } else { Some(content_type) };
            return (true, opt_ct, http_status);
        }
    }

    /// curl đủ mới cho chế độ tải hàng loạt: `--parallel` (7.66), `%{urlnum}` và
    /// `%{exitcode}` (7.75). Bản cũ hơn (vd. curl đi kèm Windows 10 đời đầu) dùng lối
    /// tải từng tệp như trước.
    async fn curl_supports_batch() -> bool {
        static SUPPORT: tokio::sync::OnceCell<bool> = tokio::sync::OnceCell::const_new();
        *SUPPORT
            .get_or_init(|| async {
                let mut cmd = Command::new("curl");
                #[cfg(windows)]
                {
                    #[allow(unused_imports)]
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(0x08000000);
                }
                cmd.arg("--version").kill_on_drop(true);
                match tokio::time::timeout(std::time::Duration::from_secs(10), cmd.output()).await {
                    Ok(Ok(out)) if out.status.success() => {
                        Self::curl_version_at_least(&String::from_utf8_lossy(&out.stdout), (7, 75, 0))
                    }
                    _ => false,
                }
            })
            .await
    }

    /// "curl 8.18.0 (x86_64-pc-linux-gnu) libcurl/8.18.0 ..." ≥ `min`?
    fn curl_version_at_least(version_text: &str, min: (u32, u32, u32)) -> bool {
        let Some(version) = version_text.split_whitespace().nth(1) else {
            return false;
        };
        let mut parts = version
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<u32>().unwrap_or(0));
        let found = (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
        );
        found >= min
    }

    /// Giá trị trong tệp cấu hình curl (`-K`): đặt trong ngoặc kép, thoát `\` `"` và ký tự điều khiển.
    fn curl_config_quote(value: &str) -> String {
        let mut out = String::with_capacity(value.len() + 2);
        out.push('"');
        for ch in value.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                _ => out.push(ch),
            }
        }
        out.push('"');
        out
    }

    /// Khoá "scheme://host:port" để chỉ phân giải DNS / kiểm tra mạng nội bộ một lần mỗi máy chủ.
    fn origin_key(raw_url: &str) -> String {
        match url::Url::parse(raw_url) {
            Ok(u) => format!(
                "{}://{}:{}",
                u.scheme(),
                u.host_str().unwrap_or(""),
                u.port_or_known_default().unwrap_or(0)
            ),
            Err(_) => raw_url.to_string(),
        }
    }

    /// Tải nhiều tệp bằng MỘT tiến trình curl (`--parallel`), trả về (thành công,
    /// Content-Type) theo đúng thứ tự `items`. `on_done(n)` báo số tệp đã xong.
    ///
    /// Trước đây mỗi tệp một tiến trình curl, tối đa 2 cùng lúc: mỗi ảnh tốn một lần bắt
    /// tay TCP+TLS mới. Đo với 40 ảnh từ một CDN: 8,8 s → 1,0 s khi dùng lại kết nối
    /// (HTTP/2 ghép nhiều tệp trên một kết nối). Giữ nguyên các bảo vệ của lối tải từng
    /// tệp: chỉ địa chỉ công khai, chuyển hướng đi theo thủ công và kiểm tra lại đích ở
    /// MỖI bước (tối đa 5 bước), tệp HTML/JSON giả làm ảnh bị loại.
    pub(crate) async fn curl_batch_to_files<F>(
        items: &[BatchFileItem],
        cookie_file: Option<&Path>,
        mut on_done: F,
    ) -> Vec<(bool, Option<String>, u16)>
    where
        F: FnMut(usize) + Send,
    {
        const MAX_REDIRECTS: usize = 5;
        // (thành công, Content-Type, mã HTTP cuối cùng — 0 nếu không biết)
        let mut results: Vec<Option<(bool, Option<String>, u16)>> = vec![None; items.len()];
        let mut done = 0usize;
        let mut public_origins: HashMap<String, bool> = HashMap::new();
        // (chỉ số mục, URL hiện tại) — URL đổi sau mỗi lần chuyển hướng
        let mut pending: Vec<(usize, String)> =
            items.iter().enumerate().map(|(i, it)| (i, Self::request_url(&it.url))).collect();

        for _hop in 0..=MAX_REDIRECTS {
            if pending.is_empty() {
                break;
            }
            let mut runnable: Vec<(usize, String)> = Vec::with_capacity(pending.len());
            for (idx, current) in std::mem::take(&mut pending) {
                let key = Self::origin_key(&current);
                let public = match public_origins.get(&key) {
                    Some(v) => *v,
                    None => {
                        let v = Self::is_public_http_url(&current).await;
                        public_origins.insert(key, v);
                        v
                    }
                };
                if public && items[idx].dest.to_str().is_some() {
                    runnable.push((idx, current));
                } else {
                    warn!("Từ chối URL tải không hợp lệ hoặc trỏ vào mạng nội bộ");
                    let _ = std::fs::remove_file(&items[idx].dest);
                    results[idx] = Some((false, None, 0));
                    done += 1;
                    on_done(done);
                }
            }
            if runnable.is_empty() {
                break;
            }

            // Xử lý từng tệp NGAY khi curl báo xong (không đợi cả lượt): thanh tiến trình
            // của album phải chạy dần chứ không đứng ở 0% rồi nhảy lên 100%.
            let mut on_outcome = |pos: usize, outcome: BatchOutcome| {
                let (idx, ref current) = runnable[pos];
                let dest = &items[idx].dest;
                match outcome {
                    BatchOutcome::Redirect(next) => {
                        // Thân phản hồi 3xx không phải tệp: đi tiếp ở lượt sau (kiểm tra lại đích)
                        let _ = std::fs::remove_file(dest);
                        pending.push((idx, next));
                        return;
                    }
                    BatchOutcome::Finished { exit_code: 0, http_status, content_type } => {
                        match Self::validate_downloaded_media(dest, http_status, &content_type, current) {
                            Ok(()) => {
                                let ct = if content_type.is_empty() { None } else { Some(content_type) };
                                results[idx] = Some((true, ct, http_status));
                            }
                            Err(reason) => {
                                warn!("Tải tệp media không hợp lệ: {reason}");
                                let _ = std::fs::remove_file(dest);
                                results[idx] = Some((false, None, http_status));
                            }
                        }
                    }
                    BatchOutcome::Finished { exit_code, http_status, .. } => {
                        warn!("curl thất bại khi tải {current} (mã {exit_code}, HTTP {http_status})");
                        let _ = std::fs::remove_file(dest);
                        results[idx] = Some((false, None, http_status));
                    }
                    BatchOutcome::Missing => {
                        let _ = std::fs::remove_file(dest);
                        results[idx] = Some((false, None, 0));
                    }
                }
                done += 1;
                on_done(done);
            };
            Self::run_curl_batch(&runnable, items, cookie_file, &mut on_outcome).await;
        }

        // Mục còn chuyển hướng sau MAX_REDIRECTS bước
        for (idx, _) in pending {
            warn!("Quá {MAX_REDIRECTS} lần chuyển hướng khi tải {}", items[idx].url);
            let _ = std::fs::remove_file(&items[idx].dest);
            results[idx] = Some((false, None, 0));
            done += 1;
            on_done(done);
        }
        results.into_iter().map(|r| r.unwrap_or((false, None, 0))).collect()
    }

    /// Chạy một tiến trình curl cho mọi mục `runnable` (chỉ số trong `items`, URL hiện tại),
    /// gọi `on_outcome(vị trí trong runnable, kết quả)` ngay khi từng tệp xong — và với
    /// `Missing` cho mọi tệp curl không kịp báo (bị kill, lỗi khởi động).
    async fn run_curl_batch(
        runnable: &[(usize, String)],
        items: &[BatchFileItem],
        cookie_file: Option<&Path>,
        on_outcome: &mut (dyn FnMut(usize, BatchOutcome) + Send),
    ) {
        const PARALLEL: usize = 6;
        const MARKER: &str = "@@CRWL";
        const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
        let mut reported = vec![false; runnable.len()];

        let proxy = SettingsManager::proxy();
        // `-b` không có dấu "=" mới được curl hiểu là TÊN TỆP (có "=" là chuỗi cookie)
        let cookie = cookie_file
            .filter(|c| c.is_file() && !c.to_string_lossy().contains('='))
            .map(|c| c.to_string_lossy().to_string());

        // Cấu hình qua stdin thay vì tham số dòng lệnh: vài trăm URL vượt giới hạn
        // 32 767 ký tự của dòng lệnh Windows.
        // `parallel-immediate`: mặc định curl đợi kết nối đầu tiên tới máy chủ xong để xem có
        // ghép kênh HTTP/2 được không rồi mới chạy các tệp khác — một ảnh đầu chậm là cả
        // album đứng chờ. Các tệp sau vẫn dùng lại các kết nối đã mở.
        let mut config = format!("parallel\nparallel-immediate\nparallel-max = {PARALLEL}\n");
        for (pos, (idx, current)) in runnable.iter().enumerate() {
            let item = &items[*idx];
            if pos > 0 {
                config.push_str("next\n");
            }
            config.push_str(&format!("url = {}\n", Self::curl_config_quote(current)));
            config.push_str(&format!("output = {}\n", Self::curl_config_quote(&item.dest.to_string_lossy())));
            config.push_str(&format!("referer = {}\n", Self::curl_config_quote(&item.referer)));
            config.push_str(&format!("user-agent = {}\n", Self::curl_config_quote(USER_AGENT)));
            config.push_str(
                "silent\nshow-error\nfail\ngloboff\nproto = \"=http,https\"\nretry = 2\nretry-delay = 1\n\
                 connect-timeout = 20\nspeed-limit = 1024\nspeed-time = 60\n",
            );
            // `%{stderr}`: stdout của curl được đệm khi là pipe — kết quả từng tệp chỉ
            // tới lúc cả lượt xong và thanh tiến trình đứng im.
            config.push_str(&format!(
                "write-out = \"%{{stderr}}{MARKER}\\t%{{urlnum}}\\t%{{http_code}}\\t%{{content_type}}\\t%{{redirect_url}}\\t%{{exitcode}}\\n\"\n"
            ));
            if let Some(ref p) = proxy {
                config.push_str(&format!("proxy = {}\n", Self::curl_config_quote(p)));
            }
            if let Some(ref c) = cookie {
                config.push_str(&format!("cookie = {}\n", Self::curl_config_quote(c)));
            }
        }

        let mut cmd = Command::new("curl");
        #[cfg(windows)]
        {
            #[allow(unused_imports)]
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        // Huỷ tải = drop future này: curl phải chết theo, nếu không nó vẫn tải tiếp và
        // có thể tạo lại tệp ngay sau khi bước dọn dẹp đã xoá.
        cmd.arg("-K")
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                warn!("Không thể thực thi curl để tải album: {e}");
                for pos in 0..runnable.len() {
                    on_outcome(pos, BatchOutcome::Missing);
                }
                return;
            }
        };
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            tokio::spawn(async move {
                let _ = stdin.write_all(config.as_bytes()).await;
                let _ = stdin.shutdown().await;
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Some(rest) = line.strip_prefix(MARKER).and_then(|r| r.strip_prefix('\t')) else {
                    if !line.trim().is_empty() {
                        warn!("curl: {}", line.trim());
                    }
                    continue;
                };
                let fields: Vec<&str> = rest.split('\t').collect();
                if fields.len() < 5 {
                    continue;
                }
                let Ok(pos) = fields[0].trim().parse::<usize>() else { continue };
                if pos >= reported.len() || reported[pos] {
                    continue;
                }
                reported[pos] = true;
                let http_status = fields[1].trim().parse::<u16>().unwrap_or(0);
                let redirect = fields[3].trim();
                let exit_code = fields[4].trim().parse::<i32>().unwrap_or(-1);
                on_outcome(
                    pos,
                    if (300..400).contains(&http_status) && !redirect.is_empty() {
                        BatchOutcome::Redirect(redirect.to_string())
                    } else {
                        BatchOutcome::Finished { exit_code, http_status, content_type: fields[2].trim().to_string() }
                    },
                );
            }
        }
        let _ = child.wait().await;
        for (pos, was_reported) in reported.into_iter().enumerate() {
            if !was_reported {
                on_outcome(pos, BatchOutcome::Missing);
            }
        }
    }

    /// Nén toàn bộ tệp và thư mục con trong `src_dir` thành tệp ZIP tại `zip_path` bằng crate native `zip`
    #[allow(dead_code)]
    pub fn compress_dir_to_zip(src_dir: &Path, zip_path: &Path) -> Result<(), String> {
        Self::compress_dir_to_zip_with(src_dir, zip_path, None, false)
            .map(|_| ())
            .map_err(|f| f.message)
    }

    /// Nén `src_dir` vào `zip_path`, dừng sớm khi `abort` được bật.
    ///
    /// `move_files = true`: xoá từng tệp gốc ngay khi mục của nó trong ZIP đã hoàn
    /// tất và được đẩy xuống đĩa. Nén 10 video × 2 GB nhờ vậy chỉ cần ~10 GB + 1
    /// tệp lớn nhất, thay vì 20 GB (bản gốc + ZIP) rồi mới xoá thư mục.
    /// Khi lỗi giữa chừng, ZIP vẫn được đóng lại hợp lệ với các tệp đã chuyển
    /// (xem `ZipFailure::moved_files`), phần còn lại vẫn nằm trong thư mục.
    pub fn compress_dir_to_zip_with(
        src_dir: &Path,
        zip_path: &Path,
        abort: Option<&std::sync::atomic::AtomicBool>,
        move_files: bool,
    ) -> Result<usize, ZipFailure> {
        let fail = |message: String| ZipFailure { message, moved_files: 0 };
        let file = std::fs::File::create(zip_path)
            .map_err(|e| fail(format!("Không thể tạo tệp zip: {e}")))?;
        let mut zip = zip::ZipWriter::new(std::io::BufWriter::with_capacity(1 << 20, file));
        let mut state = ZipMoveState::default();

        let res = Self::write_zip_entries(&mut zip, src_dir, zip_path, abort, move_files, &mut state);
        if let Err(message) = res {
            let cancelled = abort
                .map(|a| a.load(std::sync::atomic::Ordering::Relaxed))
                .unwrap_or(false);
            if move_files && state.moved > 0 && !cancelled {
                // Mục cuối luôn là tệp CHƯA xoá bản gốc (có thể đang ghi dở): gỡ
                // nó ra rồi đóng ZIP để các tệp đã chuyển vẫn giải nén được.
                let _ = zip.abort_file();
                if let Err(e) = zip.finish().map_err(|e| e.to_string()).and_then(|mut w| {
                    std::io::Write::flush(&mut w).map_err(|e| e.to_string())
                }) {
                    warn!("Không đóng được ZIP dở dang {:?}: {e}", zip_path);
                }
            }
            return Err(ZipFailure { message, moved_files: state.moved });
        }

        let finished = zip
            .finish()
            .map_err(|e| format!("Lỗi hoàn tất tệp zip: {e}"))
            .and_then(|mut w| {
                std::io::Write::flush(&mut w).map_err(|e| format!("Lỗi lưu tệp zip: {e}"))
            });
        if let Err(message) = finished {
            return Err(ZipFailure { message, moved_files: state.moved });
        }
        if let Some(last) = state.pending.take() {
            Self::remove_moved_source(&last, &mut state.moved);
        }
        Ok(state.zipped)
    }

    fn write_zip_entries<W: std::io::Write + std::io::Seek>(
        zip: &mut zip::ZipWriter<W>,
        src_dir: &Path,
        zip_path: &Path,
        abort: Option<&std::sync::atomic::AtomicBool>,
        move_files: bool,
        state: &mut ZipMoveState,
    ) -> Result<(), String> {
        use std::io::{Read, Write};
        let is_aborted = || abort.map(|a| a.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(false);

        let mut buf = vec![0u8; 1 << 20];
        let walker = walkdir::WalkDir::new(src_dir).sort_by_file_name();
        for entry in walker.into_iter().filter_map(|e| e.ok()) {
            if is_aborted() {
                return Err("Đã hủy nén ZIP".to_string());
            }
            let path = entry.path();
            // Không ghi mục thư mục riêng: đường dẫn "sub/a.mp4" đã đủ để giải nén
            // tạo lại thư mục, và nhờ vậy mục cuối trong ZIP luôn là một tệp —
            // điều kiện để `abort_file()` gỡ đúng mục khi lỗi.
            if path == src_dir || path == zip_path || !path.is_file() {
                continue;
            }
            // Tệp dở dang của yt-dlp/aria2c (khi một video lỗi giữa chừng) không có
            // giá trị với người dùng và có thể rất lớn.
            let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
            if [".part", ".ytdl", ".aria2", ".temp"].iter().any(|ext| name.ends_with(ext))
                || name.contains(".part-Frag")
            {
                continue;
            }

            let relative_path = path
                .strip_prefix(src_dir)
                .map_err(|e| format!("Lỗi xác định đường dẫn tương đối: {e}"))?;
            let path_str = relative_path.to_string_lossy().replace('\\', "/");

            // Media phổ biến đã được nén sẵn; Deflate lại video/ảnh chỉ làm
            // tăng CPU và thời gian đóng gói mà hầu như không giảm kích thước.
            let extension = path
                .extension()
                .and_then(|value| value.to_str())
                .map(|value| value.to_ascii_lowercase());
            let method = match extension.as_deref() {
                Some("jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "avif" | "mp4" | "mkv" | "mov" | "webm" | "m4v" | "mp3" | "m4a" | "flac" | "wav" | "aac" | "ogg" | "opus" | "zip" | "7z" | "rar") => {
                    zip::CompressionMethod::Stored
                }
                _ => zip::CompressionMethod::Deflated,
            };
            // Tệp >= 4 GiB (video dài) bắt buộc bật ZIP64, nếu không crate `zip`
            // trả lỗi "Large file option has not been set" giữa chừng.
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(method)
                .large_file(size >= u32::MAX as u64);
            let mut f = std::fs::File::open(path)
                .map_err(|e| format!("Không thể mở tệp {}: {e}", path.display()))?;
            zip.start_file(&path_str, options)
                .map_err(|e| format!("Lỗi tạo mục tệp trong zip: {e}"))?;

            // start_file() đã chốt kích thước/CRC của mục trước: đẩy xuống OS rồi
            // mới xoá tệp gốc của mục đó.
            if let Some(prev) = state.pending.take() {
                zip.flush().map_err(|e| format!("Lỗi ghi dữ liệu vào zip: {e}"))?;
                Self::remove_moved_source(&prev, &mut state.moved);
            }

            loop {
                if is_aborted() {
                    return Err("Đã hủy nén ZIP".to_string());
                }
                let n = f
                    .read(&mut buf)
                    .map_err(|e| format!("Không thể đọc tệp {}: {e}", path.display()))?;
                if n == 0 {
                    break;
                }
                zip.write_all(&buf[..n])
                    .map_err(|e| format!("Lỗi ghi dữ liệu vào zip: {e}"))?;
            }
            state.zipped += 1;
            if move_files {
                state.pending = Some(path.to_path_buf());
            }
        }
        Ok(())
    }

    fn remove_moved_source(path: &Path, moved: &mut usize) {
        match std::fs::remove_file(path) {
            Ok(()) => *moved += 1,
            Err(e) => warn!("Đã nén nhưng không xoá được tệp gốc {:?}: {e}", path),
        }
    }
}

/// Lỗi khi nén ZIP. `moved_files > 0`: đã có tệp gốc bị xoá sau khi chuyển vào
/// ZIP, nên tệp ZIP dở KHÔNG được xoá (nó đang giữ bản duy nhất của các tệp đó).
#[derive(Debug)]
pub struct ZipFailure {
    pub message: String,
    pub moved_files: usize,
}

#[derive(Default)]
struct ZipMoveState {
    /// Tệp đã ghi xong vào ZIP nhưng chưa xoá bản gốc (mục của nó chưa được chốt)
    pending: Option<PathBuf>,
    moved: usize,
    zipped: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectFileItem {
    pub url: String,
    pub filename: Option<String>,
    pub referer: Option<String>,
}

/// Một tệp trong lượt tải hàng loạt bằng một tiến trình curl.
pub(crate) struct BatchFileItem {
    pub url: String,
    /// Header Referer đã chuẩn hoá (xem `get_referer_for_url`)
    pub referer: String,
    pub dest: PathBuf,
}

/// Kết quả curl báo về cho một tệp của lượt tải hàng loạt.
enum BatchOutcome {
    Finished { exit_code: i32, http_status: u16, content_type: String },
    /// 3xx: đích mới phải được kiểm tra (mạng nội bộ) trước khi tải tiếp
    Redirect(String),
    /// curl không báo gì về tệp này (bị kill, lỗi khởi động)
    Missing,
}

#[cfg(test)]
mod tests {
    use super::DownloaderService as D;
    use super::BatchFileItem;
    use std::path::PathBuf;
    use std::sync::Arc;

    #[test]
    fn single_pass_maps_to_full_download_share() {
        assert_eq!(D::weighted_percent(0, 1, 0.0), 0.0);
        assert_eq!(D::weighted_percent(0, 1, 50.0), 48.0);
        assert_eq!(D::weighted_percent(0, 1, 100.0), 96.0);
    }

    #[test]
    fn two_passes_never_reach_full_before_the_second_one() {
        // Lượt 1 xong chỉ mới là nửa đường — không được nhảy lên 100%
        assert_eq!(D::weighted_percent(0, 2, 100.0), 48.0);
        assert_eq!(D::weighted_percent(1, 2, 0.0), 48.0);
        assert_eq!(D::weighted_percent(1, 2, 100.0), 96.0);
    }

    #[test]
    fn progress_is_monotonic_across_a_two_pass_download() {
        let script = [(0, 0.0), (0, 40.0), (0, 100.0), (1, 0.0), (1, 30.0), (1, 100.0)];
        let mut last = 0.0;
        for (pass, pct) in script {
            let now = D::weighted_percent(pass, 2, pct);
            assert!(now >= last, "tiến trình bị tụt: {last} -> {now}");
            last = now;
        }
        assert_eq!(last, 96.0);
    }

    #[test]
    fn out_of_range_inputs_stay_clamped() {
        assert_eq!(D::weighted_percent(0, 0, 200.0), 96.0);
        assert_eq!(D::weighted_percent(9, 2, -5.0), 48.0);
    }

    #[test]
    fn expected_passes_are_read_from_the_yt_dlp_info_line() {
        let re = regex::Regex::new(r"Downloading \d+ format\(s\): (\S+)").unwrap();
        assert_eq!(D::parse_expected_passes(&re, "[info] abc: Downloading 1 format(s): mp4"), Some(1));
        assert_eq!(D::parse_expected_passes(&re, "[info] abc: Downloading 1 format(s): 137+140"), Some(2));
        assert_eq!(D::parse_expected_passes(&re, "[info] abc: Downloading 1 format(s): hls-1080+hls-audio"), Some(2));
        assert_eq!(D::parse_expected_passes(&re, "[download] Destination: /tmp/a.mp4"), None);
    }

    #[test]
    fn postprocess_lines_are_recognised() {
        assert_eq!(
            D::postprocess_phase("[VideoRemuxer] Remuxing video from mp4 to mkv; Destination: /tmp/a.mkv"),
            Some("Đang đóng gói lại container...")
        );
        assert_eq!(D::postprocess_phase("[ExtractAudio] Destination: /tmp/a.mp3"), Some("Đang tách âm thanh..."));
        assert_eq!(D::postprocess_phase("[download] Destination: /tmp/a.mp4"), None);
        assert_eq!(D::postprocess_phase("/tmp/a.mkv"), None);
    }

    #[test]
    fn ytdlp_progress_lines_are_parsed_correctly() {
        // Các dòng dưới đây lấy nguyên văn từ yt-dlp 2026.08.19 với template của app

        // Có Content-Length: phần trăm dùng được, các trường có đệm khoảng trắng
        let p = D::parse_ytdlp_progress("  0.3%|   4.26MiB/s|00:00|mp4|   7.00KiB|2621440");
        assert_eq!(p.percent, Some(0.3));
        assert_eq!(p.speed, "4.26MiB/s");
        assert_eq!(p.eta, "00:00");
        assert_eq!(p.format_id, "mp4");
        assert_eq!(p.downloaded, "7.00KiB");

        // Vài giây đầu: chưa đo được tốc độ / ETA
        let p = D::parse_ytdlp_progress("  0.0%| Unknown B/s|Unknown|mp4|   1.00KiB|2621440");
        assert_eq!(p.percent, Some(0.0));
        assert_eq!(p.speed, "");
        assert_eq!(p.eta, "");

        // Không có Content-Length: yt-dlp in "0.0%" nhưng thật ra là chưa rõ tiến độ
        let p = D::parse_ytdlp_progress("  0.0%|   1.02MiB/s|Unknown|mp4|   3.00KiB|NA");
        assert_eq!(p.percent, None);
        assert_eq!(p.speed, "1.02MiB/s");
        assert_eq!(p.downloaded, "3.00KiB");

        // Dòng kết thúc lượt: không có ETA / số byte đã nhận
        let p = D::parse_ytdlp_progress("100.0%|1.24MiB/s|NA|mp4|NA|2621440");
        assert_eq!(p.percent, Some(100.0));
        assert_eq!(p.eta, "");
        assert_eq!(p.downloaded, "");

        // Phiên bản yt-dlp khác có thể in "N/A%"; format_id "NA" coi như không có
        let p = D::parse_ytdlp_progress("  N/A%|   1.10MiB/s|Unknown|NA|   5.00MiB|NA");
        assert_eq!(p.percent, None);
        assert_eq!(p.format_id, "");
    }

    #[test]
    fn aria2c_summary_lines_are_parsed_correctly() {
        let re = regex::Regex::new(
            r"\[(?:#\w+|===)\s+([\d\.]+[A-Za-z]+)\s*/\s*([\d\.]+[A-Za-z]+)\s*\((\d+(?:\.\d+)?)%\)(?:.*?DL:([\d\.]+[A-Za-z]+))?(?:.*?ETA:([^\s\]]+))?"
        ).unwrap();

        // 1. Dòng summary tiêu chuẩn có đầy đủ GID, %, CN, DL speed, ETA
        let line1 = "[#2a3b4c 14.5MiB/45.2MiB(32%) CN:8 DL:2.4MiB ETA:12s]";
        let res1 = D::parse_aria2c_progress(&re, line1).expect("Phải parse được line1");
        assert_eq!(res1.percent, 32.0);
        assert_eq!(res1.downloaded, "14.5MiB");
        assert_eq!(res1.total, "45.2MiB");
        assert_eq!(res1.speed, "2.4MiB/s");
        assert_eq!(res1.eta, "12s");

        // 2. Dòng summary khi mới bắt đầu (chưa có ETA)
        let line2 = "[#2a3b4c 1.2MiB/45.2MiB(2%) CN:8 DL:1.1MiB]";
        let res2 = D::parse_aria2c_progress(&re, line2).expect("Phải parse được line2");
        assert_eq!(res2.percent, 2.0);
        assert_eq!(res2.downloaded, "1.2MiB");
        assert_eq!(res2.total, "45.2MiB");
        assert_eq!(res2.speed, "1.1MiB/s");
        assert_eq!(res2.eta, "");

        // 3. Dòng tổng thể [=== ...]
        let line3 = "[=== 100MiB/200MiB(50%) CN:16 DL:10.5MiB ETA:10s]";
        let res3 = D::parse_aria2c_progress(&re, line3).expect("Phải parse được line3");
        assert_eq!(res3.percent, 50.0);
        assert_eq!(res3.downloaded, "100MiB");
        assert_eq!(res3.total, "200MiB");
        assert_eq!(res3.speed, "10.5MiB/s");
        assert_eq!(res3.eta, "10s");

        // 4. Dòng có ký tự \r do aria2c in-place console readout
        let line4 = "[#1 1MiB/10MiB(10%)]\r[#1 3MiB/10MiB(30%) CN:4 DL:3.0MiB ETA:5s]";
        let res4 = D::parse_aria2c_progress(&re, line4).expect("Phải parse được line4 chứa \\r");
        assert_eq!(res4.percent, 30.0);
        assert_eq!(res4.downloaded, "3MiB");
        assert_eq!(res4.total, "10MiB");
        assert_eq!(res4.speed, "3.0MiB/s");
        assert_eq!(res4.eta, "5s");

        // 5. Các dòng không liên quan hoặc rác
        assert!(D::parse_aria2c_progress(&re, "[download] Destination: /tmp/a.mp4").is_none());
        assert!(D::parse_aria2c_progress(&re, "Random debug line").is_none());
        assert!(D::parse_aria2c_progress(&re, "").is_none());
    }

    #[test]
    fn format_suffix_is_only_stripped_when_numeric() {
        assert_eq!(super::strip_format_suffix("Video [abc].f137"), "Video [abc]");
        // Tiêu đề chứa ".f" không được cắt cụt thành "a" (từng xoá nhầm mọi tệp bắt đầu bằng "a")
        assert_eq!(super::strip_format_suffix("a.film [xyz]"), "a.film [xyz]");
        assert_eq!(super::strip_format_suffix("photo.f"), "photo.f");
    }

    #[test]
    fn cancel_cleanup_never_touches_unrelated_files() {
        let dir = std::env::temp_dir().join(format!("test_cleanup_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let start = std::time::SystemTime::now() - std::time::Duration::from_secs(1);

        // Tệp của tác vụ bị huỷ
        let own = dir.join("a.film [xyz].f137.mp4");
        std::fs::write(dir.join("a.film [xyz].f137.mp4.part"), b"p").unwrap();
        std::fs::write(dir.join("a.film [xyz].webp"), b"t").unwrap();
        // Tệp khác của người dùng / của một lượt tải song song khác
        std::fs::write(dir.join("anh_gia_dinh.jpg"), b"u").unwrap();
        std::fs::write(dir.join("Other [id2].f140.m4a.part"), b"o").unwrap();

        super::cleanup_task_files(Some(&dir), &[own], &[], start);

        assert!(!dir.join("a.film [xyz].f137.mp4.part").exists());
        assert!(!dir.join("a.film [xyz].webp").exists());
        assert!(dir.join("anh_gia_dinh.jpg").exists());
        assert!(dir.join("Other [id2].f140.m4a.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumbnail_embed_failure_is_not_a_download_failure() {
        let lines = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(D::is_thumbnail_embed_only_failure(&lines(&[
            "WARNING: something",
            "ERROR: Postprocessing: module mutagen was not found. Please install using `python3 -m pip install mutagen`",
        ])));
        assert!(D::is_thumbnail_embed_only_failure(&lines(&[
            "ERROR: Postprocessing: Supported filetypes for thumbnail embedding are: mp3, mkv/mka, ogg/opus/flac, m4a/mp4/m4v/mov",
        ])));
        assert!(!D::is_thumbnail_embed_only_failure(&lines(&[
            "ERROR: [youtube] abc: Sign in to confirm you're not a bot",
        ])));
        assert!(!D::is_thumbnail_embed_only_failure(&lines(&[])));
    }

    #[test]
    fn zip_cancellation_stops_and_skips_partial_files() {
        let src = std::env::temp_dir().join(format!("test_zip_cancel_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.jpg"), b"x").unwrap();
        std::fs::write(src.join("b.mp4.part"), b"partial").unwrap();

        let zip_path = std::env::temp_dir().join(format!("test_zip_cancel_{}.zip", uuid::Uuid::new_v4()));
        let aborted = std::sync::atomic::AtomicBool::new(true);
        assert!(D::compress_dir_to_zip_with(&src, &zip_path, Some(&aborted), true).is_err());
        assert!(src.join("a.jpg").exists(), "huỷ trước khi nén xong không được xoá tệp gốc");

        let _ = std::fs::remove_file(&zip_path);
        D::compress_dir_to_zip(&src, &zip_path).unwrap();
        let archive = zip::ZipArchive::new(std::fs::File::open(&zip_path).unwrap()).unwrap();
        let names: Vec<&str> = archive.file_names().collect();
        assert_eq!(names, vec!["a.jpg"]);

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_file(&zip_path);
    }

    #[test]
    fn move_mode_empties_the_source_dir_and_keeps_every_file_in_the_zip() {
        use std::io::Read;
        let src = std::env::temp_dir().join(format!("test_zip_move_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(src.join("sub")).unwrap();
        for i in 0..5 {
            std::fs::write(src.join(format!("video_{i}.mp4")), vec![i as u8; 300_000]).unwrap();
        }
        std::fs::write(src.join("sub/anh.jpg"), b"jpg").unwrap();
        std::fs::write(src.join("dang_tai.mp4.part"), b"partial").unwrap();

        let zip_path = std::env::temp_dir().join(format!("test_zip_move_{}.zip", uuid::Uuid::new_v4()));
        let zipped = D::compress_dir_to_zip_with(&src, &zip_path, None, true).unwrap();
        assert_eq!(zipped, 6);

        // Mọi tệp đã nén đều bị xoá bản gốc; tệp .part bị bỏ qua nên vẫn còn
        for i in 0..5 {
            assert!(!src.join(format!("video_{i}.mp4")).exists());
        }
        assert!(!src.join("sub/anh.jpg").exists());
        assert!(src.join("dang_tai.mp4.part").exists());

        let mut archive = zip::ZipArchive::new(std::fs::File::open(&zip_path).unwrap()).unwrap();
        assert_eq!(archive.len(), 6);
        for i in 0..5 {
            let mut data = Vec::new();
            archive.by_name(&format!("video_{i}.mp4")).unwrap().read_to_end(&mut data).unwrap();
            assert_eq!(data, vec![i as u8; 300_000]);
        }

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_file(&zip_path);
    }

    #[cfg(unix)]
    #[test]
    fn move_mode_failure_keeps_a_valid_zip_with_the_already_moved_files() {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        let src = std::env::temp_dir().join(format!("test_zip_move_fail_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.mp4"), b"aaaa").unwrap();
        std::fs::write(src.join("b.mp4"), b"bbbb").unwrap();
        // c.mp4 không đọc được → lỗi xảy ra sau khi a.mp4 đã chuyển hẳn vào ZIP
        let c = src.join("c.mp4");
        std::fs::write(&c, b"cccc").unwrap();
        std::fs::set_permissions(&c, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&c).is_ok() {
            // Chạy với quyền root: không giả lập được lỗi đọc
            let _ = std::fs::remove_dir_all(&src);
            return;
        }

        let zip_path = std::env::temp_dir().join(format!("test_zip_move_fail_{}.zip", uuid::Uuid::new_v4()));
        let err = D::compress_dir_to_zip_with(&src, &zip_path, None, true).unwrap_err();
        assert_eq!(err.moved_files, 1);

        // a.mp4 chỉ còn trong ZIP; b.mp4 (chưa chốt) và c.mp4 vẫn còn bản gốc
        assert!(!src.join("a.mp4").exists());
        assert!(src.join("b.mp4").exists());
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&zip_path).unwrap())
            .expect("ZIP dở vẫn phải mở được");
        assert_eq!(archive.len(), 1);
        let mut data = String::new();
        archive.by_name("a.mp4").unwrap().read_to_string(&mut data).unwrap();
        assert_eq!(data, "aaaa");

        std::fs::set_permissions(&c, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_file(&zip_path);
    }

    #[test]
    fn audio_presets_keep_their_format_and_bitrate() {
        // UI gửi isAudio + formatId của preset; trước đây mọi preset đều ra MP3.
        assert_eq!(D::audio_target(None, None, Some("flac_lossless")), ("flac", "0".to_string()));
        assert_eq!(D::audio_target(None, None, Some("wav_lossless")), ("wav", "0".to_string()));
        assert_eq!(D::audio_target(None, None, Some("alac_lossless")), ("alac", "0".to_string()));
        assert_eq!(D::audio_target(None, None, Some("opus_best")), ("opus", "0".to_string()));
        assert_eq!(D::audio_target(None, None, Some("mp3_320k")), ("mp3", "320K".to_string()));
        assert_eq!(D::audio_target(None, None, Some("mp3_192k")), ("mp3", "192K".to_string()));
        assert_eq!(D::audio_target(None, None, Some("m4a_aac")), ("m4a", "256K".to_string()));
        assert_eq!(D::audio_target(None, None, Some("ogg_vorbis")), ("vorbis", "192K".to_string()));
        // Giá trị gửi riêng được ưu tiên
        assert_eq!(D::audio_target(Some("m4a"), Some("128k"), Some("mp3_320k")), ("m4a", "128K".to_string()));
        assert_eq!(D::audio_target(None, None, None), ("mp3", "0".to_string()));
    }

    #[test]
    fn login_errors_get_an_actionable_message() {
        let msg = D::summarize_ytdlp_error(&[
            "[debug] something".to_string(),
            "ERROR: [instagram] Requested content is not available, rate-limit reached or login required".to_string(),
        ]);
        assert!(msg.contains("Cookie Manager"), "thiếu hướng dẫn: {msg}");
    }

    #[test]
    fn empty_stderr_gives_empty_summary() {
        assert_eq!(D::summarize_ytdlp_error(&[]), "");
    }

    #[test]
    fn utf8_truncation_handles_multibyte_characters() {
        let long_vn = "Tiếng Việt có dấu kiểm tra cắt chuỗi an toàn không bị panic khi gặp ký tự UTF-8 đa byte. ".repeat(10);
        let summary = D::summarize_ytdlp_error(&[format!("ERROR: {long_vn}")]);
        assert!(summary.ends_with("..."));
        assert_eq!(summary.chars().count(), 303);
    }

    #[test]
    fn extension_follows_the_real_url_not_a_hardcoded_guess() {
        assert_eq!(D::guess_extension("https://cdn/x/video.mp4?token=abc&x=1"), "mp4");
        // CDN Instagram tra ve JPEG du URL co duoi .heic
        assert_eq!(D::guess_extension("https://cdn/x/photo.heic?stp=dst-jpg_e35_tt6"), "jpg");
        assert_eq!(D::guess_extension("https://cdn/x/photo.heic"), "heic");
        assert_eq!(D::guess_extension("https://cdn/x/photo.JPEG"), "jpg");
        assert_eq!(D::guess_extension("https://cdn/x/video.m4s"), "m4s");
        assert_eq!(D::guess_extension("https://cdn/x/video.ts"), "ts");
        assert_eq!(D::guess_extension("https://cdn/x/manifest.m3u8"), "m3u8");
        assert_eq!(D::guess_extension("https://cdn/x/image.avif"), "avif");
        assert_eq!(D::guess_extension("https://cdn/x/image.svg"), "svg");
        assert_eq!(D::guess_extension("https://cdn/x/nostem"), "");
    }

    #[test]
    fn file_names_are_stripped_of_path_separators() {
        assert_eq!(D::sanitize_file_name("a/b:c*d", "fb"), "a_b_c_d");
        assert_eq!(D::sanitize_file_name("   ", "fb"), "fb");
        assert_eq!(D::sanitize_file_name("....", "fb"), "fb");
        assert_eq!(D::sanitize_file_name("../../etc/passwd", "fb"), "___etc_passwd");
        assert_eq!(D::sanitize_file_name("a\0b", "fb"), "a_b");
    }

    #[test]
    fn long_utf8_file_names_are_truncated_by_bytes_without_breaking_characters() {
        let name = "Ảnh mùa thu Việt Nam ".repeat(30);
        let safe = D::sanitize_file_name(&name, "media");

        assert!(safe.len() <= 120);
        assert!(safe.is_char_boundary(safe.len()));
        assert!(!safe.ends_with('.'));
        assert!(!safe.is_empty());
    }

    #[tokio::test]
    async fn test_batch_collision_same_title_no_overwrite_and_unique_titles() {
        let temp_dir = std::env::temp_dir().join(format!("test_batch_collision_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        // Part A: 3 media có CÙNG title "image"
        let mut reserved = std::collections::HashSet::new();
        let items_same_title = vec![
            ("image", "jpg", "content 1"),
            ("image", "jpg", "content 2"),
            ("image", "jpg", "content 3"),
        ];

        let mut paths_same_title = Vec::new();
        for (title, ext, content) in &items_same_title {
            let path = D::resolve_collision_free_path(&temp_dir, title, ext, &mut reserved);
            std::fs::write(&path, content.as_bytes()).unwrap();
            paths_same_title.push(path);
        }

        // Kiểm tra tất cả file đều tồn tại, có đường dẫn riêng biệt và KHÔNG bị overwrite
        assert_eq!(paths_same_title.len(), 3);
        assert_ne!(paths_same_title[0], paths_same_title[1]);
        assert_ne!(paths_same_title[1], paths_same_title[2]);
        assert_ne!(paths_same_title[0], paths_same_title[2]);

        for (idx, path) in paths_same_title.iter().enumerate() {
            assert!(path.exists(), "Tệp phải tồn tại: {:?}", path);
            let read_content = std::fs::read_to_string(path).unwrap();
            assert_eq!(read_content, format!("content {}", idx + 1), "Nội dung tệp không được bị ghi đè");
        }

        // Part B: Media có normal unique titles
        let items_unique = vec![
            ("sunset_101", "jpg", "sunset bytes"),
            ("portrait_102", "jpg", "portrait bytes"),
        ];
        let mut paths_unique = Vec::new();
        for (title, ext, content) in &items_unique {
            let path = D::resolve_collision_free_path(&temp_dir, title, ext, &mut reserved);
            std::fs::write(&path, content.as_bytes()).unwrap();
            paths_unique.push(path);
        }

        assert_eq!(paths_unique[0], temp_dir.join("sunset_101.jpg"));
        assert_eq!(paths_unique[1], temp_dir.join("portrait_102.jpg"));
        assert_eq!(std::fs::read_to_string(&paths_unique[0]).unwrap(), "sunset bytes");
        assert_eq!(std::fs::read_to_string(&paths_unique[1]).unwrap(), "portrait bytes");

        let _ = std::fs::remove_dir_all(&temp_dir);
        println!("TEST #1: PASS");
    }

    #[tokio::test]
    async fn test_batch_collision_clean_state_concurrent_race_conditions() {
        // Lặp lại test batch collision từ TRẠNG THÁI SẠCH
        let temp_dir = std::env::temp_dir().join(format!("test_race_condition_{}", uuid::Uuid::new_v4()));
        if temp_dir.exists() {
            let _ = std::fs::remove_dir_all(&temp_dir);
        }
        std::fs::create_dir_all(&temp_dir).unwrap();

        // Giả lập 8 media đều có cùng title "image" hoặc "image.jpg" tải concurrent
        let total_items = 8;
        let mut reserved = std::collections::HashSet::new();
        let mut planned = Vec::with_capacity(total_items);

        for i in 0..total_items {
            let path = D::resolve_collision_free_path(&temp_dir, "image.jpg", "jpg", &mut reserved);
            planned.push((i, path));
        }

        // Kiểm tra toàn bộ path đã cấp phát trước đều độc nhất
        let distinct_paths: std::collections::HashSet<_> = planned.iter().map(|(_, p)| p.clone()).collect();
        assert_eq!(distinct_paths.len(), total_items, "Tất cả các path được cấp phát phải độc nhất");

        // Chạy concurrent qua tokio::spawn mô phỏng MAX_PARALLEL tải cùng lúc để kiểm tra race condition
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(5));
        let mut handles = Vec::new();

        for (item_id, target_file) in planned {
            let sem = std::sync::Arc::clone(&semaphore);
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire_owned().await.unwrap();
                tokio::time::sleep(tokio::time::Duration::from_millis(5 * (item_id as u64 % 3 + 1))).await;
                std::fs::write(&target_file, format!("unique payload data for item {item_id}")).unwrap();
                target_file
            }));
        }

        let mut completed_paths = Vec::new();
        for handle in handles {
            let path = handle.await.unwrap();
            completed_paths.push(path);
        }

        assert_eq!(completed_paths.len(), total_items);

        // Kiểm tra tất cả file đều tồn tại và nội dung nguyên vẹn, không bị race condition ghi đè
        for i in 0..total_items {
            let expected_name = if i == 0 {
                "image.jpg".to_string()
            } else {
                format!("image_{i}.jpg")
            };
            let expected_file = temp_dir.join(&expected_name);
            assert!(expected_file.exists(), "Tệp {:?} phải tồn tại sau khi tải concurrent", expected_file);
            let content = std::fs::read_to_string(&expected_file).unwrap();
            assert_eq!(content, format!("unique payload data for item {i}"));
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
        println!("TEST #2: PASS");
    }

    /// #4 — mỗi album phải vào một thư mục SẠCH, không dùng lại thư mục còn tệp cũ
    /// (nếu không, bước nén ZIP sẽ gói lẫn tệp của lần tải trước).
    #[test]
    fn album_dir_is_never_reused_when_it_still_has_files() {
        let base = std::env::temp_dir().join(format!("test_album_alloc_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();

        // Lần 1: thư mục chưa tồn tại → dùng đúng tên album
        let first = D::allocate_album_dir(&base, "Album");
        assert_eq!(first, base.join("Album"));
        std::fs::create_dir_all(&first).unwrap();

        // Thư mục tồn tại nhưng RỖNG → vẫn dùng lại được
        assert_eq!(D::allocate_album_dir(&base, "Album"), first);

        // Có tệp cũ bên trong → phải cấp thư mục mới
        std::fs::write(first.join("anh_cu.jpg"), b"stale").unwrap();
        let second = D::allocate_album_dir(&base, "Album");
        assert_eq!(second, base.join("Album_1"));
        assert_ne!(second, first);

        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("anh_moi.jpg"), b"new").unwrap();
        let third = D::allocate_album_dir(&base, "Album");
        assert_eq!(third, base.join("Album_2"));

        // Tệp cũ không bị đụng tới
        assert_eq!(std::fs::read_to_string(first.join("anh_cu.jpg")).unwrap(), "stale");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// #5 — ZIP mới không được ghi đè ZIP cũ cùng tên
    #[test]
    fn zip_name_does_not_overwrite_an_existing_archive() {
        let base = std::env::temp_dir().join(format!("test_zip_name_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();

        let mut reserved = std::collections::HashSet::new();
        let p1 = D::resolve_collision_free_path(&base, "Album.zip", "zip", &mut reserved);
        assert_eq!(p1, base.join("Album.zip"));
        std::fs::write(&p1, b"zip cu").unwrap();

        let mut reserved2 = std::collections::HashSet::new();
        let p2 = D::resolve_collision_free_path(&base, "Album.zip", "zip", &mut reserved2);
        assert_ne!(p2, p1, "ZIP thứ hai phải có tên khác");
        assert_eq!(p2, base.join("Album_1.zip"));

        // Nội dung ZIP cũ còn nguyên
        assert_eq!(std::fs::read_to_string(&p1).unwrap(), "zip cu");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// #3 — compress_dir_to_zip phải trả lỗi (không im lặng) khi không ghi được
    #[test]
    fn compress_dir_to_zip_reports_failure_instead_of_pretending_success() {
        let src = std::env::temp_dir().join(format!("test_zip_fail_src_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.jpg"), b"x").unwrap();

        // Ghi ZIP vào một đường dẫn không thể tạo được (thư mục cha không tồn tại)
        let bad_zip = std::env::temp_dir()
            .join(format!("khong_ton_tai_{}", uuid::Uuid::new_v4()))
            .join("out.zip");

        let res = D::compress_dir_to_zip(&src, &bad_zip);
        assert!(res.is_err(), "Nén vào đường dẫn không hợp lệ phải trả Err");
        assert!(!bad_zip.exists());

        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn compress_dir_to_zip_creates_valid_zip() {
        use std::io::Read;

        let temp_dir = std::env::temp_dir().join(format!("test_zip_dir_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let file1_path = temp_dir.join("image1.jpg");
        let sub_dir = temp_dir.join("subfolder");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let file2_path = sub_dir.join("image2.png");

        std::fs::write(&file1_path, b"fake jpg content 12345").unwrap();
        std::fs::write(&file2_path, b"fake png content in subfolder 67890").unwrap();

        let zip_path = std::env::temp_dir().join(format!("test_album_{}.zip", uuid::Uuid::new_v4()));

        let result = D::compress_dir_to_zip(&temp_dir, &zip_path);
        assert!(result.is_ok(), "Nén zip phải thành công: {:?}", result.err());

        // Kiểm tra đọc lại file ZIP
        let zip_file = std::fs::File::open(&zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(zip_file).unwrap();

        assert_eq!(archive.len(), 2); // image1.jpg, subfolder/image2.png

        {
            let mut file1 = archive.by_name("image1.jpg").unwrap();
            let mut content1 = String::new();
            file1.read_to_string(&mut content1).unwrap();
            assert_eq!(content1, "fake jpg content 12345");
        }

        {
            let mut file2 = archive.by_name("subfolder/image2.png").unwrap();
            let mut content2 = String::new();
            file2.read_to_string(&mut content2).unwrap();
            assert_eq!(content2, "fake png content in subfolder 67890");
        }

        // Clean up
        let _ = std::fs::remove_dir_all(&temp_dir);
        let _ = std::fs::remove_file(&zip_path);
    }

    #[test]
    fn download_progress_payload_handles_indeterminate_and_aria2c() {
        use super::DownloadProgressPayload;

        let payload = DownloadProgressPayload {
            id: "task-test".to_string(),
            percent: 0.0,
            speed: String::new(),
            eta: String::new(),
            status: "processing".to_string(),
            phase: "Đang tải qua Aria2c (không hiển thị %)...".to_string(),
            file_path: None,
            message: None,
            is_indeterminate: true,
        };

        let json = serde_json::to_string(&payload).unwrap();
        assert!(json.contains(r#""isIndeterminate":true"#));
        assert!(json.contains(r#""status":"processing""#));
        assert!(json.contains(r#""phase":"Đang tải qua Aria2c (không hiển thị %)...""#));

        let deserialized: DownloadProgressPayload = serde_json::from_str(&json).unwrap();
        assert!(deserialized.is_indeterminate);
        assert_eq!(deserialized.status, "processing");
        assert_eq!(deserialized.phase, "Đang tải qua Aria2c (không hiển thị %)...");

        // Khi JSON không có cờ isIndeterminate, mặc định phải là false
        let minimal_json = r#"{"id":"task-1","percent":45.5,"speed":"2MB/s","eta":"5s","status":"downloading","phase":"Đang tải"}"#;
        let normal_p: DownloadProgressPayload = serde_json::from_str(minimal_json).unwrap();
        assert!(!normal_p.is_indeterminate);
        assert_eq!(normal_p.percent, 45.5);

        // Kiểm tra helper constructor indeterminate
        let ind_payload = DownloadProgressPayload::indeterminate("task-2", "processing", "Đang xử lý...");
        assert!(ind_payload.is_indeterminate);
        assert_eq!(ind_payload.percent, 0.0);
    }

    #[test]
    fn test_zip_packaging_images_only() {
        use std::io::Read;

        let temp_dir = std::env::temp_dir().join(format!("test_album_img_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        for i in 1..=5 {
            let file_path = temp_dir.join(format!("image_{i}.jpg"));
            std::fs::write(&file_path, format!("fake image content {i}").as_bytes()).unwrap();
        }

        let zip_path = std::env::temp_dir().join(format!("test_album_img_{}.zip", uuid::Uuid::new_v4()));
        let res = D::compress_dir_to_zip(&temp_dir, &zip_path);
        assert!(res.is_ok(), "Nén ZIP images only phải thành công: {:?}", res.err());

        // Dọn dẹp thư mục nguồn giống logic backend
        let _ = std::fs::remove_dir_all(&temp_dir);

        assert!(!temp_dir.exists(), "Thư mục tạm phải được xóa sau khi nén");
        assert!(zip_path.exists(), "Tệp ZIP phải tồn tại");

        let zip_file = std::fs::File::open(&zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(zip_file).unwrap();
        assert_eq!(archive.len(), 5, "Số lượng tệp trong ZIP phải là 5");

        for i in 1..=5 {
            let mut f = archive.by_name(&format!("image_{i}.jpg")).unwrap();
            let mut content = String::new();
            f.read_to_string(&mut content).unwrap();
            assert_eq!(content, format!("fake image content {i}"));
        }

        let _ = std::fs::remove_file(&zip_path);
    }

    #[test]
    fn test_zip_packaging_videos_only() {
        use std::io::Read;

        let temp_dir = std::env::temp_dir().join(format!("test_album_vid_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        for i in 1..=3 {
            let file_path = temp_dir.join(format!("video_{i}.mp4"));
            std::fs::write(&file_path, format!("fake video mp4 stream {i}").as_bytes()).unwrap();
        }

        let zip_path = std::env::temp_dir().join(format!("test_album_vid_{}.zip", uuid::Uuid::new_v4()));
        let res = D::compress_dir_to_zip(&temp_dir, &zip_path);
        assert!(res.is_ok(), "Nén ZIP videos only phải thành công: {:?}", res.err());

        // Dọn dẹp thư mục nguồn
        let _ = std::fs::remove_dir_all(&temp_dir);

        assert!(!temp_dir.exists(), "Thư mục tạm phải được xóa sau khi nén");
        assert!(zip_path.exists(), "Tệp ZIP phải tồn tại");

        let zip_file = std::fs::File::open(&zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(zip_file).unwrap();
        assert_eq!(archive.len(), 3, "Số lượng tệp trong ZIP phải là 3");

        for i in 1..=3 {
            let mut f = archive.by_name(&format!("video_{i}.mp4")).unwrap();
            let mut content = String::new();
            f.read_to_string(&mut content).unwrap();
            assert_eq!(content, format!("fake video mp4 stream {i}"));
        }

        let _ = std::fs::remove_file(&zip_path);
    }

    #[test]
    fn test_zip_packaging_mixed_images_and_videos() {
        use std::io::Read;

        let temp_dir = std::env::temp_dir().join(format!("test_album_mixed_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        // 5 images
        for i in 1..=5 {
            let file_path = temp_dir.join(format!("image_{i}.jpg"));
            std::fs::write(&file_path, format!("image bytes {i}").as_bytes()).unwrap();
        }

        // 3 videos
        for i in 1..=3 {
            let file_path = temp_dir.join(format!("video_{i}.mp4"));
            std::fs::write(&file_path, format!("video stream bytes {i}").as_bytes()).unwrap();
        }

        let zip_path = std::env::temp_dir().join(format!("test_album_mixed_{}.zip", uuid::Uuid::new_v4()));
        let res = D::compress_dir_to_zip(&temp_dir, &zip_path);
        assert!(res.is_ok(), "Nén ZIP mixed media phải thành công: {:?}", res.err());

        // Dọn dẹp thư mục nguồn
        let _ = std::fs::remove_dir_all(&temp_dir);

        // Kiểm tra không có tệp nào rải rác bên ngoài ZIP
        assert!(!temp_dir.exists(), "Thư mục nguồn phải bị xóa hoàn toàn");
        assert!(zip_path.exists(), "Tệp ZIP duy nhất phải tồn tại");

        let zip_file = std::fs::File::open(&zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(zip_file).unwrap();
        assert_eq!(archive.len(), 8, "Số lượng tệp trong ZIP phải chính xác 8 (5 images + 3 videos)");

        for i in 1..=5 {
            let mut f = archive.by_name(&format!("image_{i}.jpg")).unwrap();
            let mut content = String::new();
            f.read_to_string(&mut content).unwrap();
            assert_eq!(content, format!("image bytes {i}"));
        }

        for i in 1..=3 {
            let mut f = archive.by_name(&format!("video_{i}.mp4")).unwrap();
            let mut content = String::new();
            f.read_to_string(&mut content).unwrap();
            assert_eq!(content, format!("video stream bytes {i}"));
        }

        let _ = std::fs::remove_file(&zip_path);
    }

    async fn run_mock_server() -> (String, tokio::sync::oneshot::Sender<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    Ok((mut socket, _)) = listener.accept() => {
                        tokio::spawn(async move {
                            use tokio::io::{AsyncReadExt, AsyncWriteExt};
                            let mut buf = [0u8; 1024];
                            let n = match socket.read(&mut buf).await {
                                Ok(n) if n > 0 => n,
                                _ => return,
                            };
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or("");
                            let path = first_line.split_whitespace().nth(1).unwrap_or("/");

                            // Chuyển hướng tương đối, như CDN thật hay làm
                            if path == "/redirect_to_image" || path == "/redirect_twice" {
                                let target = if path == "/redirect_twice" { "/redirect_to_image" } else { "/valid_image.jpg" };
                                let response = format!(
                                    "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                );
                                let _ = socket.write_all(response.as_bytes()).await;
                                let _ = socket.flush().await;
                                return;
                            }
                            if path == "/redirect_loop" {
                                let _ = socket
                                    .write_all(b"HTTP/1.1 302 Found\r\nLocation: /redirect_loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                    .await;
                                let _ = socket.flush().await;
                                return;
                            }
                            // Máy chủ chậm: để kiểm tra tiến trình được báo dần theo từng tệp
                            if path == "/slow_image.jpg" {
                                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                            }
                            // Tệp chỉ dành cho thành viên: thiếu cookie phiên → trang đăng nhập
                            let logged_in = req
                                .lines()
                                .any(|l| l.to_ascii_lowercase().starts_with("cookie:") && l.contains("session=hop-le"));
                            let path = if path == "/members/photo.jpg" {
                                if logged_in { "/valid_image.jpg" } else { "/challenge.html" }
                            } else {
                                path
                            };

                            let (status, content_type, body): (&str, &str, Vec<u8>) = match path {
                                "/valid_image.jpg" | "/anh[1].jpg" | "/slow_image.jpg"
                                | "/%E1%BA%A3nh%20%C4%91%E1%BA%B9p%201.jpg" => (
                                    "200 OK",
                                    "image/jpeg",
                                    vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x01, 0x00, 0x60, 0x00, 0x60, 0x00, 0x00, 0xFF, 0xD9],
                                ),
                                "/valid_video.mp4" => (
                                    "200 OK",
                                    "video/mp4",
                                    vec![0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'm', b'p', b'4', b'2', 0x00, 0x00, 0x00, 0x00, b'm', b'p', b'4', b'2', b'i', b's', b'o', b'm'],
                                ),
                                "/challenge.html" => (
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    b"<!DOCTYPE html><html><head><title>Just a moment...</title></head><body>Checking your browser before accessing the website. Cloudflare challenge-platform.</body></html>".to_vec(),
                                ),
                                "/error.json" => (
                                    "200 OK",
                                    "application/json",
                                    b"{\"error\": \"Invalid authorization credentials\", \"code\": 401, \"status\": \"error\"}".to_vec(),
                                ),
                                _ => (
                                    "404 Not Found",
                                    "text/plain",
                                    b"Not found".to_vec(),
                                ),
                            };

                            let response = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = socket.write_all(response.as_bytes()).await;
                            let _ = socket.write_all(&body).await;
                            let _ = socket.flush().await;
                        });
                    }
                }
            }
        });

        (format!("http://{}", addr), shutdown_tx)
    }

    /// Tải đơn lẻ phải biết máy chủ trả 404 (tệp đã bị xoá) — `-f` làm curl thoát với
    /// mã 22, nhưng mã HTTP vẫn phải được đọc ra để quyết định tải bản xem trước.
    #[tokio::test]
    async fn single_download_reports_http_status_even_when_curl_fails() {
        let (server_url, _shutdown) = run_mock_server().await;
        let dir = std::env::temp_dir().join(format!("test_status_dl_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("mat.jpg");
        let (ok, ct, status) = D::curl_to_file_status(&format!("{server_url}/khong-co.jpg"), "", &missing, None).await;
        assert!(!ok && ct.is_none());
        assert_eq!(status, 404);
        assert!(!missing.exists(), "tệp lỗi không được để lại");

        let (ok, ct, status) =
            D::curl_to_file_status(&format!("{server_url}/valid_image.jpg"), "", &dir.join("ok.jpg"), None).await;
        assert!(ok);
        assert_eq!(status, 200);
        assert_eq!(ct.as_deref(), Some("image/jpeg"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bài viết cần đăng nhập: tệp của nó cũng cần cookie. Trước đây curl không gửi
    /// cookie nào nên mọi tệp "chỉ thành viên" tải về là trang đăng nhập (bị loại).
    #[tokio::test]
    async fn members_only_files_download_with_the_session_cookie_file() {
        let (server_url, _shutdown) = run_mock_server().await;
        let dir = std::env::temp_dir().join(format!("test_cookie_dl_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cookies = dir.join("cookies_dl_test.txt");
        std::fs::write(
            &cookies,
            "# Netscape HTTP Cookie File\n\
             127.0.0.1\tFALSE\t/\tFALSE\t0\tsession\thop-le\n\
             .khac.example\tTRUE\t/\tFALSE\t0\tsession\tkhong-gui\n",
        )
        .unwrap();
        let url = format!("{server_url}/members/photo.jpg");

        let without = dir.join("without.jpg");
        let (ok, _) = D::curl_to_file_with_cookies(&url, "", &without, None).await;
        assert!(!ok, "Không có cookie thì máy chủ trả trang đăng nhập — phải bị loại");
        assert!(!without.exists());

        let with = dir.join("with.jpg");
        let (ok, ct) = D::curl_to_file_with_cookies(&url, "", &with, Some(&cookies)).await;
        assert!(ok, "Có cookie phiên thì phải tải được");
        assert_eq!(ct.as_deref(), Some("image/jpeg"));
        assert!(with.metadata().unwrap().len() > 0);

        // Tên tệp có "=" thì curl hiểu là chuỗi cookie chứ không phải tên tệp: bỏ qua
        let weird = dir.join("a=b.txt");
        std::fs::copy(&cookies, &weird).unwrap();
        let (ok, _) = D::curl_to_file_with_cookies(&url, "", &dir.join("weird.jpg"), Some(&weird)).await;
        assert!(!ok);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tải album bằng MỘT tiến trình curl phải giữ đúng mọi bảo vệ của lối tải từng tệp:
    /// loại trang HTML/JSON giả làm ảnh, đi theo chuyển hướng nhưng không vô hạn, gửi
    /// cookie đúng tên miền, ghi đúng tên tệp kể cả khi có dấu nháy / ký tự Unicode.
    #[tokio::test]
    async fn album_batch_download_keeps_validation_redirects_and_cookies() {
        let (server_url, _shutdown) = run_mock_server().await;
        let dir = std::env::temp_dir().join(format!("test_batch_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cookies = dir.join("cookies_batch.txt");
        std::fs::write(&cookies, "# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tFALSE\t0\tsession\thop-le\n").unwrap();

        let cases: &[(&str, &str, bool)] = &[
            ("/valid_image.jpg", "anh 1.jpg", true),
            ("/anh[1].jpg", "ngoac.jpg", true),
            // Trang ghi thẳng tên tệp có dấu cách / tiếng Việt: phải mã hoá trước khi gọi curl
            ("/ảnh đẹp 1.jpg", "tieng-viet.jpg", true),
            ("/valid_video.mp4", "clip \"trích\" \\ 2.mp4", true),
            ("/challenge.html", "gia.jpg", false),
            ("/error.json", "loi.jpg", false),
            ("/khong-co.jpg", "mat.jpg", false),
            ("/redirect_to_image", "chuyen.jpg", true),
            ("/redirect_twice", "chuyen2.jpg", true),
            ("/redirect_loop", "vong.jpg", false),
            ("/members/photo.jpg", "thanh-vien.jpg", true),
        ];
        let items: Vec<BatchFileItem> = cases
            .iter()
            .map(|(path, name, _)| BatchFileItem {
                url: format!("{server_url}{path}"),
                referer: String::new(),
                dest: dir.join(name),
            })
            .collect();

        let mut seen = Vec::new();
        let results = D::curl_batch_to_files(&items, Some(&cookies), |done| seen.push(done)).await;

        assert_eq!(results.len(), cases.len());
        for ((path, name, expect_ok), (ok, _, _)) in cases.iter().zip(&results) {
            assert_eq!(ok, expect_ok, "{path}");
            assert_eq!(dir.join(name).is_file(), *expect_ok, "{path}: tệp hỏng không được để lại");
        }
        assert_eq!(results[0].1.as_deref(), Some("image/jpeg"));
        assert_eq!(results[3].1.as_deref(), Some("video/mp4"));
        assert_eq!(seen, (1..=cases.len()).collect::<Vec<_>>(), "tiến trình phải báo từng tệp, tăng dần");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tiến trình album phải chạy dần theo từng tệp xong, không dồn tới cuối lượt.
    #[tokio::test]
    async fn album_batch_reports_each_file_as_soon_as_it_finishes() {
        let (server_url, _shutdown) = run_mock_server().await;
        let dir = std::env::temp_dir().join(format!("test_batch_live_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let items: Vec<BatchFileItem> = ["/slow_image.jpg", "/valid_image.jpg"]
            .iter()
            .enumerate()
            .map(|(i, path)| BatchFileItem {
                url: format!("{server_url}{path}"),
                referer: String::new(),
                dest: dir.join(format!("{i}.jpg")),
            })
            .collect();

        let started = std::time::Instant::now();
        let mut reported_at = Vec::new();
        let results = D::curl_batch_to_files(&items, None, |_| reported_at.push(started.elapsed())).await;
        let total = started.elapsed();

        assert!(results.iter().all(|(ok, _, _)| *ok));
        assert_eq!(reported_at.len(), 2);
        assert!(
            total.saturating_sub(reported_at[0]) >= std::time::Duration::from_millis(800),
            "tệp nhanh phải được báo xong trước khi tệp chậm kết thúc (báo lúc {:?}, cả lượt {:?})",
            reported_at[0],
            total
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// cum.st xoá ảnh gốc nhưng giữ bản xem trước: chỉ thay khi máy chủ báo 404/410
    /// cho đúng ảnh gốc của cum.st, không bao giờ cho video hay lỗi mạng.
    #[test]
    fn missing_cumst_original_falls_back_to_preview_only_on_404() {
        let sha = "cc3ec151758d7bbb2b12def05df1f557f3f0d66746a2c087edf29b8aa367c5ec";
        let original = format!("https://cdn.cum.st/media/{sha}/original.jpg");
        let preview = format!("https://img.cum.st/thumbnail/{sha}/preview.webp");
        assert_eq!(D::missing_original_preview(&original, 404), Some(preview.clone()));
        assert_eq!(D::missing_original_preview(&original, 410), Some(preview.clone()));
        assert_eq!(
            D::missing_original_preview(&format!("https://cdn.cum.st/media/{sha}/original.PNG?x=1"), 404),
            Some(preview)
        );
        // Lỗi tạm thời / mạng: không âm thầm hạ chất lượng
        assert_eq!(D::missing_original_preview(&original, 0), None);
        assert_eq!(D::missing_original_preview(&original, 503), None);
        // Video / GIF: bản xem trước là ảnh tĩnh
        assert_eq!(D::missing_original_preview(&format!("https://cdn.cum.st/media/{sha}/original.mp4"), 404), None);
        assert_eq!(D::missing_original_preview(&format!("https://cdn.cum.st/media/{sha}/original.gif"), 404), None);
        // Trang khác, hoặc host giả mạo đuôi
        assert_eq!(D::missing_original_preview(&format!("https://cdn.example.com/media/{sha}/original.jpg"), 404), None);
        assert_eq!(D::missing_original_preview(&format!("https://cdn.cum.st.evil.com/media/{sha}/original.jpg"), 404), None);

        assert_eq!(D::preview_file_name(&PathBuf::from("/tmp/a/2268x4032_abc.jpg")), "2268x4032_abc_preview.webp");
        assert_eq!(D::preview_file_name(&PathBuf::from("/tmp/a/khong-duoi")), "khong-duoi_preview.webp");

        assert_eq!(D::batch_summary(8, 0, 0, "vào thư mục album"), "Đã tải thành công 8 tệp vào thư mục album!");
        let msg = D::batch_summary(8, 0, 2, "vào thư mục album");
        assert!(msg.starts_with("Đã tải thành công 8 tệp") && msg.contains("2 tệp gốc đã bị xoá"), "{msg}");
    }

    #[test]
    fn curl_version_gate_for_batch_mode() {
        assert!(D::curl_version_at_least("curl 8.18.0 (x86_64-pc-linux-gnu) libcurl/8.18.0", (7, 75, 0)));
        assert!(D::curl_version_at_least("curl 7.75.0 (Windows) libcurl/7.75.0", (7, 75, 0)));
        assert!(!D::curl_version_at_least("curl 7.55.1 (Windows) libcurl/7.55.1 WinSSL", (7, 75, 0)));
        assert!(!D::curl_version_at_least("", (7, 75, 0)));
        assert_eq!(D::curl_config_quote(r#"C:\a "b"	c"#), r#""C:\\a \"b\"\tc""#);
    }

    #[test]
    fn m4s_files_are_remuxed_to_mp4_when_no_container_is_chosen() {
        assert!(D::is_fmp4_segment_url("https://upos.example/v/123-1-30080.m4s?e=1&deadline=2"));
        assert!(!D::is_fmp4_segment_url("https://cdn.example/v/master.m3u8"));
        assert!(!D::is_fmp4_segment_url("https://cdn.example/v/clip.mp4"));
    }

    /// Trước đây `-L --max-redirs 0` làm mọi URL có chuyển hướng thất bại (curl 47).
    #[tokio::test]
    async fn direct_download_follows_redirects_but_not_forever() {
        let (server_url, _shutdown) = run_mock_server().await;
        let temp_dir = std::env::temp_dir().join(format!("test_redirect_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let one = temp_dir.join("one.jpg");
        let (ok, ct) = D::curl_to_file_with_meta(&format!("{server_url}/redirect_to_image"), "", &one).await;
        assert!(ok, "Một lần chuyển hướng phải tải được");
        assert_eq!(ct.as_deref(), Some("image/jpeg"));
        assert!(one.is_file());

        let two = temp_dir.join("two.jpg");
        assert!(D::curl_to_file(&format!("{server_url}/redirect_twice"), "", &two).await);

        let looped = temp_dir.join("loop.jpg");
        assert!(!D::curl_to_file(&format!("{server_url}/redirect_loop"), "", &looped).await);
        assert!(!looped.exists(), "Vòng chuyển hướng vô hạn phải dừng và không để lại tệp");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// curl từ chối URL thô có dấu cách / chữ có dấu ("URL rejected: Malformed input"):
    /// trang `<img src="/ảnh đẹp 1.jpg">` từng phân tích ra đủ ảnh mà tải tệp nào cũng hỏng.
    #[test]
    fn request_urls_are_encoded_like_a_browser() {
        assert_eq!(
            D::request_url("http://h.vn/up/ảnh đẹp 1.jpg?q=a b#xem"),
            "http://h.vn/up/%E1%BA%A3nh%20%C4%91%E1%BA%B9p%201.jpg?q=a%20b"
        );
        // Đã mã hoá sẵn: giữ nguyên, không mã hoá hai lần
        let encoded = "https://cdn.vn/a/%E1%BA%A3nh%20x.jpg?w=1080&q=75";
        assert_eq!(D::request_url(encoded), encoded);
        assert!(D::request_url("https://bóngđá.vn/a.jpg").starts_with("https://xn--"));
        assert_eq!(D::request_url("khong phai url"), "khong phai url");
    }

    #[tokio::test]
    async fn file_names_with_spaces_and_accents_still_download() {
        let (server_url, _shutdown) = run_mock_server().await;
        let dir = std::env::temp_dir().join(format!("test_accents_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("anh.jpg");
        let (ok, ct) = D::curl_to_file_with_meta(&format!("{server_url}/ảnh đẹp 1.jpg"), "", &dest).await;
        assert!(ok, "URL có dấu cách / chữ có dấu phải tải được");
        assert_eq!(ct.as_deref(), Some("image/jpeg"));
        assert!(dest.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_red_04_download_validation_flow_test1_and_test2() {
        let (server_url, _shutdown) = run_mock_server().await;
        let temp_dir = std::env::temp_dir().join(format!("test_red04_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        for test_iteration in [1, 2] {
            println!("--- RUNNING TEST #{test_iteration} ---");

            // 1. Valid image (JPEG)
            let img_path = temp_dir.join(format!("image_run{}.jpg", test_iteration));
            let img_ok = D::curl_to_file(&format!("{server_url}/valid_image.jpg"), "", &img_path).await;
            assert!(img_ok, "Test #{test_iteration}: valid image phải tải thành công");
            assert!(img_path.exists(), "Test #{test_iteration}: file ảnh hợp lệ phải được lưu trên đĩa");
            assert!(img_path.metadata().unwrap().len() > 0);
            let _ = std::fs::remove_file(&img_path);

            // 2. Valid video (MP4)
            let vid_path = temp_dir.join(format!("video_run{}.mp4", test_iteration));
            let vid_ok = D::curl_to_file(&format!("{server_url}/valid_video.mp4"), "", &vid_path).await;
            assert!(vid_ok, "Test #{test_iteration}: valid video phải tải thành công");
            assert!(vid_path.exists(), "Test #{test_iteration}: file video hợp lệ phải được lưu trên đĩa");
            assert!(vid_path.metadata().unwrap().len() > 0);
            let _ = std::fs::remove_file(&vid_path);

            // 3. HTML / Cloudflare Challenge response
            let html_dest = temp_dir.join(format!("challenge_run{}.jpg", test_iteration));
            let html_ok = D::curl_to_file(&format!("{server_url}/challenge.html"), "", &html_dest).await;
            assert!(!html_ok, "Test #{test_iteration}: HTML response phải bị từ chối và trả failure");
            assert!(!html_dest.exists(), "Test #{test_iteration}: HTML response KHÔNG được để lại file rác");

            // 4. JSON Error response
            let json_dest = temp_dir.join(format!("error_run{}.mp4", test_iteration));
            let json_ok = D::curl_to_file(&format!("{server_url}/error.json"), "", &json_dest).await;
            assert!(!json_ok, "Test #{test_iteration}: JSON response phải bị từ chối và trả failure");
            assert!(!json_dest.exists(), "Test #{test_iteration}: JSON response KHÔNG được để lại file rác");

            println!("TEST #{test_iteration}: PASS");
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn svg_images_are_accepted_but_html_pages_are_not() {
        let dir = std::env::temp_dir().join(format!("test_svg_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let svg = dir.join("logo.svg");
        std::fs::write(&svg, "<?xml version=\"1.0\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\"><rect/></svg>").unwrap();
        assert!(D::validate_downloaded_media(&svg, 200, "image/svg+xml", "https://x/logo.svg").is_ok());

        let fake = dir.join("fake.svg");
        std::fs::write(&fake, "<!DOCTYPE html><html><body>Access denied</body></html>").unwrap();
        assert!(D::validate_downloaded_media(&fake, 200, "text/html", "https://x/fake.svg").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_unit_validate_downloaded_media_cases() {
        let temp_dir = std::env::temp_dir().join(format!("test_val_cases_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        // 1. Valid JPEG with image/jpeg
        let jpg_path = temp_dir.join("photo.jpg");
        std::fs::write(&jpg_path, [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00]).unwrap();
        assert!(D::validate_downloaded_media(&jpg_path, 200, "image/jpeg", "http://test.com/photo.jpg").is_ok());

        // 2. Valid JPEG with application/octet-stream (CDN binary stream)
        assert!(D::validate_downloaded_media(&jpg_path, 200, "application/octet-stream", "http://test.com/photo.jpg").is_ok());

        // 3. Valid MP4 with video/mp4
        let mp4_path = temp_dir.join("clip.mp4");
        std::fs::write(&mp4_path, [0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'm', b'p', b'4', b'2']).unwrap();
        assert!(D::validate_downloaded_media(&mp4_path, 200, "video/mp4", "http://test.com/clip.mp4").is_ok());

        // 4. Valid PNG with image/png
        let png_path = temp_dir.join("image.png");
        std::fs::write(&png_path, [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00]).unwrap();
        assert!(D::validate_downloaded_media(&png_path, 200, "image/png", "http://test.com/image.png").is_ok());

        // 5. Valid WebP with application/octet-stream
        let webp_path = temp_dir.join("image.webp");
        let webp_bytes = b"RIFF....WEBPVP8 ".to_vec();
        std::fs::write(&webp_path, &webp_bytes).unwrap();
        assert!(D::validate_downloaded_media(&webp_path, 200, "application/octet-stream", "http://test.com/image.webp").is_ok());

        // 6. Rejected: text/html Content-Type
        let html_path = temp_dir.join("fake_img.jpg");
        std::fs::write(&html_path, b"<!DOCTYPE html><html><body>Error</body></html>").unwrap();
        let res_html = D::validate_downloaded_media(&html_path, 200, "text/html; charset=utf-8", "http://test.com/fake_img.jpg");
        assert!(res_html.is_err());

        // 7. Rejected: application/json Content-Type
        let json_path = temp_dir.join("fake_vid.mp4");
        std::fs::write(&json_path, b"{\"error\": \"forbidden\"}").unwrap();
        let res_json = D::validate_downloaded_media(&json_path, 200, "application/json", "http://test.com/fake_vid.mp4");
        assert!(res_json.is_err());

        // 8. Rejected: HTML content even if Content-Type is generic application/octet-stream
        let cf_path = temp_dir.join("cf_challenge.jpg");
        std::fs::write(&cf_path, b"<html><head><title>Just a moment...</title></head><body>cf-browser-verification</body></html>").unwrap();
        let res_cf = D::validate_downloaded_media(&cf_path, 200, "application/octet-stream", "http://test.com/cf_challenge.jpg");
        assert!(res_cf.is_err());

        // 9. Rejected: JSON content even if Content-Type is generic
        let json_octet = temp_dir.join("error_octet.mp4");
        std::fs::write(&json_octet, b"{\"message\": \"Resource expired\", \"code\": 403}").unwrap();
        let res_jo = D::validate_downloaded_media(&json_octet, 200, "application/octet-stream", "http://test.com/error_octet.mp4");
        assert!(res_jo.is_err());

        // 10. Rejected: 0-byte file
        let empty_path = temp_dir.join("empty.jpg");
        std::fs::write(&empty_path, b"").unwrap();
        let res_empty = D::validate_downloaded_media(&empty_path, 200, "image/jpeg", "http://test.com/empty.jpg");
        assert!(res_empty.is_err());

        // 11. Rejected: HTTP 403 status code
        assert!(D::validate_downloaded_media(&jpg_path, 403, "image/jpeg", "http://test.com/photo.jpg").is_err());

        // 12. Rejected: .jpg extension with non-media text content
        let text_path = temp_dir.join("bad_ext.jpg");
        std::fs::write(&text_path, b"random corrupted text without any magic bytes").unwrap();
        assert!(D::validate_downloaded_media(&text_path, 200, "application/octet-stream", "http://test.com/bad_ext.jpg").is_err());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_red_15_filename_and_extension_detection_test1() {
        // Test #1: Test các URL có extension:
        // .jpg, .png, .webp, .mp4, .m4s, .ts, .m3u8 và URL không có extension.
        // Kiểm tra output filename.
        let cases = [
            ("https://cdn.example.com/media/photo.jpg", "jpg"),
            ("https://cdn.example.com/media/image.png", "png"),
            ("https://cdn.example.com/media/graphic.webp", "webp"),
            ("https://cdn.example.com/media/clip.mp4", "mp4"),
            ("https://cdn.example.com/media/segment.m4s", "m4s"),
            ("https://cdn.example.com/media/stream.ts", "ts"),
            ("https://cdn.example.com/media/playlist.m3u8", "m3u8"),
            ("https://cdn.example.com/media/vector.svg", "svg"),
            ("https://cdn.example.com/media/photo.avif", "avif"),
            ("https://cdn.example.com/media/movie.webm", "webm"),
            ("https://cdn.example.com/media/anim.gif", "gif"),
            ("https://cdn.example.com/media/nostem_media", ""),
            ("https://cdn.example.com/media/12345?token=xyz", ""),
            ("https://cdn.example.com/media/archive.unknown", ""),
        ];

        for (url, expected_ext) in cases {
            let guessed = D::guess_extension(url);
            assert_eq!(guessed, expected_ext, "URL {url} phải nhận diện extension là '{expected_ext}'");

            let fname_with_title = D::build_target_filename(url, Some("custom_media"), None);
            if expected_ext.is_empty() {
                assert_eq!(fname_with_title, "custom_media", "URL không có extension không được tự gán đuôi");
                assert!(!fname_with_title.ends_with(".jpg"), "URL không có extension tuyệt đối không được là .jpg");
                assert!(!fname_with_title.ends_with('.'), "Không được có dấu chấm thừa ở cuối");
            } else {
                assert_eq!(fname_with_title, format!("custom_media.{expected_ext}"));
            }

            let fname_auto = D::build_target_filename(url, None, None);
            if expected_ext.is_empty() {
                assert!(!fname_auto.ends_with(".jpg"), "media tự sinh cho unknown không được có đuôi .jpg");
                assert!(!fname_auto.ends_with('.'), "Không được có dấu chấm thừa ở cuối");
            } else {
                assert!(fname_auto.ends_with(&format!(".{expected_ext}")));
            }
        }

        println!("TEST #1: PASS");
    }

    #[tokio::test]
    async fn test_red_15_actual_downloader_flow_test2() {
        // Test #2: Lặp lại test với actual downloader flow.
        // Đặc biệt xác nhận: unknown ≠ jpg nếu không có evidence cho JPEG.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    Ok((mut socket, _)) = listener.accept() => {
                        tokio::spawn(async move {
                            use tokio::io::{AsyncReadExt, AsyncWriteExt};
                            let mut buf = [0u8; 1024];
                            let n = match socket.read(&mut buf).await {
                                Ok(n) if n > 0 => n,
                                _ => return,
                            };
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or("");
                            let path = first_line.split_whitespace().nth(1).unwrap_or("/");

                            let (status, content_type, body): (&str, &str, Vec<u8>) = match path {
                                "/sample.m4s" => (
                                    "200 OK",
                                    "video/iso.segment",
                                    vec![0x00, 0x00, 0x00, 0x18, b's', b't', b'y', b'p', b'm', b's', b'4', b's', 0x00, 0x00, 0x00, 0x00, b'm', b's', b'4', b's', b'i', b's', b'o', b'm'],
                                ),
                                "/sample.ts" => (
                                    "200 OK",
                                    "video/mp2t",
                                    vec![0x47, 0x40, 0x00, 0x10, 0x00, 0x00, 0x01, 0xBA, 0x44, 0x00, 0x04, 0x00, 0x04, 0x01, 0x01, 0x89],
                                ),
                                "/sample.m3u8" => (
                                    "200 OK",
                                    "application/vnd.apple.mpegurl",
                                    b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n".to_vec(),
                                ),
                                "/photo.avif" => (
                                    "200 OK",
                                    "image/avif",
                                    vec![0x00, 0x00, 0x00, 0x1C, b'f', b't', b'y', b'p', b'a', b'v', b'i', b'f', 0x00, 0x00, 0x00, 0x00, b'a', b'v', b'i', b'f', b'm', b'i', b'a', b'f'],
                                ),
                                "/vector.svg" => (
                                    "200 OK",
                                    "image/svg+xml",
                                    b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"><circle cx=\"5\" cy=\"5\" r=\"4\"/></svg>".to_vec(),
                                ),
                                "/nostem_with_ct_png" => (
                                    "200 OK",
                                    "image/png",
                                    vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00],
                                ),
                                "/unknown_octet" => (
                                    "200 OK",
                                    "application/octet-stream",
                                    vec![0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'm', b'p', b'4', b'2', 0x00, 0x00, 0x00, 0x00, b'm', b'p', b'4', b'2', b'i', b's', b'o', b'm'],
                                ),
                                _ => (
                                    "404 Not Found",
                                    "text/plain",
                                    b"Not found".to_vec(),
                                ),
                            };

                            let response = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = socket.write_all(response.as_bytes()).await;
                            let _ = socket.write_all(&body).await;
                            let _ = socket.flush().await;
                        });
                    }
                }
            }
        });

        let server_url = format!("http://{}", addr);
        let temp_dir = std::env::temp_dir().join(format!("test_red15_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        // 1. Flow test with .m4s URL
        let m4s_url = format!("{server_url}/sample.m4s");
        let initial_m4s = D::build_target_filename(&m4s_url, Some("stream_chunk"), None);
        assert_eq!(initial_m4s, "stream_chunk.m4s");
        let m4s_dest = temp_dir.join(&initial_m4s);
        let ok_m4s = D::curl_to_file(&m4s_url, "", &m4s_dest).await;
        assert!(ok_m4s);
        assert!(m4s_dest.exists());
        assert_eq!(m4s_dest.extension().and_then(|e| e.to_str()), Some("m4s"));

        // 2. Flow test with .ts URL
        let ts_url = format!("{server_url}/sample.ts");
        let initial_ts = D::build_target_filename(&ts_url, Some("stream_segment"), None);
        assert_eq!(initial_ts, "stream_segment.ts");
        let ts_dest = temp_dir.join(&initial_ts);
        let ok_ts = D::curl_to_file(&ts_url, "", &ts_dest).await;
        assert!(ok_ts);
        assert!(ts_dest.exists());
        assert_eq!(ts_dest.extension().and_then(|e| e.to_str()), Some("ts"));

        // 3. Flow test with .avif URL
        let avif_url = format!("{server_url}/photo.avif");
        let initial_avif = D::build_target_filename(&avif_url, Some("avatar"), None);
        assert_eq!(initial_avif, "avatar.avif");
        let avif_dest = temp_dir.join(&initial_avif);
        let ok_avif = D::curl_to_file(&avif_url, "", &avif_dest).await;
        assert!(ok_avif);
        assert!(avif_dest.exists());
        assert_eq!(avif_dest.extension().and_then(|e| e.to_str()), Some("avif"));

        // 4. Flow test with URL without extension but HTTP Content-Type image/png (Priority 1)
        let ct_url = format!("{server_url}/nostem_with_ct_png");
        let initial_ct = D::build_target_filename(&ct_url, Some("custom_png"), None);
        assert_eq!(initial_ct, "custom_png"); // Before download: no extension
        let ct_dest = temp_dir.join(&initial_ct);
        let (ok_ct, detected_ct) = D::curl_to_file_with_meta(&ct_url, "", &ct_dest).await;
        assert!(ok_ct);
        assert_eq!(detected_ct.as_deref(), Some("image/png"));
        // Priority 1: Rename based on Content-Type
        let ext_from_ct = D::extension_from_content_type(detected_ct.as_deref().unwrap()).unwrap();
        assert_eq!(ext_from_ct, "png");
        let final_ct_path = ct_dest.with_extension(ext_from_ct);
        std::fs::rename(&ct_dest, &final_ct_path).unwrap();
        assert!(final_ct_path.exists());
        assert_eq!(final_ct_path.extension().and_then(|e| e.to_str()), Some("png"));

        // 5. Flow test with unknown URL & generic octet-stream Content-Type (NO JPEG EVIDENCE)
        let unk_url = format!("{server_url}/unknown_octet");
        let initial_unk = D::build_target_filename(&unk_url, Some("raw_blob"), None);
        assert_eq!(initial_unk, "raw_blob"); // No extension!
        let unk_dest = temp_dir.join(&initial_unk);
        let (ok_unk, ct_unk) = D::curl_to_file_with_meta(&unk_url, "", &unk_dest).await;
        assert!(ok_unk);
        assert_eq!(ct_unk.as_deref(), Some("application/octet-stream"));
        assert_eq!(D::extension_from_content_type(ct_unk.as_deref().unwrap()), None);
        // CRITICAL CHECK: unknown ≠ jpg
        assert_ne!(unk_dest.extension().and_then(|e| e.to_str()), Some("jpg"), "unknown media KHÔNG được là .jpg");
        assert_eq!(unk_dest.extension(), None, "unknown media phải giữ nguyên no-extension");
        assert!(unk_dest.exists());

        let _ = shutdown_tx.send(());
        let _ = std::fs::remove_dir_all(&temp_dir);

        println!("TEST #2: PASS");
    }

    #[tokio::test]
    async fn test_cancellation_registry_and_partial_cleanup() {
        let temp_dir = std::env::temp_dir().join(format!("test_cancel_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let partial_file = temp_dir.join("sample_video.mp4.part");
        let ytdl_file = temp_dir.join("sample_video.mp4.ytdl");
        let direct_file = temp_dir.join("direct_download.jpg");
        let album_dir = temp_dir.join("Album_Test");
        std::fs::create_dir_all(&album_dir).unwrap();
        let album_inner = album_dir.join("photo_1.jpg");

        std::fs::write(&partial_file, b"partial video bytes").unwrap();
        std::fs::write(&ytdl_file, b"ytdl metadata").unwrap();
        std::fs::write(&direct_file, b"jpeg bytes").unwrap();
        std::fs::write(&album_inner, b"album inner bytes").unwrap();

        assert!(partial_file.exists());
        assert!(ytdl_file.exists());
        assert!(direct_file.exists());
        assert!(album_inner.exists());

        let task_id = format!("task_test_cleanup_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        let (cancel_tx, _cancel_rx) = tokio::sync::oneshot::channel();
        let _state = D::register_task(
            &task_id,
            Some(temp_dir.clone()),
            cancel_tx,
        ).await;

        D::record_file_path(&task_id, direct_file.clone()).await;
        D::record_file_path(&task_id, temp_dir.join("sample_video.mp4")).await;
        D::record_dir_path(&task_id, album_dir.clone()).await;
        // Tệp dở dang của một lượt tải KHÁC trong cùng thư mục phải được giữ nguyên
        let foreign_partial = temp_dir.join("other_video.mp4.part");
        std::fs::write(&foreign_partial, b"other download").unwrap();

        // Cancel the task
        let cancelled = D::cancel_download(&task_id).await.unwrap();
        assert!(cancelled, "cancel_download should return true for registered task");

        // Verify that partial files, known files, and album dirs are wiped clean
        assert!(!partial_file.exists(), ".part file must be deleted");
        assert!(!ytdl_file.exists(), ".ytdl file must be deleted");
        assert!(!direct_file.exists(), "direct file must be deleted");
        assert!(!album_dir.exists(), "album directory must be deleted");
        assert!(foreign_partial.exists(), "partial file of another download must survive");

        // Clean up temp dir
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_cancellation_batch_prefix_matching() {
        let temp_dir = std::env::temp_dir().join(format!("test_cancel_prefix_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let parent_id = format!("batch_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        let sub1_id = format!("{}_vid_0", parent_id);
        let sub2_id = format!("{}_vid_1", parent_id);

        let sub1_file = temp_dir.join("video_1.mp4.part");
        let sub2_file = temp_dir.join("video_2.mp4.part");
        std::fs::write(&sub1_file, b"sub 1 bytes").unwrap();
        std::fs::write(&sub2_file, b"sub 2 bytes").unwrap();

        let (cancel_tx1, _rx1) = tokio::sync::oneshot::channel();
        let (cancel_tx2, _rx2) = tokio::sync::oneshot::channel();
        D::register_task(&sub1_id, Some(temp_dir.clone()), cancel_tx1).await;
        D::register_task(&sub2_id, Some(temp_dir.clone()), cancel_tx2).await;
        D::record_file_path(&sub1_id, temp_dir.join("video_1.mp4")).await;
        D::record_file_path(&sub2_id, temp_dir.join("video_2.mp4")).await;

        // Cancelling by parent_id should match and cancel all subtasks
        let cancelled = D::cancel_download(&parent_id).await.unwrap();
        assert!(cancelled, "Cancelling parent batch id must succeed");

        assert!(!sub1_file.exists(), "sub1 .part file must be deleted");
        assert!(!sub2_file.exists(), "sub2 .part file must be deleted");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_cancellation_catches_late_subtask_registration() {
        let parent_id = format!(
            "late_cancel_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let child_id = format!("{parent_id}_vid_0");

        // Hủy ngay trong khoảng task con chưa kịp đăng ký.
        assert!(D::cancel_download(&parent_id).await.unwrap());

        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        D::register_task(&child_id, None, cancel_tx).await;

        assert!(D::is_download_cancelled(&child_id).await);
        assert!(cancel_rx.try_recv().is_ok());
    }

    /// Tiêu đề có dấu chấm ("Mr. Bean") từng bị coi là đã có đuôi tệp: ảnh lưu ra
    /// không có .jpg và bước đặt đuôi theo Content-Type cũng bị bỏ qua.
    #[test]
    fn titles_with_dots_still_get_a_real_media_extension() {
        assert_eq!(D::build_target_filename("https://cdn/x/photo.jpg", Some("Mr. Bean_123"), None), "Mr. Bean_123.jpg");
        assert_eq!(D::build_target_filename("https://cdn/x/photo.jpg", Some("anh.JPG"), None), "anh.JPG");
        assert!(D::has_media_extension("clip.MP4"));
        assert!(!D::has_media_extension("Mr. Bean_123"));
        assert!(!D::has_media_extension("release v1.2"));

        let dir = std::env::temp_dir().join(format!("test_dotted_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut reserved = std::collections::HashSet::new();
        let first = D::resolve_collision_free_path(&dir, "Mr. Bean_123", "", &mut reserved);
        let second = D::resolve_collision_free_path(&dir, "Mr. Bean_123", "", &mut reserved);
        assert_eq!(first, dir.join("Mr. Bean_123"));
        assert_eq!(second, dir.join("Mr. Bean_123_1"));

        // Chỉ biết loại tệp sau khi tải: THÊM đuôi, không thay phần sau dấu chấm
        std::fs::write(&first, b"\xFF\xD8\xFF").unwrap();
        let renamed = D::add_extension_from_content_type(first.clone(), Some("image/jpeg"));
        assert_eq!(renamed, dir.join("Mr. Bean_123.jpg"));
        assert!(renamed.exists());
        let kept = D::add_extension_from_content_type(renamed.clone(), Some("image/png"));
        assert_eq!(kept, renamed, "đã có đuôi media thì giữ nguyên");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Lỗi ĐỌC cookie trình duyệt phải được nhận ra (để thử lại không cookie) và không
    /// bị báo nhầm thành "nội dung cần đăng nhập".
    #[test]
    fn browser_cookie_failures_are_told_apart_from_login_errors() {
        let lines = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for msg in [
            "ERROR: could not find vivaldi cookies database in \"/home/u/.config/vivaldi\"",
            "ERROR: Could not copy Chrome cookie database. See  https://github.com/yt-dlp/yt-dlp/issues/7271  for more info",
            "ERROR: Failed to decrypt with DPAPI. See  https://github.com/yt-dlp/yt-dlp/issues/10927  for more info",
            "ERROR: could not find firefox cookies database in /home/u/.mozilla/firefox",
        ] {
            assert!(D::is_browser_cookie_failure(&lines(&[msg])), "phải nhận ra: {msg}");
            let summary = D::summarize_ytdlp_error(&lines(&[msg]));
            assert!(summary.contains("Không đọc được cookie từ trình duyệt"), "{summary}");
        }
        assert!(!D::is_browser_cookie_failure(&lines(&[
            "ERROR: [youtube] abc: Sign in to confirm your age. Use --cookies-from-browser or --cookies for the authentication.",
        ])));
        assert!(!D::is_browser_cookie_failure(&lines(&["ERROR: [instagram] x: login required"])));
    }

    #[test]
    fn ytdlp_command_only_carries_the_requested_optional_flags() {
        let args_of = |cmd: &tokio::process::Command| -> Vec<String> {
            cmd.as_std().get_args().map(|a| a.to_string_lossy().to_string()).collect()
        };
        let opts = super::DownloadOptions {
            url: "https://example.com/v".to_string(),
            ..Default::default()
        };
        let dir = std::env::temp_dir();
        let ytdlp = std::path::Path::new("/usr/bin/true");

        let plain = args_of(&D::build_ytdlp_command(ytdlp, &dir, &opts, None, &super::CookieArg::None, None, false));
        assert!(!plain.iter().any(|a| a == "--js-runtimes"), "yt-dlp cũ không hiểu --js-runtimes");
        assert!(!plain.iter().any(|a| a.starts_with("--cookies")));
        assert!(!plain.iter().any(|a| a == "--impersonate"), "chỉ giả dạng ở lượt thử lại");

        let full = args_of(&D::build_ytdlp_command(
            ytdlp,
            &dir,
            &opts,
            Some("node:/usr/bin/node"),
            &super::CookieArg::Browser("firefox".to_string()),
            Some("firefox"),
            false,
        ));
        let pos = full.iter().position(|a| a == "--js-runtimes").expect("thiếu --js-runtimes");
        assert_eq!(full[pos + 1], "node:/usr/bin/node");
        let pos = full.iter().position(|a| a == "--cookies-from-browser").expect("thiếu cookie trình duyệt");
        assert_eq!(full[pos + 1], "firefox");
        let pos = full.iter().position(|a| a == "--impersonate").expect("thiếu --impersonate");
        assert_eq!(full[pos + 1], "firefox");
    }

    fn ytdlp_args(opts: &super::DownloadOptions, recode_container: bool) -> Vec<String> {
        let cmd = D::build_ytdlp_command(
            std::path::Path::new("/usr/bin/true"),
            &std::env::temp_dir(),
            opts,
            None,
            &super::CookieArg::None,
            None,
            recode_container,
        );
        cmd.as_std().get_args().map(|a| a.to_string_lossy().to_string()).collect()
    }

    fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let pos = args.iter().position(|a| a == flag)?;
        args.get(pos + 1).map(String::as_str)
    }

    /// Mốc "Cắt đoạn" gõ sai / ngược từng đi thẳng vào yt-dlp: "1p30" ra lỗi cú pháp của
    /// yt-dlp, "30 → 10" ra tệp 0 luồng mà app báo "Hoàn tất".
    #[test]
    fn trim_marks_are_validated_and_sent_in_seconds() {
        for (raw, secs) in [("90", 90.0), ("1:30", 90.0), ("01:02:03", 3723.0), ("0:05.5", 5.5), (" 2:00 ", 120.0), ("90:00", 5400.0)] {
            assert_eq!(D::parse_timecode(Some(raw)), Ok(Some(secs)), "{raw}");
        }
        assert_eq!(D::parse_timecode(Some("   ")), Ok(None));
        assert_eq!(D::parse_timecode(None), Ok(None));
        for bad in ["1p30", "1:75", "-5", "1:2:3:4", "abc", "1..5", ".5", "1:", "1.5:00"] {
            assert!(D::parse_timecode(Some(bad)).is_err(), "phải từ chối {bad}");
        }

        let trim = |start: &str, end: &str| {
            D::trim_section(&super::DownloadOptions {
                start_time: Some(start.to_string()),
                end_time: Some(end.to_string()),
                ..Default::default()
            })
        };
        assert_eq!(trim("0:05", "0:12.5"), Ok(Some("*5-12.5".to_string())));
        assert_eq!(trim("", "1:00"), Ok(Some("*0-60".to_string())));
        assert_eq!(trim("20", ""), Ok(Some("*20-inf".to_string())));
        assert_eq!(trim("", ""), Ok(None));
        assert_eq!(trim("00:00", ""), Ok(None), "chỉ mốc 0 = tải nguyên video");
        assert!(trim("0:30", "0:10").unwrap_err().contains("phải sau mốc bắt đầu"));
        assert!(trim("0:10", "0:10").is_err());
        assert!(trim("1p30", "").unwrap_err().contains("\"1p30\" không hợp lệ"));
    }

    /// Chương, phụ đề và đoạn SponsorBlock tính theo mốc của video gốc: với clip đã cắt
    /// chúng ra sai (chương 0-30s trên clip 20s, phụ đề lệch, tệp chương 0,1s), còn
    /// SponsorBlock bị yt-dlp bỏ qua. Không cắt thì các cờ vẫn có như trước.
    #[test]
    fn trimming_drops_options_whose_timestamps_would_be_wrong() {
        let opts = super::DownloadOptions {
            url: "https://www.youtube.com/watch?v=abc".to_string(),
            embed_subs: true,
            embed_metadata: true,
            split_chapters: true,
            sponsor_block: true,
            ..Default::default()
        };
        let full = ytdlp_args(&opts, false);
        for flag in ["--embed-subs", "--embed-chapters", "--split-chapters", "--sponsorblock-remove", "--embed-metadata"] {
            assert!(full.iter().any(|a| a == flag), "thiếu {flag} khi không cắt");
        }
        assert!(!full.iter().any(|a| a == "--download-sections" || a == "--no-embed-chapters"));

        let trimmed = ytdlp_args(
            &super::DownloadOptions {
                start_time: Some("0:05".to_string()),
                end_time: Some("0:12".to_string()),
                ..opts.clone()
            },
            false,
        );
        assert_eq!(arg_after(&trimmed, "--download-sections"), Some("*5-12"));
        assert!(trimmed.iter().any(|a| a == "--no-embed-chapters"), "--embed-metadata tự nhúng chương");
        assert!(trimmed.iter().any(|a| a == "--embed-metadata"), "tiêu đề / tác giả vẫn đúng với clip");
        for flag in ["--embed-subs", "--embed-chapters", "--split-chapters", "--sponsorblock-remove"] {
            assert!(!trimmed.iter().any(|a| a == flag), "{flag} sai mốc với clip đã cắt");
        }

        // Nhánh âm thanh luôn có --embed-metadata → cũng phải tắt chương khi cắt
        let audio = ytdlp_args(
            &super::DownloadOptions { is_audio: true, start_time: Some("10".to_string()), ..Default::default() },
            false,
        );
        assert!(audio.iter().any(|a| a == "--no-embed-chapters"));
    }

    /// Chỉ `--embed-subs` thì yt-dlp bỏ qua phụ đề TỰ ĐỘNG: video YouTube chỉ có phụ đề tự
    /// động (đa số) ra tệp không có phụ đề nào dù đã tick "Nhúng Phụ đề".
    #[test]
    fn embedded_subtitles_follow_the_chosen_language_including_auto_captions() {
        let opts = super::DownloadOptions {
            url: "https://www.youtube.com/watch?v=abc".to_string(),
            embed_subs: true,
            embed_sub_langs: vec!["vi".to_string(), "en-US".to_string(), "vi".to_string(), " ".to_string()],
            ..Default::default()
        };
        let args = ytdlp_args(&opts, false);
        assert!(args.iter().any(|a| a == "--embed-subs"));
        assert!(args.iter().any(|a| a == "--write-auto-subs"), "phụ đề tự động");
        assert!(args.iter().any(|a| a == "--write-subs"), "phụ đề thủ công cùng ngôn ngữ");
        assert_eq!(arg_after(&args, "--sub-langs"), Some("vi,en\\-US"));
        assert_eq!(arg_after(&args, "--compat-options"), Some("no-keep-subs"), "không để lại tệp .vtt");
        assert_eq!(arg_after(&args, "--sub-format"), Some("vtt/srt/best"));

        let all_manual = ytdlp_args(&super::DownloadOptions { embed_sub_langs: Vec::new(), ..opts.clone() }, false);
        assert_eq!(arg_after(&all_manual, "--sub-langs"), Some("all,-live_chat"));
        assert!(!all_manual.iter().any(|a| a == "--write-auto-subs"), "mọi ngôn ngữ tự động = hàng trăm tệp");

        let many: Vec<String> = ["a", "b", "c", "d", "e", "live_chat"].iter().map(|s| s.to_string()).collect();
        assert_eq!(D::embed_sub_langs_arg(&many).as_deref(), Some("a,b,c,d"));
    }

    /// GIF: yt-dlp chuyển mã với `-map 0` (giữ luồng tiếng) nên mọi video có tiếng đều
    /// lỗi "Encoder not found". WebM/MOV/MP4: đổi vỏ trước, chỉ chuyển mã ở lượt thử lại.
    #[test]
    fn gif_drops_audio_and_incompatible_containers_fall_back_to_recoding() {
        let with = |container: &str| super::DownloadOptions {
            url: "https://example.com/v".to_string(),
            video_format: Some(container.to_string()),
            ..Default::default()
        };
        let gif = ytdlp_args(&with("gif"), false);
        assert_eq!(arg_after(&gif, "--recode-video"), Some("gif"));
        let ppa = arg_after(&gif, "--ppa").expect("thiếu tham số ffmpeg cho GIF");
        assert!(ppa.starts_with("VideoConvertor:-an "), "{ppa}");

        for container in ["webm", "mov", "mp4"] {
            let first = ytdlp_args(&with(container), false);
            assert_eq!(arg_after(&first, "--remux-video"), Some(container), "lượt đầu chỉ đổi vỏ (không mất chất lượng)");
            assert!(!first.iter().any(|a| a == "--recode-video"));
            let retry = ytdlp_args(&with(container), true);
            assert_eq!(arg_after(&retry, "--recode-video"), Some(container));
            assert!(arg_after(&retry, "--ppa").unwrap_or("").starts_with("VideoConvertor:-"));
            assert!(!retry.iter().any(|a| a == "--remux-video"));
            assert_eq!(D::remux_fallback_container(&with(container)).as_deref(), Some(container));
        }
        // MKV chứa được mọi codec; âm thanh không đổi vỏ video
        assert_eq!(arg_after(&ytdlp_args(&with("mkv"), true), "--remux-video"), Some("mkv"));
        assert_eq!(D::remux_fallback_container(&with("mkv")), None);
        assert_eq!(D::remux_fallback_container(&super::DownloadOptions { is_audio: true, ..with("webm") }), None);
        assert_eq!(D::remux_fallback_container(&super::DownloadOptions::default()), None);
    }

    /// MOV: yt-dlp báo đã nhúng ảnh bìa nhưng tệp ra không có (đo với 2026.10.21).
    #[test]
    fn thumbnail_is_only_embedded_where_it_survives() {
        let with = |container: Option<&str>| super::DownloadOptions {
            url: "https://example.com/v".to_string(),
            embed_thumbnail: true,
            video_format: container.map(str::to_string),
            ..Default::default()
        };
        for container in ["mp4", "mkv"] {
            assert!(ytdlp_args(&with(Some(container)), false).iter().any(|a| a == "--embed-thumbnail"), "{container}");
        }
        for container in ["mov", "webm", "gif"] {
            assert!(!ytdlp_args(&with(Some(container)), false).iter().any(|a| a == "--embed-thumbnail"), "{container}");
        }
        let auto = ytdlp_args(&with(None), false);
        assert!(auto.iter().any(|a| a == "--embed-thumbnail"));
        assert_eq!(arg_after(&auto, "--remux-video"), Some("webm>mkv"));
    }

    #[test]
    fn conversion_output_lines_are_recognised() {
        assert_eq!(
            D::conversion_destination("[VideoRemuxer] Remuxing video from mp4 to webm; Destination: /dl/a: b [x].webm"),
            Some(PathBuf::from("/dl/a: b [x].webm"))
        );
        assert_eq!(
            D::conversion_destination("[VideoConvertor] Converting video from webm to mov; Destination: /dl/v.mov"),
            Some(PathBuf::from("/dl/v.mov"))
        );
        assert_eq!(D::conversion_destination("[VideoRemuxer] Not remuxing media file \"/dl/v.mp4\"; already is in target format mp4"), None);
        assert_eq!(D::conversion_destination("[Merger] Merging formats into \"/dl/v.mkv\""), None);
        let lines = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(D::is_postprocess_failure(&lines(&["ERROR: Postprocessing: Error opening output files: Invalid argument"])));
        assert!(!D::is_postprocess_failure(&lines(&["ERROR: [youtube] x: Video unavailable"])));
    }

    /// Chạy yt-dlp + ffmpeg THẬT trên video H.264/AAC phát từ máy chủ cục bộ, theo đúng
    /// vòng thử lại của `start_download`. Bỏ qua nếu máy không có yt-dlp hoặc ffmpeg.
    #[tokio::test]
    async fn real_ytdlp_gif_and_webm_fallback_produce_playable_files() {
        let (Some(ytdlp), Some(ffmpeg), Some(ffprobe)) = (
            crate::binary_manager::BinaryManager::find_binary("yt-dlp"),
            crate::binary_manager::BinaryManager::find_binary("ffmpeg"),
            crate::binary_manager::BinaryManager::find_binary("ffprobe"),
        ) else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("crwl_container_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.mp4");
        let made = tokio::process::Command::new(&ffmpeg)
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=160x120:rate=10"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440", "-t", "2", "-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .args(["-c:a", "aac", "-shortest"])
            .arg(&source)
            .status()
            .await;
        if !matches!(made, Ok(s) if s.success()) {
            let _ = std::fs::remove_dir_all(&dir);
            return; // ffmpeg không có libx264
        }
        let body = Arc::new(std::fs::read(&source).unwrap());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let body = Arc::clone(&body);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let is_head = buf[..n].starts_with(b"HEAD");
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    if !is_head {
                        let _ = socket.write_all(&body).await;
                    }
                });
            }
        });

        let run = |opts: super::DownloadOptions, out: PathBuf, recode: bool| {
            let mut cmd = D::build_ytdlp_command(&ytdlp, &out, &opts, None, &super::CookieArg::None, None, recode);
            async move { cmd.output().await.expect("chạy được yt-dlp") }
        };
        let lines_of = |bytes: &[u8]| String::from_utf8_lossy(bytes).lines().map(str::to_string).collect::<Vec<_>>();
        let probe = |file: PathBuf| {
            let ffprobe = ffprobe.clone();
            async move {
                let out = tokio::process::Command::new(ffprobe)
                    .args(["-v", "error", "-show_entries", "stream=codec_name", "-of", "csv=p=0"])
                    .arg(file)
                    .output()
                    .await
                    .unwrap();
                String::from_utf8_lossy(&out.stdout).split_whitespace().map(str::to_string).collect::<Vec<_>>()
            }
        };
        let url = format!("http://{addr}/clip.mp4");

        // GIF từ video có tiếng
        let gif_dir = dir.join("gif");
        std::fs::create_dir_all(&gif_dir).unwrap();
        let opts = super::DownloadOptions { url: url.clone(), video_format: Some("gif".to_string()), embed_metadata: true, ..Default::default() };
        let out = run(opts, gif_dir.clone(), false).await;
        assert!(out.status.success(), "GIF: {:?}", lines_of(&out.stderr));
        let gif = std::fs::read_dir(&gif_dir).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|e| e == "gif"));
        assert_eq!(probe(gif.expect("không có tệp .gif")).await, vec!["gif".to_string()]);

        // WebM: đổi vỏ H.264 thất bại → xoá tệp hỏng → chuyển mã
        let webm_dir = dir.join("webm");
        std::fs::create_dir_all(&webm_dir).unwrap();
        let opts = super::DownloadOptions { url, video_format: Some("webm".to_string()), ..Default::default() };
        let first = run(opts.clone(), webm_dir.clone(), false).await;
        assert!(!first.status.success(), "WebM không chứa được H.264 — yt-dlp đã đổi cách xử lý?");
        assert!(D::is_postprocess_failure(&lines_of(&first.stderr)), "{:?}", lines_of(&first.stderr));
        let broken = lines_of(&first.stdout).iter().rev().find_map(|l| D::conversion_destination(l)).expect("không thấy dòng đổi vỏ");
        assert!(broken.starts_with(&webm_dir) && broken.is_file());
        std::fs::remove_file(&broken).unwrap();
        let retry = run(opts, webm_dir.clone(), true).await;
        assert!(retry.status.success(), "chuyển mã WebM: {:?}", lines_of(&retry.stderr));
        let codecs = probe(broken).await;
        assert!(codecs.iter().any(|c| c == "vp9" || c == "vp8"), "{codecs:?}");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Facebook 24/10/2026 (yt-dlp #17906): "Cannot parse data" → tải lại giả dạng Firefox.
    /// Chỉ Facebook, chỉ đúng lỗi đó — trang khác / lỗi khác chạy y như cũ.
    #[test]
    fn facebook_page_change_is_retried_as_firefox() {
        let lines = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let cannot_parse = lines(&[
            "[facebook] Extracting URL: https://www.facebook.com/reel/1515445133963008",
            "ERROR: [facebook] 1515445133963008: Cannot parse data; please report this issue on  \
             https://github.com/yt-dlp/yt-dlp/issues?q= , filling out the appropriate issue template",
        ]);
        for url in [
            "https://www.facebook.com/reel/1515445133963008",
            "https://m.facebook.com/watch/?v=1",
            "https://fb.watch/abc/",
        ] {
            assert_eq!(D::impersonation_target_for(url, &cannot_parse), Some("firefox"), "{url}");
        }
        assert_eq!(D::impersonation_target_for("https://www.youtube.com/watch?v=x", &cannot_parse), None);
        assert_eq!(D::impersonation_target_for("https://notfacebook.com/reel/1", &cannot_parse), None);
        let private = lines(&["ERROR: [facebook] 1: This video is only available for registered users"]);
        assert_eq!(D::impersonation_target_for("https://www.facebook.com/reel/1", &private), None);
    }

    /// stderr THẬT của yt-dlp 2026.10.21 khi Python chạy nó thiếu curl_cffi (không có
    /// tiền tố "ERROR:") phải được nhận ra, và lỗi báo cho người dùng là cách cài curl_cffi.
    #[test]
    fn missing_curl_cffi_is_recognised_and_explained() {
        let lines = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let missing = lines(&[
            "Traceback (most recent call last):",
            "File \"/usr/lib/python3/dist-packages/yt_dlp/YoutubeDL.py\", line 768, in __init__",
            "yt_dlp.utils.YoutubeDLError: Impersonate target \"firefox\" is not available. Use \
             --list-impersonate-targets to see available targets. You may be missing dependencies \
             required to support this target.",
        ]);
        assert!(D::is_impersonation_unavailable(&missing));
        assert!(D::is_impersonation_unavailable(&lines(&["yt-dlp: error: no such option: --impersonate"])));
        assert!(!D::is_impersonation_unavailable(&lines(&["ERROR: [facebook] 1: Cannot parse data"])));

        let msg = D::impersonation_missing_message("[facebook] 1: Cannot parse data");
        assert!(msg.starts_with("Facebook vừa thay đổi cách tải dữ liệu"), "{msg}");
        assert!(msg.contains("thiếu thư viện curl_cffi") && msg.contains("pip install --upgrade curl_cffi"));
        assert!(msg.ends_with("(Chi tiết: [facebook] 1: Cannot parse data)"), "{msg}");
        assert!(!D::impersonation_missing_message("").contains("Chi tiết"));
    }

    /// Đối chiếu với stderr THẬT của yt-dlp: trình duyệt không có kho cookie phải được
    /// nhận ra để lượt tải được thử lại không dùng cookie.
    #[tokio::test]
    async fn real_ytdlp_cookie_store_error_is_recognised() {
        let Some(ytdlp) = crate::binary_manager::BinaryManager::find_binary("yt-dlp") else {
            return;
        };
        let out = tokio::process::Command::new(ytdlp)
            .args([
                "--cookies-from-browser",
                "firefox:/khong/ton/tai/profile",
                "--skip-download",
                "--print",
                "id",
                "https://example.invalid/video",
            ])
            .output()
            .await
            .expect("chạy được yt-dlp");
        let stderr: Vec<String> = String::from_utf8_lossy(&out.stderr).lines().map(str::to_string).collect();
        assert!(!out.status.success());
        assert!(D::is_browser_cookie_failure(&stderr), "stderr: {stderr:?}");
    }

    #[test]
    fn subtitle_and_thumbnail_output_lines_are_parsed() {
        // json3 (định dạng đầu tiên YouTube liệt kê) không phải phụ đề đọc được
        assert_eq!(D::subtitle_format_preference("json3"), "srt/vtt/best");
        assert_eq!(D::subtitle_format_preference("VTT"), "vtt/srt/best");
        assert_eq!(D::subtitle_format_preference(""), "srt/vtt/best");

        assert_eq!(
            D::path_after_to("[info] Writing video subtitles to: /tmp/a: b [id].en.srt").as_deref(),
            Some("/tmp/a: b [id].en.srt")
        );
        assert_eq!(
            D::path_after_to("[info] Writing video thumbnail 41 to: /dl/Title [id].webp").as_deref(),
            Some("/dl/Title [id].webp")
        );
        assert_eq!(
            D::converted_thumbnail_path("[ThumbnailsConvertor] Converting thumbnail \"/dl/a.b [id].webp\" to jpg"),
            Some(std::path::PathBuf::from("/dl/a.b [id].jpg"))
        );
        assert_eq!(
            D::converted_thumbnail_path(
                "[ThumbnailsConvertor] Not converting thumbnail \"/dl/x.jpg\"; already is in target format jpg"
            ),
            None
        );
    }

    /// Lượt tải vượt giới hạn phải XẾP HÀNG (không chạy thêm yt-dlp), được báo cho UI,
    /// tự chạy khi có suất trống và huỷ được ngay trong lúc chờ.
    #[tokio::test]
    async fn downloads_beyond_the_limit_wait_for_a_free_slot() {
        use super::wait_for_download_slot;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let slots = Arc::new(tokio::sync::Semaphore::new(2));

        // Còn suất: chạy ngay, không báo "đang chờ"
        let (_tx_a, mut rx_a) = tokio::sync::oneshot::channel::<()>();
        let (_tx_b, mut rx_b) = tokio::sync::oneshot::channel::<()>();
        let queued = AtomicBool::new(false);
        let first = wait_for_download_slot(Arc::clone(&slots), &mut rx_a, || queued.store(true, Ordering::SeqCst)).await;
        let second = wait_for_download_slot(Arc::clone(&slots), &mut rx_b, || queued.store(true, Ordering::SeqCst)).await;
        assert!(first.is_some() && second.is_some());
        assert!(!queued.load(Ordering::SeqCst));
        assert_eq!(slots.available_permits(), 0);

        // Hết suất: lượt thứ ba phải chờ (và báo UI) tới khi một lượt trước kết thúc
        let queued_third = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&queued_third);
        let third_slots = Arc::clone(&slots);
        let (_tx_c, mut rx_c) = tokio::sync::oneshot::channel::<()>();
        let third = tokio::spawn(async move {
            wait_for_download_slot(third_slots, &mut rx_c, move || flag.store(true, Ordering::SeqCst))
                .await
                .is_some()
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!third.is_finished(), "lượt thứ ba không được chạy khi đã đủ suất");
        assert!(queued_third.load(Ordering::SeqCst), "UI phải được báo là đang chờ lượt");
        drop(first);
        let got = tokio::time::timeout(std::time::Duration::from_secs(2), third)
            .await
            .expect("phải có suất ngay khi một lượt tải kết thúc")
            .unwrap();
        assert!(got);

        // Huỷ trong lúc chờ: trả về None ngay, không chiếm suất nào
        let hold = Arc::clone(&slots).try_acquire_owned().expect("lượt thứ ba đã trả lại suất");
        assert_eq!(slots.available_permits(), 0);
        let (tx_d, mut rx_d) = tokio::sync::oneshot::channel::<()>();
        let waiting = tokio::spawn({
            let slots = Arc::clone(&slots);
            async move { wait_for_download_slot(slots, &mut rx_d, || {}).await.is_none() }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        tx_d.send(()).unwrap();
        let cancelled = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
            .await
            .expect("huỷ khi đang chờ phải trả về ngay")
            .unwrap();
        assert!(cancelled);
        drop(second);
        drop(hold);
        assert_eq!(slots.available_permits(), 2, "huỷ khi đang chờ không được làm rơi mất suất");
    }

    #[test]
    fn the_global_download_limit_is_sane() {
        assert!((2..=4).contains(&super::MAX_CONCURRENT_YTDLP_DOWNLOADS));
    }
}
