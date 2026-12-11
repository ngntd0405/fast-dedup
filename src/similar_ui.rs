use crate::actions::{json_escape, mode_label, perform_single_action};
use crate::cli::{format_bytes, ActionMode};
use crate::similar::{
    decode_heic_to_png_bytes, extract_video_preview_png, ImageItem, MediaKind, SimilarPair,
    SimilarScanResult,
};
use console::style;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_VIDEO_RANGE_CHUNK: u64 = 4 * 1024 * 1024; // 4MB mỗi chunk streaming video

struct SessionState {
    images: Vec<ImageItem>,
    pairs: Vec<SimilarPair>,
    mode: ActionMode,
    current_idx: usize,
    removed_ids: HashSet<usize>,
    skipped_stack: Vec<usize>,
    removed_count: usize,
    reclaimed_bytes: u64,
    skipped_count: usize,
    finished: bool,
    last_message: String,
    last_error: Option<String>,
}

impl SessionState {
    fn new(result: SimilarScanResult, mode: ActionMode) -> Self {
        let mut s = Self {
            images: result.images,
            pairs: result.pairs,
            mode,
            current_idx: 0,
            removed_ids: HashSet::new(),
            skipped_stack: Vec::new(),
            removed_count: 0,
            reclaimed_bytes: 0,
            skipped_count: 0,
            finished: false,
            last_message: String::new(),
            last_error: None,
        };
        s.advance_to_valid_pair();
        s
    }

    fn is_pair_valid(&self, idx: usize) -> bool {
        let Some(p) = self.pairs.get(idx) else {
            return false;
        };
        !self.removed_ids.contains(&p.left_id)
            && !self.removed_ids.contains(&p.right_id)
            && self.images[p.left_id].path.exists()
            && self.images[p.right_id].path.exists()
    }

    fn advance_to_valid_pair(&mut self) {
        while self.current_idx < self.pairs.len() {
            if self.is_pair_valid(self.current_idx) {
                return;
            }
            self.current_idx += 1;
        }
        self.finished = true;
    }

    fn remaining_valid_pairs(&self) -> usize {
        if self.finished {
            return 0;
        }
        (self.current_idx..self.pairs.len())
            .filter(|&i| {
                let p = &self.pairs[i];
                !self.removed_ids.contains(&p.left_id) && !self.removed_ids.contains(&p.right_id)
            })
            .count()
    }

    fn next_preload_ids(&self) -> Option<(usize, usize)> {
        for i in (self.current_idx + 1)..self.pairs.len() {
            let p = &self.pairs[i];
            if !self.removed_ids.contains(&p.left_id) && !self.removed_ids.contains(&p.right_id) {
                return Some((p.left_id, p.right_id));
            }
        }
        None
    }

    fn to_state_json(&mut self) -> String {
        if !self.finished {
            self.advance_to_valid_pair();
        }
        let mode_str = match &self.mode {
            ActionMode::Trash => "Thùng rác (Recycle Bin)".to_string(),
            ActionMode::MoveTo(dir) => format!("Cách ly -> {}", dir.display()),
            ActionMode::Delete => "XÓA VĨNH VIỄN".to_string(),
            ActionMode::DryRun => "Xem thử".to_string(),
        };
        let is_danger = matches!(self.mode, ActionMode::Delete);
        let remaining = self.remaining_valid_pairs();

        let pair_json = if self.finished || self.current_idx >= self.pairs.len() {
            "null".to_string()
        } else {
            let p = &self.pairs[self.current_idx];
            let left = &self.images[p.left_id];
            let right = &self.images[p.right_id];
            format!(
                "{{\"index\":{},\"distance\":{},\"similarity\":{},\"is_video\":{},\"left\":{},\"right\":{}}}",
                self.current_idx,
                p.distance,
                p.similarity_pct,
                left.media_kind == MediaKind::Video,
                image_to_json(left),
                image_to_json(right)
            )
        };

        let preload_json = match self.next_preload_ids() {
            Some((a, b)) => format!("[{},{}]", a, b),
            None => "[]".to_string(),
        };

        let err_json = match &self.last_error {
            Some(e) => format!("\"{}\"", json_escape(e)),
            None => "null".to_string(),
        };

        format!(
            "{{\"finished\":{},\"total_pairs\":{},\"remaining\":{},\"removed_count\":{},\"reclaimed_human\":\"{}\",\"skipped_count\":{},\"can_back\":{},\"mode_label\":\"{}\",\"is_danger\":{},\"last_message\":\"{}\",\"last_error\":{},\"preload\":{},\"pair\":{}}}",
            self.finished,
            self.pairs.len(),
            remaining,
            self.removed_count,
            json_escape(&format_bytes(self.reclaimed_bytes)),
            self.skipped_count,
            !self.skipped_stack.is_empty(),
            json_escape(&mode_str),
            is_danger,
            json_escape(&self.last_message),
            err_json,
            preload_json,
            pair_json
        )
    }
}

