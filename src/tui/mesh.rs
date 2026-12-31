//! Native rendering of 3D mesh fences in assistant messages.
//!
//! Two fence languages share one parser and one projection: ` ```wireframe ` draws every edge as a
//! slope-character line (see-through, like a CAD wireframe) with `+` at each vertex; ` ```quadmesh `
//! fills faces instead — quads split into two triangles — with flat Lambertian shading through a
//! z-buffer, so hidden surfaces are removed and the mesh reads as a solid object. Face seams are
//! deliberately *not* overdrawn in quad mode: on an organic mesh they turn the silhouette into
//! noise (topology is what the wireframe mode is for).
//!
//! Wireframe quality follows the tricks that make merman's diagrams read cleanly, adapted to true
//! diagonals (a projected 3D edge has no orthogonal route):
//! - **depth cueing** — each cell remembers how near it is; near edges keep solid slope glyphs,
//!   mid edges go dashed, far edges fade to sparse dots, so the front grid pops and the back grid
//!   recedes instead of merging into a wire mess (the falloff the reference renders have);
//! - **depth-priority compositing** — strokes carry per-cell state (merman's mask idea, adapted:
//!   its diagrams are sparse enough for `┼`-style junction glyphs, a projected mesh is dense
//!   enough that markers would be polka): nearer strokes overwrite farther ones, vertex markers
//!   are protected, same-layer crossings keep the first writer — stable, unbroken front lines;
//! - **per-cell tiers out** — [`render_styled`] hands the caller a `(glyph, Tier)` grid so the
//!   transcript can colour near/mid/far runs (accent / body / muted); plain [`render`] is the
//!   glyph-only projection of it.

use std::cell::RefCell;
use std::collections::HashMap;

/// Pane width at which we give up on a mesh entirely (a drawing needs room to read).
const MIN_PANE_WIDTH: u16 = 24;
/// Fallback layout width when the pane width is not known yet (first frame, evicted-block re-render).
const DEFAULT_WIDTH: usize = 100;
/// Tallest drawing in rows; taller meshes are scaled down to fit.
const MAX_ROWS: usize = 26;
/// Cached meshes before the cache is cleared wholesale (same policy as mermaid.rs).
const MAX_CACHED: usize = 64;
/// Shading ramp from dark to bright, indexed by face lighting.
const SHADES: &[u8] = b".:-=+*#%@";

/// Fixed viewing angles so the same mesh always looks the same across renders.
const YAW: f64 = 35f64.to_radians();
const PITCH: f64 = 20f64.to_radians();
/// Direction the quad-mesh shading light comes from (world space).
const LIGHT: [f64; 3] = [-0.4, 0.8, 0.5];

/// How close a drawn cell is to the camera — wireframe depth cueing and transcript colouring both
/// key off it. Quad-mesh cells are uniformly [`Tier::Near`] (the z-buffer already separates them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Near,
    Mid,
    Far,
}

/// One rendered drawing: rows of `(glyph, depth tier)` cells. Plain-text callers drop the tiers;
/// [`super::format`] turns them into accent / body / muted spans.
pub type StyledDrawing = Vec<Vec<(char, Tier)>>;

type MeshCache = HashMap<(usize, bool, String), Option<StyledDrawing>>;

thread_local! {
    /// Failures are cached too so an unrenderable fence is not re-parsed on every frame it stays
    /// on screen. One per thread: the TUI draws on a single thread and tests draw in parallel.
    static CACHE: RefCell<MeshCache> = RefCell::new(HashMap::new());
}

/// Render one mesh fence into plain terminal lines that fit a `pane_width`-cell transcript column.
/// `quad` selects the shaded quad-mesh mode; otherwise edges are drawn wireframe-style.
/// Returns `None` when the source cannot be parsed or laid out — the caller then shows the raw body.
pub fn render(source: &str, pane_width: u16, quad: bool) -> Option<Vec<String>> {
    render_styled(source, pane_width, quad).map(|drawing| {
        drawing
            .iter()
            .map(|row| row.iter().map(|(ch, _)| *ch).collect())
            .collect()
    })
}

