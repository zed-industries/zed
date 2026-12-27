//! Stylesheets as CSS Syntax 3 reads them, with the rules the cascade
//! needs: style rules (nested ones included, as CSS Nesting writes them),
//! `@media`, `@supports`, `@layer`, `@import` and `@scope`.

use cssparser::{
    AtRuleParser, CowRcStr, DeclarationParser, ParseError, Parser, ParserState,
    QualifiedRuleParser, RuleBodyItemParser, RuleBodyParser, StyleSheetParser, Token,
};

use super::{
    media::{MediaList, Supports},
    selectors::{Selector, parse_selectors},
};

/// A property and its value, such as `color: red !important`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Declaration {
    /// The property, in lowercase, or a custom property as written.
    pub(crate) name: String,
    /// The value as written, without `!important`.
    pub(crate) value: String,
    pub(crate) important: bool,
}

/// A style rule, with what decides whether and where it applies.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StyleRule {
    pub(crate) selectors: Vec<Selector>,
    /// The selector list as written, with nesting resolved.
    pub(crate) written: String,
    pub(crate) declarations: Vec<Declaration>,
    /// The media queries of the `@media` rules and imports it's in, which
    /// all must match.
    pub(crate) media: Vec<MediaList>,
    /// The cascade layer it's in, by its path, as `["base", "forms"]` for
    /// `@layer base.forms`.
    pub(crate) layer: Option<Vec<String>>,
}

/// An `@import`, which the loader replaces by the stylesheet it names.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Import {
    pub(crate) url: String,
    pub(crate) media: MediaList,
    /// `layer` or `layer(name)`: the layer the imported rules go in, with
    /// an anonymous one written as `None`.
    pub(crate) layer: Option<Option<Vec<String>>>,
    /// Whether its `supports()` condition holds.
    pub(crate) supported: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Stylesheet {
    pub(crate) imports: Vec<Import>,
    pub(crate) rules: Vec<StyleRule>,
    /// The cascade layers, in the order they're first named.
    pub(crate) layers: Vec<Vec<String>>,
}

impl Stylesheet {
    /// Reads `text`, asking `supported(property, value)` for the
    /// conditions of `@supports`.
    pub(crate) fn parse(text: &str, supported: &dyn Fn(&str, &str) -> bool) -> Stylesheet {
        let mut output = Stylesheet::default();
        let mut anonymous_layers = 0;
        let mut input = Parser::new(text);
        let mut parser = RuleParser {
            output: &mut output,
            context: Context::default(),
            supported,
            anonymous_layers: &mut anonymous_layers,
            declarations_rule: None,
        };
        for result in StyleSheetParser::new(&mut input, &mut parser) {
            if let Err((error, text, _)) = result {
                log::debug!("skipped CSS that can't be read: {error:?} in {text:?}");
            }
        }
        output
    }

    /// Adds `layer` and the layers it's in, in order, unless they're named
    /// already.
    pub(crate) fn name_layer(&mut self, layer: &[String]) {
        for end in 1..=layer.len() {
            let path = layer[..end].to_vec();
            if !self.layers.contains(&path) {
                self.layers.push(path);
            }
        }
    }
}

/// Where rules are being read: in which rule, conditions and layer.
#[derive(Clone, Debug, Default)]
struct Context {
    /// The selector of the style rule they're nested in, as written and
    /// read.
    parent: Option<(String, Vec<Selector>)>,
    media: Vec<MediaList>,
    layer: Option<Vec<String>>,
}

struct RuleParser<'a> {
    output: &'a mut Stylesheet,
    context: Context,
    supported: &'a dyn Fn(&str, &str) -> bool,
    anonymous_layers: &'a mut usize,
    /// The rule the declarations being read go in, while no other rule has
    /// come after it.
    declarations_rule: Option<usize>,
}

enum AtRulePrelude {
    Import(Import),
    /// `@layer a, b;`, or `@layer a { … }`, or `@layer { … }` without names.
    Layer(Vec<Vec<String>>),
    Media(MediaList),
    Supports(bool),
    /// `@scope (selector)`, with its selector.
    Scope(Option<String>),
}

