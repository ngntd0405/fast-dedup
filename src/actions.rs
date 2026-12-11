use crate::cli::{format_bytes, ActionMode};
use crate::engine::{verify_byte_identical, DuplicateGroup};
use console::style;
use indicatif::{ProgressBar, ProgressStyle};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use walkdir::WalkDir;

const PREVIEW_LIMIT: usize = 15;

pub fn print_groups(groups: &[DuplicateGroup], show_all: bool) {
    println!(
        "\n{}\n",
        style("================ KẾT QUẢ FILE TRÙNG LẶP (XÁC MINH 100%) ================")
            .cyan()
            .bold()
    );

    let limit = if show_all || groups.len() <= 25 {
        groups.len()
    } else {
        PREVIEW_LIMIT
    };

    for (idx, group) in groups.iter().take(limit).enumerate() {
        let short_hash = &group.hash.to_hex()[..12];
        println!(
            "{} | Kích thước: {} | BLAKE3: {}...",
            style(format!("Nhóm #{}", idx + 1)).bold(),
            style(format_bytes(group.size)).yellow(),
            style(short_hash).dim()
        );
        println!(
            "  {} {}",
            style("[GIỮ]").green().bold(),
            group.keeper.display()
        );
        for dup in &group.duplicates {
            println!("  {} {}", style("[XÓA]").red().bold(), dup.display());
        }
        println!();
    }

    if limit < groups.len() {
        println!(
            "{}",
            style(format!(
                "... và còn {} nhóm nhỏ hơn đã được ẩn bớt cho gọn màn hình.\n    (Chọn [4] để xuất Excel .csv xem đầy đủ, hoặc [6] để in hết ra màn hình)\n",
                groups.len() - limit
            ))
            .dim()
        );
    }
}

pub fn export_report(path: &Path, groups: &[DuplicateGroup]) -> io::Result<()> {
    let is_json = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("json"))
        .unwrap_or(false);

    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);

    if is_json {
        writeln!(writer, "[")?;
        for (idx, g) in groups.iter().enumerate() {
            let comma = if idx + 1 < groups.len() { "," } else { "" };
            writeln!(writer, "  {{")?;
            writeln!(writer, "    \"group\": {},", idx + 1)?;
            writeln!(writer, "    \"size_bytes\": {},", g.size)?;
            writeln!(
                writer,
                "    \"size_human\": \"{}\",",
                json_escape(&format_bytes(g.size))
            )?;
            writeln!(writer, "    \"blake3\": \"{}\",", g.hash.to_hex())?;
            writeln!(
                writer,
                "    \"keeper\": \"{}\",",
                json_escape(&g.keeper.display().to_string())
            )?;
            writeln!(writer, "    \"duplicates\": [")?;
            for (d_idx, dup) in g.duplicates.iter().enumerate() {
                let d_comma = if d_idx + 1 < g.duplicates.len() {
                    ","
                } else {
                    ""
                };
                writeln!(
                    writer,
                    "      \"{}\"{}",
                    json_escape(&dup.display().to_string()),
                    d_comma
                )?;
            }
            writeln!(writer, "    ]")?;
            writeln!(writer, "  }}{}", comma)?;
        }
        writeln!(writer, "]")?;
    } else {
        writer.write_all(&[0xEF, 0xBB, 0xBF])?;
        writeln!(writer, "Group,SizeBytes,SizeHuman,BLAKE3,Status,Path")?;

        for (idx, g) in groups.iter().enumerate() {
            let hash_hex = g.hash.to_hex();
            let size_human = format_bytes(g.size);

            writeln!(
                writer,
                "{},{},{},{},KEEP,{}",
                idx + 1,
                g.size,
                csv_escape(&size_human),
                hash_hex,
                csv_escape(&g.keeper.display().to_string())
            )?;

            for dup in &g.duplicates {
                writeln!(
                    writer,
                    "{},{},{},{},DUPLICATE,{}",
                    idx + 1,
                    g.size,
                    csv_escape(&size_human),
                    hash_hex,
                    csv_escape(&dup.display().to_string())
                )?;
            }
        }
    }

    writer.flush()?;
    Ok(())
}

