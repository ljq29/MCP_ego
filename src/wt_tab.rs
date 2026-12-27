#![allow(unsafe_code)]
//! Windows Terminal tab hand-off, adapted from the sibling `MCP_XianYu` project.
//! On Windows host startups (no subcommand or `serve`) that are not already
//! inside a WT session, if a `WindowsTerminal.exe` process predates this
//! process, open a new tab (`wt -w last new-tab`) in the most recently used WT
//! window running this exe with `--inside-wt-tab` and exit the old console.

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const WT_CHILD_FLAG: &str = "--inside-wt-tab";
pub const WT_DISABLE_ENV: &str = "EGO_BRIDGE_NO_WT_TAB";
pub const WT_PATH_OVERRIDE_ENV: &str = "EGO_BRIDGE_WT_PATH";
#[cfg(windows)]
const WT_PROCESS_NAME: &str = "WindowsTerminal.exe";
const WT_SPAWN_TIMEOUT_MS: u64 = 3_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupContext {
    pub in_wt_session: bool,
    pub is_child_flag: bool,
    pub disabled_by_env: bool,
    pub preexisting_wt_at_entry: bool,
    pub wt_command: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupDecision {
    RunHere,
    SpawnIntoWt { wt_command: PathBuf },
}

/// Whether CLI arguments represent a host server launch eligible for WT tab
/// hand-off (default no-subcommand serve or `serve`). Subcommands, `--help`
/// and `--version` stay in the caller's console.
pub fn is_host_serve_args(user_args: &[String]) -> bool {
    if user_args
        .iter()
        .any(|a| matches!(a.as_str(), "--help" | "-h" | "--version" | "-V"))
    {
        return false;
    }
    let mut iter = user_args.iter().map(String::as_str);
    while let Some(arg) = iter.next() {
        match arg {
            "--config" => {
                iter.next();
            }
            _ if arg.starts_with("--config=") => {}
            s if s.starts_with('-') => {}
            "serve" => return true,
            _ => return false,
        }
    }
    true
}

pub fn decide_wt_startup(ctx: &StartupContext, user_args: &[String]) -> StartupDecision {
    if !is_host_serve_args(user_args) {
        return StartupDecision::RunHere;
    }
    if ctx.in_wt_session || ctx.is_child_flag || ctx.disabled_by_env {
        return StartupDecision::RunHere;
    }
    if !ctx.preexisting_wt_at_entry {
        return StartupDecision::RunHere;
    }
    match &ctx.wt_command {
        Some(wt) => StartupDecision::SpawnIntoWt {
            wt_command: wt.clone(),
        },
        None => StartupDecision::RunHere,
    }
}

pub fn build_wt_new_tab_args(
    exe_path: &Path,
    current_dir: &Path,
    user_args: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-w".into(),
        "last".into(),
        "new-tab".into(),
        "--title".into(),
        "ego-bridge".into(),
        "--inheritEnvironment".into(),
        "-d".into(),
        current_dir.to_string_lossy().into_owned(),
        exe_path.to_string_lossy().into_owned(),
    ];
    for arg in user_args {
        if arg != WT_CHILD_FLAG {
            args.push(arg.clone());
        }
    }
    args.push(WT_CHILD_FLAG.into());
    args
}

fn is_truthy_env(value: Option<String>) -> bool {
    match value {
        Some(v) => {
            let t = v.trim();
            !t.is_empty() && !t.eq_ignore_ascii_case("0") && !t.eq_ignore_ascii_case("false")
        }
        None => false,
    }
}

fn build_startup_context(is_child_flag: bool, user_args: &[String]) -> StartupContext {
    let in_wt_session = env::var("WT_SESSION")
        .ok()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let disabled_by_env = is_truthy_env(env::var(WT_DISABLE_ENV).ok());
    let ctx_partial = StartupContext {
        in_wt_session,
        is_child_flag,
        disabled_by_env,
        preexisting_wt_at_entry: false,
        wt_command: None,
    };
    let probe_decision = decide_wt_startup(&ctx_partial, user_args);
    if matches!(probe_decision, StartupDecision::RunHere)
        && (!is_host_serve_args(user_args) || in_wt_session || is_child_flag || disabled_by_env)
    {
        return ctx_partial;
    }

    // Snapshot pre-existing WT processes BEFORE anything in our startup runs.
    // Only WT instances whose creation time predates our own process count.
    let preexisting = preexisting_wt_at_entry();
    let wt_command = if preexisting { find_wt_exe() } else { None };
    StartupContext {
        preexisting_wt_at_entry: preexisting,
        wt_command,
        ..ctx_partial
    }
}

