//! Sol réaliste : la teinte vient de la photo aérienne, et un bloc est choisi pour sa couleur, jamais pour son nom.
//!
//! 1. nature de chaque bloc (CoSIA, OpenStreetMap ou BD TOPO) ;
//! 2. teinte réelle, débarrassée des ombres, des voitures et des arbres ;
//! 3. palette de blocs par revêtement, calculée depuis les textures du jeu ;
//! 4. choix du bloc, avec des transitions groupées plutôt qu'un semis au hasard.

use crate::ign::{self, Bounds};
use crate::job::{self, CancelOnDrop, Task, Token};
use crate::palette::{self, Block, Catalog, Lab};
/// Parallélisation des boucles indépendantes (projection, teintes, ombres…).
use crate::par;
use crate::plants::{self, Crop, Growth, Parcel};
use crate::progress::{Report, Waiting};
use crate::projection::from_geo;
use crate::seabed;
use crate::street::{self, Mark, Plan, Zone};
use crate::trees::{Forest, Known, Planted};
use crate::water::{self, Hint, Water};
use crate::wild::{self, Face, Wild};
use crate::{Result, build, relief};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Ce que la construction connaît déjà de la zone, une valeur par colonne.
pub struct Site<'a> {
    pub x0: i32,
    pub z0: i32,
    pub width: usize,
    pub bounds: Bounds,
    pub geo: &'a [[f64; 2]],
    /// Altitude du sol et du dessus de tout (LiDAR).
    pub ground: &'a [f64],
    /// Dénivelé d'un bord à l'autre du bloc.
    pub slope: &'a [f64],
    pub surface: &'a [Option<f64>],
    pub built: &'a [bool],
    /// Pas de LiDAR HD ici : hauteurs d'un relevé ancien, très bruité sur l'eau.
    pub coarse: &'a [bool],
    /// Altitude du tablier de pont qui cache le sol, ou NaN.
    pub deck: &'a [f64],
}

impl Site<'_> {
    pub fn place(&self, field: &Field, i: usize) -> [i32; 2] {
        [(i % field.w) as i32 + self.x0, (i / field.w) as i32 + self.z0]
    }

    pub fn cell(&self, field: &Field, [x, z]: [i32; 2]) -> Option<usize> {
        let (x, z) = (x - self.x0, z - self.z0);
        (x >= 0 && z >= 0 && (x as usize) < field.w && (z as usize) < field.l)
            .then(|| z as usize * field.w + x as usize)
    }
}

#[derive(Default)]
pub struct Paint {
    /// Indice dans `blocks`, par colonne.
    pub cells: Vec<u16>,
    pub blocks: Vec<String>,
    pub colors: Vec<Lab>,
    pub water: Water,
    /// Bloc de surface (ou fond de l'eau), sol de la plus basse voisine, mur à maçonner, rambarde.
    pub level: Vec<i32>,
    pub low: Vec<i32>,
    pub wall: Vec<bool>,
    pub rail: Vec<bool>,
    /// Dégradé des murs, du plus sombre au plus clair.
    pub masonry: Vec<u16>,
    /// Flancs de roche ou de glace, et leurs dégradés, du clair au sombre.
    pub faces: Vec<Option<Face>>,
    pub cliffs: [Vec<u16>; 2],
    /// Dalle posée sur le sol, indice dans `blocks`.
    pub slab: Vec<Option<u16>>,
    pub trees: Vec<Planted>,
    /// Plantes marines : hauteur en blocs.
    pub weeds: Vec<u8>,
    /// Terre ou herbe : des plantes peuvent y pousser.
    pub soft: Vec<bool>,
    /// Ce qui pousse sur chaque colonne, et les parcelles cultivées.
    pub growth: Vec<Growth>,
    pub parcels: Vec<Parcel>,
    /// Usure de l'herbe, de 0 (verte) à 1 (terre).
    pub worn: Vec<f64>,
    pub scale: f64,
    /// La photo aérienne déjà lue, pour les façades.
    pub photo: Option<ign::Picture>,
    /// Rue, trottoir ou chemin public.
    pub street: Vec<bool>,
    /// Commerces, en blocs.
    pub shops: Vec<[f64; 2]>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum Role {
    /// Chaussée ou rue piétonne : a un axe, donc un profil en travers.
    Road,
    /// Cours, places, parkings.
    Paved,
    /// Trottoirs.
    Walk,
    /// Voie ferrée, funiculaire, tramway.
    Track,
    Path,
    Lawn,
    /// Sol sous les arbres, invisible sur la photo.
    Shade,
    Soil,
    /// Champ cultivé.
    Crop,
    /// Fond de l'eau.
    Water,
    Swimming,
    Built,
}

/// Revêtement, seulement ce qui change le choix des blocs.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum Cover {
    Unknown,
    Asphalt,
    /// Pavés : très texturés.
    Sett,
    /// Dalles et béton : lisses.
    Slab,
    Loose,
    Rock,
    Snow,
    Beach,
    /// Sol d'une parcelle, à sa propre couleur.
    Field(u16),
}

/// Teinte moyenne du dégradé des murs.
const MASONRY: [u8; 3] = [140, 133, 121];

type Kind = (Role, Cover);

/// Position dans une voie : abscisse en long, écart à l'axe de -1 (bord) à 1.
#[derive(Clone, Copy, Default)]
pub struct Along {
    pub s: f64,
    pub t: f64,
    pub half: f64,
}

pub struct Way {
    pub points: Vec<[f64; 2]>,
    pub half: f64,
    pub role: Role,
    pub cover: Cover,
    pub area: bool,
    pub stairs: bool,
    /// Largeur donnée par la carte.
    pub sized: bool,
    /// Ouverte aux voitures : bordée de trottoirs.
    pub car: bool,
    /// Trottoir signalé sans être tracé, à gauche et à droite.
    pub walks: [bool; 2],
    /// Son emprise exacte vient du plan de la ville.
    pub planned: bool,
}

impl Way {
    /// Blocs proches de la voie, ligne par ligne : ceux des rectangles qui entourent chaque segment,
    /// élargis de `reach`. Contient au moins tous les blocs dont le centre est à moins de `reach`.
    pub fn cells(&self, reach: f64) -> impl Iterator<Item = [i32; 2]> + use<> {
        let mut cells: Vec<(i32, i32)> = Vec::new();
        for pair in self.points.windows(2) {
            let range = |k: usize| {
                let (lo, hi) = (pair[0][k].min(pair[1][k]), pair[0][k].max(pair[1][k]));
                (lo - reach) as i32 - 1..=(hi + reach) as i32 + 1
            };
            let xs = range(0);
            cells.extend(range(1).flat_map(|z| xs.clone().map(move |x| (z, x))));
        }
        cells.sort_unstable();
        cells.dedup();
        cells.into_iter().map(|(z, x)| [x, z])
    }
}

fn cover(surface: &str) -> Cover {
    match surface {
        "asphalt" | "chipseal" | "paved" => Cover::Asphalt,
        "sett" | "cobblestone" | "unhewn_cobblestone" => Cover::Sett,
        s if s.starts_with("paving_stones") || s.starts_with("concrete") => Cover::Slab,
        "compacted" | "fine_gravel" | "gravel" | "pebblestone" | "unpaved" | "ground" | "dirt" | "earth" | "sand" => {
            Cover::Loose
        }
        _ => Cover::Unknown,
    }
}

/// Ce que les cartes savent de la zone.
struct Map {
    ways: Vec<Way>,
    walls: Vec<Vec<[f64; 2]>>,
    trees: Vec<Known>,
    crossings: Vec<[f64; 2]>,
    /// Commerces sur rue.
    shops: Vec<[f64; 2]>,
    lawns: Vec<build::Rings>,
    /// Bandes d'herbe trop étroites pour la carte du sol.
    strips: Vec<build::Rings>,
    plan: Plan,
    warnings: Vec<String>,
}

