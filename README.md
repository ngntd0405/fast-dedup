# fast-dedup

Công cụ CLI viết bằng Rust để tìm và dọn file trùng lặp nhanh trên Windows/Linux/macOS.

- **Trùng 100% (exact):** lọc theo kích thước → hash BLAKE3 → xác minh byte-by-byte trước khi xóa.
- **Hash cache:** lưu hash để các lần quét sau nhanh hơn (có thể tắt/xóa).
- **Gần giống (`--similar`):** tìm ảnh (gồm HEIC) và video gần giống, mở giao diện so sánh trực quan trên trình duyệt (chỉ bind `127.0.0.1`).
- **An toàn mặc định:** không có cờ hành động thì chỉ quét thử (dry-run).

## Build

Cần [Rust toolchain](https://rustup.rs/).

```powershell
cargo build --release
```

File chạy: `target/release/fast-dedup` (`.exe` trên Windows). Trên Windows có thể dùng `build-release.bat`.

> Chế độ `--similar` (HEIC/video) cần [FFmpeg](https://ffmpeg.org/) (`ffmpeg` và `ffprobe`) có trong `PATH`. Chế độ tìm trùng 100% không cần.

## Ví dụ

```powershell
# Quét thử (không xóa gì)
fast-dedup "D:\Photos"

# Chỉ quét ảnh + video, lọc dung lượng
fast-dedup "D:\Photos" --only images,videos --min-size 1MB

# Đưa bản trùng vào Thùng rác (khuyên dùng)
fast-dedup "D:\Photos" --trash

# Giữ bản cũ nhất, cách ly bản còn lại vào thư mục riêng để xem lại
fast-dedup "D:\Photos" --keep oldest --move-to "D:\Quarantine"

# Duyệt tương tác từng nhóm
fast-dedup "D:\Photos" --trash -i

# Xuất báo cáo CSV/JSON
fast-dedup "D:\Photos" --report report.csv

# Ảnh/video gần giống
fast-dedup "D:\Photos" --similar --threshold 8
```

Xem đầy đủ tùy chọn: `fast-dedup --help`.

## Tùy chọn chính

| Cờ | Ý nghĩa |
|---|---|
| `--trash` / `--move-to <DIR>` / `--delete` | Hành động với file trùng (`--delete` xóa vĩnh viễn) |
| `--keep shortest\|oldest\|newest` | Quy tắc chọn bản giữ lại |
| `--prefer-keep <DIR>` | Ưu tiên giữ file trong thư mục này |
| `--only`, `--ext`, `--exclude` | Lọc theo loại / đuôi file / thư mục bỏ qua |
| `--min-size`, `--max-size` | Lọc theo dung lượng (vd `500MB`, `2GB`) |
| `--hdd`, `--io-threads <N>` | Tối ưu cho ổ HDD / SSD nhanh |
| `--no-cache`, `--clear-cache`, `--cache-file` | Quản lý hash cache |
| `--clean-empty-dirs` | Dọn thư mục rỗng sau khi xóa/di chuyển |
| `--report <FILE>` | Xuất báo cáo `.csv` hoặc `.json` |
| `--similar`, `--threshold <0-25>` | Chế độ tìm ảnh/video gần giống |
| `-y`, `--yes` | Bỏ qua bước xác nhận |

## Lưu ý an toàn

- Luôn chạy quét thử trước và kiểm tra danh sách.
- `--delete` xóa **vĩnh viễn**; ưu tiên `--trash` hoặc `--move-to`.
- Hãy sao lưu dữ liệu quan trọng trước khi dọn.

## Giấy phép

[MIT](LICENSE)
