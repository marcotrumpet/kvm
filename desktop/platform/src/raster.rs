//! Draws what egui asks for into plain pixels, without OpenGL: the Settings window has to
//! open wherever the app runs, and a graphics driver isn't a given.

use std::collections::HashMap;

use egui::epaint::{ClippedPrimitive, Mesh, Primitive, Vertex};
use egui::{Color32, ImageData, TextureId, TexturesDelta};

struct Texture {
    width: usize,
    height: usize,
    pixels: Vec<Color32>,
}

/// BGRX pixels, and the textures (letters, mostly) they are drawn from.
#[derive(Default)]
pub struct Raster {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
    textures: HashMap<TextureId, Texture>,
}

/// Part of the picture, in pixels: left, top, right, bottom (the last two not included).
#[derive(Clone, Copy)]
struct Area(i32, i32, i32, i32);

impl Raster {
    pub fn resize(&mut self, width: usize, height: usize) {
        (self.width, self.height) = (width, height);
        self.data = vec![0; width * height * 4];
    }

    /// One frame: over the whole picture.
    pub fn draw(&mut self, primitives: &[ClippedPrimitive], mut textures: TexturesDelta, scale: f32, background: Color32) {
        for (id, deltas) in textures.set.drain() {
            for delta in deltas {
                self.set_texture(id, &delta.image, delta.pos);
            }
        }
        for pixel in self.data.chunks_exact_mut(4) {
            pixel.copy_from_slice(&[background.b(), background.g(), background.r(), 255]);
        }
        for ClippedPrimitive { clip_rect, primitive } in primitives {
            let Primitive::Mesh(mesh) = primitive else { continue }; // nothing else is used
            let edge = |v: f32, max: usize| (v * scale).round().clamp(0.0, max as f32) as i32;
            let clip = Area(
                edge(clip_rect.min.x, self.width),
                edge(clip_rect.min.y, self.height),
                edge(clip_rect.max.x, self.width),
                edge(clip_rect.max.y, self.height),
            );
            self.mesh(mesh, clip, scale);
        }
        for id in textures.free.drain() {
            self.textures.remove(&id);
        }
    }

    fn set_texture(&mut self, id: TextureId, image: &ImageData, at: Option<[usize; 2]>) {
        let ImageData::Color(image) = image;
        let [w, h] = image.resolution();
        match at {
            None => {
                self.textures.insert(id, Texture { width: w, height: h, pixels: image.pixels().to_vec() });
            }
            Some([left, top]) => {
                let Some(texture) = self.textures.get_mut(&id) else { return };
                if left + w > texture.width || top + h > texture.height {
                    return;
                }
                for y in 0..h {
                    let to = (top + y) * texture.width + left;
                    texture.pixels[to..to + w].copy_from_slice(&image.pixels()[y * w..(y + 1) * w]);
                }
            }
        }
    }

    fn mesh(&mut self, mesh: &Mesh, clip: Area, scale: f32) {
        let Some(texture) = self.textures.get(&mesh.texture_id) else { return };
        for corners in mesh.indices.chunks_exact(3) {
            let [a, b, c] = [0, 1, 2].map(|i| &mesh.vertices[corners[i] as usize]);
            triangle(&mut self.data, self.width, texture, clip, scale, [a, b, c]);
        }
    }
}

