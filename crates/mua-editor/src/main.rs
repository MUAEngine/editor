// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Maifee Ul Asad
//
// Author: Maifee Ul Asad

//! The scene editor.
//!
//! An outliner, an inspector and a viewport, over a [`mua_scene::Scene`] that
//! loads and saves through the same three-stage pipeline the engine loads with.
//!
//! ```bash
//! mua-editor                      # a new scene
//! mua-editor scenes/room.scene    # open one
//! ```
//!
//! # Why it edits the scene and saves the document
//!
//! The editor holds a live [`mua_scene::Scene`] because that is what it draws
//! and what the user drags. It saves by building a
//! [`mua_scene::Document`] from it and writing that — not by remembering the
//! file it read. Every change therefore survives a save, including ones made
//! by code the editor does not know about.
//!
//! The cost of that choice is equally plain: anything a file carried that the
//! live scene does not model — a comment, a key this build ignores — is gone
//! after a save. Which is why the format carries no comments, and why anything
//! added to it must be added to [`mua_scene::Scene`] at the same time.

mod history;
mod models;
mod ui;

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use mua_app::{App, AppConfig, AppError, Context, Game, RenderContext};
use mua_math::{Mat4, Quat, Vec3};
use mua_platform::{Button, Key};
use mua_profile as profile;
use mua_rhi::{CullMode, DrawCall, Viewport};
use mua_scene::format::{self, Document, ModelRef};
use mua_scene::{NodeId, Scene, SceneIr, Transform};
use mua_sprite::{Font, SpriteBatch};

use history::{EditKind, History};
use models::Model;
use ui::BitmapMetrics;

/// Width of the outliner, in pixels.
const OUTLINER_WIDTH: f32 = 300.0;
/// Width of the inspector.
const INSPECTOR_WIDTH: f32 = 300.0;
/// How far a nudge moves a node.
const NUDGE: f32 = 0.25;

/// An orbiting camera: where it looks from, and at what.
#[derive(Clone, Copy, Debug)]
struct Camera {
    /// Horizontal angle, radians.
    yaw: f32,
    /// Vertical angle, radians. Clamped short of straight up and down.
    pitch: f32,
    /// Distance from the target.
    distance: f32,
    /// What it orbits.
    target: Vec3,
}

impl Default for Camera {
    fn default() -> Self {
        Self { yaw: 0.6, pitch: 0.45, distance: 9.0, target: Vec3::new(0.0, 0.5, 0.0) }
    }
}

impl Camera {
    /// Where the eye is.
    fn eye(&self) -> Vec3 {
        let horizontal = self.distance * self.pitch.cos();
        self.target
            + Vec3::new(
                horizontal * self.yaw.sin(),
                self.distance * self.pitch.sin(),
                horizontal * self.yaw.cos(),
            )
    }

    /// The view-projection for a window of this size.
    fn matrix(&self, width: u32, height: u32) -> Mat4 {
        let aspect = width.max(1) as f32 / height.max(1) as f32;
        let projection = Mat4::perspective_rh(std::f32::consts::FRAC_PI_4, aspect, 0.05, 500.0);
        projection.mul_mat4(&Mat4::look_at_rh(self.eye(), self.target, Vec3::Y))
    }

    /// Orbits, keeping the pitch short of the poles.
    ///
    /// At exactly straight up the view matrix's up vector is parallel to its
    /// forward and the camera flips — a bug every orbit camera has once.
    fn orbit(&mut self, yaw: f32, pitch: f32) {
        const LIMIT: f32 = std::f32::consts::FRAC_PI_2 - 0.02;
        self.yaw += yaw;
        self.pitch = (self.pitch + pitch).clamp(-LIMIT, LIMIT);
    }

    /// Closest the eye may come to the target.
    ///
    /// Not zero: at zero the eye sits on the target and `look_at` of a zero
    /// vector is undefined, which shows up as a view matrix full of NaN.
    const MIN_DISTANCE: f32 = 0.5;

    /// Furthest the eye may go, so one wheel flick cannot lose the scene.
    const MAX_DISTANCE: f32 = 200.0;

    /// Moves closer or further, never through the target.
    fn zoom(&mut self, amount: f32) {
        self.distance =
            (self.distance * (1.0 - amount * 0.1)).clamp(Self::MIN_DISTANCE, Self::MAX_DISTANCE);
    }
}

/// What the editor is doing with the file.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Status {
    Idle,
    Saved(String),
    Loaded(String),
    Failed(String),
}

/// Mounts the folder the scene file lives in.
///
/// Model paths in a scene file are relative to the scene, which is what a
/// person means when they type `models/crate.glb` next to `room.json`. The VFS
/// mount is what makes that true **and** stops a path from leaving the folder —
/// a scene file can come from anywhere, including somewhere that wants to read
/// `../../.ssh/id_rsa`.
fn content_vfs(scene_path: &std::path::Path) -> mua_vfs::Vfs {
    let mut vfs = mua_vfs::Vfs::new();
    let directory = scene_path.parent().filter(|p| !p.as_os_str().is_empty());
    vfs.mount_directory("", directory.unwrap_or_else(|| std::path::Path::new(".")));
    vfs
}

/// One of the three axes a translate handle moves along.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Axis {
    X,
    Y,
    Z,
}

impl Axis {
    /// All three, in the order they are drawn and hit-tested.
    const ALL: [Self; 3] = [Self::X, Self::Y, Self::Z];

    /// The world direction it moves along.
    const fn direction(self) -> Vec3 {
        match self {
            Self::X => Vec3::new(1.0, 0.0, 0.0),
            Self::Y => Vec3::new(0.0, 1.0, 0.0),
            Self::Z => Vec3::new(0.0, 0.0, 1.0),
        }
    }

    /// Red, green, blue — the convention every 3D tool shares. A person who
    /// has used one knows which handle is which before reading anything.
    const fn color(self) -> [u8; 4] {
        match self {
            Self::X => [220, 70, 70, 255],
            Self::Y => [80, 200, 90, 255],
            Self::Z => [70, 120, 230, 255],
        }
    }
}

/// A translate drag in progress.
#[derive(Clone, Copy, Debug)]
struct Drag {
    axis: Axis,
    /// What is being moved. Held so a drag survives the selection changing
    /// under it — which it cannot do today, and would be a silent disaster if
    /// it ever could.
    node: NodeId,
    /// Where on the axis the drag started, so the handle keeps the grip point
    /// under the pointer instead of snapping its origin there.
    grip: f32,
    /// The node's local translation when the drag began.
    from: Vec3,
    /// Whether the undo snapshot has been taken yet.
    ///
    /// Taken on the first movement, not on the press: clicking a handle and
    /// letting go without moving is not an edit, and an undo stack full of
    /// those is an undo stack nobody trusts.
    recorded: bool,
}

/// The eight corners of a unit box, as per-axis "use the low bound" flags.
const CORNERS: [[bool; 3]; 8] = [
    [false, false, false],
    [false, false, true],
    [false, true, false],
    [false, true, true],
    [true, false, false],
    [true, false, true],
    [true, true, false],
    [true, true, true],
];

struct Editor {
    scene: Scene,
    models: Vec<ModelRef>,
    selected: Option<NodeId>,
    path: PathBuf,
    status: Status,
    dirty: bool,
    gui: mua_gui::Context,
    metrics: BitmapMetrics,
    ir: SceneIr,
    /// Loaded geometry, parallel to `models`.
    loaded: Vec<Model>,
    /// Where the editor reads content from.
    vfs: mua_vfs::Vfs,
    /// Undo and redo.
    history: History,
    /// The orbiting camera.
    camera: Camera,
    /// Vertices for one frame of 3D, rebuilt each frame and reused.
    geometry: (Vec<mua_rhi::Vertex>, Vec<u32>),
    /// The gizmo's own geometry, drawn after the scene and on top of it.
    gizmo: (Vec<mua_rhi::Vertex>, Vec<u32>),
    /// Which axis owns which slice of `gizmo.1`.
    gizmo_spans: Vec<(Axis, std::ops::Range<usize>)>,
    /// The drag in progress, if any.
    drag: Option<Drag>,
    /// Which node owns which slice of `geometry.1`, in draw order.
    ///
    /// Picking walks this rather than the scene: the triangles are already in
    /// world space here, so a click tests exactly what is on screen — a node
    /// drawn in the wrong place is picked in the wrong place too, which is the
    /// honest answer.
    spans: Vec<(NodeId, std::ops::Range<usize>)>,
    /// The pointer, snapshotted during `update`.
    ///
    /// `RenderContext` does not carry input — rendering is not supposed to
    /// read it — so the one consumer that genuinely needs it, an
    /// immediate-mode UI built during the draw, takes a copy on the frame's
    /// update instead of reaching sideways for it.
    pointer: mua_gui::Input,
}

