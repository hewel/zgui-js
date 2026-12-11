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

/// A `font-family: var(--name[, fallback])` reference extracted from a stylesheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontVarReference {
    /// Custom property identifier, including its leading `--`.
    pub name: String,
    /// Optional static fallback declaration text after the comma in `var(--name, fallback)`.
    pub fallback: Option<String>,
}

/// Custom property definition extracted from a stylesheet declaration block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomPropertyDefinition {
    /// Custom property identifier, including its leading `--`.
    pub name: String,
    /// Raw declaration value with any trailing `!important` stripped.
    pub value: String,
    /// Whether the declaration value itself contains a nested `var(...)` call.
    pub contains_var: bool,
}

/// Font-related custom-property and declaration summary extracted by CSS tokenization.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StylesheetFontAnalysis {
    /// True when `font`, `all`, or `font-family` uses `var(...)` in a compound or dynamic form.
    pub opaque_dynamic_font: bool,
    /// True when the stylesheet contains at least one `font` or `all` shorthand declaration.
    pub has_font_shorthand: bool,
    /// Parsed family lists of static `font-family` declarations (excluding CSS-wide keywords).
    pub static_font_family_lists: Vec<Vec<String>>,
    /// Direct `font-family: var(--name[, static_fallback])` references.
    pub font_var_refs: Vec<FontVarReference>,
    /// All custom property (`--*`) definitions present in the stylesheet.
    pub custom_properties: Vec<CustomPropertyDefinition>,
}

/// Tokenizes `css` with `cssparser` (handling comments, strings, nested rules, and CSS escapes)
/// to extract `font-family: var(...)` references, static `font-family` lists, and `--*` definitions.
#[must_use]
pub fn analyze_stylesheet_fonts(css: &str) -> StylesheetFontAnalysis {
    let mut out = StylesheetFontAnalysis::default();
    let mut input = cssparser::ParserInput::new(css);
    let mut parser = cssparser::Parser::new(&mut input);
    scan_font_declarations(&mut parser, false, &mut out);
    out
}

/// Parses a CSS `font-family` value list into individual family names (or an empty `Vec` for
/// CSS-wide keywords `inherit`/`initial`/`unset`/`revert`/`revert-layer`). Returns `None` if the
/// value contains `var(...)`, functions, or invalid syntax.
#[must_use]
pub fn parse_css_font_family_list(value: &str) -> Option<Vec<String>> {
    use cssparser::Token;
    let mut input = cssparser::ParserInput::new(value);
    let mut parser = cssparser::Parser::new(&mut input);
    let mut families: Vec<String> = Vec::new();
    let mut current_idents: Vec<String> = Vec::new();
    let mut current_quoted: Option<String> = None;
    let mut saw_any_in_item = false;

    while let Ok(token) = parser.next_including_whitespace_and_comments().cloned() {
        match token {
            Token::WhiteSpace(_) | Token::Comment(_) => {}
            Token::Comma => {
                if !saw_any_in_item {
                    return None;
                }
                if let Some(q) = current_quoted.take() {
                    families.push(q);
                } else {
                    families.push(current_idents.join(" "));
                    current_idents.clear();
                }
                saw_any_in_item = false;
            }
            Token::QuotedString(s) => {
                if saw_any_in_item || s.trim().is_empty() {
                    return None;
                }
                current_quoted = Some(s.as_ref().to_owned());
                saw_any_in_item = true;
            }
            Token::Ident(ident) => {
                if current_quoted.is_some() {
                    return None;
                }
                current_idents.push(ident.as_ref().to_owned());
                saw_any_in_item = true;
            }
            _ => return None,
        }
    }

    if !saw_any_in_item {
        return None;
    }
    if families.is_empty()
        && current_quoted.is_none()
        && current_idents.len() == 1
        && matches!(
            current_idents[0].to_ascii_lowercase().as_str(),
            "inherit" | "initial" | "unset" | "revert" | "revert-layer"
        )
    {
        return Some(Vec::new());
    }
    if let Some(q) = current_quoted {
        families.push(q);
    } else {
        families.push(current_idents.join(" "));
    }
    Some(families)
}

