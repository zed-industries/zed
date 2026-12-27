//! The cascade (CSS Cascade 5) with custom properties (CSS Variables 1), and
//! the computed values of the properties the canvas draws.

use std::collections::HashMap;

use cssparser::{Parser, Token};
use gpui::Rgba;

use super::{
    media::{Environment, MediaList},
    selectors::{ElementTree, Selector, Specificity},
    syntax::{Declaration, Stylesheet, parse_declaration_list},
    values::{
        BLACK, Length, Lengths, ParseResult, Percentages, TRANSPARENT, parse_all, parse_color,
        parse_length, parse_number,
    },
};

const USER_AGENT_CSS: &str = include_str!("user_agent.css");

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Origin {
    UserAgent,
    Author,
}

#[derive(Clone, Debug)]
struct CascadeRule {
    origin: Origin,
    selectors: Vec<Selector>,
    written: String,
    declarations: Vec<Declaration>,
    media: Vec<MediaList>,
    layer: Option<Vec<String>>,
}

/// The stylesheets of a page, the browser's own first, in the order the
/// cascade reads them.
#[derive(Clone, Debug)]
pub(crate) struct StyleSet {
    rules: Vec<CascadeRule>,
    /// The author cascade layers, in the order they were first named.
    layers: Vec<Vec<String>>,
    sheets: usize,
    anonymous_layers: usize,
}

/// A declaration from an author stylesheet that styles an element, with the
/// selector it came with.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Applied {
    pub(crate) name: String,
    pub(crate) value: String,
    pub(crate) selector: String,
}

/// The computed styles of the elements of a page, by their index.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Styles {
    pub(crate) computed: Vec<ComputedStyle>,
    /// The author declarations that win for each element, by the property
    /// they're written for.
    pub(crate) applied: Vec<Vec<Applied>>,
}

impl Default for StyleSet {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether `@supports` holds for a declaration: whether it's a property the
/// cascade knows with a value it can read.
pub(crate) fn supports(name: &str, value: &str) -> bool {
    if name.starts_with("--") {
        return true;
    }
    let style = ComputedStyle::initial();
    let context = Context {
        parent: &style,
        root_font_size: 16.,
        viewport_width: 1024.,
        viewport_height: 768.,
        prefers_dark: false,
    };
    expand(name, value)
        .iter()
        .any(|(longhand, specified)| match specified {
            Specified::Value(value) => {
                css_wide_keyword(value).is_some()
                    || apply(&mut style.clone(), longhand, value, &context)
            }
            Specified::Pending { .. } => true,
        })
}

impl StyleSet {
    pub(crate) fn new() -> StyleSet {
        let sheet = Stylesheet::parse(USER_AGENT_CSS, &|_, _| true);
        StyleSet {
            rules: sheet
                .rules
                .into_iter()
                .map(|rule| CascadeRule {
                    origin: Origin::UserAgent,
                    selectors: rule.selectors,
                    written: rule.written,
                    declarations: rule.declarations,
                    media: rule.media,
                    layer: None,
                })
                .collect(),
            layers: Vec::new(),
            sheets: 0,
            anonymous_layers: 0,
        }
    }

    pub(crate) fn name_layer(&mut self, layer: &[String]) {
        for end in 1..=layer.len() {
            let path = layer[..end].to_vec();
            if !self.layers.contains(&path) {
                self.layers.push(path);
            }
        }
    }

    /// A new anonymous layer, in `parent` if there's one.
    pub(crate) fn anonymous_layer(&mut self, parent: Option<&[String]>) -> Vec<String> {
        self.anonymous_layers += 1;
        let mut path = parent.map(<[String]>::to_vec).unwrap_or_default();
        path.push(format!("\u{0}import{}", self.anonymous_layers));
        self.name_layer(&path);
        path
    }

    /// Adds an author stylesheet after the ones added so far. `layer` and
    /// `media` are those of the `@import` or `<link>` it comes from; the
    /// sheets it imports must be added before it.
    pub(crate) fn add(
        &mut self,
        sheet: Stylesheet,
        layer: Option<Vec<String>>,
        media: Vec<MediaList>,
    ) {
        self.sheets += 1;
        let sheet_number = self.sheets;
        // Anonymous layers are named apart in each sheet.
        let in_layer = |path: &[String]| -> Vec<String> {
            layer
                .iter()
                .flatten()
                .cloned()
                .chain(path.iter().map(|part| {
                    if part.starts_with('\u{0}') {
                        format!("{part}#{sheet_number}")
                    } else {
                        part.clone()
                    }
                }))
                .collect()
        };
        if let Some(layer) = &layer {
            self.name_layer(layer);
        }
        for path in &sheet.layers {
            let path = in_layer(path);
            self.name_layer(&path);
        }
        for rule in sheet.rules {
            let rule_layer = match &rule.layer {
                Some(path) => Some(in_layer(path)),
                None => layer.clone(),
            };
            self.rules.push(CascadeRule {
                origin: Origin::Author,
                selectors: rule.selectors,
                written: rule.written,
                declarations: rule.declarations,
                media: media.iter().cloned().chain(rule.media).collect(),
                layer: rule_layer,
            });
        }
    }

    /// The classes the author selectors name, each with the rules that name
    /// it, as the selector and its declarations.
    pub(crate) fn classes(&self) -> Vec<(String, Vec<(&str, &[Declaration])>)> {
        let mut classes: Vec<(String, Vec<(&str, &[Declaration])>)> = Vec::new();
        for rule in self
            .rules
            .iter()
            .filter(|rule| rule.origin == Origin::Author)
        {
            let mut named = Vec::new();
            for selector in &rule.selectors {
                selector.classes(&mut named);
            }
            for class in named {
                let entry = (rule.written.as_str(), rule.declarations.as_slice());
                match classes.iter_mut().find(|(name, _)| *name == class) {
                    Some((_, rules)) => rules.push(entry),
                    None => classes.push((class, vec![entry])),
                }
            }
        }
        classes.sort_by(|(first, _), (second, _)| first.cmp(second));
        classes
    }

    /// Where each layer sorts: the position of it and its ancestors among
    /// their siblings, and then its own rules after its sublayers'.
    fn layer_keys(&self) -> HashMap<Vec<String>, Vec<usize>> {
        self.layers
            .iter()
            .map(|path| {
                let mut key = (1..=path.len())
                    .map(|depth| {
                        let parent = &path[..depth - 1];
                        self.layers
                            .iter()
                            .filter(|other| other.len() == depth && other[..depth - 1] == *parent)
                            .position(|other| other[..] == path[..depth])
                            .unwrap_or(0)
                    })
                    .collect::<Vec<_>>();
                key.push(usize::MAX);
                (path.clone(), key)
            })
            .collect()
    }

    /// The computed style of each element of `tree`.
    pub(crate) fn compute(&self, tree: &ElementTree, environment: &Environment) -> Styles {
        let layer_keys = self.layer_keys();
        let unlayered = vec![usize::MAX];
        let active = self
            .rules
            .iter()
            .enumerate()
            .filter(|(_, rule)| rule.media.iter().all(|media| media.matches(environment)))
            .map(|(index, rule)| {
                let layer = rule
                    .layer
                    .as_ref()
                    .and_then(|layer| layer_keys.get(layer))
                    .unwrap_or(&unlayered);
                (index, rule, layer)
            })
            .collect::<Vec<_>>();
        let initial = ComputedStyle::initial();
        let mut styles = Styles::default();
        let mut root_font_size = 16.;
        for (index, element) in tree.elements.iter().enumerate() {
            let parent = element
                .parent
                .and_then(|parent| styles.computed.get(parent))
                .unwrap_or(&initial);
            let mut candidates: HashMap<String, Vec<Candidate>> = HashMap::new();
            let mut written: HashMap<String, (Priority, Applied)> = HashMap::new();
            for (rule_index, rule, layer) in &active {
                let Some(specificity) = rule
                    .selectors
                    .iter()
                    .filter(|selector| selector.matches(tree, index))
                    .map(Selector::specificity)
                    .max()
                else {
                    continue;
                };
                for (declaration_index, declaration) in rule.declarations.iter().enumerate() {
                    let priority = Priority::new(
                        rule.origin,
                        declaration.important,
                        false,
                        layer,
                        specificity,
                        (*rule_index, declaration_index),
                    );
                    if rule.origin == Origin::Author
                        && written
                            .get(&declaration.name)
                            .is_none_or(|(existing, _)| *existing < priority)
                    {
                        written.insert(
                            declaration.name.clone(),
                            (
                                priority.clone(),
                                Applied {
                                    name: declaration.name.clone(),
                                    value: declaration.value.clone(),
                                    selector: rule.written.clone(),
                                },
                            ),
                        );
                    }
                    let layer_id = layer.first().copied().unwrap_or(usize::MAX);
                    for (longhand, value) in expand(&declaration.name, &declaration.value) {
                        candidates.entry(longhand).or_default().push(Candidate {
                            priority: priority.clone(),
                            value,
                            origin: rule.origin,
                            layer: layer.to_vec(),
                            layer_id,
                        });
                    }
                }
            }
            if let Some(style) = tree.attribute(index, "style") {
                for (declaration_index, declaration) in
                    parse_declaration_list(style).into_iter().enumerate()
                {
                    let priority = Priority::new(
                        Origin::Author,
                        declaration.important,
                        true,
                        &[],
                        (u32::MAX, 0, 0),
                        (usize::MAX, declaration_index),
                    );
                    for (longhand, value) in expand(&declaration.name, &declaration.value) {
                        candidates.entry(longhand).or_default().push(Candidate {
                            priority: priority.clone(),
                            value,
                            origin: Origin::Author,
                            layer: Vec::new(),
                            layer_id: usize::MAX - 1,
                        });
                    }
                }
            }
            let context = Context {
                parent,
                root_font_size,
                viewport_width: environment.viewport_width,
                viewport_height: environment.viewport_height,
                prefers_dark: environment.dark,
            };
            let mut style = compute_element(parent, &mut candidates, &context);
            if element.parent.is_none() {
                style.finish_root();
                root_font_size = style.font_size;
            }
            let mut applied = written
                .into_values()
                .map(|(_, applied)| applied)
                .collect::<Vec<_>>();
            applied.sort_by(|first, second| first.name.cmp(&second.name));
            styles.computed.push(style);
            styles.applied.push(applied);
        }
        styles
    }
}

/// Where a declaration stands in the cascade: the higher, the more it wins.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Priority {
    /// Origin and importance: browser, author, important author, important
    /// browser.
    band: u8,
    /// Whether it's in a `style` attribute.
    attached: bool,
    layer: Vec<usize>,
    specificity: Specificity,
    order: (usize, usize),
}