impl Editor {
    fn new(path: PathBuf) -> Self {
        let path_for_content = path.clone();
        let metrics = BitmapMetrics::new(Font::built_in(), 2.0);
        let mut gui = mua_gui::Context::new();
        gui.set_text_measure(Box::new(BitmapMetrics::new(Font::built_in(), 2.0)));

        let mut editor = Self {
            scene: Scene::new(),
            models: Vec::new(),
            selected: None,
            path,
            status: Status::Idle,
            dirty: false,
            gui,
            metrics,
            loaded: Vec::new(),
            vfs: content_vfs(&path_for_content),
            history: History::new(),
            camera: Camera::default(),
            geometry: (Vec::new(), Vec::new()),
            spans: Vec::new(),
            gizmo: (Vec::new(), Vec::new()),
            gizmo_spans: Vec::new(),
            drag: None,
            ir: SceneIr::new(),
            pointer: mua_gui::Input::default(),
        };
        if editor.path.exists() {
            editor.load();
        } else {
            editor.new_scene();
        }
        editor
    }

    /// A scene with something in it, so an empty editor is not a blank screen.
    fn new_scene(&mut self) {
        self.scene = Scene::new();
        let root = self.scene.add_root("scene", Transform::IDENTITY);
        let child = self.scene.add_child(
            root,
            "node",
            Transform::from_translation(Vec3::new(0.0, 0.5, 0.0)),
        );
        if let Some(child) = child {
            if let Some(node) = self.scene.node_mut(child) {
                node.meshes = vec![0];
            }
        }
        self.selected = Some(root);
        self.dirty = false;
        self.models.clear();
        self.loaded.clear();
        self.history.clear();
    }

