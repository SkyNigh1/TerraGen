//! Eau : contours de la BD TOPO complétés par CoSIA, niveau lu sur le LiDAR, fond creusé selon la largeur.
//!
//! Chaque plan d'eau est mis de niveau. Une rivière en pente descend par biefs plats, séparés par des seuils :
//! rien ne se met à couler après le collage.

use crate::ground::{Field, Site, neighbours, noise, quantile};
use crate::ign::{self, Bounds, Footprint};
use crate::job::{self, Task, Token};
/// Parallélisation des boucles indépendantes (lissage des berges…).
use crate::palette::Lab;
use crate::par;
use crate::progress::Report;
use crate::projection::from_geo;
use crate::{Result, build};
use std::collections::BTreeMap;

/// Mi-marée, en mètres. Un relevé fait à marée basse viderait les ports : la mer n'est jamais plus bas.
const TIDE: f64 = 0.;

/// Marge autour de la zone pour connaître la vraie largeur d'une rivière coupée par la sélection.
const PAD: i32 = 120;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Pool {
    /// Bloc d'eau le plus haut.
    pub level: i32,
    /// Bloc du fond ; égal à `level` sur un seuil, sans eau au-dessus.
    pub bed: i32,
    /// Une dalle noyée sur le fond : il remonte d'un demi-bloc.
    pub half: bool,
    pub swimming: bool,
}

impl Pool {
    /// Bloc de fond et dalle pour une profondeur en blocs, au demi-bloc près.
    pub fn dig(&mut self, depth: f64) {
        let halves = (2. * depth).round().max(1.) as i32;
        self.bed = self.level - (halves + 1) / 2;
        self.half = halves % 2 == 1;
    }

    pub fn depth(&self) -> f64 {
        (self.level - self.bed) as f64 - 0.5 * self.half as u8 as f64
    }
}

#[derive(Default)]
pub struct Water {
    pub cells: Vec<Option<Pool>>,
    /// Hauteur minimale du sol, pour que la rive retienne l'eau.
    pub shore: Vec<i32>,
    /// Eau de mer.
    pub salt: Vec<bool>,
}

/// Indications de la carte de couverture du sol, par colonne.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Hint {
    Water,
    /// Mer trouvée par `sea`.
    Sea,
    Swimming,
    /// Quai, mur ou chaussée.
    Hard,
    Natural,
}

/// Un cours d'eau trop étroit pour avoir un contour : point, altitude de l'eau.
struct Thread {
    points: Vec<([f64; 2], f64)>,
    half: f64,
}

fn thread(f: &Footprint, site: &Site, field: &Field, scale: f64) -> Option<Thread> {
    let line: Vec<[f64; 2]> = f.rings.iter().flatten().filter_map(|p| from_geo(p[0], p[1])).collect();
    let half = match f.props["classe_de_largeur"].as_str().unwrap_or("") {
        "Entre 5 et 15 m" => 4.,
        "Entre 15 et 50 m" => 12.,
        "Plus de 50 m" => 25.,
        _ => 1.2,
    } * scale;
    let height = |p: [f64; 2]| Some(site.ground[site.cell(field, p.map(|v| v.floor() as i32))?]);
    // Un point par bloc, avec sa direction.
    let mut steps: Vec<([f64; 2], [f64; 2])> = Vec::new();
    for pair in line.windows(2) {
        let d = [pair[1][0] - pair[0][0], pair[1][1] - pair[0][1]];
        let length = d[0].hypot(d[1]);
        for k in 0..length.ceil() as usize {
            let t = k as f64 / length;
            steps.push(([pair[0][0] + t * d[0], pair[0][1] + t * d[1]], [-d[1] / length, d[0] / length]));
        }
    }
    // Le tracé est précis à quelques mètres : on le recale au creux du terrain.
    let shifts: Vec<f64> = steps
        .iter()
        .map(|(p, side)| {
            let cost = |o: f64| height([p[0] + o * side[0], p[1] + o * side[1]]).map(|h| h + 0.04 * o.abs());
            let tries = (-5..=5).filter_map(|o| Some((cost(o as f64)?, o as f64)));
            tries.min_by(|a, b| a.0.total_cmp(&b.0)).map_or(0., |t| t.1)
        })
        .collect();
    let mut points: Vec<([f64; 2], f64)> = Vec::new();
    for (i, (p, side)) in steps.iter().enumerate() {
        let near = &shifts[i.saturating_sub(6)..(i + 7).min(shifts.len())];
        let o = near.iter().sum::<f64>() / near.len() as f64;
        let q = [p[0] + o * side[0], p[1] + o * side[1]];
        let low = (-1..=1).filter_map(|k| height([q[0] + k as f64 * side[0], q[1] + k as f64 * side[1]]));
        let low = low.fold(f64::MAX, f64::min);
        if low < f64::MAX {
            points.push((q, low));
        }
    }
    if points.len() < 3 {
        return None;
    }
    let reversed = match f.props["sens_de_l_ecoulement"].as_str() {
        Some("Sens direct") => false,
        Some("Sens inverse") => true,
        _ => points[0].1 < points[points.len() - 1].1,
    };
    if reversed {
        points.reverse();
    }
    // L'eau ne remonte jamais ; une bosse sur son trajet est un remblai, elle passe dessous en buse.
    let mut level = f64::MAX;
    let (mut kept, mut open) = (Vec::new(), Vec::new());
    for (p, h) in points {
        level = level.min(h);
        kept.push((p, level));
        open.push(h - level < 1.);
    }
    // Ni goutte isolée, ni coupure d'un ou deux blocs.
    for (value, shortest) in [(false, 5), (true, 6)] {
        let mut i = 0;
        while i < open.len() {
            let run = open[i..].iter().take_while(|&&o| o == open[i]).count();
            if open[i] == value && run < shortest && i > 0 && i + run < open.len() {
                open[i..i + run].fill(!value);
            }
            i += run;
        }
    }
    let points = kept.into_iter().zip(open).filter(|p| p.1).map(|p| p.0).collect();
    Some(Thread { points, half })
}

