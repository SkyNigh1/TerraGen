//! Relief en blocs : murs de soutènement d'aplomb, voies de niveau en travers, courbes de niveau fluides.
//!
//! Le LiDAR étale un mur sur deux ou trois blocs et tremble de quelques centimètres : arrondi tel quel, il
//! donne des pentes abruptes et des courbes de niveau en dents de scie.

use crate::build;
use crate::ground::{Field, Role, Site, Way, nearest, neighbours};
/// Parallélisation des boucles indépendantes (relaxation, murs…).
use crate::par;
use std::collections::HashMap;

#[derive(Default)]
pub struct Relief {
    /// Bloc de surface de chaque colonne.
    pub level: Vec<i32>,
    /// Altitude exacte, avant l'arrondi.
    pub height: Vec<f64>,
    /// Le bas ou le haut d'un mur.
    pub steep: Vec<bool>,
}

/// Dénivelé à partir duquel deux colonnes voisines sont séparées par un mur.
const DROP: f64 = 1.2;

/// Repère les murs et rend leur aplomb : chaque colonne rejoint le palier du haut ou celui du bas.
fn straighten(site: &Site, field: &Field, height: &mut [f64], mapped: &[Vec<[f64; 2]>], wild: &[bool]) -> Vec<bool> {
    let n = height.len();
    let raw = height.to_vec();
    let mut hinted = vec![false; n];
    for line in mapped {
        for pair in line.windows(2) {
            let (dx, dz) = (pair[1][0] - pair[0][0], pair[1][1] - pair[0][1]);
            let steps = dx.hypot(dz).ceil().max(1.);
            for k in 0..=steps as i32 {
                let t = k as f64 / steps;
                let p = [(pair[0][0] + t * dx).floor() as i32, (pair[0][1] + t * dz).floor() as i32];
                build::around(p, 2).filter_map(|c| site.cell(field, c)).for_each(|i| hinted[i] = true);
            }
        }
    }
    // Contre un bâtiment, la marche vient de la façade, pas d'un mur de terrasse.
    let free = |i: usize| !wild[i] && !site.built[i] && neighbours(field, i).all(|j| !site.built[j]);
    let seed: Vec<bool> = par::map(n, &|i| free(i) && site.slope[i] > if hinted[i] { 0.9 } else { 1.6 });
    let steep: Vec<bool> = par::map(n, &|i| {
        let near = || neighbours(field, i).any(|j| seed[j] || neighbours(field, j).any(|k| seed[k]));
        seed[i] || (free(i) && site.slope[i] > 0.9 && near())
    });

    let mut wall = vec![false; n];
    for cells in field.components(&steep) {
        // Paliers au-dessus et au-dessous, chacun pris à la colonne plate la plus proche.
        let sides: Vec<Option<(f64, f64)>> = cells
            .iter()
            .map(|&i| {
                let c = site.place(field, i);
                let mut best = [(f64::MAX, 0.); 2];
                for j in build::around(c, 5).filter_map(|p| site.cell(field, p)).filter(|&j| !steep[j]) {
                    let p = site.place(field, j);
                    let d = ((p[0] - c[0]) as f64).hypot((p[1] - c[1]) as f64);
                    let side = (raw[j] > raw[i]) as usize;
                    if d < best[side].0 {
                        best[side] = (d, raw[j]);
                    }
                }
                (best[0].0 < f64::MAX && best[1].0 < f64::MAX).then_some((best[0].1, best[1].1))
            })
            .collect();
        let tall = sides.iter().flatten().map(|(low, high)| high - low).fold(0., f64::max);
        if cells.len() < 5 || tall < 1.5 {
            continue;
        }
        for (&i, side) in cells.iter().zip(&sides) {
            if let Some((low, high)) = side.filter(|(low, high)| high - low > DROP) {
                height[i] = if raw[i] > (low + high) / 2. { high } else { low };
                wall[i] = true;
            }
        }
        // Tracé du mur : une colonne isolée du mauvais côté rejoint ses voisines.
        for _ in 0..2 {
            let mut moved: Vec<(usize, f64)> = Vec::new();
            for (&i, side) in cells.iter().zip(&sides) {
                let Some((low, high)) = side.filter(|_| wall[i]) else { continue };
                let middle = (low + high) / 2.;
                let near = || build::around(site.place(field, i), 1).filter_map(|p| site.cell(field, p));
                let up = near().filter(|&j| height[j] > middle).count();
                moved.push((i, if 2 * up > near().count() { high } else { low }));
            }
            // Toutes ensemble, une fois décidées ; ne recopier que ce mur, pas la zone, pour chacun d'eux.
            moved.into_iter().for_each(|(i, h)| height[i] = h);
        }
    }
    wall
}

