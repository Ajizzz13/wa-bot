mod cli;
mod commands;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use commands::CommandRegistry;
use whatsapp_rust::pair_code::PairCodeOptions;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::store::DevicePropsOverride;

#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

static MEMORY_MONITOR_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn read_proc_rss_anon_kb() -> (Option<u64>, Option<u64>) {
    use std::io::Read;

    let mut buf = [0u8; 4096];
    let Ok(mut file) = std::fs::File::open("/proc/self/status") else {
        return (None, None);
    };
    let mut len = 0usize;
    while len < buf.len() {
        match file.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(_) => break,
        }
    }

    let mut rss_kb: Option<u64> = None;
    let mut anon_kb: Option<u64> = None;
    let text = String::from_utf8_lossy(&buf[..len]);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss_kb = rest.split_whitespace().next().and_then(|v| v.parse().ok());
        } else if let Some(rest) = line.strip_prefix("RssAnon:") {
            anon_kb = rest.split_whitespace().next().and_then(|v| v.parse().ok());
        }
        if rss_kb.is_some() && anon_kb.is_some() {
            break;
        }
    }
    (rss_kb, anon_kb)
}

pub fn bot_memory_stat() -> String {
    let (rss_kb, anon_kb) = read_proc_rss_anon_kb();

    match (rss_kb, anon_kb) {
        (Some(rss), Some(anon)) => {
            let rss_mb = rss as f64 / 1024.0;
            let anon_mb = anon as f64 / 1024.0;
            format!("RSS: {rss_mb:.1} MB ({rss} kB) | Heap/Anon: {anon_mb:.1} MB")
        }
        (Some(rss), None) => {
            let rss_mb = rss as f64 / 1024.0;
            format!("RSS: {rss_mb:.1} MB ({rss} kB)")
        }
        _ => "RAM: N/A".to_string(),
    }
}

pub fn media_memory_checkpoint(stage: &str) {
    if !has_memory_flag() {
        return;
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        let heap = libc::mallinfo2();
        eprintln!(
            "[RAM {stage}] {} | heap-live: {:.1} MB | arena-free: {:.1} MB | mmap-live: {:.1} MB",
            bot_memory_stat(),
            heap.uordblks as f64 / 1024.0 / 1024.0,
            heap.fordblks as f64 / 1024.0 / 1024.0,
            heap.hblkhd as f64 / 1024.0 / 1024.0,
        );
    }

    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    eprintln!("[RAM {stage}] {}", bot_memory_stat());
}

fn has_memory_flag() -> bool {
    MEMORY_MONITOR_ENABLED.load(Ordering::Relaxed)
}

pub fn trim_process_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }

    #[cfg(target_env = "musl")]
    unsafe {
        libmimalloc_sys::mi_collect(true);
    }
}

