//! Conversion backends: images (pure Rust), structured data (pure Rust),
//! audio/video (delegated to an `ffmpeg` binary on PATH).

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use image::{
    DynamicImage, ImageDecoder, ImageFormat,
    codecs::{avif::AvifEncoder, jpeg::JpegEncoder},
    imageops::FilterType,
    metadata::Orientation,
};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use tempfile::NamedTempFile;

use crate::output::OutputPlan;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Category {
    Image,
    Data,
    Audio,
    Video,
}

impl Category {
    pub const ALL: [Category; 4] = [
        Category::Image,
        Category::Data,
        Category::Audio,
        Category::Video,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Category::Image => "Image",
            Category::Data => "Data",
            Category::Audio => "Audio",
            Category::Video => "Video",
        }
    }

    pub fn targets(self) -> &'static [&'static str] {
        match self {
            Category::Image => &[
                "png", "jpg", "webp", "avif", "bmp", "gif", "tiff", "ico", "tga", "qoi", "pnm",
                "hdr", "exr", "ff",
            ],
            Category::Data => &["json", "yaml", "toml", "csv"],
            Category::Audio => &[
                "mp3", "wav", "flac", "ogg", "m4a", "opus", "aac", "aiff", "wma", "ac3",
            ],
            Category::Video => &[
                "mp4", "mkv", "webm", "avi", "mov", "m4v", "ts", "flv", "wmv", "ogv", "gif",
                "webp", "mp3", "wav", "flac", "ogg", "m4a", "opus", "aac", "aiff", "wma", "ac3",
            ],
        }
    }

    pub fn needs_ffmpeg(self) -> bool {
        matches!(self, Category::Audio | Category::Video)
    }
}

pub fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

pub fn detect(path: &Path) -> Option<Category> {
    let cat = match extension(path).as_str() {
        "png" | "apng" | "jpg" | "jpeg" | "jfif" | "webp" | "avif" | "bmp" | "gif" | "tif"
        | "tiff" | "ico" | "tga" | "qoi" | "pnm" | "pbm" | "pgm" | "ppm" | "pam" | "hdr"
        | "exr" | "ff" | "dds" => Category::Image,
        "json" | "yaml" | "yml" | "toml" | "csv" => Category::Data,
        "mp3" | "mp2" | "wav" | "w64" | "flac" | "ogg" | "oga" | "m4a" | "m4b" | "aac" | "opus"
        | "wma" | "aiff" | "aif" | "aifc" | "ac3" | "eac3" | "dts" | "mka" | "caf" | "wv"
        | "tta" | "au" => Category::Audio,
        "mp4" | "mkv" | "webm" | "avi" | "divx" | "mov" | "wmv" | "asf" | "flv" | "f4v" | "m4v"
        | "mpg" | "mpeg" | "m2v" | "vob" | "ts" | "mts" | "m2ts" | "3gp" | "3g2" | "ogv"
        | "mxf" | "rm" | "rmvb" | "dv" | "y4m" => Category::Video,
        _ => return None,
    };
    Some(cat)
}

/// Pick a sensible default target: the first one that differs from the input format.
pub fn default_target(path: &Path, cat: Category) -> &'static str {
    let ext = extension(path);
    let ext = normalize_ext(&ext);
    cat.targets()
        .iter()
        .copied()
        .find(|t| *t != ext)
        .unwrap_or(cat.targets()[0])
}

fn normalize_ext(ext: &str) -> &str {
    match ext {
        "jpeg" | "jfif" => "jpg",
        "apng" => "png",
        "tif" => "tiff",
        "pbm" | "pgm" | "ppm" | "pam" => "pnm",
        "yml" => "yaml",
        "aif" | "aifc" => "aiff",
        "oga" => "ogg",
        "m4b" => "m4a",
        "mts" | "m2ts" => "ts",
        "asf" => "wmv",
        other => other,
    }
}

#[derive(Clone)]
pub struct Options {
    /// Lossy quality (10–100) for JPEG and AVIF output.
    pub quality: u8,
    pub overwrite: bool,
    /// Prefix CSV cells that spreadsheets would evaluate as formulas.
    pub csv_formula_guard: bool,
    /// Shrink images to fit within `max_width`×`max_height`, keeping the aspect ratio.
    pub resize: bool,
    pub max_width: u32,
    pub max_height: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            quality: 90,
            overwrite: false,
            csv_formula_guard: true,
            resize: false,
            max_width: 1920,
            max_height: 1080,
        }
    }
}

pub fn convert(
    input: &Path,
    output: OutputPlan,
    cat: Category,
    target: &str,
    opts: &Options,
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    if !cat.targets().contains(&target) {
        bail!("unsupported {} target: {target}", cat.label());
    }
    // Fails if the source was replaced after planning.
    let source = output.open_source(input)?;
    let mut staged = output.begin()?;
    match cat {
        Category::Image => {
            // Owned by the staging directory, so a decoded AVIF is cleaned up with it.
            let scratch = staged.path().parent().map(Path::to_path_buf);
            let scratch = scratch.context("staged output has no directory")?;
            convert_image(
                input,
                source,
                &scratch,
                staged.file_mut(),
                target,
                opts,
                cancel,
            )?
        }
        Category::Data => convert_data(input, source, staged.file_mut(), target, opts, cancel)?,
        Category::Audio | Category::Video => {
            // FFmpeg reopens the path itself; the check above ran just before.
            drop(source);
            convert_media(input, staged.path(), target, cancel)?;
        }
    }
    // FFmpeg (media and AVIF) reads the source by path, so check that it was not
    // edited or replaced while converting.
    staged.check_source(input)?;
    staged.commit()
}

// ---------------------------------------------------------------- images

/// Largest image converted. Normalizing to 8-bit RGB(A) allocates up to 4 bytes per
/// pixel on top of the decoded buffer, which the `image` allocation limit does not cover.
const MAX_IMAGE_PIXELS: u64 = 100_000_000;
/// Estimated memory shared by all concurrent image jobs.
const IMAGE_MEMORY_BUDGET: u64 = 1536 * 1024 * 1024;
/// Decoders accepted after content sniffing; with AVIF (decoded through FFmpeg) these
/// match the image extensions in `detect`.
const INPUT_IMAGE_FORMATS: [ImageFormat; 14] = [
    ImageFormat::Png,
    ImageFormat::Jpeg,
    ImageFormat::WebP,
    ImageFormat::Bmp,
    ImageFormat::Gif,
    ImageFormat::Tiff,
    ImageFormat::Ico,
    ImageFormat::Tga,
    ImageFormat::Qoi,
    ImageFormat::Pnm,
    ImageFormat::Hdr,
    ImageFormat::OpenExr,
    ImageFormat::Farbfeld,
    ImageFormat::Dds,
];

static IMAGE_MEMORY: MemoryBudget = MemoryBudget::new(IMAGE_MEMORY_BUDGET);

/// Counting semaphore over bytes, so concurrent workers share one memory budget.
struct MemoryBudget {
    used: Mutex<u64>,
    freed: Condvar,
    limit: u64,
}

impl MemoryBudget {
    const fn new(limit: u64) -> Self {
        Self {
            used: Mutex::new(0),
            freed: Condvar::new(),
            limit,
        }
    }

    /// Blocks until `bytes` fit, or fails immediately if `cancel` is set. A request
    /// larger than the whole budget waits until it can run alone.
    fn reserve(&self, bytes: u64, cancel: &AtomicBool) -> Result<Reservation<'_>> {
        let bytes = bytes.min(self.limit);
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        while *used + bytes > self.limit {
            if cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            let (guard, _) = self
                .freed
                .wait_timeout(used, Duration::from_millis(100))
                .unwrap_or_else(PoisonError::into_inner);
            used = guard;
        }
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        *used += bytes;
        Ok(Reservation {
            budget: self,
            bytes,
        })
    }
}

struct Reservation<'a> {
    budget: &'a MemoryBudget,
    bytes: u64,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut used = self
            .budget
            .used
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *used -= self.bytes;
        self.budget.freed.notify_all();
    }
}

fn convert_image(
    input: &Path,
    source: File,
    scratch: &Path,
    output: &mut File,
    target: &str,
    opts: &Options,
    cancel: &AtomicBool,
) -> Result<()> {
    // Content wins over the extension (a PNG named .jpg still converts), but only
    // advertised formats are decoded.
    let mut reader = image::ImageReader::new(BufReader::new(source));
    // The extension is the fallback for formats without a signature, such as TGA.
    if let Ok(format) = ImageFormat::from_path(input) {
        reader.set_format(format);
    }
    let mut reader = reader.with_guessed_format()?;
    let format = reader.format().context("unrecognized image format")?;
    // Holds the decoded AVIF until the conversion finishes.
    let _decoded_avif;
    if format == ImageFormat::Avif {
        // FFmpeg decodes outside the `image` limits, so check the declared size and
        // reserve FFmpeg's memory first.
        let mut file = reader.into_inner().into_inner();
        let (width, height) =
            avif_dimensions(&mut file).context("cannot decode AVIF: no readable dimensions")?;
        let pixels = u64::from(width) * u64::from(height);
        ensure!(
            pixels <= MAX_IMAGE_PIXELS,
            "image is too large to convert ({width}×{height}; the limit is {} megapixels)",
            MAX_IMAGE_PIXELS / 1_000_000
        );
        // FFmpeg's decoded frame (up to 12-bit 4:4:4) and its 16-bit RGBA conversion.
        let decoding = IMAGE_MEMORY.reserve(pixels * AVIF_DECODE_BYTES_PER_PIXEL, cancel)?;
        // FFmpeg reopens the path; `open_source` checked its identity just before.
        drop(file);
        let png = decode_avif(input, scratch, cancel)?;
        // Released before the decode below reserves its own share; holding both could
        // wait forever for a budget only one of them fits.
        drop(decoding);
        let file = png.reopen().context("cannot read decoded AVIF")?;
        reader = image::ImageReader::with_format(BufReader::new(file), ImageFormat::Png);
        _decoded_avif = png;
    } else {
        ensure!(
            INPUT_IMAGE_FORMATS.contains(&format),
            "unsupported image format: {format:?}"
        );
    }
    let mut decoder = reader.into_decoder().context("cannot decode image")?;
    let (width, height) = decoder.dimensions();
    let pixels = u64::from(width) * u64::from(height);
    ensure!(
        pixels <= MAX_IMAGE_PIXELS,
        "image is too large to convert ({width}×{height}; the limit is {} megapixels)",
        MAX_IMAGE_PIXELS / 1_000_000
    );
    // Cameras store rotation as EXIF metadata; bake it into the pixels, since outputs
    // carry no metadata. Unreadable EXIF is ignored rather than failing the conversion.
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let (shown_width, shown_height) = match orientation {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => (height, width),
        _ => (width, height),
    };
    let mut max = opts.resize.then_some((opts.max_width, opts.max_height));
    if target == "ico" {
        // ICO entries are limited to 256x256.
        let (w, h) = max.unwrap_or((256, 256));
        max = Some((w.min(256), h.min(256)));
    }
    let fitted = max.and_then(|(w, h)| fit_within(shown_width, shown_height, w, h));

    // Decoded buffer, the copy in the encoder's layout (up to 32-bit float RGBA for
    // HDR/EXR), a rotated copy, and the resize's f32 RGBA intermediate (source
    // width × new height) plus its result.
    let copy_bytes = match target {
        "hdr" | "exr" => 16,
        "ff" => 8,
        _ => 4,
    };
    let mut memory = decoder.total_bytes().saturating_add(pixels * copy_bytes);
    if orientation != Orientation::NoTransforms {
        memory = memory.saturating_add(decoder.total_bytes());
    }
    if let Some((w, h)) = fitted {
        let (w, h) = (u64::from(w), u64::from(h));
        memory = memory.saturating_add(u64::from(shown_width) * h * 16 + w * h * 4);
        if decoder.color_type().has_alpha() {
            // Premultiplied copies of the source and result (up to f32 RGBA).
            memory = memory.saturating_add(pixels * 16 + w * h * 16);
        }
    }
    let _memory = IMAGE_MEMORY.reserve(memory, cancel)?;
    let mut img = DynamicImage::from_decoder(decoder).context("cannot decode image")?;
    ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
    img.apply_orientation(orientation);
    if let Some((w, h)) = fitted {
        img = resize(img, w, h);
        ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
    }

    let mut writer = BufWriter::new(output);
    match target {
        "jpg" => {
            encode_jpeg(img, &mut writer, opts.quality)?;
        }
        "avif" => {
            let encoder =
                AvifEncoder::new_with_speed_quality(&mut writer, AVIF_SPEED, opts.quality);
            encoder_layout(img, target).write_with_encoder(encoder)?;
        }
        "png" => encoder_layout(img, target).write_to(&mut writer, ImageFormat::Png)?,
        "ico" => encode_ico(img, &mut writer)?,
        _ => {
            let format = match target {
                "webp" => ImageFormat::WebP,
                "bmp" => ImageFormat::Bmp,
                "gif" => ImageFormat::Gif,
                "tiff" => ImageFormat::Tiff,
                "tga" => ImageFormat::Tga,
                "qoi" => ImageFormat::Qoi,
                "pnm" => ImageFormat::Pnm,
                "hdr" => ImageFormat::Hdr,
                "exr" => ImageFormat::OpenExr,
                "ff" => ImageFormat::Farbfeld,
                other => bail!("unsupported image target: {other}"),
            };
            encoder_layout(img, target).write_to(&mut writer, format)?;
        }
    }
    writer.flush().context("cannot flush image output")?;
    Ok(())
}

/// rav1e speed preset (1 slowest, 10 fastest). Slower presets shrink files a little
/// but take much longer; the `image` default is 4.
const AVIF_SPEED: u8 = 6;

/// Standard icon sizes Windows picks from for lists, title bars, and the taskbar.
const ICO_SMALL_SIZES: [u32; 3] = [48, 32, 16];

