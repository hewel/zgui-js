//! Resource handling shared by the interactive host and the static renderer.

use std::{error::Error, fmt};

#[cfg(feature = "capture")]
pub mod capture;
pub mod files;
pub mod svg;

/// Invalid or unsupported standalone SVG drawing markup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawingError {
    Xml,
    Root,
    Images,
}

impl fmt::Display for DrawingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Xml => "svg must be well-formed XML without a DTD",
            Self::Root => "svg must have an SVG root element",
            Self::Images => "svg drawing does not support image elements",
        })
    }
}

impl Error for DrawingError {}

/// Admits the drawing parser's inline SVG subset without ambient image resolution.
///
/// # Errors
/// Rejects DTDs, non-SVG roots, and SVG image elements.
pub fn validate_drawing(source: &str) -> Result<(), DrawingError> {
    const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";
    if source.trim().is_empty() {
        return Ok(());
    }
    let document = roxmltree::Document::parse(source).map_err(|_| DrawingError::Xml)?;
    let root = document.root_element();
    let root_tag = root.tag_name();
    if root_tag.name() != "svg" || !matches!(root_tag.namespace(), None | Some(SVG_NAMESPACE)) {
        return Err(DrawingError::Root);
    }
    if root
        .descendants()
        .filter(|node| node.is_element())
        .any(|node| {
            let tag = node.tag_name();
            matches!(tag.namespace(), None | Some(SVG_NAMESPACE))
                && matches!(tag.name(), "image" | "feImage")
        })
    {
        return Err(DrawingError::Images);
    }
    Ok(())
}
/// Audits a stylesheet for CSS resource constructs forbidden in packaged applications.
///
/// # Errors
///
/// Returns a diagnostic for URL tokens, `@import`, or `image-set`, including in nested values.
pub fn audit_stylesheet_image_urls(css: &str) -> Result<(), &'static str> {
    let mut input = cssparser::ParserInput::new(css);
    if forbidden_css(&mut cssparser::Parser::new(&mut input)) {
        return Err(
            "CSS resource URLs, @import, and image-set are unsupported by the native painter; use an image element with a declared package src",
        );
    }
    Ok(())
}

fn forbidden_css(parser: &mut cssparser::Parser<'_, '_>) -> bool {
    use cssparser::Token;
    while let Ok(token) = parser.next_including_whitespace_and_comments().cloned() {
        match token {
            Token::UnquotedUrl(_) | Token::BadUrl(_) => return true,
            Token::AtKeyword(name) if name.eq_ignore_ascii_case("import") => return true,
            Token::Function(name)
                if name.eq_ignore_ascii_case("url")
                    || name.eq_ignore_ascii_case("image-set")
                    || name.eq_ignore_ascii_case("-webkit-image-set") =>
            {
                return true;
            }
            Token::Function(_)
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock
            | Token::CurlyBracketBlock => {
                let nested: Result<bool, cssparser::ParseError<'_, ()>> =
                    parser.parse_nested_block(|parser| Ok(forbidden_css(parser)));
                if nested.unwrap_or(true) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// The decode size needed for a device-pixel demand and a possibly known natural long edge.
pub fn image_decode_class(demand: u32, native: Option<u32>, scalable: bool, limit: u32) -> u32 {
    if scalable {
        return demand.max(1).min(limit);
    }
    // The ladder avoids re-decoding whenever the element grows by one pixel.
    let step = [64, 128, 256, 512, 1024, 2048]
        .into_iter()
        .find(|step| *step >= demand)
        .unwrap_or(limit);
    step.min(limit).min(native.unwrap_or(limit).max(1))
}

/// Mip levels for images large enough to receive their own atlas texture.
pub fn image_mips(decoded: &zgui_image::Decoded) -> Vec<zgui_image::Decoded> {
    if decoded.size.width.max(decoded.size.height) > 512 {
        zgui_image::mip_chain(decoded)
    } else {
        Vec::new()
    }
}