fn configure_memory_allocator() {
    #[cfg(target_os = "linux")]
    unsafe {
        // Mencegah kernel mempromosikan heap bot ke blok 2 MB (AnonHugePages).
        let _ = libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0);
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 64 * 1024);
    }
}
async fn log_inbound_message(ctx: &whatsapp_rust::bot::MessageContext, text: &str) {
    let push_name = {
        let trimmed = ctx.info.push_name.trim();
        if trimmed.is_empty() {
            "Anonim"
        } else {
            trimmed
        }
    };

    let sender = &ctx.info.source.sender;
    let lid_entry = ctx.client.get_lid_pn_entry(sender).await.ok().flatten();
    let phone: &str = lid_entry
        .as_ref()
        .map(|entry| entry.phone_number.as_ref())
        .unwrap_or_else(|| sender.user_base());

    let chat = &ctx.info.source.chat;
    let is_status = commands::is_status_broadcast(chat);
    let is_broadcast = !is_status && commands::is_broadcast_chat(chat);
    let is_channel = commands::is_newsletter_chat(chat);
    let is_group = commands::is_group_chat(chat);
    let mem = bot_memory_stat();

    eprintln!();
    if is_status {
        eprintln!("┏━━━ [ 📸 STATUS / SW ] ━━━");
        eprintln!("┃ 👤 Pengirim : {push_name} ({phone})");
        eprintln!("┃ 📊 Metrik   : Status (SW) • {mem}");
    } else if is_broadcast {
        eprintln!("┏━━━ [ 📢 BROADCAST ] ━━━");
        eprintln!("┃ 👤 Pengirim : {push_name} ({phone})");
        eprintln!("┃ 🏷️ List     : {chat}");
        eprintln!("┃ 📊 Metrik   : Broadcast • {mem}");
    } else if is_channel {
        eprintln!("┏━━━ [ 📰 CHANNEL ] ━━━");
        eprintln!("┃ 👤 Pengirim : {push_name} ({phone})");
        eprintln!("┃ 🏷️ Channel  : {chat}");
        eprintln!("┃ 📊 Metrik   : Channel • {mem}");
    } else if is_group {
        eprintln!("┏━━━ [ 👥 GROUP INBOUND ] ━━━");
        eprintln!("┃ 👤 Pengirim : {push_name} ({phone})");
        eprintln!("┃ 🏷️ Grup     : {chat}");
        eprintln!("┃ 📊 Metrik   : Group Chat • {mem}");
    } else {
        eprintln!("┏━━━ [ ✉️ INBOUND ] ━━━");
        eprintln!("┃ 👤 Pengirim : {push_name} ({phone})");
        eprintln!("┃ 📊 Metrik   : Private Chat • {mem}");
    }
    eprintln!("┃ 💬 Pesan    :");
    for line in text.lines() {
        eprintln!("┃   {line}");
    }
    eprintln!("┗━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
}


async fn wait_for_shutdown_signal(term_watcher: Option<cli::TerminalWatcher>) -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sighup = if term_watcher.is_some() {
            signal(SignalKind::hangup()).ok()
        } else {
            None
        };

        let term_fut = async {
            match sigterm.as_mut() {
                Some(s) => {
                    let _ = s.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let hup_fut = async {
            match sighup.as_mut() {
                Some(s) => {
                    let _ = s.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let disconnect_fut = async {
            match term_watcher {
                Some(watcher) => loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if watcher.is_disconnected(true) {
                        break;
                    }
                },
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT (Ctrl-C)",
            _ = term_fut => "SIGTERM",
            _ = hup_fut => "SIGHUP (terminal terputus)",
            _ = disconnect_fut => "Terminal/SSH terputus",
        }
    }
    #[cfg(not(unix))]
    {
        let _ = term_watcher;
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl-C"
    }
}

fn execute_run(cfg: cli::RunConfig) -> Result<(), Box<dyn std::error::Error>> {
    if cfg.daemon {
        cli::start_daemon(&cfg)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        return Ok(());
    }

    if !cfg.daemon_child {
        if let Some(method) = cli::ensure_default_autostart_passive(&cfg) {
            eprintln!(
                "[AutoStart] Auto-start saat reboot AKTIF ({method}; pakai --no-autostart untuk menonaktifkan)."
            );
        }
    }

    if cfg.daemon_child {
        cli::ignore_sighup();
    }
    let term_watcher = (!cfg.daemon_child && !cli::is_sighup_ignored())
        .then(cli::TerminalWatcher::capture);

    cli::set_active_data_dir(&cfg.data_dir);
    if let Some(parent) = cfg.db_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    if cfg.workdir.is_dir() {
        let _ = std::env::set_current_dir(&cfg.workdir);
    }

    let _pid_guard = cli::prepare_run_pid(&cfg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;

    configure_memory_allocator();
    MEMORY_MONITOR_ENABLED.store(cfg.memory_monitor, Ordering::Relaxed);

    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(4)
        .thread_keep_alive(Duration::from_secs(5))
        .enable_all()
        .build()?;
    let res = rt.block_on(run_bot_async(cfg, term_watcher));
    rt.shutdown_timeout(Duration::from_secs(2));
    res
}

fn main() {
    let action = match cli::parse_args_from(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    };

    match action {
        cli::CliAction::Help(topic) => {
            cli::print_help(topic.as_deref());
        }
        cli::CliAction::Version => {
            cli::print_version();
        }
        cli::CliAction::Status(cfg) => {
            cli::show_status(&cfg);
        }
        cli::CliAction::Logs(cfg) => {
            if let Err(e) = cli::show_logs(&cfg) {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        cli::CliAction::Update(cfg) => {
            if let Err(e) = cli::run_update(&cfg) {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        cli::CliAction::Logout(cfg) => {
            if let Err(e) = cli::run_logout(&cfg) {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        cli::CliAction::Autostart(cfg) => {
            if let Err(e) = cli::run_autostart(&cfg) {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        cli::CliAction::Stop(cfg) => {
            if let Err(e) = cli::stop_bot(&cfg) {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        cli::CliAction::Restart(cfg) => {
            let stop_cfg = cli::StopConfig {
                pid_file: cfg.pid_file.clone(),
                force: cfg.force,
                timeout_secs: cfg.timeout_secs,
            };
            if let Err(e) = cli::stop_bot(&stop_cfg) {
                eprintln!("Error saat menghentikan bot: {e}");
                std::process::exit(1);
            }
            let run_cfg = cli::build_restart_run_config(&cfg);
            if let Err(e) = execute_run(run_cfg) {
                eprintln!("Error saat memulai ulang bot: {e}");
                std::process::exit(1);
            }
        }
        cli::CliAction::Run(cfg) => {
            if let Err(e) = execute_run(cfg) {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
    }
}

fn init_tracing_if_enabled() {
    let Ok(filter_val) = std::env::var("RUST_LOG") else {
        return;
    };
    if filter_val.trim().is_empty() {
        return;
    }
    if let Ok(filter) = tracing_subscriber::EnvFilter::try_from_default_env() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(true)
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .try_init();
    }
}

async fn run_bot_async(
    cfg: cli::RunConfig,
    term_watcher: Option<cli::TerminalWatcher>,
) -> Result<(), Box<dyn std::error::Error>> {
    init_tracing_if_enabled();
    let db = cfg.db_path;
    eprintln!("data dir  : {}", cfg.data_dir.display());
    eprintln!("session db: {}", db.display());
    eprintln!("pid file  : {} (PID {})", cfg.pid_file.display(), std::process::id());

    if !db.exists() {
        if let Ok(cwd) = std::env::current_dir() {
            if cwd != cfg.data_dir && cwd.join("whatsapp.db").exists() {
                eprintln!(
                    "[Info] Database baru akan dibuat di {}. Ditemukan 'whatsapp.db' lama di {} — pindahkan file data lama ke {} jika ingin melanjutkan sesi sebelumnya.",
                    db.display(),
                    cwd.display(),
                    cfg.data_dir.display()
                );
            }
        }
    }

    let mem_monitor = cfg.memory_monitor;
    if mem_monitor {
        eprintln!("[RAM Monitor] AKTIF: Logging usage RAM realtime (interval 5s & per pesan)");
        tokio::spawn(async {
            let mut ticker = tokio::time::interval(Duration::from_secs(5));
            loop {
                ticker.tick().await;
                eprintln!("[RAM Ticker] {}", bot_memory_stat());
            }
        });
    }

    let db_str = db.to_string_lossy();
    let store = SqliteStore::open(&db_str).await?;

    let phone_opt = cfg.phone;
    let registry = Arc::new(CommandRegistry::new(phone_opt.clone()));
    let reg = registry.clone();

    let scheds_for_sched = Arc::clone(&registry.bot_ctx.schedules);
    let owners_for_sched = Arc::clone(&registry.bot_ctx.extra_owners);
    let auto_update_flag = Arc::clone(&registry.bot_ctx.auto_update);
    let webhook_secret = Arc::clone(&registry.bot_ctx.webhook_secret);
    let update_notify = Arc::clone(&registry.bot_ctx.update_notify);
    let http_for_updater = registry.bot_ctx.http.clone();
    let client_slot: Arc<Mutex<Option<Arc<whatsapp_rust::prelude::Client>>>> =
        Arc::new(Mutex::new(None));

    tokio::spawn(commands::autoupdate::run_webhook_server(
        Arc::clone(&auto_update_flag),
        webhook_secret,
        Arc::clone(&update_notify),
    ));

    {
        let reg_maint = Arc::clone(&registry);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            // Lewati tick pertama saat startup.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                reg_maint.bot_ctx.games.cleanup_all_expired();
                reg_maint
                    .bot_ctx
                    .prune_view_once(Duration::from_secs(30 * 60));
                trim_process_memory();
            }
        });
    }

    let mut builder = Bot::builder()
        .with_backend(store)
        .with_device_props(
            DevicePropsOverride::new()
                .with_os("Windows")
                .with_platform_type(wa::device_props::PlatformType::CHROME),
        )
        .skip_history_sync()
        .on_pair_code(|code, timeout| async move {
            eprintln!("\n========================================");
            eprintln!(" WHATSAPP PAIRING CODE:  {}", code);
            eprintln!(" Berlaku: {} detik", timeout.as_secs());
            eprintln!(" Masukkan kode ini di WhatsApp HP:");
            eprintln!(" Perangkat Tertaut > Tautkan dengan nomor telepon");
            eprintln!("========================================\n");
        })
        .on_pair_code_error(|err, _| async move {
            eprintln!("Pair code error: {:?}", err);
        })
        .on_connected({
            let client_slot = Arc::clone(&client_slot);
            let scheds_for_sched = Arc::clone(&scheds_for_sched);
            let owners_for_sched = Arc::clone(&owners_for_sched);
            let auto_update_flag = Arc::clone(&auto_update_flag);
            let update_notify = Arc::clone(&update_notify);
            let http_for_updater = http_for_updater.clone();
            move |client| {
                let client_slot = Arc::clone(&client_slot);
                let scheds_for_sched = Arc::clone(&scheds_for_sched);
                let owners_for_sched = Arc::clone(&owners_for_sched);
                let auto_update_flag = Arc::clone(&auto_update_flag);
                let update_notify = Arc::clone(&update_notify);
                let http_for_updater = http_for_updater.clone();
                async move {
                    eprintln!("\n[+] Berhasil terhubung ke WhatsApp!");
                    if let Ok(mut slot) = client_slot.lock() {
                        *slot = Some(Arc::clone(&client));
                    }
                    static STARTED: std::sync::atomic::AtomicBool =
                        std::sync::atomic::AtomicBool::new(false);
                    if !STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        tokio::spawn(commands::online::run_scheduler(
                            Arc::clone(&client_slot),
                            scheds_for_sched,
                            Arc::clone(&owners_for_sched),
                        ));
                        tokio::spawn(commands::autoupdate::run_auto_updater(
                            client_slot,
                            auto_update_flag,
                            owners_for_sched,
                            http_for_updater,
                            update_notify,
                        ));
                    }
                }
            }
        })
        .on_logged_out(|info| async move {
            eprintln!("[-] Sesi logout / dihentikan: reason={:?}, on_connect={}", info.reason, info.on_connect);
            eprintln!("[-] Sesi WhatsApp di database sudah dicabut/di-logout.");
            eprintln!("[-] Membutuhkan pairing ulang. Menunggu 15 detik sebelum keluar...");
            tokio::time::sleep(Duration::from_secs(15)).await;
        })
        .on_message(move |ctx| {
            let reg = reg.clone();
            async move {
                let text = commands::extract_message_text(&ctx.message);
                let is_non_chat = commands::is_broadcast_chat(&ctx.info.source.chat)
                    || commands::is_newsletter_chat(&ctx.info.source.chat);

                // Simpan pesan view-once ke cache per-chat agar bisa dibuka dengan /rvo
                if !is_non_chat && ctx.message.is_view_once() {
                    let chat_id = ctx.info.source.chat.to_string();
                    reg.bot_ctx.store_view_once(chat_id, Arc::clone(&ctx.message));
                }

                // Jika pesan dari bot sendiri (is_from_me), hanya proses jika berupa command berawalan '/'
                if ctx.info.source.is_from_me {
                    if let Some(t) = text {
                        if !t.starts_with('/') {
                            return;
                        }
                    } else {
                        return;
                    }
                }

                // Cetak log vertikal berstruktur jika pesan memiliki teks
                if let Some(t) = text {
                    log_inbound_message(&ctx, t).await;
                }

                if is_non_chat {
                    return;
                }

                let handled = reg.dispatch(&ctx).await;
                if handled && mem_monitor {
                    eprintln!("[RAM Setelah Command] {}", bot_memory_stat());
                }
            }
        });

    if let Some(phone) = phone_opt {
        eprintln!("Menggunakan nomor pairing: {phone}");
        builder = builder.with_pair_code(PairCodeOptions {
            phone_number: phone,
            show_push_notification: true,
            ..Default::default()
        });
    } else {
        eprintln!("Catatan: Tanpa --phone/WA_PHONE. Menggunakan session database yang ada.");
    }

    let bot = builder.build().await?;
    let mut bot = bot.spawn();

    tokio::select! {
        reason = &mut bot => {
            eprintln!("session ended: {reason:?}");
        }
        sig = wait_for_shutdown_signal(term_watcher) => {
            eprintln!("[CLI] Menerima {sig}, menghentikan bot secara graceful...");
            tokio::time::timeout(Duration::from_secs(5), bot.shutdown())
                .await
                .ok();
        }
    }
    Ok(())
}
