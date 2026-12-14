//! Content inspection: the media type the server can prove for stored bytes.
//!
//! `MetadataStore::record_stored_file` requires the type the *server* approved
//! for the bytes it received, and `etalink-core` deliberately exposes no
//! extension-to-type mapping: a media type derived from a file name would be a
//! client-controlled claim, and task B1 refuses such a value rather than
//! normalizing it. This module therefore derives the type from the leading bytes
//! themselves — the same evidence a browser uses — and nothing else.
//! [`served_media_type`] is the one place a path matters, and only for how a
//! committed `text/plain` file is served, never for what is recorded.
//!
//! Rules:
//!
//! - Container formats are recognized from their leading signature, the brands
//!   of an ISO base media (`ftyp`) header, or the codec names an Ogg or EBML
//!   header carries. Each recognized format maps to one type from the allowlists
//!   task B1 defines for the `web` and `media` kinds; the lists themselves live
//!   in `etalink-core`, which is the single source of truth for what may be
//!   recorded.
//! - Textual content is classified conservatively. An XML document whose first
//!   element is `svg` is `image/svg+xml` (see `svg_root` for the exact
//!   prologue it accepts), HTML is text that opens with `<` and holds a
//!   doctype, a comment, or one of the tag prefixes browsers sniff for, any
//!   other XML document is reported as `application/xml` (a
//!   type no kind admits, so it is refused wherever it is not an opaque
//!   file), JSON by a leading `{`/`[`, and CSS by a leading at-rule. Anything
//!   else textual is `text/plain`.
//! - Bytes the server cannot interpret at all — including a container it does not
//!   recognize and any binary content — are [`opaque`]
//!   (`application/octet-stream`), the type that means "no interpretation". A
//!   kind whose allowlist admits opaque bytes accepts them; `web` and `media`
//!   refuse them, so an uninspectable file fails closed instead of being
//!   committed with a guessed type.
//!
//! ## Known limits
//!
//! Inspection reads leading bytes only, so it cannot prove a type that a later
//! part of a file would show. Two consequences are deliberate:
//!
//! - A stylesheet written as bare rule sets and a script are recorded as
//!   `text/plain`. Both are permitted for the `web` kind, and this build serves
//!   every private download as an attachment with `nosniff`, so the label does
//!   not change how the bytes are handled; the server does not guess a type a
//!   parser would have to prove.
//! - A truncated text file whose last bytes are mid-character is still text; the
//!   test is per byte, not UTF-8 validity over the inspected window.
//!
//! Passing this module's tests is not evidence that any browser would agree with
//! a recorded type.
//!
//! The module is pure: it reads a byte slice and performs no I/O. The server
//! inspects the head of each upload with it, and the CLI's `check` command runs
//! the same function on local files, so both report the same type.

use crate::inventory::MediaType;

/// Largest number of leading bytes the inspector examines.
///
/// Bounded so that inspecting a file never buffers more than a small prefix of
/// it: the bytes are the first chunk of the transfer, not the file.
pub const INSPECTION_BYTES: usize = 4096;

/// The type recorded when the server cannot interpret the bytes.
pub fn opaque() -> MediaType {
    media_type("application/octet-stream")
}

/// The number of leading bytes to inspect for a file of `declared_size_bytes`.
///
/// Never more than the file declares, so the reader that peeks at those bytes
/// returns as soon as the declared bytes have arrived instead of waiting for a
/// transfer the client has already finished.
pub fn inspection_bound(declared_size_bytes: u64) -> usize {
    INSPECTION_BYTES.min(usize::try_from(declared_size_bytes).unwrap_or(usize::MAX))
}

/// Derives the media type of the leading bytes of one stored file.
///
/// Always returns a type: unrecognized content is [`opaque`], which the metadata
/// store then accepts or refuses according to the artifact kind.
pub fn inspect(bytes: &[u8]) -> MediaType {
    if let Some(media_type) = container(bytes) {
        return media_type;
    }
    if let Some(media_type) = text(bytes) {
        return media_type;
    }
    opaque()
}

/// The type the public viewer serves a committed file under, without
/// parameters.
///
/// Inspection cannot tell a script or a stylesheet written as bare rule sets
/// from text, so both are recorded as `text/plain`, and with `nosniff` a
/// browser would refuse to run or apply them. This is the one correction: a
/// `text/plain` file whose path ends in `.js` or `.mjs` is served as
/// `text/javascript`, and one ending in `.css` as `text/css` (the extension is
/// compared without regard to case). Every other recorded type is served as
/// it is, so a path never turns anything into HTML, and nothing here changes
/// what is recorded: the server and `etalink check` call it only to describe
/// how a committed file is served.
pub fn served_media_type<'a>(recorded: &'a MediaType, path: &str) -> &'a str {
    let recorded = recorded.as_str();
    if recorded != "text/plain" {
        return recorded;
    }
    match extension(path).as_deref() {
        Some("js" | "mjs") => "text/javascript",
        Some("css") => "text/css",
        _ => recorded,
    }
}