    fn load(&mut self) {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) => {
                self.status = Status::Failed(format!("{}: {e}", self.path.display()));
                return;
            }
        };
        match format::load(&text) {
            Ok((scene, document)) => {
                self.scene = scene;
                self.models = document.models;
                self.selected = self.scene.roots().first().copied();
                self.dirty = false;
                // Content is relative to *this* file, which may not be the
                // file the editor started on.
                self.vfs = content_vfs(&self.path);
                self.loaded = models::load_all(&self.vfs, &self.models);
                // A history carried across files would undo this scene into
                // the previous one's state.
                self.history.clear();
                let missing = self.loaded.iter().filter(|m| m.is_placeholder()).count();
                let mut what = format!("{} — {} nodes", self.path.display(), self.scene.len());
                if missing > 0 {
                    // Named here because the viewport only shows a magenta box;
                    // the count is what tells a person it is not their modelling.
                    let _ = write!(what, ", {missing} missing");
                }
                self.status = Status::Loaded(what);
            }
            // The error carries a line. Showing it is the whole reason the
            // format keeps one.
            Err(e) => self.status = Status::Failed(e.to_string()),
        }
    }

    fn save(&mut self) {
        let document = format::to_document(&self.scene, &self.models);
        let text = format::write(&document);
        match std::fs::write(&self.path, text) {
            Ok(()) => {
                self.dirty = false;
                self.status = Status::Saved(self.path.display().to_string());
            }
            Err(e) => self.status = Status::Failed(format!("{}: {e}", self.path.display())),
        }
    }

    /// The selected node, or the first root, or nothing.
    fn current(&self) -> Option<NodeId> {
        self.selected.filter(|id| self.scene.node(*id).is_some())
    }

    fn select_next(&mut self) {
        let order: Vec<NodeId> = self.scene.iter_depth_first().collect();
        if order.is_empty() {
            self.selected = None;
            return;
        }
        let next = self
            .current()
            .and_then(|id| order.iter().position(|o| *o == id))
            .map_or(0, |i| (i + 1) % order.len());
        self.selected = Some(order[next]);
    }

    /// Snapshots the current state before an edit changes it.
    fn record(&mut self, kind: EditKind) {
        let before = format::to_document(&self.scene, &self.models);
        self.history.record(before, kind);
        self.dirty = true;
    }

    /// Replaces the scene with a document, keeping the selection where it can.
    ///
    /// Node handles do not survive an undo — the scene is rebuilt, so every
    /// `NodeId` is new. The selection is restored by **position in depth-first
    /// order**, which is stable across a rebuild and is what a person watching
    /// the outliner would expect.
    fn restore(&mut self, document: &Document) {
        let selected_row = self
            .current()
            .and_then(|id| self.scene.iter_depth_first().position(|other| other == id));
        self.scene = format::instantiate(document);
        self.models.clone_from(&document.models);
        self.selected = selected_row
            .and_then(|row| self.scene.iter_depth_first().nth(row))
            .or_else(|| self.scene.roots().first().copied());
        self.dirty = true;
    }

    fn undo(&mut self) {
        let current = format::to_document(&self.scene, &self.models);
        if let Some(document) = self.history.undo(current) {
            self.restore(&document);
            self.status = Status::Idle;
        }
    }

    fn redo(&mut self) {
        let current = format::to_document(&self.scene, &self.models);
        if let Some(document) = self.history.redo(current) {
            self.restore(&document);
            self.status = Status::Idle;
        }
    }

    fn nudge(&mut self, delta: Vec3) {
        let Some(id) = self.current() else { return };
        self.record(EditKind::Transform);
        if let Some(node) = self.scene.node_mut(id) {
            node.local.translation += delta;
        }
    }

    fn spin(&mut self, radians: f32) {
        let Some(id) = self.current() else { return };
        self.record(EditKind::Transform);
        if let Some(node) = self.scene.node_mut(id) {
            let turn = Quat::from_axis_angle(Vec3::Y, radians);
            node.local.rotation = turn.mul_quat(node.local.rotation).normalize();
        }
    }

    fn add_child(&mut self) {
        self.record(EditKind::Structure);
        let name = format!("node{}", self.scene.len());
        let new = match self.current() {
            Some(parent) => self.scene.add_child(parent, &name, Transform::IDENTITY),
            None => Some(self.scene.add_root(&name, Transform::IDENTITY)),
        };
        if let Some(new) = new {
            if let Some(node) = self.scene.node_mut(new) {
                // Model 0 when there is one; otherwise no model, which draws
                // the placeholder and says what is missing.
                node.meshes = if self.models.is_empty() { Vec::new() } else { vec![0] };
            }
            self.selected = Some(new);
        }
    }

    fn delete(&mut self) {
        let Some(id) = self.current() else { return };
        self.record(EditKind::Structure);
        let removed = self.scene.remove(id);
        if removed > 0 {
            self.selected = self.scene.roots().first().copied();
            self.status = Status::Idle;
        }
    }

    fn toggle_visible(&mut self) {
        let Some(id) = self.current() else { return };
        self.record(EditKind::Property);
        if let Some(node) = self.scene.node_mut(id) {
            node.visible = !node.visible;
        }
    }

    /// Points the camera at the selected node.
    fn frame_selection(&mut self) {
        let Some(id) = self.current() else { return };
        let Some(world) = self.scene.world_matrix(id) else { return };
        self.camera.target = world.transform_point3(Vec3::ZERO);

        // Pull back far enough to see the whole thing. The bounds are the
        // model's own, so framing a crate and framing a terrain tile do not
        // leave the camera in the same place — which is the only reason to
        // have a frame key at all.
        let model = self
            .scene
            .node(id)
            .and_then(|node| node.meshes.first().copied())
            .and_then(|mesh| self.loaded.get(mesh));
        let radius = model.and_then(models::bounds).map_or(1.0, |(lo, hi)| {
            // Measured after the node's transform, so a scaled instance frames
            // at the size it is drawn, not the size it was authored.
            let centre = (lo + hi) * 0.5;
            let mut radius: f32 = 0.0;
            for corner in CORNERS {
                let point = Vec3::new(
                    if corner[0] { lo.x } else { hi.x },
                    if corner[1] { lo.y } else { hi.y },
                    if corner[2] { lo.z } else { hi.z },
                );
                let local = point - centre;
                radius = radius.max(world.transform_vector3(local).length());
            }
            radius
        });
        // Twice the radius clears the near plane and leaves the object filling
        // about half the view, which reads as "framed" rather than "touching
        // the edges".
        self.camera.distance = (radius * 2.5).max(Camera::MIN_DISTANCE);
    }

    /// The node drawn under a pixel, and how far away it is.
    ///
    /// Tests the triangles the viewport actually drew, in world space, nearest
    /// first. That is slower than a bounding-volume hierarchy and exactly
    /// right here: an editor scene is thousands of triangles, a click happens
    /// when a person moves their hand, and a pick that disagrees with what is
    /// on screen is worse than one that takes a millisecond.
    fn pick(&self, x: f32, y: f32, width: u32, height: u32) -> Option<(NodeId, f32)> {
        let _scope = profile::scope("editor.pick");
        let ray = mua_math::ray_through_pixel(
            &self.camera.matrix(width, height),
            x,
            y,
            mua_math::Viewport::new(width, height),
        )?;
        let (vertices, indices) = &self.geometry;

        let mut best: Option<(NodeId, f32)> = None;
        for (node, span) in &self.spans {
            for triangle in indices[span.clone()].chunks_exact(3) {
                let [a, b, c] =
                    [triangle[0], triangle[1], triangle[2]].map(|i| vertices[i as usize].position);
                let Some(t) = mua_math::intersect_triangle(ray, a, b, c) else { continue };
                if best.is_none_or(|(_, nearest)| t < nearest) {
                    best = Some((*node, t));
                }
            }
        }
        best
    }

    /// Selects whatever is under the pixel, or clears the selection.
    ///
    /// Clicking empty space deselects rather than keeping the last selection,
    /// because the alternative is a HUD describing a node the person stopped
    /// thinking about two clicks ago.
    fn pick_at(&mut self, x: f32, y: f32, width: u32, height: u32) {
        self.selected = self.pick(x, y, width, height).map(|(node, _)| node);
    }

    /// Where the translate handle sits, in world space.
    fn gizmo_origin(&self) -> Option<Vec3> {
        let id = self.current()?;
        Some(self.scene.world_matrix(id)?.transform_point3(Vec3::ZERO))
    }

    /// How long the handles are, in world units.
    ///
    /// Proportional to the camera's distance, so the gizmo keeps roughly the
    /// same size on screen whatever it is attached to. A handle measured in
    /// world units is a speck on a terrain tile and swallows a doorknob.
    fn gizmo_scale(&self) -> f32 {
        self.camera.distance * 0.18
    }

    /// Rebuilds the handle geometry for this frame.
    fn build_gizmo(&mut self) {
        let (mut vertices, mut indices) = std::mem::take(&mut self.gizmo);
        let mut spans = std::mem::take(&mut self.gizmo_spans);
        vertices.clear();
        indices.clear();
        spans.clear();

        if let Some(origin) = self.gizmo_origin() {
            let length = self.gizmo_scale();
            // Fat enough to grab. A handle one pixel wide is a handle that
            // takes three tries, and the thickness is what the ray tests
            // against — so it is the hit-box as well as the look.
            let thickness = length * 0.06;

            for axis in Axis::ALL {
                let direction = axis.direction();
                let half = direction * (length * 0.5)
                    + Vec3::new(
                        if axis == Axis::X { 0.0 } else { thickness },
                        if axis == Axis::Y { 0.0 } else { thickness },
                        if axis == Axis::Z { 0.0 } else { thickness },
                    );
                let lit = if self.drag.is_some_and(|d| d.axis == axis) {
                    // The grabbed axis goes white, so a drag says which one it
                    // took — the commonest confusion with a gizmo is dragging
                    // the axis next to the one you meant.
                    [255, 255, 255, 255]
                } else {
                    axis.color()
                };
                let (shaft, shaft_indices) = models::box_mesh(half, lit);
                let centre = origin + direction * (length * 0.5);

                let base = vertices.len() as u32;
                let first = indices.len();
                vertices.extend(
                    shaft.iter().map(|v| mua_rhi::Vertex { position: v.position + centre, ..*v }),
                );
                indices.extend(shaft_indices.iter().map(|i| base + i));
                spans.push((axis, first..indices.len()));
            }
        }

        self.gizmo = (vertices, indices);
        self.gizmo_spans = spans;
    }

    /// The handle under a pixel, if any.
    ///
    /// Tested before the scene, matching the draw order: the gizmo is drawn
    /// over everything, so it is grabbed over everything. The alternative —
    /// depth-testing the hit — means the handle you can see is sometimes not
    /// the handle you can click.
    fn gizmo_hit(&self, x: f32, y: f32, width: u32, height: u32) -> Option<Axis> {
        let ray = mua_math::ray_through_pixel(
            &self.camera.matrix(width, height),
            x,
            y,
            mua_math::Viewport::new(width, height),
        )?;
        let (vertices, indices) = &self.gizmo;

        let mut best: Option<(Axis, f32)> = None;
        for (axis, span) in &self.gizmo_spans {
            for triangle in indices[span.clone()].chunks_exact(3) {
                let [a, b, c] =
                    [triangle[0], triangle[1], triangle[2]].map(|i| vertices[i as usize].position);
                let Some(t) = mua_math::intersect_triangle(ray, a, b, c) else { continue };
                if best.is_none_or(|(_, nearest)| t < nearest) {
                    best = Some((*axis, t));
                }
            }
        }
        best.map(|(axis, _)| axis)
    }

    /// Starts a drag on `axis`, if the pointer gives a parameter to start from.
    fn begin_drag(&mut self, axis: Axis, x: f32, y: f32, width: u32, height: u32) {
        let Some(id) = self.current() else { return };
        let Some(origin) = self.gizmo_origin() else { return };
        let Some(grip) = self.axis_parameter(axis, origin, x, y, width, height) else { return };
        let Some(from) = self.scene.node(id).map(|n| n.local.translation) else { return };

        // Recorded once, here. Recording per frame would make a two-second
        // drag a stack of sixty undos — the coalescing window is 400 ms and a
        // drag is as long as a hand takes.
        self.drag = Some(Drag { axis, node: id, grip, from, recorded: false });
    }

    /// Where the pointer is along an axis through `origin`.
    fn axis_parameter(
        &self,
        axis: Axis,
        origin: Vec3,
        x: f32,
        y: f32,
        width: u32,
        height: u32,
    ) -> Option<f32> {
        let ray = mua_math::ray_through_pixel(
            &self.camera.matrix(width, height),
            x,
            y,
            mua_math::Viewport::new(width, height),
        )?;
        mua_math::closest_point_on_line(ray, origin, axis.direction())
    }

    /// Moves the dragged node so the grip point follows the pointer.
    fn update_drag(&mut self, x: f32, y: f32, width: u32, height: u32) {
        let Some(drag) = self.drag else { return };
        // The axis runs through where the gizmo *started*, not where it is
        // now. Re-deriving it from the moved node each frame makes the handle
        // chase the pointer and accelerate away from it.
        let Some(start_world) = self.world_of(drag.node, drag.from) else { return };
        let Some(now) = self.axis_parameter(drag.axis, start_world, x, y, width, height) else {
            return;
        };

        let delta = drag.axis.direction() * (now - drag.grip);
        if delta.length_squared() < 1.0e-12 {
            return;
        }
        if !drag.recorded {
            // Once per drag, on the first movement. Recording per frame would
            // make a two-second drag a stack of sixty undos: the coalescing
            // window is 400 ms and a drag is as long as a hand takes.
            self.record(EditKind::Transform);
            if let Some(drag) = self.drag.as_mut() {
                drag.recorded = true;
            }
        }
        // The handle is world-aligned and the translation is the parent's, so
        // the delta is converted rather than added. A rotated or scaled parent
        // would otherwise send the node sideways.
        let Some(local_delta) = self.world_delta_to_local(drag.node, delta) else { return };
        if let Some(node) = self.scene.node_mut(drag.node) {
            node.local.translation = drag.from + local_delta;
        }
        self.dirty = true;
    }

    /// The world position a node would have with `local` as its translation.
    fn world_of(&self, id: NodeId, local: Vec3) -> Option<Vec3> {
        let node = self.scene.node(id)?;
        let parent = match node.parent() {
            Some(parent) => self.scene.world_matrix(parent)?,
            None => Mat4::IDENTITY,
        };
        Some(parent.transform_point3(local))
    }

    /// Converts a world-space movement into the node's parent's space.
    fn world_delta_to_local(&self, id: NodeId, delta: Vec3) -> Option<Vec3> {
        let node = self.scene.node(id)?;
        let Some(parent) = node.parent() else { return Some(delta) };
        let inverse = self.scene.world_matrix(parent)?.inverse()?;
        // A delta is a vector, not a point: transforming it as a point would
        // add the parent's translation to every drag.
        Some(inverse.transform_vector3(delta))
    }

    /// Rebuilds one frame of 3D geometry from the lowered scene.
    ///
    /// Every item's vertices are transformed on the CPU into one buffer, so
    /// the whole scene is one draw call. That is the opposite of what a game
    /// should do — and exactly right for an editor, where the scene is small,
    /// the camera moves constantly, and the simplest thing that cannot be
    /// wrong is worth more than the draw calls it saves.
    fn build_geometry(&mut self) {
        let _scope = profile::scope("editor.geometry");
        // Taken out of `self` for the duration, so the loop can read the rest
        // of the editor while filling it. Put back at the end, which is what
        // keeps the allocation across frames.
        let (mut vertices, mut indices) = std::mem::take(&mut self.geometry);
        let mut spans = std::mem::take(&mut self.spans);
        vertices.clear();
        indices.clear();
        spans.clear();

        let selected = self.current();
        for item in self.ir.items() {
            let model = item.mesh;
            let source = self.loaded.get(model);
            let fallback;
            // A node whose model never loaded draws the magenta box, so an
            // unresolved reference is visible rather than silently absent.
            let (source_vertices, source_indices) = if let Some(model) = source {
                (&model.vertices, &model.indices)
            } else {
                fallback = models::placeholder();
                (&fallback.0, &fallback.1)
            };

            let highlight = selected == Some(item.node);
            let base = vertices.len() as u32;
            let n = &item.normal_matrix;
            for vertex in source_vertices {
                let normal = Vec3::new(
                    n[0][0] * vertex.normal.x
                        + n[1][0] * vertex.normal.y
                        + n[2][0] * vertex.normal.z,
                    n[0][1] * vertex.normal.x
                        + n[1][1] * vertex.normal.y
                        + n[2][1] * vertex.normal.z,
                    n[0][2] * vertex.normal.x
                        + n[1][2] * vertex.normal.y
                        + n[2][2] * vertex.normal.z,
                );
                let color = if highlight {
                    // Tinted rather than replaced, so a selected model is still
                    // recognisably itself.
                    [
                        vertex.color[0].saturating_add(70),
                        vertex.color[1].saturating_add(40),
                        vertex.color[2] / 2,
                        vertex.color[3],
                    ]
                } else {
                    vertex.color
                };
                vertices.push(mua_rhi::Vertex {
                    position: item.transform.transform_point3(vertex.position),
                    normal: if normal.length_squared() > 1.0e-12 {
                        normal.normalize()
                    } else {
                        Vec3::Y
                    },
                    uv: vertex.uv,
                    color,
                });
            }
            let first = indices.len();
            indices.extend(source_indices.iter().map(|i| base + i));
            spans.push((item.node, first..indices.len()));
        }
        profile::counter("editor.vertices").set(vertices.len() as u64);
        self.geometry = (vertices, indices);
        self.spans = spans;
    }

    /// Depth of a node, for the outliner's indentation.
    fn depth(&self, id: NodeId) -> usize {
        let mut depth = 0;
        let mut current = self.scene.node(id).and_then(mua_scene::Node::parent);
        while let Some(parent) = current {
            depth += 1;
            if depth > self.scene.len() {
                break;
            }
            current = self.scene.node(parent).and_then(mua_scene::Node::parent);
        }
        depth
    }

    /// The bottom half of the inspector: what each model reference resolved to,
    /// and the key map.
    fn models_and_keys(&mut self) {
        self.gui.separator();
        self.gui.caption("MODELS");
        if self.loaded.is_empty() {
            self.gui.label("none referenced");
        } else {
            for model in &self.loaded {
                match &model.problem {
                    Some(why) => {
                        // The reason goes on its own line: a right-aligned
                        // value long enough to reach the label draws over it,
                        // and then the panel says "MISSING" with no idea what.
                        self.gui.stat(&model.name, "MISSING");
                        self.gui.label(why);
                    }
                    None => {
                        self.gui.stat(&model.name, &format!("{} tris", model.triangle_count()));
                    }
                }
            }
        }

        self.gui.separator();
        self.gui.caption("KEYS");
        self.gui.label("tab   select next");
        self.gui.label("wasd  move  qe  up/down");
        self.gui.label("rf    rotate   v  visible");
        self.gui.label("n     add child  bksp remove");
        self.gui.label("ctrl+s save   ctrl+o reload");
        self.gui.label("ctrl+z undo   ctrl+y redo");
        self.gui.label("arrows orbit  wheel zoom");
        self.gui.label("space  frame selection");
        self.gui.label("click  select  drag rgb");
        self.gui.end_panel();
    }

    /// Builds one frame of UI from the pointer `update` snapshotted.
    ///
    /// Takes no input argument on purpose. It used to, and `render` passed a
    /// zeroed one: every widget hit-tested against a mouse at the origin with
    /// the button up, so the outliner's rows were decoration. One source of
    /// pointer state makes that mistake unavailable rather than merely fixed.
    fn build_ui(&mut self, width: u32, height: u32) {
        let _scope = profile::scope("editor.ui");
        self.gui.begin_frame(width, height, self.pointer);

        // --- Outliner
        self.gui.panel("OUTLINER", 8.0, 8.0, OUTLINER_WIDTH);
        let order: Vec<NodeId> = self.scene.iter_depth_first().collect();
        for id in &order {
            let Some(node) = self.scene.node(*id) else { continue };
            let indent = "  ".repeat(self.depth(*id));
            let mark = if Some(*id) == self.selected { ">" } else { " " };
            let eye = if node.visible { "" } else { " (hidden)" };
            let label = format!("{mark}{indent}{}{eye}", node.name);
            // A button per row: immediate mode means the row *is* the widget,
            // and the click comes back on the same call that drew it.
            if self.gui.button(&label) {
                self.selected = Some(*id);
            }
        }
        if self.gui.button("+ add child") {
            self.add_child();
        }
        self.gui.end_panel();

        // --- Inspector
        let inspector_x = width as f32 - INSPECTOR_WIDTH - 8.0;
        self.gui.panel("INSPECTOR", inspector_x, 8.0, INSPECTOR_WIDTH);
        match self.current().and_then(|id| self.scene.node(id).map(|n| (id, n))) {
            Some((id, node)) => {
                self.gui.stat("name", &node.name);
                self.gui.stat("visible", if node.visible { "yes" } else { "no" });
                let t = node.local.translation;
                self.gui.stat("position", &format!("{:.2} {:.2} {:.2}", t.x, t.y, t.z));
                let s = node.local.scale;
                self.gui.stat("scale", &format!("{:.2} {:.2} {:.2}", s.x, s.y, s.z));
                self.gui.stat("children", &node.children().len().to_string());
                self.gui.stat(
                    "parent",
                    &node.parent().map_or_else(
                        || "-".to_owned(),
                        |p| self.scene.node(p).map_or_else(|| "?".to_owned(), |n| n.name.clone()),
                    ),
                );
                // Which file this node draws. A scene where two nodes look
                // identical and one is wrong is answered here and nowhere else.
                match node.meshes.first().and_then(|m| self.loaded.get(*m)) {
                    Some(model) => self.gui.stat("model", &model.path),
                    None if node.meshes.is_empty() => self.gui.stat("model", "-"),
                    None => self.gui.stat("model", "UNRESOLVED"),
                }
                let world = self.scene.world_matrix(id).map(|m| m.transform_point3(Vec3::ZERO));
                if let Some(world) = world {
                    self.gui
                        .stat("world", &format!("{:.2} {:.2} {:.2}", world.x, world.y, world.z));
                }
            }
            None => self.gui.label("nothing selected"),
        }
        self.models_and_keys();

        // --- Status
        self.gui.panel("SCENE", 8.0, height as f32 - 86.0, OUTLINER_WIDTH);
        self.gui.stat("nodes", &self.scene.len().to_string());
        self.gui.stat("drawn", &self.ir.len().to_string());
        if let Some(drag) = self.drag {
            self.gui.stat("dragging", &format!("{:?}", drag.axis));
        }
        self.gui.stat(
            "undo",
            &format!(
                "{} {}",
                self.history.depth(),
                match (self.history.can_undo(), self.history.can_redo()) {
                    (true, true) => "(z/y)",
                    (true, false) => "(z)",
                    (false, true) => "(y)",
                    (false, false) => "",
                }
            ),
        );
        let status = match &self.status {
            Status::Idle => {
                if self.dirty {
                    "unsaved changes".to_owned()
                } else {
                    "no changes".to_owned()
                }
            }
            Status::Saved(path) => format!("saved {path}"),
            Status::Loaded(what) => format!("loaded {what}"),
            Status::Failed(why) => format!("ERROR {why}"),
        };
        self.gui.label(&status);
        self.gui.end_panel();
    }
}

