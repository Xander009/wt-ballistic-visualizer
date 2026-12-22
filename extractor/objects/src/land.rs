//! What a level's ground has besides the heightmap: landmesh pieces that rise above it (cliffs, forts, river banks),
//! the meshes built into the map (`SCN`: embankments, quays, pools, rails), lakes above the level's water plane, and
//! the landmesh's decals (roads, rail beds, pavements), painted on the ground image.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use wt_formats::scene::{LandCells, Material, Scene};
use wt_unpack::level::Level;
use wt_unpack::terrain::HeightGrid;
use wt_unpack::vehicle;

use crate::{face_normal, rasterize, Ctx, Grid, Mat, Mesh, Tm, Tri};

/// Shader of the lakes' surfaces
const WATER: &str = "water_aces";
/// A built-in mesh acts as an object (blocks shots) where it stands at least this far above the ground, metres: rails
/// and road edges lie on it
const RISES: f32 = 0.5;
/// Built-in meshes are drawn in squares of this side, metres (the lite bundle stores a mesh's positions as 16 bits
/// over its box)
const CHUNK: f32 = 4096.0;
/// Shader of the landmesh's roads, rail beds and dirt
const HEIGHT_DECAL: &str = "land_mesh_height_decal";
/// Alpha from which a landmesh material without a threshold of its own is drawn opaque
/// shortcut: the game also blends decals with the ground's own relief, and tints a few; look for the shader if edges
/// or colours are off
const OPAQUE: f32 = 150.0;

/// Highest landmesh surface at every grid point, -inf where there is none. The game's ground is the higher of this and
/// the heightmap (`LandMeshManager::getHeight`).
pub fn landmesh_top(lv: &Level, g: &Grid) -> Result<Vec<f32>> {
    let mut top = vec![f32::NEG_INFINITY; g.w * g.h];
    let Some(mesh) = lv.landmesh()?.map(|m| m.tracer_mesh()).transpose()?.flatten() else { return Ok(top) };
    for t in mesh.indices.chunks_exact(3) {
        let t = [0, 1, 2].map(|k| mesh.positions[t[k] as usize]);
        points_under(g, &t, |k, y| top[k] = top[k].max(y));
    }
    Ok(top)
}

/// Calls f(k, y) for every grid point k under or over the triangle, y being its height there.
fn points_under(g: &Grid, t: &Tri, mut f: impl FnMut(usize, f32)) {
    let [a, b, c] = *t;
    let d = (b[0] - a[0]) * (c[2] - a[2]) - (c[0] - a[0]) * (b[2] - a[2]);
    if d.abs() < 1e-6 {
        return; // upright: its neighbours give the height at its edges
    }
    let span = |k: usize, o: f32, n: usize| {
        let (lo, hi) = (a[k].min(b[k]).min(c[k]), a[k].max(b[k]).max(c[k]));
        (((lo - o) / g.cell).ceil().max(0.0) as usize, (((hi - o) / g.cell).floor() + 1.0).clamp(0.0, n as f32) as usize)
    };
    let ((i0, i1), (j0, j1)) = (span(0, g.ox, g.w), span(2, g.oz, g.h));
    for j in j0..j1 {
        for i in i0..i1 {
            let (x, z) = (g.ox + i as f32 * g.cell - a[0], g.oz + j as f32 * g.cell - a[2]);
            let (u, v) = ((x * (c[2] - a[2]) - (c[0] - a[0]) * z) / d, ((b[0] - a[0]) * z - x * (b[2] - a[2])) / d);
            if u >= -1e-4 && v >= -1e-4 && u + v <= 1.0001 {
                f(j * g.w + i, a[1] + u * (b[1] - a[1]) + v * (c[1] - a[1]));
            }
        }
    }
}

/// Colour, and the cover at corner opacities 0, 1/4, 1/2, 3/4 and 1
type Texel = [u8; 8];

