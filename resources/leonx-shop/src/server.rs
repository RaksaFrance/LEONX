use leonx_sdk::prelude::*;

const CORE: &str = "leonx-core";
const MAX_PER_PURCHASE: u32 = 20;

/// Prix en dollars. Le serveur fait foi : un prix envoyé par le client est ignoré.
const PRICES: &[(&str, i64)] = &[("bread", 5), ("water", 3), ("bandage", 20), ("phone", 250), ("repairkit", 150)];

#[derive(Deserialize)]
struct Purchase {
    item: String,
    #[serde(default = "one")]
    count: u32,
}

fn one() -> u32 {
    1
}

pub fn start() {
    command("magasin", |c| {
        let list: Vec<String> = PRICES.iter().map(|(item, price)| format!("{item} {price} $")).collect();
        c.reply(&format!("Supérette : {} — achat : /acheter <objet> [quantité]", list.join(", ")));
    });

    // Catalogue pour le menu du client (les prix restent ceux du serveur).
    on_net("shop:catalog", |source: Player, _: Value| {
        let items: Vec<Value> = PRICES.iter().map(|(item, price)| json!({ "item": item, "price": price })).collect();
        source.trigger("shop:catalog", json!({ "items": items, "max": MAX_PER_PURCHASE }));
    });

    on_net("shop:buy", |source: Player, p: Purchase| {
        let reply = |ok: bool, message: String| source.trigger("shop:result", json!({ "ok": ok, "message": message }));
        let Some(&(_, price)) = PRICES.iter().find(|(item, _)| *item == p.item) else {
            return reply(false, format!("La supérette ne vend pas « {} ».", p.item));
        };
        if p.count == 0 || p.count > MAX_PER_PURCHASE {
            return reply(false, format!("Quantité invalide (1 à {MAX_PER_PURCHASE})."));
        }
        let total = price * p.count as i64;
        let money = json!({ "id": source.id(), "account": "cash", "amount": total, "reason": format!("supérette : {} x{}", p.item, p.count) });

        // 1. Encaisser, 2. donner l'objet ; si l'objet ne rentre pas, rembourser.
        if let Err(e) = exports::call::<i64>(CORE, "RemoveMoney", &money) {
            return reply(false, format!("Paiement refusé : {}", short(&e)));
        }
        let item = json!({ "id": source.id(), "item": p.item, "count": p.count });
        if let Err(e) = exports::call::<u32>(CORE, "AddItem", &item) {
            let _ = exports::call::<i64>(CORE, "AddMoney", &money);
            return reply(false, format!("Achat annulé et remboursé : {}", short(&e)));
        }
        reply(true, format!("Acheté : {} x{} pour {total} $.", p.item, p.count));
    });
}

/// Retire le préfixe technique « leonx-core.Export : » des erreurs.
fn short(e: &str) -> &str {
    e.rsplit(" : ").next().unwrap_or(e)
}
