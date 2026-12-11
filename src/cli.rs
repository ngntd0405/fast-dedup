use clap::{Parser, ValueEnum};
use console::style;
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum KeepStrategy {
    /// Giữ file có đường dẫn ngắn/nông nhất (vd: giữ "IMG_1.jpg", bỏ "IMG_1 (1).jpg")
    Shortest,
    /// Giữ file có thời gian sửa đổi (mtime) cũ nhất
    Oldest,
    /// Giữ file có thời gian sửa đổi (mtime) mới nhất
    Newest,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum FileCategory {
    /// Ảnh phổ biến + ảnh iPhone HEIC + ảnh RAW
    Images,
    /// Các định dạng Video (MP4, MOV, MKV, AVI, WebM...)
    Videos,
    /// Các định dạng Âm thanh
    Audio,
    /// Tài liệu văn phòng / PDF / Text
    Docs,
}

impl FileCategory {
    pub fn extensions(&self) -> &'static [&'static str] {
        match self {
            FileCategory::Images => &[
                "jpg", "jpeg", "png", "gif", "webp", "bmp", "tif", "tiff", "heic", "heif", "avif",
                "jxl", "ico", "svg", "raw", "cr2", "cr3", "nef", "arw", "dng", "orf", "rw2", "psd",
            ],
            FileCategory::Videos => &[
                "mp4", "mkv", "mov", "avi", "wmv", "flv", "webm", "m4v", "mpg", "mpeg", "3gp",
                "ts", "mts", "m2ts",
            ],
            FileCategory::Audio => &[
                "mp3", "flac", "wav", "aac", "ogg", "m4a", "wma", "opus", "alac", "aiff",
            ],
            FileCategory::Docs => &[
                "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "csv", "rtf",
                "odt", "ods", "odp", "epub",
            ],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionMode {
    DryRun,
    Trash,
    MoveTo(PathBuf),
    Delete,
}

#[derive(Parser, Debug)]
#[command(
    name = "fast-dedup",
    version,
    about = "Quét file trùng 100% (BLAKE3 + Cache + Byte Verify) & lọc ảnh/HEIC/video gần giống"
)]
pub struct Cli {
    /// Một hoặc nhiều thư mục cần quét (nhớ bọc dấu ngoặc kép nếu có khoảng trắng)
    #[arg(required = true)]
    pub paths: Vec<PathBuf>,

    /// Mode riêng: Tìm ẢNH (gồm HEIC iPhone) & VIDEO gần giống kèm giao diện so sánh trực quan
    #[arg(long)]
    pub similar: bool,

    /// Độ nhạy cho --similar (0 = rất chặt, 8 = cân bằng [mặc định], 12-16 = bắt rộng hơn)
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u32).range(0..=25))]
    pub threshold: u32,

    /// Tối ưu cho ổ cứng di động HDD cơ / thẻ nhớ chậm (đọc tuần tự 1 luồng)
    #[arg(long, conflicts_with = "io_threads")]
    pub hdd: bool,

    /// Số luồng đọc ổ đĩa song song (mặc định: 2; SSD NVMe/USB 3.2 nên dùng 4-8)
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=64))]
    pub io_threads: Option<u16>,

    /// Đưa file trùng/bị loại vào Thùng rác (Recycle Bin / Trash)
    #[arg(long, conflicts_with_all = ["delete", "move_to"])]
    pub trash: bool,

    /// Cách ly: Di chuyển file trùng/bị loại vào 1 thư mục riêng để tự xem lại rồi mới xóa
    #[arg(long, value_name = "DIR", conflicts_with_all = ["delete", "trash"])]
    pub move_to: Option<PathBuf>,

    /// Xóa VĨNH VIỄN file trùng/bị loại (không thể khôi phục)
    #[arg(long, conflicts_with_all = ["trash", "move_to"])]
    pub delete: bool,

    /// Tự động dọn sạch các thư mục con rỗng còn sót lại sau khi Cách ly / Xóa file trùng
    #[arg(long)]
    pub clean_empty_dirs: bool,

    /// Tắt Hash Cache (bắt buộc đọc tươi 100% từ ổ đĩa)
    #[arg(long)]
    pub no_cache: bool,

    /// Xóa sạch Hash Cache cũ trước khi quét
    #[arg(long)]
    pub clear_cache: bool,

    /// Tùy chỉnh đường dẫn file lưu Hash Cache
    #[arg(long, value_name = "FILE")]
    pub cache_file: Option<PathBuf>,

    /// Chế độ duyệt tương tác từng nhóm trên terminal (cho chế độ exact duplicate)
    #[arg(short = 'i', long)]
    pub interactive: bool,

    /// Bỏ qua bước hỏi xác nhận [y/N]
    #[arg(short = 'y', long, conflicts_with = "interactive")]
    pub yes: bool,

    /// Quy tắc chọn bản gốc giữ lại
    #[arg(long, value_enum, default_value_t = KeepStrategy::Shortest)]
    pub keep: KeepStrategy,

    /// Ưu tiên giữ lại file nằm trong thư mục này (có thể truyền nhiều lần)
    #[arg(long, value_name = "DIR")]
    pub prefer_keep: Vec<PathBuf>,

    /// Dung lượng tối thiểu (hỗ trợ B, KB, MB, GB - mặc định 1B để bỏ qua file rỗng)
    #[arg(long, default_value = "1B", value_parser = parse_human_size)]
    pub min_size: u64,

    /// Dung lượng tối đa (vd: 500MB, 2GB)
    #[arg(long, value_parser = parse_human_size)]
    pub max_size: Option<u64>,

    /// Bộ lọc nhanh theo loại file (vd: --only images, --only videos, --only images,videos)
    #[arg(long, value_enum, value_delimiter = ',')]
    pub only: Vec<FileCategory>,

    /// Chỉ quét các đuôi file tự chọn (vd: --ext jpg,heic,mp4,mov)
    #[arg(long, value_delimiter = ',')]
    pub ext: Option<Vec<String>>,

    /// Tên các thư mục muốn bỏ qua (vd: --exclude .git,node_modules,Backup)
    #[arg(long, value_delimiter = ',')]
    pub exclude: Vec<String>,

    /// Xuất kết quả ra file báo cáo (.csv mở bằng Excel hoặc .json)
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,

    /// In toàn bộ danh sách nhóm trùng ra màn hình (mặc định rút gọn 15 nhóm lớn nhất nếu > 25 nhóm)
    #[arg(long)]
    pub show_all: bool,
}

