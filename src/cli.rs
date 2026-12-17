use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

static ACTIVE_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

pub struct RunConfig {
    pub phone: Option<String>,
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub pid_file: PathBuf,
    pub log_file: PathBuf,
    pub memory_monitor: bool,
    pub daemon: bool,
    pub daemon_child: bool,
    pub no_autostart: bool,
    pub workdir: PathBuf,
}

pub struct StopConfig {
    pub pid_file: PathBuf,
    pub force: bool,
    pub timeout_secs: u64,
}

pub struct RestartConfig {
    pub phone_override: Option<Option<String>>,
    pub data_dir: Option<PathBuf>,
    pub db_path: Option<PathBuf>,
    pub pid_file: PathBuf,
    pub log_file: Option<PathBuf>,
    pub memory_override: Option<bool>,
    pub foreground: bool,
    pub force: bool,
    pub no_autostart: bool,
    pub timeout_secs: u64,
}

pub struct StatusConfig {
    pub pid_file: PathBuf,
}

pub struct LogsConfig {
    pub data_dir: PathBuf,
    pub pid_file: PathBuf,
    pub log_file: Option<PathBuf>,
    pub lines: usize,
    pub follow: bool,
}

pub struct UpdateConfig {
    pub data_dir: PathBuf,
    pub pid_file: PathBuf,
    pub check_only: bool,
    pub force: bool,
    pub restart: bool,
}

pub struct LogoutConfig {
    pub data_dir: PathBuf,
    pub db_path: Option<PathBuf>,
    pub pid_file: PathBuf,
    pub yes: bool,
    pub force: bool,
    pub timeout_secs: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutostartAction {
    Enable,
    Disable,
    Status,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutostartMethod {
    Auto,
    Systemd,
    UserSystemd,
    Cron,
    TermuxBoot,
}

pub struct AutostartConfig {
    pub action: AutostartAction,
    pub method: AutostartMethod,
    pub service_name: String,
    pub phone_override: Option<Option<String>>,
    pub data_dir: Option<PathBuf>,
    pub db_path: Option<PathBuf>,
    pub pid_file: Option<PathBuf>,
    pub log_file: Option<PathBuf>,
    pub memory_override: Option<bool>,
}

pub enum CliAction {
    Run(RunConfig),
    Stop(StopConfig),
    Restart(RestartConfig),
    Status(StatusConfig),
    Logs(LogsConfig),
    Update(UpdateConfig),
    Logout(LogoutConfig),
    Autostart(AutostartConfig),
    Help(Option<String>),
    Version,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SavedState {
    phone: Option<String>,
    data_dir: Option<PathBuf>,
    db_path: Option<PathBuf>,
    log_path: Option<PathBuf>,
    memory_monitor: bool,
    daemon: bool,
    workdir: Option<PathBuf>,
    started_at: Option<u64>,
    exe_name: Option<String>,
}

pub struct PidGuard {
    path: PathBuf,
    pid: u32,
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        if read_pid_file(&self.path) == Some(self.pid) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub fn invoked_bin_name() -> String {
    std::env::args_os()
        .next()
        .and_then(|s| {
            Path::new(&s)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "wabot".to_string())
}

pub fn clean_phone_digits(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

pub fn resolve_data_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(dir) = explicit {
        return absolutize_path(dir);
    }
    if let Some(env_dir) = std::env::var_os("WA_DATA_DIR").filter(|v| !v.is_empty()) {
        return absolutize_path(Path::new(&env_dir));
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return absolutize_path(Path::new(&xdg)).join("wabot");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".local").join("share").join("wabot");
    }
    absolutize_path(Path::new("wabot-data"))
}

pub fn set_active_data_dir(path: &Path) {
    let abs = absolutize_path(path);
    let _ = fs::create_dir_all(&abs);
    let _ = ACTIVE_DATA_DIR.set(abs);
}

pub fn active_data_dir() -> PathBuf {
    ACTIVE_DATA_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| resolve_data_dir(None))
}

pub fn data_file(name: &str) -> PathBuf {
    let dir = active_data_dir();
    let _ = fs::create_dir_all(&dir);
    dir.join(name)
}

fn default_db_path(data_dir: &Path) -> PathBuf {
    std::env::var_os("WA_DB")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map(|p| absolutize_path(&p))
        .unwrap_or_else(|| data_dir.join("whatsapp.db"))
}

fn default_pid_path(data_dir: &Path) -> PathBuf {
    std::env::var_os("WA_PID_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map(|p| absolutize_path(&p))
        .unwrap_or_else(|| data_dir.join("wabot.pid"))
}

fn default_log_path(data_dir: &Path) -> PathBuf {
    std::env::var_os("WA_LOG_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map(|p| absolutize_path(&p))
        .unwrap_or_else(|| data_dir.join("wabot.log"))
}

fn default_phone_env() -> Option<String> {
    std::env::var("WA_PHONE")
        .ok()
        .and_then(|v| clean_phone_digits(&v))
}

fn current_workdir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        current_workdir().join(path)
    }
}

fn state_path_for(pid_path: &Path) -> PathBuf {
    let abs = absolutize_path(pid_path);
    if abs.extension().and_then(|e| e.to_str()) == Some("pid") {
        abs.with_extension("state.json")
    } else {
        let mut s = OsString::from(abs.as_os_str());
        s.push(".state.json");
        PathBuf::from(s)
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn next_flag_value(
    flag: &str,
    inline: Option<String>,
    args: &mut std::iter::Peekable<std::vec::IntoIter<String>>,
) -> Result<String, String> {
    if let Some(v) = inline {
        if v.is_empty() {
            return Err(format!("Nilai untuk flag '{flag}' tidak boleh kosong."));
        }
        return Ok(v);
    }
    match args.next() {
        Some(v) if !v.is_empty() => Ok(v),
        _ => Err(format!("Flag '{flag}' membutuhkan nilai argumen.")),
    }
}

fn split_flag(arg: &str) -> (&str, Option<String>) {
    if arg.starts_with("--") {
        if let Some((k, v)) = arg.split_once('=') {
            return (k, Some(v.to_string()));
        }
    }
    (arg, None)
}

pub fn parse_args_from<I>(raw_args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = String>,
{
    let args: Vec<String> = raw_args.into_iter().collect();
    if args.is_empty() {
        return parse_run_flags(&[], false);
    }

    let first = args[0].as_str();
    match first {
        "-h" | "--help" => Ok(CliAction::Help(None)),
        "-V" | "--version" | "version" => {
            if args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
                Ok(CliAction::Help(Some("version".to_string())))
            } else {
                Ok(CliAction::Version)
            }
        }
        "help" => {
            let topic = args.get(1).map(|s| s.to_lowercase());
            Ok(CliAction::Help(topic))
        }
        "run" | "up" | "serve" => {
            if args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
                return Ok(CliAction::Help(Some("run".to_string())));
            }
            parse_run_flags(&args[1..], false)
        }
        "start" => {
            if args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
                return Ok(CliAction::Help(Some("start".to_string())));
            }
            parse_run_flags(&args[1..], true)
        }
        "stop" => {
            if args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
                return Ok(CliAction::Help(Some("stop".to_string())));
            }
            parse_stop_flags(&args[1..])
        }
        "restart" => {
            if args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
                return Ok(CliAction::Help(Some("restart".to_string())));
            }
            parse_restart_flags(&args[1..])
        }
        "status" | "info" | "ps" => {
            if args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
                return Ok(CliAction::Help(Some("status".to_string())));
            }
            parse_status_flags(&args[1..])
        }
        "logs" | "log" => {
            if args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
                return Ok(CliAction::Help(Some("logs".to_string())));
            }
            parse_logs_flags(&args[1..])
        }
        "update" | "upgrade" | "self-update" => {
            if args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
                return Ok(CliAction::Help(Some("update".to_string())));
            }
            parse_update_flags(&args[1..])
        }
        "logout" | "unpair" => {
            if args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
                return Ok(CliAction::Help(Some("logout".to_string())));
            }
            parse_logout_flags(&args[1..])
        }
        "autostart" | "boot" | "service" => {
            if args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
                return Ok(CliAction::Help(Some("autostart".to_string())));
            }
            parse_autostart_flags(&args[1..])
        }
        _ if first.starts_with('-') => {
            // Kompatibilitas mundur: `wa-bot --phone 628xxx -m` berjalan sebagai `run`
            parse_run_flags(&args, false)
        }
        other => Err(format!(
            "Perintah tidak dikenal: '{other}'. Jalankan '{} --help' untuk daftar perintah.",
            invoked_bin_name()
        )),
    }
}

fn parse_run_flags(slice: &[String], default_daemon: bool) -> Result<CliAction, String> {
    let mut phone = default_phone_env();
    let mut data_dir_opt: Option<PathBuf> = None;
    let mut db_path_opt: Option<PathBuf> = None;
    let mut pid_file_opt: Option<PathBuf> = None;
    let mut log_file_opt: Option<PathBuf> = None;
    let mut memory_monitor = false;
    let mut daemon = default_daemon;
    let mut daemon_child = false;
    let mut no_autostart = false;

    let mut iter = slice.to_vec().into_iter().peekable();
    while let Some(raw) = iter.next() {
        let (flag, inline) = split_flag(&raw);
        match flag {
            "-p" | "--phone" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                let cleaned = clean_phone_digits(&val)
                    .ok_or_else(|| format!("Nomor telepon tidak valid: '{val}'"))?;
                phone = Some(cleaned);
            }
            "--data-dir" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                data_dir_opt = Some(PathBuf::from(val));
            }
            "--db" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                db_path_opt = Some(absolutize_path(Path::new(&val)));
            }
            "--pid-file" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                pid_file_opt = Some(absolutize_path(Path::new(&val)));
            }
            "--log-file" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                log_file_opt = Some(absolutize_path(Path::new(&val)));
            }
            "-m" | "--memory" | "-mem" => {
                memory_monitor = true;
            }
            "--no-memory" => {
                memory_monitor = false;
            }
            "-d" | "--daemon" | "--background" => {
                daemon = true;
            }
            "-f" | "--foreground" => {
                daemon = false;
            }
            "--no-autostart" => {
                no_autostart = true;
            }
            "--daemon-child" => {
                daemon = false;
                daemon_child = true;
                no_autostart = true;
            }
            other => {
                return Err(format!("Opsi tidak dikenal untuk run/start: '{other}'"));
            }
        }
    }

    let data_dir = resolve_data_dir(data_dir_opt.as_deref());
    let db_path = db_path_opt.unwrap_or_else(|| default_db_path(&data_dir));
    let pid_file = pid_file_opt.unwrap_or_else(|| default_pid_path(&data_dir));
    let log_file = log_file_opt.unwrap_or_else(|| default_log_path(&data_dir));

    Ok(CliAction::Run(RunConfig {
        phone,
        data_dir,
        db_path,
        pid_file,
        log_file,
        memory_monitor,
        daemon,
        daemon_child,
        no_autostart,
        workdir: current_workdir(),
    }))
}

fn parse_stop_flags(slice: &[String]) -> Result<CliAction, String> {
    let mut data_dir_opt: Option<PathBuf> = None;
    let mut pid_file_opt: Option<PathBuf> = None;
    let mut force = false;
    let mut timeout_secs = 10u64;

    let mut iter = slice.to_vec().into_iter().peekable();
    while let Some(raw) = iter.next() {
        let (flag, inline) = split_flag(&raw);
        match flag {
            "--data-dir" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                data_dir_opt = Some(PathBuf::from(val));
            }
            "--pid-file" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                pid_file_opt = Some(absolutize_path(Path::new(&val)));
            }
            "-f" | "--force" | "-9" => {
                force = true;
            }
            "--timeout" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                timeout_secs = val
                    .parse::<u64>()
                    .map_err(|_| format!("Nilai timeout tidak valid: '{val}'"))?;
            }
            other => {
                return Err(format!("Opsi tidak dikenal untuk stop: '{other}'"));
            }
        }
    }

    let data_dir = resolve_data_dir(data_dir_opt.as_deref());
    let pid_file = pid_file_opt.unwrap_or_else(|| default_pid_path(&data_dir));

    Ok(CliAction::Stop(StopConfig {
        pid_file,
        force,
        timeout_secs,
    }))
}

