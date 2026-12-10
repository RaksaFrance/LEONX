//! Types et données partagés par les deux côtés.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Poids maximal transporté, en grammes.
pub const MAX_WEIGHT: u32 = 30_000;

#[derive(Serialize, Debug)]
pub struct Grade {
    pub label: &'static str,
    /// Salaire versé en banque à chaque paie.
    pub salary: i64,
}

#[derive(Serialize, Debug)]
pub struct JobDef {
    pub name: &'static str,
    pub label: &'static str,
    pub grades: &'static [Grade],
}

#[derive(Serialize, Debug)]
pub struct ItemDef {
    pub name: &'static str,
    pub label: &'static str,
    /// Poids unitaire en grammes.
    pub weight: u32,
}

pub const JOBS: &[JobDef] = &[
    JobDef { name: "unemployed", label: "Sans emploi", grades: &[Grade { label: "Chômeur", salary: 50 }] },
    JobDef {
        name: "police",
        label: "Police",
        grades: &[
            Grade { label: "Cadet", salary: 150 },
            Grade { label: "Agent", salary: 200 },
            Grade { label: "Sergent", salary: 250 },
            Grade { label: "Capitaine", salary: 350 },
        ],
    },
    JobDef {
        name: "ambulance",
        label: "Secours",
        grades: &[
            Grade { label: "Stagiaire", salary: 150 },
            Grade { label: "Secouriste", salary: 200 },
            Grade { label: "Médecin", salary: 300 },
        ],
    },
    JobDef {
        name: "mechanic",
        label: "Mécanicien",
        grades: &[
            Grade { label: "Apprenti", salary: 120 },
            Grade { label: "Mécanicien", salary: 180 },
            Grade { label: "Chef d'atelier", salary: 250 },
        ],
    },
];

pub const ITEMS: &[ItemDef] = &[
    ItemDef { name: "bread", label: "Pain", weight: 200 },
    ItemDef { name: "water", label: "Bouteille d'eau", weight: 500 },
    ItemDef { name: "bandage", label: "Bandage", weight: 100 },
    ItemDef { name: "phone", label: "Téléphone", weight: 300 },
    ItemDef { name: "repairkit", label: "Kit de réparation", weight: 2_500 },
];

pub fn job_def(name: &str) -> Option<&'static JobDef> {
    JOBS.iter().find(|j| j.name == name)
}

pub fn item_def(name: &str) -> Option<&'static ItemDef> {
    ITEMS.iter().find(|i| i.name == name)
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Account {
    Cash,
    Bank,
}

impl Account {
    pub fn label(self) -> &'static str {
        match self {
            Account::Cash => "liquide",
            Account::Bank => "banque",
        }
    }
}

/// Données d'un personnage, envoyées au client et aux autres resources.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PlayerData {
    pub id: u32,
    pub name: String,
    /// Identifiant stable du joueur (`license:…`).
    #[serde(default)]
    pub license: String,
    pub cash: i64,
    pub bank: i64,
    pub job: String,
    pub grade: u8,
    /// Objet → quantité.
    pub inventory: BTreeMap<String, u32>,
}

impl PlayerData {
    pub fn balance(&self, account: Account) -> i64 {
        match account {
            Account::Cash => self.cash,
            Account::Bank => self.bank,
        }
    }

    pub fn balance_mut(&mut self, account: Account) -> &mut i64 {
        match account {
            Account::Cash => &mut self.cash,
            Account::Bank => &mut self.bank,
        }
    }

    /// Poids transporté, en grammes.
    pub fn weight(&self) -> u32 {
        self.inventory
            .iter()
            .map(|(item, n)| item_def(item).map_or(0, |d| d.weight.saturating_mul(*n)))
            .fold(0u32, u32::saturating_add)
    }

    pub fn job_label(&self) -> String {
        match job_def(&self.job) {
            Some(j) => {
                let grade = j.grades.get(self.grade as usize).map_or("?", |g| g.label);
                format!("{} ({grade})", j.label)
            }
            None => self.job.clone(),
        }
    }

    pub fn inventory_label(&self) -> String {
        if self.inventory.is_empty() {
            return "vide".into();
        }
        self.inventory
            .iter()
            .map(|(item, n)| format!("{} x{n}", item_def(item).map_or(item.as_str(), |d| d.label)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}
