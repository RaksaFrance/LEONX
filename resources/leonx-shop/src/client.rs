use leonx_sdk::prelude::*;

pub fn start() {
    // /acheter <objet> [quantité] : la demande part au serveur, qui décide.
    command("acheter", |c| {
        let Some(item) = c.args.first() else { return c.reply("Usage : /acheter <objet> [quantité]") };
        let count: u32 = c.args.get(1).and_then(|n| n.parse().ok()).unwrap_or(1);
        client::trigger_server("shop:buy", json!({ "item": item, "count": count }));
    });

    client::on_server("shop:result", |r: Value| {
        let message = r["message"].as_str().unwrap_or("?");
        if r["ok"].as_bool() == Some(true) {
            client::notify(message);
        } else {
            client::add_chat(message);
        }
    });
}
