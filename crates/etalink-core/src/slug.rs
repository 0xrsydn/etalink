//! Readable title slugs in public publication URLs.
//!
//! A public URL names its publication with one path segment,
//! `{slug}-{publicationId}`, for example
//! `physics-demo-pub_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a`. The slug comes from the
//! title of the version the link was created with, so a link's URL never
//! changes. A title without any ASCII letter or digit has an empty slug, and
//! the segment is the bare identifier.
//!
//! The slug is decoration. Only the identifier is the capability: a viewer
//! resolves the publication from the identifier alone, and a stale, missing, or
//! different slug redirects to the canonical segment rather than selecting
//! anything. Slugs are never unique, never looked up, and never make a URL
//! guessable.
//!
//! Titles are untrusted. A slug holds only lowercase ASCII letters, digits, and
//! single interior hyphens, at most [`MAX_SLUG_BYTES`] long, so it never needs
//! percent-encoding and cannot carry a path separator, a dot segment, or markup.

use crate::ids::{ID_HEX_LEN, PublicationId};

/// Maximum length of a slug in bytes (and characters: slugs are ASCII).
pub const MAX_SLUG_BYTES: usize = 60;

/// Length of an encoded publication identifier, `pub_` plus the hex digits.
const PUBLICATION_ID_LEN: usize = PublicationId::PREFIX.len() + ID_HEX_LEN;

/// Derives the slug of a title.
///
/// ASCII letters and digits are kept and lowercased. Apostrophes are dropped,
/// so `Owner's notes` becomes `owners-notes`. Every other run of characters,
/// including non-ASCII letters, becomes one hyphen; leading and trailing
/// hyphens are removed. The result is cut at a character boundary so that it
/// is at most [`MAX_SLUG_BYTES`] long and does not end in a hyphen.
///
/// A slug is its own slug, so [`parse_publication_segment`] can recognise one
/// by deriving it again.
pub fn slug(title: &str) -> String {
    let mut slug = String::new();
    let mut separated = false;
    for character in title.chars() {
        if matches!(character, '\'' | '\u{2019}') {
            continue;
        }
        if !character.is_ascii_alphanumeric() {
            separated = !slug.is_empty();
            continue;
        }
        let needed = if separated { 2 } else { 1 };
        if slug.len() + needed > MAX_SLUG_BYTES {
            break;
        }
        if separated {
            slug.push('-');
            separated = false;
        }
        slug.push(character.to_ascii_lowercase());
    }
    slug
}

/// The canonical URL path segment of a publication whose served version has
/// `title`: `{slug}-{publicationId}`, or the bare identifier for an empty slug.
pub fn publication_segment(title: &str, publication_id: &PublicationId) -> String {
    let slug = slug(title);
    if slug.is_empty() {
        publication_id.to_string()
    } else {
        format!("{slug}-{publication_id}")
    }
}

/// A parsed public URL segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationSegment<'a> {
    /// The slug as written, possibly empty. It may differ from the canonical
    /// slug of the current title; it never identifies anything.
    pub slug: &'a str,
    /// The publication the segment names.
    pub publication_id: PublicationId,
}