/// Writes the image (already fitted within 256×256) plus every smaller standard size,
/// so Windows shows a downscaled icon instead of shrinking the large one itself.
fn encode_ico(img: DynamicImage, writer: &mut impl Write) -> Result<()> {
    use image::codecs::ico::{IcoEncoder, IcoFrame};
    let img = img.into_rgba8();
    let (width, height) = img.dimensions();
    let frame = |pixels: &image::RgbaImage| {
        let (w, h) = pixels.dimensions();
        IcoFrame::as_png(pixels.as_raw(), w, h, image::ExtendedColorType::Rgba8)
    };
    let mut frames = vec![frame(&img)?];
    for size in ICO_SMALL_SIZES {
        if let Some((w, h)) = fit_within(width, height, size, size) {
            let small = resize(DynamicImage::ImageRgba8(img.clone()), w, h).into_rgba8();
            frames.push(frame(&small)?);
        }
    }
    IcoEncoder::new(writer).encode_images(&frames)?;
    Ok(())
}

/// Lanczos3 resize. Filtering averages neighboring pixels, so with straight alpha
/// the color stored under transparent pixels (often black) bleeds into visible
/// edges as halos. Images with alpha are resized with premultiplied color and
/// converted back to their own layout.
fn resize(img: DynamicImage, width: u32, height: u32) -> DynamicImage {
    use image::ColorType;
    let color = img.color();
    if !color.has_alpha() {
        return img.resize_exact(width, height, FilterType::Lanczos3);
    }
    if color == ColorType::Rgba32F {
        let mut rgba = img.into_rgba32f();
        for pixel in rgba.pixels_mut() {
            let [r, g, b, a] = pixel.0;
            pixel.0 = [r * a, g * a, b * a, a];
        }
        let mut rgba = image::imageops::resize(&rgba, width, height, FilterType::Lanczos3);
        for pixel in rgba.pixels_mut() {
            let [r, g, b, a] = pixel.0;
            // Lanczos can ring below zero; transparent pixels get no color.
            let a = a.max(0.0);
            let straight = |c: f32| if a > 0.0 { c.clamp(0.0, a) / a } else { 0.0 };
            pixel.0 = [straight(r), straight(g), straight(b), a];
        }
        return DynamicImage::ImageRgba32F(rgba);
    }
    // 16 bits keep 8-bit colors exact through premultiplication.
    let mut rgba = img.into_rgba16();
    for pixel in rgba.pixels_mut() {
        let [r, g, b, a] = pixel.0.map(u32::from);
        let premultiply = |c: u32| ((c * a + 32_767) / 65_535) as u16;
        pixel.0 = [premultiply(r), premultiply(g), premultiply(b), a as u16];
    }
    let mut rgba = image::imageops::resize(&rgba, width, height, FilterType::Lanczos3);
    for pixel in rgba.pixels_mut() {
        let [r, g, b, a] = pixel.0.map(u32::from);
        let straight = |c: u32| match a {
            0 => 0,
            a => ((c.min(a) * 65_535 + a / 2) / a) as u16,
        };
        pixel.0 = [straight(r), straight(g), straight(b), a as u16];
    }
    let rgba = DynamicImage::ImageRgba16(rgba);
    match color {
        ColorType::La8 => DynamicImage::ImageLumaA8(rgba.into_luma_alpha8()),
        ColorType::La16 => DynamicImage::ImageLumaA16(rgba.into_luma_alpha16()),
        ColorType::Rgba16 => rgba,
        _ => DynamicImage::ImageRgba8(rgba.into_rgba8()),
    }
}

/// The size that fits `width`×`height` inside `max_width`×`max_height` keeping the
/// aspect ratio, or `None` when it already fits. Images are never enlarged.
fn fit_within(width: u32, height: u32, max_width: u32, max_height: u32) -> Option<(u32, u32)> {
    if width <= max_width && height <= max_height {
        return None;
    }
    let scale =
        (f64::from(max_width) / f64::from(width)).min(f64::from(max_height) / f64::from(height));
    let side = |n: u32| ((f64::from(n) * scale).round() as u32).max(1);
    Some((side(width), side(height)))
}

/// Converts to the closest pixel layout the target encoder accepts, keeping grayscale
/// and opaque images without an added alpha channel and 16-bit depth where supported.
/// `into_*` reuses the buffer when the image already has that layout.
fn encoder_layout(img: DynamicImage, target: &str) -> DynamicImage {
    let color = img.color();
    let (gray, alpha) = (!color.has_color(), color.has_alpha());
    let bytes_per_sample = color.bytes_per_pixel() / color.channel_count();
    let deep = bytes_per_sample > 1;
    match target {
        // HDR and EXR store float samples; HDR has no alpha.
        "hdr" => DynamicImage::ImageRgb32F(img.into_rgb32f()),
        "exr" if alpha => DynamicImage::ImageRgba32F(img.into_rgba32f()),
        "exr" => DynamicImage::ImageRgb32F(img.into_rgb32f()),
        // Farbfeld is always 16-bit RGBA.
        "ff" => DynamicImage::ImageRgba16(img.into_rgba16()),
        // PNG keeps 8- and 16-bit layouts as-is; float (HDR, EXR) becomes 16-bit.
        "png" if bytes_per_sample == 4 && alpha => DynamicImage::ImageRgba16(img.into_rgba16()),
        "png" if bytes_per_sample == 4 => DynamicImage::ImageRgb16(img.into_rgb16()),
        "png" => img,
        // TIFF and PNM (written as PAM) store 16-bit samples but have no 16-bit
        // gray+alpha layout in `image`.
        "tiff" | "pnm" if deep => match (gray, alpha) {
            (true, false) => DynamicImage::ImageLuma16(img.into_luma16()),
            (false, false) => DynamicImage::ImageRgb16(img.into_rgb16()),
            (_, true) => DynamicImage::ImageRgba16(img.into_rgba16()),
        },
        "tiff" if gray && alpha => DynamicImage::ImageRgba8(img.into_rgba8()),
        // The BMP encoder writes gray+alpha as an opaque grayscale palette.
        "bmp" if alpha => DynamicImage::ImageRgba8(img.into_rgba8()),
        // GIF quantizes from RGBA.
        "gif" => DynamicImage::ImageRgba8(img.into_rgba8()),
        // QOI and AVIF encode RGB / RGBA; passing L8 to AvifEncoder would make it
        // allocate and encode an unnecessary opaque alpha plane.
        "qoi" | "avif" if alpha => DynamicImage::ImageRgba8(img.into_rgba8()),
        "qoi" | "avif" => DynamicImage::ImageRgb8(img.into_rgb8()),
        // BMP, TGA, WebP, PNM and 8-bit TIFF accept every 8-bit layout.
        _ => match (gray, alpha) {
            (true, false) => DynamicImage::ImageLuma8(img.into_luma8()),
            (true, true) => DynamicImage::ImageLumaA8(img.into_luma_alpha8()),
            (false, false) => DynamicImage::ImageRgb8(img.into_rgb8()),
            (false, true) => DynamicImage::ImageRgba8(img.into_rgba8()),
        },
    }
}

fn encode_jpeg(image: DynamicImage, writer: &mut impl Write, quality: u8) -> Result<()> {
    let rgb = flatten_on_white(image);
    {
        let mut encoder = JpegEncoder::new_with_quality(&mut *writer, quality);
        encoder.encode_image(&DynamicImage::ImageRgb8(rgb))?;
    }
    writer.flush().context("cannot flush JPEG output")?;
    Ok(())
}

/// JPEG has no alpha. Dropping it would expose whatever color sits under transparent
/// pixels (often black), so composite over white like image viewers and browsers do.
fn flatten_on_white(image: DynamicImage) -> image::RgbImage {
    if !image.color().has_alpha() {
        return image.into_rgb8();
    }
    let rgba = image.into_rgba8();
    let (width, height) = rgba.dimensions();
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for &image::Rgba([r, g, b, a]) in rgba.pixels() {
        let a = u16::from(a);
        let over_white = |c: u8| ((u16::from(c) * a + 255 * (255 - a) + 127) / 255) as u8;
        rgb.push(over_white(r));
        rgb.push(over_white(g));
        rgb.push(over_white(b));
    }
    image::RgbImage::from_raw(width, height, rgb).expect("RGB buffer matches image dimensions")
}

// ---------------------------------------------------------------- data

/// Largest data file read.
const MAX_DATA_INPUT_BYTES: u64 = 64 * 1024 * 1024;
/// Estimated in-memory size of the parsed document. YAML aliases and repeated CSV
/// headers can expand a small file far beyond its own size.
const MAX_DATA_VALUE_BYTES: u64 = 768 * 1024 * 1024;
/// Largest converted data file written.
const MAX_DATA_OUTPUT_BYTES: u64 = 1024 * 1024 * 1024;
/// Excel's column limit; also bounds the rows × headers cell expansion of sparse rows.
const MAX_CSV_COLUMNS: usize = 16_384;
/// Rough per-node cost of a `serde_json::Value`, charged on top of string bytes.
const VALUE_NODE_BYTES: u64 = 64;
/// One `BTreeMap` leaf node (11 keys and values plus bookkeeping), allocated by the
/// first key of every object and every CSV row.
const MAP_NODE_BYTES: u64 = (11 * (size_of::<String>() + size_of::<Value>()) + 16) as u64;
/// Memory the `toml` parser uses per input byte, measured on dense arrays (about 75
/// with `toml` 0.8). It builds its whole document before producing values.
const TOML_PARSER_BYTES_PER_INPUT_BYTE: u64 = 96;
/// Peak memory of `toml::to_string_pretty` per byte of the value's JSON text: it
/// builds a full `toml_edit` document first. Measured up to about 200 with `toml`
/// 0.8 (nested tables); dense arrays need about 100.
const TOML_SERIALIZER_BYTES_PER_JSON_BYTE: u64 = 256;
/// Estimated memory shared by all concurrent data jobs: two documents at the limit.
const DATA_MEMORY_BUDGET: u64 = 2 * MAX_DATA_VALUE_BYTES;
/// A first parse reserves this much memory per input byte, at least
/// `MIN_DATA_RESERVATION`. Documents that expand further are parsed again with the
/// full `MAX_DATA_VALUE_BYTES` reserved, so ordinary files still run concurrently.
const DATA_RESERVATION_PER_INPUT_BYTE: u64 = 128;
const MIN_DATA_RESERVATION: u64 = 16 * 1024 * 1024;

static DATA_MEMORY: MemoryBudget = MemoryBudget::new(DATA_MEMORY_BUDGET);

fn convert_data(
    input: &Path,
    source: File,
    output: &mut File,
    target: &str,
    opts: &Options,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut text = String::new();
    source
        .take(MAX_DATA_INPUT_BYTES + 1)
        .read_to_string(&mut text)
        .context("cannot read file")?;
    ensure!(
        text.len() as u64 <= MAX_DATA_INPUT_BYTES,
        "data file is too large (the limit is {} MiB)",
        MAX_DATA_INPUT_BYTES >> 20
    );
    // Strip a leading UTF-8 BOM (common in Excel-exported CSVs and Windows editors).
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let extension = extension(input);
    let kind = normalize_ext(&extension);
    let first = (text.len() as u64)
        .saturating_mul(DATA_RESERVATION_PER_INPUT_BYTE)
        .clamp(MIN_DATA_RESERVATION, MAX_DATA_VALUE_BYTES);
    if convert_within(kind, text, first, output, target, opts, cancel)? {
        return Ok(());
    }
    ensure!(first < MAX_DATA_VALUE_BYTES, budget_exceeded());
    // Discard what the first attempt wrote.
    output.set_len(0).context("cannot reset staged output")?;
    output.rewind().context("cannot reset staged output")?;
    let done = convert_within(
        kind,
        text,
        MAX_DATA_VALUE_BYTES,
        output,
        target,
        opts,
        cancel,
    )?;
    ensure!(done, budget_exceeded());
    Ok(())
}

/// Parses `text` and writes the target within `limit` bytes of estimated memory,
/// reserved from the budget shared by all data jobs. `false` when the conversion
/// needs more.
fn convert_within(
    kind: &str,
    text: &str,
    limit: u64,
    output: &mut File,
    target: &str,
    opts: &Options,
    cancel: &AtomicBool,
) -> Result<bool> {
    let _memory = DATA_MEMORY.reserve(limit, cancel)?;
    let budget = ValueBudget::new(limit);
    let converted = parse_with(&budget, kind, text)
        .and_then(|value| write_data(value, output, target, opts, &budget));
    match converted {
        Ok(()) => Ok(true),
        Err(_) if budget.exceeded.get() => Ok(false),
        Err(error) => Err(error),
    }
}

/// Writes `value` to the staged file, refusing to write past the output limit.
/// Serializers that build their output in memory charge it to `budget` first.
fn write_data(
    value: Value,
    output: &mut File,
    target: &str,
    opts: &Options,
    budget: &ValueBudget,
) -> Result<()> {
    let mut writer = LimitedWriter {
        inner: BufWriter::new(output),
        remaining: MAX_DATA_OUTPUT_BYTES,
    };
    match target {
        "json" => {
            serde_json::to_writer_pretty(&mut writer, &value)?;
            writer.write_all(b"\n")?;
        }
        "yaml" => serde_saphyr::to_io_writer(&mut writer, &value)?,
        "toml" => {
            // TOML documents must be a table at the top level.
            let value = match value {
                Value::Object(_) => value,
                other => Value::Object(Map::from_iter([("items".to_string(), other)])),
            };
            // The TOML serializer has no streaming output; charge its document first.
            let mut json = ByteCounter(0);
            serde_json::to_writer(&mut json, &value)?;
            budget
                .charge_bytes(json.0.saturating_mul(TOML_SERIALIZER_BYTES_PER_JSON_BYTE))
                .map_err(|message| anyhow!(message))?;
            let text = toml::to_string_pretty(&value)
                .context("data cannot be represented as TOML (nulls are not allowed)")?;
            writer.write_all(text.as_bytes())?;
        }
        "csv" => write_csv(&value, &mut writer, opts.csv_formula_guard, budget)?,
        other => bail!("unsupported data target: {other}"),
    }
    writer.flush().context("cannot flush data output")?;
    Ok(())
}