impl Game for Editor {
    fn update(&mut self, ctx: &mut Context<'_>) {
        let _scope = profile::scope("editor.update");
        if ctx.input.pressed(Key::Escape) {
            ctx.quit();
        }

        let held_control = ctx.input.held(Key::Control);
        if held_control && ctx.input.pressed(Key::S) {
            self.save();
        } else if held_control && ctx.input.pressed(Key::O) {
            self.load();
        } else if held_control && ctx.input.pressed(Key::Z) {
            self.undo();
        } else if held_control && ctx.input.pressed(Key::Y) {
            self.redo();
        } else {
            if ctx.input.pressed(Key::Tab) {
                self.select_next();
            }
            if ctx.input.pressed(Key::N) {
                self.add_child();
            }
            // Backspace rather than Delete: the platform layer does not
            // distinguish Delete yet, and an editor key that silently does
            // nothing is worse than one that is documented.
            if ctx.input.pressed(Key::Backspace) {
                self.delete();
            }
            if ctx.input.pressed(Key::V) {
                self.toggle_visible();
            }
            let dx = ctx.input.axis(Key::A, Key::D);
            let dz = ctx.input.axis(Key::W, Key::S);
            let dy = ctx.input.axis(Key::Q, Key::E);
            if dx != 0.0 || dy != 0.0 || dz != 0.0 {
                // Scaled by `dt` so a held key moves at a rate rather than per
                // frame — which would make the editor behave differently on a
                // 144 Hz display.
                let speed = NUDGE * 8.0 * ctx.dt;
                self.nudge(Vec3::new(dx * speed, dy * speed, dz * speed));
            }
            let spin = ctx.input.axis(Key::R, Key::F);
            if spin != 0.0 {
                self.spin(spin * 2.0 * ctx.dt);
            }
            if ctx.input.pressed(Key::Space) {
                self.frame_selection();
            }
        }

        // Camera: arrow keys orbit, the wheel zooms, and dragging with the
        // right button orbits too. Right rather than left, so a drag in the
        // viewport does not fight the outliner's clicks.
        let orbit_x = ctx.input.axis(Key::Left, Key::Right);
        let orbit_y = ctx.input.axis(Key::Down, Key::Up);
        if orbit_x != 0.0 || orbit_y != 0.0 {
            self.camera.orbit(orbit_x * 1.6 * ctx.dt, orbit_y * 1.2 * ctx.dt);
        }
        if ctx.input.button_held(Button::Right) {
            let delta = ctx.input.mouse_delta();
            self.camera.orbit(delta.x * 0.006, -delta.y * 0.006);
        }
        let wheel = ctx.input.wheel();
        if wheel != 0.0 {
            self.camera.zoom(wheel);
        }

        // The pointer, for the UI built during the draw.
        let mouse = ctx.input.mouse();
        self.pointer = mua_gui::Input {
            mouse_x: mouse.x,
            mouse_y: mouse.y,
            mouse_down: ctx.input.button_held(Button::Left),
            wheel: ctx.input.wheel(),
        };

        // Clicking in the viewport selects what is under the pointer — unless
        // the UI wants the click, in which case it belongs to the panel and
        // acting on it here would both press the button and pick through it.
        //
        // Against the geometry the last frame drew, which is a frame stale and
        // correct: a person clicks what they can see, and what they can see is
        // the last frame.
        if ctx.input.button_pressed(Button::Left) && !self.gui.wants_pointer() {
            // The handle first, in the same order it is drawn: a handle over a
            // box must grab, not select the box behind it.
            if let Some(axis) = self.gizmo_hit(mouse.x, mouse.y, ctx.size.0, ctx.size.1) {
                self.begin_drag(axis, mouse.x, mouse.y, ctx.size.0, ctx.size.1);
            } else {
                self.pick_at(mouse.x, mouse.y, ctx.size.0, ctx.size.1);
            }
        }
        if self.drag.is_some() {
            if ctx.input.button_held(Button::Left) {
                self.update_drag(mouse.x, mouse.y, ctx.size.0, ctx.size.1);
            } else {
                // Ended on the button coming up, wherever the pointer is. A
                // drag that only ends inside the viewport would stick on when
                // the pointer leaves the window mid-drag.
                self.drag = None;
            }
        }

        // Lowering every frame, which the measurement says is free.
        self.ir.lower(&self.scene);
    }

