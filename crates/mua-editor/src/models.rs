// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Maifee Ul Asad
//
// Author: Maifee Ul Asad

//! Turning the scene file's model references into geometry.
//!
//! The file names models; the viewport needs vertices. This is the step
//! between, and it is deliberately the editor's job rather than
//! [`mua_scene`]'s: a scene is a hierarchy of *references*, and resolving one
//! to bytes needs a filesystem, which is exactly the dependency a scene should
//! not have.

use mua_assets::{gltf, obj};
use mua_math::{Vec2, Vec3};
use mua_rhi::Vertex;
use mua_scene::format::ModelRef;
use mua_vfs::Vfs;

/// One model, flattened and ready to draw.
pub struct Model {
    /// The name the file refers to it by.
    pub name: String,
    /// Where it came from.
    pub path: String,
    /// Interleaved vertices.
    pub vertices: Vec<Vertex>,
    /// Triangle indices.
    pub indices: Vec<u32>,
    /// Why it did not load, when it did not.
    pub problem: Option<String>,
}

impl Model {
    /// How many triangles it draws.
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    /// `true` when this is the stand-in rather than the real thing.
    #[must_use]
    pub const fn is_placeholder(&self) -> bool {
        self.problem.is_some()
    }
}

/// Loads every model a document refers to.
///
/// A model that fails becomes a **magenta box** carrying the reason, rather
/// than nothing. A missing model that renders as absence is indistinguishable
/// from a node in the wrong place; one that renders as a loud box is a
/// question the editor can answer.
#[must_use]
pub fn load_all(vfs: &Vfs, models: &[ModelRef]) -> Vec<Model> {
    models
        .iter()
        .map(|reference| match load_one(vfs, &reference.path) {
            Ok((vertices, indices)) => Model {
                name: reference.name.clone(),
                path: reference.path.clone(),
                vertices,
                indices,
                problem: None,
            },
            Err(problem) => {
                let (vertices, indices) = placeholder();
                Model {
                    name: reference.name.clone(),
                    path: reference.path.clone(),
                    vertices,
                    indices,
                    problem: Some(problem),
                }
            }
        })
        .collect()
}