fn parse_restart_flags(slice: &[String]) -> Result<CliAction, String> {
    let mut phone_override: Option<Option<String>> = None;
    let mut data_dir_opt: Option<PathBuf> = None;
    let mut db_path = None;
    let mut pid_file_opt: Option<PathBuf> = None;
    let mut log_file = None;
    let mut memory_override = None;
    let mut foreground = false;
    let mut force = false;
    let mut no_autostart = false;
    let mut timeout_secs = 10u64;

    let mut iter = slice.to_vec().into_iter().peekable();
    while let Some(raw) = iter.next() {
        let (flag, inline) = split_flag(&raw);
        match flag {
            "-p" | "--phone" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                let cleaned = clean_phone_digits(&val)
                    .ok_or_else(|| format!("Nomor telepon tidak valid: '{val}'"))?;
                phone_override = Some(Some(cleaned));
            }
            "--no-phone" => {
                phone_override = Some(None);
            }
            "--data-dir" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                data_dir_opt = Some(absolutize_path(Path::new(&val)));
            }
            "--db" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                db_path = Some(absolutize_path(Path::new(&val)));
            }
            "--pid-file" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                pid_file_opt = Some(absolutize_path(Path::new(&val)));
            }
            "--log-file" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                log_file = Some(absolutize_path(Path::new(&val)));
            }
            "-m" | "--memory" | "-mem" => {
                memory_override = Some(true);
            }
            "--no-memory" => {
                memory_override = Some(false);
            }
            "-d" | "--daemon" | "--background" => {
                foreground = false;
            }
            "-f" | "--foreground" => {
                foreground = true;
            }
            "--no-autostart" => {
                no_autostart = true;
            }
            "--force" => {
                force = true;
            }
            "--timeout" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                timeout_secs = val
                    .parse::<u64>()
                    .map_err(|_| format!("Nilai timeout tidak valid: '{val}'"))?;
            }
            other => {
                return Err(format!("Opsi tidak dikenal untuk restart: '{other}'"));
            }
        }
    }

    let resolved_dir = resolve_data_dir(data_dir_opt.as_deref());
    let pid_file = pid_file_opt.unwrap_or_else(|| default_pid_path(&resolved_dir));

    Ok(CliAction::Restart(RestartConfig {
        phone_override,
        data_dir: data_dir_opt,
        db_path,
        pid_file,
        log_file,
        memory_override,
        foreground,
        force,
        no_autostart,
        timeout_secs,
    }))
}

fn parse_status_flags(slice: &[String]) -> Result<CliAction, String> {
    let mut data_dir_opt: Option<PathBuf> = None;
    let mut pid_file_opt: Option<PathBuf> = None;
    let mut iter = slice.to_vec().into_iter().peekable();
    while let Some(raw) = iter.next() {
        let (flag, inline) = split_flag(&raw);
        match flag {
            "--data-dir" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                data_dir_opt = Some(PathBuf::from(val));
            }
            "--pid-file" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                pid_file_opt = Some(absolutize_path(Path::new(&val)));
            }
            other => {
                return Err(format!("Opsi tidak dikenal untuk status: '{other}'"));
            }
        }
    }
    let data_dir = resolve_data_dir(data_dir_opt.as_deref());
    let pid_file = pid_file_opt.unwrap_or_else(|| default_pid_path(&data_dir));
    Ok(CliAction::Status(StatusConfig { pid_file }))
}

fn parse_logs_flags(slice: &[String]) -> Result<CliAction, String> {
    let mut data_dir_opt: Option<PathBuf> = None;
    let mut pid_file_opt: Option<PathBuf> = None;
    let mut log_file = None;
    let mut lines = 50usize;
    let mut follow = false;

    let mut iter = slice.to_vec().into_iter().peekable();
    while let Some(raw) = iter.next() {
        let (flag, inline) = split_flag(&raw);
        match flag {
            "--data-dir" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                data_dir_opt = Some(PathBuf::from(val));
            }
            "--pid-file" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                pid_file_opt = Some(absolutize_path(Path::new(&val)));
            }
            "--log-file" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                log_file = Some(absolutize_path(Path::new(&val)));
            }
            "-n" | "--lines" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                lines = val
                    .parse::<usize>()
                    .map_err(|_| format!("Jumlah baris tidak valid: '{val}'"))?;
            }
            "-f" | "--follow" => {
                follow = true;
            }
            other => {
                return Err(format!("Opsi tidak dikenal untuk logs: '{other}'"));
            }
        }
    }

    let data_dir = resolve_data_dir(data_dir_opt.as_deref());
    let pid_file = pid_file_opt.unwrap_or_else(|| default_pid_path(&data_dir));

    Ok(CliAction::Logs(LogsConfig {
        data_dir,
        pid_file,
        log_file,
        lines,
        follow,
    }))
}

fn parse_update_flags(slice: &[String]) -> Result<CliAction, String> {
    let mut data_dir_opt: Option<PathBuf> = None;
    let mut pid_file_opt: Option<PathBuf> = None;
    let mut check_only = false;
    let mut force = false;
    let mut restart = false;

    let mut iter = slice.to_vec().into_iter().peekable();
    while let Some(raw) = iter.next() {
        let (flag, inline) = split_flag(&raw);
        match flag {
            "--data-dir" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                data_dir_opt = Some(PathBuf::from(val));
            }
            "--pid-file" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                pid_file_opt = Some(absolutize_path(Path::new(&val)));
            }
            "-c" | "--check" => {
                check_only = true;
            }
            "-f" | "--force" => {
                force = true;
            }
            "-r" | "--restart" => {
                restart = true;
            }
            other => {
                return Err(format!("Opsi tidak dikenal untuk update: '{other}'"));
            }
        }
    }

    let data_dir = resolve_data_dir(data_dir_opt.as_deref());
    let pid_file = pid_file_opt.unwrap_or_else(|| default_pid_path(&data_dir));

    Ok(CliAction::Update(UpdateConfig {
        data_dir,
        pid_file,
        check_only,
        force,
        restart,
    }))
}

fn parse_logout_flags(slice: &[String]) -> Result<CliAction, String> {
    let mut data_dir_opt: Option<PathBuf> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut pid_file_opt: Option<PathBuf> = None;
    let mut yes = false;
    let mut force = false;
    let mut timeout_secs = 10u64;

    let mut iter = slice.to_vec().into_iter().peekable();
    while let Some(raw) = iter.next() {
        let (flag, inline) = split_flag(&raw);
        match flag {
            "--data-dir" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                data_dir_opt = Some(PathBuf::from(val));
            }
            "--db" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                db_path = Some(absolutize_path(Path::new(&val)));
            }
            "--pid-file" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                pid_file_opt = Some(absolutize_path(Path::new(&val)));
            }
            "-y" | "--yes" => {
                yes = true;
            }
            "-f" | "--force" => {
                force = true;
                yes = true;
            }
            "--timeout" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                timeout_secs = val
                    .parse::<u64>()
                    .map_err(|_| format!("Nilai timeout tidak valid: '{val}'"))?;
            }
            other => {
                return Err(format!("Opsi tidak dikenal untuk logout: '{other}'"));
            }
        }
    }

    let data_dir = resolve_data_dir(data_dir_opt.as_deref());
    let pid_file = pid_file_opt.unwrap_or_else(|| default_pid_path(&data_dir));

    Ok(CliAction::Logout(LogoutConfig {
        data_dir,
        db_path,
        pid_file,
        yes,
        force,
        timeout_secs,
    }))
}

fn sanitize_service_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().strip_suffix(".service").unwrap_or(raw.trim());
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
    {
        return Err(format!(
            "Nama service tidak valid: '{raw}'. Gunakan huruf, angka, '-', '_', '.', atau '@'."
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_autostart_flags(slice: &[String]) -> Result<CliAction, String> {
    let mut action: Option<AutostartAction> = None;
    let mut method = AutostartMethod::Auto;
    let mut service_name = "wa-bot".to_string();
    let mut phone_override: Option<Option<String>> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut pid_file: Option<PathBuf> = None;
    let mut log_file: Option<PathBuf> = None;
    let mut memory_override: Option<bool> = None;

    let mut iter = slice.to_vec().into_iter().peekable();
    while let Some(raw) = iter.next() {
        let (flag, inline) = split_flag(&raw);
        match flag {
            "on" | "enable" | "install" | "start" => {
                action = Some(AutostartAction::Enable);
            }
            "off" | "disable" | "uninstall" | "remove" | "stop" => {
                action = Some(AutostartAction::Disable);
            }
            "status" | "info" | "check" => {
                action = Some(AutostartAction::Status);
            }
            "--systemd" => {
                method = AutostartMethod::Systemd;
            }
            "--user" | "--user-systemd" => {
                method = AutostartMethod::UserSystemd;
            }
            "--cron" => {
                method = AutostartMethod::Cron;
            }
            "--termux" => {
                method = AutostartMethod::TermuxBoot;
            }
            "--method" => {
                let val = next_flag_value(flag, inline, &mut iter)?.to_lowercase();
                method = match val.as_str() {
                    "auto" => AutostartMethod::Auto,
                    "systemd" | "system" => AutostartMethod::Systemd,
                    "user" | "user-systemd" | "systemd-user" => AutostartMethod::UserSystemd,
                    "cron" | "crontab" => AutostartMethod::Cron,
                    "termux" | "termux-boot" => AutostartMethod::TermuxBoot,
                    other => {
                        return Err(format!(
                            "Metode autostart tidak dikenal: '{other}'. Pilihan: auto, systemd, user, cron, termux."
                        ));
                    }
                };
            }
            "--name" | "--service" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                service_name = sanitize_service_name(&val)?;
            }
            "-p" | "--phone" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                let cleaned = clean_phone_digits(&val)
                    .ok_or_else(|| format!("Nomor telepon tidak valid: '{val}'"))?;
                phone_override = Some(Some(cleaned));
            }
            "--no-phone" => {
                phone_override = Some(None);
            }
            "--data-dir" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                data_dir = Some(absolutize_path(Path::new(&val)));
            }
            "--db" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                db_path = Some(absolutize_path(Path::new(&val)));
            }
            "--pid-file" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                pid_file = Some(absolutize_path(Path::new(&val)));
            }
            "--log-file" => {
                let val = next_flag_value(flag, inline, &mut iter)?;
                log_file = Some(absolutize_path(Path::new(&val)));
            }
            "-m" | "--memory" | "-mem" => {
                memory_override = Some(true);
            }
            "--no-memory" => {
                memory_override = Some(false);
            }
            other => {
                return Err(format!("Opsi/subperintah tidak dikenal untuk autostart: '{other}'"));
            }
        }
    }

    Ok(CliAction::Autostart(AutostartConfig {
        action: action.unwrap_or(AutostartAction::Status),
        method,
        service_name,
        phone_override,
        data_dir,
        db_path,
        pid_file,
        log_file,
        memory_override,
    }))
}