/// Fills the pixels whose centers are in the triangle. One on an edge two triangles share
/// belongs to one of them only, or see-through shapes would show the seam.
fn triangle(data: &mut [u8], stride: usize, texture: &Texture, clip: Area, scale: f32, v: [&Vertex; 3]) {
    let at = |v: &Vertex| (v.pos.x * scale, v.pos.y * scale);
    let (p0, mut p1, mut p2) = (at(v[0]), at(v[1]), at(v[2]));
    let (v0, mut v1, mut v2) = (v[0], v[1], v[2]);
    let mut area = (p1.0 - p0.0) * (p2.1 - p0.1) - (p1.1 - p0.1) * (p2.0 - p0.0);
    if area == 0.0 || !area.is_finite() {
        return;
    }
    if area < 0.0 {
        std::mem::swap(&mut p1, &mut p2);
        std::mem::swap(&mut v1, &mut v2);
        area = -area;
    }
    let low = |a: f32, b: f32, c: f32| (a.min(b).min(c) - 0.5).floor().clamp(-1e6, 1e6) as i32;
    let high = |a: f32, b: f32, c: f32| (a.max(b).max(c) + 0.5).ceil().clamp(-1e6, 1e6) as i32;
    let (left, right) = (low(p0.0, p1.0, p2.0).max(clip.0), high(p0.0, p1.0, p2.0).min(clip.2));
    let (top, bottom) = (low(p0.1, p1.1, p2.1).max(clip.1), high(p0.1, p1.1, p2.1).min(clip.3));
    if left >= right || top >= bottom {
        return;
    }

    // Each edge's function is positive inside; it changes by a constant from pixel to pixel.
    let edge = |a: (f32, f32), b: (f32, f32)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let start = dx * (top as f32 + 0.5 - a.1) - dy * (left as f32 + 0.5 - a.0);
        let owns = dy < 0.0 || (dy == 0.0 && dx > 0.0); // the pixels right on it
        (start, -dy, dx, owns)
    };
    let edges = [edge(p1, p2), edge(p2, p0), edge(p0, p1)];
    let plain = v0.color == v1.color && v1.color == v2.color;
    let one_texel = v0.uv == v1.uv && v1.uv == v2.uv;
    let texel = |u: f32, v: f32| {
        let x = ((u * texture.width as f32) as usize).min(texture.width - 1);
        let y = ((v * texture.height as f32) as usize).min(texture.height - 1);
        texture.pixels[y * texture.width + x]
    };
    let fixed = (plain && one_texel).then(|| multiply(v0.color.to_array(), texel(v0.uv.x, v0.uv.y)));

    // Most of the window is plain: that needn't be worked out pixel by pixel.
    let solid = fixed.filter(|c| c[3] == 255).map(|[r, g, b, _]| [b, g, r, 255]);
    for y in top..bottom {
        let row = (y - top) as f32;
        let starts = edges.map(|(start, _, down, _)| start + down * row);
        // Where the row is in the triangle, give or take a pixel.
        let (mut from, mut to) = (0.0f32, (right - left) as f32);
        for (start, (_, across, _, _)) in starts.iter().zip(&edges) {
            let crossing = -start / across;
            if *across > 0.0 {
                from = from.max(crossing);
            } else if *across < 0.0 {
                to = to.min(crossing);
            } else if *start < 0.0 {
                to = -2.0;
            }
        }
        // (A side that is almost level crosses the row anywhere, however far away.)
        let across = (right - left) as f32;
        (from, to) = (from.clamp(0.0, across), to.clamp(-2.0, across));
        let (first, last) = (left + (from - 1.0).max(0.0) as i32, right.min(left + (to + 2.0).max(0.0) as i32));
        let (inner, outer) = (left + from as i32 + 2, left + to.max(0.0) as i32 - 1);
        let line = &mut data[y as usize * stride * 4..][..stride * 4];
        let mut x = first;
        while x < last {
            if x == inner && inner < outer && let Some(color) = solid {
                for pixel in line[inner as usize * 4..outer as usize * 4].chunks_exact_mut(4) {
                    pixel.copy_from_slice(&color);
                }
                x = outer;
                continue;
            }
            let along = (x - left) as f32;
            let w: [f32; 3] = std::array::from_fn(|i| starts[i] + edges[i].1 * along);
            if (0..3).all(|i| w[i] > 0.0 || (w[i] == 0.0 && edges[i].3)) {
                let color = fixed.unwrap_or_else(|| {
                    let [a, b, c] = w.map(|w| w / area);
                    let color = if plain {
                        v0.color.to_array()
                    } else {
                        let (c0, c1, c2) = (v0.color.to_array(), v1.color.to_array(), v2.color.to_array());
                        std::array::from_fn(|i| (c0[i] as f32 * a + c1[i] as f32 * b + c2[i] as f32 * c + 0.5) as u8)
                    };
                    multiply(color, texel(v0.uv.x * a + v1.uv.x * b + v2.uv.x * c, v0.uv.y * a + v1.uv.y * b + v2.uv.y * c))
                });
                blend(&mut line[x as usize * 4..][..4], color);
            }
            x += 1;
        }
    }
}

fn multiply(color: [u8; 4], texel: Color32) -> [u8; 4] {
    if texel == Color32::WHITE {
        return color;
    }
    let texel = texel.to_array();
    std::array::from_fn(|i| ((color[i] as u32 * texel[i] as u32 + 127) / 255) as u8)
}

