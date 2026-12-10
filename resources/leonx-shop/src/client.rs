use leonx_sdk::prelude::*;
use leonx_sdk::ui::{Node, Panel, TextStyle, UiEvent};
use std::cell::RefCell;

const PANEL: &str = "boutique";

#[derive(Deserialize, Clone)]
struct Article {
    item: String,
    price: i64,
}

#[derive(Deserialize, Clone)]
struct Catalog {
    items: Vec<Article>,
    max: u32,
}

thread_local! {
    /// Catalogue reçu du serveur, et dernier message affiché dans le menu.
    static CATALOG: RefCell<Option<Catalog>> = const { RefCell::new(None) };
    static STATUS: RefCell<Option<(bool, String)>> = const { RefCell::new(None) };
}

fn render() {
    let Some(c) = CATALOG.with(|c| c.borrow().clone()) else { return };
    let mut panel = Panel::new(PANEL)
        .title("Supérette")
        .focus(true)
        .text("Choisissez un article. Les prix sont fixés par le serveur.")
        .node(Node::Input { id: "quantite".into(), label: format!("Quantité (1 à {})", c.max), value: "1".into(), max_len: 3 })
        .separator();
    for a in &c.items {
        panel = panel.button(format!("acheter:{}", a.item), format!("{} — {} $", a.item, a.price));
    }
    if let Some((ok, message)) = STATUS.with(|s| s.borrow().clone()) {
        panel = panel.separator().node(Node::styled(message, if ok { TextStyle::Success } else { TextStyle::Danger }));
    }
    if let Err(e) = ui::show(&panel.separator().button("fermer", "Fermer")) {
        warn(&format!("menu : {e}"));
    }
}

pub fn start() {
    // /acheter <objet> [quantité] : la demande part au serveur, qui décide.
    command("acheter", |c| {
        let Some(item) = c.args.first() else { return c.reply("Usage : /acheter <objet> [quantité]") };
        let count: u32 = c.args.get(1).and_then(|n| n.parse().ok()).unwrap_or(1);
        client::trigger_server("shop:buy", json!({ "item": item, "count": count }));
    });

    // /boutique : le menu (catalogue demandé au serveur).
    command("boutique", |_| {
        STATUS.with(|s| *s.borrow_mut() = None);
        client::trigger_server("shop:catalog", json!({}));
    });

    client::on_server("shop:catalog", |c: Catalog| {
        CATALOG.with(|cat| *cat.borrow_mut() = Some(c));
        render();
    });

    ui::on(|e: UiEvent| {
        if e.panel != PANEL || e.kind != "click" {
            return;
        }
        match e.id.as_deref() {
            Some("fermer") => {
                ui::hide(PANEL);
            }
            Some(id) => {
                let Some(item) = id.strip_prefix("acheter:") else { return };
                let count = e.values.get("quantite").and_then(|q| q.trim().parse::<u32>().ok());
                match count {
                    Some(count) => client::trigger_server("shop:buy", json!({ "item": item, "count": count })),
                    None => {
                        STATUS.with(|s| *s.borrow_mut() = Some((false, "Quantité invalide.".into())));
                        render();
                    }
                }
            }
            None => {}
        }
    });

    client::on_server("shop:result", |r: Value| {
        let ok = r["ok"].as_bool() == Some(true);
        let message = r["message"].as_str().unwrap_or("?").to_string();
        if ui::panels().iter().any(|p| p == PANEL) {
            STATUS.with(|s| *s.borrow_mut() = Some((ok, message)));
            render();
        } else if ok {
            client::notify(&message);
        } else {
            client::add_chat(&message);
        }
    });
}
