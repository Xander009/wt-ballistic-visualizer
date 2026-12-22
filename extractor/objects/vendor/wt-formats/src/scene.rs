//! wtv patch: the static render scene of a level (`SCN` block): the meshes the level's author built into the map itself,
//! in world space (river banks, quays, walls, rail beds).
//!
//! Stream, as read by `RenderScene::loadBinary` (`prog/engine/shaders/scene_binload.cpp`), little endian:
//!
//! ```text
//! "scn2" u32 revision (0x20130524)
//! u32 textures, materials, vertex buffers, vertex data word (as in a DynModel)
//! u32 lightmaps (0), lightmap format, f32 x2 lightmap scales
//! u32 objects, fade objects, lighting objects, object table bytes, bytes left
//! i32 per texture     index into the level's texture names (DxP2), -1 none
//! vertex data         as in a DynModel, but with the materials in its header
//! zlib stream         the object table, then the ShaderMesh of every LOD of every object
//! ```
//!
//! A material is 168 bytes: f32 colours[17], u32 shader name offset, [8], i32 texture[16] (-1 none), u32
//! offset and count of its variables (16 bytes each), [16].
//! An object is 112 bytes: [16], LOD table, bounding sphere and range f32[6], box f32[6], [24], name pointer (-1
//! none); a LOD is 16 bytes: u64 mesh bytes, f32 range squared, [4].

use crate::block::{read_block, unpack_block};
use crate::dynmodel::channel::{E3DCOLOR, FLOAT2, FLOAT3, FLOAT4, NORMAL, POSITION, SHORT4, SHORT4N, TEXCOORD};
use crate::dynmodel::{invalid, read_buffers, read_mesh, read_vertex_data, vertex_bytes, Checked, Elem, VData, Vertex};
use crate::reader::{check_table, Reader};
use crate::{unpack, Result};

/// How an element is shaded: its shader, and its textures as indices into the level's texture names.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Material {
    pub shader: String,
    pub textures: Vec<Option<usize>>,
    /// The shader's own variables in its order (which the files don't name), each a colour, f32, i32 or texture
    pub vars: Vec<[u32; 4]>,
}

/// One mesh of the scene, at its finest LOD. Its vertices are in world space.
#[derive(Debug, Clone)]
pub struct Object {
    pub name: String,
    pub bbox: [[f32; 3]; 2],
    pub elems: Vec<Elem>,
}

/// A level's static render scene.
#[derive(Debug, Clone)]
pub struct Scene {
    pub materials: Vec<Material>,
    pub vdata: Vec<VData>,
    pub objects: Vec<Object>,
}

const MATERIAL_BYTES: usize = 168;
const OBJECT_BYTES: usize = 112;

impl Scene {
    /// Reads the payload of a level's `SCN` block.
    pub fn parse(data: &[u8]) -> Result<Self> {
        let mut r = Reader::new(data);
        if r.take(4)? != b"scn2" {
            return Err(invalid("not a scn2 scene"));
        }
        r.skip(4)?;
        let (textures, _materials, _buffers, word) = (r.size()?, r.size()?, r.size()?, r.u32()?);
        r.skip(16)?;
        let (count, _fade, _lit, table_bytes, _rest) = (r.size()?, r.size()?, r.size()?, r.size()?, r.size()?);
        check_table(data, r.pos(), textures, 4)?;
        let texture = (0..textures).map(|_| Ok(r.u32()? as i32)).collect::<Result<Vec<_>>>()?;
        if count == 0 {
            return Ok(Scene { materials: Vec::new(), vdata: Vec::new(), objects: Vec::new() });
        }
        let (vdata, materials) = read_shaded(&mut r, data, word, &texture)?;

        let raw = unpack::zlib(r.rest())?;
        let checked = Checked::new(&vdata);
        let mut meshes = Reader::new(&raw);
        let table = meshes.take(table_bytes)?;
        let mut t = Reader::new(table);
        let (at, n) = (t.size()?, t.size()?);
        if n != count {
            return Err(invalid(format!("the scene has {n} objects, not {count}")));
        }
        check_table(table, at, n, OBJECT_BYTES)?;
        let mut objects = Vec::with_capacity(n);
        for i in 0..n {
            let mut o = Reader::at(table, at + i * OBJECT_BYTES + 16)?;
            let (lod_at, lods) = (o.size()?, o.size()?);
            o.skip(8 + 24)?;
            let mut bbox = [[0.0; 3]; 2];
            for v in bbox.iter_mut().flatten() {
                *v = o.f32()?;
            }
            o.skip(24)?;
            let name = match o.u32()? as i32 {
                -1 => String::new(),
                at => Reader::at(table, at as usize)?.cstr()?,
            };
            check_table(table, lod_at, lods, 16)?;
            let mut elems = Vec::new();
            for l in 0..lods {
                let size = Reader::at(table, lod_at + l * 16)?.size()?;
                let mesh = meshes.take(size)?;
                if l == 0 {
                    elems = read_mesh(mesh, 0, &checked)?;
                }
            }
            objects.push(Object { name, bbox, elems });
        }
        Ok(Scene { materials, vdata, objects })
    }

