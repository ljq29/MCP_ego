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

set "ROTATE="
if /I "%~1"=="--new-token" set "ROTATE=1"
if /I "%~1"=="--rotate" set "ROTATE=1"
if not "%~1"=="" if not defined ROTATE goto :usage

cd /d "%~dp0"
set "EXE=%~dp0target\release\ego-bridge.exe"
if exist "%EXE%" goto :have_exe

set "EXE="
for /f "delims=" %%I in ('where ego-bridge.exe 2^>nul') do if not defined EXE set "EXE=%%I"
if defined EXE goto :have_exe

echo ego-bridge.exe was not found in target\release or on PATH.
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
set "EGB_HOME=%EGO_BRIDGE_HOME%"
if defined EGO_BRIDGE_LISTEN goto :listen_override
set "LISTEN="
  for /f "usebackq delims=" %%L in (`powershell -NoProfile -Command "$h = if ($env:EGB_HOME) { $env:EGB_HOME } else { Join-Path $env:USERPROFILE '.config\ego-bridge' }; $p = Join-Path $h 'settings.json'; if (Test-Path $p) { try { (ConvertFrom-Json -InputObject (Get-Content -Raw -LiteralPath $p)).listen } catch { '' } }"`) do set "LISTEN=%%L"
if not defined LISTEN set "LISTEN=127.0.0.1:8787"
goto :listen_ready
:listen_override
set "LISTEN=%EGO_BRIDGE_LISTEN%"
:listen_ready

set "EGB_LISTEN=%LISTEN%"
for /f "usebackq delims=" %%B in (`powershell -NoProfile -Command "$l=$env:EGB_LISTEN; if ($l -match '^\[(.+)\]:(\d+)$') { $h=$Matches[1]; $p=$Matches[2] } elseif ($l -match '^(.*):(\d+)$') { $h=$Matches[1]; $p=$Matches[2] } else { $h=$l; $p='8787' }; if ($h -eq '0.0.0.0') { $h='127.0.0.1' }; if ($h -eq '::' -or $h -eq '0:0:0:0:0:0:0:0') { $h='::1' }; if ($h -match ':' -and $h -notmatch '^\[') { $h='['+$h+']' }; 'http://' + $h + ':' + $p"`) do set "BASE=%%B"
if not defined BASE set "BASE=http://127.0.0.1:8787"
set "HEALTH=%BASE%/healthz"

set "EGB_HEALTH=%HEALTH%"
powershell -NoProfile -Command "try { $r=Invoke-WebRequest -UseBasicParsing -Uri $env:EGB_HEALTH -TimeoutSec 1; if ($r.StatusCode -eq 200) { exit 0 } } catch {}; exit 1" >nul 2>&1
if not errorlevel 1 goto :already_running

set "AGENT_TOKEN=start-bat-agent"
set "TOKEN="
set "CREATED="
set "EXISTING="
if defined ROTATE goto :create_agent_token

set "EXISTING="
for /f "usebackq tokens=1" %%N in (`cmd /c ""%EXE%" token list"`) do if "%%N"=="%AGENT_TOKEN%" set "EXISTING=1"
if defined EXISTING goto :token_ready

:create_agent_token
if defined ROTATE "%EXE%" token revoke "%AGENT_TOKEN%" >nul 2>&1
set "TOKEN="
for /f "usebackq delims=" %%T in (`cmd /c ""%EXE%" token add "%AGENT_TOKEN%" --scope execute"`) do set "TOKEN=%%T"
if not defined TOKEN goto :token_failed
if not "%TOKEN:~0,4%"=="egb_" goto :token_failed
set "CREATED=1"

:token_ready
echo Starting ego-bridge on %LISTEN% ...
set "EGB_EXE=%EXE%"
set "EGB_PID_FILE=%TEMP%\ego-bridge-pid-%RANDOM%%RANDOM%.txt"
powershell -NoProfile -Command "$ErrorActionPreference='Stop'; $p=Start-Process -FilePath $env:EGB_EXE -ArgumentList @('serve') -NoNewWindow -PassThru; Set-Content -LiteralPath $env:EGB_PID_FILE -Value $p.Id -Encoding ascii" 2>nul
if errorlevel 1 goto :start_failed
set "SERVER_PID="
set /p SERVER_PID=<"%EGB_PID_FILE%"
del /q "%EGB_PID_FILE%" >nul 2>&1
if not defined SERVER_PID goto :start_failed

