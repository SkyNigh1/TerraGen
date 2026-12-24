//! Nature sauvage : ce qui est roche, neige ou sable, et la matière des falaises.
//!
//! La carte de couverture du sol range la roche, le sable et les éboulis dans une seule classe, et prend l'ombre
//! d'une falaise pour de l'eau. C'est le relief qui les sépare : un sable est lisse, une roche ne l'est pas.

use crate::ground::{Field, noise};
use crate::palette::{self, Block, Lab};

/// Sous cette altitude, un blanc de la carte est du sable ou un toit, pas de la neige.
pub const SNOWY: f64 = 900.;
/// Un sable tient jusqu'à 34 degrés ; au-delà de cette pente, c'est autre chose.
const REPOSE: f64 = 0.85;
/// Dénivelé à partir duquel une pente herbue montre sa roche.
const CRAG: f64 = 4.;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wild {
    Rock,
    Snow,
    Sand,
}

/// Flanc visible d'une colonne : roche ou glace, et sa clarté de 0 (sombre) à 255.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Face {
    pub ice: bool,
    pub light: u8,
}

/// Ce que la carte dit d'une colonne, loin de toute construction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hint {
    /// Construit, voie, eau, culture : rien à décider ici.
    Other,
    Bare,
    Snow,
    /// Herbe, broussaille ou sous-bois, ou bien une ombre.
    Green,
}

pub struct Land<'a> {
    pub field: &'a Field,
    pub ground: &'a [f64],
    pub slope: &'a [f64],
    pub hint: &'a [Hint],
    /// Teinte de la photo.
    pub photo: &'a [Lab],
}

pub fn sort(land: &Land) -> Vec<Option<Wild>> {
    let Land { field, ground, slope, hint, photo } = *land;
    let n = hint.len();
    let mut wild = vec![None; n];
    if hint.iter().all(|h| *h == Hint::Other) {
        return wild;
    }
    let every = vec![1.; n];
    // Une falaise ne doit pas rendre rugueuse la plage à ses pieds.
    let capped: Vec<f64> = slope.iter().map(|s| s.min(2.)).collect();
    let squares: Vec<f64> = capped.iter().map(|s| s * s).collect();
    let (mean, _) = field.blur(&capped, &every, 2.5);
    let (square, _) = field.blur(&squares, &every, 2.5);
    let rough = |i: usize| (square[i] - mean[i] * mean[i]).max(0.).sqrt();
    // Une photo verdit ou jaunit d'un bloc : on compare à une teinte moyenne, pas à un seul pixel.
    let hue: [Vec<f64>; 2] =
        std::array::from_fn(|k| field.blur(&photo.iter().map(|c| c[k + 1]).collect::<Vec<_>>(), &every, 1.).0);
    let green = |i: usize| hue[0][i] < -1.8 && hue[1][i] > 1.;

    let steep: Vec<bool> = (0..n)
        .map(|i| match hint[i] {
            Hint::Green => slope[i] > 1.5 || (mean[i] > REPOSE && !green(i)),
            _ => false,
        })
        .collect();
    for cells in field.components(&steep) {
        let height = |f: fn(f64, f64) -> f64, from: f64| cells.iter().map(|&i| ground[i]).fold(from, f);
        if height(f64::max, f64::MIN) - height(f64::min, f64::MAX) > CRAG {
            cells.iter().for_each(|&i| wild[i] = Some(Wild::Rock));
        }
    }
    for i in 0..n {
        match hint[i] {
            // Une paroi sombre n'a pas gardé sa neige.
            Hint::Snow if mean[i] > 1.9 && photo[i][0] < 75. => wild[i] = Some(Wild::Rock),
            Hint::Snow => wild[i] = Some(Wild::Snow),
            Hint::Bare => {
                let grey = photo[i][1].hypot(photo[i][2]) < 4.;
                let rocky = rough(i) > 0.2 || mean[i] > REPOSE || (ground[i] > SNOWY && grey);
                wild[i] = Some(if rocky { Wild::Rock } else { Wild::Sand });
            }
            _ => {}
        }
    }
    // Quelques blocs perdus prennent la nature de ce qui les entoure.
    for (from, to) in
        [(Wild::Rock, Wild::Sand), (Wild::Sand, Wild::Rock), (Wild::Rock, Wild::Snow), (Wild::Snow, Wild::Rock)]
    {
        let mask: Vec<bool> = wild.iter().map(|w| *w == Some(from)).collect();
        for cells in field.components(&mask).into_iter().filter(|c| c.len() < 40) {
            let near = cells.iter().flat_map(|&i| crate::ground::neighbours(field, i));
            if near.filter(|&j| wild[j] == Some(to)).count() * 2 > cells.len() {
                cells.iter().for_each(|&i| wild[i] = Some(to));
            }
        }
    }
    wild
}