/// Voies d'OpenStreetMap, à défaut celles de la BD TOPO.
fn maps(b: Bounds) -> Map {
    let project = |points: Vec<[f64; 2]>| points.iter().filter_map(|p| from_geo(p[0], p[1])).collect::<Vec<_>>();
    let query = |b: Bounds| {
        let bbox = format!("({:.6},{:.6},{:.6},{:.6})", b.lat0, b.lon0, b.lat1, b.lon1);
        format!(
            "[out:json][timeout:20];(way[\"highway\"]{bbox};way[\"area:highway\"]{bbox};way[\"barrier\"=\"retaining_wall\"]{bbox};way[\"amenity\"=\"parking\"]{bbox};node[\"natural\"=\"tree\"]{bbox};node[\"highway\"=\"crossing\"]{bbox};way[\"landuse\"~\"^(grass|forest|meadow|flowerbed|village_green)$\"]{bbox};way[\"natural\"~\"^(wood|scrub|grassland)$\"]{bbox};way[\"leisure\"=\"garden\"]{bbox};way[\"railway\"~\"^(rail|light_rail|narrow_gauge|funicular|tram)$\"]{bbox};);out tags geom;"
        )
    };
    // À part : le serveur est souvent saturé, et un échec ici ne doit coûter que les vitrines.
    let trade = |b: Bounds| {
        let bbox = format!("({:.6},{:.6},{:.6},{:.6})", b.lat0, b.lon0, b.lat1, b.lon1);
        format!(
            "[out:json][timeout:20];(node[\"shop\"]{bbox};node[\"amenity\"~\"^(restaurant|cafe|bar|pub|fast_food|ice_cream|bank|pharmacy)$\"]{bbox};);out;"
        )
    };
    let parse = |e: &Value| -> Option<Way> {
        let tag = |k: &str| e["tags"][k].as_str().unwrap_or("");
        if !matches!(tag("tunnel"), "" | "no") || !matches!(tag("bridge"), "" | "no") {
            return None;
        }
        let track = matches!(tag("railway"), "rail" | "light_rail" | "narrow_gauge" | "funicular" | "tram");
        let kind = if tag("highway").is_empty() { tag("area:highway") } else { tag("highway") };
        let area = tag("area") == "yes" || (tag("highway").is_empty() && !track);
        let (role, default) = match kind {
            "motorway" | "trunk" => (Role::Road, 8.),
            "primary" | "secondary" => (Role::Road, 7.),
            "tertiary" | "unclassified" | "residential" => (Role::Road, 5.5),
            "pedestrian" => (Role::Road, 6.),
            "living_street" | "motorway_link" | "trunk_link" | "primary_link" | "secondary_link" => (Role::Road, 4.5),
            "service" => (Role::Road, 3.5),
            "track" => (Role::Path, 3.),
            "footway" if tag("footway") == "crossing" => return None,
            "footway" if tag("footway") == "sidewalk" => (Role::Walk, 2.),
            "footway" | "path" | "steps" | "cycleway" | "bridleway" => (Role::Path, 2.),
            "" if track => (Role::Track, 3.),
            "" if tag("amenity") == "parking" && matches!(tag("parking"), "" | "surface" | "street_side") => {
                (Role::Paved, 0.)
            }
            _ => return None,
        };
        let width = tag("width").trim_end_matches(" m").parse().ok().filter(|w| (1. ..40.).contains(w));
        let lanes = tag("lanes").parse::<f64>().ok().map(|n| 3. * n);
        let points = e["geometry"].as_array()?.iter().filter_map(|p| Some([p["lon"].as_f64()?, p["lat"].as_f64()?]));
        let points = project(points.collect());
        let car = role == Role::Road && kind != "pedestrian";
        let walks = ["left", "right"].map(|side| {
            let yes = |v: &str| matches!(v, "both" | "yes") || v == side;
            car && (yes(tag("sidewalk")) || yes(tag("sidewalk:both")) || tag(&format!("sidewalk:{side}")) == "yes")
        });
        // Les surfaces n'ont pas d'axe : elles se traitent comme une place.
        let role = if area && role == Role::Road { Role::Paved } else { role };
        Some(Way {
            points,
            half: width.or(lanes).unwrap_or(default) / 2.,
            role,
            cover: cover(tag("surface")),
            area,
            stairs: kind == "steps",
            sized: width.is_some(),
            car,
            walks,
            planned: false,
        })
    };
    let (supports, answer, shops, plan) = std::thread::scope(|s| {
        let supports =
            par::spawn(s, || ign::buildings("BDTOPO_V3:construction_lineaire", b).map_err(|e| e.to_string()));
        let plan = par::spawn(s, || street::paris(b));
        let shops = par::spawn(s, || ign::openstreetmap_tiles(b, &trade));
        let answer = ign::openstreetmap_tiles(b, &query);
        (par::join(supports), answer, par::join(shops), par::join(plan))
    });
    let mut warnings = Vec::new();
    let supports = supports.unwrap_or_else(|_| {
        warnings.push(
            "La BD TOPO ne donne pas les murs de soutènement : seuls ceux d'OpenStreetMap sont tracés.".to_string(),
        );
        Vec::new()
    });
    if shops.is_err() {
        warnings.push("OpenStreetMap ne donne pas les commerces : rez-de-chaussée sans vitrines.".to_string());
    }
    let shop = |e: &Value| {
        // À l'étage ou en sous-sol, pas de vitrine sur la rue.
        let level = e["tags"]["level"].as_str().unwrap_or("0");
        level.split(';').any(|l| l == "0").then(|| from_geo(e["lon"].as_f64()?, e["lat"].as_f64()?)).flatten()
    };
    let shops: Vec<[f64; 2]> =
        shops.iter().flat_map(|v| v["elements"].as_array().into_iter().flatten()).filter_map(shop).collect();
    let plan = match plan {
        Some(Err(_)) => {
            warnings.push("Le plan de voirie de Paris ne répond pas : bords de trottoir estimés.".to_string());
            Plan::default()
        }
        Some(Ok(plan)) => plan,
        None => Plan::default(),
    };
    let mut walls: Vec<Vec<[f64; 2]>> = supports
        .into_iter()
        .filter(|f| f.props["nature"].as_str() == Some("Mur de soutènement"))
        .flat_map(|f| f.rings.into_iter().map(&project).collect::<Vec<_>>())
        .collect();
    if let Ok(v) = answer {
        let all = || v["elements"].as_array().into_iter().flatten();
        for e in all().filter(|e| e["tags"]["barrier"] == "retaining_wall") {
            let points = e["geometry"].as_array().into_iter().flatten();
            walls.push(project(points.filter_map(|p| Some([p["lon"].as_f64()?, p["lat"].as_f64()?])).collect()));
        }
        let trees = all().filter(|e| e["tags"]["natural"] == "tree" && e["type"] == "node").filter_map(|e| {
            let tag = |k: &str| e["tags"][k].as_str().unwrap_or("");
            let genus = [tag("genus"), tag("species"), tag("taxon")].into_iter().find(|g| !g.is_empty()).unwrap_or("");
            Some(Known {
                at: from_geo(e["lon"].as_f64()?, e["lat"].as_f64()?)?,
                genus: genus.split(' ').next()?.to_string(),
                needles: tag("leaf_type") == "needleleaved",
                height: tag("height").trim_end_matches(" m").parse().ok(),
            })
        });
        let marked = |e: &&Value| {
            let is = |k: &str, v: &[&str]| e["tags"][k].as_str().is_some_and(|t| v.contains(&t));
            e["tags"]["highway"] == "crossing"
                && e["type"] == "node"
                && !is("crossing:markings", &["no"])
                && !(is("crossing", &["unmarked", "no", "informal"]) && e["tags"]["crossing:markings"].is_null())
        };
        let crossings = all().filter(marked).filter_map(|e| from_geo(e["lon"].as_f64()?, e["lat"].as_f64()?));
        let lawn = |e: &&Value| {
            e["type"] == "way" && ["landuse", "natural", "leisure"].iter().any(|k| !e["tags"][*k].is_null())
        };
        let outline = |e: &Value| -> build::Rings {
            let points = e["geometry"].as_array().into_iter().flatten();
            vec![project(points.filter_map(|p| Some([p["lon"].as_f64()?, p["lat"].as_f64()?])).collect())]
        };
        // Largeur moyenne d'une forme allongée : deux fois l'aire sur le périmètre.
        let narrow = |r: &[[f64; 2]]| {
            let area: f64 = r.windows(2).map(|p| p[0][0] * p[1][1] - p[1][0] * p[0][1]).sum::<f64>().abs() / 2.;
            let length: f64 = r.windows(2).map(|p| (p[1][0] - p[0][0]).hypot(p[1][1] - p[0][1])).sum();
            length > 0. && 2. * area / length < 4.
        };
        return Map {
            ways: all().filter_map(parse).collect(),
            walls,
            trees: trees.collect(),
            crossings: crossings.collect(),
            shops,
            strips: all()
                .filter(|e| e["tags"]["landuse"] == "grass" && e["type"] == "way")
                .map(outline)
                .filter(|r| narrow(&r[0]))
                .collect(),
            lawns: all().filter(|e| e["tags"]["highway"].is_null()).filter(lawn).map(outline).collect(),
            plan,
            warnings,
        };
    }
    let roads = ign::buildings("BDTOPO_V3:troncon_de_route", b);
    warnings.push(match &roads {
        Ok(_) => "OpenStreetMap ne répond pas : routes prises dans la BD TOPO, sans leur revêtement.".to_string(),
        Err(_) => "Ni OpenStreetMap ni la BD TOPO ne répondent : aucune voie n'est tracée.".to_string(),
    });
    let roads = roads.unwrap_or_default();
    let ways = roads.into_iter().filter_map(|r| {
        if r.props["position_par_rapport_au_sol"].as_str().is_some_and(|p| p != "0") {
            return None;
        }
        let nature = r.props["nature"].as_str().unwrap_or("");
        let (role, cover) = match nature {
            "Sentier" | "Escalier" => (Role::Path, Cover::Unknown),
            "Chemin" | "Route empierrée" => (Role::Path, Cover::Loose),
            _ => (Role::Road, Cover::Unknown),
        };
        let half = r.props["largeur_de_chaussee"].as_f64().unwrap_or(2.5).max(2.) / 2.;
        Some(Way {
            points: project(r.rings.into_iter().next()?),
            half,
            role,
            cover,
            area: false,
            stairs: nature == "Escalier",
            sized: false,
            car: role == Role::Road,
            walks: [false; 2],
            planned: false,
        })
    });
    warnings.push("OpenStreetMap ne répond pas : routes prises dans la BD TOPO, sans leur revêtement.".into());
    Map {
        ways: ways.collect(),
        walls,
        trees: vec![],
        crossings: vec![],
        shops,
        lawns: vec![],
        strips: vec![],
        plan,
        warnings,
    }
}

/// Classes de CoSIA que le seul rôle ne distingue pas.
const FELLED: usize = 11;
const BRUSH: usize = 12;
const CROPS: usize = 14;
const PLOUGHED: usize = 15;
const VINES: usize = 16;

/// Classe CoSIA la plus proche de la couleur de légende, et son rang.
fn land(rgb: [u8; 3]) -> (usize, Role) {
    const LEGEND: [([i32; 3], Role); 17] = [
        // Rien de connu, puis neige : la photo donnera la couleur.
        ([255, 255, 255], Role::Paved),
        ([233, 239, 254], Role::Paved),
        ([206, 112, 121], Role::Built),
        ([166, 170, 183], Role::Paved),
        ([152, 119, 82], Role::Soil),
        ([98, 208, 255], Role::Swimming),
        ([185, 226, 212], Role::Built),
        ([187, 176, 150], Role::Soil),
        ([51, 117, 161], Role::Water),
        ([33, 110, 46], Role::Shade),
        ([76, 145, 41], Role::Shade),
        ([228, 142, 77], Role::Soil),
        ([181, 195, 53], Role::Lawn),
        ([140, 215, 106], Role::Lawn),
        ([222, 207, 85], Role::Lawn),
        ([208, 163, 73], Role::Soil),
        ([176, 130, 144], Role::Soil),
    ];
    let gap = |c: &[i32; 3]| (0..3).map(|k| (c[k] - rgb[k] as i32).pow(2)).sum::<i32>();
    let best = (0..LEGEND.len()).min_by_key(|&k| gap(&LEGEND[k].0)).unwrap();
    (best, LEGEND[best].1)
}

pub fn hash(x: i64, y: i64, seed: u64) -> f64 {
    let mut h = (x as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (y as u64).wrapping_mul(0xc2b2_ae3d_27d4_eb4f) ^ seed;
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (h ^ (h >> 31)) as f64 / u64::MAX as f64
}

/// Bruit lissé entre 0 et 1.
pub fn noise(x: f64, y: f64, seed: u64) -> f64 {
    let (i, j) = (x.floor(), y.floor());
    let ease = |t: f64| t * t * (3. - 2. * t);
    let (fx, fy) = (ease(x - i), ease(y - j));
    let at = |a: i64, b: i64| hash(i as i64 + a, j as i64 + b, seed);
    (at(0, 0) * (1. - fx) + at(1, 0) * fx) * (1. - fy) + (at(0, 1) * (1. - fx) + at(1, 1) * fx) * fy
}

pub fn quantile(v: &mut [f64], q: f64) -> f64 {
    if v.is_empty() {
        return 0.;
    }
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * q).round() as usize]
}

pub struct Field {
    pub w: usize,
    pub l: usize,
}

/// `v.round()` s'il tombe dans `0..end`. Écrit à la main : sur un processeur de base, `round` est un appel de
/// fonction, et la recherche du soleil en ferait des centaines de millions.
fn nearest_cell(v: f64, end: usize) -> Option<usize> {
    if v <= -0.5 {
        return None;
    }
    let whole = v as i32;
    let k = whole as usize + (v - whole as f64 >= 0.5) as usize;
    (k < end).then_some(k)
}

/// Rectangle de la grille qui contient des cellules et ce qui les entoure : un flou limité à lui donne exactement
/// les mêmes valeurs, sans parcourir toute la zone.
struct Window {
    part: Field,
    x0: usize,
    z0: usize,
    width: usize,
}

impl Window {
    fn new(field: &Field, cells: &[usize], sigma: f64) -> Window {
        let r = (3. * sigma).ceil() as usize;
        let range = |of: &dyn Fn(usize) -> usize, end: usize| {
            let (lo, hi) = cells.iter().fold((usize::MAX, 0), |(lo, hi), &i| (lo.min(of(i)), hi.max(of(i))));
            (lo.min(hi).saturating_sub(r), (hi + r + 1).min(end))
        };
        let (x0, x1) = range(&|i| i % field.w, field.w);
        let (z0, z1) = range(&|i| i / field.w, field.l);
        Window { part: Field { w: x1 - x0, l: z1 - z0 }, x0, z0, width: field.w }
    }

    fn size(&self) -> usize {
        self.part.w * self.part.l
    }

    /// Place dans le rectangle d'une cellule de la grille.
    fn at(&self, i: usize) -> usize {
        (i / self.width - self.z0) * self.part.w + i % self.width - self.x0
    }
}

impl Field {
    /// Dénivelé d'un bord à l'autre d'une colonne.
    pub fn slope(&self, height: &[f64], i: usize) -> f64 {
        let (x, z) = (i % self.w, i / self.w);
        let gap = |a: usize, b: usize, span: usize| (height[a] - height[b]) / span.max(1) as f64;
        let (west, east) = (x.saturating_sub(1), (x + 1).min(self.w - 1));
        let (north, south) = (z.saturating_sub(1), (z + 1).min(self.l - 1));
        let row = z * self.w;
        gap(row + east, row + west, east - west).hypot(gap(south * self.w + x, north * self.w + x, south - north))
    }

    /// Élargit un masque de `r` cases.
    pub fn widen(&self, mask: &[bool], r: usize) -> Vec<bool> {
        let mut mask = mask.to_vec();
        for _ in 0..r {
            let before = mask.clone();
            (0..mask.len()).for_each(|i| mask[i] |= neighbours(self, i).any(|j| before[j]));
        }
        mask
    }

    /// Ne garde d'un masque que les morceaux d'au moins `least` cases.
    pub fn keep(&self, mask: &[bool], least: usize) -> Vec<bool> {
        let mut kept = vec![false; mask.len()];
        let wide = self.components(mask).into_iter().filter(|c| c.len() >= least);
        wide.flatten().for_each(|i| kept[i] = true);
        kept
    }

    /// Groupes de colonnes voisines où `mask` est vrai.
    pub fn components(&self, mask: &[bool]) -> Vec<Vec<usize>> {
        let mut seen = vec![false; mask.len()];
        let mut all = Vec::new();
        for start in 0..mask.len() {
            if !mask[start] || seen[start] {
                continue;
            }
            seen[start] = true;
            let mut cells = vec![start];
            let mut k = 0;
            while k < cells.len() {
                for j in neighbours(self, cells[k]) {
                    if mask[j] && !seen[j] {
                        seen[j] = true;
                        cells.push(j);
                    }
                }
                k += 1;
            }
            all.push(cells);
        }
        all
    }

    /// Moyenne gaussienne des seules cellules valides ; renvoie aussi le poids trouvé.
    pub fn blur(&self, value: &[f64], weight: &[f64], sigma: f64) -> (Vec<f64>, Vec<f64>) {
        let ([mean], total) = self.blurs([value], weight, sigma);
        (mean, total)
    }