pub fn execute_actions(
    groups: &[DuplicateGroup],
    mode: &ActionMode,
    roots: &[PathBuf],
    excluded_dirs: &HashSet<String>,
    auto_clean_empty: bool,
    interactive: bool,
    auto_yes: bool,
    total_dup_files: usize,
    total_wasted_bytes: u64,
) {
    if *mode == ActionMode::DryRun {
        if !io::stdin().is_terminal() {
            println!(
                "\n{}",
                style("[CHẾ ĐỘ XEM THỬ - CHƯA CÓ FILE NÀO BỊ ĐỤNG CHẠM]")
                    .yellow()
                    .bold()
            );
            return;
        }
        run_post_scan_menu(
            groups,
            roots,
            excluded_dirs,
            auto_clean_empty,
            total_dup_files,
            total_wasted_bytes,
        );
        return;
    }

    if let ActionMode::MoveTo(ref dir) = mode {
        if let Err(e) = fs::create_dir_all(dir) {
            eprintln!(
                "{} Không thể tạo thư mục cách ly {:?}: {}",
                style("[ERROR]").red().bold(),
                dir,
                e
            );
            return;
        }
    }

    let removed = if interactive {
        run_interactive(groups, mode)
    } else {
        run_batch(groups, mode, auto_yes, total_dup_files, total_wasted_bytes)
    };

    if removed > 0 {
        let q_dir = match mode {
            ActionMode::MoveTo(ref d) => Some(d.as_path()),
            _ => None,
        };
        maybe_clean_empty_dirs(roots, excluded_dirs, q_dir, auto_clean_empty, auto_yes);
    }
}