    fn render(&mut self, ctx: &mut RenderContext<'_>) {
        let _scope = profile::scope("editor.render");
        let (width, height) = ctx.size;

        self.build_ui(width, height);
        let commands = self.gui.end_frame();

        let mut batch = SpriteBatch::with_capacity(1024);
        ui::draw(&mut batch, &self.metrics, &commands);

        // The viewport. Drawn before the HUD is appended, into the window the
        // application loop already cleared — which is why that loop clears
        // first and puts its own overlay on last.
        self.build_geometry();
        let (vertices, indices) = &self.geometry;
        if !indices.is_empty() {
            let view_projection = self.camera.matrix(width, height);
            if let Err(e) = ctx.device.draw_to_window(
                width,
                height,
                None,
                &DrawCall {
                    vertices,
                    indices,
                    viewport: Viewport::full(width, height),
                    cull: CullMode::Back,
                },
                &view_projection,
            ) {
                self.status = Status::Failed(e.to_string());
            }
            profile::counter("editor.triangles").set((indices.len() / 3) as u64);
        }

        // The gizmo last and on top. Depth-testing it would bury the handle
        // inside the object it moves, which is the one place a handle is
        // always needed.
        self.build_gizmo();
        let (gizmo_vertices, gizmo_indices) = &self.gizmo;
        if !gizmo_indices.is_empty() {
            let view_projection = self.camera.matrix(width, height);
            if let Err(e) = ctx.device.draw_overlay(
                width,
                height,
                &DrawCall {
                    vertices: gizmo_vertices,
                    indices: gizmo_indices,
                    viewport: Viewport::full(width, height),
                    cull: CullMode::Back,
                },
                &view_projection,
            ) {
                self.status = Status::Failed(e.to_string());
            }
        }

        ctx.batch.append(&batch);
    }
}

