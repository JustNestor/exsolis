//! CPU isometric previews for `<img src="block#namespace:name">`.
//!
//! A 48x48 RGBA rasterization of the block's [`BakedModel`] quads (tris from
//! non-quad sources are ignored): each needed texture PNG is loaded from the
//! MC pack, corners are projected with classic 2:1 isometric, quads are
//! painter-sorted by depth and rasterized as two triangles with
//! nearest-neighbor texture sampling. Faces pointing away from the viewer
//! are culled; quads whose texture file is missing are skipped.

use std::cell::RefCell;
use rustc_hash::FxHashMap as HashMap;
use std::path::{Path, PathBuf};

thread_local! {
    /// Decoded preview textures shared across `decode_block` calls (the
    /// per-call cache only dedups within one icon). Keyed by
    /// `"<pack_dir>|<texture key>"`; cleared wholesale past the cap.
    static PREVIEW_TEXTURE_CACHE: RefCell<HashMap<String, (u32, u32, Vec<u8>)>> =
        RefCell::new(HashMap::default());
}

use bevy_log::debug;
use image::GenericImageView;

use crate::loader::McAssets;
use crate::loader::baked::{BakedModel, BakedQuad, BakedTri};
use crate::ui::img_assets::DecodedImage;

/// Fixed preview size advertised by `probe_size` and produced here.
pub const PREVIEW_SIZE: u32 = 48;

/// Viewer direction in block space (camera sits at +x/+y/+z looking back at
/// the origin). Faces with `dot(normal, VIEW) <= 0` are culled, except quads
/// with no cull direction (crosses, plants), which always draw.
const VIEW: [f32; 3] = [1.0, 1.0, 1.0];
const COS30: f32 = 0.8660254;
const SIN30: f32 = 0.5;
/// Source texels with alpha below this are treated as cutout holes.
const ALPHA_CUTOFF: u8 = 128;