/// Counts bytes written, without storing them.
struct ByteCounter(u64);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A reusable buffer whose growth is charged to the budget before it allocates.
struct ChargedBuffer<'a> {
    bytes: Vec<u8>,
    budget: &'a ValueBudget,
}

impl Write for ChargedBuffer<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let needed = self.bytes.len() + data.len();
        let capacity = self.bytes.capacity();
        if needed > capacity {
            let grown = needed.max(capacity * 2);
            self.budget
                .charge_bytes((grown - capacity) as u64)
                .map_err(std::io::Error::other)?;
            self.bytes.reserve_exact(grown - self.bytes.len());
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn parse_with(budget: &ValueBudget, kind: &str, text: &str) -> Result<Value> {
    match kind {
        "json" => {
            check_json_integers(text)?;
            let mut de = serde_json::Deserializer::from_str(text);
            budget
                .seed()
                .deserialize(&mut de)
                .and_then(|value| de.end().map(|()| value))
                .context("invalid JSON")
        }
        "yaml" => {
            serde_saphyr::with_deserializer_from_str_with_options(text, yaml_options(), |de| {
                budget.seed().deserialize(de)
            })
            .context("invalid YAML")
        }
        "toml" => budget
            .charge_bytes(text.len() as u64 * TOML_PARSER_BYTES_PER_INPUT_BYTE)
            .map_err(|message| anyhow!(message))
            .and_then(|()| {
                ValueSeed { budget, toml: true }
                    .deserialize(toml::Deserializer::new(text))
                    .context("invalid TOML")
            }),
        "csv" => read_csv(text, budget),
        other => bail!("unsupported data source: {other}"),
    }
}

/// `serde_json` turns integers beyond the 64-bit range into `f64` before any visitor
/// sees them, silently rounding identifiers such as `18446744073709551617`. Rejects
/// them instead. Outside strings, a JSON token starting with `-` or a digit is a
/// number; malformed tokens are left to the parser.
fn check_json_integers(text: &str) -> Result<()> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                while i < bytes.len()
                    && matches!(bytes[i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
                {
                    i += 1;
                }
                let token = &text[start..i];
                let digits = token.strip_prefix('-').unwrap_or(token);
                if !digits.is_empty()
                    && digits.bytes().all(|b| b.is_ascii_digit())
                    && token.parse::<i64>().is_err()
                    && token.parse::<u64>().is_err()
                {
                    bail!("integer {token} is outside the 64-bit range and would lose precision");
                }
            }
            _ => i += 1,
        }
    }
    Ok(())
}

fn budget_exceeded() -> String {
    format!(
        "document expands beyond the {} MiB memory limit",
        MAX_DATA_VALUE_BYTES >> 20
    )
}

/// The parser's own defaults are sized for configuration files. Data files up to
/// `MAX_DATA_INPUT_BYTES` may hold millions of nodes, and alias expansion is already
/// charged to the `ValueBudget`, so only the structural limits are kept.
fn yaml_options() -> serde_saphyr::Options {
    let nodes = (MAX_DATA_VALUE_BYTES / VALUE_NODE_BYTES) as usize;
    let mut options = serde_saphyr::Options::default();
    let mut budget = serde_saphyr::Budget::default();
    budget.max_events = 2 * nodes;
    budget.max_nodes = nodes;
    budget.max_aliases = nodes;
    budget.max_anchors = nodes;
    // Same nesting limit as serde_json.
    budget.max_depth = 128;
    // Many aliases of one anchor (`<<: *defaults`) are ordinary YAML.
    budget.enforce_alias_anchor_ratio = false;
    options.budget = Some(budget);
    options.alias_limits.max_total_replayed_events = 2 * nodes;
    options.alias_limits.max_replay_stack_depth = 128;
    // Row errors are tooltips; keep them to the message and location.
    options.with_snippet = false;
    options
}

/// Estimated memory charged while a document is built.
struct ValueBudget {
    remaining: Cell<u64>,
    /// Set once a charge failed, so callers can tell running out of memory from a
    /// parse error that merely wraps the message.
    exceeded: Cell<bool>,
}

impl ValueBudget {
    fn new(limit: u64) -> Self {
        Self {
            remaining: Cell::new(limit),
            exceeded: Cell::new(false),
        }
    }

    /// One value node plus `bytes` of string data.
    fn charge(&self, bytes: usize) -> std::result::Result<(), String> {
        self.charge_bytes(VALUE_NODE_BYTES.saturating_add(bytes as u64))
    }

    /// One object node and its first map allocation.
    fn charge_map(&self) -> std::result::Result<(), String> {
        self.charge_bytes(VALUE_NODE_BYTES + MAP_NODE_BYTES)
    }

    fn charge_bytes(&self, cost: u64) -> std::result::Result<(), String> {
        match self.remaining.get().checked_sub(cost) {
            Some(rest) => {
                self.remaining.set(rest);
                Ok(())
            }
            None => {
                self.exceeded.set(true);
                Err(budget_exceeded())
            }
        }
    }

    fn seed(&self) -> ValueSeed<'_> {
        ValueSeed {
            budget: self,
            toml: false,
        }
    }
}

/// Builds a `serde_json::Value` like its own `Deserialize` impl, but charges every
/// node against a budget (so YAML aliases cannot expand without bound) and rejects
/// duplicate keys instead of keeping the last one.
#[derive(Clone, Copy)]
struct ValueSeed<'a> {
    budget: &'a ValueBudget,
    /// Reading TOML, whose dates and times arrive as a private one-key map.
    toml: bool,
}

/// The key `toml` uses to pass a date or time through serde as a map holding its text.
const TOML_DATETIME_KEY: &str = "$__toml_private_datetime";

impl ValueSeed<'_> {
    fn charge<E: de::Error>(self, bytes: usize) -> std::result::Result<(), E> {
        self.budget.charge(bytes).map_err(E::custom)
    }
}

impl<'de> DeserializeSeed<'de> for ValueSeed<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ValueSeed<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("any JSON-compatible value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
        self.charge(0)?;
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Value, E> {
        self.charge(0)?;
        Ok(Value::from(v))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
        self.charge(0)?;
        Ok(Value::from(v))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        self.charge(0)?;
        // JSON numbers cannot hold NaN or infinity; turning them into null would
        // silently change the data.
        serde_json::Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom(format!("{v} cannot be converted (no NaN or infinity)")))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        self.charge(v.len())?;
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
        self.charge(v.len())?;
        Ok(Value::String(v))
    }

    fn visit_none<E: de::Error>(self) -> Result<Value, E> {
        self.charge(0)?;
        Ok(Value::Null)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        self.charge(0)?;
        Ok(Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        self.deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        self.charge(0)?;
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(self)? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        self.budget.charge_map().map_err(de::Error::custom)?;
        let mut object = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if self.toml && object.is_empty() && key == TOML_DATETIME_KEY {
                // Keep the RFC 3339 text of a TOML date, time, or date-time.
                let text: String = map.next_value()?;
                self.charge(text.len())?;
                return Ok(Value::String(text));
            }
            self.charge(key.len())?;
            if object.contains_key(&key) {
                return Err(de::Error::custom(format!("duplicate key {key:?}")));
            }
            let value = map.next_value_seed(self)?;
            object.insert(key, value);
        }
        Ok(Value::Object(object))
    }
}

/// Fails when any record has more than `MAX_CSV_COLUMNS` fields. The `csv` reader
/// stores an offset per field before any limit can be checked, so a 64 MiB record
/// of commas would otherwise allocate hundreds of MiB. Uses the same dialect as
/// `csv::Reader::from_reader`.
fn check_csv_columns(text: &str) -> Result<()> {
    use csv_core::ReadFieldResult;
    let mut reader = csv_core::Reader::new();
    let mut input = text.as_bytes();
    // Field contents are not needed; a full buffer just continues the field.
    let mut discard = [0u8; 1024];
    let mut fields = 0usize;
    loop {
        let (result, read, _) = reader.read_field(input, &mut discard);
        input = &input[read..];
        match result {
            ReadFieldResult::InputEmpty | ReadFieldResult::OutputFull => {}
            ReadFieldResult::Field { record_end } => {
                fields += 1;
                ensure!(
                    fields <= MAX_CSV_COLUMNS,
                    "CSV has more than {MAX_CSV_COLUMNS} columns"
                );
                if record_end {
                    fields = 0;
                }
            }
            ReadFieldResult::End => return Ok(()),
        }
    }
}

fn read_csv(text: &str, budget: &ValueBudget) -> Result<Value> {
    check_csv_columns(text)?;
    let mut reader = csv::Reader::from_reader(text.as_bytes());
    let headers = reader.headers()?.clone();
    ensure!(
        headers.len() <= MAX_CSV_COLUMNS,
        "CSV has more than {MAX_CSV_COLUMNS} columns"
    );
    let mut seen = HashSet::new();
    for header in &headers {
        ensure!(seen.insert(header), "duplicate CSV header {header:?}");
    }
    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record?;
        budget.charge_map().map_err(|message| anyhow!(message))?;
        let mut row = Map::new();
        for (header, field) in headers.iter().zip(record.iter()) {
            // Every row stores its own copy of each header name.
            budget
                .charge(header.len() + field.len())
                .map_err(|message| anyhow!(message))?;
            row.insert(header.to_string(), infer_scalar(field));
        }
        rows.push(Value::Object(row));
    }
    Ok(Value::Array(rows))
}

fn infer_scalar(s: &str) -> Value {
    if s.is_empty() {
        return Value::Null;
    }
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    let integer_like = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    // Integer identifiers such as "00042" keep their leading zeros; floats such as
    // "00.5" are ordinary numbers.
    let leading_zero = integer_like && digits.len() > 1 && digits.starts_with('0');
    if !leading_zero {
        if let Ok(i) = s.parse::<i64>() {
            return Value::from(i);
        }
        if let Ok(u) = s.parse::<u64>() {
            return Value::from(u);
        }
        // Integers beyond 64 bits stay exact as text rather than rounding through f64.
        if !integer_like
            && let Ok(f) = s.parse::<f64>()
            && f.is_finite()
        {
            return Value::from(f);
        }
    }
    match s {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => Value::String(s.to_string()),
    }
}

/// Prefix text that a spreadsheet would evaluate as a formula (OWASP CSV injection list).
fn csv_text(s: &str, formula_guard: bool) -> Cow<'_, str> {
    if formula_guard && s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        Cow::Owned(format!("'{s}"))
    } else {
        Cow::Borrowed(s)
    }
}

fn write_csv(
    value: &Value,
    output: impl Write,
    formula_guard: bool,
    budget: &ValueBudget,
) -> Result<()> {
    // An object whose only value is an array of objects, such as the `items` wrapper
    // of TOML output or `{"data": [...]}` from an API, is that table.
    let value = match value {
        Value::Object(map) if map.len() == 1 => match map.values().next() {
            Some(inner @ Value::Array(items)) if items.iter().all(Value::is_object) => inner,
            _ => value,
        },
        _ => value,
    };
    let rows: Vec<&Map<String, Value>> = match value {
        Value::Array(items) => items
            .iter()
            .map(|v| {
                v.as_object()
                    .ok_or_else(|| anyhow!("CSV needs an array of objects"))
            })
            .collect::<Result<_>>()?,
        Value::Object(map) => vec![map],
        _ => bail!("CSV needs an array of objects"),
    };

    // Union of all keys, in first-seen order.
    let mut headers: Vec<&str> = Vec::new();
    let mut seen = HashSet::new();
    for row in &rows {
        for key in row.keys() {
            if seen.insert(key.as_str()) {
                ensure!(
                    headers.len() < MAX_CSV_COLUMNS,
                    "CSV would have more than {MAX_CSV_COLUMNS} columns"
                );
                headers.push(key);
            }
        }
    }

    // A header line with no fields would read back as one empty column.
    ensure!(
        !headers.is_empty(),
        "CSV needs at least one column; the table is empty or its objects have no keys"
    );

    // The formula guard can turn two keys into one header (`=a` and `'=a`), which
    // would make the CSV ambiguous and unreadable as input.
    let names: Vec<Cow<str>> = headers.iter().map(|h| csv_text(h, formula_guard)).collect();
    let mut written = HashMap::with_capacity(names.len());
    for (name, &key) in names.iter().zip(&headers) {
        if let Some(other) = written.insert(name.as_ref(), key) {
            bail!("keys {other:?} and {key:?} would both become the CSV header {name:?}");
        }
    }
    let mut writer = csv::Writer::from_writer(output);
    writer.write_record(names.iter().map(|name| name.as_bytes()))?;
    // Numbers, booleans, and nested values are written as JSON text through one
    // buffer, so a large nested value is charged to the budget before it is built.
    let mut text = ChargedBuffer {
        bytes: Vec::new(),
        budget,
    };
    for row in rows {
        for header in &headers {
            match row.get(*header) {
                None | Some(Value::Null) => writer.write_field("")?,
                Some(Value::String(s)) => {
                    writer.write_field(csv_text(s, formula_guard).as_bytes())?
                }
                Some(other) => {
                    text.bytes.clear();
                    serde_json::to_writer(&mut text, other)?;
                    writer.write_field(&text.bytes)?;
                }
            }
        }
        writer.write_record(None::<&[u8]>)?;
    }
    writer.flush()?;
    Ok(())
}

/// Fails once more than `remaining` bytes would be written.
struct LimitedWriter<W> {
    inner: W,
    remaining: u64,
}

impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() as u64 > self.remaining {
            return Err(std::io::Error::other(format!(
                "converted output would exceed the {} MiB limit",
                MAX_DATA_OUTPUT_BYTES >> 20
            )));
        }
        let written = self.inner.write(buf)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

