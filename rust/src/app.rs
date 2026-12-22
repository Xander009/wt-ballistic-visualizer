//! The window: sidebar (map, layers, gun, aim, sweeps, controls), the map (2D or 3D) and the side profile.
//! State changes recompute what depends on them (aim, zones, 3D frame) and notify the view.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::{
    ActiveTheme, IndexPath, Sizable,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    input::{Input, InputEvent, InputState},
    searchable_list::{SearchableListItem, SearchableVec},
    select::{Select, SelectEvent, SelectState},
    switch::Switch,
};

use crate::core::{Pt, Shell};
use crate::data::{self, Index, LoadedMap, TankMesh};
use crate::paint::{self, color};
use crate::raster;
use crate::scene::{self, Aim, GameMode, Overlay, Params, Perf, SweepKind, Zones};
use crate::view3d::{self, View3D};

pub const COL_A: u32 = 0xe0a33a;
pub const COL_B: u32 = 0xe98a3c;
pub const COL_BPT: u32 = 0x4fb3e8;
pub const COL_HIGH: u32 = 0xc77dff;
pub const TARGET_MODEL: &str = "t_72a";

/// One row of a dropdown: shown title, extra search text, value.
#[derive(Clone)]
pub struct Item {
    title: SharedString,
    search: String,
    value: usize,
    note: Option<SharedString>, // shown right-aligned in the list (map size)
}
impl SearchableListItem for Item {
    type Value = usize;
    fn title(&self) -> SharedString {
        self.title.clone()
    }
    fn value(&self) -> &usize {
        &self.value
    }
    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        div().w_full().flex().justify_between().gap_2().child(self.title.clone()).when_some(self.note.clone(), |d, n| d.child(div().text_xs().opacity(0.6).child(n)))
    }
    fn matches(&self, q: &str) -> bool {
        let q = q.to_lowercase();
        self.title.to_lowercase().contains(&q) || self.search.contains(&q.replace(' ', "_"))
    }
}
fn items<S: Into<SharedString>>(titles: impl IntoIterator<Item = S>) -> Vec<Item> {
    titles.into_iter().enumerate().map(|(value, t)| Item { title: t.into(), search: String::new(), value, note: None }).collect()
}
type Sel = Entity<SelectState<SearchableVec<Item>>>; // SearchableVec: a plain Vec does not filter on search

/// Level names without the avg_ prefix, words capitalised: avg_red_desert -> Red Desert
pub fn map_title(name: &str) -> String {
    name.trim_start_matches("avg_").split('_').map(|w| {
        let mut c = w.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
    }).collect::<Vec<_>>().join(" ")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Map2D,
    Orbit,
    Aim,
    /// Gunner's sight: the aim camera at a magnification, with a reticle and range marks
    Sight,
}

/// Layer and option switches.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sw {
    Border,
    Red,
    Caps,
    Water,
    Grid,
    Build,
    Trees,
    Tanks,
    GroundDetail,
    VegSight,
    VegShots,
    Arc,
    Clip,
    /// Max build: where aircraft and helicopters spawn
    Air,
    /// where shells can land (the gun's dispersion)
    Spread,
    /// the gun's fire-control modules are researched (narrower spread)
    Researched,
}

pub struct Switches(std::collections::HashSet<Sw>);
impl Switches {
    pub fn on(&self, s: Sw) -> bool {
        self.0.contains(&s)
    }
}

pub struct View2D {
    pub cx: f64,
    pub cz: f64,
    pub s: f64,
}

struct Drag {
    start: Point<Pixels>,
    last: Point<Pixels>,
    btn: MouseButton,
    pan: bool,
    moved: bool,
    view: (f64, f64),
}

/// Spawn spots of helicopters (heli pads) and aircraft (airfields), Max build
pub const COL_HELI: u32 = 0x5ce1e6;
pub const COL_PLANE: u32 = 0xc58cff;

pub const COL_AA: u32 = 0xff5a4a;
/// The highest rank a battle has (BR 17.7)
const RANK_TOP: u32 = 50;

/// A rank span as battle ratings: the game's rank r is BR 1.0 + r / 3
fn br_span(r: [u32; 2]) -> String {
    let br = |r: u32| format!("{:.1}", 1.0 + f64::from(r) / 3.0);
    if r[1] >= RANK_TOP { format!("BR {}+", br(r[0])) } else if r[0] == r[1] { format!("BR {}", br(r[0])) } else { format!("BR {}–{}", br(r[0]), br(r[1])) }
}

/// "ussr_37mm_61k_airfield" -> "37mm 61k": the gun, without its country and placement tags; "" (an airfield AA slot
/// the mission puts no gun in) -> "spare AA slot"
pub fn aa_label(class: &str) -> String {
    if class.is_empty() {
        return "spare AA slot".into();
    }
    let rest = class.split_once('_').map_or(class, |(_, r)| r);
    rest.split('_').filter(|w| !matches!(*w, "airfield" | "noground" | "helipad" | "longrange")).collect::<Vec<_>>().join(" ")
}

/// "t1_air_spawn_arcade" at 1000 m -> "T1 air spawn arcade, 1000 m"
pub fn air_spawn_label(a: &data::Area) -> String {
    let rest = a.name.get(3..).unwrap_or(&a.name).replace('_', " ");
    format!("T{} {rest}, {:.0} m", a.team.unwrap_or(0), a.tm[3][1])
}

/// The selected mission's object groups (Max build): its objects, and the placements it uses (patches, spawns).
pub struct GroupsCur {
    pub mission: usize,
    pub rank: u32,
    pub obj: Arc<data::Objects>,
    pub tags: std::collections::HashSet<u32>,
    /// the map's patches it places, with their 2D images
    pub patches: Vec<(Arc<data::Patch>, Layer)>,
}

/// Images of the current map for both views (RGBA for the 3D textures, GPUI images for 2D).
pub struct Layer {
    pub rgba: Arc<image::RgbaImage>,
    pub img: Arc<RenderImage>,
}
impl Layer {
    fn new(rgba: image::RgbaImage) -> Self {
        Self { img: paint::render_image(&rgba), rgba: Arc::new(rgba) }
    }
}

pub struct Viewer {
    store: Arc<data::Store>,
    pub index: Arc<Index>,
    focus: FocusHandle,
    map_sel: Sel,
    tank_sel: Sel,
    mission_sel: Sel,
    mode_sel: Sel,
    view_sel: Sel,
    shell_sel: Sel,
    detail_sel: Sel,
    perf_sel: Sel,
    pmin: Entity<InputState>,
    pmax: Entity<InputState>,
    range: Entity<InputState>,
    gun_h: Entity<InputState>,
    tgt_h: Entity<InputState>,
    pub sw: Switches,

    pub map: Option<Arc<LoadedMap>>,
    map_gen: u64,
    pub map_img: Option<Layer>,
    /// Max build: the whole level's map image (2D, and the 3D far terrain's colours)
    pub far_img: Option<Layer>,
    pub far_water: Option<Layer>,
    /// Max build: what the selected mission places, built from map.groups
    pub groups_cur: Option<GroupsCur>,
    pub water: Option<Layer>,
    pub zones_img: Option<(String, Layer, f64)>,
    pub overlay: Option<(Overlay, Layer)>,
    /// what the overlay was computed from (scene::sweep_key)
    overlay_key: String,
    pub mission: usize,
    /// the battle rank picked for rank-dependent mission content (see rank_spans)
    pub rank: u32,
    pub mode: GameMode,
    pub view_mode: ViewMode,
    pub detail: usize,
    pub perf: Perf,
    pub tank: usize,
    pub gun_shell: (usize, usize),
    pub a: Option<Pt>,
    pub b: Option<Pt>,
    /// A's hull heading once driven (azimuth: 0 = +Z, clockwise to +X); None = facing B
    pub heading: Option<f64>,
    /// red zones (kill areas, by name) switched off in the list; reset per map
    hidden_red: std::collections::HashSet<String>,
    red_open: bool,
    drive_keys: std::collections::HashSet<&'static str>,
    driving: bool,
    pub aim: Option<Aim>,
    pub high: Option<(String, f64, f64, f64)>,
    pub view: View2D,
    map_bounds: Bounds<Pixels>,
    drag: Option<Drag>,
    hud: String,
    status: (String, bool),
    sweeping: Option<Task<()>>,
    pending_missions: Option<(Vec<Item>, usize)>,
    pending_view: Option<usize>,
    center_pending: bool,
    pub tanks: std::collections::HashMap<String, Option<Arc<TankMesh>>>,
    pub v3: View3D,
}