/// The lowercase extension of the last path segment.
fn extension(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?;
    let (_, extension) = name.rsplit_once('.')?;
    Some(extension.to_ascii_lowercase())
}

/// A media type from a literal this module keeps well-formed.
fn media_type(text: &str) -> MediaType {
    MediaType::parse(text).expect("a well-formed media type literal")
}

/// Leading signatures and container headers.
fn container(bytes: &[u8]) -> Option<MediaType> {
    const SIGNATURES: &[(&[u8], &str)] = &[
        (b"\x89PNG\r\n\x1a\n", "image/png"),
        (b"\xff\xd8\xff", "image/jpeg"),
        (b"GIF87a", "image/gif"),
        (b"GIF89a", "image/gif"),
        (b"fLaC", "audio/flac"),
        (b"wOFF", "font/woff"),
        (b"wOF2", "font/woff2"),
        // The magic and version 1 of a core WebAssembly module, the only
        // binary form a browser instantiates. A component or a later version
        // stays opaque.
        (b"\x00asm\x01\x00\x00\x00", "application/wasm"),
        // A PDF opens with ASCII, which would otherwise look like text; the
        // server does not claim it is, and no kind's allowlist admits it.
        (b"%PDF-", "application/pdf"),
    ];
    for (signature, text) in SIGNATURES {
        if bytes.starts_with(signature) {
            return Some(media_type(text));
        }
    }
    // An Apache Parquet file with a plaintext footer. The magic is ASCII, so a
    // head that is text throughout (a note that happens to start with `PAR1`)
    // stays text; a real file carries binary page headers and a binary footer
    // length. The leading magic is all the head proves: the upload path checks
    // the footer as the bytes stream past (see `crate::parquet`). An
    // encrypted-footer file opens with `PARE` and stays opaque.
    if bytes.starts_with(crate::parquet::MAGIC) && !is_text(bytes) {
        return Some(media_type(crate::parquet::MEDIA_TYPE));
    }
    if bytes.starts_with(b"ID3") {
        return Some(media_type("audio/mpeg"));
    }
    if let Some(kind) = iso_base_media(bytes) {
        return Some(kind);
    }
    if bytes.starts_with(b"RIFF") {
        return riff_form(bytes);
    }
    if bytes.starts_with(b"\x1a\x45\xdf\xa3") {
        return contains(bytes, b"webm").then(|| media_type("video/webm"));
    }
    if bytes.starts_with(b"OggS") {
        return ogg_codec(bytes);
    }
    if mp3_frame_sync(bytes) {
        return Some(media_type("audio/mpeg"));
    }
    model_or_archive(bytes).map(media_type)
}

/// Model weights and archives (`MODEL_AND_ARCHIVE_MEDIA_TYPES` in the
/// inventory module), from their leading bytes.
///
/// Each check needs more than an ASCII word, so a text file that happens to
/// open with the same letters stays text. A match names the format the file
/// claims; it does not prove the rest of the file is a model.
fn model_or_archive(bytes: &[u8]) -> Option<&'static str> {
    // A zip local file header: NumPy `.npz`, PyTorch, Keras, MediaPipe
    // tasks, and Python wheels are all zip archives.
    if bytes.starts_with(b"PK\x03\x04") {
        return Some("application/zip");
    }
    // A NumPy array: the magic, then a major format version from 1 to 3.
    if bytes.starts_with(b"\x93NUMPY") && matches!(bytes.get(6), Some(1..=3)) {
        return Some("application/x-npy");
    }
    // GGUF: the magic, then a little-endian u32 version from 1 to 255.
    if let [b'G', b'G', b'U', b'F', 1..=255, 0, 0, 0, ..] = bytes {
        return Some("application/x-gguf");
    }
    // A FlatBuffer with a file identifier after the root table's offset, a
    // little-endian u32 below 65536: TensorFlow Lite (`TFL3`) and the ONNX
    // Runtime format (`ORTM`).
    if let [_, _, 0, 0, identifier @ ..] = bytes {
        match identifier.get(..4) {
            Some(b"TFL3") => return Some("application/x-tflite"),
            Some(b"ORTM") => return Some("application/x-ort"),
            _ => {}
        }
    }
    // safetensors: a little-endian u64 header length of at most 100 MB (the
    // format's own limit), then that JSON header, which opens an object.
    if let Some(length) = bytes.get(..8) {
        let length = u64::from_le_bytes(length.try_into().expect("eight bytes"));
        if (2..=100_000_000).contains(&length)
            && bytes.get(8) == Some(&b'{')
            && matches!(bytes.get(9), Some(b'"' | b'}' | b' '))
        {
            return Some("application/x-safetensors");
        }
    }
    if onnx_model(bytes) {
        return Some("application/x-onnx");
    }
    // A PMTiles archive of map tiles: the magic, then spec version 3, a byte
    // no text holds. A map library reads it by range from a page's script.
    if bytes.starts_with(b"PMTiles\x03") {
        return Some("application/vnd.pmtiles");
    }
    None
}

