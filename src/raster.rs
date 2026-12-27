//! egui's triangles drawn by the processor, for the window to have something
//! in it before a graphics driver is there. What it makes is what egui's own
//! renderer makes of them, to within a level or two of each colour.

use eframe::egui::epaint::{ClippedPrimitive, ImageData, ImageDelta, Mesh, Primitive, Vertex};
use eframe::egui::{Color32, ColorImage, Pos2, TextureFilter, TextureId, TexturesDelta};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

/// Blue, green, red and a byte of nothing, as Windows takes them.
pub type Pixel = u32;

/// Rows that one thread draws at a time.
const BAND: usize = 16;
/// Triangles that one thread makes ready at a time.
const PIECE: usize = 1024;

#[derive(Default)]
pub struct Canvas {
    textures: HashMap<TextureId, Texture>,
    pixels: Vec<Pixel>,
}

struct Texture {
    image: Arc<ColorImage>,
    nearest: bool,
}

impl Canvas {
    fn set(&mut self, id: TextureId, delta: &ImageDelta) {
        let ImageData::Color(image) = &delta.image;
        let nearest = delta.options.magnification == TextureFilter::Nearest;
        let Some([left, top]) = delta.pos else {
            let image = Arc::clone(image);
            self.textures.insert(id, Texture { image, nearest });
            return;
        };
        let Some(texture) = self.textures.get_mut(&id) else {
            return;
        };
        let to = Arc::make_mut(&mut texture.image);
        let ([width, _], [wide, high]) = (to.resolution(), image.resolution());
        for y in 0..high {
            let start = (top + y) * width + left;
            to.pixels_mut()[start..start + wide]
                .copy_from_slice(&image.pixels()[y * wide..][..wide]);
        }
    }

    /// Draws a frame of `width` by `height` pixels, from the top row down,
    /// with what changed about the textures since the one before.
    pub fn draw(
        &mut self,
        textures: &TexturesDelta,
        primitives: &[ClippedPrimitive],
        pixels_per_point: f32,
        [width, height]: [usize; 2],
        clear: Color32,
    ) -> &[Pixel] {
        for (id, deltas) in &textures.set {
            for delta in deltas {
                self.set(*id, delta);
            }
        }
        self.pixels.resize(width * height, 0);
        let mut pieces = Vec::new();
        for ClippedPrimitive {
            clip_rect: clip,
            primitive,
        } in primitives
        {
            let Primitive::Mesh(mesh) = primitive else {
                continue;
            };
            let Some(texture) = self.textures.get(&mesh.texture_id) else {
                continue;
            };
            let edge = |at: f32, end| ((pixels_per_point * at).round() as usize).min(end);
            for corners in mesh.indices.as_chunks::<3>().0.chunks(PIECE) {
                pieces.push(Piece {
                    columns: edge(clip.min.x, width)..edge(clip.max.x, width),
                    rows: edge(clip.min.y, height) as u32..edge(clip.max.y, height) as u32,
                    texture,
                    mesh,
                    corners,
                    triangles: Vec::new(),
                });
            }
        }
        each(pieces.iter_mut(), |piece| piece.prepare(pixels_per_point));
        let bands = self.pixels.chunks_mut(BAND * width.max(1)).enumerate();
        each(bands, |(n, pixels)| {
            pixels.fill(packed(clear));
            let top = n * BAND;
            draw(&pieces, &mut Band { top, width, pixels });
        });
        for id in &textures.free {
            self.textures.remove(id);
        }
        &self.pixels
    }
}

/// Has threads take one after the other. They are not those of rayon, which
/// have a file to read.
fn each<T: Send>(all: impl ExactSizeIterator<Item = T> + Send, work: impl Fn(T) + Sync) {
    let threads = std::thread::available_parallelism()
        .map_or(4, usize::from)
        .min(all.len())
        .min(16);
    let all = Mutex::new(all);
    let next = || all.lock().unwrap_or_else(PoisonError::into_inner).next();
    let run = || std::iter::from_fn(next).for_each(&work);
    std::thread::scope(|scope| {
        for _ in 1..threads {
            scope.spawn(run);
        }
        run();
    });
}