pub fn print_help(topic: Option<&str>) {
    let bin = invoked_bin_name();
    let version = env!("CARGO_PKG_VERSION");
    let sha = crate::commands::autoupdate::BUILD_SHA;
    let short_sha = if sha.len() >= 7 { &sha[..7] } else { sha };

    match topic {
        Some("run") | Some("start") | Some("up") | Some("serve") => {
            println!(
                "{bin} {version} ({short_sha})\n\n\
                 PENGGUNAAN:\n\
                   {bin} run [OPSI]     Jalankan bot (default: foreground, tambah -d untuk daemon)\n\
                   {bin} start [OPSI]   Jalankan bot di background (daemon)\n\n\
                 OPSI:\n\
                   -p, --phone <NOMOR>    Nomor WhatsApp untuk pairing code (atau env WA_PHONE)\n\
                       --data-dir <PATH>  Folder data persisten (default: ~/.local/share/wabot)\n\
                       --db <PATH>        Path file SQLite sesi (default: <data-dir>/whatsapp.db)\n\
                       --pid-file <PATH>  Path file PID (default: <data-dir>/wabot.pid)\n\
                       --log-file <PATH>  Path file log daemon (default: <data-dir>/wabot.log)\n\
                   -m, --memory           Aktifkan monitor penggunaan RAM realtime\n\
                   -d, --daemon           Jalankan di background (auto-start saat reboot aktif default)\n\
                   -f, --foreground       Jalankan di foreground\n\
                       --no-autostart     Jangan pasang auto-start saat reboot secara otomatis\n\
                   -h, --help             Tampilkan bantuan ini"
            );
        }
        Some("stop") => {
            println!(
                "{bin} {version} ({short_sha})\n\n\
                 PENGGUNAAN:\n\
                   {bin} stop [OPSI]\n\n\
                 OPSI:\n\
                       --data-dir <PATH>  Folder data persisten (default: ~/.local/share/wabot)\n\
                       --pid-file <PATH>  Path file PID target (default: <data-dir>/wabot.pid)\n\
                       --timeout <DETIK>  Batas tunggu graceful shutdown sebelum SIGKILL (default: 10)\n\
                   -f, --force            Langsung hentikan paksa dengan SIGKILL\n\
                   -h, --help             Tampilkan bantuan ini"
            );
        }
        Some("restart") => {
            println!(
                "{bin} {version} ({short_sha})\n\n\
                 PENGGUNAAN:\n\
                   {bin} restart [OPSI]\n\n\
                 DESKRIPSI:\n\
                   Menghentikan proses bot yang sedang berjalan lalu menjalankannya kembali\n\
                   dengan konfigurasi terakhir (nomor pairing, DB, log, monitor RAM).\n\n\
                 OPSI:\n\
                   -p, --phone <NOMOR>    Override nomor pairing code\n\
                       --no-phone         Hapus nomor pairing dari konfigurasi restart\n\
                       --data-dir <PATH>  Folder data persisten (default: ~/.local/share/wabot)\n\
                       --db <PATH>        Override path database SQLite\n\
                       --pid-file <PATH>  Path file PID (default: <data-dir>/wabot.pid)\n\
                       --log-file <PATH>  Override path file log daemon\n\
                   -m, --memory           Aktifkan monitor RAM\n\
                       --no-memory        Nonaktifkan monitor RAM\n\
                   -d, --daemon           Jalankan ulang di background (default)\n\
                   -f, --foreground       Jalankan ulang di foreground\n\
                       --no-autostart     Jangan pasang auto-start saat reboot secara otomatis\n\
                       --force            Paksa hentikan proses lama dengan SIGKILL\n\
                       --timeout <DETIK>  Batas tunggu stop proses lama (default: 10)\n\
                   -h, --help             Tampilkan bantuan ini"
            );
        }
        Some("status") | Some("info") | Some("ps") => {
            println!(
                "{bin} {version} ({short_sha})\n\n\
                 PENGGUNAAN:\n\
                   {bin} status [--data-dir <PATH>] [--pid-file <PATH>]"
            );
        }
        Some("logs") | Some("log") => {
            println!(
                "{bin} {version} ({short_sha})\n\n\
                 PENGGUNAAN:\n\
                   {bin} logs [OPSI]\n\n\
                 OPSI:\n\
                       --data-dir <PATH>  Folder data persisten (default: ~/.local/share/wabot)\n\
                       --log-file <PATH>  Path file log (default: dari state atau <data-dir>/wabot.log)\n\
                       --pid-file <PATH>  Path file PID (default: <data-dir>/wabot.pid)\n\
                   -n, --lines <JUMLAH>   Jumlah baris terakhir (default: 50)\n\
                   -f, --follow           Ikuti log secara realtime\n\
                   -h, --help             Tampilkan bantuan ini"
            );
        }
        Some("update") | Some("upgrade") | Some("self-update") => {
            println!(
                "{bin} {version} ({short_sha})\n\n\
                 PENGGUNAAN:\n\
                   {bin} update [OPSI]\n\n\
                 DESKRIPSI:\n\
                   Memeriksa dan memperbarui binary bot dari rilis terbaru di GitHub\n\
                   disertai verifikasi SHA-256 dan backup otomatis.\n\n\
                 OPSI:\n\
                   -c, --check            Hanya cek versi terbaru tanpa mengunduh/mengganti binary\n\
                   -f, --force            Paksa unduh dan pasang ulang meskipun versi sama\n\
                   -r, --restart          Otomatis restart bot jika sedang berjalan\n\
                       --data-dir <PATH>  Folder data persisten (default: ~/.local/share/wabot)\n\
                       --pid-file <PATH>  Path file PID (default: <data-dir>/wabot.pid)\n\
                   -h, --help             Tampilkan bantuan ini"
            );
        }
        Some("logout") | Some("unpair") => {
            println!(
                "{bin} {version} ({short_sha})\n\n\
                 PENGGUNAAN:\n\
                   {bin} logout [OPSI]\n\n\
                 DESKRIPSI:\n\
                   Menghentikan bot jika sedang berjalan lalu menghapus database sesi\n\
                   WhatsApp (whatsapp.db) agar bisa pairing ulang dari awal.\n\
                   Pengaturan bot (owner, grup, jadwal, skor game) tetap disimpan.\n\n\
                 OPSI:\n\
                   -y, --yes              Lewati konfirmasi interaktif\n\
                   -f, --force            Lewati konfirmasi & hentikan proses paksa (SIGKILL)\n\
                       --data-dir <PATH>  Folder data persisten (default: ~/.local/share/wabot)\n\
                       --db <PATH>        Override path file SQLite sesi yang dihapus\n\
                       --pid-file <PATH>  Path file PID (default: <data-dir>/wabot.pid)\n\
                       --timeout <DETIK>  Batas tunggu stop proses sebelum SIGKILL (default: 10)\n\
                   -h, --help             Tampilkan bantuan ini"
            );
        }
        Some("autostart") | Some("boot") | Some("service") => {
            println!(
                "{bin} {version} ({short_sha})\n\n\
                 PENGGUNAAN:\n\
                   {bin} autostart <on|off|status> [OPSI]\n\n\
                 DESKRIPSI:\n\
                   Memasang atau menghapus auto-start otomatis saat VPS reboot langsung\n\
                   dari binary (systemd service / cron @reboot / Termux:Boot).\n\n\
                 SUBPERINTAH:\n\
                   on / enable       Aktifkan auto-start saat boot & jalankan service\n\
                   off / disable     Hentikan & hapus auto-start\n\
                   status            Cek status auto-start yang terpasang (default)\n\n\
                 OPSI:\n\
                       --systemd          Paksa gunakan systemd system service (butuh sudo/root)\n\
                       --user             Gunakan systemd --user service\n\
                       --cron             Paksa gunakan cron @reboot\n\
                       --termux           Gunakan ~/.termux/boot/ (Termux Android)\n\
                       --name <NAMA>      Nama service systemd/tag (default: wa-bot)\n\
                       --data-dir <PATH>  Folder data persisten (default: ~/.local/share/wabot)\n\
                       --db <PATH>        Path file SQLite sesi\n\
                   -p, --phone <NOMOR>    Nomor WhatsApp untuk pairing code\n\
                   -m, --memory           Aktifkan monitor penggunaan RAM\n\
                   -h, --help             Tampilkan bantuan ini\n\n\
                 CONTOH:\n\
                   sudo {bin} autostart on\n\
                   {bin} autostart on\n\
                   {bin} autostart status\n\
                   sudo {bin} autostart off"
            );
        }
        _ => {
            println!(
                "{bin} {version} ({short_sha}) — WhatsApp Bot CLI\n\n\
                 PENGGUNAAN:\n\
                   {bin} <PERINTAH> [OPSI]\n\
                   {bin} [OPSI_RUN]          (tanpa perintah: sama dengan '{bin} run')\n\n\
                 PERINTAH:\n\
                   run        Jalankan bot (foreground, atau tambah -d untuk background)\n\
                   start      Jalankan bot di background (daemon)\n\
                   stop       Hentikan bot yang sedang berjalan\n\
                   restart    Restart bot (menghentikan lalu menyalakan ulang)\n\
                   autostart  Pasang/hapus auto-start otomatis saat VPS reboot\n\
                   logout     Hapus sesi WhatsApp agar bisa pairing ulang\n\
                   status     Cek status, PID, uptime, dan RAM bot\n\
                   logs       Lihat atau ikuti log bot daemon\n\
                   update     Cek atau perbarui binary bot ke rilis terbaru\n\
                   version    Tampilkan versi binary\n\
                   help       Tampilkan pesan bantuan ini\n\n\
                 CONTOH:\n\
                   {bin} run --phone 628123456789\n\
                   {bin} start --phone 628123456789 -m\n\
                   sudo {bin} autostart on\n\
                   {bin} status\n\
                   {bin} logs -f\n\
                   {bin} update --restart\n\
                   {bin} logout\n\
                   {bin} restart\n\
                   {bin} stop\n\n\
                 Jalankan '{bin} <PERINTAH> --help' untuk detail opsi tiap perintah."
            );
        }
    }
}

pub fn print_version() {
    let bin = invoked_bin_name();
    let version = env!("CARGO_PKG_VERSION");
    let sha = crate::commands::autoupdate::BUILD_SHA;
    println!("{bin} {version} (build: {sha})");
}

fn ensure_parent_dir(path: &Path) {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
}

fn read_pid_file(path: &Path) -> Option<u32> {
    let content = fs::read_to_string(path).ok()?;
    content.trim().parse::<u32>().ok().filter(|&p| p > 0)
}

fn write_pid_file(path: &Path, pid: u32) -> Result<(), String> {
    ensure_parent_dir(path);
    fs::write(path, format!("{pid}\n"))
        .map_err(|e| format!("Gagal menulis PID file {}: {e}", path.display()))
}

fn save_state(cfg: &RunConfig, pid: u32) {
    let st_path = state_path_for(&cfg.pid_file);
    ensure_parent_dir(&st_path);
    let exe_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    let val = serde_json::json!({
        "pid": pid,
        "phone": cfg.phone,
        "data_dir": cfg.data_dir.to_string_lossy(),
        "db_path": cfg.db_path.to_string_lossy(),
        "log_path": cfg.log_file.to_string_lossy(),
        "pid_path": cfg.pid_file.to_string_lossy(),
        "memory_monitor": cfg.memory_monitor,
        "daemon": cfg.daemon || cfg.daemon_child,
        "workdir": cfg.workdir.to_string_lossy(),
        "started_at": now_unix_secs(),
        "exe_name": exe_name,
    });
    if let Ok(json) = serde_json::to_string_pretty(&val) {
        let _ = fs::write(&st_path, json);
    }
}

fn load_state(pid_path: &Path) -> Option<SavedState> {
    let st_path = state_path_for(pid_path);
    let content = fs::read_to_string(st_path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&content).ok()?;
    Some(SavedState {
        phone: val.get("phone").and_then(|v| v.as_str()).map(|s| s.to_string()),
        data_dir: val.get("data_dir").and_then(|v| v.as_str()).map(PathBuf::from),
        db_path: val.get("db_path").and_then(|v| v.as_str()).map(PathBuf::from),
        log_path: val.get("log_path").and_then(|v| v.as_str()).map(PathBuf::from),
        memory_monitor: val
            .get("memory_monitor")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        daemon: val.get("daemon").and_then(|v| v.as_bool()).unwrap_or(false),
        workdir: val.get("workdir").and_then(|v| v.as_str()).map(PathBuf::from),
        started_at: val.get("started_at").and_then(|v| v.as_u64()),
        exe_name: val.get("exe_name").and_then(|v| v.as_str()).map(|s| s.to_string()),
    })
}

fn is_proc_zombie(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    if let Some(pos) = stat.rfind(')') {
        let rest = stat[pos + 1..].trim_start();
        return rest.starts_with('Z');
    }
    false
}

#[cfg(unix)]
fn is_raw_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if is_proc_zombie(pid) {
        return false;
    }
    let ret = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if ret == 0 {
        return true;
    }
    matches!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EPERM)
    )
}

#[cfg(not(unix))]
fn is_raw_pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists() && !is_proc_zombie(pid)
}

fn process_matches_bot(pid: u32, exe_hint: Option<&str>) -> bool {
    let cmdline_path = format!("/proc/{pid}/cmdline");
    if let Ok(bytes) = fs::read(&cmdline_path) {
        if !bytes.is_empty() {
            let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
            if text.contains("wa-bot") || text.contains("wabot") {
                return true;
            }
            if let Some(hint) = exe_hint {
                if !hint.is_empty() && text.contains(&hint.to_ascii_lowercase()) {
                    return true;
                }
            }
            let cur_name = std::env::current_exe()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()));
            if let Some(name) = cur_name {
                if text.contains(&name) {
                    return true;
                }
            }
            return false;
        }
    }
    // Jika /proc/<pid>/cmdline tidak tersedia/tidak terbaca, percayai status sinyal OS
    true
}

fn is_bot_pid_alive(pid: u32, exe_hint: Option<&str>) -> bool {
    is_raw_pid_alive(pid) && process_matches_bot(pid, exe_hint)
}

pub fn prepare_run_pid(cfg: &RunConfig) -> Result<PidGuard, String> {
    let self_pid = std::process::id();
    let state = load_state(&cfg.pid_file);
    let hint = state.as_ref().and_then(|s| s.exe_name.as_deref());

    if let Some(existing_pid) = read_pid_file(&cfg.pid_file) {
        if existing_pid != self_pid {
            if is_bot_pid_alive(existing_pid, hint) {
                let bin = invoked_bin_name();
                return Err(format!(
                    "Bot sudah berjalan (PID {existing_pid}). Gunakan '{bin} stop' atau '{bin} restart'."
                ));
            }
            let _ = fs::remove_file(&cfg.pid_file);
        }
    }

    write_pid_file(&cfg.pid_file, self_pid)?;
    save_state(cfg, self_pid);
    Ok(PidGuard {
        path: cfg.pid_file.clone(),
        pid: self_pid,
    })
}

fn read_tail_lines(path: &Path, count: usize) -> Vec<String> {
    if count == 0 {
        return Vec::new();
    }
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut ring = std::collections::VecDeque::with_capacity(count);
    for line in reader.lines().map_while(Result::ok) {
        if ring.len() == count {
            ring.pop_front();
        }
        ring.push_back(line);
    }
    ring.into_iter().collect()
}