/// True for the start of an ONNX `ModelProto` as exporters write it.
///
/// Protobuf has no magic number. Exporters write the fields of a message in
/// field order, so a model opens with field 1 (`ir_version`, a varint, tag
/// `0x08`) holding a version from 1 to 127, followed by the tag of a later
/// field: `producer_name`, `producer_version`, `domain`, `model_version`,
/// `doc_string`, `graph`, or `opset_import`. This is the shape of a model, not
/// a proof of one; bytes of another shape stay opaque.
fn onnx_model(bytes: &[u8]) -> bool {
    const NEXT_FIELDS: [u8; 7] = [0x12, 0x1a, 0x22, 0x28, 0x32, 0x3a, 0x42];
    matches!(bytes, [0x08, 1..=0x7f, next, ..] if NEXT_FIELDS.contains(next))
}

/// The type of an ISO base media file, from its `ftyp` major brand.
///
/// Only brands whose content is unambiguous are mapped; a brand this build does
/// not know is not a media file as far as the server is concerned, so it stays
/// opaque and is up to the artifact kind.
fn iso_base_media(bytes: &[u8]) -> Option<MediaType> {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    match &bytes[8..12] {
        b"avif" | b"avis" => Some(media_type("image/avif")),
        b"M4A " | b"M4B " => Some(media_type("audio/mp4")),
        b"isom" | b"iso2" | b"iso4" | b"iso5" | b"iso6" | b"mp41" | b"mp42" | b"avc1" | b"M4V "
        | b"MSNV" | b"dash" | b"mmp4" => Some(media_type("video/mp4")),
        _ => None,
    }
}

/// The form of a RIFF container: `WEBP` is an image, `WAVE` is audio.
fn riff_form(bytes: &[u8]) -> Option<MediaType> {
    match bytes.get(8..12)? {
        b"WEBP" => Some(media_type("image/webp")),
        b"WAVE" => Some(media_type("audio/wav")),
        _ => None,
    }
}

/// The type of an Ogg bitstream, from the codec name its header carries.
///
/// Theora is video; Vorbis, Opus, Speex, and FLAC are audio. A stream whose codec
/// this build does not recognize stays opaque.
fn ogg_codec(bytes: &[u8]) -> Option<MediaType> {
    if contains(bytes, b"theora") {
        return Some(media_type("video/ogg"));
    }
    const AUDIO_CODECS: &[&[u8]] = &[b"vorbis", b"OpusHead", b"Speex", b"FLAC"];
    if AUDIO_CODECS.iter().any(|codec| contains(bytes, codec)) {
        return Some(media_type("audio/ogg"));
    }
    None
}

/// True for an MPEG audio frame sync at the start of the inspected bytes.
fn mp3_frame_sync(bytes: &[u8]) -> bool {
    let Some(second) = bytes.get(1) else {
        return false;
    };
    bytes[0] == 0xff
        && second & 0xe0 == 0xe0
        && (second >> 3) & 0x03 != 0x01
        && (second >> 1) & 0x03 != 0x00
}

/// A type for textual content, when the bytes are text at all.
///
/// Empty input proves nothing, so it stays opaque rather than being recorded as
/// a text file.
fn text(bytes: &[u8]) -> Option<MediaType> {
    if !is_text(bytes) {
        return None;
    }
    let body = skip_leading_space(bytes);
    if body.is_empty() {
        return None;
    }
    // Before the HTML test: an SVG image often holds `<title>`, `<style>`, or
    // `<a>`, which that test would take for HTML.
    if svg_root(body) {
        return Some(media_type(SVG_MEDIA_TYPE));
    }
    if looks_like_html(body) {
        return Some(media_type("text/html"));
    }
    if body.starts_with(b"<?xml") || starts_with_ignoring_case(body, b"<svg") {
        return Some(media_type("application/xml"));
    }
    if matches!(body.first().copied(), Some(b'{') | Some(b'[')) {
        return Some(media_type("application/json"));
    }
    if css_at_rule(body) {
        return Some(media_type("text/css"));
    }
    Some(media_type("text/plain"))
}

