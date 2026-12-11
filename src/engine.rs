use crate::cache::{path_key, system_time_to_parts, HashCache};
use crate::cli::{Cli, KeepStrategy};
use console::style;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use same_file::Handle;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use walkdir::WalkDir;

const PARTIAL_CHUNK_SIZE: usize = 4096;
const FULL_BUF_SIZE: usize = 1024 * 1024; // 1MB buffer

struct PartialHashed {
    path: PathBuf,
    size: u64,
    mtime: Option<(i64, u32)>,
    hash: blake3::Hash,
    is_full: bool,
}

pub struct DuplicateGroup {
    pub size: u64,
    pub hash: blake3::Hash,
    pub keeper: PathBuf,
    pub keeper_mtime: Option<SystemTime>,
    pub duplicates: Vec<PathBuf>,
    pub dup_mtimes: Vec<Option<SystemTime>>,
}

pub struct ScanResult {
    pub total_scanned: u64,
    pub groups: Vec<DuplicateGroup>,
}

pub fn scan_and_verify(cli: &Cli, roots: &[PathBuf], cache: &mut HashCache) -> ScanResult {
    let ext_filter = cli.build_ext_filter();
    let excluded_names = cli.build_excluded_dirs();
    let io_threads = cli.effective_io_threads();

    if cli.hdd {
        eprintln!(
            "{} Chế độ --hdd: Đọc tuần tự 1 luồng + buffer 1MB",
            style("[INFO]").cyan().bold()
        );
    }
    if cache.is_enabled() && cache.len() > 0 {
        eprintln!(
            "{} Đã nạp Hash Cache ({} mục đã lưu)",
            style("[CACHE]").cyan().bold(),
            cache.len()
        );
    }

    let io_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(io_threads)
        .build()
        .expect("Không thể khởi tạo thread pool đọc đĩa");

    let quarantine_canon: Option<PathBuf> = cli
        .move_to
        .as_ref()
        .and_then(|dir| fs::canonicalize(dir).ok());

    let mut preferred_canons = Vec::new();
    for pref in &cli.prefer_keep {
        match fs::canonicalize(pref) {
            Ok(canon) => preferred_canons.push(canon),
            Err(_) => {
                eprintln!(
                    "{} Thư mục --prefer-keep không tồn tại: {:?}",
                    style("[WARN]").yellow(),
                    pref
                );
            }
        }
    }

    // =========================================================================
    // TẦNG 1: Duyệt cây thư mục và gom nhóm theo dung lượng
    // =========================================================================
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(
        ProgressStyle::with_template("{spinner:.cyan} {msg}")
            .unwrap()
            .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]),
    );
    spinner.enable_steady_tick(Duration::from_millis(80));
    spinner.set_message("[1/4] Đang quét file...");

    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut size_groups: HashMap<u64, Vec<(PathBuf, Option<(i64, u32)>)>> = HashMap::new();
    let mut total_scanned: u64 = 0;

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

        for entry in walker {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    spinner.println(format!(
                        "{} Không thể truy cập: {}",
                        style("[WARN]").yellow(),
                        e
                    ));
                    continue;
                }
            };

            if !entry.file_type().is_file() {
                continue;
            }

            let path = entry.path();

            if let Some(ref exts) = ext_filter {
                let matched = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| exts.contains(&e.to_ascii_lowercase()))
                    .unwrap_or(false);
                if !matched {
                    continue;
                }
            }

            let metadata = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    spinner.println(format!(
                        "{} Không đọc được metadata {:?}: {}",
                        style("[WARN]").yellow(),
                        path,
                        e
                    ));
                    continue;
                }
            };

            let size = metadata.len();
            if size < cli.min_size {
                continue;
            }
            if let Some(max) = cli.max_size {
                if size > max {
                    continue;
                }
            }

            let owned_path = path.to_path_buf();
            if !seen_paths.insert(owned_path.clone()) {
                continue;
            }

            let mtime = system_time_to_parts(metadata.modified().ok());
            total_scanned += 1;
            if total_scanned % 500 == 0 {
                spinner.set_message(format!("[1/4] Đang quét... ({} file)", total_scanned));
            }
            size_groups
                .entry(size)
                .or_default()
                .push((owned_path, mtime));
        }
    }

    drop(seen_paths);
    size_groups.retain(|_, paths| paths.len() > 1);
    spinner.finish_and_clear();
    eprintln!(
        "{} [1/4] Đã quét {} file -> {} nhóm cùng dung lượng",
        style("✔").green().bold(),
        total_scanned,
        size_groups.len()
    );

    if size_groups.is_empty() {
        return ScanResult {
            total_scanned,
            groups: Vec::new(),
        };
    }

    // =========================================================================
    // TẦNG 2: Partial Hash (tận dụng Cache trước, chỉ đọc file mới/thay đổi)
    // =========================================================================
    let mut partial_results: Vec<PartialHashed> = Vec::new();
    let mut uncached_partial: Vec<(u64, PathBuf, Option<(i64, u32)>)> = Vec::new();

    for (size, items) in size_groups {
        for (path, mtime) in items {
            let key = path_key(&path);
            if let Some(entry) = cache.get_matching(&key, size, mtime) {
                if let Some((ph, is_full)) = entry.partial_hash {
                    partial_results.push(PartialHashed {
                        path,
                        size,
                        mtime,
                        hash: blake3::Hash::from(ph),
                        is_full,
                    });
                    continue;
                }
            }
            uncached_partial.push((size, path, mtime));
        }
    }

    let partial_cache_hits = partial_results.len();
    uncached_partial.sort_by(|a, b| a.1.cmp(&b.1));

    if !uncached_partial.is_empty() {
        let pb = make_bar(uncached_partial.len() as u64, "[2/4] Partial Hash");

        let newly_hashed: Vec<PartialHashed> = io_pool.install(|| {
            uncached_partial
                .into_par_iter()
                .filter_map(|(size, path, mtime)| {
                    let res = match compute_partial_hash(&path, size) {
                        Ok((hash, is_full)) => Some(PartialHashed {
                            path,
                            size,
                            mtime,
                            hash,
                            is_full,
                        }),
                        Err(e) => {
                            pb.println(format!(
                                "{} Bỏ qua {:?} (partial hash): {}",
                                style("[WARN]").yellow(),
                                path,
                                e
                            ));
                            None
                        }
                    };
                    pb.inc(1);
                    res
                })
                .collect()
        });

        pb.finish_and_clear();

        for item in &newly_hashed {
            cache.upsert_partial(
                path_key(&item.path),
                item.size,
                item.mtime,
                *item.hash.as_bytes(),
                item.is_full,
            );
        }
        partial_results.extend(newly_hashed);
    }

    let mut partial_groups: HashMap<(u64, blake3::Hash), Vec<PartialHashed>> = HashMap::new();
    for item in partial_results {
        partial_groups
            .entry((item.size, item.hash))
            .or_default()
            .push(item);
    }

    let mut full_candidates: Vec<PartialHashed> = Vec::new();
    for group in partial_groups.into_values() {
        if group.len() < 2 {
            continue;
        }
        let mut seen_handles = HashSet::with_capacity(group.len());
        let mut unique_group = Vec::with_capacity(group.len());
        for item in group {
            match Handle::from_path(&item.path) {
                Ok(handle) => {
                    if seen_handles.insert(handle) {
                        unique_group.push(item);
                    }
                }
                Err(e) => {
                    eprintln!(
                        "{} Bỏ qua {:?} (handle): {}",
                        style("[WARN]").yellow(),
                        item.path,
                        e
                    );
                }
            }
        }
        if unique_group.len() > 1 {
            full_candidates.extend(unique_group);
        }
    }

    full_candidates.sort_by(|a, b| a.path.cmp(&b.path));

    if partial_cache_hits > 0 {
        eprintln!(
            "{} [2/4] Partial Hash xong (từ cache: {}) -> còn {} file nghi trùng",
            style("✔").green().bold(),
            partial_cache_hits,
            full_candidates.len()
        );
    } else {
        eprintln!(
            "{} [2/4] Partial Hash xong -> còn {} file nghi trùng",
            style("✔").green().bold(),
            full_candidates.len()
        );
    }

    if full_candidates.is_empty() {
        let _ = cache.save();
        return ScanResult {
            total_scanned,
            groups: Vec::new(),
        };
    }

    // =========================================================================
    // TẦNG 3: Full Hash (tận dụng Cache, chỉ đọc các file chưa có trong cache!)
    // =========================================================================
    let mut full_results: Vec<(u64, blake3::Hash, PathBuf)> = Vec::new();
    let mut uncached_full: Vec<PartialHashed> = Vec::new();
    let mut full_cache_hits: usize = 0;

    for item in full_candidates {
        if item.is_full {
            full_results.push((item.size, item.hash, item.path));
            continue;
        }
        let key = path_key(&item.path);
        if let Some(entry) = cache.get_matching(&key, item.size, item.mtime) {
            if let Some(fh) = entry.full_hash {
                full_cache_hits += 1;
                full_results.push((item.size, blake3::Hash::from(fh), item.path));
                continue;
            }
        }
        uncached_full.push(item);
    }

    if !uncached_full.is_empty() {
        let total_hash_bytes: u64 = uncached_full.iter().map(|i| i.size).sum();
        let pb = make_bytes_bar(total_hash_bytes, "[3/4] Full Hash   ");

        let newly_full: Vec<(u64, blake3::Hash, PathBuf, Option<(i64, u32)>)> =
            io_pool.install(|| {
                uncached_full
                    .into_par_iter()
                    .filter_map(
                        |item| match compute_full_hash(&item.path, item.size, Some(&pb)) {
                            Ok(full_hash) => Some((item.size, full_hash, item.path, item.mtime)),
                            Err(e) => {
                                pb.println(format!(
                                    "{} Bỏ qua {:?} (full hash): {}",
                                    style("[WARN]").yellow(),
                                    item.path,
                                    e
                                ));
                                None
                            }
                        },
                    )
                    .collect()
            });

        pb.finish_and_clear();

        for (size, hash, path, mtime) in newly_full {
            cache.upsert_full(path_key(&path), size, mtime, *hash.as_bytes());
            full_results.push((size, hash, path));
        }
    }

    // Lưu cache ngay sau bước Full Hash
    let _ = cache.save();

    let mut full_hash_groups: HashMap<(u64, blake3::Hash), Vec<PathBuf>> = HashMap::new();
    for (size, hash, path) in full_results {
        full_hash_groups.entry((size, hash)).or_default().push(path);
    }
    full_hash_groups.retain(|_, paths| paths.len() > 1);

    if full_cache_hits > 0 {
        eprintln!(
            "{} [3/4] Full Hash xong (từ cache: {}) -> phát hiện {} nhóm trùng hash",
            style("✔").green().bold(),
            full_cache_hits,
            full_hash_groups.len()
        );
    } else {
        eprintln!(
            "{} [3/4] Full Hash xong -> phát hiện {} nhóm trùng hash",
            style("✔").green().bold(),
            full_hash_groups.len()
        );
    }

    if full_hash_groups.is_empty() {
        return ScanResult {
            total_scanned,
            groups: Vec::new(),
        };
    }

    // =========================================================================
    // TẦNG 4: Xác minh Byte-by-Byte (Luôn chạy trực tiếp từ đĩa -> Không bao giờ nhầm!)
    // =========================================================================
    let mut ordered_groups: Vec<((u64, blake3::Hash), Vec<PathBuf>)> = full_hash_groups
        .into_iter()
        .map(|(k, paths)| (k, sort_paths(paths, cli.keep, &preferred_canons)))
        .collect();
    ordered_groups.sort_by(|a, b| a.1.first().cmp(&b.1.first()));

    let total_verify_bytes: u64 = ordered_groups
        .iter()
        .map(|((size, _), paths)| {
            size.saturating_mul(2)
                .saturating_mul(paths.len().saturating_sub(1) as u64)
        })
        .sum();
    let pb = make_bytes_bar(total_verify_bytes, "[4/4] Byte Verify ");

    let mut verified_groups: Vec<DuplicateGroup> = io_pool.install(|| {
        ordered_groups
            .into_par_iter()
            .filter_map(|((size, hash), sorted)| {
                let mut iter = sorted.into_iter();
                let keeper = iter.next()?;
                let mut verified_dups = Vec::new();
                let mut verified_dup_mtimes = Vec::new();

                for candidate in iter {
                    match verify_byte_identical_with_progress(&keeper, &candidate, size, Some(&pb))
                    {
                        Ok(true) => {
                            let mtime = fs::metadata(&candidate)
                                .ok()
                                .and_then(|m| m.modified().ok());
                            verified_dups.push(candidate);
                            verified_dup_mtimes.push(mtime);
                        }
                        Ok(false) => {
                            pb.println(format!(
                                "{} Bỏ qua {:?} vì KHÔNG khớp 100% byte với {:?}",
                                style("[SAFE-SKIP]").yellow().bold(),
                                candidate,
                                keeper
                            ));
                        }
                        Err(e) => {
                            pb.println(format!(
                                "{} Lỗi khi xác minh {:?}: {}",
                                style("[WARN]").yellow(),
                                candidate,
                                e
                            ));
                        }
                    }
                }

                if verified_dups.is_empty() {
                    None
                } else {
                    let keeper_mtime = fs::metadata(&keeper).ok().and_then(|m| m.modified().ok());
                    Some(DuplicateGroup {
                        size,
                        hash,
                        keeper,
                        keeper_mtime,
                        duplicates: verified_dups,
                        dup_mtimes: verified_dup_mtimes,
                    })
                }
            })
            .collect()
    });

    pb.finish_and_clear();
    eprintln!(
        "{} [4/4] Xác minh Byte-by-Byte hoàn tất -> {} nhóm trùng 100%",
        style("✔").green().bold(),
        verified_groups.len()
    );

    verified_groups.sort_by(|a, b| {
        let waste_a = a.size.saturating_mul(a.duplicates.len() as u64);
        let waste_b = b.size.saturating_mul(b.duplicates.len() as u64);
        waste_b.cmp(&waste_a).then_with(|| a.keeper.cmp(&b.keeper))
    });

    ScanResult {
        total_scanned,
        groups: verified_groups,
    }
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