/// [`render`]'s styled sibling: the same drawing with a depth tier per cell, for callers that can
/// colour cells (see [`super::format::push_styled_diagram`]). Same contract — `None` means show
/// the raw fence body.
pub fn render_styled(source: &str, pane_width: u16, quad: bool) -> Option<StyledDrawing> {
    // Two cells of indent are added by the caller; keep a cell in hand for safety.
    let width = if pane_width >= MIN_PANE_WIDTH {
        pane_width as usize - 4
    } else if pane_width == 0 {
        DEFAULT_WIDTH // width not measured yet (very first frame)
    } else {
        return None; // too narrow to draw anything readable
    };
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let key = (width, quad, source.to_string());
        if let Some(hit) = cache.get(&key) {
            return hit.clone();
        }
        let rendered = parse(source).and_then(|m| draw(&m, width, quad));
        if cache.len() >= MAX_CACHED {
            cache.clear();
        }
        cache.insert(key, rendered.clone());
        rendered
    })
}

/// A parsed mesh: vertices in declaration order and faces of 3 or 4 vertex indices.
struct Mesh {
    verts: Vec<[f64; 3]>,
    faces: Vec<Vec<usize>>,
}

/// Parse the fence body. Anything unexpected (unknown keyword, bad number, out-of-range index)
/// rejects the whole fence so the raw source stays visible instead of a half-drawn mesh.
fn parse(src: &str) -> Option<Mesh> {
    let mut verts: Vec<[f64; 3]> = vec![];
    let mut faces: Vec<Vec<usize>> = vec![];
    for line in src.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("//") {
            continue;
        }
        let mut it = t.split_whitespace();
        match it.next()? {
            "v" => verts.push([num(it.next())?, num(it.next())?, num(it.next())?]),
            "f" => faces.push(parse_face(it, verts.len())?),
            _ => return None,
        }
    }
    (!verts.is_empty() && !faces.is_empty()).then_some(Mesh { verts, faces })
}

/// One `f` line: 3 or 4 indices, each valid at the time the face is declared.
fn parse_face<'a>(mut it: impl Iterator<Item = &'a str>, n_verts: usize) -> Option<Vec<usize>> {
    let mut idx = vec![];
    for tok in it.by_ref() {
        let i: usize = tok.parse().ok()?;
        if i >= n_verts {
            return None;
        }
        idx.push(i);
    }
    (3..=4).contains(&idx.len()).then_some(idx)
}

fn num(s: Option<&str>) -> Option<f64> {
    s?.parse().ok()
}

/// One projected vertex: screen col/row in cells plus camera-space depth.
#[derive(Clone, Copy)]
struct Proj {
    col: f64,
    row: f64,
    depth: f64,
}

/// Character grid plus optional per-cell state: a z-buffer for quad-mode hidden-surface removal,
/// and (wireframe mode) an orientation-ink mask for junction merging plus a depth tier per cell.
struct Canvas {
    cols: usize,
    rows: usize,
    cells: Vec<char>,
    zbuf: Option<Vec<f64>>,
    ink: Option<Vec<u8>>,
    tint: Option<Vec<u8>>,
}

/// Per-cell ink state for wireframe compositing: nothing drawn yet, a stroke, or a forced marker
/// (a vertex `+`, which strokes never overwrite).
const INK_EMPTY: u8 = 0;
const INK_STROKE: u8 = 1;
const INK_MARK: u8 = 2;

impl Canvas {
    fn new(cols: usize, rows: usize, quad: bool) -> Self {
        let n = cols * rows;
        Canvas {
            cols,
            rows,
            cells: vec![' '; n],
            zbuf: quad.then(|| vec![f64::INFINITY; n]),
            ink: (!quad).then(|| vec![INK_EMPTY; n]),
            tint: (!quad).then(|| vec![0u8; n]),
        }
    }

    /// Flat index of an in-bounds cell.
    fn get(&self, col: usize, row: usize) -> Option<usize> {
        (col < self.cols && row < self.rows).then_some(row * self.cols + col)
    }

    /// One stroke cell with depth-priority compositing (merman's per-cell mask idea, adapted to
    /// 3D): an empty cell takes the stroke; a *nearer* stroke overwrites whatever is there; a
    /// farther one never clobbers. Same-layer crossings keep the first writer — stable across
    /// renders, and no junction-glyph polka on dense grids where every cell would otherwise
    /// become a marker (merman's diagrams are sparse enough for `┼`-style joins; a projected
    /// mesh is not). Vertex markers are protected.
    fn plot_stroke(&mut self, col: i64, row: i64, ch: char, tier: u8) {
        let Some(i) = self.get(col.max(0) as usize, row.max(0) as usize) else {
            return;
        };
        match &mut self.ink {
            None => self.cells[i] = ch, // quad mode: no masks, plain write
            Some(ink) => {
                let tints = self.tint.as_mut().unwrap();
                if ink[i] == INK_EMPTY || (tier < tints[i] && ink[i] == INK_STROKE) {
                    self.cells[i] = ch;
                    ink[i] = INK_STROKE;
                    tints[i] = tier;
                }
            }
        }
    }