/// Some rows of the picture.
struct Band<'a> {
    top: usize,
    width: usize,
    pixels: &'a mut [Pixel],
}

/// Some triangles of a mesh, and where they may show.
struct Piece<'a> {
    columns: Range<usize>,
    rows: Range<u32>,
    texture: &'a Texture,
    mesh: &'a Mesh,
    corners: &'a [[u32; 3]],
    triangles: Vec<Triangle>,
}

/// A value over the picture: in the middle of the pixel at 0, 0, and how much
/// more it is a pixel to the right and one down.
#[derive(Clone, Copy)]
struct Plane {
    at: f32,
    x: f32,
    y: f32,
}

impl Plane {
    #[inline(always)]
    fn from(&self, [x, y]: [usize; 2]) -> f32 {
        self.at + self.x * x as f32 + self.y * y as f32
    }
}

enum Paint {
    /// All of it the same.
    Flat(Color32),
    /// Red, green, blue and alpha up to 255, from corner to corner.
    Shaded([Plane; 4]),
    /// The same up to 1, times what the texture has there.
    Textured {
        color: [Plane; 4],
        uv: [Plane; 2],
        white: bool,
    },
}

struct Triangle {
    rows: Range<u32>,
    /// From the top down.
    corners: [[f32; 2]; 3],
    /// How much further to the right a row down is on the edge from the top
    /// corner to the bottom one, to the middle one, and between those two.
    slopes: [f32; 3],
    paint: Paint,
}

/// As fine as a graphics card tells places apart.
fn snapped(at: f32) -> f32 {
    (at * 256.0).round() / 256.0
}

/// The first pixel whose middle is not before `at`: one whose middle is right
/// on an edge belongs to what is to the right of it, or below.
#[inline(always)]
fn first_from(at: f32) -> usize {
    (at - 0.5).ceil().max(0.0) as usize
}

impl Piece<'_> {
    fn prepare(&mut self, pixels_per_point: f32) {
        let corner = |index: u32| self.mesh.vertices.get(index as usize);
        // Nearly all take the white of the font, each from the same place.
        let mut last = None;
        let mut texel = |uv: Pos2| match last {
            Some((at, texel)) if at == uv => texel,
            _ => {
                let texel = self.texture.at([uv.x, uv.y]);
                last = Some((uv, texel));
                texel
            }
        };
        self.triangles = Vec::with_capacity(self.corners.len());
        self.triangles
            .extend(self.corners.iter().filter_map(|&[a, b, c]| {
                let corners = [corner(a)?, corner(b)?, corner(c)?];
                Triangle::new(corners, pixels_per_point, &mut texel)
            }));
    }
}

