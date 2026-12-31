//! Conservative style-sheet formatting. Raffia supplies the actual grammar,
//! syntax spans and ordered AST. Malva supplies the printer. No preprocessing,
//! import loading or evaluation. A source partition guard allows layout changes
//! only at verified boundaries; opaque syntax must remain byte-identical.
use malva::config::{AttrValueQuotes, FormatOptions, HexCase, Quotes};
use raffia::{
    Parser, Span, SpanIgnoredEq, Spanned, Syntax,
    ast::{Declaration, InterpolableIdent, SimpleBlock, Statement, Stylesheet},
};

const MAX: usize = 128 * 1024;
const MAX_NODES: usize = 4096;
const MAX_DEPTH: usize = 64;
const INVALID: &str = "CSS/SCSS/Less 语法错误；草稿未改变。";
const LIMIT: &str = "CSS/SCSS/Less 超过格式化资源限制；草稿未改变。";
const DIFFERENT: &str = "无法确认 CSS/SCSS/Less 格式化保留原始语义；草稿未改变。";

fn bounded(source: &str) -> Result<(), &'static str> {
    if source.len() > MAX || source.contains(['\0', '\r']) || source.starts_with('\u{feff}') {
        return Err(LIMIT);
    }
    // Preliminary conservative bound. Recursive parsing is in the existing
    // isolated worker, never the UI process.
    if source
        .bytes()
        .filter(|&c| {
            matches!(
                c,
                b'{' | b'}' | b'(' | b')' | b'[' | b']' | b';' | b':' | b'?' | b'!'
            )
        })
        .take(MAX_NODES + 1)
        .count()
        > MAX_NODES
    {
        return Err(LIMIT);
    }
    Ok(())
}

fn parse(source: &str, syntax: Syntax) -> Result<Stylesheet<'_>, &'static str> {
    bounded(source)?;
    let mut parser = Parser::new(source, syntax);
    let ast = parser.parse::<Stylesheet>().map_err(|_| INVALID)?;
    if !parser.recoverable_errors().is_empty() {
        return Err(INVALID);
    }
    Ok(ast)
}

#[derive(Debug, PartialEq, Eq)]
enum Piece<'s> {
    Raw(&'s str),
    // Number of semicolons in a grammar boundary, ignoring only CSS white
    // space. An optional final delimiter of an ordinary declaration may
    // be inserted/removed because the parser verifies the containing block.
    Layout(usize),
    FinalDelimiter,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum After {
    Layout,
    OrdinaryDeclaration,
    Exact,
}

fn css_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0c)
}

struct Partition<'s> {
    source: &'s str,
    pieces: Vec<Piece<'s>>,
    nodes: usize,
}

impl<'s> Partition<'s> {
    fn slice(&self, start: usize, end: usize) -> Result<&'s str, &'static str> {
        self.source.get(start..end).ok_or(DIFFERENT)
    }