fn run_post_scan_menu(
    groups: &[DuplicateGroup],
    roots: &[PathBuf],
    excluded_dirs: &HashSet<String>,
    auto_clean_empty: bool,
    total_dup_files: usize,
    total_wasted_bytes: u64,
) {
    let default_quarantine = suggest_quarantine_dir(roots);

    loop {
        println!(
            "\n{}",
            style(format!(
                "Bạn muốn xử lý ngay {} file thừa ({}) không? (Không cần quét lại!)",
                total_dup_files,
                format_bytes(total_wasted_bytes)
            ))
            .cyan()
            .bold()
        );
        println!(
            "  {} Cách ly vào thư mục riêng (gợi ý: {}) {}",
            style("[1]").green().bold(),
            style(default_quarantine.display()).yellow(),
            style("- KHUYÊN DÙNG").green()
        );
        println!(
            "  {} Đưa toàn bộ vào Thùng rác (Recycle Bin / Trash)",
            style("[2]").cyan().bold()
        );
        println!(
            "  {} Duyệt tương tác từng nhóm (tự chọn file giữ lại bằng tay)",
            style("[3]").blue().bold()
        );
        println!(
            "  {} Xuất báo cáo Excel (.csv) hoặc JSON (.json) để soi trước",
            style("[4]").magenta().bold()
        );
        println!(
            "  {} Xóa VĨNH VIỄN toàn bộ file trùng (không thể khôi phục)",
            style("[5]").red().bold()
        );
        println!(
            "  {} In toàn bộ {} nhóm ra màn hình",
            style("[6]").dim().bold(),
            groups.len()
        );
        println!(
            "  {} Không làm gì cả, thoát an toàn",
            style("[0 / Enter]").dim()
        );

        let choice = read_line_trimmed("\nChọn thao tác [0-6]: ");
        match choice.as_str() {
            "" | "0" | "q" => {
                println!("Đã thoát an toàn. Không có file nào bị thay đổi.");
                return;
            }
            "1" => {
                let prompt = format!(
                    "Nhập thư mục cách ly (nhấn Enter dùng mặc định '{}'): ",
                    default_quarantine.display()
                );
                let input = read_line_trimmed(&prompt);
                let clean = input.trim_matches('"').trim_matches('\'').trim();
                let target_dir = if clean.is_empty() {
                    default_quarantine.clone()
                } else {
                    PathBuf::from(clean)
                };

                if let Err(e) = fs::create_dir_all(&target_dir) {
                    eprintln!(
                        "{} Không thể tạo thư mục {:?}: {}",
                        style("[ERROR]").red().bold(),
                        target_dir,
                        e
                    );
                    continue;
                }

                let mode = ActionMode::MoveTo(target_dir.clone());
                let removed = run_batch(groups, &mode, false, total_dup_files, total_wasted_bytes);
                if removed > 0 {
                    maybe_clean_empty_dirs(
                        roots,
                        excluded_dirs,
                        Some(&target_dir),
                        auto_clean_empty,
                        false,
                    );
                }
                return;
            }
            "2" => {
                let removed = run_batch(
                    groups,
                    &ActionMode::Trash,
                    false,
                    total_dup_files,
                    total_wasted_bytes,
                );
                if removed > 0 {
                    maybe_clean_empty_dirs(roots, excluded_dirs, None, auto_clean_empty, false);
                }
                return;
            }
            "3" => {
                println!("\nTrong chế độ duyệt từng nhóm, khi bạn loại 1 file sẽ làm gì?");
                println!(
                    "  {} Cách ly vào thư mục riêng (mặc định: {})",
                    style("[1]").green().bold(),
                    default_quarantine.display()
                );
                println!("  {} Đưa vào Thùng rác", style("[2]").cyan().bold());
                println!("  {} Xóa vĩnh viễn", style("[3]").red().bold());
                println!("  {} Quay lại menu trước", style("[0]").dim());

                let sub = read_line_trimmed("Chọn [0-3]: ");
                let chosen_mode = match sub.as_str() {
                    "1" => {
                        let prompt = format!(
                            "Thư mục cách ly (Enter dùng '{}'): ",
                            default_quarantine.display()
                        );
                        let input = read_line_trimmed(&prompt);
                        let clean = input.trim_matches('"').trim_matches('\'').trim();
                        let dir = if clean.is_empty() {
                            default_quarantine.clone()
                        } else {
                            PathBuf::from(clean)
                        };
                        if let Err(e) = fs::create_dir_all(&dir) {
                            eprintln!(
                                "{} Lỗi tạo thư mục {:?}: {}",
                                style("[ERROR]").red(),
                                dir,
                                e
                            );
                            continue;
                        }
                        ActionMode::MoveTo(dir)
                    }
                    "2" => ActionMode::Trash,
                    "3" => ActionMode::Delete,
                    _ => continue,
                };

                let removed = run_interactive(groups, &chosen_mode);
                if removed > 0 {
                    let q_dir = match chosen_mode {
                        ActionMode::MoveTo(ref d) => Some(d.as_path()),
                        _ => None,
                    };
                    maybe_clean_empty_dirs(roots, excluded_dirs, q_dir, auto_clean_empty, false);
                }
                return;
            }
            "4" => {
                let input = read_line_trimmed(
                    "Nhập tên file báo cáo (Enter dùng mặc định 'ketqua.csv', hoặc gõ 'ketqua.json'): ",
                );
                let clean = input.trim_matches('"').trim_matches('\'').trim();
                let report_path = if clean.is_empty() {
                    PathBuf::from("ketqua.csv")
                } else {
                    PathBuf::from(clean)
                };

                match export_report(&report_path, groups) {
                    Ok(()) => println!(
                        "{} Đã xuất báo cáo ra: {} (bạn mở xem xong rồi quay lại đây chọn xử lý tiếp nhé!)",
                        style("✔").green().bold(),
                        style(report_path.display()).yellow()
                    ),
                    Err(e) => eprintln!(
                        "{} Lỗi xuất báo cáo {:?}: {}",
                        style("[ERROR]").red().bold(),
                        report_path,
                        e
                    ),
                }
            }
            "5" => {
                println!(
                    "\n{} Thao tác này sẽ XÓA VĨNH VIỄN {} file ({}) và KHÔNG THỂ KHÔI PHỤC!",
                    style("[CẢNH BÁO]").red().bold(),
                    total_dup_files,
                    format_bytes(total_wasted_bytes)
                );
                let confirm =
                    read_line_trimmed("Gõ chính xác chữ 'XOA' để xác nhận (Enter để hủy): ");
                if confirm == "XOA" {
                    let removed = run_batch(
                        groups,
                        &ActionMode::Delete,
                        true,
                        total_dup_files,
                        total_wasted_bytes,
                    );
                    if removed > 0 {
                        maybe_clean_empty_dirs(roots, excluded_dirs, None, auto_clean_empty, false);
                    }
                    return;
                } else {
                    println!("Đã hủy lệnh xóa vĩnh viễn.");
                }
            }
            "6" => {
                print_groups(groups, true);
            }
            _ => {
                println!("Lựa chọn không hợp lệ, vui lòng nhập số từ 0 đến 6.");
            }
        }
    }
}