pub fn start_daemon(cfg: &RunConfig) -> Result<(), String> {
    let state = load_state(&cfg.pid_file);
    let hint = state.as_ref().and_then(|s| s.exe_name.as_deref());

    if let Some(existing_pid) = read_pid_file(&cfg.pid_file) {
        if is_bot_pid_alive(existing_pid, hint) {
            let bin = invoked_bin_name();
            return Err(format!(
                "Bot sudah berjalan (PID {existing_pid}). Gunakan '{bin} stop' atau '{bin} restart'."
            ));
        }
        let _ = fs::remove_file(&cfg.pid_file);
    }

    let exe_path = std::env::current_exe()
        .map_err(|e| format!("Gagal mendapatkan path binary saat ini: {e}"))?;

    let _ = fs::create_dir_all(&cfg.data_dir);
    ensure_parent_dir(&cfg.db_path);
    ensure_parent_dir(&cfg.log_file);
    ensure_parent_dir(&cfg.pid_file);

    #[cfg(unix)]
    if !cfg.no_autostart && is_systemd_running() && is_root_user() {
        let service_name = "wa-bot";
        if is_systemd_service_active(service_name) {
            let bin = invoked_bin_name();
            return Err(format!(
                "Bot sudah berjalan sebagai systemd service ({service_name}.service). Gunakan '{bin} stop' atau '{bin} restart'."
            ));
        }
        if start_daemon_via_systemd(cfg, &exe_path, service_name)? {
            return Ok(());
        }
    }

    let log_stdout = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&cfg.log_file)
        .map_err(|e| format!("Gagal membuka log file {}: {e}", cfg.log_file.display()))?;
    let log_stderr = log_stdout
        .try_clone()
        .map_err(|e| format!("Gagal menduplikasi handle log file: {e}"))?;

    let mut cmd = Command::new(&exe_path);
    cmd.current_dir(&cfg.workdir)
        .arg("run")
        .arg("--daemon-child")
        .arg("--data-dir")
        .arg(&cfg.data_dir)
        .arg("--db")
        .arg(&cfg.db_path)
        .arg("--pid-file")
        .arg(&cfg.pid_file)
        .arg("--log-file")
        .arg(&cfg.log_file);

    if let Some(ref phone) = cfg.phone {
        cmd.arg("--phone").arg(phone);
    }
    if cfg.memory_monitor {
        cmd.arg("--memory");
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_stdout))
        .stderr(Stdio::from(log_stderr));

    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Gagal menjalankan proses daemon: {e}"))?;
    let child_pid = child.id();

    let deadline = Instant::now() + Duration::from_millis(1500);
    let min_wait = Instant::now() + Duration::from_millis(450);

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let tail = read_tail_lines(&cfg.log_file, 15);
                let mut msg = format!(
                    "Proses bot langsung berhenti saat startup (status: {status})."
                );
                if !tail.is_empty() {
                    msg.push_str("\nLog terakhir:\n");
                    for line in tail {
                        msg.push_str("  ");
                        msg.push_str(&line);
                        msg.push('\n');
                    }
                }
                return Err(msg);
            }
            Ok(None) => {}
            Err(e) => {
                return Err(format!("Gagal memeriksa status proses anak: {e}"));
            }
        }

        let now = Instant::now();
        if now >= min_wait && read_pid_file(&cfg.pid_file) == Some(child_pid) {
            break;
        }
        if now >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let autostart_label = if cfg.no_autostart {
        None
    } else {
        ensure_default_autostart_passive_inner(cfg, &exe_path, false)
    };

    let bin = invoked_bin_name();
    println!("[+] Bot berjalan di background.");
    println!("    PID      : {child_pid}");
    println!("    Data dir : {}", cfg.data_dir.display());
    println!("    Database : {}", cfg.db_path.display());
    println!("    PID file : {}", cfg.pid_file.display());
    println!("    Log file : {}", cfg.log_file.display());
    if let Some(label) = autostart_label {
        println!("    Autostart: AKTIF ({label})");
    }
    if let Some(ref phone) = cfg.phone {
        println!("    Pairing  : {phone} (cek '{bin} logs -f' untuk kode pairing)");
    } else {
        println!("    Log      : '{bin} logs -f'");
    }
    Ok(())
}

#[cfg(unix)]
fn send_signal(pid: u32, sig: libc::c_int) -> Result<(), String> {
    let ret = unsafe { libc::kill(pid as libc::pid_t, sig) };
    if ret == 0 {
        Ok(())
    } else {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(format!("Gagal mengirim sinyal ke PID {pid}: {err}"))
        }
    }
}

#[cfg(not(unix))]
fn send_signal(pid: u32, _sig: i32) -> Result<(), String> {
    Err(format!("Pengiriman sinyal ke PID {pid} hanya didukung di sistem Unix."))
}

pub fn stop_bot(cfg: &StopConfig) -> Result<bool, String> {
    let state = load_state(&cfg.pid_file);
    let hint = state.as_ref().and_then(|s| s.exe_name.as_deref());

    let Some(pid) = read_pid_file(&cfg.pid_file) else {
        println!(
            "Bot tidak sedang berjalan (PID file tidak ditemukan: {}).",
            cfg.pid_file.display()
        );
        return Ok(false);
    };

    if !is_bot_pid_alive(pid, hint) {
        let _ = fs::remove_file(&cfg.pid_file);
        println!(
            "Bot tidak sedang berjalan (PID file usang untuk PID {pid} telah dibersihkan)."
        );
        return Ok(false);
    }

    #[cfg(unix)]
    {
        if let Some((unit, is_user)) = systemd_unit_for_pid(pid) {
            if is_user {
                println!("Menghentikan bot systemd --user ({unit}, PID {pid})...");
                run_cmd_checked(Command::new("systemctl").args(["--user", "stop", &unit]))?;
            } else if is_root_user() {
                println!("Menghentikan bot systemd ({unit}, PID {pid})...");
                run_cmd_checked(Command::new("systemctl").args(["stop", &unit]))?;
            } else {
                let bin = invoked_bin_name();
                return Err(format!(
                    "Bot sedang dikelola systemd ({unit}). Hentikan dengan: sudo {bin} stop"
                ));
            }
        } else if cfg.force {
            println!("Menghentikan paksa bot (PID {pid}) dengan SIGKILL...");
            send_signal(pid, libc::SIGKILL)?;
        } else {
            println!("Menghentikan bot (PID {pid})...");
            send_signal(pid, libc::SIGTERM)?;
        }

        let wait_secs = if cfg.force { 3 } else { cfg.timeout_secs };
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        while is_raw_pid_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }

        if is_raw_pid_alive(pid) {
            if !cfg.force {
                println!(
                    "Graceful shutdown melewati batas {} detik, mengirim SIGKILL ke PID {pid}...",
                    cfg.timeout_secs
                );
                send_signal(pid, libc::SIGKILL)?;
                let kill_deadline = Instant::now() + Duration::from_secs(3);
                while is_raw_pid_alive(pid) && Instant::now() < kill_deadline {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            if is_raw_pid_alive(pid) {
                return Err(format!("Proses PID {pid} masih belum berhenti."));
            }
        }
    }

    #[cfg(not(unix))]
    {
        return Err("Perintah stop hanya didukung pada platform Unix/Linux/Termux.".to_string());
    }

    if read_pid_file(&cfg.pid_file) == Some(pid) {
        let _ = fs::remove_file(&cfg.pid_file);
    }
    println!("[+] Bot (PID {pid}) berhasil dihentikan.");
    Ok(true)
}

pub fn build_restart_run_config(cfg: &RestartConfig) -> RunConfig {
    let saved = load_state(&cfg.pid_file);

    let phone = match &cfg.phone_override {
        Some(explicit) => explicit.clone(),
        None => saved
            .as_ref()
            .and_then(|s| s.phone.clone())
            .or_else(default_phone_env),
    };

    let data_dir = cfg
        .data_dir
        .clone()
        .or_else(|| saved.as_ref().and_then(|s| s.data_dir.clone()))
        .unwrap_or_else(|| resolve_data_dir(None));

    let db_path = cfg
        .db_path
        .clone()
        .or_else(|| saved.as_ref().and_then(|s| s.db_path.clone()))
        .unwrap_or_else(|| absolutize_path(&default_db_path(&data_dir)));

    let log_file = cfg
        .log_file
        .clone()
        .or_else(|| saved.as_ref().and_then(|s| s.log_path.clone()))
        .unwrap_or_else(|| absolutize_path(&default_log_path(&data_dir)));

    let memory_monitor = cfg
        .memory_override
        .unwrap_or_else(|| saved.as_ref().map(|s| s.memory_monitor).unwrap_or(false));

    let workdir = saved
        .as_ref()
        .and_then(|s| s.workdir.clone())
        .filter(|p| p.is_dir())
        .unwrap_or_else(current_workdir);

    RunConfig {
        phone,
        data_dir,
        db_path,
        pid_file: cfg.pid_file.clone(),
        log_file,
        memory_monitor,
        daemon: !cfg.foreground,
        daemon_child: false,
        no_autostart: cfg.no_autostart,
        workdir,
    }
}

fn format_elapsed(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    let rem = secs % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}h"));
    }
    if hours > 0 {
        parts.push(format!("{hours}j"));
    }
    if mins > 0 {
        parts.push(format!("{mins}m"));
    }
    parts.push(format!("{rem}d"));
    parts.join(" ")
}

fn read_pid_rss(pid: u32) -> Option<String> {
    let content = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in content.lines() {
        if line.starts_with("VmRSS:") {
            let kb = line.split_whitespace().nth(1)?.parse::<u64>().ok()?;
            return Some(format!("{:.1} MB ({kb} kB)", kb as f64 / 1024.0));
        }
    }
    None
}

pub fn show_status(cfg: &StatusConfig) {
    let state = load_state(&cfg.pid_file);
    let hint = state.as_ref().and_then(|s| s.exe_name.as_deref());
    let pid_opt = read_pid_file(&cfg.pid_file);

    match pid_opt {
        Some(pid) if is_bot_pid_alive(pid, hint) => {
            println!("Status   : AKTIF (running)");
            println!("PID      : {pid}");
            if let Some(rss) = read_pid_rss(pid) {
                println!("RAM      : {rss}");
            }
            if let Some(ref st) = state {
                let mode = if st.daemon { "Daemon (background)" } else { "Foreground" };
                println!("Mode     : {mode}");
                if let Some(started) = st.started_at {
                    let up = now_unix_secs().saturating_sub(started);
                    println!("Uptime   : {}", format_elapsed(up));
                }
                if let Some(ref dir) = st.data_dir {
                    println!("Data dir : {}", dir.display());
                }
                if let Some(ref db) = st.db_path {
                    println!("Database : {}", db.display());
                }
                if let Some(ref log) = st.log_path {
                    if st.daemon {
                        println!("Log file : {}", log.display());
                    }
                }
                if let Some(ref phone) = st.phone {
                    println!("Pairing  : {phone}");
                }
            }
            println!("PID file : {}", cfg.pid_file.display());
        }
        Some(stale_pid) => {
            let _ = fs::remove_file(&cfg.pid_file);
            println!("Status   : MATI (stopped — PID file usang {stale_pid} dibersihkan)");
            println!("PID file : {}", cfg.pid_file.display());
        }
        None => {
            println!("Status   : MATI (stopped)");
            println!("PID file : {}", cfg.pid_file.display());
            if let Some(ref st) = state {
                if let Some(ref dir) = st.data_dir {
                    println!("Data dir : {}", dir.display());
                }
                if let Some(ref db) = st.db_path {
                    println!("Last DB  : {}", db.display());
                }
            }
        }
    }
}

#[cfg(unix)]
static LOGS_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_logs_stop_signal(_sig: libc::c_int) {
    LOGS_STOP_REQUESTED.store(true, Ordering::Relaxed);
}

#[cfg(unix)]
struct LogsSignalGuard {
    prev_hup: Option<libc::sigaction>,
    prev_int: Option<libc::sigaction>,
    prev_term: Option<libc::sigaction>,
}

#[cfg(unix)]
impl LogsSignalGuard {
    fn install() -> Self {
        LOGS_STOP_REQUESTED.store(false, Ordering::Relaxed);

        unsafe fn install_one(sig: libc::c_int, respect_ign: bool) -> Option<libc::sigaction> {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &mut old) != 0 {
                return None;
            }
            if respect_ign && old.sa_sigaction == libc::SIG_IGN {
                return None;
            }
            let mut new_act: libc::sigaction = std::mem::zeroed();
            new_act.sa_sigaction = handle_logs_stop_signal as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut new_act.sa_mask);
            new_act.sa_flags = 0;
            if libc::sigaction(sig, &new_act, std::ptr::null_mut()) == 0 {
                Some(old)
            } else {
                None
            }
        }

        unsafe {
            Self {
                prev_hup: install_one(libc::SIGHUP, true),
                prev_int: install_one(libc::SIGINT, false),
                prev_term: install_one(libc::SIGTERM, false),
            }
        }
    }
}

#[cfg(unix)]
impl Drop for LogsSignalGuard {
    fn drop(&mut self) {
        unsafe {
            if let Some(ref prev) = self.prev_hup {
                libc::sigaction(libc::SIGHUP, prev, std::ptr::null_mut());
            }
            if let Some(ref prev) = self.prev_int {
                libc::sigaction(libc::SIGINT, prev, std::ptr::null_mut());
            }
            if let Some(ref prev) = self.prev_term {
                libc::sigaction(libc::SIGTERM, prev, std::ptr::null_mut());
            }
        }
    }
}

#[cfg(not(unix))]
struct LogsSignalGuard;

#[cfg(not(unix))]
impl LogsSignalGuard {
    fn install() -> Self {
        Self
    }
}

fn logs_stop_requested() -> bool {
    #[cfg(unix)]
    {
        LOGS_STOP_REQUESTED.load(Ordering::Relaxed)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(unix)]
pub fn is_sighup_ignored() -> bool {
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut old) == 0 {
            old.sa_sigaction == libc::SIG_IGN
        } else {
            false
        }
    }
}

#[cfg(not(unix))]
pub fn is_sighup_ignored() -> bool {
    false
}

#[cfg(unix)]
pub fn ignore_sighup() {
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
}

#[cfg(not(unix))]
pub fn ignore_sighup() {}

pub struct TerminalWatcher {
    #[cfg(unix)]
    initial_ppid: libc::pid_t,
    #[cfg(unix)]
    stdin_is_tty: bool,
    #[cfg(unix)]
    stdout_is_tty: bool,
    #[cfg(unix)]
    stderr_is_tty: bool,
    #[cfg(unix)]
    ctty_fd: Option<libc::c_int>,
}