    /// `blur` de plusieurs valeurs de même poids : celui-ci n'est étalé qu'une fois.
    pub fn blurs<const N: usize>(&self, values: [&[f64]; N], weight: &[f64], sigma: f64) -> ([Vec<f64>; N], Vec<f64>) {
        let r = (3. * sigma).ceil() as isize;
        let kernel: Vec<f64> = (-r..=r).map(|d| (-0.5 * (d as f64 / sigma).powi(2)).exp()).collect();
        let r = r as usize;
        // Chaque valeur se répand sur ses voisines ; les cellules vides, majoritaires, ne coûtent rien.
        let pass = |v: &[f64], across: bool| -> Vec<f64> {
            let mut out = vec![0.; v.len()];
            if across {
                par::rows(&mut out, self.w, &|z, out| {
                    let row = &v[z * self.w..][..self.w];
                    for (x, &value) in row.iter().enumerate().filter(|(_, v)| **v != 0.) {
                        let (lo, hi) = (x.saturating_sub(r), (x + r).min(self.w - 1));
                        let kernel = &kernel[lo + r - x..];
                        out[lo..=hi].iter_mut().zip(kernel).for_each(|(o, k)| *o += k * value);
                    }
                });
                return out;
            }
            // Partie non nulle de chaque ligne.
            let used: Vec<(usize, usize)> = v
                .chunks(self.w)
                .map(|row| match row.iter().position(|v| *v != 0.) {
                    Some(a) => (a, row.iter().rposition(|v| *v != 0.).map_or(a, |b| b + 1)),
                    None => (0, 0),
                })
                .collect();
            par::rows(&mut out, self.w, &|to, out| {
                for z in to.saturating_sub(r)..=(to + r).min(self.l - 1) {
                    let (a, b) = used[z];
                    let k = kernel[to + r - z];
                    out[a..b].iter_mut().zip(&v[z * self.w..][a..b]).for_each(|(o, v)| *o += k * v);
                }
            });
            out
        };
        let spread = |v: &[f64]| pass(&pass(v, true), false);
        let total = spread(weight);
        let means = values.map(|value| {
            let product: Vec<f64> = value.iter().zip(weight).map(|(v, w)| if *w > 0. { v * w } else { 0. }).collect();
            let sum = spread(&product);
            sum.iter().zip(&total).map(|(s, t)| if *t > 1e-9 { s / t } else { f64::NAN }).collect()
        });
        (means, total)
    }

    /// `blur`, limité au rectangle qui peut atteindre `cells` : mêmes valeurs pour elles, sans parcourir
    /// toute la zone. `weight` donne le poids de chaque cellule ; renvoie la moyenne pour chacune de `cells`.
    pub fn blur_near(&self, value: &[f64], cells: &[usize], weight: &dyn Fn(usize) -> f64, sigma: f64) -> Vec<f64> {
        let window = Window::new(self, cells, sigma);
        let mut values = vec![0.; window.size()];
        let mut weights = vec![0.; window.size()];
        for &i in cells {
            values[window.at(i)] = value[i];
            weights[window.at(i)] = weight(i);
        }
        let (mean, _) = window.part.blur(&values, &weights, sigma);
        cells.iter().map(|&i| mean[window.at(i)]).collect()
    }

    /// Plus haut obstacle possible autour de chaque colonne, à la portée d'un rayon.
    fn horizon(&self, top: &[f64]) -> Vec<f64> {
        const SIDE: usize = 32;
        // Trois blocs de 32 couvrent les 90 colonnes d'un rayon.
        const AROUND: usize = 3;
        let (bw, bl) = (self.w.div_ceil(SIDE), self.l.div_ceil(SIDE));
        let mut block = vec![f64::MIN; bw * bl];
        for (i, &t) in top.iter().enumerate() {
            let b = &mut block[i / self.w / SIDE * bw + i % self.w / SIDE];
            *b = b.max(t);
        }
        let wide: Vec<f64> = (0..bw * bl)
            .map(|k| {
                let (x, z) = (k % bw, k / bw);
                let xs = x.saturating_sub(AROUND)..(x + AROUND + 1).min(bw);
                let zs = z.saturating_sub(AROUND)..(z + AROUND + 1).min(bl);
                zs.flat_map(|z| xs.clone().map(move |x| z * bw + x)).fold(f64::MIN, |m, j| m.max(block[j]))
            })
            .collect();
        (0..top.len()).map(|i| wide[i / self.w / SIDE * bw + i % self.w / SIDE]).collect()
    }

    /// La colonne `i` est-elle à l'ombre pour un soleil donné : direction horizontale et pente du rayon ?
    fn shaded(&self, ground: &[f64], top: &[f64], horizon: f64, (dx, dz): (f64, f64), slope: f64, i: usize) -> bool {
        let (x, z) = ((i % self.w) as f64, (i / self.w) as f64);
        for d in 2..90 {
            let need = ground[i] + 0.5 + slope * d as f64;
            if horizon <= need {
                return false;
            }
            // Sorti de la grille, un rayon n'y revient pas.
            let (Some(a), Some(b)) = (nearest_cell(x + dx * d as f64, self.w), nearest_cell(z + dz * d as f64, self.l))
            else {
                return false;
            };
            if top[b * self.w + a] > need {
                return true;
            }
        }
        false
    }

    /// Retrouve le soleil de la photo : celui dont les ombres calculées expliquent le mieux les zones sombres.
    fn sun(&self, ground: &[f64], top: &[f64], light: &[f64], use_cell: &[bool]) -> Option<Vec<bool>> {
        let horizon = self.horizon(top);
        let used: Vec<usize> = (0..light.len()).filter(|&i| use_cell[i]).collect();
        let score = |angle: f64, slope: f64| {
            let toward = (angle.cos(), angle.sin());
            let (mut n, mut sum) = ([0.; 2], [0.; 2]);
            let mut square = 0.;
            for &i in &used {
                let k = self.shaded(ground, top, horizon[i], toward, slope, i) as usize;
                n[k] += 1.;
                sum[k] += light[i];
                square += light[i] * light[i];
            }
            let total = n[0] + n[1];
            if n[0] < 50. || n[1] < 50. {
                return 0.;
            }
            let deviation = (square / total - ((sum[0] + sum[1]) / total).powi(2)).max(1e-9).sqrt();
            (sum[0] / n[0] - sum[1] / n[1]) / deviation * (n[0] * n[1]).sqrt() / total
        };
        let mut best = (0., 0., 0.);
        let mut search = |angles: &[f64], slopes: &[f64]| {
            let tries: Vec<(f64, f64)> = angles.iter().flat_map(|a| slopes.iter().map(move |s| (*a, *s))).collect();
            let found = par::map(tries.len(), &|idx| {
                let (a, k) = tries[idx];
                (score(a, k), a, k)
            });
            best = found.into_iter().chain([best]).max_by(|a, b| a.0.total_cmp(&b.0)).unwrap();
            best
        };
        let turn: Vec<f64> = (0..24).map(|i| (i as f64 * 15.).to_radians()).collect();
        let (_, a, k) = search(&turn, &[0.5, 0.8, 1.2, 1.8]);
        let near: Vec<f64> = (-3..=3).map(|i| a + (i as f64 * 4.).to_radians()).collect();
        let (score, a, k) = search(&near, &[k * 0.75, k * 0.87, k, k * 1.15, k * 1.3]);
        let toward = (a.cos(), a.sin());
        (score > 0.25).then(|| par::map(top.len(), &|i| self.shaded(ground, top, horizon[i], toward, k, i)))
    }
}

pub fn nearest(way: &Way, p: [f64; 2]) -> (f64, Along) {
    let (mut best, mut along, mut start) = (f64::MAX, Along::default(), 0.);
    for pair in way.points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let (dx, dz) = (b[0] - a[0], b[1] - a[1]);
        let length = dx.hypot(dz);
        if length < 1e-6 {
            continue;
        }
        let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dz) / length).clamp(0., length);
        let (ex, ez) = (p[0] - a[0] - t * dx / length, p[1] - a[1] - t * dz / length);
        let d = ex.hypot(ez);
        if d < best {
            let side = if dx * ez - dz * ex < 0. { -1. } else { 1. };
            best = d;
            along = Along { s: start + t, t: side * d / way.half, half: way.half };
        }
        start += length;
    }
    (best, along)
}

/// Sol nu clair : sable, craie, gravier.
const SAND: Kind = (Role::Soil, Cover::Loose);
const ROCK: Kind = (Role::Soil, Cover::Rock);
const SNOW: Kind = (Role::Soil, Cover::Snow);
/// Plage ou dune, d'une seule teinte, contrairement aux petits sols clairs de la ville.
const BEACH: Kind = (Role::Soil, Cover::Beach);
/// Pente la plus forte d'une plage au bord de l'eau, en blocs par bloc.
const BEACH_SLOPE: f64 = 0.35;

/// Sol pris dans le dégradé de l'herbe à la terre.
fn grassy(k: Kind) -> bool {
    matches!(k.0, Role::Lawn | Role::Shade | Role::Soil) && ![SAND, ROCK, SNOW, BEACH].contains(&k)
}

fn label((role, cover): Kind) -> &'static str {
    match (role, cover) {
        (Role::Road, Cover::Asphalt) => "rues bitumées",
        (Role::Road, Cover::Sett) => "rues pavées",
        (Role::Road, Cover::Slab) => "rues dallées",
        (Role::Road, _) => "rues",
        (Role::Track, _) => "voies ferrées",
        (Role::Walk, _) => "trottoirs",
        (Role::Paved, _) => "places, cours et parkings",
        (Role::Path, _) => "chemins",
        (Role::Lawn, _) => "herbe",
        (Role::Shade, _) => "sol sous les arbres",
        (Role::Soil, Cover::Beach) => "plage",
        (Role::Soil, Cover::Loose) => "sable et sol clair",
        (Role::Soil, Cover::Rock) => "roche",
        (Role::Soil, Cover::Snow) => "neige et glace",
        (Role::Soil, _) => "terre",
        (Role::Crop, _) => "champs",
        (Role::Water, _) => "fond de l'eau",
        (Role::Swimming, _) => "piscines",
        (Role::Built, _) => "sol sous les bâtiments",
    }
}

/// Tout ce que demande le sol, dès que l'emprise est connue : ces serveurs répondent pendant qu'on attend le relief.
/// Tout s'arrête si on l'abandonne.
pub struct Early {
    photo: Task<ign::Picture>,
    cosia: Task<ign::Picture>,
    map: Task<Map>,
    fields: Task<Vec<ign::Footprint>>,
    water: water::Early,
    stop: CancelOnDrop,
}

impl Early {
    pub fn start(b: Bounds) -> Early {
        let stop = CancelOnDrop(Token::child());
        let token = || stop.0.clone();
        Early {
            photo: job::apart(token(), move || ign::picture("ORTHOIMAGERY.ORTHOPHOTOS", b, 0.2)),
            cosia: job::apart(token(), move || ign::land_cover(b)),
            map: job::apart(token(), move || Ok(maps(b))),
            fields: job::apart(token(), move || ign::buildings("RPG.2024:parcelles_graphiques", b)),
            water: water::Early::start(b, &stop.0),
            stop,
        }
    }
}

