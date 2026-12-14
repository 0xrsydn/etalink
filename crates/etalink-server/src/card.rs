//! The link-preview card renderer.
//!
//! [`render`] is a pure function from a [`CardStyle`], a title, and an optional
//! description to the bytes of a 1200x630, 8-bit PNG. It reads no file and no
//! upload byte: the only inputs are the operator's style and two strings, and the
//! only outputs are PNG bytes. The two faces of the style draw every character:
//! the embedded DejaVu Sans faces, or the operator's font files, which
//! [`CardFont::decode`] checks once at startup. A character a face lacks draws
//! glyph 0 of that face, the missing-glyph box in the embedded faces. Text is laid out left to right with no shaping, so
//! right-to-left scripts and complex scripts render as isolated glyphs. The
//! result is deterministic for one build and one style.
//!
//! All text stays inside the text box of the style (left edge, top edge, and
//! width), so a template can keep the rest of the card for artwork. Lines are
//! fitted by glyph advances, and drawing is clipped to the box, so ink that
//! reaches beyond its advance (a combining mark, a stacked accent) is cut at
//! the edge instead of leaving the box.
//!
//! The operator's optional template is decoded once at startup by
//! [`Template::decode`], which accepts only a PNG of exactly 1200x630 and
//! normalises every colour type and bit depth to 8-bit RGBA.

use std::fmt;
use std::io::Cursor;
use std::sync::Arc;

use ab_glyph::{Font, FontRef, GlyphId, PxScale, PxScaleFont, ScaleFont, point};

/// Card width in pixels.
pub const CARD_WIDTH: u32 = 1200;
/// Card height in pixels.
pub const CARD_HEIGHT: u32 = 630;

/// Default left and top edge of the text box, the space the default text box
/// keeps on its right, and the space below the site name.
pub const MARGIN: u32 = 80;
/// Narrowest text box.
pub const MIN_TEXT_WIDTH: u32 = 200;

// Sizes are font sizes in pixels (the em square, as in CSS), not line heights.

/// Smallest and largest font size.
pub const MIN_FONT_PX: u32 = 8;
/// See [`MIN_FONT_PX`].
pub const MAX_FONT_PX: u32 = 200;
/// Most title sizes, and most lines of a title or a description.
pub const MAX_TITLE_SIZES: usize = 8;
/// See [`MAX_TITLE_SIZES`].
pub const MAX_LINES: u32 = 8;
/// Smallest and largest line height, in percent of the font size.
pub const MIN_LINE_HEIGHT: u32 = 80;
/// See [`MIN_LINE_HEIGHT`].
pub const MAX_LINE_HEIGHT: u32 = 300;
/// Largest title tracking in either direction, in pixels.
pub const MAX_TRACKING: i32 = 20;
/// Largest gap between the title block and the description, in pixels.
pub const MAX_DESCRIPTION_GAP: u32 = 200;
/// Characters of any text that enter layout. Anything beyond is dropped before
/// measuring, which bounds the work for hostile input.
const MAX_LAYOUT_CHARS: usize = 1000;
/// Version of the drawing code, mixed into entity tags so a layout change
/// invalidates every cached card.
pub const RENDER_VERSION: u32 = 4;

/// Largest template file the server reads.
pub const MAX_TEMPLATE_BYTES: u64 = 8 * 1024 * 1024;
/// Largest font file the server reads.
pub const MAX_FONT_BYTES: u64 = 32 * 1024 * 1024;

const BOLD_FONT: &[u8] = include_bytes!("../assets/fonts/DejaVuSans-Bold.ttf");
const REGULAR_FONT: &[u8] = include_bytes!("../assets/fonts/DejaVuSans.ttf");

/// A colour as red, green, and blue bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub [u8; 3]);

impl Rgb {
    /// Parses `#` followed by exactly six hexadecimal digits (either case).
    pub fn parse(text: &str) -> Option<Self> {
        let digits = text.strip_prefix('#')?;
        if digits.len() != 6 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let channel = |at: usize| u8::from_str_radix(&digits[at..at + 2], 16).ok();
        Some(Self([channel(0)?, channel(2)?, channel(4)?]))
    }
}

/// Why a template could not be decoded, or a card could not be drawn. The text
/// never includes input bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardError(String);

impl CardError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for CardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CardError {}

/// A decoded template: 1200x630 pixels as 8-bit RGBA.
#[derive(Clone, PartialEq, Eq)]
pub struct Template {
    rgba: Vec<u8>,
}

impl fmt::Debug for Template {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Template")
            .field("bytes", &self.rgba.len())
            .finish()
    }
}

impl Template {
    /// Decodes a PNG that is exactly [`CARD_WIDTH`] x [`CARD_HEIGHT`].
    ///
    /// Every colour type and bit depth is normalised to 8-bit RGBA. An animated
    /// PNG, a PNG of another size, and malformed or truncated input are errors.
    /// The size is checked from the header before any pixel buffer exists, so
    /// the decoder never allocates for a declared size it would refuse.
    pub fn decode(bytes: &[u8]) -> Result<Self, CardError> {
        let expected = pixel_count() * 4;
        let mut decoder = png::Decoder::new(Cursor::new(bytes));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        decoder.set_limits(png::Limits {
            bytes: 64 * 1024 * 1024,
        });
        let mut reader = decoder
            .read_info()
            .map_err(|_| CardError::new("is not a valid PNG"))?;
        let info = reader.info();
        if info.width != CARD_WIDTH || info.height != CARD_HEIGHT {
            return Err(CardError::new(format!(
                "must be exactly {CARD_WIDTH}x{CARD_HEIGHT} pixels"
            )));
        }
        if info.animation_control.is_some() {
            return Err(CardError::new("must not be an animated PNG"));
        }
        let (color, depth) = reader.output_color_type();
        if depth != png::BitDepth::Eight {
            return Err(CardError::new("has an unsupported bit depth"));
        }
        let channels = match color {
            png::ColorType::Grayscale => 1,
            png::ColorType::GrayscaleAlpha => 2,
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => 4,
            png::ColorType::Indexed => {
                return Err(CardError::new("has an unsupported color type"));
            }
        };
        let size = reader
            .output_buffer_size()
            .filter(|size| *size == pixel_count() * channels)
            .ok_or_else(|| CardError::new("has an unexpected size"))?;
        let mut raw = vec![0_u8; size];
        let frame = reader
            .next_frame(&mut raw)
            .map_err(|_| CardError::new("is not a valid PNG"))?;
        if frame.width != CARD_WIDTH || frame.height != CARD_HEIGHT {
            return Err(CardError::new("has an unexpected size"));
        }
        // Read to the end of the stream so trailing damage is an error too.
        reader
            .finish()
            .map_err(|_| CardError::new("is not a valid PNG"))?;
        let mut rgba = Vec::with_capacity(expected);
        for pixel in raw.chunks_exact(channels) {
            match channels {
                1 => rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], 255]),
                2 => rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]),
                3 => rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]),
                _ => rgba.extend_from_slice(pixel),
            }
        }
        Ok(Self { rgba })
    }

    /// The pixels as 8-bit RGBA, row by row.
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }
}

