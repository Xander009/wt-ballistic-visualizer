//! Map logic of the page that is not drawing: mission areas per game mode, zone shapes, valid positions,
//! the highest point, aim A -> B and the reach / hit / visibility sweeps.

use rayon::prelude::*;

use crate::core::{self, DEG, Key, Pt, Shell, SweepP, Terrain, Traj};
use crate::data::{Area, LoadedMap, Mission};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GameMode {
    Arcade,
    Realistic,
    Simulator,
}
impl GameMode {
    pub const ALL: [GameMode; 3] = [GameMode::Arcade, GameMode::Realistic, GameMode::Simulator];
    pub fn label(self) -> &'static str {
        match self {
            GameMode::Arcade => "Arcade",
            GameMode::Realistic => "Realistic",
            GameMode::Simulator => "Simulator",
        }
    }
    /// Which area variant a mode uses, in order of preference ("" = the unsuffixed area).
    fn order(self) -> [&'static str; 4] {
        match self {
            GameMode::Arcade => ["arcade", "", "realistic", "simulator"],
            GameMode::Realistic => ["realistic", "arcade", "", "simulator"],
            GameMode::Simulator => ["simulator", "", "realistic", "arcade"],
        }
    }
}

/// The mission's areas for a game mode. Mode templates give per mode an area variant (<group>_arcade, ...);
/// without one for the mode they fall back. Areas without mode variants apply to every mode.
pub fn mission_areas(m: &Mission, mode: GameMode) -> Vec<Area> {
    use std::collections::{HashMap, HashSet};
    let key = |a: &Area| format!("{}|{}", a.kind, a.group.as_deref().unwrap_or(&a.name));
    let mut variants: HashMap<String, HashSet<String>> = HashMap::new();
    for a in &m.areas {
        if let Some(md) = &a.mode {
            variants.entry(key(a)).or_default().insert(md.clone());
        }
    }
    for a in &m.areas {
        if a.mode.is_none() {
            if let Some(v) = variants.get_mut(&key(a)) {
                v.insert(String::new());
            }
        }
    }
    m.areas
        .iter()
        .filter(|a| match variants.get(&key(a)) {
            None => true,
            Some(vs) => mode.order().iter().find(|x| vs.contains(**x)).is_some_and(|x| a.mode.as_deref().unwrap_or("") == *x),
        })
        .cloned()
        .collect()
}

#[derive(Clone, Debug)]
pub enum Shape {
    Poly([[f64; 2]; 4]),
    Circle { c: [f64; 2], r: f64 },
}

/// Box: unit cube -0.5..0.5 scaled by the tm axes. Sphere / Cylinder: radius = axis length (unverified).
pub fn area_shape(a: &Area) -> Shape {
    let tm = &a.tm;
    let c = [tm[3][0], tm[3][2]];
    if a.shape == "Box" {
        let u = [tm[0][0] / 2.0, tm[0][2] / 2.0];
        let v = [tm[2][0] / 2.0, tm[2][2] / 2.0];
        return Shape::Poly([
            [c[0] - u[0] - v[0], c[1] - u[1] - v[1]],
            [c[0] + u[0] - v[0], c[1] + u[1] - v[1]],
            [c[0] + u[0] + v[0], c[1] + u[1] + v[1]],
            [c[0] - u[0] + v[0], c[1] - u[1] + v[1]],
        ]);
    }
    let r = if a.shape == "Sphere" || a.shape == "Cylinder" { tm[0][0].hypot(tm[0][2]) } else { 0.0 };
    Shape::Circle { c, r }
}

pub fn in_shape(sh: &Shape, x: f64, z: f64) -> bool {
    match sh {
        Shape::Poly(p) => {
            let mut inside = false;
            let mut j = p.len() - 1;
            for i in 0..p.len() {
                let ([xi, zi], [xj, zj]) = (p[i], p[j]);
                if (zi > z) != (zj > z) && x < (xj - xi) * (z - zi) / (zj - zi) + xi {
                    inside = !inside;
                }
                j = i;
            }
            inside
        }
        Shape::Circle { c, r } => (x - c[0]).hypot(z - c[1]) <= *r,
    }
}

impl Shape {
    /// x0, z0, x1, z1
    pub fn bbox(&self) -> [f64; 4] {
        match self {
            Shape::Poly(p) => p.iter().fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |b, q| [b[0].min(q[0]), b[1].min(q[1]), b[2].max(q[0]), b[3].max(q[1])]),
            Shape::Circle { c, r } => [c[0] - r, c[1] - r, c[0] + r, c[1] + r],
        }
    }
}

/// Outline colour of an area (0xRRGGBB).
pub fn area_color(a: &Area) -> u32 {
    match a.kind.as_str() {
        "battle" => 0xffffff,
        "capture" => 0xf2d14b,
        "kill" => 0xe2574c,
        _ => match a.team {
            Some(1) => 0x4fb3e8,
            Some(2) => 0xe98a3c,
            _ => 0xaaaaaa,
        },
    }
}

/// Battle areas and kill areas (red zones) of the selected mission and mode.
#[derive(Default, Clone, Debug)]
pub struct Zones {
    pub battle: Vec<Shape>,
    pub kill: Vec<Shape>,
}
impl Zones {
    pub fn of(areas: &[Area]) -> Self {
        Self {
            battle: areas.iter().filter(|a| a.kind == "battle").map(area_shape).collect(),
            kill: areas.iter().filter(|a| a.kind == "kill").map(area_shape).collect(),
        }
    }
    /// Inside the battle area (if any) and outside every kill zone.
    pub fn valid(&self, x: f64, z: f64) -> bool {
        (self.battle.is_empty() || self.battle.iter().any(|s| in_shape(s, x, z))) && !self.kill.iter().any(|s| in_shape(s, x, z))
    }
}

/// Highest bare ground a tank may stand on: inside the battle area (else the map bounds), outside every red zone.
pub fn highest_point(map: &LoadedMap, zones: &Zones) -> Option<(f64, f64, f64)> {
    let t = &map.t;
    let c = t.cell;
    let [mut x0, mut z0, mut x1, mut z1] = map.meta.bounds.unwrap_or([t.ox, t.oz, t.x1, t.z1]);
    if !zones.battle.is_empty() {
        let b = zones.battle.iter().map(Shape::bbox).fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |a, q| [a[0].min(q[0]), a[1].min(q[1]), a[2].max(q[2]), a[3].max(q[3])]);
        [x0, z0, x1, z1] = b;
    }
    let i0 = ((x0 - t.ox) / c).ceil().max(0.0) as usize;
    let i1 = (((x1 - t.ox) / c).floor().max(-1.0) as isize).min(t.w as isize - 1);
    let j0 = ((z0 - t.oz) / c).ceil().max(0.0) as usize;
    let j1 = (((z1 - t.oz) / c).floor().max(-1.0) as isize).min(t.hh as isize - 1);
    let mut best: Option<(f64, f64, f64)> = None;
    for j in j0 as isize..=j1 {
        for i in i0 as isize..=i1 {
            let h = t.h[j as usize * t.w + i as usize] as f64;
            if best.is_some_and(|b| h <= b.2) {
                continue; // shape tests only for a new maximum
            }
            let (x, z) = (t.ox + i as f64 * c, t.oz + j as f64 * c);
            if zones.valid(x, z) {
                best = Some((x, z, h));
            }
        }
    }
    best
}

