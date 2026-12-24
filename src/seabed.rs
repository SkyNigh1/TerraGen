//! Fond de l'eau : profondeur mesurée par le SHOM (Litto3D) là où elle existe, nature du fond, et couleurs.
//!
//! Le SHOM ne publie ses altitudes qu'en image ombrée. L'ombrage ne change que la clarté : la teinte rend l'altitude,
//! et la clarté rend le relief de détail, donc les rochers.

use crate::ground::{Field, Site, hash, neighbours, noise, quantile};
use crate::ign::{self, Footprint};
use crate::palette::{self, Block, Lab};
use crate::par;
use crate::projection::from_geo;
use crate::trees::Decor;
use crate::water::Pool;
use crate::wild;
use std::collections::HashMap;

type Stop = (f64, [f64; 3]);

const OCEAN: [Stop; 10] = [
    (10., [0., 255., 0.]),
    (5., [255., 255., 128.]),
    (0.5, [192., 192., 192.]),
    (0.1, [120., 120., 120.]),
    (-4.8, [128., 255., 255.]),
    (-5., [0., 255., 255.]),
    (-10., [0., 235., 232.]),
    (-15., [0., 128., 255.]),
    (-25., [0., 0., 223.]),
    (-26., [0., 0., 223.]),
];
const MIDI: [Stop; 9] = [
    (10., [0., 255., 0.]),
    (5., [255., 255., 128.]),
    (0.5, [192., 192., 192.]),
    (0., [120., 120., 120.]),
    (-2., [0., 255., 255.]),
    (-5., [0., 232., 232.]),
    (-20., [0., 128., 255.]),
    (-30., [0., 0., 224.]),
    (-31., [0., 0., 224.]),
];
const CORSE: [Stop; 6] = [
    (15., [0., 255., 0.]),
    (5., [255., 255., 0.]),
    (0., [192., 192., 192.]),
    (-10., [128., 255., 255.]),
    (-20., [0., 128., 192.]),
    (-50., [0., 64., 128.]),
];

/// Couche, emprise (ouest, est, sud, nord), légende. Les plus récentes d'abord.
const LAYERS: [(&str, [f64; 4], &[Stop]); 11] = [
    ("LITTO3D_NAQ_2020_2022_PYR_3857_WMSR", [-1.81, -0.82, 43.29, 46.35], &OCEAN),
    ("LITTO3D_BZH_2018_2021_PYR_3857_WMSR", [-3.87, -1.37, 47.23, 49.01], &OCEAN),
    ("LITTO3D_FINISTR_2014_PYR_3857_WMSR", [-5.32, -3.06, 47.57, 48.79], &OCEAN),
    ("L3D_LIDAR_RANCE_2019_WMSR_3857", [-2.07, -1.89, 48.44, 48.64], &OCEAN),
    ("L3D_MAR_MORBIHAN_2015_PYR_3857_WMSR", [-3.01, -2.68, 47.5, 47.67], &OCEAN),
    ("L3D_MAR_NHDF_2016_2018_PYR_3857_WMSR", [-1.99, 2.97, 48.56, 51.18], &OCEAN),
    ("L3D_MAR_PNMI_2012_PYR_3857_WMSR", [-5.06, -4.25, 48.13, 48.58], &OCEAN),
    ("LITTO3D_PACA_2015_PYR_3857_WMSR", [4.34, 7.54, 42.97, 43.86], &MIDI),
    ("L3D_MAR_LR_2014_2015_WMSR_3857", [2.95, 4.46, 42.5, 43.59], &MIDI),
    ("LITTO3D_LR_2009_PYR_3857_WMSR", [2.89, 4.54, 42.41, 43.77], &MIDI),
    ("L3D_LIDAR_CORSE_2017_2018_PYR_3857_WMSR", [8.5, 9.67, 41.28, 43.06], &CORSE),
];

/// Altitudes possibles d'une couleur, de la plus basse à la plus haute, et sa part de lumière.
type Reading = Option<([f64; 2], f64)>;