    /// Decodes vertex `index` of `buffer`, one of this scene's.
    pub fn vertex(&self, buffer: &VData, index: usize) -> Result<Vertex> {
        let v = vertex_bytes(buffer, index)?;
        let f32_at = |o: usize| f32::from_le_bytes([v[o], v[o + 1], v[o + 2], v[o + 3]]);
        let mut out = Vertex::default();
        for c in &buffer.channels {
            let o = c.offset;
            match (c.usage, c.ty) {
                (POSITION, FLOAT3 | FLOAT4) => out.pos = [f32_at(o), f32_at(o + 4), f32_at(o + 8)],
                (NORMAL, E3DCOLOR) => out.normal = [v[o + 2], v[o + 1], v[o]].map(|b| f32::from(b) / 127.5 - 1.0),
                _ => {}
            }
        }
        Ok(out)
    }
}

/// The mesh part of a level's `lmap` block (`LandMeshManager::loadMeshData`): u32 textures, materials, vertex buffers,
/// vertex data word; the texture names; vertex data as in a scene; a block with a block per cell holding blocks of
/// ShaderMeshes (LODs of the land, decals, ground with a material of its own).
#[derive(Debug, Clone)]
pub struct LandCells {
    pub textures: Vec<String>,
    pub materials: Vec<Material>,
    pub vdata: Vec<VData>,
    /// Per cell what is drawn over its plain ground, in this order: ground with a material of its own, then decals
    /// (roads, rail beds, dirt)
    pub cells: Vec<Vec<Elem>>,
}

impl LandCells {
    /// Reads `data` from where the `lmap` block's mesh offset points, for a landmesh of `count` cells.
    pub fn parse(data: &[u8], count: usize) -> Result<Self> {
        let mut r = Reader::new(data);
        let (n, _materials, _buffers, word) = (r.size()?, r.size()?, r.size()?, r.u32()?);
        let table = read_block(&mut r)?;
        let mut t = Reader::new(table);
        let (at, named) = (t.size()?, t.size()?);
        if named != n {
            return Err(invalid(format!("the landmesh names {named} textures, not {n}")));
        }
        check_table(table, at, n, 4)?;
        let textures = (0..n).map(|i| Reader::at(table, Reader::at(table, at + i * 4)?.size()?)?.cstr()).collect::<Result<Vec<_>>>()?;
        let index: Vec<i32> = (0..n as i32).collect();
        let (vdata, materials) = read_shaded(&mut r, data, word, &index)?;
        let checked = Checked::new(&vdata);
        let mut all = Reader::new(read_block(&mut r)?);
        let mut cells = Vec::new();
        for _ in 0..count {
            let mut c = Reader::new(read_block(&mut all)?);
            read_block(&mut c)?;
            let (decals, own) = (read_block(&mut c)?, read_block(&mut c)?);
            let mut elems = Vec::new();
            for mesh in [own, decals].into_iter().filter(|b| !b.is_empty()) {
                elems.extend(read_mesh(mesh, 0, &checked)?);
            }
            cells.push(elems);
        }
        Ok(LandCells { textures, materials, vdata, cells })
    }