fn scan_font_declarations(
    parser: &mut cssparser::Parser<'_, '_>,
    in_curly_block: bool,
    out: &mut StylesheetFontAnalysis,
) {
    use cssparser::Token;
    loop {
        let first = loop {
            match parser.next_including_whitespace_and_comments() {
                Ok(
                    Token::WhiteSpace(_)
                    | Token::Comment(_)
                    | Token::Semicolon
                    | Token::CDO
                    | Token::CDC,
                ) => {}
                Ok(tok) => break Some(tok.clone()),
                Err(_) => break None,
            }
        };
        let Some(first) = first else {
            break;
        };

        if let Token::AtKeyword(ref name) = first
            && name.eq_ignore_ascii_case("property")
        {
            out.opaque_dynamic_font = true;
        }
        if matches!(first, Token::CurlyBracketBlock) {
            let _: Result<(), cssparser::ParseError<'_, ()>> =
                parser.parse_nested_block(|nested| {
                    scan_font_declarations(nested, true, out);
                    Ok(())
                });
            continue;
        }
        if matches!(
            first,
            Token::Function(_) | Token::ParenthesisBlock | Token::SquareBracketBlock
        ) {
            let _: Result<(), cssparser::ParseError<'_, ()>> =
                parser.parse_nested_block(|nested| {
                    let _ = stream_contains_var(nested);
                    Ok(())
                });
        }

        let prop_candidate = match (&first, in_curly_block) {
            (Token::Ident(name), true) => Some(name.as_ref().to_owned()),
            _ => None,
        };

        let mut saw_colon = false;
        let mut rhs_start = parser.position();
        let mut rhs_contains_var = false;
        let mut ended_with_curly = false;
        let mut ended_at_semicolon = false;
        let mut bad_syntax = false;

        if prop_candidate.is_some() {
            loop {
                let before = parser.position();
                let Ok(tok) = parser.next_including_whitespace_and_comments().cloned() else {
                    break;
                };
                match tok {
                    Token::WhiteSpace(_) | Token::Comment(_) => {}
                    Token::Colon => {
                        saw_colon = true;
                        rhs_start = parser.position();
                        break;
                    }
                    Token::Semicolon => {
                        ended_at_semicolon = true;
                        break;
                    }
                    Token::CurlyBracketBlock => {
                        ended_with_curly = true;
                        let _: Result<(), cssparser::ParseError<'_, ()>> = parser
                            .parse_nested_block(|nested| {
                                scan_font_declarations(nested, true, out);
                                Ok(())
                            });
                        break;
                    }
                    Token::Function(_) | Token::ParenthesisBlock | Token::SquareBracketBlock => {
                        let _: Result<(), cssparser::ParseError<'_, ()>> = parser
                            .parse_nested_block(|nested| {
                                let _ = stream_contains_var(nested);
                                Ok(())
                            });
                        let _ = before;
                        break;
                    }
                    _ => {
                        let _ = before;
                        break;
                    }
                }
            }
        }

        if ended_with_curly || ended_at_semicolon {
            continue;
        }

        let mut rhs_end = parser.position();
        loop {
            let before_tok = parser.position();
            let Ok(tok) = parser.next_including_whitespace_and_comments().cloned() else {
                rhs_end = before_tok;
                break;
            };
            match tok {
                Token::Semicolon => {
                    rhs_end = before_tok;
                    break;
                }
                Token::CurlyBracketBlock => {
                    ended_with_curly = true;
                    let _: Result<(), cssparser::ParseError<'_, ()>> =
                        parser.parse_nested_block(|nested| {
                            scan_font_declarations(nested, true, out);
                            Ok(())
                        });
                    break;
                }
                Token::BadString(_) | Token::BadUrl(_) => {
                    bad_syntax = true;
                }
                Token::Function(ref name) => {
                    if saw_colon && name.eq_ignore_ascii_case("var") {
                        rhs_contains_var = true;
                    }
                    let nested_var: Result<bool, cssparser::ParseError<'_, ()>> =
                        parser.parse_nested_block(|nested| Ok(stream_contains_var(nested)));
                    if saw_colon && nested_var.unwrap_or(true) {
                        rhs_contains_var = true;
                    }
                }
                Token::ParenthesisBlock | Token::SquareBracketBlock => {
                    let nested_var: Result<bool, cssparser::ParseError<'_, ()>> =
                        parser.parse_nested_block(|nested| Ok(stream_contains_var(nested)));
                    if saw_colon && nested_var.unwrap_or(true) {
                        rhs_contains_var = true;
                    }
                }
                _ => {}
            }
        }

        if ended_with_curly || !saw_colon {
            continue;
        }
        let Some(prop_name) = prop_candidate else {
            continue;
        };
        if bad_syntax {
            out.opaque_dynamic_font = true;
            continue;
        }
        let raw_rhs = strip_trailing_important(parser.slice(rhs_start..rhs_end)).trim();

        if prop_name.starts_with("--") {
            out.custom_properties.push(CustomPropertyDefinition {
                name: prop_name,
                value: raw_rhs.to_owned(),
                contains_var: rhs_contains_var,
            });
        } else if prop_name.eq_ignore_ascii_case("font") || prop_name.eq_ignore_ascii_case("all") {
            out.has_font_shorthand = true;
            if rhs_contains_var {
                out.opaque_dynamic_font = true;
            }
        } else if prop_name.eq_ignore_ascii_case("font-family") {
            if rhs_contains_var {
                match parse_single_font_var_ref(raw_rhs) {
                    Some(var_ref) => out.font_var_refs.push(var_ref),
                    None => out.opaque_dynamic_font = true,
                }
            } else if let Some(list) = parse_css_font_family_list(raw_rhs) {
                if !list.is_empty() {
                    out.static_font_family_lists.push(list);
                }
            } else {
                out.opaque_dynamic_font = true;
            }
        }
    }
}