/// Distance à la rive la plus proche, et cette rive. `None` : pas de rive connue.
pub fn shores(mask: &[bool], w: usize) -> Vec<Option<(f64, usize)>> {
    const FAR: (u64, usize) = (u64::MAX, usize::MAX);
    let l = mask.len() / w;
    // Au carré, en nombres entiers : même ordre, sans racine à chaque comparaison.
    let mut near: Vec<(u64, usize)> = mask.iter().enumerate().map(|(i, m)| if *m { FAR } else { (0, i) }).collect();
    // La terre ferme est sa propre rive : seule l'eau cherche la sienne.
    let water: Vec<usize> = (0..mask.len()).filter(|&i| mask[i]).collect();
    let step = |near: &mut [(u64, usize)], i: usize| {
        let (x, z) = (i % w, i / w);
        let mut best = near[i];
        for b in z.saturating_sub(1)..(z + 2).min(l) {
            for a in x.saturating_sub(1)..(x + 2).min(w) {
                let s = near[b * w + a].1;
                if s != FAR.1 && s != best.1 {
                    let d = (x.abs_diff(s % w).pow(2) + z.abs_diff(s / w).pow(2)) as u64;
                    if d < best.0 {
                        best = (d, s);
                    }
                }
            }
        }
        near[i] = best;
    };
    for _ in 0..2 {
        water.iter().for_each(|&i| step(&mut near, i));
        water.iter().rev().for_each(|&i| step(&mut near, i));
    }
    near.into_iter().map(|n| (n != FAR).then(|| ((n.0 as f64).sqrt(), n.1))).collect()
}

/// Valeur la plus fréquente ; à égalité, la plus basse.
fn mode(v: impl Iterator<Item = i32>) -> Option<i32> {
    let mut v: Vec<i32> = v.collect();
    v.sort();
    v.chunk_by(|a, b| a == b).rev().max_by_key(|c| c.len()).map(|c| c[0])
}

/// Taille et forme d'une piscine : remplit bien le plus petit rectangle qui l'entoure.
fn pool_shaped(cells: &[usize], swimming: &[bool], w: usize, scale: f64) -> bool {
    let area = cells.len() as f64 / (scale * scale);
    let box_area = (0..18).map(|k| {
        let (s, c) = (k as f64 * 5f64.to_radians()).sin_cos();
        let side = |a: f64, b: f64| {
            let v = cells.iter().map(|&i| (i % w) as f64 * a + (i / w) as f64 * b);
            let (lo, hi) = v.fold((f64::MAX, f64::MIN), |(lo, hi), v| (lo.min(v), hi.max(v)));
            hi - lo + 1.
        };
        side(c, s) * side(-s, c)
    });
    let filled = cells.len() as f64 / box_area.fold(f64::MAX, f64::min);
    let blue = cells.iter().filter(|&&i| swimming[i]).count() * 2 > cells.len();
    blue && area < 1400. && filled > if area < 120. { 0.6 } else { 0.8 }
}