    fn raw(&mut self, start: usize, end: usize) -> Result<(), &'static str> {
        let raw = self.slice(start, end)?;
        self.pieces.push(Piece::Raw(raw));
        Ok(())
    }

    fn gap(
        &mut self,
        start: usize,
        end: usize,
        mode: After,
        final_gap: bool,
    ) -> Result<(), &'static str> {
        let raw = self.slice(start, end)?;
        if mode == After::Exact {
            self.pieces.push(Piece::Raw(raw));
            return Ok(());
        }
        // A gap containing comments, unsupported tokens, or any other
        // non-layout bytes remains exactly as written, including newline
        // topology, indentation and their position relative to delimiters.
        if !raw.bytes().all(|b| css_space(b) || b == b';') {
            self.pieces.push(Piece::Raw(raw));
            return Ok(());
        }
        let semicolons = raw.bytes().filter(|&b| b == b';').count();
        if final_gap && mode == After::OrdinaryDeclaration && semicolons <= 1 {
            self.pieces.push(Piece::FinalDelimiter);
        } else {
            self.pieces.push(Piece::Layout(semicolons));
        }
        Ok(())
    }

    fn colon_layout(
        &mut self,
        span: &Span,
        name_end: usize,
        colon: &Span,
        value_start: usize,
    ) -> Result<(), &'static str> {
        if self.slice(colon.start, colon.end)? != ":" {
            return Err(DIFFERENT);
        }
        self.raw(span.start, name_end)?;
        self.gap(name_end, colon.start, After::Layout, false)?;
        self.raw(colon.start, colon.end)?;
        self.gap(colon.end, value_start, After::Layout, false)?;
        // Everything inside the value, including spaces, numbers, escaped
        // strings, url()/calc()/var() fallback, interpolation and comments,
        // is byte exact. Never lexically normalize the value.
        self.raw(value_start, span.end)
    }

    fn declaration(&mut self, d: &Declaration<'_>) -> Result<After, &'static str> {
        let ordinary = matches!(&d.name, InterpolableIdent::Literal(ident)
            if !ident.name.starts_with("--") && !ident.name.eq_ignore_ascii_case("filter"))
            && d.name_suffix.is_none()
            && d.less_property_merge.is_none()
            && !d.value.is_empty();
        if !ordinary {
            // Custom properties, interpolation in the property name, hacks
            // and opaque/empty values preserve the entire declaration and
            // its exact following gap, including final semicolon and spaces.
            self.raw(d.span.start, d.span.end)?;
            return Ok(After::Exact);
        }
        let value_start = d.value.first().ok_or(DIFFERENT)?.span().start;
        self.colon_layout(&d.span, d.name.span().end, &d.colon_span, value_start)?;
        Ok(After::OrdinaryDeclaration)
    }

    fn block(
        &mut self,
        span: &Span,
        head_end: usize,
        block: &SimpleBlock<'_>,
        depth: usize,
    ) -> Result<After, &'static str> {
        if block.span.end != span.end
            || block.span.start >= block.span.end
            || self.slice(block.span.start, block.span.start + 1)? != "{"
            || self.slice(block.span.end - 1, block.span.end)? != "}"
        {
            return Err(DIFFERENT);
        }
        // The raw selector / prelude is exact (including all descendant or
        // adjacent combinator spaces); only external spacing may change.
        self.raw(span.start, head_end)?;
        self.gap(head_end, block.span.start, After::Layout, false)?;
        self.raw(block.span.start, block.span.start + 1)?;
        self.list(
            &block.statements,
            block.span.start + 1,
            block.span.end - 1,
            depth + 1,
        )?;
        self.raw(block.span.end - 1, block.span.end)?;
        Ok(After::Layout)
    }

    fn statement(&mut self, s: &Statement<'_>, depth: usize) -> Result<After, &'static str> {
        self.nodes += 1;
        if self.nodes > MAX_NODES || depth > MAX_DEPTH {
            return Err(LIMIT);
        }
        match s {
            Statement::Declaration(d) => self.declaration(d),
            Statement::QualifiedRule(r) => {
                self.block(&r.span, r.selector.span.end, &r.block, depth)
            }
            Statement::AtRule(r)
                if r.block.is_some()
                    && [
                        "media",
                        "supports",
                        "layer",
                        "container",
                        "font-face",
                        "keyframes",
                        "-webkit-keyframes",
                        "page",
                        "scope",
                        "mixin",
                        "function",
                        "include",
                    ]
                    .iter()
                    .any(|name| r.name.name.eq_ignore_ascii_case(name)) =>
            {
                let end = r.prelude.as_ref().map_or(r.name.span.end, |p| p.span().end);
                self.block(&r.span, end, r.block.as_ref().ok_or(DIFFERENT)?, depth)
            }
            Statement::KeyframeBlock(r) => {
                let end = r.selectors.last().ok_or(DIFFERENT)?.span().end;
                self.block(&r.span, end, &r.block, depth)
            }
            Statement::LessMixinDefinition(r) => {
                let end = r.guard.as_ref().map_or(r.params.span.end, |g| g.span.end);
                self.block(&r.span, end, &r.block, depth)
            }
            Statement::SassVariableDeclaration(d) => {
                self.colon_layout(
                    &d.span,
                    d.name.span.end,
                    &d.colon_span,
                    d.value.span().start,
                )?;
                // Variable assignment can contain preprocessor-specific
                // expressions; keep an explicit terminator unchanged.
                Ok(After::Layout)
            }
            Statement::LessVariableDeclaration(d) => {
                self.colon_layout(
                    &d.span,
                    d.name.span.end,
                    &d.colon_span,
                    d.value.span().start,
                )?;
                Ok(After::Layout)
            }
            // Other dialect constructs, at-rules and mixin calls remain opaque.
            // The strict AST comparison still validates their syntax and order.
            _ => {
                self.raw(s.span().start, s.span().end)?;
                Ok(After::Exact)
            }
        }
    }

    fn list(
        &mut self,
        list: &[Statement<'_>],
        start: usize,
        end: usize,
        depth: usize,
    ) -> Result<(), &'static str> {
        let mut cursor = start;
        let mut mode = After::Layout;
        for statement in list {
            let span = statement.span();
            if span.start < cursor || span.start >= span.end || span.end > end {
                return Err(DIFFERENT);
            }
            self.gap(cursor, span.start, mode, false)?;
            mode = self.statement(statement, depth)?;
            cursor = span.end;
        }
        self.gap(cursor, end, mode, true)
    }
}

fn partition<'s>(source: &'s str, ast: &Stylesheet<'_>) -> Result<Vec<Piece<'s>>, &'static str> {
    let mut p = Partition {
        source,
        pieces: Vec::new(),
        nodes: 0,
    };
    if ast.span.start != 0 || ast.span.end != source.len() {
        return Err(DIFFERENT);
    }
    p.list(&ast.statements, 0, source.len(), 0)?;
    Ok(p.pieces)
}