fn main() -> ExitCode {
    let path = std::env::args().nth(1).map_or_else(|| PathBuf::from("scene.json"), PathBuf::from);

    profile::set_enabled(true);
    let frames: Option<u64> = std::env::var("MUA_EDITOR_FRAMES").ok().and_then(|v| v.parse().ok());

    let app = match App::new(AppConfig {
        title: "MUA Engine — editor",
        width: 1440,
        height: 810,
        max_frames: frames,
        sample_rate: None,
        ..AppConfig::default()
    }) {
        Ok(app) => app,
        Err(AppError::NoDisplay) => {
            eprintln!("the editor needs a display. Set DISPLAY, or run the tests instead.");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("could not start: {e}");
            return ExitCode::FAILURE;
        }
    };

    println!("MUA Engine — editor");
    println!("  file      {}", path.display());
    let editor = Editor::new(path);
    println!("  scene     {} nodes", editor.scene.len());
    // A file that would not load says so here as well as in the HUD. The
    // status bar is no use to someone who ran this from a terminal and is
    // looking at an empty outliner wondering which of the two is lying.
    if let Status::Failed(why) = &editor.status {
        eprintln!("  ERROR     {why}");
    }

    match app.run(editor) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("\n{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor() -> Editor {
        let mut editor = Editor {
            scene: Scene::new(),
            models: Vec::new(),
            selected: None,
            path: PathBuf::from("/tmp/mua-editor-test.json"),
            status: Status::Idle,
            dirty: false,
            gui: mua_gui::Context::new(),
            metrics: BitmapMetrics::new(Font::built_in(), 2.0),
            loaded: Vec::new(),
            vfs: mua_vfs::Vfs::new(),
            history: History::new(),
            camera: Camera::default(),
            geometry: (Vec::new(), Vec::new()),
            spans: Vec::new(),
            gizmo: (Vec::new(), Vec::new()),
            gizmo_spans: Vec::new(),
            drag: None,
            ir: SceneIr::new(),
            pointer: mua_gui::Input::default(),
        };
        editor.new_scene();
        editor
    }

    #[test]
    fn a_new_editor_has_something_in_it() {
        // An empty editor is a blank screen, and a blank screen is
        // indistinguishable from a broken one.
        let editor = editor();
        assert_eq!(editor.scene.len(), 2);
        assert!(editor.selected.is_some());
        assert!(!editor.dirty);
    }

    #[test]
    fn adding_a_child_selects_it_and_marks_the_scene_dirty() {
        let mut editor = editor();
        let before = editor.scene.len();
        editor.add_child();
        assert_eq!(editor.scene.len(), before + 1);
        assert!(editor.dirty, "an edit that does not mark dirty is an edit that gets lost");
        let selected = editor.current().expect("selected");
        assert_eq!(editor.scene.node(selected).expect("alive").name, "node2");
    }

    #[test]
    fn deleting_takes_the_subtree_and_moves_the_selection_somewhere_valid() {
        let mut editor = editor();
        let root = editor.scene.roots()[0];
        editor.selected = Some(root);
        editor.delete();
        assert_eq!(editor.scene.len(), 0);
        // A selection pointing at a removed node would be read on the next
        // frame; `current` must not hand it back.
        assert!(editor.current().is_none());
    }

    #[test]
    fn tab_cycles_through_every_node_and_wraps() {
        let mut editor = editor();
        let order: Vec<NodeId> = editor.scene.iter_depth_first().collect();
        editor.selected = Some(order[0]);
        editor.select_next();
        assert_eq!(editor.current(), Some(order[1]));
        editor.select_next();
        assert_eq!(editor.current(), Some(order[0]), "it wraps");
    }

    #[test]
    fn nudging_moves_the_selected_node_and_its_children() {
        let mut editor = editor();
        let root = editor.scene.roots()[0];
        let child = editor.scene.node(root).expect("alive").children()[0];
        let before = editor.scene.world_matrix(child).expect("alive").transform_point3(Vec3::ZERO);

        editor.selected = Some(root);
        editor.nudge(Vec3::new(1.0, 0.0, 0.0));

        let after = editor.scene.world_matrix(child).expect("alive").transform_point3(Vec3::ZERO);
        assert_eq!(after - before, Vec3::new(1.0, 0.0, 0.0), "the child came with it");
    }

    #[test]
    fn toggling_visibility_hides_the_subtree_from_the_lowered_scene() {
        let mut editor = editor();
        editor.ir.lower(&editor.scene);
        let drawn = editor.ir.len();
        assert!(drawn > 0);

        editor.selected = Some(editor.scene.roots()[0]);
        editor.toggle_visible();
        editor.ir.lower(&editor.scene);
        assert_eq!(editor.ir.len(), 0, "hiding the root hides everything under it");
    }

    #[test]
    fn a_scene_saves_and_loads_back_identically() {
        // The round trip the whole editor rests on.
        let dir = std::env::temp_dir().join("mua-editor-roundtrip");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("scene.json");

        let mut editor = editor();
        editor.path.clone_from(&path);
        editor.add_child();
        editor.nudge(Vec3::new(1.5, 0.0, -2.5));
        editor.save();
        assert!(matches!(editor.status, Status::Saved(_)), "{:?}", editor.status);
        assert!(!editor.dirty, "saving clears the dirty flag");

        let names_before: Vec<String> = editor
            .scene
            .iter_depth_first()
            .filter_map(|id| editor.scene.node(id).map(|n| n.name.clone()))
            .collect();

        let reopened = Editor::new(path);
        let names_after: Vec<String> = reopened
            .scene
            .iter_depth_first()
            .filter_map(|id| reopened.scene.node(id).map(|n| n.name.clone()))
            .collect();
        assert_eq!(names_after, names_before);
        assert!(matches!(reopened.status, Status::Loaded(_)), "{:?}", reopened.status);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_broken_file_reports_its_line_rather_than_opening_blank() {
        // The reason the format carries line numbers at all.
        let dir = std::env::temp_dir().join("mua-editor-broken");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("broken.json");
        std::fs::write(&path, "{\n  \"version\": 1,\n  \"nodes\": oops\n}").expect("write");

        let mut editor = editor();
        editor.path.clone_from(&path);
        editor.load();
        match &editor.status {
            Status::Failed(why) => assert!(why.contains("line 3"), "{why}"),
            other => panic!("expected a failure, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn opening_a_file_that_is_not_there_does_not_wipe_the_scene() {
        let mut editor = editor();
        let before = editor.scene.len();
        editor.path = PathBuf::from("/nonexistent/scene.json");
        editor.load();
        assert!(matches!(editor.status, Status::Failed(_)));
        assert_eq!(editor.scene.len(), before, "a failed open must not clear the work");
    }

    #[test]
    fn the_outliner_indents_by_depth() {
        let mut editor = editor();
        let root = editor.scene.roots()[0];
        let child = editor.scene.node(root).expect("alive").children()[0];
        assert_eq!(editor.depth(root), 0);
        assert_eq!(editor.depth(child), 1);
        editor.selected = Some(child);
        editor.add_child();
        assert_eq!(editor.depth(editor.current().expect("selected")), 2);
    }

    #[test]
    fn building_the_ui_produces_drawable_commands() {
        // The editor is the first consumer of the gui-to-sprite bridge; if the
        // panels produce nothing, the window is blank and nothing says why.
        let mut editor = editor();
        editor.ir.lower(&editor.scene);
        editor.build_ui(1280, 720);
        let commands = editor.gui.end_frame();
        assert!(commands.len() > 20, "only {} commands", commands.len());

        let mut batch = SpriteBatch::new();
        let quads = ui::draw(&mut batch, &editor.metrics, &commands);
        assert!(quads > 50, "only {quads} quads");
    }
    impl Editor {
        /// The selected node's local translation, for tests.
        fn current_translation(&self) -> Vec3 {
            self.current()
                .and_then(|id| self.scene.node(id))
                .map_or(Vec3::ZERO, |n| n.local.translation)
        }
    }

    #[test]
    fn an_edit_is_undoable_and_redoable() {
        let mut editor = editor();
        let root = editor.scene.roots()[0];
        editor.selected = Some(root);
        let before = editor.scene.node(root).expect("alive").local.translation;

        editor.nudge(Vec3::new(2.0, 0.0, 0.0));
        let moved = editor.current_translation();
        assert_ne!(moved, before);

        editor.undo();
        assert_eq!(editor.current_translation(), before, "undo put it back");
        editor.redo();
        assert_eq!(editor.current_translation(), moved, "redo moved it again");
    }

    #[test]
    fn undo_survives_the_node_handles_changing() {
        // Restoring rebuilds the scene, so every NodeId is new. A selection
        // kept as a handle would point at nothing; kept as a row, it points at
        // the same thing a person is looking at.
        let mut editor = editor();
        let order: Vec<NodeId> = editor.scene.iter_depth_first().collect();
        editor.selected = Some(order[1]);
        let name = editor.scene.node(order[1]).expect("alive").name.clone();

        editor.nudge(Vec3::new(1.0, 0.0, 0.0));
        editor.undo();

        let selected = editor.current().expect("still something selected");
        assert_eq!(editor.scene.node(selected).expect("alive").name, name);
    }

    #[test]
    fn undoing_a_deletion_brings_the_subtree_back() {
        let mut editor = editor();
        let before = editor.scene.len();
        editor.selected = Some(editor.scene.roots()[0]);
        editor.delete();
        assert_eq!(editor.scene.len(), 0);

        editor.undo();
        assert_eq!(editor.scene.len(), before, "the whole subtree came back");
    }

    #[test]
    fn a_drag_is_one_undo_not_sixty() {
        let mut editor = editor();
        editor.selected = Some(editor.scene.roots()[0]);
        for _ in 0..60 {
            editor.nudge(Vec3::new(0.01, 0.0, 0.0));
        }
        assert_eq!(editor.history.depth(), 1, "a held key is one edit");
    }

    #[test]
    fn opening_a_file_clears_the_history() {
        // Otherwise an undo pastes the previous scene's state into this one.
        let dir = std::env::temp_dir().join("mua-editor-history");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("scene.json");

        let mut editor = editor();
        editor.path.clone_from(&path);
        editor.add_child();
        editor.save();
        assert!(editor.history.can_undo());

        editor.load();
        assert!(!editor.history.can_undo(), "a different file is a different history");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_model_reference_resolves_to_geometry() {
        let dir = std::env::temp_dir().join("mua-editor-models");
        std::fs::create_dir_all(dir.join("models")).expect("temp dir");
        std::fs::write(dir.join("models/t.obj"), b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n")
            .expect("write");
        std::fs::write(
            dir.join("room.json"),
            br#"{ "version": 1,
                 "models": [ { "name": "t", "path": "models/t.obj" } ],
                 "nodes": [ { "name": "a", "model": "t" } ] }"#,
        )
        .expect("write");

        let editor = Editor::new(dir.join("room.json"));
        assert_eq!(editor.loaded.len(), 1);
        assert!(!editor.loaded[0].is_placeholder(), "{:?}", editor.loaded[0].problem);
        assert_eq!(editor.loaded[0].triangle_count(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_model_loads_the_scene_anyway_and_says_so() {
        // One broken asset must not stop a scene opening — that is the moment
        // the editor is most needed.
        let dir = std::env::temp_dir().join("mua-editor-missing");
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("room.json"),
            br#"{ "version": 1,
                 "models": [ { "name": "gone", "path": "models/gone.glb" } ],
                 "nodes": [ { "name": "a", "model": "gone" } ] }"#,
        )
        .expect("write");

        let editor = Editor::new(dir.join("room.json"));
        assert_eq!(editor.scene.len(), 1, "the scene still opened");
        assert!(editor.loaded[0].is_placeholder());
        match &editor.status {
            Status::Loaded(what) => assert!(what.contains("missing"), "{what}"),
            other => panic!("{other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn geometry_is_built_from_the_lowered_scene() {
        let mut editor = editor();
        editor.ir.lower(&editor.scene);
        editor.build_geometry();
        let (vertices, indices) = &editor.geometry;
        assert!(!indices.is_empty(), "the scene draws something");
        assert!(indices.iter().all(|i| (*i as usize) < vertices.len()));

        // A node with no loaded model still draws the placeholder, so a scene
        // of unresolved references is visible rather than empty.
        assert_eq!(indices.len() % 3, 0);
    }

    #[test]
    fn hiding_a_node_removes_its_geometry() {
        let mut editor = editor();
        editor.ir.lower(&editor.scene);
        editor.build_geometry();
        let before = editor.geometry.1.len();
        assert!(before > 0);

        editor.selected = Some(editor.scene.roots()[0]);
        editor.toggle_visible();
        editor.ir.lower(&editor.scene);
        editor.build_geometry();
        assert_eq!(editor.geometry.1.len(), 0);
    }

    #[test]
    fn building_geometry_keeps_its_allocation() {
        // It runs every frame; a reallocation per frame is a stutter per frame.
        let mut editor = editor();
        editor.ir.lower(&editor.scene);
        editor.build_geometry();
        let pointer = editor.geometry.0.as_ptr();
        for _ in 0..100 {
            editor.build_geometry();
        }
        assert_eq!(editor.geometry.0.as_ptr(), pointer);
    }

    #[test]
    fn the_camera_cannot_flip_over_the_pole() {
        // At exactly straight up the view matrix's up vector is parallel to
        // its forward and the camera flips — a bug every orbit camera has once.
        let mut camera = Camera::default();
        for _ in 0..100 {
            camera.orbit(0.0, 1.0);
        }
        assert!(camera.pitch < std::f32::consts::FRAC_PI_2);
        let m = camera.matrix(800, 600).to_cols_array();
        assert!(m.iter().all(|v| v.is_finite()), "the view matrix went to NaN");

        for _ in 0..200 {
            camera.orbit(0.0, -1.0);
        }
        assert!(camera.pitch > -std::f32::consts::FRAC_PI_2);
        assert!(camera.matrix(800, 600).to_cols_array().iter().all(|v| v.is_finite()));
    }

    #[test]
    fn zooming_never_reaches_the_target() {
        // Distance zero puts the eye on the target, and look_at of a zero
        // vector is undefined.
        let mut camera = Camera::default();
        for _ in 0..500 {
            camera.zoom(1.0);
        }
        assert!(camera.distance >= 0.5, "{}", camera.distance);
        assert!(camera.eye().length().is_finite());
    }

    #[test]
    fn framing_the_selection_points_the_camera_at_it() {
        let mut editor = editor();
        let root = editor.scene.roots()[0];
        let child = editor.scene.node(root).expect("alive").children()[0];
        editor.selected = Some(child);
        editor.frame_selection();
        let expected =
            editor.scene.world_matrix(child).expect("alive").transform_point3(Vec3::ZERO);
        assert_eq!(editor.camera.target, expected);
    }
    /// Drives one `build_ui` with the pointer in a given state.
    fn ui_frame(editor: &mut Editor, x: f32, y: f32, down: bool) {
        editor.ir.lower(&editor.scene);
        editor.pointer = mua_gui::Input { mouse_x: x, mouse_y: y, mouse_down: down, wheel: 0.0 };
        editor.build_ui(1280, 720);
        editor.gui.end_frame();
    }

    /// Where the UI drew a piece of text, so a test clicks what it can see
    /// rather than a hard-coded row height that the theme owns.
    fn text_at(editor: &mut Editor, needle: &str) -> (f32, f32) {
        editor.ir.lower(&editor.scene);
        editor.pointer = mua_gui::Input::default();
        editor.build_ui(1280, 720);
        let found = editor.gui.commands().iter().find_map(|c| match c {
            mua_gui::DrawCommand::Text { x, y, text, .. } if text.contains(needle) => {
                Some((*x, *y))
            }
            _ => None,
        });
        editor.gui.end_frame();
        found.unwrap_or_else(|| panic!("the UI never drew {needle:?}"))
    }

    #[test]
    fn clicking_an_outliner_row_selects_that_node() {
        // The UI was built with a zeroed pointer, so no row could ever be
        // clicked and the outliner was decoration.
        let mut editor = editor();
        let order: Vec<NodeId> = editor.scene.iter_depth_first().collect();
        editor.selected = Some(order[0]);
        let child = editor.scene.node(order[1]).expect("alive").name.clone();
        let (x, y) = text_at(&mut editor, &child);

        // A click is a press and a release in that order, which is what makes
        // a drag off a row not a click.
        ui_frame(&mut editor, x + 4.0, y, true);
        ui_frame(&mut editor, x + 4.0, y, false);

        assert_eq!(editor.selected, Some(order[1]), "the row under the pointer");
    }

    #[test]
    fn the_ui_captures_the_pointer_over_a_panel() {
        // What keeps a click on the outliner from also picking in the viewport
        // behind it.
        let mut editor = editor();
        ui_frame(&mut editor, 60.0, 60.0, false);
        assert!(editor.gui.wants_pointer(), "over the outliner");

        ui_frame(&mut editor, 640.0, 400.0, false);
        assert!(!editor.gui.wants_pointer(), "out in the viewport");
    }
    /// A scene of two boxes side by side, with geometry built and ready to
    /// pick against.
    fn two_boxes() -> Editor {
        let mut editor = editor();
        editor.scene = Scene::new();
        let left =
            editor.scene.add_root("left", Transform::from_translation(Vec3::new(-2.0, 0.0, 0.0)));
        let right =
            editor.scene.add_root("right", Transform::from_translation(Vec3::new(2.0, 0.0, 0.0)));
        for id in [left, right] {
            if let Some(node) = editor.scene.node_mut(id) {
                node.meshes = vec![0];
            }
        }
        editor.loaded = vec![models::unit_box("box")];
        editor.camera = Camera::default();
        editor.ir.lower(&editor.scene);
        editor.build_geometry();
        editor
    }

    /// The pixel a world point lands on, under the test camera.
    fn pixel_of(editor: &Editor, point: Vec3, width: u32, height: u32) -> (f32, f32) {
        let clip = editor.camera.matrix(width, height).mul_vec4(point.extend(1.0));
        let ndc = Vec3::new(clip.x / clip.w, clip.y / clip.w, clip.z / clip.w);
        (
            (ndc.x * 0.5 + 0.5) * width as f32 - 0.5,
            (1.0 - (ndc.y * 0.5 + 0.5)) * height as f32 - 0.5,
        )
    }

    #[test]
    fn clicking_a_box_picks_that_box() {
        let mut editor = two_boxes();
        let order: Vec<NodeId> = editor.scene.iter_depth_first().collect();

        for (index, centre) in
            [Vec3::new(-2.0, 0.0, 0.0), Vec3::new(2.0, 0.0, 0.0)].iter().enumerate()
        {
            let (x, y) = pixel_of(&editor, *centre, 800, 600);
            editor.pick_at(x, y, 800, 600);
            assert_eq!(editor.selected, Some(order[index]), "clicking {centre:?}");
        }
    }

    #[test]
    fn clicking_empty_space_clears_the_selection() {
        // Otherwise the inspector keeps describing a node the person stopped
        // thinking about two clicks ago.
        let mut editor = two_boxes();
        editor.selected = Some(editor.scene.roots()[0]);
        editor.pick_at(2.0, 2.0, 800, 600);
        assert_eq!(editor.selected, None);
    }

    #[test]
    fn the_nearer_box_wins_when_two_overlap() {
        // The test the loop exists for: without comparing distances, picking
        // returns whichever node happened to be drawn first.
        let mut editor = editor();
        editor.scene = Scene::new();
        let far =
            editor.scene.add_root("far", Transform::from_translation(Vec3::new(0.0, 0.0, -4.0)));
        let near =
            editor.scene.add_root("near", Transform::from_translation(Vec3::new(0.0, 0.0, 4.0)));
        for id in [far, near] {
            if let Some(node) = editor.scene.node_mut(id) {
                node.meshes = vec![0];
            }
        }
        editor.loaded = vec![models::unit_box("box")];
        // Straight down the Z axis, so the two are exactly behind one another.
        // The default camera is an angled orbit view and they would not
        // overlap at all.
        editor.camera = Camera { yaw: 0.0, pitch: 0.0, distance: 12.0, target: Vec3::ZERO };
        editor.ir.lower(&editor.scene);
        editor.build_geometry();

        // The eye is at +Z looking at the origin, so "near" is in front.
        let (x, y) = pixel_of(&editor, Vec3::ZERO, 800, 600);
        let (picked, _) = editor.pick(x, y, 800, 600).expect("something under the pointer");
        assert_eq!(picked, near, "the near box, not whichever was drawn first");

        // And from the other side, the other one.
        editor.camera.orbit(std::f32::consts::PI, 0.0);
        let (x, y) = pixel_of(&editor, Vec3::ZERO, 800, 600);
        let (picked, _) = editor.pick(x, y, 800, 600).expect("something under the pointer");
        assert_eq!(picked, far);
    }

    #[test]
    fn a_hidden_node_cannot_be_picked() {
        // It is not drawn, so clicking where it would have been must find
        // whatever is actually visible there — nothing.
        let mut editor = two_boxes();
        let left = editor.scene.roots()[0];
        editor.selected = Some(left);
        editor.toggle_visible();
        editor.ir.lower(&editor.scene);
        editor.build_geometry();

        let (x, y) = pixel_of(&editor, Vec3::new(-2.0, 0.0, 0.0), 800, 600);
        assert_eq!(editor.pick(x, y, 800, 600), None);
    }

    #[test]
    fn picking_follows_the_camera() {
        // The pick uses the same matrix the viewport drew with, so orbiting
        // moves what is under a fixed pixel.
        let mut editor = two_boxes();
        let (x, y) = pixel_of(&editor, Vec3::new(-2.0, 0.0, 0.0), 800, 600);
        let before = editor.pick(x, y, 800, 600).map(|(n, _)| n);
        assert!(before.is_some());

        editor.camera.orbit(std::f32::consts::PI, 0.0);
        let after = editor.pick(x, y, 800, 600).map(|(n, _)| n);
        assert_ne!(before, after, "the same pixel now shows the other box");
    }

    #[test]
    fn picking_a_scene_with_no_geometry_is_not_a_panic() {
        let mut editor = editor();
        editor.loaded.clear();
        editor.geometry = (Vec::new(), Vec::new());
        editor.spans.clear();
        assert_eq!(editor.pick(400.0, 300.0, 800, 600), None);
    }
    /// One box at the origin, selected, with the gizmo built.
    fn with_gizmo() -> Editor {
        let mut editor = editor();
        editor.scene = Scene::new();
        let root = editor.scene.add_root("box", Transform::IDENTITY);
        if let Some(node) = editor.scene.node_mut(root) {
            node.meshes = vec![0];
        }
        editor.selected = Some(root);
        editor.loaded = vec![models::unit_box("box")];
        editor.camera = Camera { yaw: 0.9, pitch: 0.5, distance: 10.0, target: Vec3::ZERO };
        editor.ir.lower(&editor.scene);
        editor.build_geometry();
        editor.build_gizmo();
        editor
    }

    /// The pixel a world point lands on, for the gizmo tests' camera.
    fn pixel(editor: &Editor, point: Vec3) -> (f32, f32) {
        pixel_of(editor, point, 800, 600)
    }

    #[test]
    fn the_gizmo_has_a_handle_on_each_axis() {
        let editor = with_gizmo();
        assert_eq!(editor.gizmo_spans.len(), 3);
        let axes: Vec<Axis> = editor.gizmo_spans.iter().map(|(a, _)| *a).collect();
        assert_eq!(axes, Axis::ALL.to_vec());
        assert!(!editor.gizmo.1.is_empty());
    }

    #[test]
    fn nothing_selected_means_no_gizmo() {
        let mut editor = with_gizmo();
        editor.selected = None;
        editor.build_gizmo();
        assert!(editor.gizmo.1.is_empty());
        assert!(editor.gizmo_hit(400.0, 300.0, 800, 600).is_none());
    }

    #[test]
    fn clicking_a_handle_finds_that_axis() {
        let editor = with_gizmo();
        let length = editor.gizmo_scale();
        for axis in Axis::ALL {
            // Partway along the shaft, which is where a person grabs it.
            let point = axis.direction() * (length * 0.6);
            let (x, y) = pixel(&editor, point);
            assert_eq!(editor.gizmo_hit(x, y, 800, 600), Some(axis), "{axis:?} at {point:?}");
        }
    }

    #[test]
    fn the_gizmo_is_grabbed_in_front_of_the_geometry_it_sits_on() {
        // The handle is drawn over everything, so it must be hit over
        // everything — or what you see and what responds are different.
        let mut editor = with_gizmo();
        let length = editor.gizmo_scale();
        let (x, y) = pixel(&editor, Vec3::new(length * 0.6, 0.0, 0.0));

        // The scene would also answer here if the box is big enough to cover
        // the handle, which is the case this exists for.
        if let Some(node) = editor.scene.node_mut(editor.selected.expect("selected")) {
            node.local.scale = Vec3::new(6.0, 6.0, 6.0);
        }
        editor.ir.lower(&editor.scene);
        editor.build_geometry();
        editor.build_gizmo();

        assert!(editor.pick(x, y, 800, 600).is_some(), "the box covers this pixel");
        assert_eq!(editor.gizmo_hit(x, y, 800, 600), Some(Axis::X), "the handle still wins");
    }

    #[test]
    fn dragging_a_handle_moves_the_node_along_that_axis_only() {
        let mut editor = with_gizmo();
        let length = editor.gizmo_scale();
        let grab = Vec3::new(length * 0.6, 0.0, 0.0);
        let (x, y) = pixel(&editor, grab);

        editor.begin_drag(Axis::X, x, y, 800, 600);
        assert!(editor.drag.is_some(), "the drag started");

        // Drag to where the axis passes under a point further along X.
        let (x2, y2) = pixel(&editor, grab + Vec3::new(3.0, 0.0, 0.0));
        editor.update_drag(x2, y2, 800, 600);

        let moved =
            editor.scene.node(editor.selected.expect("selected")).expect("alive").local.translation;
        assert!((moved.x - 3.0).abs() < 0.05, "moved {moved:?}");
        assert!(moved.y.abs() < 1.0e-3 && moved.z.abs() < 1.0e-3, "only X: {moved:?}");
    }

    #[test]
    fn a_drag_keeps_the_grip_under_the_pointer() {
        // Grabbing the end of a handle and moving one unit must move the node
        // one unit — not jump the node's origin to the pointer.
        let mut editor = with_gizmo();
        let length = editor.gizmo_scale();
        let grab = Vec3::new(length * 0.9, 0.0, 0.0);
        let (x, y) = pixel(&editor, grab);
        editor.begin_drag(Axis::X, x, y, 800, 600);

        // Press and release without moving: nothing should shift at all.
        editor.update_drag(x, y, 800, 600);
        let still =
            editor.scene.node(editor.selected.expect("s")).expect("alive").local.translation;
        assert!(still.length() < 1.0e-4, "a click on a handle moved it to {still:?}");
    }

    #[test]
    fn a_whole_drag_is_one_undo() {
        let mut editor = with_gizmo();
        let depth = editor.history.depth();
        let length = editor.gizmo_scale();
        let (x, y) = pixel(&editor, Vec3::new(length * 0.6, 0.0, 0.0));
        editor.begin_drag(Axis::X, x, y, 800, 600);
        for step in 1..40 {
            let (dx, dy) = pixel(&editor, Vec3::new(length * 0.6 + step as f32 * 0.1, 0.0, 0.0));
            editor.update_drag(dx, dy, 800, 600);
        }
        editor.drag = None;
        assert_eq!(editor.history.depth(), depth + 1, "one drag, one undo");

        editor.undo();
        let back =
            editor.scene.node(editor.current().expect("s")).expect("alive").local.translation;
        assert!(back.length() < 1.0e-4, "undo returned to the start: {back:?}");
    }

    #[test]
    fn dragging_a_child_moves_it_in_its_parents_space() {
        // The handle is world-aligned and the translation is the parent's. A
        // rotated parent sends the node sideways if the delta is not converted.
        let mut editor = editor();
        editor.scene = Scene::new();
        let parent = editor.scene.add_root("parent", Transform::IDENTITY);
        if let Some(node) = editor.scene.node_mut(parent) {
            // A quarter turn about Y: the parent's +X is the world's -Z.
            node.local.rotation =
                Quat::from_axis_angle(Vec3::Y, std::f32::consts::FRAC_PI_2).normalize();
        }
        let child = editor.scene.add_child(parent, "child", Transform::IDENTITY).expect("child");
        if let Some(node) = editor.scene.node_mut(child) {
            node.meshes = vec![0];
        }
        editor.selected = Some(child);
        editor.loaded = vec![models::unit_box("box")];
        editor.camera = Camera { yaw: 0.9, pitch: 0.5, distance: 10.0, target: Vec3::ZERO };
        editor.ir.lower(&editor.scene);
        editor.build_geometry();
        editor.build_gizmo();

        let length = editor.gizmo_scale();
        let grab = Vec3::new(length * 0.6, 0.0, 0.0);
        let (x, y) = pixel(&editor, grab);
        editor.begin_drag(Axis::X, x, y, 800, 600);
        let (x2, y2) = pixel(&editor, grab + Vec3::new(2.0, 0.0, 0.0));
        editor.update_drag(x2, y2, 800, 600);

        // It must end up two units along *world* X, whatever that is locally.
        let world = editor.scene.world_matrix(child).expect("alive").transform_point3(Vec3::ZERO);
        assert!((world.x - 2.0).abs() < 0.05, "world {world:?}");
        assert!(world.z.abs() < 0.05, "and nowhere else: {world:?}");
    }

    #[test]
    fn a_handle_seen_end_on_refuses_the_drag_rather_than_flinging_it() {
        // Looking straight down an axis, every point on it is equally close
        // and the parameter is meaningless.
        let mut editor = with_gizmo();
        editor.camera = Camera { yaw: 0.0, pitch: 0.0, distance: 10.0, target: Vec3::ZERO };
        editor.build_gizmo();
        let (x, y) = pixel(&editor, Vec3::ZERO);
        editor.begin_drag(Axis::Z, x, y, 800, 600);
        assert!(editor.drag.is_none(), "no parameter, no drag");

        let before =
            editor.scene.node(editor.selected.expect("s")).expect("alive").local.translation;
        editor.update_drag(x + 50.0, y, 800, 600);
        let after =
            editor.scene.node(editor.selected.expect("s")).expect("alive").local.translation;
        assert_eq!(before, after);
    }

    #[test]
    fn the_gizmo_keeps_its_size_on_screen_as_the_camera_pulls_back() {
        // In world units a handle is a speck on a terrain tile and swallows a
        // doorknob.
        let mut editor = with_gizmo();
        let near = editor.gizmo_scale();
        editor.camera.distance *= 4.0;
        let far = editor.gizmo_scale();
        assert!((far / near - 4.0).abs() < 1.0e-3, "{near} {far}");
    }

    #[test]
    fn clicking_a_handle_without_moving_is_not_an_edit() {
        // An undo stack with a no-op in it is an undo stack nobody trusts.
        let mut editor = with_gizmo();
        let depth = editor.history.depth();
        let length = editor.gizmo_scale();
        let (x, y) = pixel(&editor, Vec3::new(length * 0.6, 0.0, 0.0));

        editor.begin_drag(Axis::X, x, y, 800, 600);
        editor.update_drag(x, y, 800, 600);
        editor.drag = None;

        assert_eq!(editor.history.depth(), depth, "nothing moved, nothing recorded");
        assert!(!editor.dirty, "and the file is not dirty");
    }
}