// ------------------------------------------------------------------ tank hull on the surface

/// Footprint of a tank hull (m) for its pose on the ground: about a modern MBT's track length and width.
pub const HULL_LEN: f64 = 6.5;
pub const HULL_W: f64 = 3.4;

/// Pose of a tank at `p` heading along the unit vector `dir` (x, z): its forward, up and side axes (the rows of
/// the model's transform; the model faces +X) and the height of its base. Pitch and roll follow the surface where
/// tanks stand under the hull's front and back and its two sides: the ground, or the rock or object the tank stands on
/// (a wall next to a tank on the ground does not lift its side).
pub fn hull_pose(map: &LoadedMap, p: Pt, dir: (f64, f64)) -> ([f64; 3], [f64; 3], [f64; 3], f64) {
    let (dx, dz) = dir;
    let (sx, sz) = (-dz, dx); // the model's +Z side
    let (l2, w2) = (HULL_LEN / 2.0, HULL_W / 2.0);
    let mid = map.stand(p.x, p.z);
    let on_object = map.tr.src_at(p.x, p.z) != 0;
    let h = |f: f64, s: f64| {
        let (x, z) = (p.x + dx * f + sx * s, p.z + dz * f + sz * s);
        if !on_object {
            Some(map.t.height_at(x, z))
        } else {
            (map.tr.src_at(x, z) != 0).then(|| map.stand(x, z)) // None: past the object's edge
        }
    };
    // past an edge the hull goes on as on its other half
    let pair = |a: Option<f64>, b: Option<f64>| (a.or(b.map(|b| 2.0 * mid - b)).unwrap_or(mid), b.or(a.map(|a| 2.0 * mid - a)).unwrap_or(mid));
    let ((front, back), (side, other)) = (pair(h(l2, 0.0), h(-l2, 0.0)), pair(h(0.0, w2), h(0.0, -w2)));
    let norm = |v: [f64; 3]| { let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt(); v.map(|c| c / l) };
    let cross = |a: [f64; 3], b: [f64; 3]| [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
    let fwd = norm([dx * HULL_LEN, front - back, dz * HULL_LEN]);
    let up = norm(cross([sx * HULL_W, side - other, sz * HULL_W], fwd));
    let base = mid.max((front + back + side + other) / 4.0); // on a crest the hull rests on its middle
    (fwd, up, cross(fwd, up), base)
}

/// Where a gun aiming along `dir` (x, z) at elevation `e` (rad, over the horizon) points relative to the hull of a
/// hull_pose: degrees right of its nose, and degrees up from its deck.
pub fn on_hull(pose: &([f64; 3], [f64; 3], [f64; 3], f64), dir: (f64, f64), e: f64) -> (f64, f64) {
    let dot = |v: &[f64; 3]| e.cos() * (dir.0 * v[0] + dir.1 * v[2]) + e.sin() * v[1];
    // the side axis points left
    ((-dot(&pose.2)).atan2(dot(&pose.0)).to_degrees(), dot(&pose.1).clamp(-1.0, 1.0).asin().to_degrees())
}

/// The elevation over the horizon (rad) along `dir` at which a gun is `pitch` degrees up from the deck of a hull with
/// this up axis (on_hull the other way round).
pub fn over_horizon(up: &[f64; 3], dir: (f64, f64), pitch: f64) -> f64 {
    let a = up[0] * dir.0 + up[2] * dir.1;
    (pitch.to_radians().sin() / a.hypot(up[1])).clamp(-1.0, 1.0).asin() - a.atan2(up[1])
}

// ------------------------------------------------------------------ aim A -> B

#[derive(Clone, Debug, Default)]
pub struct Params {
    /// the gun's elevation limits straight ahead, degrees from the hull's deck
    pub p_min: f64,
    pub p_max: f64,
    /// how far the gun turns from the hull's nose, degrees (+ = right); None: all the way round
    pub yaw: Option<[f64; 2]>,
    /// elevation limits by where the gun points: yaw from, to, pitch from, to; the first row that holds the yaw counts.
    /// Empty: p_min..p_max everywhere
    pub rows: Vec<[f64; 4]>,
    pub range: f64,
    pub gun_h: f64,
    pub tgt_h: f64,
    /// the gun's largest deviation from the bore line, horizontal and vertical, degrees; None: no spread shown
    pub spread: Option<[f64; 2]>,
}

impl Params {
    /// The elevation limits `yaw` degrees right of the hull's nose; None: the gun doesn't turn there.
    fn pitch_at(&self, yaw: f64) -> Option<[f64; 2]> {
        // the game's ranges are not all within -180..180
        let holds = |lo: f64, hi: f64| [yaw, yaw - 360.0, yaw + 360.0].iter().any(|y| (lo..=hi).contains(y));
        if self.yaw.is_some_and(|[lo, hi]| !holds(lo, hi)) {
            return None;
        }
        Some(self.rows.iter().find(|r| holds(r[0], r[1])).map_or([self.p_min, self.p_max], |r| [r[2], r[3]]))
    }
}

pub struct Sol {
    pub e: f64,
    pub tr: Traj,
    pub t: f64,
    pub v: f64,
    pub blocked: Option<f64>,
    pub by: &'static str,
    /// where the shot can land: the outline of the impacts of shots leaving the bore at the edge of the spread
    pub spread: Vec<[f64; 3]>,
    /// the spread's cross-section at B's distance: where those shots pass B (the end of the cone from the muzzle)
    pub ring: Vec<[f64; 3]>,
}

/// Points on the outline of where shots fired at elevation `e` can land (see Params::spread).
const SPREAD_POINTS: usize = 32;
pub struct Aim {
    pub d: f64,
    pub dy: f64,
    pub y_a: f64,
    pub y_b: f64,
    pub g_a: f64,
    pub g_b: f64,
    pub los: Option<f64>,
    pub los_by: &'static str,
    pub sols: Vec<Sol>,
    pub dir: (f64, f64),
    /// how far the ground tilts A's hull nose up, degrees
    pub tilt: f64,
    /// B's direction from the hull's nose, degrees (+ = right)
    pub yaw: f64,
    /// the elevations over the horizon the gun has towards B, degrees; None: it doesn't turn that far
    pub gun: Option<[f64; 2]>,
    /// without a solution: where the gun would have to point, degrees right of the nose and up from the deck
    pub need: Option<(f64, f64)>,
}

fn what(t: &Terrain, a: Pt, dir: (f64, f64), s: f64) -> &'static str {
    ["terrain", "an object", "trees/bushes"][t.src_at(a.x + dir.0 * s, a.z + dir.1 * s).min(2) as usize]
}

