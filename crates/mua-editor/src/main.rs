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

mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use mua_app::{App, AppConfig, AppError, Context, Game, RenderContext};
use mua_math::{Quat, Vec3};
use mua_platform::{Button, Key};
use mua_profile as profile;
use mua_scene::format::{self, ModelRef};
use mua_scene::{NodeId, Scene, SceneIr, Transform};
use mua_sprite::{Font, SpriteBatch};

use ui::BitmapMetrics;

/// Width of the outliner, in pixels.
const OUTLINER_WIDTH: f32 = 300.0;
/// Width of the inspector.
const INSPECTOR_WIDTH: f32 = 300.0;
/// How far a nudge moves a node.
const NUDGE: f32 = 0.25;

/// What the editor is doing with the file.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Status {
    Idle,
    Saved(String),
    Loaded(String),
    Failed(String),
}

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
                self.status =
                    Status::Loaded(format!("{} — {} nodes", self.path.display(), self.scene.len()));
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

    fn nudge(&mut self, delta: Vec3) {
        let Some(id) = self.current() else { return };
        if let Some(node) = self.scene.node_mut(id) {
            node.local.translation += delta;
            self.dirty = true;
        }
    }

    fn spin(&mut self, radians: f32) {
        let Some(id) = self.current() else { return };
        if let Some(node) = self.scene.node_mut(id) {
            let turn = Quat::from_axis_angle(Vec3::Y, radians);
            node.local.rotation = turn.mul_quat(node.local.rotation).normalize();
            self.dirty = true;
        }
    }

    fn add_child(&mut self) {
        let name = format!("node{}", self.scene.len());
        let new = match self.current() {
            Some(parent) => self.scene.add_child(parent, &name, Transform::IDENTITY),
            None => Some(self.scene.add_root(&name, Transform::IDENTITY)),
        };
        if let Some(new) = new {
            if let Some(node) = self.scene.node_mut(new) {
                node.meshes = vec![0];
            }
            self.selected = Some(new);
            self.dirty = true;
        }
    }

    fn delete(&mut self) {
        let Some(id) = self.current() else { return };
        let removed = self.scene.remove(id);
        if removed > 0 {
            self.dirty = true;
            self.selected = self.scene.roots().first().copied();
            self.status = Status::Idle;
        }
    }

    fn toggle_visible(&mut self) {
        let Some(id) = self.current() else { return };
        if let Some(node) = self.scene.node_mut(id) {
            node.visible = !node.visible;
            self.dirty = true;
        }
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

    fn build_ui(&mut self, width: u32, height: u32, input: mua_gui::Input) {
        let _scope = profile::scope("editor.ui");
        self.gui.begin_frame(width, height, input);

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
                let world = self.scene.world_matrix(id).map(|m| m.transform_point3(Vec3::ZERO));
                if let Some(world) = world {
                    self.gui
                        .stat("world", &format!("{:.2} {:.2} {:.2}", world.x, world.y, world.z));
                }
            }
            None => self.gui.label("nothing selected"),
        }
        self.gui.separator();
        self.gui.caption("KEYS");
        self.gui.label("tab   select next");
        self.gui.label("wasd  move  qe  up/down");
        self.gui.label("rf    rotate   v  visible");
        self.gui.label("n     add child  bksp remove");
        self.gui.label("ctrl+s save   ctrl+o reload");
        self.gui.end_panel();

        // --- Status
        self.gui.panel("SCENE", 8.0, height as f32 - 86.0, OUTLINER_WIDTH);
        self.gui.stat("nodes", &self.scene.len().to_string());
        self.gui.stat("drawn", &self.ir.len().to_string());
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
        }

        // The pointer, for the UI built during the draw.
        let mouse = ctx.input.mouse();
        self.pointer = mua_gui::Input {
            mouse_x: mouse.x,
            mouse_y: mouse.y,
            mouse_down: ctx.input.button_held(Button::Left),
            wheel: ctx.input.wheel(),
        };

        // Lowering every frame, which the measurement says is free.
        self.ir.lower(&self.scene);
    }

    fn render(&mut self, ctx: &mut RenderContext<'_>) {
        let _scope = profile::scope("editor.render");
        let (width, height) = ctx.size;

        let input = mua_gui::Input { mouse_x: 0.0, mouse_y: 0.0, mouse_down: false, wheel: 0.0 };
        self.build_ui(width, height, input);
        let commands = self.gui.end_frame();

        let mut batch = SpriteBatch::with_capacity(1024);
        ui::draw(&mut batch, &self.metrics, &commands);

        // The viewport: the scene's lowered items as boxes on a plan view, so
        // the editor shows the hierarchy's effect without needing the 3D
        // pipeline wired through the UI pass. A perspective viewport is the
        // next piece and changes nothing above it.
        let centre_x = width as f32 / 2.0;
        let centre_y = height as f32 / 2.0;
        let pixels_per_unit = 48.0;
        for item in self.ir.items() {
            let p = item.transform.transform_point3(Vec3::ZERO);
            let selected = self.current() == Some(item.node);
            let size = if selected { 22.0 } else { 16.0 };
            let color = if selected { [255, 210, 90, 255] } else { [90, 170, 255, 255] };
            batch.rect(
                centre_x + p.x * pixels_per_unit - size / 2.0,
                centre_y - p.z * pixels_per_unit - size / 2.0,
                size,
                size,
                color,
            );
        }
        // A horizon line, so "nothing is drawn" is distinguishable from
        // "everything is at the origin".
        batch.rect(centre_x - 1.0, 60.0, 2.0, height as f32 - 160.0, [50, 58, 72, 255]);
        batch.rect(
            OUTLINER_WIDTH + 24.0,
            centre_y - 1.0,
            width as f32 - 640.0,
            2.0,
            [50, 58, 72, 255],
        );

        // The app's batch is drawn with its own 2D camera, which is the same
        // one this was laid out against.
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
        editor.build_ui(
            1280,
            720,
            mua_gui::Input { mouse_x: 0.0, mouse_y: 0.0, mouse_down: false, wheel: 0.0 },
        );
        let commands = editor.gui.end_frame();
        assert!(commands.len() > 20, "only {} commands", commands.len());

        let mut batch = SpriteBatch::new();
        let quads = ui::draw(&mut batch, &editor.metrics, &commands);
        assert!(quads > 50, "only {quads} quads");
    }
}