impl TerminalWatcher {
    pub fn capture() -> Self {
        #[cfg(unix)]
        unsafe {
            let stdin_is_tty = libc::isatty(libc::STDIN_FILENO) == 1;
            let stdout_is_tty = libc::isatty(libc::STDOUT_FILENO) == 1;
            let stderr_is_tty = libc::isatty(libc::STDERR_FILENO) == 1;
            let ctty_fd = [
                (stdin_is_tty, libc::STDIN_FILENO),
                (stdout_is_tty, libc::STDOUT_FILENO),
                (stderr_is_tty, libc::STDERR_FILENO),
            ]
            .into_iter()
            .find_map(|(is_tty, fd)| (is_tty && libc::tcgetpgrp(fd) > 0).then_some(fd));

            Self {
                initial_ppid: libc::getppid(),
                stdin_is_tty,
                stdout_is_tty,
                stderr_is_tty,
                ctty_fd,
            }
        }
        #[cfg(not(unix))]
        Self {}
    }

    pub fn is_disconnected(&self, check_stderr: bool) -> bool {
        #[cfg(unix)]
        unsafe {
            let mut fds = [
                libc::pollfd {
                    fd: if self.stdin_is_tty {
                        libc::STDIN_FILENO
                    } else {
                        -1
                    },
                    events: 0,
                    revents: 0,
                },
                libc::pollfd {
                    fd: libc::STDOUT_FILENO,
                    events: 0,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if check_stderr {
                        libc::STDERR_FILENO
                    } else {
                        -1
                    },
                    events: 0,
                    revents: 0,
                },
            ];

            let rc = libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 0);
            if rc > 0 {
                let bad = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;
                for pfd in &fds {
                    if pfd.fd >= 0 && (pfd.revents & bad) != 0 {
                        return true;
                    }
                }
            }

            if let Some(fd) = self.ctty_fd {
                if libc::tcgetpgrp(fd) <= 0 {
                    return true;
                }
            }

            let any_tty = self.stdin_is_tty
                || self.stdout_is_tty
                || (check_stderr && self.stderr_is_tty);
            if any_tty && libc::getppid() != self.initial_ppid {
                return true;
            }
            false
        }
        #[cfg(not(unix))]
        {
            let _ = check_stderr;
            false
        }
    }
}

pub fn show_logs(cfg: &LogsConfig) -> Result<(), String> {
    let state = load_state(&cfg.pid_file);
    let log_path = cfg
        .log_file
        .clone()
        .or_else(|| state.and_then(|s| s.log_path))
        .unwrap_or_else(|| absolutize_path(&default_log_path(&cfg.data_dir)));

    if !log_path.exists() {
        return Err(format!("File log belum ada: {}", log_path.display()));
    }

    let _sig_guard = LogsSignalGuard::install();
    let watcher = TerminalWatcher::capture();

    let tail = read_tail_lines(&log_path, cfg.lines);
    {
        let mut stdout = std::io::stdout().lock();
        for line in &tail {
            if logs_stop_requested() || watcher.is_disconnected(false) {
                return Ok(());
            }
            if writeln!(stdout, "{line}").is_err() {
                return Ok(());
            }
        }
        if stdout.flush().is_err() {
            return Ok(());
        }
    }

    if !cfg.follow {
        return Ok(());
    }

    let mut file = File::open(&log_path)
        .map_err(|e| format!("Gagal membuka log {}: {e}", log_path.display()))?;
    let mut pos = file
        .seek(SeekFrom::End(0))
        .map_err(|e| format!("Gagal membaca posisi akhir log: {e}"))?;

    let mut chunk = [0u8; 8192];
    loop {
        if logs_stop_requested() || watcher.is_disconnected(false) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
        if logs_stop_requested() || watcher.is_disconnected(false) {
            return Ok(());
        }

        let len = match fs::metadata(&log_path) {
            Ok(m) => m.len(),
            Err(_) => continue,
        };

        if len < pos {
            if let Ok(new_file) = File::open(&log_path) {
                file = new_file;
                pos = 0;
            }
        }

        if len > pos {
            let _ = file.seek(SeekFrom::Start(pos));
            let mut stdout = std::io::stdout().lock();
            loop {
                if logs_stop_requested() || watcher.is_disconnected(false) {
                    return Ok(());
                }
                match file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        pos += n as u64;
                        if stdout.write_all(&chunk[..n]).is_err() {
                            return Ok(());
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if stdout.flush().is_err() {
                return Ok(());
            }
        }
    }
}

pub fn run_update(cfg: &UpdateConfig) -> Result<(), String> {
    set_active_data_dir(&cfg.data_dir);

    let bin = invoked_bin_name();
    let version = env!("CARGO_PKG_VERSION");
    let local_sha = crate::commands::autoupdate::BUILD_SHA;
    let local_short = if local_sha.len() >= 7 {
        &local_sha[..7]
    } else {
        local_sha
    };
    let exe_path = std::env::current_exe()
        .map_err(|e| format!("Gagal membaca lokasi binary saat ini: {e}"))?;

    println!("Binary   : {}", exe_path.display());
    println!("Versi    : {version} ({local_short})");
    println!("Memeriksa rilis terbaru...");

    let agent: ureq::Agent = ureq::config::Config::builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();

    let info = crate::commands::autoupdate::fetch_latest_release(&agent)?;
    println!("Terbaru  : {} (dibangun: {})", info.short_sha, info.built_at);

    let up_to_date = info.sha == local_sha;
    if cfg.check_only {
        if up_to_date {
            println!("[+] Binary sudah menggunakan versi terbaru.");
        } else {
            println!(
                "[!] Pembaruan tersedia: {local_short} -> {}. Jalankan '{bin} update' untuk memperbarui.",
                info.short_sha
            );
        }
        return Ok(());
    }

    if up_to_date && !cfg.force {
        println!("[+] Binary sudah menggunakan versi terbaru ({local_short}). Gunakan '--force' untuk pasang ulang.");
        return Ok(());
    }

    println!(
        "Mengunduh binary terbaru & memverifikasi SHA-256 ({}...)...",
        &info.sha256[..12.min(info.sha256.len())]
    );

    let swapped_path = match crate::commands::autoupdate::download_and_swap_binary(&agent, &info.sha256) {
        Ok(p) => p,
        Err(e) => {
            if e.contains("Permission denied") {
                return Err(format!(
                    "{e} (coba jalankan dengan 'sudo {bin} update' jika binary berada di folder sistem)"
                ));
            }
            return Err(e);
        }
    };

    println!(
        "[+] Binary berhasil diperbarui ({local_short} -> {}) di {}",
        info.short_sha,
        swapped_path.display()
    );
    println!("    Backup : {}", data_file("wa-bot.bak").display());

    let state = load_state(&cfg.pid_file);
    let hint = state.as_ref().and_then(|s| s.exe_name.as_deref());
    let running_pid = read_pid_file(&cfg.pid_file).filter(|&p| is_bot_pid_alive(p, hint));

    match (running_pid, cfg.restart) {
        (Some(pid), true) => {
            #[cfg(unix)]
            if is_systemd_service_active("wa-bot") {
                println!("Merestart systemd service wa-bot (PID {pid}) dengan binary baru...");
                run_cmd_checked(Command::new("systemctl").args(["restart", "wa-bot"]))?;
                return Ok(());
            }
            println!("Merestart bot (PID {pid}) dengan binary baru...");
            #[cfg(unix)]
            {
                let mut cmd = Command::new(&swapped_path);
                cmd.arg("restart")
                    .arg("--data-dir")
                    .arg(&cfg.data_dir)
                    .arg("--pid-file")
                    .arg(&cfg.pid_file);
                let err = cmd.exec();
                return Err(format!("Gagal menjalankan binary baru untuk restart: {err}"));
            }
            #[cfg(not(unix))]
            {
                return Err("Auto-restart setelah update hanya didukung di Unix/Linux.".to_string());
            }
        }
        (Some(pid), false) => {
            println!(
                "Info: Bot masih berjalan (PID {pid}) dengan versi lama. Jalankan '{bin} restart' untuk memakai versi baru."
            );
        }
        (None, true) => {
            println!(
                "Info: Bot sedang tidak berjalan. Jalankan '{bin} start' untuk menyalakan versi baru."
            );
        }
        (None, false) => {}
    }

    Ok(())
}

fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = OsString::from(path.as_os_str());
    s.push(suffix);
    PathBuf::from(s)
}

pub fn run_logout(cfg: &LogoutConfig) -> Result<(), String> {
    let bin = invoked_bin_name();
    let saved = load_state(&cfg.pid_file);
    let hint = saved.as_ref().and_then(|s| s.exe_name.as_deref());
    let running_pid = read_pid_file(&cfg.pid_file).filter(|&p| is_bot_pid_alive(p, hint));

    let db_path = cfg
        .db_path
        .clone()
        .or_else(|| saved.as_ref().and_then(|s| s.db_path.clone()))
        .unwrap_or_else(|| absolutize_path(&default_db_path(&cfg.data_dir)));

    let targets = [
        db_path.clone(),
        append_path_suffix(&db_path, "-wal"),
        append_path_suffix(&db_path, "-shm"),
        append_path_suffix(&db_path, "-journal"),
    ];

    let any_existing = targets.iter().any(|p| p.exists());
    if !any_existing && running_pid.is_none() {
        println!(
            "Belum ada sesi tersimpan (file database tidak ditemukan: {}).",
            db_path.display()
        );
        return Ok(());
    }

    if !cfg.yes {
        println!("Target DB : {}", db_path.display());
        if let Some(pid) = running_pid {
            println!("Status    : Bot sedang berjalan (PID {pid}) dan akan dihentikan lebih dulu.");
        }
        print!("Hapus sesi WhatsApp agar bot logout? [y/N]: ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err() {
            return Err("Gagal membaca konfirmasi. Gunakan '--yes' untuk melewati konfirmasi.".to_string());
        }
        let ans = answer.trim().to_ascii_lowercase();
        if ans != "y" && ans != "yes" {
            if ans.is_empty() {
                println!("Logout dibatalkan. Gunakan '-y'/'--yes' untuk melewati konfirmasi.");
            } else {
                println!("Logout dibatalkan.");
            }
            return Ok(());
        }
    }

    if running_pid.is_some() {
        let stop_cfg = StopConfig {
            pid_file: cfg.pid_file.clone(),
            force: cfg.force,
            timeout_secs: cfg.timeout_secs,
        };
        stop_bot(&stop_cfg)?;
    }

    let mut removed_count = 0usize;
    for path in &targets {
        match fs::remove_file(path) {
            Ok(()) => removed_count += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!("Gagal menghapus file sesi {}: {e}", path.display()));
            }
        }
    }

    if removed_count > 0 {
        println!("[+] Sesi WhatsApp berhasil dihapus ({removed_count} file).");
    } else {
        println!("[+] Bot dihentikan; tidak ada file database sesi yang tersisa.");
    }
    println!("    Pengaturan bot (bot_settings.json, jadwal, skor) tetap dipertahankan.");
    println!("    Jalankan '{bin} run --phone <NOMOR>' atau '{bin} start --phone <NOMOR>' untuk pairing ulang.");
    Ok(())
}

fn systemd_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b':' | b'=' | b'@'))
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        if matches!(ch, '"' | '\\' | '$' | '%') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

fn sh_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b':' | b'=' | b'@'))
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn has_cli_tool(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(name).is_file())
}

fn run_cmd_checked(cmd: &mut Command) -> Result<(), String> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Gagal menjalankan perintah sistem: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    if detail.is_empty() {
        Err(format!("Perintah sistem gagal (status: {})", out.status))
    } else {
        Err(detail)
    }
}

fn is_systemd_running() -> bool {
    Path::new("/run/systemd/system").is_dir() && has_cli_tool("systemctl")
}

