//! Textures et modèles du jeu, et maillage 3D du schematic, avec les modules de mc-exporter.

use crate::net::{self, Kind};
use crate::progress::Report;
use crate::sketch::{self, Look};
use crate::{Result, job, paths};
use mc_exporter::mesh::{ExportOptions, Progress, Selection, build_mesh};
use mc_exporter::preview::PreviewMesh;
use mc_exporter::world::{MemWorld, Source};
use mc_exporter::{assets, registry::Registry, schem};
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const MANIFEST: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

fn own_jar() -> PathBuf {
    paths::cache_dir().join("minecraft.jar")
}

/// Jar du jeu : celui du launcher officiel, sinon celui téléchargé par l'application.
pub fn find_jar() -> Option<PathBuf> {
    let jars = assets::list_jars(&assets::minecraft_dir());
    assets::pick_jar(&jars, None).map(|j| j.path).or_else(|| Some(own_jar()).filter(|p| p.is_file()))
}

/// Télécharge la dernière version du jeu depuis les serveurs de Mojang.
pub fn download_jar() -> Result<PathBuf> {
    let manifest: Value = serde_json::from_slice(&net::download(MANIFEST, Kind::Json)?)?;
    let release = &manifest["latest"]["release"];
    let versions = manifest["versions"].as_array().ok_or("liste des versions illisible")?;
    let version = versions.iter().find(|v| &v["id"] == release).ok_or("version introuvable")?;
    let details: Value =
        serde_json::from_slice(&net::download(version["url"].as_str().ok_or("URL manquante")?, Kind::Json)?)?;
    let client = &details["downloads"]["client"];
    let data = net::download(client["url"].as_str().ok_or("URL manquante")?, Kind::Any)?;
    let hash: String = Sha1::digest(&data).iter().map(|b| format!("{b:02x}")).collect();
    if client["sha1"] != hash.as_str() {
        return Err("le jar téléchargé est corrompu, réessaie".into());
    }
    net::save(&own_jar(), &data)?;
    Ok(own_jar())
}

pub fn load_registry(jar: &Path) -> Result<Arc<Registry>> {
    Ok(Arc::new(Registry::new(Arc::new(assets::Assets::load(jar, &[])?))))
}

struct Finish<'a>(&'a AtomicBool);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Rend au système la mémoire libérée : sous Linux, l'allocateur garde sinon plus d'un gigaoctet après un calcul.
fn give_back() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // Sans condition : la fonction ne touche qu'aux pages déjà libres.
        unsafe { malloc_trim(0) };
    }
}

const STEP: &str = "Aperçu 3D";

fn unpacked(path: &Path) -> Result<impl Read> {
    let file = BufReader::with_capacity(1 << 20, std::fs::File::open(path)?);
    Ok(BufReader::with_capacity(1 << 20, flate2::bufread::MultiGzDecoder::new(file)))
}

/// Relit un `.schem` écrit par TerraGen, au fil de l'eau : sa taille et ses blocs.
pub fn load(reg: &Registry, path: &Path, report: Report) -> Result<([i32; 3], MemWorld)> {
    let tell = |part: f64| report(STEP, &format!("relecture du .schem, {:.0} %", 100. * part));
    blocks(reg, unpacked(path)?, &tell)
}

fn blocks(reg: &Registry, file: impl Read, tell: &dyn Fn(f64)) -> Result<([i32; 3], MemWorld)> {
    let id = |state: &str| {
        let (name, props) = schem::parse_state_string(state);
        reg.state_id(&name, props)
    };
    let (size, world) = sketch::world(file, &id, tell)?;
    Ok((size.map(|v| v as i32), world))
}

/// Modèle réduit de `path` : une zone immense ne tiendrait pas en mémoire bloc par bloc.
fn reduced(reg: &Registry, path: &Path, k: usize, report: Report) -> Result<([i32; 3], MemWorld)> {
    let look = |state: &str| {
        let (name, props) = schem::parse_state_string(state);
        let geom = reg.geom(reg.state_id(&name, props));
        match () {
            _ if geom.air => Look::Air,
            _ if name == "minecraft:black_concrete" => Look::Behind,
            _ if geom.full || name == "minecraft:water" => Look::Full,
            _ => Look::Light,
        }
    };
    let tell = |part: f64| report(STEP, &format!("modèle réduit {k} fois, {:.0} %", 100. * part));
    let small = sketch::shrink(unpacked(path)?, k, &look, &tell)?.encode()?;
    blocks(reg, &small[..], &|_| {})
}

/// Relit le `.schem` exporté, réduit `k` fois, et le maille avec les vrais modèles de blocs.
pub fn mesh(reg: &Registry, path: &Path, k: usize, report: Report) -> Result<Arc<PreviewMesh>> {
    give_back();
    let (size, world) = if k > 1 { reduced(reg, path, k, report)? } else { load(reg, path, report)? };
    job::check();
    let sel = Selection { x0: 0, y0: 0, z0: 0, x1: size[0] - 1, y1: size[1] - 1, z1: size[2] - 1 };
    let opts = ExportOptions {
        clouds: false,
        render_entities: false,
        download_skins: false,
        ambient_occlusion: true,
        ..Default::default()
    };
    let (progress, finished) = (Progress::new(), AtomicBool::new(false));
    // mc-exporter compte son avancement sans prévenir : on le relève régulièrement.
    let token = job::current();
    let mesh = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !finished.load(Ordering::Relaxed) {
                progress.cancel.fetch_or(token.as_ref().is_some_and(job::Token::cancelled), Ordering::Relaxed);
                report(STEP, &format!("assemblage des blocs, {:.0} %", 100. * progress.fraction().min(1.)));
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        // Même si le maillage échoue, le fil de suivi s'arrête.
        let _finish = Finish(&finished);
        build_mesh(reg, &Source::Mem(Arc::new(world)), sel, &opts, &progress)
    });
    // Annulé en route : ce n'est pas une erreur.
    job::check();
    let mesh = mesh?;
    report(STEP, "envoi à la carte graphique");
    let preview = PreviewMesh::build(reg, mesh);
    give_back();
    Ok(Arc::new(preview))
}
