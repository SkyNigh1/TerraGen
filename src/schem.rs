//! Export au format Sponge v2 (`.schem`), lu par WorldEdit et FAWE.

use crate::build::{Column, Scene};
use crate::wild;
use crate::{Result, par};
use std::collections::HashMap;
use std::io::Write;

/// Version de données de Minecraft 1.21.4, quand aucun jar ne donne la version des blocs.
const DATA_VERSION: i32 = 4189;
const COLORS: [&str; 16] = [
    "red",
    "light_blue",
    "yellow",
    "purple",
    "lime",
    "orange",
    "blue",
    "pink",
    "green",
    "magenta",
    "cyan",
    "white",
    "brown",
    "light_gray",
    "black",
    "gray",
];
/// Couleur moyenne de chaque laine, pour les repères de la carte.
pub const RGB: [[u8; 3]; 16] = [
    [161, 39, 35],
    [58, 175, 217],
    [249, 198, 40],
    [122, 42, 173],
    [112, 185, 26],
    [241, 118, 20],
    [53, 57, 157],
    [238, 141, 172],
    [85, 110, 28],
    [190, 69, 180],
    [21, 138, 145],
    [234, 236, 237],
    [114, 72, 41],
    [142, 142, 135],
    [21, 21, 26],
    [63, 68, 72],
];
const BLOCKS: [&str; 4] = ["air", "stone", "dirt", "water[level=0]"];
const AIR: u16 = 0;
const STONE: u16 = 1;
const DIRT: u16 = 2;
const WATER: u16 = 3;

/// `joints` : nord, est, sud, ouest.
fn rail_state(joints: u8) -> String {
    let on = |k: u8| joints >> k & 1 == 1;
    let (north, east, south, west) = (on(0), on(1), on(2), on(3));
    format!("minecraft:iron_bars[east={east},north={north},south={south},waterlogged=false,west={west}]")
}

struct Nbt<W: Write>(W);

impl<W: Write> Nbt<W> {
    fn tag(&mut self, kind: u8, name: &str) -> Result<()> {
        self.0.write_all(&[kind])?;
        self.0.write_all(&(name.len() as u16).to_be_bytes())?;
        Ok(self.0.write_all(name.as_bytes())?)
    }
    fn int(&mut self, name: &str, v: i32) -> Result<()> {
        self.tag(3, name)?;
        Ok(self.0.write_all(&v.to_be_bytes())?)
    }
    fn short(&mut self, name: &str, v: usize) -> Result<()> {
        self.tag(2, name)?;
        Ok(self.0.write_all(&u16::try_from(v)?.to_be_bytes())?)
    }
    fn end(&mut self) -> Result<()> {
        Ok(self.0.write_all(&[0])?)
    }
}

/// Nuance d'un mur à la hauteur `y` : sombre en haut et en bas, de plus en plus claire vers le milieu.
fn tone(y: i32, bottom: i32, top: i32, count: usize) -> usize {
    ((top - y).min(y - bottom).max(0) as usize).min(count - 1)
}

/// `version` : version de données du jeu dont vient la palette.
pub fn write(scene: &Scene, version: Option<i32>, out: impl Write) -> Result<()> {
    crate::gzip::pack(&encode(scene, version)?, out)
}