/// The items of a block: what the cssparser traits return, as the rules
/// themselves go into the stylesheet as they're read.
enum Item {
    Declaration(Declaration),
    Rule,
}

/// Splits `text` at commas outside parentheses, brackets and strings.
fn split_top_level_commas(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut start = 0;
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, character) {
            (_, '\\') => escaped = true,
            (Some(open), _) if character == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(character),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') => depth = depth.saturating_sub(1),
            (None, ',') if depth == 0 => {
                parts.push(&text[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// A nested selector list with its parent's put in: for `&` where it's
/// written, or before it as an ancestor where it isn't.
fn resolve_nesting(selector_text: &str, parent: Option<&str>) -> String {
    let Some(parent) = parent else {
        return selector_text.trim().to_string();
    };
    let parent = format!(":is({parent})");
    split_top_level_commas(selector_text)
        .into_iter()
        .map(|selector| {
            let selector = selector.trim();
            if selector.contains('&') {
                selector.replace('&', &parent)
            } else {
                format!("{parent} {selector}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

impl RuleParser<'_> {
    fn nested(&mut self, context: Context) -> RuleParser<'_> {
        RuleParser {
            output: self.output,
            context,
            supported: self.supported,
            anonymous_layers: self.anonymous_layers,
            declarations_rule: None,
        }
    }

    fn push_rule(&mut self, selectors: Vec<Selector>, written: String) -> usize {
        self.output.rules.push(StyleRule {
            selectors,
            written,
            declarations: Vec::new(),
            media: self.context.media.clone(),
            layer: self.context.layer.clone(),
        });
        self.output.rules.len() - 1
    }

    /// Reads a block of declarations and nested rules, the declarations
    /// going into the rule at `own` until a nested rule comes.
    fn parse_body(&mut self, input: &mut Parser, own: Option<usize>) {
        self.declarations_rule = own;
        let mut body = RuleBodyParser::new(input, self);
        while let Some(result) = body.next() {
            if let Err((error, text, _)) = result {
                log::debug!("skipped CSS that can't be read: {error:?} in {text:?}");
            }
        }
    }

    /// Puts a declaration of a nested block in its rule. Declarations after
    /// a nested rule go in a rule of their own after it, with the parent's
    /// selector, as CSS Nesting has them.
    fn place_declaration(&mut self, declaration: Declaration) {
        let last = self.output.rules.len().checked_sub(1);
        if self.declarations_rule.is_none() || self.declarations_rule != last {
            let Some((written, selectors)) = self.context.parent.clone() else {
                return;
            };
            self.declarations_rule = Some(self.push_rule(selectors, written));
        }
        if let Some(rule) = self
            .declarations_rule
            .and_then(|rule| self.output.rules.get_mut(rule))
        {
            rule.declarations.push(declaration);
        }
    }

    fn layer_path(&mut self, name: Option<Vec<String>>) -> Vec<String> {
        let mut path = self.context.layer.clone().unwrap_or_default();
        match name {
            Some(name) => path.extend(name),
            None => {
                *self.anonymous_layers += 1;
                path.push(format!("\u{0}anonymous{}", self.anonymous_layers));
            }
        }
        self.output.name_layer(&path);
        path
    }
}

fn parse_layer_name(input: &mut Parser) -> Result<Vec<String>, ParseError<()>> {
    let mut parts = vec![input.expect_ident_cloned()?.to_string()];
    loop {
        let state = input.state();
        match input.next_including_whitespace() {
            Ok(Token::Delim('.')) => {
                parts.push(input.expect_ident_cloned()?.to_string());
            }
            _ => {
                input.reset(&state);
                return Ok(parts);
            }
        }
    }
}

fn consume_all(input: &mut Parser) {
    while input.next().is_ok() {}
}

impl<'i> QualifiedRuleParser<'i> for RuleParser<'_> {
    type Prelude = (String, Vec<Selector>);
    type QualifiedRule = Item;
    type Error = ();

    fn parse_prelude(&mut self, input: &mut Parser<'i>) -> Result<Self::Prelude, ParseError<()>> {
        let start = input.position();
        consume_all(input);
        let text = input.slice_from(start);
        let parent = self
            .context
            .parent
            .as_ref()
            .map(|(written, _)| written.as_str());
        let written = resolve_nesting(text, parent);
        match parse_selectors(&written) {
            Some(selectors) => Ok((written, selectors)),
            None => Err(input.new_error_for_next_token()),
        }
    }

    fn parse_block(
        &mut self,
        (written, selectors): Self::Prelude,
        _start: &ParserState,
        input: &mut Parser<'i>,
    ) -> Result<Item, ParseError<()>> {
        let context = Context {
            parent: Some((written.clone(), selectors.clone())),
            ..self.context.clone()
        };
        let mut nested = self.nested(context);
        // The rule takes its place before the rules nested in it.
        let own = nested.push_rule(selectors, written);
        nested.parse_body(input, Some(own));
        Ok(Item::Rule)
    }
}

impl<'i> AtRuleParser<'i> for RuleParser<'_> {
    type Prelude = AtRulePrelude;
    type AtRule = Item;
    type Error = ();

    fn parse_prelude(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i>,
    ) -> Result<AtRulePrelude, ParseError<()>> {
        match name.to_ascii_lowercase().as_str() {
            "import" if self.context.parent.is_none() => {
                let url = input.expect_url_or_string()?.to_string();
                let layer = if input
                    .try_parse(|input| input.expect_ident_matching("layer"))
                    .is_ok()
                {
                    Some(None)
                } else if let Ok(name) = input.try_parse(|input| {
                    input.expect_function_matching("layer")?;
                    input.parse_nested_block(parse_layer_name)
                }) {
                    Some(Some(name))
                } else {
                    None
                };
                let supported = self.supported;
                let supported = input
                    .try_parse(|input| {
                        input.expect_function_matching("supports")?;
                        input.parse_nested_block(|input| {
                            // `supports(display: grid)` holds a bare
                            // declaration, or a condition.
                            if let Ok(holds) = input.try_parse(|input| {
                                let name = input.expect_ident_cloned()?.to_ascii_lowercase();
                                input.expect_colon()?;
                                let start = input.position();
                                consume_all(input);
                                Ok::<_, ParseError<()>>(supported(
                                    &name,
                                    input.slice_from(start).trim(),
                                ))
                            }) {
                                return Ok(holds);
                            }
                            Supports::parse(input, supported).map(|supports| supports.holds())
                        })
                    })
                    .unwrap_or(true);
                Ok(AtRulePrelude::Import(Import {
                    url,
                    media: MediaList::parse(input),
                    layer,
                    supported,
                }))
            }
            "layer" => {
                if input.is_exhausted() {
                    return Ok(AtRulePrelude::Layer(Vec::new()));
                }
                let names = input.parse_comma_separated(parse_layer_name)?;
                Ok(AtRulePrelude::Layer(names))
            }
            "media" => Ok(AtRulePrelude::Media(MediaList::parse(input))),
            "supports" => {
                let supports = Supports::parse(input, self.supported)?;
                Ok(AtRulePrelude::Supports(supports.holds()))
            }
            "scope" => {
                let scope = input
                    .try_parse(|input| {
                        input.expect_parenthesis_block()?;
                        input.parse_nested_block(|input| {
                            let start = input.position();
                            consume_all(input);
                            Ok::<_, ParseError<()>>(input.slice_from(start).trim().to_string())
                        })
                    })
                    .ok();
                // `to (limit)` isn't read: the scope reaches all the way in.
                consume_all(input);
                Ok(AtRulePrelude::Scope(scope))
            }
            // `@font-face`, `@keyframes`, `@page`, `@property`,
            // `@container` and others don't style elements the canvas can
            // read, so their blocks are skipped.
            _ => Err(input.new_error_for_next_token()),
        }
    }

    fn rule_without_block(
        &mut self,
        prelude: AtRulePrelude,
        _start: &ParserState,
    ) -> Result<Item, ()> {
        match prelude {
            AtRulePrelude::Import(import) => {
                self.output.imports.push(import);
                Ok(Item::Rule)
            }
            AtRulePrelude::Layer(names) if !names.is_empty() => {
                for name in names {
                    self.layer_path(Some(name));
                }
                Ok(Item::Rule)
            }
            _ => Err(()),
        }
    }

    fn parse_block(
        &mut self,
        prelude: AtRulePrelude,
        _start: &ParserState,
        input: &mut Parser<'i>,
    ) -> Result<Item, ParseError<()>> {
        let mut context = self.context.clone();
        match prelude {
            AtRulePrelude::Import(_) => return Err(input.new_error_for_next_token()),
            AtRulePrelude::Layer(mut names) => {
                if names.len() > 1 {
                    return Err(input.new_error_for_next_token());
                }
                context.layer = Some(self.layer_path(names.pop()));
            }
            AtRulePrelude::Media(media) => context.media.push(media),
            AtRulePrelude::Supports(holds) => {
                if !holds {
                    consume_all(input);
                    return Ok(Item::Rule);
                }
            }
            AtRulePrelude::Scope(scope) => {
                if let Some(scope) = scope {
                    let parent = context.parent.as_ref().map(|(written, _)| written.as_str());
                    let written = resolve_nesting(&scope, parent);
                    let Some(selectors) = parse_selectors(&written) else {
                        consume_all(input);
                        return Ok(Item::Rule);
                    };
                    context.parent = Some((written, selectors));
                }
            }
        }
        let in_style_rule = context.parent.is_some();
        let mut nested = self.nested(context);
        if in_style_rule {
            nested.parse_body(input, None);
        } else {
            let mut sheet = StyleSheetParser::new(input, &mut nested);
            while let Some(result) = sheet.next() {
                if let Err((error, text, _)) = result {
                    log::debug!("skipped CSS that can't be read: {error:?} in {text:?}");
                }
            }
        }
        Ok(Item::Rule)
    }
}

impl<'i> DeclarationParser<'i> for RuleParser<'_> {
    type Declaration = Item;
    type Error = ();

    fn parse_value(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i>,
        _declaration_start: &ParserState,
    ) -> Result<Item, ParseError<()>> {
        let start = input.position();
        consume_all(input);
        let text = input.slice_from(start);
        let (value, important) = split_important(text);
        let custom = name.starts_with("--");
        if value.is_empty() && !custom {
            return Err(input.new_error_for_next_token());
        }
        let declaration = Declaration {
            name: if custom {
                name.to_string()
            } else {
                name.to_ascii_lowercase()
            },
            value,
            important,
        };
        if self.context.parent.is_some() {
            self.place_declaration(declaration);
            return Ok(Item::Rule);
        }
        Ok(Item::Declaration(declaration))
    }
}

impl<'i> RuleBodyItemParser<'i, Item, ()> for RuleParser<'_> {
    fn parse_declarations(&self) -> bool {
        true
    }

    fn parse_qualified(&self) -> bool {
        true
    }
}

/// A value without a trailing `!important`, and whether it had one.
fn split_important(text: &str) -> (String, bool) {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(before) = lower.strip_suffix("important") {
        let before = before.trim_end();
        if let Some(value) = before.strip_suffix('!') {
            return (trimmed[..value.len()].trim().to_string(), true);
        }
    }
    (trimmed.to_string(), false)
}

/// The declarations of a `style` attribute.
pub(crate) fn parse_declaration_list(text: &str) -> Vec<Declaration> {
    let mut output = Stylesheet::default();
    let mut anonymous_layers = 0;
    let mut input = Parser::new(text);
    let supported = |_: &str, _: &str| true;
    let mut parser = RuleParser {
        output: &mut output,
        context: Context::default(),
        supported: &supported,
        anonymous_layers: &mut anonymous_layers,
        declarations_rule: None,
    };
    let body = RuleBodyParser::new(&mut input, &mut parser);
    body.filter_map(|result| match result {
        Ok(Item::Declaration(declaration)) => Some(declaration),
        _ => None,
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Stylesheet {
        Stylesheet::parse(text, &|name, _| name != "mask-type")
    }

    fn rules(sheet: &Stylesheet) -> Vec<(String, Vec<(String, String, bool)>)> {
        sheet
            .rules
            .iter()
            .map(|rule| {
                (
                    rule.written.clone(),
                    rule.declarations
                        .iter()
                        .map(|declaration| {
                            (
                                declaration.name.clone(),
                                declaration.value.clone(),
                                declaration.important,
                            )
                        })
                        .collect(),
                )
            })
            .collect()
    }

    fn declaration(name: &str, value: &str, important: bool) -> (String, String, bool) {
        (name.to_string(), value.to_string(), important)
    }

    #[test]
    fn test_style_rules() {
        let sheet = parse(
            r#"
            /* a comment { color: red } */
            .notice, p.notice { COLOR: green; font-weight: bold !important; --Accent: #0d47a1; --empty: ; }
            a:unknown-thing { color: red }
            nav a { background: url("a;b") }
            p { margin: }
            "#,
        );
        assert_eq!(
            rules(&sheet),
            [
                (
                    ".notice, p.notice".to_string(),
                    vec![
                        declaration("color", "green", false),
                        declaration("font-weight", "bold", true),
                        declaration("--Accent", "#0d47a1", false),
                        declaration("--empty", "", false),
                    ]
                ),
                (
                    "nav a".to_string(),
                    vec![declaration("background", "url(\"a;b\")", false)]
                ),
                ("p".to_string(), vec![]),
            ]
        );
        assert_eq!(
            sheet.rules.first().map(|rule| rule.selectors.len()),
            Some(2)
        );
    }

    #[test]
    fn test_nesting() {
        let sheet = parse(
            ".card { color: black; & > h2 { margin: 0 } .title, &:hover { color: red } \
             @media (min-width: 40em) { padding: 2rem; .body { padding: 1rem } } }",
        );
        let written = sheet
            .rules
            .iter()
            .map(|rule| {
                (
                    rule.written.as_str(),
                    rule.media.len(),
                    rule.declarations.len(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            written,
            [
                (".card", 0, 1),
                (":is(.card) > h2", 0, 1),
                (":is(.card) .title, :is(.card):hover", 0, 1),
                (".card", 1, 1),
                (":is(.card) .body", 1, 1),
            ]
        );
    }

    #[test]
    fn test_at_rules() {
        let sheet = parse(
            r#"
            @charset "utf-8";
            @import url("base.css") layer(base) screen;
            @import "theme.css" supports(mask-type: alpha);
            @layer reset, base;
            @layer base.forms { input { border: 1px solid } }
            @layer { a { color: blue } }
            @media print { p { color: black } }
            @media screen and (prefers-color-scheme: dark) { :root { --bg: black } }
            @supports (display: grid) { .grid { display: grid } }
            @supports (mask-type: alpha) { .masked { color: red } }
            @font-face { font-family: X; src: url(x.woff) }
            @keyframes spin { from { color: red } }
            @scope (.card) { img { border: 0 } }
            "#,
        );
        assert_eq!(
            sheet
                .imports
                .iter()
                .map(|import| (import.url.as_str(), import.layer.clone(), import.supported))
                .collect::<Vec<_>>(),
            [
                ("base.css", Some(Some(vec!["base".to_string()])), true),
                ("theme.css", None, false),
            ]
        );
        assert_eq!(
            sheet
                .layers
                .iter()
                .map(|layer| layer.join("."))
                .collect::<Vec<_>>(),
            ["reset", "base", "base.forms", "\u{0}anonymous1"]
        );
        let written = sheet
            .rules
            .iter()
            .map(|rule| {
                (
                    rule.written.as_str(),
                    rule.layer.as_ref().map(|layer| layer.join(".")),
                    rule.media.len(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            written,
            [
                ("input", Some("base.forms".to_string()), 0),
                ("a", Some("\u{0}anonymous1".to_string()), 0),
                ("p", None, 1),
                (":root", None, 1),
                (".grid", None, 0),
                (":is(.card) img", None, 0),
            ]
        );
    }

    #[test]
    fn test_declaration_list() {
        let declarations =
            parse_declaration_list("color: red; background: url(\"a;b\") ;; margin:0 ! important");
        assert_eq!(
            declarations
                .iter()
                .map(|declaration| (
                    declaration.name.as_str(),
                    declaration.value.as_str(),
                    declaration.important
                ))
                .collect::<Vec<_>>(),
            [
                ("color", "red", false),
                ("background", "url(\"a;b\")", false),
                ("margin", "0", true)
            ]
        );
    }
}