impl Viewer {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = Arc::new(data::Store::open());
        let (index, load_err) = match data::load_index(&store) {
            Ok(i) => (Arc::new(i), None),
            Err(e) => (Arc::new(Index { maps: vec![], tanks: vec![] }), Some(format!("No map data ({}): {e:#}. Use the bundled build, or put the data folder next to the program.", store.describe()))),
        };
        let last = Last::load();
        let map_items: Vec<Item> = index.maps.iter().enumerate().map(|(i, m)| Item { title: map_title(&m.name).into(), search: m.name.clone(), value: i, note: Some(format!("{:.1} km", m.width as f64 * m.cell / 1000.0).into()) }).collect();
        let tank_items: Vec<Item> = index.tanks.iter().enumerate().map(|(i, t)| Item { title: t.name.clone().into(), search: t.id.clone(), value: i, note: None }).collect();
        let map_i = last.map.as_ref().and_then(|n| index.maps.iter().position(|m| &m.name == n)).unwrap_or(0);
        let tank_i = last.tank.as_ref().and_then(|n| index.tanks.iter().position(|t| &t.id == n)).unwrap_or(0);
        let sel = |items: Vec<Item>, i: usize, window: &mut Window, cx: &mut Context<Self>| -> Sel {
            let has = !items.is_empty();
            cx.new(|cx| SelectState::new(SearchableVec::new(items), has.then(|| IndexPath::new(i)), window, cx).searchable(true))
        };
        let map_sel = sel(map_items, map_i, window, cx);
        let tank_sel = sel(tank_items, tank_i, window, cx);
        let mission_sel = sel(vec![], 0, window, cx);
        let mode_sel = sel(items(GameMode::ALL.map(|m| m.label())), 1, window, cx);
        let view_sel = sel(items(["2D map", "3D orbit", "3D aim: from A at B", "3D gunner sight from A"]), 0, window, cx);
        let shell_sel = sel(vec![], 0, window, cx);
        let detail_sel = sel(items(view3d::DETAIL_LABELS), 2, window, cx);
        let perf_sel = sel(items(Perf::ALL.map(|p| p.label())), 1, window, cx);
        let num = |v: &str, window: &mut Window, cx: &mut Context<Self>| cx.new(|cx| InputState::new(window, cx).default_value(v.to_string()));
        let (pmin, pmax, range, gun_h, tgt_h) = (num("-10", window, cx), num("20", window, cx), num("2500", window, cx), num("2.0", window, cx), num("1.5", window, cx));