/// Mer : la BD TOPO n'en donne pas le contour, seule CoSIA la voit. Une nappe basse, au ras du sol, assez grande et
/// qui sort de la zone ; un toit bleu ou une bâche ne sont rien de tout cela.
fn is_sea(cells: &[usize], site: &Site, field: &Field, scale: f64) -> bool {
    let (w, l) = (field.w, field.l);
    let edge = |i: usize| i % w == 0 || i % w == w - 1 || i / w == 0 || i / w == l - 1;
    let flush = |i: &&usize| site.surface[**i].is_none_or(|t| t - site.ground[**i] < 0.4);
    let mut height: Vec<f64> = cells.iter().map(|&i| site.ground[i]).collect();
    cells.len() as f64 > 150. * scale * scale
        && cells.iter().any(|&i| edge(i))
        && cells.iter().filter(flush).count() * 10 > cells.len() * 7
        && quantile(&mut height, 0.5) < 6.
}

/// CoSIA laisse la mer en blanc, avec la plage : l'eau en est la partie basse. Son niveau est celui de la marée le
/// jour du relevé, ou la mi-marée si elle est plus haute. Sans LiDAR HD, le fond du port est aussi bruité que le
/// large : tout le blanc bas est de l'eau.
/// `tint` : teinte de la photo.
pub fn sea(site: &Site, field: &Field, blank: &[bool], tint: &[Lab], scale: f64) -> Vec<bool> {
    let known = |i: &usize| blank[*i] && !site.built[*i];
    let mut height: Vec<f64> = (0..blank.len()).filter(known).map(|i| site.ground[i]).collect();
    let low = quantile(&mut height, 0.1);
    let top = low.max(TIDE) + 0.6;
    let wet = |i: usize| known(&i) && site.ground[i] < if site.coarse[i] { 5. } else { top };
    let mut sea: Vec<bool> = (0..blank.len()).map(|i| low < 3. && wet(i)).collect();
    if (sea.iter().filter(|w| **w).count() as f64) <= 150. * scale * scale {
        return vec![false; blank.len()];
    }
    // Au pied d'une falaise, le relevé tend des triangles entre la roche et le large : là où la photo montre la
    // même eau que plus loin, c'est encore la mer.
    let usual: Lab = std::array::from_fn(|k| {
        quantile(&mut (0..sea.len()).filter(|&i| sea[i]).map(|i| tint[i][k]).collect::<Vec<_>>(), 0.5)
    });
    let alike = |i: usize| {
        let hue = (tint[i][1] - usual[1]).hypot(tint[i][2] - usual[2]);
        usual[2] < -1. && tint[i][2] < -0.5 && tint[i][0] < usual[0] + 8. && hue < 4.
    };
    let mut queue: Vec<usize> = (0..sea.len()).filter(|&i| sea[i]).collect();
    while let Some(i) = queue.pop() {
        for j in neighbours(field, i) {
            if !sea[j] && known(&j) && alike(j) {
                sea[j] = true;
                queue.push(j);
            }
        }
    }
    // Bateau ou ponton relevé au milieu de l'eau : un blanc que la mer entoure en fait partie.
    let left: Vec<bool> = (0..sea.len()).map(|i| known(&i) && !sea[i]).collect();
    for cells in field.components(&left) {
        let edge = |i: usize| neighbours(field, i).count() < 4;
        // Le modèle de terrain ignore les bateaux : ce qui y dépasse est un îlot.
        let islet = cells.iter().any(|&i| site.ground[i] > top + 1.5);
        if !islet && !cells.iter().any(|&i| edge(i) || neighbours(field, i).any(|j| !blank[j] || site.built[j])) {
            cells.iter().for_each(|&i| sea[i] = true);
        }
    }
    // La marée couvre aussi le sable et la vase que la carte connaît, tant que rien ne les protège.
    let mut queue: Vec<usize> = (0..sea.len()).filter(|&i| sea[i]).collect();
    while let Some(i) = queue.pop() {
        for j in neighbours(field, i) {
            if !sea[j] && !site.built[j] && !site.coarse[j] && site.ground[j] < TIDE {
                sea[j] = true;
                queue.push(j);
            }
        }
    }
    sea
}

/// Prolonge la mer hors de la zone : le bord de la sélection n'est pas un rivage.
fn extend_sea(sea: &[bool], field: &Field, far: &mut [bool]) {
    let wide = field.w + 2 * PAD as usize;
    let inner = |v: usize, size: usize| v.saturating_sub(PAD as usize).min(size - 1);
    for (k, wet) in far.iter_mut().enumerate() {
        *wet |= sea[inner(k / wide, field.l) * field.w + inner(k % wide, field.w)];
    }
}

/// Contours et tracés de la BD TOPO, demandés à l'avance.
pub struct Early {
    areas: Task<Vec<Footprint>>,
    lines: Task<Vec<Footprint>>,
}