/// A texture and its halvings: width, height, texels. The cover is averaged, not the alpha it follows from.
fn mips(w: usize, h: usize, rgba: &[u8], cover: impl Fn(u8, f32) -> u8) -> Vec<(usize, usize, Vec<Texel>)> {
    let table: Vec<[u8; 5]> = (0..=255).map(|a| [0.0, 0.25, 0.5, 0.75, 1.0].map(|o| cover(a, o))).collect();
    let base = rgba.chunks_exact(4).map(|p| {
        let c = table[p[3] as usize];
        [p[0], p[1], p[2], c[0], c[1], c[2], c[3], c[4]]
    });
    let mut all = vec![(w, h, base.collect::<Vec<Texel>>())];
    while let Some((w, h, p)) = all.last().filter(|(w, h, _)| w.max(h) > &1) {
        let (nw, nh) = ((w / 2).max(1), (h / 2).max(1));
        let mut out = Vec::with_capacity(nw * nh);
        for y in 0..nh {
            for x in 0..nw {
                let four = [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(i, j)| p[(y * 2 + j).min(h - 1) * w + (x * 2 + i).min(w - 1)]);
                let a = four.map(|t| f32::from(t[5]));
                let sum = a.iter().sum::<f32>();
                let mut t = [0; 8];
                for c in 0..3 {
                    // by cover, so that the colour under a texture's empty parts doesn't leak in
                    t[c] = ((0..4).map(|k| f32::from(four[k][c]) * (a[k] + 0.01)).sum::<f32>() / (sum + 0.04)).round() as u8;
                }
                for c in 3..8 {
                    t[c] = ((four.iter().map(|t| u32::from(t[c])).sum::<u32>() + 2) / 4) as u8;
                }
                out.push(t);
            }
        }
        all.push((nw, nh, out));
    }
    all
}

/// Lays textured triangles, seen from above, over a ground image.
struct Painter {
    /// Corner of the image, world x and z
    at: [f32; 2],
    texel: f32,
    w: usize,
    h: usize,
    /// Samples per texel and side
    n: usize,
    /// Per texel the samples of the current element: colour by cover, and cover
    acc: Vec<[f32; 4]>,
    touched: Vec<usize>,
}

impl Painter {
    fn new(at: [f32; 2], texel: f32, w: usize, h: usize) -> Self {
        Painter { at, texel, w, h, n: (texel.ceil() as usize).clamp(2, 8), acc: vec![[0.0; 4]; w * h], touched: Vec::new() }
    }

