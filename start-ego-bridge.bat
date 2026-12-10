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
if not defined LISTEN set "LISTEN=0.0.0.0:8787"
goto :listen_ready
:listen_override
set "LISTEN=%EGO_BRIDGE_LISTEN%"
:listen_ready

rem Split the bind address. 0.0.0.0 is checked and browsed on 127.0.0.1;
rem a specific address is used as-is. The kind drives the printed URL list.
set "LISTEN_KIND="
set "LISTEN_DISPLAY="
set "LISTEN_PORT=8787"
set "LISTEN_PUBLIC="
set "BASE="
set "EGB_LISTEN=%LISTEN%"
for /f "usebackq tokens=1-5 delims=|" %%A in (`powershell -NoProfile -Command "$l=$env:EGB_LISTEN; if ($l -match '^\[(.+)\]:(\d+)$') { $h=$Matches[1]; $p=$Matches[2] } elseif ($l -match '^(.*):(\d+)$') { $h=$Matches[1]; $p=$Matches[2] } else { $h=$l; $p='8787' }; $kind='specific'; $local=$h; $public='1'; if ($h -eq '0.0.0.0') { $kind='all4'; $local='127.0.0.1'; $public='1' } elseif ($h -eq '::' -or $h -eq '0:0:0:0:0:0:0:0') { $kind='all6'; $local='::1'; $public='1' } elseif ($h -eq '127.0.0.1' -or $h -eq '::1') { $public='0' }; $display=$h; if ($display -match ':' -and $display -notmatch '^\[') { $display='['+$display+']' }; if ($local -match ':' -and $local -notmatch '^\[') { $local='['+$local+']' }; $kind + '|' + $display + ':' + $p + '|http://' + $local + ':' + $p + '|' + $p + '|' + $public"`) do (
  set "LISTEN_KIND=%%A"
  set "LISTEN_DISPLAY=%%B"
  set "BASE=%%C"
  set "LISTEN_PORT=%%D"
  set "LISTEN_PUBLIC=%%E"
)
if defined BASE goto :base_ready
set "BASE=http://127.0.0.1:8787"
set "LISTEN_DISPLAY=%LISTEN%"
if /I "%LISTEN%"=="0.0.0.0:8787" set "LISTEN_KIND=all4"
:base_ready
set "HEALTH=%BASE%/healthz"

set "EGB_HEALTH=%HEALTH%"
powershell -NoProfile -Command "try { $r=Invoke-WebRequest -UseBasicParsing -Uri $env:EGB_HEALTH -TimeoutSec 1; if ($r.StatusCode -eq 200) { exit 0 } } catch {}; exit 1" >nul 2>&1
if not errorlevel 1 goto :already_running

set "AGENT_TOKEN=start-bat-agent"
set "BRIDGE_HOME=%EGO_BRIDGE_HOME%"
if not defined BRIDGE_HOME set "BRIDGE_HOME=%USERPROFILE%\.config\ego-bridge"
set "TOKEN_FILE=%BRIDGE_HOME%\start-bat-agent.token.dpapi"
set "TOKEN="
set "CREATED="
set "RECOVERED="
if defined ROTATE goto :rotate_before_start

if exist "%TOKEN_FILE%" call :load_agent_token
if defined TOKEN goto :token_ready

rem No readable DPAPI copy. If the name still exists, its plaintext is gone.
set "EXISTING="
for /f "usebackq tokens=1" %%N in (`cmd /c ""%EXE%" token list"`) do if "%%N"=="%AGENT_TOKEN%" set "EXISTING=1"
if defined EXISTING (
  "%EXE%" token revoke "%AGENT_TOKEN%" >nul 2>&1
  set "RECOVERED=1"
)
call :create_agent_token
goto :token_ready

:rotate_before_start
call :rotate_agent_token
goto :token_ready

:create_agent_token
set "TOKEN="
for /f "usebackq delims=" %%T in (`cmd /c ""%EXE%" token add "%AGENT_TOKEN%" --scope execute"`) do set "TOKEN=%%T"
if not defined TOKEN goto :token_failed
if not "%TOKEN:~0,4%"=="egb_" goto :token_failed
set "CREATED=1"
set "EGB_TOKEN_TEXT=%TOKEN%"
set "EGB_TOKEN_FILE=%TOKEN_FILE%"
powershell -NoProfile -Command "$env:PSModulePath = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\Modules'; $ErrorActionPreference='Stop'; try { $s = ConvertTo-SecureString -AsPlainText -Force -String $env:EGB_TOKEN_TEXT; ConvertFrom-SecureString -SecureString $s | Set-Content -LiteralPath $env:EGB_TOKEN_FILE -Encoding ascii } catch { exit 1 }"
if errorlevel 1 goto :token_save_failed
set "EGB_TOKEN_TEXT="
goto :eof

