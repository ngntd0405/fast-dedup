use crate::cache::{path_key, system_time_to_parts, CachedMediaSig, HashCache};
use crate::cli::{Cli, KeepStrategy};
use console::style;
use image::GenericImageView;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::sync_channel;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime};
use walkdir::WalkDir;

const DCT_SIZE: usize = 32;
const HASH_DIM: usize = 8;
const MAX_COLOR_DIFF: u32 = 42;

const NATIVE_IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "gif", "bmp", "tif", "tiff", "ico", "qoi", "tga", "pnm", "ppm",
    "pgm", "pbm",
];

const FFMPEG_IMAGE_EXTS: &[&str] = &["heic", "heif", "avif"];

const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "wmv", "flv", "webm", "m4v", "mpg", "mpeg", "3gp", "ts", "mts",
    "m2ts",
];

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
}

#[derive(Copy, Clone, Debug)]
enum SourceKind {
    NativeImage,
    HeicImage,
    Video,
}

#[derive(Clone, Debug)]
pub struct ImageItem {
    pub id: usize,
    pub path: PathBuf,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub modified: Option<SystemTime>,
    pub media_kind: MediaKind,
    pub duration_ms: u64,
    pub pref_rank: usize,
    pub phash: u64,
    pub quad_rgb: [u8; 12],
}

#[derive(Clone, Debug)]
pub struct SimilarPair {
    pub left_id: usize,
    pub right_id: usize,
    pub distance: u32,
    pub similarity_pct: u8,
}

pub struct SimilarScanResult {
    pub images: Vec<ImageItem>,
    pub pairs: Vec<SimilarPair>,
}

#[derive(Clone, Copy, Debug)]
struct MediaTools {
    has_ffmpeg: bool,
    has_ffprobe: bool,
}

impl MediaTools {
    fn detect() -> Self {
        let has_ffmpeg = Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let has_ffprobe = Command::new("ffprobe")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        Self {
            has_ffmpeg,
            has_ffprobe,
        }
    }
}

struct DctTables {
    cos: [[f64; DCT_SIZE]; HASH_DIM],
}

impl DctTables {
    fn new() -> Self {
        let mut cos = [[0.0f64; DCT_SIZE]; HASH_DIM];
        let factor = std::f64::consts::PI / (2.0 * DCT_SIZE as f64);
        for u in 0..HASH_DIM {
            for x in 0..DCT_SIZE {
                cos[u][x] = (((2 * x + 1) * u) as f64 * factor).cos();
            }
        }
        Self { cos }
    }
}

enum DecodeJob {
    NativeImage {
        path: PathBuf,
        size: u64,
        modified: Option<SystemTime>,
        mtime_parts: Option<(i64, u32)>,
        bytes: Vec<u8>,
    },
    HeicImage {
        path: PathBuf,
        size: u64,
        modified: Option<SystemTime>,
        mtime_parts: Option<(i64, u32)>,
    },
    Video {
        path: PathBuf,
        size: u64,
        modified: Option<SystemTime>,
        mtime_parts: Option<(i64, u32)>,
    },
}