        for s in [&map_sel, &tank_sel, &mission_sel, &mode_sel, &view_sel, &shell_sel, &detail_sel, &perf_sel] {
            let which = s.entity_id();
            cx.subscribe_in(s, window, move |this, _, ev: &SelectEvent<SearchableVec<Item>>, window, cx| {
                let SelectEvent::Confirm(Some(v)) = ev else { return };
                this.on_select(which, *v, window, cx);
            }).detach();
        }
        for i in [&pmin, &pmax, &range, &gun_h, &tgt_h] {
            cx.subscribe_in(i, window, |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    this.update_aim(cx);
                }
            }).detach();
        }
        let sw = Switches([Sw::Border, Sw::Red, Sw::Caps, Sw::Water, Sw::Grid, Sw::Build, Sw::Trees, Sw::Tanks, Sw::GroundDetail, Sw::VegSight, Sw::Arc, Sw::Clip, Sw::Air, Sw::Spread, Sw::Researched].into_iter().collect());
        let mut this = Self {
            store, index, focus: cx.focus_handle(), map_sel, tank_sel, mission_sel, mode_sel, view_sel, shell_sel, detail_sel, perf_sel,
            pmin, pmax, range, gun_h, tgt_h, sw,
            map: None, map_gen: 0, map_img: None, far_img: None, far_water: None, groups_cur: None, water: None, zones_img: None, overlay: None, overlay_key: String::new(),
            mission: 0, rank: RANK_TOP, mode: GameMode::Realistic, view_mode: ViewMode::Map2D, detail: 2, perf: Perf::Balanced,
            tank: tank_i, gun_shell: (0, 0), a: None, b: None, heading: None, hidden_red: Default::default(), red_open: false, drive_keys: Default::default(), driving: false, aim: None, high: None,
            view: View2D { cx: 0.0, cz: 0.0, s: 0.25 }, map_bounds: Bounds::default(), drag: None, hud: String::new(),
            status: (String::new(), false), sweeping: None, pending_missions: None, pending_view: None, center_pending: false, tanks: Default::default(), v3: View3D::default(),
        };
        if let Some(e) = load_err {
            this.set_status(e, true);
        } else if this.index.maps.is_empty() {
            this.set_status("No maps in data/index.js: run extractor/extract.py", true);
        } else {
            this.pick_tank(tank_i, last.shell, window, cx);
            this.load_tank(TARGET_MODEL, cx);
            this.load_map(map_i, cx);
        }
        this
    }

    fn set_status(&mut self, s: impl Into<String>, bad: bool) {
        self.status = (s.into(), bad);
    }

    pub fn shell(&self) -> Option<&Shell> {
        let t = self.index.tanks.get(self.tank)?;
        t.guns.get(self.gun_shell.0)?.shells.get(self.gun_shell.1)
    }

    fn params(&self, cx: &App) -> Params {
        let f = |e: &Entity<InputState>, d: f64| e.read(cx).value().trim().parse::<f64>().ok().filter(|v| v.is_finite()).unwrap_or(d);
        // the gun's dispersion, wider while its fire-control modules are not researched
        let tank = self.index.tanks.get(self.tank);
        let spread = tank.and_then(|t| t.guns.get(self.gun_shell.0)?.disp).filter(|_| self.sw.on(Sw::Spread)).map(|[h, v]| {
            let k = tank.and_then(|t| t.stock).filter(|_| !self.sw.on(Sw::Researched)).unwrap_or([1.0, 1.0]);
            [h * k[0], v * k[1]]
        });
        let (p_min, p_max) = (f(&self.pmin, -10.0), f(&self.pmax, 20.0));
        let gun = tank.and_then(|t| t.guns.get(self.gun_shell.0));
        // typed in limits count in every direction, the gun's own depend on it
        let rows = gun.filter(|g| g.pitch == [p_min, p_max]).map_or(vec![], |g| g.rows.clone());
        Params { p_min, p_max, yaw: gun.and_then(|g| g.yaw), rows, range: f(&self.range, 2500.0).max(100.0), gun_h: f(&self.gun_h, 2.0), tgt_h: f(&self.tgt_h, 1.5), spread }
    }

    /// The mission's areas for the game mode, without the red zones switched off in the list.
    /// A's hull heading: driven, else as spawned on (see place_a), else facing B, else north. None = no A.
    pub fn hull_heading(&self) -> Option<f64> {
        let a = self.a?;
        Some(self.heading.unwrap_or_else(|| self.b.map_or(0.0, |b| (b.x - a.x).atan2(b.z - a.z))))
    }
    pub fn areas(&self) -> Vec<data::Area> {
        let mut a = self.all_areas();
        a.retain(|a| !(a.kind == "kill" && self.hidden_red.contains(&a.name)));
        a
    }
    fn all_areas(&self) -> Vec<data::Area> {
        let mut a = self.map.as_ref().and_then(|m| m.meta.missions.get(self.mission)).map(|m| scene::mission_areas(m, self.mode)).unwrap_or_default();
        a.retain(|a| self.in_rank(a.rank));
        a
    }
    /// In the battles of the picked rank (rank: None = all).
    pub fn in_rank(&self, rank: Option<[u32; 2]>) -> bool {
        rank.is_none_or(|[lo, hi]| lo <= self.rank && self.rank <= hi)
    }
    /// The rank spans of the selected mission whose content differs (its airfields, heli pads, AA guns and air
    /// spawns come with rankRange imports): one choice each, none when the mission is the same at every rank.
    pub fn rank_spans(&self) -> Vec<[u32; 2]> {
        // Max build only: what the rank changes lies outside the tank map
        let Some(m) = self.map.as_ref().filter(|m| m.far.is_some()).and_then(|m| m.meta.missions.get(self.mission)) else { return vec![] };
        let mut ranges: Vec<[u32; 2]> = m.areas.iter().filter_map(|a| a.rank).chain(m.aa.iter().map(|a| [a.4, a.5])).collect();
        if let Some(g) = self.map.as_ref().and_then(|map| map.groups.as_ref()) {
            ranges.extend(g.missions.get(&m.name).into_iter().flatten().map(|t| [t.1, t.2]));
        }
        let mut cuts: Vec<u32> = ranges.iter().flat_map(|r| [r[0], r[1] + 1]).filter(|&c| c <= RANK_TOP).chain([0, RANK_TOP + 1]).collect();
        cuts.sort();
        cuts.dedup();
        let spans: Vec<[u32; 2]> = cuts.windows(2).map(|w| [w[0], w[1] - 1]).collect();
        if spans.len() > 1 { spans } else { vec![] }
    }
    fn set_red(&mut self, names: impl IntoIterator<Item = String>, on: bool, cx: &mut Context<Self>) {
        for n in names {
            if on { self.hidden_red.remove(&n); } else { self.hidden_red.insert(n); }
        }
        self.v3.dirty();
        cx.notify();
    }
    /// The sectors the game's map shows in the selected mission.
    pub fn sectors(&self) -> Option<scene::Sectors> {
        let m = &self.map.as_ref()?.meta;
        scene::battle_sectors(&self.all_areas(), m.bounds).or(m.sectors.map(scene::Sectors::of_level))
    }
    fn zones(&self) -> Zones {
        Zones::of(&self.areas())
    }
    /// Surface shots collide with / sight is blocked by.
    pub fn tc(&self) -> Option<&crate::core::Terrain> {
        self.map.as_ref().map(|m| if self.sw.on(Sw::VegShots) { &m.tv } else { &m.tr })
    }
    fn ts(&self) -> Option<&crate::core::Terrain> {
        self.map.as_ref().map(|m| if self.sw.on(Sw::VegSight) { &m.tv } else { &m.tr })
    }
    /// Map, mission, mode and the red zones switched off: what the zones and the highest point depend on.
    fn high_key(&self) -> String {
        let mut off: Vec<&str> = self.hidden_red.iter().map(String::as_str).collect();
        off.sort();
        format!("{}|{}|{}|{:?}|{}", self.map.as_ref().map_or("", |m| m.meta.name.as_str()), self.mission, self.rank, self.mode, off.join(","))
    }
    pub fn map_bounds(&self) -> Bounds<Pixels> {
        self.map_bounds
    }
    pub fn sw_bits(&self) -> u32 {
        self.sw.0.iter().map(|s| 1u32 << (*s as u32)).sum()
    }
    /// Builds groups_cur for the selected mission when it is out of date (Max build).
    pub fn sync_groups(&mut self) {
        let Some(map) = self.map.clone() else { return };
        let Some(g) = map.groups.clone() else { return };
        if self.groups_cur.as_ref().is_some_and(|c| c.mission == self.mission && c.rank == self.rank) {
            return;
        }
        let name = map.meta.missions.get(self.mission).map(|m| m.name.as_str()).unwrap_or_default();
        let tags: std::collections::HashSet<u32> = g.missions.get(name).into_iter().flatten().filter(|t| self.in_rank(Some([t.1, t.2]))).map(|t| t.0).collect();
        let patches = map.patches.iter().filter(|p| tags.contains(&p.tag)).map(|p| (p.clone(), Layer::new(p.img.clone()))).collect();
        self.groups_cur = Some(GroupsCur { mission: self.mission, rank: self.rank, obj: Arc::new(g.obj.subset(|t| tags.contains(&t))), tags, patches });
    }
    /// 3D aim view with A and B placed: the camera sits at A.
    pub fn aim_ready(&self) -> bool {
        matches!(self.view_mode, ViewMode::Aim | ViewMode::Sight) && self.aim.as_ref().is_some_and(|a| a.d >= 1.0)
    }
    pub fn high_shown(&self) -> Option<(f64, f64, f64)> {
        self.high.as_ref().filter(|h| h.0 == self.high_key()).map(|h| (h.1, h.2, h.3))
    }

    // ---------------------------------------------------------------- loading

    fn load_map(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.index.maps.get(i).cloned() else { return };
        self.map_gen += 1;
        let gen_ = self.map_gen;
        self.set_status(format!("Loading {}…", map_title(&entry.name)), false);
        let dir = self.store.clone();
        cx.spawn(async move |this, cx| {
            let name = entry.name.clone();
            let base = cx.background_spawn({
                let dir = dir.clone();
                async move {
                    let (meta, h16) = data::load_map(&dir, &name)?;
                    let map = LoadedMap::new(meta, h16);
                    let img = raster::compose(&map);
                    anyhow::Ok((map, img))
                }
            }).await;
            let map = match base {
                Ok((map, img)) => {
                    let map = Arc::new(map);
                    if this.update(cx, |this, cx| this.map_ready(gen_, map.clone(), img, cx)).ok() != Some(true) {
                        return;
                    }
                    map
                }
                Err(e) => {
                    this.update(cx, |this, cx| { this.set_status(format!("Map load failed: {e:#}"), true); cx.notify(); }).ok();
                    return;
                }
            };
            if !entry.objects && !entry.ground && entry.far.is_none() {
                return;
            }
            this.update(cx, |this, cx| { this.set_status(format!("Loading objects, trees and ground colours of {}…", map_title(&entry.name)), false); cx.notify(); }).ok();
            let full = cx.background_spawn(async move {
                let mut m = (*map).clone();
                let mut notes = vec![];
                if entry.objects {
                    match data::load_objects(&dir, &entry.name).and_then(|o| m.set_objects(o)) {
                        Ok(()) => {}
                        Err(e) => notes.push(format!("Objects failed: {e:#}")),
                    }
                }
                if entry.ground {
                    match data::load_ground(&dir, &entry.name) {
                        Ok(g) => m.ground = Some(Arc::new(g)),
                        Err(e) => notes.push(format!("Ground colours failed: {e:#}")),
                    }
                }
                let (mut far_img, mut far_water) = (None, None);
                if let Some(f) = &entry.far {
                    match data::load_far(&dir, &entry.name, f) {
                        Ok((fm, groups)) => {
                            far_img = Some(raster::compose(&fm));
                            far_water = raster::water(&fm.t, fm.meta.water, &fm.meta.lakes);
                            // the ground of every airfield and heli pad the missions place (A and B can stand there)
                            let mut patches = vec![];
                            if let Some(g) = &groups {
                                let mut models: std::collections::HashMap<&str, Option<data::Slab>> = Default::default();
                                for pl in &g.slabs {
                                    models.entry(&pl.model).or_insert_with(|| data::load_slab(&dir, &pl.model).map_err(|e| notes.push(format!("Airfield ground {}: {e:#}", pl.model))).ok());
                                }
                                let slabs: Vec<_> = g.slabs.iter().filter_map(|pl| Some((models[pl.model.as_str()].as_ref()?, pl))).collect();
                                for &(_, pl) in &slabs {
                                    match pl.tile.heights(&dir) {
                                        Ok(tile) => patches.push(raster::patch(&slabs, pl, &tile, &fm)),
                                        Err(e) => notes.push(format!("Airfield ground {}: {e:#}", pl.model)),
                                    }
                                }
                            }
                            m.set_far(fm, patches);
                            m.groups = groups.map(|mut g| { g.settle(&m.t); Arc::new(g) });
                            m.set_group_roofs();
                        }
                        Err(e) => notes.push(format!("Whole level failed: {e:#}")),
                    }
                }
                let img = raster::compose(&m);
                (m, img, far_img, far_water, notes)
            }).await;
            this.update(cx, |this, cx| {
                if this.map_gen != gen_ {
                    return;
                }
                let (m, img, far_img, far_water, notes) = full;
                let msg = match (&m.obj, notes.first()) {
                    (_, Some(n)) => (n.clone(), true),
                    (Some(o), None) => (format!("{} objects, {} trees and bushes", o.inst.len(), o.trees.len()), false),
                    (None, None) => (String::new(), false),
                };
                this.map = Some(Arc::new(m));
                this.map_img = Some(Layer::new(img));
                this.far_img = far_img.map(Layer::new);
                this.far_water = far_water.map(Layer::new);
                this.groups_cur = None;
                this.status = msg;
                this.v3.map_changed();
                if let Ok(mode) = std::env::var("WTV_DEMO") {
                    this.demo(&mode);
                }
                this.update_aim(cx);
                match std::env::var("WTV_SWEEP").as_deref() {
                    Ok("reach") => this.run_sweep(SweepKind::Reach, cx),
                    Ok("hit") => this.run_sweep(SweepKind::Hit, cx),
                    Ok("view") => this.run_sweep(SweepKind::View, cx),
                    _ => {}
                }
            }).ok();
        }).detach();
    }

    /// The bare map arrived: reset per-map state. false when another map was picked meanwhile.
    fn map_ready(&mut self, gen_: u64, map: Arc<LoadedMap>, img: image::RgbaImage, cx: &mut Context<Self>) -> bool {
        if gen_ != self.map_gen {
            return false;
        }
        let names: Vec<String> = map.meta.missions.iter().map(|m| m.name.clone()).collect();
        self.mission = names.iter().position(|n| n.ends_with("_dom")).unwrap_or(0);
        let (mission, gen_items) = (self.mission, items(if names.is_empty() { vec!["(none)".to_string()] } else { names }));
        self.water = raster::water(&map.t, map.meta.water, &map.meta.lakes).map(Layer::new);
        self.map = Some(map);
        self.map_img = Some(Layer::new(img));
        self.zones_img = None;
        self.far_img = None;
        self.far_water = None;
        self.groups_cur = None;
        self.a = None;
        self.b = None;
        self.heading = None;
        self.aim = None;
        self.overlay = None;
        self.high = None;
        self.hidden_red.clear();
        self.v3.map_changed();
        self.pending_missions = Some((gen_items, mission)); // applied in render, which has the window
        self.set_status("", false);
        self.center_pending = self.map_bounds.size.width <= px(0.);
        self.center_map();
        self.remember(cx);
        self.update_aim(cx);
        true
    }

    /// WTV_DEMO=2d|orbit|orbitA|orbitB|aim|sight|level|level2d (WTV_SWEEP=reach|hit|view): A and B 1.2 km apart across a capture zone, highest point found (for screenshots).
    fn demo(&mut self, mode: &str) {
        let Some(map) = self.map.clone() else { return };
        let areas = self.areas();
        let (cx_, cz) = areas.iter().find(|a| a.kind == "capture").map_or(((map.t.ox + map.t.x1) / 2.0, (map.t.oz + map.t.z1) / 2.0), |a| (a.tm[3][0], a.tm[3][2]));
        self.a = Some(Pt { x: cx_ - 600.0, z: cz - 200.0 });
        self.b = Some(Pt { x: cx_ + 600.0, z: cz + 200.0 });
        // WTV_A / WTV_B = "x,z": the points instead (screenshots)
        let at = |k: &str| std::env::var(k).ok().and_then(|s| { let (x, z) = s.split_once(',')?; Some(Pt { x: x.trim().parse().ok()?, z: z.trim().parse().ok()? }) });
        (self.a, self.b) = (at("WTV_A").or(self.a), at("WTV_B").or(self.b));
        if let Some(a) = self.a {
            self.place_a(a);
        }
        if let Some((x, z, h)) = scene::highest_point(&map, &self.zones()) {
            self.high = Some((self.high_key(), x, z, h));
        }
        self.view_mode = match mode { "2d" | "level2d" | "pad2d" => ViewMode::Map2D, "aim" => ViewMode::Aim, "sight" => ViewMode::Sight, _ => ViewMode::Orbit };
        self.pending_view = Some(self.view_mode as usize);
        self.sync_groups();
        let k: usize = std::env::var("WTV_PAD").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        if let (Some(p), true) = (self.groups_cur.as_ref().and_then(|g| g.patches.get(k)).map(|(p, _)| p.t.clone()), mode.starts_with("pad")) {
            // B on the mission's k-th airfield or heli pad (WTV_PAD=k), the view on it
            let (px_, pz, size) = ((p.ox + p.x1) / 2.0, (p.oz + p.z1) / 2.0, (p.x1 - p.ox).max(p.z1 - p.oz));
            self.b = Some(Pt { x: px_, z: pz });
            self.v3.fit(&map.t, px_, pz, size);
            (self.view.cx, self.view.cz, self.view.s) = (px_, pz, std::env::var("WTV_SCALE").ok().and_then(|s| s.parse().ok()).unwrap_or(900.0 / size));
            if std::env::var("WTV_SCALE").is_ok() {
                self.v3.fit(&map.t, px_, pz, 60.0);
            }
            return;
        }
        if let (Some(f), true) = (&map.far, mode.starts_with("level")) {
            // the whole level (Max build), 24 km across around the tank map
            self.v3.fit(&f.t, cx_, cz, 24000.0);
            (self.view.cx, self.view.cz, self.view.s) = (cx_, cz, 0.04);
            return;
        }
        match mode {
            "orbitA" => self.v3.fit(&map.t, cx_ - 600.0, cz - 200.0, 22.0),
            "orbitB" => self.v3.fit(&map.t, cx_ + 600.0, cz + 200.0, 22.0),
            _ => self.v3.fit(&map.t, cx_, cz, 1800.0),
        }
        if let (Some(s), Some(b)) = (std::env::var("WTV_SCALE").ok().and_then(|s| s.parse().ok()), self.b) {
            (self.view.cx, self.view.cz, self.view.s) = (b.x, b.z, s); // close up on B (screenshots)
            self.v3.fit(&map.t, b.x, b.z, 900.0 / s);
        }
    }

    pub fn load_tank(&mut self, model: &str, cx: &mut Context<Self>) {
        if model.is_empty() || self.tanks.contains_key(model) {
            return;
        }
        self.tanks.insert(model.to_string(), None);
        let (dir, model) = (self.store.clone(), model.to_string());
        cx.spawn(async move |this, cx| {
            let m = cx.background_spawn({ let model = model.clone(); async move { data::load_tank(&dir, &model) } }).await;
            if let Ok(m) = m {
                this.update(cx, |this, cx| { this.tanks.insert(model, Some(Arc::new(m))); cx.notify(); }).ok();
            } // no file: the point keeps only its marker
        }).detach();
    }

    fn pick_tank(&mut self, i: usize, shell_key: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.index.tanks.get(i).cloned() else { return };
        self.tank = i;
        let mut keys = vec![];
        let mut titles = vec![];
        for (gi, g) in t.guns.iter().enumerate() {
            for (si, s) in g.shells.iter().enumerate() {
                keys.push((gi, si));
                titles.push(format!("{}{} ({}) {} m/s{}", if t.guns.len() > 1 { format!("{}: ", g.weapon) } else { String::new() }, s.name, s.kind.trim_end_matches("_tank"), s.v0.round(), if s.cx_est { " · default drag" } else { "" }));
            }
        }
        let k = shell_key.and_then(|k| keys.iter().position(|q| format!("{}:{}", q.0, q.1) == k)).unwrap_or(0);
        self.gun_shell = keys.get(k).copied().unwrap_or((0, 0));
        let ss = self.shell_sel.clone();
        ss.update(cx, |s, cx| { s.set_items(SearchableVec::new(items(titles)), window, cx); s.set_selected_index(Some(IndexPath::new(k)), window, cx); });
        if let Some(m) = &t.model {
            self.load_tank(m, cx);
        }
        self.pick_shell(k, window, cx);
    }

    fn pick_shell(&mut self, k: usize, window: &mut Window, cx: &mut Context<Self>) {
        let t = &self.index.tanks[self.tank];
        let keys: Vec<(usize, usize)> = t.guns.iter().enumerate().flat_map(|(gi, g)| (0..g.shells.len()).map(move |si| (gi, si))).collect();
        self.gun_shell = keys.get(k).copied().unwrap_or((0, 0));
        let gun = t.guns.get(self.gun_shell.0);
        let (pitch, height) = (gun.map_or([-10.0, 20.0], |g| g.pitch), gun.and_then(|g| g.h).unwrap_or(2.0));
        self.pmin.update(cx, |s, cx| s.set_value(pitch[0].to_string(), window, cx));
        self.pmax.update(cx, |s, cx| s.set_value(pitch[1].to_string(), window, cx));
        self.gun_h.update(cx, |s, cx| s.set_value(format!("{height:.2}"), window, cx));
        self.remember(cx);
        self.update_aim(cx);
    }

    fn remember(&self, _cx: &App) {
        Last {
            map: self.map.as_ref().map(|m| m.meta.name.clone()),
            tank: self.index.tanks.get(self.tank).map(|t| t.id.clone()),
            shell: Some(format!("{}:{}", self.gun_shell.0, self.gun_shell.1)),
        }.save();
    }

    fn on_select(&mut self, which: EntityId, v: usize, window: &mut Window, cx: &mut Context<Self>) {
        if which == self.map_sel.entity_id() {
            if self.map.as_ref().map(|m| m.meta.name.as_str()) != self.index.maps.get(v).map(|m| m.name.as_str()) {
                self.load_map(v, cx);
            }
        } else if which == self.tank_sel.entity_id() {
            self.pick_tank(v, None, window, cx);
        } else if which == self.shell_sel.entity_id() {
            self.pick_shell(v, window, cx);
        } else if which == self.mission_sel.entity_id() {
            self.mission = v;
            self.update_aim(cx);
        } else if which == self.mode_sel.entity_id() {
            self.mode = GameMode::ALL[v];
            self.update_aim(cx);
        } else if which == self.view_sel.entity_id() {
            self.view_mode = [ViewMode::Map2D, ViewMode::Orbit, ViewMode::Aim, ViewMode::Sight][v];
        } else if which == self.detail_sel.entity_id() {
            self.detail = v;
        } else if which == self.perf_sel.entity_id() {
            self.perf = Perf::ALL[v];
        }
        cx.notify();
    }

    fn toggle(&mut self, s: Sw, on: bool, cx: &mut Context<Self>) {
        if on { self.sw.0.insert(s); } else { self.sw.0.remove(&s); }
        if matches!(s, Sw::VegShots | Sw::VegSight) {
            self.update_aim(cx);
        }
        cx.notify();
    }

    // ---------------------------------------------------------------- derived state

    /// Aim A -> B (exact, on the main thread like the page).
    pub fn update_aim(&mut self, cx: &mut Context<Self>) {
        self.aim = None;
        let p = self.params(cx);
        if let (Some(map), Some(sh), Some(a), Some(b), Some(tc), Some(ts)) = (self.map.as_ref(), self.shell(), self.a, self.b, self.tc(), self.ts()) {
            self.aim = Some(scene::compute_aim(map, tc, ts, sh, a, b, self.hull_heading().unwrap_or_default(), &p));
        }
        self.v3.dirty();
        cx.notify();
    }

    /// Zone layer for the current map, mission, mode and switches (cached).
    pub fn zone_layer(&mut self) -> Option<(&Layer, f64)> {
        let map = self.map.clone()?;
        let key = format!("{}|{}", self.high_key(), u8::from(self.sw.on(Sw::Border)) * 2 + u8::from(self.sw.on(Sw::Red)));
        if self.zones_img.as_ref().is_none_or(|z| z.0 != key) {
            let z = raster::zones(&map, &self.zones(), self.sw.on(Sw::Border), self.sw.on(Sw::Red));
            self.zones_img = Some((key, Layer::new(z.img), z.size));
        }
        self.zones_img.as_ref().map(|z| (&z.1, z.2))
    }

    fn center_map(&mut self) {
        let Some(map) = self.map.clone() else { return };
        let t = &map.t;
        let (mut x0, mut z0, mut x1, mut z1) = (t.ox, t.oz, t.x1, t.z1);
        if let Some(b) = self.areas().iter().find(|a| a.kind == "battle") {
            [x0, z0, x1, z1] = scene::area_shape(b).bbox();
        }
        self.view.cx = (x0 + x1) / 2.0;
        self.view.cz = (z0 + z1) / 2.0;
        let (w, h) = (f64::from(f32::from(self.map_bounds.size.width)).max(400.0), f64::from(f32::from(self.map_bounds.size.height)).max(300.0));
        self.view.s = 0.92 * (w / (x1 - x0)).min(h / (z1 - z0));
        self.v3.fit(&map.t, self.view.cx, self.view.cz, (x1 - x0).max(z1 - z0));
    }

    fn find_high(&mut self, cx: &mut Context<Self>) {
        let Some(map) = self.map.clone() else { return };
        match scene::highest_point(&map, &self.zones()) {
            Some((x, z, h)) => {
                self.high = Some((self.high_key(), x, z, h));
                self.view.cx = x;
                self.view.cz = z;
                self.v3.fit(&map.t, x, z, 900.0);
            }
            None => self.set_status("No valid ground", true),
        }
        self.v3.dirty();
        cx.notify();
    }

    /// What a sweep started now would use, and its key; None: no map, shell or point yet.
    fn sweep_input(&self, kind: SweepKind, cx: &App) -> Option<(Arc<LoadedMap>, Shell, Pt, Params, bool, Option<Zones>, String)> {
        let (map, shell) = (self.map.clone()?, self.shell()?.clone());
        let pt = if kind == SweepKind::Hit { self.b } else { self.a }?;
        let p = self.params(cx);
        let veg = self.sw.on(if kind == SweepKind::View { Sw::VegSight } else { Sw::VegShots });
        // Reach: targets may stand in red zones (each team's apply to the other team), so only the battle area clips.
        // Hit B: shooter positions, which red zones rule out.
        let zones = self.sw.on(Sw::Clip).then(|| {
            let mut z = self.zones();
            if kind == SweepKind::Reach {
                z.kill.clear();
            }
            z
        });
        let key = scene::sweep_key(kind, Arc::as_ptr(&map) as usize, &shell, pt, &p, veg, zones.as_ref());
        Some((map, shell, pt, p, veg, zones, key))
    }

    fn run_sweep(&mut self, kind: SweepKind, cx: &mut Context<Self>) {
        if self.map.is_none() || self.shell().is_none() {
            return;
        }
        let Some((map, shell, pt, p, veg, zones, key)) = self.sweep_input(kind, cx) else {
            self.set_status(if kind == SweepKind::Hit { "Place B first (right click)." } else { "Place A first (left click)." }, true);
            cx.notify();
            return;
        };
        let perf = self.perf;
        let label = match kind { SweepKind::Reach => "Reach from A", SweepKind::Hit => "Hit B", SweepKind::View => "Visibility from A" };
        let busy = format!("{label}: computing on {} threads…", rayon::current_num_threads());
        self.set_status(busy.clone(), false);
        let t0 = std::time::Instant::now();
        self.sweeping = Some(cx.spawn(async move |this, cx| {
            let ov = cx.background_spawn(async move {
                let t = if veg { &map.tv } else { &map.tr };
                scene::run_sweep(kind, &map, t, &shell, pt, &p, perf, zones.as_ref())
            }).await;
            this.update(cx, |this, cx| {
                this.sweeping = None;
                if this.sweep_input(kind, cx).is_none_or(|i| i.6 != key) {
                    // another map, tank or point since: this result belongs to none of what is on screen
                    if this.status.0 == busy {
                        this.set_status(format!("{label}: settings changed meanwhile, run it again"), false);
                    }
                    cx.notify();
                    return;
                }
                this.overlay_key = key;
                let what = match kind { SweepKind::Reach => "Reach", SweepKind::Hit => "Hit", SweepKind::View => "Visible" };
                this.set_status(format!("{what}: {:.2} km² in {:.1} s", ov.km2, t0.elapsed().as_secs_f64()), false);
                let layer = Layer::new(ov.img.clone());
                this.overlay = Some((ov, layer));
                this.v3.dirty();
                cx.notify();
            }).ok();
        }));
        cx.notify();
    }

    // ---------------------------------------------------------------- map input

    pub fn sx(&self, x: f64) -> f32 {
        ((x - self.view.cx) * self.view.s) as f32 + f32::from(self.map_bounds.size.width) / 2.0
    }
    pub fn sy(&self, z: f64) -> f32 {
        f32::from(self.map_bounds.size.height) / 2.0 - ((z - self.view.cz) * self.view.s) as f32
    }
    fn wx(&self, px_: f32) -> f64 {
        (px_ - f32::from(self.map_bounds.size.width) / 2.0) as f64 / self.view.s + self.view.cx
    }
    fn wz(&self, py: f32) -> f64 {
        (f32::from(self.map_bounds.size.height) / 2.0 - py) as f64 / self.view.s + self.view.cz
    }
    fn local(&self, p: Point<Pixels>) -> (f32, f32) {
        (f32::from(p.x - self.map_bounds.origin.x), f32::from(p.y - self.map_bounds.origin.y))
    }
    /// World point under a window position, in the current view.
    fn world_at(&mut self, pos: Point<Pixels>) -> Option<Pt> {
        let (lx, ly) = self.local(pos);
        let map = self.map.clone()?;
        if self.view_mode == ViewMode::Map2D {
            Some(Pt { x: self.wx(lx), z: self.wz(ly) })
        } else {
            self.v3.pick(&map.tr, lx, ly)
        }
    }

    fn mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if ev.click_count == 2 && ev.button == MouseButton::Left && self.view_mode != ViewMode::Map2D {
            if let (Some(p), Some(map)) = (self.world_at(ev.position), self.map.clone()) {
                if !self.aim_ready() {
                    self.v3.center_on(&map.t, p);
                    cx.notify();
                }
            }
            return;
        }
        self.drag = Some(Drag { start: ev.position, last: ev.position, btn: ev.button, pan: ev.button != MouseButton::Left || ev.modifiers.shift, moved: false, view: (self.view.cx, self.view.cz) });
    }

    fn mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let (Some(map), true) = (self.map.clone(), self.map_bounds.contains(&ev.position)) {
            self.hud = match self.world_at(ev.position) {
                Some(p) => format!("X {:.1}  Z {:.1}  H {:.2} m{}", p.x, p.z, map.stand(p.x, p.z), self.a.map_or(String::new(), |a| format!("   from A {:.1} m", (p.x - a.x).hypot(p.z - a.z)))),
                None => String::new(),
            };
            cx.notify();
        }
        let Some(d) = self.drag.as_mut() else { return };
        if ev.pressed_button.is_none() {
            self.drag = None;
            return;
        }
        let (dx, dy) = (f32::from(ev.position.x - d.start.x), f32::from(ev.position.y - d.start.y));
        if !d.moved && dx.abs() + dy.abs() <= 4.0 {
            return;
        }
        d.moved = true;
        if self.view_mode == ViewMode::Map2D {
            self.view.cx = d.view.0 - dx as f64 / self.view.s;
            self.view.cz = d.view.1 + dy as f64 / self.view.s;
        } else {
            let (sx, sy) = (f32::from(ev.position.x - d.last.x), f32::from(ev.position.y - d.last.y));
            d.last = ev.position;
            let pan = d.pan;
            let aim_ready = self.aim_ready();
            if let (Some(map), false) = (self.map.clone(), aim_ready) {
                self.v3.drag(map.far.as_ref().map_or(&map.t, |f| &f.t), sx, sy, pan, f32::from(self.map_bounds.size.height));
            }
        }
        cx.notify();
    }

    fn mouse_up(&mut self, ev: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.drag.take() else { return };
        if d.moved || !self.map_bounds.contains(&ev.position) {
            return;
        }
        let Some(p) = self.world_at(ev.position) else { return };
        if !self.map.as_ref().is_some_and(|m| m.t.reaches(p.x, p.z)) {
            return;
        }
        match d.btn {
            MouseButton::Left => {
                self.place_a(p);
            }
            MouseButton::Right => self.b = Some(p),
            _ => return,
        }
        self.update_aim(cx);
    }

    /// Puts A's tank at `p`: in a spawn zone it faces the way the game spawns it, anywhere else it faces B.
    fn place_a(&mut self, p: Pt) {
        self.a = Some(p);
        self.heading = self.areas().iter().find(|a| a.kind == "spawn" && scene::in_shape(&scene::area_shape(a), p.x, p.z)).map(scene::spawn_heading);
    }

    fn wheel(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let dy = -f32::from(ev.delta.pixel_delta(px(40.)).y); // the page's deltaY: positive = away from the user
        if self.view_mode == ViewMode::Map2D {
            let (lx, ly) = self.local(ev.position);
            let (x, z) = (self.wx(lx), self.wz(ly));
            self.view.s = (self.view.s * (-dy as f64 * 0.0015).exp()).clamp(0.01, 40.0);
            self.view.cx = x - (lx - f32::from(self.map_bounds.size.width) / 2.0) as f64 / self.view.s;
            self.view.cz = z + (ly - f32::from(self.map_bounds.size.height) / 2.0) as f64 / self.view.s;
        } else {
            let aim = self.aim_ready();
            self.v3.zoom(dy, aim, self.view_mode == ViewMode::Sight);
        }
        cx.notify();
    }

    /// W/S (or up/down) drive A's tank, A/D (left/right) steer it. Keys only act while the map has the focus,
    /// so typing in a search box or number field never moves the tank or toggles anything.
    fn drive_key(key: &str) -> Option<&'static str> {
        match key {
            "w" | "up" => Some("w"),
            "s" | "down" => Some("s"),
            "a" | "left" => Some("a"),
            "d" | "right" => Some("d"),
            _ => None,
        }
    }

    fn key_up(&mut self, ev: &KeyUpEvent, _: &mut Window, _: &mut Context<Self>) {
        if let Some(k) = Self::drive_key(&ev.keystroke.key) {
            self.drive_keys.remove(k);
        }
    }

    /// One step of driving: move A along its heading and turn it, then update the aim. false = stop the loop.
    fn drive_step(&mut self, dt: f64, window: &mut Window, cx: &mut Context<Self>) -> bool {
        const FORWARD: f64 = 12.0; // m/s, about 43 km/h
        const REVERSE: f64 = 5.0;
        const TURN: f64 = 45.0 * crate::core::DEG; // per second
        if !self.focus.is_focused(window) {
            self.drive_keys.clear(); // a key released elsewhere never arrives here
        }
        let (Some(map), Some(a)) = (self.map.clone(), self.a) else { self.drive_keys.clear(); self.driving = false; return false };
        if self.drive_keys.is_empty() {
            self.driving = false;
            return false;
        }
        let on = |k: &str| f64::from(u8::from(self.drive_keys.contains(k)));
        let mut hd = self.hull_heading().unwrap_or_default();
        hd += (on("d") - on("a")) * TURN * dt;
        let speed = on("w") * FORWARD - on("s") * REVERSE;
        let (x, z) = (a.x + hd.sin() * speed * dt, a.z + hd.cos() * speed * dt);
        if map.t.reaches(x, z) {
            self.a = Some(Pt { x, z });
        }
        self.heading = Some(hd);
        self.update_aim(cx);
        true
    }

    fn key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) {
            return;
        }
        if let Some(k) = Self::drive_key(&ev.keystroke.key) {
            if self.a.is_none() {
                self.set_status("Place A first (left click), then drive it with W A S D.", true);
                cx.notify();
                return;
            }
            self.drive_keys.insert(k);
            if !self.driving {
                self.driving = true;
                cx.spawn_in(window, async move |this, cx| {
                    let mut last = std::time::Instant::now();
                    loop {
                        cx.background_executor().timer(std::time::Duration::from_millis(16)).await;
                        let dt = last.elapsed().as_secs_f64().min(0.1);
                        last = std::time::Instant::now();
                        if !this.update_in(cx, |this, window, cx| this.drive_step(dt, window, cx)).unwrap_or(false) {
                            break;
                        }
                    }
                }).detach();
            }
            return;
        }
        match ev.keystroke.key.as_str() {
            "r" => {
                let on = !self.sw.on(Sw::Border);
                self.toggle(Sw::Border, on, cx);
            }
            "/" => self.map_sel.update(cx, |s, cx| s.focus(window, cx)),
            _ => {}
        }
    }
}