/// Plage : ce qui monte doucement depuis la mer sans être construit, même au pied d'une ville.
/// `open` : ni bâti, ni voie, et d'une classe qui peut être du sable ; `sea` : la mer, à l'altitude `level`.
pub fn beach(field: &Field, ground: &[f64], slope: &[f64], open: &[bool], sea: &[bool], level: f64) -> Vec<bool> {
    // Plus haut ou plus loin, c'est une dune ou un terrain vague.
    const HIGH: f64 = 7.;
    const FAR: usize = 250;
    let n = open.len();
    let gentle = |i: usize| open[i] && !sea[i] && slope[i] < REPOSE && ground[i] < level + HIGH;
    let mut found = vec![false; n];
    let mut edge: Vec<usize> = (0..n).filter(|&i| sea[i]).collect();
    for _ in 0..FAR {
        let mut next = Vec::new();
        for &i in &edge {
            for j in crate::ground::neighbours(field, i) {
                if !found[j] && gentle(j) {
                    found[j] = true;
                    next.push(j);
                }
            }
        }
        edge = next;
    }
    field.keep(&found, 100)
}

/// Une plage : sa teinte, ses blocs du clair au sombre, et si ce sont des galets.
pub struct Shore<'a> {
    pub color: Lab,
    pub blocks: Vec<&'a Block>,
    pub pebbles: bool,
    /// Clarté du sable le plus mouillé.
    pub wet: f64,
}

/// `photo` : teinte médiane relevée. Vu d'avion, un sable au soleil est presque blanc : le voile de l'air et la
/// surexposition lui ôtent sa couleur, mais pas le peu de jaune qui le distingue d'un galet.
pub fn shore(blocks: &[Block], photo: Lab) -> Option<Shore<'_>> {
    let pale = photo[1].hypot(photo[2]) < 1.2;
    let pebbles = pale && photo[0] < 84.;
    let color = if pebbles {
        [photo[0].clamp(58., 74.), photo[1], photo[2]]
    } else if pale {
        // Sable blanc de Corse ou de Bretagne.
        [photo[0].clamp(84., 88.), 0., 4.]
    } else {
        [photo[0].clamp(68., 84.), (1.3 * photo[1]).clamp(0.4, 0.8), (2. * photo[2]).clamp(7., 8.)]
    };
    let near = |b: &&Block, gap: f64| (b.color[1] - color[1]).hypot(b.color[2] - color[2]) < gap;
    let plain = |b: &&Block| b.motif < 5. && (pebbles || b.grain < 4.2) && !shiny(b) && !built(b);
    // Du sable sec au sable mouillé, puis au fond de l'eau.
    let range = |b: &&Block| (color[0] - 38. ..color[0] + 8.).contains(&b.color[0]);
    let same = |gap: f64| blocks.iter().filter(|b| plain(b) && range(b) && near(b, gap)).collect::<Vec<_>>();
    let ramp = if pebbles {
        let close = [1.5, 2.2, 3., 4.5].into_iter().map(same).find(|v| v.len() >= 6)?;
        palette::ramp(&close, [color[0] - 10., color[1], color[2]], 32., 8, Some(7.))
    } else {
        // Peu de blocs ont la teinte du sable : tous ceux-là, et aucun autre, sinon la plage rosit ou grisaille.
        let mut close = [2.2, 3., 4.5].into_iter().map(same).find(|v| v.len() >= 4)?;
        close.sort_by(|a, b| b.color[0].total_cmp(&a.color[0]));
        close
    };
    // Un sable blanc fonce à peine, et aucun bloc ne donne son gris sans virer au mauve.
    let wet = if pebbles {
        color[0] - 17.
    } else if pale {
        color[0] - 3.
    } else {
        (color[0] - 13.).max(73.)
    };
    (!ramp.is_empty()).then_some(Shore { color, blocks: ramp, pebbles, wet })
}