fn stream_contains_var(parser: &mut cssparser::Parser<'_, '_>) -> bool {
    use cssparser::Token;
    let mut found = false;
    while let Ok(tok) = parser.next_including_whitespace_and_comments().cloned() {
        match tok {
            Token::Function(name) => {
                if name.eq_ignore_ascii_case("var") {
                    found = true;
                }
                let nested: Result<bool, cssparser::ParseError<'_, ()>> =
                    parser.parse_nested_block(|nested| Ok(stream_contains_var(nested)));
                if nested.unwrap_or(true) {
                    found = true;
                }
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                let nested: Result<bool, cssparser::ParseError<'_, ()>> =
                    parser.parse_nested_block(|nested| Ok(stream_contains_var(nested)));
                if nested.unwrap_or(true) {
                    found = true;
                }
            }
            Token::BadString(_) | Token::BadUrl(_) => found = true,
            _ => {}
        }
    }
    found
}

fn strip_trailing_important(rhs: &str) -> &str {
    use cssparser::Token;
    let mut input = cssparser::ParserInput::new(rhs);
    let mut parser = cssparser::Parser::new(&mut input);
    let start = parser.position();
    let mut bang_pos: Option<cssparser::SourcePosition> = None;
    let mut saw_important_after_bang = false;
    loop {
        let pos = parser.position();
        let Ok(tok) = parser.next_including_whitespace_and_comments().cloned() else {
            break;
        };
        match tok {
            Token::WhiteSpace(_) | Token::Comment(_) => {}
            Token::Delim('!') => {
                bang_pos = Some(pos);
                saw_important_after_bang = false;
            }
            Token::Ident(ref name)
                if bang_pos.is_some()
                    && !saw_important_after_bang
                    && name.eq_ignore_ascii_case("important") =>
            {
                saw_important_after_bang = true;
            }
            Token::Function(_)
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock
            | Token::CurlyBracketBlock => {
                bang_pos = None;
                saw_important_after_bang = false;
                let _: Result<(), cssparser::ParseError<'_, ()>> =
                    parser.parse_nested_block(|nested| {
                        while nested.next_including_whitespace_and_comments().is_ok() {}
                        Ok(())
                    });
            }
            _ => {
                bang_pos = None;
                saw_important_after_bang = false;
            }
        }
    }
    if saw_important_after_bang && let Some(pos) = bang_pos {
        parser.slice(start..pos)
    } else {
        rhs
    }
}