// ---------------------------------------------------------------- audio / video

/// Demuxers for the advertised audio/video inputs. Playlist and concat demuxers (HLS,
/// ffconcat) that could pull other local files into the output are not on the list.
const MEDIA_DEMUXERS: &str = "aac,ac3,aiff,asf,au,avi,caf,dts,dv,eac3,flac,flv,matroska,mov,mp3,\
     mpeg,mpegts,mpegvideo,mxf,ogg,rm,tta,w64,wav,wv,yuv4mpegpipe";
/// FFmpeg reports progress about twice a second; a job silent this long is stuck.
const FFMPEG_STALL_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Only the end of FFmpeg's error output is shown, so only the end is kept.
const MAX_FFMPEG_STDERR: usize = 64 * 1024;
/// Fraction of input frames that may fail to decode before FFmpeg fails the job
/// instead of publishing a damaged result. FFmpeg's own default is 2/3.
const FFMPEG_MAX_ERROR_RATE: &str = "0.1";

static FFMPEG: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Locate and check FFmpeg once per process (blocking on first call).
pub fn ffmpeg_path() -> Option<&'static Path> {
    FFMPEG.get_or_init(locate_ffmpeg).as_deref()
}

/// `None` while the startup check is still running.
pub fn ffmpeg_status() -> Option<Option<&'static Path>> {
    FFMPEG.get().map(Option::as_deref)
}

/// Homebrew's bin directories (Apple Silicon, then Intel), searched after PATH. An app
/// opened from Finder or the Dock gets launchd's minimal PATH, which has neither.
#[cfg(target_os = "macos")]
const FALLBACK_FFMPEG_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];
#[cfg(not(target_os = "macos"))]
const FALLBACK_FFMPEG_DIRS: &[&str] = &[];

/// Candidate executables from absolute PATH entries, then the fallback directories.
/// Unlike `Command::new`, this never picks up an `ffmpeg` that sits next to the
/// application or in the working directory.
fn ffmpeg_candidates(path_var: &OsStr) -> impl Iterator<Item = PathBuf> + '_ {
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    std::env::split_paths(path_var)
        .filter(|dir| dir.is_absolute())
        .chain(FALLBACK_FFMPEG_DIRS.iter().map(PathBuf::from))
        .map(move |dir| dir.join(name))
}

fn locate_ffmpeg_in(path_var: &OsStr, timeout: Duration) -> Option<PathBuf> {
    ffmpeg_candidates(path_var).find(|candidate| {
        candidate.is_file() && probe_succeeds(ffmpeg_command(candidate).arg("-version"), timeout)
    })
}

fn locate_ffmpeg() -> Option<PathBuf> {
    locate_ffmpeg_in(
        &std::env::var_os("PATH").unwrap_or_default(),
        FFMPEG_PROBE_TIMEOUT,
    )
}

/// Longest a `-version` probe may run. A healthy FFmpeg answers in milliseconds;
/// a broken wrapper must not leave detection (and **Convert**) waiting forever.
const FFMPEG_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs a short FFmpeg probe, stopping it after `timeout`.
fn probe_succeeds(command: &mut Command, timeout: Duration) -> bool {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(10)),
            _ => {
                kill_tree(&mut child);
                return false;
            }
        }
    }
}

/// Stop FFmpeg and anything it started. Package managers such as Chocolatey put a
/// shim `ffmpeg.exe` on PATH that runs the real one as a child; killing only the shim
/// would leave the real encoder running and holding the staged output open.
fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let windows = std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        // Must run while the parent is alive: /T finds children through it.
        let _ = Command::new(windows.join("System32").join("taskkill.exe"))
            .args(["/T", "/F", "/PID"])
            .arg(child.id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    // `ffmpeg_command` makes FFmpeg lead its own process group, so a wrapper script's
    // encoder (which also holds our output pipes) is stopped with it.
    #[cfg(unix)]
    let _ = Command::new("kill")
        .args(["-KILL", "--"])
        .arg(format!("-{}", child.id()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
fn ffmpeg_command(ffmpeg: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = Command::new(ffmpeg);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(not(windows))]
fn ffmpeg_command(ffmpeg: &Path) -> Command {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(ffmpeg);
    // Its own process group, so `kill_tree` reaches everything it starts.
    cmd.process_group(0);
    cmd
}

fn ffmpeg_args(target: &str) -> &'static [&'static str] {
    match target {
        "mp3" => &["-vn", "-c:a", "libmp3lame", "-q:a", "2"],
        "wav" => &["-vn"],
        "flac" => &["-vn", "-c:a", "flac"],
        "ogg" => &["-vn", "-c:a", "libvorbis", "-q:a", "5"],
        "m4a" => &["-vn", "-c:a", "aac", "-b:a", "192k"],
        "opus" => &["-vn", "-c:a", "libopus", "-b:a", "128k"],
        "aac" => &["-vn", "-c:a", "aac", "-b:a", "192k"],
        "aiff" => &["-vn", "-c:a", "pcm_s16be"],
        "wma" => &["-vn", "-c:a", "wmav2", "-b:a", "192k"],
        "ac3" => &["-vn", "-c:a", "ac3", "-b:a", "384k"],
        "mp4" | "mov" | "m4v" => &[
            "-vf",
            "pad=ceil(iw/2)*2:ceil(ih/2)*2",
            "-c:v",
            "libx264",
            "-preset",
            "medium",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-movflags",
            "+faststart",
        ],
        "mkv" | "ts" | "flv" => &[
            "-vf",
            "pad=ceil(iw/2)*2:ceil(ih/2)*2",
            "-c:v",
            "libx264",
            "-preset",
            "medium",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
        ],
        "wmv" => &["-c:v", "wmv2", "-q:v", "4", "-c:a", "wmav2", "-b:a", "192k"],
        "ogv" => &[
            "-c:v",
            "libtheora",
            "-q:v",
            "7",
            "-c:a",
            "libvorbis",
            "-q:a",
            "5",
        ],
        "webm" => &[
            "-c:v",
            "libvpx-vp9",
            "-crf",
            "32",
            "-b:v",
            "0",
            "-c:a",
            "libopus",
        ],
        "avi" => &[
            "-c:v",
            "mpeg4",
            "-q:v",
            "5",
            "-c:a",
            "libmp3lame",
            "-q:a",
            "4",
        ],
        "webp" => &[
            "-an",
            "-vf",
            ANIMATION_FILTER,
            "-c:v",
            "libwebp_anim",
            "-quality",
            "75",
            "-loop",
            "0",
        ],
        _ => &[],
    }
}

/// Frame rate and size of animated GIF and WebP output.
const ANIMATION_FILTER: &str = "fps=12,scale='min(480,iw)':-2:flags=lanczos";

fn convert_media(input: &Path, output: &Path, target: &str, cancel: &AtomicBool) -> Result<()> {
    let ffmpeg = ffmpeg_path()
        .context("ffmpeg was not found on PATH — install it to convert audio/video")?;
    let input = FfmpegInput {
        path: input,
        demuxers: MEDIA_DEMUXERS,
        options: &[],
    };
    if target == "gif" {
        convert_gif(ffmpeg, input, output, cancel)?;
    } else {
        // `libwebp_anim` assembles the whole animation at the end, so its progress
        // reports stay at frame 0 until then; like the GIF palette pass, it has no
        // stall timeout.
        let stall_timeout = (target != "webp").then_some(FFMPEG_STALL_TIMEOUT);
        let args = ffmpeg_args(target);
        run_ffmpeg(ffmpeg, &[input], args, output, stall_timeout, cancel)?;
    }
    ensure!(
        std::fs::metadata(output)?.len() > 0,
        "ffmpeg produced an empty file"
    );
    Ok(())
}

/// Two passes: the first computes a palette from the whole video, the second applies
/// it while frames stream through. A single-pass `split`/`palettegen`/`paletteuse`
/// graph must hold every frame until the palette is ready at the end of the video.
fn convert_gif(
    ffmpeg: &Path,
    input: FfmpegInput,
    output: &Path,
    cancel: &AtomicBool,
) -> Result<()> {
    // Inside the staging directory, so it is cleaned up with the job.
    let scratch = output.parent().context("staged output has no directory")?;
    let palette = tempfile::Builder::new()
        .prefix("palette-")
        .suffix(".png")
        .tempfile_in(scratch)
        .context("cannot create GIF palette file")?;
    let palettegen = format!("{ANIMATION_FILTER},palettegen");
    let args = ["-an", "-vf", &palettegen, "-frames:v", "1", "-update", "1"];
    // FFmpeg reports progress only once every output has started, and `palettegen`
    // produces its single frame at the end, so this pass reports nothing until it
    // finishes. A stall timeout would stop long videos; it can still be cancelled.
    run_ffmpeg(ffmpeg, &[input], &args, palette.path(), None, cancel)
        .context("cannot generate GIF palette")?;
    let palette = FfmpegInput {
        path: palette.path(),
        demuxers: "png_pipe",
        options: &["-f", "png_pipe"],
    };
    let paletteuse = format!("[0:v]{ANIMATION_FILTER}[frames];[frames][1:v]paletteuse");
    let args = ["-an", "-filter_complex", &paletteuse, "-loop", "0"];
    run_ffmpeg(
        ffmpeg,
        &[input, palette],
        &args,
        output,
        Some(FFMPEG_STALL_TIMEOUT),
        cancel,
    )
}

/// `-abort_on empty_output_stream` fails a job when any output stream (such as the
/// audio track of a video) received nothing. Older FFmpeg builds only know
/// `empty_output`, which fails when no stream received anything.
fn abort_on_flags(ffmpeg: &Path) -> &'static str {
    static FLAGS: OnceLock<&'static str> = OnceLock::new();
    FLAGS.get_or_init(|| {
        let mut command = ffmpeg_command(ffmpeg);
        command.args([
            "-hide_banner",
            "-abort_on",
            "empty_output_stream",
            "-version",
        ]);
        if probe_succeeds(&mut command, FFMPEG_PROBE_TIMEOUT) {
            "empty_output_stream"
        } else {
            "empty_output"
        }
    })
}

/// Largest decoded AVIF accepted: the pixel limit at 16-bit RGBA, before compression.
const MAX_DECODED_AVIF_BYTES: u64 = MAX_IMAGE_PIXELS * 8;
/// Estimated FFmpeg memory per pixel while decoding an AVIF.
const AVIF_DECODE_BYTES_PER_PIXEL: u64 = 16;
/// Boxes read per AVIF container level; real files have a handful.
const MAX_AVIF_BOXES: usize = 4096;

/// Width and height an AVIF declares in its item properties (`meta/iprp/ipco/ispe`),
/// read from box headers without decoding. Every image item (the primary image, its
/// alpha plane, grid tiles and the grid canvas) has an `ispe`; the largest is used,
/// so a grid image is measured by its whole canvas.
fn avif_dimensions(file: &mut (impl Read + Seek)) -> Result<(u32, u32)> {
    let end = file.seek(SeekFrom::End(0))?;
    let find = |file: &mut _, start, end, kind: &[u8; 4]| -> Result<(u64, u64)> {
        child_boxes(file, start, end)?
            .into_iter()
            .find(|(found, ..)| found == kind)
            .map(|(_, start, end)| (start, end))
            .with_context(|| format!("no {} box", String::from_utf8_lossy(kind)))
    };
    let (meta, meta_end) = find(file, 0, end, b"meta")?;
    // `meta` is a full box: version and flags precede its children.
    let (iprp, iprp_end) = find(file, meta + 4, meta_end, b"iprp")?;
    let (ipco, ipco_end) = find(file, iprp, iprp_end, b"ipco")?;
    let mut largest: Option<(u32, u32)> = None;
    for (kind, start, end) in child_boxes(file, ipco, ipco_end)? {
        if &kind != b"ispe" {
            continue;
        }
        ensure!(end - start >= 12, "malformed ispe box");
        let mut ispe = [0u8; 12];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut ispe)?;
        // Version and flags, then 32-bit width and height.
        let width = u32::from_be_bytes([ispe[4], ispe[5], ispe[6], ispe[7]]);
        let height = u32::from_be_bytes([ispe[8], ispe[9], ispe[10], ispe[11]]);
        let area = |(w, h): (u32, u32)| u64::from(w) * u64::from(h);
        if largest.is_none_or(|size| area((width, height)) > area(size)) {
            largest = Some((width, height));
        }
    }
    largest.context("no ispe box")
}

/// The ISO-BMFF boxes directly inside `start..end`, as (type, content start, end).
fn child_boxes(
    file: &mut (impl Read + Seek),
    start: u64,
    end: u64,
) -> Result<Vec<([u8; 4], u64, u64)>> {
    let mut boxes = Vec::new();
    let mut position = start;
    while position + 8 <= end {
        ensure!(boxes.len() < MAX_AVIF_BOXES, "too many boxes");
        let mut header = [0u8; 8];
        file.seek(SeekFrom::Start(position))?;
        file.read_exact(&mut header)?;
        let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let kind = [header[4], header[5], header[6], header[7]];
        let (content, next) = match size {
            // Extends to the end of its container.
            0 => (position + 8, Some(end)),
            1 => {
                let mut large = [0u8; 8];
                file.read_exact(&mut large)?;
                (
                    position + 16,
                    position.checked_add(u64::from_be_bytes(large)),
                )
            }
            size => (position + 8, position.checked_add(u64::from(size))),
        };
        let next = next.filter(|&next| next >= content && next <= end);
        let next = next.context("malformed box size")?;
        boxes.push((kind, content, next));
        position = next;
    }
    Ok(boxes)
}