/// A font for the card: an embedded face, or the bytes of an operator's file.
///
/// Two fonts are equal when their bytes are equal.
#[derive(Clone)]
pub struct CardFont {
    data: FontData,
}

#[derive(Clone)]
enum FontData {
    Embedded(&'static [u8]),
    Loaded(Arc<[u8]>),
}

impl CardFont {
    /// The embedded DejaVu Sans Bold face.
    pub fn bold() -> Self {
        Self {
            data: FontData::Embedded(BOLD_FONT),
        }
    }

    /// The embedded DejaVu Sans face.
    pub fn regular() -> Self {
        Self {
            data: FontData::Embedded(REGULAR_FONT),
        }
    }

    /// Checks the bytes of a TrueType or OpenType font file and keeps them.
    ///
    /// The first face of a collection is used. A file that does not parse, or
    /// that declares no usable em square, line height, or glyph, is an error.
    ///
    /// These checks catch a wrong file, not a hostile one. The font file is
    /// trusted like the configuration file that names it: a font crafted to
    /// cost much memory or time when a glyph is outlined (for example nested
    /// composite glyphs) passes here and costs that much at every render.
    pub fn decode(bytes: Vec<u8>) -> Result<Self, CardError> {
        let font = Self {
            data: FontData::Loaded(bytes.into()),
        };
        let face = font.face()?;
        let em = face.units_per_em().unwrap_or(0.0);
        let height = face.height_unscaled();
        if !(em.is_finite() && em > 0.0 && height.is_finite() && height > 0.0)
            || face.glyph_count() == 0
        {
            return Err(CardError::new("is not a usable font"));
        }
        Ok(font)
    }

    /// The bytes of the font file.
    pub fn bytes(&self) -> &[u8] {
        match &self.data {
            FontData::Embedded(bytes) => bytes,
            FontData::Loaded(bytes) => bytes,
        }
    }

    /// Parses the table directory. [`Self::decode`] has done so before for a
    /// loaded font, so an error here means an unusable embedded face.
    fn face(&self) -> Result<FontRef<'_>, CardError> {
        FontRef::try_from_slice(self.bytes()).map_err(|_| CardError::new("is not a valid font"))
    }
}

impl fmt::Debug for CardFont {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CardFont")
            .field("embedded", &matches!(self.data, FontData::Embedded(_)))
            .field("bytes", &self.bytes().len())
            .finish()
    }
}

impl PartialEq for CardFont {
    fn eq(&self, other: &Self) -> bool {
        self.bytes() == other.bytes()
    }
}

impl Eq for CardFont {}

/// One title size and the most lines a title may take at that size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TitleSize {
    /// Font size in pixels.
    pub size: u32,
    /// Most lines.
    pub lines: u32,
}

/// The operator's look for every card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardStyle {
    /// Title colour.
    pub title_color: Rgb,
    /// Description and site-name colour.
    pub description_color: Rgb,
    /// Solid background, also drawn under a template's transparent pixels.
    pub background_color: Rgb,
    /// Template pixels that replace the solid background.
    pub template: Option<Template>,
    /// Site name, drawn at the bottom left of the text box when
    /// [`Self::draw_site_name`] is set.
    pub site_name: Option<String>,
    /// Left edge of the text box in pixels.
    pub text_left: u32,
    /// Top edge of the text box in pixels: the top of the first title line.
    pub text_top: u32,
    /// Width of the text box in pixels. No text is laid out wider than this.
    pub text_width: u32,
    /// Whether the card shows the site name.
    pub draw_site_name: bool,
    /// The account of the site on X, as `@` and the handle. The card does not
    /// show it; the preview page gives it as `twitter:site`.
    pub twitter_site: Option<String>,
    /// Face of the title.
    pub title_font: CardFont,
    /// Face of the description and the site name.
    pub description_font: CardFont,
    /// Title sizes, tried in order. The title is drawn at the first size at
    /// which all of it fits; a title that fits at none is cut at the last size.
    pub title_sizes: Vec<TitleSize>,
    /// Title line pitch in percent of the size.
    pub title_line_height: u32,
    /// Pixels added after every title glyph; negative sets the glyphs closer.
    pub title_tracking: i32,
    /// Description font size in pixels.
    pub description_size: u32,
    /// Most description lines.
    pub description_lines: u32,
    /// Description line pitch in percent of the size.
    pub description_line_height: u32,
    /// Pixels between the title block and the description.
    pub description_gap: u32,
    /// Site-name font size in pixels.
    pub site_name_size: u32,
}

impl Default for CardStyle {
    fn default() -> Self {
        Self {
            title_color: Rgb([0xff, 0xff, 0xff]),
            description_color: Rgb([0xc0, 0xc8, 0xd0]),
            background_color: Rgb([0x10, 0x14, 0x18]),
            template: None,
            site_name: None,
            text_left: MARGIN,
            text_top: MARGIN,
            text_width: CARD_WIDTH - 2 * MARGIN,
            draw_site_name: true,
            twitter_site: None,
            title_font: CardFont::bold(),
            description_font: CardFont::regular(),
            title_sizes: vec![TitleSize { size: 56, lines: 3 }],
            title_line_height: 120,
            title_tracking: 0,
            description_size: 28,
            description_lines: 2,
            description_line_height: 130,
            description_gap: 16,
            site_name_size: 24,
        }
    }
}

impl CardStyle {
    /// The height in pixels of the tallest text block this style can draw: the
    /// tallest title block, the gap, and every description line.
    pub fn tallest_text(&self) -> u64 {
        let title = self
            .title_sizes
            .iter()
            .map(|step| {
                u64::from(step.lines).saturating_mul(pitch(step.size, self.title_line_height))
            })
            .max()
            .unwrap_or(0);
        let description = u64::from(self.description_lines)
            .saturating_mul(pitch(self.description_size, self.description_line_height));
        title
            .saturating_add(u64::from(self.description_gap))
            .saturating_add(description)
    }
}