pub fn maybe_clean_empty_dirs(
    roots: &[PathBuf],
    excluded_dirs: &HashSet<String>,
    quarantine_dir: Option<&Path>,
    auto_clean: bool,
    auto_yes: bool,
) {
    if auto_clean {
        let cleaned = clean_empty_dirs(roots, excluded_dirs, quarantine_dir);
        if cleaned > 0 {
            println!(
                "{} Đã dọn sạch {} thư mục con bị bỏ trống.",
                style("✔").green().bold(),
                cleaned
            );
        }
        return;
    }

    if auto_yes || !io::stdin().is_terminal() {
        return;
    }

    let empty_count = count_empty_dirs(roots, excluded_dirs, quarantine_dir);
    if empty_count == 0 {
        return;
    }

    let prompt = format!(
        "\nPhát hiện {} thư mục con đang bị bỏ trống. Bạn có muốn dọn sạch luôn không?",
        style(empty_count).yellow().bold()
    );
    if matches!(confirm_action(&prompt), Ok(true)) {
        let cleaned = clean_empty_dirs(roots, excluded_dirs, quarantine_dir);
        println!(
            "{} Đã dọn sạch {} thư mục con rỗng.",
            style("✔").green().bold(),
            cleaned
        );
    }
}

fn count_empty_dirs(
    roots: &[PathBuf],
    excluded_names: &HashSet<String>,
    quarantine_dir: Option<&Path>,
) -> usize {
    let quarantine_canon = quarantine_dir.and_then(|d| fs::canonicalize(d).ok());
    let mut count = 0usize;

    for root in roots {
        if !root.is_dir() {
            continue;
        }
        for entry in WalkDir::new(root).follow_links(false).into_iter().flatten() {
            if entry.depth() == 0 || !entry.file_type().is_dir() {
                continue;
            }
            let path = entry.path();
            if is_dir_protected(root, path, excluded_names, quarantine_canon.as_deref()) {
                continue;
            }
            let is_empty = fs::read_dir(path)
                .map(|mut rd| rd.next().is_none())
                .unwrap_or(false);
            if is_empty {
                count += 1;
            }
        }
    }
    count
}

/// Dọn sạch các thư mục con rỗng theo thứ tự từ sâu nhất ra ngoài.
/// Tuyệt đối không xóa thư mục gốc (depth == 0), thư mục trong --exclude, hay thư mục cách ly.
pub fn clean_empty_dirs(
    roots: &[PathBuf],
    excluded_names: &HashSet<String>,
    quarantine_dir: Option<&Path>,
) -> usize {
    let quarantine_canon = quarantine_dir.and_then(|d| fs::canonicalize(d).ok());
    let mut removed_dirs = 0usize;

    for root in roots {
        if !root.is_dir() {
            continue;
        }
        for entry in WalkDir::new(root)
            .follow_links(false)
            .contents_first(true)
            .into_iter()
            .flatten()
        {
            if entry.depth() == 0 || !entry.file_type().is_dir() {
                continue;
            }
            let path = entry.path();
            if is_dir_protected(root, path, excluded_names, quarantine_canon.as_deref()) {
                continue;
            }

            let is_empty = fs::read_dir(path)
                .map(|mut rd| rd.next().is_none())
                .unwrap_or(false);

            if is_empty && fs::remove_dir(path).is_ok() {
                removed_dirs += 1;
            }
        }
    }

    removed_dirs
}