impl Shore<'_> {
    /// Bloc d'une clarté donnée ; `chance` départage deux blocs voisins du dégradé.
    pub fn pick(&self, light: f64, chance: f64) -> usize {
        let l = |k: usize| self.blocks[k].color[0];
        let below = (0..self.blocks.len()).find(|&k| l(k) <= light).unwrap_or(self.blocks.len() - 1);
        let above = below.saturating_sub(1);
        let part = if l(above) > l(below) { (light - l(below)) / (l(above) - l(below)) } else { 0. };
        if part > chance { above } else { below }
    }
}

/// Clarté de la roche en un point, de 0 à 1 : bancs presque horizontaux, coulées et fissures, jamais du bruit
/// bloc par bloc.
pub fn grain([x, y, z]: [i32; 3], light: u8) -> f64 {
    let [x, y, z] = [x as f64, y as f64, z as f64];
    let bend = 5. * noise(x / 31., z / 31., 71);
    let bed = noise((y + bend) / 2.6, 0.5, 72) - 0.5;
    let patch = noise((x + 0.4 * y) / 5., (z - 0.4 * y) / 5., 73) - 0.5;
    let crack = noise((x + z) / 2.3, (x - z) / 2.3 + y / 14., 74) - 0.5;
    (light as f64 / 255. + 0.42 * bed + 0.34 * patch + 0.26 * crack).clamp(0., 1.)
}

/// Indice dans un dégradé rangé du clair au sombre.
pub fn shade(count: usize, light: f64) -> usize {
    (((1. - light) * count as f64) as usize).min(count - 1)
}

/// Blocs d'une roche, du clair au sombre : les faces se voient, donc la même texture de tous les côtés.
pub fn stones<'a>(blocks: &'a [Block], color: Lab, spread: f64) -> Vec<&'a Block> {
    let plain: Vec<&Block> = blocks.iter().filter(|b| b.uniform && b.motif < 6. && !shiny(b) && !built(b)).collect();
    // Une seule teinte par roche ; on ne l'élargit que si les blocs manquent.
    let near = |b: &&&Block, gap: f64| (b.color[1] - color[1]).hypot(b.color[2] - color[2]) < gap;
    let same = |gap: f64| plain.iter().filter(|b| near(b, gap)).copied().collect::<Vec<_>>();
    let close = [1.5, 2.2, 3.].into_iter().map(same).find(|v| {
        let within = v.iter().filter(|b| (b.color[0] - color[0]).abs() < 14.).count();
        within >= 6
    });
    palette::ramp(&close.unwrap_or(plain), color, spread.clamp(10., 24.), 7, None)
}

/// Neige puis glace, du clair au bleu.
pub fn ices(blocks: &[Block], color: Lab, spread: f64) -> Vec<&Block> {
    let plain: Vec<&Block> =
        blocks.iter().filter(|b| b.uniform && b.state != "minecraft:powder_snow" && !built(b)).collect();
    palette::ramp(&plain, color, spread, 4, None)
}

/// Joints et rivets trahissent la main de l'homme.
pub fn built(b: &Block) -> bool {
    ["brick", "tiles", "planks", "iron_block", "chiseled", "cut_"].iter().any(|k| b.state.contains(k))
}