pub fn run_preview_server(result: SimilarScanResult, mode: ActionMode) -> usize {
    if let ActionMode::MoveTo(ref dir) = mode {
        if let Err(e) = fs::create_dir_all(dir) {
            eprintln!(
                "{} Không thể tạo thư mục cách ly {:?}: {}",
                style("[ERROR]").red().bold(),
                dir,
                e
            );
            return 0;
        }
    }

    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "{} Không thể khởi tạo giao diện preview cục bộ: {}",
                style("[ERROR]").red().bold(),
                e
            );
            return 0;
        }
    };

    let port = listener.local_addr().unwrap().port();
    let _ = listener.set_nonblocking(true);

    let token = format!(
        "{:x}{:x}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );

    let url = format!("http://127.0.0.1:{}/", port);
    let mode_text = mode_label(&mode);

    println!(
        "\n{}",
        style("===================================================================").cyan()
    );
    println!(
        "  {} Đang mở giao diện so sánh Ảnh/Video tại: {}",
        style("▶").green().bold(),
        style(&url).yellow().underlined().bold()
    );
    println!(
        "  {} Chế độ khi bạn bấm loại file: {}",
        style("•").cyan(),
        style(mode_text).bold()
    );
    println!(
        "  {} Bấm [Skip All] / [Đóng phiên] trên trình duyệt (hoặc Ctrl+C) để thoát.",
        style("•").cyan()
    );
    println!(
        "{}\n",
        style("===================================================================").cyan()
    );

    let state = Arc::new(Mutex::new(SessionState::new(result, mode)));
    let shutdown = Arc::new(AtomicBool::new(false));
    let token_arc = Arc::new(token);

    open_browser(&url);

    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let st = Arc::clone(&state);
                let sd = Arc::clone(&shutdown);
                let tk = Arc::clone(&token_arc);
                thread::spawn(move || {
                    handle_connection(stream, st, sd, &tk);
                });
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    thread::sleep(Duration::from_millis(150));

    let removed_total = if let Ok(guard) = state.lock() {
        println!(
            "\n{}",
            style("================ KẾT THÚC PHIÊN SO SÁNH MEDIA ================")
                .cyan()
                .bold()
        );
        println!(
            "Đã loại: {} file | Giải phóng: {} | Đã bỏ qua: {} cặp",
            style(guard.removed_count).green().bold(),
            style(format_bytes(guard.reclaimed_bytes)).yellow().bold(),
            style(guard.skipped_count).dim()
        );
        guard.removed_count
    } else {
        0
    };

    removed_total
}

struct HttpRequest {
    method: String,
    target: String,
    token: Option<String>,
    range: Option<String>,
    body: String,
}

fn read_http_request(stream: &mut TcpStream) -> io::Result<HttpRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut raw = Vec::with_capacity(2048);
    let mut buf = [0u8; 2048];
    let mut header_end = None;

    while raw.len() < 65536 {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = Some(pos + 4);
            break;
        }
    }

    let end = header_end.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Bad HTTP"))?;
    let header_str = String::from_utf8_lossy(&raw[..end]);
    let mut lines = header_str.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();

    let mut content_length: usize = 0;
    let mut token = None;
    let mut range = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0).min(65536);
            } else if key == "x-session-token" {
                token = Some(val.to_string());
            } else if key == "range" {
                range = Some(val.to_string());
            }
        }
    }

    let mut body_bytes = raw[end..].to_vec();
    while body_bytes.len() < content_length {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&buf[..n]);
    }
    body_bytes.truncate(content_length);

    Ok(HttpRequest {
        method,
        target,
        token,
        range,
        body: String::from_utf8_lossy(&body_bytes).to_string(),
    })
}