fn is_systemd_service_active(service_name: &str) -> bool {
    if !is_systemd_running() {
        return false;
    }
    Command::new("systemctl")
        .args(["is-active", "--quiet", service_name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn is_user_systemd_service_active(service_name: &str) -> bool {
    if !is_systemd_running() {
        return false;
    }
    Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", service_name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn systemd_major_version() -> Option<u32> {
    let out = Command::new("systemctl")
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    let first_line = txt.lines().next()?;
    first_line
        .split_whitespace()
        .find_map(|tok| tok.parse::<u32>().ok())
}

fn is_termux_env() -> bool {
    cfg!(target_os = "android")
        || Path::new("/data/data/com.termux").exists()
        || std::env::var_os("TERMUX_VERSION").is_some()
}

#[cfg(unix)]
fn is_root_user() -> bool {
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
fn is_root_user() -> bool {
    false
}

#[cfg(unix)]
fn sudo_user_info() -> Option<(String, PathBuf)> {
    if !is_root_user() {
        return None;
    }
    let user = std::env::var("SUDO_USER").ok()?;
    let user = user.trim();
    if user.is_empty() || user == "root" {
        return None;
    }
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    for line in passwd.lines() {
        let mut cols = line.split(':');
        let name = cols.next()?;
        if name == user {
            let _pw = cols.next()?;
            let _uid = cols.next()?;
            let _gid = cols.next()?;
            let _gecos = cols.next()?;
            let home = cols.next()?;
            if !home.is_empty() {
                return Some((user.to_string(), PathBuf::from(home)));
            }
        }
    }
    None
}

#[cfg(not(unix))]
fn sudo_user_info() -> Option<(String, PathBuf)> {
    None
}

fn current_user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| sudo_user_info().map(|(_, h)| h))
}

fn resolve_autostart_run_config(cfg: &AutostartConfig) -> (RunConfig, Option<String>) {
    let sudo_info = sudo_user_info();
    let default_dir = resolve_data_dir(None);
    let data_dir = if let Some(ref explicit) = cfg.data_dir {
        explicit.clone()
    } else if std::env::var_os("WA_DATA_DIR").is_some_and(|v| !v.is_empty()) {
        default_dir
    } else if default_dir.join("whatsapp.db").exists() || default_dir.join("wabot.state.json").exists() {
        default_dir
    } else if let Some((_, ref sudo_home)) = sudo_info {
        let sudo_dir = sudo_home.join(".local").join("share").join("wabot");
        if sudo_dir.join("whatsapp.db").exists() || sudo_dir.join("wabot.state.json").exists() {
            sudo_dir
        } else {
            default_dir
        }
    } else {
        default_dir
    };

    let pid_file = cfg
        .pid_file
        .clone()
        .unwrap_or_else(|| default_pid_path(&data_dir));
    let saved = load_state(&pid_file);

    let phone = match &cfg.phone_override {
        Some(explicit) => explicit.clone(),
        None => saved
            .as_ref()
            .and_then(|s| s.phone.clone())
            .or_else(default_phone_env),
    };

    let db_path = cfg
        .db_path
        .clone()
        .or_else(|| saved.as_ref().and_then(|s| s.db_path.clone()))
        .unwrap_or_else(|| absolutize_path(&default_db_path(&data_dir)));

    let log_file = cfg
        .log_file
        .clone()
        .or_else(|| saved.as_ref().and_then(|s| s.log_path.clone()))
        .unwrap_or_else(|| absolutize_path(&default_log_path(&data_dir)));

    let memory_monitor = cfg
        .memory_override
        .unwrap_or_else(|| saved.as_ref().map(|s| s.memory_monitor).unwrap_or(false));

    let workdir = saved
        .as_ref()
        .and_then(|s| s.workdir.clone())
        .filter(|p| p.is_dir())
        .or_else(|| sudo_info.as_ref().map(|(_, h)| h.clone()).filter(|p| p.is_dir()))
        .or_else(current_user_home)
        .unwrap_or_else(current_workdir);

    let service_user = if let Some((ref uname, _)) = sudo_info {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let exe_uid = std::env::current_exe()
                .ok()
                .and_then(|p| fs::metadata(p).ok())
                .map(|m| m.uid());
            let sudo_uid = std::env::var("SUDO_UID")
                .ok()
                .and_then(|v| v.parse::<u32>().ok());
            if exe_uid.is_some() && exe_uid == sudo_uid {
                Some(uname.clone())
            } else {
                None
            }
        }
        #[cfg(not(unix))]
        {
            let _ = uname;
            None
        }
    } else {
        None
    };

    let run_cfg = RunConfig {
        phone,
        data_dir,
        db_path,
        pid_file,
        log_file,
        memory_monitor,
        daemon: false,
        daemon_child: false,
        no_autostart: false,
        workdir,
    };
    (run_cfg, service_user)
}

#[cfg(unix)]
fn parse_systemd_unit_from_cgroup(cgroup: &str) -> Option<(String, bool)> {
    for line in cgroup.lines() {
        let Some(path) = line.rsplit(':').next() else {
            continue;
        };
        if !path.contains(".service") {
            continue;
        }
        let is_user = path.contains("/user.slice/") || path.contains("user@");
        for seg in path.rsplit('/') {
            if seg.ends_with(".service") {
                return Some((seg.to_string(), is_user));
            }
        }
    }
    None
}

#[cfg(unix)]
fn systemd_unit_for_pid(pid: u32) -> Option<(String, bool)> {
    let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    parse_systemd_unit_from_cgroup(&cgroup)
}

#[cfg(unix)]
fn detect_sudo_service_user(exe_path: &Path) -> Option<String> {
    let (uname, _) = sudo_user_info()?;
    use std::os::unix::fs::MetadataExt;
    let exe_uid = fs::metadata(exe_path).ok().map(|m| m.uid());
    let sudo_uid = std::env::var("SUDO_UID")
        .ok()
        .and_then(|v| v.parse::<u32>().ok());
    if exe_uid.is_some() && exe_uid == sudo_uid {
        Some(uname)
    } else {
        None
    }
}

#[cfg(unix)]
fn start_daemon_via_systemd(
    cfg: &RunConfig,
    exe_path: &Path,
    service_name: &str,
) -> Result<bool, String> {
    let unit_path = systemd_unit_path(service_name);
    let supports_append = systemd_major_version().is_some_and(|v| v >= 240);
    let service_user = detect_sudo_service_user(exe_path);
    let content = build_systemd_unit_content(
        service_name,
        exe_path,
        cfg,
        service_user.as_deref(),
        false,
        supports_append,
    );

    let needs_write = fs::read_to_string(&unit_path).ok().as_deref() != Some(content.as_str());
    if needs_write {
        ensure_parent_dir(&unit_path);
        fs::write(&unit_path, &content)
            .map_err(|e| format!("Gagal menulis file unit {}: {e}", unit_path.display()))?;
        run_cmd_checked(Command::new("systemctl").arg("daemon-reload"))?;
    }

    run_cmd_checked(Command::new("systemctl").args(["enable", service_name]))?;
    run_cmd_checked(Command::new("systemctl").args(["restart", service_name]))?;

    let deadline = Instant::now() + Duration::from_millis(2000);
    let mut active_pid = None;
    while Instant::now() < deadline {
        if let Some(pid) = read_pid_file(&cfg.pid_file) {
            if is_raw_pid_alive(pid) {
                active_pid = Some(pid);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    if !is_systemd_service_active(service_name) {
        let tail = read_tail_lines(&cfg.log_file, 15);
        let mut msg = format!(
            "Systemd service {service_name}.service gagal tetap aktif saat startup."
        );
        if !tail.is_empty() {
            msg.push_str("\nLog terakhir:\n");
            for line in tail {
                msg.push_str("  ");
                msg.push_str(&line);
                msg.push('\n');
            }
        }
        return Err(msg);
    }

    let bin = invoked_bin_name();
    println!("[+] Bot berjalan di background via systemd (auto-start saat reboot AKTIF).");
    println!("    Service  : {service_name}.service ({})", unit_path.display());
    if let Some(pid) = active_pid {
        println!("    PID      : {pid}");
    }
    println!("    Data dir : {}", cfg.data_dir.display());
    println!("    Database : {}", cfg.db_path.display());
    println!("    PID file : {}", cfg.pid_file.display());
    println!("    Log file : {}", cfg.log_file.display());
    if let Some(ref phone) = cfg.phone {
        println!("    Pairing  : {phone} (cek '{bin} logs -f' untuk kode pairing)");
    } else {
        println!("    Log      : '{bin} logs -f'");
    }
    Ok(true)
}

pub fn ensure_default_autostart_passive(cfg: &RunConfig) -> Option<&'static str> {
    #[cfg(unix)]
    {
        if cfg.no_autostart || cfg.daemon_child || std::env::var_os("INVOCATION_ID").is_some() {
            return None;
        }
        let Ok(exe_path) = std::env::current_exe() else {
            return None;
        };
        ensure_default_autostart_passive_inner(cfg, &exe_path, true)
    }
    #[cfg(not(unix))]
    {
        let _ = cfg;
        None
    }
}

#[cfg(unix)]
fn ensure_default_autostart_passive_inner(
    cfg: &RunConfig,
    exe_path: &Path,
    enable_systemd_only: bool,
) -> Option<&'static str> {
    let service_name = "wa-bot";
    if is_termux_env() {
        use std::os::unix::fs::PermissionsExt;
        let script_path = termux_boot_script_path(service_name)?;
        let cmd = build_exec_start_args(exe_path, cfg, "start")
            .into_iter()
            .map(|a| sh_quote(&a))
            .collect::<Vec<_>>()
            .join(" ");
        let script = format!("#!/data/data/com.termux/files/usr/bin/sh\ntermux-wake-lock\n{cmd}\n");
        if fs::read_to_string(&script_path).ok().as_deref() != Some(script.as_str()) {
            ensure_parent_dir(&script_path);
            if fs::write(&script_path, &script).is_err() {
                return None;
            }
            if let Ok(meta) = fs::metadata(&script_path) {
                let mut perms = meta.permissions();
                perms.set_mode(0o755);
                let _ = fs::set_permissions(&script_path, perms);
            }
        }
        return Some("Termux:Boot");
    }

    if enable_systemd_only && is_systemd_running() && is_root_user() {
        let unit_path = systemd_unit_path(service_name);
        let supports_append = systemd_major_version().is_some_and(|v| v >= 240);
        let service_user = detect_sudo_service_user(exe_path);
        let content = build_systemd_unit_content(
            service_name,
            exe_path,
            cfg,
            service_user.as_deref(),
            false,
            supports_append,
        );
        let needs_write = fs::read_to_string(&unit_path).ok().as_deref() != Some(content.as_str());
        if needs_write {
            ensure_parent_dir(&unit_path);
            if fs::write(&unit_path, &content).is_err() {
                return None;
            }
            let _ = Command::new("systemctl")
                .arg("daemon-reload")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let enabled = Command::new("systemctl")
            .args(["is-enabled", "--quiet", service_name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !enabled {
            let ok = Command::new("systemctl")
                .args(["enable", service_name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                return None;
            }
        }
        return Some("systemd");
    }

    if has_cli_tool("crontab") {
        let existing = read_crontab().ok()?;
        let line = build_cron_autostart_line(exe_path, cfg, service_name);
        if !existing.lines().any(|l| l.trim() == line) {
            let updated = upsert_cron_autostart_line(&existing, &line, service_name);
            write_crontab(&updated).ok()?;
        }
        return Some("cron @reboot");
    }

    None
}

fn build_exec_start_args(exe: &Path, run_cfg: &RunConfig, subcommand: &str) -> Vec<String> {
    let mut parts = vec![
        exe.to_string_lossy().into_owned(),
        subcommand.to_string(),
        "--data-dir".to_string(),
        run_cfg.data_dir.to_string_lossy().into_owned(),
        "--db".to_string(),
        run_cfg.db_path.to_string_lossy().into_owned(),
        "--pid-file".to_string(),
        run_cfg.pid_file.to_string_lossy().into_owned(),
        "--log-file".to_string(),
        run_cfg.log_file.to_string_lossy().into_owned(),
    ];
    if let Some(ref phone) = run_cfg.phone {
        parts.push("--phone".to_string());
        parts.push(phone.clone());
    }
    if run_cfg.memory_monitor {
        parts.push("--memory".to_string());
    }
    parts
}

fn build_systemd_unit_content(
    service_name: &str,
    exe: &Path,
    run_cfg: &RunConfig,
    service_user: Option<&str>,
    is_user_unit: bool,
    supports_append_log: bool,
) -> String {
    let exec_cmd = build_exec_start_args(exe, run_cfg, "run")
        .into_iter()
        .map(|a| systemd_quote(&a))
        .collect::<Vec<_>>()
        .join(" ");

    let mut unit = String::new();
    unit.push_str("[Unit]\n");
    unit.push_str(&format!("Description=WhatsApp Bot ({service_name})\n"));
    if is_user_unit {
        unit.push_str("After=network-online.target default.target\n");
    } else {
        unit.push_str("After=network-online.target\n");
        unit.push_str("Wants=network-online.target\n");
    }
    unit.push('\n');
    unit.push_str("[Service]\n");
    unit.push_str("Type=simple\n");
    if !is_user_unit {
        if let Some(user) = service_user {
            unit.push_str(&format!("User={user}\n"));
        }
    }
    unit.push_str(&format!(
        "WorkingDirectory={}\n",
        systemd_quote(&run_cfg.workdir.to_string_lossy())
    ));
    unit.push_str(&format!(
        "Environment={}\n",
        systemd_quote(&format!("WA_DATA_DIR={}", run_cfg.data_dir.display()))
    ));
    unit.push_str(&format!("ExecStart={exec_cmd}\n"));
    unit.push_str("Restart=always\n");
    unit.push_str("RestartSec=5\n");
    unit.push_str("KillSignal=SIGTERM\n");
    unit.push_str("TimeoutStopSec=15\n");
    if supports_append_log {
        let log_q = systemd_quote(&run_cfg.log_file.to_string_lossy());
        unit.push_str(&format!("StandardOutput=append:{log_q}\n"));
        unit.push_str(&format!("StandardError=append:{log_q}\n"));
    }
    unit.push('\n');
    unit.push_str("[Install]\n");
    if is_user_unit {
        unit.push_str("WantedBy=default.target\n");
    } else {
        unit.push_str("WantedBy=multi-user.target\n");
    }
    unit
}

fn cron_marker(service_name: &str) -> String {
    format!("# wa-bot-autostart:{service_name}")
}

fn is_cron_autostart_line(line: &str, service_name: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.ends_with(&cron_marker(service_name)) {
        return true;
    }
    service_name == "wa-bot" && trimmed.ends_with("# wa-bot-autostart")
}

fn build_cron_autostart_line(exe: &Path, run_cfg: &RunConfig, service_name: &str) -> String {
    let cmd = build_exec_start_args(exe, run_cfg, "start")
        .into_iter()
        .map(|a| sh_quote(&a))
        .collect::<Vec<_>>()
        .join(" ");
    format!("@reboot {cmd} {}", cron_marker(service_name))
}

fn upsert_cron_autostart_line(existing: &str, new_line: &str, service_name: &str) -> String {
    let mut lines: Vec<&str> = existing
        .lines()
        .filter(|l| !is_cron_autostart_line(l, service_name))
        .collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(new_line);
    out.push('\n');
    out
}

fn remove_cron_autostart_lines(existing: &str, service_name: &str) -> (String, usize) {
    let mut removed = 0usize;
    let mut lines: Vec<&str> = Vec::new();
    for line in existing.lines() {
        if is_cron_autostart_line(line, service_name) {
            removed += 1;
        } else {
            lines.push(line);
        }
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    (out, removed)
}

fn read_crontab() -> Result<String, String> {
    let out = Command::new("crontab")
        .arg("-l")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Gagal menjalankan crontab: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
    if stderr.contains("no crontab") {
        return Ok(String::new());
    }
    Err(format!(
        "Gagal membaca crontab: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

fn write_crontab(content: &str) -> Result<(), String> {
    if content.trim().is_empty() {
        let out = Command::new("crontab")
            .arg("-r")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Gagal menghapus crontab: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
        if stderr.contains("no crontab") {
            return Ok(());
        }
        return Err(format!(
            "Gagal membersihkan crontab: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let mut child = Command::new("crontab")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Gagal menjalankan crontab -: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(content.as_bytes())
            .map_err(|e| format!("Gagal menulis entri ke crontab: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("Gagal menunggu crontab: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "Gagal menyimpan crontab: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn systemd_unit_path(service_name: &str) -> PathBuf {
    PathBuf::from("/etc/systemd/system").join(format!("{service_name}.service"))
}

fn user_systemd_unit_path(service_name: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| current_user_home().map(|h| h.join(".config")))?;
    Some(base.join("systemd").join("user").join(format!("{service_name}.service")))
}

fn termux_boot_script_path(service_name: &str) -> Option<PathBuf> {
    current_user_home().map(|h| h.join(".termux").join("boot").join(service_name))
}

fn resolve_autostart_method(requested: AutostartMethod) -> Result<AutostartMethod, String> {
    match requested {
        AutostartMethod::Auto => {
            if is_termux_env() {
                Ok(AutostartMethod::TermuxBoot)
            } else if is_systemd_running() && is_root_user() {
                Ok(AutostartMethod::Systemd)
            } else if has_cli_tool("crontab") {
                Ok(AutostartMethod::Cron)
            } else if is_systemd_running() {
                Ok(AutostartMethod::UserSystemd)
            } else {
                Err(
                    "Tidak ditemukan systemd maupun crontab di sistem ini untuk memasang autostart."
                        .to_string(),
                )
            }
        }
        other => Ok(other),
    }
}

fn stop_unmanaged_bot_before_systemd(pid_file: &Path, service_name: &str, user_mode: bool) -> Result<(), String> {
    let state = load_state(pid_file);
    let hint = state.as_ref().and_then(|s| s.exe_name.as_deref());
    let Some(pid) = read_pid_file(pid_file) else {
        return Ok(());
    };
    if !is_bot_pid_alive(pid, hint) {
        let _ = fs::remove_file(pid_file);
        return Ok(());
    }
    let managed = if user_mode {
        is_user_systemd_service_active(service_name)
    } else {
        is_systemd_service_active(service_name)
    };
    if managed {
        return Ok(());
    }
    let stop_cfg = StopConfig {
        pid_file: pid_file.to_path_buf(),
        force: false,
        timeout_secs: 10,
    };
    stop_bot(&stop_cfg)?;
    Ok(())
}

pub fn run_autostart(cfg: &AutostartConfig) -> Result<(), String> {
    #[cfg(not(unix))]
    {
        let _ = cfg;
        return Err("Perintah autostart hanya didukung di sistem Unix/Linux/Termux.".to_string());
    }

    #[cfg(unix)]
    match cfg.action {
        AutostartAction::Enable => run_autostart_enable(cfg),
        AutostartAction::Disable => run_autostart_disable(cfg),
        AutostartAction::Status => {
            run_autostart_status(cfg);
            Ok(())
        }
    }
}

#[cfg(unix)]
fn run_autostart_enable(cfg: &AutostartConfig) -> Result<(), String> {
    let bin = invoked_bin_name();
    let method = resolve_autostart_method(cfg.method)?;
    let exe_path = std::env::current_exe()
        .map_err(|e| format!("Gagal mendapatkan path binary saat ini: {e}"))?;
    let (run_cfg, service_user) = resolve_autostart_run_config(cfg);

    let _ = fs::create_dir_all(&run_cfg.data_dir);
    ensure_parent_dir(&run_cfg.db_path);
    ensure_parent_dir(&run_cfg.pid_file);
    ensure_parent_dir(&run_cfg.log_file);

    match method {
        AutostartMethod::Systemd => {
            if !is_systemd_running() {
                return Err("systemd tidak aktif di VPS ini. Gunakan '--cron' untuk memakai cron @reboot.".to_string());
            }
            if !is_root_user() {
                return Err(format!(
                    "Memasang systemd service sistem membutuhkan akses root. Jalankan: sudo {bin} autostart on"
                ));
            }
            let unit_path = systemd_unit_path(&cfg.service_name);
            let supports_append = systemd_major_version().is_some_and(|v| v >= 240);
            let content = build_systemd_unit_content(
                &cfg.service_name,
                &exe_path,
                &run_cfg,
                service_user.as_deref(),
                false,
                supports_append,
            );

            stop_unmanaged_bot_before_systemd(&run_cfg.pid_file, &cfg.service_name, false)?;

            ensure_parent_dir(&unit_path);
            fs::write(&unit_path, content).map_err(|e| {
                format!("Gagal menulis file unit {}: {e}", unit_path.display())
            })?;

            run_cmd_checked(Command::new("systemctl").arg("daemon-reload"))?;
            run_cmd_checked(Command::new("systemctl").args(["enable", &cfg.service_name]))?;
            run_cmd_checked(Command::new("systemctl").args(["restart", &cfg.service_name]))?;

            println!("[+] Autostart systemd berhasil dipasang & diaktifkan.");
            println!("    Service  : {}.service ({})", cfg.service_name, unit_path.display());
            println!("    Binary   : {}", exe_path.display());
            println!("    Data dir : {}", run_cfg.data_dir.display());
            println!("    Cek log  : {} logs -f", bin);
            println!("    Status   : systemctl status {}", cfg.service_name);
            Ok(())
        }
        AutostartMethod::UserSystemd => {
            if !is_systemd_running() {
                return Err("systemd tidak aktif di VPS ini. Gunakan '--cron' untuk memakai cron @reboot.".to_string());
            }
            let unit_path = user_systemd_unit_path(&cfg.service_name)
                .ok_or_else(|| "Gagal menentukan folder ~/.config/systemd/user".to_string())?;
            let supports_append = systemd_major_version().is_some_and(|v| v >= 240);
            let content = build_systemd_unit_content(
                &cfg.service_name,
                &exe_path,
                &run_cfg,
                None,
                true,
                supports_append,
            );

            stop_unmanaged_bot_before_systemd(&run_cfg.pid_file, &cfg.service_name, true)?;

            ensure_parent_dir(&unit_path);
            fs::write(&unit_path, content).map_err(|e| {
                format!("Gagal menulis file unit {}: {e}", unit_path.display())
            })?;

            run_cmd_checked(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
            run_cmd_checked(
                Command::new("systemctl").args(["--user", "enable", &cfg.service_name]),
            )?;
            run_cmd_checked(
                Command::new("systemctl").args(["--user", "restart", &cfg.service_name]),
            )?;

            let linger_ok = std::env::var("USER")
                .ok()
                .filter(|u| !u.is_empty())
                .is_some_and(|u| {
                    Command::new("loginctl")
                        .args(["enable-linger", &u])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success())
                });

            println!("[+] Autostart systemd (--user) berhasil dipasang & diaktifkan.");
            println!("    Service  : {} ({})", cfg.service_name, unit_path.display());
            println!("    Data dir : {}", run_cfg.data_dir.display());
            if !linger_ok {
                println!(
                    "    Catatan  : Agar user service otomatis jalan sebelum login SSH, jalankan: sudo loginctl enable-linger $USER (atau gunakan 'sudo {bin} autostart on')."
                );
            }
            Ok(())
        }
        AutostartMethod::Cron => {
            if !has_cli_tool("crontab") {
                return Err("Perintah 'crontab' tidak ditemukan di sistem ini.".to_string());
            }
            let existing = read_crontab()?;
            let line = build_cron_autostart_line(&exe_path, &run_cfg, &cfg.service_name);
            let updated = upsert_cron_autostart_line(&existing, &line, &cfg.service_name);
            write_crontab(&updated)?;

            println!("[+] Autostart cron (@reboot) berhasil dipasang.");
            println!("    Data dir : {}", run_cfg.data_dir.display());
            println!("    Entri    : {line}");

            let state = load_state(&run_cfg.pid_file);
            let hint = state.as_ref().and_then(|s| s.exe_name.as_deref());
            let already_alive = read_pid_file(&run_cfg.pid_file)
                .is_some_and(|p| is_bot_pid_alive(p, hint));
            if !already_alive {
                println!("    Memulai bot daemon sekarang...");
                start_daemon(&run_cfg)?;
            }
            if is_systemd_running() && !is_root_user() {
                println!(
                    "    Info     : Mode cron hanya start saat reboot. Jika ingin systemd service dengan auto-restart saat crash, jalankan: sudo {bin} autostart on"
                );
            }
            Ok(())
        }
        AutostartMethod::TermuxBoot => {
            use std::os::unix::fs::PermissionsExt;
            let script_path = termux_boot_script_path(&cfg.service_name)
                .ok_or_else(|| "Gagal menentukan folder ~/.termux/boot".to_string())?;
            ensure_parent_dir(&script_path);
            let cmd = build_exec_start_args(&exe_path, &run_cfg, "start")
                .into_iter()
                .map(|a| sh_quote(&a))
                .collect::<Vec<_>>()
                .join(" ");
            let script = format!(
                "#!/data/data/com.termux/files/usr/bin/sh\ntermux-wake-lock\n{cmd}\n"
            );
            fs::write(&script_path, script).map_err(|e| {
                format!("Gagal menulis script Termux:Boot {}: {e}", script_path.display())
            })?;
            let mut perms = fs::metadata(&script_path)
                .map_err(|e| format!("Gagal membaca permission {}: {e}", script_path.display()))?
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).map_err(|e| {
                format!("Gagal set executable pada {}: {e}", script_path.display())
            })?;

            println!("[+] Autostart Termux:Boot berhasil dipasang.");
            println!("    Script   : {}", script_path.display());
            println!("    Data dir : {}", run_cfg.data_dir.display());
            println!("    Pastikan aplikasi pendamping Termux:Boot terpasang dan izin autostart Android aktif.");
            Ok(())
        }
        AutostartMethod::Auto => unreachable!(),
    }
}

#[cfg(unix)]
fn run_autostart_disable(cfg: &AutostartConfig) -> Result<(), String> {
    let bin = invoked_bin_name();
    let mut removed_any = false;
    let check_all = cfg.method == AutostartMethod::Auto;

    if check_all || cfg.method == AutostartMethod::Systemd {
        let unit_path = systemd_unit_path(&cfg.service_name);
        if unit_path.exists() {
            if !is_root_user() {
                return Err(format!(
                    "Menghapus systemd service {} membutuhkan akses root. Jalankan: sudo {bin} autostart off",
                    unit_path.display()
                ));
            }
            if is_systemd_running() {
                let _ = Command::new("systemctl")
                    .args(["disable", "--now", &cfg.service_name])
                    .stdin(Stdio::null())
                    .status();
            }
            fs::remove_file(&unit_path).map_err(|e| {
                format!("Gagal menghapus file unit {}: {e}", unit_path.display())
            })?;
            if is_systemd_running() {
                let _ = Command::new("systemctl")
                    .arg("daemon-reload")
                    .stdin(Stdio::null())
                    .status();
            }
            println!("[+] Systemd service {}.service dihapus.", cfg.service_name);
            removed_any = true;
        }
    }

    if check_all || cfg.method == AutostartMethod::UserSystemd {
        if let Some(unit_path) = user_systemd_unit_path(&cfg.service_name) {
            if unit_path.exists() {
                if is_systemd_running() {
                    let _ = Command::new("systemctl")
                        .args(["--user", "disable", "--now", &cfg.service_name])
                        .stdin(Stdio::null())
                        .status();
                }
                fs::remove_file(&unit_path).map_err(|e| {
                    format!("Gagal menghapus user unit {}: {e}", unit_path.display())
                })?;
                if is_systemd_running() {
                    let _ = Command::new("systemctl")
                        .args(["--user", "daemon-reload"])
                        .stdin(Stdio::null())
                        .status();
                }
                println!("[+] User systemd service {} dihapus.", cfg.service_name);
                removed_any = true;
            }
        }
    }

    if check_all || cfg.method == AutostartMethod::Cron {
        if has_cli_tool("crontab") {
            if let Ok(existing) = read_crontab() {
                let (updated, count) = remove_cron_autostart_lines(&existing, &cfg.service_name);
                if count > 0 {
                    write_crontab(&updated)?;
                    println!("[+] Entri autostart cron @reboot ({count} baris) dihapus.");
                    removed_any = true;
                }
            }
        }
    }

    if check_all || cfg.method == AutostartMethod::TermuxBoot {
        if let Some(script_path) = termux_boot_script_path(&cfg.service_name) {
            if script_path.exists() {
                fs::remove_file(&script_path).map_err(|e| {
                    format!("Gagal menghapus script {}: {e}", script_path.display())
                })?;
                println!("[+] Script Termux:Boot {} dihapus.", script_path.display());
                removed_any = true;
            }
        }
    }

    if !removed_any {
        println!("Autostart untuk '{}' memang belum terpasang.", cfg.service_name);
    }
    Ok(())
}

#[cfg(unix)]
fn run_autostart_status(cfg: &AutostartConfig) {
    let bin = invoked_bin_name();
    let sys_unit = systemd_unit_path(&cfg.service_name);
    let user_unit = user_systemd_unit_path(&cfg.service_name);
    let termux_script = termux_boot_script_path(&cfg.service_name);

    let mut found = false;
    println!("Service Name : {}", cfg.service_name);

    if sys_unit.exists() {
        found = true;
        let enabled = Command::new("systemctl")
            .args(["is-enabled", &cfg.service_name])
            .stdin(Stdio::null())
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let active = Command::new("systemctl")
            .args(["is-active", &cfg.service_name])
            .stdin(Stdio::null())
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        println!("Systemd      : TERPASANG ({})", sys_unit.display());
        println!("  Boot/Run   : enabled={enabled}, active={active}");
    }

    if let Some(ref u_path) = user_unit {
        if u_path.exists() {
            found = true;
            println!("User Systemd : TERPASANG ({})", u_path.display());
        }
    }

    if has_cli_tool("crontab") {
        if let Ok(existing) = read_crontab() {
            let entries: Vec<&str> = existing
                .lines()
                .filter(|l| is_cron_autostart_line(l, &cfg.service_name))
                .collect();
            if !entries.is_empty() {
                found = true;
                println!("Cron @reboot : TERPASANG");
                for e in entries {
                    println!("  {e}");
                }
            }
        }
    }

    if let Some(ref t_path) = termux_script {
        if t_path.exists() {
            found = true;
            println!("Termux:Boot  : TERPASANG ({})", t_path.display());
        }
    }

    if !found {
        println!("Autostart    : NONAKTIF (belum terpasang)");
        if is_systemd_running() {
            println!("Aktifkan     : sudo {bin} autostart on   (atau '{bin} autostart on' via cron)");
        } else {
            println!("Aktifkan     : {bin} autostart on");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_run_stop_restart_commands() {
        match parse_args_from(vec_s(&["run", "--phone", "62812345", "-m"])).expect("run") {
            CliAction::Run(cfg) => {
                assert_eq!(cfg.phone.as_deref(), Some("62812345"));
                assert!(cfg.memory_monitor);
                assert!(!cfg.daemon);
            }
            _ => panic!("expected Run"),
        }

        match parse_args_from(vec_s(&["start", "-p", "+62 812-345"])).expect("start") {
            CliAction::Run(cfg) => {
                assert_eq!(cfg.phone.as_deref(), Some("62812345"));
                assert!(cfg.daemon);
            }
            _ => panic!("expected Run daemon"),
        }

        match parse_args_from(vec_s(&["stop", "--force", "--timeout=5"])).expect("stop") {
            CliAction::Stop(cfg) => {
                assert!(cfg.force);
                assert_eq!(cfg.timeout_secs, 5);
            }
            _ => panic!("expected Stop"),
        }

        match parse_args_from(vec_s(&["restart", "--no-memory", "--no-phone", "-f"])).expect("restart") {
            CliAction::Restart(cfg) => {
                assert_eq!(cfg.memory_override, Some(false));
                assert_eq!(cfg.phone_override, Some(None));
                assert!(cfg.foreground);
            }
            _ => panic!("expected Restart"),
        }
    }

    #[test]
    fn preserves_legacy_flags_without_subcommand() {
        match parse_args_from(vec_s(&["--phone", "628999", "-m"])).expect("legacy") {
            CliAction::Run(cfg) => {
                assert_eq!(cfg.phone.as_deref(), Some("628999"));
                assert!(cfg.memory_monitor);
                assert!(!cfg.daemon);
            }
            _ => panic!("expected Run"),
        }

        match parse_args_from(Vec::<String>::new()).expect("empty") {
            CliAction::Run(cfg) => {
                assert!(!cfg.daemon);
            }
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn parses_help_version_status_logs() {
        assert!(matches!(
            parse_args_from(vec_s(&["--help"])).expect("help"),
            CliAction::Help(None)
        ));
        assert!(matches!(
            parse_args_from(vec_s(&["restart", "--help"])).expect("restart help"),
            CliAction::Help(Some(ref t)) if t == "restart"
        ));
        assert!(matches!(
            parse_args_from(vec_s(&["version"])).expect("version"),
            CliAction::Version
        ));
        assert!(matches!(
            parse_args_from(vec_s(&["status"])).expect("status"),
            CliAction::Status(_)
        ));
        match parse_args_from(vec_s(&["logs", "-n", "120", "-f"])).expect("logs") {
            CliAction::Logs(cfg) => {
                assert_eq!(cfg.lines, 120);
                assert!(cfg.follow);
            }
            _ => panic!("expected Logs"),
        }
    }

    #[test]
    fn rejects_unknown_command_and_flag() {
        assert!(parse_args_from(vec_s(&["unknown"])).is_err());
        assert!(parse_args_from(vec_s(&["run", "--invalid-flag"])).is_err());
        assert!(parse_args_from(vec_s(&["stop", "--timeout", "abc"])).is_err());
    }

    #[test]
    fn derives_state_path_from_pid_path() {
        assert_eq!(
            state_path_for(Path::new("/tmp/wabot.pid")),
            PathBuf::from("/tmp/wabot.state.json")
        );
        assert_eq!(
            state_path_for(Path::new("/tmp/custom_pid")),
            PathBuf::from("/tmp/custom_pid.state.json")
        );
    }

    #[test]
    fn resolves_data_dir_regardless_of_flag_order() {
        match parse_args_from(vec_s(&[
            "start",
            "--db",
            "/tmp/custom.db",
            "--data-dir",
            "/tmp/wabot-test-data",
        ]))
        .expect("start with data-dir")
        {
            CliAction::Run(cfg) => {
                assert_eq!(cfg.data_dir, PathBuf::from("/tmp/wabot-test-data"));
                assert_eq!(cfg.db_path, PathBuf::from("/tmp/custom.db"));
                assert_eq!(cfg.pid_file, PathBuf::from("/tmp/wabot-test-data/wabot.pid"));
                assert_eq!(cfg.log_file, PathBuf::from("/tmp/wabot-test-data/wabot.log"));
            }
            _ => panic!("expected Run"),
        }

        match parse_args_from(vec_s(&["logs", "--data-dir=/tmp/wabot-logs-dir"]))
            .expect("logs with data-dir")
        {
            CliAction::Logs(cfg) => {
                assert_eq!(cfg.data_dir, PathBuf::from("/tmp/wabot-logs-dir"));
                assert_eq!(cfg.pid_file, PathBuf::from("/tmp/wabot-logs-dir/wabot.pid"));
            }
            _ => panic!("expected Logs"),
        }
    }

    #[test]
    fn parses_update_flags_and_help() {
        match parse_args_from(vec_s(&["update", "--check", "--data-dir", "/tmp/wb-upd"]))
            .expect("update check")
        {
            CliAction::Update(cfg) => {
                assert!(cfg.check_only);
                assert!(!cfg.force);
                assert!(!cfg.restart);
                assert_eq!(cfg.data_dir, PathBuf::from("/tmp/wb-upd"));
                assert_eq!(cfg.pid_file, PathBuf::from("/tmp/wb-upd/wabot.pid"));
            }
            _ => panic!("expected Update"),
        }

        match parse_args_from(vec_s(&["self-update", "-f", "-r"])).expect("self-update") {
            CliAction::Update(cfg) => {
                assert!(!cfg.check_only);
                assert!(cfg.force);
                assert!(cfg.restart);
            }
            _ => panic!("expected Update"),
        }

        assert!(matches!(
            parse_args_from(vec_s(&["update", "--help"])).expect("update help"),
            CliAction::Help(Some(ref t)) if t == "update"
        ));
    }

    #[test]
    fn parses_logout_flags_and_help() {
        match parse_args_from(vec_s(&[
            "logout",
            "--data-dir",
            "/tmp/wb-out",
            "--yes",
            "--timeout",
            "5",
        ]))
        .expect("logout yes")
        {
            CliAction::Logout(cfg) => {
                assert!(cfg.yes);
                assert!(!cfg.force);
                assert_eq!(cfg.timeout_secs, 5);
                assert_eq!(cfg.data_dir, PathBuf::from("/tmp/wb-out"));
                assert_eq!(cfg.pid_file, PathBuf::from("/tmp/wb-out/wabot.pid"));
            }
            _ => panic!("expected Logout"),
        }

        match parse_args_from(vec_s(&["unpair", "-f", "--db", "/tmp/custom.sqlite"]))
            .expect("unpair force")
        {
            CliAction::Logout(cfg) => {
                assert!(cfg.yes);
                assert!(cfg.force);
                assert_eq!(cfg.db_path, Some(PathBuf::from("/tmp/custom.sqlite")));
            }
            _ => panic!("expected Logout"),
        }

        assert!(matches!(
            parse_args_from(vec_s(&["logout", "--help"])).expect("logout help"),
            CliAction::Help(Some(ref t)) if t == "logout"
        ));
    }

    #[test]
    fn parses_autostart_flags_and_help() {
        match parse_args_from(vec_s(&["autostart", "on", "--systemd", "--name", "wabot2.service", "-m"]))
            .expect("autostart on")
        {
            CliAction::Autostart(cfg) => {
                assert_eq!(cfg.action, AutostartAction::Enable);
                assert_eq!(cfg.method, AutostartMethod::Systemd);
                assert_eq!(cfg.service_name, "wabot2");
                assert_eq!(cfg.memory_override, Some(true));
            }
            _ => panic!("expected Autostart"),
        }

        match parse_args_from(vec_s(&["autostart", "off", "--cron"]))
            .expect("autostart off")
        {
            CliAction::Autostart(cfg) => {
                assert_eq!(cfg.action, AutostartAction::Disable);
                assert_eq!(cfg.method, AutostartMethod::Cron);
                assert_eq!(cfg.service_name, "wa-bot");
            }
            _ => panic!("expected Autostart"),
        }

        match parse_args_from(vec_s(&["autostart"])).expect("autostart bare") {
            CliAction::Autostart(cfg) => {
                assert_eq!(cfg.action, AutostartAction::Status);
                assert_eq!(cfg.method, AutostartMethod::Auto);
            }
            _ => panic!("expected Autostart"),
        }

        assert!(matches!(
            parse_args_from(vec_s(&["autostart", "--help"])).expect("autostart help"),
            CliAction::Help(Some(ref t)) if t == "autostart"
        ));
    }

    #[test]
    fn formats_systemd_unit_and_cron_lines_cleanly() {
        let run_cfg = RunConfig {
            phone: Some("628123".to_string()),
            data_dir: PathBuf::from("/var/lib/wa bot"),
            db_path: PathBuf::from("/var/lib/wa bot/whatsapp.db"),
            pid_file: PathBuf::from("/var/lib/wa bot/wabot.pid"),
            log_file: PathBuf::from("/var/lib/wa bot/wabot.log"),
            memory_monitor: true,
            daemon: false,
            daemon_child: false,
            no_autostart: false,
            workdir: PathBuf::from("/root"),
        };

        let unit = build_systemd_unit_content(
            "wa-bot",
            Path::new("/usr/local/bin/wa-bot"),
            &run_cfg,
            None,
            false,
            true,
        );
        assert!(unit.contains("Type=simple"));
        assert!(unit.contains("Restart=always"));
        assert!(unit.contains("ExecStart=/usr/local/bin/wa-bot run --data-dir \"/var/lib/wa bot\""));
        assert!(unit.contains("StandardOutput=append:\"/var/lib/wa bot/wabot.log\""));

        let cron_line = build_cron_autostart_line(
            Path::new("/usr/local/bin/wa-bot"),
            &run_cfg,
            "wa-bot",
        );
        assert!(cron_line.starts_with("@reboot /usr/local/bin/wa-bot start "));
        assert!(cron_line.contains("'/var/lib/wa bot'"));

        let updated = upsert_cron_autostart_line("0 * * * * echo hi\n@reboot old # wa-bot-autostart:wa-bot\n", &cron_line, "wa-bot");
        assert!(updated.contains("0 * * * * echo hi"));
        assert!(!updated.contains("@reboot old"));
        assert_eq!(updated.lines().filter(|l| l.contains("wa-bot-autostart")).count(), 1);

        let (cleaned, removed) = remove_cron_autostart_lines(&updated, "wa-bot");
        assert_eq!(removed, 1);
        assert_eq!(cleaned, "0 * * * * echo hi\n");

        assert_eq!(
            parse_systemd_unit_from_cgroup("0::/system.slice/wa-bot.service\n"),
            Some(("wa-bot.service".to_string(), false))
        );
        assert_eq!(
            parse_systemd_unit_from_cgroup("0::/user.slice/user-1000.slice/user@1000.service/app.slice/wa-bot.service\n"),
            Some(("wa-bot.service".to_string(), true))
        );
    }
}