impl Early {
    pub fn start(b: Bounds, token: &Token) -> Early {
        let ask = |layer: &'static str| job::apart(token.clone(), move || ign::buildings(layer, b));
        Early { areas: ask("BDTOPO_V3:surface_hydrographique"), lines: ask("BDTOPO_V3:troncon_hydrographique") }
    }
}

/// `scale` : blocs par mètre.
/// `tide` : niveau de la mer, s'il est connu ; `bed` : altitude relevée de son fond, ou NaN.
#[allow(clippy::too_many_arguments)]
pub fn find(
    site: &Site,
    field: &Field,
    hints: &[Hint],
    scale: f64,
    early: Early,
    tide: Option<f64>,
    bed: Option<&[f64]>,
    report: Report,
) -> Result<Water> {
    report("Téléchargement de l'eau", "rivières et étangs, ruisseaux");
    let (areas, lines) = (job::collect(early.areas), job::collect(early.lines));
    report("Calcul de l'eau", "contours");
    // Les eaux souterraines ou à sec une partie de l'année ne comptent que si CoSIA y voit de l'eau.
    // Un glacier est fait de neige, pas d'eau.
    // Un bassin de port est dit intermittent quand une écluse ou la marée le vide : on le construit plein.
    let open = |f: &&Footprint| {
        let harbour = f.props["nature"].as_str().is_some_and(|k| k.contains("bassin portuaire"));
        f.props["position_par_rapport_au_sol"].as_str().is_none_or(|p| p == "0")
            && (harbour || f.props["persistance"].as_str().is_none_or(|p| p == "Permanent"))
            && !f.props["nature"].as_str().is_some_and(|k| k.starts_with("Glacier"))
    };
    let n = hints.len();
    let (w, wide) = (field.w, field.w + 2 * PAD as usize);
    let outer = |i: usize| (i / w + PAD as usize) * wide + i % w + PAD as usize;
    let mut far = vec![false; wide * (field.l + 2 * PAD as usize)];
    // Plan d'eau dormante de chaque colonne : son niveau est forcément le même partout.
    let mut still = vec![0; n];
    let areas = areas?;
    for (id, f) in areas.iter().filter(open).enumerate() {
        let calm = !f.props["nature"].as_str().is_none_or(|k| k.starts_with("Ecoulement") || k == "Canal");
        let rings = f.rings.iter().map(|r| r.iter().filter_map(|p| from_geo(p[0], p[1])).collect()).collect();
        for [x, z] in build::fill(&rings) {
            if let Some(i) = site.cell(field, [x, z]).filter(|_| calm) {
                still[i] = id + 1;
            }
            let (x, z) = (x - site.x0 + PAD, z - site.z0 + PAD);
            if x >= 0 && z >= 0 && (x as usize) < wide && (z as usize) < far.len() / wide {
                far[z as usize * wide + x as usize] = true;
            }
        }
    }
    let mapped: Vec<bool> = (0..n).map(|i| far[outer(i)]).collect();
    let mut swimming: Vec<bool> = (0..n).map(|i| hints[i] == Hint::Swimming && !mapped[i]).collect();
    let mut mask: Vec<bool> = (0..n)
        .map(|i| !site.built[i] && (mapped[i] || matches!(hints[i], Hint::Water | Hint::Sea | Hint::Swimming)))
        .collect();
    // Contours adoucis : ni dent, ni trou d'un seul bloc.
    for _ in 0..2 {
        let before = mask.clone();
        // Chaque case ne lit que `before` (instantané) : calcul en parallèle sans partage.
        mask = par::map(n, &|i| {
            let c = [(i % w) as i32 + site.x0, (i / w) as i32 + site.z0];
            let (mut wet, mut all) = (0, 0);
            for j in build::around(c, 1).filter_map(|c| site.cell(field, c)) {
                all += 1;
                wet += before[j] as usize;
            }
            !site.built[i] && 2 * wet > all
        });
    }
    let mut height = site.ground.to_vec();
    // Taches isolées de CoSIA : fontaine, bâche ou ombre, pas un plan d'eau.
    let mut sea = vec![false; n];
    for (id, cells) in field.components(&mask).into_iter().enumerate() {
        let known = cells.iter().any(|&i| mapped[i]);
        let marked = cells.iter().filter(|&&i| hints[i] == Hint::Sea).count() * 2 > cells.len();
        if marked || !known && is_sea(&cells, site, field, scale) {
            for &i in &cells {
                height[i] = tide.unwrap_or(if site.coarse[i] { TIDE } else { height[i].max(TIDE) });
                (sea[i], swimming[i]) = (true, false);
                still[i] = areas.len() + 1 + id;
            }
            continue;
        }
        let mut h: Vec<f64> = cells.iter().map(|&i| height[i]).collect();
        let sloped = quantile(&mut h, 0.9) - quantile(&mut h, 0.1) > 1.;
        // CoSIA prend parfois un toit ou un manège bleu pour de l'eau. Absente de la BD TOPO, seule une piscine
        // est crédible : au ras du sol, et de forme simple.
        let flush = |i: &&usize| site.surface[**i].is_none_or(|t| t - site.ground[**i] < 0.4);
        let raised = cells.iter().filter(flush).count() * 10 < cells.len() * 7;
        if !known && (cells.len() < 12 || sloped || raised || !pool_shaped(&cells, &swimming, w, scale)) {
            cells.iter().for_each(|&i| mask[i] = false);
        }
    }

    let mut narrow = vec![f64::MAX; n];
    for f in lines?.iter().filter(open).filter(|f| f.props["fictif"].as_bool() != Some(true)) {
        let Some(t) = thread(f, site, field, scale) else { continue };
        let r = t.half.ceil() as i32;
        for (p, level) in &t.points {
            for c in build::around(p.map(|v| v.floor() as i32), r) {
                let Some(i) = site.cell(field, c) else { continue };
                let d = (c[0] as f64 + 0.5 - p[0]).hypot(c[1] as f64 + 0.5 - p[1]);
                let free = !site.built[i] && (!mask[i] || narrow[i] < f64::MAX);
                if free && d <= t.half.max(0.8) && d < narrow[i] {
                    narrow[i] = d;
                    mask[i] = true;
                    height[i] = *level;
                }
            }
        }
    }

    report("Calcul de l'eau", "niveau");
    let mut level = vec![i32::MIN; n];
    let bank: Vec<f64> = shores(&mask, w).iter().map(|d| d.map_or(PAD as f64, |d| d.0)).collect();
    let widest = |cells: &[usize]| cells.iter().map(|&i| bank[i]).fold(1., f64::max);
    for cells in field.components(&mask) {
        // Au ras de la rive, le LiDAR mélange l'eau et la berge.
        let inner = |i: usize| narrow[i] < f64::MAX || neighbours(field, i).all(|j| mask[j]);
        let mut h: Vec<f64> = cells.iter().filter(|&&i| inner(i)).map(|&i| height[i]).collect();
        if h.is_empty() {
            h = cells.iter().map(|&i| height[i]).collect();
        }
        let (low, middle, high) = (quantile(&mut h, 0.1), quantile(&mut h, 0.5), quantile(&mut h, 0.9));
        if high - low < 0.7 {
            cells.iter().for_each(|&i| level[i] = middle.floor() as i32);
        } else {
            let weight = |i: usize| if inner(i) { 1. } else { 0.02 };
            let smooth = field.blur_near(&height, &cells, &weight, widest(&cells).clamp(7., 30.));
            cells.iter().zip(smooth).for_each(|(&i, v)| level[i] = v.floor() as i32);
        }
    }
    let mut calm: Vec<Vec<usize>> = vec![Vec::new(); still.iter().max().map_or(0, |m| m + 1)];
    (0..n).filter(|&i| mask[i] && still[i] > 0).for_each(|i| calm[still[i]].push(i));
    for cells in calm.iter().filter(|c| !c.is_empty()) {
        let mut h: Vec<f64> = cells.iter().map(|&i| height[i]).collect();
        let l = quantile(&mut h, 0.5).floor() as i32;
        cells.iter().for_each(|&i| level[i] = l);
    }
    // L'eau que CoSIA ajoute au bord d'un étang en fait partie.
    let mut queue: Vec<usize> = (0..n).filter(|&i| mask[i] && still[i] > 0).collect();
    while let Some(i) = queue.pop() {
        for j in neighbours(field, i) {
            if !mask[j] || still[j] > 0 || mapped[j] || narrow[j] < f64::MAX {
                continue;
            }
            level[j] = level[i];
            still[j] = still[i];
            queue.push(j);
        }
    }
    // Berge que le contour déborde : elle reste à sec.
    for _ in 0..4 {
        let before = mask.clone();
        for i in (0..n).filter(|&i| before[i] && narrow[i] == f64::MAX && !swimming[i] && hints[i] != Hint::Sea) {
            if site.ground[i] > level[i] as f64 + 2. && neighbours(field, i).any(|j| !before[j]) {
                mask[i] = false;
            }
        }
    }
    for cells in field.components(&mask) {
        if cells.len() < 4 {
            cells.iter().for_each(|&i| mask[i] = false);
        }
    }
    // Marches nettes entre deux biefs.
    for _ in 0..3 {
        let before = level.clone();
        for i in (0..n).filter(|&i| mask[i] && still[i] == 0) {
            let c = [(i % w) as i32 + site.x0, (i / w) as i32 + site.z0];
            let near = build::around(c, 2).filter_map(|c| site.cell(field, c)).filter(|&j| mask[j]);
            level[i] = mode(near.map(|j| before[j])).unwrap_or(before[i]);
        }
    }
    // Un bief plus court que large n'est que du bruit : il rejoint son voisin.
    let mut reach = vec![false; n];
    for _ in 0..3 {
        // Les colonnes rangées par niveau, pour ne pas reparcourir toute la zone à chaque niveau.
        let mut by_level: BTreeMap<i32, Vec<usize>> = BTreeMap::new();
        (0..n).filter(|&i| mask[i]).for_each(|i| by_level.entry(level[i]).or_default().push(i));
        let levels: Vec<i32> = by_level.keys().copied().collect();
        for l in levels {
            let mut at = by_level.remove(&l).unwrap_or_default();
            at.sort_unstable();
            at.iter().for_each(|&i| reach[i] = true);
            for cells in components_of(field, &at, &mut reach) {
                let r = widest(&cells);
                if cells.len() as f64 > 6. * r * r || still[cells[0]] > 0 {
                    continue;
                }
                let around = cells.iter().flat_map(|&i| neighbours(field, i)).filter(|&j| mask[j] && level[j] != l);
                if let Some(other) = mode(around.map(|j| level[j])) {
                    cells.iter().for_each(|&i| level[i] = other);
                    // Un niveau pas encore traité doit voir les nouvelles venues.
                    if let Some(bucket) = by_level.get_mut(&other) {
                        bucket.extend(cells);
                    }
                }
            }
        }
    }

    report("Calcul de l'eau", "profondeur");
    (0..n).for_each(|i| far[outer(i)] = mask[i]);
    (0..n).for_each(|i| sea[i] &= mask[i]);
    extend_sea(&sea, field, &mut far);
    let near = shores(&far, wide);
    let distance: Vec<f64> = (0..n).map(|i| near[outer(i)].map_or(PAD as f64, |d| d.0)).collect();
    // Demi-largeur : rayon du plus grand disque d'eau qui passe par là.
    let mut half = distance.clone();
    let mut order: Vec<usize> = (0..n).filter(|&i| mask[i]).collect();
    order.sort_by(|a, b| distance[*b].total_cmp(&distance[*a]));
    let mut covered = vec![false; n];
    for i in order {
        if covered[i] {
            continue;
        }
        let r = distance[i];
        let c = [(i % w) as i32 + site.x0, (i / w) as i32 + site.z0];
        for p in build::around(c, r as i32) {
            if let Some(j) = site.cell(field, p).filter(|&j| mask[j]) {
                let d = ((p[0] - c[0]) as f64).hypot((p[1] - c[1]) as f64);
                if d <= r {
                    half[j] = half[j].max(r);
                    covered[j] |= d <= 0.7 * r;
                }
            }
        }
    }
    let wet: Vec<f64> = mask.iter().map(|&m| m as u8 as f64).collect();
    let (half, _) = field.blur(&half, &wet, 4.);
    // Quai ou berge abrupte : profond dès le bord.
    let steep: Vec<f64> = (0..n)
        .map(|i| {
            let Some((_, s)) = near[outer(i)].filter(|_| mask[i]) else { return 0. };
            let (x, z) = ((s % wide) as i32 - PAD, (s / wide) as i32 - PAD);
            let Some(j) = site.cell(field, [x + site.x0, z + site.z0]) else { return 0. };
            (site.built[j] || hints[j] == Hint::Hard || site.ground[j] > level[i] as f64 + 3.) as u8 as f64
        })
        .collect();
    let (steep, _) = field.blur(&steep, &wet, 4.);
    // Au large, la moyenne de toute la côte voisine : la rive la plus proche seule tracerait des rayons.
    let coast: Vec<bool> = (0..n).map(|i| !mask[i] && neighbours(field, i).any(|j| sea[j])).collect();
    let abrupt: Vec<f64> =
        (0..n).map(|i| (site.built[i] || hints[i] == Hint::Hard || site.slope[i] > 1.) as u8 as f64).collect();
    let (abrupt, support) = field.blur(&abrupt, &coast.iter().map(|&c| c as u8 as f64).collect::<Vec<_>>(), 30.);
    let near_coast: Vec<f64> = support.iter().map(|s| (s / 10.).min(1.)).collect();
    let abrupt: Vec<f64> = abrupt.iter().map(|v| if v.is_nan() { 0. } else { *v }).collect();
    let abrupt = crate::seabed::fill(&abrupt, &near_coast, w);

    let mut water = Water { cells: vec![None; n], shore: vec![i32::MIN; n], salt: Vec::new() };
    for i in (0..n).filter(|&i| mask[i]) {
        let (x, z) = ((i % w) as f64, (i / w) as f64);
        let width = 2. * half[i] / scale;
        let depth = if swimming[i] {
            if width < 2.5 { 1. } else { 2. }
        } else if let Some(floor) = bed.map(|b| b[i]).filter(|h| sea[i] && !h.is_nan()) {
            // Même arrondi que le sable de la plage : la pente continue sous l'eau.
            level[i] as f64 + 0.5 - floor
        } else if sea[i] {
            let d = distance[i] / scale;
            let cliff = abrupt[i];
            let slope = 0.3 + 0.05 * d.powf(0.85) + cliff * (1.5 + 0.05 * d);
            slope.min(12.) + 1.6 * (noise(x / 40., z / 40., 21) - 0.5) * (d / 30.).min(1.)
        } else {
            // Loi usuelle largeur-profondeur : 1 m pour 3 m de large, 3 m pour 50, 4,5 m pour 130.
            let full = 0.6 * width.powf(0.42);
            let t = (distance[i] / half[i].max(1.)).min(1.);
            let bowl = 1. - (1. - t) * (1. - t);
            let shape = bowl + steep[i] * 0.7 * (1. - bowl);
            full * shape + (noise(x / 9., z / 9., 21) - 0.5) * (full - 1.5).clamp(0., 0.7)
        };
        // Au bord d'une marche, un seuil de cailloux affleure et retient le bief du haut.
        let sill = neighbours(field, i).any(|j| mask[j] && level[j] < level[i]);
        let mut pool = Pool { level: level[i], bed: level[i], half: false, swimming: swimming[i] };
        if !sill {
            // Un quai tombe dans l'eau, une berge y descend.
            pool.dig(if swimming[i] || steep[i] > 0.5 { depth.max(1.) } else { depth });
        }
        water.cells[i] = Some(pool);
    }
    for i in (0..n).filter(|&i| !mask[i]) {
        let wet = neighbours(field, i).filter_map(|j| water.cells[j]);
        water.shore[i] = wet.map(|p| p.level).max().unwrap_or(i32::MIN);
    }
    water.salt = sea;
    Ok(water)
}