impl Cli {
    pub fn effective_io_threads(&self) -> usize {
        if self.hdd {
            1
        } else {
            self.io_threads.map(|n| n as usize).unwrap_or(2)
        }
    }

    pub fn action_mode(&self) -> ActionMode {
        if self.trash {
            ActionMode::Trash
        } else if let Some(ref dir) = self.move_to {
            ActionMode::MoveTo(dir.clone())
        } else if self.delete {
            ActionMode::Delete
        } else {
            ActionMode::DryRun
        }
    }

    pub fn build_ext_filter(&self) -> Option<HashSet<String>> {
        if self.only.is_empty() && self.ext.is_none() {
            return None;
        }

        let mut set = HashSet::new();
        for cat in &self.only {
            for &e in cat.extensions() {
                set.insert(e.to_string());
            }
        }
        if let Some(ref exts) = self.ext {
            for e in exts {
                let clean = e.trim().trim_start_matches('.').to_ascii_lowercase();
                if !clean.is_empty() {
                    set.insert(clean);
                }
            }
        }

        if set.is_empty() {
            None
        } else {
            Some(set)
        }
    }

    pub fn build_excluded_dirs(&self) -> HashSet<String> {
        let mut set = HashSet::new();
        set.insert("$recycle.bin".to_string());
        set.insert("system volume information".to_string());

        for name in &self.exclude {
            let clean = name.trim().to_ascii_lowercase();
            if !clean.is_empty() {
                set.insert(clean);
            }
        }
        set
    }
}

pub fn resolve_input_paths(raw_paths: &[PathBuf]) -> Vec<PathBuf> {
    if raw_paths.len() > 1 && raw_paths.iter().all(|p| !p.exists()) {
        let joined = raw_paths
            .iter()
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        let candidate = PathBuf::from(&joined);
        if candidate.exists() {
            eprintln!(
                "{} Phát hiện đường dẫn có khoảng trắng chưa bọc ngoặc kép -> Tự động quét: {}",
                style("[INFO]").cyan().bold(),
                style(candidate.display()).yellow()
            );
            eprintln!(
                "       Gợi ý lần sau nên bọc ngoặc kép: \"{}\"\n",
                candidate.display()
            );
            return vec![candidate];
        }
    }
    raw_paths.to_vec()
}

pub fn parse_human_size(input: &str) -> Result<u64, String> {
    let s = input.trim().to_ascii_uppercase();
    if s.is_empty() {
        return Err("Kích thước không được rỗng".to_string());
    }

    let split_idx = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num_str, unit_str) = s.split_at(split_idx);
    let num_str = num_str.trim();
    let unit_str = unit_str.trim();

    if num_str.is_empty() {
        return Err(format!("Kích thước không hợp lệ: '{}'", input));
    }

    let value: f64 = num_str
        .parse()
        .map_err(|_| format!("Không đọc được giá trị số trong '{}'", input))?;

    if !value.is_finite() || value < 0.0 {
        return Err(format!("Kích thước phải >= 0: '{}'", input));
    }

    let multiplier: f64 = match unit_str {
        "" | "B" => 1.0,
        "K" | "KB" | "KIB" => 1024.0,
        "M" | "MB" | "MIB" => 1024.0 * 1024.0,
        "G" | "GB" | "GIB" => 1024.0 * 1024.0 * 1024.0,
        "T" | "TB" | "TIB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => {
            return Err(format!(
                "Đơn vị không hỗ trợ '{}' (dùng: B, KB, MB, GB, TB)",
                unit_str
            ))
        }
    };

    let bytes = value * multiplier;
    if bytes > u64::MAX as f64 {
        return Err(format!("Kích thước vượt giới hạn: '{}'", input));
    }
    Ok(bytes.round() as u64)
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit_idx = 0;
    while size >= 1024.0 && unit_idx < UNITS.len() - 1 {
        size /= 1024.0;
        unit_idx += 1;
    }
    if unit_idx == 0 {
        format!("{} {}", bytes, UNITS[0])
    } else {
        format!("{:.2} {}", size, UNITS[unit_idx])
    }
}