pub fn scan_similar_images(
    cli: &Cli,
    roots: &[PathBuf],
    cache: &mut HashCache,
) -> SimilarScanResult {
    let tools = MediaTools::detect();
    let excluded_names = cli.build_excluded_dirs();
    let quarantine_canon: Option<PathBuf> = cli
        .move_to
        .as_ref()
        .and_then(|dir| fs::canonicalize(dir).ok());

    if cache.is_enabled() && cache.len() > 0 {
        eprintln!(
            "{} Đã nạp Hash Cache ({} mục đã lưu)",
            style("[CACHE]").cyan().bold(),
            cache.len()
        );
    }
    if tools.has_ffmpeg && tools.has_ffprobe {
        eprintln!(
            "{} Phát hiện FFmpeg -> Bật hỗ trợ đầy đủ ảnh .HEIC (iPhone) & so sánh Video gần giống!",
            style("[MEDIA]").green().bold()
        );
    }

    let mut preferred_canons = Vec::new();
    for pref in &cli.prefer_keep {
        match fs::canonicalize(pref) {
            Ok(canon) => preferred_canons.push(canon),
            Err(_) => eprintln!(
                "{} Thư mục --prefer-keep không tồn tại: {:?}",
                style("[WARN]").yellow(),
                pref
            ),
        }
    }

    let user_ext_filter = cli.build_ext_filter();

    // =========================================================================
    // BƯỚC 1: Quét danh sách ảnh (gồm HEIC) & video
    // =========================================================================
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(
        ProgressStyle::with_template("{spinner:.cyan} {msg}")
            .unwrap()
            .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]),
    );
    spinner.enable_steady_tick(Duration::from_millis(80));
    spinner.set_message("[1/3] Đang tìm ảnh & video...");

    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut candidates: Vec<(
        PathBuf,
        u64,
        Option<SystemTime>,
        Option<(i64, u32)>,
        SourceKind,
    )> = Vec::new();
    let mut skipped_heic: usize = 0;
    let mut skipped_videos: usize = 0;

    for root in roots {
        if !root.exists() {
            spinner.println(format!(
                "{} Đường dẫn không tồn tại: {:?}",
                style("[WARN]").yellow(),
                root
            ));
            continue;
        }

        let walker = WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                if e.file_type().is_dir() {
                    if let Some(ref q_canon) = quarantine_canon {
                        if let Ok(entry_canon) = fs::canonicalize(e.path()) {
                            if entry_canon == *q_canon {
                                return false;
                            }
                        }
                    }
                    if e.depth() > 0 {
                        if let Some(name) = e.file_name().to_str() {
                            if excluded_names.contains(&name.to_ascii_lowercase()) {
                                return false;
                            }
                        }
                    }
                }
                true
            });

        for entry in walker.flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let Some(ext_lower) = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
            else {
                continue;
            };

            if let Some(ref filter) = user_ext_filter {
                if !filter.contains(&ext_lower) {
                    continue;
                }
            }

            let source_kind = if NATIVE_IMAGE_EXTS.contains(&ext_lower.as_str()) {
                SourceKind::NativeImage
            } else if FFMPEG_IMAGE_EXTS.contains(&ext_lower.as_str()) {
                if !tools.has_ffmpeg {
                    skipped_heic += 1;
                    continue;
                }
                SourceKind::HeicImage
            } else if VIDEO_EXTS.contains(&ext_lower.as_str()) {
                if !tools.has_ffmpeg || !tools.has_ffprobe {
                    skipped_videos += 1;
                    continue;
                }
                SourceKind::Video
            } else {
                continue;
            };

            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let size = meta.len();
            if size < cli.min_size {
                continue;
            }
            if let Some(max) = cli.max_size {
                if size > max {
                    continue;
                }
            }

            let owned = path.to_path_buf();
            if seen_paths.insert(owned.clone()) {
                let modified = meta.modified().ok();
                let mtime_parts = system_time_to_parts(modified);
                candidates.push((owned, size, modified, mtime_parts, source_kind));
                if candidates.len() % 200 == 0 {
                    spinner.set_message(format!(
                        "[1/3] Đã tìm thấy {} file media...",
                        candidates.len()
                    ));
                }
            }
        }
    }

    drop(seen_paths);
    candidates.sort_by(|a, b| a.0.cmp(&b.0));

    spinner.finish_and_clear();
    eprintln!(
        "{} [1/3] Tìm thấy {} file ảnh/video hợp lệ",
        style("✔").green().bold(),
        candidates.len()
    );

    if skipped_heic > 0 || skipped_videos > 0 {
        eprintln!(
            "{} Đang bỏ qua {} ảnh .HEIC/AVIF và {} video vì máy chưa có FFmpeg.",
            style("[TIP]").yellow().bold(),
            skipped_heic,
            skipped_videos
        );
        eprintln!(
            "      Cài nhanh bằng 1 lệnh PowerShell: {}",
            style("winget install Gyan.FFmpeg").cyan().bold()
        );
        eprintln!("      (Cài xong mở lại PowerShell là đọc được cả .HEIC iPhone lẫn Video!)");
    }

    if candidates.len() < 2 {
        return SimilarScanResult {
            images: Vec::new(),
            pairs: Vec::new(),
        };
    }

    // =========================================================================
    // BƯỚC 2: Đọc từ Cache trước -> chỉ giải mã các file mới/thay đổi
    // =========================================================================
    let mut images: Vec<ImageItem> = Vec::with_capacity(candidates.len());
    let mut uncached: Vec<(
        PathBuf,
        u64,
        Option<SystemTime>,
        Option<(i64, u32)>,
        SourceKind,
    )> = Vec::new();

    for (path, size, modified, mtime_parts, kind) in candidates {
        let key = path_key(&path);
        if let Some(entry) = cache.get_matching(&key, size, mtime_parts) {
            if let Some(ref sig) = entry.media_sig {
                let pref_rank = compute_pref_rank(&path, &preferred_canons);
                images.push(ImageItem {
                    id: 0,
                    path,
                    size,
                    width: sig.width,
                    height: sig.height,
                    modified,
                    media_kind: if sig.media_kind == 1 {
                        MediaKind::Video
                    } else {
                        MediaKind::Image
                    },
                    duration_ms: sig.duration_ms,
                    pref_rank,
                    phash: sig.phash,
                    quad_rgb: sig.quad_rgb,
                });
                continue;
            }
        }
        uncached.push((path, size, modified, mtime_parts, kind));
    }

    let cache_hits = images.len();

    if !uncached.is_empty() {
        let tables = DctTables::new();
        let pb = make_bar(uncached.len() as u64, "[2/3] Phân tích    ");

        let max_workers = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let worker_count = if cli.hdd { 2 } else { max_workers.min(8) };
        let queue_cap = if cli.hdd { 4 } else { 8 };

        let (tx, rx) = sync_channel::<DecodeJob>(queue_cap);
        let rx_mutex = Mutex::new(rx);
        let mut newly_decoded: Vec<(ImageItem, Option<(i64, u32)>)> =
            Vec::with_capacity(uncached.len());

        thread::scope(|s| {
            let pb_ref = &pb;
            let tables_ref = &tables;
            let pref_ref = &preferred_canons;
            let rx_ref = &rx_mutex;

            // Luồng đọc đĩa tuần tự
            s.spawn(move || {
                for (path, size, modified, mtime_parts, kind) in uncached {
                    let job = match kind {
                        SourceKind::NativeImage => match fs::read(&path) {
                            Ok(bytes) => DecodeJob::NativeImage {
                                path,
                                size,
                                modified,
                                mtime_parts,
                                bytes,
                            },
                            Err(_) => {
                                pb_ref.inc(1);
                                continue;
                            }
                        },
                        SourceKind::HeicImage => DecodeJob::HeicImage {
                            path,
                            size,
                            modified,
                            mtime_parts,
                        },
                        SourceKind::Video => DecodeJob::Video {
                            path,
                            size,
                            modified,
                            mtime_parts,
                        },
                    };
                    if tx.send(job).is_err() {
                        break;
                    }
                }
            });

            // Các luồng CPU giải mã ảnh / HEIC / video song song
            let mut handles = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let msg = {
                            let guard = rx_ref.lock().unwrap();
                            guard.recv()
                        };
                        let Ok(job) = msg else {
                            break;
                        };

                        let decoded = match job {
                            DecodeJob::NativeImage {
                                path,
                                size,
                                modified,
                                mtime_parts,
                                bytes,
                            } => compute_signature_from_bytes(&bytes, tables_ref).map(
                                |(width, height, phash, quad_rgb)| {
                                    let pref_rank = compute_pref_rank(&path, pref_ref);
                                    (
                                        ImageItem {
                                            id: 0,
                                            path,
                                            size,
                                            width,
                                            height,
                                            modified,
                                            media_kind: MediaKind::Image,
                                            duration_ms: 0,
                                            pref_rank,
                                            phash,
                                            quad_rgb,
                                        },
                                        mtime_parts,
                                    )
                                },
                            ),
                            DecodeJob::HeicImage {
                                path,
                                size,
                                modified,
                                mtime_parts,
                            } => decode_heic_to_png_bytes(&path)
                                .and_then(|png| compute_signature_from_bytes(&png, tables_ref))
                                .map(|(width, height, phash, quad_rgb)| {
                                    let pref_rank = compute_pref_rank(&path, pref_ref);
                                    (
                                        ImageItem {
                                            id: 0,
                                            path,
                                            size,
                                            width,
                                            height,
                                            modified,
                                            media_kind: MediaKind::Image,
                                            duration_ms: 0,
                                            pref_rank,
                                            phash,
                                            quad_rgb,
                                        },
                                        mtime_parts,
                                    )
                                }),
                            DecodeJob::Video {
                                path,
                                size,
                                modified,
                                mtime_parts,
                            } => probe_video_info(&path).and_then(|(vw, vh, duration_ms)| {
                                let png = extract_video_preview_png(&path, duration_ms)?;
                                let (_, _, phash, quad_rgb) =
                                    compute_signature_from_bytes(&png, tables_ref)?;
                                let pref_rank = compute_pref_rank(&path, pref_ref);
                                Some((
                                    ImageItem {
                                        id: 0,
                                        path,
                                        size,
                                        width: vw,
                                        height: vh,
                                        modified,
                                        media_kind: MediaKind::Video,
                                        duration_ms,
                                        pref_rank,
                                        phash,
                                        quad_rgb,
                                    },
                                    mtime_parts,
                                ))
                            }),
                        };

                        if let Some(item) = decoded {
                            local.push(item);
                        }
                        pb_ref.inc(1);
                    }
                    local
                }));
            }

            for h in handles {
                if let Ok(part) = h.join() {
                    newly_decoded.extend(part);
                }
            }
        });

        pb.finish_and_clear();

        for (item, mtime_parts) in newly_decoded {
            cache.upsert_media(
                path_key(&item.path),
                item.size,
                mtime_parts,
                CachedMediaSig {
                    media_kind: if item.media_kind == MediaKind::Video {
                        1
                    } else {
                        0
                    },
                    width: item.width,
                    height: item.height,
                    phash: item.phash,
                    quad_rgb: item.quad_rgb,
                    duration_ms: item.duration_ms,
                },
            );
            images.push(item);
        }
        let _ = cache.save();
    }

    for (idx, img) in images.iter_mut().enumerate() {
        img.id = idx;
    }

    if cache_hits > 0 {
        eprintln!(
            "{} [2/3] Phân tích xong {} media (từ cache: {}, đọc mới: {})",
            style("✔").green().bold(),
            images.len(),
            cache_hits,
            images.len().saturating_sub(cache_hits)
        );
    } else {
        eprintln!(
            "{} [2/3] Đã phân tích đặc trưng {} ảnh/video",
            style("✔").green().bold(),
            images.len()
        );
    }

    if images.len() < 2 {
        return SimilarScanResult {
            images,
            pairs: Vec::new(),
        };
    }

    // =========================================================================
    // BƯỚC 3: So khớp tìm cặp gần giống (Ảnh ↔ Ảnh, Video ↔ Video tách biệt)
    // =========================================================================
    let n = images.len();
    let threshold = cli.threshold;
    let keep_strategy = cli.keep;
    let pb = make_bar(n as u64, "[3/3] So khớp      ");

    let mut pairs: Vec<SimilarPair> = (0..n)
        .into_par_iter()
        .flat_map_iter(|i| {
            let a = &images[i];
            let mut local = Vec::new();
            for j in (i + 1)..n {
                let b = &images[j];

                // Tuyệt đối không so sánh Ảnh với Video (tránh nhầm Live Photo HEIC & MOV)
                if a.media_kind != b.media_kind {
                    continue;
                }

                // Với Video: thời lượng phải gần tương đương (lệch <= max(3s, 10% độ dài))
                if a.media_kind == MediaKind::Video && a.duration_ms > 0 && b.duration_ms > 0 {
                    let diff = a.duration_ms.abs_diff(b.duration_ms);
                    let max_dur = a.duration_ms.max(b.duration_ms);
                    let allowed = (max_dur / 10).max(3_000);
                    if diff > allowed {
                        continue;
                    }
                }

                let dist = (a.phash ^ b.phash).count_ones();
                if dist <= threshold {
                    let color_diff: u32 = a
                        .quad_rgb
                        .iter()
                        .zip(b.quad_rgb.iter())
                        .map(|(&x, &y)| x.abs_diff(y) as u32)
                        .sum::<u32>()
                        / 12;

                    if color_diff <= MAX_COLOR_DIFF {
                        if matches!(same_file::is_same_file(&a.path, &b.path), Ok(true)) {
                            continue;
                        }

                        let sim = (100.0 * (1.0 - (dist as f64 / 63.0)))
                            .round()
                            .clamp(0.0, 100.0) as u8;
                        let (left_id, right_id) = if prefer_first(a, b, keep_strategy) {
                            (a.id, b.id)
                        } else {
                            (b.id, a.id)
                        };
                        local.push(SimilarPair {
                            left_id,
                            right_id,
                            distance: dist,
                            similarity_pct: sim,
                        });
                    }
                }
            }
            pb.inc(1);
            local
        })
        .collect();

    pb.finish_and_clear();

    pairs.sort_by(|p1, p2| {
        let size1 = images[p1.left_id].size.max(images[p1.right_id].size);
        let size2 = images[p2.left_id].size.max(images[p2.right_id].size);
        p1.distance
            .cmp(&p2.distance)
            .then_with(|| size2.cmp(&size1))
    });

    let video_pairs = pairs
        .iter()
        .filter(|p| images[p.left_id].media_kind == MediaKind::Video)
        .count();
    let img_pairs = pairs.len() - video_pairs;

    eprintln!(
        "{} [3/3] Phát hiện {} cặp gần giống ({} cặp ảnh, {} cặp video | Δ <= {})",
        style("✔").green().bold(),
        pairs.len(),
        img_pairs,
        video_pairs,
        threshold
    );

    SimilarScanResult { images, pairs }
}