/// Le fichier avant compression.
pub fn encode(scene: &Scene, version: Option<i32>) -> Result<Vec<u8>> {
    let (y0, y1) = scene.y_range();
    let height = (y1 - y0 + 1) as usize;
    let world = World::new(scene, y0);

    // Seuls les blocs présents entrent dans la palette, les plus fréquents d'abord : au-delà de 127, un indice
    // prend deux octets.
    let counts = par::each(height, &|k| {
        let mut count = vec![0u64; world.states.len()];
        world.layer(y0 + k as i32).into_iter().for_each(|b| count[b as usize] += 1);
        count
    });
    let total = |b: usize| counts.iter().map(|c| c[b]).sum::<u64>();
    let mut used: Vec<(u64, usize)> = (0..world.states.len()).map(|b| (total(b), b)).filter(|u| u.0 > 0).collect();
    used.sort_by_key(|&(n, b)| (std::cmp::Reverse(n), b));
    // À longueur égale, l'ordre alphabétique : des noms voisins se compressent mieux.
    let short = used.len().min(128);
    let (common, rare) = used.split_at_mut(short);
    for part in [common, rare] {
        part.sort_by_key(|u| &world.states[u.1]);
    }
    let mut rank = vec![0u16; world.states.len()];
    used.iter().enumerate().for_each(|(k, &(_, b))| rank[b] = k as u16);

    let size: u64 = used.iter().enumerate().map(|(k, u)| if k > 127 { 2 * u.0 } else { u.0 }).sum();
    let size = i32::try_from(size).map_err(|_| "zone trop grande et trop haute pour un seul .schem")?;
    let mut n = Nbt(Vec::with_capacity(size as usize + (1 << 16)));
    n.tag(10, "Schematic")?;
    n.int("Version", 2)?;
    n.int("DataVersion", version.unwrap_or(DATA_VERSION))?;
    n.short("Width", scene.width)?;
    n.short("Height", height)?;
    n.short("Length", scene.length)?;
    n.tag(11, "Offset")?;
    n.0.write_all(&3i32.to_be_bytes())?;
    for v in [scene.x0, y0, scene.z0] {
        n.0.write_all(&v.to_be_bytes())?;
    }
    // Origine = coin minimum, pour que `//paste -o` tombe aux coordonnées BTE.
    n.tag(10, "Metadata")?;
    for axis in ["WEOffsetX", "WEOffsetY", "WEOffsetZ"] {
        n.int(axis, 0)?;
    }
    n.end()?;
    n.int("PaletteMax", used.len() as i32)?;
    n.tag(10, "Palette")?;
    for (k, &(_, b)) in used.iter().enumerate() {
        n.int(&world.states[b], k as i32)?;
    }
    n.end()?;

    n.tag(7, "BlockData")?;
    n.0.write_all(&size.to_be_bytes())?;
    // Quelques couches à la fois : le fichier n'existe pas deux fois en mémoire.
    for first in (0..height).step_by(BATCH) {
        let layers = par::each(BATCH.min(height - first), &|k| {
            // Chaque bloc est un entier de longueur variable : sept bits par octet.
            let mut data = Vec::with_capacity(scene.columns.len());
            for block in world.layer(y0 + (first + k) as i32) {
                match rank[block as usize] {
                    b if b > 127 => data.extend([b as u8 | 128, (b >> 7) as u8]),
                    b => data.push(b as u8),
                }
            }
            data
        });
        layers.iter().for_each(|l| n.0.extend_from_slice(l));
    }
    n.tag(9, "BlockEntities")?;
    n.0.write_all(&[10, 0, 0, 0, 0])?;
    n.end()?;
    Ok(n.0)
}

/// Fichier minimal, sans compression ni position : le modèle réduit de l'aperçu.
pub fn plain([width, height, length]: [usize; 3], palette: &[String], blocks: &[u16]) -> Result<Vec<u8>> {
    let size = blocks.iter().map(|&b| if b > 127 { 2 } else { 1 }).sum::<usize>();
    let mut n = Nbt(Vec::with_capacity(size + (1 << 16)));
    n.tag(10, "Schematic")?;
    n.int("Version", 2)?;
    n.short("Width", width)?;
    n.short("Height", height)?;
    n.short("Length", length)?;
    n.tag(10, "Palette")?;
    for (k, state) in palette.iter().enumerate() {
        n.int(state, k as i32)?;
    }
    n.end()?;
    n.tag(7, "BlockData")?;
    n.0.write_all(&i32::try_from(size)?.to_be_bytes())?;
    for &b in blocks {
        match b {
            b if b > 127 => n.0.extend([b as u8 | 128, (b >> 7) as u8]),
            b => n.0.push(b as u8),
        }
    }
    n.end()?;
    Ok(n.0)
}

/// Couches calculées avant d'être écrites.
const BATCH: usize = 64;

/// La scène prête à être lue bloc par bloc.
struct World<'a> {
    scene: &'a Scene,
    y0: i32,
    /// Tous les états possibles ; les couches y renvoient par leur indice.
    states: Vec<String>,
    /// État de chaque surface, première laine, première rambarde.
    surfaces: Vec<u16>,
    wool: u16,
    rails: u16,
    /// Côtés raccordés de chaque rambarde.
    joints: Vec<u8>,
    /// États des plantes, des bâtiments, des arbres, puis des ponts.
    decors: [Vec<u16>; 4],
}