/// The line pitch in whole pixels: `percent` of `size`, rounded half up.
fn pitch(size: u32, percent: u32) -> u64 {
    (u64::from(size) * u64::from(percent) + 50) / 100
}

fn pixel_count() -> usize {
    CARD_WIDTH as usize * CARD_HEIGHT as usize
}

/// Draws one card and returns it as PNG bytes.
///
/// `title` and `description` are untrusted: control characters count as
/// whitespace, runs of whitespace collapse, and only the first characters enter
/// layout. This function does not panic on any input.
pub fn render(
    style: &CardStyle,
    title: &str,
    description: Option<&str>,
) -> Result<Vec<u8>, CardError> {
    let title_font = style.title_font.face()?;
    let description_font = style.description_font.face()?;
    let mut canvas = Canvas::new(style);

    let title_text = clean(title);
    let description_text = description.map(clean).filter(|text| !text.is_empty());
    let left = style.text_left as f32;
    let top = style.text_top as f32;
    let width = style.text_width as f32;

    let (title_step, title_face, title_lines) = fit_title(
        &title_font,
        &style.title_sizes,
        style.title_tracking,
        &title_text,
        width,
    )?;
    let title_pitch = pitch(title_step.size, style.title_line_height) as f32;
    // Left and top inclusive, right and bottom exclusive. The sums cannot
    // overflow: the fields are `u32` and the arithmetic is `i64`.
    let text_box = Clip {
        left: i64::from(style.text_left),
        top: i64::from(style.text_top),
        right: i64::from(style.text_left) + i64::from(style.text_width),
        bottom: i64::from(CARD_HEIGHT),
    };
    let mut baseline = top + title_face.ascent();
    for line in &title_lines {
        canvas.text(
            &title_face,
            line,
            left,
            baseline,
            style.title_color,
            text_box,
        );
        baseline += title_pitch;
    }

    if let Some(text) = &description_text {
        let face = Face::new(&description_font, style.description_size, 0);
        let lines = wrap(&face, text, width, style.description_lines);
        let pitch = pitch(style.description_size, style.description_line_height) as f32;
        // Below the title block, with a gap.
        let mut baseline = top
            + title_lines.len() as f32 * title_pitch
            + style.description_gap as f32
            + face.ascent();
        for line in &lines {
            canvas.text(
                &face,
                line,
                left,
                baseline,
                style.description_color,
                text_box,
            );
            baseline += pitch;
        }
    }

    if style.draw_site_name
        && let Some(site) = &style.site_name
    {
        let face = Face::new(&description_font, style.site_name_size, 0);
        let lines = wrap(&face, &clean(site), width, 1);
        if let Some(line) = lines.first() {
            // The line ends one margin above the bottom of the card.
            let bottom = CARD_HEIGHT - MARGIN;
            let baseline = bottom as f32 + face.descent();
            let site_box = Clip {
                bottom: i64::from(bottom),
                ..text_box
            };
            canvas.text(
                &face,
                line,
                left,
                baseline,
                style.description_color,
                site_box,
            );
        }
    }

    canvas.encode()
}

/// Maps control characters to spaces and bounds the length. Whitespace runs
/// collapse later, during wrapping.
fn clean(text: &str) -> String {
    text.chars()
        .take(MAX_LAYOUT_CHARS)
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

/// One face at one size, with the space added after every glyph.
struct Face<'a> {
    font: PxScaleFont<&'a FontRef<'a>>,
    tracking: f32,
}

impl<'a> Face<'a> {
    /// `px` is the font size: the em square, as in CSS. `ab_glyph` scales by
    /// the line height (ascent minus descent) instead, hence the conversion.
    fn new(font: &'a FontRef<'a>, px: u32, tracking: i32) -> Self {
        let height = font.height_unscaled();
        let em = font.units_per_em().unwrap_or(height);
        Self {
            font: font.as_scaled(PxScale::from(px as f32 * height / em)),
            tracking: tracking as f32,
        }
    }

    fn ascent(&self) -> f32 {
        self.font.ascent()
    }

    /// Negative: the distance from the baseline down to the lowest glyph edge.
    fn descent(&self) -> f32 {
        self.font.descent()
    }

    /// The pen movement for `character`, never negative. A character without a
    /// glyph advances like the missing-glyph box.
    fn advance(&self, character: char) -> f32 {
        (self.font.h_advance(self.font.glyph_id(character)) + self.tracking).max(0.0)
    }

    /// The pen movement over `text` in pixels.
    fn measure(&self, text: &str) -> f32 {
        text.chars()
            .map(|character| self.advance(character))
            .sum::<f32>()
    }

    /// The room the last glyph of a line needs beyond the pen movement: with
    /// negative tracking the pen moves less than the glyph is wide.
    fn slack(&self) -> f32 {
        (-self.tracking).max(0.0)
    }
}

/// The pixels a text may touch: left and top inclusive, right and bottom
/// exclusive.
#[derive(Clone, Copy)]
struct Clip {
    left: i64,
    top: i64,
    right: i64,
    bottom: i64,
}

impl Clip {
    fn holds(&self, x: i64, y: i64) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

/// The title size, face, and lines: the first of `sizes` at which the whole
/// title fits, else the last size with the title cut.
fn fit_title<'a>(
    font: &'a FontRef<'a>,
    sizes: &[TitleSize],
    tracking: i32,
    text: &str,
    max_width: f32,
) -> Result<(TitleSize, Face<'a>, Vec<String>), CardError> {
    let Some((smallest, larger)) = sizes.split_last() else {
        return Err(CardError::new("the card style has no title size"));
    };
    for step in larger {
        let face = Face::new(font, step.size, tracking);
        let (fitted, truncated) = wrap_checked(&face, text, max_width, step.lines);
        if !truncated {
            return Ok((*step, face, fitted));
        }
    }
    let face = Face::new(font, smallest.size, tracking);
    let lines = wrap(&face, text, max_width, smallest.lines);
    Ok((*smallest, face, lines))
}

/// Greedy word wrap into at most `max_lines` lines no wider than `max_width`,
/// measured by glyph advances.
///
/// A word wider than a line breaks inside the word. When text remains after the
/// last line, that line ends in `…`.
fn wrap(face: &Face, text: &str, max_width: f32, max_lines: u32) -> Vec<String> {
    wrap_checked(face, text, max_width, max_lines).0
}