/// tc: what shots collide with, ts: what blocks sight, heading: where A's hull faces (azimuth).
#[allow(clippy::too_many_arguments)]
pub fn compute_aim(map: &LoadedMap, tc: &Terrain, ts: &Terrain, shell: &Shell, a: Pt, b: Pt, heading: f64, p: &Params) -> Aim {
    let t = &map.t;
    let (g_a, g_b) = (map.stand(a.x, a.z), map.stand(b.x, b.z));
    let (y_a, y_b) = (g_a + p.gun_h, g_b + p.tgt_h);
    let d = (b.x - a.x).hypot(b.z - a.z);
    let dy = y_b - y_a;
    let dir = if d > 0.0 { ((b.x - a.x) / d, (b.z - a.z) / d) } else { (0.0, 1.0) };
    let step = t.cell / 2.0;
    let los = core::los_blocked(ts, a, y_a, b, y_b, step);
    let pose = hull_pose(map, a, (heading.sin(), heading.cos()));
    let over = |pitch: f64| over_horizon(&pose.1, dir, pitch).to_degrees();
    let sight = dy.atan2(d);
    let yaw = on_hull(&pose, dir, sight).0;
    let gun = p.pitch_at(yaw).map(|l| l.map(over));
    let mut need = None;
    let sols = if d > 1.0 {
        // every elevation the gun has in some direction, then what it has where each solution points
        let (lo, hi) = p.rows.iter().fold((p.p_min, p.p_max), |(lo, hi), r| (lo.min(r[2]), hi.max(r[3])));
        let (mut es, wrong): (Vec<f64>, Vec<f64>) = core::solve_exact(shell, d, dy, y_a, over(lo), over(hi)).into_iter().partition(|&e| {
            let (yaw, pitch) = on_hull(&pose, dir, e);
            p.pitch_at(yaw).is_some_and(|[lo, hi]| (lo - 1e-3..=hi + 1e-3).contains(&pitch))
        });
        if es.is_empty() {
            // just over the sight line: where a flat shot at B leaves the gun
            let flat = || core::solve_exact(shell, d, dy, y_a, sight.to_degrees() - 0.5, sight.to_degrees() + 8.0).first().copied();
            need = wrong.first().copied().or_else(flat).map(|e| on_hull(&pose, dir, e));
        }
        es.drain(..)
            .map(|e| {
                let tr = core::simulate(shell, e, y_a, d + 1.0, Default::default());
                let blocked = core::path_blocked(tc, a, dir, &tr, d, step);
                // the edge of the spread: SPREAD_POINTS shots leaving the bore at the largest deviation around it
                let edge: Vec<(f64, f64)> = p.spread.map_or(vec![], |[h, v]| {
                    (0..SPREAD_POINTS).map(|k| { let th = k as f64 / SPREAD_POINTS as f64 * std::f64::consts::TAU; ((h * th.cos()).to_radians(), (v * th.sin()).to_radians()) }).collect()
                });
                let spread = edge.iter().filter_map(|&(dh, dv)| core::impact(tc, shell, a, y_a, dir, e, dh, dv, (d * 3.0).max(d + 2000.0), step)).collect();
                let ring = edge
                    .iter()
                    .map(|&(dh, dv)| {
                        let y = core::simulate(shell, e + dv, y_a, d + 1.0, Default::default()).at(Key::Y, d);
                        let (c, s) = (dh.cos(), dh.sin());
                        [a.x + (dir.0 * c + dir.1 * s) * d, y, a.z + (dir.1 * c - dir.0 * s) * d]
                    })
                    .collect();
                Sol { e, t: tr.at(Key::T, d), v: tr.at(Key::V, d), by: blocked.map_or("", |s| what(tc, a, dir, s)), blocked, tr, spread, ring }
            })
            .collect()
    } else {
        vec![]
    };
    Aim { d, dy, y_a, y_b, g_a, g_b, los, los_by: los.map_or("", |s| what(ts, a, dir, s)), sols, dir, tilt: pose.0[1].asin().to_degrees(), yaw, gun, need }
}

/// The heading (azimuth: 0 = +Z, north, clockwise to +X, east) a tank spawned in the spawn zone `a` faces: the zone's
/// local +X axis (it points towards the enemy's spawns in 96 % of the game's tank spawn zones).
pub fn spawn_heading(a: &Area) -> f64 {
    a.tm[0][0].atan2(a.tm[0][2])
}

/// What the game's compass reads for an azimuth (rad): whole degrees, 0 to 359.
pub fn compass_deg(az: f64) -> i64 {
    (az.to_degrees().round() as i64).rem_euclid(360)
}

pub fn mil(r: f64) -> String {
    format!("{:.1}", r * 3200.0 / std::f64::consts::PI)
}

/// The aim card text, one (text, kind) per line: kind 0 normal, 1 good, 2 bad.
pub fn aim_lines(aim: &Aim, p: &Params) -> Vec<(String, u8)> {
    let mut out = vec![];
    let los_ang = aim.dy.atan2(aim.d);
    let az = (aim.dir.0.atan2(aim.dir.1) / DEG + 360.0) % 360.0;
    out.push((format!("Distance   {:.1} m (slant {:.1} m)", aim.d, aim.d.hypot(aim.dy)), 0));
    out.push((format!("Height     A {:.1}  B {:.1}  Δ {}{:.1} m", aim.g_a, aim.g_b, if aim.dy >= 0.0 { "+" } else { "" }, aim.dy), 0));
    out.push((format!("Azimuth    {az:.1}°   LOS {:.2}°", los_ang / DEG), 0));
    match (aim.gun, p.yaw) {
        (Some([lo, hi]), _) => out.push((format!("Hull       nose {:+.1}°, gun {lo:+.1}..{hi:+.1}° towards B", aim.tilt), 0)),
        (None, turn) => {
            let [lo, hi] = turn.unwrap_or_default();
            out.push((format!("Gun can't turn to B: {:.0}° {} of the hull, it turns {lo:+.0}..{hi:+.0}°", aim.yaw.abs(), if aim.yaw < 0.0 { "left" } else { "right" }), 2));
        }
    }
    match aim.los {
        None => out.push(("Sight line CLEAR".into(), 1)),
        Some(s) => out.push((format!("Sight line BLOCKED at {s:.0} m by {}", aim.los_by), 2)),
    }
    if aim.d > 1.0 && aim.sols.is_empty() {
        match aim.need {
            Some((yaw, pitch)) => {
                if let Some([lo, hi]) = p.pitch_at(yaw) {
                    out.push((format!("Gun can't aim at B: needs {pitch:+.1}° on the hull, it has {lo:+.1}..{hi:+.1}° there"), 2));
                }
            }
            None => out.push((format!("No solution within pitch {}..{}° (out of range?)", p.p_min, p.p_max), 2)),
        }
    }
    for (i, q) in aim.sols.iter().enumerate() {
        let hold = aim.d * q.e.tan() - aim.dy;
        let name = if aim.sols.len() > 1 { if i > 0 { "High arc" } else { "Low arc" } } else { "Solution" };
        out.push((String::new(), 0));
        match q.blocked {
            None => out.push((format!("{name}: HITS"), 1)),
            Some(s) => out.push((format!("{name}: BLOCKED at {s:.0} m by {}", q.by), 2)),
        }
        out.push((format!("  gun elev   {:.3}°  ({} mil)", q.e / DEG, mil(q.e)), 0));
        out.push((format!("  over LOS   {} mil  = aim {hold:.2} m above B", mil(q.e - los_ang)), 0));
        out.push((format!("  flight     {:.2} s, impact {:.0} m/s", q.t, q.v), 0));
        if let Some([h, v]) = p.spread {
            out.push((format!("  spread     ±{:.2} m sideways, ±{:.2} m up/down at B", aim.d * h.to_radians().tan(), aim.d * v.to_radians().tan()), 0));
        }
    }
    out
}

