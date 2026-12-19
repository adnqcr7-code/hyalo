//! A picture of one output, as a PNG (or a raw PPM, for a caller capturing frame after frame) —
//! what `veltrix-hyalo msg screenshot` asks for, and what
//! CI's headless boot uploads for a person to look at (the same role grim has in the
//! Hyprland smoke; Hyalo does not speak a capture protocol yet, #683).
//!
//! The scene is drawn again, whole, into a texture of our own, in the output's upright
//! orientation and at its scale — the same elements the screen shows, glass included — and
//! read back.

use std::path::Path;

use smithay::{
    backend::{
        allocator::{Fourcc, dmabuf::Dmabuf},
        renderer::{
            Bind, Blit, ExportMem, Offscreen, TextureFilter, Texture as _, TextureMapping as _,
            damage::OutputDamageTracker,
            gles::{GlesRenderer, GlesTexture},
        },
    },
    output::Output,
    utils::{Physical, Rectangle, Size, Transform},
};

use crate::render;

pub fn capture(
    renderer: &mut GlesRenderer,
    scene: &render::Scene<'_>,
    output: &Output,
    cursor: Option<&crate::cursor::CursorImage>,
) -> Result<(u32, u32, Vec<u8>), String> {
    let geo = scene
        .space
        .output_geometry(output)
        .or_else(|| crate::mirror::physical_geometry(output))
        .ok_or("output not mapped")?;
    let scale = output.current_scale().fractional_scale();
    let size = if crate::mirror::follower(output) {
        crate::mirror::physical_size(output).ok_or("mirror target has no mode")?
    } else {
        geo.size.to_f64().to_physical_precise_round(scale)
    };
    let mut texture: GlesTexture = renderer
        .create_buffer(Fourcc::Abgr8888, (size.w, size.h).into())
        .map_err(|e| e.to_string())?;
    let elements = render::picture_elements(scene, renderer, output, cursor);
    if !render::mirror::ok(output) {
        return Err("mirror composition failed".into());
    }
    let mut tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
    {
        let mut fb = renderer.bind(&mut texture).map_err(|e| e.to_string())?;
        tracker
            .render_output(renderer, &mut fb, 0, &elements, render::CLEAR_COLOR)
            .map_err(|e| format!("{e:?}"))?;
    }
    let fb = renderer.bind(&mut texture).map_err(|e| e.to_string())?;
    let mapping = renderer
        .copy_framebuffer(&fb, Rectangle::from_size((size.w, size.h).into()), Fourcc::Abgr8888)
        .map_err(|e| e.to_string())?;
    drop(fb);
    // `flipped()` is relative to GL's lower-left origin: a mapping that is NOT flipped holds
    // the bottom row first, so it is the unflipped one that gets reversed (measured: the
    // other way round wrote every screenshot upside down).
    let bottom_first = !mapping.flipped();
    let (w, h) = (mapping.width(), mapping.height());
    let data = renderer.map_texture(&mapping).map_err(|e| e.to_string())?;
    let stride = w as usize * 4;
    let mut rgba = Vec::with_capacity(stride * h as usize);
    for row in 0..h as usize {
        let r = if bottom_first { h as usize - 1 - row } else { row };
        rgba.extend_from_slice(&data[r * stride..(r + 1) * stride]);
    }
    Ok((w, h, rgba))
}

