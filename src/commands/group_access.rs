use std::collections::HashMap;

use whatsapp_rust::bot::MessageContext;

use super::{is_group_chat, is_owner, BotContext, BoxFut, Command, CommandResult};

pub struct GroupAccess;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupMode {
    /// Aktif di semua grup (mengabaikan whitelist dan blacklist)
    All,
    /// Hanya aktif di grup yang terdaftar di whitelist
    Whitelist,
    /// Aktif di semua grup kecuali yang terdaftar di blacklist
    Blacklist,
}

impl GroupMode {
    pub fn as_str(self) -> &'static str {
        match self {
            GroupMode::All => "all",
            GroupMode::Whitelist => "whitelist",
            GroupMode::Blacklist => "blacklist",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GroupMode::All => "All (Semua grup)",
            GroupMode::Whitelist => "Whitelist (Hanya grup allow)",
            GroupMode::Blacklist => "Blacklist (Tolak grup block)",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "whitelist" => GroupMode::Whitelist,
            "blacklist" => GroupMode::Blacklist,
            _ => GroupMode::All,
        }
    }
}

pub fn normalize_group_id(raw: &str) -> Option<String> {
    let clean = raw.trim();
    if clean.is_empty() {
        return None;
    }
    let lower = clean.to_ascii_lowercase();
    if let Some(prefix_raw) = lower.strip_suffix("@g.us") {
        let prefix = prefix_raw.split(':').next().unwrap_or(prefix_raw);
        if !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_digit() || c == '-') {
            return Some(format!("{prefix}@g.us"));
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
        &["group", "aksesgc"]
    }

    fn description(&self) -> &'static str {
        "Manajemen akses multi-grup"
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
                        "all" | "semua" => {
                            bot.set_group_mode(GroupMode::All);
                            ctx.reply_quoting(
                                "*MODE GRUP : ALL*\n────────────────\nBot aktif di semua grup.",
                            )
                            .await?;
                        }
                        "whitelist" | "wl" | "allow" => {
                            bot.set_group_mode(GroupMode::Whitelist);
                            ctx.reply_quoting(
                                "*MODE GRUP : WHITELIST*\n────────────────\nBot hanya aktif di grup yang terdaftar di daftar allow.",
                            )
                            .await?;
                        }
                        "blacklist" | "bl" | "block" => {
                            bot.set_group_mode(GroupMode::Blacklist);
                            ctx.reply_quoting(
                                "*MODE GRUP : BLACKLIST*\n────────────────\nBot aktif di semua grup kecuali yang terdaftar di daftar block.",
                            )
                            .await?;
                        }
                        _ => {
                            ctx.reply_quoting(
                                "*PILIH MODE GRUP*\n────────────────\n• `/gc mode all` — Aktif di semua grup\n• `/gc mode whitelist` — Hanya grup allow\n• `/gc mode blacklist` — Tolak grup block",
                            )
                            .await?;
                        }
                    }
                }
                "allow" | "wl" | "add" => {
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
                        "*DAFTAR ALLOW DIPERBARUI*\n────────────────\nDitambahkan : {added} grup\nMode aktif : {}\n{list}",
                        bot.get_group_mode().as_str()
                    ))
                    .await?;
                }
                "unallow" | "unwl" => {
                    let targets = parse_group_targets(ctx, rest);
                    if targets.is_empty() {
                        ctx.reply_quoting("Jalankan di dalam grup atau sertakan ID grup.")
                            .await?;
                        return Ok(());
                    }
                    let removed = bot.unallow_groups(&targets);
                    ctx.reply_quoting(format!("{removed} grup dihapus dari daftar allow."))
                        .await?;
                }
                "block" | "bl" | "ban" => {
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
                        "*DAFTAR BLOCK DIPERBARUI*\n────────────────\nDitambahkan : {added} grup\nMode aktif : {}\n{list}",
                        bot.get_group_mode().as_str()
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
                    ctx.reply_quoting(format!("{removed} grup dihapus dari daftar block."))
                        .await?;
                }
                "list" | "daftar" => {
                    let filter = rest.to_lowercase();
                    match filter.as_str() {
                        "allow" | "wl" | "whitelist" => {
                            let wl = bot.get_whitelist();
                            let name_map: HashMap<String, String> = ctx
                                .client
                                .groups()
                                .list_participating()
                                .await
                                .unwrap_or_default()
                                .into_iter()
                                .map(|g| {
                                    (
                                        g.id.to_string(),
                                        g.subject.unwrap_or_else(|| "Tanpa Nama".to_string()),
                                    )
                                })
                                .collect();

                            let mut out = format!(
                                "*DAFTAR GRUP ALLOW*\n────────────────\nMode aktif : {}\nTotal : {} grup\n\n",
                                bot.get_group_mode().as_str(),
                                wl.len()
                            );
                            if wl.is_empty() {
                                out.push_str("_Belum ada grup di daftar allow._");
                            } else {
                                for (i, id) in wl.iter().enumerate() {
                                    if let Some(name) = name_map.get(id) {
                                        out.push_str(&format!("{}. *{name}*\n   `{id}`\n", i + 1));
                                    } else {
                                        out.push_str(&format!("{}. `{id}`\n", i + 1));
                                    }
                                }
                            }
                            ctx.reply_quoting(out.trim_end()).await?;
                        }
                        "block" | "bl" | "blacklist" => {
                            let bl = bot.get_blacklist();
                            let name_map: HashMap<String, String> = ctx
                                .client
                                .groups()
                                .list_participating()
                                .await
                                .unwrap_or_default()
                                .into_iter()
                                .map(|g| {
                                    (
                                        g.id.to_string(),
                                        g.subject.unwrap_or_else(|| "Tanpa Nama".to_string()),
                                    )
                                })
                                .collect();

                            let mut out = format!(
                                "*DAFTAR GRUP BLOCK*\n────────────────\nMode aktif : {}\nTotal : {} grup\n\n",
                                bot.get_group_mode().as_str(),
                                bl.len()
                            );
                            if bl.is_empty() {
                                out.push_str("_Belum ada grup di daftar block._");
                            } else {
                                for (i, id) in bl.iter().enumerate() {
                                    if let Some(name) = name_map.get(id) {
                                        out.push_str(&format!("{}. *{name}*\n   `{id}`\n", i + 1));
                                    } else {
                                        out.push_str(&format!("{}. `{id}`\n", i + 1));
                                    }
                                }
                            }
                            ctx.reply_quoting(out.trim_end()).await?;
                        }
                        "" => {
                            // Tampilkan semua grup yang sedang diikuti bot (nama + ID)
                            let mut groups = match ctx.client.groups().list_participating().await {
                                Ok(g) => g,
                                Err(e) => {
                                    ctx.reply_quoting(format!("Gagal mengambil daftar grup: {e}"))
                                        .await?;
                                    return Ok(());
                                }
                            };
                            groups.sort_by(|a, b| {
                                let na = a.subject.as_deref().unwrap_or("").to_lowercase();
                                let nb = b.subject.as_deref().unwrap_or("").to_lowercase();
                                na.cmp(&nb)
                            });

                            let mut out = format!(
                                "*SEMUA GRUP BOT*\n────────────────\nTotal : {} grup\n\n",
                                groups.len()
                            );
                            if groups.is_empty() {
                                out.push_str("_Bot belum bergabung di grup mana pun._");
                            } else {
                                for (i, g) in groups.iter().enumerate() {
                                    let name = g.subject.as_deref().unwrap_or("Tanpa Nama");
                                    out.push_str(&format!("{}. *{name}*\n   `{}`\n", i + 1, g.id));
                                }
                            }
                            ctx.reply_quoting(out.trim_end()).await?;
                        }
                        _ => {
                            ctx.reply_quoting(
                                "Gunakan `/gc list`, `/gc list allow`, atau `/gc list block`.",
                            )
                            .await?;
                        }
                    }
                }
                _ => {
                    let mode_label = bot.get_group_mode().label();
                    let wl_len = bot.get_whitelist().len();
                    let bl_len = bot.get_blacklist().len();
                    let current_info = if is_group_chat(&ctx.info.source.chat) {
                        let chat = ctx.info.source.chat.to_string();
                        let allowed = bot.is_group_allowed(&chat);
                        format!(
                            "Grup ini : `{chat}`\nStatus : {}\n",
                            if allowed { "Aktif" } else { "Dibatasi" }
                        )
                    } else {
                        String::new()
                    };

                    let text = format!(
                        "*MANAJEMEN GRUP*\n\
                         ────────────────\n\
                         Mode : {mode_label}\n\
                         Allow : {wl_len} grup\n\
                         Block : {bl_len} grup\n\
                         {current_info}\n\
                         • `/gc mode all|whitelist|blacklist`\n\
                         • `/gc allow [id1 id2]` — Tambah allow\n\
                         • `/gc block [id1 id2]` — Tambah block\n\
                         • `/gc unallow|unblock [id]` — Hapus\n\
                         • `/gc list` — Semua grup diikuti bot\n\
                         • `/gc list allow` — Daftar allow\n\
                         • `/gc list block` — Daftar block\n\
                         • `/gc id` — Salin ID grup ini\n\n\
                         _Catatan: Owner tetap melewati filter grup._"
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
        assert_eq!(
            normalize_group_id("120363123456789012:0@G.US"),
            Some("120363123456789012@g.us".to_string())
        );
        assert_eq!(normalize_group_id("invalid"), None);
    }

    #[test]
    fn parses_all_three_group_modes() {
        assert_eq!(GroupMode::from_str_lossy("all"), GroupMode::All);
        assert_eq!(GroupMode::from_str_lossy("whitelist"), GroupMode::Whitelist);
        assert_eq!(GroupMode::from_str_lossy("blacklist"), GroupMode::Blacklist);
    }
}