impl Triangle {
    /// `None` for one that covers nothing.
    fn new(
        of: [&Vertex; 3],
        pixels_per_point: f32,
        texel: &mut impl FnMut(Pos2) -> Color32,
    ) -> Option<Self> {
        let [a, b, c] = of.map(|v| [v.pos.x, v.pos.y].map(|at| snapped(at * pixels_per_point)));
        let mut corners = [a, b, c];
        corners.sort_by(|p, q| p[1].total_cmp(&q[1]));
        let [top, middle, bottom] = corners;
        let rows = first_from(top[1]) as u32..first_from(bottom[1]) as u32;
        let (ab, ac) = ([b[0] - a[0], b[1] - a[1]], [c[0] - a[0], c[1] - a[1]]);
        let twice = ab[0] * ac[1] - ac[0] * ab[1];
        if rows.is_empty() || twice == 0.0 || !twice.is_finite() {
            return None;
        }
        let plane = |values: [f32; 3]| {
            let (b, c) = (values[1] - values[0], values[2] - values[0]);
            let x = (b * ac[1] - c * ab[1]) / twice;
            let y = (c * ab[0] - b * ac[0]) / twice;
            let at = values[0] + x * (0.5 - a[0]) + y * (0.5 - a[1]);
            Plane { at, x, y }
        };
        let color = |k: usize, most: f32| {
            plane(of.map(|v| f32::from(v.color.to_array()[k]) / 255.0 * most))
        };
        let [first, others @ ..] = of;
        let even = others.iter().all(|v| v.color == first.color);
        let paint = if others.iter().all(|v| v.uv == first.uv) {
            let texel = texel(first.uv);
            if even {
                Paint::Flat(tinted(first.color, texel))
            } else {
                let most = texel.to_array().map(f32::from);
                Paint::Shaded([0, 1, 2, 3].map(|k| color(k, most[k])))
            }
        } else {
            Paint::Textured {
                color: [0, 1, 2, 3].map(|k| color(k, 1.0)),
                uv: [plane(of.map(|v| v.uv.x)), plane(of.map(|v| v.uv.y))],
                white: even && first.color == Color32::WHITE,
            }
        };
        let slope = |from: [f32; 2], to: [f32; 2]| (to[0] - from[0]) / (to[1] - from[1]);
        Some(Self {
            rows,
            corners,
            slopes: [
                slope(top, bottom),
                slope(top, middle),
                slope(middle, bottom),
            ],
            paint,
        })
    }

    /// The pixels of a row that it covers. Two that share an edge ask for the
    /// same place on it, so that no pixel is left out or drawn twice.
    #[inline(always)]
    fn columns(&self, y: u32) -> Range<usize> {
        let [top, middle, _] = self.corners;
        let at = y as f32 + 0.5;
        let on = |from: [f32; 2], slope: f32| from[0] + (at - from[1]) * slope;
        let long = on(top, self.slopes[0]);
        let short = if at < middle[1] {
            on(top, self.slopes[1])
        } else {
            on(middle, self.slopes[2])
        };
        first_from(long.min(short))..first_from(long.max(short))
    }
}

