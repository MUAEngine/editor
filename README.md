<!--
  SPDX-License-Identifier: MIT
  Copyright (c) 2026 Maifee Ul Asad
-->

# MUA Engine — editor

> Author: **Maifee Ul Asad** · License: **MIT**

An outliner, an inspector and a viewport over a
[`mua-scene`](https://github.com/MUAEngine/scene) hierarchy.

```bash
make run                           # a new scene
make run ARGS="scenes/room.json"   # open one
```

| Key | |
|-----|---|
| `tab` | select the next node |
| `wasd` / `qe` | move the selected node |
| `r` / `f` | rotate it |
| `v` | toggle visibility |
| `n` | add a child | 
| `backspace` | remove it and its subtree |
| `ctrl+s` / `ctrl+o` | save / reload |
| `ctrl+z` / `ctrl+y` | undo / redo |
| arrows, right-drag | orbit the camera |
| wheel | zoom |
| `space` | frame the selection |

---

## It edits the scene and saves the document

The editor holds a **live `Scene`**, because that is what it draws and what the
user moves. It saves by building a `Document` from that scene and writing it —
**not** by remembering the file it read. Every change therefore survives a save,
including ones made by code the editor knows nothing about.

The cost is equally plain, and worth saying out loud: anything a file carried
that the live scene does not model is **gone after a save**. Which is why the
format carries no comments, and why anything added to the format has to be
added to `Scene` at the same time.

## The first round trip found a real bug

Saving and reloading immediately produced an **empty scene**. `to_document` was
writing each node's mesh index verbatim, so a node carrying index 0 with no
model table behind it wrote `"model": "0"`, the resolve stage refused it, and
the reopened file came back empty.

A save path that produces a file it cannot read is the worst failure a save path
has. Fixed in `mua-scene`: a reference is omitted when nothing can name it, and
a test now asserts *the file it wrote is a file it can read*.

That is the argument for building the editor and the format together rather than
in sequence. Nothing but a round trip would have found it.

## The bridge

`mua-gui` links no graphics API by design and emits a command list; `mua-sprite`
draws quads and has a bitmap font. Neither knows about the other, and
[`ui.rs`](crates/mua-editor/src/ui.rs) is the hundred lines that join them —
here rather than in either, because a UI toolkit that depended on a renderer
would stop being testable without one.

Two honest limits in it:

- **Clipping rejects whole quads** rather than splitting them, because the
  sprite batch has no scissor. A label overhanging its panel is dropped —
  visible, and far better than drawing it across the viewport. A quad
  *straddling* the edge is kept, or a scrolled list loses its first and last
  rows.
- **Rounded corners are drawn square**, and one font size is honoured. Faking
  either would make the layout depend on numbers that change nothing, which is
  harder to debug than an honest limitation.

## The pointer, and why it is copied

`RenderContext` does not carry input — rendering is not supposed to read it. An
immediate-mode UI is built *during* the draw and genuinely needs it, so the
editor snapshots the pointer during `update` rather than reaching sideways for
it. One field, and the layering stays true.

## The viewport is a perspective camera, and one draw call

An orbit camera, and every visible item's vertices transformed on the CPU into
one buffer each frame. That is the opposite of what a game should do and exactly
right here: the scene is small, the camera moves constantly, and a buffer that
is rebuilt from scratch cannot be stale. The lowering it draws measures at
0.025 µs/node, so a 6,000-node scene costs 0.9% of a frame — there is nothing to
cache yet.

The buffer is taken out of the editor with `mem::take` for the duration of the
build and put back at the end, which keeps the allocation across frames. A test
asserts the pointer does not move over a hundred rebuilds, because a
reallocation per frame is a stutter per frame.

## Undo is a stack of whole documents

Sixty-four snapshots, each a `Document` — not a diff, not a command log. A scene
file is kilobytes and an editor action is rare, so the cheap thing to reason
about wins over the cheap thing to run. The alternative, an inverse operation
per edit, is a second implementation of every edit and the place undo bugs live.

Two details that are not obvious:

- **A held key is one undo, not sixty.** Transform edits within 400 ms coalesce
  into the one before them. Structural edits never coalesce — deleting two nodes
  is two undos.
- **Selection is restored by row, not by handle.** Restoring rebuilds the scene,
  so every `NodeId` is new and a stored handle would point at nothing. The
  depth-first row survives, and it is what a person is actually looking at.

## A model that will not load is a magenta box

Model references resolve through a VFS mounted on the scene file's own folder,
so `models/crate.glb` means what a person means by it, and `../../.ssh/id_rsa`
is refused by the mount rather than by a check someone has to remember.

A model that fails to load becomes a **magenta box carrying the reason**, and
the scene opens anyway. Absence is indistinguishable from a node in the wrong
place; a loud box is a question the editor can answer, and the inspector answers
it — the failure's reason sits under the model's name, and the status line
counts them.

## What is not here yet

- **No drag-and-drop reparenting.** `Scene::reparent` already refuses cycles,
  which is the part that would have bitten.
- **No gizmos.** Moving is keyboard-only; a translate handle needs picking,
  which needs a ray against the lowered scene — straightforward, not yet here.
- **No material or texture editing.** The viewport shades by vertex colour; a
  model's textures are loaded by `mua-assets` and not yet bound here.
- **Undo does not cover the camera**, deliberately. Undoing a nudge and finding
  the view moved is worse than losing the view.

## Related

- [scene](https://github.com/MUAEngine/scene) — the hierarchy and the file format
- [gui](https://github.com/MUAEngine/gui) — the immediate-mode toolkit
- [app](https://github.com/MUAEngine/app) — the window and the loop
- [render](https://github.com/MUAEngine/render) — sprites and the RHI