/// Parses `{slug}-{publicationId}` or a bare `{publicationId}`.
///
/// The identifier must be the last `PUBLICATION_ID_LEN` bytes and must parse
/// strictly. A non-empty slug must be well formed: it must equal its own
/// [`slug`], which rules out uppercase letters, percent-encoded or other
/// non-ASCII characters, dots, repeated, leading, or trailing hyphens, and
/// overlong slugs. Nothing is normalized; a segment that is not well formed is
/// `None`.
pub fn parse_publication_segment(segment: &str) -> Option<PublicationSegment<'_>> {
    if !segment.is_ascii() {
        return None;
    }
    let split = segment.len().checked_sub(PUBLICATION_ID_LEN)?;
    let (prefix, identifier) = segment.split_at(split);
    let publication_id = PublicationId::parse(identifier).ok()?;
    let slug = if prefix.is_empty() {
        ""
    } else {
        let candidate = prefix.strip_suffix('-')?;
        if candidate.is_empty() || self::slug(candidate) != candidate {
            return None;
        }
        candidate
    };
    Some(PublicationSegment {
        slug,
        publication_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "pub_0123456789abcdef0123456789abcdef";

    fn id() -> PublicationId {
        PublicationId::parse(ID).unwrap()
    }

    #[test]
    fn titles_become_lowercase_hyphenated_ascii() {
        for (title, expected) in [
            ("Physics demo", "physics-demo"),
            (
                "  Q3 -- Revenue / Costs (draft)  ",
                "q3-revenue-costs-draft",
            ),
            ("Owner's notes", "owners-notes"),
            ("Owner\u{2019}s notes", "owners-notes"),
            ("Café menu", "caf-menu"),
            ("../../etc/passwd", "etc-passwd"),
            ("<script>alert(1)</script>", "script-alert-1-script"),
            ("a%2Fb", "a-2fb"),
            ("pub_0123", "pub-0123"),
            ("2026", "2026"),
            ("日本語", ""),
            ("🎉", ""),
            ("---", ""),
        ] {
            assert_eq!(slug(title), expected, "{title:?}");
        }
    }

    #[test]
    fn long_titles_are_cut_without_a_trailing_hyphen() {
        let long = "word ".repeat(40);
        let slugged = slug(&long);
        assert!(slugged.len() <= MAX_SLUG_BYTES);
        assert!(!slugged.ends_with('-'));
        assert!(slugged.starts_with("word-word"));

        // 59 characters then a separator: the hyphen would be the 60th byte and
        // the next letter the 61st, so the slug stops at 59.
        let edge = format!("{} b", "a".repeat(59));
        assert_eq!(slug(&edge), "a".repeat(59));
        assert_eq!(slug(&"x".repeat(100)), "x".repeat(MAX_SLUG_BYTES));
    }

    #[test]
    fn a_slug_is_its_own_slug() {
        for title in ["Physics demo", "a b c", &"word ".repeat(40), "x"] {
            let once = slug(title);
            assert_eq!(slug(&once), once);
        }
    }

    #[test]
    fn segments_put_the_slug_before_the_identifier() {
        assert_eq!(
            publication_segment("Physics demo", &id()),
            format!("physics-demo-{ID}")
        );
        assert_eq!(publication_segment("日本語", &id()), ID);
    }

    #[test]
    fn well_formed_segments_parse() {
        for (segment, expected_slug) in [
            (format!("physics-demo-{ID}"), "physics-demo"),
            (format!("old-title-{ID}"), "old-title"),
            (format!("x-{ID}"), "x"),
            (format!("pub-{ID}"), "pub"),
            (ID.to_owned(), ""),
        ] {
            let parsed = parse_publication_segment(&segment).unwrap();
            assert_eq!(parsed.slug, expected_slug, "{segment}");
            assert_eq!(parsed.publication_id, id(), "{segment}");
        }
        let round_trip = publication_segment("Q3 report", &id());
        assert_eq!(
            parse_publication_segment(&round_trip).unwrap().slug,
            "q3-report"
        );
    }

    #[test]
    fn malformed_segments_are_refused() {
        let upper = ID.to_uppercase();
        for segment in [
            String::new(),
            "pub_".to_owned(),
            "not-an-id".to_owned(),
            format!("{ID}-physics-demo"),
            format!("{ID}x"),
            format!("demo{ID}"),
            format!("-{ID}"),
            format!("--{ID}"),
            format!("demo--{ID}"),
            format!("-demo-{ID}"),
            format!("Demo-{ID}"),
            format!("caf\u{e9}-{ID}"),
            format!("a%20b-{ID}"),
            format!("a.b-{ID}"),
            format!("a_b-{ID}"),
            format!("a/b-{ID}"),
            format!("{}-{ID}", "x".repeat(MAX_SLUG_BYTES + 1)),
            format!("demo-{upper}"),
            format!("demo-{}", &ID[..ID.len() - 1]),
        ] {
            assert!(parse_publication_segment(&segment).is_none(), "{segment:?}");
        }
    }
}
