@echo off
REM 注意: 直接 cargo build --release 必须加 --features tauri/custom-protocol，
REM 否则 tauri::is_dev() 为 true，运行时会去加载 devUrl (localhost:1420) 而不是内嵌 dist。
REM 等价于: npm run tauri build
call "C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
if errorlevel 1 exit /b 1
set RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-msvc
cd /d D:\Code\wechat-ai-refinery\src-tauri
cargo %*
