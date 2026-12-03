use whatsapp_rust::bot::MessageContext;

use super::{is_group_chat, is_owner, BotContext, BoxFut, Command, CommandResult};

pub struct GroupAccess;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupMode {
    /// Semua grup aktif kecuali yang masuk blacklist
    All,
    /// Hanya aktif di grup yang terdaftar di whitelist (dan tidak di-blacklist)
    Whitelist,
}

impl GroupMode {
    pub fn as_str(self) -> &'static str {
        match self {
            GroupMode::All => "all",
            GroupMode::Whitelist => "whitelist",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        if s.eq_ignore_ascii_case("whitelist") {
            GroupMode::Whitelist
        } else {
            GroupMode::All
        }
    }
}

pub fn normalize_group_id(raw: &str) -> Option<String> {
    let clean = raw.trim();
    if clean.is_empty() {
        return None;
    }
    if clean.ends_with("@g.us") {
        let prefix = clean.trim_end_matches("@g.us");
        if !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_digit() || c == '-') {
            return Some(clean.to_string());
        }
        return None;
    }
    if clean.chars().all(|c| c.is_ascii_digit() || c == '-') && clean.len() >= 8 {
        return Some(format!("{clean}@g.us"));
    }
    None
}

fn parse_group_targets(ctx: &MessageContext, rest: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for token in rest.split(|c: char| c.is_whitespace() || c == ',') {
        if let Some(jid) = normalize_group_id(token) {
            if !ids.contains(&jid) {
                ids.push(jid);
            }
        }
    }
    if ids.is_empty() && is_group_chat(&ctx.info.source.chat) {
        ids.push(ctx.info.source.chat.to_string());
    }
    ids
}