    /// Corners as (world x and z, texture coordinates, opacity).
    fn triangle(&mut self, t: &[([f32; 2], [f32; 2], f32); 3], tex: &[(usize, usize, Vec<Texel>)]) {
        let step = self.texel / self.n as f32;
        let p = t.map(|(p, _, _)| [0, 1].map(|k| (p[k] - self.at[k]) / step - 0.5)); // sample (i, j) is at i, j
        let (e, f) = ([p[1][0] - p[0][0], p[1][1] - p[0][1]], [p[2][0] - p[0][0], p[2][1] - p[0][1]]);
        let d = e[0] * f[1] - f[0] * e[1];
        if d.abs() < 1e-9 {
            return;
        }
        let duv = |k: usize| [0, 1].map(|c| t[k].1[c] - t[0].1[c]);
        let (g, h) = (duv(1), duv(2));
        // texels of the texture per sample: the halving that has one
        let per = ((g[0] * h[1] - h[0] * g[1]) / d).abs() * (tex[0].0 * tex[0].1) as f32;
        let (tw, th, px) = &tex[(per.max(1.0).log2() / 2.0).round().min(tex.len() as f32 - 1.0) as usize];
        let span = |c: usize, n: usize| {
            let v = p.map(|p| p[c]);
            let (lo, hi) = (v[0].min(v[1]).min(v[2]), v[0].max(v[1]).max(v[2]));
            (lo.ceil().max(0.0) as usize, (hi.floor() + 1.0).clamp(0.0, (n * self.n) as f32) as usize)
        };
        let ((i0, i1), (j0, j1)) = (span(0, self.w), span(1, self.h));
        for j in j0..j1 {
            for i in i0..i1 {
                let (x, z) = (i as f32 - p[0][0], j as f32 - p[0][1]);
                let (u, v) = ((x * f[1] - f[0] * z) / d, (e[0] * z - x * e[1]) / d);
                if u < 0.0 || v < 0.0 || u + v > 1.0 {
                    continue;
                }
                let at = |c: usize, n: usize| (((t[0].1[c] + u * g[c] + v * h[c]).rem_euclid(1.0) * n as f32) as usize).min(n - 1);
                let px = px[at(1, *th) * tw + at(0, *tw)];
                let o = ((t[0].2 + u * (t[1].2 - t[0].2) + v * (t[2].2 - t[0].2)) * 4.0).clamp(0.0, 4.0);
                let (k, f) = ((o as usize).min(3), o - (o as usize).min(3) as f32);
                let a = (f32::from(px[3 + k]) * (1.0 - f) + f32::from(px[4 + k]) * f) / 255.0;
                if a > 0.0 {
                    let k = j / self.n * self.w + i / self.n;
                    if self.acc[k][3] == 0.0 {
                        self.touched.push(k);
                    }
                    for c in 0..3 {
                        self.acc[k][c] += f32::from(px[c]) * a;
                    }
                    self.acc[k][3] += a;
                }
            }
        }
    }

    /// Blends the element drawn since the last call in; the ground's detail texture ends where it mostly covers it.
    fn flush(&mut self, rgba: &mut [u8], detail: &mut [u8]) {
        for k in self.touched.drain(..) {
            let [r, g, b, a] = std::mem::take(&mut self.acc[k]);
            let cover = (a / (self.n * self.n) as f32).min(1.0);
            for (c, v) in [r, g, b].into_iter().enumerate() {
                let old = f32::from(rgba[k * 4 + c]);
                rgba[k * 4 + c] = (old + (v / a - old) * cover).round() as u8;
            }
            if cover > 0.5 {
                detail[k] = 255;
            }
        }
    }
}

/// How a landmesh material is laid over the ground (`land_mesh_height_decal.md` in the Dagor Engine)
#[derive(Clone, Copy, PartialEq, Debug)]
struct Look {
    order: i32,
    /// Its relief decides: shows where that is low (ruts, craters, trampled soil) or high; None: plain alpha
    low: Option<bool>,
    /// Relief (0 to 1) at which a high one is opaque and a low one is gone
    threshold: f32,
    /// Power of the corners' opacity
    gamma: f32,
}

impl Look {
    /// Opacity where the texture's alpha is `alpha` and the corners' opacity `o`. A relief is scaled by the latter, which
    /// makes a low decal stronger where it is small: about 0.45 on dirt roads, 1 on the dirt in the ruts of a street.
    /// Read off the levels, by comparison with the game's own maps.
    fn cover(&self, alpha: u8, o: f32) -> u8 {
        let a = f32::from(alpha) / 255.0 / self.threshold.max(1e-3);
        (255.0
            * match self.low {
                None => a.min(1.0) * o,
                Some(false) => (a * o).min(1.0),
                Some(true) => 1.0 - (a * o).min(1.0),
            })
        .round() as u8
    }
}

/// Read off the values: order 40 to 100 on asphalt, 150 on soil roads, 250 on road markings; then 0 for the low ones.
fn look(m: &Material) -> Look {
    let var = |k: usize| m.vars.get(k).map(|v| v[0]);
    if m.shader == HEIGHT_DECAL {
        let float = |k: usize, or: f32| var(k).map_or(or, f32::from_bits);
        Look { order: var(2).unwrap_or(0) as i32, low: Some(var(3) == Some(0)), threshold: float(8, 0.5), gamma: float(9, 1.0) }
    } else {
        Look { order: 0, low: None, threshold: OPAQUE / 255.0, gamma: 1.0 }
    }
}