impl Priority {
    fn new(
        origin: Origin,
        important: bool,
        attached: bool,
        layer: &[usize],
        specificity: Specificity,
        order: (usize, usize),
    ) -> Priority {
        let band = match (origin, important) {
            (Origin::UserAgent, false) => 0,
            (Origin::Author, false) => 1,
            (Origin::Author, true) => 2,
            (Origin::UserAgent, true) => 3,
        };
        // Important declarations of earlier layers win over later ones'.
        let layer = if important {
            layer.iter().map(|part| usize::MAX - part).collect()
        } else {
            layer.to_vec()
        };
        Priority {
            band,
            attached,
            layer,
            specificity,
            order,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Specified {
    Value(String),
    /// A longhand of a shorthand whose value has `var()` in it, which is
    /// only split once the variables are put in.
    Pending {
        shorthand: &'static str,
        value: String,
    },
}

#[derive(Clone, Debug)]
struct Candidate {
    priority: Priority,
    value: Specified,
    origin: Origin,
    layer: Vec<usize>,
    /// What `revert-layer` rolls back past.
    layer_id: usize,
}

fn css_wide_keyword(value: &str) -> Option<&'static str> {
    let value = value.trim();
    ["inherit", "initial", "unset", "revert", "revert-layer"]
        .into_iter()
        .find(|keyword| value.eq_ignore_ascii_case(keyword))
}

/// The value that wins among `candidates`, past `revert` and
/// `revert-layer`, and declarations `valid` says can't be read.
fn winner(candidates: &mut [Candidate], valid: impl Fn(&Specified) -> bool) -> Option<Specified> {
    candidates.sort_by(|first, second| second.priority.cmp(&first.priority));
    let mut reverted_origin = None;
    let mut reverted_layer: Option<(Origin, Vec<usize>)> = None;
    for candidate in candidates.iter() {
        if reverted_origin == Some(candidate.origin)
            || reverted_layer.as_ref().is_some_and(|(origin, layer)| {
                *origin == candidate.origin && *layer == candidate.layer
            })
        {
            continue;
        }
        if let Specified::Value(value) = &candidate.value {
            match css_wide_keyword(value) {
                Some("revert") => {
                    reverted_origin = Some(candidate.origin);
                    continue;
                }
                Some("revert-layer") => {
                    let layer = if candidate.layer_id == usize::MAX - 1 {
                        vec![usize::MAX - 1]
                    } else {
                        candidate.layer.clone()
                    };
                    reverted_layer = Some((candidate.origin, layer));
                    continue;
                }
                _ => {}
            }
        }
        if valid(&candidate.value) {
            return Some(candidate.value.clone());
        }
    }
    None
}

fn compute_element(
    parent: &ComputedStyle,
    candidates: &mut HashMap<String, Vec<Candidate>>,
    context: &Context,
) -> ComputedStyle {
    let mut style = parent.inherited();

    // Custom properties first, which the others' `var()`s read.
    let mut own = HashMap::new();
    let mut unset = Vec::new();
    for (name, list) in candidates
        .iter_mut()
        .filter(|(name, _)| name.starts_with("--"))
    {
        match winner(list, |_| true) {
            Some(Specified::Value(value)) => match css_wide_keyword(&value) {
                Some("initial") => unset.push(name.clone()),
                Some(_) => {}
                None => {
                    own.insert(name.clone(), value);
                }
            },
            Some(Specified::Pending { .. }) | None => {}
        }
    }
    let mut resolved = HashMap::new();
    for name in own.keys() {
        let mut visiting = Vec::new();
        resolve_custom(name, &own, &parent.custom, &mut resolved, &mut visiting);
    }
    for (name, value) in resolved {
        match value {
            Some(value) => style.custom.insert(name, value),
            None => style.custom.remove(&name),
        };
    }
    for name in unset {
        style.custom.remove(&name);
    }

    for (property, inherited) in PROPERTIES {
        let Some(list) = candidates.get_mut(*property) else {
            continue;
        };
        let custom = &style.custom;
        let valid = |specified: &Specified| match specified {
            Specified::Value(value) => {
                value.contains("var(")
                    || css_wide_keyword(value).is_some()
                    || apply(&mut style.clone(), property, value, context)
            }
            Specified::Pending { .. } => true,
        };
        let Some(specified) = winner(list, valid) else {
            continue;
        };
        let value = match specified {
            Specified::Value(value) if value.contains("var(") => {
                substitute(&value, &mut |name| custom.get(name).cloned())
            }
            Specified::Value(value) => Some(value),
            Specified::Pending { shorthand, value } => {
                substitute(&value, &mut |name| custom.get(name).cloned()).and_then(|value| {
                    expand(shorthand, &value)
                        .into_iter()
                        .find(|(longhand, _)| longhand == property)
                        .and_then(|(_, specified)| match specified {
                            Specified::Value(value) => Some(value),
                            Specified::Pending { .. } => None,
                        })
                })
            }
        };
        // A value its variables make invalid is `unset`.
        let value = value.unwrap_or_else(|| "unset".to_string());
        match css_wide_keyword(&value) {
            Some("inherit") => style.copy_property(parent, property),
            Some("unset") if *inherited => style.copy_property(parent, property),
            Some(_) => style.reset_property(property),
            None => {
                if !apply(&mut style, property, &value, context) {
                    if *inherited {
                        style.copy_property(parent, property);
                    } else {
                        style.reset_property(property);
                    }
                }
            }
        }
    }

    style.finish(parent);
    style
}

/// A custom property's value with its own `var()`s put in, or `None` when
/// one can't be, as in a cycle.
fn resolve_custom(
    name: &str,
    own: &HashMap<String, String>,
    inherited: &HashMap<String, String>,
    resolved: &mut HashMap<String, Option<String>>,
    visiting: &mut Vec<String>,
) -> Option<String> {
    if let Some(done) = resolved.get(name) {
        return done.clone();
    }
    let Some(raw) = own.get(name) else {
        return inherited.get(name).cloned();
    };
    if visiting.iter().any(|visited| visited == name) {
        return None;
    }
    visiting.push(name.to_string());
    let value = substitute(raw, &mut |other| {
        resolve_custom(other, own, inherited, resolved, visiting)
    });
    visiting.pop();
    resolved.insert(name.to_string(), value.clone());
    value
}

/// The index of the `)` that closes the block opened just before `start`.
fn closing_parenthesis(text: &str, start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in text.get(start..)?.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, character) {
            (_, '\\') => escaped = true,
            (Some(open), _) if character == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(character),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(start + index);
                }
            }
            _ => {}
        }
    }
    None
}

/// Where the first `var(` outside strings starts.
fn find_var(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut quote = None;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        match quote {
            Some(open) => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == open {
                    quote = None;
                }
            }
            None => {
                if byte == b'"' || byte == b'\'' {
                    quote = Some(byte);
                } else if bytes.len() >= index + 4
                    && bytes[index..index + 4].eq_ignore_ascii_case(b"var(")
                    && (index == 0
                        || !(bytes[index - 1].is_ascii_alphanumeric()
                            || bytes[index - 1] == b'-'
                            || bytes[index - 1] == b'_'))
                {
                    return Some(index);
                }
            }
        }
        index += 1;
    }
    None
}

/// `value` with each `var()` replaced by what `lookup` gives its custom
/// property, or by its fallback. `None` when neither has a value.
fn substitute(value: &str, lookup: &mut dyn FnMut(&str) -> Option<String>) -> Option<String> {
    let mut output = String::new();
    let mut rest = value;
    while let Some(start) = find_var(rest) {
        output.push_str(&rest[..start]);
        let inside_start = start + 4;
        let close = closing_parenthesis(rest, inside_start)?;
        let inside = &rest[inside_start..close];
        let (name, fallback) = match top_level_comma(inside) {
            Some(comma) => (&inside[..comma], Some(&inside[comma + 1..])),
            None => (inside, None),
        };
        let replacement = match lookup(name.trim()) {
            Some(value) => value,
            None => substitute(fallback?.trim(), lookup)?,
        };
        output.push_str(&replacement);
        rest = &rest[close + 1..];
    }
    output.push_str(rest);
    Some(output)
}

fn top_level_comma(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote = None;
    for (index, character) in text.char_indices() {
        match (quote, character) {
            (Some(open), _) if character == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(character),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') => depth = depth.saturating_sub(1),
            (None, ',') if depth == 0 => return Some(index),
            _ => {}
        }
    }
    None
}