impl World<'_> {
    fn new(scene: &Scene, y0: i32) -> World<'_> {
        let mut states: Vec<String> = BLOCKS.iter().map(|b| format!("minecraft:{b}")).collect();
        let wool = states.len() as u16;
        states.extend(COLORS.iter().map(|c| format!("minecraft:{c}_wool")));
        let rails = states.len() as u16;
        states.extend((0..16).map(rail_state));
        let mut known: HashMap<String, u16> = states.iter().cloned().zip(0..).collect();
        // Un même bloc peut servir plusieurs fois : une seule entrée de palette.
        let mut add = |state: &String| {
            *known.entry(state.clone()).or_insert_with(|| {
                states.push(state.clone());
                states.len() as u16 - 1
            })
        };
        let surfaces = scene.surfaces.iter().map(|s| add(&s.0)).collect();
        let decors = [&scene.plants, &scene.houses, &scene.trees, &scene.bridges]
            .map(|d| d.states.iter().map(&mut add).collect());

        // Une rambarde se raccorde à celles d'à côté, et à un sol plus haut d'un bloc.
        let joints = (0..scene.columns.len())
            .map(|i| {
                let Some(c) = scene.columns[i].filter(|c| c.rail) else { return 0 };
                let (x, z) = (i % scene.width, i / scene.width);
                let near = [
                    (z > 0).then(|| i - scene.width),
                    (x + 1 < scene.width).then(|| i + 1),
                    (z + 1 < scene.length).then(|| i + scene.width),
                    (x > 0).then(|| i - 1),
                ];
                let joined = |j: usize| {
                    scene.columns[j].is_some_and(|o| (o.rail && o.ground == c.ground) || o.ground == c.ground + 1)
                };
                (0..4).filter(|&k| near[k].is_some_and(joined)).map(|k| 1 << k).sum()
            })
            .collect();
        World { scene, y0, states, surfaces, wool, rails, joints, decors }
    }

    /// Une couche entière, rangée par z puis par x.
    fn layer(&self, y: i32) -> Vec<u16> {
        let (scene, surfaces) = (self.scene, &self.surfaces);
        let block = |(i, column): (usize, &Option<Column>)| match column {
            None => AIR,
            Some(c) if c.retaining && y >= c.low && y <= c.ground => {
                surfaces[scene.masonry[tone(y, c.low + 1, c.ground, scene.masonry.len())] as usize]
            }
            Some(Column { face: Some(face), low, ground, .. }) if y > *low && y < *ground => {
                let ramp = &scene.cliffs[face.ice as usize];
                let at = [scene.x0 + (i % scene.width) as i32, y, scene.z0 + (i / scene.width) as i32];
                surfaces[ramp[wild::shade(ramp.len(), wild::grain(at, face.light))] as usize]
            }
            // Talus : le flanc prend le bloc du dessus.
            Some(c) if y > c.low && y < c.ground => surfaces[c.surface as usize],
            Some(c) if c.rail && y == c.ground + 1 => self.rails + self.joints[i] as u16,
            Some(Column { slab: Some(slab), ground, .. }) if y == ground + 1 => surfaces[*slab as usize],
            Some(c) if y < c.ground - 3 => STONE,
            Some(c) if y < c.ground => DIRT,
            Some(c) if y == c.ground => surfaces[c.surface as usize],
            Some(c) => match (c.wall, c.water) {
                (Some(w), _) if y <= w.top => self.wool + w.color as u16,
                (_, Some(top)) if y <= top => WATER,
                _ => AIR,
            },
        };
        let mut layer: Vec<u16> = scene.columns.iter().enumerate().map(block).collect();
        // Plantes, bâtiments, arbres, puis ponts par-dessus.
        for (decor, states) in
            [&scene.plants, &scene.houses, &scene.trees, &scene.bridges].into_iter().zip(&self.decors)
        {
            // Rien ne se perd sous la première couche.
            let from = if y == self.y0 { 0 } else { decor.blocks.partition_point(|b| b.0 < y) };
            let to = decor.blocks.partition_point(|b| b.0 <= y);
            decor.blocks[from..to].iter().for_each(|&(_, i, state)| layer[i] = states[state as usize]);
        }
        layer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trees::Decor;
    use std::collections::HashMap;
    use std::io::Read;

    #[test]
    fn walls_are_dark_light_dark() {
        let wall = |h: i32| (1..=h).map(|y| tone(y, 1, h, 5)).collect::<Vec<_>>();
        assert_eq!(wall(1), [0]);
        assert_eq!(wall(3), [0, 1, 0]);
        assert_eq!(wall(4), [0, 1, 1, 0]);
        assert_eq!(wall(5), [0, 1, 2, 1, 0]);
        assert_eq!(wall(12), [0, 1, 2, 3, 4, 4, 4, 4, 3, 2, 1, 0]);
    }

    /// Lecteur NBT minimal : ce que WorldEdit lira, `chemin/du/champ` → octets bruts de la valeur.
    struct Reader<'a> {
        data: &'a [u8],
        found: HashMap<String, Vec<u8>>,
    }

    impl Reader<'_> {
        fn take(&mut self, n: usize) -> Vec<u8> {
            let (head, rest) = self.data.split_at(n);
            self.data = rest;
            head.to_vec()
        }

        fn number(&mut self, n: usize) -> usize {
            self.take(n).iter().fold(0, |v, b| v << 8 | *b as usize)
        }

        fn compound(&mut self, path: &str) {
            loop {
                let kind = self.number(1);
                if kind == 0 {
                    return;
                }
                let length = self.number(2);
                let name = String::from_utf8(self.take(length)).unwrap();
                let path = format!("{path}/{name}");
                let value = match kind {
                    2 => self.take(2),
                    3 => self.take(4),
                    7 => {
                        let n = self.number(4);
                        self.take(n)
                    }
                    8 => {
                        let n = self.number(2);
                        self.take(n)
                    }
                    9 => {
                        assert_eq!(self.take(5), [10, 0, 0, 0, 0], "seule une liste vide est attendue");
                        vec![]
                    }
                    10 => {
                        self.compound(&path);
                        continue;
                    }
                    11 => {
                        let n = self.number(4);
                        self.take(4 * n)
                    }
                    k => panic!("type NBT inattendu : {k}"),
                };
                assert!(self.found.insert(path.clone(), value).is_none(), "champ en double : {path}");
            }
        }
    }

    fn numbers(v: &[u8]) -> Vec<i32> {
        v.chunks_exact(4).map(|c| i32::from_be_bytes(c.try_into().unwrap())).collect()
    }

    #[test]
    fn le_fichier_se_colle_aux_bonnes_coordonnees() {
        let flat = Column {
            ground: 70,
            surface: 0,
            water: None,
            wall: None,
            low: 70,
            retaining: false,
            face: None,
            rail: false,
            slab: None,
        };
        let columns = vec![Some(flat), None, Some(Column { ground: 66, water: Some(69), ..flat }), Some(flat)];
        // Un arbre bien plus haut que le sol : `y_range` doit le couvrir.
        let trees = Decor { states: vec!["minecraft:oak_leaves".into()], blocks: vec![(130, 3, 0)], count: 1 };
        let scene = Scene {
            x0: -7_812_345,
            z0: -5_432_100,
            width: 2,
            length: 2,
            columns,
            buildings: vec![],
            ignored: 0,
            surfaces: vec![("minecraft:moss_block".into(), [50., 0., 0.])],
            masonry: vec![0],
            cliffs: Default::default(),
            houses: Decor::default(),
            trees,
            plants: Decor::default(),
            bridges: Decor::default(),
            warnings: vec![],
            photos: None,
        };
        let mut file = Vec::new();
        write(&scene, Some(4325), &mut file).unwrap();
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(&file[..]).read_to_end(&mut raw).unwrap();
        let mut nbt = Reader { data: &raw, found: HashMap::new() };
        // Racine : un compound nommé « Schematic », et rien après.
        assert_eq!((nbt.number(1), nbt.number(2), nbt.take(9)), (10, 9, b"Schematic".to_vec()));
        nbt.compound("");
        assert!(nbt.data.is_empty());
        let get = |name: &str| &nbt.found[&format!("/{name}")];

        // WorldEdit : coin minimum = Offset, origine de `//paste -o` = Offset - WEOffset.
        let (y0, y1) = scene.y_range();
        assert_eq!(numbers(get("Offset")), [scene.x0, y0, scene.z0]);
        for axis in ["X", "Y", "Z"] {
            assert_eq!(numbers(get(&format!("Metadata/WEOffset{axis}"))), [0]);
        }
        assert_eq!((numbers(get("Version")), numbers(get("DataVersion"))), (vec![2], vec![4325]));
        let height = (y1 - y0 + 1) as usize;
        assert!(y1 >= 130 && y0 <= 61);
        for (name, size) in [("Width", 2), ("Height", height), ("Length", 2)] {
            assert_eq!(get(name)[..], (size as u16).to_be_bytes());
        }

        // Palette : indices tous différents, sans trou, et aussi nombreux qu'annoncé.
        let palette: HashMap<i32, &str> = nbt
            .found
            .iter()
            .filter_map(|(k, v)| k.strip_prefix("/Palette/").map(|state| (numbers(v)[0], state)))
            .collect();
        assert_eq!(numbers(get("PaletteMax")), [palette.len() as i32]);
        assert!((0..palette.len() as i32).all(|i| palette.contains_key(&i)));
        assert!(!palette.values().any(|s| s.contains("structure_void")));

        // Moins de 128 états : un octet par bloc, rangés par y, puis z, puis x.
        let blocks = get("BlockData");
        assert_eq!(blocks.len(), 4 * height);
        let at = |i: usize, y: i32| palette[&(blocks[(y - y0) as usize * 4 + i] as i32)];
        assert!((y0..=y1).all(|y| at(1, y) == "minecraft:air"), "hors sélection : que de l'air");
        assert_eq!([69, 70, 71].map(|y| at(0, y)), ["minecraft:dirt", "minecraft:moss_block", "minecraft:air"]);
        assert_eq!(
            [66, 69, 70].map(|y| at(2, y)),
            ["minecraft:moss_block", "minecraft:water[level=0]", "minecraft:air"]
        );
        assert_eq!(at(3, 130), "minecraft:oak_leaves");
    }
}