fn read(legend: &[Stop], rgb: [u8; 3]) -> Reading {
    let c = rgb.map(f64::from);
    let most = c[0].max(c[1]).max(c[2]);
    if most < 25. || ign::Picture::is_blank(rgb) {
        return None;
    }
    let mut found: Vec<(f64, f64, f64)> = Vec::new();
    for pair in legend.windows(2) {
        let ((high, a), (low, b)) = (pair[0], pair[1]);
        for k in 0..60 {
            let t = k as f64 / 60.;
            let s: [f64; 3] = std::array::from_fn(|j| a[j] + (b[j] - a[j]) * t);
            let top = s[0].max(s[1]).max(s[2]);
            let gap = (0..3).map(|j| (c[j] / most - s[j] / top).abs()).fold(0., f64::max);
            found.push((gap, high + (low - high) * t, most / top));
        }
    }
    let best = found.iter().map(|f| f.0).fold(f64::MAX, f64::min);
    let same = || found.iter().filter(|f| f.0 < best + 0.012);
    let (low, high) = same().fold((f64::MAX, f64::MIN), |v, f| (v.0.min(f.1), v.1.max(f.1)));
    let light = same().map(|f| f.2).sum::<f64>() / same().count() as f64;
    (best < 0.12).then_some(([low, high], light.min(1.)))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Nature {
    Unknown,
    Rock,
    Gravel,
    Sand,
    Mud,
}

/// `NFSFV` : sable, sable fin, vase. Le premier mot domine.
fn nature(code: &str) -> Nature {
    match code.trim_start_matches("NF") {
        c if c.starts_with("Roche") => Nature::Rock,
        c if c.starts_with(['G', 'C']) => Nature::Gravel,
        c if c.starts_with('S') => Nature::Sand,
        c if c.starts_with('V') => Nature::Mud,
        _ => Nature::Unknown,
    }
}

pub struct Seabed {
    /// Altitude du fond ; NaN sans relevé dans la zone.
    pub height: Vec<f64>,
    /// Part de vraies mesures autour de chaque colonne : ailleurs, l'altitude est prolongée de proche en proche.
    pub sure: Vec<f64>,
    /// Relief de détail : écart d'ombrage au voisinage, et son intensité moyenne.
    pub relief: Vec<f64>,
    pub rough: Vec<f64>,
    pub nature: Vec<Nature>,
}

/// Remplit les trous de proche en proche, sans marche : chaque trou lit la moyenne d'un voisinage deux fois plus
/// large, jusqu'à trouver quelque chose.
pub fn fill(value: &[f64], weight: &[f64], w: usize) -> Vec<f64> {
    let l = value.len() / w;
    if w.max(l) < 2 || weight.iter().all(|v| *v >= 1.) {
        return value.to_vec();
    }
    let (hw, hl) = (w.div_ceil(2), l.div_ceil(2));
    let (mut sum, mut total) = (vec![0.; hw * hl], vec![0.; hw * hl]);
    for i in 0..value.len() {
        let j = i / w / 2 * hw + i % w / 2;
        sum[j] += value[i] * weight[i];
        total[j] += weight[i];
    }
    let mean: Vec<f64> = sum.iter().zip(&total).map(|(s, t)| if *t > 0. { s / t } else { 0. }).collect();
    let sure: Vec<f64> = total.iter().map(|t| t.min(1.)).collect();
    let wide = fill(&mean, &sure, hw);
    (0..value.len())
        .map(|i| {
            let along = |v: usize, size: usize| {
                let p = (v as f64 - 0.5) / 2.;
                let a = p.floor().max(0.) as usize;
                (a, (a + 1).min(size - 1), (p - a as f64).clamp(0., 1.))
            };
            let ((x0, x1, fx), (z0, z1, fz)) = (along(i % w, hw), along(i / w, hl));
            let row = |z: usize| wide[z * hw + x0] * (1. - fx) + wide[z * hw + x1] * fx;
            let soft = row(z0) * (1. - fz) + row(z1) * fz;
            value[i] * weight[i] + soft * (1. - weight[i])
        })
        .collect()
}

/// Colonnes couvertes par un contour, qui peut dépasser la zone de plusieurs centaines de kilomètres.
fn inside(f: &Footprint, site: &Site, field: &Field) -> Vec<usize> {
    let mut cuts: Vec<Vec<f64>> = vec![Vec::new(); field.l];
    for ring in &f.rings {
        let points: Vec<Option<[f64; 2]>> = ring.iter().map(|p| from_geo(p[0], p[1])).collect();
        for pair in points.windows(2) {
            let (Some(a), Some(b)) = (pair[0], pair[1]) else { continue };
            let (a, b) = if a[1] < b[1] { (a, b) } else { (b, a) };
            let row = |z: f64| (z - site.z0 as f64 - 0.5).ceil().clamp(0., field.l as f64) as usize;
            for (z, cuts) in cuts.iter_mut().enumerate().take(row(b[1])).skip(row(a[1])) {
                let t = (z as f64 + 0.5 + site.z0 as f64 - a[1]) / (b[1] - a[1]);
                cuts.push(a[0] + (b[0] - a[0]) * t - site.x0 as f64 - 0.5);
            }
        }
    }
    let mut cells = Vec::new();
    for (z, cuts) in cuts.iter_mut().enumerate() {
        cuts.sort_by(f64::total_cmp);
        for pair in cuts.chunks_exact(2) {
            let column = |x: f64| x.ceil().clamp(0., field.w as f64) as usize;
            cells.extend((column(pair[0])..column(pair[1])).map(|x| z * field.w + x));
        }
    }
    cells
}

/// `None` si le SHOM ne connaît rien ici ou ne répond pas.
pub fn load(site: &Site, field: &Field) -> Option<Seabed> {
    let (b, n) = (site.bounds, site.geo.len());
    let meets =
        |[west, east, south, north]: [f64; 4]| b.lon0 < east && b.lon1 > west && b.lat0 < north && b.lat1 > south;
    let here: Vec<_> = LAYERS.iter().filter(|l| meets(l.1)).collect();
    // La dernière demande est celle de la nature du fond.
    let answers = par::each_on(4, here.len() + 1, &|k| match here.get(k) {
        Some(layer) => (ign::seabed(layer.0, b).ok(), Vec::new()),
        None => (None, ign::buildings("NDF_BDD_WLD_WGS84G_WFS:natures_fond_50000", b).unwrap_or_default()),
    });

    let mut kind = vec![Nature::Unknown; n];
    for f in answers.iter().flat_map(|a| &a.1) {
        let nature = nature(f.props["typelem"].as_str().unwrap_or(""));
        inside(f, site, field).into_iter().for_each(|i| kind[i] = nature);
    }
    let mut seen: Vec<Reading> = vec![None; n];
    for (picture, layer) in answers.iter().zip(&here).filter_map(|(a, l)| Some((a.0.as_ref()?, l))) {
        let mut known: HashMap<[u8; 3], Reading> = HashMap::new();
        for i in (0..n).filter(|&i| seen[i].is_none()).collect::<Vec<_>>() {
            let Some(rgb) = picture.sample(site.geo[i][0], site.geo[i][1]) else { continue };
            seen[i] = *known.entry(rgb).or_insert_with(|| read(layer.2, rgb));
        }
    }
    let known = seen.iter().filter(|s| s.is_some()).count();
    if known == 0 && kind.iter().all(|k| *k == Nature::Unknown) {
        return None;
    }
    if known * 50 < n {
        return Some(Seabed {
            height: vec![f64::NAN; n],
            sure: vec![0.; n],
            relief: vec![0.; n],
            rough: vec![0.; n],
            nature: kind,
        });
    }
    // Certaines teintes couvrent plusieurs mètres : leurs voisines tranchent, dans cet intervalle.
    let sharp = |r: &Reading| r.is_some_and(|([low, high], _)| high - low < 1.);
    let value: Vec<f64> = seen.iter().map(|r| r.map_or(0., |([low, high], _)| (low + high) / 2.)).collect();
    let weight: Vec<f64> = seen.iter().map(|r| sharp(r) as u8 as f64).collect();
    let mut height = if weight.contains(&1.) { fill(&value, &weight, field.w) } else { value };
    for (h, r) in height.iter_mut().zip(&seen) {
        if let Some(([low, high], _)) = r {
            *h = h.clamp(*low, *high);
        }
    }
    let (height, _) = field.blur(&height, &vec![1.; n], 1.4);

    let read: Vec<f64> = seen.iter().map(|r| r.is_some() as u8 as f64).collect();
    let (sure, _) = field.blur(&read, &vec![1.; n], 2.);

    // Du gris clair au gris sombre, la légende change de clarté sans changer de teinte : l'ombrage y est illisible.
    let lit: Vec<f64> =
        seen.iter().map(|r| r.is_some_and(|([low, high], _)| low < -0.4 || high > 0.8) as u8 as f64).collect();
    let light: Vec<f64> = seen.iter().map(|r| r.map_or(0., |r| r.1)).collect();
    let (around, _) = field.blur(&light, &lit, 4.);
    let relief: Vec<f64> = (0..n).map(|i| if lit[i] > 0. { light[i] - around[i] } else { 0. }).collect();
    let (rough, seen) = field.blur(&relief.iter().map(|v| v.abs()).collect::<Vec<_>>(), &lit, 3.);
    // Quelques colonnes lisibles au loin ne disent rien d'ici.
    let rough = rough.iter().zip(&seen).map(|(v, s)| if *s > 20. { *v } else { 0. }).collect();
    Some(Seabed { height, sure, relief, rough, nature: kind })
}

/// Niveau de la mer le jour de la photo. Au niveau d'un autre jour, la plage s'arrêterait en haut d'une marche.
/// `wet` : ce que la carte ne connaît pas, donc la mer et le sable qu'elle vient de quitter.
pub fn tide(
    site: &Site,
    field: &Field,
    wet: &[bool],
    bare: &[bool],
    photo: &[Lab],
    bed: Option<&Seabed>,
) -> Option<f64> {
    const HIGH: f64 = 5.;
    // Le fond relevé et la photo : l'altitude où le sable devient de l'eau.
    if let Some(bed) = bed {
        let mut seen: Vec<(f64, bool)> = (0..wet.len())
            .filter(|&i| wet[i] && (-3. ..HIGH).contains(&bed.height[i]))
            .map(|i| (bed.height[i], is_sand(photo[i])))
            .collect();
        let dry = seen.iter().filter(|s| s.1).count();
        if dry > 200 && seen.len() - dry > 200 {
            seen.sort_by(|a, b| a.0.total_cmp(&b.0));
            // Erreurs si tout ce qui est plus bas est sous l'eau : le sable d'en bas et l'eau d'en haut.
            let mut wrong = seen.len() - dry;
            let mut best = (wrong, -3.);
            for (height, sand) in seen {
                wrong = if sand { wrong + 1 } else { wrong - 1 };
                if wrong < best.0 {
                    best = (wrong, height);
                }
            }
            return Some(best.1.clamp(0., HIGH));
        }
    }
    // Sinon, l'altitude du sable au bord de l'eau.
    let height = |i: usize| bed.map(|b| b.height[i]).filter(|h| *h < HIGH + 1.).unwrap_or(site.ground[i]);
    let mut shore: Vec<f64> = (0..wet.len())
        .filter(|&i| !wet[i] && bare[i] && !site.built[i] && site.slope[i] < 0.5)
        .filter(|&i| neighbours(field, i).any(|j| wet[j]))
        .map(height)
        .collect();
    (shore.len() >= 40).then(|| quantile(&mut shore, 0.5).clamp(0., HIGH))
}

/// Un sable, même mouillé, reste chaud ; l'eau et l'écume ne le sont jamais.
fn is_sand(c: Lab) -> bool {
    c[0] > 52. && c[2] > 1.6 && c[1] > -0.6
}

/// Relief où le SHOM corrige un relevé trop ancien, et les colonnes que la mer découvre à ce niveau.
pub fn uncover(site: &Site, field: &Field, sea: &[bool], bed: &Seabed, tide: f64) -> (Vec<f64>, Vec<bool>) {
    let n = sea.len();
    let bare: Vec<bool> = (0..n).map(|i| sea[i] && bed.height[i] > tide + 0.1).collect();
    let bare = field.keep(&bare, 60);
    let ground = (0..n)
        .map(|i| {
            let h = bed.height[i];
            // Au-dessus de neuf mètres, la légende ne dit plus rien de précis.
            let trust = if h.is_nan() || site.built[i] || !(bare[i] || site.coarse[i]) {
                0.
            } else if bare[i] {
                1.
            } else {
                // Derrière une falaise, rien n'est mesuré : l'altitude du rivage y creuserait le plateau.
                ((9. - h) / 3.).clamp(0., 1.) * (2. * bed.sure[i] - 1.).clamp(0., 1.)
            };
            if trust > 0. { site.ground[i] + (h - site.ground[i]) * trust } else { site.ground[i] }
        })
        .collect();
    (ground, bare)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Matter {
    Sand,
    Gravel,
    Mud,
    Stone,
    /// Algues sur la roche.
    Kelp,
    /// Herbier de posidonies ou de zostères.
    Meadow,
}

pub struct Floor<'a> {
    pub field: &'a Field,
    pub pools: &'a [Option<Pool>],
    pub salt: &'a [bool],
    pub bed: Option<&'a Seabed>,
    pub photo: &'a [Lab],
    /// Roche à l'air libre.
    pub rocky: &'a [bool],
    /// Méditerranée : l'herbier y remplace les algues brunes.
    pub warm: bool,
    /// Clarté du sable sec de la plage.
    pub sand: f64,
}

impl Floor<'_> {
    /// Ce qui est sombre pour sa profondeur, de 0 à 1 : herbier, algues ou roche vus à travers l'eau claire.
    /// `None` : eau trouble, la photo ne montre pas le fond.
    fn dark(&self) -> Vec<Option<f64>> {
        let n = self.salt.len();
        let wet: Vec<f64> = self.salt.iter().map(|s| *s as u8 as f64).collect();
        let light: Vec<f64> = self.photo.iter().map(|c| c[0]).collect();
        let (light, _) = self.field.blur(&light, &wet, 1.5);
        let mut layers: Vec<Vec<f64>> = vec![Vec::new(); 14];
        let layer = |i: usize| self.pools[i].map_or(0, |p| p.depth() as usize);
        (0..n).filter(|&i| self.salt[i] && layer(i) < 14).for_each(|i| layers[layer(i)].push(light[i]));
        // Le sable s'assombrit avec la profondeur : à mi-hauteur, il est au moins aussi clair que plus bas.
        let (mut sand, mut seen) = (f64::MIN, false);
        // L'eau profonde est sombre d'elle-même : ce qui est plus clair qu'elle n'est pas un herbier, mais le bleu
        // d'un tombant.
        let offshore: Vec<f64> = (0..layers.len())
            .map(|k| {
                let mut deep: Vec<f64> = layers.iter().skip(k + 2).flatten().copied().collect();
                if deep.len() > 500 { quantile(&mut deep, 0.5) + 4. } else { f64::MAX }
            })
            .collect();
        let mut clear: Vec<Option<f64>> = vec![None; layers.len()];
        for (v, clear) in layers.iter_mut().zip(&mut clear).rev().filter(|l| l.0.len() > 150) {
            let (low, high) = (quantile(v, 0.1), quantile(v, 0.8));
            sand = sand.max(high);
            // Une eau trouble ou un fond uni n'apprend rien : tout y a la même clarté.
            seen |= sand - low > 7.;
            *clear = seen.then_some(sand);
        }
        (0..n)
            .map(|i| {
                let usual = clear.get(layer(i)).copied().flatten().filter(|_| self.salt[i]);
                if usual.is_some() && light[i] > offshore[layer(i)] {
                    return Some(0.);
                }
                // Plus sombre que le sable à cette profondeur, et sombre tout court : un bleu clair n'est pas un herbier.
                usual.map(|l| ((l - light[i] - 5.) / 7.).min((50. - light[i]) / 8.).clamp(0., 1.))
            })
            .collect()
    }

    /// Matière et clarté de chaque colonne d'eau, hors piscines.
    pub fn sort(&self) -> Vec<Option<(Matter, f64)>> {
        let n = self.salt.len();
        let dark = self.dark();
        let (near, _) =
            self.field.blur(&self.rocky.iter().map(|r| *r as u8 as f64).collect::<Vec<_>>(), &vec![1.; n], 6.);
        let torrent = self.torrents();
        let sort = |i: usize| -> Option<(Matter, f64)> {
            let pool = self.pools[i].filter(|p| !p.swimming)?;
            let (x, z) = ((i % self.field.w) as f64, (i / self.field.w) as f64);
            let depth = pool.depth();
            let wide = noise(x / 34., z / 34., 91) - 0.5;
            let wave = 0.65 * noise(x / 11., z / 11., 81) + 0.35 * noise(x / 4., z / 4., 82) - 0.5;
            if !self.salt[i] {
                // Du limon clair au bord, de la vase sombre au milieu ; un torrent ne garde que ses cailloux.
                if torrent[i] || wide + 0.6 * wave > 0.42 {
                    return Some((Matter::Gravel, 61. - 2.5 * depth + 14. * wave));
                }
                return Some((Matter::Mud, 60. - 4.2 * depth + 12. * wave + 8. * wide));
            }
            let (clear, dark) = (dark[i].is_some(), dark[i].unwrap_or(0.));
            let (nature, rough, relief) =
                self.bed.map_or((Nature::Unknown, 0., 0.), |b| (b.nature[i], b.rough[i], b.relief[i]));
            // Le relevé voit les rochers un à un ; sans lui, la photo et la carte du SHOM donnent la tendance.
            let known = self.bed.is_some_and(|b| !b.height[i].is_nan());
            let bias = match nature {
                Nature::Rock if known => 0.1,
                Nature::Rock => 0.4,
                Nature::Unknown | Nature::Gravel => 0.,
                Nature::Sand | Nature::Mud => -0.25,
            };
            let shadow = dark * if known { 0.2 } else { 0.45 };
            // Des rides de sable accrochent aussi la lumière, mais restent claires.
            let bumpy = ((rough - 0.03) / 0.06).clamp(0., 1.) * if self.warm && clear { dark.max(0.3) } else { 1. };
            let shore = (1.6 * near[i]).min(0.6);
            let hard = bumpy + shadow + shore + bias + 0.7 * wave;
            if self.warm && dark > 0.45 && shore < 0.3 {
                return Some((Matter::Meadow, 42. - 0.4 * depth + 14. * wave + 40. * relief));
            }
            if hard > 0.55 {
                let light = 60. - 1.1 * depth + 14. * wave + 110. * relief;
                let weedy = dark * 0.5 + 0.9 * (noise(x / 6., z / 6., 92) - 0.5) + if self.warm { 0. } else { 0.15 };
                let weedy = weedy > 0.3 && depth > 1.;
                return Some(if weedy { (Matter::Kelp, light - 12.) } else { (Matter::Stone, light) });
            }
            Some(match nature {
                Nature::Mud => (Matter::Mud, 56. - 1.5 * depth + 10. * wave),
                Nature::Gravel if depth > 2. && wide + wave > -0.1 => (Matter::Gravel, 64. - 1.2 * depth + 10. * wave),
                _ => {
                    let light = self.sand - 8. - 2. * depth + 6. * wave + 8. * wide + 60. * relief - 8. * dark;
                    (Matter::Sand, light.max(50.))
                }
            })
        };
        par::map(n, &sort)
    }

    /// Cours d'eau dont le niveau baisse de plus de huit millimètres par mètre.
    fn torrents(&self) -> Vec<bool> {
        let fresh: Vec<bool> =
            (0..self.salt.len()).map(|i| !self.salt[i] && self.pools[i].is_some_and(|p| !p.swimming)).collect();
        let mut steep = vec![false; fresh.len()];
        for cells in self.field.components(&fresh) {
            let span = |v: &dyn Fn(usize) -> i32| {
                let (low, high) = cells.iter().fold((i32::MAX, i32::MIN), |s, &i| (s.0.min(v(i)), s.1.max(v(i))));
                (high - low) as f64
            };
            let length = span(&|i| (i % self.field.w) as i32).hypot(span(&|i| (i / self.field.w) as i32));
            let drop = span(&|i| self.pools[i].map_or(0, |p| p.level));
            if drop > 1. && drop > 0.008 * length {
                cells.iter().for_each(|&i| steep[i] = true);
            }
        }
        steep
    }
}