:load_agent_token
set "TOKEN="
set "EGB_TOKEN_FILE=%TOKEN_FILE%"
for /f "usebackq delims=" %%T in (`powershell -NoProfile -Command "$env:PSModulePath = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\Modules'; $ErrorActionPreference='Stop'; try { $c = Get-Content -Raw -LiteralPath $env:EGB_TOKEN_FILE; $s = ConvertTo-SecureString -String $c.Trim(); $b = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($s); try { [Runtime.InteropServices.Marshal]::PtrToStringBSTR($b) } finally { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($b) } } catch { exit 1 }"`) do set "TOKEN=%%T"
if not defined TOKEN goto :eof
if not "%TOKEN:~0,4%"=="egb_" set "TOKEN="
goto :eof

:rotate_agent_token
set "RECOVERED="
"%EXE%" token revoke "%AGENT_TOKEN%" >nul 2>&1
del /q "%TOKEN_FILE%" >nul 2>&1
call :create_agent_token
goto :eof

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

call :verify_token
if "%VERIFY%"=="HTTP 401" goto :token_rejected
if "%VERIFY%"=="HTTP 403" goto :token_rejected
if "%VERIFY%"=="OK" goto :token_verified
echo WARNING: could not verify the MCP token (%VERIFY%); keeping it.
goto :token_verified

:token_rejected
echo WARNING: the saved MCP token was rejected (%VERIFY%); generating a new one.
call :rotate_agent_token
call :verify_token
if "%VERIFY%"=="OK" goto :token_verified
echo WARNING: the new MCP token could not be verified (%VERIFY%); using it anyway.
:token_verified

echo.
echo ego-bridge is running.
if defined EGO_BRIDGE_HOME goto :home_custom
echo   Home:    %USERPROFILE%\.config\ego-bridge
goto :home_done
:home_custom
echo   Home:    %EGO_BRIDGE_HOME%
:home_done
if "%LISTEN_KIND%"=="all4" goto :listen_all4
if "%LISTEN_KIND%"=="all6" goto :listen_all6
echo   Listen:  %LISTEN_DISPLAY%
goto :listen_line_done
:listen_all4
echo   Listen:  %LISTEN_DISPLAY% ^(all IPv4 interfaces^)
goto :listen_line_done
:listen_all6
echo   Listen:  %LISTEN_DISPLAY% ^(all IPv6 interfaces^)
:listen_line_done
if not "%LISTEN_PUBLIC%"=="1" goto :public_done
if "%LISTEN_KIND%"=="all4" echo   WARNING: this PC is listening on ALL IPv4 interfaces, not only loopback.
if "%LISTEN_KIND%"=="all6" echo   WARNING: this PC is listening on ALL IPv6 interfaces, not only loopback.
echo   Access depends on the network and firewall. A token is equivalent to
echo   command execution as your user; firewall rules, Windows network profiles
echo   and tunnels (for example Tailscale) are your responsibility. Binding an
echo   address does not make it reachable or safe.
:public_done
if "%LISTEN_KIND%"=="all4" goto :urls_public
if "%LISTEN_KIND%"=="all6" goto :urls_public
echo   Setup:   %BASE%/setup
echo   MCP:     %BASE%/mcp
echo   Docs:    %BASE%/docs
echo   OpenAPI: %BASE%/openapi.json
goto :urls_done
:urls_public
echo   This PC:
echo     Setup:   %BASE%/setup
echo     MCP:     %BASE%/mcp
echo     Docs:    %BASE%/docs
echo     OpenAPI: %BASE%/openapi.json
:urls_done
if not "%LISTEN_KIND%"=="all4" goto :urls_finished
echo.
echo Candidate network URLs for remote agents:
echo   These are this PC's addresses; reachability depends on firewall and
echo   routing. A remote agent must use an address it can reach, never
echo   127.0.0.1, which always means the remote machine itself.
set "NET_ANY="
for /f "usebackq tokens=1,* delims=|" %%A in (`powershell -NoProfile -Command "$ErrorActionPreference='Stop'; try { $rows=@(Get-NetAdapter -ErrorAction Stop | Where-Object { $_.Status -eq 'Up' } | ForEach-Object { $a=$_; Get-NetIPAddress -InterfaceIndex $a.ifIndex -AddressFamily IPv4 -ErrorAction Stop | Where-Object { $_.AddressState -eq 'Preferred' -and $_.IPAddress -notlike '127.*' -and $_.IPAddress -notlike '169.254.*' } | ForEach-Object { $a.InterfaceAlias + [char]124 + $_.IPAddress } }); $seen=@{}; foreach($r in ($rows | Sort-Object)){ $ip=$r.Substring($r.IndexOf([char]124)+1); if(-not $seen.ContainsKey($ip)){ $seen[$ip]=$true; $r } }; if($rows.Count -eq 0){ '!NONE' } } catch { '!ERROR' }"`) do call :candidate "%%A" "%%B"
if not defined NET_ANY echo   WARNING: could not enumerate IPv4 network interfaces; only the local URLs above are shown.
:urls_finished
echo.
echo MCP token ^(execute^):
echo   %TOKEN%
echo   Keep this console private: anyone who can read this token can run
echo   commands on this PC. --new-token revokes and replaces it.
echo.
if defined RECOVERED goto :recovered_message
if defined CREATED goto :created_message
echo The token above was loaded from the DPAPI file and remains valid for
echo future restarts. Use --new-token to rotate it.
goto :message_done
:recovered_message
echo An existing "start-bat-agent" token had no DPAPI copy, so a new token was
echo generated and saved. Update MCP configurations that still use the old one.
goto :message_done
:created_message
echo A new "start-bat-agent" execute token was created and saved with Windows
echo DPAPI for this user. It will be printed again on the next start.
:message_done
echo.
echo Next steps:
echo   1. Open the Setup page; the token above is filled from the URL fragment.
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
echo The token is printed above, so it is available without a browser.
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