fn make_bytes_bar(total_bytes: u64, prefix: &str) -> ProgressBar {
    let pb = ProgressBar::new(total_bytes);
    pb.set_style(
        ProgressStyle::with_template(
            "{prefix:.bold.cyan} [{bar:26.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, ETA {eta})",
        )
        .unwrap()
        .progress_chars("=>-"),
    );
    pb.set_prefix(prefix.to_string());
    pb
}

fn read_full_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn compute_partial_hash(path: &Path, expected_size: u64) -> io::Result<(blake3::Hash, bool)> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() != expected_size {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            "File thay đổi dung lượng trong lúc quét",
        ));
    }

    let mut hasher = blake3::Hasher::new();

    if expected_size <= (PARTIAL_CHUNK_SIZE * 2) as u64 {
        let mut buf = vec![0u8; expected_size as usize];
        let n = read_full_or_eof(&mut file, &mut buf)?;
        if n as u64 != expected_size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "File bị cắt ngắn trong lúc đọc",
            ));
        }
        let mut extra = [0u8; 1];
        if file.read(&mut extra)? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "File tăng dung lượng trong lúc đọc",
            ));
        }
        hasher.update(&buf);
        Ok((hasher.finalize(), true))
    } else {
        let mut buf = [0u8; PARTIAL_CHUNK_SIZE];

        let n1 = read_full_or_eof(&mut file, &mut buf)?;
        if n1 != PARTIAL_CHUNK_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Không đọc đủ 4KB đầu",
            ));
        }
        hasher.update(&buf);

        file.seek(SeekFrom::Start(expected_size - PARTIAL_CHUNK_SIZE as u64))?;
        let n2 = read_full_or_eof(&mut file, &mut buf)?;
        if n2 != PARTIAL_CHUNK_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Không đọc đủ 4KB cuối",
            ));
        }
        hasher.update(&buf);

        Ok((hasher.finalize(), false))
    }
}