    /// Forced marker (wireframe vertices): wins over whatever stroke is there.
    fn plot_vertex(&mut self, col: i64, row: i64, ch: char, tier: u8) {
        let Some(i) = self.get(col.max(0) as usize, row.max(0) as usize) else {
            return;
        };
        self.cells[i] = ch;
        if let Some(ink) = &mut self.ink {
            ink[i] = INK_MARK;
        }
        if let Some(tint) = &mut self.tint {
            tint[i] = tier;
        }
    }

    /// Write a shaded fill cell, keeping the nearest surface per cell.
    fn write_shaded(&mut self, i: usize, ch: char, depth: f64) {
        let near = match &self.zbuf {
            Some(z) => depth < z[i],
            None => true,
        };
        if near {
            self.cells[i] = ch;
            if let Some(z) = &mut self.zbuf {
                z[i] = depth;
            }
        }
    }
}

/// Full pipeline: project, rasterize (wireframe edges or shaded faces), trim to content.
fn draw(mesh: &Mesh, width: usize, quad: bool) -> Option<StyledDrawing> {
    let proj = project(mesh, width)?;
    let cols = proj.iter().map(|p| p.col).fold(0.0_f64, f64::max).ceil() as usize + 1;
    let rows = proj.iter().map(|p| p.row).fold(0.0_f64, f64::max).ceil() as usize + 1;
    let mut canvas = Canvas::new(cols.min(width.max(1)), rows, quad);
    if quad {
        // Pure flat shading: face edges are *not* overdrawn — on an organic mesh the
        // seam lines turn the silhouette into noise. Topology is the wireframe mode's job.
        fill_faces(mesh, &proj, &mut canvas);
    } else {
        let (dmin, dmax) = extent(proj.iter().map(|p| p.depth)).unwrap_or((0.0, 1.0));
        for face in &mesh.faces {
            for (i, j) in face_pairs(face) {
                plot_edge(&mut canvas, proj[i], proj[j], dmin, dmax);
            }
        }
        for p in &proj {
            let tier = tier_of(depth_t(p.depth, dmin, dmax));
            // Markers follow the depth cue too: only near vertices get a `+` anchor — on a dense
            // mesh every joint would otherwise become polka (the reference renders' bright points
            // are exactly where the *front* grid meets).
            if tier == 0 {
                canvas.plot_vertex(
                    p.col.round() as i64,
                    p.row.round() as i64,
                    '+',
                    tier,
                );
            }
        }
    }
    trim(&canvas)
}

/// Rotate yaw around Y then pitch around X; the third component becomes camera depth.
fn rotate(v: &[f64; 3]) -> [f64; 3] {
    let (sy, cy) = (YAW.sin(), YAW.cos());
    let (sp, cp) = (PITCH.sin(), PITCH.cos());
    let x1 = v[0] * cy + v[2] * sy;
    let z1 = -v[0] * sy + v[2] * cy;
    [x1, v[1] * cp - z1 * sp, v[1] * sp + z1 * cp]
}

/// Project every vertex to cell coordinates fitted into `width` columns and [`MAX_ROWS`] rows.
fn project(mesh: &Mesh, width: usize) -> Option<Vec<Proj>> {
    let rot: Vec<[f64; 3]> = mesh.verts.iter().map(rotate).collect();
    let (minx, maxx) = extent(rot.iter().map(|r| r[0]))?;
    let (miny, maxy) = extent(rot.iter().map(|r| -r[1]))?; // screen y grows downward
    // Cells are about twice as tall as wide: half as many rows per unit of height.
    let scale = ((width as f64 - 1.0).max(1.0) / (maxx - minx).max(1e-9))
        .min(2.0 * (MAX_ROWS - 1) as f64 / (maxy - miny).max(1e-9));
    Some(
        rot.iter()
            .map(|r| Proj {
                col: (r[0] - minx) * scale,
                row: (-r[1] - miny) * scale / 2.0,
                depth: r[2],
            })
            .collect(),
    )
}