/// Paints the landmesh's decals (roads, rail beds, pavements, dirt, shores) over the ground image, whose corner is at
/// `at`; `detail` is its detail texture per texel (see bake_details).
pub fn decals(ctx: &Ctx, lv: &Level, at: [f32; 2], texel: f32, (w, h): (usize, usize), rgba: &mut [u8], detail: &mut [u8]) -> Result<()> {
    let Some(d) = lv.find("lmap").map(|b| b.data) else { return Ok(()) };
    let word = |o: usize| d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).context("landmesh cut short");
    let (cell, nx, nz) = (f32::from_bits(word(12)?), word(16)? as usize, word(20)? as usize);
    let origin = [word(24)? as i32, word(28)? as i32];
    let land = LandCells::parse(d.get(36 + word(36)? as usize..).context("landmesh cut short")?, nx * nz).map_err(|e| anyhow::anyhow!("lmap: {e:?}"))?;
    let mut tex: HashMap<(usize, Option<bool>, u32), Option<Vec<_>>> = HashMap::new();
    let mut paint = Painter::new(at, texel, w, h);
    for (i, elems) in land.cells.iter().enumerate() {
        let corner = [origin[0] + (i % nx) as i32, origin[1] + (i / nx) as i32].map(|c| c as f32 * cell);
        let end = [at[0] + w as f32 * texel, at[1] + h as f32 * texel];
        if (0..2).any(|k| corner[k] > end[k] || corner[k] + cell < at[k]) {
            continue;
        }
        let mut elems: Vec<_> = elems.iter().map(|e| (look(&land.materials[e.material]), e)).collect();
        elems.sort_by_key(|(look, _)| look.order);
        for (look, e) in elems {
            let Some(name) = land.materials[e.material].textures.first().copied().flatten() else { continue };
            // 1024 px: an airfield's one texture spans over a kilometre
            let Some(tex) = tex
                .entry((name, look.low, look.threshold.to_bits()))
                .or_insert_with(|| {
                    let t = ctx.textures.decode(&land.textures[name], 1024).ok().flatten()?;
                    Some(mips(t.width as usize, t.height as usize, &t.rgba, |a, o| look.cover(a, o)))
                })
            else {
                continue;
            };
            let vb = &land.vdata[e.vdata];
            for t in vb.indices[e.first_index..e.first_index + e.triangles * 3].chunks_exact(3) {
                let mut v = [([0.0; 2], [0.0; 2], 0.0); 3];
                for k in 0..3 {
                    let (p, uv, opacity) = land.vertex(vb, t[k] as usize + e.base_vertex).map_err(|e| anyhow::anyhow!("lmap: {e:?}"))?;
                    v[k] = ([0, 1].map(|c| corner[c] + (p[c] + 1.0) * cell / 2.0), uv, opacity.clamp(0.0, 1.0).powf(look.gamma));
                }
                paint.triangle(&v, tex);
            }
            paint.flush(rgba, detail);
        }
    }
    Ok(())
}

fn scene(lv: &Level) -> Result<Option<Scene>> {
    lv.find("SCN").map(|b| Scene::parse(b.data).map_err(|e| anyhow::anyhow!("SCN: {e:?}"))).transpose()
}

/// Calls f(object, material, corners, their normals) for every triangle of the scene.
fn triangles(s: &Scene, mut f: impl FnMut(usize, usize, Tri, Tri)) -> Result<()> {
    for (o, ob) in s.objects.iter().enumerate() {
        for e in &ob.elems {
            let vb = &s.vdata[e.vdata];
            for t in vb.indices[e.first_index..e.first_index + e.triangles * 3].chunks_exact(3) {
                let mut v = [[0.0; 3]; 3];
                let mut n = v;
                for k in 0..3 {
                    let p = s.vertex(vb, t[k] as usize + e.base_vertex).map_err(|e| anyhow::anyhow!("SCN: {e:?}"))?;
                    (v[k], n[k]) = (p.pos, p.normal);
                }
                f(o, e.material, v, n);
            }
        }
    }
    Ok(())
}