fn handle_connection(
    mut stream: TcpStream,
    state: Arc<Mutex<SessionState>>,
    shutdown: Arc<AtomicBool>,
    expected_token: &str,
) {
    let Ok(req) = read_http_request(&mut stream) else {
        return;
    };

    let (path, query) = req
        .target
        .split_once('?')
        .unwrap_or((req.target.as_str(), ""));

    match (req.method.as_str(), path) {
        ("GET", "/") => {
            let html = HTML_TEMPLATE.replace("__SESSION_TOKEN__", expected_token);
            let _ = send_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
                false,
            );
        }
        ("GET", "/api/state") => {
            let json = {
                let mut guard = state.lock().unwrap();
                guard.to_state_json()
            };
            let _ = send_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                json.as_bytes(),
                false,
            );
        }
        ("GET", "/api/image") => {
            let id_opt = parse_query_param(query, "id").and_then(|v| v.parse::<usize>().ok());
            let item_opt = id_opt.and_then(|id| {
                let guard = state.lock().unwrap();
                guard
                    .images
                    .get(id)
                    .map(|img| (img.path.clone(), img.media_kind, img.duration_ms))
            });

            match item_opt {
                Some((img_path, media_kind, duration_ms)) => {
                    match load_preview_for_browser(&img_path, media_kind, duration_ms) {
                        Ok((mime, bytes)) => {
                            let _ = send_response(&mut stream, "200 OK", mime, &bytes, true);
                        }
                        Err(_) => {
                            let _ = send_response(
                                &mut stream,
                                "404 Not Found",
                                "text/plain",
                                b"Cannot render preview",
                                false,
                            );
                        }
                    }
                }
                None => {
                    let _ = send_response(
                        &mut stream,
                        "404 Not Found",
                        "text/plain",
                        b"Invalid id",
                        false,
                    );
                }
            }
        }
        ("GET", "/api/video") => {
            let id_opt = parse_query_param(query, "id").and_then(|v| v.parse::<usize>().ok());
            let path_opt = id_opt.and_then(|id| {
                let guard = state.lock().unwrap();
                guard.images.get(id).map(|img| img.path.clone())
            });

            match path_opt {
                Some(vid_path) => {
                    let _ = stream_video_response(&mut stream, &vid_path, req.range.as_deref());
                }
                None => {
                    let _ = send_response(
                        &mut stream,
                        "404 Not Found",
                        "text/plain",
                        b"Invalid video id",
                        false,
                    );
                }
            }
        }
        ("POST", "/api/action") => {
            if req.token.as_deref() != Some(expected_token) {
                let _ = send_response(
                    &mut stream,
                    "403 Forbidden",
                    "text/plain",
                    b"Forbidden",
                    false,
                );
                return;
            }

            let action = parse_query_param(&req.body, "action").unwrap_or_default();
            let id_param = parse_query_param(&req.body, "id").and_then(|v| v.parse::<usize>().ok());

            if action == "reveal" {
                if let Some(id) = id_param {
                    let path_opt = {
                        let guard = state.lock().unwrap();
                        guard.images.get(id).map(|img| img.path.clone())
                    };
                    if let Some(p) = path_opt {
                        reveal_in_explorer(&p);
                    }
                }
                let _ = send_response(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    b"{\"ok\":true}",
                    false,
                );
                return;
            }

            if action == "shutdown" {
                let _ = send_response(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    b"{\"ok\":true}",
                    false,
                );
                shutdown.store(true, Ordering::Relaxed);
                return;
            }

            let json = {
                let mut guard = state.lock().unwrap();
                guard.last_error = None;
                guard.last_message.clear();

                match action.as_str() {
                    "keep_left" | "keep_right" => {
                        if !guard.finished && guard.current_idx < guard.pairs.len() {
                            let pair = guard.pairs[guard.current_idx].clone();
                            let (keep_id, remove_id) = if action == "keep_left" {
                                (pair.left_id, pair.right_id)
                            } else {
                                (pair.right_id, pair.left_id)
                            };

                            let keep_path = guard.images[keep_id].path.clone();
                            let remove_path = guard.images[remove_id].path.clone();
                            let remove_size = guard.images[remove_id].size;
                            let mode = guard.mode.clone();

                            if !keep_path.exists() {
                                guard.last_error = Some(
                                    "File được giữ không còn tồn tại -> Hủy thao tác để an toàn!"
                                        .to_string(),
                                );
                            } else if same_file::is_same_file(&keep_path, &remove_path)
                                .unwrap_or(true)
                            {
                                guard.last_error = Some(
                                    "2 đường dẫn trỏ cùng 1 file vật lý -> Hủy xóa để an toàn!"
                                        .to_string(),
                                );
                            } else {
                                match perform_single_action(&remove_path, remove_size, &mode) {
                                    Ok(msg) => {
                                        println!("  {} {}", style("✔").green(), msg);
                                        guard.removed_ids.insert(remove_id);
                                        guard.removed_count += 1;
                                        guard.reclaimed_bytes =
                                            guard.reclaimed_bytes.saturating_add(remove_size);
                                        guard.last_message = msg;
                                        guard.current_idx += 1;
                                        guard.advance_to_valid_pair();
                                    }
                                    Err(e) => {
                                        eprintln!(
                                            "  {} Lỗi xử lý {:?}: {}",
                                            style("✘").red().bold(),
                                            remove_path,
                                            e
                                        );
                                        guard.last_error = Some(format!("Lỗi xử lý: {}", e));
                                    }
                                }
                            }
                        }
                    }
                    "skip" => {
                        if !guard.finished && guard.current_idx < guard.pairs.len() {
                            let idx = guard.current_idx;
                            guard.skipped_stack.push(idx);
                            guard.skipped_count += 1;
                            guard.last_message = "Đã bỏ qua (giữ cả 2 file)".to_string();
                            guard.current_idx += 1;
                            guard.advance_to_valid_pair();
                        }
                    }
                    "back" => {
                        while let Some(prev_idx) = guard.skipped_stack.pop() {
                            if guard.is_pair_valid(prev_idx) {
                                guard.finished = false;
                                guard.current_idx = prev_idx;
                                guard.skipped_count = guard.skipped_count.saturating_sub(1);
                                guard.last_message = "Đã quay lại cặp vừa bỏ qua".to_string();
                                break;
                            }
                        }
                    }
                    "skip_all" => {
                        let rem = guard.remaining_valid_pairs();
                        guard.skipped_count += rem;
                        guard.finished = true;
                        guard.last_message = format!("Đã bỏ qua toàn bộ {} cặp còn lại", rem);
                    }
                    _ => {}
                }

                guard.to_state_json()
            };

            let _ = send_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                json.as_bytes(),
                false,
            );
        }
        _ => {
            let _ = send_response(
                &mut stream,
                "404 Not Found",
                "text/plain",
                b"Not Found",
                false,
            );
        }
    }
}