/// Comme `Field::components`, mais seulement parmi `cells` (triées), marquées dans `mask`, qui est vidé.
fn components_of(field: &Field, cells: &[usize], mask: &mut [bool]) -> Vec<Vec<usize>> {
    let mut all = Vec::new();
    for &start in cells {
        if !mask[start] {
            continue;
        }
        mask[start] = false;
        let mut group = vec![start];
        let mut k = 0;
        while k < group.len() {
            for j in neighbours(field, group[k]) {
                if mask[j] {
                    mask[j] = false;
                    group.push(j);
                }
            }
            k += 1;
        }
        all.push(group);
    }
    all
}

/// Rend une nature de sol aux colonnes que `dry` signale, prise chez leurs voisines.
pub fn spread<T: Copy>(values: &mut [T], dry: &[bool], field: &Field) {
    // De proche en proche, chacune retient la colonne connue la plus proche : pas de traînées.
    let mut from: Vec<usize> = (0..dry.len()).map(|i| if dry[i] { usize::MAX } else { i }).collect();
    let at = |i: usize| ((i % field.w) as f64, (i / field.w) as f64);
    let gap = |i: usize, j: usize| (at(i).0 - at(j).0).hypot(at(i).1 - at(j).1);
    let mut edge: Vec<usize> = (0..dry.len()).filter(|&i| dry[i] && neighbours(field, i).any(|j| !dry[j])).collect();
    while !edge.is_empty() {
        let found: Vec<(usize, usize)> = edge
            .iter()
            .filter_map(|&i| {
                let near = neighbours(field, i).map(|j| from[j]).filter(|&s| s != usize::MAX);
                near.min_by(|&a, &b| gap(i, a).total_cmp(&gap(i, b))).map(|s| (i, s))
            })
            .collect();
        found.iter().for_each(|&(i, s)| from[i] = s);
        edge = found.iter().flat_map(|&(i, _)| neighbours(field, i)).filter(|&j| from[j] == usize::MAX).collect();
        edge.sort_unstable();
        edge.dedup();
    }
    (0..dry.len()).filter(|&i| dry[i] && from[i] != usize::MAX).for_each(|i| values[i] = values[from[i]]);
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIELD: Field = Field { w: 40, l: 30 };

    fn with<T>(ground: &[f64], top: Option<f64>, test: impl Fn(&Site) -> T) -> T {
        over(ground, top, false, test)
    }

    fn over<T>(ground: &[f64], top: Option<f64>, coarse: bool, test: impl Fn(&Site) -> T) -> T {
        let n = FIELD.w * FIELD.l;
        let surface = vec![top; n];
        test(&Site {
            x0: 0,
            z0: 0,
            width: FIELD.w,
            bounds: Bounds { lon0: 0., lat0: 0., lon1: 0., lat1: 0. },
            geo: &vec![[0.; 2]; n],
            ground,
            slope: &vec![0.; n],
            surface: &surface,
            built: &vec![false; n],
            coarse: &vec![coarse; n],
            deck: &vec![f64::NAN; n],
        })
    }

    fn sea(cells: &[usize], ground: f64, top: Option<f64>) -> bool {
        with(&[ground; FIELD.w * FIELD.l], top, |site| is_sea(cells, site, &FIELD, 1.))
    }

    fn sand() -> Vec<Lab> {
        vec![[80., 1., 8.]; FIELD.w * FIELD.l]
    }

    #[test]
    fn l_eau_est_le_bas_plat_de_ce_que_la_carte_ignore() {
        // Mer à 0,2 m sur quinze rangées, puis une plage qui monte de 10 cm par bloc.
        let beach = |i: usize| (i / FIELD.w).saturating_sub(14) as f64;
        let ground: Vec<f64> = (0..FIELD.w * FIELD.l).map(|i| 0.2 + 0.1 * beach(i)).collect();
        let blank = vec![true; ground.len()];
        let wet = with(&ground, None, |site| super::sea(site, &FIELD, &blank, &sand(), 1.));
        assert!((0..ground.len()).all(|i| wet[i] == (beach(i) < 6.)));
        // Relevée à marée basse, elle remonte à la mi-marée et recouvre la vase, même connue de la carte.
        let ebb: Vec<f64> = ground.iter().map(|h| h - 1.5).collect();
        let half: Vec<bool> = (0..ebb.len()).map(|i| i / FIELD.w < 14).collect();
        let wet = with(&ebb, None, |site| super::sea(site, &FIELD, &half, &sand(), 1.));
        assert!((0..ebb.len()).all(|i| wet[i] == (half[i] || ebb[i] < TIDE)));
        // En altitude, un blanc de la carte n'est qu'un oubli.
        let high: Vec<f64> = ground.iter().map(|h| h + 200.).collect();
        assert!(!with(&high, None, |site| super::sea(site, &FIELD, &blank, &sand(), 1.)).contains(&true));
        assert!(
            !with(&ground, None, |site| super::sea(site, &FIELD, &vec![false; blank.len()], &sand(), 1.))
                .contains(&true)
        );
    }

    #[test]
    fn sans_lidar_hd_la_carte_situe_la_mer() {
        // Fond de port relevé n'importe comment, entre -2 et 4 m, et un quai à 6 m que la carte ignore.
        let ground: Vec<f64> =
            (0..FIELD.w * FIELD.l).map(|i| if i / FIELD.w > 20 { 6. } else { (i % 7) as f64 - 2. }).collect();
        let blank = vec![true; ground.len()];
        let wet = over(&ground, Some(12.), true, |site| super::sea(site, &FIELD, &blank, &sand(), 1.));
        assert!((0..ground.len()).all(|i| wet[i] == (i / FIELD.w <= 20)));
    }

    #[test]
    fn la_mer_n_est_ni_un_toit_ni_un_bassin() {
        let shore: Vec<usize> = (0..FIELD.w * 15).collect();
        assert!(sea(&shore, 0., Some(0.1)) && sea(&shore, -1.2, None));
        assert!(!sea(&shore, 120., Some(120.)), "en altitude");
        assert!(!sea(&shore, 3., Some(9.)), "toit bleu");
        assert!(!sea(&shore[..100], 0., None), "flaque");
        let inner: Vec<usize> = (5..25).flat_map(|z| (5..35).map(move |x| z * FIELD.w + x)).collect();
        assert!(!sea(&inner, 0., None), "bassin fermé");
    }

    #[test]
    fn la_mer_continue_hors_de_la_zone() {
        let sea: Vec<bool> = (0..FIELD.w * FIELD.l).map(|i| i / FIELD.w < 15).collect();
        let wide = FIELD.w + 2 * PAD as usize;
        let mut far = vec![false; wide * (FIELD.l + 2 * PAD as usize)];
        extend_sea(&sea, &FIELD, &mut far);
        assert!(far.iter().enumerate().all(|(k, wet)| *wet == (k / wide < 15 + PAD as usize)));
        // Au large, seule la vraie rive compte.
        let near = shores(&far, wide)[(PAD as usize) * wide + PAD as usize];
        assert_eq!(near.map(|d| d.0), Some(15.));
    }
}