pub fn paint(site: &Site, catalog: &Catalog, early: Early, report: Report) -> Result<Paint> {
    let n = site.geo.len();
    let field = Field { w: site.width, l: n / site.width };
    let names = ["photo aérienne", "nature du sol", "routes", "cultures"];
    let wait = Waiting::new(report, "Téléchargement du sol", &names);
    let Early { photo, cosia, map, fields, water: pools, stop: _stop } = early;
    let photo = wait.track(names[0], || job::collect(photo));
    let cosia = wait.track(names[1], || job::collect(cosia));
    let map = wait.track(names[2], || job::collect(map))?;
    let declared = wait.track(names[3], || job::collect(fields));
    let (photo, cosia) = (photo?, cosia?);
    let Map { mut ways, walls, trees: inventory, crossings, shops, lawns, strips, plan, mut warnings } = map;

    let declared = declared.unwrap_or_else(|_| {
        warnings.push("Le registre parcellaire ne répond pas : champs sans culture précise.".into());
        Vec::new()
    });

    // Blocs par mètre : la projection BTE agrandit l'horizontale.
    let scale = {
        let i = n / 2;
        let step = (site.geo[i + 1][0] - site.geo[i][0]) * site.geo[i][1].to_radians().cos();
        1. / (111_195. * step.hypot(site.geo[i + 1][1] - site.geo[i][1]))
    };

    // La carte est lissée : aux limites, un mélange de deux couleurs ressemble à une troisième classe.
    // La classe majoritaire autour de chaque bloc élimine ces faux liserés.
    let legend: Vec<Option<[u8; 3]>> = par::map(n, &|i| cosia.sample(site.geo[i][0], site.geo[i][1]));
    let mut nature: Vec<usize> = par::map(n, &|i| legend[i].map_or(0, |c| land(c).0));
    let raw: Vec<Role> = par::map(n, &|i| legend[i].map_or(Role::Lawn, |c| land(c).1));
    let mut classes: Vec<Role> = par::map(n, &|i| {
        let (x, z) = ((i % field.w) as i32 + site.x0, (i / field.w) as i32 + site.z0);
        let mut votes: Vec<(usize, Role)> = Vec::new();
        for j in build::around([x, z], 1).filter_map(|c| site.cell(&field, c)) {
            match votes.iter_mut().find(|v| v.1 == raw[j]) {
                Some(v) => v.0 += 1,
                None => votes.push((1, raw[j])),
            }
        }
        votes.into_iter().max().unwrap().1
    });

    let blank: Vec<bool> = legend.iter().map(|c| c.is_some_and(ign::Picture::is_blank)).collect();
    let tint: Vec<Lab> = par::map(n, &|i| {
        let seen = photo.sample(site.geo[i][0], site.geo[i][1]);
        seen.map_or([0.; 3], palette::from_srgb)
    });
    let sea = water::sea(site, &field, &blank, &tint, scale);
    classes.iter_mut().zip(&sea).filter(|(_, wet)| **wet).for_each(|(c, _)| *c = Role::Water);
    let hints: Vec<Hint> = classes
        .iter()
        .enumerate()
        .map(|(i, c)| match c {
            Role::Water if sea[i] => Hint::Sea,
            Role::Water => Hint::Water,
            Role::Swimming => Hint::Swimming,
            Role::Built | Role::Paved => Hint::Hard,
            _ => Hint::Natural,
        })
        .collect();
    // Au large, seul le SHOM connaît le fond.
    let mut low: Vec<f64> = (0..n).filter(|&i| hints[i] == Hint::Water).map(|i| site.ground[i]).collect();
    let marine = sea.contains(&true) || low.len() as f64 > 150. * scale * scale && quantile(&mut low, 0.5) < 6.;
    let seabed = marine.then(|| {
        report("Téléchargement de l'eau", "fonds marins");
        crate::trace::time("fonds marins", || seabed::load(site, &field))
    });
    let seabed = seabed.flatten();
    let bare: Vec<bool> = nature.iter().map(|k| matches!(k, 0 | 4 | 7)).collect();
    let tide = seabed::tide(site, &field, &sea, &bare, &tint, seabed.as_ref());
    let mut hints = hints;
    let mut patched = None;
    if let (Some(bed), Some(tide)) = (&seabed, tide) {
        let (ground, dry) = seabed::uncover(site, &field, &sea, bed, tide);
        for i in (0..n).filter(|&i| dry[i]) {
            (classes[i], hints[i], nature[i]) = (Role::Soil, Hint::Natural, 7);
        }
        let slope: Vec<f64> = par::map(n, &|i| {
            if ground[i] == site.ground[i] { site.slope[i] } else { field.slope(&ground, i) }
        });
        patched = Some((ground, slope));
    }
    let shown;
    let site = if let Some((ground, slope)) = &patched {
        shown = Site { ground, slope, ..*site };
        &shown
    } else {
        site
    };
    let depths = seabed.as_ref().map(|s| s.height.as_slice());
    let mut water = water::find(site, &field, &hints, scale, pools, tide, depths, report)?;
    // La carte voit le tablier d'un pont, pas le sol qu'il cache ; de haut, il déborde un peu.
    let covered = field.widen(&(0..n).map(|i| !site.deck[i].is_nan()).collect::<Vec<_>>(), 4);
    let dry: Vec<bool> = (0..n)
        .map(|i| {
            let wet = matches!(hints[i], Hint::Water | Hint::Sea | Hint::Swimming);
            water.cells[i].is_none() && (wet || covered[i] && hints[i] == Hint::Hard && !site.built[i])
        })
        .collect();
    water::spread(&mut classes, &dry, &field);
    water::spread(&mut nature, &dry, &field);

    ways.iter_mut().for_each(|w| w.half *= scale);
    street::keep_tracks(site, &field, &mut ways, &classes);
    // Le long des rails, ce que cachent les arbres est leur talus, pas du sol dur.
    let mut rails = vec![false; n];
    for way in ways.iter().filter(|w| w.role == Role::Track) {
        for c in way.cells(way.half + 2.5) {
            let near = nearest(way, [c[0] as f64 + 0.5, c[1] as f64 + 0.5]).0 <= way.half + 2.5;
            site.cell(&field, c).filter(|_| near).into_iter().for_each(|i| rails[i] = true);
        }
    }
    street::uncover(site, &field, &mut classes, &lawns, &rails);
    street::widths(site, &field, &mut ways, &|i| classes[i] == Role::Paved && !site.built[i]);
    let drawn = |shapes: &[build::Rings]| -> std::collections::HashSet<usize> {
        shapes.iter().flat_map(build::fill).filter_map(|c| site.cell(&field, c)).collect()
    };
    let (roadway, stairways) = (drawn(&plan.road), drawn(&plan.stairs));
    for way in ways.iter_mut().filter(|w| w.car && !w.area) {
        let axis = way.points.windows(2).flat_map(|p| {
            let length = (p[1][0] - p[0][0]).hypot(p[1][1] - p[0][1]);
            let at =
                move |k: usize, j: usize| (p[0][j] + (p[1][j] - p[0][j]) * k as f64 / length.max(1.)).floor() as i32;
            (0..=length as usize).map(move |k| [at(k, 0), at(k, 1)])
        });
        let seen: Vec<bool> = axis.filter_map(|c| site.cell(&field, c)).map(|i| roadway.contains(&i)).collect();
        way.planned = seen.iter().filter(|s| **s).count() * 2 > seen.len();
    }

    // Sable, craie ou gravier clair : le dégradé de l'herbe à la terre les verdirait, la photo dit leur couleur.
    let soil: Vec<bool> = (0..n).map(|i| classes[i] == Role::Soil && !site.built[i]).collect();
    let mut pale = vec![false; n];
    for cells in field.components(&soil).iter().filter(|c| c.len() >= 40) {
        let seen = cells.iter().filter_map(|&i| photo.sample(site.geo[i][0], site.geo[i][1]));
        if quantile(&mut seen.map(|c| palette::from_srgb(c)[0]).collect::<Vec<_>>(), 0.5) > 68. {
            cells.iter().for_each(|&i| pale[i] = true);
        }
    }

    // Parcelles agricoles déclarées ; à défaut, les champs que voit CoSIA.
    let mut parcels: Vec<Parcel> = Vec::new();
    let mut field_of = vec![None; n];
    let mut pasture = vec![false; n];
    for f in &declared {
        let project = |r: &Vec<[f64; 2]>| r.iter().map(|p| from_geo(p[0], p[1])).collect::<Option<Vec<_>>>();
        let Some(rings) = f.rings.iter().map(project).collect::<Option<build::Rings>>() else { continue };
        let text = |k: &str| f.props[k].as_str().unwrap_or("");
        let crop = plants::crop(text("code_cultu"), text("code_group"));
        for i in build::fill(&rings).into_iter().filter_map(|c| site.cell(&field, c)) {
            match crop {
                Some(_) => field_of[i] = Some(parcels.len() as u16),
                None => pasture[i] = true,
            }
        }
        if let Some(crop) = crop {
            parcels.push(Parcel { crop, axis: plants::direction(&rings), color: [0.; 3] });
        }
    }
    for (class, crop) in [([CROPS, PLOUGHED], Crop::Cereal), ([VINES, VINES], Crop::Vine)] {
        let open: Vec<bool> =
            (0..n).map(|i| class.contains(&nature[i]) && field_of[i].is_none() && !pasture[i]).collect();
        for cells in field.components(&open).into_iter().filter(|c| c.len() >= 200) {
            let id = parcels.len() as u16;
            cells.iter().for_each(|&i| field_of[i] = Some(id));
            let points: Vec<[f64; 2]> = cells.iter().map(|&i| [(i % field.w) as f64, (i / field.w) as f64]).collect();
            parcels.push(Parcel { crop, axis: plants::spread(&points), color: [0.; 3] });
        }
    }

    // Nature de chaque colonne.
    let mut kind: Vec<Kind> = (0..n)
        .map(|i| {
            match (site.built[i], classes[i]) {
                (true, _) => (Role::Built, Cover::Unknown),
                // Mur, auvent ou décalage entre les deux sources : du sol dur.
                (false, Role::Built) => (Role::Paved, Cover::Unknown),
                (false, Role::Soil | Role::Lawn) if field_of[i].is_some() => {
                    (Role::Crop, Cover::Field(field_of[i].unwrap_or(0)))
                }
                (false, Role::Soil) if pale[i] && !pasture[i] => SAND,
                (false, r) => (r, Cover::Unknown),
            }
        })
        .collect();
    // Un itinéraire tracé sur un glacier, une dune ou un pierrier ne laisse souvent rien au sol.
    ways.retain(|way| {
        if way.role != Role::Path || way.area || way.stairs {
            return true;
        }
        let (mut on, mut off, mut bare) = (Vec::new(), Vec::new(), 0);
        for c in way.cells(way.half + 5.) {
            let Some(i) = site.cell(&field, c) else { continue };
            let d = nearest(way, [c[0] as f64 + 0.5, c[1] as f64 + 0.5]).0;
            if d <= way.half {
                on.push(tint[i]);
                bare += matches!(nature[i], 0 | 1 | 7) as usize;
            } else if d > way.half + 2. {
                off.push(tint[i]);
            }
        }
        if on.len() < 20 || 10 * bare < 6 * on.len() || off.is_empty() {
            return true;
        }
        let middle = |v: &[Lab], k: usize| quantile(&mut v.iter().map(|c| c[k]).collect::<Vec<_>>(), 0.5);
        (0..3).map(|k| (middle(&on, k) - middle(&off, k)).powi(2)).sum::<f64>().sqrt() > 2.5
    });
    let mut along = vec![Along::default(); n];
    let mut rank = vec![f64::MAX; n];
    report("Tracé des routes et des chemins", &format!("{} voies", ways.len()));
    for way in ways.iter().filter(|w| !w.planned && (w.role != Role::Walk || w.area)) {
        if way.area {
            for i in build::fill(&vec![way.points.clone()]).iter().filter_map(|c| site.cell(&field, *c)) {
                if kind[i].0 != Role::Built && rank[i] > 2. {
                    kind[i] = (way.role, way.cover);
                    rank[i] = 2.;
                }
            }
            continue;
        }
        for [x, z] in way.cells(way.half) {
            let Some(i) = site.cell(&field, [x, z]) else { continue };
            let (d, a) = nearest(way, [x as f64 + 0.5, z as f64 + 0.5]);
            // La chaussée passe avant les chemins, puis la voie la plus proche.
            let order = d / way.half + if way.role == Role::Road { 0. } else { 1. };
            if d <= way.half && order < rank[i] && kind[i].0 != Role::Built {
                kind[i] = (way.role, way.cover);
                along[i] = a;
                rank[i] = order;
            }
        }
    }
    for &i in &stairways {
        if matches!(kind[i].0, Role::Built | Role::Path | Role::Track) {
            continue;
        }
        kind[i] = (Role::Path, Cover::Slab);
    }
    // Une bande d'herbe des cartes l'emporte, sauf sur l'axe d'une voie.
    for i in strips.iter().flat_map(build::fill).filter_map(|c| site.cell(&field, c)) {
        if kind[i].0 != Role::Built && rank[i] > 1.4 {
            kind[i] = (Role::Lawn, Cover::Unknown);
        }
    }
    let solid = |i: usize| matches!(kind[i].0, Role::Paved | Role::Shade | Role::Road);
    let quarters = street::split(site, &field, &ways, &plan, scale, &solid);
    let paving = street::paving(site, &field, &ways);
    // Axe de rue le plus proche, pour le revêtement et le profil des chaussées du plan.
    let mut axis = vec![(f64::MAX, Along::default(), Cover::Unknown); n];
    for way in ways.iter().filter(|w| w.car && !w.area) {
        for c in way.cells(12.) {
            let Some(i) = site.cell(&field, c) else { continue };
            let (d, a) = nearest(way, [c[0] as f64 + 0.5, c[1] as f64 + 0.5]);
            if d < 12. && d < axis[i].0 {
                axis[i] = (d, a, way.cover);
            }
        }
    }
    for i in 0..n {
        if kind[i].0 == Role::Built {
            continue;
        }
        let of = quarters.of(&field, i).map(|q| quarters.zone[q]);
        let count = |z: Zone| of.iter().filter(|o| **o == z).count();
        let (road, walk) = (count(Zone::Road), count(Zone::Walk));
        if road + walk < 2 {
            continue;
        }
        if road > walk {
            let (_, a, cover) = axis[i];
            kind[i] = (Role::Road, cover);
            along[i] = Along { t: a.t.clamp(-1., 1.), ..a };
        } else {
            kind[i] = (Role::Walk, paving[i]);
        }
    }
    for (k, pool) in kind.iter_mut().zip(&water.cells) {
        match pool {
            Some(p) if p.swimming => *k = (Role::Swimming, Cover::Unknown),
            Some(_) => *k = (Role::Water, Cover::Unknown),
            None if matches!(k.0, Role::Water | Role::Swimming) => *k = (Role::Paved, Cover::Unknown),
            None => {}
        }
    }
    let mut tides: Vec<f64> =
        (0..n).filter(|&i| water.salt[i]).filter_map(|i| water.cells[i]).map(|p| p.level as f64 + 1.).collect();
    let tide = quantile(&mut tides, 0.5);
    let salt = water.salt.clone();
    // Platier rocheux : presque plat, mais le relevé du SHOM y accroche la lumière.
    // Des ressauts l'entourent : un raccord du relevé, sur une plage unie, n'est pas de la roche.
    let steps: Vec<f64> = site.slope.iter().map(|s| (*s > 0.4) as u8 as f64).collect();
    let steps = seabed.as_ref().map(|_| field.blur(&steps, &vec![1.; n], 8.).0).unwrap_or_default();
    let craggy =
        |i: usize| seabed.as_ref().is_some_and(|b| b.rough[i] > 0.075 && b.height[i] < tide + 4. && steps[i] > 0.2);
    let open: Vec<bool> = (0..n)
        .map(|i| {
            let bare = matches!(nature[i], 0 | 1 | 4 | 7) && matches!(kind[i].0, Role::Soil | Role::Paved);
            bare && !craggy(i) && rank[i] == f64::MAX && !covered[i] && !stairways.contains(&i)
        })
        .collect();
    let coast = wild::beach(&field, site.ground, site.slope, &open, &salt, tide);
    // Loin des maisons et des rues, le relief et la photo disent où sont la roche, la neige et le sable.
    let made = |i: usize| site.built[i] || rank[i] < f64::MAX && matches!(kind[i].0, Role::Road) || nature[i] == 3;
    let made: Vec<f64> = (0..n).map(|i| (made(i) && !covered[i]) as u8 as f64).collect();
    let (made, _) = field.blur(&made, &vec![1.; n], 25.);
    let hint: Vec<wild::Hint> = (0..n)
        .map(|i| {
            let alone = rank[i] == f64::MAX && !stairways.contains(&i) && !covered[i];
            let free = alone && made[i] < 0.15;
            match (kind[i].0, nature[i]) {
                _ if coast[i] => wild::Hint::Bare,
                // Une ville au bord du vide : la falaise reste une falaise.
                (Role::Soil | Role::Paved | Role::Lawn, 0 | 7 | 8) if alone && !free && site.slope[i] > 1.5 => {
                    wild::Hint::Green
                }
                (Role::Lawn | Role::Shade | Role::Soil | Role::Paved, _) if !free => wild::Hint::Other,
                (Role::Lawn | Role::Shade | Role::Soil | Role::Paved, 1) if site.ground[i] > wild::SNOWY => {
                    wild::Hint::Snow
                }
                (Role::Lawn | Role::Shade | Role::Soil | Role::Paved, 0 | 1 | 4 | 7) | (Role::Soil, 8) => {
                    wild::Hint::Bare
                }
                (Role::Lawn | Role::Shade | Role::Soil, _) | (Role::Paved, 5 | 8..) => wild::Hint::Green,
                _ => wild::Hint::Other,
            }
        })
        .collect();
    let land = wild::Land { field: &field, ground: site.ground, slope: site.slope, hint: &hint, photo: &tint };
    let sorted = wild::sort(&land);
    for i in 0..n {
        match sorted[i] {
            Some(Wild::Rock) => kind[i] = ROCK,
            Some(Wild::Snow) => kind[i] = SNOW,
            Some(Wild::Sand) if craggy(i) => kind[i] = ROCK,
            Some(Wild::Sand) if coast[i] => kind[i] = BEACH,
            // Une terre sombre reste de la terre.
            Some(Wild::Sand) if pale[i] && !pasture[i] || kind[i].0 == Role::Paved => kind[i] = SAND,
            _ => {}
        }
    }
    // Une dune loin de l'eau est aussi une plage.
    let dunes = field.keep(&(0..n).map(|i| kind[i] == SAND && made[i] < 0.15).collect::<Vec<_>>(), 400);
    (0..n).filter(|&i| dunes[i]).for_each(|i| kind[i] = BEACH);
    // Entre la plage et l'eau, une même pente douce, au-dessus comme au-dessous.
    let sandy: Vec<bool> = kind.iter().map(|k| *k == BEACH).collect();
    // Distance à la colonne la plus proche, et son rang.
    let off = |mask: Vec<bool>| water::shores(&mask.iter().map(|m| !m).collect::<Vec<_>>(), field.w);
    let to_water = off(water.cells.iter().map(|p| p.is_some_and(|p| !p.swimming)).collect());
    let to_sand = off(sandy);
    for i in (0..n).filter(|&i| salt[i]) {
        if let (Some(p), Some((far, _))) = (water.cells[i].as_mut(), to_sand[i]) {
            p.dig(p.depth().min(0.5 + BEACH_SLOPE * (far - 1.)));
        }
    }
    // Un sol dur sans revêtement connu prend celui de la voie voisine (trottoirs, cours ouvertes).
    let known: Vec<(usize, Cover)> = (0..n)
        .filter(|&i| matches!(kind[i].0, Role::Road | Role::Paved) && kind[i].1 != Cover::Unknown)
        .map(|i| (i, kind[i].1))
        .collect();
    let mut near = vec![(u32::MAX, Cover::Unknown); n];
    let mut queue: std::collections::VecDeque<usize> = known.iter().map(|k| k.0).collect();
    known.iter().for_each(|&(i, c)| near[i] = (0, c));
    while let Some(i) = queue.pop_front() {
        let (d, c) = near[i];
        for j in neighbours(&field, i) {
            if d < 6 && near[j].0 == u32::MAX && kind[j].0 != Role::Built {
                near[j] = (d + 1, c);
                queue.push_back(j);
            }
        }
    }
    for i in 0..n {
        if matches!(kind[i].0, Role::Road | Role::Paved) && kind[i].1 == Cover::Unknown {
            kind[i].1 = near[i].1;
        }
    }

    report("Couleurs de la photo", "teinte de chaque bloc");
    report("Relief", "murs de soutènement, pentes des voies, courbes de niveau");
    let rocky: Vec<bool> = kind.iter().map(|k| *k == ROCK).collect();
    // Aiguilles et gros blocs : le modèle de terrain les rabote, le relevé de surface les garde.
    let crest: Vec<f64> = par::map(n, &|i| {
        let rise = site.surface[i].map_or(0., |s| s - site.ground[i]);
        let bare = nature[i] == 7 && tint[i][1] > -1.8;
        site.ground[i] + if rocky[i] && bare && rise < 15. { rise.max(0.) } else { 0. }
    });
    let wild: Vec<bool> = (0..n).map(|i| rocky[i] || matches!(kind[i], SNOW | BEACH)).collect();
    let mut relief = relief::shape(site, &field, &|i| kind[i].0, &ways, &walls, &rocky, &wild, &crest);
    // Vaut aussi pour le ruisseau qui traverse la plage.
    for i in (0..n).filter(|&i| kind[i] == BEACH) {
        if let Some((pool, far)) = to_water[i].and_then(|(far, j)| Some((water.cells[j]?, far))) {
            // De plus en plus libre en s'éloignant : une dune garde sa pente.
            let most = pool.level as f64 + 0.5 + BEACH_SLOPE * far + 0.02 * far * far;
            relief.height[i] = relief.height[i].min(most);
        }
    }
    let mut level: Vec<i32> =
        (0..n).map(|i| water.cells[i].map_or(relief.level[i].max(water.shore[i]), |p| p.bed)).collect();
    // Neige : la couche dit la hauteur au huitième de bloc près. Sable : une dalle, au demi-bloc.
    let mut layer = vec![0u8; n];
    for i in (0..n).filter(|&i| matches!(kind[i], SNOW | BEACH)) {
        let top = relief.height[i] + 0.5;
        if top.floor() as i32 > water.shore[i] {
            level[i] = top.floor() as i32 - 1;
            layer[i] = if kind[i] == SNOW { (8. * top.fract()) as u8 } else { 4 * (top.fract() >= 0.5) as u8 };
        }
    }
    (0..n).filter(|&i| water.cells[i].is_some_and(|p| p.half)).for_each(|i| layer[i] = 4);
    let walked = |i: usize| matches!(kind[i].0, Role::Road | Role::Paved | Role::Walk | Role::Path);
    // Un sentier au bord du vide n'en fait pas un mur.
    let natural: Vec<bool> = (0..n)
        .map(|i| {
            let raw = made[i] < 0.15 || matches!(nature[i], 0 | 7 | 8);
            raw && !site.built[i] && kind[i].0 != Role::Road
        })
        .collect();
    let sides = relief::sides(site, &field, &level, &relief.steep, &wild, &natural, &walked);

    report("Bords de trottoir et passages piétons", &format!("{} passages", crossings.len()));
    let free = |i: usize| {
        matches!(kind[i].0, Role::Road | Role::Walk) && !sides.wall[i] && !sides.rail[i] && level[i] - sides.low[i] < 2
    };
    let geo = |p: [f64; 2]| crate::projection::to_geo(p[0], p[1]);
    let light = |g: [f64; 2]| photo.sample(g[0], g[1]).map(|c| palette::from_srgb(c)[0]);
    let lines = street::lines(site, &quarters, &ways, scale, &geo, &light);
    let marks = street::marks(site, &field, &quarters, &ways, &crossings, &lines, &level, scale, &free);

    let path =
        |i: usize| matches!(kind[i].0, Role::Path | Role::Paved) && !sides.wall[i] && !sides.rail[i] && !site.built[i];
    let steps = street::steps(&field, &level, &path);
    let mut slabbed = vec![false; n];
    steps.iter().flatten().for_each(|&i| slabbed[i] = true);

    let trees = catalog.trees.as_ref().map(|library| {
        report("Arbres", "repérage sur le LiDAR, choix des modèles");
        // Vert foncé des conifères, contre vert moyen des feuillus.
        let needles = |i: usize| raw[i] == Role::Shade && legend[i].is_some_and(|c| c[0] < 50 && c[1] < 125);
        let cover = |i: usize| raw[i] == Role::Shade;
        let rooting = |i: usize| {
            let ground = |r: Role| matches!(r, Role::Lawn | Role::Shade | Role::Soil | Role::Paved | Role::Walk);
            let clear = |j: usize| !site.built[j] && !sides.wall[j] && !sides.rail[j];
            // Escalier de rue planté d'arbres : hors du passage lui-même.
            let planted = stairways.contains(&i) && rank[i] == f64::MAX;
            (ground(kind[i].0) || planted)
                && !rails[i]
                && !slabbed[i]
                && marks[i].is_none()
                && clear(i)
                && neighbours(&field, i).all(clear)
        };
        let forest = Forest { site, field: &field, library, cover: &cover, needles: &needles, rooting: &rooting };
        forest.plant(&inventory)
    });

    // Teinte moyenne de chaque bloc, en lumière linéaire.
    let top: Vec<f64> = par::map(n, &|i| {
        let deck = site.deck[i];
        if deck.is_nan() { site.surface[i].unwrap_or(site.ground[i]) } else { deck }
    });
    let rgb: Vec<Option<[f64; 3]>> = par::map(n, &|i| {
        if covered[i] {
            return None;
        }
        let east = if (i + 1) % field.w == 0 { i - 1 } else { i };
        let south = if i + field.w >= n { i - field.w } else { i };
        let step =
            |k: usize| [site.geo[east + 1][k] - site.geo[east][k], site.geo[south + field.w][k] - site.geo[south][k]];
        let (u, v) = (step(0), step(1));
        let mut sum = [0.; 3];
        // À l'échelle d'un bloc, la projection est une droite, au centième de micron près.
        let [lon, lat] = site.geo[i];
        let [mx, my] = ign::mercator(lon, lat);
        let (kx, ky) = (ign::mercator(1., 0.)[0], ign::mercator(1., 0.)[0] / lat.to_radians().cos());
        for a in 0..25 {
            let (dx, dz) = ((a % 5) as f64 / 5. - 0.4, (a / 5) as f64 / 5. - 0.4);
            let p = photo.at([mx + kx * (dx * u[0] + dz * u[1]), my + ky * (dx * v[0] + dz * v[1])])?;
            (0..3).for_each(|k| sum[k] += palette::linear(p[k]) / 25.);
        }
        Some(sum)
    });
    let hard = |r: Role| matches!(r, Role::Road | Role::Paved | Role::Walk | Role::Track);
    let clear: Vec<bool> = par::map(n, &|i| {
        rgb[i].is_some()
            && top[i] - site.ground[i]
                < if kind[i].0 == Role::Crop {
                    3.5
                } else if rocky[i] {
                    15.
                } else {
                    0.6
                }
            && kind[i].0 != Role::Shade
    });
    let light = |c: Option<[f64; 3]>| c.map_or(0., |c| palette::oklab(c)[0]);

    // Ombres : géométrie du LiDAR, puis la photo tranche au bord, où le calcul est imprécis.
    let lights: Vec<f64> = par::map(n, &|i| light(rgb[i]));
    let samples: Vec<bool> = par::map(n, &|i| clear[i] && hard(kind[i].0));
    report("Couleurs de la photo", "recherche du soleil pour effacer les ombres");
    // Sans rien de haut, il n'y a pas d'ombre à chercher.
    let tall = (0..n).filter(|&i| top[i] - site.ground[i] > 2.5).count() * 100 > n;
    let sun = |samples: &[bool]| field.sun(site.ground, &top, &lights, samples);
    // À la campagne, trop peu de sol dur pour lire les ombres : l'herbe les montre aussi.
    let open = || par::map(n, &|i| clear[i] && !matches!(kind[i].0, Role::Water | Role::Swimming | Role::Built));
    let search = || sun(&samples).or_else(|| sun(&open()));
    let rugged = rocky.iter().filter(|r| **r).count() * 10 > n;
    let found = if tall || rugged { crate::trace::time("sol : soleil", search) } else { None };
    let mut shade = found.unwrap_or_else(|| {
        if tall {
            warnings.push(
                "Ombres de la photo non retrouvées : la teinte du sol peut être plus sombre par endroits.".into(),
            );
        }
        vec![false; n]
    });
    let middle = |shade: &[bool], want: bool, k: usize, r: Role| {
        let mut v: Vec<f64> =
            (0..n).filter(|&i| clear[i] && kind[i].0 == r && shade[i] == want).map(|i| rgb[i].unwrap()[k]).collect();
        (v.len() >= 30).then(|| quantile(&mut v, 0.5))
    };
    if let (Some(lit), Some(dark)) = (middle(&shade, false, 1, Role::Road), middle(&shade, true, 1, Role::Road)) {
        let limit = (lit * dark).sqrt();
        let before = shade.clone();
        for i in 0..n {
            let edge = neighbours(&field, i).any(|j| neighbours(&field, j).any(|k| before[k] != before[i]));
            if let (true, true, Some(c)) = (edge, hard(kind[i].0), rgb[i]) {
                shade[i] = c[1] < limit;
            }
        }
    }
    let mut gains: HashMap<Role, [f64; 3]> = HashMap::new();
    for r in [Role::Road, Role::Paved, Role::Walk, Role::Track, Role::Lawn, Role::Path, Role::Soil] {
        let ratio = |k| Some((middle(&shade, false, k, r)? / middle(&shade, true, k, r)?.max(1e-4)).clamp(1., 8.));
        if let (Some(a), Some(b), Some(c)) = (ratio(0), ratio(1), ratio(2)) {
            gains.insert(r, [a, b, c]);
        }
    }
    let fallback = gains.get(&Role::Road).or(gains.get(&Role::Paved)).copied().unwrap_or([1.; 3]);
    let color: Vec<Lab> = par::map(n, &|i| {
        let gain = if shade[i] { *gains.get(&kind[i].0).unwrap_or(&fallback) } else { [1.; 3] };
        rgb[i].map_or([0.; 3], |c| palette::oklab(std::array::from_fn(|k| (c[k] * gain[k]).min(1.))))
    });

    for (k, parcel) in parcels.iter_mut().enumerate() {
        let cells: Vec<usize> =
            (0..n).filter(|&i| kind[i] == (Role::Crop, Cover::Field(k as u16)) && rgb[i].is_some()).collect();
        parcel.color =
            std::array::from_fn(|c| quantile(&mut cells.iter().map(|&i| color[i][c]).collect::<Vec<_>>(), 0.5));
    }

    // Prairie : un seul dégradé, du vert à la terre. La photo dit où l'herbe est usée ; ailleurs, elle ondule.
    let mut out = Paint { cells: vec![0; n], worn: vec![0.; n], scale, ..Default::default() };
    report("Choix des blocs", "herbe");
    let meadow: Vec<usize> = (0..n).filter(|&i| grassy(kind[i])).collect();
    let mask = |r: &dyn Fn(usize) -> bool| (0..n).map(|i| r(i) as u8 as f64).collect::<Vec<f64>>();
    let channel = |c: usize| color.iter().map(|v| v[c]).collect::<Vec<f64>>();
    let grass = mask(&|i| clear[i] && kind[i].0 == Role::Lawn);
    let (redness, _) = field.blur(&channel(1), &grass, 2.);
    let (detail, _) = field.blur(&channel(0), &grass, 1.);
    let (around, _) = field.blur(&channel(0), &grass, 7.);
    // Une photo d'été jaunit toute l'herbe : seule compte la différence avec le reste de la zone.
    let usual =
        quantile(&mut (0..n).filter(|&i| grass[i] > 0.).map(|i| redness[i]).collect::<Vec<_>>(), 0.5).clamp(-2.5, -0.8);
    let worn: Vec<f64> = (0..n)
        .map(|i| match kind[i].0 {
            Role::Lawn if grass[i] > 0. => (0.1 * (redness[i] - usual)).clamp(-0.1, 0.35),
            Role::Soil => 0.33,
            _ => 0.,
        })
        .collect();
    // Étalé sur plusieurs blocs : la terre naît de l'herbe, sans bord.
    let (worn, _) = field.blur(&worn, &mask(&|i| grassy(kind[i])), 2.5);
    let first = out.blocks.len() as u16;
    out.blocks.extend(catalog.meadow.iter().map(|b| b.state.clone()));
    out.colors.extend(catalog.meadow.iter().map(|b| b.color));
    for &i in &meadow {
        let (x, z) = ((i % field.w) as f64, (i / field.w) as f64);
        let wave = 0.5 * noise(x / 13., z / 13., 5) + 0.35 * noise(x / 6., z / 6., 6) + 0.15 * noise(x / 3., z / 3., 7);
        let light = if grass[i] > 0. { (0.012 * (detail[i] - around[i])).clamp(-0.08, 0.08) } else { 0. };
        let bank = neighbours(&field, i).any(|j| kind[j].0 == Role::Water) as u8 as f64;
        let v = 0.2 + 0.9 * (wave - 0.5) + worn[i] + light + 0.12 * bank;
        // Le mélange ne se fait qu'entre blocs voisins du dégradé.
        let mix = 0.55 * noise(x / 1.8, z / 1.8, 3) + 0.45 * hash(x as i64, z as i64, 4);
        let last = catalog.meadow.len() - 1;
        let step = (v * last as f64 + 1.3 * (mix - 0.5) + 0.5).clamp(0., last as f64) as u16;
        out.worn[i] = step as f64 / last as f64;
        out.cells[i] = first + step;
    }

    let mut kinds: Vec<Kind> = kind.clone();
    kinds.retain(|k| !grassy(*k) && ![ROCK, SNOW, BEACH].contains(k) && k.0 != Role::Water);
    kinds.sort();
    kinds.dedup();
    let total = kinds.len();
    let started = AtomicUsize::new(0);
    // Chaque revêtement ne lit que les données communes : on les traite en même temps, sauf si la zone est
    // si grande que la mémoire ne suivrait pas.
    let lanes = ((1 << 23) / n.max(1)).max(1);
    let painting = std::time::Instant::now();
    let painted = par::each_on(lanes, total, &|step| {
        let k = kinds[step];
        let done = started.fetch_add(1, Ordering::Relaxed);
        report("Choix des blocs", &format!("{} ({} sur {total})", label(k), done + 1));
        let cells: Vec<usize> = (0..n).filter(|&i| kind[i] == k).collect();
        let (role, cover) = k;
        let mut blocks: Vec<&Block> = catalog.blocks.iter().collect();

        // Les objets posés là le jour de la photo (voitures, passants, parasols) jurent avec leur entourage.
        const WIDEST: f64 = 9.;
        let window = Window::new(&field, &cells, WIDEST);
        let mut weight: Vec<f64> = vec![0.; window.size()];
        let mut lab: [Vec<f64>; 3] = std::array::from_fn(|_| vec![0.; window.size()]);
        for &i in cells.iter().filter(|i| clear[**i]) {
            weight[window.at(i)] = 1.;
            (0..3).for_each(|c| lab[c][window.at(i)] = color[i][c]);
        }
        for tolerance in [14., 9.] {
            let ([local, a, b], _) = window.part.blurs(lab.each_ref().map(Vec::as_slice), &weight, 6.);
            for &i in &cells {
                let k = window.at(i);
                let hue = (color[i][1] - a[k]).hypot(color[i][2] - b[k]);
                if (color[i][0] - local[k]).abs() > tolerance || hue > 0.45 * tolerance {
                    weight[k] = 0.;
                }
            }
        }
        let seen: Vec<usize> = cells.iter().copied().filter(|&i| weight[window.at(i)] > 0.).collect();
        let mut center: Lab = if seen.len() >= 30 {
            std::array::from_fn(|c| quantile(&mut seen.iter().map(|&i| color[i][c]).collect::<Vec<_>>(), 0.5))
        } else {
            match role {
                Role::Swimming => palette::from_srgb([158, 196, 204]),
                Role::Walk | Role::Track => palette::from_srgb([150, 148, 143]),
                Role::Path | Role::Crop => palette::from_srgb([140, 120, 92]),
                _ => palette::from_srgb([120, 120, 118]),
            }
        };
        // Un sentier noir est à l'ombre d'une montagne.
        if role == Role::Path {
            center[0] = center[0].max(48.);
        }
        // La photo montre la culture, pas la terre qui la porte : seule une vraie teinte de terre ou de paille compte.
        if role == Role::Crop {
            let earthy = center[2] > 2.5 && center[1] > -0.5;
            center = if earthy {
                [center[0].min(74.), center[1].clamp(0.5, 2.), center[2].max(5.5)]
            } else {
                [center[0].clamp(46., 54.), 1.9, 6.]
            };
            // Une terre n'a ni joints ni planches : on élargit la teinte plutôt que d'accepter un dessin.
            for tolerance in [1.8, 2.6, 3.6] {
                let earth = |b: &&Block| {
                    let hue = (b.color[1] - center[1]).hypot(b.color[2] - center[2]);
                    hue < tolerance && (b.color[0] - center[0]).abs() < 8. && b.motif < 3.5
                };
                let mut earths: Vec<&Block> = blocks.iter().copied().filter(earth).collect();
                let apart = |a: Lab, b: Lab| (a[0] - b[0]).hypot(2.5 * (a[1] - b[1]).hypot(a[2] - b[2]));
                earths.sort_by(|a, b| apart(a.color, center).total_cmp(&apart(b.color, center)));
                // Une seule terre par champ : rien qui tranche avec la meilleure.
                if let Some(best) = earths.first().map(|b| b.color) {
                    earths.retain(|b| apart(b.color, best) < 7.);
                    blocks = earths;
                    break;
                }
            }
        }
        // Vu d'avion, le voile de l'air éclaircit le bitume et lui donne une pointe de couleur qu'il n'a pas.
        // Une piste vraiment colorée (cyclable, bus) dépasse largement ce voile et garde sa teinte.
        let mut veil = 0.;
        // Trottoirs et places subissent le même voile, d'autant moins qu'ils sont clairs.
        if matches!(role, Role::Walk | Role::Paved | Role::Track) && center[1].hypot(center[2]) < 3. {
            veil = 5. * ((85. - center[0]) / 20.).clamp(0., 1.);
            center = [center[0], 0.5 * center[1], 0.5 * center[2]];
            // Un pavé verdâtre se voit de loin ; un peu plus chaud passe inaperçu.
            let grey = |b: &&Block| {
                center[1] - b.color[1] < 0.5 && (b.color[1] - center[1]).hypot(b.color[2] - center[2]) < 1.6
            };
            let greys: Vec<&Block> = blocks.iter().copied().filter(grey).collect();
            if greys.len() >= 5 {
                blocks = greys;
            }
        }
        if role == Role::Road && cover == Cover::Asphalt && center[1].hypot(center[2]) < 4. {
            veil = 5.;
            center = [center[0], 0.2 * center[1], 0.2 * center[2] - 0.2];
            // À cette clarté, l'œil voit la moindre pointe de vert ou de brun.
            let grey = |b: &&Block| (b.color[1] - center[1]).hypot(b.color[2] - center[2]) < 1.;
            let greys: Vec<&Block> = blocks.iter().copied().filter(grey).collect();
            if greys.len() >= 5 {
                blocks = greys;
            }
        }
        // Fond doux, plus le détail de la photo là où elle est lisible.
        let (base, support) = window.part.blur(&lab[0], &weight, WIDEST);
        let (detail, _) = window.part.blur(&lab[0], &weight, 0.8);
        let (base, detail) = (|i: usize| base[window.at(i)], |i: usize| detail[window.at(i)]);
        let trust = |i: usize| (support[window.at(i)] / 90.).min(1.);
        let floor = |i: usize| if trust(i) > 0. { center[0] + (base(i) - center[0]) * trust(i) } else { center[0] };
        let mut gaps: Vec<f64> = seen.iter().map(|&i| (detail(i) - base(i)).abs()).collect();
        let rough = quantile(&mut gaps, 0.6).clamp(0.8, 3.);

        // Profil en travers observé, complété par l'usage : plus clair au centre, plus sombre au bord.
        const HABIT: [f64; 3] = [1.2, 0.2, -1.8];
        let band = |i: usize| ((along[i].t.abs() * 3.) as usize).min(2);
        let profile: [f64; 3] = std::array::from_fn(|b| {
            let mut v: Vec<f64> = seen.iter().filter(|&&i| band(i) == b).map(|&i| detail(i) - base(i)).collect();
            let sure = v.len() as f64 / (v.len() as f64 + 60.);
            quantile(&mut v, 0.5) * sure + HABIT[b] * (1. - 0.5 * sure)
        });

        let mut lightness = vec![0.; n];
        for &i in &cells {
            let (x, z) = ((i % field.w) as f64, (i / field.w) as f64);
            let a = along[i];
            // Traces étirées dans le sens de la voie, plaques sans direction ailleurs.
            let made = match (role, cover) {
                (Role::Road, Cover::Sett) => noise(a.s / 4., a.t * a.half / 2.5, 1) + noise(x / 2., z / 2., 2) - 1.,
                (Role::Road | Role::Path | Role::Track, _) => {
                    noise(a.s / 11., a.t * a.half / 1.2, 1) + noise(x / 4., z / 4., 2) - 1.
                }
                _ => noise(x / 6., z / 6., 1) + noise(x / 2.5, z / 2.5, 2) - 1.,
            };
            let visible = weight[window.at(i)] > 0. && !detail(i).is_nan() && role != Role::Crop;
            lightness[i] = if role == Role::Crop { center[0] } else { floor(i) }
                + if visible { detail(i) - base(i) + 0.5 * rough * made } else { 1.8 * rough * made };
            if role == Role::Road {
                lightness[i] += profile[band(i)] * if visible { 0.5 } else { 1. };
            }
        }

        if role == Role::Swimming {
            for &i in &cells {
                let (x, z) = ((i % field.w) as f64, (i / field.w) as f64);
                lightness[i] = center[0] + noise(x / 7., z / 7., 1) + noise(x / 2.5, z / 2.5, 2) - 1.;
            }
        }

        cells.iter().for_each(|&i| lightness[i] -= veil);
        let mut spreads: Vec<f64> = cells.iter().map(|&i| lightness[i]).collect();
        let (low, high) = (quantile(&mut spreads, 0.06), quantile(&mut spreads, 0.94));
        let spread = (high - low).clamp(4., if role == Role::Crop { 7. } else { 18. });
        let grain = match cover {
            Cover::Sett => Some(7.),
            Cover::Slab => Some(2.5),
            _ => None,
        };
        let target = [(low + high) / 2., center[1], center[2]];
        let count = ((spread / 1.8) as usize).clamp(3, 8);
        let ramp = palette::ramp(&blocks, target, spread, count, grain);

        let mut chosen = Vec::with_capacity(cells.len());
        for &i in &cells {
            let (x, z) = ((i % field.w) as f64, (i / field.w) as f64);
            let light = lightness[i];
            // Entre deux blocs voisins de la palette, un bruit groupé décide : des plaques, pas des confettis.
            let below = ramp.iter().position(|b| b.color[0] <= light).unwrap_or(ramp.len() - 1);
            let above = below.saturating_sub(1);
            let gap = ramp[above].color[0] - ramp[below].color[0];
            let part = if gap > 1e-6 { ((light - ramp[below].color[0]) / gap).clamp(0., 1.) } else { 0. };
            let a = along[i];
            let mix = if role == Role::Road { noise(a.s / 3.5, a.t * a.half, 3) } else { noise(x / 2.2, z / 2.2, 3) };
            let chance = 0.7 * mix + 0.3 * hash(x as i64, z as i64, 4);
            chosen.push((i, if part > chance { above } else { below } as u16));
        }
        let ramp: Vec<(String, Lab)> = ramp.iter().map(|b| (b.state.clone(), b.color)).collect();
        (ramp, chosen)
    });
    crate::trace::record("sol : revêtements", painting.elapsed().as_secs_f64(), 0, true);
    for (ramp, chosen) in painted {
        let first = out.blocks.len() as u16;
        for (state, color) in ramp {
            out.blocks.push(state);
            out.colors.push(color);
        }
        chosen.into_iter().for_each(|(i, block)| out.cells[i] = first + block);
    }
    // Roche et neige : un dégradé par matière, le même sur le dessus et sur les flancs.
    out.faces = vec![None; n];
    let mut layers: HashMap<u8, u16> = HashMap::new();
    for (ice, of) in [(false, ROCK), (true, SNOW)] {
        let cells: Vec<usize> = (0..n).filter(|&i| kind[i] == of).collect();
        let flank = |i: usize| natural[i] && (kind[i] == SNOW) == ice && level[i] - sides.low[i] >= 2 && !sides.wall[i];
        if cells.is_empty() && !(0..n).any(flank) {
            continue;
        }
        report("Choix des blocs", label(of));
        // Au bord d'un arbre ou d'une ombre, la teinte vient des voisines.
        // Sans la correction des ombres, trop grossière sur une paroi : on écarte plutôt ce qui est sombre.
        let shown: Vec<Lab> = rgb.iter().map(|c| c.map_or([0.; 3], palette::oklab)).collect();
        let shades: Vec<f64> = shown.iter().map(|c| c[0]).collect();
        let mut all: Vec<f64> = cells.iter().filter(|&&i| clear[i]).map(|&i| shades[i]).collect();
        let sunny = quantile(&mut all, 0.9);
        // Une falaise est souvent dans sa propre ombre, qui ne dit rien de sa pierre.
        let seen = mask(&|i| {
            // Le varech et la roche mouillée, eux, sont vraiment sombres.
            let flat = site.slope[i] < 0.6 && !shade[i];
            clear[i] && kind[i] == of && (flat || shades[i] > sunny - 20.)
        });
        let (near, _) = field.blur(&shades, &seen, 1.);
        let (wide, support) = field.blur(&shades, &seen, 12.);
        let mut lit: Vec<f64> =
            cells.iter().filter(|&&i| clear[i] && shades[i] > sunny - 20.).map(|&i| shades[i]).collect();
        let mut center: Lab = std::array::from_fn(|k| {
            quantile(&mut cells.iter().filter(|&&i| seen[i] > 0.).map(|&i| shown[i][k]).collect::<Vec<_>>(), 0.5)
        });
        // Tout le versant est à l'ombre : une pierre grise ordinaire.
        center[0] = quantile(&mut lit, 0.5);
        // Le voile de l'air ternit une roche colorée ; un gris, lui, reste gris.
        if center[1].hypot(center[2]) > 1.5 {
            (center[1], center[2]) = (1.5 * center[1], 1.5 * center[2]);
        }
        if sunny < 45. {
            center = palette::from_srgb(MASONRY);
        }
        let mut lights: Vec<f64> = cells.iter().filter(|&&i| seen[i] > 0.).map(|&i| near[i]).collect();
        let (low, high) = (quantile(&mut lights, 0.08), quantile(&mut lights, 0.92));
        let spread = (high - low).max(6.);
        let blocks = if ice {
            // La glace vive se voit dans les crevasses ; la neige, elle, est toujours blanche.
            wild::ices(&catalog.blocks, [90., -1.2, -2.5], 16.)
        } else {
            // Photo brûlée par la neige ou noyée dans l'ombre : la roche garde une clarté plausible.
            let snowy = kind.contains(&SNOW);
            center[0] = center[0].clamp(48., if snowy { 70. } else { 83. });
            wild::stones(&catalog.blocks, center, spread)
        };
        if blocks.is_empty() {
            return Err("aucun bloc utilisable pour la roche".into());
        }
        let first = out.blocks.len() as u16;
        out.blocks.extend(blocks.iter().map(|b| b.state.clone()));
        out.colors.extend(blocks.iter().map(|b| b.color));
        out.cliffs[ice as usize] = (0..blocks.len()).map(|k| first + k as u16).collect();
        // D'un flanc, la photo ne voit que l'arête : sa clarté est celle des alentours.
        let (around, _) = field.blur(&shades, &seen, 4.);
        let light = |i: usize, flank: bool| {
            let here = if seen[i] > 0. {
                if flank { around[i] } else { near[i] }
            } else if support[i] > 1. {
                wide[i]
            } else {
                (low + high) / 2.
            };
            (255. * (0.15 + 0.7 * (here - low) / spread).clamp(0.1, 0.9)) as u8
        };
        for i in (0..n).filter(|&i| flank(i)) {
            out.faces[i] = Some(Face { ice, light: light(i, true).max(105) });
        }
        for i in cells {
            let [x, z] = site.place(&field, i);
            let v = wild::grain([x, level[i], z], light(i, false));
            // La neige est presque unie : seul ce que montre la photo la teinte.
            let v = if ice { 0.75 * light(i, false) as f64 / 255. + 0.25 * v + 0.15 } else { v };
            out.cells[i] = first + wild::shade(blocks.len(), v) as u16;
        }
    }
    let sandy: Vec<usize> = (0..n).filter(|&i| kind[i] == BEACH).collect();
    let wet = (0..n).any(|i| salt[i]);
    let mut sand = None;
    if !sandy.is_empty() || wet {
        report("Choix des blocs", label(BEACH));
        let shown: Vec<Lab> = rgb.iter().map(|c| c.map_or([0.; 3], palette::oklab)).collect();
        let seen = mask(&|i| clear[i] && kind[i] == BEACH && !shade[i]);
        // Baigneurs et parasols s'effacent dans une moyenne large ; le sable humide, lui, forme de vraies bandes.
        let (near, support) = field.blur(&shown.iter().map(|c| c[0]).collect::<Vec<_>>(), &seen, 4.);
        let photo: Lab = std::array::from_fn(|k| {
            quantile(&mut sandy.iter().filter(|&&i| seen[i] > 0.).map(|&i| shown[i][k]).collect::<Vec<_>>(), 0.5)
        });
        let photo = if photo[0] > 0. { photo } else { palette::from_srgb([214, 200, 168]) };
        let shore = wild::shore(&catalog.blocks, photo).ok_or("aucun bloc utilisable pour les plages")?;
        let first = out.blocks.len() as u16;
        out.blocks.extend(shore.blocks.iter().map(|b| b.state.clone()));
        out.colors.extend(shore.blocks.iter().map(|b| b.color));
        for i in 0..n {
            let (x, z) = ((i % field.w) as f64, (i / field.w) as f64);
            let wave = 0.65 * noise(x / 11., z / 11., 81) + 0.35 * noise(x / 4., z / 4., 82) - 0.5;
            let blend = if shore.pebbles { 0.35 } else { 0.92 };
            let chance = blend * noise(x / 2.4, z / 2.4, 83) + (1. - blend) * hash(x as i64, z as i64, 84);
            if kind[i] != BEACH {
                continue;
            }
            let light = {
                let seen = if support[i] > 1. { (near[i] - photo[0]).clamp(-10., 5.) } else { 0. };
                // La dernière vague mouille le bas de la plage.
                let above = relief.height[i] - tide + 0.8 * wave;
                let wet = if coast[i] { ((1.1 - above) / 0.8).clamp(0., 1.) } else { 0. };
                (shore.color[0] + 0.8 * seen + 4. * wave - 9. * wet).max(shore.wet)
            };
            out.cells[i] = first + shore.pick(light, chance) as u16;
        }
        // Aucun bloc ne fonce un sable blanc sans virer au rose : sous l'eau, il prend la teinte d'un sable ordinaire.
        if !shore.pebbles && shore.color[2] < 7. {
            let tan = wild::shore(&catalog.blocks, palette::from_srgb([214, 200, 168]));
            let first = out.blocks.len() as u16;
            sand = tan.map(|s| (s, first));
            for b in sand.iter().flat_map(|s| &s.0.blocks) {
                out.blocks.push(b.state.clone());
                out.colors.push(b.color);
            }
        } else {
            sand = Some((shore, first));
        }
    }
    // Fond de l'eau : sable, vase, cailloux, roche ou herbier.
    if kind.iter().any(|k| k.0 == Role::Water) {
        report("Choix des blocs", "fond de l'eau");
        let [lon, lat] = site.geo[n / 2];
        let floor = seabed::Floor {
            field: &field,
            pools: &water.cells,
            salt: &salt,
            bed: seabed.as_ref(),
            photo: &tint,
            rocky: &rocky,
            warm: lat < 44. && lon > 2.5,
            sand: sand.as_ref().map_or(80., |s| s.0.color[0]),
        };
        let floor = floor.sort();
        let mut ramps: HashMap<seabed::Matter, (wild::Shore, u16)> = HashMap::new();
        for i in 0..n {
            let Some((matter, light)) = floor[i] else { continue };
            let (x, z) = ((i % field.w) as f64, (i / field.w) as f64);
            let chance = 0.85 * noise(x / 2.4, z / 2.4, 83) + 0.15 * hash(x as i64, z as i64, 84);
            let (ramp, first) = match (matter, &sand) {
                (seabed::Matter::Sand, Some(s)) => s,
                _ => &*ramps.entry(matter).or_insert_with(|| {
                    let blocks = matter.blocks(&catalog.blocks);
                    let first = out.blocks.len() as u16;
                    out.blocks.extend(blocks.iter().map(|b| b.state.clone()));
                    out.colors.extend(blocks.iter().map(|b| b.color));
                    (wild::Shore { color: [0.; 3], blocks, pebbles: false, wet: 0. }, first)
                }),
            };
            if ramp.blocks.is_empty() {
                return Err("aucun bloc utilisable pour le fond de l'eau".into());
            }
            out.cells[i] = first + ramp.pick(light, chance) as u16;
        }
        out.weeds = seabed::sprout(&floor, &water.cells, field.w);
    }
    // Bordures : l'escalier dont la couleur se rapproche le plus du bloc remplacé.
    let closest = |color: Lab| {
        let gap = |b: &Block| {
            (b.color[0] - color[0]).powi(2) + (2.5 * (b.color[1] - color[1]).hypot(b.color[2] - color[2])).powi(2)
        };
        catalog.stairs.iter().min_by(|a, b| gap(a).total_cmp(&gap(b)))
    };
    let white = catalog.stairs.iter().find(|b| b.state == "minecraft:diorite_stairs");
    let masks: Vec<Option<u8>> = marks.iter().map(|m| m.map(|(Mark::Kerb(high) | Mark::White(high))| high)).collect();
    let stairs = street::settle(&field, &masks, &level);
    let mut added: HashMap<String, u16> = HashMap::new();
    for i in 0..n {
        let block = match marks[i] {
            Some(Mark::Kerb(_)) => closest(out.colors[out.cells[i] as usize]),
            Some(Mark::White(_)) => white,
            None => continue,
        };
        let Some(block) = block else { continue };
        let state = stairs[i].map_or("minecraft:diorite".into(), |s| street::state(&block.state, s));
        out.cells[i] = *added.entry(state).or_insert_with_key(|state| {
            out.blocks.push(state.clone());
            out.colors.push(block.color);
            out.blocks.len() as u16 - 1
        });
    }
    // Une seule sorte de dalle par marche, dans la teinte moyenne du sol qu'elle recouvre.
    out.slab = vec![None; n];
    for line in &steps {
        let mean: Lab = std::array::from_fn(|k| {
            line.iter().map(|&i| out.colors[out.cells[i] as usize][k]).sum::<f64>() / line.len() as f64
        });
        let gap = |b: &Block| {
            (b.color[0] - mean[0]).powi(2) + (2.5 * (b.color[1] - mean[1]).hypot(b.color[2] - mean[2])).powi(2)
        };
        let Some(slab) = catalog.slabs.iter().min_by(|a, b| gap(a).total_cmp(&gap(b))) else { break };
        let state = format!("{}[type=bottom,waterlogged=false]", slab.state);
        let index = *added.entry(state).or_insert_with_key(|state| {
            out.blocks.push(state.clone());
            out.colors.push(slab.color);
            out.blocks.len() as u16 - 1
        });
        line.iter().for_each(|&i| out.slab[i] = Some(index));
    }
    for i in 0..n {
        if layer[i] == 0 || out.slab[i].is_some() {
            continue;
        }
        if kind[i] == SNOW {
            out.slab[i] = Some(*layers.entry(layer[i]).or_insert_with(|| {
                out.blocks.push(format!("minecraft:snow[layers={}]", layer[i]));
                out.colors.push([97., 0., -0.5]);
                out.blocks.len() as u16 - 1
            }));
            continue;
        }
        let own = out.colors[out.cells[i] as usize];
        let gap = |b: &Block| (b.color[0] - own[0]).hypot(2.5 * (b.color[1] - own[1]).hypot(b.color[2] - own[2]));
        // Sous l'eau, un motif ne se voit guère.
        let (motif, most) = if water.cells[i].is_some() { (8., 10.) } else { (6., 12.) };
        let smooth = catalog.slabs.iter().filter(|b| b.motif < motif && gap(b) < most);
        // Sans dalle de la même teinte, mieux vaut une vraie marche.
        let Some(slab) = smooth.min_by(|a, b| gap(a).total_cmp(&gap(b))) else { continue };
        let state = format!("{}[type=bottom,waterlogged={}]", slab.state, water.cells[i].is_some());
        out.slab[i] = Some(*added.entry(state).or_insert_with_key(|state| {
            out.blocks.push(state.clone());
            out.colors.push(slab.color);
            out.blocks.len() as u16 - 1
        }));
    }
    // Murs de soutènement : la photo ne voit pas leur face, on prend une pierre calcaire patinée.
    let stones = palette::shades(&catalog.blocks, palette::from_srgb(MASONRY), 4., 4);
    if stones.is_empty() {
        return Err("aucun bloc utilisable pour les murs".into());
    }
    out.masonry = (0..stones.len()).map(|k| (out.blocks.len() + k) as u16).collect();
    out.blocks.extend(stones.iter().map(|b| b.state.clone()));
    out.colors.extend(stones.iter().map(|b| b.color));
    (out.low, out.wall, out.rail) = (sides.low, sides.wall, sides.rail);
    out.level = level;
    out.street = kind.iter().map(|k| matches!(k.0, Role::Road | Role::Walk | Role::Path)).collect();
    out.shops = shops;
    // Une place ou une rue piétonne est pavée sans être une chaussée : elle touche une rue, une cour fermée non.
    let mut reached: Vec<usize> = (0..n).filter(|&i| out.street[i]).collect();
    for _ in 0..60 {
        let mut next = Vec::new();
        for &i in &reached {
            for j in neighbours(&field, i) {
                if !out.street[j] && kind[j].0 == Role::Paved && !site.built[j] {
                    out.street[j] = true;
                    next.push(j);
                }
            }
        }
        reached = next;
    }
    out.soft = kind
        .iter()
        .map(|k| matches!(k.0, Role::Lawn | Role::Shade | Role::Soil) && ![ROCK, SNOW, BEACH].contains(k))
        .collect();
    // Ce qui pousse là : la ville tond ses pelouses, la campagne non.
    let town = mask(&|i| matches!(kind[i].0, Role::Built | Role::Road | Role::Paved | Role::Walk));
    let every = vec![1.; n];
    let (town, _) = field.blur(&town, &every, 25.);
    let (shade, _) = field.blur(&mask(&|i| kind[i].0 == Role::Shade), &every, 6.);
    out.growth = (0..n)
        .map(|i| match kind[i] {
            _ if out.wall[i] || out.rail[i] || out.slab[i].is_some() || marks[i].is_some() => Growth::None,
            (Role::Crop, Cover::Field(k)) => Growth::Crop(k),
            (Role::Shade, _) if shade[i] > 0.7 && town[i] < 0.1 => Growth::Forest,
            (Role::Shade, _) => Growth::Grove,
            (Role::Lawn | Role::Soil, Cover::Unknown) => match nature[i] {
                FELLED | BRUSH => Growth::Scrub,
                _ if pasture[i] || town[i] < 0.06 => Growth::Meadow,
                _ => Growth::Lawn,
            },
            _ => Growth::None,
        })
        .collect();
    out.parcels = parcels;
    out.trees = trees.unwrap_or_default();
    out.water = water;
    out.photo = Some(photo);
    out.warnings = warnings;
    Ok(out)
}

