@echo off
REM ============================================================
REM  打包成单 exe（自解压）：app.exe + WebView2Loader.dll
REM  输出：dist\微信AI提炼.exe
REM ============================================================
setlocal

set ROOT=%~dp0
set RELEASE=%ROOT%src-tauri\target\release
set STAGE=%ROOT%.stage
set OUT=%ROOT%dist

if not exist "%RELEASE%\app.exe" (
  echo [x] 找不到 %RELEASE%\app.exe，请先运行 npm run tauri build
  exit /b 1
)

echo [1/5] 准备暂存目录
if exist "%STAGE%" rmdir /s /q "%STAGE%"
mkdir "%STAGE%"

echo [2/5] 复制可执行文件
copy /y "%RELEASE%\app.exe" "%STAGE%\微信AI提炼.exe" >nul
if exist "%RELEASE%\WebView2Loader.dll" (
  copy /y "%RELEASE%\WebView2Loader.dll" "%STAGE%\WebView2Loader.dll" >nul
  echo     + WebView2Loader.dll
) else (
  echo     ! WebView2Loader.dll 不在，exe 可能无法启动
)

echo [3/5] 写启动脚本
> "%STAGE%\run.cmd" (
  echo @echo off
  echo cd /d "%%~dp0"
  echo start "" "微信AI提炼.exe"
)

echo [4/5] 用 7-Zip 打自解压单文件
if not exist "%OUT%" mkdir "%OUT%"
set SEVENZ=C:\Program Files\7-Zip\7z.exe
if not exist "%SEVENZ%" set SEVENZ=C:\Program Files (x86)\7-Zip\7z.exe
if not exist "%SEVENZ%" (
  echo [x] 找不到 7-Zip，无法打包自解压 exe
  exit /b 1
)

REM 用 7z SFX 模块 + 配置文件生成单 exe
set SFX=%ROOT%.sfx
del /q "%SFX%" 2>nul
"%SEVENZ%" a -mx=9 -mhe=off "%SFX%" "%STAGE%\*" >nul
if errorlevel 1 (
  echo [x] 7z 压缩失败
  exit /b 1
)

REM 用 SFX 模块拼接
set SFXMOD=
if exist "C:\Program Files\7-Zip\7z.sfx" set SFXMOD=C:\Program Files\7-Zip\7z.sfx
if not exist "%SFXMOD%" if exist "C:\Program Files (x86)\7-Zip\7z.sfx" set SFXMOD=C:\Program Files (x86)\7-Zip\7z.sfx
if not exist "%SFXMOD%" (
  echo [x] 找不到 7z.sfx 模块
  exit /b 1
)

copy /b "%SFXMOD%" + "%SFX%" "%OUT%\微信AI提炼.exe" >nul

echo [5/5] 清理
rmdir /s /q "%STAGE%"
del /q "%SFX%" 2>nul

echo.
echo ============================================
echo  完成: %OUT%\微信AI提炼.exe
dir /b "%OUT%\微信AI提炼.exe"
for %%F in ("%OUT%\微信AI提炼.exe") do echo  大小: %%~zF 字节
echo ============================================
endlocal
