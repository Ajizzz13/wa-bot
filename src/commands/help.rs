use whatsapp_rust::bot::MessageContext;

use super::{BotContext, BoxFut, Command, CommandResult};

pub struct Help;

fn format_uptime(secs: u64) -> String {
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

impl Command for Help {
    fn name(&self) -> &'static str {
        "help"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["menu", "bantuan"]
    }

    fn description(&self) -> &'static str {
        "Tampilkan daftar menu bot"
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a MessageContext,
        _args: &'a str,
        bot: &'a BotContext,
    ) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let sender_raw = ctx.info.source.sender.to_string();
            let mut display_phone = sender_raw
                .split('@')
                .next()
                .unwrap_or(&sender_raw)
                .split(':')
                .next()
                .unwrap_or(&sender_raw)
                .to_string();

            if let Ok(Some(entry)) = ctx.client.get_lid_pn_entry(&ctx.info.source.sender).await {
                display_phone = entry.phone_number.to_string();
            }

            let uptime = format_uptime(bot.start_time.elapsed().as_secs());
            let is_user_owner = super::is_owner(ctx, bot).await;
            let role_label = if is_user_owner { "Owner" } else { "User" };
            let visible_total = if is_user_owner {
                bot.commands.len()
            } else {
                bot.commands.len().saturating_sub(6)
            };

            let owner_block = if is_user_owner {
                "\n*OWNER*\n\
                 ────────────────\n\
                 • `/online <id>` — Cek status FF\n\
                 • `/online watch <id> <interval>` — Jadwal cek FF\n\
                 • `/online watch list` / `stop` — Kelola jadwal\n\
                 • `/swgc [id_grup] <teks>` — Upload SW Grup\n\
                 • `/gc mode all|whitelist|blacklist` — Mode akses grup\n\
                 • `/gc allow|block [id]` — Atur daftar grup\n\
                 • `/gc list [allow|block]` — Daftar grup bot\n\
                 • `/private on|off` — Atur akses grup\n\
                 • `/owner add|del|list` — Kelola owner\n\
                 • `/autoupdate on|off` — Toggle auto-update\n\
                 • `/update webhook auto|<url>` — Atur webhook\n\
                 • `/update now` — Update manual sekarang\n"
            } else {
                ""
            };

            let menu = format!(
                "*Z-BOT MENU*\n\
                 ────────────────\n\
                 User : @{display_phone}\n\
                 Role : {role_label}\n\
                 Uptime : {uptime}\n\
                 Fitur : {visible_total}\n\n\
                 *DOWNLOADER*\n\
                 ────────────────\n\
                 • `/yt <link>` — Video YouTube\n\
                 • `/ytmp3 <link>` — Audio YouTube\n\
                 • `/tt <link>` — Foto/video TikTok\n\
                 • `/ig <link>` — Foto/video Instagram\n\
                 • `/fb <link>` — Video Facebook\n\n\
                 *CREATIVE*\n\
                 ────────────────\n\
                 • `/s [atas | bawah]` — Buat stiker\n\
                 • `/brat <teks>` — Stiker teks Brat\n\
                 • `/hd [2x|4x]` — Upscale gambar HD\n\
                 • `/rvo` — Buka media 1x lihat\n\n\
                 *GAMES*\n\
                 ────────────────\n\
                 • `/family100` — Kuis multi-jawaban\n\
                 • `/caklontong` — Teka-teki Cak Lontong\n\
                 • `/asahotak` — Kuis asah otak\n\
                 • `/susunkata` — Susun huruf acak\n\
                 • `/siapakahaku` — Tebak tokoh/benda\n\
                 • `/tebakkata` — Tebak kata petunjuk\n\
                 • `/tebaktebakan` — Tebak-tebakan santai\n\
                 • `/lengkapikalimat` — Lengkapi peribahasa\n\
                 • `/tebakkimia` — Tebak unsur kimia\n\
                 • `/tebakgambar` — Kuis tebak gambar\n\
                 • `/tebakbendera` — Tebak bendera negara\n\
                 • `/bomb` — Buka kotak hindari bom\n\
                 • `/minesweeper` — Minesweeper 5x5\n\
                 • `/hangman` — Tebak kata per huruf\n\
                 • `/angka` — Tebak angka 1-100\n\
                 • `/suit [@user]` — Suit bot atau PvP\n\
                 • `/slot` — Putar slot poin\n\
                 • `/blackjack` — Kartu 21 lawan dealer\n\
                 • `/ww` — Werewolf multi-pemain\n\
                 • `/hint` — Petunjuk kuis aktif\n\
                 • `/nyerah` — Akhiri game aktif\n\
                 • `/top` — Leaderboard poin\n\
                 • `/poin` — Cek poin kamu\n\n\
                 *SYSTEM*\n\
                 ────────────────\n\
                 • `/ping` — Cek status & RAM\n\
                 • `/uptime` — Info waktu aktif\n\
                 • `/help` — Tampilkan menu\n\
                 {owner_block}\n\
                 _Tips: Ketik jawaban game langsung di chat tanpa garis miring._"
            );

            ctx.reply_quoting(menu).await?;
            Ok(())
        })
    }
}
