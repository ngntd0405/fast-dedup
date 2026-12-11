@echo off
cd /d "%~dp0"
cargo build --release
if errorlevel 1 (
  echo Build failed. See the errors above.
  pause
  exit /b 1
)
echo Build successful: target\release\fast-dedup.exe
pause