/// Resolver mapping: a baked texture key (`minecraft/block/stone`) is
/// `<namespace>/<rest>`, loaded from
/// `<pack_dir>/assets/<namespace>/textures/<rest>.png`.
///
/// Quirk: some baked keys double the `block/` segment (stone's model names
/// its texture `minecraft:block/stone`, and normalization prepends another
/// `block/` → `minecraft/block/block/stone`). When the literal path misses,
/// one doubled `block/block/` is collapsed and retried, so previews resolve
/// the same file the key names.
pub fn texture_path_for(pack_dir: &Path, key: &str) -> Option<PathBuf> {
    let (namespace, rest) = key.split_once('/')?;
    if namespace.is_empty() || rest.is_empty() {
        return None;
    }
    let base = pack_dir.join("assets").join(namespace).join("textures");
    for candidate in [
        base.join(format!("{rest}.png")),
        base.join(format!("{}.png", rest.replace("block/block/", "block/"))),
    ] {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Flat item icon for `<img src="item#namespace:name">`: the `layer0`
/// texture blitted 1:1 (nearest) into 48x48, no isometric projection.
pub fn decode_item(
    name: &str,
    pack_dir: &Path,
    item_icons: &HashMap<String, String>,
) -> Result<DecodedImage, String> {
    let tex_key = item_icons
        .get(name)
        .ok_or_else(|| format!("no item icon for `{name}`"))?;
    let path = texture_path_for(pack_dir, tex_key)
        .ok_or_else(|| format!("no texture path for `{tex_key}`"))?;
    let img = image::open(path)
        .map_err(|e| format!("item texture open failed: {e}"))?
        .into_rgba8();
    let (w, h) = (img.width().max(1), img.height().max(1));
    let size = PREVIEW_SIZE as usize;
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let sx = (x as u32 * w / size as u32).min(w - 1);
            let sy = (y as u32 * h / size as u32).min(h - 1);
            let p = img.get_pixel(sx, sy).0;
            let o = (y * size + x) * 4;
            rgba[o..o + 4].copy_from_slice(&p);
        }
    }
    if rgba.chunks_exact(4).all(|p| p[3] == 0) {
        return Err(format!("item icon `{name}` is fully transparent"));
    }
    Ok(DecodedImage {
        width: PREVIEW_SIZE,
        height: PREVIEW_SIZE,
        rgba,
    })
}
///
/// `baked` is the full baked-model map (legacy `exsolis:*` names fall back
/// to their MC look-alikes, same as the mesher). Errors when the model is
/// missing, has no quads, or no pixel could be drawn.
pub fn decode_block(
    name: &str,
    baked: &HashMap<String, BakedModel>,
    pack_dir: &Path,
    embedded: &HashMap<String, (u32, u32, Vec<u8>)>,
) -> Result<DecodedImage, String> {
    let Some(model) = McAssets::model_for_baked(baked, name) else {
        return Err(format!("no baked model for `{name}`"));
    };
    if model.quads.is_empty() && model.tris.is_empty() {
        return Err(format!("`{name}` has no geometry to preview"));
    }
    // Cache decoded PNGs for the duration of this call; a cube reuses one
    // texture across all six faces.
    let mut tex_cache: HashMap<String, (u32, u32, Vec<u8>)> = HashMap::default();
    let mut missing_logged = false;

    // Project every kept corner so the whole model fits the 48x48 box.
    // Quads (MC/bbmodel cubes) and tris (bbmodel/OBJ meshes) both draw;
    // face-visibility culling applies to quads only (tris are usually
    // already the visible shell).
    let mut kept: Vec<&BakedQuad> = Vec::new();
    let mut kept_tris: Vec<&BakedTri> = Vec::new();
    let mut min = [f32::INFINITY; 2];
    let mut max = [f32::NEG_INFINITY; 2];
    for quad in &model.quads {
        if !is_visible(quad) {
            continue;
        }
        let tex = load_preview_texture(&mut tex_cache, &quad.texture, pack_dir, embedded);
        let Some((tw, th, _)) = tex else {
            if !missing_logged {
                bevy_log::warn!(
                    "block preview `{name}`: cannot load texture `{}`; skipping quads",
                    quad.texture
                );
                missing_logged = true;
            }
            continue;
        };
        let _ = (tw, th);
        kept.push(quad);
        for c in &quad.corners {
            let (sx, sy) = project(c);
            min[0] = min[0].min(sx);
            min[1] = min[1].min(sy);
            max[0] = max[0].max(sx);
            max[1] = max[1].max(sy);
        }
    }
    for tri in &model.tris {
        let tex = load_preview_texture(&mut tex_cache, &tri.texture, pack_dir, embedded);
        if tex.is_none() {
            if !missing_logged {
                bevy_log::warn!(
                    "block preview `{name}`: cannot load texture `{}`; skipping tris",
                    tri.texture
                );
                missing_logged = true;
            }
            continue;
        }
        kept_tris.push(tri);
        for v in &tri.verts {
            let (sx, sy) = project(v);
            min[0] = min[0].min(sx);
            min[1] = min[1].min(sy);
            max[0] = max[0].max(sx);
            max[1] = max[1].max(sy);
        }
    }
    if kept.is_empty() && kept_tris.is_empty() {
        return Err(format!("nothing to preview for `{name}`"));
    }

    let span_x = (max[0] - min[0]).max(1e-6);
    let span_y = (max[1] - min[1]).max(1e-6);
    let pad = 3.0f32;
    let scale = ((PREVIEW_SIZE as f32 - 2.0 * pad) / span_x)
        .min((PREVIEW_SIZE as f32 - 2.0 * pad) / span_y);
    let origin = centered_preview_origin(min, [span_x, span_y], scale);
    let map = |sx: f32, sy: f32| -> (f32, f32) {
        // Keep the projected vertical direction (no flip: flipping here is
        // what turned every icon upside down) while centering the bounds.
        (origin[0] + sx * scale, origin[1] + sy * scale)
    };

    // Painter order: far quads first, near quads overdraw them. The z-buffer
    // below makes the order mostly redundant, but it keeps coplanar seams
    // deterministic.
    kept.sort_by(|a, b| {
        depth_of(a)
            .partial_cmp(&depth_of(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let size = PREVIEW_SIZE as usize;
    let mut rgba = vec![0u8; size * size * 4];
    let mut zbuf = vec![f32::NEG_INFINITY; size * size];
    for quad in kept {
        let shade = shade_for(&quad.normal);
        let Some((tw, th, px)) = tex_cache.get(&quad.texture).cloned() else {
            continue;
        };
        // Grayscale tintindex faces (grass, foliage) get the biome tint,
        // same as the world upload.
        let mut owned;
        let px = if quad.tinted {
            owned = px.clone();
            crate::loader::apply_biome_tint(&mut owned);
            &owned
        } else {
            &px
        };
        let pts: Vec<(f32, f32, f32, f32, f32)> = quad
            .corners
            .iter()
            .zip(quad.uvs.iter())
            .map(|(c, uv)| {
                let (sx, sy) = map(project(c).0, project(c).1);
                (sx, sy, c[0] + c[1] + c[2], uv[0], uv[1])
            })
            .collect();
        for tri in [(0, 1, 2), (0, 2, 3)] {
            draw_tri(
                &pts[tri.0],
                &pts[tri.1],
                &pts[tri.2],
                tw,
                th,
                px,
                shade,
                &mut rgba,
                &mut zbuf,
            );
        }
    }
    for tri in kept_tris {
        let shade = shade_for(&tri.normal);
        let Some((tw, th, px)) = tex_cache.get(&tri.texture).cloned() else {
            continue;
        };
        // bbmodel bakes carry no tint flags yet; tris draw untinted.
        let px = &px;
        let pts: Vec<(f32, f32, f32, f32, f32)> = tri
            .verts
            .iter()
            .zip(tri.uvs.iter())
            .map(|(v, uv)| {
                let (sx, sy) = map(project(v).0, project(v).1);
                (sx, sy, v[0] + v[1] + v[2], uv[0], uv[1])
            })
            .collect();
        draw_tri(
            &pts[0], &pts[1], &pts[2], tw, th, px, shade, &mut rgba, &mut zbuf,
        );
    }

    let opaque = rgba.chunks_exact(4).filter(|p| p[3] > 0).count();
    if opaque == 0 {
        return Err(format!("nothing to preview for `{name}`"));
    }
    Ok(DecodedImage {
        width: PREVIEW_SIZE,
        height: PREVIEW_SIZE,
        rgba,
    })
}

fn centered_preview_origin(min: [f32; 2], span: [f32; 2], scale: f32) -> [f32; 2] {
    [
        (PREVIEW_SIZE as f32 - span[0] * scale) * 0.5 - min[0] * scale,
        (PREVIEW_SIZE as f32 - span[1] * scale) * 0.5 - min[1] * scale,
    ]
}

fn is_visible(quad: &BakedQuad) -> bool {
    if quad.cull.is_none() {
        return true;
    }
    quad.normal[0] * VIEW[0] + quad.normal[1] * VIEW[1] + quad.normal[2] * VIEW[2] > 0.0
}

/// Larger = nearer the viewer (front-top wins over back-bottom).
fn depth_of(quad: &BakedQuad) -> f32 {
    let (mut xyz, mut y) = (0.0f32, 0.0f32);
    for c in &quad.corners {
        xyz += c[0] + c[2];
        y += c[1];
    }
    xyz / 4.0 + y / 4.0
}

fn shade_for(normal: &[f32; 3]) -> f32 {
    if normal[1] > 0.5 {
        1.0
    } else if normal[1] < -0.5 {
        0.55
    } else if normal[0].abs() > 0.5 {
        0.8
    } else if normal[2].abs() > 0.5 {
        0.7
    } else {
        0.85
    }
}

fn project(c: &[f32; 3]) -> (f32, f32) {
    ((c[0] - c[2]) * COS30, (c[0] + c[2]) * SIN30 - c[1])
}

/// Resolve preview pixels: embedded bbmodel textures first, then the MC
/// pack files. Results land in the per-call cache the draw loops read.
fn load_preview_texture(
    cache: &mut HashMap<String, (u32, u32, Vec<u8>)>,
    key: &str,
    pack_dir: &Path,
    embedded: &HashMap<String, (u32, u32, Vec<u8>)>,
) -> Option<(u32, u32, Vec<u8>)> {
    let global_key = format!("{}|{key}", pack_dir.display());
    if let Some(hit) = PREVIEW_TEXTURE_CACHE.with(|c| c.borrow().get(&global_key).cloned()) {
        cache.insert(key.to_string(), hit.clone());
        return Some(hit);
    }
    let loaded = load_preview_texture_uncached(cache, key, pack_dir, embedded);
    if let Some(entry) = &loaded {
        PREVIEW_TEXTURE_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            if c.len() > 8192 {
                c.clear();
            }
            c.insert(global_key, entry.clone());
        });
    }
    loaded
}

fn load_preview_texture_uncached(
    cache: &mut HashMap<String, (u32, u32, Vec<u8>)>,
    key: &str,
    pack_dir: &Path,
    embedded: &HashMap<String, (u32, u32, Vec<u8>)>,
) -> Option<(u32, u32, Vec<u8>)> {
    if let Some(hit) = embedded.get(key) {
        cache.insert(key.to_string(), hit.clone());
        return Some(hit.clone());
    }
    let path = texture_path_for(pack_dir, key)?;
    load_texture(cache, key, &path)
}

fn load_texture(
    cache: &mut HashMap<String, (u32, u32, Vec<u8>)>,
    key: &str,
    path: &Path,
) -> Option<(u32, u32, Vec<u8>)> {
    if let Some(hit) = cache.get(key) {
        return Some(hit.clone());
    }
    let img = image::open(path).ok()?.into_rgba8();
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return None;
    }
    let entry = (w, h, img.into_raw());
    cache.insert(key.to_owned(), entry.clone());
    Some(entry)
}

type Vert = (f32, f32, f32, f32, f32); // (x, y, depth, u, v)

#[allow(clippy::too_many_arguments)]
fn draw_tri(
    a: &Vert,
    b: &Vert,
    c: &Vert,
    tw: u32,
    th: u32,
    px: &[u8],
    shade: f32,
    rgba: &mut [u8],
    zbuf: &mut [f32],
) {
    let size = PREVIEW_SIZE as i32;
    let min_x = (a.0.min(b.0).min(c.0).floor() as i32).clamp(0, size - 1);
    let max_x = (a.0.max(b.0).max(c.0).ceil() as i32).clamp(0, size - 1);
    let min_y = (a.1.min(b.1).min(c.1).floor() as i32).clamp(0, size - 1);
    let max_y = (a.1.max(b.1).max(c.1).ceil() as i32).clamp(0, size - 1);
    let denom = (b.1 - c.1) * (a.0 - c.0) + (c.0 - b.0) * (a.1 - c.1);
    if denom.abs() < 1e-9 {
        return;
    }
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let px_ = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let w1 = ((b.1 - c.1) * (px_ - c.0) + (c.0 - b.0) * (py - c.1)) / denom;
            let w2 = ((c.1 - a.1) * (px_ - c.0) + (a.0 - c.0) * (py - c.1)) / denom;
            let w3 = 1.0 - w1 - w2;
            if w1 < -0.001 || w2 < -0.001 || w3 < -0.001 {
                continue;
            }
            let depth = w1 * a.2 + w2 * b.2 + w3 * c.2;
            let idx = (y as usize) * (size as usize) + (x as usize);
            if depth <= zbuf[idx] {
                continue;
            }
            let u = (w1 * a.3 + w2 * b.3 + w3 * c.3).clamp(0.0, 1.0);
            let v = (w1 * a.4 + w2 * b.4 + w3 * c.4).clamp(0.0, 1.0);
            // Baked UVs have v=0 at the top edge, matching top-first rows.
            let tx = ((u * tw as f32) as u32).min(tw - 1) as usize;
            let ty = ((v * th as f32) as u32).min(th - 1) as usize;
            let s = &px[(ty * tw as usize + tx) * 4..][..4];
            if s[3] < ALPHA_CUTOFF {
                continue;
            }
            let o = idx * 4;
            rgba[o] = (s[0] as f32 * shade) as u8;
            rgba[o + 1] = (s[1] as f32 * shade) as u8;
            rgba[o + 2] = (s[2] as f32 * shade) as u8;
            rgba[o + 3] = s[3];
            zbuf[idx] = depth;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centers_narrow_preview_bounds() {
        let min = [5.0, 2.0];
        let span = [12.0, 42.0];
        let origin = centered_preview_origin(min, span, 1.0);
        assert_eq!(origin[0] + min[0], 18.0);
        assert_eq!(origin[1] + min[1], 3.0);
    }

    #[test]
    fn rasterizes_stone_preview() {
        let Some(pack_dir) = crate::loader::mc_pack_dir() else {
            return;
        };
        let pack = crate::loader::McPack::load(&pack_dir, "minecraft").expect("pack loads in dev");
        let (models, _) = pack.bake_all();
        let baked: HashMap<String, BakedModel> = models
            .into_iter()
            .map(|(k, v)| (format!("minecraft:{k}"), v))
            .collect();
        let img = decode_block("minecraft:stone", &baked, &pack_dir, &HashMap::default())
            .expect("stone previews");
        assert_eq!((img.width, img.height), (PREVIEW_SIZE, PREVIEW_SIZE));
        let opaque = img.rgba.chunks_exact(4).filter(|p| p[3] > 0).count();
        let total = (PREVIEW_SIZE * PREVIEW_SIZE) as usize;
        assert!(
            opaque * 100 / total > 10,
            "stone preview is mostly empty ({opaque}/{total} opaque)"
        );
    }
}