// ------------------------------------------------------------------ sweeps

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SweepKind {
    Reach,
    Hit,
    View,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Perf {
    Fast,
    Balanced,
    Precise,
}
impl Perf {
    pub const ALL: [Perf; 3] = [Perf::Fast, Perf::Balanced, Perf::Precise];
    /// rays, distance step m, elevation step deg
    pub fn values(self) -> (usize, f64, f64) {
        match self {
            Perf::Fast => (360, 8.0, 0.1),
            Perf::Balanced => (720, 4.0, 0.05),
            Perf::Precise => (1440, 2.0, 0.02),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Perf::Fast => "Fast: 360 rays, 8 m, 0.1°",
            Perf::Balanced => "Balanced: 720 rays, 4 m, 0.05°",
            Perf::Precise => "Precise: 1440 rays, 2 m, 0.02°",
        }
    }
}

/// A sweep result drawn over the map: square RGBA image (+Z up) covering x0..x0+size, z0..z0+size.
pub struct Overlay {
    pub kind: SweepKind,
    pub img: image::RgbaImage,
    pub x0: f64,
    pub z0: f64,
    pub size: f64,
    pub km2: f64,
}

/// What the result of a sweep depends on, to tell when one on screen no longer belongs to the settings. map: which
/// loaded map (its address), veg: whether trees block, zones: what the result is clipped to.
pub fn sweep_key(kind: SweepKind, map: usize, shell: &Shell, pt: Pt, p: &Params, veg: bool, zones: Option<&Zones>) -> String {
    let all = format!("{kind:?} {map} {pt:?} {veg} {} {} {}", p.range, p.gun_h, p.tgt_h);
    if kind == SweepKind::View {
        return all;
    }
    format!("{all} {shell:?} {} {} {zones:?}", p.p_min, p.p_max)
}

/// Runs a sweep on all cores (rayon, one chunk of rays per task) and rasterises it like finishSweep().
/// t: the surface the sweep collides with (tc for reach/hit, ts for view); zones: None = no clipping.
/// The shooter's hull faces its target (a tank can turn), tilted by the ground it stands on.
#[allow(clippy::too_many_arguments)]
pub fn run_sweep(kind: SweepKind, map: &LoadedMap, t: &Terrain, shell: &Shell, pt: Pt, p: &Params, perf: Perf, zones: Option<&Zones>) -> Overlay {
    let (n_az, ds, e_step) = perf.values();
    let y_pt = map.stand(pt.x, pt.z);
    let sp = SweepP { n_az, ds, range: p.range, gun_h: p.gun_h, tgt_h: p.tgt_h, y_pt };
    let lim = |at: Pt, dir: (f64, f64)| {
        let up = hull_pose(map, at, dir).1;
        [over_horizon(&up, dir, p.p_min), over_horizon(&up, dir, p.p_max)]
    };
    let tab = (kind != SweepKind::View).then(|| {
        let y_alt = y_pt + if kind == SweepKind::Reach { p.gun_h } else { p.tgt_h };
        // the elevations any hull of this sweep gives the gun, at most 30° of tilt: no tank stands on more
        let steps = if kind == SweepKind::Reach { 1 } else { (p.range / ds).ceil() as usize };
        let [lo, hi] = (0..n_az)
            .into_par_iter()
            .map(|a| {
                let (dx, dz) = core::ray_dir(a, n_az);
                (0..steps)
                    .map(|i| match kind {
                        SweepKind::Reach => (pt, (dx, dz)),
                        _ => { let s = (i + 1) as f64 * ds; (Pt { x: pt.x + dx * s, z: pt.z + dz * s }, (-dx, -dz)) }
                    })
                    .filter(|(at, _)| t.reaches(at.x, at.z))
                    .fold([f64::MAX, f64::MIN], |[lo, hi], (at, dir)| { let l = lim(at, dir); [lo.min(l[0]), hi.max(l[1])] })
            })
            .reduce(|| [f64::MAX, f64::MIN], |a, b| [a[0].min(b[0]), a[1].max(b[1])]);
        let (lo, hi) = (lo.to_degrees().max(p.p_min - 30.0).max(-89.0), hi.to_degrees().min(p.p_max + 30.0).min(89.0));
        core::build_table(shell, lo, hi + e_step, e_step, y_alt, t.extent()[4] - 10.0, p.range, ds)
    });
    let n = tab.as_ref().map_or((p.range / ds).ceil() as usize + 1, |t| t.n);
    let chunk = 8;
    let parts: Vec<Vec<u8>> = (0..n_az.div_ceil(chunk))
        .into_par_iter()
        .map(|c| {
            let (a0, a1) = (c * chunk, ((c + 1) * chunk).min(n_az));
            match (kind, &tab) {
                (SweepKind::Reach, Some(tab)) => core::sweep_reach(t, tab, pt, &sp, &lim, a0, a1),
                (SweepKind::Hit, Some(tab)) => core::sweep_hit(t, tab, pt, &sp, &lim, a0, a1),
                _ => core::sweep_view(t, pt, &sp, a0, a1),
            }
        })
        .collect();
    let all = parts.concat();

    let r = (n - 1) as f64 * ds;
    let nn = 2048.min((2.0 * r / ds).ceil() as u32);
    let px = 2.0 * r / nn as f64;
    let view = kind == SweepKind::View;
    let col = |v: u8| -> [u8; 4] {
        if view {
            match v {
                0 => [0, 0, 0, 110],
                1 => [88, 196, 114, 110],
                2 => [226, 60, 50, 235],
                3 => [240, 150, 40, 235],
                _ => [250, 230, 60, 235],
            }
        } else if kind == SweepKind::Reach {
            [88, 196, 114, 120]
        } else {
            [[0, 0, 0, 0], [88, 196, 114, 120], [233, 138, 60, 120], [79, 179, 232, 120]][v.min(3) as usize]
        }
    };
    let rows: Vec<(Vec<u8>, u32)> = (0..nn)
        .into_par_iter()
        .map(|iy| {
            let mut row = vec![0u8; nn as usize * 4];
            let mut cells = 0;
            for ix in 0..nn {
                let dx = (ix as f64 + 0.5) * px - r;
                let dz = r - (iy as f64 + 0.5) * px;
                let i = (dx.hypot(dz) / ds).round() as usize;
                if i >= n || i == 0 {
                    continue;
                }
                let mut az = dx.atan2(dz);
                if az < 0.0 {
                    az += 2.0 * std::f64::consts::PI;
                }
                let v = all[((az / (2.0 * std::f64::consts::PI) * n_az as f64).round() as usize % n_az) * n + i];
                let (x, z) = (pt.x + dx, pt.z + dz);
                if (v == 0 && !view) || !map.t.reaches(x, z) || (!view && zones.is_some_and(|zs| !zs.valid(x, z))) {
                    continue;
                }
                if !view && map.tr.src_at(x, z) == 1 {
                    continue; // no tank inside a building
                }
                row[ix as usize * 4..ix as usize * 4 + 4].copy_from_slice(&col(v));
                if v != 0 {
                    cells += 1;
                }
            }
            (row, cells)
        })
        .collect();
    let cells: u32 = rows.iter().map(|r| r.1).sum();
    let img = image::RgbaImage::from_raw(nn, nn, rows.into_iter().flat_map(|r| r.0).collect()).expect("overlay size");
    Overlay { kind, img, x0: pt.x - r, z0: pt.z - r, size: 2.0 * r, km2: cells as f64 * px * px / 1e6 }
}

/// The sectors of the game's map in a battle. The game shows a square view around the battle area, with lines from the
/// area's own north-west corner. Rows a, b, c from the north, columns 1, 2, 3 from the west.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sectors {
    /// x, z of the north-west corner of the first sector with a name (it can lie outside the view)
    pub a1: [f64; 2],
    pub step: f64,
    /// what the game's map shows: x, z of its north-west corner, its side
    pub view: [f64; 3],
}