/// `text` split at whitespace outside parentheses and strings, with `/`
/// standing on its own.
fn components(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    let mut quote = None;
    for character in text.chars() {
        match (quote, character) {
            (Some(open), _) if character == open => {
                quote = None;
                current.push(character);
            }
            (Some(_), _) => current.push(character),
            (None, '"' | '\'') => {
                quote = Some(character);
                current.push(character);
            }
            (None, '(') => {
                depth += 1;
                current.push(character);
            }
            (None, ')') => {
                depth = depth.saturating_sub(1);
                current.push(character);
            }
            (None, '/') if depth == 0 => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
                parts.push("/".to_string());
            }
            (None, character) if depth == 0 && character.is_whitespace() => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(character),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

// Properties

/// The longhands the cascade computes, each with whether it's inherited, in
/// the order they're computed: what lengths and colors are relative to
/// comes first.
const PROPERTIES: &[(&str, bool)] = &[
    ("color-scheme", true),
    ("font-size", true),
    ("color", true),
    ("font-family", true),
    ("font-weight", true),
    ("font-style", true),
    ("line-height", true),
    ("text-align", true),
    ("text-transform", true),
    ("white-space", true),
    ("list-style-type", true),
    ("visibility", true),
    ("display", false),
    ("position", false),
    ("float", false),
    ("top", false),
    ("right", false),
    ("bottom", false),
    ("left", false),
    ("width", false),
    ("height", false),
    ("min-width", false),
    ("min-height", false),
    ("max-width", false),
    ("max-height", false),
    ("box-sizing", false),
    ("margin-top", false),
    ("margin-right", false),
    ("margin-bottom", false),
    ("margin-left", false),
    ("padding-top", false),
    ("padding-right", false),
    ("padding-bottom", false),
    ("padding-left", false),
    ("border-top-width", false),
    ("border-right-width", false),
    ("border-bottom-width", false),
    ("border-left-width", false),
    ("border-top-style", false),
    ("border-right-style", false),
    ("border-bottom-style", false),
    ("border-left-style", false),
    ("border-top-color", false),
    ("border-right-color", false),
    ("border-bottom-color", false),
    ("border-left-color", false),
    ("border-top-left-radius", false),
    ("border-top-right-radius", false),
    ("border-bottom-right-radius", false),
    ("border-bottom-left-radius", false),
    ("flex-direction", false),
    ("flex-wrap", false),
    ("flex-grow", false),
    ("flex-shrink", false),
    ("flex-basis", false),
    ("justify-content", false),
    ("align-items", false),
    ("align-self", false),
    ("align-content", false),
    ("row-gap", false),
    ("column-gap", false),
    ("order", false),
    ("grid-template-columns", false),
    ("grid-template-rows", false),
    ("grid-column-start", false),
    ("grid-column-end", false),
    ("background-color", false),
    ("background-image", false),
    ("box-shadow", false),
    ("opacity", false),
    ("overflow-x", false),
    ("overflow-y", false),
    ("text-decoration-line", false),
];

const SIDES: [&str; 4] = ["top", "right", "bottom", "left"];

/// The physical property a logical one is in a left-to-right, horizontal
/// page.
fn physical(name: &str) -> &str {
    match name {
        "margin-inline-start" => "margin-left",
        "margin-inline-end" => "margin-right",
        "margin-block-start" => "margin-top",
        "margin-block-end" => "margin-bottom",
        "padding-inline-start" => "padding-left",
        "padding-inline-end" => "padding-right",
        "padding-block-start" => "padding-top",
        "padding-block-end" => "padding-bottom",
        "inset-inline-start" => "left",
        "inset-inline-end" => "right",
        "inset-block-start" => "top",
        "inset-block-end" => "bottom",
        "border-inline-start" => "border-left",
        "border-inline-end" => "border-right",
        "border-block-start" => "border-top",
        "border-block-end" => "border-bottom",
        "border-inline-start-width" => "border-left-width",
        "border-inline-end-width" => "border-right-width",
        "border-block-start-width" => "border-top-width",
        "border-block-end-width" => "border-bottom-width",
        "border-inline-start-style" => "border-left-style",
        "border-inline-end-style" => "border-right-style",
        "border-block-start-style" => "border-top-style",
        "border-block-end-style" => "border-bottom-style",
        "border-inline-start-color" => "border-left-color",
        "border-inline-end-color" => "border-right-color",
        "border-block-start-color" => "border-top-color",
        "border-block-end-color" => "border-bottom-color",
        "border-start-start-radius" => "border-top-left-radius",
        "border-start-end-radius" => "border-top-right-radius",
        "border-end-start-radius" => "border-bottom-left-radius",
        "border-end-end-radius" => "border-bottom-right-radius",
        "inline-size" => "width",
        "block-size" => "height",
        "min-inline-size" => "min-width",
        "min-block-size" => "min-height",
        "max-inline-size" => "max-width",
        "max-block-size" => "max-height",
        "overflow-inline" => "overflow-x",
        "overflow-block" => "overflow-y",
        "grid-gap" => "gap",
        "grid-row-gap" => "row-gap",
        "grid-column-gap" => "column-gap",
        "word-wrap" => "overflow-wrap",
        _ => name,
    }
}

/// The longhands of each shorthand.
fn longhands(shorthand: &str) -> Option<&'static [&'static str]> {
    Some(match shorthand {
        "margin" => &["margin-top", "margin-right", "margin-bottom", "margin-left"],
        "padding" => &[
            "padding-top",
            "padding-right",
            "padding-bottom",
            "padding-left",
        ],
        "inset" => &["top", "right", "bottom", "left"],
        "margin-inline" => &["margin-left", "margin-right"],
        "margin-block" => &["margin-top", "margin-bottom"],
        "padding-inline" => &["padding-left", "padding-right"],
        "padding-block" => &["padding-top", "padding-bottom"],
        "inset-inline" => &["left", "right"],
        "inset-block" => &["top", "bottom"],
        "border-width" => &[
            "border-top-width",
            "border-right-width",
            "border-bottom-width",
            "border-left-width",
        ],
        "border-style" => &[
            "border-top-style",
            "border-right-style",
            "border-bottom-style",
            "border-left-style",
        ],
        "border-color" => &[
            "border-top-color",
            "border-right-color",
            "border-bottom-color",
            "border-left-color",
        ],
        "border-radius" => &[
            "border-top-left-radius",
            "border-top-right-radius",
            "border-bottom-right-radius",
            "border-bottom-left-radius",
        ],
        "border" => &[
            "border-top-width",
            "border-right-width",
            "border-bottom-width",
            "border-left-width",
            "border-top-style",
            "border-right-style",
            "border-bottom-style",
            "border-left-style",
            "border-top-color",
            "border-right-color",
            "border-bottom-color",
            "border-left-color",
        ],
        "border-top" => &["border-top-width", "border-top-style", "border-top-color"],
        "border-right" => &[
            "border-right-width",
            "border-right-style",
            "border-right-color",
        ],
        "border-bottom" => &[
            "border-bottom-width",
            "border-bottom-style",
            "border-bottom-color",
        ],
        "border-left" => &[
            "border-left-width",
            "border-left-style",
            "border-left-color",
        ],
        "border-inline" => &[
            "border-left-width",
            "border-left-style",
            "border-left-color",
            "border-right-width",
            "border-right-style",
            "border-right-color",
        ],
        "border-block" => &[
            "border-top-width",
            "border-top-style",
            "border-top-color",
            "border-bottom-width",
            "border-bottom-style",
            "border-bottom-color",
        ],
        "flex" => &["flex-grow", "flex-shrink", "flex-basis"],
        "flex-flow" => &["flex-direction", "flex-wrap"],
        "gap" => &["row-gap", "column-gap"],
        "place-content" => &["align-content", "justify-content"],
        "place-items" => &["align-items"],
        "place-self" => &["align-self"],
        "grid-column" => &["grid-column-start", "grid-column-end"],
        "grid-area" => &["grid-column-start", "grid-column-end"],
        "grid-template" => &["grid-template-rows", "grid-template-columns"],
        "background" => &["background-color", "background-image"],
        "font" => &[
            "font-style",
            "font-weight",
            "font-size",
            "line-height",
            "font-family",
        ],
        "list-style" => &["list-style-type"],
        "text-decoration" => &["text-decoration-line"],
        "overflow" => &["overflow-x", "overflow-y"],
        _ => return None,
    })
}

/// The longhands a declaration sets, with their values. A declaration of
/// a property the canvas doesn't draw sets none.
fn expand(name: &str, value: &str) -> Vec<(String, Specified)> {
    if name.starts_with("--") {
        return vec![(name.to_string(), Specified::Value(value.to_string()))];
    }
    let name = physical(name);
    let Some(longhands) = longhands(name) else {
        return if PROPERTIES.iter().any(|(property, _)| *property == name) {
            vec![(name.to_string(), Specified::Value(value.trim().to_string()))]
        } else {
            Vec::new()
        };
    };
    if let Some(keyword) = css_wide_keyword(value) {
        return longhands
            .iter()
            .map(|longhand| (longhand.to_string(), Specified::Value(keyword.to_string())))
            .collect();
    }
    if find_var(value).is_some() {
        let Some(shorthand) = [
            "margin",
            "padding",
            "inset",
            "margin-inline",
            "margin-block",
            "padding-inline",
            "padding-block",
            "inset-inline",
            "inset-block",
            "border-width",
            "border-style",
            "border-color",
            "border-radius",
            "border",
            "border-top",
            "border-right",
            "border-bottom",
            "border-left",
            "border-inline",
            "border-block",
            "flex",
            "flex-flow",
            "gap",
            "place-content",
            "place-items",
            "place-self",
            "grid-column",
            "grid-area",
            "grid-template",
            "background",
            "font",
            "list-style",
            "text-decoration",
            "overflow",
        ]
        .into_iter()
        .find(|shorthand| *shorthand == name) else {
            return Vec::new();
        };
        return longhands
            .iter()
            .map(|longhand| {
                (
                    longhand.to_string(),
                    Specified::Pending {
                        shorthand,
                        value: value.to_string(),
                    },
                )
            })
            .collect();
    }
    expand_shorthand(name, value)
        .unwrap_or_default()
        .into_iter()
        .map(|(longhand, value)| (longhand.to_string(), Specified::Value(value)))
        .collect()
}

/// Four sides from one to four values, as `margin` takes them.
fn box_values(parts: &[String]) -> Option<[String; 4]> {
    let get = |index: usize| parts.get(index).cloned();
    Some(match parts.len() {
        1 => [get(0)?, get(0)?, get(0)?, get(0)?],
        2 => [get(0)?, get(1)?, get(0)?, get(1)?],
        3 => [get(0)?, get(1)?, get(2)?, get(1)?],
        4 => [get(0)?, get(1)?, get(2)?, get(3)?],
        _ => return None,
    })
}

const BORDER_STYLES: &[&str] = &[
    "none", "hidden", "dotted", "dashed", "solid", "double", "groove", "ridge", "inset", "outset",
];

/// The width, style and color of a `border` value.
fn border_parts(value: &str) -> Option<[String; 3]> {
    let lengths = Lengths {
        font_size: 16.,
        root_font_size: 16.,
        viewport_width: 0.,
        viewport_height: 0.,
    };
    let mut width = None;
    let mut style = None;
    let mut color = None;
    for part in components(value) {
        let lower = part.to_ascii_lowercase();
        if style.is_none() && BORDER_STYLES.contains(&lower.as_str()) {
            style = Some(lower);
        } else if width.is_none()
            && (matches!(lower.as_str(), "thin" | "medium" | "thick")
                || parse_all(&part, |input| parse_length(input, &lengths)).is_some())
        {
            width = Some(part);
        } else if color.is_none() {
            color = Some(part);
        } else {
            return None;
        }
    }
    Some([
        width.unwrap_or_else(|| "medium".to_string()),
        style.unwrap_or_else(|| "none".to_string()),
        color.unwrap_or_else(|| "currentcolor".to_string()),
    ])
}

fn is_number(text: &str) -> bool {
    let lengths = Lengths {
        font_size: 16.,
        root_font_size: 16.,
        viewport_width: 0.,
        viewport_height: 0.,
    };
    parse_all(text, |input| {
        parse_number(input, &lengths, Percentages::OfOne)
    })
    .is_some()
}

fn expand_shorthand(name: &str, value: &str) -> Option<Vec<(&'static str, String)>> {
    let longhands = longhands(name)?;
    let parts = components(value);
    let zip = |values: Vec<String>| -> Option<Vec<(&'static str, String)>> {
        (values.len() == longhands.len()).then(|| longhands.iter().copied().zip(values).collect())
    };
    match name {
        "margin" | "padding" | "inset" | "border-width" | "border-style" | "border-color" => {
            zip(box_values(&parts)?.to_vec())
        }
        "border-radius" => {
            // Elliptical corners keep only their horizontal radius.
            let horizontal = parts
                .iter()
                .take_while(|part| *part != "/")
                .cloned()
                .collect::<Vec<_>>();
            zip(box_values(&horizontal)?.to_vec())
        }
        "margin-inline" | "margin-block" | "padding-inline" | "padding-block" | "inset-inline"
        | "inset-block" | "gap" | "overflow" | "place-content" | "place-items" | "place-self" => {
            let first = parts.first()?.clone();
            let second = match parts.len() {
                1 => first.clone(),
                2 => parts.get(1)?.clone(),
                _ => return None,
            };
            if longhands.len() == 1 {
                zip(vec![first])
            } else {
                zip(vec![first, second])
            }
        }
        "border" => {
            let [width, style, color] = border_parts(value)?;
            let mut values = vec![width; 4];
            values.extend(vec![style; 4]);
            values.extend(vec![color; 4]);
            zip(values)
        }
        "border-top" | "border-right" | "border-bottom" | "border-left" => {
            zip(border_parts(value)?.to_vec())
        }
        "border-inline" | "border-block" => {
            let parts = border_parts(value)?;
            let mut values = parts.to_vec();
            values.extend(parts);
            zip(values)
        }
        "flex" => {
            let lower = value.trim().to_ascii_lowercase();
            let values = match lower.as_str() {
                "none" => ["0", "0", "auto"].map(String::from).to_vec(),
                "auto" => ["1", "1", "auto"].map(String::from).to_vec(),
                _ => {
                    let numbers = parts
                        .iter()
                        .filter(|part| is_number(part))
                        .collect::<Vec<_>>();
                    let basis = parts
                        .iter()
                        .filter(|part| !is_number(part))
                        .collect::<Vec<_>>();
                    if numbers.len() > 2 || basis.len() > 1 || parts.is_empty() {
                        return None;
                    }
                    vec![
                        numbers
                            .first()
                            .map_or("1".to_string(), |grow| grow.to_string()),
                        numbers
                            .get(1)
                            .map_or("1".to_string(), |shrink| shrink.to_string()),
                        basis
                            .first()
                            .map_or("0%".to_string(), |basis| basis.to_string()),
                    ]
                }
            };
            zip(values)
        }
        "flex-flow" => {
            let mut direction = "row".to_string();
            let mut wrap = "nowrap".to_string();
            for part in &parts {
                let lower = part.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "row" | "row-reverse" | "column" | "column-reverse"
                ) {
                    direction = lower;
                } else if matches!(lower.as_str(), "nowrap" | "wrap" | "wrap-reverse") {
                    wrap = lower;
                } else {
                    return None;
                }
            }
            zip(vec![direction, wrap])
        }
        "grid-column" | "grid-area" => {
            let mut sides = parts.split(|part| part == "/");
            let start = sides.next()?.join(" ");
            let start = if start.is_empty() { return None } else { start };
            // `grid-area` writes the row first, then the column.
            let (start, end) = if name == "grid-area" {
                let column_start = sides.next().map(|side| side.join(" "));
                sides.next();
                let column_end = sides.next().map(|side| side.join(" "));
                (
                    column_start.unwrap_or_else(|| "auto".to_string()),
                    column_end.unwrap_or_else(|| "auto".to_string()),
                )
            } else {
                let end = sides
                    .next()
                    .map(|side| side.join(" "))
                    .unwrap_or_else(|| "auto".to_string());
                (start, end)
            };
            zip(vec![start, end])
        }
        "grid-template" => {
            if value.trim().eq_ignore_ascii_case("none") {
                return zip(vec!["none".to_string(), "none".to_string()]);
            }
            let slash = parts.iter().position(|part| part == "/")?;
            zip(vec![
                parts.get(..slash)?.join(" "),
                parts.get(slash + 1..)?.join(" "),
            ])
        }
        "background" => {
            // The color is in the last layer.
            let last_layer = value.rsplit(',').next().unwrap_or(value);
            let color = components(last_layer)
                .into_iter()
                .find(|part| parse_all(part, |input| parse_color(input, false)).is_some())
                .unwrap_or_else(|| "transparent".to_string());
            let lower = value.to_ascii_lowercase();
            let image = if lower.contains("gradient(") || lower.contains("url(") {
                value.trim().to_string()
            } else {
                "none".to_string()
            };
            zip(vec![color, image])
        }
        "font" => expand_font(&parts).and_then(zip),
        "list-style" => {
            let kind = parts
                .iter()
                .map(|part| part.to_ascii_lowercase())
                .find(|part| {
                    !matches!(part.as_str(), "inside" | "outside") && !part.starts_with("url(")
                })
                .unwrap_or_else(|| "disc".to_string());
            zip(vec![kind])
        }
        "text-decoration" => {
            let lines = parts
                .iter()
                .map(|part| part.to_ascii_lowercase())
                .filter(|part| {
                    matches!(
                        part.as_str(),
                        "none" | "underline" | "overline" | "line-through" | "blink"
                    )
                })
                .collect::<Vec<_>>();
            zip(vec![if lines.is_empty() {
                "none".to_string()
            } else {
                lines.join(" ")
            }])
        }
        _ => None,
    }
}