    /// Vertex `index` of `buffer`, one of these: x and z in its cell (-1 to 1), its texture coordinates and its opacity
    /// (the position's fourth number; roads fade by it).
    pub fn vertex(&self, buffer: &VData, index: usize) -> Result<([f32; 2], [f32; 2], f32)> {
        let v = vertex_bytes(buffer, index)?;
        let short = |o: usize| f32::from(i16::from_le_bytes([v[o], v[o + 1]])) / 32767.0;
        let float = |o: usize| f32::from_le_bytes([v[o], v[o + 1], v[o + 2], v[o + 3]]);
        let (mut at, mut uv, mut opacity) = ([0.0; 2], [0.0; 2], 1.0);
        for c in buffer.channels.iter().filter(|c| c.index == 0) {
            let o = c.offset;
            match (c.usage, c.ty) {
                (POSITION, SHORT4N) => (at, opacity) = ([short(o), short(o + 4)], short(o + 6)),
                (POSITION, SHORT4) => at = [short(o), short(o + 4)],
                (TEXCOORD, FLOAT2) => uv = [float(o), float(o + 4)],
                _ => {}
            }
        }
        Ok((at, uv, opacity))
    }
}

/// Vertex data whose header also holds the materials.
fn read_shaded(r: &mut Reader, data: &[u8], word: u32, texture: &[i32]) -> Result<(Vec<VData>, Vec<Material>)> {
    if word & 0xE000_0000 == 0xC000_0000 {
        let all = unpack_block(read_block(r)?, unpack::MAX_UNPACKED)?;
        return Ok((read_buffers(&all, (word & 0x3FFF_FFFF) as usize)?, read_materials(&all, texture)?));
    }
    let stored = Reader::at(data, r.pos())?.rest();
    Ok((read_vertex_data(r, word)?, read_materials(stored, texture)?))
}

