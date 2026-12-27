@echo off
setlocal EnableExtensions
title ego-bridge

rem ego lite rejects an elevated ego-browser. Refuse to start the host from an
rem elevated terminal so the bridge cannot inherit that restriction.
set "IS_ADMIN="
for /f "usebackq delims=" %%A in (`powershell -NoProfile -Command "[Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)" 2^>nul`) do set "IS_ADMIN=%%A"
if /I "%IS_ADMIN%"=="True" goto :elevated
if not defined IS_ADMIN (
  net session >nul 2>&1
  if not errorlevel 1 goto :elevated
)

set "ARGS=%*"
if /I "%~1"=="--new-token" set "ARGS=--rotate-token"
if /I "%~1"=="--rotate" set "ARGS=--rotate-token"

cd /d "%~dp0"

set "EXE=%~dp0ego-bridge.exe"
if exist "%EXE%" goto :have_exe
set "EXE=%~dp0target\release\ego-bridge.exe"
if exist "%EXE%" goto :have_exe

set "EXE="
for /f "delims=" %%I in ('where ego-bridge.exe 2^>nul') do if not defined EXE set "EXE=%%I"
if defined EXE goto :have_exe

set "CARGO_EXE="
where cargo.exe >nul 2>&1
if not errorlevel 1 set "CARGO_EXE=cargo.exe"
if not defined CARGO_EXE if exist "%~dp0.tooling\cargo\bin\cargo.exe" set "CARGO_EXE=%~dp0.tooling\cargo\bin\cargo.exe"
if not defined CARGO_EXE goto :no_cargo

if exist "%~dp0.tooling\rustup" if not defined RUSTUP_HOME set "RUSTUP_HOME=%~dp0.tooling\rustup"
if exist "%~dp0.tooling\cargo" if not defined CARGO_HOME set "CARGO_HOME=%~dp0.tooling\cargo"
echo Building target\release\ego-bridge.exe with cargo build --release --locked ...
"%CARGO_EXE%" build --release --locked
if errorlevel 1 goto :build_failed
set "EXE=%~dp0target\release\ego-bridge.exe"
if not exist "%EXE%" goto :build_failed

:have_exe
"%EXE%" serve %ARGS%
if errorlevel 1 goto :serve_failed
endlocal
exit /b 0

:elevated
echo ERROR: This script must run from a normal, non-elevated Windows terminal.
echo ego lite rejects an elevated ego-browser, including one launched by an elevated shell.
echo Open a normal terminal and run start-ego-bridge.bat again.
pause
endlocal
exit /b 1

:no_cargo
echo ERROR: ego-bridge.exe was not found and cargo.exe is not available.
echo Build it with Rust 1.89 or newer:
echo   cargo build --release --locked
echo or install a release binary and put ego-bridge.exe on PATH.
pause
endlocal
exit /b 1

:build_failed
echo ERROR: cargo build --release --locked failed. Fix the build error and retry.
pause
endlocal
exit /b 1

:serve_failed
echo ERROR: ego-bridge serve exited with an error. See the messages above.
pause
endlocal
exit /b 1