/// Dùng FFmpeg giải mã ảnh .HEIC / .HEIF / .AVIF sang PNG trong RAM (không tạo file rác)
pub fn decode_heic_to_png_bytes(path: &Path) -> Option<Vec<u8>> {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "pipe:1",
        ])
        .output()
        .ok()?;
    if output.status.success() && !output.stdout.is_empty() {
        Some(output.stdout)
    } else {
        None
    }
}

/// Dùng FFprobe lấy (width, height, duration_ms) thực của video
fn probe_video_info(path: &Path) -> Option<(u32, u32, u64)> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height:format=duration",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut width: u32 = 0;
    let mut height: u32 = 0;
    let mut duration_ms: u64 = 0;

    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "width" if width == 0 => {
                    if let Ok(w) = v.trim().parse::<u32>() {
                        width = w;
                    }
                }
                "height" if height == 0 => {
                    if let Ok(h) = v.trim().parse::<u32>() {
                        height = h;
                    }
                }
                "duration" if duration_ms == 0 => {
                    if let Ok(secs) = v.trim().parse::<f64>() {
                        if secs.is_finite() && secs > 0.0 {
                            duration_ms = (secs * 1000.0).round() as u64;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if width > 0 && height > 0 {
        Some((width, height, duration_ms))
    } else {
        None
    }
}

/// Trích 2 khung hình ở 20% và 65% ghép ngang làm chữ ký + ảnh xem trước cho Video
pub fn extract_video_preview_png(path: &Path, duration_ms: u64) -> Option<Vec<u8>> {
    let dur_secs = (duration_ms as f64) / 1000.0;

    let output = if dur_secs >= 2.0 {
        let t1 = format!("{:.2}", dur_secs * 0.20);
        let t2 = format!("{:.2}", dur_secs * 0.65);
        Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-ss", &t1, "-i"])
            .arg(path)
            .args(["-ss", &t2, "-i"])
            .arg(path)
            .args([
                "-filter_complex",
                "[0:v]scale=320:-2[a];[1:v]scale=320:-2[b];[a][b]hstack=inputs=2",
                "-frames:v",
                "1",
                "-f",
                "image2pipe",
                "-vcodec",
                "png",
                "pipe:1",
            ])
            .output()
            .ok()?
    } else {
        let t1 = format!("{:.2}", (dur_secs * 0.25).max(0.0));
        Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-ss", &t1, "-i"])
            .arg(path)
            .args([
                "-vf",
                "scale=480:-2",
                "-frames:v",
                "1",
                "-f",
                "image2pipe",
                "-vcodec",
                "png",
                "pipe:1",
            ])
            .output()
            .ok()?
    };

    if output.status.success() && !output.stdout.is_empty() {
        return Some(output.stdout);
    }

    // Fallback lấy khung hình đầu tiên nếu video thiếu bảng seek
    let fallback = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args([
            "-vf",
            "scale=480:-2",
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "pipe:1",
        ])
        .output()
        .ok()?;
    if fallback.status.success() && !fallback.stdout.is_empty() {
        Some(fallback.stdout)
    } else {
        None
    }
}

fn compute_pref_rank(path: &Path, preferred_canons: &[PathBuf]) -> usize {
    if preferred_canons.is_empty() {
        return usize::MAX;
    }
    fs::canonicalize(path)
        .ok()
        .and_then(|canon| {
            preferred_canons
                .iter()
                .position(|pref| canon.starts_with(pref))
        })
        .unwrap_or(usize::MAX)
}

fn compute_signature_from_bytes(
    bytes: &[u8],
    tables: &DctTables,
) -> Option<(u32, u32, u64, [u8; 12])> {
    let img = image::load_from_memory(bytes).ok()?;
    let (width, height) = img.dimensions();

    let small = img
        .resize_exact(
            DCT_SIZE as u32,
            DCT_SIZE as u32,
            image::imageops::FilterType::Triangle,
        )
        .to_rgb8();

    let mut pixels = [[0.0f64; DCT_SIZE]; DCT_SIZE];
    let mut q_sums = [[0u32; 3]; 4];

    for y in 0..DCT_SIZE {
        for x in 0..DCT_SIZE {
            let [r, g, b] = small.get_pixel(x as u32, y as u32).0;
            pixels[y][x] = 0.299 * (r as f64) + 0.587 * (g as f64) + 0.114 * (b as f64);

            let q_idx = (if y >= 16 { 2 } else { 0 }) + (if x >= 16 { 1 } else { 0 });
            q_sums[q_idx][0] += r as u32;
            q_sums[q_idx][1] += g as u32;
            q_sums[q_idx][2] += b as u32;
        }
    }

    let mut quad_rgb = [0u8; 12];
    for q in 0..4 {
        quad_rgb[q * 3] = (q_sums[q][0] / 256) as u8;
        quad_rgb[q * 3 + 1] = (q_sums[q][1] / 256) as u8;
        quad_rgb[q * 3 + 2] = (q_sums[q][2] / 256) as u8;
    }

    let mut temp = [[0.0f64; HASH_DIM]; DCT_SIZE];
    for y in 0..DCT_SIZE {
        for u in 0..HASH_DIM {
            let mut sum = 0.0;
            for x in 0..DCT_SIZE {
                sum += pixels[y][x] * tables.cos[u][x];
            }
            temp[y][u] = sum;
        }
    }

    let mut vals = [0.0f64; 64];
    for v in 0..HASH_DIM {
        let c_v = if v == 0 {
            std::f64::consts::FRAC_1_SQRT_2
        } else {
            1.0
        };
        for u in 0..HASH_DIM {
            let c_u = if u == 0 {
                std::f64::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
            let mut sum = 0.0;
            for y in 0..DCT_SIZE {
                sum += temp[y][u] * tables.cos[v][y];
            }
            vals[v * HASH_DIM + u] = sum * c_v * c_u;
        }
    }

    let mut ac: Vec<f64> = vals[1..64].to_vec();
    ac.sort_by(|a, b| a.total_cmp(b));
    let median = ac[31];

    let mut phash: u64 = 0;
    for (i, &val) in vals.iter().enumerate().skip(1) {
        if val > median {
            phash |= 1u64 << i;
        }
    }

    Some((width, height, phash, quad_rgb))
}

fn prefer_first(a: &ImageItem, b: &ImageItem, strategy: KeepStrategy) -> bool {
    let px_a = (a.width as u64).saturating_mul(a.height as u64);
    let px_b = (b.width as u64).saturating_mul(b.height as u64);

    let ord = a
        .pref_rank
        .cmp(&b.pref_rank)
        .then_with(|| px_b.cmp(&px_a))
        .then_with(|| b.size.cmp(&a.size))
        .then_with(|| match strategy {
            KeepStrategy::Shortest => (a.path.components().count(), a.path.as_os_str().len())
                .cmp(&(b.path.components().count(), b.path.as_os_str().len())),
            KeepStrategy::Oldest => a.modified.cmp(&b.modified),
            KeepStrategy::Newest => b.modified.cmp(&a.modified),
        })
        .then_with(|| a.path.cmp(&b.path));

    ord != std::cmp::Ordering::Greater
}

fn make_bar(len: u64, prefix: &str) -> ProgressBar {
    let pb = ProgressBar::new(len);
    pb.set_style(
        ProgressStyle::with_template(
            "{prefix:.bold.cyan} [{bar:30.cyan/blue}] {pos}/{len} ({eta})",
        )
        .unwrap()
        .progress_chars("=>-"),
    );
    pb.set_prefix(prefix.to_string());
    pb
}