/// `color` has its alpha multiplied in already.
fn blend(under: &mut [u8], [r, g, b, a]: [u8; 4]) {
    for (under, over) in under.iter_mut().zip([b, g, r]) {
        *under = (over as u32 + (*under as u32 * (255 - a as u32) + 127) / 255).min(255) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Pos2, Rect, pos2};

    fn picture(mesh: Mesh, clip: Rect, scale: f32) -> Raster {
        let mut raster = Raster::default();
        raster.resize(20, 20);
        raster.textures.insert(TextureId::default(), Texture { width: 1, height: 1, pixels: vec![Color32::WHITE] });
        let primitives = [ClippedPrimitive { clip_rect: clip, primitive: Primitive::Mesh(mesh) }];
        raster.draw(&primitives, TexturesDelta::default(), scale, Color32::BLACK);
        raster
    }

    fn red(raster: &Raster) -> Vec<u8> {
        raster.data.chunks(4).map(|p| p[2]).collect()
    }

    /// Two triangles make each rectangle: every pixel is painted once, also along the seam.
    #[test]
    fn see_through_shapes_show_no_seam() {
        let mut mesh = Mesh::default();
        mesh.add_colored_rect(Rect::from_min_max(pos2(2.0, 3.0), pos2(9.0, 8.0)), Color32::from_rgba_premultiplied(100, 0, 0, 100));
        let red = red(&picture(mesh, Rect::EVERYTHING, 1.0));
        for (i, value) in red.iter().enumerate() {
            let inside = (2..9).contains(&(i % 20)) && (3..8).contains(&(i / 20));
            assert_eq!(*value, if inside { 100 } else { 0 }, "at {},{}", i % 20, i / 20);
        }
    }

    /// The quick way of filling paints the same pixels as looking at each one does.
    #[test]
    fn plain_triangles_cover_what_they_should() {
        let corners = [(1.3, 2.1), (18.7, 0.4), (9.2, 19.6), (0.0, 0.0), (20.0, 10.0), (4.5, 4.5)];
        for i in 0..corners.len() {
            for j in 0..corners.len() {
                for k in 0..corners.len() {
                    let points = [corners[i], corners[j], corners[k]];
                    let mut mesh = Mesh::default();
                    for (x, y) in points {
                        mesh.colored_vertex(pos2(x, y), Color32::RED);
                    }
                    mesh.add_triangle(0, 1, 2);
                    let side = |a: (f32, f32), b: (f32, f32), x: f32, y: f32| (b.0 - a.0) * (y - a.1) - (b.1 - a.1) * (x - a.0);
                    let red = red(&picture(mesh, Rect::EVERYTHING, 1.0));
                    for (n, value) in red.iter().enumerate() {
                        let (x, y) = ((n % 20) as f32 + 0.5, (n / 20) as f32 + 0.5);
                        let sides = [(0, 1), (1, 2), (2, 0)].map(|(a, b)| side(points[a], points[b], x, y));
                        if sides.iter().any(|s| s.abs() < 0.01) {
                            continue; // on an edge
                        }
                        let inside = sides.iter().all(|s| *s > 0.0) || sides.iter().all(|s| *s < 0.0);
                        assert_eq!(*value == 255, inside, "{points:?} at {x},{y}");
                    }
                }
            }
        }
    }

    /// Sides that are almost level or upright, and corners far away.
    #[test]
    fn extreme_triangles_are_drawn_too() {
        for tilt in [1e-6, -1e-6, 1e-4, -1e-4, 0.0] {
            for far in [30.0, 1e5, 1e9] {
                for points in [
                    [(5.0, 5.0), (far, 5.0 + tilt), (5.0, 15.0)],
                    [(5.0, 5.0), (5.0 + tilt, far), (15.0, 5.0)],
                    [(-far, 5.0), (far, 5.0 + tilt), (6.0, far)],
                ] {
                    let mut mesh = Mesh::default();
                    for (x, y) in points {
                        mesh.colored_vertex(pos2(x, y), Color32::RED);
                    }
                    mesh.add_triangle(0, 1, 2);
                    let red = red(&picture(mesh, Rect::from_min_max(pos2(3.0, 0.0), pos2(20.0, 20.0)), 1.0));
                    assert_eq!((red[7 * 20 + 6], red[2 * 20 + 10]), (255, 0), "{points:?}");
                }
            }
        }
    }

    #[test]
    fn nothing_is_drawn_outside_the_clip() {
        let mut mesh = Mesh::default();
        mesh.add_colored_rect(Rect::from_min_max(Pos2::ZERO, pos2(100.0, 100.0)), Color32::RED);
        let red = red(&picture(mesh, Rect::from_min_max(pos2(1.0, 1.0), pos2(3.0, 4.0)), 2.0));
        assert_eq!(red.iter().filter(|v| **v == 255).count(), 4 * 6);
        assert_eq!((red[2 * 20 + 2], red[20 + 2]), (255, 0));
    }
}