fn preserved(before: &str, after: &str, syntax: Syntax) -> Result<bool, &'static str> {
    let left = parse(before, syntax)?;
    let right = parse(after, syntax)?;
    Ok(left.span_ignored_eq(&right) && partition(before, &left)? == partition(after, &right)?)
}

pub(crate) fn format_css(source: &str, syntax: Syntax) -> Result<Option<String>, &'static str> {
    if syntax == Syntax::Sass {
        return Err(INVALID);
    }
    {
        let before = parse(source, syntax)?;
        partition(source, &before)?;
    }
    for quote in [Quotes::PreferDouble, Quotes::PreferSingle] {
        let mut options = FormatOptions::default();
        options.layout.print_width = 100;
        options.layout.indent_width = 2;
        options.language.declaration_order = None;
        options.language.hex_case = HexCase::Ignore;
        options.language.hex_color_length = None;
        options.language.omit_number_leading_zero = false;
        options.language.keyframe_selector_notation = None;
        options.language.attr_value_quotes = AttrValueQuotes::Ignore;
        options.language.format_comments = false;
        options.language.align_comments = false;
        options.language.trailing_comma = false;
        options.language.quotes = quote;
        let mut result = malva::format_text(source, syntax, &options).map_err(|_| INVALID)?;
        let trailing = source.len() - source.trim_end_matches('\n').len();
        result.truncate(result.trim_end_matches('\n').len());
        if result.len().checked_add(trailing).is_none_or(|n| n > MAX) {
            return Err(LIMIT);
        }
        result.extend(std::iter::repeat_n('\n', trailing));
        if preserved(source, &result, syntax)? {
            return Ok((result != source).then_some(result));
        }
    }
    Err(DIFFERENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(source: &str, syntax: Syntax) -> String {
        let out = format_css(source, syntax)
            .unwrap()
            .expect("ordinary style formatting");
        assert!(preserved(source, &out, syntax).unwrap());
        out
    }

    #[test]
    fn normal_css_scss_less_and_cascade_order() {
        for (src, mode) in [
            (".a{color:red;color:blue;margin:0;}\n", Syntax::Css),
            ("$c:red;\n.a{color:$c;&:hover{color:blue;}}\n", Syntax::Scss),
            ("@c:red;\n.a{color:@c;}\n", Syntax::Less),
        ] {
            assert_ne!(changed(src, mode), src);
        }
        let out = changed(".a{color:red;color:blue;}\n", Syntax::Css);
        assert!(out.find("color: red").unwrap() < out.find("color: blue").unwrap());
    }

    #[test]
    fn protects_raw_selector_value_and_comment_semantics() {
        for (left, right, mode) in [
            (".a .b{color:red;}", ".a.b{color:red;}", Syntax::Css),
            (
                ".a{color:red;color:blue;}",
                ".a{color:blue;color:red;}",
                Syntax::Css,
            ),
            (".a{--x: a  b;}", ".a{--x: a b;}", Syntax::Css),
            (".a{--x: a ;}", ".a{--x: a;}", Syntax::Css),
            (
                ".a{width:calc(1px + 2px);}",
                ".a{width:calc(1px+2px);}",
                Syntax::Css,
            ),
            (
                ".a{background:url(\"a  b\");}",
                ".a{background:url(\"a b\");}",
                Syntax::Css,
            ),
            (".a{color:#ABCD;}", ".a{color:#abcd;}", Syntax::Css),
            (
                "/* a */\n.a{color:red;}",
                "/* b */\n.a{color:red;}",
                Syntax::Css,
            ),
            (
                "$x:red;\n.a{color:$x;}",
                "$x:red;\n.a{color:blue;}",
                Syntax::Scss,
            ),
            (
                ".a-#{$x}{color:red;}",
                ".a-#{ $x }{color:red;}",
                Syntax::Scss,
            ),
            (
                ".a{content:~\"a  b\";}",
                ".a{content:~\"a b\";}",
                Syntax::Less,
            ),
        ] {
            assert_ne!(preserved(left, right, mode), Ok(true), "{left} -> {right}");
        }
    }

    #[test]
    fn unchanged_or_refusal_for_opaque_syntax_and_bad_input() {
        let draft = ".a{--x: a  b; width:var(--x, 1px);}\n";
        if let Ok(Some(out)) = format_css(draft, Syntax::Css) {
            assert!(preserved(draft, &out, Syntax::Css).unwrap());
        }
        assert!(format_css(".a { color: red", Syntax::Css).is_err());
        assert!(format_css(&"x".repeat(MAX + 1), Syntax::Less).is_err());
        assert!(format_css("a\0b", Syntax::Scss).is_err());
    }
}