fn read_materials(header: &[u8], texture: &[i32]) -> Result<Vec<Material>> {
    let mut h = Reader::new(header);
    let (at, count) = (h.size()?, h.size()?);
    check_table(header, at, count, MATERIAL_BYTES)?;
    (0..count)
        .map(|i| {
            let mut m = Reader::at(header, at + i * MATERIAL_BYTES + 68)?;
            let shader = Reader::at(header, m.size()?)?.cstr()?;
            m.skip(8)?;
            let textures = (0..16).map(|_| Ok(usize::try_from(m.u32()? as i32).ok().and_then(|t| usize::try_from(*texture.get(t)?).ok()))).collect::<Result<_>>()?;
            let (at, count) = (m.size()?, m.size()?);
            check_table(header, at, count, 16)?;
            let mut v = Reader::at(header, at)?;
            let vars = (0..count).map(|_| Ok([v.u32()?, v.u32()?, v.u32()?, v.u32()?])).collect::<Result<_>>()?;
            Ok(Material { shader, textures, vars })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn words(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    /// One object "bank" at two LODs, drawn with material "simple_aces" and the level's texture 5; its vertex data stored
    fn scene() -> Vec<u8> {
        // vertex data header: material table, buffer table, the material, the buffer, its declaration, the shader's name
        let mut h = words(&[32, 1, 0, 0, 32 + 168, 1, 0, 0]);
        let mut material = vec![0u8; 168];
        material[68..72].copy_from_slice(&244u32.to_le_bytes());
        for t in 0..16u32 {
            let at = 80 + t as usize * 4;
            material[at..at + 4].copy_from_slice(&if t == 0 { 1 } else { u32::MAX }.to_le_bytes());
        }
        h.extend(material);
        h.extend(words(&[3, 12, 6, 0, 232, 1, 0, 0])); // 3 vertices of 12 bytes, 6 bytes of indices
        h.extend(words(&[FLOAT3 << 16, POSITION, 0]));
        h.extend(b"simple_aces\0");
        let mut d = b"scn2".to_vec();
        d.extend(words(&[0x2013_0524, 2, 1, 1, h.len() as u32, 0, 0, 0, 0, 1, 0, 0, 168, 0]));
        d.extend(words(&[9, 5])); // textures
        d.extend(&h);
        d.extend([10.0f32, 1.0, 20.0, 11.0, 1.0, 20.0, 10.0, 3.0, 21.0].iter().flat_map(|v| v.to_le_bytes()));
        d.extend([0u16, 1, 2].iter().flat_map(|v| v.to_le_bytes()));

        let mesh = |triangles: u32| {
            let mut m = words(&[40, 1, 0, 0, 0, 0, 0, 0, 0x8000_0000, 0]);
            m.extend(words(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, triangles, 0]));
            m
        };
        let mut z = words(&[16, 1, 0, 0]);
        z.extend(words(&[0, 0, 0, 0, 128, 2, 0, 0, 0, 0, 0, 0, 0, 0]));
        z.extend([10.0f32, 1.0, 20.0, 11.0, 3.0, 21.0].iter().flat_map(|v| v.to_le_bytes()));
        z.extend(words(&[0, 0, 0, 0, 0, 0, 160, 0]));
        z.extend(words(&[88, 0, 0, 0, 88, 0, 0, 0]));
        z.extend(b"bank\0\0\0\0");
        z.extend(mesh(1));
        z.extend(mesh(0));
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(&z).unwrap();
        d.extend(e.finish().unwrap());
        d
    }

    #[test]
    fn reads_the_finest_level_with_its_material() {
        let s = Scene::parse(&scene()).unwrap();
        assert_eq!(s.materials.len(), 1);
        assert_eq!((s.materials[0].shader.as_str(), s.materials[0].textures[0], s.materials[0].textures[1]), ("simple_aces", Some(5), None));
        let o = &s.objects[0];
        assert_eq!((o.name.as_str(), o.bbox, o.elems.len(), o.elems[0].triangles), ("bank", [[10.0, 1.0, 20.0], [11.0, 3.0, 21.0]], 1, 1));
        assert_eq!(s.vertex(&s.vdata[0], 2).unwrap().pos, [10.0, 3.0, 21.0]);
    }

    fn block(b: &[u8]) -> Vec<u8> {
        [&(b.len() as u32).to_le_bytes()[..], b].concat()
    }

    /// One cell with a decal of one triangle in texture "road*"
    fn land() -> Vec<u8> {
        let mut h = words(&[32, 1, 0, 0, 32 + 168, 1, 0, 0]);
        let mut material = vec![0u8; 168];
        material[68..72].copy_from_slice(&256u32.to_le_bytes());
        material[84..144].fill(0xFF); // only texture slot 0 is used, by texture 0
        material[144..148].copy_from_slice(&264u32.to_le_bytes());
        material[148] = 2;
        h.extend(material);
        h.extend(words(&[3, 16, 6, 0, 232, 2, 0, 0]));
        h.extend(words(&[SHORT4N << 16, POSITION, 0, FLOAT2 << 16, TEXCOORD, 0]));
        h.extend(b"decal\0\0\0");
        h.extend(words(&[7, 0, 0, 0, 255, 254, 253, 252]));
        let mut d = words(&[1, 1, 1, h.len() as u32]);
        d.extend(block(&[&words(&[24, 1, 0, 0])[..], b"road*\0\0\0", &words(&[16])].concat()));
        d.extend(&h);
        for (x, z, u, v) in [(-32767i16, 0i16, 0.0f32, 0.0f32), (32767, 0, 1.0, 0.0), (0, 32767, 0.5, 2.0)] {
            d.extend([x, 0, z, x.max(0)].iter().flat_map(|v| v.to_le_bytes()));
            d.extend([u, v].iter().flat_map(|v| v.to_le_bytes()));
        }
        d.extend([0u16, 1, 2].iter().flat_map(|v| v.to_le_bytes()));
        let mut mesh = words(&[40, 1, 0, 0, 0, 0, 0, 0, 0x8000_0000, 0]);
        mesh.extend(words(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]));
        let cell = [block(&[]), block(&mesh), block(&[])].concat();
        d.extend(block(&block(&cell)));
        d
    }

    #[test]
    fn reads_the_decals_of_a_landmesh_cell() {
        let l = LandCells::parse(&land(), 1).unwrap();
        assert_eq!((l.textures.as_slice(), l.cells.len(), l.cells[0].len()), (&["road*".to_string()][..], 1, 1));
        let e = &l.cells[0][0];
        assert_eq!((l.materials[e.material].textures[0], e.triangles), (Some(0), 1));
        assert_eq!(l.materials[e.material].vars, [[7, 0, 0, 0], [255, 254, 253, 252]]);
        assert_eq!(l.vertex(&l.vdata[e.vdata], 2).unwrap(), ([0.0, 1.0], [0.5, 2.0], 0.0));
        assert_eq!(l.vertex(&l.vdata[e.vdata], 1).unwrap().2, 1.0, "opacity");
        let d = land();
        for n in 0..d.len() {
            assert!(LandCells::parse(&d[..n], 1).is_err(), "cut at {n}");
        }
    }

    #[test]
    fn damaged_scenes_are_errors() {
        let d = scene();
        for n in 0..d.len() {
            assert!(Scene::parse(&d[..n]).is_err(), "cut at {n}");
        }
        assert!(Scene::parse(b"scn1").is_err());
    }
}