impl Matter {
    /// Dégradé de la matière, du clair au sombre. Le sable a le sien, celui de la plage.
    pub fn blocks(self, blocks: &[Block]) -> Vec<&Block> {
        let (hue, light, spread, gap) = match self {
            Matter::Sand => return Vec::new(),
            Matter::Gravel => ([0.6, 1.2], 56., 24., 1.6),
            Matter::Mud => ([2.5, 5.2], 48., 32., 2.6),
            Matter::Stone => ([0.3, 1.2], 51., 28., 1.7),
            Matter::Kelp => ([-0.8, 5.2], 42., 18., 2.8),
            Matter::Meadow => ([-1.5, 5.2], 38., 18., 3.),
        };
        let near = |b: &&Block| (b.color[1] - hue[0]).hypot(b.color[2] - hue[1]) < gap;
        let near: Vec<&Block> =
            blocks.iter().filter(|b| b.uniform && b.motif < 5. && !wild::built(b)).filter(near).collect();
        palette::ramp(&near, [light, hue[0], hue[1]], spread, 8, None)
    }
}

/// Ce qui pousse au fond : hauteur en blocs par colonne, 0 pour rien.
pub fn sprout(floor: &[Option<(Matter, f64)>], pools: &[Option<Pool>], w: usize) -> Vec<u8> {
    let grow = |i: usize| -> u8 {
        let (Some((matter, _)), Some(pool)) = (floor[i], pools[i]) else { return 0 };
        let room = pool.level - pool.bed;
        // Une dalle noyée n'a pas de place pour une plante.
        if pool.half || room < 2 {
            return 0;
        }
        let (x, z) = ((i % w) as i64, (i / w) as i64);
        let (chance, tuft) = (hash(x, z, 95), noise(x as f64 / 5., z as f64 / 5., 96));
        match matter {
            Matter::Meadow if chance < 0.25 + 0.6 * tuft => 1 + (room > 2 && chance < 0.45 * tuft) as u8,
            // Les laminaires : trois blocs au moins, jamais jusqu'à la surface.
            Matter::Kelp if room > 4 && tuft > 0.5 && chance < 0.12 => 3 + ((room - 5).min(3) as f64 * tuft) as u8,
            Matter::Kelp if chance < 0.35 * tuft => 1,
            _ => 0,
        }
    };
    (0..floor.len()).map(grow).collect()
}