/// Last map, tank and shell, kept between runs (the page's localStorage "wtv").
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Last {
    map: Option<String>,
    tank: Option<String>,
    shell: Option<String>,
}
impl Last {
    fn path() -> Option<PathBuf> {
        let dir = if cfg!(windows) {
            std::env::var_os("APPDATA").map(PathBuf::from)
        } else {
            std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| std::env::home_dir().map(|h| h.join(".config")))
        };
        dir.map(|d| d.join("wtv-viewer.json"))
    }
    fn load() -> Self {
        Self::path().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
    fn save(&self) {
        if let (Some(p), Ok(b)) = (Self::path(), serde_json::to_vec(self)) {
            std::fs::write(p, b).ok(); // best effort, like the page's storage
        }
    }
}

// -------------------------------------------------------------------- rendering

const BG: u32 = 0x0c0e10;
const PANEL: u32 = 0x14181c;
const CARD: u32 = 0x1a1f24;
const BORDER: u32 = 0x262d34;
const MUTED: u32 = 0x8a939c;

fn card(title: &str) -> Div {
    div().flex().flex_col().gap_1p5().p_3().rounded_lg().bg(rgb(CARD)).border_1().border_color(rgb(BORDER)).child(
        div().flex().items_center().gap_1p5().text_xs().font_weight(FontWeight::BOLD).text_color(rgb(COL_A)).child(div().size_1p5().rounded_full().bg(rgb(COL_A))).child(title.to_uppercase()),
    )
}
fn field(label: &str, el: impl IntoElement) -> Div {
    div().flex().flex_col().gap_0p5().flex_1().min_w_0().child(div().text_xs().text_color(rgb(MUTED)).child(label.to_string())).child(el)
}

