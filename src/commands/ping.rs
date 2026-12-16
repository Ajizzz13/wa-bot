use std::time::Instant;

use whatsapp_rust::bot::MessageContext;

use super::{BotContext, BoxFut, Command, CommandResult};

pub struct Ping;

fn get_rss_mb() -> String {
    let rss_mb = crate::read_proc_rss_anon_kb()
        .0
        .map(|kb| kb as f64 / 1024.0)
        .unwrap_or(0.0);
    format!("{rss_mb:.1} MB")
}

fn format_duration(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    let rem_secs = secs % 60;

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
    parts.push(format!("{rem_secs}d"));
    parts.join(" ")
}

impl Command for Ping {
    fn name(&self) -> &'static str {
        "ping"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["p", "speed", "status"]
    }

    fn description(&self) -> &'static str {
        "Cek respons dan status bot"
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a MessageContext,
        _args: &'a str,
        bot: &'a BotContext,
    ) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let start = Instant::now();

            let rss = get_rss_mb();
            let uptime = format_duration(bot.start_time.elapsed().as_secs());
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

            let text = format!(
                "*STATUS BOT*\n\
                 ────────────────\n\
                 Respon : {elapsed_ms:.2} ms\n\
                 RAM : {rss}\n\
                 Uptime : {uptime}\n\
                 Status : Aktif"
            );

            ctx.reply_quoting(text).await?;
            Ok(())
        })
    }
}