/// The sectors for a mission's areas on a map with these bounds; None without a battle area. The rules come from pictures
/// of the game's map (27 pictures, 17 levels, lines within 3 m).
/// shortcut: several battle areas count as one around them all, not seen in a picture; check one if a mission has them.
pub fn battle_sectors(areas: &[Area], bounds: Option<[f64; 4]>) -> Option<Sectors> {
    let b = areas.iter().filter(|a| a.kind == "battle").map(|a| area_shape(a).bbox()).reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])?;
    let m = bounds.unwrap_or([f64::MIN, f64::MIN, f64::MAX, f64::MAX]);
    let side = (b[2] - b[0]).max(b[3] - b[1]).min(m[2] - m[0]).min(m[3] - m[1]);
    let x = ((b[0] + b[2] - side) / 2.0).min(m[2] - side).max(m[0]);
    let z = ((b[1] + b[3] + side) / 2.0).max(m[1] + side).min(m[3]);
    let seventh = side / 7.0 + 0.01; // an exact multiple stays one
    let round = if seventh < 200.0 { 10.0 } else if seventh < 350.0 { 25.0 } else { 50.0 };
    let step = ((seventh / round).floor() * round).max(10.0);
    // sectors before the area's edge: a first one cut to half or less has no name
    let before = |cut: f64| (cut / step - 0.5 - 1e-6).ceil() * step;
    Some(Sectors { a1: [b[0] - before(b[0] - x), b[3] + before(z - b[3])], step, view: [x, z, side] })
}