impl Viewer {
    fn switch(&self, id: &'static str, s: Sw, title: &str, sub: Option<&str>, swatch: Option<u32>, cx: &mut Context<Self>) -> impl IntoElement {
        div().flex().items_center().gap_2().w_full().child(
            Switch::new(id).small().checked(self.sw.on(s)).on_click(cx.listener(move |this, v: &bool, _, cx| this.toggle(s, *v, cx))),
        ).when_some(swatch, |d, c| d.child(div().size_3().rounded_sm().bg(rgb(c))))
        .child(div().flex().flex_col().flex_1().min_w_0().child(div().text_sm().child(title.to_string())).when_some(sub, |d, s| d.child(div().text_xs().text_color(rgb(MUTED)).child(s.to_string()))))
    }

    /// The red zones of the selected mission and mode, numbered from 1 in list order: (name, team, label spot, on).
    /// The label spot is the zone's centre, pulled inside the map when the zone reaches beyond it.
    pub fn red_zones(&self) -> Vec<(String, Option<i64>, (f64, f64), bool)> {
        let mut zones: Vec<(String, Option<i64>, (f64, f64), bool)> = vec![];
        let Some(map) = &self.map else { return zones };
        let t = &map.t;
        let m = 40.0; // keep labels off the very edge
        for a in self.all_areas() {
            if a.kind == "kill" && !zones.iter().any(|z| z.0 == a.name) {
                let (x, z) = match scene::area_shape(&a) {
                    scene::Shape::Poly(p) => (p.iter().map(|q| q[0]).sum::<f64>() / 4.0, p.iter().map(|q| q[1]).sum::<f64>() / 4.0),
                    scene::Shape::Circle { c, .. } => (c[0], c[1]),
                };
                let on = !self.hidden_red.contains(&a.name);
                zones.push((a.name, a.team, (x.clamp(t.ox + m, t.x1 - m), z.clamp(t.oz + m, t.z1 - m)), on));
            }
        }
        zones
    }

