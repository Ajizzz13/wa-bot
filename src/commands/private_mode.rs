use whatsapp_rust::bot::MessageContext;

use super::{is_owner, BotContext, BoxFut, Command, CommandResult};

pub struct PrivateMode;

impl Command for PrivateMode {
    fn name(&self) -> &'static str {
        "private"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["mode", "privat", "botmode"]
    }

    fn description(&self) -> &'static str {
        "Atur akses bot di grup atau chat pribadi"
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

            let arg = args.trim().to_lowercase();
            match arg.as_str() {
                "on" | "aktif" | "1" | "enable" => {
                    bot.set_private_mode(true);
                    ctx.reply_quoting(
                        "*PRIVATE MODE AKTIF*\n\
                         ────────────────\n\
                         Bot hanya merespons di chat pribadi."
                    ).await?;
                }
                "off" | "mati" | "0" | "disable" => {
                    bot.set_private_mode(false);
                    ctx.reply_quoting(
                        "*PRIVATE MODE NONAKTIF*\n\
                         ────────────────\n\
                         Bot dapat diakses di grup dan chat pribadi."
                    ).await?;
                }
                _ => {
                    let status_str = if bot.is_private_mode() {
                        "Aktif — Hanya chat pribadi"
                    } else {
                        "Nonaktif — Grup & chat pribadi"
                    };

                    let text = format!(
                        "*PRIVATE MODE*\n\
                         ────────────────\n\
                         Status : {status_str}\n\n\
                         • `/private on` — Khusus chat pribadi\n\
                         • `/private off` — Publik grup & pribadi"
                    );
                    ctx.reply_quoting(text).await?;
                }
            }
            Ok(())
        })
    }
}
