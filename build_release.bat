@echo off
call "C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\VC\Auxiliary\Build\vcvars64.bat" >nul
if errorlevel 1 exit /b 1
set RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-msvc
cd /d D:\Code\wechat-ai-refinery
echo [build] npm run tauri build
call npm run tauri build
echo [build] exit=%errorlevel%