fn compute_full_hash(
    path: &Path,
    expected_size: u64,
    pb: Option<&ProgressBar>,
) -> io::Result<blake3::Hash> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() != expected_size {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            "File thay đổi dung lượng trong lúc quét",
        ));
    }

    let buf_len = (expected_size.min(FULL_BUF_SIZE as u64) as usize).max(1);
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; buf_len];
    let mut total_read: u64 = 0;

    loop {
        let n = read_full_or_eof(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total_read += n as u64;
        if let Some(p) = pb {
            p.inc(n as u64);
        }
        if total_read > expected_size {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "File tăng dung lượng trong lúc đọc",
            ));
        }
    }

    if total_read != expected_size {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "File thay đổi dung lượng trong lúc đọc",
        ));
    }

    Ok(hasher.finalize())
}

pub fn verify_byte_identical(a: &Path, b: &Path, expected_size: u64) -> io::Result<bool> {
    verify_byte_identical_with_progress(a, b, expected_size, None)
}

fn verify_byte_identical_with_progress(
    a: &Path,
    b: &Path,
    expected_size: u64,
    pb: Option<&ProgressBar>,
) -> io::Result<bool> {
    if same_file::is_same_file(a, b)? {
        return Ok(false);
    }

    let mut fa = File::open(a)?;
    let mut fb = File::open(b)?;

    let len_a = fa.metadata()?.len();
    let len_b = fb.metadata()?.len();
    if len_a != len_b || len_a != expected_size {
        return Ok(false);
    }

    let buf_len = (expected_size.min(FULL_BUF_SIZE as u64) as usize).max(1);
    let mut buf_a = vec![0u8; buf_len];
    let mut buf_b = vec![0u8; buf_len];
    let mut total_compared: u64 = 0;

    loop {
        let na = read_full_or_eof(&mut fa, &mut buf_a)?;
        let nb = read_full_or_eof(&mut fb, &mut buf_b)?;

        if na != nb {
            return Ok(false);
        }
        if na == 0 {
            break;
        }
        if buf_a[..na] != buf_b[..nb] {
            return Ok(false);
        }
        total_compared += na as u64;
        if let Some(p) = pb {
            p.inc((na as u64).saturating_mul(2));
        }
    }

    Ok(total_compared == expected_size)
}