    /// Fold-out list of the red zones of the selected mission and mode, each with its own switch.
    fn red_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let zones: Vec<(String, Option<i64>)> = self.red_zones().into_iter().map(|z| (z.0, z.1)).collect();
        let shown = zones.iter().filter(|z| !self.hidden_red.contains(&z.0)).count();
        let open = self.red_open;
        let names: Vec<String> = zones.iter().map(|z| z.0.clone()).collect();
        let (on_all, off_all) = (names.clone(), names);
        div().flex().flex_col().gap_1().pl(px(44.)).when(!zones.is_empty(), |d| {
            d.child(
                div().id("red-list").flex().items_center().gap_1().cursor_pointer().text_xs().text_color(rgb(MUTED))
                    .child(format!("{} Choose red zones ({shown} of {} on)", if open { "▾" } else { "▸" }, zones.len()))
                    .on_click(cx.listener(|this, _, _, cx| { this.red_open = !this.red_open; cx.notify(); })),
            )
            .when(open, |d| {
                d.child(div().flex().gap_2()
                    .child(Button::new("red-all").label("All on").xsmall().on_click(cx.listener(move |this, _, _, cx| this.set_red(on_all.clone(), true, cx))))
                    .child(Button::new("red-none").label("All off").xsmall().on_click(cx.listener(move |this, _, _, cx| this.set_red(off_all.clone(), false, cx)))))
                .children(zones.into_iter().enumerate().map(|(i, (name, team))| {
                    let label = name.replace('_', " ");
                    let who = match team { Some(1) => "team 1", Some(2) => "team 2", _ => "both" };
                    let n = name.clone();
                    Checkbox::new(("red-zone", i)).checked(!self.hidden_red.contains(&name)).label(format!("{}.  {label} · {who}", i + 1))
                        .on_click(cx.listener(move |this, on: &bool, _, cx| this.set_red([n.clone()], *on, cx)))
                }))
            })
        })
    }

    fn sidebar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let high_txt = self.high_shown().map(|(x, z, h)| format!("{h:.1} m at X {x:.0}, Z {z:.0}")).unwrap_or_default();
        let aim_lines: Vec<(String, u8)> = match &self.aim {
            Some(a) => scene::aim_lines(a, &self.params(cx)),
            None => vec![(if self.map.is_some() { "Left click A, right click B." } else { "Load a map." }.to_string(), 0)],
        };
        let help = [("Left click", "firing point A"), ("Right click", "target B"), ("Wheel", "zoom (aim view: field of view)"), ("2D drag", "pan"), ("3D drag", "rotate; right or shift drag pans; double click centres"), ("W A S D", "drive A's tank: forward, back, steer (arrows too; click the map first)"), ("R", "map border on / off"), ("/", "search levels")];
        div().id("sidebar").w(px(340.)).h_full().flex_none().flex().flex_col().gap_3().p_3().overflow_y_scroll().bg(rgb(PANEL)).border_r_1().border_color(rgb(BORDER))
            .child(div().flex().items_center().gap_2().child(div().px_1p5().py_0p5().rounded_md().bg(rgb(COL_A)).text_color(rgb(0x111111)).font_weight(FontWeight::BOLD).child("WT"))
                .child(div().flex().flex_col().child(div().font_weight(FontWeight::BOLD).child("Ballistic Visualizer")).child(div().text_xs().text_color(rgb(MUTED)).child("Ground battle maps, zones and shell arcs"))))
            .child(card("Map")
                .child(field("Level", Select::new(&self.map_sel).search_placeholder("Search levels…")))
                .child(div().flex().gap_2().child(field("View", Select::new(&self.view_sel))).child(field("Game mode", Select::new(&self.mode_sel))))
                .child(field("Mission (zones differ per mission and mode)", Select::new(&self.mission_sel)))
                .when(!self.rank_spans().is_empty(), |d| {
                    // what the battle's rank changes: which airfields, heli pads and AA guns it has
                    d.child(field("Battle rating (airfields, heli pads, AA)", div().flex().flex_wrap().gap_1().children(self.rank_spans().into_iter().enumerate().map(|(i, r)| {
                        let on = r[0] <= self.rank && self.rank <= r[1];
                        Button::new(("rank", i)).label(br_span(r)).small().when(on, |b| b.primary()).on_click(cx.listener(move |this, _, _, cx| {
                            this.rank = r[1].min(RANK_TOP);
                            this.v3.dirty();
                            cx.notify();
                        }))
                    }))))
                })
                .child(div().flex().items_center().gap_2().child(Button::new("high").label("Find highest point").small().on_click(cx.listener(|this, _, _, cx| this.find_high(cx))))
                    .child(div().text_xs().text_color(rgb(MUTED)).child(high_txt))))
            .child(card("Layers")
                .child(self.switch("sw-border", Sw::Border, "Map border", Some("Outside the battle area, inside the map bounds (countdown)"), Some(0xe61414), cx))
                .child(self.switch("sw-red", Sw::Red, "Red zones", Some("Placed kill areas (countdown inside)"), Some(0x8c0000), cx))
                .child(self.red_list(cx))
                .child(self.switch("sw-caps", Sw::Caps, "Capture zones and spawns", None, Some(0xf2d14b), cx))
                .when(self.map.as_ref().is_some_and(|m| m.far.is_some()), |d| d.child(self.switch("sw-air", Sw::Air, "Aircraft and helicopter spawns", Some("Heli pads, airfields, their AA guns and the spawns in the air (whole level)"), Some(COL_HELI), cx)))
                .child(self.switch("sw-water", Sw::Water, "Water", None, Some(0x3c8cc0), cx))
                .child(self.switch("sw-grid", Sw::Grid, "Sectors (as on the game's map)", None, None, cx))
                .child(self.switch("sw-build", Sw::Build, "Objects in 3D", Some("Buildings always block"), None, cx))
                .child(self.switch("sw-trees", Sw::Trees, "Trees and bushes in 3D", None, None, cx))
                .child(self.switch("sw-tanks", Sw::Tanks, "Tank models in 3D", Some("At A your tank, at B a T-72A, facing each other"), None, cx))
                .child(self.switch("sw-detail", Sw::GroundDetail, "Ground detail textures up close (3D)", None, None, cx))
                .child(self.switch("sw-vsight", Sw::VegSight, "Trees and bushes block sight", None, None, cx))
                .child(self.switch("sw-vshots", Sw::VegShots, "Trees and bushes block shots", None, None, cx)))
            .child(card("Gun")
                .child(field("Tank", Select::new(&self.tank_sel).search_placeholder("Type to search…")))
                .child(field("Shell", Select::new(&self.shell_sel)))
                .child(div().flex().gap_2().child(field("Pitch min °", Input::new(&self.pmin).small())).child(field("Pitch max °", Input::new(&self.pmax).small())).child(field("Max range m", Input::new(&self.range).small())))
                .child(div().flex().gap_2().child(field("Gun height m", Input::new(&self.gun_h).small())).child(field("Target height m", Input::new(&self.tgt_h).small()))))
            .child(card("Aim A → B")
                .child(div().flex().flex_col().font_family(cx.theme().mono_font_family.clone()).text_xs().children(aim_lines.into_iter().map(|(s, k)| {
                    div().min_h(px(14.)).text_color(rgb([0xd8dde2, 0x58c472, 0xe2574c][k as usize])).child(s)
                })))
                .child(self.switch("sw-arc", Sw::Arc, "Shell arc in 3D", Some("Path, drop curtain, apex and impact"), None, cx))
                .child(self.switch("sw-spread", Sw::Spread, "Shell spread", Some("Where shells can land: the gun's dispersion from the game files"), None, cx))
                .child(self.switch("sw-researched", Sw::Researched, "Fire-control modules researched", Some("Adjustment of Fire, Elevation Mechanism: without them the spread is wider"), None, cx)))
            .child(card("Sweeps")
                .child(div().flex().gap_2().child(field("3D terrain detail", Select::new(&self.detail_sel))).child(field("Sweep performance", Select::new(&self.perf_sel))))
                .child(self.switch("sw-clip", Sw::Clip, "Only battle area", Some("Hit target B also skips red zones"), None, cx))
                .child(div().flex().gap_2()
                    .child(Button::new("reach").primary().label("Reach from A").flex_1().on_click(cx.listener(|this, _, _, cx| this.run_sweep(SweepKind::Reach, cx))))
                    .child(Button::new("hit").primary().label("Hit target B").flex_1().on_click(cx.listener(|this, _, _, cx| this.run_sweep(SweepKind::Hit, cx)))))
                .child(Button::new("view").primary().label("Visibility from A").on_click(cx.listener(|this, _, _, cx| this.run_sweep(SweepKind::View, cx))))
                .child(div().flex().gap_2()
                    .child(Button::new("clear").label("Clear overlay").flex_1().on_click(cx.listener(|this, _, _, cx| { this.overlay = None; this.v3.dirty(); cx.notify(); })))
                    .child(Button::new("center").label("Center map").flex_1().on_click(cx.listener(|this, _, _, cx| { this.center_map(); this.v3.dirty(); cx.notify(); }))))
                .child(div().text_xs().text_color(rgb(MUTED)).child("Collision: HM2 terrain plus large objects (buildings, big rocks, walls) as solid blocks up to their tops: no windows, gaps under bridges or overhangs. Tree and bush crowns are solid columns too when they block. Fences, kerbs and debris never block.")))
            .child(card("Controls").children(help.map(|(k, v)| div().flex().gap_2().text_xs().child(div().w(px(80.)).font_weight(FontWeight::BOLD).child(k)).child(div().flex_1().text_color(rgb(MUTED)).child(v)))))
    }

    fn legend(&self) -> Option<Vec<(Option<u32>, &'static str)>> {
        let (ov, _) = self.overlay.as_ref()?;
        Some(match ov.kind {
            SweepKind::Reach => vec![(Some(0x58c472), "target at this spot can be hit from A")],
            SweepKind::Hit => vec![(None, "Shooter positions for B:"), (Some(0x58c472), "low arc"), (Some(0xe98a3c), "high arc only"), (Some(0x4fb3e8), "both")],
            SweepKind::View => vec![(None, "Seen from A:"), (Some(0x58c472), "visible"), (Some(0x000000), "hidden · view cut by"), (Some(0xe23c32), "terrain"), (Some(0xf09628), "object"), (Some(0xfae63c), "trees")],
        })
    }
}