impl Command for GroupAccess {
    fn name(&self) -> &'static str {
        "gc"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["group", "aksesgc", "whitelist", "blacklist"]
    }

    fn description(&self) -> &'static str {
        "Atur whitelist/blacklist multi-grup"
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a MessageContext,
        args: &'a str,
        bot: &'a BotContext,
    ) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            if !is_owner(ctx, bot).await {
                ctx.reply_quoting("Perintah ini khusus untuk *Owner* bot.").await?;
                return Ok(());
            }

            let (subcmd, rest) = match args.trim().split_once(' ') {
                Some((s, r)) => (s.trim().to_lowercase(), r.trim()),
                None => (args.trim().to_lowercase(), ""),
            };

            match subcmd.as_str() {
                "id" => {
                    if is_group_chat(&ctx.info.source.chat) {
                        ctx.reply_quoting(format!(
                            "*ID GRUP*\n────────────────\n`{}`",
                            ctx.info.source.chat
                        ))
                        .await?;
                    } else {
                        ctx.reply_quoting("Jalankan `/gc id` di dalam grup untuk melihat ID grup.")
                            .await?;
                    }
                }
                "mode" => {
                    let target_mode = rest.to_lowercase();
                    match target_mode.as_str() {
                        "all" | "semua" | "public" | "blacklist" => {
                            bot.set_group_mode(GroupMode::All);
                            ctx.reply_quoting(
                                "*MODE GRUP : SEMUA*\n────────────────\nBot aktif di semua grup kecuali yang masuk blacklist.",
                            )
                            .await?;
                        }
                        "whitelist" | "wl" | "khusus" => {
                            bot.set_group_mode(GroupMode::Whitelist);
                            ctx.reply_quoting(
                                "*MODE GRUP : WHITELIST*\n────────────────\nBot hanya aktif di grup yang terdaftar di whitelist.",
                            )
                            .await?;
                        }
                        _ => {
                            ctx.reply_quoting("Gunakan `/gc mode all` atau `/gc mode whitelist`.")
                                .await?;
                        }
                    }
                }
                "allow" | "wl" | "whitelist" | "add" => {
                    let targets = parse_group_targets(ctx, rest);
                    if targets.is_empty() {
                        ctx.reply_quoting(
                            "Jalankan di dalam grup atau sertakan ID grup.\nContoh: `/gc allow 120363xxx@g.us 120363yyy@g.us`",
                        )
                        .await?;
                        return Ok(());
                    }
                    let added = bot.allow_groups(&targets);
                    let list = targets
                        .iter()
                        .map(|g| format!("• `{g}`"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    ctx.reply_quoting(format!(
                        "*WHITELIST DIPERBARUI*\n────────────────\nDitambahkan : {added} grup\n{list}"
                    ))
                    .await?;
                }
                "unallow" | "unwl" | "del" | "remove" => {
                    let targets = parse_group_targets(ctx, rest);
                    if targets.is_empty() {
                        ctx.reply_quoting("Jalankan di dalam grup atau sertakan ID grup.")
                            .await?;
                        return Ok(());
                    }
                    let removed = bot.unallow_groups(&targets);
                    ctx.reply_quoting(format!("{removed} grup dihapus dari whitelist."))
                        .await?;
                }
                "block" | "bl" | "blacklist" | "ban" => {
                    let targets = parse_group_targets(ctx, rest);
                    if targets.is_empty() {
                        ctx.reply_quoting(
                            "Jalankan di dalam grup atau sertakan ID grup.\nContoh: `/gc block 120363xxx@g.us 120363yyy@g.us`",
                        )
                        .await?;
                        return Ok(());
                    }
                    let added = bot.block_groups(&targets);
                    let list = targets
                        .iter()
                        .map(|g| format!("• `{g}`"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    ctx.reply_quoting(format!(
                        "*BLACKLIST DIPERBARUI*\n────────────────\nDiblokir : {added} grup\n{list}"
                    ))
                    .await?;
                }
                "unblock" | "unbl" | "unban" => {
                    let targets = parse_group_targets(ctx, rest);
                    if targets.is_empty() {
                        ctx.reply_quoting("Jalankan di dalam grup atau sertakan ID grup.")
                            .await?;
                        return Ok(());
                    }
                    let removed = bot.unblock_groups(&targets);
                    ctx.reply_quoting(format!("{removed} grup dihapus dari blacklist."))
                        .await?;
                }
                "list" | "daftar" => {
                    let mode = bot.get_group_mode();
                    let wl = bot.get_whitelist();
                    let bl = bot.get_blacklist();

                    let mut out = format!(
                        "*AKSES MULTI-GRUP*\n────────────────\nMode : {}\n\n*Whitelist* — {} grup\n",
                        match mode {
                            GroupMode::All => "Semua grup kecuali blacklist",
                            GroupMode::Whitelist => "Khusus grup whitelist",
                        },
                        wl.len()
                    );
                    if wl.is_empty() {
                        out.push_str("_Kosong_\n");
                    } else {
                        for g in &wl {
                            out.push_str(&format!("• `{g}`\n"));
                        }
                    }

                    out.push_str(&format!("\n*Blacklist* — {} grup\n", bl.len()));
                    if bl.is_empty() {
                        out.push_str("_Kosong_\n");
                    } else {
                        for g in &bl {
                            out.push_str(&format!("• `{g}`\n"));
                        }
                    }

                    ctx.reply_quoting(out.trim_end()).await?;
                }
                _ => {
                    let mode_label = match bot.get_group_mode() {
                        GroupMode::All => "Semua grup kecuali blacklist",
                        GroupMode::Whitelist => "Khusus whitelist",
                    };
                    let wl_len = bot.get_whitelist().len();
                    let bl_len = bot.get_blacklist().len();
                    let current_info = if is_group_chat(&ctx.info.source.chat) {
                        let chat = ctx.info.source.chat.to_string();
                        let allowed = bot.is_group_allowed(&chat);
                        format!(
                            "Grup ini : `{chat}`\nStatus : {}\n",
                            if allowed { "Diizinkan" } else { "Dibatasi" }
                        )
                    } else {
                        String::new()
                    };

                    let text = format!(
                        "*AKSES GRUP*\n\
                         ────────────────\n\
                         Mode : {mode_label}\n\
                         Whitelist : {wl_len} grup\n\
                         Blacklist : {bl_len} grup\n\
                         {current_info}\n\
                         • `/gc mode all|whitelist`\n\
                         • `/gc allow [id1 id2]` — Izinkan grup\n\
                         • `/gc block [id1 id2]` — Blokir grup\n\
                         • `/gc unallow|unblock [id]` — Hapus\n\
                         • `/gc list` — Lihat semua daftar\n\
                         • `/gc id` — Salin ID grup ini"
                    );
                    ctx.reply_quoting(text).await?;
                }
            }

            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_group_ids() {
        assert_eq!(
            normalize_group_id("120363123456789012"),
            Some("120363123456789012@g.us".to_string())
        );
        assert_eq!(
            normalize_group_id("120363123456789012@g.us"),
            Some("120363123456789012@g.us".to_string())
        );
        assert_eq!(normalize_group_id("invalid"), None);
    }
}