pub fn maybe_rehost_into_wt(user_args: &[String]) -> bool {
    if !is_host_serve_args(user_args) {
        return false;
    }
    let is_child_flag = user_args.iter().any(|a| a == WT_CHILD_FLAG);
    let ctx = build_startup_context(is_child_flag, user_args);
    let wt_command = match decide_wt_startup(&ctx, user_args) {
        StartupDecision::RunHere => return false,
        StartupDecision::SpawnIntoWt { wt_command } => wt_command,
    };

    let exe = match env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[ego-bridge] cannot resolve current exe path for WT tab: {e}");
            return false;
        }
    };
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let wt_args = build_wt_new_tab_args(&exe, &cwd, user_args);

    match try_spawn_wt_new_tab(&wt_command, &wt_args) {
        Ok(()) => {
            eprintln!(
                "[ego-bridge] opened a tab in an existing Windows Terminal window; exiting this console."
            );
            true
        }
        Err(msg) => {
            eprintln!(
                "[ego-bridge] failed to open a Windows Terminal tab ({msg}); continuing in the current console."
            );
            false
        }
    }
}

fn try_spawn_wt_new_tab(wt_command: &Path, args: &[String]) -> Result<(), String> {
    let mut child = Command::new(wt_command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn {} failed: {e}", wt_command.display()))?;

    let deadline = Instant::now() + Duration::from_millis(WT_SPAWN_TIMEOUT_MS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("wt exited with status {status}")),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("timed out waiting for wt.exe to hand off the tab".to_string());
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("failed to poll wt.exe status: {e}")),
        }
    }
}

fn find_wt_exe() -> Option<PathBuf> {
    if let Some(custom) = env::var_os(WT_PATH_OVERRIDE_ENV)
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return custom.exists().then_some(custom);
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("wt.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        let fallback = PathBuf::from(local)
            .join("Microsoft")
            .join("WindowsApps")
            .join("wt.exe");
        if fallback.exists() {
            return Some(fallback);
        }
    }
    None
}

#[cfg(windows)]
fn preexisting_wt_at_entry() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                if !self.0.is_null() {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn creation_time(h: HANDLE) -> Option<u64> {
        unsafe {
            let mut ct = std::mem::zeroed::<FILETIME>();
            let mut et = std::mem::zeroed::<FILETIME>();
            let mut kt = std::mem::zeroed::<FILETIME>();
            let mut ut = std::mem::zeroed::<FILETIME>();
            if GetProcessTimes(h, &mut ct, &mut et, &mut kt, &mut ut) == 0 {
                return None;
            }
            Some(((ct.dwHighDateTime as u64) << 32) | u64::from(ct.dwLowDateTime))
        }
    }

    unsafe {
        let self_start = match creation_time(GetCurrentProcess()) {
            Some(t) => t,
            None => return false,
        };
        let snap = HandleGuard(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0));
        if snap.0.is_null() || snap.0 == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap.0, &mut entry) == 0 {
            return false;
        }
        loop {
            if entry.th32ProcessID != std::process::id() {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if name.eq_ignore_ascii_case(WT_PROCESS_NAME) {
                    let proc = HandleGuard(OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION,
                        0,
                        entry.th32ProcessID,
                    ));
                    if !proc.0.is_null()
                        && let Some(wt_start) = creation_time(proc.0)
                        && wt_start < self_start
                    {
                        return true;
                    }
                }
            }
            if Process32NextW(snap.0, &mut entry) == 0 {
                break;
            }
        }
        false
    }
}

