//! Modèle réduit d'un `.schem` : l'aperçu 3D d'une zone immense tient ainsi en mémoire.
//!
//! Un cube de k × k × k blocs devient un seul bloc. Le fichier est lu k couches à la fois, jamais en entier.

use crate::{Result, job, schem};
use mc_exporter::world::{Chunk, MemWorld, Section};
use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

/// Colonnes que l'aperçu peut montrer bloc par bloc.
const COLUMNS: usize = 1600 * 1600;

/// Côté du cube réduit à un bloc, pour une zone de cette taille.
pub fn factor(width: usize, length: usize) -> usize {
    (1..).find(|k| width.div_ceil(*k) * length.div_ceil(*k) <= COLUMNS).unwrap_or(1)
}

/// Ce que vaut un bloc vu de loin.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Air,
    /// Plante, barrière, dalle : ne compte que s'il n'y a rien de plein à côté.
    Light,
    /// Fond noir des fenêtres : caché derrière la façade, il ne la remplace pas.
    Behind,
    Full,
}

pub struct Small {
    pub width: usize,
    pub height: usize,
    pub length: usize,
    pub palette: Vec<String>,
    pub blocks: Vec<u16>,
}

struct Reader<R: Read>(R);

impl<R: Read> Reader<R> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut b = [0; N];
        self.0.read_exact(&mut b)?;
        Ok(b)
    }

    fn int(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.take()?))
    }

    fn name(&mut self) -> Result<String> {
        let mut b = vec![0; u16::from_be_bytes(self.take()?) as usize];
        self.0.read_exact(&mut b)?;
        Ok(String::from_utf8(b)?)
    }

    fn block(&mut self) -> Result<u16> {
        let [low] = self.take()?;
        if low < 128 {
            return Ok(low as u16);
        }
        let [high] = self.take()?;
        Ok((low & 127) as u16 | (high as u16) << 7)
    }

    /// Taille et palette d'un fichier écrit par `schem::write` ; la lecture s'arrête au premier bloc.
    fn header(&mut self) -> Result<([usize; 3], Vec<String>)> {
        let (mut size, mut palette) = ([0usize; 3], Vec::new());
        self.take::<1>()?;
        self.name()?;
        loop {
            let [kind] = self.take()?;
            let name = if kind == 0 { String::new() } else { self.name()? };
            match (kind, name.as_str()) {
                (2, _) => {
                    let v = u16::from_be_bytes(self.take()?) as usize;
                    if let Some(axis) = ["Width", "Height", "Length"].iter().position(|n| *n == name) {
                        size[axis] = v;
                    }
                }
                (3, _) => _ = self.int()?,
                (11, _) => (0..self.int()?).try_for_each(|_| self.int().map(drop))?,
                (10, _) => loop {
                    let [kind] = self.take()?;
                    if kind == 0 {
                        break;
                    }
                    let (state, rank) = (self.name()?, self.int()? as usize);
                    if name == "Palette" {
                        palette.resize(palette.len().max(rank + 1), String::new());
                        palette[rank] = state;
                    }
                },
                (7, "BlockData") => {
                    self.int()?;
                    return Ok((size, palette));
                }
                _ => return Err("fichier .schem inattendu".into()),
            }
        }
    }
}

/// Côté d'une section du jeu.
const SIDE: usize = 16;

/// Range un fichier écrit par `schem::write`, déjà décompressé, en sections du jeu ; rend aussi sa taille.
///
/// Un massif compte des centaines de millions de blocs de roche : une section d'un seul bloc n'en garde qu'un.
/// `id` : numéro d'un état dans le registre, 0 pour l'air.
pub fn world(file: impl Read, id: &dyn Fn(&str) -> u32, tell: &dyn Fn(f64)) -> Result<([usize; 3], MemWorld)> {
    let mut r = Reader(file);
    let ([w, h, l], palette) = r.header()?;
    let ids: Vec<u32> = palette.iter().map(|s| id(s)).collect();
    let (cw, cl) = (w.div_ceil(SIDE), l.div_ceil(SIDE));
    let mut columns: Vec<Vec<Section>> = (0..cw * cl).map(|_| Vec::new()).collect();
    let mut slab = vec![0u32; w * l * SIDE];
    for y in 0..h.div_ceil(SIDE) {
        job::check();
        tell((y * SIDE) as f64 / h as f64);
        slab.fill(0);
        for b in slab.iter_mut().take(w * l * SIDE.min(h - y * SIDE)) {
            *b = *ids.get(r.block()? as usize).ok_or("bloc absent de la palette")?;
        }
        let slab = &slab;
        let sections = crate::par::map(cw * cl, &|c| {
            let (x0, z0) = (c % cw * SIDE, c / cw * SIDE);
            let wide = SIDE.min(w - x0);
            let mut blocks = vec![0u32; SIDE * SIDE * SIDE];
            for dy in 0..SIDE {
                for dz in 0..SIDE.min(l - z0) {
                    let (from, to) = (((dy * l) + z0 + dz) * w + x0, (dy * SIDE + dz) * SIDE);
                    blocks[to..to + wide].copy_from_slice(&slab[from..from + wide]);
                }
            }
            let first = blocks[0];
            if blocks.iter().all(|b| *b == first) {
                blocks = vec![first];
            }
            (blocks != [0]).then(|| Section { y: y as i32, blocks, biomes: vec![0] })
        });
        columns.iter_mut().zip(sections).for_each(|(c, s)| c.extend(s));
    }
    let chunk = |(c, sections): (usize, Vec<Section>)| {
        let (cx, cz) = ((c % cw) as i32, (c / cw) as i32);
        ((cx, cz), Arc::new(Chunk { cx, cz, sections, block_entities: HashMap::new() }))
    };
    let chunks = columns.into_iter().enumerate().filter(|c| !c.1.is_empty()).map(chunk).collect();
    Ok(([w, h, l], MemWorld { chunks, entities: Vec::new() }))
}