/// Phát Video theo chuẩn HTTP Range (206 Partial Content) -> tua mượt kể cả video 4K vài GB
fn stream_video_response(
    stream: &mut TcpStream,
    path: &Path,
    range_header: Option<&str>,
) -> io::Result<()> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len == 0 {
        return send_response(stream, "404 Not Found", "text/plain", b"Empty video", false);
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let mime = match ext.as_str() {
        "mp4" | "m4v" | "mov" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    };

    let (start, end, is_partial) = if let Some(rh) = range_header {
        if let Some(spec) = rh.strip_prefix("bytes=") {
            let first_range = spec.split(',').next().unwrap_or("");
            if let Some((s_str, e_str)) = first_range.split_once('-') {
                let start = s_str.trim().parse::<u64>().unwrap_or(0).min(file_len - 1);
                let requested_end = e_str
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .map(|v| v.min(file_len - 1))
                    .unwrap_or_else(|| (start + MAX_VIDEO_RANGE_CHUNK - 1).min(file_len - 1));
                let end = requested_end
                    .max(start)
                    .min((start + MAX_VIDEO_RANGE_CHUNK - 1).min(file_len - 1));
                (start, end, true)
            } else {
                (0, (MAX_VIDEO_RANGE_CHUNK - 1).min(file_len - 1), true)
            }
        } else {
            (0, file_len - 1, false)
        }
    } else {
        (0, file_len - 1, false)
    };

    let chunk_len = end - start + 1;
    file.seek(SeekFrom::Start(start))?;

    let header = if is_partial {
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            mime, start, end, file_len, chunk_len
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            mime, chunk_len
        )
    };

    stream.write_all(header.as_bytes())?;
    let mut limited = file.take(chunk_len);
    let mut buf = [0u8; 65536];
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        stream.write_all(&buf[..n])?;
    }
    stream.flush()
}

fn send_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    cacheable: bool,
) -> io::Result<()> {
    let cache = if cacheable {
        "private, max-age=3600"
    } else {
        "no-store"
    };
    let header = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: {}\r\nConnection: close\r\n\r\n",
        status,
        content_type,
        body.len(),
        cache
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn load_preview_for_browser(
    path: &Path,
    media_kind: MediaKind,
    duration_ms: u64,
) -> io::Result<(&'static str, Vec<u8>)> {
    if media_kind == MediaKind::Video {
        return extract_video_preview_png(path, duration_ms)
            .map(|b| ("image/png", b))
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "FFmpeg video preview failed"));
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    if matches!(ext.as_str(), "heic" | "heif" | "avif") {
        return decode_heic_to_png_bytes(path)
            .map(|b| ("image/png", b))
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "FFmpeg HEIC decode failed"));
    }

    let native_mime = match ext.as_str() {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        _ => None,
    };

    let raw = fs::read(path)?;
    if let Some(mime) = native_mime {
        return Ok((mime, raw));
    }

    let img = image::load_from_memory(&raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    Ok(("image/png", out.into_inner()))
}

fn parse_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn image_to_json(img: &ImageItem) -> String {
    let file_name = img
        .path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    let parent_dir = img
        .path
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let ext = img
        .path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let is_video = img.media_kind == MediaKind::Video;
    let can_play = is_video && matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "webm");
    let duration_human = format_duration_ms(img.duration_ms);

    format!(
        "{{\"id\":{},\"name\":\"{}\",\"dir\":\"{}\",\"full_path\":\"{}\",\"size\":{},\"size_human\":\"{}\",\"width\":{},\"height\":{},\"pixels\":{},\"modified\":\"{}\",\"is_video\":{},\"can_play\":{},\"duration_human\":\"{}\"}}",
        img.id,
        json_escape(file_name),
        json_escape(&parent_dir),
        json_escape(&img.path.display().to_string()),
        img.size,
        json_escape(&format_bytes(img.size)),
        img.width,
        img.height,
        (img.width as u64).saturating_mul(img.height as u64),
        json_escape(&format_time(img.modified)),
        is_video,
        can_play,
        json_escape(&duration_human)
    )
}

fn format_duration_ms(ms: u64) -> String {
    if ms == 0 {
        return String::new();
    }
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{:02}:{:02}:{:02}", hours, mins, secs)
    } else {
        format!("{:02}:{:02}", mins, secs)
    }
}

fn format_time(time: Option<SystemTime>) -> String {
    let Some(t) = time else {
        return "Không rõ".to_string();
    };
    let Ok(dur) = t.duration_since(UNIX_EPOCH) else {
        return "Không rõ".to_string();
    };
    let secs = dur.as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02} {:02}:{:02} UTC", year, m, d, hour, min)
}

fn open_browser(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn reveal_in_explorer(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .args(["-R"])
            .arg(path)
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(parent) = path.parent() {
            let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
        }
    }
}