/// The media type of an SVG image.
pub const SVG_MEDIA_TYPE: &str = "image/svg+xml";

/// True when the text is an XML document whose first element is `svg`.
///
/// Accepted before the element, in this order: one XML declaration, then any
/// number of comments, and at most one `<!DOCTYPE svg …>` without an internal
/// subset. The element name is exactly `<svg` (XML names are case-sensitive)
/// followed by whitespace, `/`, or `>`. Anything else fails: another
/// processing instruction such as `<?xml-stylesheet`, a DOCTYPE with an
/// internal subset (entity declarations), another root element, and a
/// prologue that does not end inside the inspected bytes. Such a document
/// keeps the type the remaining rules give it.
///
/// This names the document type only. It does not parse the document or look
/// for script: the public viewer serves the type with a policy that runs no
/// script, whatever the file holds.
fn svg_root(body: &[u8]) -> bool {
    const SPACE: &[u8] = b" \t\n\r";
    let skip_space = |bytes: &'_ [u8]| -> usize {
        bytes
            .iter()
            .position(|byte| !SPACE.contains(byte))
            .unwrap_or(bytes.len())
    };
    let mut rest = body;
    if let Some(after) = rest.strip_prefix(b"<?xml") {
        if !after.first().is_some_and(|byte| SPACE.contains(byte)) {
            return false;
        }
        let Some(end) = find(after, b"?>") else {
            return false;
        };
        rest = &after[end + 2..];
    }
    let mut doctype_seen = false;
    loop {
        rest = &rest[skip_space(rest)..];
        if let Some(after) = rest.strip_prefix(b"<!--") {
            let Some(end) = find(after, b"-->") else {
                return false;
            };
            rest = &after[end + 3..];
        } else if let Some(after) = rest.strip_prefix(b"<!DOCTYPE") {
            if doctype_seen {
                return false;
            }
            doctype_seen = true;
            let Some(end) = doctype_end(after) else {
                return false;
            };
            let declaration = &after[..end];
            let name = &declaration[skip_space(declaration)..];
            let named_svg = name
                .strip_prefix(b"svg")
                .is_some_and(|after| after.first().is_none_or(|byte| SPACE.contains(byte)));
            if !named_svg || skip_space(declaration) == 0 {
                return false;
            }
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    rest.strip_prefix(b"<svg").is_some_and(|after| {
        after
            .first()
            .is_some_and(|byte| SPACE.contains(byte) || matches!(*byte, b'/' | b'>'))
    })
}

/// The offset of the `>` that ends a DOCTYPE declaration without an internal
/// subset, given the bytes after `<!DOCTYPE`.
///
/// A `>` or `[` inside a quoted literal (the public and system identifiers)
/// is part of the literal. `None` when a `[` outside a literal opens an
/// internal subset, when a literal is not closed, or when the declaration
/// does not end inside the inspected bytes.
fn doctype_end(after: &[u8]) -> Option<usize> {
    let mut quote = None;
    for (index, byte) in after.iter().enumerate() {
        match (quote, *byte) {
            (Some(open), byte) if byte == open => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(*byte),
            (None, b'[') => return None,
            (None, b'>') => return Some(index),
            (None, _) => {}
        }
    }
    None
}

/// The offset of the first `needle` in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// True when every inspected byte can appear in text.
///
/// Tab, newline, carriage return, and form feed are text; control bytes and DEL
/// are not. Bytes above the ASCII range are accepted, which covers UTF-8 and
/// leaves the encoding to the client.
fn is_text(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|byte| matches!(byte, b'\t' | b'\n' | b'\x0c' | b'\r' | 0x20..=0x7e) || *byte >= 0x80)
}

/// Strips a byte-order mark and leading whitespace.
fn skip_leading_space(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let start = bytes
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\x0c' | b'\r'))
        .unwrap_or(bytes.len());
    &bytes[start..]
}