/// Lissage par diffusion : l'altitude s'étale entre voisins, sauf à travers un mur et sur les colonnes fixées.
fn relax(field: &Field, height: &mut [f64], open: &[[bool; 2]], fixed: &[bool], rounds: usize) {
    let w = field.w;
    let n = height.len();
    // Chaque tour est une itération de Jacobi purement locale : on lit `height`
    // (invariant) et on écrit dans un tampon propre à chaque case, donc le
    // résultat est identique au balayage séquentiel, simplement réparti sur tous
    // les cœurs.
    for _ in 0..rounds {
        let updated: Vec<f64> = par::map(n, &|i| {
            if fixed[i] {
                return height[i];
            }
            let mut flow = 0.;
            if open[i][0] {
                flow += height[i + 1] - height[i];
            }
            if i % w > 0 && open[i - 1][0] {
                flow += height[i - 1] - height[i];
            }
            if open[i][1] {
                flow += height[i + w] - height[i];
            }
            if i >= w && open[i - w][1] {
                flow += height[i - w] - height[i];
            }
            height[i] + 0.2 * flow
        });
        height.copy_from_slice(&updated);
    }
}

/// Profil en long d'une voie : une altitude par bloc parcouru. Les carrefours sont imposés, pour que toutes
/// les voies qui s'y croisent soient au même niveau.
fn profile(way: &Way, height: &dyn Fn([f64; 2]) -> Option<f64>, shared: &HashMap<[i64; 2], usize>) -> Vec<f64> {
    let mut nodes = vec![0.];
    for p in way.points.windows(2) {
        nodes.push(nodes[nodes.len() - 1] + (p[1][0] - p[0][0]).hypot(p[1][1] - p[0][1]));
    }
    let count = nodes[nodes.len() - 1].ceil() as usize + 1;
    let mut line: Vec<Option<f64>> = Vec::with_capacity(count);
    let mut k = 0;
    for s in 0..count {
        while k + 2 < nodes.len() && nodes[k + 1] < s as f64 {
            k += 1;
        }
        let (a, b) = (way.points[k], way.points[(k + 1).min(way.points.len() - 1)]);
        let t = ((s as f64 - nodes[k]) / (nodes[(k + 1).min(nodes.len() - 1)] - nodes[k]).max(1e-6)).clamp(0., 1.);
        line.push(height([a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])]));
    }
    // Hors de la zone, on prolonge la dernière altitude connue.
    let first = line.iter().flatten().next().copied();
    let mut last = first.unwrap_or(f64::NAN);
    let mut line: Vec<f64> = line
        .into_iter()
        .map(|v| {
            last = v.unwrap_or(last);
            last
        })
        .collect();
    let mut pinned = vec![false; count];
    (pinned[0], pinned[count - 1]) = (true, true);
    for (p, s) in way.points.iter().zip(&nodes) {
        if shared.get(&key(*p)).is_some_and(|n| *n > 1) {
            pinned[(s.round() as usize).min(count - 1)] = true;
        }
    }
    for _ in 0..70 {
        let before = line.clone();
        for s in (1..count.saturating_sub(1)).filter(|&s| !pinned[s]) {
            line[s] = 0.5 * before[s] + 0.25 * (before[s - 1] + before[s + 1]);
        }
    }
    line
}