pub fn neighbours(field: &Field, i: usize) -> impl Iterator<Item = usize> + use<> {
    let (w, l, x, z) = (field.w, field.l, i % field.w, i / field.w);
    [(x > 0).then(|| i - 1), (x + 1 < w).then(|| i + 1), (z > 0).then(|| i - w), (z + 1 < l).then(|| i + w)]
        .into_iter()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Les fonctions de bruit sont déterministes et restent dans [0, 1[ : elles
    /// alimentent le choix des blocs, donc leur stabilité protège le rendu.
    #[test]
    fn bruit_deterministe_et_borne() {
        assert_eq!(noise(1.5, 2.25, 7), noise(1.5, 2.25, 7));
        assert_eq!(hash(12, 34, 5), hash(12, 34, 5));
        for _ in 0..200 {
            let n = noise(3.1, 9.7, 11);
            let h = hash(7, 8, 11);
            assert!(n >= 0.0 && n <= 1.0, "bruit hors borne : {n}");
            assert!(h >= 0.0 && h <= 1.0, "hash hors borne : {h}");
        }
    }

    #[test]
    fn case_la_plus_proche_comme_round() {
        let old = |v: f64, end: usize| {
            let r = v.round();
            (r >= 0. && (r as usize) < end).then_some(r as usize)
        };
        let edges = [-0.5, -0.499_999_999_999_999_94, 0.499_999_999_999_999_94, 0.5, 1.5, 98.5, 99.499_999, 99.5, 1e6];
        let any = (0..200_000).map(|i| hash(i, 1, 2) * 140. - 20.).chain((-40..240).map(|i| i as f64 / 2.));
        for v in edges.into_iter().chain(any) {
            assert_eq!(nearest_cell(v, 100), old(v, 100), "{v}");
        }
    }

    /// Le rectangle d'un revêtement donne les mêmes flous que la zone entière, au bit près.
    #[test]
    fn un_flou_limite_au_rectangle_est_identique() {
        let field = Field { w: 150, l: 130 };
        let value: Vec<f64> = (0..field.w * field.l).map(|i| 100. * hash(i as i64, 0, 1)).collect();
        for (x, z, side) in [(0, 0, 20), (60, 50, 33), (110, 95, 35), (75, 0, 1)] {
            let inside = |i: &usize| (x..x + side).contains(&(i % field.w)) && (z..z + side).contains(&(i / field.w));
            let cells: Vec<usize> = (0..value.len()).filter(inside).filter(|&i| hash(i as i64, 1, 1) < 0.6).collect();
            let cells = if cells.is_empty() { vec![z * field.w + x] } else { cells };
            for sigma in [0.8, 6., 9.] {
                let window = Window::new(&field, &cells, sigma);
                let (mut whole, mut part, mut v) =
                    (vec![0.; value.len()], vec![0.; window.size()], vec![0.; window.size()]);
                for &i in &cells {
                    (whole[i], part[window.at(i)], v[window.at(i)]) = (1., 1., value[i]);
                }
                let (a, b) = (field.blur(&value, &whole, sigma), window.part.blur(&v, &part, sigma));
                for &i in &cells {
                    assert_eq!(a.0[i].to_bits(), b.0[window.at(i)].to_bits());
                    assert_eq!(a.1[i].to_bits(), b.1[window.at(i)].to_bits());
                }
            }
        }
    }

    #[test]
    fn quantile_mediane() {
        let mut v = vec![3., 1., 2., 5., 4.];
        assert_eq!(quantile(&mut v, 0.5), 3.);
        let mut v = vec![10., 20., 30.];
        assert_eq!(quantile(&mut v, 0.), 10.);
        assert_eq!(quantile(&mut v, 1.), 30.);
    }
}