fn parse_single_font_var_ref(rhs: &str) -> Option<FontVarReference> {
    use cssparser::Token;
    let mut input = cssparser::ParserInput::new(rhs);
    let mut parser = cssparser::Parser::new(&mut input);
    let first = loop {
        match parser
            .next_including_whitespace_and_comments()
            .ok()?
            .clone()
        {
            Token::WhiteSpace(_) | Token::Comment(_) => {}
            tok => break tok,
        }
    };
    let Token::Function(fn_name) = first else {
        return None;
    };
    if !fn_name.eq_ignore_ascii_case("var") {
        return None;
    }
    let parsed: Result<Option<FontVarReference>, cssparser::ParseError<'_, ()>> = parser
        .parse_nested_block(|inner| {
            let ident = loop {
                match inner.next_including_whitespace_and_comments() {
                    Ok(Token::WhiteSpace(_) | Token::Comment(_)) => {}
                    Ok(Token::Ident(name)) => break Some(name.as_ref().to_owned()),
                    _ => break None,
                }
            };
            let Some(name) = ident.filter(|n| n.starts_with("--")) else {
                return Ok(None);
            };
            loop {
                match inner.next_including_whitespace_and_comments() {
                    Ok(Token::WhiteSpace(_) | Token::Comment(_)) => {}
                    Ok(Token::Comma) => {
                        let fb_start = inner.position();
                        if stream_contains_var(inner) {
                            return Ok(None);
                        }
                        let fb = inner.slice_from(fb_start).trim();
                        if fb.is_empty() {
                            return Ok(None);
                        }
                        return Ok(Some(FontVarReference {
                            name,
                            fallback: Some(fb.to_owned()),
                        }));
                    }
                    Ok(_) => return Ok(None),
                    Err(_) => {
                        return Ok(Some(FontVarReference {
                            name,
                            fallback: None,
                        }));
                    }
                }
            }
        });
    let var_ref = parsed.ok().flatten()?;
    while let Ok(tok) = parser.next_including_whitespace_and_comments() {
        if !matches!(tok, Token::WhiteSpace(_) | Token::Comment(_)) {
            return None;
        }
    }
    Some(var_ref)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzes_theme_and_component_font_variables_and_css_escapes() {
        let components_css = r#"
            @layer zgui.components {
                .zs-input:focus-visible {
                    font-family: var(--zui-type-family-sans);
                }
                .zs-code {
                    font-family: var(--zui-type-family-mono, ui-monospace, monospace) !important;
                }
                .zs-icon::before {
                    content: "\2022";
                }
            }
        "#;
        let comp = analyze_stylesheet_fonts(components_css);
        assert!(!comp.opaque_dynamic_font);
        assert!(!comp.has_font_shorthand);
        assert_eq!(
            comp.font_var_refs,
            vec![
                FontVarReference {
                    name: "--zui-type-family-sans".to_owned(),
                    fallback: None,
                },
                FontVarReference {
                    name: "--zui-type-family-mono".to_owned(),
                    fallback: Some("ui-monospace, monospace".to_owned()),
                },
            ]
        );

        let theme_css = r#"
            @layer zgui.tokens {
                :root {
                    --zui-color-tooltip: var(--zui-color-foreground);
                    --zui-type-family-sans: Geist, ui-sans-serif, system-ui, sans-serif;
                    --zui-type-family-mono: "Geist Mono", ui-monospace, monospace;
                }
            }
        "#;
        let theme = analyze_stylesheet_fonts(theme_css);
        assert!(!theme.opaque_dynamic_font);
        assert_eq!(theme.custom_properties.len(), 3);
        assert!(theme.custom_properties[0].contains_var);
        assert!(!theme.custom_properties[1].contains_var);
        assert_eq!(
            parse_css_font_family_list(&theme.custom_properties[1].value),
            Some(vec![
                "Geist".to_owned(),
                "ui-sans-serif".to_owned(),
                "system-ui".to_owned(),
                "sans-serif".to_owned(),
            ])
        );
        assert_eq!(
            parse_css_font_family_list(&theme.custom_properties[2].value),
            Some(vec![
                "Geist Mono".to_owned(),
                "ui-monospace".to_owned(),
                "monospace".to_owned(),
            ])
        );

        // CSS escapes in property and function names are decoded rather than skipped.
        let escaped = analyze_stylesheet_fonts(r".x { \66 ont-family: v\61 r(--custom-font); }");
        assert_eq!(
            escaped.font_var_refs,
            vec![FontVarReference {
                name: "--custom-font".to_owned(),
                fallback: None,
            }]
        );

        // Compound or shorthand var() expressions flag opaque_dynamic_font conservatively.
        assert!(analyze_stylesheet_fonts(".x { font: 14px var(--f); }").opaque_dynamic_font);
        assert!(
            analyze_stylesheet_fonts(".x { font-family: var(--a), var(--b); }").opaque_dynamic_font
        );

        // Bare `ident;` recovery inside a block must not swallow the next declaration.
        let recovered = analyze_stylesheet_fonts(
            ".card { noop; --zui-type-family-sans: UnregisteredFont; font-family: LateFont; }",
        );
        assert_eq!(recovered.custom_properties.len(), 1);
        assert_eq!(recovered.custom_properties[0].name, "--zui-type-family-sans");
        assert_eq!(recovered.custom_properties[0].value, "UnregisteredFont");
        assert_eq!(
            recovered.static_font_family_lists,
            vec![vec!["LateFont".to_owned()]]
        );

        // `@property` initial-value custom-property registrations flag opaque_dynamic_font,
        // and cyclic custom-property chains mark `contains_var = true` on every hop.
        assert!(
            analyze_stylesheet_fonts(
                r#"@property --my-font { syntax: "*"; inherits: true; initial-value: MissingFont; }"#
            )
            .opaque_dynamic_font
        );
        let cyclic = analyze_stylesheet_fonts(":root { --a: var(--b); --b: var(--a); }");
        assert_eq!(cyclic.custom_properties.len(), 2);
        assert!(cyclic.custom_properties.iter().all(|d| d.contains_var));
    }
}