/// [`wrap`], and whether the text does not fit: text remained after the last
/// line, or one glyph alone is wider than a line.
fn wrap_checked(face: &Face, text: &str, max_width: f32, max_lines: u32) -> (Vec<String>, bool) {
    let max_lines = max_lines as usize;
    let max_width = max_width - face.slack();
    let space = face.advance(' ');
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_width = 0.0_f32;
    let mut truncated = false;
    let mut oversized = false;

    'words: for word in text.split(char::is_whitespace).filter(|w| !w.is_empty()) {
        let word_width = face.measure(word);
        let separator = if current.is_empty() { 0.0 } else { space };
        if current_width + separator + word_width <= max_width {
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(word);
            current_width += separator + word_width;
            continue;
        }
        if !current.is_empty() {
            if lines.len() >= max_lines {
                truncated = true;
                break;
            }
            lines.push(std::mem::take(&mut current));
            current_width = 0.0;
        }
        if word_width <= max_width {
            current.push_str(word);
            current_width = word_width;
            continue;
        }
        // A word longer than a line: break inside it.
        for character in word.chars() {
            let width = face.advance(character);
            // Such a glyph gets a line of its own and is cut by the text box.
            oversized |= width > max_width;
            if current_width + width > max_width && !current.is_empty() {
                if lines.len() >= max_lines {
                    truncated = true;
                    break 'words;
                }
                lines.push(std::mem::take(&mut current));
                current_width = 0.0;
            }
            current.push(character);
            current_width += width;
        }
    }
    if !truncated && !current.is_empty() {
        if lines.len() < max_lines {
            lines.push(current);
        } else {
            truncated = true;
        }
    }
    if truncated && let Some(last) = lines.last_mut() {
        while !last.is_empty() && face.measure(&format!("{last}…")) > max_width {
            last.pop();
        }
        while last.ends_with(' ') {
            last.pop();
        }
        last.push('…');
    }
    (lines, truncated || oversized)
}

/// An RGB canvas.
struct Canvas {
    pixels: Vec<u8>,
}

impl Canvas {
    fn new(style: &CardStyle) -> Self {
        let mut pixels = Vec::with_capacity(pixel_count() * 3);
        match &style.template {
            Some(template) => {
                let [br, bg, bb] = style.background_color.0;
                for pixel in template.rgba().chunks_exact(4) {
                    let alpha = u32::from(pixel[3]);
                    for (source, under) in pixel[..3].iter().zip([br, bg, bb]) {
                        pixels.push(mix(*source, under, alpha));
                    }
                }
            }
            None => {
                for _ in 0..pixel_count() {
                    pixels.extend_from_slice(&style.background_color.0);
                }
            }
        }
        Self { pixels }
    }

    /// Draws `text` with its first baseline at (`x`, `baseline`). Only the
    /// pixels inside `clip` change.
    fn text(&mut self, face: &Face, text: &str, x: f32, baseline: f32, color: Rgb, clip: Clip) {
        let font = &face.font;
        let mut cursor = x;
        for character in text.chars() {
            let id: GlyphId = font.glyph_id(character);
            let glyph = id.with_scale_and_position(font.scale(), point(cursor, baseline));
            cursor += face.advance(character);
            if let Some(outlined) = font.outline_glyph(glyph) {
                let bounds = outlined.px_bounds();
                // No glyph of a sound font is larger than the card at a valid
                // size, and the rasterizer allocates for the whole bounds.
                if bounds.width() > CARD_WIDTH as f32 || bounds.height() > CARD_HEIGHT as f32 {
                    continue;
                }
                let left = bounds.min.x as i64;
                let top = bounds.min.y as i64;
                outlined.draw(|gx, gy, coverage| {
                    let px = left + i64::from(gx);
                    let py = top + i64::from(gy);
                    if clip.holds(px, py) {
                        self.blend(px, py, color, coverage);
                    }
                });
            }
        }
    }

    fn blend(&mut self, x: i64, y: i64, color: Rgb, coverage: f32) {
        if x < 0 || y < 0 || x >= i64::from(CARD_WIDTH) || y >= i64::from(CARD_HEIGHT) {
            return;
        }
        let alpha = (coverage.clamp(0.0, 1.0) * 255.0).round() as u32;
        let at = (y as usize * CARD_WIDTH as usize + x as usize) * 3;
        for (slot, source) in self.pixels[at..at + 3].iter_mut().zip(color.0) {
            *slot = mix(source, *slot, alpha);
        }
    }

    /// The card as PNG bytes: the smaller of two lossless encodings.
    ///
    /// Art with a regular pattern (a halftone, flat colour) compresses several
    /// times better without a row filter; a smooth image compresses better
    /// with one. Some platforms drop a large preview image, so the card is
    /// encoded both ways and the smaller file is kept. The pixels are the same.
    fn encode(self) -> Result<Vec<u8>, CardError> {
        let plain = encode_png(&self.pixels, png::Filter::NoFilter)?;
        let adaptive = encode_png(&self.pixels, png::Filter::Adaptive)?;
        Ok(if adaptive.len() < plain.len() {
            adaptive
        } else {
            plain
        })
    }
}

/// Encodes the RGB pixels of one card with the given row filter.
fn encode_png(pixels: &[u8], filter: png::Filter) -> Result<Vec<u8>, CardError> {
    let failed = |_| CardError::new("the card cannot be encoded");
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, CARD_WIDTH, CARD_HEIGHT);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Balanced);
        encoder.set_filter(filter);
        let mut writer = encoder.write_header().map_err(failed)?;
        writer.write_image_data(pixels).map_err(failed)?;
        writer.finish().map_err(failed)?;
    }
    Ok(out)
}