/// `font: [style] [weight] size[/line-height] family`.
fn expand_font(parts: &[String]) -> Option<Vec<String>> {
    let mut style = "normal".to_string();
    let mut weight = "normal".to_string();
    let mut index = 0;
    while let Some(part) = parts.get(index) {
        let lower = part.to_ascii_lowercase();
        match lower.as_str() {
            "normal" | "small-caps" | "ultra-condensed" | "extra-condensed" | "condensed"
            | "semi-condensed" | "semi-expanded" | "expanded" | "extra-expanded"
            | "ultra-expanded" => {}
            "italic" | "oblique" => style = lower,
            "bold" | "bolder" | "lighter" => weight = lower,
            _ if is_number(part) => weight = part.clone(),
            _ => break,
        }
        index += 1;
    }
    let size = parts.get(index)?.clone();
    index += 1;
    let mut line_height = "normal".to_string();
    if parts.get(index).is_some_and(|part| part == "/") {
        line_height = parts.get(index + 1)?.clone();
        index += 2;
    }
    let family = parts.get(index..)?.join(" ");
    if family.is_empty() {
        return None;
    }
    Some(vec![style, weight, size, line_height, family])
}

// Computed values

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Display {
    None,
    Contents,
    Block,
    Inline,
    InlineBlock,
    ListItem,
    Flex,
    InlineFlex,
    Grid,
    InlineGrid,
    Table,
    TableRowGroup,
    TableRow,
    TableCell,
    TableCaption,
    TableColumn,
}

impl Display {
    pub(crate) fn is_inline_level(self) -> bool {
        matches!(
            self,
            Display::Inline | Display::InlineBlock | Display::InlineFlex | Display::InlineGrid
        )
    }