fn sort_paths(
    paths: Vec<PathBuf>,
    strategy: KeepStrategy,
    preferred_canons: &[PathBuf],
) -> Vec<PathBuf> {
    let mut items: Vec<(PathBuf, usize, Option<SystemTime>)> = paths
        .into_iter()
        .map(|p| {
            let pref_rank = if preferred_canons.is_empty() {
                usize::MAX
            } else {
                fs::canonicalize(&p)
                    .ok()
                    .and_then(|canon| {
                        preferred_canons
                            .iter()
                            .position(|pref| canon.starts_with(pref))
                    })
                    .unwrap_or(usize::MAX)
            };
            let mtime = fs::metadata(&p).ok().and_then(|m| m.modified().ok());
            (p, pref_rank, mtime)
        })
        .collect();

    items.sort_by(|(pa, rank_a, ta), (pb, rank_b, tb)| {
        rank_a
            .cmp(rank_b)
            .then_with(|| match strategy {
                KeepStrategy::Shortest => (pa.components().count(), pa.as_os_str().len())
                    .cmp(&(pb.components().count(), pb.as_os_str().len())),
                KeepStrategy::Oldest => match (ta, tb) {
                    (Some(a), Some(b)) => a.cmp(b),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                },
                KeepStrategy::Newest => match (ta, tb) {
                    (Some(a), Some(b)) => b.cmp(a),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                },
            })
            .then_with(|| pa.cmp(pb))
    });

    items.into_iter().map(|(p, _, _)| p).collect()
}
