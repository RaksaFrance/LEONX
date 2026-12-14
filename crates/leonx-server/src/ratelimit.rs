//! Seau à jetons : limite un débit moyen en tolérant de courtes rafales.
//! Et filtre des messages de chat répétés.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub struct TokenBucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(per_sec: f64, burst: f64) -> Self {
        let burst = burst.max(1.0);
        Self { rate: per_sec.max(0.0), burst, tokens: burst, last: Instant::now() }
    }

    /// Consomme un jeton à l'instant `now`. `false` si le débit est dépassé.
    pub fn take_at(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Refuse un message de chat déjà envoyé `max` fois pendant `window`
/// (spam lent, que la limite de débit laisse passer). Majuscules, espaces
/// et ponctuation ne comptent pas ; les commandes (`/…`) ne sont pas filtrées.
pub struct RepeatFilter {
    max: usize,
    window: Duration,
    /// Messages acceptés récemment (texte normalisé, heure).
    recent: VecDeque<(String, Instant)>,
}

/// Messages gardés au plus pour la comparaison.
const REPEAT_MEMORY: usize = 32;

impl RepeatFilter {
    /// `max` = 0 : pas de filtre.
    pub fn new(max: u32, window: Duration) -> Self {
        Self { max: max as usize, window, recent: VecDeque::new() }
    }

    /// Faux : ce message a déjà été envoyé trop de fois.
    pub fn allow(&mut self, text: &str, now: Instant) -> bool {
        let text = text.trim();
        if self.max == 0 || text.is_empty() || text.starts_with('/') {
            return true;
        }
        while self.recent.front().is_some_and(|(_, t)| now.saturating_duration_since(*t) >= self.window) {
            self.recent.pop_front();
        }
        let key = normalize(text);
        if self.recent.iter().filter(|(k, _)| *k == key).count() >= self.max {
            return false;
        }
        if self.recent.len() >= REPEAT_MEMORY {
            self.recent.pop_front();
        }
        self.recent.push_back((key, now));
        true
    }
}

/// Lettres et chiffres en minuscules (« ACHETEZ !!! » = « achetez ») ; un
/// message sans lettre ni chiffre (« ??? », emojis) est gardé tel quel.
fn normalize(text: &str) -> String {
    let key: String = text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect();
    if key.is_empty() {
        text.chars().filter(|c| !c.is_whitespace()).collect()
    } else {
        key
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_messages() {
        let t0 = Instant::now();
        let mut f = RepeatFilter::new(2, Duration::from_secs(60));
        let at = |s: u64| t0 + Duration::from_secs(s);
        // Une répétition passe (« ok », « merci »), pas la troisième.
        assert!(f.allow("ok", at(0)));
        assert!(f.allow("OK !", at(5)));
        assert!(!f.allow("o k", at(10)));
        // Le reste de la conversation passe.
        assert!(f.allow("on y va ?", at(11)));
        // Spam lent, variantes de casse et de ponctuation.
        for (i, m) in ["Serveur RP sur discord.gg/xyz", "SERVEUR RP sur discord.gg/xyz !!!"].iter().enumerate() {
            assert!(f.allow(m, at(20 + i as u64)));
        }
        for i in 0..20 {
            assert!(!f.allow("serveur rp SUR discord.gg/xyz", at(22 + 2 * i)), "spam lent n°{i}");
        }
        // Une minute après les deux premiers : de nouveau permis (une fois oubliés).
        assert!(f.allow("serveur rp sur discord.gg/xyz", at(81)));
        // Commandes jamais filtrées ; emojis comparés tels quels.
        for _ in 0..5 {
            assert!(f.allow("/pay 1 10", at(90)));
        }
        assert!(f.allow("😀😀", at(91)) && f.allow("😀 😀", at(92)) && !f.allow("😀😀", at(93)));
        assert!(f.allow("😂", at(94)));
        // max = 0 : pas de filtre.
        let mut off = RepeatFilter::new(0, Duration::from_secs(60));
        assert!((0..10).all(|_| off.allow("x", t0)));
    }

    #[test]
    fn burst_then_rate() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(10.0, 5.0);
        b.last = t0;
        assert!((0..5).all(|_| b.take_at(t0)));
        assert!(!b.take_at(t0));
        // 10 jetons par seconde : 1 de plus après 100 ms.
        assert!(b.take_at(t0 + Duration::from_millis(100)));
        assert!(!b.take_at(t0 + Duration::from_millis(100)));
        // Jamais plus que la rafale, même après une longue pause.
        let later = t0 + Duration::from_secs(60);
        assert_eq!((0..10).filter(|_| b.take_at(later)).count(), 5);
    }
}