    /// What an element that must be block-level, as a flex item is, shows
    /// as.
    fn blockified(self) -> Display {
        match self {
            Display::Inline | Display::InlineBlock => Display::Block,
            Display::InlineFlex => Display::Flex,
            Display::InlineGrid => Display::Grid,
            other => other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Position {
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Float {
    None,
    Left,
    Right,
}

/// A size that may be `auto`, or depend on the content as `min-content`
/// does.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Dimension {
    Auto,
    Length(Length),
    Content,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Sides<T> {
    pub(crate) top: T,
    pub(crate) right: T,
    pub(crate) bottom: T,
    pub(crate) left: T,
}

impl<T: Clone> Sides<T> {
    fn all(value: T) -> Self {
        Sides {
            top: value.clone(),
            right: value.clone(),
            bottom: value.clone(),
            left: value,
        }
    }

    fn side_mut(&mut self, side: &str) -> Option<&mut T> {
        match side {
            "top" => Some(&mut self.top),
            "right" => Some(&mut self.right),
            "bottom" => Some(&mut self.bottom),
            "left" => Some(&mut self.left),
            _ => None,
        }
    }

    fn side(&self, side: &str) -> Option<&T> {
        match side {
            "top" => Some(&self.top),
            "right" => Some(&self.right),
            "bottom" => Some(&self.bottom),
            "left" => Some(&self.left),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BorderStyle {
    None,
    Hidden,
    Dotted,
    Dashed,
    Solid,
    Double,
    Groove,
    Ridge,
    Inset,
    Outset,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Border {
    /// The width in pixels, as it's computed: zero with no style.
    pub(crate) width: f32,
    pub(crate) style: BorderStyle,
    pub(crate) color: Rgba,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlexDirection {
    Row,
    RowReverse,
    Column,
    ColumnReverse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlexWrap {
    NoWrap,
    Wrap,
    WrapReverse,
}

/// The values of `justify-content`, `align-items`, `align-self` and
/// `align-content`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Alignment {
    Auto,
    Normal,
    Stretch,
    Start,
    End,
    Center,
    Baseline,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
}

/// A track of `grid-template-columns`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Track {
    /// `<n>fr`
    Flex(f32),
    /// `minmax(<length>, <n>fr)`
    FlexAtLeast(Length, f32),
    Fixed(Length),
    Auto,
    /// `repeat(auto-fill, …)` and `repeat(auto-fit, …)`, with the least
    /// size of a track.
    AutoRepeat(Length),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GridLine {
    Auto,
    /// A line, counted from one, or from the end when negative.
    Line(i32),
    Span(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Shadow {
    pub(crate) offset_x: f32,
    pub(crate) offset_y: f32,
    pub(crate) blur: f32,
    pub(crate) spread: f32,
    pub(crate) color: Rgba,
    pub(crate) inset: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Overflow {
    Visible,
    Hidden,
    Clip,
    Scroll,
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum LineHeight {
    Normal,
    Number(f32),
    Pixels(f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextAlign {
    Left,
    Right,
    Center,
    Justify,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Decorations {
    pub(crate) underline: bool,
    pub(crate) overline: bool,
    pub(crate) line_through: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextTransform {
    None,
    Capitalize,
    Uppercase,
    Lowercase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WhiteSpace {
    Normal,
    NoWrap,
    Pre,
    PreWrap,
    PreLine,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ColorScheme {
    pub(crate) light: bool,
    pub(crate) dark: bool,
}

/// The computed values of an element's properties.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ComputedStyle {
    pub(crate) display: Display,
    pub(crate) position: Position,
    pub(crate) float: Float,
    pub(crate) inset: Sides<Dimension>,
    pub(crate) width: Dimension,
    pub(crate) height: Dimension,
    pub(crate) min_width: Dimension,
    pub(crate) min_height: Dimension,
    /// `None` for `none`.
    pub(crate) max_width: Option<Length>,
    pub(crate) max_height: Option<Length>,
    pub(crate) border_box: bool,
    pub(crate) margin: Sides<Dimension>,
    pub(crate) padding: Sides<Length>,
    pub(crate) border: Sides<Border>,
    /// Top left, top right, bottom right and bottom left.
    pub(crate) radius: [Length; 4],
    pub(crate) flex_direction: FlexDirection,
    pub(crate) flex_wrap: FlexWrap,
    pub(crate) flex_grow: f32,
    pub(crate) flex_shrink: f32,
    pub(crate) flex_basis: Dimension,
    pub(crate) justify_content: Alignment,
    pub(crate) align_items: Alignment,
    pub(crate) align_self: Alignment,
    pub(crate) align_content: Alignment,
    /// `None` for `normal`.
    pub(crate) row_gap: Option<Length>,
    pub(crate) column_gap: Option<Length>,
    pub(crate) order: i32,
    pub(crate) grid_template_columns: Vec<Track>,
    pub(crate) grid_template_rows: Vec<Track>,
    pub(crate) grid_column_start: GridLine,
    pub(crate) grid_column_end: GridLine,
    pub(crate) background_color: Rgba,
    pub(crate) background_image: Option<String>,
    pub(crate) box_shadow: Vec<Shadow>,
    pub(crate) opacity: f32,
    pub(crate) visible: bool,
    pub(crate) overflow_x: Overflow,
    pub(crate) overflow_y: Overflow,
    pub(crate) color: Rgba,
    /// The families of `font-family`, generic ones in lowercase.
    pub(crate) font_family: Vec<String>,
    pub(crate) font_size: f32,
    pub(crate) font_weight: f32,
    pub(crate) italic: bool,
    pub(crate) line_height: LineHeight,
    pub(crate) text_align: TextAlign,
    pub(crate) text_transform: TextTransform,
    pub(crate) white_space: WhiteSpace,
    pub(crate) list_style_type: String,
    /// The element's own `text-decoration-line`.
    pub(crate) decoration: Decorations,
    /// The lines its text is drawn with: its own and its ancestors'.
    pub(crate) decorations: Decorations,
    pub(crate) color_scheme: ColorScheme,
    color_scheme_set: bool,
    /// Whether system colors take their dark values.
    pub(crate) dark: bool,
    pub(crate) custom: HashMap<String, String>,
}

/// What computing a value needs: the parent's style and the page's sizes.
struct Context<'a> {
    parent: &'a ComputedStyle,
    root_font_size: f32,
    viewport_width: f32,
    viewport_height: f32,
    /// Whether the user prefers a dark color scheme.
    prefers_dark: bool,
}

impl ComputedStyle {
    pub(crate) fn initial() -> ComputedStyle {
        let no_border = Border {
            width: 0.,
            style: BorderStyle::None,
            color: BLACK,
        };
        ComputedStyle {
            display: Display::Inline,
            position: Position::Static,
            float: Float::None,
            inset: Sides::all(Dimension::Auto),
            width: Dimension::Auto,
            height: Dimension::Auto,
            min_width: Dimension::Auto,
            min_height: Dimension::Auto,
            max_width: None,
            max_height: None,
            border_box: false,
            margin: Sides::all(Dimension::Length(Length::ZERO)),
            padding: Sides::all(Length::ZERO),
            border: Sides::all(no_border),
            radius: [Length::ZERO, Length::ZERO, Length::ZERO, Length::ZERO],
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::NoWrap,
            flex_grow: 0.,
            flex_shrink: 1.,
            flex_basis: Dimension::Auto,
            justify_content: Alignment::Normal,
            align_items: Alignment::Normal,
            align_self: Alignment::Auto,
            align_content: Alignment::Normal,
            row_gap: None,
            column_gap: None,
            order: 0,
            grid_template_columns: Vec::new(),
            grid_template_rows: Vec::new(),
            grid_column_start: GridLine::Auto,
            grid_column_end: GridLine::Auto,
            background_color: TRANSPARENT,
            background_image: None,
            box_shadow: Vec::new(),
            opacity: 1.,
            visible: true,
            overflow_x: Overflow::Visible,
            overflow_y: Overflow::Visible,
            color: BLACK,
            font_family: vec!["serif".to_string()],
            font_size: 16.,
            font_weight: 400.,
            italic: false,
            line_height: LineHeight::Normal,
            text_align: TextAlign::Left,
            text_transform: TextTransform::None,
            white_space: WhiteSpace::Normal,
            list_style_type: "disc".to_string(),
            decoration: Decorations::default(),
            decorations: Decorations::default(),
            color_scheme: ColorScheme::default(),
            color_scheme_set: false,
            dark: false,
            custom: HashMap::new(),
        }
    }

    /// The style a child starts from: this one's inherited properties, and
    /// the initial values of the others.
    fn inherited(&self) -> ComputedStyle {
        let mut style = ComputedStyle::initial();
        for (property, inherited) in PROPERTIES {
            if *inherited {
                style.copy_property(self, property);
            }
        }
        style.custom = self.custom.clone();
        style.decorations = self.decorations;
        style
    }

    /// The line height in pixels.
    pub(crate) fn line_height_pixels(&self) -> f32 {
        match self.line_height {
            LineHeight::Normal => self.font_size * 1.2,
            LineHeight::Number(number) => self.font_size * number,
            LineHeight::Pixels(pixels) => pixels,
        }
    }

    fn reset_property(&mut self, property: &str) {
        let initial = ComputedStyle::initial();
        self.copy_property(&initial, property);
        if property == "color" {
            self.color = system_color("canvastext", self.dark);
        }
        if property.ends_with("-color") && property.starts_with("border-") {
            // The initial border color is `currentcolor`.
            if let Some(border) = property
                .strip_prefix("border-")
                .and_then(|rest| rest.strip_suffix("-color"))
                .and_then(|side| self.border.side_mut(side))
            {
                border.color = self.color;
            }
        }
    }

    fn copy_property(&mut self, from: &ComputedStyle, property: &str) {
        match property {
            "color-scheme" => {
                self.color_scheme = from.color_scheme;
                self.color_scheme_set = from.color_scheme_set;
                self.dark = from.dark;
            }
            "font-size" => self.font_size = from.font_size,
            "color" => self.color = from.color,
            "font-family" => self.font_family = from.font_family.clone(),
            "font-weight" => self.font_weight = from.font_weight,
            "font-style" => self.italic = from.italic,
            "line-height" => self.line_height = from.line_height,
            "text-align" => self.text_align = from.text_align,
            "text-transform" => self.text_transform = from.text_transform,
            "white-space" => self.white_space = from.white_space,
            "list-style-type" => self.list_style_type = from.list_style_type.clone(),
            "visibility" => self.visible = from.visible,
            "display" => self.display = from.display,
            "position" => self.position = from.position,
            "float" => self.float = from.float,
            "top" | "right" | "bottom" | "left" => {
                if let (Some(to), Some(value)) =
                    (self.inset.side_mut(property), from.inset.side(property))
                {
                    *to = value.clone();
                }
            }
            "width" => self.width = from.width.clone(),
            "height" => self.height = from.height.clone(),
            "min-width" => self.min_width = from.min_width.clone(),
            "min-height" => self.min_height = from.min_height.clone(),
            "max-width" => self.max_width = from.max_width.clone(),
            "max-height" => self.max_height = from.max_height.clone(),
            "box-sizing" => self.border_box = from.border_box,
            "flex-direction" => self.flex_direction = from.flex_direction,
            "flex-wrap" => self.flex_wrap = from.flex_wrap,
            "flex-grow" => self.flex_grow = from.flex_grow,
            "flex-shrink" => self.flex_shrink = from.flex_shrink,
            "flex-basis" => self.flex_basis = from.flex_basis.clone(),
            "justify-content" => self.justify_content = from.justify_content,
            "align-items" => self.align_items = from.align_items,
            "align-self" => self.align_self = from.align_self,
            "align-content" => self.align_content = from.align_content,
            "row-gap" => self.row_gap = from.row_gap.clone(),
            "column-gap" => self.column_gap = from.column_gap.clone(),
            "order" => self.order = from.order,
            "grid-template-columns" => {
                self.grid_template_columns = from.grid_template_columns.clone()
            }
            "grid-template-rows" => self.grid_template_rows = from.grid_template_rows.clone(),
            "grid-column-start" => self.grid_column_start = from.grid_column_start,
            "grid-column-end" => self.grid_column_end = from.grid_column_end,
            "background-color" => self.background_color = from.background_color,
            "background-image" => self.background_image = from.background_image.clone(),
            "box-shadow" => self.box_shadow = from.box_shadow.clone(),
            "opacity" => self.opacity = from.opacity,
            "overflow-x" => self.overflow_x = from.overflow_x,
            "overflow-y" => self.overflow_y = from.overflow_y,
            "text-decoration-line" => self.decoration = from.decoration,
            _ => {
                let Some((kind, side)) = property
                    .strip_prefix("margin-")
                    .map(|side| ("margin", side))
                    .or_else(|| {
                        property
                            .strip_prefix("padding-")
                            .map(|side| ("padding", side))
                    })
                    .or_else(|| {
                        property
                            .strip_prefix("border-")
                            .map(|rest| ("border", rest))
                    })
                else {
                    return;
                };
                match kind {
                    "margin" => {
                        if let (Some(to), Some(value)) =
                            (self.margin.side_mut(side), from.margin.side(side))
                        {
                            *to = value.clone();
                        }
                    }
                    "padding" => {
                        if let (Some(to), Some(value)) =
                            (self.padding.side_mut(side), from.padding.side(side))
                        {
                            *to = value.clone();
                        }
                    }
                    _ => {
                        if let Some(corner) = radius_corner(property) {
                            if let (Some(to), Some(value)) =
                                (self.radius.get_mut(corner), from.radius.get(corner))
                            {
                                *to = value.clone();
                            }
                            return;
                        }
                        let Some((side, part)) = side.split_once('-') else {
                            return;
                        };
                        if let (Some(to), Some(value)) =
                            (self.border.side_mut(side), from.border.side(side))
                        {
                            match part {
                                "width" => to.width = value.width,
                                "style" => to.style = value.style,
                                "color" => to.color = value.color,
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }

    /// What follows from the values together: borders without a style
    /// have no width, flex and grid items are block-level, and text takes
    /// its ancestors' decorations.
    fn finish(&mut self, parent: &ComputedStyle) {
        for side in SIDES {
            if let Some(border) = self.border.side_mut(side)
                && matches!(border.style, BorderStyle::None | BorderStyle::Hidden)
            {
                border.width = 0.;
            }
        }
        if matches!(
            parent.display,
            Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
        ) || self.float != Float::None
            || matches!(self.position, Position::Absolute | Position::Fixed)
        {
            self.display = self.display.blockified();
        }
        self.decorations = Decorations {
            underline: parent.decorations.underline || self.decoration.underline,
            overline: parent.decorations.overline || self.decoration.overline,
            line_through: parent.decorations.line_through || self.decoration.line_through,
        };
    }

    /// Makes the root element's style what a root's is: block-level.
    pub(crate) fn finish_root(&mut self) {
        self.display = self.display.blockified();
    }
}

fn radius_corner(property: &str) -> Option<usize> {
    match property {
        "border-top-left-radius" => Some(0),
        "border-top-right-radius" => Some(1),
        "border-bottom-right-radius" => Some(2),
        "border-bottom-left-radius" => Some(3),
        _ => None,
    }
}

pub(crate) fn system_color(name: &str, dark: bool) -> Rgba {
    parse_all(name, |input| parse_color(input, dark))
        .map(|color| color.resolve(BLACK))
        .unwrap_or(BLACK)
}

fn lengths_of(style: &ComputedStyle, context: &Context) -> Lengths {
    Lengths {
        font_size: style.font_size,
        root_font_size: context.root_font_size,
        viewport_width: context.viewport_width,
        viewport_height: context.viewport_height,
    }
}

fn length_value(value: &str, lengths: &Lengths) -> Option<Length> {
    parse_all(value, |input| parse_length(input, lengths))
}

fn dimension(value: &str, lengths: &Lengths) -> Option<Dimension> {
    let lower = value.trim().to_ascii_lowercase();
    match lower.as_str() {
        "auto" => Some(Dimension::Auto),
        "min-content"
        | "max-content"
        | "fit-content"
        | "stretch"
        | "-webkit-fill-available"
        | "-moz-available"
        | "-webkit-min-content"
        | "-webkit-max-content" => Some(Dimension::Content),
        _ if lower.starts_with("fit-content(") => Some(Dimension::Content),
        _ => length_value(value, lengths).map(Dimension::Length),
    }
}

fn color_value(value: &str, style: &ComputedStyle) -> Option<Rgba> {
    parse_all(value, |input| parse_color(input, style.dark)).map(|color| color.resolve(style.color))
}

fn alignment(value: &str) -> Option<Alignment> {
    let lower = value.trim().to_ascii_lowercase();
    let words = lower
        .split_ascii_whitespace()
        .filter(|word| !matches!(*word, "safe" | "unsafe" | "first" | "last"))
        .collect::<Vec<_>>();
    let [word] = words.as_slice() else {
        return None;
    };
    Some(match *word {
        "auto" => Alignment::Auto,
        "normal" => Alignment::Normal,
        "stretch" => Alignment::Stretch,
        "start" | "flex-start" | "self-start" | "left" => Alignment::Start,
        "end" | "flex-end" | "self-end" | "right" => Alignment::End,
        "center" => Alignment::Center,
        "baseline" => Alignment::Baseline,
        "space-between" => Alignment::SpaceBetween,
        "space-around" => Alignment::SpaceAround,
        "space-evenly" => Alignment::SpaceEvenly,
        _ => return None,
    })
}

fn display(value: &str) -> Option<Display> {
    let lower = value.trim().to_ascii_lowercase();
    let words = lower.split_ascii_whitespace().collect::<Vec<_>>();
    let inline = words.contains(&"inline");
    let list_item = words.contains(&"list-item");
    let inner = words
        .iter()
        .copied()
        .find(|word| !matches!(*word, "inline" | "block" | "list-item" | "run-in"));
    Some(match (words.as_slice(), inner) {
        (["none"], _) => Display::None,
        (["contents"], _) => Display::Contents,
        (["inline-block"], _) => Display::InlineBlock,
        (["inline-flex"], _) => Display::InlineFlex,
        (["inline-grid"], _) => Display::InlineGrid,
        (["inline-table"], _) => Display::Table,
        (["table-row-group" | "table-header-group" | "table-footer-group"], _) => {
            Display::TableRowGroup
        }
        (["table-row"], _) => Display::TableRow,
        (["table-cell"], _) => Display::TableCell,
        (["table-caption"], _) => Display::TableCaption,
        (["table-column" | "table-column-group"], _) => Display::TableColumn,
        _ if list_item => Display::ListItem,
        (_, None | Some("flow")) if inline => Display::Inline,
        (_, Some("flow-root")) if inline => Display::InlineBlock,
        (_, None | Some("flow" | "flow-root")) => Display::Block,
        (_, Some("flex")) if inline => Display::InlineFlex,
        (_, Some("flex")) => Display::Flex,
        (_, Some("grid")) if inline => Display::InlineGrid,
        (_, Some("grid")) => Display::Grid,
        (_, Some("table")) => Display::Table,
        _ => return None,
    })
}

fn parse_tracks(input: &mut Parser, lengths: &Lengths) -> ParseResult<Vec<Track>> {
    let mut tracks = Vec::new();
    while !input.is_exhausted() {
        // Line names.
        if input
            .try_parse(|input| input.expect_square_bracket_block().map(|_| ()))
            .is_ok()
        {
            input.parse_nested_block(|input| {
                while input.next().is_ok() {}
                Ok::<_, cssparser::ParseError<()>>(())
            })?;
            continue;
        }
        if input
            .try_parse(|input| input.expect_function_matching("repeat"))
            .is_ok()
        {
            input.parse_nested_block(|input| {
                let count = input.try_parse(|input| input.expect_integer()).ok();
                if count.is_none() {
                    let word = input.expect_ident_cloned()?;
                    if !word.eq_ignore_ascii_case("auto-fill")
                        && !word.eq_ignore_ascii_case("auto-fit")
                    {
                        return Err(input.new_error_for_next_token());
                    }
                }
                input.expect_comma()?;
                let repeated = parse_tracks(input, lengths)?;
                match count {
                    Some(count) => {
                        for _ in 0..count.clamp(0, 100) {
                            tracks.extend(repeated.iter().cloned());
                        }
                    }
                    None => {
                        let least = match repeated.first() {
                            Some(Track::Fixed(length) | Track::FlexAtLeast(length, _)) => {
                                length.clone()
                            }
                            _ => Length::px(0.),
                        };
                        tracks.push(Track::AutoRepeat(least));
                    }
                }
                Ok(())
            })?;
            continue;
        }
        if input
            .try_parse(|input| input.expect_function_matching("minmax"))
            .is_ok()
        {
            let track = input.parse_nested_block(|input| {
                let least = parse_track(input, lengths)?;
                input.expect_comma()?;
                let most = parse_track(input, lengths)?;
                Ok(match (least, most) {
                    (Track::Fixed(least), Track::Flex(fraction)) => {
                        Track::FlexAtLeast(least, fraction)
                    }
                    (_, Track::Flex(fraction)) => Track::Flex(fraction),
                    (Track::Fixed(least), Track::Auto) => Track::Fixed(least),
                    (_, most) => most,
                })
            })?;
            tracks.push(track);
            continue;
        }
        if input
            .try_parse(|input| input.expect_function_matching("fit-content"))
            .is_ok()
        {
            input.parse_nested_block(|input| {
                while input.next().is_ok() {}
                Ok::<_, cssparser::ParseError<()>>(())
            })?;
            tracks.push(Track::Auto);
            continue;
        }
        tracks.push(parse_track(input, lengths)?);
    }
    Ok(tracks)
}

fn parse_track(input: &mut Parser, lengths: &Lengths) -> ParseResult<Track> {
    if let Ok(length) = input.try_parse(|input| parse_length(input, lengths)) {
        return Ok(Track::Fixed(length));
    }
    match input.next()?.clone() {
        Token::Dimension { value, unit, .. } if unit.eq_ignore_ascii_case("fr") => {
            Ok(Track::Flex(value))
        }
        Token::Ident(word)
            if matches!(
                word.to_ascii_lowercase().as_str(),
                "auto" | "min-content" | "max-content"
            ) =>
        {
            Ok(Track::Auto)
        }
        _ => Err(input.new_error_for_next_token()),
    }
}

fn grid_line(value: &str) -> Option<GridLine> {
    let lower = value.trim().to_ascii_lowercase();
    let words = lower.split_ascii_whitespace().collect::<Vec<_>>();
    match words.as_slice() {
        ["auto"] => Some(GridLine::Auto),
        ["span", count] | [count, "span"] => count.parse().ok().map(GridLine::Span),
        [line] => match line.parse::<i32>() {
            Ok(0) => None,
            Ok(line) => Some(GridLine::Line(line)),
            // A named line or area isn't placed.
            Err(_) => Some(GridLine::Auto),
        },
        _ => Some(GridLine::Auto),
    }
}

fn parse_shadows(value: &str, style: &ComputedStyle, lengths: &Lengths) -> Option<Vec<Shadow>> {
    if value.trim().eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    let mut input = Parser::new(value);
    input
        .parse_entirely(|input| {
            input.parse_comma_separated(|input| {
                let mut inset = false;
                let mut color = None;
                let mut sizes = Vec::new();
                while !input.is_exhausted() {
                    if input
                        .try_parse(|input| input.expect_ident_matching("inset"))
                        .is_ok()
                    {
                        inset = true;
                    } else if let Ok(length) = input.try_parse(|input| parse_length(input, lengths))
                    {
                        sizes.push(length.pixels().unwrap_or(0.));
                    } else {
                        color = Some(parse_color(input, style.dark)?.resolve(style.color));
                    }
                }
                let [offset_x, offset_y, rest @ ..] = sizes.as_slice() else {
                    return Err(input.new_error_for_next_token());
                };
                if rest.len() > 2 {
                    return Err(input.new_error_for_next_token());
                }
                Ok(Shadow {
                    offset_x: *offset_x,
                    offset_y: *offset_y,
                    blur: rest.first().copied().unwrap_or(0.),
                    spread: rest.get(1).copied().unwrap_or(0.),
                    color: color.unwrap_or(style.color),
                    inset,
                })
            })
        })
        .ok()
}

fn font_families(value: &str) -> Option<Vec<String>> {
    let mut input = Parser::new(value);
    input
        .parse_entirely(|input| {
            input.parse_comma_separated(|input| {
                if let Ok(name) = input.try_parse(|input| input.expect_string_cloned()) {
                    return Ok::<_, cssparser::ParseError<()>>(name.to_string());
                }
                let mut words = vec![input.expect_ident_cloned()?.to_string()];
                while let Ok(word) = input.try_parse(|input| input.expect_ident_cloned()) {
                    words.push(word.to_string());
                }
                let name = words.join(" ");
                let lower = name.to_ascii_lowercase();
                Ok(
                    if matches!(
                        lower.as_str(),
                        "serif"
                            | "sans-serif"
                            | "monospace"
                            | "cursive"
                            | "fantasy"
                            | "system-ui"
                            | "ui-serif"
                            | "ui-sans-serif"
                            | "ui-monospace"
                            | "ui-rounded"
                            | "math"
                            | "emoji"
                            | "-apple-system"
                            | "blinkmacsystemfont"
                    ) {
                        lower
                    } else {
                        name
                    },
                )
            })
        })
        .ok()
}

/// Computes `value` of the longhand `name` into `style`, or returns false
/// when it's not a value of the property.
fn apply(style: &mut ComputedStyle, name: &str, value: &str, context: &Context) -> bool {
    apply_value(style, name, value, context).is_some()
}

fn apply_value(
    style: &mut ComputedStyle,
    name: &str,
    value: &str,
    context: &Context,
) -> Option<()> {
    let lengths = lengths_of(style, context);
    let lower = value.trim().to_ascii_lowercase();
    match name {
        "color-scheme" => {
            let words = lower.split_ascii_whitespace().collect::<Vec<_>>();
            let mut scheme = ColorScheme::default();
            for word in &words {
                match *word {
                    "normal" if words.len() == 1 => {}
                    "light" => scheme.light = true,
                    "dark" => scheme.dark = true,
                    "only" => {}
                    _ => return None,
                }
            }
            style.color_scheme = scheme;
            style.color_scheme_set = true;
            // The page's scheme is the user's when the element supports it,
            // and its only one otherwise.
            style.dark = scheme.dark && (context.prefers_dark || !scheme.light);
        }
        "font-size" => {
            let parent_size = context.parent.font_size;
            let parent_lengths = Lengths {
                font_size: parent_size,
                ..lengths
            };
            style.font_size = match lower.as_str() {
                "xx-small" => 9.,
                "x-small" => 10.,
                "small" => 13.,
                "medium" => 16.,
                "large" => 18.,
                "x-large" => 24.,
                "xx-large" => 32.,
                "xxx-large" => 48.,
                "larger" => parent_size * 1.2,
                "smaller" => parent_size / 1.2,
                _ => {
                    let size = length_value(value, &parent_lengths)?.resolve(parent_size);
                    if size < 0. {
                        return None;
                    }
                    size
                }
            };
        }
        "color" => {
            style.color = parse_all(value, |input| parse_color(input, style.dark))?
                .resolve(context.parent.color);
        }
        "font-family" => style.font_family = font_families(value)?,
        "font-weight" => {
            let parent = context.parent.font_weight;
            style.font_weight = match lower.as_str() {
                "normal" => 400.,
                "bold" => 700.,
                "bolder" if parent < 350. => 400.,
                "bolder" if parent < 550. => 700.,
                "bolder" => 900.,
                "lighter" if parent < 550. => 100.,
                "lighter" if parent < 750. => 400.,
                "lighter" => 700.,
                _ => {
                    let weight = parse_all(value, |input| {
                        parse_number(input, &lengths, Percentages::OfOne)
                    })?;
                    if !(1. ..=1000.).contains(&weight) {
                        return None;
                    }
                    weight
                }
            };
        }
        "font-style" => {
            style.italic = match lower.split_ascii_whitespace().next()? {
                "normal" => false,
                "italic" | "oblique" => true,
                _ => return None,
            };
        }
        "line-height" => {
            style.line_height = if lower == "normal" {
                LineHeight::Normal
            } else if let Some(number) = parse_all(value, |input| {
                parse_number(input, &lengths, Percentages::OfOne)
            })
            .filter(|_| !lower.ends_with('%'))
            {
                LineHeight::Number(number)
            } else {
                LineHeight::Pixels(length_value(value, &lengths)?.resolve(style.font_size))
            };
        }
        "text-align" => {
            style.text_align = match lower.as_str() {
                "start" | "left" | "match-parent" | "-webkit-left" => TextAlign::Left,
                "end" | "right" | "-webkit-right" => TextAlign::Right,
                "center" | "-webkit-center" | "-moz-center" => TextAlign::Center,
                "justify" | "justify-all" => TextAlign::Justify,
                _ => return None,
            };
        }
        "text-transform" => {
            style.text_transform = match lower.as_str() {
                "none" | "full-width" | "full-size-kana" => TextTransform::None,
                "capitalize" => TextTransform::Capitalize,
                "uppercase" => TextTransform::Uppercase,
                "lowercase" => TextTransform::Lowercase,
                _ => return None,
            };
        }
        "white-space" => {
            style.white_space = match lower.as_str() {
                "normal" => WhiteSpace::Normal,
                "nowrap" => WhiteSpace::NoWrap,
                "pre" => WhiteSpace::Pre,
                "pre-wrap" | "break-spaces" => WhiteSpace::PreWrap,
                "pre-line" => WhiteSpace::PreLine,
                _ => return None,
            };
        }
        "list-style-type" => {
            if lower.is_empty() {
                return None;
            }
            style.list_style_type = lower;
        }
        "visibility" => {
            style.visible = match lower.as_str() {
                "visible" => true,
                "hidden" | "collapse" => false,
                _ => return None,
            };
        }
        "display" => style.display = display(value)?,
        "position" => {
            style.position = match lower.as_str() {
                "static" => Position::Static,
                "relative" => Position::Relative,
                "absolute" => Position::Absolute,
                "fixed" => Position::Fixed,
                "sticky" | "-webkit-sticky" => Position::Sticky,
                _ => return None,
            };
        }
        "float" => {
            style.float = match lower.as_str() {
                "none" => Float::None,
                "left" | "inline-start" => Float::Left,
                "right" | "inline-end" => Float::Right,
                _ => return None,
            };
        }
        "top" | "right" | "bottom" | "left" => {
            *style.inset.side_mut(name)? = dimension(value, &lengths)?;
        }
        "width" | "height" | "min-width" | "min-height" => {
            let size = dimension(value, &lengths)?;
            if let Dimension::Length(length) = &size
                && length.pixels().is_some_and(|pixels| pixels < 0.)
            {
                return None;
            }
            match name {
                "width" => style.width = size,
                "height" => style.height = size,
                "min-width" => style.min_width = size,
                _ => style.min_height = size,
            }
        }
        "max-width" | "max-height" => {
            let size = if lower == "none" {
                None
            } else {
                match dimension(value, &lengths)? {
                    Dimension::Length(length) => Some(length),
                    Dimension::Auto | Dimension::Content => None,
                }
            };
            if name == "max-width" {
                style.max_width = size;
            } else {
                style.max_height = size;
            }
        }
        "box-sizing" => {
            style.border_box = match lower.as_str() {
                "border-box" => true,
                "content-box" => false,
                _ => return None,
            };
        }
        "flex-direction" => {
            style.flex_direction = match lower.as_str() {
                "row" => FlexDirection::Row,
                "row-reverse" => FlexDirection::RowReverse,
                "column" => FlexDirection::Column,
                "column-reverse" => FlexDirection::ColumnReverse,
                _ => return None,
            };
        }
        "flex-wrap" => {
            style.flex_wrap = match lower.as_str() {
                "nowrap" => FlexWrap::NoWrap,
                "wrap" => FlexWrap::Wrap,
                "wrap-reverse" => FlexWrap::WrapReverse,
                _ => return None,
            };
        }
        "flex-grow" | "flex-shrink" => {
            let number = parse_all(value, |input| {
                parse_number(input, &lengths, Percentages::OfOne)
            })?;
            if number < 0. {
                return None;
            }
            if name == "flex-grow" {
                style.flex_grow = number;
            } else {
                style.flex_shrink = number;
            }
        }
        "flex-basis" => {
            style.flex_basis = if lower == "content" {
                Dimension::Content
            } else {
                dimension(value, &lengths)?
            };
        }
        "justify-content" => style.justify_content = alignment(value)?,
        "align-items" => style.align_items = alignment(value)?,
        "align-self" => style.align_self = alignment(value)?,
        "align-content" => style.align_content = alignment(value)?,
        "row-gap" | "column-gap" => {
            let gap = if lower == "normal" {
                None
            } else {
                Some(length_value(value, &lengths)?)
            };
            if name == "row-gap" {
                style.row_gap = gap;
            } else {
                style.column_gap = gap;
            }
        }
        "order" => style.order = lower.parse().ok()?,
        "grid-template-columns" | "grid-template-rows" => {
            let tracks = if matches!(lower.as_str(), "none" | "subgrid" | "masonry") {
                Vec::new()
            } else {
                let mut input = Parser::new(value);
                input
                    .parse_entirely(|input| parse_tracks(input, &lengths))
                    .ok()?
            };
            if name == "grid-template-columns" {
                style.grid_template_columns = tracks;
            } else {
                style.grid_template_rows = tracks;
            }
        }
        "grid-column-start" => style.grid_column_start = grid_line(value)?,
        "grid-column-end" => style.grid_column_end = grid_line(value)?,
        "background-color" => style.background_color = color_value(value, style)?,
        "background-image" => {
            style.background_image = (lower != "none").then(|| value.trim().to_string());
        }
        "box-shadow" => style.box_shadow = parse_shadows(value, style, &lengths)?,
        "opacity" => {
            let opacity = parse_all(value, |input| {
                parse_number(input, &lengths, Percentages::OfOne)
            })?;
            style.opacity = opacity.clamp(0., 1.);
        }
        "overflow-x" | "overflow-y" => {
            let overflow = match lower.as_str() {
                "visible" => Overflow::Visible,
                "hidden" => Overflow::Hidden,
                "clip" => Overflow::Clip,
                "scroll" => Overflow::Scroll,
                "auto" | "overlay" => Overflow::Auto,
                _ => return None,
            };
            if name == "overflow-x" {
                style.overflow_x = overflow;
            } else {
                style.overflow_y = overflow;
            }
        }
        "text-decoration-line" => {
            let mut decoration = Decorations::default();
            for word in lower.split_ascii_whitespace() {
                match word {
                    "none" => {}
                    "underline" => decoration.underline = true,
                    "overline" => decoration.overline = true,
                    "line-through" => decoration.line_through = true,
                    "blink" => {}
                    _ => return None,
                }
            }
            style.decoration = decoration;
        }
        _ => {
            if let Some(corner) = radius_corner(name) {
                // Of an elliptical corner, only the horizontal radius.
                let first = components(value).into_iter().next()?;
                let radius = length_value(&first, &lengths)?;
                *style.radius.get_mut(corner)? = radius;
                return Some(());
            }
            if let Some(side) = name.strip_prefix("margin-") {
                *style.margin.side_mut(side)? = match lower.as_str() {
                    "auto" => Dimension::Auto,
                    _ => Dimension::Length(length_value(value, &lengths)?),
                };
                return Some(());
            }
            if let Some(side) = name.strip_prefix("padding-") {
                let padding = length_value(value, &lengths)?;
                if padding.pixels().is_some_and(|pixels| pixels < 0.) {
                    return None;
                }
                *style.padding.side_mut(side)? = padding;
                return Some(());
            }
            let (side, part) = name.strip_prefix("border-")?.split_once('-')?;
            let color = style.color;
            let dark = style.dark;
            let border = style.border.side_mut(side)?;
            match part {
                "width" => {
                    border.width = match lower.as_str() {
                        "thin" => 1.,
                        "medium" => 3.,
                        "thick" => 5.,
                        _ => {
                            let width = length_value(value, &lengths)?.pixels()?;
                            if width < 0. {
                                return None;
                            }
                            width
                        }
                    };
                }
                "style" => {
                    border.style = match lower.as_str() {
                        "none" => BorderStyle::None,
                        "hidden" => BorderStyle::Hidden,
                        "dotted" => BorderStyle::Dotted,
                        "dashed" => BorderStyle::Dashed,
                        "solid" => BorderStyle::Solid,
                        "double" => BorderStyle::Double,
                        "groove" => BorderStyle::Groove,
                        "ridge" => BorderStyle::Ridge,
                        "inset" => BorderStyle::Inset,
                        "outset" => BorderStyle::Outset,
                        _ => return None,
                    };
                }
                "color" => {
                    border.color =
                        parse_all(value, |input| parse_color(input, dark))?.resolve(color);
                }
                _ => return None,
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE: &str = r#"
        :root {
          --sans-font: -apple-system, "Avenir Next", Avenir, sans-serif;
          --border-width: 1px;
          --bg: #fff;
          --text: #212121;
          --border: #898EA4;
          --accent: #0d47a1;
          --accent-text: var(--bg);
          --radius: 5px;
        }
        @media (prefers-color-scheme: dark) {
          :root {
            color-scheme: dark;
            --bg: #212121;
            --text: #dcdcdc;
            --accent: #ffb300;
            --accent-text: var(--bg);
          }
        }
        *, *::before, *::after { box-sizing: border-box; }
        html { font-family: var(--sans-font); }
        body {
          color: var(--text);
          background-color: var(--bg);
          font-size: 1.15rem;
          line-height: 1.5;
          display: grid;
          grid-template-columns: 1fr min(45rem, 90%) 1fr;
          margin: 0;
        }
        body > * { grid-column: 2; }
        h1 { font-size: 3rem; }
        button, input[type="submit"] {
          border: var(--border-width) solid var(--accent);
          background-color: var(--accent);
          color: var(--accent-text);
          padding: 0.5em;
        }
        input, button {
          font-size: inherit;
          font-family: inherit;
          padding: 0.5em;
          margin-bottom: 0.5rem;
          border-radius: var(--radius);
          display: inline-block;
        }
        input:not([type="submit"]) {
          color: var(--text);
          background-color: var(--bg);
          border: var(--border-width) solid var(--border);
        }
        label { display: block; }
        blockquote { margin-inline-start: 2rem; border-inline-start: 0.35rem solid var(--accent); }
    "#;

    fn rgba(hex: u32) -> Rgba {
        Rgba {
            r: ((hex >> 16) & 0xff) as f32 / 255.,
            g: ((hex >> 8) & 0xff) as f32 / 255.,
            b: (hex & 0xff) as f32 / 255.,
            a: 1.,
        }
    }

    fn attributes(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    struct Page {
        tree: ElementTree,
        body: usize,
        form: usize,
        label: usize,
        field: usize,
        submit: usize,
        heading: usize,
        quote: usize,
    }

    fn page() -> Page {
        let mut tree = ElementTree::default();
        let html = tree.add(None, "html", Vec::new());
        let body = tree.add(Some(html), "body", Vec::new());
        let form = tree.add(Some(body), "form", Vec::new());
        let label = tree.add(Some(form), "label", Vec::new());
        let field = tree.add(Some(form), "input", attributes(&[("type", "text")]));
        let submit = tree.add(Some(form), "input", attributes(&[("type", "submit")]));
        let heading = tree.add(Some(body), "h1", Vec::new());
        let quote = tree.add(Some(body), "blockquote", Vec::new());
        Page {
            tree,
            body,
            form,
            label,
            field,
            submit,
            heading,
            quote,
        }
    }

    fn styles(sheet: &str, tree: &ElementTree, dark: bool) -> Styles {
        let mut set = StyleSet::new();
        set.add(Stylesheet::parse(sheet, &supports), None, Vec::new());
        set.compute(
            tree,
            &Environment {
                viewport_width: 1200.,
                viewport_height: 800.,
                dark,
            },
        )
    }

    fn close(first: Rgba, second: Rgba) -> bool {
        (first.r - second.r).abs() < 0.01
            && (first.g - second.g).abs() < 0.01
            && (first.b - second.b).abs() < 0.01
            && (first.a - second.a).abs() < 0.01
    }

    #[test]
    fn test_simple_css() {
        let page = page();
        let light = styles(SIMPLE, &page.tree, false);
        let style = |index: usize| {
            light
                .computed
                .get(index)
                .cloned()
                .unwrap_or_else(ComputedStyle::initial)
        };

        let body = style(page.body);
        assert_eq!(body.display, Display::Grid);
        assert!(close(body.background_color, rgba(0xffffff)));
        assert!(close(body.color, rgba(0x212121)));
        assert!((body.font_size - 18.4).abs() < 0.01);
        assert_eq!(body.line_height, LineHeight::Number(1.5));
        assert_eq!(body.margin.top, Dimension::Length(Length::ZERO));
        assert_eq!(
            body.font_family,
            ["-apple-system", "Avenir Next", "Avenir", "sans-serif"]
        );
        let [Track::Flex(first), Track::Fixed(middle), Track::Flex(last)] =
            body.grid_template_columns.as_slice()
        else {
            panic!("three tracks, not {:?}", body.grid_template_columns);
        };
        assert_eq!((*first, *last), (1., 1.));
        assert_eq!(middle.resolve(1200.), 720.);
        assert_eq!(middle.resolve(500.), 450.);

        let form = style(page.form);
        assert_eq!(form.display, Display::Block);
        assert_eq!(form.grid_column_start, GridLine::Line(2));
        assert!(form.border_box);

        assert_eq!(style(page.label).display, Display::Block);

        let field = style(page.field);
        assert_eq!(field.display, Display::InlineBlock);
        assert!((field.font_size - 18.4).abs() < 0.01);
        assert_eq!(field.border.top.width, 1.);
        assert_eq!(field.border.top.style, BorderStyle::Solid);
        assert!(close(field.border.top.color, rgba(0x898ea4)));
        assert_eq!(field.padding.left.resolve(0.), 9.2);
        assert_eq!(field.radius[0], Length::px(5.));
        assert_eq!(field.margin.bottom, Dimension::Length(Length::px(8.)));

        let submit = style(page.submit);
        assert!(close(submit.background_color, rgba(0x0d47a1)));
        assert!(close(submit.color, rgba(0xffffff)));
        assert!(close(submit.border.left.color, rgba(0x0d47a1)));

        let heading = style(page.heading);
        assert_eq!(heading.font_size, 48.);
        assert_eq!(heading.font_weight, 700.);
        assert_eq!(
            heading.margin.top,
            Dimension::Length(Length::px(48. * 0.67))
        );

        let quote = style(page.quote);
        assert_eq!(quote.margin.left, Dimension::Length(Length::px(32.)));
        assert_eq!(quote.margin.right, Dimension::Length(Length::px(40.)));
        assert_eq!(quote.border.left.width, 0.35 * 16.);
        assert_eq!(quote.border.right.width, 0.);

        let applied = light.applied.get(page.body).cloned().unwrap_or_default();
        assert!(applied.contains(&Applied {
            name: "display".to_string(),
            value: "grid".to_string(),
            selector: "body".to_string(),
        }));

        let dark = styles(SIMPLE, &page.tree, true);
        let body = dark
            .computed
            .get(page.body)
            .cloned()
            .unwrap_or_else(ComputedStyle::initial);
        assert!(body.dark);
        assert!(close(body.background_color, rgba(0x212121)));
        assert!(close(body.color, rgba(0xdcdcdc)));
        let submit = dark
            .computed
            .get(page.submit)
            .cloned()
            .unwrap_or_else(ComputedStyle::initial);
        assert!(close(submit.background_color, rgba(0xffb300)));
        assert!(close(submit.color, rgba(0x212121)));
    }

    fn single(sheet: &str, tag: &str, element_attributes: &[(&str, &str)]) -> ComputedStyle {
        let mut tree = ElementTree::default();
        let html = tree.add(None, "html", Vec::new());
        let body = tree.add(Some(html), "body", Vec::new());
        let element = tree.add(Some(body), tag, attributes(element_attributes));
        styles(sheet, &tree, false)
            .computed
            .get(element)
            .cloned()
            .unwrap_or_else(ComputedStyle::initial)
    }

    #[test]
    fn test_cascade_order() {
        // Specificity, then order.
        let style = single(
            "#x { color: red } p.y { color: blue } p { color: green }",
            "p",
            &[("id", "x"), ("class", "y")],
        );
        assert!(close(style.color, rgba(0xff0000)));
        let style = single("p { color: red } p { color: blue }", "p", &[]);
        assert!(close(style.color, rgba(0x0000ff)));
        // Important beats specificity, and the style attribute beats both
        // its own importance aside.
        let style = single(
            "p { color: red !important } #x { color: blue }",
            "p",
            &[("id", "x")],
        );
        assert!(close(style.color, rgba(0xff0000)));
        let style = single(
            "#x { color: blue }",
            "p",
            &[("id", "x"), ("style", "color: lime")],
        );
        assert!(close(style.color, rgba(0x00ff00)));
        let style = single(
            "p { color: red !important }",
            "p",
            &[("style", "color: lime")],
        );
        assert!(close(style.color, rgba(0xff0000)));
        // Unlayered beats layers; later layers beat earlier ones; important
        // turns both around.
        let sheet = "@layer base, theme; @layer theme { p { color: blue } } @layer base { #x { color: red } }";
        assert!(close(
            single(sheet, "p", &[("id", "x")]).color,
            rgba(0x0000ff)
        ));
        let sheet = "@layer base { p { color: red } } p { color: blue }";
        assert!(close(single(sheet, "p", &[]).color, rgba(0x0000ff)));
        let sheet = "@layer base { p { color: red !important } } p { color: blue !important }";
        assert!(close(single(sheet, "p", &[]).color, rgba(0xff0000)));
        // An invalid declaration doesn't hide a valid one.
        let style = single("p { color: blue; color: notacolor }", "p", &[]);
        assert!(close(style.color, rgba(0x0000ff)));
        // `revert` rolls back to the browser's style, `revert-layer` to the
        // layer before.
        let style = single("h1 { font-size: 10px } h1 { font-size: revert }", "h1", &[]);
        assert_eq!(style.font_size, 32.);
        let sheet = "@layer a { p { color: red } } @layer b { p { color: blue } p.x { color: revert-layer } }";
        assert!(close(
            single(sheet, "p", &[("class", "x")]).color,
            rgba(0xff0000)
        ));
        // The browser's styles: links, lists.
        let style = single("", "a", &[("href", "/")]);
        assert!(style.decorations.underline);
        assert!(close(style.color, rgba(0x0000ee)));
        assert_eq!(single("", "ul", &[]).padding.left, Length::px(40.));
        assert_eq!(single("", "li", &[]).display, Display::ListItem);
        assert_eq!(
            single("", "input", &[("type", "hidden")]).display,
            Display::None
        );
    }

    #[test]
    fn test_inheritance_and_keywords() {
        let mut tree = ElementTree::default();
        let html = tree.add(None, "html", Vec::new());
        let body = tree.add(Some(html), "body", Vec::new());
        let parent = tree.add(Some(body), "div", attributes(&[("class", "parent")]));
        let child = tree.add(Some(parent), "span", attributes(&[("class", "child")]));
        let sheet = ".parent { color: red; border: 2px solid; font-size: 20px; padding: 3px } \
                     .child { padding: inherit; font-size: 1.5em; color: initial; border-color: unset }";
        let computed = styles(sheet, &tree, false).computed;
        let parent_style = computed
            .get(parent)
            .cloned()
            .unwrap_or_else(ComputedStyle::initial);
        let child_style = computed
            .get(child)
            .cloned()
            .unwrap_or_else(ComputedStyle::initial);
        assert!(close(parent_style.border.top.color, rgba(0xff0000)));
        assert_eq!(child_style.padding.top, Length::px(3.));
        assert_eq!(child_style.font_size, 30.);
        assert!(close(child_style.color, rgba(0x000000)));
        assert_eq!(child_style.border.top.width, 0.);
        assert_eq!(child_style.display, Display::Inline);
        // Flex items are block-level.
        let computed = styles(
            ".parent { display: flex } .child { display: inline }",
            &tree,
            false,
        )
        .computed;
        let child_style = computed
            .get(child)
            .cloned()
            .unwrap_or_else(ComputedStyle::initial);
        assert_eq!(child_style.display, Display::Block);
    }

    #[test]
    fn test_variables() {
        let style = single(
            ":root { --a: 10px; --b: var(--a); } p { padding: var(--b) var(--missing, 4px) }",
            "p",
            &[],
        );
        assert_eq!(style.padding.top, Length::px(10.));
        assert_eq!(style.padding.right, Length::px(4.));
        // A cycle makes the value invalid, so `unset`.
        let style = single(
            ":root { --a: var(--b); --b: var(--a); } p { color: red; color: var(--a, blue) }",
            "p",
            &[],
        );
        assert!(close(style.color, rgba(0x0000ff)));
        let style = single(
            "p { --c: var(--d); --d: var(--c); margin-left: var(--c) }",
            "p",
            &[],
        );
        assert_eq!(style.margin.left, Dimension::Length(Length::ZERO));
        // A missing variable without a fallback makes the declaration
        // `unset`, even over a lower one that's valid.
        let style = single("p { color: red } p { color: var(--nothing) }", "p", &[]);
        assert!(close(style.color, rgba(0x000000)));
    }

    #[test]
    fn test_shorthands() {
        let style = single("p { margin: 1px 2px 3px; padding: 4px 5px }", "p", &[]);
        assert_eq!(
            [
                &style.margin.top,
                &style.margin.right,
                &style.margin.bottom,
                &style.margin.left
            ],
            [
                &Dimension::Length(Length::px(1.)),
                &Dimension::Length(Length::px(2.)),
                &Dimension::Length(Length::px(3.)),
                &Dimension::Length(Length::px(2.)),
            ]
        );
        assert_eq!(style.padding.left, Length::px(5.));
        let style = single(
            "div { margin: 0 auto; border-top: thick dashed green; border-radius: 4px 8px / 2px }",
            "div",
            &[],
        );
        assert_eq!(style.margin.left, Dimension::Auto);
        assert_eq!(style.border.top.width, 5.);
        assert_eq!(style.border.top.style, BorderStyle::Dashed);
        assert_eq!(style.radius[1], Length::px(8.));
        let style = single(
            "div { display: flex; flex: 1; gap: 1rem 2rem; place-items: center; flex-flow: column wrap }",
            "div",
            &[],
        );
        assert_eq!(style.flex_grow, 1.);
        assert_eq!(style.flex_basis, Dimension::Length(Length::percent(0.)));
        assert_eq!(style.row_gap, Some(Length::px(16.)));
        assert_eq!(style.column_gap, Some(Length::px(32.)));
        assert_eq!(style.align_items, Alignment::Center);
        assert_eq!(style.flex_direction, FlexDirection::Column);
        assert_eq!(style.flex_wrap, FlexWrap::Wrap);
        let style = single(
            "p { font: italic bold 12px/30px Georgia, serif; background: url(x.png) #f00 }",
            "p",
            &[],
        );
        assert!(style.italic);
        assert_eq!(style.font_weight, 700.);
        assert_eq!(style.font_size, 12.);
        assert_eq!(style.line_height, LineHeight::Pixels(30.));
        assert_eq!(style.font_family, ["Georgia", "serif"]);
        assert!(close(style.background_color, rgba(0xff0000)));
        let style = single(
            ":root { --edge: 2px solid red } p { border: var(--edge) }",
            "p",
            &[],
        );
        assert_eq!(style.border.left.width, 2.);
        assert!(close(style.border.left.color, rgba(0xff0000)));
        let style = single(
            "div { display: grid; grid-template-columns: repeat(3, 1fr) [end]; grid-column: 1 / -1 }",
            "div",
            &[],
        );
        assert_eq!(style.grid_template_columns, vec![Track::Flex(1.); 3]);
        assert_eq!(style.grid_column_start, GridLine::Line(1));
        assert_eq!(style.grid_column_end, GridLine::Line(-1));
        let style = single(
            "div { grid-template-columns: repeat(auto-fill, minmax(200px, 1fr)); box-shadow: 0 1px 2px rgb(0 0 0 / 50%), inset 1px 1px red }",
            "div",
            &[],
        );
        assert_eq!(
            style.grid_template_columns,
            vec![Track::AutoRepeat(Length::px(200.))]
        );
        assert_eq!(style.box_shadow.len(), 2);
        assert!(style.box_shadow.get(1).is_some_and(|shadow| shadow.inset));
    }
}
