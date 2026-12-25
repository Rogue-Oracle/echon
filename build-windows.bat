@echo off
REM Build Echon on Windows. One-time setup:
REM   1. Install Rust:  https://rustup.rs  (rustup-init.exe, accept defaults)
REM   2. Install "Visual Studio Build Tools" with the "Desktop development with C++" workload
REM   3. Windows 10/11 already include the WebView2 runtime the UI needs
REM Then double-click this file (or run it from a terminal opened in this folder).
cargo test -p echon-core -p echon-audio --no-default-features || goto :fail

echo.
echo === Building with exclusive (bit-perfect) mode ===
cargo build --release -p echon-app > build-full.log 2>&1
if errorlevel 1 goto :fallback
copy /Y target\release\echon.exe echon.exe
if exist target\release\WebView2Loader.dll copy /Y target\release\WebView2Loader.dll WebView2Loader.dll
echo Done: echon.exe (exclusive mode INCLUDED) is in this folder.
pause
exit /b 0

:fallback
echo.
echo The exclusive-mode build failed. Building a version without it...
echo (The error text is saved in build-full.log - send that file to Claude.)
cargo build --release -p echon-app --no-default-features --features custom-protocol || goto :fail
copy /Y target\release\echon.exe echon.exe
if exist target\release\WebView2Loader.dll copy /Y target\release\WebView2Loader.dll WebView2Loader.dll
echo Done: echon.exe (exclusive mode NOT included) is in this folder.
pause
exit /b 0

:fail
echo.
echo Build failed. Copy the red error text and send it to Claude.
pause
exit /b 1