/// Decodes the primary AVIF image to a PNG in `scratch`. The `image` crate's AVIF
/// decoder needs the native dav1d library, so FFmpeg (libdav1d or libaom) decodes it.
fn decode_avif(input: &Path, scratch: &Path, cancel: &AtomicBool) -> Result<NamedTempFile> {
    let ffmpeg = ffmpeg_path().context("AVIF input needs FFmpeg, which was not found on PATH")?;
    let png = tempfile::Builder::new()
        .prefix("decoded-")
        .suffix(".png")
        .tempfile_in(scratch)
        .context("cannot create decoded AVIF file")?;
    let limit = MAX_DECODED_AVIF_BYTES.to_string();
    // Second line of defense behind `avif_dimensions`: the decoder refuses frames
    // larger than the pixel limit.
    let max_pixels = MAX_IMAGE_PIXELS.to_string();
    let args = [
        "-an",
        "-frames:v",
        "1",
        "-update",
        "1",
        "-c:v",
        "png",
        "-fs",
        &limit,
    ];
    // AVIF uses the ISO-BMFF ("mov") demuxer.
    let input = FfmpegInput {
        path: input,
        demuxers: "mov",
        options: &["-max_pixels", &max_pixels],
    };
    run_ffmpeg(
        ffmpeg,
        &[input],
        &args,
        png.path(),
        Some(FFMPEG_STALL_TIMEOUT),
        cancel,
    )
    .context("cannot decode AVIF")?;
    let size = std::fs::metadata(png.path())?.len();
    ensure!(size > 0, "cannot decode AVIF: FFmpeg produced no image");
    ensure!(
        size < MAX_DECODED_AVIF_BYTES,
        "image is too large to convert (the limit is {} megapixels)",
        MAX_IMAGE_PIXELS / 1_000_000
    );
    Ok(png)
}

/// Longest `-progress` line kept; real lines are a few dozen bytes.
const MAX_PROGRESS_LINE: usize = 256;

/// Watches FFmpeg's periodic `-progress` reports. They repeat unchanged values while
/// a job is stuck, so only a change in frames, output time, or output size (or the
/// final report) counts as progress.
#[derive(Default)]
struct ProgressTracker {
    /// Last value of each key in `PROGRESS_KEYS`.
    values: [Vec<u8>; 3],
}

const PROGRESS_KEYS: [&[u8]; 3] = [b"frame=", b"out_time_us=", b"total_size="];

impl ProgressTracker {
    fn advanced(&mut self, line: &[u8]) -> bool {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line == b"progress=end" {
            return true;
        }
        for (key, last) in PROGRESS_KEYS.iter().zip(&mut self.values) {
            if let Some(value) = line.strip_prefix(*key) {
                if value == last.as_slice() || value == b"N/A" {
                    return false;
                }
                last.clear();
                last.extend_from_slice(value);
                return true;
            }
        }
        false
    }
}

/// One FFmpeg input: only the `file` protocol and the listed demuxers may open it.
#[derive(Clone, Copy)]
struct FfmpegInput<'a> {
    path: &'a Path,
    demuxers: &'a str,
    /// Further input options, placed before `-i`.
    options: &'a [&'a str],
}