/// Ajoute les plantes marines à `decor`. `ground` : bloc du fond.
pub fn plant(decor: &mut Decor, tall: &[u8], ground: &dyn Fn(usize) -> Option<i32>) {
    if tall.iter().all(|t| *t == 0) {
        return;
    }
    let first = decor.states.len() as u16;
    decor.states.extend(
        ["seagrass", "tall_seagrass[half=lower]", "tall_seagrass[half=upper]", "kelp_plant", "kelp[age=25]"]
            .map(|s| format!("minecraft:{s}")),
    );
    for (i, &tall) in tall.iter().enumerate().filter(|t| *t.1 > 0) {
        let Some(y) = ground(i) else { continue };
        match tall {
            1 => decor.blocks.push((y + 1, i, first)),
            2 => decor.blocks.extend([(y + 1, i, first + 1), (y + 2, i, first + 2)]),
            _ => {
                let top = tall as i32;
                decor.blocks.extend((1..=top).map(|k| (y + k, i, first + if k == top { 4 } else { 3 })));
            }
        }
        decor.count += 1;
    }
    decor.blocks.sort_unstable();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_teinte_rend_l_altitude() {
        // La même couleur, à la lumière puis à l'ombre.
        for shade in [1., 0.6] {
            let color = [124., 187.5, 187.5].map(|v: f64| (v * shade) as u8);
            let ([low, high], light) = read(&OCEAN, color).unwrap();
            assert!(low > -3.2 && high < -2., "{low} {high}");
            assert!((light - shade).abs() < 0.05);
        }
        // De -5 à -10 m, la légende ne change presque pas : l'intervalle le dit.
        let ([low, high], _) = read(&OCEAN, [0, 240, 239]).unwrap();
        assert!(low < -8. && high > -6.);
        assert!(read(&OCEAN, [255, 255, 255]).is_none(), "sans relevé");
        assert!(read(&OCEAN, [4, 4, 4]).is_none(), "noir");
    }

    #[test]
    fn un_trou_se_remplit_sans_marche() {
        let value: Vec<f64> = (0..400).map(|i| (i % 20) as f64).collect();
        let weight: Vec<f64> = (0..400).map(|i| if (5..15).contains(&(i % 20)) { 0. } else { 1. }).collect();
        let full = fill(&value, &weight, 20);
        assert!((0..400).filter(|i| weight[*i] > 0.).all(|i| full[i] == value[i]));
        assert!((0..400).filter(|i| i % 20 > 0).all(|i| (full[i] - full[i - 1]).abs() < 5.));
    }

    #[test]
    fn la_pente_se_fait_par_demi_blocs() {
        let steps = [0.2, 0.5, 1., 1.4, 2.1].map(|depth| {
            let mut pool = Pool { level: 10, bed: 10, half: false, swimming: false };
            pool.dig(depth);
            assert!(pool.bed < pool.level);
            pool.depth()
        });
        assert_eq!(steps, [0.5, 0.5, 1., 1.5, 2.]);
    }

    /// Le SHOM s'arrête au pied des falaises : la hauteur du rivage ne doit pas creuser le plateau.
    #[test]
    fn le_plateau_derriere_la_falaise_reste_en_place() {
        let (w, n) = (40, 40 * 40);
        // Mer, estran mesuré à 2 m que l'ancien relevé voit à 4 m, puis plateau à 30 m, non mesuré.
        let shore = |i: usize| i % w < 20;
        let ground: Vec<f64> = (0..n).map(|i| if shore(i) { 4. } else { 30. }).collect();
        let bed = Seabed {
            height: (0..n).map(|i| if shore(i) { 2. } else { 6. }).collect(),
            sure: (0..n).map(|i| if shore(i) { 1. } else { 0. }).collect(),
            relief: vec![0.; n],
            rough: vec![0.; n],
            nature: vec![Nature::Unknown; n],
        };
        let site = Site {
            x0: 0,
            z0: 0,
            width: w,
            bounds: ign::Bounds { lon0: 0., lon1: 1., lat0: 0., lat1: 1. },
            geo: &[],
            ground: &ground,
            slope: &vec![0.; n],
            surface: &vec![None; n],
            built: &vec![false; n],
            coarse: &vec![true; n],
            deck: &vec![f64::NAN; n],
        };
        let (fixed, _) = uncover(&site, &Field { w, l: 40 }, &vec![false; n], &bed, 0.);
        assert!((0..n).all(|i| fixed[i] == if shore(i) { 2. } else { 30. }));
    }

    #[test]
    fn nature_du_fond() {
        assert_eq!(["NFRoche", "NFSFV", "NFGS", "NFC", "NFV", ""].map(nature), {
            use Nature::*;
            [Rock, Sand, Gravel, Gravel, Mud, Unknown]
        });
    }
}