echo Waiting for %HEALTH% ...
set "EGB_SERVER_PID=%SERVER_PID%"
powershell -NoProfile -Command "$u=$env:EGB_HEALTH; for($i=0;$i -lt 80;$i++){ if (-not (Get-Process -Id $env:EGB_SERVER_PID -ErrorAction SilentlyContinue)) { exit 2 }; try { $r=Invoke-WebRequest -UseBasicParsing -Uri $u -TimeoutSec 2; if($r.StatusCode -eq 200){ exit 0 } } catch {}; Start-Sleep -Milliseconds 250 }; exit 1"
if errorlevel 2 goto :early_exit
if errorlevel 1 goto :health_failed

echo.
echo ego-bridge is running.
if defined EGO_BRIDGE_HOME goto :home_custom
echo   Home:    %USERPROFILE%\.config\ego-bridge
goto :home_done
:home_custom
echo   Home:    %EGO_BRIDGE_HOME%
:home_done
echo   Listen:  %BASE%
echo   Setup:   %BASE%/setup
echo   Docs:    %BASE%/docs
echo   MCP:     %BASE%/mcp
echo   OpenAPI: %BASE%/openapi.json
echo.
if defined CREATED goto :created_message
echo The "start-bat-agent" token already exists. This launcher cannot recover
echo its plaintext. Use the token already saved in your MCP config, or run:
echo   start-ego-bridge.bat --new-token
echo to revoke and recreate it ^(existing MCP configs will need the new JSON^).
goto :message_done
:created_message
echo A new "start-bat-agent" execute token was created for MCP.
echo The browser URL carries it only in the fragment ^(#token=...^); the page
echo removes it from the address bar and never sends it to the server.
echo Copy the MCP JSON now; the token remains valid for future restarts.
:message_done
echo.
echo Next steps:
echo   1. Open the Setup page. If no token was filled, paste the token you saved.
echo   2. Copy the Kimi Code JSON or the generic MCP JSON.
echo   3. Add the "ego-bridge" entry under "mcpServers" in your agent's MCP config.
echo   4. Reload the agent so it picks up the new MCP server.
echo   5. Keep this window open. Press Ctrl+C or close this window to stop.
echo.
echo MCP requires execute or admin scope. Settings changes need a separate
echo admin token; this launcher creates only the execute token.
if defined EGO_BRIDGE_NO_BROWSER goto :no_browser
if defined TOKEN goto :open_with_token
start "" "%BASE%/setup"
goto :open_done
:open_with_token
start "" "%BASE%/setup#token=%TOKEN%"
goto :open_done
:no_browser
echo EGO_BRIDGE_NO_BROWSER is set; open the Setup URL above manually.
if defined CREATED echo No browser was opened; use --new-token without EGO_BRIDGE_NO_BROWSER if you need the token fragment.
:open_done

:running
tasklist /FI "PID eq %SERVER_PID%" 2>nul | findstr /C:"%SERVER_PID%" >nul
if errorlevel 1 goto :stopped
"%SystemRoot%\System32\ping.exe" -n 3 127.0.0.1 >nul
goto :running

:stopped
echo.
echo Server stopped. The "start-bat-agent" token remains valid for saved MCP configs.
endlocal
exit /b 0

:usage
echo Usage: start-ego-bridge.bat [--new-token^|--rotate]
echo   --new-token  revoke and recreate the start-bat-agent token
pause
endlocal
exit /b 1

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

:token_failed
echo ERROR: could not create the start-bat-agent execute token.
echo Check that EGO_BRIDGE_HOME points to a writable directory and tokens.json is valid.
pause
endlocal
exit /b 1

:start_failed
echo ERROR: could not start ego-bridge serve.
if defined CREATED "%EXE%" token revoke "%AGENT_TOKEN%" >nul 2>&1
echo Check the server output above, the listen address, and the ego-browser path.
pause
endlocal
exit /b 1

:early_exit
echo ERROR: the server process exited before answering %HEALTH%.
if defined CREATED "%EXE%" token revoke "%AGENT_TOKEN%" >nul 2>&1
echo See the server output above for the reason.
pause
endlocal
exit /b 1

:health_failed
echo ERROR: the server did not answer %HEALTH% within 20 seconds.
if defined SERVER_PID taskkill /PID %SERVER_PID% /T /F >nul 2>&1
if defined CREATED "%EXE%" token revoke "%AGENT_TOKEN%" >nul 2>&1
echo See the server output above for the reason.
pause
endlocal
exit /b 1

:already_running
echo ERROR: something is already answering %HEALTH%.
echo Stop that server, or set EGO_BRIDGE_LISTEN to another loopback port, then retry.
pause
endlocal
exit /b 1