/// `stall_timeout` stops FFmpeg when its progress reports stop advancing for that
/// long; `None` for passes that cannot report progress.
fn run_ffmpeg(
    ffmpeg: &Path,
    inputs: &[FfmpegInput],
    args: &[&str],
    output: &Path,
    stall_timeout: Option<Duration>,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut command = ffmpeg_command(ffmpeg);
    command
        .args(["-y", "-nostdin", "-hide_banner", "-loglevel", "error"])
        .args(["-progress", "pipe:1"])
        .args(["-max_error_rate", FFMPEG_MAX_ERROR_RATE])
        .args(["-abort_on", abort_on_flags(ffmpeg)]);
    for input in inputs {
        command
            .args(["-protocol_whitelist", "file"])
            .args(["-format_whitelist", input.demuxers])
            .args(input.options)
            .arg("-i")
            .arg(input.path);
    }
    let mut child = command
        .args(args)
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run ffmpeg")?;

    // FFmpeg's progress reports on stdout show whether the job advances; stderr keeps
    // only its tail.
    let started = Instant::now();
    let last_progress = Arc::new(AtomicU64::new(0));
    let mut stdout = child.stdout.take().context("ffmpeg stdout")?;
    let progress = {
        let last_progress = Arc::clone(&last_progress);
        thread::spawn(move || {
            let mut tracker = ProgressTracker::default();
            let mut line = Vec::with_capacity(MAX_PROGRESS_LINE);
            let mut chunk = [0u8; 4096];
            while let Ok(read) = stdout.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                for &byte in &chunk[..read] {
                    if byte != b'\n' {
                        if line.len() < MAX_PROGRESS_LINE {
                            line.push(byte);
                        }
                        continue;
                    }
                    if tracker.advanced(&line) {
                        let elapsed =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        last_progress.store(elapsed, Ordering::Relaxed);
                    }
                    line.clear();
                }
            }
        })
    };
    let mut stderr = child.stderr.take().context("ffmpeg stderr")?;
    let errors = thread::spawn(move || {
        let mut tail = Vec::new();
        let mut chunk = [0u8; 8192];
        while let Ok(read) = stderr.read(&mut chunk) {
            if read == 0 {
                break;
            }
            tail.extend_from_slice(&chunk[..read]);
            if tail.len() > MAX_FFMPEG_STDERR {
                tail.drain(..tail.len() - MAX_FFMPEG_STDERR);
            }
        }
        tail
    });

    let stopped = loop {
        // Every failure after spawning goes through the cleanup below.
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(error) => break Err(anyhow!(error).context("failed to wait for ffmpeg")),
        }
        if cancel.load(Ordering::Relaxed) {
            break Err(anyhow!("cancelled"));
        }
        let since_progress = started
            .elapsed()
            .saturating_sub(Duration::from_millis(last_progress.load(Ordering::Relaxed)));
        if let Some(timeout) = stall_timeout
            && since_progress > timeout
        {
            break Err(anyhow!(
                "ffmpeg made no progress for {} minutes",
                timeout.as_secs() / 60
            ));
        }
        thread::sleep(Duration::from_millis(100));
    };
    let status = match stopped {
        Ok(status) => status,
        Err(error) => {
            kill_tree(&mut child);
            let _ = progress.join();
            let _ = errors.join();
            return Err(error);
        }
    };
    let _ = progress.join();
    let tail = errors.join().unwrap_or_default();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&tail);
        let msg = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("unknown error");
        bail!("ffmpeg: {msg}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::OutputPlanner;

    /// Skipping is fine locally; CI sets `var` so a missing dependency fails the test.
    fn require_unset(var: &str, reason: &str) {
        assert!(std::env::var_os(var).is_none(), "{var} is set but {reason}");
    }

    fn convert_to(
        input: &Path,
        directory: &Path,
        cat: Category,
        target: &str,
        opts: &Options,
    ) -> Result<PathBuf> {
        let (mut planner, errors) = OutputPlanner::new([input], [], Arc::default())?;
        if let Some((_, error)) = errors.into_iter().next() {
            return Err(error);
        }
        let plan = planner.plan(input, Some(directory), target, opts.overwrite)?;
        convert(input, plan, cat, target, opts, &AtomicBool::new(false))
    }

    #[test]
    fn image_to_every_target() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.png");
        image::RgbaImage::from_fn(300, 200, |x, y| image::Rgba([x as u8, y as u8, 128, 200]))
            .save(&src)
            .unwrap();
        for &t in Category::Image.targets() {
            let out = convert_to(&src, dir.path(), Category::Image, t, &Options::default())
                .unwrap_or_else(|e| panic!("{t}: {e:#}"));
            if t == "avif" {
                // No AVIF decoder is built in; check the ISO-BMFF brand instead.
                assert_eq!(&std::fs::read(&out).unwrap()[4..12], b"ftypavif");
                continue;
            }
            image::open(&out).unwrap_or_else(|e| panic!("reopen {t}: {e}"));
        }
    }

    #[test]
    fn outputs_keep_channels_and_tiff_keeps_16_bit() {
        use image::ColorType;
        let dir = tempfile::tempdir().unwrap();
        let gray16 = image::ImageBuffer::<image::Luma<u16>, _>::from_fn(8, 8, |x, y| {
            image::Luma([(x * 8000 + y) as u16])
        });
        let sources = [
            ("gray16.png", DynamicImage::ImageLuma16(gray16)),
            (
                "rgb.png",
                DynamicImage::ImageRgb8(image::RgbImage::new(8, 8)),
            ),
            (
                "gray_alpha.png",
                DynamicImage::ImageLumaA8(image::GrayAlphaImage::new(8, 8)),
            ),
        ];
        for (name, img) in sources {
            let src = dir.path().join(name);
            img.save(&src).unwrap();
            for &t in Category::Image.targets().iter().filter(|&&t| t != "avif") {
                let out = convert_to(&src, dir.path(), Category::Image, t, &Options::default())
                    .unwrap_or_else(|e| panic!("{name} -> {t}: {e:#}"));
                let color = image::open(&out)
                    .unwrap_or_else(|e| panic!("reopen {name} -> {t}: {e}"))
                    .color();
                let expected = match (name, t) {
                    ("gray16.png", "tiff" | "pnm") => Some(ColorType::L16),
                    ("rgb.png", "bmp" | "tiff" | "qoi" | "tga" | "webp" | "pnm") => {
                        Some(ColorType::Rgb8)
                    }
                    ("gray_alpha.png", "tga" | "pnm") => Some(ColorType::La8),
                    ("gray_alpha.png", "bmp") => Some(ColorType::Rgba8),
                    _ => None,
                };
                if let Some(expected) = expected {
                    assert_eq!(color, expected, "{name} -> {t}");
                }
            }
        }
    }

    #[test]
    fn resizing_transparent_images_leaves_no_dark_halo() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("edge.png");
        // Transparent black next to opaque white.
        image::RgbaImage::from_fn(64, 64, |x, _| {
            if x < 32 {
                image::Rgba([0, 0, 0, 0])
            } else {
                image::Rgba([255, 255, 255, 255])
            }
        })
        .save(&src)
        .unwrap();
        let opts = Options {
            resize: true,
            max_width: 16,
            max_height: 16,
            ..Options::default()
        };
        let out = convert_to(&src, &dir.path().join("out"), Category::Image, "png", &opts).unwrap();
        let img = image::open(out).unwrap();
        assert_eq!(img.color(), image::ColorType::Rgba8);
        for &image::Rgba([r, g, b, a]) in img.to_rgba8().pixels() {
            if a > 8 {
                assert!(r > 250 && g > 250 && b > 250, "{r},{g},{b},{a}");
            }
        }
    }

    #[test]
    fn jpeg_puts_transparency_on_white() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("logo.png");
        // Left half fully transparent black, right half opaque red.
        image::RgbaImage::from_fn(16, 16, |x, _| {
            if x < 8 {
                image::Rgba([0, 0, 0, 0])
            } else {
                image::Rgba([255, 0, 0, 255])
            }
        })
        .save(&src)
        .unwrap();
        let out = convert_to(
            &src,
            dir.path(),
            Category::Image,
            "jpg",
            &Options::default(),
        )
        .unwrap();
        let out = image::open(out).unwrap().into_rgb8();
        let near = |p: image::Rgb<u8>, want: [u8; 3]| {
            p.0.iter().zip(want).all(|(&a, b)| a.abs_diff(b) < 16)
        };
        assert!(
            near(*out.get_pixel(2, 8), [255, 255, 255]),
            "{:?}",
            out.get_pixel(2, 8)
        );
        assert!(
            near(*out.get_pixel(13, 8), [255, 0, 0]),
            "{:?}",
            out.get_pixel(13, 8)
        );
    }

    /// Writes a `width`×`height` PNG whose EXIF orientation says "rotate 90° clockwise".
    fn rotated_png(path: &Path, width: u32, height: u32) {
        use image::ImageEncoder;
        // Big-endian TIFF header + one IFD entry: Orientation (0x0112) = 6, rotate 90° CW.
        let exif = [
            b'M', b'M', 0, 42, 0, 0, 0, 8, 0, 1, 0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0, 0, 0, 0,
            0, 0, 0,
        ];
        let pixels = image::RgbImage::from_fn(width, height, |x, _| image::Rgb([x as u8, 0, 0]));
        let mut encoder = image::codecs::png::PngEncoder::new(File::create(path).unwrap());
        encoder.set_exif_metadata(exif.to_vec()).unwrap();
        encoder
            .write_image(
                pixels.as_raw(),
                width,
                height,
                image::ExtendedColorType::Rgb8,
            )
            .unwrap();
    }

    #[test]
    fn exif_orientation_is_applied() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("rotated.png");
        rotated_png(&src, 4, 2);
        let out = convert_to(
            &src,
            dir.path(),
            Category::Image,
            "bmp",
            &Options::default(),
        )
        .unwrap();
        let out = image::open(out).unwrap();
        assert_eq!((out.width(), out.height()), (2, 4));
    }

    #[test]
    fn ico_contains_standard_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let sizes = |name: &str, width: u32, height: u32| {
            let src = dir.path().join(name);
            image::RgbaImage::new(width, height).save(&src).unwrap();
            let out = convert_to(
                &src,
                dir.path(),
                Category::Image,
                "ico",
                &Options::default(),
            )
            .unwrap();
            let ico = std::fs::read(out).unwrap();
            let count = usize::from(u16::from_le_bytes([ico[4], ico[5]]));
            // ICONDIRENTRY width/height bytes; 0 means 256.
            let side = |b: u8| if b == 0 { 256 } else { u32::from(b) };
            (0..count)
                .map(|i| (side(ico[6 + i * 16]), side(ico[7 + i * 16])))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            sizes("big.png", 512, 512),
            [(256, 256), (48, 48), (32, 32), (16, 16)]
        );
        assert_eq!(
            sizes("wide.png", 600, 300),
            [(256, 128), (48, 24), (32, 16), (16, 8)]
        );
        assert_eq!(sizes("small.png", 40, 40), [(40, 40), (32, 32), (16, 16)]);
    }

    #[test]
    fn resize_fits_within_bounds_and_never_enlarges() {
        let dir = tempfile::tempdir().unwrap();
        let opts = Options {
            resize: true,
            max_width: 100,
            max_height: 100,
            ..Options::default()
        };
        let wide = dir.path().join("wide.png");
        image::RgbImage::new(400, 200).save(&wide).unwrap();
        let small = dir.path().join("small.png");
        image::RgbImage::new(50, 30).save(&small).unwrap();
        // Stored 400×200, displayed 200×400: the bounds apply to the upright image.
        let rotated = dir.path().join("rotated.png");
        rotated_png(&rotated, 400, 200);
        for (src, target, expected) in [
            (&wide, "jpg", (100, 50)),
            (&wide, "png", (100, 50)),
            (&small, "bmp", (50, 30)),
            (&rotated, "png", (50, 100)),
        ] {
            let out = convert_to(src, dir.path(), Category::Image, target, &opts).unwrap();
            let out = image::open(out).unwrap();
            assert_eq!((out.width(), out.height()), expected, "{src:?} -> {target}");
        }
    }

    /// A BMP header declaring `width`x`height` pixels, with no pixel data.
    fn bmp_header(width: i32, height: i32) -> Vec<u8> {
        let mut bmp = Vec::new();
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&54u32.to_le_bytes()); // file size (header only)
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes()); // pixel data offset
        bmp.extend_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
        bmp.extend_from_slice(&width.to_le_bytes());
        bmp.extend_from_slice(&height.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes()); // planes
        bmp.extend_from_slice(&24u16.to_le_bytes()); // bits per pixel
        bmp.extend_from_slice(&[0; 24]); // no compression, sizes, resolution, palette
        bmp
    }

    #[test]
    fn oversized_images_are_rejected_before_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("huge.bmp");
        std::fs::write(&src, bmp_header(20_000, 20_000)).unwrap();
        let error = convert_to(
            &src,
            dir.path(),
            Category::Image,
            "png",
            &Options::default(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("too large"), "{error:#}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn avif_inputs_decode_through_ffmpeg() {
        if ffmpeg_path().is_none() {
            require_unset("CONVERTLY_REQUIRE_FFMPEG", "ffmpeg is unavailable");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.png");
        image::RgbImage::from_pixel(64, 48, image::Rgb([200, 40, 40]))
            .save(&src)
            .unwrap();
        let opts = Options::default();
        let avif = convert_to(
            &src,
            &dir.path().join("avif"),
            Category::Image,
            "avif",
            &opts,
        )
        .unwrap();
        let png = convert_to(
            &avif,
            &dir.path().join("png"),
            Category::Image,
            "png",
            &opts,
        )
        .unwrap_or_else(|e| panic!("{e:#}"));
        let decoded = image::open(&png).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (64, 48));
        let image::Rgb([r, g, b]) = *decoded.get_pixel(32, 24);
        assert!(r > 170 && g < 80 && b < 80, "{r},{g},{b}");
        // Only the published PNG remains; the decoded intermediate was staged.
        assert_eq!(
            std::fs::read_dir(dir.path().join("png")).unwrap().count(),
            1
        );

        // Content wins over the extension, and a damaged AVIF fails cleanly.
        let broken = dir.path().join("broken.png");
        std::fs::write(&broken, b"\0\0\0\x1cftypavif\0\0\0\0junk").unwrap();
        let out = dir.path().join("broken");
        let error = convert_to(&broken, &out, Category::Image, "bmp", &opts).unwrap_err();
        assert!(
            format!("{error:#}").contains("cannot decode AVIF"),
            "{error:#}"
        );
        assert_eq!(std::fs::read_dir(out).unwrap().count(), 0);
    }

    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = (8 + payload.len() as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn avif_dimensions_are_read_from_item_properties() {
        // A file written by the AVIF encoder.
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.png");
        image::RgbImage::new(64, 48).save(&src).unwrap();
        let avif = convert_to(
            &src,
            dir.path(),
            Category::Image,
            "avif",
            &Options::default(),
        )
        .unwrap();
        let mut file = File::open(avif).unwrap();
        assert_eq!(avif_dimensions(&mut file).unwrap(), (64, 48));

        // A grid canvas larger than its tiles, a 64-bit box size, and truncation.
        let ispe = |w: u32, h: u32| {
            let payload = [[0; 4], w.to_be_bytes(), h.to_be_bytes()].concat();
            mp4_box(b"ispe", &payload)
        };
        let ipco = mp4_box(b"ipco", &[ispe(512, 512), ispe(1024, 768)].concat());
        let meta = mp4_box(b"meta", &[&[0; 4][..], &mp4_box(b"iprp", &ipco)].concat());
        let mut large = 1u32.to_be_bytes().to_vec();
        large.extend_from_slice(b"free");
        large.extend_from_slice(&16u64.to_be_bytes());
        let bytes = [mp4_box(b"ftyp", b"avif\0\0\0\0"), large, meta].concat();
        let mut cursor = std::io::Cursor::new(&bytes);
        assert_eq!(avif_dimensions(&mut cursor).unwrap(), (1024, 768));
        let mut cursor = std::io::Cursor::new(&bytes[..bytes.len() - 6]);
        assert!(avif_dimensions(&mut cursor).is_err());
    }

    #[test]
    fn oversized_avif_is_rejected_before_ffmpeg_decodes_it() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("huge.avif");
        let ispe = [[0; 4], 20_000u32.to_be_bytes(), 20_000u32.to_be_bytes()].concat();
        let ipco = mp4_box(b"ipco", &mp4_box(b"ispe", &ispe));
        let meta = mp4_box(b"meta", &[&[0; 4][..], &mp4_box(b"iprp", &ipco)].concat());
        let bytes = [mp4_box(b"ftyp", b"avif\0\0\0\0avifmif1"), meta].concat();
        std::fs::write(&src, bytes).unwrap();
        let out = dir.path().join("out");
        let error =
            convert_to(&src, &out, Category::Image, "png", &Options::default()).unwrap_err();
        assert!(format!("{error:#}").contains("20000×20000"), "{error:#}");
        assert_eq!(std::fs::read_dir(out).unwrap().count(), 0);
    }

    #[test]
    fn float_images_round_trip_through_hdr_and_exr() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.png");
        image::RgbImage::from_fn(16, 8, |x, y| image::Rgb([x as u8 * 16, y as u8 * 32, 200]))
            .save(&src)
            .unwrap();
        let hdr = convert_to(
            &src,
            dir.path(),
            Category::Image,
            "hdr",
            &Options::default(),
        )
        .unwrap();
        let exr = convert_to(
            &hdr,
            dir.path(),
            Category::Image,
            "exr",
            &Options::default(),
        )
        .unwrap();
        assert_eq!(image::open(&exr).unwrap().color(), image::ColorType::Rgb32F);
        let png = convert_to(
            &exr,
            dir.path(),
            Category::Image,
            "png",
            &Options::default(),
        )
        .unwrap();
        let back = image::open(&png).unwrap();
        assert_eq!(back.color(), image::ColorType::Rgb16);
        let (a, b) = (image::open(&src).unwrap().to_rgb8(), back.to_rgb8());
        // RGBE stores a shared exponent, so values come back approximately.
        assert!(
            a.pixels()
                .zip(b.pixels())
                .all(|(p, q)| { p.0.iter().zip(q.0).all(|(&x, y)| x.abs_diff(y) <= 2) })
        );
    }

    #[test]
    fn sniffed_supported_format_still_converts() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("actually-png.jpg");
        image::RgbImage::new(4, 4)
            .save_with_format(&src, ImageFormat::Png)
            .unwrap();
        convert_to(
            &src,
            dir.path(),
            Category::Image,
            "bmp",
            &Options::default(),
        )
        .unwrap();
    }

    #[test]
    fn memory_budget_blocks_until_released() {
        use std::sync::mpsc;
        use std::time::Duration;
        static BUDGET: MemoryBudget = MemoryBudget::new(100);
        let no_cancel = AtomicBool::new(false);
        let first = BUDGET.reserve(60, &no_cancel).unwrap();
        let (tx, rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _second = BUDGET.reserve(60, &AtomicBool::new(false)).unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        drop(first);
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        waiter.join().unwrap();
        // Oversized requests are clamped and run alone instead of deadlocking.
        drop(BUDGET.reserve(1_000, &no_cancel).unwrap());
    }

    #[test]
    fn memory_budget_waiter_stops_when_cancelled() {
        static BUDGET: MemoryBudget = MemoryBudget::new(100);
        let no_cancel = AtomicBool::new(false);
        let first = BUDGET.reserve(60, &no_cancel).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let waiter = std::thread::spawn(move || BUDGET.reserve(60, &flag).map(|_| ()));
        thread::sleep(Duration::from_millis(50));
        cancel.store(true, Ordering::Relaxed);
        let error = waiter.join().unwrap().unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error}");
        drop(first);
    }

    fn convert_text(name: &str, contents: &str, target: &str, opts: &Options) -> Result<String> {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join(name);
        std::fs::write(&src, contents).unwrap();
        let out = convert_to(&src, dir.path(), Category::Data, target, opts)?;
        Ok(std::fs::read_to_string(out).unwrap())
    }

    #[test]
    fn yaml_round_trip_keeps_ambiguous_scalars() {
        let original = serde_json::json!({
            "strings": ["yes", "no", "null", "~", "true", "0x1F", "010", "1e3", ".inf",
                "", " padded ", "a: b", "- item", "#hash", "multi\nline", "*alias", "&anchor"],
            "numbers": [0, -7, 18446744073709551615u64, 0.5, 1e300],
            "nested": {"empty_list": [], "empty_map": {}, "null": null, "bool": false},
        });
        let opts = Options::default();
        let yaml = convert_text("in.json", &original.to_string(), "yaml", &opts).unwrap();
        let json = convert_text("in.yaml", &yaml, "json", &opts).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&json).unwrap(),
            original,
            "{yaml}"
        );
    }

    #[test]
    fn yaml_alias_expansion_is_budgeted() {
        let mut yaml = format!("anchor: &s {}\nrefs: [", "x".repeat(4096));
        yaml.push_str(&vec!["*s"; 1000].join(","));
        yaml.push_str("]\n");
        let parse = |budget: ValueBudget| {
            serde_saphyr::with_deserializer_from_str_with_options(&yaml, yaml_options(), |de| {
                budget.seed().deserialize(de)
            })
        };
        let error = parse(ValueBudget::new(1024 * 1024)).unwrap_err();
        assert!(error.to_string().contains("memory limit"), "{error}");
        // The same document fits a budget large enough for its ~4 MB expansion.
        let value = parse(ValueBudget::new(8 * 1024 * 1024)).unwrap();
        assert_eq!(value["refs"].as_array().unwrap().len(), 1000);
    }

    #[test]
    fn csv_rows_are_charged_for_their_maps() {
        // One tiny cell per row still allocates a map per row.
        let rows = 1000;
        let csv = format!("a\n{}", "1\n".repeat(rows));
        let budget = ValueBudget::new(rows as u64 * MAP_NODE_BYTES);
        let error = read_csv(&csv, &budget).unwrap_err();
        assert!(format!("{error:#}").contains("memory limit"), "{error:#}");
        assert!(budget.exceeded.get());
        let budget = ValueBudget::new(rows as u64 * (MAP_NODE_BYTES + 4 * VALUE_NODE_BYTES));
        assert_eq!(
            read_csv(&csv, &budget).unwrap().as_array().unwrap().len(),
            rows
        );
    }

    #[test]
    fn wide_csv_records_are_rejected_before_parsing() {
        let wide = ",".repeat(MAX_CSV_COLUMNS);
        for csv in [
            format!("{wide}\n"),
            format!("a\n{wide}\n"),
            // A quoted comma is not a separator.
            format!("a\n\"{wide}\"\n"),
        ] {
            let result = check_csv_columns(&csv);
            assert_eq!(result.is_ok(), csv.contains('"'), "{result:?}");
        }
        let error = convert_text(
            "wide.csv",
            &format!("a\n{wide}\n"),
            "json",
            &Options::default(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("columns"), "{error:#}");
    }

    #[test]
    fn toml_parser_memory_is_charged() {
        let toml = format!("a = [{}1]", "1,".repeat(1000));
        let budget = ValueBudget::new(toml.len() as u64 * TOML_PARSER_BYTES_PER_INPUT_BYTE);
        let error = parse_with(&budget, "toml", &toml);
        assert!(error.is_err() && budget.exceeded.get());
    }

    #[test]
    fn in_memory_output_is_charged() {
        // TOML output is built in memory before it is written.
        let value = serde_json::json!({"a": vec![1; 1000]});
        let mut json = ByteCounter(0);
        serde_json::to_writer(&mut json, &value).unwrap();
        let output = tempfile::tempfile().unwrap();
        let limit = json.0 * TOML_SERIALIZER_BYTES_PER_JSON_BYTE;
        let budget = ValueBudget::new(limit - 1);
        let mut file = output.try_clone().unwrap();
        let error = write_data(
            value.clone(),
            &mut file,
            "toml",
            &Options::default(),
            &budget,
        );
        assert!(error.is_err() && budget.exceeded.get());
        let budget = ValueBudget::new(limit);
        write_data(value, &mut file, "toml", &Options::default(), &budget).unwrap();

        // A nested CSV cell is charged before its JSON text is built.
        let row = serde_json::json!([{"nested": vec!["x"; 1000]}]);
        let budget = ValueBudget::new(1000);
        let error = write_csv(&row, Vec::new(), true, &budget).unwrap_err();
        assert!(format!("{error:#}").contains("memory limit"), "{error:#}");
        assert!(write_csv(&row, Vec::new(), true, &ValueBudget::new(1 << 20)).is_ok());
    }

    #[test]
    fn documents_beyond_the_first_reservation_are_parsed_again() {
        // About 40 MiB of estimated memory from a 5 KiB file: more than the first
        // reservation (16 MiB), well within the document limit.
        let mut yaml = format!("s: &s {}\nl: &l [", "x".repeat(4096));
        yaml.push_str(&vec!["*s"; 100].join(","));
        yaml.push_str("]\nrefs: [");
        yaml.push_str(&vec!["*l"; 100].join(","));
        yaml.push_str("]\n");
        let json = convert_text("aliases.yaml", &yaml, "json", &Options::default()).unwrap();
        let value: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["refs"].as_array().unwrap().len(), 100);

        // TOML output of a 100 KiB document is charged about 25 MiB, also beyond the
        // first reservation; the retry starts the output again from scratch.
        let json = serde_json::json!({"a": vec![12345; 20_000]}).to_string();
        let toml = convert_text("ints.json", &json, "toml", &Options::default()).unwrap();
        let value: toml::Value = toml::from_str(&toml).unwrap();
        assert_eq!(value["a"].as_array().unwrap().len(), 20_000);
    }

    #[test]
    fn toml_dates_and_times_become_strings() {
        let toml = "date = 2026-12-18\ntime = 07:32:00\nlocal = 1979-05-27T07:32:00\n\
                    offset = 1979-05-27T07:32:00-08:00\n";
        let json = convert_text("dates.toml", toml, "json", &Options::default()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&json).unwrap(),
            serde_json::json!({
                "date": "2026-12-18",
                "time": "07:32:00",
                "local": "1979-05-27T07:32:00",
                "offset": "1979-05-27T07:32:00-08:00",
            })
        );
        // Only TOML input is unwrapped; the same key in JSON is ordinary data.
        let json = r#"{"$__toml_private_datetime": "2026-12-18"}"#;
        let yaml = convert_text("in.json", json, "yaml", &Options::default()).unwrap();
        assert!(yaml.contains("__toml_private_datetime"), "{yaml}");
    }

    #[test]
    fn integers_beyond_64_bits_are_rejected() {
        let opts = Options::default();
        for json in [
            r#"{"id": 18446744073709551616}"#,
            r#"[1, -9223372036854775809]"#,
        ] {
            let error = convert_text("big.json", json, "yaml", &opts).unwrap_err();
            assert!(format!("{error:#}").contains("64-bit range"), "{error:#}");
        }
        // Limits themselves, floats, and digits inside strings are fine.
        let json = r#"{"max": 18446744073709551615, "min": -9223372036854775808,
            "float": 1.8446744073709552e19, "text": "18446744073709551616 \" 1e999"}"#;
        let yaml = convert_text("ok.json", json, "yaml", &opts).unwrap();
        assert!(yaml.contains("18446744073709551615"), "{yaml}");
    }

    #[test]
    fn non_finite_numbers_are_rejected() {
        let opts = Options::default();
        for (name, contents) in [
            ("nan.toml", "a = nan\n"),
            ("inf.toml", "a = -inf\n"),
            ("inf.yaml", "a: .inf\n"),
        ] {
            // The YAML parser rejects them itself.
            let error = format!(
                "{:#}",
                convert_text(name, contents, "json", &opts).unwrap_err()
            );
            assert!(
                error.contains("no NaN or infinity") || error.contains("non-finite"),
                "{name}: {error}"
            );
        }
    }

    #[test]
    fn empty_tables_have_no_csv_columns() {
        let opts = Options::default();
        for json in ["[]", r#"{"items": []}"#, "[{}, {}]"] {
            let error = convert_text("empty.json", json, "csv", &opts).unwrap_err();
            assert!(
                format!("{error:#}").contains("at least one column"),
                "{error:#}"
            );
        }
        // A header-only CSV has no rows, and its header names are not kept.
        let json = convert_text("header.csv", "a,b\n", "json", &opts).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&json).unwrap(),
            serde_json::json!([])
        );
    }

    #[test]
    fn guarded_headers_that_collide_are_rejected() {
        let json = r#"[{"=total": 1, "'=total": 2}]"#;
        let error = convert_text("in.json", json, "csv", &Options::default()).unwrap_err();
        assert!(format!("{error:#}").contains("CSV header"), "{error:#}");
        let opts = Options {
            csv_formula_guard: false,
            ..Options::default()
        };
        assert!(convert_text("in.json", json, "csv", &opts).is_ok());
    }

    #[test]
    fn duplicate_keys_and_headers_are_rejected() {
        let opts = Options::default();
        for (name, contents) in [
            ("dup.json", r#"{"a": 1, "a": 2}"#),
            ("dup.yaml", "a: 1\na: 2\n"),
            ("dup.csv", "x,x\nfirst,second\n"),
        ] {
            let error = convert_text(name, contents, "json", &opts).unwrap_err();
            assert!(
                format!("{error:#}").contains("duplicate"),
                "{name}: {error:#}"
            );
        }
    }

    #[test]
    fn csv_scalars_keep_exact_integers_and_identifiers() {
        let csv = "v\n00042\n-007\n0\n-7\n+5\n18446744073709551615\n18446744073709551616\n0.5\n1e3\n1e400\ntrue\n00.5\n01e3\n";
        let json = convert_text("in.csv", csv, "json", &Options::default()).unwrap();
        let rows: Value = serde_json::from_str(&json).unwrap();
        let values: Vec<&Value> = rows.as_array().unwrap().iter().map(|r| &r["v"]).collect();
        assert_eq!(
            values,
            [
                &Value::from("00042"),
                &Value::from("-007"),
                &Value::from(0),
                &Value::from(-7),
                &Value::from(5),
                &Value::from(u64::MAX),
                &Value::from("18446744073709551616"),
                &Value::from(0.5),
                &Value::from(1000.0),
                &Value::from("1e400"),
                &Value::from(true),
                &Value::from(0.5),
                &Value::from(1000.0),
            ]
        );
    }

    #[test]
    fn csv_formulas_are_neutralized_unless_disabled() {
        let json = r#"[{"=1+1": "=HYPERLINK(\"http://example.invalid\")", "n": "@SUM(1,2)", "ok": "plain", "num": -5}]"#;
        let safe = convert_text("in.json", json, "csv", &Options::default()).unwrap();
        assert_eq!(
            safe,
            "'=1+1,n,num,ok\n\"'=HYPERLINK(\"\"http://example.invalid\"\")\",\"'@SUM(1,2)\",-5,plain\n"
        );
        let raw_opts = Options {
            csv_formula_guard: false,
            ..Options::default()
        };
        let raw = convert_text("in.json", json, "csv", &raw_opts).unwrap();
        assert!(raw.starts_with("=1+1,"), "{raw}");
    }

    #[test]
    fn sparse_csv_columns_are_capped() {
        let rows: Vec<String> = (0..=MAX_CSV_COLUMNS)
            .map(|i| format!(r#"{{"k{i}":0}}"#))
            .collect();
        let json = format!("[{}]", rows.join(","));
        let error = convert_text("sparse.json", &json, "csv", &Options::default()).unwrap_err();
        assert!(format!("{error:#}").contains("columns"), "{error:#}");
    }

    #[test]
    fn data_input_and_output_sizes_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("big.json");
        let file = File::create(&src).unwrap();
        file.set_len(MAX_DATA_INPUT_BYTES + 1).unwrap();
        drop(file);
        let error = convert_to(
            &src,
            dir.path(),
            Category::Data,
            "yaml",
            &Options::default(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("too large"), "{error:#}");

        let mut writer = LimitedWriter {
            inner: Vec::new(),
            remaining: 4,
        };
        writer.write_all(b"1234").unwrap();
        let error = writer.write_all(b"5").unwrap_err();
        assert!(error.to_string().contains("limit"), "{error}");
        assert_eq!(writer.inner, b"1234");
    }

    #[test]
    fn data_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.json");
        std::fs::write(
            &src,
            r#"[{"name":"a","n":1,"ok":true},{"name":"b","n":2.5,"ok":false}]"#,
        )
        .unwrap();
        for &t in Category::Data.targets() {
            let out = convert_to(
                &src,
                &dir.path().join(t),
                Category::Data,
                t,
                &Options::default(),
            )
            .unwrap_or_else(|e| panic!("{t}: {e:#}"));
            // Convert back to JSON and compare.
            let back = convert_to(
                &out,
                &dir.path().join(format!("back-{t}")),
                Category::Data,
                "json",
                &Options::default(),
            )
            .unwrap();
            let v: Value = serde_json::from_str(&std::fs::read_to_string(&back).unwrap()).unwrap();
            let rows = if t == "toml" { v["items"].clone() } else { v };
            assert_eq!(rows[1]["n"], 2.5, "{t}");
            assert_eq!(rows[0]["ok"], true, "{t}");
        }
    }

    #[test]
    fn csv_output_unwraps_a_single_table_key() {
        let dir = tempfile::tempdir().unwrap();
        let toml = dir.path().join("rows.toml");
        std::fs::write(&toml, "[[items]]\nid = 1\n\n[[items]]\nid = 2\n").unwrap();
        let json = dir.path().join("mixed.json");
        std::fs::write(&json, r#"{"items": [{"id": 1}, 2]}"#).unwrap();
        let opts = Options::default();
        let out = convert_to(&toml, dir.path(), Category::Data, "csv", &opts).unwrap();
        assert_eq!(std::fs::read_to_string(out).unwrap(), "id\n1\n2\n");
        // Arrays that are not rows stay a single JSON cell.
        let out = convert_to(&json, dir.path(), Category::Data, "csv", &opts).unwrap();
        assert_eq!(
            std::fs::read_to_string(out).unwrap(),
            "items\n\"[{\"\"id\"\":1},2]\"\n"
        );
    }

    #[test]
    fn utf8_bom_is_stripped_from_data_inputs() {
        let opts = Options::default();
        let cases = [
            ("bom.csv", "\u{feff}id,name\n1,Alice\n"),
            ("bom.json", "\u{feff}[{\"id\":1,\"name\":\"Alice\"}]"),
            ("bom.yaml", "\u{feff}- id: 1\n  name: Alice\n"),
            ("bom.toml", "\u{feff}[[items]]\nid = 1\nname = \"Alice\"\n"),
        ];
        for (name, contents) in cases {
            let json = convert_text(name, contents, "json", &opts)
                .unwrap_or_else(|e| panic!("{name}: {e:#}"));
            let parsed: Value = serde_json::from_str(&json).unwrap();
            let row = if name.ends_with(".toml") {
                &parsed["items"][0]
            } else {
                &parsed[0]
            };
            assert_eq!(row["id"], 1, "{name}");
            assert_eq!(row["name"], "Alice", "{name}");
        }
    }

    #[test]
    fn failed_jpeg_conversion_preserves_existing_output() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("wide.png");
        let output = dir.path().join("wide.jpg");
        image::RgbImage::new(65_536, 1).save(&input).unwrap();
        std::fs::write(&output, b"existing image").unwrap();
        let opts = Options {
            overwrite: true,
            ..Options::default()
        };
        assert!(convert_to(&input, dir.path(), Category::Image, "jpg", &opts).is_err());
        assert_eq!(std::fs::read(output).unwrap(), b"existing image");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn jpeg_flush_error_is_returned() {
        struct FailedDisk;
        impl Write for FailedDisk {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("simulated disk full"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = BufWriter::new(FailedDisk);
        let error = encode_jpeg(DynamicImage::new_rgb8(1, 1), &mut writer, 90).unwrap_err();
        assert!(format!("{error:#}").contains("simulated disk full"));
    }

    #[test]
    fn failed_data_conversion_preserves_existing_output() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("invalid.json");
        let output = dir.path().join("invalid.yaml");
        std::fs::write(&input, b"{").unwrap();
        std::fs::write(&output, b"previous data").unwrap();
        let opts = Options {
            overwrite: true,
            ..Options::default()
        };
        assert!(convert_to(&input, dir.path(), Category::Data, "yaml", &opts).is_err());
        assert_eq!(std::fs::read(output).unwrap(), b"previous data");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn successful_conversion_replaces_only_the_planned_destination() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("data.json");
        let output = dir.path().join("data.yaml");
        std::fs::write(&input, r#"{"updated":true}"#).unwrap();
        std::fs::write(&output, b"previous data").unwrap();
        let opts = Options {
            overwrite: true,
            ..Options::default()
        };
        convert_to(&input, dir.path(), Category::Data, "yaml", &opts).unwrap();
        assert_eq!(std::fs::read_to_string(output).unwrap(), "updated: true\n");
    }

    #[test]
    fn cross_format_batch_preserves_both_sources() {
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("batch.json");
        let yaml = dir.path().join("batch.yaml");
        std::fs::write(&json, r#"{"origin":"A"}"#).unwrap();
        std::fs::write(&yaml, "origin: B\n").unwrap();
        let (mut planner, errors) =
            OutputPlanner::new([json.as_path(), yaml.as_path()], [], Arc::default()).unwrap();
        assert!(errors.is_empty());
        let json_plan = planner.plan(&json, None, "yaml", true).unwrap();
        let yaml_plan = planner.plan(&yaml, None, "json", true).unwrap();
        let opts = Options {
            overwrite: true,
            ..Options::default()
        };
        let no_cancel = AtomicBool::new(false);
        let a = convert(&json, json_plan, Category::Data, "yaml", &opts, &no_cancel).unwrap();
        let b = convert(&yaml, yaml_plan, Category::Data, "json", &opts, &no_cancel).unwrap();
        assert_eq!(std::fs::read_to_string(json).unwrap(), r#"{"origin":"A"}"#);
        assert_eq!(std::fs::read_to_string(yaml).unwrap(), "origin: B\n");
        assert_eq!(std::fs::read_to_string(a).unwrap(), "origin: A\n");
        let converted: Value = serde_json::from_str(&std::fs::read_to_string(b).unwrap()).unwrap();
        assert_eq!(converted, serde_json::json!({"origin": "B"}));
    }

    #[test]
    fn failed_ffmpeg_conversion_preserves_existing_output() {
        if ffmpeg_path().is_none() {
            require_unset("CONVERTLY_REQUIRE_FFMPEG", "ffmpeg is unavailable");
            eprintln!("skipping FFmpeg failure test: ffmpeg is unavailable");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("broken.mp4");
        let output = dir.path().join("broken.wav");
        std::fs::write(&input, b"not a media file").unwrap();
        std::fs::write(&output, b"previous audio").unwrap();
        let opts = Options {
            overwrite: true,
            ..Options::default()
        };
        assert!(convert_to(&input, dir.path(), Category::Video, "wav", &opts).is_err());
        assert_eq!(std::fs::read(output).unwrap(), b"previous audio");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn repeated_progress_reports_are_not_progress() {
        let mut tracker = ProgressTracker::default();
        let report = |tracker: &mut ProgressTracker, lines: &[&str]| {
            lines
                .iter()
                .filter(|line| tracker.advanced(line.as_bytes()))
                .count()
        };
        let first = [
            "frame=10",
            "fps=0.0",
            "out_time_us=1000",
            "total_size=48",
            "progress=continue",
        ];
        assert_eq!(report(&mut tracker, &first), 3);
        // A stuck job keeps printing the same numbers.
        assert_eq!(report(&mut tracker, &first), 0);
        assert_eq!(report(&mut tracker, &["out_time_us=N/A", "frame=10\r"]), 0);
        assert_eq!(report(&mut tracker, &["frame=11"]), 1);
        assert_eq!(report(&mut tracker, &["progress=end"]), 1);
    }

    #[test]
    fn media_without_samples_is_rejected() {
        if ffmpeg_path().is_none() {
            require_unset("CONVERTLY_REQUIRE_FFMPEG", "ffmpeg is unavailable");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // A valid WAV header with an empty data chunk: without `-abort_on`, FFmpeg
        // exits successfully after writing a header-only file.
        let input = dir.path().join("empty.wav");
        let mut wav = b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
        wav.extend_from_slice(b"\x44\xac\0\0\x88\x58\x01\0\x02\0\x10\0data\0\0\0\0");
        std::fs::write(&input, wav).unwrap();
        let opts = Options {
            overwrite: true,
            ..Options::default()
        };
        for target in ["mp3", "wav"] {
            let output = dir.path().join(format!("empty.{target}"));
            std::fs::write(&output, b"previous audio").unwrap();
            let error =
                convert_to(&input, dir.path(), Category::Audio, target, &opts).expect_err(target);
            assert!(
                format!("{error:#}").contains("ffmpeg"),
                "{target}: {error:#}"
            );
            assert_eq!(std::fs::read(output).unwrap(), b"previous audio");
        }
    }

    #[test]
    fn ffmpeg_lookup_ignores_relative_path_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path_var =
            std::env::join_paths([Path::new("relative"), Path::new("."), dir.path()]).unwrap();
        let candidates: Vec<PathBuf> = ffmpeg_candidates(&path_var).collect();
        assert_eq!(candidates.len(), 1 + FALLBACK_FFMPEG_DIRS.len());
        assert!(candidates[0].starts_with(dir.path()));
        assert!(candidates.iter().all(|candidate| candidate.is_absolute()));
    }

    #[test]
    fn ffmpeg_lookup_skips_unusable_candidates() {
        let Some(real_ffmpeg) = ffmpeg_path() else {
            require_unset("CONVERTLY_REQUIRE_FFMPEG", "ffmpeg is unavailable");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        };
        std::fs::write(dir.path().join(name), b"not an executable").unwrap();
        let path_var = std::env::join_paths([dir.path(), real_ffmpeg.parent().unwrap()]).unwrap();
        assert_eq!(
            locate_ffmpeg_in(&path_var, FFMPEG_PROBE_TIMEOUT).as_deref(),
            Some(real_ffmpeg)
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_stops_ffmpeg_started_by_a_wrapper() {
        use std::os::unix::fs::PermissionsExt;
        let Some(real_ffmpeg) = ffmpeg_path() else {
            require_unset("CONVERTLY_REQUIRE_FFMPEG", "ffmpeg is unavailable");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        // Like a package-manager shim: runs FFmpeg as a child, not with exec.
        let wrapper = dir.path().join("ffmpeg");
        let script = format!("#!/bin/sh\n'{}' \"$@\"\n", real_ffmpeg.display());
        std::fs::write(&wrapper, script).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let src = dir.path().join("long.mp4");
        let ok = ffmpeg_command(real_ffmpeg)
            .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i"])
            .arg("testsrc=duration=30:size=640x480:rate=30")
            .args(["-c:v", "libx264", "-preset", "ultrafast"])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let output = dir.path().join("out.webm");
        let started = Instant::now();
        let worker = thread::spawn(move || {
            let input = FfmpegInput {
                path: &src,
                demuxers: MEDIA_DEMUXERS,
                options: &[],
            };
            let args = ffmpeg_args("webm");
            run_ffmpeg(&wrapper, &[input], args, &output, None, &flag)
        });
        thread::sleep(Duration::from_millis(500));
        cancel.store(true, Ordering::Relaxed);
        let error = worker.join().unwrap().unwrap_err();
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        // The encoder held the pipes; without killing its group this waited for it.
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn ffmpeg_lookup_skips_hanging_candidates() {
        use std::os::unix::fs::PermissionsExt;
        let Some(real_ffmpeg) = ffmpeg_path() else {
            require_unset("CONVERTLY_REQUIRE_FFMPEG", "ffmpeg is unavailable");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("ffmpeg");
        std::fs::write(&fake, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path_var = std::env::join_paths([dir.path(), real_ffmpeg.parent().unwrap()]).unwrap();
        let started = Instant::now();
        let found = locate_ffmpeg_in(&path_var, Duration::from_millis(500));
        assert_eq!(found.as_deref(), Some(real_ffmpeg));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ffmpeg_lookup_falls_back_to_homebrew_after_path() {
        // The PATH a Finder-launched app gets.
        let candidates: Vec<PathBuf> = ffmpeg_candidates(OsStr::new("/usr/bin:/bin")).collect();
        assert_eq!(
            candidates,
            [
                "/usr/bin/ffmpeg",
                "/bin/ffmpeg",
                "/opt/homebrew/bin/ffmpeg",
                "/usr/local/bin/ffmpeg"
            ]
            .map(PathBuf::from)
        );
    }

    /// Generate a short sample in `dir` for one media input extension.
    fn media_fixture(dir: &Path, ext: &str) -> PathBuf {
        let path = dir.join(format!("sample.{ext}"));
        let video = detect(&path) == Some(Category::Video);
        let mut cmd = ffmpeg_command(ffmpeg_path().unwrap());
        cmd.args(["-y", "-loglevel", "error"]);
        if video {
            let source = match ext {
                // DV and MXF only take broadcast frame sizes and rates.
                "dv" | "mxf" => "testsrc=duration=1:size=720x576:rate=25",
                _ => "testsrc=duration=1:size=64x48:rate=10",
            };
            cmd.args(["-f", "lavfi", "-i", source]);
        }
        // Raw elementary streams and YUV4MPEG carry no audio.
        if !matches!(ext, "m2v" | "y4m") {
            cmd.args(["-f", "lavfi", "-i", "sine=duration=1:sample_rate=48000"]);
        }
        let codecs: &[&str] = match ext {
            "mpg" | "mpeg" => &["-c:v", "mpeg2video", "-c:a", "mp2"],
            "vob" => &["-f", "vob", "-c:v", "mpeg2video", "-c:a", "mp2"],
            "m2v" => &["-c:v", "mpeg2video"],
            "y4m" => &["-pix_fmt", "yuv420p"],
            "dv" => &[
                "-c:v",
                "dvvideo",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "pcm_s16le",
                "-ac",
                "2",
            ],
            "mxf" => &["-c:v", "mpeg2video", "-c:a", "pcm_s16le"],
            "rm" => &["-c:v", "rv10", "-c:a", "ac3"],
            "rmvb" => &["-f", "rm", "-c:v", "rv10", "-c:a", "ac3"],
            "3gp" | "3g2" | "f4v" => &["-c:v", "libx264", "-c:a", "aac"],
            "divx" => &["-f", "avi"],
            "mts" | "m2ts" => &["-f", "mpegts"],
            "dts" => &["-c:a", "dca", "-strict", "-2"],
            "mp2" => &["-c:a", "mp2"],
            "mka" | "oga" => &["-c:a", "flac"],
            _ => &[],
        };
        cmd.args(codecs);
        let ok = cmd.arg("-shortest").arg(&path).status().unwrap().success();
        assert!(ok, "cannot generate {ext} fixture");
        path
    }

    #[test]
    fn every_media_input_extension_passes_the_demuxer_whitelist() {
        if ffmpeg_path().is_none() {
            require_unset("CONVERTLY_REQUIRE_FFMPEG", "ffmpeg is unavailable");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for ext in [
            "mp3", "mp2", "wav", "w64", "flac", "ogg", "oga", "m4a", "m4b", "aac", "opus", "wma",
            "aiff", "aif", "aifc", "ac3", "eac3", "dts", "mka", "caf", "wv", "tta", "au", "mp4",
            "mkv", "webm", "avi", "divx", "mov", "wmv", "asf", "flv", "f4v", "m4v", "mpg", "mpeg",
            "m2v", "vob", "ts", "mts", "m2ts", "3gp", "3g2", "ogv", "mxf", "rm", "rmvb", "dv",
            "y4m",
        ] {
            let src = media_fixture(dir.path(), ext);
            let cat = detect(&src).unwrap();
            // Some video fixtures have no audio track, so they are re-encoded as video.
            let target = if cat == Category::Video { "mkv" } else { "wav" };
            let out = dir.path().join(format!("out-{ext}"));
            convert_to(&src, &out, cat, target, &Options::default())
                .unwrap_or_else(|e| panic!("{ext}: {e:#}"));
        }
    }

    #[test]
    fn playlists_disguised_as_media_are_rejected() {
        if ffmpeg_path().is_none() {
            require_unset("CONVERTLY_REQUIRE_FFMPEG", "ffmpeg is unavailable");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let secret = media_fixture(dir.path(), "ts");
        let playlists = [
            format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n{}\n#EXT-X-ENDLIST\n",
                secret.display()
            ),
            format!("ffconcat version 1.0\nfile '{}'\n", secret.display()),
        ];
        for (i, playlist) in playlists.iter().enumerate() {
            let src = dir.path().join(format!("playlist{i}.mp4"));
            std::fs::write(&src, playlist).unwrap();
            let out = dir.path().join(format!("out{i}"));
            assert!(
                convert_to(&src, &out, Category::Video, "wav", &Options::default()).is_err(),
                "playlist {i} was converted"
            );
        }
    }

    #[test]
    fn cancelling_stops_ffmpeg_and_publishes_nothing() {
        if ffmpeg_path().is_none() {
            require_unset("CONVERTLY_REQUIRE_FFMPEG", "ffmpeg is unavailable");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("long.mp4");
        let ok = ffmpeg_command(ffmpeg_path().unwrap())
            .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i"])
            .arg("testsrc=duration=30:size=640x480:rate=30")
            .args(["-c:v", "libx264", "-preset", "ultrafast"])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let out = dir.path().join("out");
        let (mut planner, errors) =
            OutputPlanner::new([src.as_path()], [], Arc::default()).unwrap();
        assert!(errors.is_empty());
        let plan = planner.plan(&src, Some(&out), "webm", false).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let started = Instant::now();
        let worker = thread::spawn(move || {
            convert(
                &src,
                plan,
                Category::Video,
                "webm",
                &Options::default(),
                &flag,
            )
        });
        thread::sleep(Duration::from_millis(500));
        cancel.store(true, Ordering::Relaxed);
        let error = worker.join().unwrap().unwrap_err();
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
    }

    #[test]
    fn media_via_ffmpeg() {
        if ffmpeg_path().is_none() {
            require_unset("CONVERTLY_REQUIRE_FFMPEG", "ffmpeg is unavailable");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.mp4");
        let ok = ffmpeg_command(ffmpeg_path().unwrap())
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1:size=320x240:rate=15",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1",
                "-shortest",
            ])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        for &t in Category::Video.targets() {
            let out = convert_to(
                &src,
                &dir.path().join("video"),
                Category::Video,
                t,
                &Options::default(),
            )
            .unwrap_or_else(|e| panic!("{t}: {e:#}"));
            assert!(std::fs::metadata(&out).unwrap().len() > 0, "{t}");
        }
        // Two-pass GIF output is animated, not just the palette frame.
        let gif = File::open(dir.path().join("video/src.gif")).unwrap();
        let gif = image::codecs::gif::GifDecoder::new(BufReader::new(gif)).unwrap();
        let frames = image::AnimationDecoder::into_frames(gif).count();
        assert!(frames > 1, "{frames} GIF frames");
        let wav = dir.path().join("video/src.wav");
        for &t in Category::Audio.targets() {
            convert_to(
                &wav,
                &dir.path().join("audio"),
                Category::Audio,
                t,
                &Options::default(),
            )
            .unwrap_or_else(|e| panic!("{t}: {e:#}"));
        }
    }

    #[test]
    fn odd_dimension_video_converts_to_h264_targets() {
        if ffmpeg_path().is_none() {
            require_unset("CONVERTLY_REQUIRE_FFMPEG", "ffmpeg is unavailable");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("odd.mkv");
        let ok = ffmpeg_command(ffmpeg_path().unwrap())
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1:size=65x49:rate=10",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv444p",
            ])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        for target in ["mp4", "mkv"] {
            let out = convert_to(
                &src,
                &dir.path().join(target),
                Category::Video,
                target,
                &Options::default(),
            )
            .unwrap_or_else(|e| panic!("{target}: {e:#}"));
            assert!(std::fs::metadata(&out).unwrap().len() > 0, "{target}");
        }
    }
}