#[cfg(not(windows))]
fn preexisting_wt_at_entry() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_ctx() -> StartupContext {
        StartupContext {
            in_wt_session: false,
            is_child_flag: false,
            disabled_by_env: false,
            preexisting_wt_at_entry: true,
            wt_command: Some(PathBuf::from(r"C:\WindowsApps\wt.exe")),
        }
    }

    #[test]
    fn opens_new_tab_only_when_wt_already_existed_before_entry() {
        assert_eq!(
            decide_wt_startup(&base_ctx(), &[]),
            StartupDecision::SpawnIntoWt {
                wt_command: PathBuf::from(r"C:\WindowsApps\wt.exe")
            }
        );
        let serve_args = vec![
            "serve".to_owned(),
            "--listen".to_owned(),
            "127.0.0.1:8787".to_owned(),
        ];
        assert!(matches!(
            decide_wt_startup(&base_ctx(), &serve_args),
            StartupDecision::SpawnIntoWt { .. }
        ));
    }

    #[test]
    fn non_server_and_meta_invocations_never_rehost() {
        for args in [
            vec!["token", "list"],
            vec!["connect", "--url", "http://x"],
            vec!["client", "--help"],
            vec!["service", "install"],
            vec!["--help"],
            vec!["-h"],
            vec!["--version"],
            vec!["-V"],
            vec!["serve", "--help"],
            vec!["serve", "-h"],
            vec!["serve", "--version"],
            vec!["--config", "c.yaml", "serve", "--help"],
        ] {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(
                decide_wt_startup(&base_ctx(), &owned),
                StartupDecision::RunHere,
                "must not rehost {args:?}"
            );
        }
        for args in [
            vec!["--config".to_owned(), "custom.yaml".to_owned()],
            vec!["--config=custom.yaml".to_owned(), "serve".to_owned()],
            vec![
                "serve".to_owned(),
                "--config".to_owned(),
                "c.yaml".to_owned(),
            ],
        ] {
            assert!(is_host_serve_args(&args), "expected serve args: {args:?}");
        }
    }

    #[test]
    fn does_not_rehost_when_no_wt_at_entry_even_if_wt_appears_later() {
        let mut ctx = base_ctx();
        ctx.preexisting_wt_at_entry = false;
        assert_eq!(decide_wt_startup(&ctx, &[]), StartupDecision::RunHere);
    }

    #[test]
    fn never_loops_inside_wt_or_its_own_child_tab() {
        let mut inside = base_ctx();
        inside.in_wt_session = true;
        assert_eq!(decide_wt_startup(&inside, &[]), StartupDecision::RunHere);

        let mut child = base_ctx();
        child.is_child_flag = true;
        assert_eq!(decide_wt_startup(&child, &[]), StartupDecision::RunHere);
    }

    #[test]
    fn honors_disable_flag_and_missing_wt_binary() {
        let mut disabled = base_ctx();
        disabled.disabled_by_env = true;
        assert_eq!(decide_wt_startup(&disabled, &[]), StartupDecision::RunHere);

        let mut no_wt_cmd = base_ctx();
        no_wt_cmd.wt_command = None;
        assert_eq!(decide_wt_startup(&no_wt_cmd, &[]), StartupDecision::RunHere);
    }

    #[test]
    fn new_tab_args_forward_user_flags_and_append_marker_once() {
        let args = build_wt_new_tab_args(
            Path::new(r"C:\My Tools\ego-bridge.exe"),
            Path::new(r"C:\Work Dir"),
            &["--rotate-token".to_string(), WT_CHILD_FLAG.to_string()],
        );
        assert_eq!(&args[0..3], ["-w", "last", "new-tab"]);
        assert!(args.windows(2).any(|w| w == ["--title", "ego-bridge"]));
        assert!(args.iter().any(|a| a == "--inheritEnvironment"));
        assert!(args.windows(2).any(|w| w == ["-d", r"C:\Work Dir"]));
        assert_eq!(args[8], r"C:\My Tools\ego-bridge.exe");
        assert!(args.contains(&"--rotate-token".to_string()));
        assert_eq!(args.iter().filter(|a| *a == WT_CHILD_FLAG).count(), 1);
        assert_eq!(args.last(), Some(&WT_CHILD_FLAG.to_string()));
    }

    #[test]
    fn truthy_env_parser_handles_flags() {
        assert!(is_truthy_env(Some("1".into())));
        assert!(is_truthy_env(Some("yes".into())));
        assert!(!is_truthy_env(Some("0".into())));
        assert!(!is_truthy_env(Some("false".into())));
        assert!(!is_truthy_env(Some("  ".into())));
        assert!(!is_truthy_env(None));
    }
}
