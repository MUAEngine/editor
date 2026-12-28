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

## What is not here yet

- **The viewport is a plan view**, not a perspective camera. It shows the
  hierarchy's effect — move a parent and its children follow — which is what the
  editor is for today. A 3D viewport changes nothing above it.
- **No undo.** The data model for it is the `Document`, and
  [Mitsuba's `ParameterTable`](https://github.com/MUAEngine/study/blob/main/teardowns/mitsuba3.md)
  is the shape to copy: a flattened dotted-key view with dirty propagation.
- **No drag-and-drop reparenting.** `Scene::reparent` already refuses cycles,
  which is the part that would have bitten.
- **No model loading in the editor.** The format references models by name; the
  editor does not yet resolve them to geometry.

## Related

- [scene](https://github.com/MUAEngine/scene) — the hierarchy and the file format
- [gui](https://github.com/MUAEngine/gui) — the immediate-mode toolkit
- [app](https://github.com/MUAEngine/app) — the window and the loop
- [render](https://github.com/MUAEngine/render) — sprites and the RHI