/// `area` of one output (physical, upright; the whole output if None) drawn straight into a
/// client's dmabuf of `size`, in the OUTPUT's orientation — what a recorder on the GPU asks
/// screencopy for (screencopy.rs): no read-back, the frame never touches the CPU.
///
/// A region is drawn as the whole output and copied out on the GPU (`blit`), never by drawing
/// the scene shifted: the windows' corners (render/window.rs) and the glass place themselves in
/// OUTPUT pixels, so a shifted scene cut every window away — a region recorded on the GPU was
/// black from #722 until 2026-10-04 (measured nested: the build before #722 recorded it).
pub fn draw_into(
    renderer: &mut GlesRenderer,
    scene: &render::Scene<'_>,
    output: &Output,
    area: Option<Rectangle<i32, Physical>>,
    size: Size<i32, Physical>,
    dmabuf: &mut Dmabuf,
    cursor: Option<&crate::cursor::CursorImage>,
) -> Result<(), String> {
    let scale = output.current_scale().fractional_scale();
    let transform = output.current_transform();
    let elements = render::picture_elements(scene, renderer, output, cursor);
    if !render::mirror::ok(output) {
        return Err("mirror composition failed".into());
    }
    let Some(area) = area else {
        let mut tracker = OutputDamageTracker::new(size, scale, transform);
        let mut fb = renderer.bind(dmabuf).map_err(|e| e.to_string())?;
        let result = tracker
            .render_output(renderer, &mut fb, 0, &elements, render::CLEAR_COLOR)
            .map_err(|e| format!("{e:?}"))?;
        // The client reads the buffer as soon as `ready` is sent.
        return result.sync.wait().map_err(|e| format!("{e:?}"));
    };
    let geo = scene
        .space
        .output_geometry(output)
        .or_else(|| crate::mirror::physical_geometry(output))
        .ok_or("output not mapped")?;
    let upright: Size<i32, Physical> = if crate::mirror::follower(output) {
        crate::mirror::physical_size(output).ok_or("mirror target has no mode")?
    } else {
        geo.size.to_f64().to_physical_precise_round(scale)
    };
    let full = transform.transform_size(upright);
    let mut texture: GlesTexture = renderer.create_buffer(Fourcc::Abgr8888, (full.w, full.h).into()).map_err(|e| e.to_string())?;
    {
        let mut tracker = OutputDamageTracker::new(full, scale, transform);
        let mut fb = renderer.bind(&mut texture).map_err(|e| e.to_string())?;
        tracker
            .render_output(renderer, &mut fb, 0, &elements, render::CLEAR_COLOR)
            .map_err(|e| format!("{e:?}"))?;
    }
    // The region where the output's buffer holds it.
    let src = transform.transform_rect_in(area, &upright);
    let from = renderer.bind(&mut texture).map_err(|e| e.to_string())?;
    let mut to = renderer.bind(dmabuf).map_err(|e| e.to_string())?;
    let sync = renderer
        .blit(&from, &mut to, src, Rectangle::from_size(size), TextureFilter::Nearest)
        .map_err(|e| format!("{e:?}"))?;
    sync.wait().map_err(|e| format!("{e:?}"))
}

/// The output upright, as `capture` draws it, straight into a client's dmabuf of the upright
/// size — a screen being shared (capture.rs): drawn on the GPU, never read back.
pub fn draw_upright_into(
    renderer: &mut GlesRenderer,
    scene: &render::Scene<'_>,
    output: &Output,
    dmabuf: &mut Dmabuf,
    cursor: Option<&crate::cursor::CursorImage>,
) -> Result<(), String> {
    let geo = scene
        .space
        .output_geometry(output)
        .or_else(|| crate::mirror::physical_geometry(output))
        .ok_or("output not mapped")?;
    let scale = output.current_scale().fractional_scale();
    let size: Size<i32, Physical> = if crate::mirror::follower(output) {
        crate::mirror::physical_size(output).ok_or("mirror target has no mode")?
    } else {
        geo.size.to_f64().to_physical_precise_round(scale)
    };
    let elements = render::picture_elements(scene, renderer, output, cursor);
    if !render::mirror::ok(output) {
        return Err("mirror composition failed".into());
    }
    let mut tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
    let mut fb = renderer.bind(dmabuf).map_err(|e| e.to_string())?;
    let result = tracker
        .render_output(renderer, &mut fb, 0, &elements, render::CLEAR_COLOR)
        .map_err(|e| format!("{e:?}"))?;
    // The client reads the buffer as soon as `ready` is sent.
    result.sync.wait().map_err(|e| format!("{e:?}"))
}

/// The same picture UNCOMPRESSED, as a binary PPM (P6, RGB): what a caller that captures frame
/// after frame asks for — the glass lab's videos. Measured 2026-10-05 at 1080×1920: the PNG cost
/// 541 ms a frame, almost all of it compression, and the reader then spent more decompressing it.
/// Where an external, screenshot-consented IPC caller may write (#16): an absolute
/// `.png`/`.ppm` path under the user's home, /tmp, /var/tmp or the runtime dir, whose
/// parent exists, and which is not a symlink or an existing non-regular file. Without
/// this, `allow-screenshot` was arbitrary-file truncation with PNG bytes. A shell-role
/// caller is not put through here (ipc/server.rs): where the shell saves is its choice.
/// Residual, honestly: an existing image-named file under home can still be replaced —
/// that is what taking a screenshot to a chosen path means.
pub fn validate_external_path(path: &Path) -> Result<std::path::PathBuf, String> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from);
    let mut roots: Vec<std::path::PathBuf> = ["/tmp".into(), "/var/tmp".into()].into();
    roots.extend(home);
    roots.extend(runtime);
    validate_under(path, &roots)
}