/// Reads one model through the VFS and flattens it into one buffer.
///
/// Flattened on purpose: a model placed by a scene node is **one thing** to
/// the editor, and its own internal hierarchy is the exporter's business. The
/// node hierarchy that matters is the scene's, which is kept.
fn load_one(vfs: &Vfs, path: &str) -> Result<(Vec<Vertex>, Vec<u32>), String> {
    let bytes = vfs.read(path).map_err(|e| e.to_string())?;
    let lower = path.to_ascii_lowercase();
    let extension = lower.rsplit('.').next().unwrap_or("");

    let mut scene = match extension {
        "obj" => {
            let text = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
            obj::parse(text).map_err(|e| e.to_string())?
        }
        "gltf" | "glb" => {
            let directory = mua_vfs::parent_of(path).to_owned();
            let (text, binary) = if bytes.starts_with(b"glTF") {
                split_glb(&bytes)?
            } else {
                (std::str::from_utf8(&bytes).map_err(|e| e.to_string())?.to_owned(), None)
            };
            let mut read = |uri: &str| {
                let resolved = if directory.is_empty() {
                    uri.to_owned()
                } else {
                    format!("{directory}/{uri}")
                };
                vfs.read(&resolved)
                    .map_err(|e| mua_assets::AssetError::Io { detail: e.to_string() })
            };
            gltf::parse_with(&text, binary.as_deref(), &mut read).map_err(|e| e.to_string())?
        }
        other => return Err(format!("'{other}' is not a format this editor loads")),
    };

    scene.flatten();
    if let Some(problem) = scene.validate() {
        return Err(problem);
    }

    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for mesh in &scene.meshes {
        let tint = mesh
            .material
            .and_then(|m| scene.materials.get(m))
            .map_or(Vec3::new(0.75, 0.75, 0.78), |m| m.diffuse);
        let color = [
            (tint.x.clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
            (tint.y.clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
            (tint.z.clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
            255,
        ];
        let base = vertices.len() as u32;
        for i in 0..mesh.vertex_count() {
            vertices.push(Vertex {
                position: mesh.positions[i],
                normal: mesh.normals[i],
                uv: mesh.uvs[i],
                color,
            });
        }
        indices.extend(mesh.indices.iter().map(|i| base + i));
    }
    if indices.is_empty() {
        return Err("the file contains no triangles".to_owned());
    }
    Ok((vertices, indices))
}

/// Splits a GLB read from the VFS rather than the filesystem.
fn split_glb(bytes: &[u8]) -> Result<(String, Option<Vec<u8>>), String> {
    let read_u32 = |at: usize| -> Option<u32> {
        let s = bytes.get(at..at + 4)?;
        Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    };
    let total = read_u32(8).ok_or("truncated GLB header")? as usize;
    let mut json_text = None;
    let mut binary = None;
    let mut at = 12;
    while at + 8 <= total.min(bytes.len()) {
        let length = read_u32(at).ok_or("truncated chunk")? as usize;
        let kind = read_u32(at + 4).ok_or("truncated chunk")?;
        let start = at + 8;
        let end = start.checked_add(length).ok_or("chunk length overflows")?;
        if end > bytes.len() {
            return Err("a GLB chunk runs past the end of the file".to_owned());
        }
        match kind {
            0x4E4F_534A => {
                json_text =
                    Some(String::from_utf8(bytes[start..end].to_vec()).map_err(|e| e.to_string())?);
            }
            0x004E_4942 => binary = Some(bytes[start..end].to_vec()),
            _ => {}
        }
        at = end + (4 - end % 4) % 4;
    }
    json_text.map(|t| (t, binary)).ok_or_else(|| "the GLB has no JSON chunk".to_owned())
}

/// The stand-in for a model that would not load, and for a node with none.
///
/// A plain unit box, for tests that need geometry without a file behind it.
#[cfg(test)]
#[must_use]
pub fn unit_box(name: &str) -> Model {
    let (vertices, indices) = box_mesh(Vec3::new(0.5, 0.5, 0.5), [200, 200, 200, 255]);
    Model { name: name.to_owned(), path: format!("<{name}>"), vertices, indices, problem: None }
}

/// A unit box in magenta — the colour every renderer has used for "missing"
/// since the 1990s, because nothing in real content is that colour by accident.
#[must_use]
pub fn placeholder() -> (Vec<Vertex>, Vec<u32>) {
    box_mesh(Vec3::new(0.5, 0.5, 0.5), [230, 40, 200, 255])
}

/// An axis-aligned box, centred on its own origin.
#[must_use]
pub fn box_mesh(half: Vec3, color: [u8; 4]) -> (Vec<Vertex>, Vec<u32>) {
    let faces: [(Vec3, [Vec3; 4]); 6] = [
        (
            Vec3::Z,
            [
                Vec3::new(-1.0, -1.0, 1.0),
                Vec3::new(1.0, -1.0, 1.0),
                Vec3::new(1.0, 1.0, 1.0),
                Vec3::new(-1.0, 1.0, 1.0),
            ],
        ),
        (
            -Vec3::Z,
            [
                Vec3::new(1.0, -1.0, -1.0),
                Vec3::new(-1.0, -1.0, -1.0),
                Vec3::new(-1.0, 1.0, -1.0),
                Vec3::new(1.0, 1.0, -1.0),
            ],
        ),
        (
            Vec3::X,
            [
                Vec3::new(1.0, -1.0, 1.0),
                Vec3::new(1.0, -1.0, -1.0),
                Vec3::new(1.0, 1.0, -1.0),
                Vec3::new(1.0, 1.0, 1.0),
            ],
        ),
        (
            -Vec3::X,
            [
                Vec3::new(-1.0, -1.0, -1.0),
                Vec3::new(-1.0, -1.0, 1.0),
                Vec3::new(-1.0, 1.0, 1.0),
                Vec3::new(-1.0, 1.0, -1.0),
            ],
        ),
        (
            Vec3::Y,
            [
                Vec3::new(-1.0, 1.0, 1.0),
                Vec3::new(1.0, 1.0, 1.0),
                Vec3::new(1.0, 1.0, -1.0),
                Vec3::new(-1.0, 1.0, -1.0),
            ],
        ),
        (
            -Vec3::Y,
            [
                Vec3::new(-1.0, -1.0, -1.0),
                Vec3::new(1.0, -1.0, -1.0),
                Vec3::new(1.0, -1.0, 1.0),
                Vec3::new(-1.0, -1.0, 1.0),
            ],
        ),
    ];
    let mut vertices = Vec::with_capacity(24);
    let mut indices = Vec::with_capacity(36);
    for (normal, corners) in faces {
        let base = vertices.len() as u32;
        for corner in corners {
            vertices.push(Vertex {
                position: Vec3::new(corner.x * half.x, corner.y * half.y, corner.z * half.z),
                normal,
                uv: Vec2::ZERO,
                color,
            });
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    (vertices, indices)
}

/// Bounds of a model, for framing the camera on it.
#[must_use]
pub fn bounds(model: &Model) -> Option<(Vec3, Vec3)> {
    let first = model.vertices.first()?.position;
    Some(
        model
            .vertices
            .iter()
            .fold((first, first), |(lo, hi), v| (lo.min(v.position), hi.max(v.position))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vfs_with(files: &[(&str, &[u8])]) -> Vfs {
        let mut vfs = Vfs::new();
        vfs.mount_memory("");
        for (path, bytes) in files {
            vfs.write(path, (*bytes).to_vec()).expect("write");
        }
        vfs
    }

    const TRIANGLE_OBJ: &[u8] = b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n";

    #[test]
    fn an_obj_loads_into_drawable_geometry() {
        let vfs = vfs_with(&[("models/t.obj", TRIANGLE_OBJ)]);
        let models = load_all(&vfs, &[ModelRef { name: "t".into(), path: "models/t.obj".into() }]);
        assert_eq!(models.len(), 1);
        assert!(!models[0].is_placeholder(), "{:?}", models[0].problem);
        assert_eq!(models[0].triangle_count(), 1);
        assert_eq!(models[0].vertices.len(), 3);
    }

    #[test]
    fn a_missing_file_becomes_a_placeholder_that_says_why() {
        // Absence is indistinguishable from a node in the wrong place; a loud
        // magenta box is a question the editor can answer.
        let vfs = vfs_with(&[]);
        let models =
            load_all(&vfs, &[ModelRef { name: "gone".into(), path: "models/gone.obj".into() }]);
        assert!(models[0].is_placeholder());
        assert!(models[0].problem.as_ref().expect("a reason").contains("gone.obj"));
        assert!(models[0].triangle_count() > 0, "it still draws something");
        assert_eq!(models[0].vertices[0].color, [230, 40, 200, 255], "magenta");
    }

    #[test]
    fn a_file_that_is_not_a_model_says_so_rather_than_guessing() {
        let vfs = vfs_with(&[("notes.txt", b"hello")]);
        let models = load_all(&vfs, &[ModelRef { name: "notes".into(), path: "notes.txt".into() }]);
        assert!(models[0].problem.as_ref().expect("a reason").contains("not a format"));
    }

    #[test]
    fn a_malformed_model_becomes_a_placeholder_rather_than_failing_the_load() {
        // One broken asset must not stop a scene opening — that is the moment
        // the editor is most needed.
        let vfs = vfs_with(&[("broken.obj", b"v 0 0\nf 1 2 3\n")]);
        let models =
            load_all(&vfs, &[ModelRef { name: "broken".into(), path: "broken.obj".into() }]);
        assert!(models[0].is_placeholder());
        assert!(models[0].problem.is_some());
    }

    #[test]
    fn an_empty_model_is_reported_rather_than_drawn_as_nothing() {
        let vfs = vfs_with(&[("empty.obj", b"v 0 0 0\nv 1 0 0\n")]);
        let models = load_all(&vfs, &[ModelRef { name: "empty".into(), path: "empty.obj".into() }]);
        assert!(models[0].problem.as_ref().expect("a reason").contains("no triangles"));
    }

    #[test]
    fn a_path_that_leaves_the_content_directory_is_refused_by_the_vfs() {
        // The editor opens files a scene named, and a scene can come from
        // anywhere.
        let vfs = vfs_with(&[("models/t.obj", TRIANGLE_OBJ)]);
        let models =
            load_all(&vfs, &[ModelRef { name: "escape".into(), path: "../../etc/passwd".into() }]);
        assert!(models[0].is_placeholder());
    }

    #[test]
    fn the_placeholder_box_is_a_closed_box() {
        // Six faces, two triangles each. A box missing a face is visible only
        // from one angle, which is the kind of thing that survives a review.
        let (vertices, indices) = placeholder();
        assert_eq!(vertices.len(), 24);
        assert_eq!(indices.len(), 36);
        assert!(indices.iter().all(|i| (*i as usize) < vertices.len()));
    }

    #[test]
    fn bounds_cover_the_whole_model() {
        let vfs = vfs_with(&[("models/t.obj", TRIANGLE_OBJ)]);
        let models = load_all(&vfs, &[ModelRef { name: "t".into(), path: "models/t.obj".into() }]);
        let (lo, hi) = bounds(&models[0]).expect("bounds");
        assert_eq!(lo, Vec3::ZERO);
        assert_eq!(hi, Vec3::new(1.0, 1.0, 0.0));
    }
}