fn touches(g: &Grid, t: &Tri) -> bool {
    let end = [g.ox + (g.w as f32 - 1.0) * g.cell, g.oz + (g.h as f32 - 1.0) * g.cell];
    let over = |k: usize, lo: f32, hi: f32| t.iter().any(|p| p[k] >= lo) && t.iter().any(|p| p[k] <= hi);
    over(0, g.ox, end[0]) && over(2, g.oz, end[1])
}

/// Adds the level's built-in meshes: drawn in squares, returned as (mesh, placement), and to `roof` where they stand
/// above the ground. A whole level's coarse grid (its cells wider than the heightmap's) leaves out the heightmap's area,
/// which the tank map's own files cover, and gets no roofs.
pub fn built_in(ctx: &mut Ctx, lv: &Level, g: &Grid, roof: &mut [f32]) -> Result<Vec<(usize, Tm)>> {
    let Some(s) = scene(lv)?.filter(|s| !s.objects.is_empty()) else { return Ok(Vec::new()) };
    let names = lv.texture_refs()?.map(|t| t.textures).unwrap_or_default();
    let colour: Vec<[u8; 4]> = s
        .materials
        .iter()
        .map(|m| {
            let mut tex = [0, 1, 2, 3, 4, 5, 6].map(|k| m.textures.get(k).copied().flatten().and_then(|t| names.get(t)).cloned());
            tex[0] = tex[0].take().or_else(|| tex.iter().flatten().next().cloned());
            ctx.surface(&Mat { class: m.shader.clone(), tex, gamma: 1.0, top: None }, 1.0).unwrap_or([150, 145, 135, 255])
        })
        .collect();
    let hm = lv.heightmap()?.map(|h| HeightGrid::from_heightmap(&h));
    let far = hm.as_ref().is_some_and(|h| g.w as f32 * g.cell > 2.0 * h.width as f32 * h.cell_size);
    let own = hm.as_ref().filter(|_| far).map(|h| Grid { ox: h.origin[0], oz: h.origin[1], cell: h.cell_size, w: h.width as usize, h: h.height as usize });

    let mut top = vec![f32::NEG_INFINITY; if far { 0 } else { g.w * g.h }];
    let mut squares: HashMap<(i32, i32), (Mesh, [f32; 3], HashMap<[u32; 7], u32>)> = HashMap::new();
    triangles(&s, |o, material, t, n| {
        let mid = [0, 1, 2].map(|k| (t[0][k] + t[1][k] + t[2][k]) / 3.0);
        if s.materials[material].shader == WATER || !touches(g, &t) || own.as_ref().is_some_and(|own| own.at(mid[0], mid[2]).is_some()) {
            return;
        }
        if !far && !s.objects[o].name.contains("nocolliding") {
            rasterize(g, &t, &mut top);
        }
        // placed at its first triangle, so that the app can tell on which side of the tank map's edge it is
        let (m, at, seen) = squares
            .entry(((mid[0] / CHUNK).floor() as i32, (mid[2] / CHUNK).floor() as i32))
            .or_insert_with(|| (Mesh { pos: Vec::new(), nrm: Vec::new(), rgba: Vec::new(), idx: Vec::new() }, mid, HashMap::new()));
        let flat = face_normal(&t);
        for k in 0..3 {
            let (p, nrm) = (t[k], if n[k] == [0.0; 3] { flat } else { n[k] });
            let key = [p[0], p[1], p[2], nrm[0], nrm[1], nrm[2], f32::from_bits(u32::from_le_bytes(colour[material]))].map(f32::to_bits);
            let i = *seen.entry(key).or_insert_with(|| {
                m.pos.push([0, 1, 2].map(|c| p[c] - at[c]));
                m.nrm.push(nrm);
                m.rgba.push(colour[material]);
                (m.pos.len() - 1) as u32
            });
            m.idx.push(i);
        }
    })?;
    if let (false, Some(hm)) = (far, &hm) {
        let land = landmesh_top(lv, g)?;
        for (k, &y) in top.iter().enumerate().filter(|(_, y)| y.is_finite()) {
            let (x, z) = (g.ox + (k % g.w) as f32 * g.cell, g.oz + (k / g.w) as f32 * g.cell);
            if y - land[k].max(hm.height_near(x, z)) >= RISES {
                roof[k] = roof[k].max(y);
            }
        }
    }
    let mut keys: Vec<_> = squares.into_iter().collect();
    keys.sort_by_key(|(k, _)| *k); // the same file every run
    Ok(keys
        .into_iter()
        .map(|(_, (m, at, _))| {
            ctx.meshes.push(m);
            (ctx.meshes.len() - 1, [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], at])
        })
        .collect())
}