fn glass() -> Div {
    div().absolute().px_2().py_1().rounded_md().bg(color(0x0c0e10, 0.82)).border_1().border_color(rgb(BORDER)).text_xs()
}

impl Render for Viewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some((its, i)) = self.pending_missions.take() {
            self.mission_sel.update(cx, |s, cx| { s.set_items(SearchableVec::new(its), window, cx); s.set_selected_index(Some(IndexPath::new(i)), window, cx); });
        }
        if let Some(i) = self.pending_view.take() {
            self.view_sel.update(cx, |s, cx| s.set_selected_index(Some(IndexPath::new(i)), window, cx));
        }
        if self.overlay.as_ref().is_some_and(|(o, _)| self.sweep_input(o.kind, cx).is_none_or(|i| i.6 != self.overlay_key)) {
            self.overlay = None; // it no longer shows what the settings give
            self.v3.dirty();
        }
        let me = cx.entity();
        let border_on = self.sw.on(Sw::Border);
        let view3d = self.view_mode != ViewMode::Map2D;
        if view3d {
            view3d::prepare(self, window, cx);
        }
        let map_canvas = {
            let me = me.clone();
            let me2 = me.clone();
            canvas(
                move |b, _, cx| me2.update(cx, |this, cx| {
                    this.map_bounds = b;
                    if this.center_pending && b.size.width > px(0.) {
                        this.center_pending = false; // the map arrived before the canvas had a size
                        this.center_map();
                        this.v3.dirty();
                        cx.notify();
                    }
                }),
                move |b, _, window, cx| {
                    window.with_content_mask(Some(ContentMask { bounds: b }), |window| {
                        me.update(cx, |this, cx| {
                            if this.view_mode == ViewMode::Map2D {
                                crate::draw2d::map(this, b, window, cx);
                            } else {
                                view3d::paint(this, b, window, cx);
                            }
                        })
                    })
                },
            ).size_full()
        };
        let profile = {
            let me = me.clone();
            canvas(|_, _, _| (), move |b, _, window, cx| me.update(cx, |this, cx| crate::draw2d::profile(this, b, window, cx))).size_full()
        };
        let legend = self.legend();
        let pt_btns = matches!(self.view_mode, ViewMode::Map2D | ViewMode::Orbit);
        let pill = |id: &'static str, label: &'static str| div().id(id).px_3().py_1().rounded_md().text_xs().font_weight(FontWeight::BOLD).cursor_pointer()
            .bg(color(0x0c0e10, 0.82)).border_1().border_color(rgb(BORDER)).child(label)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()); // a click on the button never places A
        div().size_full().flex().bg(rgb(BG)).text_color(rgb(0xe6e9ec)).track_focus(&self.focus).on_key_down(cx.listener(Self::key)).on_key_up(cx.listener(Self::key_up))
            .child(self.sidebar(cx))
            .child(div().flex_1().h_full().flex().flex_col().min_w_0()
                .child(div().id("map").relative().flex_1().min_h_0().overflow_hidden()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::mouse_down))
                    .on_mouse_move(cx.listener(Self::mouse_move))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
                    .on_mouse_up(MouseButton::Right, cx.listener(Self::mouse_up))
                    .on_scroll(cx.listener(Self::wheel))
                    .child(map_canvas)
                    .when(!self.hud.is_empty(), |d| d.child(glass().top_2().left_2().font_family(cx.theme().mono_font_family.clone()).child(self.hud.clone())))
                    .when(!self.status.0.is_empty(), |d| d.child(glass().top_2().right_2().when(self.status.1, |d| d.text_color(rgb(0xff8a80))).child(self.status.0.clone())))
                    .child(div().absolute().top_2().w_full().flex().justify_center().gap_2()
                        .when(pt_btns && self.a.is_some(), |d| d.child(pill("btn-rm-a", "Remove A").on_click(cx.listener(|this, _, _, cx| { this.a = None; this.heading = None; this.update_aim(cx); }))))
                        .when(pt_btns && self.b.is_some(), |d| d.child(pill("btn-rm-b", "Remove B").on_click(cx.listener(|this, _, _, cx| { this.b = None; this.update_aim(cx); }))))
                        .child(
                        div().id("btn-red").px_3().py_1().rounded_md().text_xs().font_weight(FontWeight::BOLD).cursor_pointer()
                            .bg(if border_on { color(0x8c1414, 0.9) } else { color(0x0c0e10, 0.82) }).border_1().border_color(rgb(if border_on { 0xe2574c } else { BORDER }))
                            .child(format!("Map border: {} (R)", if border_on { "ON" } else { "OFF" }))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| { let on = !this.sw.on(Sw::Border); this.toggle(Sw::Border, on, cx); }))))
                    .when_some(legend, |d, items| d.child(glass().bottom_2().right_2().flex().items_center().gap_1().children(items.into_iter().map(|(c, t)| {
                        div().flex().items_center().gap_1().when_some(c, |d, c| d.child(div().size_3().rounded_sm().bg(rgb(c)))).child(t)
                    })))))
                .child(div().h(px(220.)).flex_none().border_t_1().border_color(rgb(BORDER)).child(profile)))
    }
}
