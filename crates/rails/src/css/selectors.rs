//! Selectors Level 4: parsing, specificity and matching against a page's
//! elements.

use cssparser::{ParseError, Parser, Token, parse_nth};

use super::values::ParseResult;

fn invalid<T>() -> ParseResult<T> {
    Err(ParseError::from_basic_kind(
        cssparser::BasicParseErrorKind::QualifiedRuleInvalid,
    ))
}

// The page

/// An element of the page selectors are matched against.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Element {
    /// The local name, in lowercase.
    pub(crate) tag: String,
    /// Its attributes, with their names in lowercase.
    pub(crate) attributes: Vec<(String, String)>,
    pub(crate) parent: Option<usize>,
    /// The elements in it, in order.
    pub(crate) children: Vec<usize>,
    /// Whether it holds text, or Ruby that may write some, which `:empty`
    /// reads.
    pub(crate) has_text: bool,
}

/// The elements of a page, each by its index.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ElementTree {
    pub(crate) elements: Vec<Element>,
}

impl ElementTree {
    /// Adds an element as the last child of `parent`, and returns its index.
    pub(crate) fn add(
        &mut self,
        parent: Option<usize>,
        tag: &str,
        attributes: Vec<(String, String)>,
    ) -> usize {
        let index = self.elements.len();
        self.elements.push(Element {
            tag: tag.to_ascii_lowercase(),
            attributes: attributes
                .into_iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), value))
                .collect(),
            parent,
            children: Vec::new(),
            has_text: false,
        });
        if let Some(parent) = parent.and_then(|parent| self.elements.get_mut(parent)) {
            parent.children.push(index);
        }
        index
    }

    pub(crate) fn mark_text(&mut self, index: usize) {
        if let Some(element) = self.elements.get_mut(index) {
            element.has_text = true;
        }
    }

    pub(crate) fn get(&self, index: usize) -> Option<&Element> {
        self.elements.get(index)
    }

    pub(crate) fn attribute(&self, index: usize, name: &str) -> Option<&str> {
        self.get(index)?
            .attributes
            .iter()
            .find(|(attribute, _)| attribute == name)
            .map(|(_, value)| value.as_str())
    }

    fn tag(&self, index: usize) -> &str {
        self.get(index).map_or("", |element| element.tag.as_str())
    }

    fn parent(&self, index: usize) -> Option<usize> {
        self.get(index)?.parent
    }

    fn siblings(&self, index: usize) -> &[usize] {
        self.parent(index)
            .and_then(|parent| self.get(parent))
            .map_or(&[], |parent| parent.children.as_slice())
    }

    fn previous_sibling(&self, index: usize) -> Option<usize> {
        let siblings = self.siblings(index);
        let position = siblings.iter().position(|sibling| *sibling == index)?;
        position
            .checked_sub(1)
            .and_then(|previous| siblings.get(previous).copied())
    }

    fn previous_siblings(&self, index: usize) -> Vec<usize> {
        let siblings = self.siblings(index);
        let position = siblings
            .iter()
            .position(|sibling| *sibling == index)
            .unwrap_or(0);
        siblings[..position].to_vec()
    }

    fn descendants(&self, index: usize, found: &mut Vec<usize>) {
        if let Some(element) = self.get(index) {
            for child in &element.children {
                found.push(*child);
                self.descendants(*child, found);
            }
        }
    }

    fn is_ancestor(&self, ancestor: usize, index: usize) -> bool {
        let mut current = self.parent(index);
        while let Some(parent) = current {
            if parent == ancestor {
                return true;
            }
            current = self.parent(parent);
        }
        false
    }
}