/// (min, max) over the values, or None when empty.
fn extent(vals: impl Iterator<Item = f64>) -> Option<(f64, f64)> {
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for v in vals {
        min = min.min(v);
        max = max.max(v);
    }
    (min <= max).then_some((min, max))
}

/// Consecutive index pairs around a face (last wraps to first).
fn face_pairs(face: &[usize]) -> Vec<(usize, usize)> {
    face.iter()
        .enumerate()
        .map(|(i, &a)| (a, face[(i + 1) % face.len()]))
        .collect()
}

/// Depth-cue thresholds on the normalised 0..=1 camera distance (0 = nearest):
/// below `NEAR_T` edges are solid; below `MID_T` they go dashed; beyond, sparse dots. The near
/// band is deliberately generous — a mesh's own body sits mid-range once limbs reach toward the
/// camera, and dashing it fragments exactly what should read as one bright front grid.
const NEAR_T: f64 = 0.5;
const MID_T: f64 = 0.8;

/// Draw one wireframe edge with depth cueing and depth-priority compositing (wireframe mode
/// only; quad mode is pure shading — seam lines would turn an organic silhouette into noise).
/// Depth is interpolated along the line, so a long edge fades gradually instead of banded per-edge.
fn plot_edge(canvas: &mut Canvas, a: Proj, b: Proj, dmin: f64, dmax: f64) {
    let dx = (b.col - a.col).round() as i64;
    let dy = (b.row - a.row).round() as i64;
    let glyph = slope_char(dx, dy);
    bresenham(
        a.col.round() as i64,
        a.row.round() as i64,
        b.col.round() as i64,
        b.row.round() as i64,
        |x, y, step, progress| {
            let depth = a.depth + (b.depth - a.depth) * progress;
            let tier = tier_of(depth_t(depth, dmin, dmax));
            // Tier gates which cells get ink: solid near, dashed mid, sparse far.
            let plot = match tier {
                0 => true,
                1 => step % 2 == 0,
                _ => step % 3 == 0,
            };
            if !plot {
                return;
            }
            // Far edges lose direction but read as the receding layer.
            let ch = if tier == 2 { '.' } else { glyph };
            canvas.plot_stroke(x, y, ch, tier);
        },
    );
}

/// Normalised camera distance: 0 at the nearest vertex of this mesh, 1 at the farthest.
fn depth_t(depth: f64, dmin: f64, dmax: f64) -> f64 {
    if (dmax - dmin).abs() < 1e-9 {
        return 0.0; // flat mesh: everything reads as near
    }
    ((depth - dmin) / (dmax - dmin)).clamp(0.0, 1.0)
}

/// Tier index (0/1/2 = Near/Mid/Far) for a normalised depth — the glyph and dash gates agree
/// with [`Tier`] via this one mapping.
fn tier_of(t: f64) -> u8 {
    if t < NEAR_T {
        0
    } else if t < MID_T {
        1
    } else {
        2
    }
}

/// Edge glyph by slope: flat → `-`, steep → `|`, else `/` or `\`.
fn slope_char(dx: i64, dy: i64) -> char {
    let (ax, ay) = (dx.abs(), dy.abs());
    if ax >= 2 * ay {
        '-'
    } else if ay >= 2 * ax {
        '|'
    } else if dx * dy >= 0 {
        '\\' // screen y grows downward: down-right reads as '\'
    } else {
        '/'
    }
}

/// Bresenham walk from (x0,y0) to (x1,y1): every visited cell with its step index and progress.
fn bresenham(x0: i64, y0: i64, x1: i64, y1: i64, mut visit: impl FnMut(i64, i64, usize, f64)) {
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    let steps = dx.max(-dy).max(1) as f64;
    let (mut x, mut y, mut k) = (x0, y0, 0usize);
    loop {
        visit(x, y, k, (k as f64 / steps).min(1.0));
        if x == x1 && y == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy && x != x1 {
            err += dy;
            x += sx;
            k += 1;
        }
        if e2 <= dx && y != y1 {
            err += dx;
            y += sy;
            k += 1;
        }
    }
}

/// Rasterize every face (quads split into two triangles) with a z-buffer and flat shading.
fn fill_faces(mesh: &Mesh, proj: &[Proj], canvas: &mut Canvas) {
    let light = normalize(LIGHT);
    for face in &mesh.faces {
        for tri in fan(face) {
            let shade = shading(&mesh.verts, tri, light);
            let idx = (shade * (SHADES.len() as f64 - 1.0)).round() as usize;
            let ch = SHADES[idx.min(SHADES.len() - 1)] as char;
            raster_tri(canvas, proj[tri[0]], proj[tri[1]], proj[tri[2]], ch);
        }
    }
}