:verify_token
set "VERIFY="
set "EGB_CAP_URL=%BASE%/v1/capabilities"
set "EGB_TOKEN_TEXT=%TOKEN%"
for /f "usebackq delims=" %%V in (`powershell -NoProfile -Command "$ProgressPreference='SilentlyContinue'; $ErrorActionPreference='Stop'; try { $r = Invoke-WebRequest -UseBasicParsing -Uri $env:EGB_CAP_URL -Headers @{ Authorization = 'Bearer ' + $env:EGB_TOKEN_TEXT } -TimeoutSec 5; if ($r.StatusCode -eq 200) { 'OK' } else { 'HTTP ' + [int]$r.StatusCode } } catch { $resp = $_.Exception.Response; if ($resp -ne $null) { 'HTTP ' + [int]$resp.StatusCode } else { 'ERROR' } }"`) do set "VERIFY=%%V"
set "EGB_TOKEN_TEXT="
if not defined VERIFY set "VERIFY=ERROR"
goto :eof

:candidate
set "NET_ANY=1"
set "C_ALIAS=%~1"
set "C_IP=%~2"
if "%C_ALIAS%"=="!NONE" goto :candidate_none
if "%C_ALIAS%"=="!ERROR" goto :candidate_error
echo   [%C_ALIAS%] %C_IP%
echo     Setup: http://%C_IP%:%LISTEN_PORT%/setup
echo     MCP:   http://%C_IP%:%LISTEN_PORT%/mcp
goto :eof

:candidate_none
echo   No active non-loopback IPv4 address in Preferred state was found.
echo   Use the address this PC has on the network the remote agent can reach.
goto :eof

:candidate_error
echo   WARNING: could not enumerate IPv4 network interfaces; only the local
echo   URLs above are shown. Use the address this PC has on the network the
echo   remote agent can reach.
goto :eof

:usage
echo Usage: start-ego-bridge.bat [--new-token^|--rotate]
echo   --new-token  revoke and replace the saved start-bat-agent token
pause
endlocal
exit 1

:elevated
echo ERROR: This script must run from a normal, non-elevated Windows terminal.
echo ego lite rejects an elevated ego-browser, including one launched by an elevated shell.
echo Open a normal terminal and run start-ego-bridge.bat again.
pause
endlocal
exit 1

:no_cargo
echo ERROR: ego-bridge.exe was not found and cargo.exe is not available.
echo Build it with Rust 1.89 or newer:
echo   cargo build --release --locked
echo or install a release binary and put ego-bridge.exe on PATH.
pause
endlocal
exit 1

:build_failed
echo ERROR: cargo build --release --locked failed. Fix the build error and retry.
pause
endlocal
exit 1

:token_failed
echo ERROR: could not create the start-bat-agent execute token.
echo Check that EGO_BRIDGE_HOME points to a writable directory and tokens.json is valid.
pause
endlocal
exit 1

:token_save_failed
echo ERROR: could not save the start-bat-agent token with Windows DPAPI.
if defined CREATED "%EXE%" token revoke "%AGENT_TOKEN%" >nul 2>&1
if defined CREATED del /q "%TOKEN_FILE%" >nul 2>&1
echo Check that EGO_BRIDGE_HOME points to a writable directory, then retry.
pause
endlocal
exit 1

:start_failed
echo ERROR: could not start ego-bridge serve.
if defined CREATED "%EXE%" token revoke "%AGENT_TOKEN%" >nul 2>&1
if defined CREATED del /q "%TOKEN_FILE%" >nul 2>&1
echo Check the server output above, the listen address, and the ego-browser path.
pause
endlocal
exit 1

:early_exit
echo ERROR: the server process exited before answering %HEALTH%.
if defined CREATED "%EXE%" token revoke "%AGENT_TOKEN%" >nul 2>&1
if defined CREATED del /q "%TOKEN_FILE%" >nul 2>&1
echo See the server output above for the reason.
pause
endlocal
exit 1

:health_failed
echo ERROR: the server did not answer %HEALTH% within 20 seconds.
if defined SERVER_PID taskkill /PID %SERVER_PID% /T /F >nul 2>&1
if defined CREATED "%EXE%" token revoke "%AGENT_TOKEN%" >nul 2>&1
if defined CREATED del /q "%TOKEN_FILE%" >nul 2>&1
echo See the server output above for the reason.
pause
endlocal
exit 1

:already_running
echo ERROR: something is already answering %HEALTH%.
echo Stop that server, or set EGO_BRIDGE_LISTEN to another port, then retry.
pause
endlocal
exit 1