/// La glace brille et laisse voir ses bords : pas pour une roche.
fn shiny(b: &Block) -> bool {
    b.state.ends_with("ice") || b.state.contains("snow")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(hint: Hint, color: Lab, height: impl Fn(f64, f64) -> f64) -> Vec<Option<Wild>> {
        let field = Field { w: 40, l: 40 };
        let at = |i: usize| ((i % 40) as f64, (i / 40) as f64);
        let ground: Vec<f64> = (0..1600).map(|i| height(at(i).0, at(i).1)).collect();
        let slope: Vec<f64> = (0..1600)
            .map(|i| {
                let (x, z) = at(i);
                (height(x + 0.5, z) - height(x - 0.5, z)).hypot(height(x, z + 0.5) - height(x, z - 0.5))
            })
            .collect();
        let (hint, photo) = (vec![hint; 1600], vec![color; 1600]);
        sort(&Land { field: &field, ground: &ground, slope: &slope, hint: &hint, photo: &photo })
    }

    #[test]
    fn dune_plage_et_rocher() {
        let sand = [85., 0.5, 8.];
        assert!(sorted(Hint::Bare, sand, |x, _| 0.6 * x).iter().all(|w| *w == Some(Wild::Sand)));
        let jagged = |x: f64, z: f64| 3. * noise(x / 3., z / 3., 1);
        let rocks = sorted(Hint::Bare, sand, jagged).iter().filter(|w| **w == Some(Wild::Rock)).count();
        assert!(rocks > 1400, "{rocks}");
    }

    #[test]
    fn falaise_herbue() {
        let green = [50., -6., 7.];
        let cliff = |x: f64, _: f64| if x < 18. { 0. } else { (3. * (x - 18.)).min(12.) };
        let found = sorted(Hint::Green, green, cliff);
        assert_eq!(found[20], Some(Wild::Rock));
        assert_eq!((found[5], found[35]), (None, None));
        // Un muret de vigne reste un muret.
        assert!(sorted(Hint::Green, green, |x, _| (2. * (x - 18.)).clamp(0., 2.)).iter().all(Option::is_none));
    }

    #[test]
    fn une_plage_n_a_qu_une_teinte() {
        let block = |name: &str, color: Lab| Block {
            state: format!("minecraft:{name}"),
            color,
            grain: 3.,
            motif: 2.,
            uniform: true,
        };
        let blocks = [
            block("sand", [85.5, -0.5, 5.9]),
            block("stripped_birch_wood[axis=x]", [76.3, -0.1, 7.9]),
            block("stripped_oak_wood[axis=x]", [67.4, 1.4, 8.5]),
            block("stripped_spruce_wood[axis=x]", [48.6, 1.6, 6.1]),
            block("white_terracotta", [79., 3., 3.]),
            block("smooth_stone", [71., 0., 0.]),
        ];
        // Deauville, presque blanche sur la photo.
        let found = shore(&blocks, [90.4, 0., 1.7]).unwrap();
        assert!(!found.pebbles);
        assert_eq!(found.blocks.len(), 4);
        assert_eq!((found.pick(95., 0.5), found.pick(76., 0.5), found.pick(30., 0.5)), (0, 1, 3));
    }

    #[test]
    fn plage_au_pied_d_une_ville() {
        let field = Field { w: 40, l: 40 };
        // Mer sur dix rangées, sable en pente douce, puis une digue de 3 m et un quai que la carte dit construit.
        let row = |i: usize| i / 40;
        let ground: Vec<f64> =
            (0..1600).map(|i| if row(i) < 30 { 0.1 * row(i).saturating_sub(9) as f64 } else { 5. }).collect();
        let slope: Vec<f64> = (0..1600).map(|i| if row(i) == 29 { 3. } else { 0.1 }).collect();
        let sea: Vec<bool> = (0..1600).map(|i| row(i) < 10).collect();
        let open: Vec<bool> = (0..1600).map(|i| row(i) < 30).collect();
        let found = beach(&field, &ground, &slope, &open, &sea, 0.);
        assert!((0..1600).all(|i| found[i] == (10..29).contains(&row(i))));
        assert!(!beach(&field, &ground, &slope, &open, &[false; 1600], 0.).contains(&true), "sans mer");
    }

    #[test]
    fn paroi_sans_neige() {
        let (white, grey) = ([95., 0., 0.], [55., 0., 0.]);
        assert!(sorted(Hint::Snow, white, |x, _| 2000. + 0.5 * x).iter().all(|w| *w == Some(Wild::Snow)));
        assert!(sorted(Hint::Snow, grey, |x, _| 2000. + 3. * x).iter().all(|w| *w == Some(Wild::Rock)));
    }
}