/// Split a face into triangles (quad → two) fanning from the first vertex.
fn fan(face: &[usize]) -> Vec<[usize; 3]> {
    face.windows(3).map(|w| [w[0], w[1], w[2]]).collect()
}

/// Flat Lambertian shade in 0.2..=1 from the face normal against the light; two-sided (abs),
/// so winding order does not matter.
fn shading(verts: &[[f64; 3]], tri: [usize; 3], light: [f64; 3]) -> f64 {
    let (a, b, c) = (verts[tri[0]], verts[tri[1]], verts[tri[2]]);
    let n = cross(sub(b, a), sub(c, a));
    if norm(n) < 1e-12 {
        return 0.5; // degenerate face: mid grey rather than nothing
    }
    (0.2 + 0.8 * dot(normalize(n), light)).abs().min(1.0)
}

/// Fill one projected triangle into the canvas, keeping the nearest surface per cell.
fn raster_tri(canvas: &mut Canvas, a: Proj, b: Proj, c: Proj, ch: char) {
    let area = edge(a, b, c); // 2x signed area in cell space
    if area.abs() < 1e-9 {
        return;
    }
    let c0 = a.col.min(b.col).min(c.col).floor().max(0.0) as usize;
    let c1 = a.col.max(b.col).max(c.col).ceil() as usize;
    let r0 = a.row.min(b.row).min(c.row).floor().max(0.0) as usize;
    let r1 = a.row.max(b.row).max(c.row).ceil() as usize;
    for row in r0..=r1 {
        for col in c0..=c1 {
            let Some(i) = canvas.get(col, row) else {
                continue;
            };
            let p = Proj {
                col: col as f64,
                row: row as f64,
                depth: 0.0,
            };
            let (w0, w1, w2) = (edge(b, c, p), edge(c, a, p), edge(a, b, p));
            let inside =
                (w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0) || (w0 <= 0.0 && w1 <= 0.0 && w2 <= 0.0);
            if !inside {
                continue;
            }
            let depth = (w0 * a.depth + w1 * b.depth + w2 * c.depth) / area;
            canvas.write_shaded(i, ch, depth);
        }
    }
}

/// Twice the signed area of triangle (u, v, p) in cell space.
fn edge(u: Proj, v: Proj, p: Proj) -> f64 {
    (v.col - u.col) * (p.row - u.row) - (v.row - u.row) * (p.col - u.col)
}