fn validate_under(path: &Path, roots: &[std::path::PathBuf]) -> Result<std::path::PathBuf, String> {
    let refuse = |why: &str| Err(format!("screenshot path {}: {why}", path.display()));
    if !path.is_absolute() {
        return refuse("not absolute");
    }
    let image = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png") || e.eq_ignore_ascii_case("ppm"));
    if !image {
        return refuse("not a .png or .ppm file");
    }
    let Some(parent) = path.parent() else { return refuse("no parent directory") };
    // Canonicalised, so `..` and symlinked parents cannot walk out of the roots.
    let parent = parent.canonicalize().map_err(|e| format!("screenshot path {}: {e}", path.display()))?;
    let under = roots.iter().any(|r| r.canonicalize().is_ok_and(|r| parent.starts_with(&r)));
    if !under {
        return refuse("outside home, /tmp and the runtime dir");
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return refuse("a symlink");
        }
        if !meta.is_file() {
            return refuse("exists and is not a regular file");
        }
    }
    Ok(parent.join(path.file_name().ok_or_else(|| format!("screenshot path {}: no file name", path.display()))?))
}

/// Creates/truncates `path` without following a final symlink: the write side of the
/// same rule, for every caller, so a planted link cannot redirect a screenshot onto
/// a file that was never named.
fn create_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

pub fn write_ppm(path: &Path, w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut out = Vec::with_capacity(32 + (w * h * 3) as usize);
    write!(out, "P6\n{w} {h}\n255\n").map_err(|e| e.to_string())?;
    for px in rgba.as_chunks::<4>().0 {
        out.extend_from_slice(&px[..3]);
    }
    let mut file = create_no_follow(path).map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(&out).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn write_png(path: &Path, w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    let file = create_no_follow(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_external_screenshot_path_is_an_image_under_a_safe_root() {
        let root = std::env::temp_dir().join(format!("hyalo-shot-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let roots = vec![root.clone()];
        assert!(super::validate_under(&root.join("shot.png"), &roots).is_ok());
        assert!(super::validate_under(&root.join("shot.PPM"), &roots).is_ok());
        assert!(super::validate_under(&root.join(".bashrc"), &roots).is_err(), "not an image name");
        assert!(super::validate_under(std::path::Path::new("shot.png"), &roots).is_err(), "relative");
        assert!(super::validate_under(std::path::Path::new("/etc/shot.png"), &roots).is_err(), "outside the roots");
        assert!(super::validate_under(&root.join("nope/shot.png"), &roots).is_err(), "parent must exist");
        // An existing image may be retaken; a symlink or a directory may not be written.
        std::fs::write(root.join("old.png"), b"old").unwrap();
        assert!(super::validate_under(&root.join("old.png"), &roots).is_ok());
        std::os::unix::fs::symlink(root.join("old.png"), root.join("link.png")).unwrap();
        assert!(super::validate_under(&root.join("link.png"), &roots).is_err(), "symlink refused");
        std::fs::create_dir_all(root.join("dir.png")).unwrap();
        assert!(super::validate_under(&root.join("dir.png"), &roots).is_err(), "directory refused");
        // And the writer itself will not follow the link.
        assert!(super::write_png(&root.join("link.png"), 1, 1, &[0, 0, 0, 255]).is_err());
        assert_eq!(std::fs::read(root.join("old.png")).unwrap(), b"old", "the target untouched");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ppm_is_header_then_rgb_without_alpha() {
        let path = std::env::temp_dir().join(format!("hyalo-ppm-test-{}.ppm", std::process::id()));
        super::write_ppm(&path, 2, 1, &[1, 2, 3, 255, 4, 5, 6, 0]).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(bytes, b"P6\n2 1\n255\n\x01\x02\x03\x04\x05\x06");
    }
}