/// `wtv-objects <game dir> land <level> <ox> <oz> <cell> <width> <height> <out>`: see the main module's documentation.
pub fn export(game: &Path, level: &str, g: &Grid, out: &Path) -> Result<()> {
    let file = vehicle::map(&game.join("levels").join(format!("{level}.bin")))?;
    let lv = Level::parse(&file).with_context(|| format!("parsing {level}"))?;
    let bytes: Vec<u8> = landmesh_top(&lv, g)?.iter().flat_map(|y| y.to_le_bytes()).collect();
    fs::write(out, bytes).with_context(|| format!("writing {}", out.display()))?;
    let mut lines = Vec::new();
    if let Some(s) = scene(&lv)? {
        triangles(&s, |_, material, [a, b, c], _| {
            if s.materials[material].shader == WATER && touches(g, &[a, b, c]) {
                lines.push(format!("{} {} {} {} {} {} {}", a[1], a[0], a[2], b[0], b[2], c[0], c[2]));
            }
        })?;
    }
    writeln!(std::io::stdout(), "{}", lines.join("\n"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: Grid = Grid { ox: 0.0, oz: 0.0, cell: 1.0, w: 5, h: 5 };

    #[test]
    fn a_triangle_gives_its_height_at_the_points_it_covers() {
        let mut at = HashMap::new();
        points_under(&G, &[[0.0, 1.0, 0.0], [2.0, 3.0, 0.0], [0.0, 1.0, 2.0]], |k, y| {
            at.insert(k, y);
        });
        let mut got: Vec<_> = at.into_iter().collect();
        got.sort_by_key(|p| p.0);
        assert_eq!(got, vec![(0, 1.0), (1, 2.0), (2, 3.0), (5, 1.0), (6, 2.0), (10, 1.0)]);
    }

    #[test]
    fn a_triangle_beyond_the_grid_is_cut_at_its_edge() {
        let mut n = 0;
        points_under(&G, &[[-100.0, 7.0, -100.0], [-100.0, 7.0, 300.0], [300.0, 7.0, -100.0]], |_, y| {
            assert!((y - 7.0).abs() < 1e-3);
            n += 1;
        });
        assert_eq!(n, 25);
        points_under(&G, &[[50.0, 7.0, 50.0], [60.0, 7.0, 50.0], [50.0, 7.0, 60.0]], |_, _| panic!("outside"));
    }

    /// 8 x 8 texels of 1 m, grey, with ground detail 3 everywhere, and a 4 x 4 m square decal on it
    fn decal(alpha: u8) -> (Vec<u8>, Vec<u8>) {
        faded(alpha, 1.0)
    }

    /// The same with a vertex opacity
    fn faded(alpha: u8, opacity: f32) -> (Vec<u8>, Vec<u8>) {
        let (mut rgba, mut detail) = ([100, 100, 100, 255].repeat(64), vec![3u8; 64]);
        let tex = mips(4, 4, &[200, 0, 0, alpha].repeat(16), |a, o| (f32::from(a) * o).round() as u8);
        let at = |x: f32, z: f32| ([x, z], [x / 4.0, z / 4.0], opacity);
        let quad = [[at(0.0, 0.0), at(4.0, 0.0), at(0.0, 4.0)], [at(4.0, 0.0), at(4.0, 4.0), at(0.0, 4.0)]];
        let mut p = Painter::new([0.0, 0.0], 1.0, 8, 8);
        quad.iter().for_each(|t| p.triangle(t, &tex));
        p.flush(&mut rgba, &mut detail);
        (rgba, detail)
    }

    #[test]
    fn a_road_covers_the_ground_and_its_detail_texture() {
        let (rgba, detail) = decal(255);
        assert_eq!((&rgba[..4], detail[0]), (&[200, 0, 0, 255][..], 255));
        assert_eq!((&rgba[5 * 4..5 * 4 + 4], detail[5]), (&[100, 100, 100, 255][..], 3), "beside it");
    }

    #[test]
    fn a_thin_decal_lets_the_ground_through() {
        let (rgba, detail) = decal(85);
        assert!((130..=136).contains(&rgba[0]) && (64..=69).contains(&rgba[1]), "{:?}", &rgba[..4]);
        assert_eq!(detail[0], 3);
        assert_eq!(decal(0).0[..4], [100, 100, 100, 255]);
        assert_eq!(faded(255, 0.5).0[..4], [150, 50, 50, 255], "the corners' opacity");
    }

    #[test]
    fn a_smaller_picture_of_a_texture_keeps_the_colour_of_its_opaque_part() {
        let m = mips(2, 2, &[[0, 200, 0, 255], [90, 0, 90, 0], [0, 200, 0, 255], [90, 0, 90, 0]].concat(), |a, _| a);
        assert_eq!((m.len(), m[1].0, m[1].1), (2, 1, 1));
        let t = m[1].2[0];
        assert!(t[1] > 195 && t[0] < 5 && t[3..].iter().all(|c| (126..=128).contains(c)), "{t:?}");
    }

    #[test]
    fn a_decal_shows_its_high_or_its_low_parts() {
        let material = |shader: &str, order: u32, high: u32| Material { shader: shader.into(), textures: Vec::new(), vars: vec![[u32::MAX; 4], [0; 4], [order, 0, 0, 0], [high, 0, 0, 0], [0; 4], [0; 4], [0; 4], [0; 4], [0.5f32.to_bits(), 0, 0, 0], [2f32.to_bits(), 0, 0, 0]] };
        let asphalt = look(&material(HEIGHT_DECAL, 100, 1));
        assert_eq!((asphalt.order, asphalt.gamma), (100, 2.0));
        assert_eq!([0, 64, 128, 185, 255].map(|a| asphalt.cover(a, 1.0)), [0, 128, 255, 255, 255], "full from the threshold up");
        assert_eq!(asphalt.cover(255, 0.0), 0);
        let soil = look(&material(HEIGHT_DECAL, 150, 0));
        assert_eq!([0, 64, 128, 185, 255].map(|a| soil.cover(a, 1.0)), [255, 127, 0, 0, 0], "fills the ruts, the asphalt between them shows");
        assert_eq!([0, 64, 128, 255].map(|a| soil.cover(a, 0.25)), [255, 223, 191, 128], "a dirt road of its own: lower everywhere");
        let other = look(&material("land_mesh_combined", 150, 0));
        assert_eq!((other.order, other.cover(200, 1.0), other.cover(200, 0.5)), (0, 255, 128), "its variables mean something else");
    }
}