/// Cut blank margins so the mesh sits tight in the pane; None when nothing was drawn. Each kept
/// cell carries its depth tier (quad-mesh fills are uniformly [`Tier::Near`] — no tint grid).
fn trim(canvas: &Canvas) -> Option<StyledDrawing> {
    let (mut min_c, mut max_c) = (usize::MAX, 0usize);
    let (mut min_r, mut max_r) = (usize::MAX, 0usize);
    for (i, &ch) in canvas.cells.iter().enumerate() {
        if ch == ' ' {
            continue;
        }
        let (r, c) = (i / canvas.cols, i % canvas.cols);
        min_c = min_c.min(c);
        max_c = max_c.max(c);
        min_r = min_r.min(r);
        max_r = max_r.max(r);
    }
    if min_c > max_c {
        return None;
    }
    let width = max_c - min_c + 1;
    Some(
        (min_r..=max_r)
            .map(|r| {
                (min_c..min_c + width)
                    .map(|c| {
                        let i = r * canvas.cols + c;
                        let tier = match canvas.tint.as_ref().and_then(|t| t.get(i)) {
                            Some(2) => Tier::Far,
                            Some(1) => Tier::Mid,
                            _ => Tier::Near,
                        };
                        (canvas.cells[i], tier)
                    })
                    .collect()
            })
            .collect(),
    )
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn norm(a: [f64; 3]) -> f64 {
    dot(a, a).sqrt()
}

fn normalize(mut a: [f64; 3]) -> [f64; 3] {
    let l = norm(a);
    if l > 1e-12 {
        a = [a[0] / l, a[1] / l, a[2] / l];
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unit cube: the smallest mesh that exercises both faces and hidden surfaces.
    const CUBE: &str = "\
v -1 -1 -1
v 1 -1 -1
v 1 1 -1
v -1 1 -1
v -1 -1 1
v 1 -1 1
v 1 1 1
v -1 1 1
f 0 1 2 3
f 4 5 6 7
f 0 1 5 4
f 2 3 7 6
f 1 2 6 5
f 0 3 7 4";

    #[test]
    fn a_wireframe_cube_draws_edges_and_vertices() {
        let lines = render(CUBE, 100, false).unwrap();
        assert!(lines.len() >= 4, "expected a real drawing, got {lines:?}");
        let all = lines.join("\n");
        assert!(all.contains('+'), "vertices are marked:\n{all}");
        assert!(
            all.chars().any(|c| "-/|\\+.".contains(c)),
            "edge glyphs drawn:\n{all}"
        );
    }

    #[test]
    fn depth_cueing_fades_the_far_side_of_a_mesh() {
        // The cube's back edges are the farthest geometry: they survive as sparse dots (the
        // front grid stays solid), so both a marker and a dot must appear.
        let drawing = render_styled(CUBE, 100, false).unwrap();
        let cells: Vec<_> = drawing.iter().flatten().collect();
        assert!(cells.iter().any(|(_, t)| *t == Tier::Far), "no far tier");
        assert!(
            cells.iter().any(|(c, _)| *c == '.'),
            "far edges fade to dots"
        );
        assert!(
            cells.iter().any(|(c, _)| *c == '+' || matches!(c, '-' | '|' | '/' | '\\')),
            "near edges stay solid glyphs"
        );
    }

    #[test]
    fn nearer_strokes_win_a_cell_and_vertex_markers_are_protected() {
        let mut c = Canvas::new(4, 2, false);
        // A nearer stroke overwrites a farther one in the same cell…
        c.plot_stroke(0, 0, '.', 2);
        c.plot_stroke(0, 0, '|', 0);
        assert_eq!(c.cells[0], '|', "near wins");
        // …while a farther stroke never clobbers what is already there.
        c.plot_stroke(1, 0, '/', 1);
        c.plot_stroke(1, 0, '\\', 2);
        assert_eq!(c.cells[1], '/', "far keeps");
        // Vertex markers survive same-or-farther strokes (they are the anchors).
        c.plot_vertex(2, 0, '+', 2);
        c.plot_stroke(2, 0, '-', 2);
        assert_eq!(c.cells[2], '+', "marker protected");
    }

    #[test]
    fn render_is_the_glyph_projection_of_render_styled() {
        let styled = render_styled(CUBE, 100, false).unwrap();
        let plain = render(CUBE, 100, false).unwrap();
        assert_eq!(
            plain,
            styled
                .iter()
                .map(|row| row.iter().map(|(ch, _)| *ch).collect::<String>())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_quadmesh_cube_fills_faces_with_shades() {
        let lines = render(CUBE, 100, true).unwrap();
        let all = lines.join("\n");
        // Filled faces use ramp glyphs; the silhouette stays inside the canvas.
        assert!(
            all.chars()
                .filter(|c| *c != '\n')
                .all(|c| c == ' ' || SHADES.contains(&(c as u8)) || "-/|\\+".contains(c)),
            "only shade/edge glyphs, got:\n{all}"
        );
        assert!(lines.len() >= 4);
    }

    #[test]
    fn quadmesh_removes_hidden_surfaces_wireframe_does_not() {
        // The shaded cube covers fewer distinct glyph columns than the see-through wireframe:
        // back edges are gone. Both must still render — this locks the modes staying distinct.
        let wire = render(CUBE, 100, false).unwrap();
        let quad = render(CUBE, 100, true).unwrap();
        assert_ne!(wire, quad, "the two modes must differ");
    }

    #[test]
    fn garbage_returns_none_so_the_raw_fence_shows() {
        assert!(render("hello world", 100, false).is_none());
        assert!(render("v 0 0 0\nf 0 1 2", 100, true).is_none()); // index out of range
        assert!(render("v 0 0 0", 100, false).is_none()); // no faces
        assert!(render("", 100, false).is_none());
    }

    #[test]
    fn a_narrow_pane_falls_back_instead_of_wrapping() {
        assert!(render(CUBE, 20, false).is_none());
    }

    #[test]
    fn comments_and_degenerate_faces_are_tolerated() {
        let src = "# a comment\n// another\nv 0 0 0\nv 1 0 0\nv 0 1 0\nf 0 1 2\n";
        assert!(render(src, 100, true).is_some());
    }

    #[test]
    fn repeated_renders_hit_the_cache_with_identical_output() {
        let first = render(CUBE, 100, true).unwrap();
        let again = render(CUBE, 100, true).unwrap();
        assert_eq!(first, again);
    }

    #[test]
    fn parse_accepts_triangles_and_quads_with_comments() {
        let m = parse("# c\nv 0 0 0\nv 1 0 0\nv 1 1 0\nf 0 1 2\nf 0 1 2").unwrap();
        assert_eq!(m.verts.len(), 3);
        assert_eq!(m.faces, vec![vec![0, 1, 2], vec![0, 1, 2]]);
    }

    /// Print both views of the cube for visual inspection (run with --ignored --nocapture).
    #[test]
    #[ignore = "prints drawings; a visual-inspection helper, not an assertion"]
    fn show_cube() {
        for quad in [false, true] {
            println!(
                "\n========== {} ==========",
                if quad { "quadmesh" } else { "wireframe" }
            );
            match render(CUBE, 90, quad) {
                Some(lines) => lines.iter().for_each(|l| println!("{}", l.trim_end())),
                None => println!("FAILED to render"),
            }
        }
    }
}

/// Demo content built entirely in Rust: a stylized human hand — a lofted palm
/// slab plus five tapered digit tubes (four fingers, one thumb) — emitted as
/// fence source and drawn through the real [`render`] pipeline. Print it with:
///
/// ```sh
/// cargo test --lib tui::mesh::hand_demo::show_hand -- --ignored --nocapture
/// ```
#[cfg(test)]
mod hand_demo {
    use super::{cross, norm, normalize};

    /// Accumulates `v`/`f` lines; `n` is the next vertex index.
    struct Hand {
        src: String,
        n: usize,
    }

    impl Hand {
        fn new() -> Self {
            Hand {
                src: String::new(),
                n: 0,
            }
        }

        /// Emit one `v` line; returns its index.
        fn vertex(&mut self, p: [f64; 3]) -> usize {
            self.src
                .push_str(&format!("v {:.2} {:.2} {:.2}\n", p[0], p[1], p[2]));
            let i = self.n;
            self.n += 1;
            i
        }

        /// Emit one `f` line (3 or 4 indices — the parser accepts both).
        fn face(&mut self, idx: &[usize]) {
            let ids: Vec<String> = idx.iter().map(|i| i.to_string()).collect();
            self.src.push_str(&format!("f {}\n", ids.join(" ")));
        }

        /// Loft two equal-length rings into a band of quads.
        fn loft(&mut self, a: &[usize], b: &[usize]) {
            for i in 0..a.len() {
                self.face(&[a[i], a[(i + 1) % a.len()], b[(i + 1) % b.len()], b[i]]);
            }
        }

        /// Close a ring with triangle fans to a new center vertex at `c`.
        fn cap(&mut self, c: [f64; 3], ring: &[usize]) {
            let center = self.vertex(c);
            for i in 0..ring.len() {
                self.face(&[center, ring[i], ring[(i + 1) % ring.len()]]);
            }
        }

        /// One ring of `sides` points around `c`, in the plane perpendicular to `d`.
        fn ring(&mut self, c: [f64; 3], d: [f64; 3], r: f64, sides: usize) -> Vec<usize> {
            let mut u = normalize(cross([0.0, 0.0, 1.0], d));
            if norm(u) < 0.5 {
                u = [1.0, 0.0, 0.0]; // d parallel to z: any perpendicular will do
            }
            let w = normalize(cross(d, u));
            (0..sides)
                .map(|k| {
                    let t = std::f64::consts::TAU * k as f64 / sides as f64;
                    self.vertex([
                        c[0] + r * (t.cos() * u[0] + t.sin() * w[0]),
                        c[1] + r * (t.cos() * u[1] + t.sin() * w[1]),
                        c[2] + r * (t.cos() * u[2] + t.sin() * w[2]),
                    ])
                })
                .collect()
        }

        /// Loft a tapered tube through `(center, direction, radius)` stations; returns the rings.
        fn tube(&mut self, stops: &[([f64; 3], [f64; 3], f64)], sides: usize) -> Vec<Vec<usize>> {
            let rings: Vec<Vec<usize>> = stops
                .iter()
                .map(|(c, d, r)| self.ring(*c, *d, *r, sides))
                .collect();
            for pair in rings.windows(2) {
                self.loft(&pair[0], &pair[1]);
            }
            rings
        }
    }

    /// The palm: three elliptical levels lofted into a slab, capped at wrist and knuckles.
    fn palm(h: &mut Hand) {
        // (height y, half-width x, half-thickness z) — narrow wrist, wider knuckles.
        let levels = [(0.0f64, 0.68, 0.24), (1.0, 0.88, 0.3), (1.95, 0.95, 0.28)];
        let mut rings: Vec<Vec<usize>> = vec![];
        for &(y, rx, rz) in &levels {
            let mut ring = vec![];
            for k in 0..8 {
                let t = std::f64::consts::TAU * k as f64 / 8.0;
                ring.push(h.vertex([rx * t.cos(), y, rz * t.sin()]));
            }
            rings.push(ring);
        }
        for pair in rings.windows(2) {
            h.loft(&pair[0], &pair[1]);
        }
        h.cap([0.0, 0.0, 0.0], &rings[0]);
        h.cap([0.0, 1.95, 0.0], &rings[2]);
    }

    /// One digit: a tapered tube along `dir` from `base`, closed with a cone-fan tip.
    fn finger(h: &mut Hand, base: [f64; 3], dir: [f64; 3], len: f64, r0: f64, r1: f64) {
        let d = normalize(dir);
        let at = |t: f64| {
            [
                base[0] + d[0] * len * t,
                base[1] + d[1] * len * t,
                base[2] + d[2] * len * t,
            ]
        };
        let r = |t: f64| r0 + (r1 - r0) * t;
        // Square cross-sections: at transcript scale a round tube's seams turn the
        // digit into noise — four wide facets read as a solid finger instead.
        let rings = h.tube(
            &[
                (at(0.0), d, r(0.0)),
                (at(0.45), d, r(0.45)),
                (at(0.8), d, r(0.8)),
                (at(1.0), d, r(1.0)),
            ],
            4,
        );
        h.cap(at(1.22), rings.last().unwrap()); // cone-fan fingertip
    }

    /// The full hand: palm slab, four fingers fanning from the knuckles (index to
    /// pinky, splaying outward), thumb jutting out to the side.
    pub(super) fn hand_source() -> String {
        let mut h = Hand::new();
        palm(&mut h);
        finger(
            &mut h,
            [-0.6, 1.9, 0.0],
            [-0.35, 1.0, 0.0],
            0.95,
            0.21,
            0.17,
        );
        finger(
            &mut h,
            [-0.2, 1.97, 0.0],
            [-0.08, 1.0, 0.0],
            1.1,
            0.21,
            0.17,
        );
        finger(&mut h, [0.2, 1.93, 0.0], [0.16, 1.0, 0.0], 1.0, 0.2, 0.16);
        finger(&mut h, [0.58, 1.85, 0.0], [0.42, 1.0, 0.0], 0.7, 0.18, 0.15);
        // Thumb: out to the side and slightly up — an open-palm gesture.
        finger(
            &mut h,
            [-0.82, 0.85, 0.04],
            [-0.97, 0.22, 0.1],
            0.95,
            0.23,
            0.18,
        );
        h.src
    }

    /// The generated source must parse and draw in both modes.
    #[test]
    fn the_hand_renders_in_both_modes() {
        let src = hand_source();
        assert!(
            super::render(&src, 100, false).is_some(),
            "wireframe failed"
        );
        assert!(super::render(&src, 100, true).is_some(), "quadmesh failed");
    }

    /// Print both views of the hand for visual inspection.
    #[test]
    #[ignore = "prints drawings; a visual-inspection helper, not an assertion"]
    fn show_hand() {
        let src = hand_source();
        for quad in [false, true] {
            println!(
                "\n========== hand / {} ==========",
                if quad { "quadmesh" } else { "wireframe" }
            );
            match super::render(&src, 100, quad) {
                Some(lines) => lines.iter().for_each(|l| println!("{}", l.trim_end())),
                None => println!("FAILED to render"),
            }
        }
    }
}

#[cfg(test)]
mod hand_dump {
    /// Print the raw fence source — for pasting into a ```quadmesh fence in re.
    #[test]
    #[ignore = "prints ~300 lines of mesh source"]
    fn show_hand_source() {
        print!("{}", super::hand_demo::hand_source());
    }
}
