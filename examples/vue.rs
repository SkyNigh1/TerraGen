//! `cargo run --example vue -- <entrée.schem> <sortie.png> <lacet°> <tangage°> [zoom] [x y z] [recul]` : vue 3D avec les vrais
//! modèles de blocs. Avec `recul`, tout ce qui est plus près que cette distance du point visé est coupé.
//! `VUE_SEC=1` vide l'eau.
//! Lacet 0 : on regarde vers le nord, donc la face sud.

use mc_exporter::mesh::{ExportOptions, Progress, Selection, build_mesh};
use mc_exporter::world::Source;
use std::sync::Arc;
use terragen::{Result, minecraft};

const W: usize = 1800;
const H: usize = 1000;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let reg = minecraft::load_registry(&minecraft::find_jar().ok_or("jar introuvable")?)?;
    let (size, world) = minecraft::load(&reg, std::path::Path::new(&args[0]), &|_, _| {})?;
    // `VUE_HAUT=9` coupe tout ce qui dépasse, pour voir sous les arbres.
    let top = std::env::var("VUE_HAUT").ok().and_then(|v| v.parse().ok()).unwrap_or(size[1] - 1);
    let sel = Selection { x0: 0, y0: 0, z0: 0, x1: size[0] - 1, y1: top, z1: size[2] - 1 };
    let opts = ExportOptions {
        clouds: false,
        render_entities: false,
        download_skins: false,
        ambient_occlusion: true,
        ..Default::default()
    };
    let mesh = build_mesh(&reg, &Source::Mem(Arc::new(world)), sel, &opts, &Progress::new())?;
    let (yaw, pitch) = (args[2].parse::<f32>()?.to_radians(), args[3].parse::<f32>()?.to_radians());
    let zoom: f32 = args.get(4).map_or(Ok(1.), |z| z.parse())?;

    let at = |k: usize| args.get(5 + k).and_then(|v| v.parse().ok()).unwrap_or(size[k] as f32 / 2.);
    let center = [at(0), at(1), at(2)];
    // Repère de la caméra : droite, haut, profondeur.
    let view = |p: [f32; 3]| {
        let d: [f32; 3] = std::array::from_fn(|k| p[k] - center[k]);
        let (x, z) = (d[0] * yaw.cos() + d[2] * yaw.sin(), -d[0] * yaw.sin() + d[2] * yaw.cos());
        [x, d[1] * pitch.cos() - z * pitch.sin(), -(z * pitch.cos() + d[1] * pitch.sin())]
    };
    // Vue sans perspective, cadrée sur l'objet.
    let mut half = [0f32; 2];
    for k in 0..8 {
        let v = view(std::array::from_fn(|a| if k >> a & 1 == 1 { size[a] as f32 } else { 0. }));
        (0..2).for_each(|a| half[a] = half[a].max(v[a].abs()));
    }
    let scale = zoom * 0.96 * (W as f32 / 2. / half[0]).min(H as f32 / 2. / half[1]);

    let mut depth = vec![f32::MAX; W * H];
    let mut image = image::RgbImage::from_pixel(W as u32, H as u32, image::Rgb([150, 185, 225]));
    let mut quads: Vec<_> =
        mesh.quads.iter().filter_map(|q| Some((q, reg.assets.texture(&reg.tex_name(q.mat.tex))?))).collect();
    // `VUE_SEC=1` vide l'eau, pour voir le fond.
    if std::env::var_os("VUE_SEC").is_some() {
        quads.retain(|q| !reg.tex_name(q.0.mat.tex).contains("water_"));
    }
    // Le verre se dessine après le reste, du plus loin au plus près.
    let far = |p: &[[f32; 3]; 4]| p.iter().map(|p| view(*p)[2]).sum::<f32>();
    quads.sort_by(|a, b| {
        let key = |t: bool, p| if t { -far(p) } else { f32::MIN };
        a.1.translucent
            .cmp(&b.1.translucent)
            .then(key(a.1.translucent, &a.0.pos).total_cmp(&key(b.1.translucent, &b.0.pos)))
    });
    let near = args.get(8).map_or(Ok(f32::MAX), |v| v.parse())?;
    for (q, texture) in quads {
        if q.pos.iter().any(|p| view(*p)[2] < -near) {
            continue;
        }
        let p = q.pos.map(view).map(|v| [W as f32 / 2. + v[0] * scale, H as f32 / 2. - v[1] * scale, v[2]]);
        let side = |a: usize, b: usize| -> [f32; 3] { std::array::from_fn(|k| q.pos[b][k] - q.pos[a][k]) };
        let (u, v) = (side(0, 1), side(0, 2));
        let n = [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]];
        let axis = (0..3).max_by(|&a, &b| n[a].abs().total_cmp(&n[b].abs())).unwrap();
        // Mêmes ombres de face que le jeu.
        let face = [0.6, if n[1] < 0. { 0.5 } else { 1. }, 0.8][axis];
        for t in [[0, 1, 2], [0, 2, 3]] {
            let [a, b, c] = t.map(|k| p[k]);
            let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
            if area.abs() < 1e-6 {
                continue;
            }
            let span = |k: usize, max: usize| {
                let (lo, hi) = (a[k].min(b[k]).min(c[k]), a[k].max(b[k]).max(c[k]));
                (lo.floor().max(0.) as usize, (hi.ceil().max(0.) as usize).min(max))
            };
            let (xs, ys) = (span(0, W), span(1, H));
            for y in ys.0..ys.1 {
                for x in xs.0..xs.1 {
                    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                    let w1 = ((px - a[0]) * (c[1] - a[1]) - (py - a[1]) * (c[0] - a[0])) / area;
                    let w2 = ((b[0] - a[0]) * (py - a[1]) - (b[1] - a[1]) * (px - a[0])) / area;
                    let w = [1. - w1 - w2, w1, w2];
                    if w.iter().any(|v| *v < -1e-4) {
                        continue;
                    }
                    let z = w[0] * a[2] + w[1] * b[2] + w[2] * c[2];
                    if z >= depth[y * W + x] {
                        continue;
                    }
                    let mix = |f: &dyn Fn(usize) -> f32| (0..3).map(|k| w[k] * f(t[k])).sum::<f32>();
                    let (tu, tv) = (mix(&|k| q.uv[k][0]).rem_euclid(1.), (1. - mix(&|k| q.uv[k][1])).rem_euclid(1.));
                    let side = texture.w.min(texture.h);
                    let at = |v: f32, n: u32| ((v * n as f32) as u32).min(n - 1);
                    let i = 4 * (at(tv, side) * texture.w + at(tu, texture.w)) as usize;
                    let alpha = texture.rgba[i + 3] as f32 / 255.;
                    if alpha < 0.1 {
                        continue;
                    }
                    let alpha = if texture.translucent { alpha } else { 1. };
                    let light = face * mix(&|k| q.light[k] as f32) / 255.;
                    let tint = q.mat.tint.unwrap_or([255; 3]);
                    let pixel = image.get_pixel_mut(x as u32, y as u32);
                    for k in 0..3 {
                        let color = texture.rgba[i + k] as f32 * tint[k] as f32 / 255. * light;
                        pixel.0[k] = (color * alpha + pixel.0[k] as f32 * (1. - alpha)) as u8;
                    }
                    if !texture.translucent {
                        depth[y * W + x] = z;
                    }
                }
            }
        }
    }
    image.save(&args[1])?;
    Ok(())
}
