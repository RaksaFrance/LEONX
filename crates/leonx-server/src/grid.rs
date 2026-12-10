//! Grille spatiale pour la synchronisation : chaque joueur n'est comparé
//! qu'aux joueurs des cases voisines, au lieu de tous les autres (O(n·k)
//! au lieu de O(n²)).

use leonx_protocol::{PlayerState, Vec3};
use std::collections::HashMap;

/// Pour chaque joueur de `states`, les indices des autres joueurs à moins de
/// `radius` mètres.
pub fn visible_sets(states: &[PlayerState], radius: f32) -> Vec<Vec<usize>> {
    let cell = radius.max(1.0);
    let key = |p: Vec3| ((p.x / cell).floor() as i32, (p.y / cell).floor() as i32);
    let mut grid: HashMap<(i32, i32), Vec<usize>> = HashMap::with_capacity(states.len());
    for (i, s) in states.iter().enumerate() {
        grid.entry(key(s.pos)).or_default().push(i);
    }
    let r2 = radius * radius;
    states
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let (cx, cy) = key(s.pos);
            let mut visible = Vec::new();
            for dx in -1..=1 {
                for dy in -1..=1 {
                    let Some(cell) = grid.get(&(cx + dx, cy + dy)) else { continue };
                    for &j in cell {
                        if j != i && dist2(states[j].pos, s.pos) <= r2 {
                            visible.push(j);
                        }
                    }
                }
            }
            visible
        })
        .collect()
}

/// Pour chaque centre (joueur), les indices des `points` (entités) à moins de
/// `radius` mètres. Même principe : seules les cases voisines sont parcourues.
pub fn points_near(centers: &[Vec3], points: &[Vec3], radius: f32) -> Vec<Vec<usize>> {
    let cell = radius.max(1.0);
    let key = |p: Vec3| ((p.x / cell).floor() as i32, (p.y / cell).floor() as i32);
    let mut grid: HashMap<(i32, i32), Vec<usize>> = HashMap::with_capacity(points.len());
    for (i, p) in points.iter().enumerate() {
        grid.entry(key(*p)).or_default().push(i);
    }
    let r2 = radius * radius;
    centers
        .iter()
        .map(|c| {
            let (cx, cy) = key(*c);
            let mut near = Vec::new();
            for dx in -1..=1 {
                for dy in -1..=1 {
                    if let Some(cell) = grid.get(&(cx + dx, cy + dy)) {
                        near.extend(cell.iter().copied().filter(|&j| dist2(points[j], *c) <= r2));
                    }
                }
            }
            near
        })
        .collect()
}

fn dist2(a: Vec3, b: Vec3) -> f32 {
    let (dx, dy, dz) = (a.x - b.x, a.y - b.y, a.z - b.z);
    dx * dx + dy * dy + dz * dz
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_brute_force() {
        // Pseudo-aléatoire déterministe.
        let mut seed = 12345u32;
        let mut rnd = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 8) as f32 / (1u32 << 24) as f32
        };
        let states: Vec<PlayerState> = (0..300)
            .map(|id| PlayerState {
                id,
                pos: Vec3::new(rnd() * 4000.0 - 2000.0, rnd() * 4000.0 - 2000.0, rnd() * 200.0),
                heading: 0.0,
            })
            .collect();
        let radius = 400.0;
        let fast = visible_sets(&states, radius);
        for (i, s) in states.iter().enumerate() {
            let mut expected: Vec<usize> = (0..states.len())
                .filter(|&j| j != i && states[j].pos.distance(s.pos) <= radius)
                .collect();
            let mut got = fast[i].clone();
            expected.sort();
            got.sort();
            assert_eq!(got, expected, "joueur {i}");
        }

        // Mêmes positions vues comme entités : comparaison avec la force brute.
        let points: Vec<Vec3> = states.iter().map(|s| s.pos).collect();
        let centers = &points[..50];
        let near = points_near(centers, &points, radius);
        for (i, c) in centers.iter().enumerate() {
            let mut expected: Vec<usize> = (0..points.len()).filter(|&j| points[j].distance(*c) <= radius).collect();
            let mut got = near[i].clone();
            expected.sort();
            got.sort();
            assert_eq!(got, expected, "centre {i}");
        }
    }
}