fn draw(pieces: &[Piece<'_>], band: &mut Band<'_>) {
    #[cfg(target_arch = "x86_64")]
    if crate::cpu::has_v3() {
        // SAFETY: the processor runs the v3 copy, as just asked.
        return unsafe { draw_v3(pieces, band) };
    }
    draw_inner(pieces, band);
}

crate::cpu::v3! {
    fn draw_v3(pieces: &[Piece<'_>], band: &mut Band<'_>) {
        draw_inner(pieces, band);
    }
}

#[inline(always)]
fn draw_inner(pieces: &[Piece<'_>], band: &mut Band<'_>) {
    let (top, count) = (band.top as u32, (band.pixels.len() / band.width) as u32);
    let mut level = Level::new();
    for piece in pieces {
        let rows = piece.rows.start.max(top)..piece.rows.end.min(top + count);
        if rows.is_empty() {
            continue;
        }
        for triangle in &piece.triangles {
            let rows = triangle.rows.start.max(rows.start)..triangle.rows.end.min(rows.end);
            for y in rows {
                let columns = triangle.columns(y);
                let start = columns.start.max(piece.columns.start);
                let end = columns.end.min(piece.columns.end);
                if start >= end {
                    continue;
                }
                let line = (y - top) as usize * band.width;
                let row = &mut band.pixels[line + start..line + end];
                let at = [start, y as usize];
                match &triangle.paint {
                    Paint::Flat(color) => flat(row, *color),
                    Paint::Shaded(color) => shaded(row, at, color),
                    Paint::Textured { color, uv, white } => {
                        let color = (!white).then_some(color);
                        piece.texture.draw(row, at, color, uv, &mut level);
                    }
                }
            }
        }
    }
}

fn packed(c: Color32) -> Pixel {
    u32::from(c.r()) << 16 | u32::from(c.g()) << 8 | u32::from(c.b())
}

fn tinted(color: Color32, texel: Color32) -> Color32 {
    let (color, by) = (color.to_array(), texel.to_array());
    let [r, g, b, a] =
        [0, 1, 2, 3].map(|k| ((u32::from(color[k]) * u32::from(by[k]) + 127) / 255) as u8);
    Color32::from_rgba_premultiplied(r, g, b, a)
}

/// All of `row` under one colour.
#[inline(always)]
fn flat(row: &mut [Pixel], color: Color32) {
    let new = packed(color);
    let left = 255 - u32::from(color.a());
    if left == 0 {
        row.fill(new);
    } else if left < 255 || new != 0 {
        for pixel in row {
            *pixel = blended(*pixel, left, new);
        }
    }
}

/// A row of a triangle that goes from colour to colour, whose first pixel is
/// at `x`, `y`.
#[inline(always)]
fn shaded(row: &mut [Pixel], at: [usize; 2], color: &[Plane; 4]) {
    let first = color.each_ref().map(|plane| plane.from(at));
    for (i, pixel) in row.iter_mut().enumerate() {
        let mut all = [0.0; 4];
        for k in 0..4 {
            all[k] = (first[k] + color[k].x * i as f32).clamp(0.0, 255.0);
        }
        *pixel = over(*pixel, all);
    }
}

/// `new` on what `left` of 255 parts are left of.
#[inline(always)]
fn blended(under: Pixel, left: u32, new: Pixel) -> Pixel {
    let part = |shift: u32| {
        let under = (under >> shift & 255) * left;
        ((under + 127) / 255 + (new >> shift & 255)).min(255) << shift
    };
    part(0) | part(8) | part(16)
}

/// Red, green, blue and alpha, each up to 255, on a pixel.
#[inline(always)]
fn over(under: Pixel, [r, g, b, a]: [f32; 4]) -> Pixel {
    let left = 1.0 - a / 255.0;
    let part = |shift: u32, new: f32| {
        let under = (under >> shift & 255) as f32;
        ((new + under * left + 0.5) as u32).min(255) << shift
    };
    part(16, r) | part(8, g) | part(0, b)
}

/// A texel, with each colour in 256 parts more.
type Mixed = [u16; 4];
type Level = Vec<Mixed>;

impl Texture {
    /// A place along a side of so many texels, in 256 parts of one, as fine as
    /// a graphics card tells them apart. A whole number of them is the middle
    /// of a texel.
    #[inline(always)]
    fn place(&self, at: f32, side: usize) -> i32 {
        let at = at * side as f32;
        if self.nearest {
            return (at as i32) << 8;
        }
        // Rounded, with nothing below zero on the way.
        ((at - 0.5) * 256.0 + 256.5) as i32 - 256
    }

    /// The colour in one place.
    fn at(&self, [u, v]: [f32; 2]) -> Color32 {
        let [width, height] = self.image.resolution();
        let (x, y) = (self.place(u, width), self.place(v, height));
        let texel = |x: i32| {
            let of = |y: i32| self.image.pixels()[within(y, height) * width + within(x, width)];
            mixed(of(y >> 8), of((y >> 8) + 1), y)
        };
        let [r, g, b, a] = between(texel(x >> 8), texel((x >> 8) + 1), x).map(|c| c as u8);
        Color32::from_rgba_premultiplied(r, g, b, a)
    }

    /// The row at this place, mixed of the two that it lies between.
    #[inline(always)]
    fn level(&self, y: i32, texels: Range<usize>, into: &mut Level) {
        let [width, height] = self.image.resolution();
        let row = |y: i32| &self.image.pixels()[within(y, height) * width..][texels.clone()];
        let both = row(y >> 8).iter().zip(row((y >> 8) + 1));
        into.clear();
        into.extend(both.map(|(above, below)| mixed(*above, *below, y)));
    }

    /// Draws a row of a triangle, whose first pixel is at `x`, `y`, in the
    /// texture's own colours if it has none.
    #[inline(always)]
    fn draw(
        &self,
        row: &mut [Pixel],
        at: [usize; 2],
        color: Option<&[Plane; 4]>,
        [u, v]: &[Plane; 2],
        level: &mut Level,
    ) {
        let [width, height] = self.image.resolution();
        let (u_from, v_from) = (u.from(at), v.from(at));
        let first = color.map(|color| color.each_ref().map(|plane| (plane.from(at), plane.x)));
        let put = |i: usize, pixel: &mut Pixel, texel: [u32; 4]| {
            let [r, g, b, a] = texel;
            let new = r << 16 | g << 8 | b;
            *pixel = match first {
                _ if a == 0 && new == 0 => return,
                None if a == 255 => new,
                None => blended(*pixel, 255 - a, new),
                Some(first) => {
                    let mut all = [0.0; 4];
                    for k in 0..4 {
                        let (first, more) = first[k];
                        all[k] = (first + more * i as f32).clamp(0.0, 1.0) * texel[k] as f32;
                    }
                    over(*pixel, all)
                }
            };
        };
        // At a slant, as letters may be.
        if v.x != 0.0 {
            for (i, pixel) in row.iter_mut().enumerate() {
                let texel = self.at([u_from + u.x * i as f32, v_from + v.x * i as f32]);
                put(i, pixel, texel.to_array().map(u32::from));
            }
            return;
        }
        let place = |i: usize| self.place(u_from + u.x * i as f32, width);
        let last = row.len() - 1;
        let ends = [place(0), place(last)];
        let start = within(ends[0].min(ends[1]) >> 8, width);
        let end = within((ends[0].max(ends[1]) >> 8) + 1, width);
        self.level(self.place(v_from, height), start..end + 1, level);
        // A texel to a pixel, as pictures made for their place have, and
        // letters.
        if ends[0] >= 0 && ends[0] & 255 == 0 && ends[1] - ends[0] == (last as i32) << 8 {
            for (i, (pixel, texel)) in row.iter_mut().zip(level.iter()).enumerate() {
                put(i, pixel, texel.map(|c| (u32::from(c) + 128) >> 8));
            }
            return;
        }
        for (i, pixel) in row.iter_mut().enumerate() {
            let x = place(i);
            let texel = |x: i32| level[within(x, width) - start];
            put(i, pixel, between(texel(x >> 8), texel((x >> 8) + 1), x));
        }
    }
}

/// The nearest there is on a side of so many.
#[inline(always)]
fn within(at: i32, side: usize) -> usize {
    (at.max(0) as usize).min(side.saturating_sub(1))
}

/// The colour between a texel and the one below it, by how many 256 parts `y`
/// is past the first.
#[inline(always)]
fn mixed(above: Color32, below: Color32, y: i32) -> Mixed {
    let (above, below, part) = (above.to_array(), below.to_array(), (y & 255) as u16);
    let mut all = [0; 4];
    for k in 0..4 {
        all[k] = u16::from(above[k]) * (256 - part) + u16::from(below[k]) * part;
    }
    all
}

/// The same for two side by side, each colour up to 255 again.
#[inline(always)]
fn between(left: Mixed, right: Mixed, x: i32) -> [u32; 4] {
    let part = (x & 255) as u32;
    let mut all = [0; 4];
    for k in 0..4 {
        let both = u32::from(left[k]) * (256 - part) + u32::from(right[k]) * part;
        all[k] = (both + (1 << 15)) >> 16;
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::epaint::{ImageDelta, Mesh};
    use eframe::egui::{Rect, TextureOptions, pos2, vec2};

    const FONT: TextureId = TextureId::Managed(0);

    fn canvas(image: ColorImage, options: TextureOptions) -> Canvas {
        let mut canvas = Canvas::default();
        let mut delta = TexturesDelta::default();
        delta.push(FONT, ImageDelta::full(image, options));
        canvas.draw(&delta, &[], 1.0, [0, 0], Color32::BLACK);
        delta.clear();
        canvas
    }

    fn drawn(canvas: &mut Canvas, mesh: Mesh, size: [usize; 2]) -> &[Pixel] {
        canvas.draw(
            &TexturesDelta::default(),
            &whole(mesh),
            1.0,
            size,
            Color32::BLACK,
        )
    }

    fn white() -> Canvas {
        canvas(
            ColorImage::filled([4, 4], Color32::WHITE),
            TextureOptions::LINEAR,
        )
    }

    fn whole(mesh: Mesh) -> Vec<ClippedPrimitive> {
        vec![ClippedPrimitive {
            clip_rect: Rect::EVERYTHING,
            primitive: Primitive::Mesh(mesh),
        }]
    }

    fn corner(at: Pos2, color: Color32) -> Vertex {
        Vertex {
            pos: at,
            uv: pos2(0.5, 0.5),
            color,
        }
    }

    /// Numbers without a pattern, the same each time.
    fn numbers() -> impl FnMut(f32) -> f32 {
        let mut state = 1u32;
        move |up_to| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as f32 / (1 << 24) as f32 * up_to
        }
    }

    fn apart(a: Pixel, b: Pixel) -> u32 {
        let part = |of: Pixel, shift: u32| of >> shift & 255;
        (0..3)
            .map(|k| part(a, 8 * k).abs_diff(part(b, 8 * k)))
            .max()
            .unwrap()
    }

    #[test]
    fn triangles_that_meet_leave_no_pixel_out_and_draw_none_twice() {
        let mut next = numbers();
        // A grid with its inner corners moved about, though never so far that
        // one triangle lies on another.
        let (across, size) = (12, 97.0);
        let half = Color32::from_rgba_premultiplied(40, 80, 120, 128);
        let mut mesh = Mesh::with_texture(FONT);
        for y in 0..=across {
            for x in 0..=across {
                let mut place = |i: usize| {
                    let step = size / across as f32;
                    let off = if i == 0 || i == across {
                        0.0
                    } else {
                        next(step * 0.4) - step * 0.2
                    };
                    i as f32 * step + off
                };
                let at = pos2(place(x), place(y));
                mesh.vertices.push(corner(at, half));
            }
        }
        let across = across as u32;
        for i in (0..across * (across + 1)).filter(|i| i % (across + 1) != across) {
            let below = i + across + 1;
            mesh.add_triangle(i, i + 1, below);
            mesh.add_triangle(i + 1, below, below + 1);
        }
        let mut canvas = white();
        let drawn = drawn(&mut canvas, mesh, [97, 97]);
        assert!(drawn.iter().all(|p| *p == packed(half)));
    }

    #[test]
    fn a_texture_shown_as_large_as_it_is_comes_out_as_it_is() {
        let mut next = numbers();
        let pixels: Vec<Color32> = (0..60 * 40)
            .map(|_| Color32::from_rgb(next(255.0) as u8, next(255.0) as u8, next(255.0) as u8))
            .collect();
        let mut canvas = canvas(
            ColorImage::new([60, 40], pixels.clone()),
            TextureOptions::LINEAR,
        );
        let mut mesh = Mesh::with_texture(FONT);
        let place = Rect::from_min_size(pos2(7.0, 5.0), vec2(60.0, 40.0));
        let all = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
        mesh.add_rect_with_uv(place, all, Color32::WHITE);
        let drawn = drawn(&mut canvas, mesh, [80, 60]);
        for (i, color) in pixels.iter().enumerate() {
            let at = (i / 60 + 5) * 80 + i % 60 + 7;
            assert!(apart(drawn[at], packed(*color)) <= 1, "pixel {i}");
        }
        assert_eq!(drawn.iter().filter(|p| **p == 0).count(), 80 * 60 - 60 * 40);
    }

    #[test]
    fn a_part_of_a_texture_changes_nothing_but_that_part() {
        let grey = Color32::from_gray(90);
        let mut canvas = canvas(ColorImage::filled([8, 8], grey), TextureOptions::NEAREST);
        let mut delta = TexturesDelta::default();
        let part = ColorImage::filled([3, 2], Color32::RED);
        delta.push(
            FONT,
            ImageDelta::partial([4, 5], part, TextureOptions::NEAREST),
        );
        let mut mesh = Mesh::with_texture(FONT);
        let all = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
        mesh.add_rect_with_uv(all * 8.0, all, Color32::WHITE);
        let drawn = canvas.draw(&delta, &whole(mesh), 1.0, [8, 8], Color32::BLACK);
        delta.clear();
        for (i, pixel) in drawn.iter().enumerate() {
            let inside = (4..7).contains(&(i % 8)) && (5..7).contains(&(i / 8));
            assert_eq!(*pixel, packed(if inside { Color32::RED } else { grey }));
        }
    }

    #[test]
    fn colours_between_corners_are_what_lies_between() {
        let mut next = numbers();
        let mut canvas = white();
        for _ in 0..200 {
            let mut place = || pos2(next(64.0), next(64.0));
            let at = [place(), place(), place()];
            let colors = [0, 1, 2].map(|_| {
                let mut part = || next(255.0) as u8;
                Color32::from_rgb(part(), part(), part())
            });
            let mut mesh = Mesh::with_texture(FONT);
            for (at, color) in at.iter().zip(colors) {
                mesh.vertices.push(corner(*at, color));
            }
            mesh.add_triangle(0, 1, 2);
            let drawn = drawn(&mut canvas, mesh, [64, 64]);
            let [a, b, c] = at.map(|p| [snapped(p.x), snapped(p.y)].map(f64::from));
            let cross = |p: [f64; 2], q: [f64; 2], r: [f64; 2]| {
                (q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0])
            };
            let all = cross(a, b, c);
            for (i, pixel) in drawn.iter().enumerate() {
                let p = [(i % 64) as f64 + 0.5, (i / 64) as f64 + 0.5];
                let parts = [cross(b, c, p), cross(c, a, p), cross(a, b, p)].map(|part| part / all);
                // Those right on an edge may go either way.
                if parts.iter().any(|part| part.abs() < 1e-3) {
                    continue;
                }
                if parts.iter().any(|part| *part < 0.0) {
                    assert_eq!(*pixel, 0);
                    continue;
                }
                let part = |k: usize| {
                    let of = colors.iter().zip(parts);
                    let all: f64 = of.map(|(c, part)| f64::from(c.to_array()[k]) * part).sum();
                    all.round() as u8
                };
                let expected = Color32::from_rgb(part(0), part(1), part(2));
                assert!(apart(*pixel, packed(expected)) <= 1);
            }
        }
    }

    #[test]
    fn nothing_is_drawn_outside_the_clip() {
        let mut canvas = white();
        let mut mesh = Mesh::with_texture(FONT);
        let all = Rect::from_min_size(Pos2::ZERO, vec2(50.0, 50.0));
        mesh.add_rect_with_uv(
            all,
            Rect::from_min_max(pos2(0.5, 0.5), pos2(0.5, 0.5)),
            Color32::WHITE,
        );
        let mut primitives = whole(mesh);
        primitives[0].clip_rect = Rect::from_min_max(pos2(-3.0, 4.0), pos2(9.6, 200.0));
        let none = TexturesDelta::default();
        let drawn = canvas.draw(&none, &primitives, 2.0, [40, 30], Color32::BLACK);
        for (i, pixel) in drawn.iter().enumerate() {
            let inside = i % 40 < 19 && i / 40 >= 8;
            assert_eq!(*pixel != 0, inside, "{}, {}", i % 40, i / 40);
        }
    }
}
