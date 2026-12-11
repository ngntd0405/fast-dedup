mod actions;
mod cache;
mod cli;
mod engine;
mod similar;
mod similar_ui;

use clap::Parser;
use cli::{format_bytes, resolve_input_paths, ActionMode, Cli};
use console::style;
use std::process;
use std::time::Instant;

fn main() {
    let cli = Cli::parse();
    let action_mode = cli.action_mode();

    if let Some(max) = cli.max_size {
        if max < cli.min_size {
            eprintln!(
                "{} --max-size ({}) không được nhỏ hơn --min-size ({}).",
                style("[ERROR]").red().bold(),
                format_bytes(max),
                format_bytes(cli.min_size)
            );
            process::exit(1);
        }
    }

    let roots = resolve_input_paths(&cli.paths);
    let excluded_dirs = cli.build_excluded_dirs();
    let start_time = Instant::now();

    let cache_path = cli
        .cache_file
        .clone()
        .unwrap_or_else(cache::default_cache_path);
    let mut hash_cache = cache::HashCache::load(cache_path, !cli.no_cache, cli.clear_cache);

    if cli.clear_cache && hash_cache.is_enabled() {
        eprintln!(
            "{} Đã xóa Hash Cache cũ tại: {}",
            style("[CACHE]").cyan().bold(),
            hash_cache.path().display()
        );
    }

    // =========================================================================
    // MODE RIÊNG: Lọc Ảnh (gồm .HEIC iPhone) & Video gần giống (--similar)
    // =========================================================================
    if cli.similar {
        let effective_mode = match action_mode {
            ActionMode::DryRun => ActionMode::Trash,
            other => other,
        };

        let result = similar::scan_similar_images(&cli, &roots, &mut hash_cache);
        let _ = hash_cache.save();

        if result.pairs.is_empty() {
            println!(
                "\n{} Không tìm thấy cặp ảnh/video gần giống nào với ngưỡng Δ <= {}! (Quét trong {:.2?})",
                style("✔").green().bold(),
                cli.threshold,
                start_time.elapsed()
            );
            println!("-> Gợi ý: Nếu muốn bắt rộng hơn, thử tăng `--threshold 12` (mặc định là 8).");
            return;
        }

        let removed = similar_ui::run_preview_server(result, effective_mode.clone());
        if removed > 0 {
            let q_dir = match effective_mode {
                ActionMode::MoveTo(ref d) => Some(d.as_path()),
                _ => None,
            };
            actions::maybe_clean_empty_dirs(
                &roots,
                &excluded_dirs,
                q_dir,
                cli.clean_empty_dirs,
                cli.yes,
            );
        }
        return;
    }

    // =========================================================================
    // MODE CHÍNH: Lọc file/ảnh trùng lặp tuyệt đối 100% (BLAKE3 + Cache + Byte Verify)
    // =========================================================================
    if cli.interactive && action_mode == ActionMode::DryRun {
        eprintln!(
            "{} Cờ `-i` (--interactive) cần đi kèm 1 hành động: `--trash`, `--move-to <DIR>`, hoặc `--delete`.",
            style("[ERROR]").red().bold()
        );
        eprintln!("Ví dụ: fast-dedup \"D:\\Photos\" --trash -i");
        process::exit(1);
    }

    let scan_result = engine::scan_and_verify(&cli, &roots, &mut hash_cache);
    let _ = hash_cache.save();

    if scan_result.groups.is_empty() {
        println!(
            "\n{} Không tìm thấy file trùng lặp nào! (Quét {} file trong {:.2?})",
            style("✔").green().bold(),
            scan_result.total_scanned,
            start_time.elapsed()
        );
        return;
    }

    let total_dup_files: usize = scan_result.groups.iter().map(|g| g.duplicates.len()).sum();
    let total_wasted_bytes: u64 = scan_result
        .groups
        .iter()
        .map(|g| g.size.saturating_mul(g.duplicates.len() as u64))
        .sum();

    if let Some(ref report_path) = cli.report {
        match actions::export_report(report_path, &scan_result.groups) {
            Ok(()) => println!(
                "\n{} Đã xuất báo cáo ra: {}",
                style("✔").green().bold(),
                style(report_path.display()).cyan()
            ),
            Err(e) => eprintln!(
                "\n{} Lỗi xuất báo cáo {:?}: {}",
                style("[ERROR]").red().bold(),
                report_path,
                e
            ),
        }
    }

    if !cli.interactive {
        actions::print_groups(&scan_result.groups, cli.show_all);
    }

    println!("---------------------------------------------------------------------------");
    println!(
        "Tổng cộng: {} nhóm | {} file thừa | Có thể giải phóng: {}",
        style(scan_result.groups.len()).bold(),
        style(total_dup_files).red().bold(),
        style(format_bytes(total_wasted_bytes)).yellow().bold()
    );
    println!("Thời gian quét: {:.2?}", start_time.elapsed());
    println!("---------------------------------------------------------------------------");

    actions::execute_actions(
        &scan_result.groups,
        &action_mode,
        &roots,
        &excluded_dirs,
        cli.clean_empty_dirs,
        cli.interactive,
        cli.yes,
        total_dup_files,
        total_wasted_bytes,
    );
}