fn key(p: [f64; 2]) -> [i64; 2] {
    p.map(|v| (v * 100.).round() as i64)
}

/// `roles` et `ways` : nature du sol et voies, déjà à l'échelle des blocs. `walls` : murs connus des cartes.
/// `rocky` : roche, qui suit `crest`. `wild` : roche, neige et sable, où personne n'a bâti de mur.
pub fn shape(
    site: &Site,
    field: &Field,
    roles: &dyn Fn(usize) -> Role,
    ways: &[Way],
    walls: &[Vec<[f64; 2]>],
    rocky: &[bool],
    wild: &[bool],
    crest: &[f64],
) -> Relief {
    let n = site.ground.len();
    let w = field.w;
    let mut height = site.ground.to_vec();
    let steep = straighten(site, field, &mut height, walls, wild);
    let sharp = height.clone();
    let open: Vec<[bool; 2]> = (0..n)
        .map(|i| {
            let link = |j: usize| !((steep[i] || steep[j]) && (sharp[i] - sharp[j]).abs() > DROP);
            [(i + 1) % w != 0 && link(i + 1), i + w < n && link(i + w)]
        })
        .collect();
    relax(field, &mut height, &open, &vec![false; n], 12);

    let mut shared: HashMap<[i64; 2], usize> = HashMap::new();
    for p in ways.iter().filter(|w| !w.area).flat_map(|w| &w.points) {
        *shared.entry(key(*p)).or_default() += 1;
    }
    let at = |p: [f64; 2]| Some(height[site.cell(field, p.map(|v| v.floor() as i32))?]);
    let lines: Vec<(&Way, Vec<f64>)> = ways
        .iter()
        .filter(|w| !w.area && w.points.len() > 1)
        .map(|w| (w, profile(w, &at, &shared)))
        .filter(|(_, line)| line.iter().all(|v| v.is_finite()))
        .collect();
    let mut sum = vec![[0.; 2]; n];
    let mut fixed = vec![false; n];
    // Les chaussées d'abord ; un chemin ne compte que là où il n'y en a pas.
    for main in [Role::Road, Role::Path] {
        let taken = fixed.clone();
        for (way, line) in lines.iter().filter(|(w, _)| w.role == main || (main == Role::Path && w.role == Role::Track))
        {
            // Le trottoir suit la pente de sa rue.
            let reach = way.half + if main == Role::Road { 3.5 } else { 0. };
            for c in way.cells(reach) {
                let Some(i) = site.cell(field, c).filter(|&i| !taken[i] && !site.built[i]) else { continue };
                let (d, a) = nearest(way, [c[0] as f64 + 0.5, c[1] as f64 + 0.5]);
                if d > reach || (d > way.half && !matches!(roles(i), Role::Road | Role::Paved | Role::Walk)) {
                    continue;
                }
                let k = (a.s as usize).min(line.len() - 1);
                let next = line[(k + 1).min(line.len() - 1)];
                let h = line[k] + (next - line[k]) * (a.s - k as f64).clamp(0., 1.);
                // De l'autre côté d'un mur qui longe la voie : ce n'est plus elle.
                if (h - sharp[i]).abs() > 1.5 && !way.stairs {
                    continue;
                }
                // Au carrefour, on passe en douceur d'une voie à l'autre.
                let weight = (1. - d / (reach + 1.)).powi(2);
                sum[i] = [sum[i][0] + weight, sum[i][1] + weight * h];
                fixed[i] = true;
            }
        }
    }
    (0..n).filter(|&i| fixed[i]).for_each(|i| height[i] = sum[i][1] / sum[i][0]);
    relax(field, &mut height, &open, &fixed, 45);
    // Arrondit les raccords entre voies, sans défaire leur profil.
    relax(field, &mut height, &open, &vec![false; n], 3);

    // Une roche garde ses arêtes : seul le tremblement du relevé s'efface.
    let (mut crag, none) = (crest.to_vec(), vec![false; n]);
    let bare: Vec<[bool; 2]> = (0..n)
        .map(|i| {
            let link = |j: usize| rocky[i] && rocky[j] && (crest[i] - crest[j]).abs() < 1.;
            [(i + 1) % w != 0 && link(i + 1), i + w < n && link(i + w)]
        })
        .collect();
    relax(field, &mut crag, &bare, &none, 1);
    (0..n).filter(|&i| rocky[i] && !fixed[i]).for_each(|i| height[i] = crag[i]);

    let mut level: Vec<i32> = height.iter().map(|h| h.floor() as i32).collect();
    tidy(field, &mut level);
    Relief { level, height, steep }
}