impl Sectors {
    /// The level's own grid (see MapMeta::sectors), for missions without a battle area.
    pub fn of_level([x, z, step, size]: [f64; 4]) -> Self {
        Sectors { a1: [x, z], step, view: [x, z, size] }
    }
    /// The lines, the view's edges included: x from west to east, z from north to south.
    pub fn lines(&self) -> (Vec<f64>, Vec<f64>) {
        let [x, z, side] = self.view;
        let inner = |first: f64| (0..).map(move |k| first + k as f64 * self.step).skip_while(|d| *d <= 0.0).take_while(move |d| *d < side);
        let line = |first: f64| std::iter::once(0.0).chain(inner(first)).chain([side]);
        (line(self.a1[0] - x).map(|d| x + d).collect(), line(z - self.a1[1]).map(|d| z - d).collect())
    }
    /// Names of the columns with the x of their middle, and of the rows with its z: those whose middle is in view.
    pub fn names(&self) -> (Vec<(String, f64)>, Vec<(String, f64)>) {
        let [x, z, side] = self.view;
        let mid = |k: usize| (k as f64 + 0.5) * self.step;
        let cols = (0..).map(|k| ((k + 1).to_string(), self.a1[0] + mid(k))).take_while(|c| c.1 < x + side);
        let rows = (0..26).map(|k| (char::from(b'a' + k as u8).to_string(), self.a1[1] - mid(k))).take_while(|r| r.1 > z - side);
        (cols.collect(), rows.collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(name: &str, kind: &str, mode: Option<&str>) -> Area {
        Area { name: name.into(), kind: kind.into(), team: None, shape: "Box".into(), tm: [[2.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 2.0], [0.0, 0.0, 0.0]], mode: mode.map(Into::into), group: Some(name.split('_').next().unwrap().into()), rank: None }
    }

    #[test]
    fn mode_variants_fall_back_like_the_page() {
        let m = Mission { name: "m".into(), areas: vec![area("kill_a", "kill", None), area("kill_a", "kill", Some("simulator")), area("battle_x", "battle", Some("arcade"))], aa: vec![] };
        let names = |md| mission_areas(&m, md).iter().map(|a| a.mode.clone().unwrap_or_default()).collect::<Vec<_>>();
        assert_eq!(names(GameMode::Simulator), ["simulator", "arcade"]);
        assert_eq!(names(GameMode::Realistic), ["", "arcade"]); // realistic falls back to arcade, then ""
    }

    #[test]
    fn spawn_heading_is_the_zone_x_axis_on_the_compass() {
        let mut a = area("t1_spawn", "spawn", None);
        a.tm[0] = [0.0, 0.0, -10.0]; // +X along -Z: facing south
        assert_eq!(compass_deg(spawn_heading(&a)), 180);
        a.tm[0] = [-10.0, 0.0, 0.0]; // along -X: west
        assert_eq!(compass_deg(spawn_heading(&a)), 270);
    }

    #[test]
    fn box_shape_and_inside() {
        let s = area_shape(&area("b", "battle", None));
        assert!(in_shape(&s, 0.5, 0.5));
        assert!(!in_shape(&s, 1.5, 0.0));
    }

    #[test]
    fn highest_point_matches_the_page() {
        let dir = crate::data::Store::open();
        let Ok((meta, h16)) = crate::data::load_map(&dir, "avg_american_valley") else { return };
        let map = LoadedMap::new(meta, h16);
        for m in &map.meta.missions {
            for mode in GameMode::ALL {
                let (_, _, h) = highest_point(&map, &Zones::of(&mission_areas(m, mode))).unwrap();
                assert_eq!(format!("{h:.2}"), "85.13", "{} {mode:?}", m.name); // checked against a scan of every cell; a mesa top that only the landmesh has
            }
        }
    }
}

#[cfg(test)]
mod sweep_tests {
    use super::*;
    /// A in the map border zone: some ground is reachable, none of it inside the battle area outside red zones.
    #[test]
    fn reach_on_american_valley() {
        let dir = crate::data::Store::open();
        let Ok((meta, h16)) = crate::data::load_map(&dir, "avg_american_valley") else { return };
        let map = LoadedMap::new(meta, h16);
        let idx = crate::data::load_index(&dir).unwrap();
        let sh = idx.tanks.iter().find(|t| t.id == "us_m3_stuart").unwrap().guns[0].shells[0].clone();
        let areas = mission_areas(map.meta.missions.iter().find(|m| m.name.ends_with("_dom")).unwrap(), GameMode::Realistic);
        let cap = areas.iter().find(|a| a.kind == "capture").unwrap();
        let pt = Pt { x: cap.tm[3][0] - 600.0, z: cap.tm[3][2] - 200.0 };
        let p = Params { p_min: -10.0, p_max: 20.0, range: 2500.0, gun_h: 2.0, tgt_h: 1.5, spread: None, ..Default::default() };
        let all = run_sweep(SweepKind::Reach, &map, &map.tr, &sh, pt, &p, Perf::Fast, None);
        let z = Zones::of(&areas);
        let clip = run_sweep(SweepKind::Reach, &map, &map.tr, &sh, pt, &p, Perf::Fast, Some(&z));
        assert!(!z.valid(pt.x, pt.z));
        assert!(all.km2 > 0.1, "{}", all.km2);
        assert!(clip.km2 < all.km2);
    }
}

#[cfg(test)]
mod stand_tests {
    use super::*;
    /// A and B clicked onto a rock or other solid object stand on its top, not on the ground inside it.
    #[test]
    fn points_stand_on_objects() {
        let store = crate::data::Store::open();
        let Ok((meta, h16)) = crate::data::load_map(&store, "avg_normandy") else { return };
        let mut map = LoadedMap::new(meta, h16);
        map.set_objects(crate::data::load_objects(&store, "avg_normandy").unwrap()).unwrap();
        let (t, tr) = (&map.t, &map.tr);
        let i = (0..t.h.len()).find(|&i| tr.h[i] - t.h[i] > 4.0).expect("an object on the map");
        let a = Pt { x: t.ox + (i % t.w) as f64 * t.cell, z: t.oz + (i / t.w) as f64 * t.cell };
        let b = Pt { x: a.x + 300.0, z: a.z };
        let idx = crate::data::load_index(&store).unwrap();
        let sh = &idx.tanks[0].guns[0].shells[0];
        let p = Params { p_min: -10.0, p_max: 20.0, range: 2500.0, gun_h: 2.0, tgt_h: 1.5, spread: None, ..Default::default() };
        let aim = compute_aim(&map, tr, tr, sh, a, b, 0.0, &p);
        assert!((aim.g_a - tr.height_at(a.x, a.z)).abs() < 1e-9);
        assert!(aim.g_a > t.height_at(a.x, a.z) + 3.0);
        assert!((aim.y_a - aim.g_a - 2.0).abs() < 1e-9);
    }
}

#[cfg(test)]
mod pose_tests {
    use super::*;
    use crate::data::MapMeta;

    /// A hillside rising 10 % towards +Z: a tank heading up it pitches by atan(0.1), across it rolls by the same.
    #[test]
    fn hull_follows_the_slope() {
        let (w, cell) = (101, 2.0);
        let h16: Vec<u16> = (0..w * w).map(|i| (((0.1 * (i / w) as f64 * cell) + 50.0) / 250.0 * 65535.0).round() as u16).collect();
        let meta = MapMeta { name: "slope".into(), bounds: None, width: w, height: w, cell, ox: 0.0, oz: 0.0, hmin: -50.0, hmax: 200.0, missions: vec![], water: None, lakes: vec![], sectors: None };
        let map = LoadedMap::new(meta, h16);
        let p = Pt { x: 100.0, z: 100.0 };
        let (f, u, s, base) = hull_pose(&map, p, (0.0, 1.0));
        assert!((f[1].atan2(f[2]) - 0.1f64.atan()).abs() < 1e-3, "pitch {f:?}");
        assert!((s[1]).abs() < 1e-6 && u[1] > 0.99);
        assert!((base - 10.0).abs() < 0.05, "base {base}");
        let (f, u, s, _) = hull_pose(&map, p, (1.0, 0.0));
        assert!(f[1].abs() < 1e-6, "no pitch across the slope");
        assert!((s[1].abs() - (0.1f64.atan()).sin()).abs() < 1e-3, "roll {s:?}");
        assert!(u[1] > 0.99);
        let (f, ..) = hull_pose(&map, p, (0.0, -1.0));
        assert!(f[1] < 0.0, "nose down going downhill");
    }
}

#[cfg(test)]
mod gun_limit_tests {
    use super::*;
    use crate::data::MapMeta;
    const N: usize = 501;
    const NORTH: f64 = 0.0;
    const A: Pt = Pt { x: 500.0, z: 500.0 };
    const B: Pt = Pt { x: 500.0, z: 900.0 };

    /// 1 km of ground rising by `slope` towards +Z
    fn map(slope: f64) -> LoadedMap {
        let h16 = (0..N * N).map(|i| ((slope * (i / N) as f64 * 2.0 + 50.0) / 250.0 * 65535.0).round() as u16).collect();
        LoadedMap::new(MapMeta { name: "slope".into(), bounds: None, width: N, height: N, cell: 2.0, ox: 0.0, oz: 0.0, hmin: -50.0, hmax: 200.0, missions: vec![], water: None, lakes: vec![], sectors: None }, h16)
    }
    fn shell() -> Shell {
        Shell { kind: String::new(), v0: 1640.0, m: 4.3, cal: 0.032, cx: 0.3, name: String::new(), cx_est: false }
    }
    fn gun(p_min: f64, p_max: f64) -> Params {
        Params { p_min, p_max, range: 450.0, gun_h: 2.0, tgt_h: 1.5, ..Default::default() }
    }
    fn aim(m: &LoadedMap, b: Pt, heading: f64, p: &Params) -> Aim {
        compute_aim(m, &m.tr, &m.tr, &shell(), A, b, heading, p)
    }

    #[test]
    fn a_wall_beside_the_tank_does_not_tilt_it() {
        let mut m = map(0.0);
        let mut roof = core::Grid { base: 2.0, scale: 0.05, q: vec![0; N * N] };
        for j in 0..N { roof.q[j * N + 252] = 200; } // 12 m high, 4 m east of A
        m.tr = Terrain::new(&m.meta.terrain_meta(), &m.h16, &[&roof]);
        let (f, u, ..) = hull_pose(&m, A, (1.0, 0.0));
        assert!(f[1].abs() < 1e-3 && u[1] > 0.999, "{f:?}");
    }

    #[test]
    fn pitch_limits_follow_the_hull() {
        let tilt = 0.1f64.atan().to_degrees();
        let pose = hull_pose(&map(0.1), A, (0.0, 1.0));
        assert!((over_horizon(&pose.1, (0.0, 1.0), -5.0).to_degrees() - (tilt - 5.0)).abs() < 0.05); // nose up
        assert!((over_horizon(&pose.1, (0.0, -1.0), -5.0).to_degrees() - (-tilt - 5.0)).abs() < 0.05); // over the rear
        for (dir, e) in [((0.6, 0.8), 0.1), ((-0.8, 0.6), -0.05), ((0.0, -1.0), 0.3)] {
            let (_, p) = on_hull(&pose, dir, e);
            assert!((over_horizon(&pose.1, dir, p) - e).abs() < 1e-9);
        }
        assert!((on_hull(&pose, (1.0, 0.0), 0.0).0 - 90.0).abs() < 1e-6, "east is right of a hull facing north");
    }

    #[test]
    fn aim_uses_the_tilted_limits() {
        // B lies up the slope the hull stands on: 5.7° over the horizon, about 0° for the gun
        assert_eq!(aim(&map(0.1), B, NORTH, &gun(-3.0, 3.0)).sols.len(), 1);
        // level ground, B 40 m up a mast: 5.6° over the horizon and the hull
        let a = aim(&map(0.0), B, NORTH, &Params { tgt_h: 41.0, ..gun(-3.0, 3.0) });
        assert!(a.sols.is_empty());
        let (yaw, pitch) = a.need.unwrap();
        assert!(yaw.abs() < 1e-6 && (pitch - 5.6).abs() < 0.3, "{yaw} {pitch}");
    }

    #[test]
    fn casemate_only_reaches_its_traverse() {
        let m = map(0.0);
        let p = Params { yaw: Some([-3.0, 7.0]), ..gun(-5.0, 20.0) };
        let hits = |deg: f64| !aim(&m, B, deg.to_radians(), &p).sols.is_empty(); // the hull turned right by deg: B is left of it
        assert!(hits(0.0) && hits(2.5) && hits(-6.5));
        assert!(!hits(4.0) && !hits(-8.0) && !hits(180.0));
    }

    #[test]
    fn rows_limit_the_pitch_by_direction() {
        let m = map(0.0);
        let p = Params { rows: vec![[-180.0, -105.0, 3.0, 20.0], [-105.0, 105.0, -9.0, 20.0], [105.0, 180.0, 3.0, 20.0]], ..gun(-9.0, 20.0) };
        assert_eq!(aim(&m, B, NORTH, &p).sols.len(), 1);
        let back = aim(&m, B, std::f64::consts::PI, &p); // over the engine deck: at least 3° up
        assert!(back.sols.is_empty() && back.need.is_some());
    }

    #[test]
    fn sweeps_use_the_tilted_limits() {
        let north = |ov: &Overlay, d: f64| ov.img.get_pixel(ov.img.width() / 2, ((ov.size / 2.0 - d) / ov.size * ov.img.height() as f64) as u32).0[3] > 0;
        let p = gun(-3.0, 3.0);
        for (kind, pt, d) in [(SweepKind::Reach, A, 400.0), (SweepKind::Hit, B, -400.0)] {
            let sweep = |slope: f64, p: &Params| { let m = map(slope); run_sweep(kind, &m, &m.tr, &shell(), pt, p, Perf::Fast, None) };
            assert!(north(&sweep(0.1, &p), d), "{kind:?} up the slope");
            assert!(!north(&sweep(0.0, &gun(1.0, 3.0)), d), "{kind:?}: a gun that stays 1° up overshoots on the level");
        }
    }

    #[test]
    fn sweep_key_changes_with_what_the_sweep_used() {
        let (p, sh) = (gun(-5.0, 20.0), shell());
        let key = |k, map, sh: &Shell, pt, p: &Params| sweep_key(k, map, sh, pt, p, false, None);
        let slower = Shell { v0: 800.0, ..shell() };
        for k in [SweepKind::Reach, SweepKind::Hit, SweepKind::View] {
            let was = key(k, 1, &sh, A, &p);
            assert_eq!(was, key(k, 1, &sh, A, &Params { spread: Some([0.1, 0.1]), ..p.clone() }), "the spread is not in a sweep");
            assert_ne!(was, key(k, 2, &sh, A, &p), "another map");
            assert_ne!(was, key(k, 1, &sh, B, &p), "a moved point");
            assert_ne!(was, key(k, 1, &sh, A, &Params { gun_h: 2.5, ..p.clone() }), "another gun height");
            assert_ne!(was, sweep_key(k, 1, &sh, A, &p, true, None), "trees block");
            assert_eq!(was == key(k, 1, &slower, A, &p), k == SweepKind::View, "the shell matters except to a view");
        }
    }
}

#[cfg(test)]
mod reach_clip_tests {
    use super::*;
    /// Reach clipped to the battle area only covers ground inside red zones that clipping by them removes.
    #[test]
    fn reach_reaches_into_red_zones() {
        let store = crate::data::Store::open();
        let Ok((meta, h16)) = crate::data::load_map(&store, "avg_american_valley") else { return };
        let map = LoadedMap::new(meta, h16);
        let idx = crate::data::load_index(&store).unwrap();
        let sh = idx.tanks.iter().find(|t| t.id == "germ_leopard_2a4").unwrap().guns[0].shells[0].clone();
        let areas = mission_areas(map.meta.missions.iter().find(|m| m.name.ends_with("_dom")).unwrap(), GameMode::Realistic);
        let full = Zones::of(&areas);
        assert!(!full.kill.is_empty());
        let mut battle = full.clone();
        battle.kill.clear();
        let (x, z, _) = highest_point(&map, &full).unwrap();
        let p = Params { p_min: -10.0, p_max: 20.0, range: 2500.0, gun_h: 2.0, tgt_h: 1.5, spread: None, ..Default::default() };
        let a = run_sweep(SweepKind::Reach, &map, &map.tr, &sh, Pt { x, z }, &p, Perf::Fast, Some(&battle));
        let b = run_sweep(SweepKind::Reach, &map, &map.tr, &sh, Pt { x, z }, &p, Perf::Fast, Some(&full));
        assert!(a.km2 > b.km2 + 0.01, "battle only {} vs without red zones {}", a.km2, b.km2);
    }
}



#[cfg(test)]
mod spread_real {
    use super::*;
    /// Review aid: an unblocked 1 km shot on a real map and its spread outline around B.
    #[test]
    #[ignore]
    fn spread_outline_surrounds_b() {
        let store = crate::data::Store::open();
        let Ok((meta, h16)) = crate::data::load_map(&store, "avg_abandoned_factory") else { return };
        let mut map = LoadedMap::new(meta, h16);
        map.set_objects(crate::data::load_objects(&store, "avg_abandoned_factory").unwrap()).unwrap();
        let sh = Shell { kind: String::new(), v0: 1640.0, m: 4.3, cal: 0.032, cx: 0.3, name: String::new(), cx_est: false };
        let p = Params { p_min: -10.0, p_max: 20.0, range: 2500.0, gun_h: 2.0, tgt_h: 1.5, spread: Some([0.03, 0.03]), ..Default::default() };
        for i in 0..400 {
            let (x, z) = (300.0 + (i % 20) as f64 * 170.0, 300.0 + (i / 20) as f64 * 170.0);
            let (a, b) = (Pt { x, z }, Pt { x: x + 700.0, z: z + 700.0 });
            if !map.t.inside(b.x, b.z) { continue }
            let aim = compute_aim(&map, &map.tr, &map.tr, &sh, a, b, 0.0, &p);
            let Some(s) = aim.sols.first().filter(|s| s.blocked.is_none() && aim.los.is_none()) else { continue };
            let (dx, dz): (Vec<f64>, Vec<f64>) = s.spread.iter().map(|q| (q[0] - b.x, q[2] - b.z)).unzip();
            let r = |v: &[f64]| (v.iter().cloned().fold(f64::MAX, f64::min), v.iter().cloned().fold(f64::MIN, f64::max));
            eprintln!("A {x},{z} B {},{}: {} points, dx {:?} dz {:?}", b.x, b.z, s.spread.len(), r(&dx), r(&dz));
            assert_eq!(s.spread.len(), SPREAD_POINTS);
            return;
        }
        panic!("no clear shot");
    }
}

#[cfg(test)]
mod sector_tests {
    use super::*;

    /// A battle area in the middle of (x, z) on a 4096 m map: the game's sectors for it.
    fn battle(w: f64, h: f64, x: f64, z: f64) -> Sectors {
        let a = Area { name: "battle".into(), kind: "battle".into(), team: None, shape: "Box".into(), tm: [[-w, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, -h], [x, 0.0, z]], mode: None, group: None, rank: None };
        battle_sectors(&[a], Some([0.0, 0.0, 4096.0, 4096.0])).unwrap()
    }
    fn first(s: &Sectors) -> [f64; 2] {
        s.a1.map(f64::round)
    }

    // the values below were measured in pictures of the game's own map of these missions

    #[test]
    fn a_square_battle_area_is_the_whole_view_and_a1_its_corner() {
        let s = battle(1500.0, 1500.0, 2089.0, 1979.0); // Alaska Town, domination
        assert_eq!((s.view, s.step, first(&s)), ([1339.0, 2729.0, 1500.0], 200.0, [1339.0, 2729.0]));
        let (cols, rows) = s.names();
        assert_eq!((cols.len(), rows.len()), (7, 7), "the eighth is half in view: no name");
        assert_eq!((cols[0].0.as_str(), cols[0].1, rows[1].0.as_str(), rows[1].1), ("1", 1439.0, "b", 2429.0));
        let (x, z) = s.lines();
        assert_eq!((x[0], x[1], x.len(), x[8]), (1339.0, 1539.0, 9, 2839.0));
        assert_eq!((z[0], z[1], z[8]), (2729.0, 2529.0, 1229.0));
    }

    #[test]
    fn a_narrow_battle_area_starts_the_lines_at_its_own_edge() {
        let s = battle(791.0, 1600.0, 1733.0, 1955.0); // Alaska Town, conquest 1: column 1 is cut to 180 m
        assert_eq!((s.view, s.step), ([933.0, 2755.0, 1600.0], 225.0));
        assert_eq!(s.lines().0[1], 1112.5);
        assert_eq!(s.names().0[0], ("1".to_string(), 1000.0));
    }

    #[test]
    fn a_first_sector_with_half_or_less_in_view_has_no_name() {
        let s = battle(1800.0, 1550.0, 2428.97, 2647.38); // Hurtgen, domination: exactly half
        assert_eq!(first(&s), [1529.0, 3422.0]);
        assert_eq!((s.lines().1[1].round(), s.lines().1[2].round()), (3422.0, 3172.0));
        let s = battle(1400.0, 960.319, 2285.0, 3163.7); // Normandy, conquest 3: 1.1 sectors
        assert_eq!(first(&s), [1585.0, 3844.0]);
    }

    #[test]
    fn the_view_stays_on_the_map_and_the_lines_on_the_battle_area() {
        let s = battle(1792.0, 3584.0, 1151.21, 2048.0); // Red Desert, conquest 1
        assert_eq!((s.view, s.step, first(&s)), ([0.0, 3840.0, 3584.0], 500.0, [-245.0, 3840.0]));
        assert_eq!(s.names().0.last().unwrap().0, "8");
        let s = battle(5000.0, 5000.0, 2048.0, 2048.0);
        assert_eq!(s.view, [0.0, 4096.0, 4096.0], "no larger than the map");
    }

    #[test]
    fn a_sector_is_a_seventh_of_the_view_rounded_down() {
        let steps = [1040.0, 1050.0, 1225.0, 1400.0, 1700.0, 1900.0, 2300.0, 2700.0, 3341.0, 4096.0].map(|w| battle(w, w, 2048.0, 2048.0).step);
        assert_eq!(steps, [140.0, 150.0, 170.0, 200.0, 225.0, 250.0, 325.0, 350.0, 450.0, 550.0]);
    }

    #[test]
    fn without_a_battle_area_the_levels_own_sectors() {
        assert!(battle_sectors(&[], None).is_none());
        let s = Sectors::of_level([0.0, 4096.0, 410.0, 4096.0]);
        assert_eq!((s.lines().0.len(), s.names().0.len()), (11, 10));
    }
}