/// True when the text opens like a document a browser would treat as HTML.
///
/// `body` starts after a byte-order mark and leading whitespace. It must open
/// with `<`: markup is how an HTML document begins, while a script, a JSON
/// document, or a stylesheet that merely holds markup in a string or a comment
/// opens with code. Then the inspected bytes must hold `<!doctype html`, a
/// comment, or one of the tags below anywhere, so a document that opens with
/// `<meta>` or `<link>` before its `<title>` is still HTML. The tag list and
/// the required follow-up byte follow the HTML standard's sniffing rules: a
/// match is a `<` followed by one of the tag names and then a space, a tab, a
/// newline, a carriage return, a form feed, `/`, `>`, or nothing.
fn looks_like_html(body: &[u8]) -> bool {
    const TAGS: &[&[u8]] = &[
        b"html", b"head", b"script", b"iframe", b"h1", b"div", b"font", b"table", b"a", b"style",
        b"title", b"b", b"body", b"br", b"p",
    ];
    if body.first() != Some(&b'<') {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    if contains(&lower, b"<!doctype html") || contains(&lower, b"<!--") {
        return true;
    }
    for (index, byte) in lower.iter().enumerate() {
        if *byte != b'<' {
            continue;
        }
        let rest = &lower[index + 1..];
        for tag in TAGS {
            let Some(after) = rest.strip_prefix(*tag) else {
                continue;
            };
            if after.first().is_none_or(|byte| {
                matches!(*byte, b' ' | b'\t' | b'\n' | b'\x0c' | b'\r' | b'/' | b'>')
            }) {
                return true;
            }
        }
    }
    false
}

/// True when the text opens with a CSS at-rule.
///
/// A stylesheet that starts with a selector is deliberately not classified: the
/// server does not guess a type from a heuristic a parser would have to confirm.
fn css_at_rule(body: &[u8]) -> bool {
    const AT_RULES: &[&[u8]] = &[
        b"@charset",
        b"@import",
        b"@media",
        b"@supports",
        b"@font-face",
        b"@keyframes",
        b"@namespace",
        b":root",
    ];
    AT_RULES
        .iter()
        .any(|rule| starts_with_ignoring_case(body, rule))
}

/// True when `haystack` contains `needle`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// ASCII case-insensitive prefix test.
fn starts_with_ignoring_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspect_str(text: &str) -> String {
        inspect(text.as_bytes()).as_str().to_owned()
    }

    #[test]
    fn container_signatures_map_to_allowlisted_types() {
        let cases: &[(&[u8], &str)] = &[
            (b"\x89PNG\r\n\x1a\n\x00\x00", "image/png"),
            (b"\xff\xd8\xff\xe0\x00\x10JFIF", "image/jpeg"),
            (b"GIF89a\x01\x00", "image/gif"),
            (b"GIF87a\x01\x00", "image/gif"),
            (b"fLaC\x00\x00\x00\"", "audio/flac"),
            (b"wOFF\x00\x01\x00\x00", "font/woff"),
            (b"wOF2\x00\x01\x00\x00", "font/woff2"),
            (b"\x00asm\x01\x00\x00\x00\x01\x04", "application/wasm"),
            (b"ID3\x03\x00", "audio/mpeg"),
            (b"RIFF\x24\x00\x00\x00WEBPVP8 ", "image/webp"),
            (b"RIFF\x24\x00\x00\x00WAVEfmt ", "audio/wav"),
            (b"\x00\x00\x00\x20ftypavif\x00\x00", "image/avif"),
            (b"\x00\x00\x00\x20ftypM4A \x00\x00", "audio/mp4"),
            (b"\x00\x00\x00\x20ftypisom\x00\x00", "video/mp4"),
            (b"\x00\x00\x00\x20ftypmp42\x00\x00", "video/mp4"),
            (
                b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01\x42\xf7\x81webm",
                "video/webm",
            ),
            (
                b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x76orbis",
                "audio/ogg",
            ),
            (
                b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x80theora",
                "video/ogg",
            ),
            (b"\xff\xfb\x90\x64", "audio/mpeg"),
        ];
        for (bytes, expected) in cases {
            assert_eq!(inspect(bytes).as_str(), *expected, "{bytes:?}");
        }
    }

    #[test]
    fn an_unknown_container_is_opaque() {
        for bytes in [
            // A WebAssembly component, a truncated module, and bare magic.
            b"\x00asm\x0d\x00\x01\x00".as_slice(),
            b"\x00asm\x01\x00".as_slice(),
            b"\x00asm".as_slice(),
            b"\x00\x00\x00\x20ftyp3gp4\x00\x00".as_slice(),
            b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81matroska".as_slice(),
            b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x78\x00".as_slice(),
            b"\x00\x01\x02\x03\x04".as_slice(),
            b"".as_slice(),
        ] {
            assert_eq!(inspect(bytes), opaque(), "{bytes:?}");
        }
        // A document that opens with ASCII but is not text is recognized as what
        // it is, so it is refused by a kind rather than recorded as `text/plain`.
        assert_eq!(
            inspect(b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n").as_str(),
            "application/pdf"
        );
    }

    #[test]
    fn model_weights_and_archives_are_named_by_their_leading_bytes() {
        let cases: &[(&[u8], &str)] = &[
            (b"PK\x03\x04\x14\x00\x00\x00\x08\x00", "application/zip"),
            // The head of a NumPy `.npz`, which is a zip archive.
            (
                b"PK\x03\x04-\x00\x00\x00\x00\x00\x00\x00!\x00",
                "application/zip",
            ),
            (
                b"\x93NUMPY\x01\x00v\x00{'descr': '<f4'",
                "application/x-npy",
            ),
            (
                b"GGUF\x03\x00\x00\x00\x2a\x00\x00\x00",
                "application/x-gguf",
            ),
            (
                b"\x1c\x00\x00\x00TFL3\x14\x00\x20\x00",
                "application/x-tflite",
            ),
            (b"\x18\x00\x00\x00ORTM\x00\x00\x0e\x00", "application/x-ort"),
            (
                b"\x88\x00\x00\x00\x00\x00\x00\x00{\"weight\":{\"dtype\":\"F32\"",
                "application/x-safetensors",
            ),
            (
                b"\x08\x00\x00\x00\x00\x00\x00\x00{}      ",
                "application/x-safetensors",
            ),
            // The head of the tiny-voca model, exported by PyTorch.
            (
                b"\x08\x08\x12\x07pytorch\x1a\x062.14.1:",
                "application/x-onnx",
            ),
            // A model without a producer name opens with its graph.
            (b"\x08\x07\x3a\xe8\xa8\x99\x0a", "application/x-onnx"),
            // The head of a PMTiles v3 archive: the magic, the version, then the
            // root directory offset (127) as a little-endian u64.
            (
                b"PMTiles\x03\x7f\x00\x00\x00\x00\x00\x00\x00",
                "application/vnd.pmtiles",
            ),
        ];
        for (bytes, expected) in cases {
            assert_eq!(inspect(bytes).as_str(), *expected, "{bytes:?}");
        }
    }

    #[test]
    fn near_misses_of_model_formats_keep_their_other_type() {
        // Text that opens with a format's letters stays text.
        for text in [
            "GGUF is a file format.",
            "abcdTFL3 notes",
            "ORTM and TFL3 are FlatBuffer identifiers.",
            "PMTiles3 is a single-file tile archive.",
        ] {
            assert_eq!(inspect_str(text), "text/plain", "{text}");
        }
        for bytes in [
            // A NumPy magic with an unknown version, a GGUF version of 0 or
            // above 255, a truncated GGUF head.
            b"\x93NUMPY\x09\x00".as_slice(),
            b"GGUF\x00\x00\x00\x00".as_slice(),
            b"GGUF\x03\x01\x00\x00".as_slice(),
            b"GGUF\x03\x00".as_slice(),
            // An identifier after an offset of 65536 or more.
            b"\x00\x00\x01\x00TFL3".as_slice(),
            // A safetensors length of 0, of more than 100 MB, or without JSON.
            b"\x00\x00\x00\x00\x00\x00\x00\x00{}".as_slice(),
            b"\x00\xe2\xf5\x05\x00\x00\x00\x00{\"".as_slice(),
            b"\x10\x00\x00\x00\x00\x00\x00\x00[1,2]".as_slice(),
            // Protobuf that is not a model: no version, another first field,
            // and a version followed by a field a model does not have next.
            b"\x08\x00\x12\x07pytorch".as_slice(),
            b"\x10\x08\x12\x07pytorch".as_slice(),
            b"\x08\x08\x10\x01".as_slice(),
            b"\x08\x08".as_slice(),
            // Raw float32 weights (1.0, 0.2, 0.0), as a TensorFlow.js or WebLLM
            // shard holds them.
            b"\x00\x00\x80\x3f\xcd\xcc\x4c\x3e\x00\x00\x00\x00".as_slice(),
            // An empty-archive end record and a spanned-archive marker.
            b"PK\x05\x06\x00\x00".as_slice(),
            b"PK\x07\x08\x00\x00".as_slice(),
            // PMTiles versions 1 and 2 had another layout; version 3 is the
            // only one recognized.
            b"PMTiles\x02\x00".as_slice(),
        ] {
            assert_eq!(inspect(bytes), opaque(), "{bytes:?}");
        }
    }

    #[test]
    fn parquet_is_recognized_from_its_magic_and_binary_content_only() {
        for bytes in [
            b"PAR1\x15\x04\x15\x00".as_slice(),
            b"PAR1\x01\x01\x00\x00\x00PAR1".as_slice(),
        ] {
            assert_eq!(
                inspect(bytes).as_str(),
                "application/vnd.apache.parquet",
                "{bytes:?}"
            );
        }
        // Text that starts with the magic stays text, an encrypted footer and a
        // lowercase or partial magic stay what they were.
        assert_eq!(
            inspect(b"PAR1 notes about the table\n").as_str(),
            "text/plain"
        );
        for bytes in [
            b"PARE\x15\x04\x00\x00".as_slice(),
            b"PAR\x00\x01".as_slice(),
        ] {
            assert_eq!(inspect(bytes), opaque(), "{bytes:?}");
        }
        assert_eq!(
            inspect(b"par1\x00\x01").as_str(),
            "application/octet-stream"
        );
    }

    #[test]
    fn html_is_recognized_by_the_sniffing_tag_list() {
        for text in [
            "<!DOCTYPE html>\n<html lang=\"en\">",
            "<html>",
            "<html lang=en>",
            "  <head><title>t</title></head>",
            "<!-- a comment --><p>x</p>",
            "<body onload=\"x()\">",
            "<div id=x>",
            "<H1>Heading</H1>",
            "<script>let a = 1</script>",
        ] {
            assert_eq!(inspect_str(text), "text/html", "{text}");
        }
        // A tag name must be followed by a delimiter, and text without any tag is
        // not HTML.
        assert_eq!(inspect_str("<htmlish text"), "text/plain");
        assert_eq!(inspect_str("hello world"), "text/plain");
        assert_eq!(inspect_str("<b>bold</b>"), "text/html");
        // A document may open with an element outside the list when a listed
        // one follows.
        assert_eq!(
            inspect_str("<meta charset=\"utf-8\">\n<title>t</title>"),
            "text/html"
        );
        assert_eq!(inspect_str("\u{feff}  <!-- c -->x"), "text/html");
    }

    #[test]
    fn markup_inside_code_or_data_does_not_make_a_page() {
        // Text that does not open with `<` is never HTML, whatever markup its
        // strings, comments, or template literals hold.
        for (text, expected) in [
            (
                "const page = `<!doctype html><html><body><div>x</div>`;",
                "text/plain",
            ),
            ("// <!-- legacy comment -->\nlet a = '<b>';", "text/plain"),
            ("export const row = \"<p>\";", "text/plain"),
            ("{\"html\": \"<div id=x></div>\"}", "application/json"),
            ("[\"<script>\"]", "application/json"),
            ("@import url(a.css);\n/* <div> */", "text/css"),
            ("Hello <b>world</b>", "text/plain"),
        ] {
            assert_eq!(inspect_str(text), expected, "{text}");
        }
        // Markup without a listed tag, comment, or doctype stays text.
        assert_eq!(inspect_str("<meta charset=utf-8>"), "text/plain");
    }

    #[test]
    fn an_xml_document_with_an_svg_root_is_an_svg_image() {
        for text in [
            "<svg xmlns=\"http://www.w3.org/2000/svg\">",
            "<svg>",
            "<svg/>",
            "\u{feff}  <svg\nxmlns=\"http://www.w3.org/2000/svg\">",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<svg viewBox=\"0 0 1 1\">",
            "<?xml version=\"1.0\"?><!-- Generator --><!DOCTYPE svg PUBLIC \
             \"-//W3C//DTD SVG 1.1//EN\" \"http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd\">\
             <svg version=\"1.1\">",
            "<!-- a comment --><svg>",
            "<?xml version=\"1.0\"?><!DOCTYPE svg><svg>",
            "<!DOCTYPE svg\n><svg>",
            // A bracket or an angle inside a quoted literal is part of it.
            "<!DOCTYPE svg PUBLIC \"-//[x]//\" 'a>b'><svg>",
            "<svg\t>",
            // Elements the HTML test would otherwise match.
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><title>t</title><style>a{}</style>\
             <a href=\"#x\"><!-- c --></a><script>alert(1)</script></svg>",
        ] {
            assert_eq!(inspect_str(text), "image/svg+xml", "{text}");
        }
    }

    #[test]
    fn other_xml_is_reported_as_a_type_no_kind_admits() {
        for text in [
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
            "<?xml version=\"1.0\"?><root><svg/></root>",
            "<?xml version=\"1.0\"?><?xml-stylesheet href=\"a.xsl\"?><svg>",
            "<?xml-stylesheet href=\"a.xsl\"?><svg>",
            // An internal subset can declare entities.
            "<?xml version=\"1.0\"?><!DOCTYPE svg [<!ENTITY a \"b\">]><svg>",
            "<?xml version=\"1.0\"?><!DOCTYPE svg><!DOCTYPE svg><svg>",
            "<?xml version=\"1.0\"?><!DOCTYPE svgx><svg>",
            // A quoted `>` does not end the declaration, so the subset after
            // it is seen, and markup inside a literal is not the root.
            "<?xml version=\"1.0\"?><!DOCTYPE svg SYSTEM \"x><svg>\" [<!ENTITY a \"b\">]><svg>",
            "<?xml version=\"1.0\"?><!DOCTYPE svg SYSTEM \"x><svg>\"><root/>",
            "<?xml version=\"1.0\"?><!DOCTYPE svg SYSTEM \"never closed><svg>",
            "<?xml version=\"1.0\"?><!DOCTYPEsvg><svg>",
            "<?xml version=\"1.0\"?><?xml version=\"1.0\"?><svg>",
            "<?xml version=\"1.0\"?><svg:svg xmlns:svg=\"http://www.w3.org/2000/svg\">",
            "<?xmlversion=\"1.0\"?><svg>",
            // XML names are case-sensitive, and the name needs a delimiter.
            "<SVG xmlns=\"http://www.w3.org/2000/svg\">",
            "<?xml version=\"1.0\"?><svgx>",
            "<?xml version=\"1.0\"?><svg",
            // A prologue that does not end inside the inspected bytes.
            "<?xml version=\"1.0\"",
        ] {
            assert_eq!(inspect_str(text), "application/xml", "{text}");
        }
        // A document the SVG rule refuses keeps the type the other rules give.
        for (text, expected) in [
            ("<svgx>", "application/xml"),
            ("<!DOCTYPE svg [<!ENTITY a \"b\">]><svg>", "text/plain"),
            ("<!-- never closed <svg>", "text/html"),
            (
                "<?xml version=\"1.0\"?><!-- never closed <svg>",
                "text/html",
            ),
            ("<?xml version=\"1.0\"?><!DOCTYPE html><svg>", "text/html"),
        ] {
            assert_eq!(inspect_str(text), expected, "{text}");
        }
        // A root element found only after the inspected bytes is not seen:
        // the same document is an SVG image when the root is inside them.
        let document = |padding: usize| {
            format!("<?xml version=\"1.0\"{}?><svg>", " ".repeat(padding)).into_bytes()
        };
        assert_eq!(inspect(&document(16)).as_str(), "image/svg+xml");
        let late = document(INSPECTION_BYTES);
        assert_eq!(
            inspect(&late[..INSPECTION_BYTES]).as_str(),
            "application/xml"
        );
        // An inline `<svg>` inside an HTML document does not change its type.
        assert_eq!(
            inspect_str("<!doctype html>\n<html><body><svg></svg></body></html>"),
            "text/html"
        );
    }

    #[test]
    fn textual_content_is_classified_conservatively() {
        let cases: &[(&str, &str)] = &[
            ("{\"a\": 1}", "application/json"),
            ("[1, 2]", "application/json"),
            ("  {\"nested\": true}", "application/json"),
            ("@charset \"utf-8\";\nbody { color: red }", "text/css"),
            ("@MEDIA screen { a { b: c } }", "text/css"),
            (":root { --x: 1 }", "text/css"),
            ("body { color: red }", "text/plain"),
            ("const x = 1;\nfunction f() { return x; }", "text/plain"),
            ("plain text\n", "text/plain"),
            ("\u{feff}# heading", "text/plain"),
        ];
        for (text, expected) in cases {
            assert_eq!(inspect_str(text), *expected, "{text:?}");
        }
        // Whitespace alone proves nothing about the content.
        for text in ["", "   \n\t"] {
            assert_eq!(inspect(text.as_bytes()), opaque(), "{text:?}");
        }
    }

    #[test]
    fn only_text_named_as_a_script_or_stylesheet_is_served_as_one() {
        for (path, recorded, served) in [
            ("app.js", "text/plain", "text/javascript"),
            ("lib/mod.MJS", "text/plain", "text/javascript"),
            ("site.css", "text/plain", "text/css"),
            ("notes.txt", "text/plain", "text/plain"),
            ("a.d/js", "text/plain", "text/plain"),
            ("page.html", "text/plain", "text/plain"),
            ("page.js", "text/html", "text/html"),
            ("image.js", "image/png", "image/png"),
            ("data.css", "application/json", "application/json"),
        ] {
            assert_eq!(
                served_media_type(&media_type(recorded), path),
                served,
                "{path}"
            );
        }
        assert_eq!(extension("a/b.tar.GZ").as_deref(), Some("gz"));
        assert_eq!(extension("a.d/noext"), None);
    }

    #[test]
    fn a_longer_file_is_inspected_from_its_leading_bytes() {
        // The signature is enough; nothing beyond the window changes the answer.
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.resize(INSPECTION_BYTES + 1024, 0);
        assert_eq!(inspect(&bytes).as_str(), "image/png");
    }
}
