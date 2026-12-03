use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;

use super::{is_owner, normalize_phone_number, BotContext, BoxFut, Command, CommandResult};

pub struct Owner;

async fn extract_target_phone(ctx: &MessageContext, arg: &str) -> Option<String> {
    let arg_trimmed = arg.trim();
    if !arg_trimmed.is_empty() {
        if let Some(norm) = normalize_phone_number(arg_trimmed) {
            return Some(norm);
        }
    }

    let base = ctx.message.get_base_message();
    if let Some(ext) = base.extended_text_message.as_option() {
        if let Some(ctx_info) = ext.context_info.as_option() {
            if let Some(part) = &ctx_info.participant {
                if let Ok(jid) = part.parse::<whatsapp_rust::Jid>() {
                    if let Ok(Some(entry)) = ctx.client.get_lid_pn_entry(&jid).await {
                        return Some(entry.phone_number.to_string());
                    }
                }
                if let Some(norm) = normalize_phone_number(part) {
                    return Some(norm);
                }
            }
            if let Some(first_mention) = ctx_info.mentioned_jid.first() {
                if let Ok(jid) = first_mention.parse::<whatsapp_rust::Jid>() {
                    if let Ok(Some(entry)) = ctx.client.get_lid_pn_entry(&jid).await {
                        return Some(entry.phone_number.to_string());
                    }
                }
                if let Some(norm) = normalize_phone_number(first_mention) {
                    return Some(norm);
                }
            }
        }
    }

    None
}

impl Command for Owner {
    fn name(&self) -> &'static str {
        "owner"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["owners", "manageowner"]
    }

    fn description(&self) -> &'static str {
        "Kelola nomor owner bot"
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
                "add" | "tambah" => {
                    let target = extract_target_phone(ctx, rest).await;
                    match target {
                        Some(num) => {
                            if bot.add_owner(num.clone()) {
                                ctx.reply_quoting(format!("Berhasil menambahkan @{num} sebagai Owner.")).await?;
                            } else {
                                ctx.reply_quoting(format!("Nomor @{num} sudah terdaftar sebagai Owner.")).await?;
                            }
                        }
                        None => {
                            ctx.reply_quoting(
                                "Masukkan nomor yang valid atau reply pesan user.\n\
                                 Contoh: `/owner add 081234567890`"
                            ).await?;
                        }
                    }
                }
                "delete" | "del" | "remove" | "rm" | "hapus" => {
                    let target = extract_target_phone(ctx, rest).await;
                    match target {
                        Some(num) => {
                            if bot.remove_owner(&num) {
                                ctx.reply_quoting(format!("Berhasil menghapus @{num} dari daftar Owner.")).await?;
                            } else {
                                ctx.reply_quoting(format!("Nomor @{num} tidak ditemukan di daftar Owner tambahan.")).await?;
                            }
                        }
                        None => {
                            ctx.reply_quoting(
                                "Masukkan nomor yang valid atau reply pesan user.\n\
                                 Contoh: `/owner del 081234567890`"
                            ).await?;
                        }
                    }
                }
                "list" | "daftar" => {
                    let mut list_text = String::from("*DAFTAR OWNER*\n────────────────\n");

                    if let Some(bot_pn) = ctx.client.pn() {
                        list_text.push_str(&format!("• @{} — Utama\n", bot_pn.user_base()));
                    } else if let Some(num) = &bot.bot_number {
                        list_text.push_str(&format!("• @{num} — Utama\n"));
                    }

                    let extras = bot.get_owners();
                    if extras.is_empty() {
                        list_text.push_str("_Belum ada owner tambahan_");
                    } else {
                        for num in &extras {
                            list_text.push_str(&format!("• @{num} — Tambahan\n"));
                        }
                    }

                    ctx.reply_quoting(list_text.trim_end()).await?;
                }
                _ => {
                    let guide =
                        "*KELOLA OWNER*\n\
                         ────────────────\n\
                         • `/owner add <nomor>` — Tambah owner\n\
                         • `/owner del <nomor>` — Hapus owner\n\
                         • `/owner list` — Lihat daftar owner\n\n\
                         _Bisa juga reply pesan user lalu ketik `/owner add`._";
                    ctx.reply_quoting(guide).await?;
                }
            }
            Ok(())
        })
    }
}