/// Réduit `k` fois un fichier écrit par `schem::write`, déjà décompressé.
pub fn shrink(file: impl Read, k: usize, look: &dyn Fn(&str) -> Look, tell: &dyn Fn(f64)) -> Result<Small> {
    let mut r = Reader(file);
    let (size, mut palette) = r.header()?;
    let [w, h, l] = size;
    let (width, height, length) = (w.div_ceil(k), h.div_ceil(k), l.div_ceil(k));
    let looks: Vec<Look> = palette.iter().map(|s| look(s)).collect();
    let air = palette.iter().position(|s| s == "minecraft:air");
    if air.is_none() {
        palette.push("minecraft:air".into());
    }
    let air = air.unwrap_or(palette.len() - 1) as u16;
    let mut blocks = vec![air; width * height * length];
    let mut slab = vec![air; w * l * k];
    for (y, out) in blocks.chunks_exact_mut(width * length).enumerate() {
        job::check();
        tell(y as f64 / height as f64);
        slab.fill(air);
        for b in slab.iter_mut().take(w * l * k.min(h - y * k)) {
            *b = r.block()?;
        }
        let slab = &slab;
        let rows: Vec<Vec<u16>> = crate::par::map(length, &|z| {
            let mut cell = Vec::with_capacity(k * k * k);
            (0..width)
                .map(|x| {
                    cell.clear();
                    // Du haut vers le bas : à égalité, c'est le dessus qui se voit.
                    for dy in (0..k).rev() {
                        for dz in z * k..(z * k + k).min(l) {
                            let row = (dy * l + dz) * w;
                            cell.extend_from_slice(&slab[row + x * k..row + (x * k + k).min(w)]);
                        }
                    }
                    pick(&cell, cell.len() / k, &looks).unwrap_or(air)
                })
                .collect()
        });
        out.iter_mut().zip(rows.iter().flatten()).for_each(|(o, b)| *o = *b);
    }
    Ok(Small { width, height, length, palette, blocks })
}

/// Bloc qui représente un cube, donné du haut vers le bas par couches de `layer` blocs. `None` : surtout du vide.
fn pick(cell: &[u16], layer: usize, looks: &[Look]) -> Option<u16> {
    let is = |b: &u16, l: Look| looks.get(*b as usize).copied().unwrap_or(Look::Air) == l;
    let filled = cell.iter().filter(|b| !is(b, Look::Air)).count();
    // Un tiers suffit : un mur ou un sol d'un seul bloc d'épaisseur ne doit pas disparaître.
    if filled == 0 || 3 * filled < cell.len() {
        return None;
    }
    let most = |part: &[u16], l: Look| {
        let mut best: Option<(usize, u16)> = None;
        for b in part.iter().filter(|b| is(b, l)) {
            let count = part.iter().filter(|o| *o == b).count();
            if best.is_none_or(|(n, _)| count > n) {
                best = Some((count, *b));
            }
        }
        best
    };
    // La couche pleine la plus haute est celle qu'on voit : l'herbe, pas la terre dessous.
    let top = cell.chunks(layer.max(1)).find(|c| 2 * c.iter().filter(|b| is(b, Look::Full)).count() >= c.len());
    let full = top.and_then(|c| most(c, Look::Full)).or_else(|| most(cell, Look::Full));
    full.or_else(|| most(cell, Look::Behind)).or_else(|| most(cell, Look::Light)).map(|b| b.1)
}