const HTML_TEMPLATE: &str = r###"<!DOCTYPE html>
<html lang="vi">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>fast-dedup • So sánh Ảnh &amp; Video gần giống</title>
<style>
  :root {
    --bg: #0f1117;
    --panel: #181b24;
    --panel-2: #202431;
    --border: #2c3244;
    --text: #e9ecf4;
    --muted: #939db5;
    --green: #22c55e;
    --green-bg: rgba(34,197,94,0.14);
    --red: #ef4444;
    --red-bg: rgba(239,68,68,0.14);
  }
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body {
    background: var(--bg);
    color: var(--text);
    font-family: 'Segoe UI', system-ui, -apple-system, sans-serif;
    height: 100vh;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }
  header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 10px 18px;
    background: var(--panel);
    border-bottom: 1px solid var(--border);
    flex-wrap: wrap;
  }
  .brand { font-weight: 700; font-size: 15px; display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }
  .pill {
    padding: 4px 10px;
    border-radius: 999px;
    font-size: 12px;
    font-weight: 600;
    background: var(--panel-2);
    border: 1px solid var(--border);
  }
  .pill.sim { color: #38bdf8; border-color: rgba(56,189,248,0.4); }
  .pill.vid { color: #c084fc; border-color: rgba(192,132,252,0.45); background: rgba(192,132,252,0.12); }
  .pill.mode { color: #fbbf24; border-color: rgba(251,191,36,0.35); }
  .pill.danger { color: #f87171; border-color: rgba(248,113,113,0.5); background: var(--red-bg); }
  .stats { display: flex; gap: 14px; font-size: 13px; color: var(--muted); align-items: center; }
  .stats b { color: var(--text); }

  main {
    flex: 1;
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 14px;
    padding: 14px 18px;
    min-height: 0;
  }
  .card {
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 12px;
    display: flex;
    flex-direction: column;
    min-height: 0;
    overflow: hidden;
  }
  .card.recommended { border-color: rgba(34,197,94,0.45); }
  .card-top {
    padding: 8px 14px;
    background: var(--panel-2);
    border-bottom: 1px solid var(--border);
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 8px;
  }
  .card-top-right { display: flex; align-items: center; gap: 8px; }
  .side-label { font-weight: 700; font-size: 13px; letter-spacing: 0.3px; }
  .badge-rec {
    background: var(--green-bg);
    color: var(--green);
    border: 1px solid rgba(34,197,94,0.4);
    padding: 2px 8px;
    border-radius: 999px;
    font-size: 11px;
    font-weight: 700;
  }
  .btn-play {
    background: rgba(168,85,247,0.2);
    color: #e9d5ff;
    border: 1px solid rgba(192,132,252,0.5);
    padding: 2px 9px;
    border-radius: 6px;
    font-size: 12px;
    font-weight: 600;
    cursor: pointer;
    display: none;
  }
  .btn-play:hover { background: rgba(168,85,247,0.35); }
  .img-wrap {
    flex: 1;
    min-height: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    background: #0a0c10;
    padding: 8px;
    position: relative;
  }
  .img-wrap img {
    max-width: 100%;
    max-height: 100%;
    object-fit: contain;
    border-radius: 4px;
    cursor: zoom-in;
  }
  .img-wrap video {
    max-width: 100%;
    max-height: 100%;
    border-radius: 4px;
    display: none;
    background: #000;
  }
  .zoom-hint {
    position: absolute;
    bottom: 8px;
    right: 10px;
    background: rgba(0,0,0,0.68);
    color: #cbd5e1;
    font-size: 11px;
    padding: 3px 7px;
    border-radius: 6px;
    pointer-events: none;
  }
  .meta {
    padding: 10px 14px;
    border-top: 1px solid var(--border);
    font-size: 12.5px;
    display: flex;
    flex-direction: column;
    gap: 5px;
  }
  .meta-name { font-weight: 700; font-size: 14px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .meta-dir { color: var(--muted); font-size: 12px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .meta-row { display: flex; align-items: center; justify-content: space-between; gap: 8px; margin-top: 3px; flex-wrap: wrap; }
  .chips { display: flex; gap: 6px; flex-wrap: wrap; }
  .chip {
    background: var(--panel-2);
    border: 1px solid var(--border);
    padding: 3px 8px;
    border-radius: 6px;
    font-size: 12px;
    color: #cbd5e1;
  }
  .chip.better { color: var(--green); border-color: rgba(34,197,94,0.45); background: var(--green-bg); font-weight: 600; }
  .chip.dur { color: #d8b4fe; border-color: rgba(192,132,252,0.4); }
  .btn-reveal {
    background: transparent;
    color: #93c5fd;
    border: 1px solid rgba(147,197,253,0.3);
    padding: 3px 9px;
    border-radius: 6px;
    font-size: 12px;
    cursor: pointer;
  }
  .btn-reveal:hover { background: rgba(59,130,246,0.15); }

  footer {
    padding: 12px 18px;
    background: var(--panel);
    border-top: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .actions { display: flex; justify-content: center; align-items: center; gap: 10px; flex-wrap: wrap; }
  button.act {
    border: none;
    border-radius: 8px;
    padding: 10px 16px;
    font-size: 13.5px;
    font-weight: 700;
    cursor: pointer;
    display: inline-flex;
    align-items: center;
    gap: 7px;
    transition: transform 0.06s, filter 0.12s;
  }
  button.act:hover:not(:disabled) { filter: brightness(1.12); }
  button.act:active:not(:disabled) { transform: scale(0.98); }
  button.act:disabled { opacity: 0.45; cursor: not-allowed; }
  .kbd { background: rgba(0,0,0,0.28); padding: 1px 6px; border-radius: 4px; font-size: 11px; font-family: Consolas, monospace; }
  .btn-keep-left { background: #16a34a; color: #fff; }
  .btn-keep-right { background: #2563eb; color: #fff; }
  .btn-skip { background: #334155; color: #f8fafc; }
  .btn-back { background: #1e293b; color: #cbd5e1; border: 1px solid var(--border) !important; }
  .btn-skip-all { background: #b45309; color: #fff; }

  .toast { text-align: center; font-size: 12.5px; min-height: 18px; color: var(--muted); }
  .toast.err { color: #f87171; font-weight: 600; }
  .toast.ok { color: #4ade80; }

  .done-box { flex: 1; display: none; align-items: center; justify-content: center; padding: 24px; }
  .done-card {
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 16px;
    padding: 32px 40px;
    text-align: center;
    max-width: 520px;
  }
  .done-card h1 { font-size: 24px; margin-bottom: 12px; color: var(--green); }
  .done-card p { color: var(--muted); margin-bottom: 22px; line-height: 1.6; }

  .lightbox {
    position: fixed;
    inset: 0;
    background: rgba(0,0,0,0.92);
    display: none;
    align-items: center;
    justify-content: center;
    z-index: 999;
    cursor: zoom-out;
    padding: 20px;
  }
  .lightbox img { max-width: 96vw; max-height: 94vh; object-fit: contain; box-shadow: 0 0 30px rgba(0,0,0,0.8); }
</style>
</head>
<body>
  <header>
    <div class="brand">
      <span>fast-dedup • Lọc Ảnh &amp; Video gần giống</span>
      <span id="typePill" class="pill vid" style="display:none">VIDEO</span>
      <span id="simPill" class="pill sim">...</span>
      <span id="modePill" class="pill mode">...</span>
    </div>
    <div class="stats">
      <span>Còn lại: <b id="statRem">0</b> cặp</span>
      <span>Đã loại: <b id="statRemoved">0</b> file (<b id="statSaved">0 B</b>)</span>
      <span>Đã skip: <b id="statSkipped">0</b></span>
    </div>
  </header>

  <main id="compareMain">
    <section class="card recommended" id="cardLeft">
      <div class="card-top">
        <span class="side-label">BÊN TRÁI (1)</span>
        <div class="card-top-right">
          <button class="btn-play" id="btnPlayLeft" onclick="toggleVideo('left')">▶ Phát video</button>
          <span class="badge-rec">★ Gợi ý giữ</span>
        </div>
      </div>
      <div class="img-wrap">
        <img id="imgLeft" alt="Bên trái" onclick="openZoom('left')" />
        <video id="vidLeft" controls preload="metadata"></video>
        <span class="zoom-hint" id="hintLeft">Bấm vào ảnh để phóng to</span>
      </div>
      <div class="meta">
        <div class="meta-name" id="nameLeft">-</div>
        <div class="meta-dir" id="dirLeft">-</div>
        <div class="meta-row">
          <div class="chips">
            <span class="chip dur" id="durLeft" style="display:none">-</span>
            <span class="chip" id="resLeft">-</span>
            <span class="chip" id="sizeLeft">-</span>
            <span class="chip" id="dateLeft">-</span>
          </div>
          <button class="btn-reveal" onclick="reveal('left')">Mở thư mục</button>
        </div>
      </div>
    </section>

    <section class="card" id="cardRight">
      <div class="card-top">
        <span class="side-label">BÊN PHẢI (2)</span>
        <div class="card-top-right">
          <button class="btn-play" id="btnPlayRight" onclick="toggleVideo('right')">▶ Phát video</button>
        </div>
      </div>
      <div class="img-wrap">
        <img id="imgRight" alt="Bên phải" onclick="openZoom('right')" />
        <video id="vidRight" controls preload="metadata"></video>
        <span class="zoom-hint" id="hintRight">Bấm vào ảnh để phóng to</span>
      </div>
      <div class="meta">
        <div class="meta-name" id="nameRight">-</div>
        <div class="meta-dir" id="dirRight">-</div>
        <div class="meta-row">
          <div class="chips">
            <span class="chip dur" id="durRight" style="display:none">-</span>
            <span class="chip" id="resRight">-</span>
            <span class="chip" id="sizeRight">-</span>
            <span class="chip" id="dateRight">-</span>
          </div>
          <button class="btn-reveal" onclick="reveal('right')">Mở thư mục</button>
        </div>
      </div>
    </section>
  </main>

  <div class="done-box" id="doneBox">
    <div class="done-card">
      <h1>Hoàn tất phiên lọc Media!</h1>
      <p id="doneSummary"></p>
      <div class="actions">
        <button class="act btn-back" id="btnDoneBack" onclick="doAction('back')">
          Quay lại cặp đã Skip <span class="kbd">Z</span>
        </button>
        <button class="act btn-keep-left" onclick="finishSession()">
          Đóng phiên &amp; Tắt server
        </button>
      </div>
    </div>
  </div>

  <footer id="footerBar">
    <div class="actions">
      <button class="act btn-keep-left" id="btnLeft" onclick="doAction('keep_left')">
        Giữ Trái (Loại Phải) <span class="kbd">1</span>
      </button>
      <button class="act btn-keep-right" id="btnRight" onclick="doAction('keep_right')">
        Giữ Phải (Loại Trái) <span class="kbd">2</span>
      </button>
      <button class="act btn-skip" id="btnSkip" onclick="doAction('skip')">
        Skip (Giữ cả 2) <span class="kbd">S</span>
      </button>
      <button class="act btn-back" id="btnBack" onclick="doAction('back')">
        Quay lại <span class="kbd">Z</span>
      </button>
      <button class="act btn-skip-all" id="btnSkipAll" onclick="confirmSkipAll()">
        Skip All <span class="kbd">A</span>
      </button>
    </div>
    <div class="toast" id="toast">Mẹo: Bấm vào ảnh để phóng to 100% — với Video bấm "▶ Phát video" để xem trực tiếp!</div>
  </footer>

  <div class="lightbox" id="lightbox" onclick="closeZoom()">
    <img id="zoomImg" alt="Zoom" />
  </div>

<script>
const TOKEN = "__SESSION_TOKEN__";
let currentState = null;
let busy = false;

function stopVideo(side) {
  const v = document.getElementById(side === 'left' ? 'vidLeft' : 'vidRight');
  const img = document.getElementById(side === 'left' ? 'imgLeft' : 'imgRight');
  const btn = document.getElementById(side === 'left' ? 'btnPlayLeft' : 'btnPlayRight');
  const hint = document.getElementById(side === 'left' ? 'hintLeft' : 'hintRight');
  v.pause();
  v.removeAttribute('src');
  v.load();
  v.style.display = 'none';
  img.style.display = 'block';
  hint.style.display = 'block';
  btn.textContent = '▶ Phát video';
}

function toggleVideo(side) {
  if (!currentState || !currentState.pair) return;
  const item = side === 'left' ? currentState.pair.left : currentState.pair.right;
  const v = document.getElementById(side === 'left' ? 'vidLeft' : 'vidRight');
  const img = document.getElementById(side === 'left' ? 'imgLeft' : 'imgRight');
  const btn = document.getElementById(side === 'left' ? 'btnPlayLeft' : 'btnPlayRight');
  const hint = document.getElementById(side === 'left' ? 'hintLeft' : 'hintRight');

  if (v.style.display === 'block') {
    stopVideo(side);
  } else {
    img.style.display = 'none';
    hint.style.display = 'none';
    v.src = '/api/video?id=' + item.id;
    v.style.display = 'block';
    v.play().catch(() => {});
    btn.textContent = '⏹ Đóng video';
  }
}

async function fetchState() {
  const res = await fetch('/api/state', { cache: 'no-store' });
  const data = await res.json();
  render(data);
}

async function doAction(action) {
  if (busy) return;
  stopVideo('left');
  stopVideo('right');
  busy = true;
  setButtonsDisabled(true);
  try {
    const res = await fetch('/api/action', {
      method: 'POST',
      headers: {
        'Content-Type': 'application/x-www-form-urlencoded',
        'X-Session-Token': TOKEN
      },
      body: 'action=' + encodeURIComponent(action)
    });
    const data = await res.json();
    render(data);
  } catch (e) {
    showToast('Mất kết nối với app (có thể phiên đã đóng).', true);
  } finally {
    busy = false;
    setButtonsDisabled(false);
  }
}

function confirmSkipAll() {
  if (!currentState || currentState.finished) return;
  if (confirm('Bỏ qua toàn bộ ' + currentState.remaining + ' cặp còn lại?')) {
    doAction('skip_all');
  }
}

async function reveal(side) {
  if (!currentState || !currentState.pair) return;
  const img = side === 'left' ? currentState.pair.left : currentState.pair.right;
  await fetch('/api/action', {
    method: 'POST',
    headers: {
      'Content-Type': 'application/x-www-form-urlencoded',
      'X-Session-Token': TOKEN
    },
    body: 'action=reveal&id=' + img.id
  });
}

async function finishSession() {
  stopVideo('left');
  stopVideo('right');
  try {
    await fetch('/api/action', {
      method: 'POST',
      headers: {
        'Content-Type': 'application/x-www-form-urlencoded',
        'X-Session-Token': TOKEN
      },
      body: 'action=shutdown'
    });
  } catch (_) {}
  document.getElementById('doneSummary').innerHTML =
    '<b>Server cục bộ đã tắt an toàn.</b><br/>Bạn có thể đóng tab trình duyệt này được rồi!';
  document.querySelector('#doneBox .actions').style.display = 'none';
}

function render(s) {
  currentState = s;
  stopVideo('left');
  stopVideo('right');

  document.getElementById('statRem').textContent = s.remaining;
  document.getElementById('statRemoved').textContent = s.removed_count;
  document.getElementById('statSaved').textContent = s.reclaimed_human;
  document.getElementById('statSkipped').textContent = s.skipped_count;

  const modePill = document.getElementById('modePill');
  modePill.textContent = 'Chế độ loại: ' + s.mode_label;
  modePill.className = s.is_danger ? 'pill danger' : 'pill mode';

  if (s.last_error) showToast(s.last_error, true);
  else if (s.last_message) showToast(s.last_message, false);

  document.getElementById('btnBack').disabled = !s.can_back;
  document.getElementById('btnDoneBack').style.display = s.can_back ? 'inline-flex' : 'none';

  if (s.finished || !s.pair) {
    document.getElementById('compareMain').style.display = 'none';
    document.getElementById('footerBar').style.display = 'none';
    document.getElementById('doneBox').style.display = 'flex';
    document.getElementById('typePill').style.display = 'none';
    document.getElementById('simPill').textContent = 'Đã xong';
    document.getElementById('doneSummary').innerHTML =
      'Đã loại: <b>' + s.removed_count + ' file</b> • Giải phóng: <b>' + s.reclaimed_human +
      '</b><br/>Đã bỏ qua (giữ cả 2): <b>' + s.skipped_count + ' cặp</b>';
    return;
  }

  document.getElementById('compareMain').style.display = 'grid';
  document.getElementById('footerBar').style.display = 'flex';
  document.getElementById('doneBox').style.display = 'none';

  const p = s.pair;
  const L = p.left;
  const R = p.right;

  const typePill = document.getElementById('typePill');
  if (p.is_video) {
    typePill.style.display = 'inline-block';
    typePill.textContent = 'VIDEO (2 khung hình 20% & 65%)';
  } else {
    typePill.style.display = 'none';
  }

  document.getElementById('simPill').textContent =
    'Giống nhau ~' + p.similarity + '% (Δ = ' + p.distance + '/63)';

  document.getElementById('imgLeft').src = '/api/image?id=' + L.id;
  document.getElementById('imgRight').src = '/api/image?id=' + R.id;

  document.getElementById('btnPlayLeft').style.display = L.can_play ? 'inline-block' : 'none';
  document.getElementById('btnPlayRight').style.display = R.can_play ? 'inline-block' : 'none';

  document.getElementById('hintLeft').textContent = L.is_video
    ? 'Khung hình 20% | 65% (bấm phóng to)'
    : 'Bấm vào ảnh để phóng to';
  document.getElementById('hintRight').textContent = R.is_video
    ? 'Khung hình 20% | 65% (bấm phóng to)'
    : 'Bấm vào ảnh để phóng to';

  document.getElementById('nameLeft').textContent = L.name;
  document.getElementById('nameLeft').title = L.full_path;
  document.getElementById('dirLeft').textContent = L.dir;
  document.getElementById('dirLeft').title = L.full_path;

  document.getElementById('nameRight').textContent = R.name;
  document.getElementById('nameRight').title = R.full_path;
  document.getElementById('dirRight').textContent = R.dir;
  document.getElementById('dirRight').title = R.full_path;

  const durLeft = document.getElementById('durLeft');
  const durRight = document.getElementById('durRight');
  if (L.duration_human) {
    durLeft.style.display = 'inline-block';
    durLeft.textContent = '⏱ ' + L.duration_human;
  } else durLeft.style.display = 'none';
  if (R.duration_human) {
    durRight.style.display = 'inline-block';
    durRight.textContent = '⏱ ' + R.duration_human;
  } else durRight.style.display = 'none';

  const resLeft = document.getElementById('resLeft');
  const resRight = document.getElementById('resRight');
  resLeft.textContent = L.width + ' × ' + L.height + (L.pixels > R.pixels ? ' ↑ Nét hơn' : '');
  resRight.textContent = R.width + ' × ' + R.height + (R.pixels > L.pixels ? ' ↑ Nét hơn' : '');
  resLeft.className = L.pixels > R.pixels ? 'chip better' : 'chip';
  resRight.className = R.pixels > L.pixels ? 'chip better' : 'chip';

  const sizeLeft = document.getElementById('sizeLeft');
  const sizeRight = document.getElementById('sizeRight');
  sizeLeft.textContent = L.size_human + (L.size > R.size ? ' ↑' : '');
  sizeRight.textContent = R.size_human + (R.size > L.size ? ' ↑' : '');
  sizeLeft.className = L.size > R.size ? 'chip better' : 'chip';
  sizeRight.className = R.size > L.size ? 'chip better' : 'chip';

  document.getElementById('dateLeft').textContent = L.modified;
  document.getElementById('dateRight').textContent = R.modified;

  if (s.preload && s.preload.length === 2) {
    new Image().src = '/api/image?id=' + s.preload[0];
    new Image().src = '/api/image?id=' + s.preload[1];
  }
}

function setButtonsDisabled(disabled) {
  ['btnLeft', 'btnRight', 'btnSkip', 'btnSkipAll'].forEach(id => {
    const el = document.getElementById(id);
    if (el) el.disabled = disabled;
  });
  if (!disabled && currentState) {
    document.getElementById('btnBack').disabled = !currentState.can_back;
  }
}

function showToast(msg, isErr) {
  const el = document.getElementById('toast');
  el.textContent = msg;
  el.className = isErr ? 'toast err' : 'toast ok';
}

function openZoom(side) {
  if (!currentState || !currentState.pair) return;
  const img = side === 'left' ? currentState.pair.left : currentState.pair.right;
  document.getElementById('zoomImg').src = '/api/image?id=' + img.id;
  document.getElementById('lightbox').style.display = 'flex';
}

function closeZoom() {
  document.getElementById('lightbox').style.display = 'none';
}

document.addEventListener('keydown', (e) => {
  if (e.target.tagName === 'INPUT' || e.target.tagName === 'TEXTAREA') return;
  const lb = document.getElementById('lightbox');
  if (e.key === 'Escape' && lb.style.display === 'flex') {
    closeZoom();
    return;
  }
  if (lb.style.display === 'flex' || busy || !currentState) return;

  const k = e.key.toLowerCase();
  if (k === 'z' && currentState.can_back) {
    doAction('back');
    return;
  }
  if (currentState.finished) return;

  if (k === '1') doAction('keep_left');
  else if (k === '2') doAction('keep_right');
  else if (k === 's') doAction('skip');
  else if (k === 'a') confirmSkipAll();
});

fetchState();
</script>
</body>
</html>
"###;