// Selectors

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Combinator {
    Descendant,
    Child,
    NextSibling,
    SubsequentSibling,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operator {
    /// `[a=b]`
    Equals,
    /// `[a~=b]`
    Includes,
    /// `[a|=b]`
    DashMatch,
    /// `[a^=b]`
    Prefix,
    /// `[a$=b]`
    Suffix,
    /// `[a*=b]`
    Substring,
}

#[derive(Clone, Debug, PartialEq)]
struct AttributeTest {
    operator: Operator,
    value: String,
    ignore_case: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum PseudoClass {
    Not(Vec<Selector>),
    Is(Vec<Selector>),
    Where(Vec<Selector>),
    Has(Vec<(Combinator, Selector)>),
    Nth {
        a: i32,
        b: i32,
        of_type: bool,
        from_end: bool,
        of: Option<Vec<Selector>>,
    },
    Root,
    Empty,
    Link,
    Checked,
    Disabled,
    Enabled,
    Required,
    Optional,
    ReadOnly,
    ReadWrite,
    PlaceholderShown,
    Default,
    /// A state a page at rest isn't in, such as `:hover`.
    Never,
    /// A state every element is in, such as `:defined`.
    Always,
}

#[derive(Clone, Debug, PartialEq)]
enum Simple {
    /// `*`
    Universal,
    /// A tag, in lowercase.
    Type(String),
    Id(String),
    Class(String),
    Attribute {
        name: String,
        test: Option<AttributeTest>,
    },
    Pseudo(PseudoClass),
}

/// A complex selector, such as `nav > ul li.active`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Selector {
    /// Its compound selectors, left to right.
    compounds: Vec<Vec<Simple>>,
    /// The combinator before each compound but the first.
    combinators: Vec<Combinator>,
    /// Whether it selects a pseudo-element, such as `::before`, rather than
    /// the element.
    pub(crate) pseudo_element: bool,
}

/// How specific a selector is: its ids, classes and types.
pub(crate) type Specificity = (u32, u32, u32);

fn add(
    (ids, classes, types): Specificity,
    (more_ids, more_classes, more_types): Specificity,
) -> Specificity {
    (ids + more_ids, classes + more_classes, types + more_types)
}

fn most_specific(selectors: &[Selector]) -> Specificity {
    selectors
        .iter()
        .map(Selector::specificity)
        .max()
        .unwrap_or_default()
}

impl Selector {
    pub(crate) fn specificity(&self) -> Specificity {
        let mut specificity = (0, 0, u32::from(self.pseudo_element));
        for simple in self.compounds.iter().flatten() {
            let own = match simple {
                Simple::Universal => (0, 0, 0),
                Simple::Id(_) => (1, 0, 0),
                Simple::Class(_) | Simple::Attribute { .. } => (0, 1, 0),
                Simple::Type(_) => (0, 0, 1),
                Simple::Pseudo(pseudo) => match pseudo {
                    PseudoClass::Where(_) => (0, 0, 0),
                    PseudoClass::Not(selectors) | PseudoClass::Is(selectors) => {
                        most_specific(selectors)
                    }
                    PseudoClass::Has(relative) => relative
                        .iter()
                        .map(|(_, selector)| selector.specificity())
                        .max()
                        .unwrap_or_default(),
                    PseudoClass::Nth { of, .. } => add(
                        (0, 1, 0),
                        of.as_deref().map(most_specific).unwrap_or_default(),
                    ),
                    _ => (0, 1, 0),
                },
            };
            specificity = add(specificity, own);
        }
        specificity
    }

    /// The classes the selector names, in any of its compounds.
    pub(crate) fn classes(&self, found: &mut Vec<String>) {
        for simple in self.compounds.iter().flatten() {
            match simple {
                Simple::Class(class) => {
                    if !found.contains(class) {
                        found.push(class.clone());
                    }
                }
                Simple::Pseudo(
                    PseudoClass::Not(selectors)
                    | PseudoClass::Is(selectors)
                    | PseudoClass::Where(selectors),
                ) => {
                    for selector in selectors {
                        selector.classes(found);
                    }
                }
                _ => {}
            }
        }
    }

    /// Whether the selector matches the element at `index` of `tree`.
    pub(crate) fn matches(&self, tree: &ElementTree, index: usize) -> bool {
        !self.pseudo_element
            && self
                .compounds
                .len()
                .checked_sub(1)
                .is_some_and(|last| self.matches_from(tree, last, index, None))
    }

    /// Whether the compounds up to `position` match with the one at
    /// `position` on `index`, and the first related to `anchor` as a
    /// relative selector of `:has()` must be.
    fn matches_from(
        &self,
        tree: &ElementTree,
        position: usize,
        index: usize,
        anchor: Option<(Combinator, usize)>,
    ) -> bool {
        let Some(compound) = self.compounds.get(position) else {
            return false;
        };
        if !compound
            .iter()
            .all(|simple| simple_matches(simple, tree, index))
        {
            return false;
        }
        if position == 0 {
            return match anchor {
                None => true,
                Some((combinator, anchor)) => related(tree, combinator, anchor, index),
            };
        }
        let Some(combinator) = self.combinators.get(position - 1) else {
            return false;
        };
        let previous = position - 1;
        match combinator {
            Combinator::Child => tree
                .parent(index)
                .is_some_and(|parent| self.matches_from(tree, previous, parent, anchor)),
            Combinator::Descendant => {
                let mut current = tree.parent(index);
                while let Some(ancestor) = current {
                    if self.matches_from(tree, previous, ancestor, anchor) {
                        return true;
                    }
                    current = tree.parent(ancestor);
                }
                false
            }
            Combinator::NextSibling => tree
                .previous_sibling(index)
                .is_some_and(|sibling| self.matches_from(tree, previous, sibling, anchor)),
            Combinator::SubsequentSibling => tree
                .previous_siblings(index)
                .into_iter()
                .any(|sibling| self.matches_from(tree, previous, sibling, anchor)),
        }
    }
}

/// Whether `index` stands to `anchor` as `combinator` says: a descendant, a
/// child, the next sibling or a later one.
fn related(tree: &ElementTree, combinator: Combinator, anchor: usize, index: usize) -> bool {
    match combinator {
        Combinator::Descendant => tree.is_ancestor(anchor, index),
        Combinator::Child => tree.parent(index) == Some(anchor),
        Combinator::NextSibling => tree.previous_sibling(index) == Some(anchor),
        Combinator::SubsequentSibling => tree.previous_siblings(index).contains(&anchor),
    }
}

/// Attributes whose values HTML compares without case, as `type` is.
const CASE_INSENSITIVE_ATTRIBUTES: &[&str] = &[
    "type", "method", "dir", "lang", "align", "valign", "checked", "disabled", "multiple",
    "readonly", "selected", "nowrap", "shape", "target", "rel", "media", "scope",
];

const FORM_CONTROLS: &[&str] = &[
    "button", "input", "select", "textarea", "optgroup", "option", "fieldset",
];

/// Input types that take text, which are read-write and show placeholders.
const TEXT_INPUTS: &[&str] = &[
    "",
    "text",
    "search",
    "url",
    "tel",
    "email",
    "password",
    "number",
    "date",
    "month",
    "week",
    "time",
    "datetime-local",
];

fn simple_matches(simple: &Simple, tree: &ElementTree, index: usize) -> bool {
    let has = |name: &str| tree.attribute(index, name).is_some();
    let tag = tree.tag(index);
    let input_type = || {
        tree.attribute(index, "type")
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    match simple {
        Simple::Universal => true,
        Simple::Type(name) => tag == name,
        Simple::Id(id) => tree.attribute(index, "id") == Some(id.as_str()),
        Simple::Class(class) => tree
            .attribute(index, "class")
            .is_some_and(|classes| classes.split_ascii_whitespace().any(|own| own == class)),
        Simple::Attribute { name, test } => {
            let Some(value) = tree.attribute(index, name) else {
                return false;
            };
            let Some(test) = test else {
                return true;
            };
            let ignore_case =
                test.ignore_case || CASE_INSENSITIVE_ATTRIBUTES.contains(&name.as_str());
            let (value, expected) = if ignore_case {
                (value.to_lowercase(), test.value.to_lowercase())
            } else {
                (value.to_string(), test.value.clone())
            };
            match test.operator {
                Operator::Equals => value == expected,
                Operator::Includes => {
                    !expected.is_empty()
                        && value.split_ascii_whitespace().any(|word| word == expected)
                }
                Operator::DashMatch => {
                    value == expected || value.starts_with(&format!("{expected}-"))
                }
                Operator::Prefix => !expected.is_empty() && value.starts_with(&expected),
                Operator::Suffix => !expected.is_empty() && value.ends_with(&expected),
                Operator::Substring => !expected.is_empty() && value.contains(&expected),
            }
        }
        Simple::Pseudo(pseudo) => match pseudo {
            PseudoClass::Not(selectors) => !selectors
                .iter()
                .any(|selector| selector.matches(tree, index)),
            PseudoClass::Is(selectors) | PseudoClass::Where(selectors) => selectors
                .iter()
                .any(|selector| selector.matches(tree, index)),
            PseudoClass::Has(relative) => {
                let mut candidates = Vec::new();
                tree.descendants(index, &mut candidates);
                if let Some(parent) = tree.parent(index)
                    && let Some(parent) = tree.get(parent)
                {
                    candidates.extend(parent.children.iter().copied());
                }
                relative.iter().any(|(combinator, selector)| {
                    candidates.iter().any(|candidate| {
                        !selector.pseudo_element
                            && selector.compounds.len().checked_sub(1).is_some_and(|last| {
                                selector.matches_from(
                                    tree,
                                    last,
                                    *candidate,
                                    Some((*combinator, index)),
                                )
                            })
                    })
                })
            }
            PseudoClass::Nth {
                a,
                b,
                of_type,
                from_end,
                of,
            } => {
                // The root is the only child of the document.
                let siblings = if tree.parent(index).is_none() {
                    vec![index]
                } else {
                    tree.siblings(index).to_vec()
                };
                let counted = siblings
                    .iter()
                    .copied()
                    .filter(|sibling| !*of_type || tree.tag(*sibling) == tag)
                    .filter(|sibling| {
                        of.as_ref().is_none_or(|selectors| {
                            selectors
                                .iter()
                                .any(|selector| selector.matches(tree, *sibling))
                        })
                    })
                    .collect::<Vec<_>>();
                let Some(position) = counted.iter().position(|sibling| *sibling == index) else {
                    return false;
                };
                let position = if *from_end {
                    counted.len() - position
                } else {
                    position + 1
                } as i32;
                nth_matches(*a, *b, position)
            }
            PseudoClass::Root => tree.parent(index).is_none(),
            PseudoClass::Empty => tree
                .get(index)
                .is_some_and(|element| element.children.is_empty() && !element.has_text),
            PseudoClass::Link => matches!(tag, "a" | "area") && has("href"),
            PseudoClass::Checked => {
                (tag == "input"
                    && matches!(input_type().as_str(), "checkbox" | "radio")
                    && has("checked"))
                    || (tag == "option" && has("selected"))
            }
            PseudoClass::Disabled => FORM_CONTROLS.contains(&tag) && has("disabled"),
            PseudoClass::Enabled => FORM_CONTROLS.contains(&tag) && !has("disabled"),
            PseudoClass::Required => {
                matches!(tag, "input" | "select" | "textarea") && has("required")
            }
            PseudoClass::Optional => {
                matches!(tag, "input" | "select" | "textarea") && !has("required")
            }
            PseudoClass::ReadWrite => is_read_write(tree, index),
            PseudoClass::ReadOnly => !is_read_write(tree, index),
            PseudoClass::PlaceholderShown => {
                ((tag == "input" && TEXT_INPUTS.contains(&input_type().as_str()))
                    || tag == "textarea")
                    && has("placeholder")
                    && tree.attribute(index, "value").is_none_or(str::is_empty)
            }
            PseudoClass::Default => {
                (matches!(tag, "button" | "input") && input_type() == "submit")
                    || (tag == "button" && !has("type"))
                    || (tag == "input" && has("checked"))
                    || (tag == "option" && has("selected"))
            }
            PseudoClass::Never => false,
            PseudoClass::Always => true,
        },
    }
}

fn is_read_write(tree: &ElementTree, index: usize) -> bool {
    let tag = tree.tag(index);
    let has = |name: &str| tree.attribute(index, name).is_some();
    let editable = match tag {
        "textarea" => true,
        "input" => TEXT_INPUTS.contains(
            &tree
                .attribute(index, "type")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
        ),
        _ => tree
            .attribute(index, "contenteditable")
            .is_some_and(|value| value.is_empty() || value.eq_ignore_ascii_case("true")),
    };
    editable && !has("readonly") && !has("disabled")
}

/// Whether `position`, counted from one, is `a`n+`b` for some n ≥ 0.
fn nth_matches(a: i32, b: i32, position: i32) -> bool {
    if a == 0 {
        return position == b;
    }
    let difference = position - b;
    difference % a == 0 && difference / a >= 0
}

// Parsing

/// A selector list, such as the prelude of a style rule. An invalid
/// selector makes the list invalid.
pub(crate) fn parse_selector_list(input: &mut Parser) -> ParseResult<Vec<Selector>> {
    input.parse_comma_separated(|input| parse_complex(input, false).map(|(_, selector)| selector))
}

/// A selector list in text.
pub(crate) fn parse_selectors(text: &str) -> Option<Vec<Selector>> {
    let mut input = Parser::new(text);
    input.parse_entirely(parse_selector_list).ok()
}

/// A list `:is()` and `:where()` take, which drops the selectors it can't
/// read rather than failing.
fn parse_forgiving_list(input: &mut Parser) -> ParseResult<Vec<Selector>> {
    Ok(input.parse_comma_separated_ignoring_errors(|input| {
        input.parse_entirely(|input| parse_complex(input, false).map(|(_, selector)| selector))
    }))
}

/// A complex selector, or with `relative` one that may start with a
/// combinator, as `:has(> img)` does, with that combinator.
fn parse_complex(input: &mut Parser, relative: bool) -> ParseResult<(Combinator, Selector)> {
    let mut compounds: Vec<Vec<Simple>> = Vec::new();
    let mut combinators = Vec::new();
    let mut leading: Option<Combinator> = None;
    let mut pending: Option<Combinator> = None;
    let mut pseudo_element = false;
    loop {
        // Whitespace between compounds is the descendant combinator, which
        // is what a compound without another combinator before it gets.
        loop {
            let state = input.state();
            if !matches!(input.next_including_whitespace(), Ok(Token::WhiteSpace(_))) {
                input.reset(&state);
                break;
            }
        }
        let state = input.state();
        let combinator = match input.next_including_whitespace() {
            Ok(Token::Delim('>')) => Some(Combinator::Child),
            Ok(Token::Delim('+')) => Some(Combinator::NextSibling),
            Ok(Token::Delim('~')) => Some(Combinator::SubsequentSibling),
            Ok(_) => {
                input.reset(&state);
                None
            }
            Err(_) => break,
        };
        if let Some(combinator) = combinator {
            if pending.is_some() {
                return invalid();
            }
            if compounds.is_empty() {
                if !relative || leading.is_some() {
                    return invalid();
                }
                leading = Some(combinator);
            } else {
                pending = Some(combinator);
            }
            continue;
        }
        if pseudo_element {
            // Nothing but pseudo-classes follow a pseudo-element.
            return invalid();
        }
        let (compound, selects_pseudo_element) = parse_compound(input)?;
        if compound.is_empty() && !selects_pseudo_element {
            return invalid();
        }
        if !compounds.is_empty() {
            combinators.push(pending.take().unwrap_or(Combinator::Descendant));
        }
        compounds.push(compound);
        pseudo_element = selects_pseudo_element;
    }
    if compounds.is_empty() || pending.is_some() {
        return invalid();
    }
    Ok((
        leading.unwrap_or(Combinator::Descendant),
        Selector {
            compounds,
            combinators,
            pseudo_element,
        },
    ))
}

/// A compound selector, up to the next whitespace or combinator, and
/// whether it ends in a pseudo-element.
fn parse_compound(input: &mut Parser) -> ParseResult<(Vec<Simple>, bool)> {
    let mut simples = Vec::new();
    let mut pseudo_element = false;
    let mut first = true;
    loop {
        let state = input.state();
        let token = match input.next_including_whitespace() {
            Ok(token) => token.clone(),
            Err(_) => break,
        };
        // Only pseudo-classes, such as `::before:hover`, follow a
        // pseudo-element.
        if pseudo_element
            && matches!(
                token,
                Token::Ident(_)
                    | Token::IDHash(_)
                    | Token::Delim('.' | '*')
                    | Token::SquareBracketBlock
            )
        {
            return invalid();
        }
        match token {
            Token::Ident(name) if first => simples.push(Simple::Type(name.to_ascii_lowercase())),
            Token::Delim('*') if first => {
                // A `*|` namespace prefix is read and dropped.
                if input.try_parse(|input| input.expect_delim('|')).is_ok() {
                    if let Ok(tag) = input.try_parse(|input| input.expect_ident_cloned()) {
                        simples.push(Simple::Type(tag.to_ascii_lowercase()));
                    } else {
                        input.expect_delim('*')?;
                        simples.push(Simple::Universal);
                    }
                } else {
                    simples.push(Simple::Universal);
                }
            }
            Token::IDHash(id) => simples.push(Simple::Id(id.to_string())),
            Token::Delim('.') => {
                let class = input.expect_ident_cloned()?;
                simples.push(Simple::Class(class.to_string()));
            }
            Token::SquareBracketBlock => {
                simples.push(input.parse_nested_block(parse_attribute)?);
            }
            Token::Colon => {
                let state = input.state();
                match input.next_including_whitespace()?.clone() {
                    Token::Colon => {
                        // A pseudo-element, which may take arguments, such
                        // as `::part(x)`.
                        match input.next_including_whitespace()?.clone() {
                            Token::Ident(_) => {}
                            Token::Function(_) => {
                                input.parse_nested_block(|input| {
                                    while input.next().is_ok() {}
                                    Ok::<_, ParseError<()>>(())
                                })?;
                            }
                            _ => return invalid(),
                        }
                        pseudo_element = true;
                    }
                    Token::Ident(name) => {
                        let name = name.to_ascii_lowercase();
                        if matches!(
                            name.as_str(),
                            "before" | "after" | "first-line" | "first-letter"
                        ) {
                            pseudo_element = true;
                        } else {
                            simples.extend(pseudo_class(&name)?);
                        }
                    }
                    Token::Function(name) => {
                        let name = name.to_ascii_lowercase();
                        let pseudo = input
                            .parse_nested_block(|input| functional_pseudo_class(&name, input))?;
                        simples.push(Simple::Pseudo(pseudo));
                    }
                    _ => {
                        input.reset(&state);
                        return invalid();
                    }
                }
            }
            _ => {
                input.reset(&state);
                break;
            }
        }
        first = false;
    }
    Ok((simples, pseudo_element))
}

fn parse_attribute(input: &mut Parser) -> ParseResult<Simple> {
    let mut name = input.expect_ident_cloned()?.to_ascii_lowercase();
    // `[ns|name]` drops its namespace.
    if input.try_parse(|input| input.expect_delim('|')).is_ok() {
        name = input.expect_ident_cloned()?.to_ascii_lowercase();
    }
    if input.is_exhausted() {
        return Ok(Simple::Attribute { name, test: None });
    }
    let operator = match input.next()?.clone() {
        Token::Delim('=') => Operator::Equals,
        Token::IncludeMatch => Operator::Includes,
        Token::DashMatch => Operator::DashMatch,
        Token::PrefixMatch => Operator::Prefix,
        Token::SuffixMatch => Operator::Suffix,
        Token::SubstringMatch => Operator::Substring,
        _ => return invalid(),
    };
    let value = input.expect_ident_or_string()?.to_string();
    let ignore_case = input
        .try_parse(|input| {
            let flag = input.expect_ident_cloned()?;
            if flag.eq_ignore_ascii_case("i") {
                Ok(true)
            } else if flag.eq_ignore_ascii_case("s") {
                Ok(false)
            } else {
                invalid()
            }
        })
        .unwrap_or(false);
    input.expect_exhausted()?;
    Ok(Simple::Attribute {
        name,
        test: Some(AttributeTest {
            operator,
            value,
            ignore_case,
        }),
    })
}

fn nth(a: i32, b: i32, of_type: bool, from_end: bool) -> Simple {
    Simple::Pseudo(PseudoClass::Nth {
        a,
        b,
        of_type,
        from_end,
        of: None,
    })
}

fn pseudo_class(name: &str) -> ParseResult<Vec<Simple>> {
    let pseudo = |pseudo: PseudoClass| Ok(vec![Simple::Pseudo(pseudo)]);
    match name {
        "root" | "scope" => pseudo(PseudoClass::Root),
        "empty" => pseudo(PseudoClass::Empty),
        "first-child" => Ok(vec![nth(0, 1, false, false)]),
        "last-child" => Ok(vec![nth(0, 1, false, true)]),
        "only-child" => Ok(vec![nth(0, 1, false, false), nth(0, 1, false, true)]),
        "first-of-type" => Ok(vec![nth(0, 1, true, false)]),
        "last-of-type" => Ok(vec![nth(0, 1, true, true)]),
        "only-of-type" => Ok(vec![nth(0, 1, true, false), nth(0, 1, true, true)]),
        "link" | "any-link" | "-webkit-any-link" | "-moz-any-link" => pseudo(PseudoClass::Link),
        "checked" => pseudo(PseudoClass::Checked),
        "disabled" => pseudo(PseudoClass::Disabled),
        "enabled" => pseudo(PseudoClass::Enabled),
        "required" => pseudo(PseudoClass::Required),
        "optional" => pseudo(PseudoClass::Optional),
        "read-only" | "-moz-read-only" => pseudo(PseudoClass::ReadOnly),
        "read-write" | "-moz-read-write" => pseudo(PseudoClass::ReadWrite),
        "placeholder-shown" | "-moz-placeholder-shown" => pseudo(PseudoClass::PlaceholderShown),
        "default" => pseudo(PseudoClass::Default),
        "defined" | "valid" | "in-range" | "ltr" => pseudo(PseudoClass::Always),
        "hover" | "active" | "focus" | "focus-visible" | "focus-within" | "visited" | "target"
        | "target-within" | "current" | "past" | "future" | "playing" | "paused" | "invalid"
        | "user-invalid" | "user-valid" | "out-of-range" | "indeterminate" | "autofill"
        | "-webkit-autofill" | "modal" | "popover-open" | "fullscreen" | "picture-in-picture"
        | "open" | "closed" | "blank" | "local-link" | "host" | "rtl" => pseudo(PseudoClass::Never),
        _ => invalid(),
    }
}

fn functional_pseudo_class(name: &str, input: &mut Parser) -> ParseResult<PseudoClass> {
    match name {
        "not" => Ok(PseudoClass::Not(parse_selector_list(input)?)),
        "is" | "matches" | "-webkit-any" | "-moz-any" => {
            Ok(PseudoClass::Is(parse_forgiving_list(input)?))
        }
        "where" => Ok(PseudoClass::Where(parse_forgiving_list(input)?)),
        "has" => {
            Ok(PseudoClass::Has(input.parse_comma_separated(|input| {
                parse_complex(input, true)
            })?))
        }
        "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type" => {
            let (a, b) = parse_nth(input)?;
            let of_type = name.ends_with("of-type");
            let of = if !of_type
                && input
                    .try_parse(|input| input.expect_ident_matching("of"))
                    .is_ok()
            {
                Some(parse_selector_list(input)?)
            } else {
                None
            };
            Ok(PseudoClass::Nth {
                a,
                b,
                of_type,
                from_end: name.contains("last"),
                of,
            })
        }
        "lang" => {
            while input.next().is_ok() {}
            Ok(PseudoClass::Always)
        }
        "dir" => {
            let direction = input.expect_ident_cloned()?;
            Ok(if direction.eq_ignore_ascii_case("rtl") {
                PseudoClass::Never
            } else {
                PseudoClass::Always
            })
        }
        "state" | "host" | "host-context" | "part" | "slotted" => {
            while input.next().is_ok() {}
            Ok(PseudoClass::Never)
        }
        _ => invalid(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `<html><body><nav><a href class="active">…</a><a>…</a></nav>
    /// <form><input type=submit><input type="TEXT" placeholder="x"></form>
    /// <p></p></body></html>`
    fn page() -> (ElementTree, Vec<usize>) {
        let mut tree = ElementTree::default();
        let attributes = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect()
        };
        let html = tree.add(None, "html", Vec::new());
        let body = tree.add(Some(html), "body", Vec::new());
        let nav = tree.add(Some(body), "nav", attributes(&[("id", "main")]));
        let first_link = tree.add(
            Some(nav),
            "a",
            attributes(&[("href", "/"), ("class", "button active")]),
        );
        tree.mark_text(first_link);
        let second_link = tree.add(Some(nav), "a", attributes(&[("lang", "en-US")]));
        tree.mark_text(second_link);
        let form = tree.add(Some(body), "form", Vec::new());
        let submit = tree.add(Some(form), "input", attributes(&[("type", "submit")]));
        let text = tree.add(
            Some(form),
            "INPUT",
            attributes(&[("type", "TEXT"), ("placeholder", "Name"), ("required", "")]),
        );
        let paragraph = tree.add(Some(body), "p", Vec::new());
        (
            tree,
            vec![
                html,
                body,
                nav,
                first_link,
                second_link,
                form,
                submit,
                text,
                paragraph,
            ],
        )
    }

    fn matching(selector: &str) -> Vec<usize> {
        let (tree, _) = page();
        let selectors = parse_selectors(selector).unwrap_or_else(|| panic!("{selector} parses"));
        (0..tree.elements.len())
            .filter(|index| {
                selectors
                    .iter()
                    .any(|selector| selector.matches(&tree, *index))
            })
            .collect()
    }

    fn specificity(selector: &str) -> Specificity {
        parse_selectors(selector)
            .and_then(|selectors| selectors.first().map(Selector::specificity))
            .unwrap_or((99, 99, 99))
    }

    #[test]
    fn test_parsing_and_specificity() {
        assert_eq!(specificity("*"), (0, 0, 0));
        assert_eq!(specificity("li"), (0, 0, 1));
        assert_eq!(specificity("ul li"), (0, 0, 2));
        assert_eq!(specificity("ul ol+li"), (0, 0, 3));
        assert_eq!(specificity("h1 + *[rel=up]"), (0, 1, 1));
        assert_eq!(specificity("ul ol li.red"), (0, 1, 3));
        assert_eq!(specificity("li.red.level"), (0, 2, 1));
        assert_eq!(specificity("#x34y"), (1, 0, 0));
        assert_eq!(specificity("#s12:not(FOO)"), (1, 0, 1));
        assert_eq!(specificity(".foo :is(.bar, #baz)"), (1, 1, 0));
        assert_eq!(specificity(":where(#a, .b) p"), (0, 0, 1));
        assert_eq!(specificity(":nth-child(2n+1 of .x)"), (0, 2, 0));
        assert_eq!(specificity("a::before"), (0, 0, 2));
        assert_eq!(specificity("a:has(> img)"), (0, 0, 2));
        assert!(parse_selectors("a:unknown-thing").is_none());
        assert!(parse_selectors("a >").is_none());
        assert!(parse_selectors("> a").is_none());
        assert!(parse_selectors("::before.x").is_none());
        // `:is()` forgives what it can't read.
        assert!(parse_selectors(":is(a, :unknown-thing)").is_some());
    }

    #[test]
    fn test_matching() {
        let (_, indices) = page();
        let &[
            html,
            body,
            nav,
            first_link,
            second_link,
            form,
            submit,
            text,
            paragraph,
        ] = indices.as_slice()
        else {
            panic!("the page has nine elements");
        };
        assert_eq!(matching("html > body"), [body]);
        assert_eq!(matching("a"), [first_link, second_link]);
        assert_eq!(matching("A.ACTIVE"), Vec::<usize>::new());
        assert_eq!(matching("a.active.button"), [first_link]);
        assert_eq!(matching("#main > a"), [first_link, second_link]);
        assert_eq!(matching("body > *"), [nav, form, paragraph]);
        assert_eq!(matching("html a"), [first_link, second_link]);
        assert_eq!(matching("nav + form"), [form]);
        assert_eq!(matching("nav ~ p"), [paragraph]);
        assert_eq!(matching("a + a"), [second_link]);
        assert_eq!(matching(":root"), [html]);
        assert_eq!(matching("a:first-child"), [first_link]);
        assert_eq!(matching("a:last-child"), [second_link]);
        assert_eq!(matching("input:nth-of-type(2)"), [text]);
        assert_eq!(matching("body > :nth-child(2n+1)"), [nav, paragraph]);
        assert_eq!(matching(":nth-child(1 of .active)"), [first_link]);
        assert_eq!(
            matching(":nth-last-child(1)"),
            [html, body, second_link, text, paragraph]
        );
        assert_eq!(matching("p:empty, a:empty"), [paragraph]);
        assert_eq!(matching(":link"), [first_link]);
        assert_eq!(matching("a:hover"), Vec::<usize>::new());
        assert_eq!(matching("a::before"), Vec::<usize>::new());
        assert_eq!(matching("[href]"), [first_link]);
        assert_eq!(matching("[class~=active]"), [first_link]);
        assert_eq!(matching("[class^=but]"), [first_link]);
        assert_eq!(matching("[class$=ive]"), [first_link]);
        assert_eq!(matching("[class*=on]"), [first_link]);
        assert_eq!(matching("[lang|=en]"), [second_link]);
        assert_eq!(matching("[class=\"BUTTON ACTIVE\" i]"), [first_link]);
        assert_eq!(matching("input[type=\"text\"]"), [text]);
        assert_eq!(matching("input[type=submit]"), [submit]);
        assert_eq!(
            matching(":not(a, input, html, body)"),
            [nav, form, paragraph]
        );
        assert_eq!(
            matching(":is(nav, form) > :first-child"),
            [first_link, submit]
        );
        assert_eq!(matching(":where(form) :required"), [text]);
        assert_eq!(matching("input:optional"), [submit]);
        assert_eq!(matching(":placeholder-shown"), [text]);
        assert_eq!(matching("input:read-write"), [text]);
        assert_eq!(matching("form :default"), [submit]);
        assert_eq!(matching("form:has(> input[type=submit])"), [form]);
        assert_eq!(matching("body:has(.active)"), [body]);
        assert_eq!(matching("nav:has(+ form)"), [nav]);
        assert_eq!(matching("nav:has(~ p)"), [nav]);
        assert_eq!(matching("form:has(.active)"), Vec::<usize>::new());
        assert_eq!(matching("input:enabled"), [submit, text]);
    }
}