impl Small {
    /// Le même modèle, au format `.schem`.
    pub fn encode(&self) -> Result<Vec<u8>> {
        schem::plain([self.width, self.height, self.length], &self.palette, &self.blocks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(state: &str) -> Look {
        match state {
            "minecraft:air" => Look::Air,
            "minecraft:short_grass" => Look::Light,
            "a:fond" => Look::Behind,
            _ => Look::Full,
        }
    }

    #[test]
    fn seules_les_zones_immenses_sont_reduites() {
        assert_eq!([(1600, 1600), (1601, 1600), (3200, 3200), (3201, 3200)].map(|(w, l)| factor(w, l)), [1, 2, 2, 3]);
    }

    #[test]
    fn les_sections_rendent_chaque_bloc() {
        let palette: Vec<String> = ["minecraft:air", "a:roche", "a:mur"].map(String::from).to_vec();
        // Roche pleine sur 20 couches, un mur épars au-dessus, puis du vide.
        let (w, h, l) = (37, 50, 18);
        let at = |i: usize| match i / (w * l) {
            0..20 => 1,
            20..30 if i % 7 == 0 => 2,
            _ => 0u16,
        };
        let blocks: Vec<u16> = (0..w * h * l).map(at).collect();
        let file = schem::plain([w, h, l], &palette, &blocks).unwrap();
        let id = |s: &str| palette.iter().position(|p| p == s).unwrap() as u32 * 10;
        let (size, world) = world(&file[..], &id, &|_| {}).unwrap();
        assert_eq!((size, world.chunks.len()), ([w, h, l], 6));
        for (i, b) in blocks.iter().enumerate() {
            let (x, y, z) = (i % w, i / (w * l), i / w % l);
            let chunk = &world.chunks[&((x / 16) as i32, (z / 16) as i32)];
            assert_eq!(chunk.block(x % 16, y as i32, z % 16), *b as u32 * 10, "{x} {y} {z}");
        }
        let corner = &world.chunks[&(0, 0)].sections;
        assert_eq!(corner.iter().map(|s| s.blocks.len()).collect::<Vec<_>>(), [1, 4096], "roche pleine, puis mur");
        assert!(super::world(&file[..file.len() - 40], &id, &|_| {}).is_err(), "fichier coupé");
    }

    #[test]
    fn le_modele_reduit_garde_ce_qui_se_voit() {
        let palette = ["minecraft:air", "minecraft:dirt", "minecraft:moss_block", "minecraft:short_grass", "a:mur"];
        let palette: Vec<String> = palette.map(String::from).to_vec();
        // 5 × 4 × 3 : terre, mousse, herbe haute partout, et un mur d'un bloc d'épaisseur en x = 4.
        let (w, h, l) = (5, 4, 3);
        let at = |i: usize| match (i % w, i / (w * l)) {
            (4, _) => 4,
            (_, 0) => 1,
            (_, 1) => 2,
            (_, 2) => 3,
            _ => 0,
        };
        let blocks: Vec<u16> = (0..w * h * l).map(at).collect();
        let file = schem::plain([w, h, l], &palette, &blocks).unwrap();
        let same = shrink(&file[..], 1, &look, &|_| {}).unwrap();
        assert!(same.blocks == blocks && same.palette == palette);
        let small = shrink(&file[..], 2, &look, &|_| {}).unwrap();
        assert_eq!([small.width, small.height, small.length], [3, 2, 2]);
        assert_eq!(small.blocks, [2, 2, 4, 2, 2, 4, 3, 3, 4, 3, 3, 4]);
        // L'aperçu relit ce modèle tel quel, sans compression.
        let id = |s: &str| palette.iter().position(|p| p == s).unwrap() as u32;
        let (size, world) = world(&small.encode().unwrap()[..], &id, &|_| {}).unwrap();
        assert_eq!((size, world.chunks[&(0, 0)].block(2, 0, 0)), ([3, 2, 2], 4));
        let looks = [Look::Air, Look::Behind, Look::Full, Look::Light];
        assert_eq!(pick(&[1, 1, 2, 1, 1, 0, 0, 0], 4, &looks), Some(2), "la façade, pas le fond de ses fenêtres");
        assert_eq!(pick(&[3, 1, 1, 0, 0, 0, 0, 0], 4, &looks), Some(1));
        assert_eq!(pick(&[0, 0, 0, 0, 2, 2, 0, 0], 4, &looks), None);
        assert!(shrink(&file[..file.len() - 40], 2, &look, &|_| {}).is_err(), "fichier coupé");
    }
}