/// `source` over `under` with `alpha` in 0..=255.
fn mix(source: u8, under: u8, alpha: u32) -> u8 {
    let value = (u32::from(source) * alpha + u32::from(under) * (255 - alpha) + 127) / 255;
    value.min(255) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

    fn dimensions(png: &[u8]) -> (u32, u32) {
        assert_eq!(png[..8], SIGNATURE);
        assert_eq!(&png[12..16], b"IHDR");
        let word = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
        (word(16), word(20))
    }

    fn encode(width: u32, height: u32, color: png::ColorType, depth: png::BitDepth) -> Vec<u8> {
        let channels = color.samples();
        let bits = depth as usize;
        let row = (width as usize * channels * bits).div_ceil(8);
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color);
            encoder.set_depth(depth);
            if color == png::ColorType::Indexed {
                encoder.set_palette(vec![10, 20, 30, 200, 100, 50]);
            }
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&vec![1_u8; row * height as usize])
                .unwrap();
            writer.finish().unwrap();
        }
        out
    }

    fn decode(bytes: &[u8]) -> Result<Template, CardError> {
        Template::decode(bytes)
    }

    /// A type scale with several title sizes, tracking, and three description
    /// lines, as an operator would configure it.
    const LADDER: [TitleSize; 4] = [
        TitleSize { size: 88, lines: 1 },
        TitleSize { size: 58, lines: 2 },
        TitleSize { size: 54, lines: 3 },
        TitleSize { size: 44, lines: 4 },
    ];

    fn ladder() -> CardStyle {
        CardStyle {
            title_sizes: LADDER.to_vec(),
            title_line_height: 122,
            title_tracking: -2,
            description_size: 26,
            description_lines: 3,
            description_line_height: 150,
            description_gap: 20,
            ..CardStyle::default()
        }
    }

    /// The RGB pixels of a rendered card.
    fn pixels(png: &[u8]) -> Vec<u8> {
        let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
        let mut out = vec![0_u8; pixel_count() * 3];
        reader.next_frame(&mut out).unwrap();
        out
    }

    /// The smallest rectangle (left, top, right, bottom; all inclusive) that
    /// holds every pixel of another colour than the default background.
    fn ink_bounds(png: &[u8]) -> Option<(u32, u32, u32, u32)> {
        let background = CardStyle::default().background_color.0;
        let mut bounds: Option<(u32, u32, u32, u32)> = None;
        for (index, pixel) in pixels(png).chunks_exact(3).enumerate() {
            if pixel == background {
                continue;
            }
            let x = index as u32 % CARD_WIDTH;
            let y = index as u32 / CARD_WIDTH;
            bounds = Some(match bounds {
                None => (x, y, x, y),
                Some((left, top, right, bottom)) => {
                    (left.min(x), top.min(y), right.max(x), bottom.max(y))
                }
            });
        }
        bounds
    }

    #[test]
    fn colours_are_hash_and_six_hex_digits() {
        assert_eq!(Rgb::parse("#ffffff"), Some(Rgb([255, 255, 255])));
        assert_eq!(Rgb::parse("#0A1b2C"), Some(Rgb([10, 27, 44])));
        for bad in [
            "fff",
            "#fff",
            "#ffff",
            "#fffffff",
            "#gggggg",
            "red",
            "",
            "#",
            "ffffff",
            "#ffffffé",
        ] {
            assert_eq!(Rgb::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_card_is_a_1200_by_630_png() {
        let png = render(
            &CardStyle::default(),
            "Quarterly report",
            Some("All the numbers"),
        )
        .unwrap();
        assert_eq!(dimensions(&png), (1200, 630));
        let decoder = png::Decoder::new(Cursor::new(&png));
        let reader = decoder.read_info().unwrap();
        assert_eq!(reader.info().bit_depth, png::BitDepth::Eight);
    }

    #[test]
    fn the_card_is_the_smaller_of_two_lossless_encodings() {
        // A two-pixel checker pattern, like a halftone, and a smooth ramp.
        let mut pattern = Vec::with_capacity(pixel_count() * 3);
        let mut ramp = Vec::with_capacity(pixel_count() * 3);
        for y in 0..CARD_HEIGHT {
            for x in 0..CARD_WIDTH {
                let on = (x / 2 + y / 2) % 2 == 0;
                pattern.extend_from_slice(if on { &[255, 255, 255] } else { &[27, 54, 93] });
                let level = ((x + y) * 255 / (CARD_WIDTH + CARD_HEIGHT)) as u8;
                ramp.extend_from_slice(&[level, level / 2, 255 - level]);
            }
        }
        for source in [pattern, ramp] {
            let plain = encode_png(&source, png::Filter::NoFilter).unwrap();
            let adaptive = encode_png(&source, png::Filter::Adaptive).unwrap();
            assert_ne!(plain.len(), adaptive.len());
            let card = Canvas {
                pixels: source.clone(),
            }
            .encode()
            .unwrap();
            assert_eq!(card.len(), plain.len().min(adaptive.len()));
            // Either way the pixels are the pixels that went in.
            assert_eq!(pixels(&card), source);
            assert_eq!(pixels(&plain), pixels(&adaptive));
        }
    }

    #[test]
    fn the_same_input_gives_the_same_bytes() {
        let style = CardStyle {
            site_name: Some("Example".to_owned()),
            ..CardStyle::default()
        };
        let a = render(&style, "Same title", Some("Same text")).unwrap();
        let b = render(&style, "Same title", Some("Same text")).unwrap();
        assert_eq!(a, b);
        let other = render(&style, "Other title", Some("Same text")).unwrap();
        assert_ne!(a, other);
    }

    #[test]
    fn hostile_text_never_panics() {
        let long = "x".repeat(400);
        let words = "word ".repeat(400);
        let inputs = [
            "",
            " ",
            "\n\r\t",
            long.as_str(),
            words.as_str(),
            "\"><script>alert(1)</script>",
            "\u{202e}evil \u{05d0}\u{05d1}\u{05d2} \u{0627}\u{0644}\u{0639}",
            "e\u{0301}\u{0301}\u{0301}\u{0301} a\u{0308}",
            "\u{1f600}\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
            "a\u{200b}b\u{200c}c\u{200d}d\u{feff}e",
            "line one\nline two\r\nline three\0",
            "\u{10ffff}\u{e000}\u{fdd0}",
        ];
        let style = CardStyle {
            site_name: Some(long.clone()),
            ..CardStyle::default()
        };
        for input in inputs {
            for description in [None, Some(input)] {
                let png = render(&style, input, description).unwrap();
                assert_eq!(dimensions(&png), (1200, 630));
            }
        }
    }

    #[test]
    fn wrapping_breaks_long_words_and_truncates_with_an_ellipsis() {
        let bold = CardFont::bold();
        let font = bold.face().unwrap();
        let face = Face::new(&font, 54, -2);
        let width = (CARD_WIDTH - 2 * MARGIN) as f32;
        let word = wrap(&face, &"W".repeat(300), width, 4);
        assert_eq!(word.len(), 4);
        assert!(word[3].ends_with('…'));
        assert!(word.iter().all(|line| face.measure(line) <= width));

        let few = wrap(&face, "short title", width, 3);
        assert_eq!(few, ["short title"]);

        let many = wrap(&face, &"alpha beta gamma ".repeat(100), width, 3);
        assert_eq!(many.len(), 3);
        assert!(many[2].ends_with('…'));
        assert!(many.iter().all(|line| face.measure(line) <= width));

        assert!(wrap(&face, "  \n ", width, 3).is_empty());
        assert!(wrap(&face, "word", width, 0).is_empty());

        assert_eq!(
            wrap_checked(&face, "short title", width, 3),
            (vec!["short title".to_owned()], false)
        );
        assert!(wrap_checked(&face, &"alpha beta gamma ".repeat(100), width, 3).1);
    }

    #[test]
    fn sizes_are_font_sizes_and_tracking_moves_the_pen() {
        for font in [CardFont::bold(), CardFont::regular()] {
            let font = font.face().unwrap();
            let em = font.units_per_em().unwrap();
            // A 100 px face: every advance is its share of the em square.
            let advance =
                |character: char| font.h_advance_unscaled(font.glyph_id(character)) * 100.0 / em;
            let face = Face::new(&font, 100, 0);
            assert!((face.advance('M') - advance('M')).abs() < 0.01);
            let text = advance('i') + advance('W') + advance(' ');
            assert!((face.measure("iW ") - text).abs() < 0.01);
            assert!(face.ascent() > 0.0 && face.descent() < 0.0);

            let tight = Face::new(&font, 100, -2);
            assert!((tight.advance('M') - (advance('M') - 2.0)).abs() < 0.01);
            // Tracking never moves the pen backwards.
            assert_eq!(Face::new(&font, 10, -50).advance('M'), 0.0);
        }
    }

    #[test]
    fn the_title_takes_the_first_size_at_which_it_fits() {
        let bold = CardFont::bold();
        let font = bold.face().unwrap();
        // Room for exactly two of these words on a line at 58 px, so at most
        // two fit at every smaller size of the ladder too.
        let width = Face::new(&font, 58, 0).measure("alpha alpha") + 1.0;
        let fit = |words: usize| {
            let text = vec!["alpha"; words].join(" ");
            let (step, face, lines) = fit_title(&font, &LADDER, 0, &text, width).unwrap();
            assert!(lines.iter().all(|line| face.measure(line) <= width));
            (step, lines)
        };
        let pair = "alpha alpha".to_owned();

        assert_eq!(fit(1), (LADDER[0], vec!["alpha".to_owned()]));
        // Too wide for one line at 88.
        assert_eq!(fit(2), (LADDER[1], vec![pair.clone()]));
        assert_eq!(fit(4), (LADDER[1], vec![pair.clone(); 2]));
        // Three lines: more than the second size allows.
        assert_eq!(fit(6), (LADDER[2], vec![pair.clone(); 3]));
        assert_eq!(fit(8), (LADDER[3], vec![pair.clone(); 4]));
        // Too long for every size: the last one, cut.
        let (step, lines) = fit(10);
        assert_eq!((step, lines.len()), (LADDER[3], 4));
        assert!(lines[3].ends_with('…'));
        assert_eq!(fit(0), (LADDER[0], Vec::new()));

        // One size: every title is drawn at it.
        let (step, _, lines) = fit_title(&font, &LADDER[2..3], 0, "alpha", width).unwrap();
        assert_eq!((step, lines.len()), (LADDER[2], 1));
    }

    #[test]
    fn a_glyph_wider_than_the_text_box_does_not_fit() {
        let bold = CardFont::bold();
        let font = bold.face().unwrap();
        let big = Face::new(&font, 200, 0);
        let small = Face::new(&font, 100, 0);
        // Between the two advances of `W`.
        let width = (big.advance('W') + small.advance('W')) / 2.0;
        assert_eq!(
            wrap_checked(&big, "W", width, 1),
            (vec!["W".to_owned()], true)
        );
        assert_eq!(
            wrap_checked(&small, "W", width, 1),
            (vec!["W".to_owned()], false)
        );
        // Inside a longer word too, and with lines to spare.
        assert!(wrap_checked(&big, "iiWii", width, 8).1);
        assert!(!wrap_checked(&small, "iiWii", width, 8).1);

        let sizes = [
            TitleSize {
                size: 200,
                lines: 1,
            },
            TitleSize {
                size: 100,
                lines: 1,
            },
        ];
        let (step, _, lines) = fit_title(&font, &sizes, 0, "W", width).unwrap();
        assert_eq!((step, lines), (sizes[1], vec!["W".to_owned()]));
        // At the last size the glyph is drawn anyway, and cut by the text box.
        let (step, _, lines) = fit_title(&font, &sizes[..1], 0, "W", width).unwrap();
        assert_eq!((step, lines), (sizes[0], vec!["W".to_owned()]));
    }

    #[test]
    fn a_style_without_a_title_size_is_an_error_not_a_panic() {
        let bold = CardFont::bold();
        let font = bold.face().unwrap();
        assert!(fit_title(&font, &[], 0, "alpha", 500.0).is_err());
        let style = CardStyle {
            title_sizes: Vec::new(),
            ..CardStyle::default()
        };
        assert!(render(&style, "T", Some("D")).is_err());
    }

    #[test]
    fn the_tallest_text_is_the_tallest_title_the_gap_and_the_description() {
        assert_eq!(pitch(56, 120), 67);
        assert_eq!(pitch(28, 130), 36);
        assert_eq!(
            [
                pitch(88, 122),
                pitch(58, 122),
                pitch(54, 122),
                pitch(44, 122)
            ],
            [107, 71, 66, 54]
        );
        assert_eq!(pitch(26, 150), 39);
        // Half a pixel rounds up.
        assert_eq!(pitch(25, 150), 38);
        assert_eq!(CardStyle::default().tallest_text(), 3 * 67 + 16 + 2 * 36);
        assert_eq!(ladder().tallest_text(), 4 * 54 + 20 + 3 * 39);

        // Drawn: the fullest card ends within that height.
        for style in [CardStyle::default(), ladder()] {
            let style = CardStyle {
                text_top: 200,
                ..style
            };
            let long = "alpha beta gamma ".repeat(50);
            let png = render(&style, &long, Some(&long)).unwrap();
            let (.., bottom) = ink_bounds(&png).unwrap();
            assert!(
                u64::from(bottom) < 200 + style.tallest_text(),
                "bottom edge {bottom}"
            );
        }
    }

    #[test]
    fn extreme_style_values_never_panic() {
        let long = "alpha beta gamma ".repeat(50);
        for (size, lines, percent, tracking, gap) in [
            (0, 0, 0, 0, 0),
            (u32::MAX, u32::MAX, u32::MAX, i32::MAX, u32::MAX),
            (u32::MAX, 1, 1, i32::MIN, 0),
            (1, u32::MAX, u32::MAX, i32::MIN, u32::MAX),
            (200, 8, 300, 20, 200),
            (8, 8, 80, -20, 0),
        ] {
            let style = CardStyle {
                site_name: Some("Example".to_owned()),
                text_left: u32::MAX,
                text_top: u32::MAX,
                text_width: u32::MAX,
                title_sizes: vec![TitleSize { size, lines }; 3],
                title_line_height: percent,
                title_tracking: tracking,
                description_size: size,
                description_lines: lines,
                description_line_height: percent,
                description_gap: gap,
                site_name_size: size,
                ..CardStyle::default()
            };
            let _ = style.tallest_text();
            let png = render(&style, &long, Some(&long)).unwrap();
            assert_eq!(dimensions(&png), (1200, 630));
        }
    }

    #[test]
    fn font_files_are_checked() {
        let loaded = CardFont::decode(REGULAR_FONT.to_vec()).unwrap();
        // Fonts compare by their bytes, embedded or loaded.
        assert_eq!(loaded, CardFont::regular());
        assert_ne!(loaded, CardFont::bold());
        assert_eq!(loaded.bytes(), REGULAR_FONT);
        assert!(format!("{loaded:?}").len() < 100);

        let png = encode(1200, 630, png::ColorType::Rgb, png::BitDepth::Eight);
        for bad in [
            Vec::new(),
            b"not a font at all".to_vec(),
            vec![0_u8; 4096],
            png,
            REGULAR_FONT[..64].to_vec(),
        ] {
            assert!(CardFont::decode(bad).is_err());
        }
    }

    #[test]
    fn fonts_and_the_type_scale_change_the_picture() {
        let base = CardStyle::default();
        let title = "alpha beta gamma delta ".repeat(4);
        let picture = |style: &CardStyle| render(style, &title, Some(&title)).unwrap();
        let plain = picture(&base);
        for style in [
            CardStyle {
                title_font: CardFont::regular(),
                ..base.clone()
            },
            CardStyle {
                description_font: CardFont::bold(),
                ..base.clone()
            },
            CardStyle {
                title_sizes: vec![TitleSize { size: 40, lines: 3 }],
                ..base.clone()
            },
            CardStyle {
                title_sizes: vec![TitleSize { size: 56, lines: 1 }],
                ..base.clone()
            },
            CardStyle {
                title_line_height: 150,
                ..base.clone()
            },
            CardStyle {
                title_tracking: 3,
                ..base.clone()
            },
            CardStyle {
                description_size: 20,
                ..base.clone()
            },
            CardStyle {
                description_lines: 1,
                ..base.clone()
            },
            CardStyle {
                description_line_height: 200,
                ..base.clone()
            },
            CardStyle {
                description_gap: 40,
                ..base.clone()
            },
        ] {
            assert_ne!(picture(&style), plain, "{style:?}");
        }
        let named = CardStyle {
            site_name: Some("Example".to_owned()),
            ..base.clone()
        };
        let resized = CardStyle {
            site_name_size: 40,
            ..named.clone()
        };
        assert_ne!(picture(&resized), picture(&named));
        // A loaded copy of an embedded face draws the same card.
        let loaded = CardStyle {
            title_font: CardFont::decode(BOLD_FONT.to_vec()).unwrap(),
            ..base.clone()
        };
        assert_eq!(picture(&loaded), plain);
    }

    #[test]
    fn all_text_stays_inside_the_text_box() {
        let style = CardStyle {
            site_name: Some("s".repeat(60)),
            text_left: 300,
            text_top: 165,
            text_width: 520,
            ..ladder()
        };
        let long = "alpha beta gamma ".repeat(50);
        let wide = "W".repeat(300);
        for (title, description) in [
            ("Notes", None),
            ("Notes", Some(long.as_str())),
            (long.as_str(), None),
            (long.as_str(), Some(long.as_str())),
            (wide.as_str(), Some(wide.as_str())),
        ] {
            let png = render(&style, title, description).unwrap();
            let (left, top, right, bottom) = ink_bounds(&png).unwrap();
            assert!(left >= 300, "left edge {left}");
            assert!(right < 300 + 520, "right edge {right}");
            assert!(top >= 165, "top edge {top}");
            assert!(bottom < CARD_HEIGHT - MARGIN, "bottom edge {bottom}");
        }
    }

    #[test]
    fn ink_beyond_a_glyph_advance_is_cut_at_the_text_box() {
        // Each text has ink outside the advances that fitting measures: a wide
        // glyph at the end of a full line, a combining mark at the start of a
        // line, a stacked accent on the first line, and a box-drawing glyph
        // that reaches below the descent line of the site name.
        let style = CardStyle {
            site_name: Some("\u{2502}\u{2588} site".to_owned()),
            text_left: 300,
            text_top: 165,
            text_width: 509,
            ..ladder()
        };
        for text in [
            "&&&&&&&&&&",
            "\u{0301}\u{0301} mark",
            "\u{01d7}\u{1ea4}\u{1ee0}",
            "\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}",
            "\u{2502}\u{2502}\u{2502} \u{2502}\u{2502}\u{2502}",
        ] {
            for description in [None, Some(text)] {
                let png = render(&style, text, description).unwrap();
                let (left, top, right, bottom) = ink_bounds(&png).unwrap();
                assert!(left >= 300, "{text:?}: left edge {left}");
                assert!(right < 300 + 509, "{text:?}: right edge {right}");
                assert!(top >= 165, "{text:?}: top edge {top}");
                assert!(
                    bottom < CARD_HEIGHT - MARGIN,
                    "{text:?}: bottom edge {bottom}"
                );
            }
        }
    }

    #[test]
    fn drawing_changes_only_the_pixels_inside_the_clip() {
        let bold = CardFont::bold();
        let font = bold.face().unwrap();
        let face = Face::new(&font, 88, 0);
        let draw = |clip: Clip| {
            let mut canvas = Canvas::new(&CardStyle::default());
            canvas.text(&face, "MMM", 300.0, 300.0, Rgb([255, 255, 255]), clip);
            ink_bounds(&canvas.encode().unwrap()).unwrap()
        };
        let (left, top, right, bottom) = draw(Clip {
            left: 0,
            top: 0,
            right: i64::from(CARD_WIDTH),
            bottom: i64::from(CARD_HEIGHT),
        });
        // Ten pixels off every side of the ink. Right and bottom are exclusive.
        let cut = draw(Clip {
            left: i64::from(left) + 10,
            top: i64::from(top) + 10,
            right: i64::from(right) - 9,
            bottom: i64::from(bottom) - 9,
        });
        assert_eq!(cut, (left + 10, top + 10, right - 10, bottom - 10));
    }

    #[test]
    fn a_full_line_keeps_room_for_its_last_glyph() {
        // With tighter tracking the pen stops short of the last glyph's own
        // width; a line is full only when that glyph still fits.
        let bold = CardFont::bold();
        let font = bold.face().unwrap();
        let face = Face::new(&font, 100, -2);
        assert_eq!(face.slack(), 2.0);
        assert_eq!(Face::new(&font, 100, 3).slack(), 0.0);
        // The last of ten glyphs ends 2 px beyond the pen movement.
        let ten = "M".repeat(10);
        let pen = face.measure(&ten);
        assert_eq!(wrap(&face, &ten, pen + 2.5, 1), std::slice::from_ref(&ten));
        assert!(wrap_checked(&face, &ten, pen + 1.5, 1).1);
    }

    #[test]
    fn the_site_name_can_stay_off_the_card() {
        let hidden = CardStyle {
            site_name: Some("Example".to_owned()),
            draw_site_name: false,
            ..CardStyle::default()
        };
        let shown = CardStyle {
            draw_site_name: true,
            ..hidden.clone()
        };
        let unnamed = render(&CardStyle::default(), "T", None).unwrap();
        assert_eq!(render(&hidden, "T", None).unwrap(), unnamed);
        assert_ne!(render(&shown, "T", None).unwrap(), unnamed);
    }

    #[test]
    fn the_text_box_moves_the_text() {
        let moved = CardStyle {
            text_left: 400,
            text_top: 250,
            text_width: 300,
            ..CardStyle::default()
        };
        let default = render(&CardStyle::default(), "T", None).unwrap();
        let (left, top, ..) = ink_bounds(&default).unwrap();
        assert!((MARGIN..MARGIN + 20).contains(&left), "{left}");
        assert!((MARGIN..MARGIN + 40).contains(&top), "{top}");
        let png = render(&moved, "T", None).unwrap();
        let (left, top, ..) = ink_bounds(&png).unwrap();
        assert!((400..420).contains(&left), "{left}");
        assert!((250..290).contains(&top), "{top}");
    }

    #[test]
    fn style_changes_the_picture() {
        let plain = render(&CardStyle::default(), "T", None).unwrap();
        let named = render(
            &CardStyle {
                site_name: Some("Example".to_owned()),
                ..CardStyle::default()
            },
            "T",
            None,
        )
        .unwrap();
        let described = render(&CardStyle::default(), "T", Some("D")).unwrap();
        let recoloured = render(
            &CardStyle {
                background_color: Rgb([1, 2, 3]),
                ..CardStyle::default()
            },
            "T",
            None,
        )
        .unwrap();
        assert_ne!(plain, named);
        assert_ne!(plain, described);
        assert_ne!(plain, recoloured);
    }

    #[test]
    fn templates_decode_in_every_colour_type_and_bit_depth() {
        for (color, depth) in [
            (png::ColorType::Grayscale, png::BitDepth::One),
            (png::ColorType::Grayscale, png::BitDepth::Eight),
            (png::ColorType::Grayscale, png::BitDepth::Sixteen),
            (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight),
            (png::ColorType::Rgb, png::BitDepth::Eight),
            (png::ColorType::Rgb, png::BitDepth::Sixteen),
            (png::ColorType::Rgba, png::BitDepth::Eight),
            (png::ColorType::Rgba, png::BitDepth::Sixteen),
            (png::ColorType::Indexed, png::BitDepth::Eight),
            (png::ColorType::Indexed, png::BitDepth::Two),
        ] {
            let template = decode(&encode(1200, 630, color, depth))
                .unwrap_or_else(|error| panic!("{color:?} {depth:?}: {error}"));
            assert_eq!(template.rgba().len(), 1200 * 630 * 4);
        }
    }

    #[test]
    fn a_template_replaces_the_background() {
        let template = decode(&encode(
            1200,
            630,
            png::ColorType::Rgb,
            png::BitDepth::Eight,
        ))
        .unwrap();
        let style = CardStyle {
            template: Some(template),
            ..CardStyle::default()
        };
        let with = render(&style, "T", None).unwrap();
        let without = render(&CardStyle::default(), "T", None).unwrap();
        assert_eq!(dimensions(&with), (1200, 630));
        assert_ne!(with, without);
    }

    #[test]
    fn bad_templates_are_refused_without_panicking() {
        let good = encode(1200, 630, png::ColorType::Rgb, png::BitDepth::Eight);
        assert!(decode(&good).is_ok());
        assert!(
            decode(&encode(
                1200,
                631,
                png::ColorType::Rgb,
                png::BitDepth::Eight
            ))
            .is_err()
        );
        assert!(
            decode(&encode(
                630,
                1200,
                png::ColorType::Rgb,
                png::BitDepth::Eight
            ))
            .is_err()
        );
        assert!(decode(&encode(1, 1, png::ColorType::Rgb, png::BitDepth::Eight)).is_err());
        assert!(decode(b"").is_err());
        assert!(decode(b"not a png at all").is_err());
        assert!(decode(&good[..good.len() / 2]).is_err());
        assert!(decode(&good[..40]).is_err());
        let mut damaged = good.clone();
        let middle = damaged.len() / 2;
        for byte in &mut damaged[middle..middle + 64] {
            *byte ^= 0xff;
        }
        assert!(decode(&damaged).is_err());
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0];
        jpeg.extend_from_slice(&[0; 64]);
        assert!(decode(&jpeg).is_err());
    }

    #[test]
    fn an_animated_png_is_refused() {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, CARD_WIDTH, CARD_HEIGHT);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_animated(2, 0).unwrap();
            let mut writer = encoder.write_header().unwrap();
            let frame = vec![0_u8; pixel_count() * 3];
            writer.write_image_data(&frame).unwrap();
            writer.write_image_data(&frame).unwrap();
            writer.finish().unwrap();
        }
        assert!(decode(&out).is_err());
    }
}
