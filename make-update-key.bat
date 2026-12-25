@echo off
REM Run once. Needs Node.js (https://nodejs.org).
cd /d "%~dp0"
where npx >nul 2>nul || (echo Install Node.js from https://nodejs.org first, then run this again. & pause & exit /b 1)
set "KEY=%USERPROFILE%\.tauri\echon.key"
if not exist "%USERPROFILE%\.tauri" mkdir "%USERPROFILE%\.tauri"
if not exist "%KEY%" (
  echo Choose a password when asked, and write it down.
  call npx -y @tauri-apps/cli@2 signer generate -w "%KEY%"
)
if not exist "%KEY%.pub" (echo The key was not created. & pause & exit /b 1)
set /p GHUSER=Type your GitHub username and press Enter: 
powershell -NoProfile -Command "$f = Join-Path (Get-Location) 'crates\app\tauri.conf.json'; $t = [IO.File]::ReadAllText($f); $t = $t.Replace('PASTE_PUBLIC_KEY_HERE', [IO.File]::ReadAllText($env:KEY + '.pub').Trim()).Replace('YOUR_GITHUB_USERNAME', $env:GHUSER.Trim()); [IO.File]::WriteAllText($f, $t)"
echo.
echo Done. Your private key is here (keep a backup, never upload it):
echo %KEY%
pause