/// Supprime les îlots : une bosse ou un creux de quelques blocs n'est que du bruit.
fn tidy(field: &Field, level: &mut [i32]) {
    for _ in 0..3 {
        let mut seen = vec![false; level.len()];
        for start in 0..level.len() {
            if seen[start] {
                continue;
            }
            seen[start] = true;
            let (mut cells, mut k, mut edge) = (vec![start], 0, Vec::new());
            while k < cells.len() {
                for j in neighbours(field, cells[k]) {
                    if level[j] != level[start] {
                        edge.push(level[j]);
                    } else if !seen[j] {
                        seen[j] = true;
                        cells.push(j);
                    }
                }
                k += 1;
            }
            // Entouré d'un seul niveau, à une marche près.
            let island = edge.iter().all(|e| *e == edge[0]) && !edge.is_empty() && (edge[0] - level[start]).abs() == 1;
            if (island && cells.len() < 40) || (cells.len() < 5 && !edge.is_empty()) {
                let near = edge.iter().min_by_key(|e| (*e - level[start]).abs()).copied().unwrap();
                if (near - level[start]).abs() == 1 {
                    cells.iter().for_each(|&i| level[i] = near);
                }
            }
        }
    }
}

/// Bas du flanc visible de chaque colonne, murs à maçonner et rambardes, une fois l'eau creusée.
pub struct Sides {
    /// Sol de la plus basse voisine.
    pub low: Vec<i32>,
    pub wall: Vec<bool>,
    pub rail: Vec<bool>,
}

pub fn sides(
    site: &Site,
    field: &Field,
    level: &[i32],
    steep: &[bool],
    wild: &[bool],
    natural: &[bool],
    walked: &dyn Fn(usize) -> bool,
) -> Sides {
    let n = level.len();
    let low: Vec<i32> =
        par::map(n, &|i| neighbours(field, i).map(|j| level[j]).min().unwrap_or(level[i]).min(level[i]));
    // En diagonale aussi, pour que la rambarde soit continue.
    let near = |i: usize, r: i32| build::around(site.place(field, i), r).filter_map(|c| site.cell(field, c));
    let edge = |i: usize| near(i, 1).any(|j| level[i] - level[j] >= 2 && (steep[i] || steep[j]));
    // Ni muret ni rambarde de quelques blocs perdus dans la pente.
    let long = |mut mask: Vec<bool>, shortest: usize| {
        let short = field.components(&mask).into_iter().filter(|c| c.len() < shortest);
        short.flatten().for_each(|i| mask[i] = false);
        mask
    };
    let mut wall = long(par::map(n, &|i| !site.built[i] && !wild[i] && edge(i)), 6);
    // Loin des maisons, personne n'a bâti si haut : c'est une falaise.
    for cells in field.components(&wall) {
        let drop = |i: usize| level[i] - low[i];
        if cells.iter().any(|&i| natural[i] && drop(i) >= 5) {
            cells.iter().filter(|&&i| natural[i]).for_each(|&i| wall[i] = false);
        }
    }
    let rail = (0..n)
        .map(|i| {
            wall[i]
                && near(i, 1).all(|j| !site.built[j])
                && near(i, 2).any(|j| (level[j] - level[i]).abs() < 2 && walked(j))
        })
        .collect();
    Sides { low, wall, rail: long(rail, 6) }
}