fn is_dir_protected(
    root: &Path,
    path: &Path,
    excluded_names: &HashSet<String>,
    quarantine_canon: Option<&Path>,
) -> bool {
    if let Ok(rel) = path.strip_prefix(root) {
        let in_excluded = rel.components().any(|c| {
            c.as_os_str()
                .to_str()
                .map(|s| excluded_names.contains(&s.to_ascii_lowercase()))
                .unwrap_or(false)
        });
        if in_excluded {
            return true;
        }
    }

    if let Some(q_canon) = quarantine_canon {
        if let Ok(p_canon) = fs::canonicalize(path) {
            if p_canon == q_canon || p_canon.starts_with(q_canon) {
                return true;
            }
        }
    }
    false
}

fn suggest_quarantine_dir(roots: &[PathBuf]) -> PathBuf {
    if let Some(first) = roots.first() {
        if let Ok(canon) = fs::canonicalize(first) {
            let s = canon.to_string_lossy();
            let clean = s.strip_prefix(r"\\?\").unwrap_or(&s);
            let clean_path = PathBuf::from(clean);

            #[cfg(windows)]
            {
                if let Some(drive_root) = clean_path.ancestors().last() {
                    if !drive_root.as_os_str().is_empty() {
                        return drive_root.join("_FastDedup_TrungLap");
                    }
                }
            }

            #[cfg(not(windows))]
            {
                if let Some(parent) = clean_path.parent() {
                    return parent.join("_FastDedup_TrungLap");
                }
            }
        }
    }
    PathBuf::from("_FastDedup_TrungLap")
}

fn read_line_trimmed(prompt: &str) -> String {
    print!("{}", prompt);
    let _ = io::stdout().flush();
    let mut input = String::new();
    let _ = io::stdin().read_line(&mut input);
    input.trim().to_string()
}

fn run_batch(
    groups: &[DuplicateGroup],
    mode: &ActionMode,
    auto_yes: bool,
    total_dup_files: usize,
    total_wasted_bytes: u64,
) -> usize {
    let action_label = mode_label(mode);

    if !auto_yes {
        let detail = match mode {
            ActionMode::MoveTo(ref dir) => format!("{} -> {}", action_label, dir.display()),
            _ => action_label.to_string(),
        };
        let prompt = format!(
            "\nBạn có chắc chắn muốn {} {} file thừa ({})?",
            style(detail).yellow().bold(),
            total_dup_files,
            format_bytes(total_wasted_bytes)
        );
        match confirm_action(&prompt) {
            Ok(true) => {}
            Ok(false) => {
                println!("Đã hủy thao tác. Không có file nào bị thay đổi.");
                return 0;
            }
            Err(e) => {
                eprintln!("[ERROR] Lỗi đọc xác nhận: {}. Đã hủy.", e);
                return 0;
            }
        }
    }

    let verbose = total_dup_files <= 30;
    let pb = if !verbose {
        let bar = ProgressBar::new(total_dup_files as u64);
        bar.set_style(
            ProgressStyle::with_template(
                "{prefix:.bold.green} [{bar:30.green/blue}] {pos}/{len} ({eta})",
            )
            .unwrap()
            .progress_chars("=>-"),
        );
        bar.set_prefix("Đang xử lý");
        Some(bar)
    } else {
        None
    };

    let mut removed_count = 0usize;
    let mut reclaimed_bytes = 0u64;
    let mut failed_count = 0usize;

    for group in groups {
        let dup_pairs: Vec<(&PathBuf, Option<SystemTime>)> = group
            .duplicates
            .iter()
            .enumerate()
            .map(|(i, p)| (p, group.dup_mtimes.get(i).copied().flatten()))
            .collect();

        let (ok, bytes, fail) = process_group_selection(
            &group.keeper,
            group.keeper_mtime,
            &dup_pairs,
            group.size,
            mode,
            verbose,
            pb.as_ref(),
        );
        removed_count += ok;
        reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
        failed_count += fail;
    }

    if let Some(bar) = pb {
        bar.finish_and_clear();
    }

    print_final_summary(removed_count, reclaimed_bytes, failed_count);
    if let ActionMode::MoveTo(ref dir) = mode {
        if removed_count > 0 {
            println!(
                "-> Toàn bộ file trùng đã nằm gọn trong: {}",
                style(dir.display()).yellow().bold()
            );
        }
    }
    removed_count
}

fn run_interactive(groups: &[DuplicateGroup], mode: &ActionMode) -> usize {
    let action_label = mode_label(mode);
    let mut auto_all = false;
    let mut removed_count = 0usize;
    let mut reclaimed_bytes = 0u64;
    let mut failed_count = 0usize;
    let mut skipped_groups = 0usize;

    println!(
        "\n{} ({})\n",
        style("=== CHẾ ĐỘ DUYỆT TƯƠNG TÁC TỪNG NHÓM ===")
            .cyan()
            .bold(),
        style(action_label).yellow()
    );

    for (idx, group) in groups.iter().enumerate() {
        let mut all_files: Vec<(&PathBuf, Option<SystemTime>)> =
            Vec::with_capacity(1 + group.duplicates.len());
        all_files.push((&group.keeper, group.keeper_mtime));
        for (i, d) in group.duplicates.iter().enumerate() {
            all_files.push((d, group.dup_mtimes.get(i).copied().flatten()));
        }

        if auto_all {
            let (ok, bytes, fail) = process_group_selection(
                all_files[0].0,
                all_files[0].1,
                &all_files[1..],
                group.size,
                mode,
                true,
                None,
            );
            removed_count += ok;
            reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
            failed_count += fail;
            continue;
        }

        let short_hash = &group.hash.to_hex()[..12];
        println!(
            "{} | Kích thước: {} | BLAKE3: {}...",
            style(format!("[Nhóm {}/{}]", idx + 1, groups.len()))
                .cyan()
                .bold(),
            style(format_bytes(group.size)).yellow(),
            style(short_hash).dim()
        );

        for (i, (path, _)) in all_files.iter().enumerate() {
            if i == 0 {
                println!(
                    "  {} {} {}",
                    style(format!("[{}]", i + 1)).green().bold(),
                    style("(Mặc định GIỮ)").green(),
                    path.display()
                );
            } else {
                println!(
                    "  {}                {}",
                    style(format!("[{}]", i + 1)).red(),
                    path.display()
                );
            }
        }

        loop {
            print!(
                "\nChọn: {} Giữ [1] & xử lý | {} Chọn số để GIỮ | {} Bỏ qua | {} Tự động hết | {} Thoát\n> ",
                style("[Enter/k]").green().bold(),
                style(format!("[1-{}]", all_files.len())).cyan().bold(),
                style("[s]").yellow().bold(),
                style("[a]").magenta().bold(),
                style("[q]").red().bold(),
            );
            let _ = io::stdout().flush();

            let mut input = String::new();
            if io::stdin().read_line(&mut input).is_err() {
                println!("Đã dừng tương tác.");
                print_final_summary(removed_count, reclaimed_bytes, failed_count);
                return removed_count;
            }
            let cmd = input.trim().to_ascii_lowercase();

            if cmd.is_empty() || cmd == "k" {
                let (ok, bytes, fail) = process_group_selection(
                    all_files[0].0,
                    all_files[0].1,
                    &all_files[1..],
                    group.size,
                    mode,
                    true,
                    None,
                );
                removed_count += ok;
                reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
                failed_count += fail;
                println!();
                break;
            } else if cmd == "s" {
                skipped_groups += 1;
                println!("-> Đã bỏ qua nhóm #{}.\n", idx + 1);
                break;
            } else if cmd == "a" {
                auto_all = true;
                let (ok, bytes, fail) = process_group_selection(
                    all_files[0].0,
                    all_files[0].1,
                    &all_files[1..],
                    group.size,
                    mode,
                    true,
                    None,
                );
                removed_count += ok;
                reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
                failed_count += fail;
                println!();
                break;
            } else if cmd == "q" {
                println!("Đã thoát chế độ duyệt tương tác.");
                if skipped_groups > 0 {
                    println!("Số nhóm đã bỏ qua: {}", skipped_groups);
                }
                print_final_summary(removed_count, reclaimed_bytes, failed_count);
                return removed_count;
            } else if let Ok(choice) = cmd.parse::<usize>() {
                if choice >= 1 && choice <= all_files.len() {
                    let keep_idx = choice - 1;
                    let (chosen_keeper, chosen_keeper_mtime) = all_files[keep_idx];
                    let chosen_dups: Vec<(&PathBuf, Option<SystemTime>)> = all_files
                        .iter()
                        .enumerate()
                        .filter(|&(i, _)| i != keep_idx)
                        .map(|(_, &item)| item)
                        .collect();

                    println!(
                        "-> Chọn giữ: {} {}",
                        style("[GIỮ]").green().bold(),
                        chosen_keeper.display()
                    );
                    let (ok, bytes, fail) = process_group_selection(
                        chosen_keeper,
                        chosen_keeper_mtime,
                        &chosen_dups,
                        group.size,
                        mode,
                        true,
                        None,
                    );
                    removed_count += ok;
                    reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
                    failed_count += fail;
                    println!();
                    break;
                } else {
                    println!(
                        "Số không hợp lệ! Vui lòng nhập từ 1 đến {}.",
                        all_files.len()
                    );
                }
            } else {
                println!(
                    "Lệnh không hợp lệ. Nhập Enter/k, số 1..{}, s, a hoặc q.",
                    all_files.len()
                );
            }
        }
    }

    if skipped_groups > 0 {
        println!("Số nhóm đã bỏ qua: {}", skipped_groups);
    }
    print_final_summary(removed_count, reclaimed_bytes, failed_count);
    removed_count
}

fn process_group_selection(
    keeper: &Path,
    keeper_mtime: Option<SystemTime>,
    duplicates: &[(&PathBuf, Option<SystemTime>)],
    expected_size: u64,
    mode: &ActionMode,
    verbose: bool,
    pb: Option<&ProgressBar>,
) -> (usize, u64, usize) {
    if !keeper.exists() {
        let msg = format!(
            "{} Bản gốc {:?} không còn tồn tại! Hủy xử lý nhóm này để bảo toàn dữ liệu.",
            style("[SAFE-ABORT]").red().bold(),
            keeper
        );
        if let Some(bar) = pb {
            bar.println(msg);
            bar.inc(duplicates.len() as u64);
        } else {
            eprintln!("{}", msg);
        }
        return (0, 0, duplicates.len());
    }

    let mut removed = 0usize;
    let mut reclaimed = 0u64;
    let mut failed = 0usize;

    for &(dup, dup_mtime) in duplicates {
        if !is_still_safe_to_remove(keeper, keeper_mtime, dup, dup_mtime, expected_size) {
            let msg = format!(
                "{} File {:?} hoặc bản gốc vừa thay đổi -> Bỏ qua an toàn!",
                style("[SAFE-SKIP]").yellow().bold(),
                dup
            );
            if let Some(bar) = pb {
                bar.println(msg);
                bar.inc(1);
            } else {
                eprintln!("{}", msg);
            }
            failed += 1;
            continue;
        }

        match perform_single_action(dup, expected_size, mode) {
            Ok(msg) => {
                removed += 1;
                reclaimed = reclaimed.saturating_add(expected_size);
                if verbose {
                    println!("  {} {}", style("✔").green(), msg);
                }
            }
            Err(e) => {
                failed += 1;
                let err_msg = format!("  {} Lỗi xử lý {:?}: {}", style("✘").red().bold(), dup, e);
                if let Some(bar) = pb {
                    bar.println(err_msg);
                } else {
                    eprintln!("{}", err_msg);
                }
            }
        }

        if let Some(bar) = pb {
            bar.inc(1);
        }
    }

    (removed, reclaimed, failed)
}

fn is_still_safe_to_remove(
    keeper: &Path,
    keeper_mtime: Option<SystemTime>,
    dup: &Path,
    dup_mtime: Option<SystemTime>,
    expected_size: u64,
) -> bool {
    if !keeper.exists() {
        return false;
    }
    if !matches!(same_file::is_same_file(keeper, dup), Ok(false)) {
        return false;
    }

    let (Ok(mk), Ok(md)) = (fs::metadata(keeper), fs::metadata(dup)) else {
        return false;
    };
    if mk.len() != expected_size || md.len() != expected_size {
        return false;
    }

    if keeper_mtime.is_some()
        && dup_mtime.is_some()
        && mk.modified().ok() == keeper_mtime
        && md.modified().ok() == dup_mtime
    {
        return true;
    }

    matches!(verify_byte_identical(keeper, dup, expected_size), Ok(true))
}

pub fn perform_single_action(
    dup: &Path,
    expected_size: u64,
    mode: &ActionMode,
) -> Result<String, String> {
    match mode {
        ActionMode::Trash => trash::delete(dup)
            .map(|()| format!("Đã đưa vào Thùng rác: {}", dup.display()))
            .map_err(|e| e.to_string()),
        ActionMode::Delete => fs::remove_file(dup)
            .map(|()| format!("Đã xóa vĩnh viễn: {}", dup.display()))
            .map_err(|e| e.to_string()),
        ActionMode::MoveTo(ref dir) => safe_move_file(dup, dir, expected_size)
            .map(|dest| format!("Đã cách ly -> {}", dest.display()))
            .map_err(|e| e.to_string()),
        ActionMode::DryRun => unreachable!(),
    }
}

fn safe_move_file(src: &Path, quarantine_dir: &Path, expected_size: u64) -> io::Result<PathBuf> {
    fs::create_dir_all(quarantine_dir)?;
    let dest = unique_dest_path(quarantine_dir, src);

    if fs::rename(src, &dest).is_ok() {
        return Ok(dest);
    }

    fs::copy(src, &dest)?;
    match verify_byte_identical(src, &dest, expected_size) {
        Ok(true) => {
            fs::remove_file(src)?;
            Ok(dest)
        }
        Ok(false) => {
            let _ = fs::remove_file(&dest);
            Err(io::Error::new(
                io::ErrorKind::Other,
                "Bản copy sang ổ đĩa khác không khớp byte -> Giữ nguyên file nguồn",
            ))
        }
        Err(e) => {
            let _ = fs::remove_file(&dest);
            Err(e)
        }
    }
}

fn unique_dest_path(dest_dir: &Path, src: &Path) -> PathBuf {
    let file_name = src
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| "unnamed_file".into());
    let candidate = dest_dir.join(&file_name);
    if !candidate.exists() {
        return candidate;
    }

    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = src.extension().and_then(|s| s.to_str());

    for counter in 1u64.. {
        let new_name = match ext {
            Some(e) => format!("{}__{}.{}", stem, counter, e),
            None => format!("{}__{}", stem, counter),
        };
        let cand = dest_dir.join(new_name);
        if !cand.exists() {
            return cand;
        }
    }
    unreachable!()
}

pub fn mode_label(mode: &ActionMode) -> &'static str {
    match mode {
        ActionMode::DryRun => "XEM THỬ",
        ActionMode::Trash => "ĐƯA VÀO THÙNG RÁC",
        ActionMode::MoveTo(_) => "CÁCH LY VÀO THƯ MỤC RIÊNG",
        ActionMode::Delete => "XÓA VĨNH VIỄN",
    }
}

fn confirm_action(prompt: &str) -> io::Result<bool> {
    print!("{} [y/N]: ", prompt);
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let ans = input.trim().to_ascii_lowercase();
    Ok(ans == "y" || ans == "yes")
}

fn print_final_summary(removed: usize, reclaimed: u64, failed: usize) {
    println!(
        "\n{}",
        style("================ HOÀN TẤT ================")
            .cyan()
            .bold()
    );
    println!(
        "Thành công: {} file | Giải phóng: {} | Bỏ qua/Lỗi: {}",
        style(removed).green().bold(),
        style(format_bytes(reclaimed)).yellow().bold(),
        if failed > 0 {
            style(failed).red().bold()
        } else {
            style(failed).dim()
        }
    );
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn csv_escape(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}
