@echo off
setlocal
rem T8-F release build: kernel -> sidecar -> Tauri NSIS -> portable zip

set "ROOT=%~dp0..\..\.."
for %%I in ("%ROOT%") do set "ROOT=%%~fI"

if exist "D:\" (
  set "KERNEL_TARGET_DIR=D:\cargo-target\nexus-agent"
) else (
  set "KERNEL_TARGET_DIR=%ROOT%\target"
)

echo [1/4] Building release kernel (CARGO_TARGET_DIR=%KERNEL_TARGET_DIR%)
pushd "%ROOT%" || exit /b 1
set "CARGO_TARGET_DIR=%KERNEL_TARGET_DIR%"
call cargo build --release -p nexus-server || (popd & exit /b 1)
popd

echo [2/4] Staging kernel sidecar
if not exist "%ROOT%\apps\desktop\src-tauri\binaries" mkdir "%ROOT%\apps\desktop\src-tauri\binaries"
copy /Y "%KERNEL_TARGET_DIR%\release\nexus-server.exe" "%ROOT%\apps\desktop\src-tauri\binaries\nexus-server.exe" || exit /b 1

echo [3/4] Building Tauri NSIS installer
rem Desktop crate is excluded from workspace: use its own target dir, not KERNEL_TARGET_DIR.
set "CARGO_TARGET_DIR="
if "%TAURI_BUNDLER_TOOLS_GITHUB_MIRROR%"=="" set "TAURI_BUNDLER_TOOLS_GITHUB_MIRROR=https://gh-proxy.com/https://github.com/"
pushd "%ROOT%\apps\desktop" || exit /b 1
call npm.cmd run build || (popd & exit /b 1)
popd

echo [4/4] Assembling portable zip
set "PORT=%ROOT%\apps\desktop\dist-portable\NexusAgent-Portable"
if exist "%ROOT%\apps\desktop\dist-portable\NexusAgent-Portable.zip" del /Q "%ROOT%\apps\desktop\dist-portable\NexusAgent-Portable.zip"
if exist "%PORT%" rmdir /S /Q "%PORT%"
mkdir "%PORT%" || exit /b 1
mkdir "%PORT%\Config" || exit /b 1
copy /Y "%ROOT%\apps\desktop\src-tauri\target\release\desktop.exe" "%PORT%\NexusAgent Desktop.exe" || exit /b 1
copy /Y "%ROOT%\apps\desktop\src-tauri\binaries\nexus-server.exe" "%PORT%\" || exit /b 1
copy /Y "%ROOT%\apps\desktop\src-tauri\Config\model.toml" "%PORT%\Config\" || exit /b 1
powershell -NoProfile -Command "Compress-Archive -Path '%PORT%' -DestinationPath '%ROOT%\apps\desktop\dist-portable\NexusAgent-Portable.zip'" || exit /b 1

echo DONE: NSIS in apps\desktop\src-tauri\target\release\bundle\nsis
echo DONE: Portable zip in apps\desktop\dist-portable\NexusAgent-Portable.zip
endlocal
