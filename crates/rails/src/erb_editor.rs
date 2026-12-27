//! A designer of Rails views (`.html.erb`), in the manner of RAD tools: a
//! palette of components, a wireframe of the view to select them in and
//! drag them onto, and an inspector of the selected element's properties.
//!
//! Herb parses the view. Every change is an edit of the view's code where
//! the change is, so the rest of its formatting stays as it was, and undo
//! and the code view follow along.

use std::{cell::Cell, collections::HashSet, ops::Range, path::PathBuf, rc::Rc};

use util::collections::FxHashMap as HashMap;

use anyhow::Result;
use editor::{Editor, SelectionEffects, scroll::Autoscroll};
use gpui::{
    Action as _, Anchor, AnyElement, App, ClickEvent, Context, DefiniteLength, DismissEvent, Div,
    DragMoveEvent, Entity, EntityId, EventEmitter, FocusHandle, Focusable, Font, FontWeight, Hsla,
    KeyContext, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Render, ScrollHandle,
    SharedString, Subscription, Task, WeakEntity, Window, actions, anchored, canvas, deferred, px,
    relative,
};
use herb::{
    AnyNode, Location, Token,
    nodes::{ERBEndNode, HTMLElementNode},
    union_types::{
        ERBElseNodeOrERBIfNode,
        ERBEndNodeOrHTMLCloseTagNodeOrHTMLOmittedCloseTagNodeOrHTMLVirtualCloseTagNode,
        ERBOpenTagNodeOrHTMLConditionalOpenTagNodeOrHTMLOpenTagNode,
    },
};
use language::{Buffer, BufferEvent, HighlightedText, Point};
use project::Project;
use ui::{
    Checkbox, ContextMenu, PopoverMenu, Switch, ToggleState, Tooltip, WithScrollbar as _,
    prelude::*,
};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use visual_editor::VisualEditorProvider;
use workspace::{
    ItemHandle, OpenOptions, ToolbarItemLocation, Workspace,
    item::{Item, ItemEvent, SaveOptions},
};

use crate::{
    controller_action::{self, ActionLocation},
    css,
    locale_editor::humanize,
    project_facts::{camelize, singularize},
    property_catalog::{self as catalog, Def, Kind},
    ruby_calls_editor::split_argument_ranges,
    schema_editor::unquote,
    settings_layout::redraw_on_edit,
    validation_dialog::ruby_string,
};

// The view, as Herb reads it

/// A part of the view: an element, text, or an ERB tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Node {
    pub(crate) kind: NodeKind,
    /// Where it is in the view.
    pub(crate) range: Range<usize>,
    /// Where its content is, between its opening and closing tags, or `None`
    /// when it can't hold other nodes, as a void element can't.
    pub(crate) inner: Option<Range<usize>>,
    pub(crate) children: Vec<Node>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NodeKind {
    Element {
        tag: String,
        attributes: Vec<Attribute>,
        /// Where its opening tag ends, after its `>`.
        open_tag_end: usize,
    },
    /// Text, with its runs of whitespace as single spaces.
    Text(String),
    /// `<%= … %>`
    Output(Ruby),
    /// `<% … %>`
    Code(Ruby),
    /// `<%# … %>`, `<!-- … -->` or `<!DOCTYPE …>`, as written.
    Comment(String),
    /// An ERB tag with a body up to its `<% end %>`, such as `<% if … %>` or
    /// `<%= form_with … do |form| %>`.
    Block { ruby: Ruby, output: bool },
    /// A clause of a block, such as `<% else %>`, with the nodes up to the
    /// next clause or the block's end.
    Branch(Ruby),
}

/// The Ruby of an ERB tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ruby {
    /// The code between the tag's delimiters, trimmed.
    pub(crate) code: String,
    /// Where `code` is in the view.
    pub(crate) range: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Attribute {
    pub(crate) name: String,
    /// What's between its quotes, as written, or `None` when it has no value,
    /// as `required` has none.
    pub(crate) value: Option<String>,
    pub(crate) range: Range<usize>,
}

impl Node {
    /// The element's tag in lowercase, for an element.
    pub(crate) fn tag(&self) -> Option<String> {
        match &self.kind {
            NodeKind::Element { tag, .. } => Some(tag.to_ascii_lowercase()),
            _ => None,
        }
    }

    pub(crate) fn attribute(&self, name: &str) -> Option<&Attribute> {
        match &self.kind {
            NodeKind::Element { attributes, .. } => attributes
                .iter()
                .find(|attribute| attribute.name.eq_ignore_ascii_case(name)),
            _ => None,
        }
    }

    pub(crate) fn ruby(&self) -> Option<&Ruby> {
        match &self.kind {
            NodeKind::Output(ruby) | NodeKind::Code(ruby) | NodeKind::Branch(ruby) => Some(ruby),
            NodeKind::Block { ruby, .. } => Some(ruby),
            _ => None,
        }
    }

    /// The helper the node's Ruby calls, such as `link_to`, for an ERB tag.
    pub(crate) fn helper(&self) -> Option<HelperCall> {
        helper_call(self.ruby()?)
    }

    /// Whether it can be moved, duplicated and deleted by itself: anything
    /// but a block's clause, which belongs to its block.
    pub(crate) fn stands_alone(&self) -> bool {
        !matches!(self.kind, NodeKind::Branch(_))
    }
}

/// The nodes of the view `text`, or why Herb can't read it.
pub(crate) fn parse_view(text: &str) -> Result<Vec<Node>, String> {
    let result = herb::parse(text)?;
    if let Some(error) = result.recursive_errors().first() {
        return Err(format!(
            "{} (line {})",
            error.message(),
            error.location().start.line
        ));
    }
    Ok(Converter::new(text).nodes(&result.value.children))
}

/// The node starting at `start`, among `nodes` and their descendants.
pub(crate) fn node_at(nodes: &[Node], start: usize) -> Option<&Node> {
    ancestry(nodes, start).last().copied()
}

/// The node starting at `start` and the nodes it is in, outermost first.
pub(crate) fn ancestry(nodes: &[Node], start: usize) -> Vec<&Node> {
    let mut path = Vec::new();
    let mut level = nodes;
    while let Some(node) = level
        .iter()
        .find(|node| node.range.start <= start && start < node.range.end.max(node.range.start + 1))
    {
        path.push(node);
        if node.range.start == start
            && !node.children.iter().any(|child| child.range.start == start)
        {
            return path;
        }
        level = &node.children;
    }
    Vec::new()
}

/// Turns Herb's tree into [`Node`]s, with Herb's lines and columns as
/// offsets in the view.
struct Converter<'a> {
    text: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> Converter<'a> {
    fn new(text: &'a str) -> Self {
        let line_starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(index, _)| index + 1))
            .collect();
        Self { text, line_starts }
    }

    /// Where a position Herb gives is in the text. Herb counts lines from
    /// one and columns in characters from zero.
    fn offset(&self, position: herb::Position) -> usize {
        let Some(line_start) = (position.line as usize)
            .checked_sub(1)
            .and_then(|line| self.line_starts.get(line))
        else {
            return self.text.len();
        };
        let line = &self.text[*line_start..];
        line.char_indices()
            .nth(position.column as usize)
            .map_or(self.text.len(), |(index, _)| line_start + index)
    }

    fn range(&self, location: &Location) -> Range<usize> {
        self.offset(location.start)..self.offset(location.end)
    }

    fn source(&self, location: &Location) -> String {
        self.text
            .get(self.range(location))
            .unwrap_or_default()
            .to_string()
    }

    fn nodes(&self, nodes: &[AnyNode]) -> Vec<Node> {
        nodes.iter().filter_map(|node| self.node(node)).collect()
    }

    fn node(&self, node: &AnyNode) -> Option<Node> {
        match node {
            AnyNode::HTMLElementNode(element) => Some(self.element(element)),
            AnyNode::HTMLTextNode(text) => self.text_node(&text.location),
            AnyNode::LiteralNode(literal) => self.text_node(&literal.location),
            AnyNode::WhitespaceNode(_) => None,
            AnyNode::ERBContentNode(erb) => Some(self.erb_tag(
                &erb.tag_opening,
                &erb.content,
                &erb.tag_closing,
                &erb.location,
            )),
            AnyNode::ERBYieldNode(erb) => Some(self.erb_tag(
                &erb.tag_opening,
                &erb.content,
                &erb.tag_closing,
                &erb.location,
            )),
            AnyNode::ERBRenderNode(erb) if erb.end_node.is_none() => Some(self.erb_tag(
                &erb.tag_opening,
                &erb.content,
                &erb.tag_closing,
                &erb.location,
            )),
            AnyNode::ERBRenderNode(erb) => {
                let mut clauses = self.rescue_clauses(erb.rescue_clause.as_deref());
                clauses.extend(erb.else_clause.as_deref().map(|clause| {
                    Clause::new(
                        &clause.tag_opening,
                        &clause.content,
                        &clause.tag_closing,
                        &clause.statements,
                    )
                }));
                clauses.extend(erb.ensure_clause.as_deref().map(|clause| {
                    Clause::new(
                        &clause.tag_opening,
                        &clause.content,
                        &clause.tag_closing,
                        &clause.statements,
                    )
                }));
                Some(self.block(
                    &erb.location,
                    Clause::new(&erb.tag_opening, &erb.content, &erb.tag_closing, &erb.body),
                    clauses,
                    erb.end_node.as_deref(),
                ))
            }
            AnyNode::ERBIfNode(erb) => {
                let mut clauses = Vec::new();
                let mut subsequent = erb.subsequent.as_ref();
                while let Some(next) = subsequent {
                    match next {
                        ERBElseNodeOrERBIfNode::ERBIfNode(elsif) => {
                            clauses.push(Clause::new(
                                &elsif.tag_opening,
                                &elsif.content,
                                &elsif.tag_closing,
                                &elsif.statements,
                            ));
                            subsequent = elsif.subsequent.as_ref();
                        }
                        ERBElseNodeOrERBIfNode::ERBElseNode(clause) => {
                            clauses.push(Clause::new(
                                &clause.tag_opening,
                                &clause.content,
                                &clause.tag_closing,
                                &clause.statements,
                            ));
                            subsequent = None;
                        }
                    }
                }
                Some(self.block(
                    &erb.location,
                    Clause::new(
                        &erb.tag_opening,
                        &erb.content,
                        &erb.tag_closing,
                        &erb.statements,
                    ),
                    clauses,
                    erb.end_node.as_deref(),
                ))
            }
            AnyNode::ERBUnlessNode(erb) => Some(
                self.block(
                    &erb.location,
                    Clause::new(
                        &erb.tag_opening,
                        &erb.content,
                        &erb.tag_closing,
                        &erb.statements,
                    ),
                    erb.else_clause
                        .as_deref()
                        .map(|clause| {
                            Clause::new(
                                &clause.tag_opening,
                                &clause.content,
                                &clause.tag_closing,
                                &clause.statements,
                            )
                        })
                        .into_iter()
                        .collect(),
                    erb.end_node.as_deref(),
                ),
            ),
            AnyNode::ERBBlockNode(erb) => {
                let mut clauses = self.rescue_clauses(erb.rescue_clause.as_deref());
                clauses.extend(erb.else_clause.as_deref().map(|clause| {
                    Clause::new(
                        &clause.tag_opening,
                        &clause.content,
                        &clause.tag_closing,
                        &clause.statements,
                    )
                }));
                clauses.extend(erb.ensure_clause.as_deref().map(|clause| {
                    Clause::new(
                        &clause.tag_opening,
                        &clause.content,
                        &clause.tag_closing,
                        &clause.statements,
                    )
                }));
                Some(self.block(
                    &erb.location,
                    Clause::new(&erb.tag_opening, &erb.content, &erb.tag_closing, &erb.body),
                    clauses,
                    erb.end_node.as_deref(),
                ))
            }
            AnyNode::ERBIterationBlockNode(erb) => {
                let mut clauses = self.rescue_clauses(erb.rescue_clause.as_deref());
                clauses.extend(erb.else_clause.as_deref().map(|clause| {
                    Clause::new(
                        &clause.tag_opening,
                        &clause.content,
                        &clause.tag_closing,
                        &clause.statements,
                    )
                }));
                clauses.extend(erb.ensure_clause.as_deref().map(|clause| {
                    Clause::new(
                        &clause.tag_opening,
                        &clause.content,
                        &clause.tag_closing,
                        &clause.statements,
                    )
                }));
                Some(self.block(
                    &erb.location,
                    Clause::new(&erb.tag_opening, &erb.content, &erb.tag_closing, &erb.body),
                    clauses,
                    erb.end_node.as_deref(),
                ))
            }
            AnyNode::ERBBeginNode(erb) => {
                let mut clauses = self.rescue_clauses(erb.rescue_clause.as_deref());
                clauses.extend(erb.else_clause.as_deref().map(|clause| {
                    Clause::new(
                        &clause.tag_opening,
                        &clause.content,
                        &clause.tag_closing,
                        &clause.statements,
                    )
                }));
                clauses.extend(erb.ensure_clause.as_deref().map(|clause| {
                    Clause::new(
                        &clause.tag_opening,
                        &clause.content,
                        &clause.tag_closing,
                        &clause.statements,
                    )
                }));
                Some(self.block(
                    &erb.location,
                    Clause::new(
                        &erb.tag_opening,
                        &erb.content,
                        &erb.tag_closing,
                        &erb.statements,
                    ),
                    clauses,
                    erb.end_node.as_deref(),
                ))
            }
            AnyNode::ERBWhileNode(erb) => Some(self.block(
                &erb.location,
                Clause::new(
                    &erb.tag_opening,
                    &erb.content,
                    &erb.tag_closing,
                    &erb.statements,
                ),
                Vec::new(),
                erb.end_node.as_deref(),
            )),
            AnyNode::ERBUntilNode(erb) => Some(self.block(
                &erb.location,
                Clause::new(
                    &erb.tag_opening,
                    &erb.content,
                    &erb.tag_closing,
                    &erb.statements,
                ),
                Vec::new(),
                erb.end_node.as_deref(),
            )),
            AnyNode::ERBForNode(erb) => Some(self.block(
                &erb.location,
                Clause::new(
                    &erb.tag_opening,
                    &erb.content,
                    &erb.tag_closing,
                    &erb.statements,
                ),
                Vec::new(),
                erb.end_node.as_deref(),
            )),
            AnyNode::ERBCaseNode(erb) => {
                let mut clauses = erb
                    .conditions
                    .iter()
                    .filter_map(|condition| match condition {
                        AnyNode::ERBWhenNode(when) => Some(Clause::new(
                            &when.tag_opening,
                            &when.content,
                            &when.tag_closing,
                            &when.statements,
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                clauses.extend(erb.else_clause.as_deref().map(|clause| {
                    Clause::new(
                        &clause.tag_opening,
                        &clause.content,
                        &clause.tag_closing,
                        &clause.statements,
                    )
                }));
                let mut node = self.block(
                    &erb.location,
                    Clause::new(
                        &erb.tag_opening,
                        &erb.content,
                        &erb.tag_closing,
                        &erb.children,
                    ),
                    clauses,
                    erb.end_node.as_deref(),
                );
                // What goes in a case is a `when`, not a node.
                node.inner = None;
                Some(node)
            }
            AnyNode::ERBCaseMatchNode(erb) => {
                let mut clauses = erb
                    .conditions
                    .iter()
                    .filter_map(|condition| match condition {
                        AnyNode::ERBInNode(clause) => Some(Clause::new(
                            &clause.tag_opening,
                            &clause.content,
                            &clause.tag_closing,
                            &clause.statements,
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                clauses.extend(erb.else_clause.as_deref().map(|clause| {
                    Clause::new(
                        &clause.tag_opening,
                        &clause.content,
                        &clause.tag_closing,
                        &clause.statements,
                    )
                }));
                let mut node = self.block(
                    &erb.location,
                    Clause::new(
                        &erb.tag_opening,
                        &erb.content,
                        &erb.tag_closing,
                        &erb.children,
                    ),
                    clauses,
                    erb.end_node.as_deref(),
                );
                node.inner = None;
                Some(node)
            }
            other => {
                let location = other.location();
                let range = self.range(location);
                if range.is_empty() {
                    return None;
                }
                Some(Node {
                    kind: NodeKind::Comment(self.source(location)),
                    range,
                    inner: None,
                    children: Vec::new(),
                })
            }
        }
    }

    fn rescue_clauses<'b>(
        &self,
        mut rescue: Option<&'b herb::nodes::ERBRescueNode>,
    ) -> Vec<Clause<'b>> {
        let mut clauses = Vec::new();
        while let Some(clause) = rescue {
            clauses.push(Clause::new(
                &clause.tag_opening,
                &clause.content,
                &clause.tag_closing,
                &clause.statements,
            ));
            rescue = clause.subsequent.as_deref();
        }
        clauses
    }

    fn text_node(&self, location: &Location) -> Option<Node> {
        let range = self.range(location);
        let source = self.text.get(range.clone())?;
        let trimmed = source.trim();
        if trimmed.is_empty() {
            return None;
        }
        let start = range.start + (source.len() - source.trim_start().len());
        Some(Node {
            kind: NodeKind::Text(trimmed.split_whitespace().collect::<Vec<_>>().join(" ")),
            range: start..start + trimmed.len(),
            inner: None,
            children: Vec::new(),
        })
    }

    fn token_range(&self, token: &Option<Token>) -> Option<Range<usize>> {
        token.as_ref().map(|token| self.range(&token.location))
    }

    /// The trimmed Ruby of an ERB tag, from its content token.
    fn ruby(&self, content: &Option<Token>, fallback: usize) -> Ruby {
        let range = self.token_range(content).unwrap_or(fallback..fallback);
        let source = self.text.get(range.clone()).unwrap_or_default();
        let start = range.start + (source.len() - source.trim_start().len());
        let code = source.trim().to_string();
        Ruby {
            range: start..start + code.len(),
            code,
        }
    }

    fn erb_tag(
        &self,
        opening: &Option<Token>,
        content: &Option<Token>,
        closing: &Option<Token>,
        location: &Location,
    ) -> Node {
        let range = self.range(location);
        let opening = opening
            .as_ref()
            .map(|token| token.value.as_str())
            .unwrap_or("<%");
        let kind = if opening.starts_with("<%#") {
            NodeKind::Comment(self.source(location))
        } else {
            let mut ruby = self.ruby(content, range.start);
            if ruby.range.start == range.start {
                // Without a content token, the code is what's between the
                // delimiters.
                let end = self
                    .token_range(closing)
                    .map_or(range.end, |closing| closing.start);
                let start = (range.start + opening.len()).min(end);
                let source = self.text.get(start..end).unwrap_or_default();
                let leading = source.len() - source.trim_start().len();
                ruby = Ruby {
                    code: source.trim().to_string(),
                    range: start + leading..start + leading + source.trim().len(),
                };
            }
            if opening.starts_with("<%=") {
                NodeKind::Output(ruby)
            } else {
                NodeKind::Code(ruby)
            }
        };
        Node {
            kind,
            range,
            inner: None,
            children: Vec::new(),
        }
    }

    fn block(
        &self,
        location: &Location,
        head: Clause,
        mut clauses: Vec<Clause>,
        end: Option<&ERBEndNode>,
    ) -> Node {
        let range = self.range(location);
        let end_start = end.map_or(range.end, |end| self.range(&end.location).start);
        let head_end = self
            .token_range(head.closing)
            .map_or(range.start, |closing| closing.end);
        clauses.sort_by_key(|clause| self.token_range(clause.opening).map(|range| range.start));
        let clause_starts = clauses
            .iter()
            .map(|clause| {
                self.token_range(clause.opening)
                    .map_or(end_start, |range| range.start)
            })
            .collect::<Vec<_>>();
        let mut children = self.nodes(head.statements);
        for (index, clause) in clauses.iter().enumerate() {
            let start = clause_starts.get(index).copied().unwrap_or(end_start);
            let branch_end = clause_starts.get(index + 1).copied().unwrap_or(end_start);
            let tag_end = self
                .token_range(clause.closing)
                .map_or(start, |closing| closing.end);
            children.push(Node {
                kind: NodeKind::Branch(self.ruby(clause.content, start)),
                range: start..branch_end,
                inner: Some(tag_end.min(branch_end)..branch_end),
                children: self.nodes(clause.statements),
            });
        }
        let inner_end = clause_starts.first().copied().unwrap_or(end_start);
        let opening = head
            .opening
            .as_ref()
            .map(|token| token.value.as_str())
            .unwrap_or("<%");
        Node {
            kind: NodeKind::Block {
                ruby: self.ruby(head.content, range.start),
                output: opening.starts_with("<%="),
            },
            range,
            inner: Some(head_end.min(inner_end)..inner_end),
            children,
        }
    }

    fn element(&self, element: &HTMLElementNode) -> Node {
        let range = self.range(&element.location);
        let mut tag = element
            .tag_name
            .as_ref()
            .map(|token| token.value.clone())
            .unwrap_or_default();
        let mut attributes = Vec::new();
        let mut open_tag_end = range.start;
        if let Some(open_tag) = &element.open_tag {
            let location = match open_tag {
                ERBOpenTagNodeOrHTMLConditionalOpenTagNodeOrHTMLOpenTagNode::HTMLOpenTagNode(open) => {
                    attributes = open
                        .children
                        .iter()
                        .filter_map(|child| match child {
                            AnyNode::HTMLAttributeNode(attribute) => {
                                Some(self.attribute(attribute))
                            }
                            _ => None,
                        })
                        .collect();
                    if tag.is_empty()
                        && let Some(name) = &open.tag_name
                    {
                        tag = name.value.clone();
                    }
                    &open.location
                }
                ERBOpenTagNodeOrHTMLConditionalOpenTagNodeOrHTMLOpenTagNode::HTMLConditionalOpenTagNode(open) => {
                    &open.location
                }
                ERBOpenTagNodeOrHTMLConditionalOpenTagNodeOrHTMLOpenTagNode::ERBOpenTagNode(open) => {
                    &open.location
                }
            };
            open_tag_end = self.range(location).end;
        }
        let inner = if element.is_void {
            None
        } else {
            let inner_end = match &element.close_tag {
                Some(ERBEndNodeOrHTMLCloseTagNodeOrHTMLOmittedCloseTagNodeOrHTMLVirtualCloseTagNode::HTMLCloseTagNode(close)) => {
                    self.range(&close.location).start
                }
                Some(ERBEndNodeOrHTMLCloseTagNodeOrHTMLOmittedCloseTagNodeOrHTMLVirtualCloseTagNode::ERBEndNode(close)) => {
                    self.range(&close.location).start
                }
                _ => range.end,
            };
            Some(open_tag_end.min(inner_end)..inner_end)
        };
        Node {
            kind: NodeKind::Element {
                tag,
                attributes,
                open_tag_end,
            },
            range,
            inner,
            children: self.nodes(&element.body),
        }
    }

    fn attribute(&self, attribute: &herb::nodes::HTMLAttributeNode) -> Attribute {
        let name = attribute
            .name
            .as_ref()
            .map(|name| self.source(&name.location))
            .unwrap_or_default();
        let value =
            attribute
                .value
                .as_ref()
                .map(|value| match (&value.open_quote, &value.close_quote) {
                    (Some(open), Some(close)) if value.quoted => {
                        let start = self.range(&open.location).end;
                        let end = self.range(&close.location).start;
                        self.text.get(start..end).unwrap_or_default().to_string()
                    }
                    _ => self.source(&value.location),
                });
        Attribute {
            name,
            value,
            range: self.range(&attribute.location),
        }
    }
}

/// An ERB tag that opens a block or one of its clauses, with the nodes up to
/// the next.
struct Clause<'a> {
    opening: &'a Option<Token>,
    content: &'a Option<Token>,
    closing: &'a Option<Token>,
    statements: &'a [AnyNode],
}

impl<'a> Clause<'a> {
    fn new(
        opening: &'a Option<Token>,
        content: &'a Option<Token>,
        closing: &'a Option<Token>,
        statements: &'a [AnyNode],
    ) -> Self {
        Self {
            opening,
            content,
            closing,
            statements,
        }
    }
}

// Rails helpers

/// A call of a helper, such as `link_to "Home", root_path, class: "nav"` or
/// `form.text_field :name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HelperCall {
    /// What it's called on, such as the form builder `form`.
    pub(crate) receiver: Option<String>,
    pub(crate) name: String,
    pub(crate) arguments: Vec<Argument>,
    /// Where the name ends in the view.
    pub(crate) name_end: usize,
    /// Where a new last argument goes in the view.
    pub(crate) append_at: usize,
    pub(crate) parenthesized: bool,
    /// The block's variable, `form` for `do |form|`.
    pub(crate) block_variable: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Argument {
    /// Its key, for a keyword argument such as `class: "nav"`.
    pub(crate) key: Option<String>,
    /// Its value, without its key.
    pub(crate) value: String,
    /// Where the whole argument is in the view.
    pub(crate) range: Range<usize>,
    /// Where its value is in the view.
    pub(crate) value_range: Range<usize>,
}

impl HelperCall {
    pub(crate) fn positional(&self) -> impl Iterator<Item = &Argument> {
        self.arguments
            .iter()
            .filter(|argument| argument.key.is_none())
    }

    pub(crate) fn keyword(&self, key: &str) -> Option<&Argument> {
        self.arguments
            .iter()
            .find(|argument| argument.key.as_deref() == Some(key))
    }

    /// The `index`th positional argument as text, when it's a string literal.
    pub(crate) fn string(&self, index: usize) -> Option<String> {
        unquote(&self.positional().nth(index)?.value)
    }

    /// The `index`th positional argument as written.
    pub(crate) fn positional_code(&self, index: usize) -> Option<&str> {
        Some(self.positional().nth(index)?.value.as_str())
    }

    pub(crate) fn spec(&self) -> Option<&'static HelperSpec> {
        HELPERS
            .iter()
            .find(|spec| spec.name == self.name && spec.form_builder == self.receiver.is_some())
    }
}

fn identifier_end(code: &str, start: usize) -> Option<usize> {
    let rest = code.get(start..)?;
    let mut characters = rest.char_indices();
    let (_, first) = characters.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut end = rest.len();
    for (index, character) in characters {
        if character == '?' || character == '!' {
            end = index + 1;
            break;
        }
        if !(character.is_ascii_alphanumeric() || character == '_') {
            end = index;
            break;
        }
    }
    Some(start + end)
}

/// The helper `ruby` calls, when it's a call of a method by name with
/// arguments, as `link_to "Home", root_path` is.
pub(crate) fn helper_call(ruby: &Ruby) -> Option<HelperCall> {
    let code = ruby.code.as_str();
    let base = ruby.range.start;
    // A block's `do |form|` isn't one of the call's arguments.
    let (call, block_variable) = match code.rfind(" do") {
        Some(index)
            if code[index + 3..].trim().is_empty()
                || (code[index + 3..].trim().starts_with('|')
                    && code[index + 3..].trim().ends_with('|')) =>
        {
            let parameters = code[index + 3..].trim().trim_matches('|');
            let variable = parameters
                .split(',')
                .next()
                .map(str::trim)
                .filter(|variable| !variable.is_empty())
                .map(str::to_string);
            (&code[..index], variable)
        }
        _ => (code, None),
    };
    let mut name_start = 0;
    let mut name_end = identifier_end(call, 0)?;
    let mut receiver = None;
    if call[name_end..].starts_with('.') {
        receiver = Some(call[..name_end].to_string());
        name_start = name_end + 1;
        name_end = identifier_end(call, name_start)?;
    }
    let name = call[name_start..name_end].to_string();
    let rest = &call[name_end..];
    let (arguments_start, arguments_end, parenthesized) = if rest.starts_with('(') {
        let close = matching_parenthesis(call, name_end)?;
        if !call[close + 1..].trim().is_empty() {
            return None;
        }
        (name_end + 1, close, true)
    } else if rest.is_empty() {
        (name_end, name_end, false)
    } else if rest.starts_with(char::is_whitespace) {
        (name_end, call.len(), false)
    } else {
        return None;
    };
    let arguments_code = &call[arguments_start..arguments_end];
    let arguments = split_argument_ranges(arguments_code)
        .into_iter()
        .filter(|range| !range.is_empty())
        .map(|range| {
            let argument = &arguments_code[range.clone()];
            let start = arguments_start + range.start;
            let (key, value_offset) = argument_key(argument).unzip();
            let value_offset = value_offset.unwrap_or(0);
            Argument {
                key,
                value: argument[value_offset..].to_string(),
                range: base + start..base + start + argument.len(),
                value_range: base + start + value_offset..base + start + argument.len(),
            }
        })
        .collect::<Vec<_>>();
    let append_at = if parenthesized {
        arguments
            .last()
            .map_or(base + arguments_end, |argument| argument.range.end)
    } else {
        arguments
            .last()
            .map_or(base + name_end, |argument| argument.range.end)
    };
    Some(HelperCall {
        receiver,
        name,
        arguments,
        name_end: base + name_end,
        append_at,
        parenthesized,
        block_variable,
    })
}

/// Where the parenthesis that closes the one at `open` in `code` is.
fn matching_parenthesis(code: &str, open: usize) -> Option<usize> {
    let mut depth = 0;
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in code.get(open..)?.char_indices() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some(_) if character == '\\' => escaped = true,
            Some(close) if character == close => quote = None,
            Some(_) => {}
            None => match character {
                '"' | '\'' => quote = Some(character),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(open + index);
                    }
                }
                _ => {}
            },
        }
    }
    None
}

/// The key of a keyword argument, as `class` for `class: "nav"` or
/// `data-turbo` for `"data-turbo": true`, and where its value starts.
fn argument_key(argument: &str) -> Option<(String, usize)> {
    let (key, after_key) = if let Some(rest) = argument.strip_prefix('"') {
        let close = rest.find('"')?;
        (rest[..close].to_string(), close + 2)
    } else {
        let end = identifier_end(argument, 0)?;
        (argument[..end].to_string(), end)
    };
    let rest = argument.get(after_key..)?;
    let after_colon = rest.strip_prefix(':')?;
    // `Foo::Bar` and `a ? b : c` aren't keys.
    if !after_colon.starts_with(char::is_whitespace) {
        return None;
    }
    let value_start = after_key + 1 + (after_colon.len() - after_colon.trim_start().len());
    Some((key, value_start))
}

/// How the wireframe draws a helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Look {
    Link,
    Button,
    TextField,
    TextArea,
    CheckBox,
    Select,
    Label,
    Image,
    Container,
    Render,
}

/// A helper the inspector and the wireframe know, with what its positional
/// arguments mean.
pub(crate) struct HelperSpec {
    pub(crate) name: &'static str,
    /// Whether it's a method of a form builder, as `form.text_field` is.
    pub(crate) form_builder: bool,
    pub(crate) arguments: &'static [&'static str],
    pub(crate) look: Look,
}

const fn helper(
    name: &'static str,
    form_builder: bool,
    arguments: &'static [&'static str],
    look: Look,
) -> HelperSpec {
    HelperSpec {
        name,
        form_builder,
        arguments,
        look,
    }
}

pub(crate) const HELPERS: &[HelperSpec] = &[
    helper("link_to", false, &["Text", "Path"], Look::Link),
    helper("mail_to", false, &["Email", "Text"], Look::Link),
    helper("button_to", false, &["Text", "Path"], Look::Button),
    helper("image_tag", false, &["Source"], Look::Image),
    helper("form_with", false, &[], Look::Container),
    helper("form_for", false, &["Record"], Look::Container),
    helper("fields_for", false, &["Record"], Look::Container),
    helper("turbo_frame_tag", false, &["Id"], Look::Container),
    helper("content_tag", false, &["Tag", "Content"], Look::Container),
    helper("render", false, &["Partial"], Look::Render),
    helper("label_tag", false, &["Name", "Text"], Look::Label),
    helper("text_field_tag", false, &["Name", "Value"], Look::TextField),
    helper(
        "email_field_tag",
        false,
        &["Name", "Value"],
        Look::TextField,
    ),
    helper(
        "password_field_tag",
        false,
        &["Name", "Value"],
        Look::TextField,
    ),
    helper(
        "number_field_tag",
        false,
        &["Name", "Value"],
        Look::TextField,
    ),
    helper(
        "search_field_tag",
        false,
        &["Name", "Value"],
        Look::TextField,
    ),
    helper("date_field_tag", false, &["Name", "Value"], Look::TextField),
    helper(
        "telephone_field_tag",
        false,
        &["Name", "Value"],
        Look::TextField,
    ),
    helper("url_field_tag", false, &["Name", "Value"], Look::TextField),
    helper("time_field_tag", false, &["Name", "Value"], Look::TextField),
    helper(
        "color_field_tag",
        false,
        &["Name", "Value"],
        Look::TextField,
    ),
    helper(
        "range_field_tag",
        false,
        &["Name", "Value"],
        Look::TextField,
    ),
    helper(
        "datetime_local_field_tag",
        false,
        &["Name", "Value"],
        Look::TextField,
    ),
    helper(
        "rich_text_area_tag",
        false,
        &["Name", "Content"],
        Look::TextArea,
    ),
    helper("file_field_tag", false, &["Name"], Look::TextField),
    helper(
        "radio_button_tag",
        false,
        &["Name", "Value"],
        Look::CheckBox,
    ),
    helper("turbo_stream_from", false, &["Streamable"], Look::Render),
    helper("content_for", false, &["Name"], Look::Container),
    helper(
        "hidden_field_tag",
        false,
        &["Name", "Value"],
        Look::TextField,
    ),
    helper("text_area_tag", false, &["Name", "Content"], Look::TextArea),
    helper("textarea_tag", false, &["Name", "Content"], Look::TextArea),
    helper("check_box_tag", false, &["Name", "Value"], Look::CheckBox),
    helper("checkbox_tag", false, &["Name", "Value"], Look::CheckBox),
    helper("select_tag", false, &["Name", "Choices"], Look::Select),
    helper("submit_tag", false, &["Text"], Look::Button),
    helper("button_tag", false, &["Text"], Look::Button),
    helper("label", true, &["Field", "Text"], Look::Label),
    helper("text_field", true, &["Field"], Look::TextField),
    helper("email_field", true, &["Field"], Look::TextField),
    helper("password_field", true, &["Field"], Look::TextField),
    helper("number_field", true, &["Field"], Look::TextField),
    helper("telephone_field", true, &["Field"], Look::TextField),
    helper("phone_field", true, &["Field"], Look::TextField),
    helper("url_field", true, &["Field"], Look::TextField),
    helper("search_field", true, &["Field"], Look::TextField),
    helper("date_field", true, &["Field"], Look::TextField),
    helper("datetime_field", true, &["Field"], Look::TextField),
    helper("datetime_local_field", true, &["Field"], Look::TextField),
    helper("time_field", true, &["Field"], Look::TextField),
    helper("color_field", true, &["Field"], Look::TextField),
    helper("range_field", true, &["Field"], Look::TextField),
    helper("file_field", true, &["Field"], Look::TextField),
    helper("hidden_field", true, &["Field"], Look::TextField),
    helper("text_area", true, &["Field"], Look::TextArea),
    helper("textarea", true, &["Field"], Look::TextArea),
    helper("rich_text_area", true, &["Field"], Look::TextArea),
    helper("rich_textarea", true, &["Field"], Look::TextArea),
    helper("check_box", true, &["Field"], Look::CheckBox),
    helper("checkbox", true, &["Field"], Look::CheckBox),
    helper("radio_button", true, &["Field", "Value"], Look::CheckBox),
    helper("select", true, &["Field", "Choices"], Look::Select),
    helper(
        "collection_select",
        true,
        &["Field", "Collection", "Value method", "Text method"],
        Look::Select,
    ),
    helper("submit", true, &["Text"], Look::Button),
    helper("button", true, &["Text"], Look::Button),
];

// Components

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
/// The palette's sections, in the order it shows them: what views are made
/// of most often first, and the Rails helper before the plain HTML it writes.
pub(crate) enum Section {
    Layout,
    Text,
    LinksAndButtons,
    Logic,
    Form,
    MoreFields,
    Lists,
    Tables,
    Media,
    PartialsAndTurbo,
    HtmlForms,
}

impl Section {
    pub(crate) const ALL: [Section; 11] = [
        Section::Layout,
        Section::Text,
        Section::LinksAndButtons,
        Section::Logic,
        Section::Form,
        Section::MoreFields,
        Section::Lists,
        Section::Tables,
        Section::Media,
        Section::PartialsAndTurbo,
        Section::HtmlForms,
    ];

    pub(crate) fn title(self) -> &'static str {
        match self {
            Section::Layout => "Layout",
            Section::Text => "Text",
            Section::LinksAndButtons => "Links & Buttons",
            Section::Logic => "Ruby Logic",
            Section::Form => "Form",
            Section::MoreFields => "More Form Fields",
            Section::Lists => "Lists",
            Section::Tables => "Tables",
            Section::Media => "Images & Media",
            Section::PartialsAndTurbo => "Partials & Turbo",
            Section::HtmlForms => "HTML Form Elements",
        }
    }
}

/// What a component's code depends on where it goes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct InsertContext {
    /// The variable of the form builder of the `form_with` it goes in.
    pub(crate) form: Option<String>,
    /// The instance variable a form of the view's folder is for, as `@post`
    /// in `app/views/posts`.
    pub(crate) model: Option<String>,
}

/// An item of the palette.
pub(crate) struct Component {
    pub(crate) name: &'static str,
    pub(crate) section: Section,
    pub(crate) icon: IconName,
    pub(crate) snippet: fn(&InsertContext) -> String,
}

const fn component(
    name: &'static str,
    section: Section,
    icon: IconName,
    snippet: fn(&InsertContext) -> String,
) -> Component {
    Component {
        name,
        section,
        icon,
        snippet,
    }
}

/// A form field: the form builder's method inside a form, and the `_tag`
/// helper elsewhere.
fn form_field(
    context: &InsertContext,
    method: &str,
    arguments: &str,
    tag_arguments: &str,
) -> String {
    match &context.form {
        Some(form) => format!("<%= {form}.{method} {arguments} %>"),
        None => format!("<%= {method}_tag {tag_arguments} %>"),
    }
}

/// The model of the view's folder, as `post`, and its plural, `posts`.
fn model_names(context: &InsertContext) -> (String, String) {
    let singular = context
        .model
        .as_deref()
        .map(|model| model.trim_start_matches('@').to_string())
        .unwrap_or_else(|| "item".to_string());
    let plural = crate::project_facts::pluralize(&singular);
    (singular, plural)
}

pub(crate) const COMPONENTS: &[Component] = &[
    component("div", Section::Layout, IconName::Box, |_| {
        "<div></div>".into()
    }),
    component("section", Section::Layout, IconName::Box, |_| {
        "<section></section>".into()
    }),
    component("header", Section::Layout, IconName::Box, |_| {
        "<header></header>".into()
    }),
    component("footer", Section::Layout, IconName::Box, |_| {
        "<footer></footer>".into()
    }),
    component("nav", Section::Layout, IconName::Menu, |_| {
        "<nav></nav>".into()
    }),
    component("main", Section::Layout, IconName::Box, |_| {
        "<main></main>".into()
    }),
    component("article", Section::Layout, IconName::Box, |_| {
        "<article></article>".into()
    }),
    component("aside", Section::Layout, IconName::Box, |_| {
        "<aside></aside>".into()
    }),
    component("details", Section::Layout, IconName::ChevronDown, |_| {
        "<details>\n  <summary>Summary</summary>\n</details>".into()
    }),
    component("dialog", Section::Layout, IconName::Maximize, |_| {
        "<dialog></dialog>".into()
    }),
    component("content_tag", Section::Layout, IconName::Box, |_| {
        "<%= content_tag :div do %>\n<% end %>".into()
    }),
    component("h1", Section::Text, IconName::FontSize, |_| {
        "<h1>Heading</h1>".into()
    }),
    component("h2", Section::Text, IconName::FontSize, |_| {
        "<h2>Heading</h2>".into()
    }),
    component("h3", Section::Text, IconName::FontSize, |_| {
        "<h3>Heading</h3>".into()
    }),
    component("p", Section::Text, IconName::Font, |_| "<p>Text</p>".into()),
    component("span", Section::Text, IconName::Font, |_| {
        "<span>Text</span>".into()
    }),
    component("strong", Section::Text, IconName::Font, |_| {
        "<strong>Text</strong>".into()
    }),
    component("em", Section::Text, IconName::Font, |_| {
        "<em>Text</em>".into()
    }),
    component("small", Section::Text, IconName::Font, |_| {
        "<small>Text</small>".into()
    }),
    component("blockquote", Section::Text, IconName::Quote, |_| {
        "<blockquote>Quote</blockquote>".into()
    }),
    component("code", Section::Text, IconName::Code, |_| {
        "<code>code</code>".into()
    }),
    component("pre", Section::Text, IconName::Code, |_| {
        "<pre><code>Code</code></pre>".into()
    }),
    component("hr", Section::Text, IconName::Dash, |_| "<hr>".into()),
    component("br", Section::Text, IconName::Return, |_| "<br>".into()),
    component("h4", Section::Text, IconName::FontSize, |_| {
        "<h4>Heading</h4>".into()
    }),
    component("h5", Section::Text, IconName::FontSize, |_| {
        "<h5>Heading</h5>".into()
    }),
    component("h6", Section::Text, IconName::FontSize, |_| {
        "<h6>Heading</h6>".into()
    }),
    component("link_to", Section::LinksAndButtons, IconName::Link, |_| {
        "<%= link_to \"Link\", root_path %>".into()
    }),
    component(
        "button_to",
        Section::LinksAndButtons,
        IconName::SquareDot,
        |_| "<%= button_to \"Button\", root_path %>".into(),
    ),
    component(
        "mail_to",
        Section::LinksAndButtons,
        IconName::Envelope,
        |_| "<%= mail_to \"name@example.com\" %>".into(),
    ),
    component("a", Section::LinksAndButtons, IconName::Link, |_| {
        "<a href=\"#\">Link</a>".into()
    }),
    component(
        "button",
        Section::LinksAndButtons,
        IconName::SquareDot,
        |_| "<button type=\"button\">Button</button>".into(),
    ),
    component("if", Section::Logic, IconName::Split, |_| {
        "<% if condition %>\n<% end %>".into()
    }),
    component("if else", Section::Logic, IconName::Split, |_| {
        "<% if condition %>\n<% else %>\n<% end %>".into()
    }),
    component("unless", Section::Logic, IconName::Split, |_| {
        "<% unless condition %>\n<% end %>".into()
    }),
    component("each", Section::Logic, IconName::ArrowCircle, |context| {
        let (singular, plural) = model_names(context);
        format!("<% @{plural}.each do |{singular}| %>\n<% end %>")
    }),
    component("output", Section::Logic, IconName::Code, |context| {
        let (singular, _) = model_names(context);
        format!("<%= @{singular}.name %>")
    }),
    component("comment", Section::Logic, IconName::Hash, |_| {
        "<%# Comment %>".into()
    }),
    // Form: the form and the fields most forms have.
    component("form_with", Section::Form, IconName::Notepad, |context| {
        let target = match &context.model {
            Some(model) => format!("model: {model}"),
            None => "url: root_path".to_string(),
        };
        format!("<%= form_with {target} do |form| %>\n<% end %>")
    }),
    component("label", Section::Form, IconName::Font, |context| {
        form_field(context, "label", ":name", ":name")
    }),
    component(
        "text_field",
        Section::Form,
        IconName::CursorIBeam,
        |context| form_field(context, "text_field", ":name", ":name"),
    ),
    component("text_area", Section::Form, IconName::Notepad, |context| {
        form_field(context, "text_area", ":body", ":body")
    }),
    component(
        "email_field",
        Section::Form,
        IconName::Envelope,
        |context| form_field(context, "email_field", ":email", ":email"),
    ),
    component("password_field", Section::Form, IconName::Lock, |context| {
        form_field(context, "password_field", ":password", ":password")
    }),
    component("select", Section::Form, IconName::ChevronDown, |context| {
        form_field(
            context,
            "select",
            ":category, []",
            ":category, options_for_select([])",
        )
    }),
    component("check_box", Section::Form, IconName::Check, |context| {
        form_field(context, "check_box", ":accepted", ":accepted")
    }),
    component("radio_button", Section::Form, IconName::Circle, |context| {
        form_field(
            context,
            "radio_button",
            ":size, \"small\"",
            ":size, \"small\"",
        )
    }),
    component(
        "submit",
        Section::Form,
        IconName::SquareDot,
        |context| match &context.form {
            Some(form) => format!("<%= {form}.submit %>"),
            None => "<%= submit_tag \"Save\" %>".to_string(),
        },
    ),
    component(
        "number_field",
        Section::MoreFields,
        IconName::Hash,
        |context| form_field(context, "number_field", ":quantity", ":quantity"),
    ),
    component(
        "date_field",
        Section::MoreFields,
        IconName::Clock,
        |context| form_field(context, "date_field", ":date", ":date"),
    ),
    component(
        "datetime_field",
        Section::MoreFields,
        IconName::Clock,
        |context| match &context.form {
            Some(form) => format!("<%= {form}.datetime_field :starts_at %>"),
            None => "<%= datetime_local_field_tag :starts_at %>".to_string(),
        },
    ),
    component(
        "time_field",
        Section::MoreFields,
        IconName::Clock,
        |context| form_field(context, "time_field", ":time", ":time"),
    ),
    component(
        "collection_select",
        Section::MoreFields,
        IconName::ChevronDown,
        |context| {
            match &context.form {
            Some(form) => format!(
                "<%= {form}.collection_select :category_id, Category.all, :id, :name %>"
            ),
            None => "<%= select_tag :category_id, options_from_collection_for_select(Category.all, :id, :name) %>".to_string(),
        }
        },
    ),
    component(
        "rich_text_area",
        Section::MoreFields,
        IconName::Notepad,
        |context| match &context.form {
            Some(form) => format!("<%= {form}.rich_text_area :content %>"),
            None => "<%= rich_text_area_tag :content %>".to_string(),
        },
    ),
    component(
        "file_field",
        Section::MoreFields,
        IconName::Paperclip,
        |context| form_field(context, "file_field", ":attachment", ":attachment"),
    ),
    component(
        "hidden_field",
        Section::MoreFields,
        IconName::EyeOff,
        |context| form_field(context, "hidden_field", ":id", ":id"),
    ),
    component(
        "telephone_field",
        Section::MoreFields,
        IconName::CursorIBeam,
        |context| form_field(context, "telephone_field", ":phone", ":phone"),
    ),
    component(
        "url_field",
        Section::MoreFields,
        IconName::Link,
        |context| form_field(context, "url_field", ":website", ":website"),
    ),
    component(
        "search_field",
        Section::MoreFields,
        IconName::MagnifyingGlass,
        |context| form_field(context, "search_field", ":query", ":query"),
    ),
    component(
        "color_field",
        Section::MoreFields,
        IconName::Circle,
        |context| form_field(context, "color_field", ":color", ":color"),
    ),
    component(
        "range_field",
        Section::MoreFields,
        IconName::Dash,
        |context| form_field(context, "range_field", ":level", ":level"),
    ),
    component(
        "fields_for",
        Section::MoreFields,
        IconName::Notepad,
        |context| match &context.form {
            Some(form) => format!("<%= {form}.fields_for :items do |item_form| %>\n<% end %>"),
            None => "<%= fields_for :item do |item_form| %>\n<% end %>".to_string(),
        },
    ),
    component(
        "button",
        Section::MoreFields,
        IconName::SquareDot,
        |context| match &context.form {
            Some(form) => format!("<%= {form}.button \"Save\" %>"),
            None => "<%= button_tag \"Save\" %>".to_string(),
        },
    ),
    component("ul", Section::Lists, IconName::ListTree, |_| {
        "<ul>\n  <li>Item</li>\n</ul>".into()
    }),
    component("ol", Section::Lists, IconName::ListTodo, |_| {
        "<ol>\n  <li>Item</li>\n</ol>".into()
    }),
    component("li", Section::Lists, IconName::Dash, |_| {
        "<li>Item</li>".into()
    }),
    component("dl", Section::Lists, IconName::ListTree, |_| {
        "<dl>\n  <dt>Term</dt>\n  <dd>Description</dd>\n</dl>".into()
    }),
    component(
        "table of records",
        Section::Tables,
        IconName::Table,
        |context| {
            let (singular, plural) = model_names(context);
            format!(
                "<table>\n  <thead>\n    <tr>\n      <th>Name</th>\n    </tr>\n  </thead>\n  <tbody>\n    <% @{plural}.each do |{singular}| %>\n      <tr>\n        <td><%= {singular}.name %></td>\n      </tr>\n    <% end %>\n  </tbody>\n</table>"
            )
        },
    ),
    component("table", Section::Tables, IconName::Table, |_| {
        "<table>\n  <thead>\n    <tr>\n      <th>Heading</th>\n    </tr>\n  </thead>\n  <tbody>\n    <tr>\n      <td>Cell</td>\n    </tr>\n  </tbody>\n</table>".into()
    }),
    component("tr", Section::Tables, IconName::Dash, |_| {
        "<tr>\n  <td>Cell</td>\n</tr>".into()
    }),
    component("td", Section::Tables, IconName::Dash, |_| {
        "<td>Cell</td>".into()
    }),
    component("image_tag", Section::Media, IconName::Image, |_| {
        "<%= image_tag \"image.png\" %>".into()
    }),
    component("img", Section::Media, IconName::Image, |_| {
        "<img src=\"\" alt=\"\">".into()
    }),
    component("figure", Section::Media, IconName::Image, |_| {
        "<figure>\n  <img src=\"\" alt=\"\">\n  <figcaption>Caption</figcaption>\n</figure>".into()
    }),
    component("video", Section::Media, IconName::PlayOutlined, |_| {
        "<video src=\"\" controls></video>".into()
    }),
    component("audio", Section::Media, IconName::AudioOn, |_| {
        "<audio src=\"\" controls></audio>".into()
    }),
    component("iframe", Section::Media, IconName::Screen, |_| {
        "<iframe src=\"\" title=\"\"></iframe>".into()
    }),
    component(
        "render",
        Section::PartialsAndTurbo,
        IconName::File,
        |context| match &context.model {
            Some(_) => format!("<%= render @{} %>", model_names(context).1),
            None => "<%= render \"partial\" %>".to_string(),
        },
    ),
    component(
        "content_for",
        Section::PartialsAndTurbo,
        IconName::FileCode,
        |_| "<% content_for :title, \"Title\" %>".into(),
    ),
    component(
        "turbo_frame_tag",
        Section::PartialsAndTurbo,
        IconName::Box,
        |_| "<%= turbo_frame_tag \"frame\" do %>\n<% end %>".into(),
    ),
    component(
        "turbo_stream_from",
        Section::PartialsAndTurbo,
        IconName::Rerun,
        |context| {
            let (_, plural) = model_names(context);
            format!("<%= turbo_stream_from :{plural} %>")
        },
    ),
    // HTML Form Elements, for forms written without Rails' helpers.
    component("form", Section::HtmlForms, IconName::Notepad, |_| {
        "<form action=\"\" method=\"post\"></form>".into()
    }),
    component("fieldset", Section::HtmlForms, IconName::Box, |_| {
        "<fieldset>\n  <legend>Legend</legend>\n</fieldset>".into()
    }),
    component("label", Section::HtmlForms, IconName::Font, |_| {
        "<label for=\"\">Label</label>".into()
    }),
    component("input", Section::HtmlForms, IconName::CursorIBeam, |_| {
        "<input type=\"text\" name=\"\">".into()
    }),
    component("textarea", Section::HtmlForms, IconName::Notepad, |_| {
        "<textarea name=\"\"></textarea>".into()
    }),
    component("select", Section::HtmlForms, IconName::ChevronDown, |_| {
        "<select name=\"\">\n  <option value=\"\">Option</option>\n</select>".into()
    }),
];

/// What a component placed among `ancestors`, outermost first, writes with:
/// the form builder of the innermost form it's in.
pub(crate) fn insert_context(ancestors: &[&Node], view_path: Option<&str>) -> InsertContext {
    let form = ancestors.iter().rev().find_map(|node| {
        let NodeKind::Block { .. } = node.kind else {
            return None;
        };
        let call = node.helper()?;
        matches!(
            call.name.as_str(),
            "form_with" | "form_for" | "fields_for" | "fields"
        )
        .then_some(call.block_variable)
        .flatten()
    });
    let model = view_path.and_then(|path| {
        let folder = path.rsplit('/').nth(1)?;
        (path.contains("app/views/") && folder != "layouts" && folder != "views")
            .then(|| format!("@{}", singularize(folder)))
    });
    InsertContext { form, model }
}

// Edits

/// Where a node goes relative to another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placement {
    Before,
    After,
    /// As the last of its children.
    Inside,
}

/// Edits of the view, in its coordinates before them, and where the node to
/// select starts after them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ViewEdit {
    pub(crate) edits: Vec<(Range<usize>, String)>,
    pub(crate) select: Option<usize>,
}

/// The default step of indentation of views, as Rails' generators write them.
const INDENT: &str = "  ";

fn line_start(text: &str, offset: usize) -> usize {
    text[..offset].rfind('\n').map_or(0, |index| index + 1)
}

fn line_end(text: &str, offset: usize) -> usize {
    text[offset..]
        .find('\n')
        .map_or(text.len(), |index| offset + index)
}

fn indent_at(text: &str, offset: usize) -> &str {
    let start = line_start(text, offset);
    let line = &text[start..line_end(text, offset)];
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

fn starts_line(text: &str, offset: usize) -> bool {
    text[line_start(text, offset)..offset].trim().is_empty()
}

fn ends_line(text: &str, offset: usize) -> bool {
    text[offset..line_end(text, offset)].trim().is_empty()
}

/// `snippet` with every line after its first indented by `indent`.
fn indent_lines(snippet: &str, indent: &str) -> String {
    let mut lines = snippet.split('\n');
    let mut result = lines.next().unwrap_or_default().to_string();
    for line in lines {
        result.push('\n');
        if !line.trim().is_empty() {
            result.push_str(indent);
        }
        result.push_str(line);
    }
    result
}

/// `source`, which starts on a line indented by `indent`, with that
/// indentation taken off its other lines.
fn dedent(source: &str, indent: &str) -> String {
    let mut lines = source.split('\n');
    let mut result = lines.next().unwrap_or_default().to_string();
    for line in lines {
        result.push('\n');
        result.push_str(line.strip_prefix(indent).unwrap_or(line));
    }
    result
}

/// Puts `snippet` relative to `target`, or at the end of the view without
/// one.
pub(crate) fn insert(
    text: &str,
    target: Option<&Node>,
    placement: Placement,
    snippet: &str,
) -> Option<ViewEdit> {
    let Some(target) = target else {
        let at = text.len();
        let prefix = if text.is_empty() || text.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        return Some(ViewEdit {
            edits: vec![(at..at, format!("{prefix}{snippet}\n"))],
            select: Some(at + prefix.len()),
        });
    };
    let (range, new_text, select) = match placement {
        Placement::Before => {
            let start = target.range.start;
            let indent = indent_at(text, start);
            if starts_line(text, start) {
                let at = line_start(text, start);
                (
                    at..at,
                    format!("{indent}{}\n", indent_lines(snippet, indent)),
                    at + indent.len(),
                )
            } else {
                (start..start, indent_lines(snippet, indent), start)
            }
        }
        Placement::After => {
            let end = target.range.end;
            let indent = indent_at(text, target.range.start);
            if ends_line(text, end) {
                let at = line_end(text, end);
                (
                    at..at,
                    format!("\n{indent}{}", indent_lines(snippet, indent)),
                    at + 1 + indent.len(),
                )
            } else {
                (end..end, indent_lines(snippet, indent), end)
            }
        }
        Placement::Inside => {
            let inner = target.inner.clone()?;
            let container_indent = indent_at(text, target.range.start);
            let child_indent = target
                .children
                .iter()
                .find(|child| child.stands_alone() && starts_line(text, child.range.start))
                .map(|child| indent_at(text, child.range.start).to_string())
                .unwrap_or_else(|| format!("{container_indent}{INDENT}"));
            if text[inner.clone()].trim().is_empty() {
                (
                    inner.clone(),
                    format!(
                        "\n{child_indent}{}\n{container_indent}",
                        indent_lines(snippet, &child_indent)
                    ),
                    inner.start + 1 + child_indent.len(),
                )
            } else if starts_line(text, inner.end) {
                let at = line_start(text, inner.end);
                (
                    at..at,
                    format!("{child_indent}{}\n", indent_lines(snippet, &child_indent)),
                    at + child_indent.len(),
                )
            } else {
                (
                    inner.end..inner.end,
                    indent_lines(snippet, &child_indent),
                    inner.end,
                )
            }
        }
    };
    Some(ViewEdit {
        edits: vec![(range, new_text)],
        select: Some(select),
    })
}

/// What deleting `node` takes out: its lines, when nothing else is on
/// them.
fn removal_range(text: &str, node: &Node) -> Range<usize> {
    let range = node.range.clone();
    if starts_line(text, range.start) && ends_line(text, range.end) {
        let start = line_start(text, range.start);
        let end = (line_end(text, range.end) + 1).min(text.len());
        start..end
    } else {
        range
    }
}

pub(crate) fn delete(text: &str, node: &Node) -> ViewEdit {
    ViewEdit {
        edits: vec![(removal_range(text, node), String::new())],
        select: None,
    }
}

/// `node`'s code, as a snippet to put elsewhere.
fn node_source(text: &str, node: &Node) -> String {
    dedent(&text[node.range.clone()], indent_at(text, node.range.start))
}

pub(crate) fn duplicate(text: &str, node: &Node) -> Option<ViewEdit> {
    insert(text, Some(node), Placement::After, &node_source(text, node))
}

/// Moves `node` relative to `target`, or `None` when the target is in the
/// node.
pub(crate) fn move_node(
    text: &str,
    node: &Node,
    target: Option<&Node>,
    placement: Placement,
) -> Option<ViewEdit> {
    if let Some(target) = target
        && node.range.start <= target.range.start
        && target.range.end <= node.range.end
    {
        return None;
    }
    let removal = removal_range(text, node);
    let inserted = insert(text, target, placement, &node_source(text, node))?;
    let (insert_range, insert_text) = inserted.edits.into_iter().next()?;
    if insert_range.start < removal.end && removal.start < insert_range.end
        || (removal.start < insert_range.start && insert_range.start < removal.end)
    {
        return None;
    }
    let select = inserted.select.map(|select| {
        if insert_range.start >= removal.end {
            select - removal.len()
        } else {
            select
        }
    });
    let edits = if insert_range.start == removal.end {
        vec![(removal.start..insert_range.end, insert_text)]
    } else if insert_range.end == removal.start {
        vec![(insert_range.start..removal.end, insert_text)]
    } else {
        let mut edits = vec![(removal, String::new()), (insert_range, insert_text)];
        edits.sort_by_key(|(range, _)| range.start);
        edits
    };
    Some(ViewEdit { edits, select })
}

/// Sets the attribute `name` of `element` to `value`, adding it when it's
/// missing and taking it out when `value` is empty.
pub(crate) fn set_attribute(
    text: &str,
    element: &Node,
    name: &str,
    value: &str,
) -> Option<(Range<usize>, String)> {
    let NodeKind::Element { open_tag_end, .. } = &element.kind else {
        return None;
    };
    // A value with ERB in it is Ruby's to escape.
    let escaped = if value.contains("<%") {
        value.to_string()
    } else {
        value.replace('"', "&quot;")
    };
    let written = format!("{name}=\"{escaped}\"");
    if let Some(attribute) = element.attribute(name) {
        if value.is_empty() {
            let before = &text[..attribute.range.start];
            let start = before.trim_end().len();
            return Some((start..attribute.range.end, String::new()));
        }
        return Some((attribute.range.clone(), written));
    }
    if value.is_empty() {
        return None;
    }
    let at = attribute_insert_at(text, *open_tag_end)?;
    Some((at..at, format!(" {written}")))
}

/// Where a new attribute goes in an open tag ending at `open_tag_end`: after
/// the last one, before `>` or `/>`.
fn attribute_insert_at(text: &str, open_tag_end: usize) -> Option<usize> {
    let mut at = open_tag_end.checked_sub(1)?;
    if text.get(at..open_tag_end) != Some(">") {
        return None;
    }
    if text[..at].ends_with('/') {
        at -= 1;
    }
    Some(text[..at].trim_end().len())
}

/// Puts the boolean attribute `name` on `element` bare, as in `required`,
/// or takes it out.
pub(crate) fn set_flag_attribute(
    text: &str,
    element: &Node,
    name: &str,
    on: bool,
) -> Option<(Range<usize>, String)> {
    let NodeKind::Element { open_tag_end, .. } = &element.kind else {
        return None;
    };
    match (element.attribute(name), on) {
        (Some(attribute), true) => Some((attribute.range.clone(), name.to_string())),
        (Some(attribute), false) => {
            let start = text[..attribute.range.start].trim_end().len();
            Some((start..attribute.range.end, String::new()))
        }
        (None, true) => {
            let at = attribute_insert_at(text, *open_tag_end)?;
            Some((at..at, format!(" {name}")))
        }
        (None, false) => None,
    }
}

/// Sets the text of `node`: a text node, or an element holding only text or
/// nothing.
pub(crate) fn set_text(text: &str, node: &Node, value: &str) -> Option<(Range<usize>, String)> {
    match &node.kind {
        NodeKind::Text(_) => Some((node.range.clone(), value.to_string())),
        NodeKind::Element { .. } => match node.children.as_slice() {
            [child] if matches!(child.kind, NodeKind::Text(_)) => {
                Some((child.range.clone(), value.to_string()))
            }
            [] => {
                let inner = node.inner.clone()?;
                text[inner.clone()]
                    .trim()
                    .is_empty()
                    .then(|| (inner, value.to_string()))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Replaces the Ruby of an ERB tag.
pub(crate) fn set_ruby(node: &Node, code: &str) -> Option<(Range<usize>, String)> {
    let ruby = node.ruby()?;
    Some((ruby.range.clone(), code.to_string()))
}

/// Which argument of a helper call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ArgumentSlot {
    Positional(usize),
    Keyword(String),
}

/// Sets an argument of `call` to the Ruby `value`, adding it when it's
/// missing and taking it out when `value` is empty.
pub(crate) fn set_argument(
    call: &HelperCall,
    slot: &ArgumentSlot,
    value: &str,
) -> Option<(Range<usize>, String)> {
    let existing = match slot {
        ArgumentSlot::Positional(index) => call.positional().nth(*index),
        ArgumentSlot::Keyword(key) => call.keyword(key),
    };
    let value = value.trim();
    if let Some(argument) = existing {
        if !value.is_empty() {
            return Some((argument.value_range.clone(), value.to_string()));
        }
        let index = call
            .arguments
            .iter()
            .position(|other| other.range == argument.range)?;
        let range = if index > 0 {
            call.arguments.get(index - 1)?.range.end..argument.range.end
        } else if let Some(next) = call.arguments.get(index + 1) {
            argument.range.start..next.range.start
        } else if call.parenthesized {
            argument.range.clone()
        } else {
            call.name_end..argument.range.end
        };
        return Some((range, String::new()));
    }
    if value.is_empty() {
        return None;
    }
    let written = match slot {
        ArgumentSlot::Positional(index) => {
            if *index != call.positional().count() {
                return None;
            }
            // A positional argument goes before the keyword ones.
            if let Some(first_keyword) = call
                .arguments
                .iter()
                .find(|argument| argument.key.is_some())
            {
                let at = first_keyword.range.start;
                return Some((at..at, format!("{value}, ")));
            }
            value.to_string()
        }
        ArgumentSlot::Keyword(key) => {
            let plain = identifier_end(key, 0) == Some(key.len());
            if plain {
                format!("{key}: {value}")
            } else {
                format!("\"{key}\": {value}")
            }
        }
    };
    let at = call.append_at;
    let separator = if !call.arguments.is_empty() {
        ", "
    } else if call.parenthesized {
        ""
    } else {
        " "
    };
    Some((at..at, format!("{separator}{written}")))
}

/// How the inspector shows an argument: a string literal as its text, and
/// anything else as Ruby.
pub(crate) fn argument_text(argument: &str) -> (String, bool) {
    match unquote(argument) {
        Some(text) if !argument.contains("#{") => (text, true),
        _ => (argument.to_string(), false),
    }
}

/// The Ruby of what's typed in the inspector for an argument shown as text
/// when `as_text`.
pub(crate) fn argument_code(typed: &str, as_text: bool) -> String {
    if as_text && !typed.is_empty() {
        ruby_string(typed)
    } else {
        typed.to_string()
    }
}

// The designer

actions!(
    erb_editor,
    [
        /// Deletes the selected element from the view.
        DeleteElement,
        /// Puts a copy of the selected element after it.
        DuplicateElement,
        /// Selects the element the selected one is in.
        SelectParent,
        /// Shows the code, with the cursor on the selected element.
        ShowElementInCode,
    ]
);

const PALETTE_WIDTH: Pixels = px(220.);
const INSPECTOR_WIDTH: Pixels = px(320.);
/// The narrowest a side panel can be made: the search field's least width,
/// with its padding.
const MIN_PANEL_WIDTH: Pixels = px(208.);
/// How much of the designer's width the canvas keeps when a side panel is
/// widened.
const MIN_CANVAS_WIDTH: Pixels = px(240.);
const RESIZE_HANDLE_WIDTH: Pixels = px(6.);

/// A side panel of the designer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidePanel {
    Palette,
    Inspector,
}

/// The edge of a side panel being dragged to resize it.
struct DraggedPanelEdge(SidePanel);

impl Render for DraggedPanelEdge {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}
/// How wide the inspector's names column starts.
const LABEL_WIDTH: Pixels = px(150.);
const MIN_LABEL_WIDTH: Pixels = px(72.);

/// The line between the inspector's names and values, being dragged to
/// resize the names column.
struct DraggedLabelEdge;

impl Render for DraggedLabelEdge {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

/// Elements a browser lays out in a line with the text around them.
const INLINE_TAGS: &[&str] = &[
    "a", "abbr", "b", "br", "button", "cite", "code", "em", "i", "img", "input", "kbd", "label",
    "mark", "q", "s", "samp", "select", "small", "span", "strong", "sub", "sup", "svg", "textarea",
    "time", "u", "var",
];

/// Elements that hold a line of text, rather than other elements.
const TEXT_TAGS: &[&str] = &[
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "p",
    "blockquote",
    "pre",
    "dt",
    "dd",
    "figcaption",
    "caption",
    "legend",
    "summary",
    "li",
    "td",
    "th",
];

/// Positional arguments the inspector shows as text rather than Ruby when
/// they're added.
const TEXT_ARGUMENTS: &[&str] = &["Text", "Email", "Source", "Id"];

/// A node's own style: an element's `style` attribute, or a helper's
/// `style:` option.
struct Styling {
    /// The declarations of its style, as written.
    style: String,
    /// Whether the style is plain text the inspector can change, rather
    /// than ERB or Ruby.
    editable: bool,
}

/// The tag a helper puts on the page.
fn helper_tag(call: &HelperCall, look: Look) -> String {
    let tag = match look {
        Look::Link => "a",
        Look::Button if call.name.starts_with("submit") => "input",
        Look::Button => "button",
        Look::TextField | Look::CheckBox => "input",
        Look::TextArea => "textarea",
        Look::Select => "select",
        Look::Label => "label",
        Look::Image => "img",
        Look::Container => match call.name.as_str() {
            "form_with" | "form_for" | "form_tag" => "form",
            "turbo_frame_tag" => "turbo-frame",
            "content_tag" => {
                return call
                    .positional_code(0)
                    .map(|tag| {
                        tag.trim_start_matches(':')
                            .trim_matches('"')
                            .to_ascii_lowercase()
                    })
                    .unwrap_or_default();
            }
            _ => "",
        },
        Look::Render => "",
    };
    tag.to_string()
}

fn styling(node: &Node) -> Option<Styling> {
    match &node.kind {
        NodeKind::Element { .. } => {
            let style = node
                .attribute("style")
                .and_then(|attribute| attribute.value.clone())
                .unwrap_or_default();
            Some(Styling {
                editable: !style.contains("<%"),
                style,
            })
        }
        NodeKind::Output(_) | NodeKind::Block { .. } => {
            let call = node.helper()?;
            let look = call.spec()?.look;
            if look == Look::Render {
                return None;
            }
            // Ruby that isn't a string can't be read until the page runs.
            let (style, editable) = call
                .keyword("style")
                .map(|argument| argument_text(&argument.value))
                .unwrap_or((String::new(), true));
            Some(Styling { style, editable })
        }
        _ => None,
    }
}

/// The inspector's Style rows for a node styled by `styling`: every CSS
/// property, then any others its style sets.
fn style_properties(styling: &Styling) -> Vec<Property> {
    let declarations = css::parse_declarations(&styling.style);
    let value = |name: &str| {
        declarations
            .iter()
            .rev()
            .find(|declaration| declaration.name == name)
            .map(|declaration| declaration.value.clone())
            .unwrap_or_default()
    };
    let mut names = catalog::CSS_PROPERTIES
        .iter()
        .map(|def| (def.name.to_string(), def.kind))
        .collect::<Vec<_>>();
    for declaration in &declarations {
        if !names.iter().any(|(name, _)| *name == declaration.name) {
            names.push((declaration.name.clone(), Kind::Text));
        }
    }
    names
        .into_iter()
        .map(|(name, kind)| Property {
            label: name.clone().into(),
            group: "Style",
            kind,
            value: value(&name),
            target: PropertyTarget::Style(name),
            as_text: true,
        })
        .collect()
}

/// The edit that makes `style` the node's style: an element's attribute, or
/// a helper's option.
fn set_style(text: &str, node: &Node, style: &str) -> Option<(Range<usize>, String)> {
    match &node.kind {
        NodeKind::Element { .. } => set_attribute(text, node, "style", style),
        _ => node.helper().and_then(|call| {
            set_argument(
                &call,
                &ArgumentSlot::Keyword("style".to_string()),
                &argument_code(style, true),
            )
        }),
    }
}

/// The class list with `class` added, or taken out when it's in it.
fn toggle_class(classes: &str, class: &str) -> String {
    let mut list = classes.split_whitespace().collect::<Vec<_>>();
    if list.contains(&class) {
        list.retain(|existing| *existing != class);
    } else {
        list.push(class);
    }
    list.join(" ")
}

/// Whether `property` is the class list, written as text.
fn is_class_field(property: &Property) -> bool {
    property.as_text
        && matches!(
            &property.target,
            PropertyTarget::Attribute(name) | PropertyTarget::Argument(ArgumentSlot::Keyword(name))
                if name == "class"
        )
}

/// How the inspector sums up a rule: its declarations on one line.
fn rule_summary(rule: &css::Rule) -> String {
    shorten(&css::write_declarations(&rule.declarations), 60)
}

fn is_inline(node: &Node) -> bool {
    match &node.kind {
        NodeKind::Text(_) => true,
        NodeKind::Output(_) => node
            .helper()
            .and_then(|call| call.spec().map(|spec| spec.look))
            .is_none_or(|look| look != Look::Render && look != Look::Container),
        NodeKind::Element { .. } => node
            .tag()
            .is_some_and(|tag| INLINE_TAGS.contains(&tag.as_str())),
        _ => false,
    }
}

/// The icon the palette gives the node's component, or one for its kind.
fn node_icon(node: &Node) -> IconName {
    let name = match &node.kind {
        NodeKind::Element { tag, .. } => tag.to_ascii_lowercase(),
        _ => node
            .helper()
            .filter(|call| call.spec().is_some())
            .map(|call| call.name)
            .unwrap_or_default(),
    };
    if let Some(component) = COMPONENTS.iter().find(|component| component.name == name) {
        return component.icon;
    }
    match &node.kind {
        NodeKind::Element { .. } => IconName::Box,
        NodeKind::Text(_) => IconName::Font,
        NodeKind::Comment(_) => IconName::Hash,
        _ => IconName::Code,
    }
}

/// Whether a component added to `node` goes in it rather than after it.
fn holds_components(node: &Node) -> bool {
    match &node.kind {
        NodeKind::Block { .. } | NodeKind::Branch(_) => node.inner.is_some(),
        NodeKind::Element { .. } => {
            node.inner.is_some()
                && !is_inline(node)
                && node
                    .tag()
                    .is_some_and(|tag| !TEXT_TAGS.contains(&tag.as_str()))
        }
        _ => false,
    }
}

fn shorten(text: &str, length: usize) -> String {
    let mut characters = text.chars();
    let shortened = characters.by_ref().take(length).collect::<String>();
    if characters.next().is_some() {
        format!("{shortened}…")
    } else {
        shortened
    }
}

/// How the path bar and the drag preview name a node.
fn node_label(node: &Node) -> String {
    match &node.kind {
        NodeKind::Element { tag, .. } => {
            let mut label = tag.to_ascii_lowercase();
            if let Some(id) = node.attribute("id").and_then(|id| id.value.as_deref())
                && !id.is_empty()
            {
                label.push('#');
                label.push_str(&shorten(id, 20));
            }
            if let Some(class) = node
                .attribute("class")
                .and_then(|class| class.value.as_deref())
                .and_then(|class| class.split_whitespace().next())
            {
                label.push('.');
                label.push_str(&shorten(class, 20));
            }
            label
        }
        NodeKind::Text(text) => format!("\"{}\"", shorten(text, 24)),
        NodeKind::Output(ruby) => match node.helper().filter(|call| call.spec().is_some()) {
            Some(call) => match call.receiver {
                Some(receiver) => format!("{receiver}.{}", call.name),
                None => call.name,
            },
            None => format!("<%= {} %>", shorten(&ruby.code, 28)),
        },
        NodeKind::Code(ruby) => format!("<% {} %>", shorten(&ruby.code, 28)),
        NodeKind::Block { ruby, .. } => match node.helper().filter(|call| call.spec().is_some()) {
            Some(call) => call.name,
            None => shorten(&block_caption(&ruby.code), 32),
        },
        NodeKind::Branch(ruby) => shorten(&ruby.code, 32),
        NodeKind::Comment(text) => shorten(text, 32),
    }
}

/// Whether `path` is an HTML view the designer opens, such as
/// `app/views/posts/_form.html.erb`.
pub(crate) fn is_view_path(path: &str) -> bool {
    path.ends_with(".html.erb")
}

pub(crate) struct ErbVisualEditor;

impl VisualEditorProvider for ErbVisualEditor {
    fn handles(&self, buffer: &Buffer, _cx: &App) -> bool {
        buffer
            .file()
            .is_some_and(|file| is_view_path(file.path().as_unix_str()))
    }

    fn build(
        &self,
        workspace: &mut Workspace,
        buffer: Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Box<dyn ItemHandle> {
        let workspace_handle = cx.weak_entity();
        let project = workspace.project().clone();
        Box::new(cx.new(|cx| ErbDesigner::new(workspace_handle, project, buffer, window, cx)))
    }

    fn code_point(&self, visual: &dyn ItemHandle, cx: &App) -> Option<Point> {
        visual
            .downcast::<ErbDesigner>()?
            .read(cx)
            .selected_point(cx)
    }
}

/// Something dragged in the designer: a node of the view, or a component of
/// the palette.
#[derive(Clone)]
struct DesignerDrag {
    designer: EntityId,
    source: DragSource,
}

#[derive(Clone, Copy)]
enum DragSource {
    Node(usize),
    Component(usize),
}

/// What shows under the pointer while dragging.
struct DragPreview {
    label: SharedString,
}

impl Render for DragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .px_2()
            .py_1()
            .rounded_sm()
            .bg(cx.theme().colors().elevated_surface_background)
            .border_1()
            .border_color(cx.theme().colors().border)
            .child(
                Label::new(self.label.clone())
                    .size(LabelSize::Small)
                    .buffer_font(cx),
            )
    }
}

/// Where a drop puts what's dragged: relative to the node starting at `node`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DropTarget {
    node: usize,
    placement: Placement,
}

/// A block's Ruby without its `do` and block variables, as in
/// `form_with(model: customer)`.
fn block_caption(code: &str) -> String {
    let code = code.trim();
    let without_variables = match code.rfind(" do |") {
        Some(index) if code.ends_with('|') => &code[..index],
        _ => code,
    };
    without_variables
        .strip_suffix(" do")
        .unwrap_or(without_variables)
        .trim()
        .to_string()
}

// The page the view is drawn on

/// The element a node of the view puts on the page, as selectors see it:
/// its tag and attributes. `None` for a node that puts none, such as text or
/// an `if`.
fn page_element(node: &Node) -> Option<(String, Vec<(String, String)>)> {
    match &node.kind {
        NodeKind::Element {
            tag, attributes, ..
        } => Some((
            tag.to_ascii_lowercase(),
            attributes
                .iter()
                .filter_map(|attribute| {
                    let value = attribute.value.clone().unwrap_or_default();
                    // What ERB writes can't be read until the page runs.
                    (!value.contains("<%")).then(|| (attribute.name.to_ascii_lowercase(), value))
                })
                .collect(),
        )),
        NodeKind::Output(_) | NodeKind::Block { .. } => {
            let call = node.helper()?;
            let look = call.spec()?.look;
            let tag = helper_tag(&call, look);
            (!tag.is_empty()).then(|| (tag, helper_attributes(&call, look)))
        }
        _ => None,
    }
}

/// Options a helper writes as the attributes of the same name.
const HTML_OPTIONS: &[&str] = &[
    "id",
    "class",
    "style",
    "type",
    "name",
    "value",
    "placeholder",
    "title",
    "rows",
    "cols",
    "min",
    "max",
    "step",
    "pattern",
    "multiple",
    "required",
    "disabled",
    "readonly",
    "checked",
    "autofocus",
    "for",
    "alt",
    "width",
    "height",
    "size",
    "role",
    "lang",
    "dir",
    "target",
    "rel",
];

/// The attributes of the element a helper writes, as far as the view tells
/// them: the options written as text, and those the helper adds itself.
fn helper_attributes(call: &HelperCall, look: Look) -> Vec<(String, String)> {
    let mut attributes = Vec::<(String, String)>::new();
    for argument in &call.arguments {
        let Some(key) = argument.key.as_deref() else {
            continue;
        };
        if !HTML_OPTIONS.contains(&key) {
            continue;
        }
        match argument.value.trim() {
            "true" => attributes.push((key.to_string(), String::new())),
            "false" | "nil" => {}
            value => {
                let (text, as_text) = argument_text(value);
                if as_text {
                    attributes.push((key.to_string(), text));
                }
            }
        }
    }
    let mut add = |name: &str, value: &str| {
        if !attributes.iter().any(|(existing, _)| existing == name) {
            attributes.push((name.to_string(), value.to_string()));
        }
    };
    let input_type = match call.name.trim_end_matches("_tag") {
        "text_field" => "text",
        "email_field" => "email",
        "password_field" => "password",
        "number_field" => "number",
        "telephone_field" | "phone_field" => "tel",
        "url_field" => "url",
        "search_field" => "search",
        "date_field" => "date",
        "datetime_field" | "datetime_local_field" => "datetime-local",
        "time_field" => "time",
        "color_field" => "color",
        "range_field" => "range",
        "file_field" => "file",
        "hidden_field" => "hidden",
        "check_box" | "checkbox" => "checkbox",
        "radio_button" => "radio",
        "submit" | "button" => "submit",
        _ => "",
    };
    if !input_type.is_empty() {
        add("type", input_type);
    }
    match look {
        // A link always has an `href`, which `:link` reads.
        Look::Link => add("href", "#"),
        Look::TextField | Look::TextArea | Look::Select | Look::CheckBox => {
            if let Some(field) = call.positional_code(0) {
                add(
                    "name",
                    field.trim_start_matches(':').trim_matches(['"', '\'']),
                );
            }
        }
        _ => {}
    }
    attributes
}

/// Adds the elements `nodes` put on the page to `tree`, in `parent`, and
/// notes each one's index by where its node starts.
fn add_page_elements(
    tree: &mut css::ElementTree,
    elements: &mut HashMap<usize, usize>,
    nodes: &[Node],
    parent: Option<usize>,
) {
    for node in nodes {
        match page_element(node) {
            Some((tag, attributes)) => {
                let index = tree.add(parent, &tag, attributes);
                elements.insert(node.range.start, index);
                add_page_elements(tree, elements, &node.children, Some(index));
            }
            None => {
                if matches!(node.kind, NodeKind::Text(_) | NodeKind::Output(_))
                    && let Some(parent) = parent
                {
                    tree.mark_text(parent);
                }
                // An `if` or an `each` puts its nodes where it is.
                add_page_elements(tree, elements, &node.children, parent);
            }
        }
    }
}

/// What the page's styles were computed for.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PageKey {
    document: usize,
    styles: usize,
    width: f32,
    height: f32,
    dark: bool,
}

/// The computed styles of the view's elements, and of the layout's around
/// them.
struct ComputedPage {
    key: PageKey,
    styles: css::Styles,
    /// The element each node puts on the page, by where the node starts.
    elements: HashMap<usize, usize>,
    /// The layout's elements around the view, outermost first.
    ancestors: Vec<usize>,
    /// The style the view's top nodes take when it has no layout around it.
    root: css::ComputedStyle,
}

/// Where the nodes being drawn are.
#[derive(Clone, Copy)]
struct Flow<'a> {
    /// The style of the element they're in, which their text takes and
    /// whose display lays them out.
    parent: &'a css::ComputedStyle,
    /// The width they're laid out in, which percentages are of.
    width: f32,
}

/// What an element shows other than the nodes in it.
enum Control {
    /// A text field, a text area or a select, showing `text` in `lines`.
    Field {
        text: String,
        placeholder: bool,
        lines: usize,
        chevron: bool,
    },
    Check {
        round: bool,
        checked: bool,
    },
    /// A button, labeled `text`, or by its nodes when `None`.
    Button(Option<String>),
    /// An image or other media, named by `text`.
    Image(String),
    /// Text a helper writes, such as a link's.
    Text(String),
}

fn field_control(
    value: Option<String>,
    placeholder: Option<String>,
    lines: usize,
    chevron: bool,
) -> Control {
    match value.filter(|value| !value.is_empty()) {
        Some(text) => Control::Field {
            text,
            placeholder: false,
            lines,
            chevron,
        },
        None => Control::Field {
            text: placeholder.unwrap_or_default(),
            placeholder: true,
            lines,
            chevron,
        },
    }
}

/// The lines a text area shows, as its `rows` asks.
fn text_area_lines(rows: Option<String>) -> usize {
    rows.and_then(|rows| rows.trim().parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, 20)
}

fn text_of(node: &Node) -> Option<String> {
    match &node.kind {
        NodeKind::Text(text) => Some(text.clone()),
        _ => None,
    }
}

/// The control or text the node's element shows: a form control's, an
/// image's, or what a helper writes.
fn control_of(node: &Node) -> Option<Control> {
    match &node.kind {
        NodeKind::Element { .. } => {
            let tag = node.tag()?;
            let attribute = |name: &str| {
                node.attribute(name)
                    .map(|attribute| attribute.value.clone().unwrap_or_default())
            };
            match tag.as_str() {
                "input" => {
                    let kind = attribute("type").unwrap_or_default().to_ascii_lowercase();
                    Some(match kind.as_str() {
                        "checkbox" | "radio" => Control::Check {
                            round: kind == "radio",
                            checked: attribute("checked").is_some(),
                        },
                        "submit" | "reset" | "button" => Control::Button(Some(
                            attribute("value")
                                .filter(|value| !value.is_empty())
                                .unwrap_or_else(|| match kind.as_str() {
                                    "reset" => "Reset".to_string(),
                                    "button" => String::new(),
                                    _ => "Submit".to_string(),
                                }),
                        )),
                        "image" => Control::Image(attribute("alt").unwrap_or_default()),
                        _ => field_control(attribute("value"), attribute("placeholder"), 1, false),
                    })
                }
                "textarea" => Some(field_control(
                    node.children.iter().find_map(text_of),
                    attribute("placeholder"),
                    text_area_lines(attribute("rows")),
                    false,
                )),
                "select" => {
                    let first = node
                        .children
                        .iter()
                        .find(|child| child.tag().as_deref() == Some("option"))
                        .and_then(|option| option.children.iter().find_map(text_of));
                    Some(field_control(first, None, 1, true))
                }
                "img" | "svg" | "video" | "picture" | "canvas" | "iframe" | "object" | "embed" => {
                    Some(Control::Image(
                        attribute("alt")
                            .filter(|alt| !alt.is_empty())
                            .or_else(|| attribute("src"))
                            .unwrap_or(tag),
                    ))
                }
                _ => None,
            }
        }
        NodeKind::Output(_) => {
            let call = node.helper()?;
            let look = call.spec()?.look;
            let field = || {
                call.positional_code(0)
                    .map(|field| humanize(field.trim_start_matches(':').trim_matches(['"', '\''])))
                    .unwrap_or_default()
            };
            let keyword_text = |key: &str| {
                call.keyword(key)
                    .map(|argument| argument_text(&argument.value))
                    .filter(|(_, as_text)| *as_text)
                    .map(|(text, _)| text)
            };
            match look {
                Look::Link => {
                    let text = if call.name == "mail_to" {
                        call.string(1).or_else(|| call.string(0))
                    } else {
                        call.string(0)
                    };
                    Some(Control::Text(
                        text.or_else(|| call.positional_code(0).map(str::to_string))
                            .unwrap_or_else(|| call.name.clone()),
                    ))
                }
                Look::Button => Some(Control::Button(Some(
                    call.string(0).unwrap_or_else(|| "Submit".to_string()),
                ))),
                Look::TextField => Some(field_control(
                    None,
                    keyword_text("placeholder").or_else(|| Some(field())),
                    1,
                    false,
                )),
                Look::TextArea => Some(field_control(
                    None,
                    keyword_text("placeholder").or_else(|| Some(field())),
                    text_area_lines(keyword_text("rows")),
                    false,
                )),
                Look::Select => Some(field_control(Some(field()), None, 1, true)),
                Look::CheckBox => Some(Control::Check {
                    round: call.name.starts_with("radio_button"),
                    checked: call
                        .keyword("checked")
                        .is_some_and(|argument| argument.value.trim() == "true"),
                }),
                Look::Label => Some(Control::Text(call.string(1).unwrap_or_else(field))),
                Look::Image => {
                    Some(Control::Image(call.string(0).unwrap_or_else(|| {
                        call.positional_code(0).unwrap_or_default().to_string()
                    })))
                }
                // `content_tag :p, "Text"`
                Look::Container => call.string(1).map(Control::Text),
                Look::Render => None,
            }
        }
        _ => None,
    }
}

fn transform_text(text: &str, transform: css::TextTransform) -> String {
    match transform {
        css::TextTransform::None => text.to_string(),
        css::TextTransform::Uppercase => text.to_uppercase(),
        css::TextTransform::Lowercase => text.to_lowercase(),
        css::TextTransform::Capitalize => text
            .split(' ')
            .map(|word| {
                let mut characters = word.chars();
                match characters.next() {
                    Some(first) => first.to_uppercase().chain(characters).collect(),
                    None => String::new(),
                }
            })
            .collect::<Vec<String>>()
            .join(" "),
    }
}

fn alphabetic(ordinal: usize) -> String {
    let mut number = ordinal.max(1);
    let mut letters = Vec::new();
    while number > 0 {
        number -= 1;
        letters.push(char::from(b'a' + (number % 26) as u8));
        number /= 26;
    }
    letters.iter().rev().collect()
}

fn roman(ordinal: usize) -> String {
    const NUMERALS: &[(usize, &str)] = &[
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    let mut number = ordinal.clamp(1, 3999);
    let mut numeral = String::new();
    for (value, letters) in NUMERALS {
        while number >= *value {
            numeral.push_str(letters);
            number -= value;
        }
    }
    numeral
}

/// The marker a list item shows before it, as its `list-style-type` draws
/// it, for the `ordinal`th item of its list.
fn list_marker(style: &css::ComputedStyle, ordinal: usize) -> Option<String> {
    if style.display != css::Display::ListItem {
        return None;
    }
    Some(match style.list_style_type.as_str() {
        "none" => return None,
        "circle" => "◦".to_string(),
        "square" => "▪".to_string(),
        "decimal" => format!("{ordinal}."),
        "decimal-leading-zero" => format!("{ordinal:02}."),
        "lower-alpha" | "lower-latin" => format!("{}.", alphabetic(ordinal)),
        "upper-alpha" | "upper-latin" => format!("{}.", alphabetic(ordinal).to_uppercase()),
        "lower-roman" => format!("{}.", roman(ordinal)),
        "upper-roman" => format!("{}.", roman(ordinal).to_uppercase()),
        _ => "•".to_string(),
    })
}

/// A length as GPUI lays it out. A percentage stays one, so the box it's of
/// decides it; a length mixing both is taken of `basis`.
fn definite(length: &css::Length, basis: f32) -> DefiniteLength {
    match length {
        css::Length::Linear { pixels, percent } if *pixels == 0. && *percent != 0. => {
            relative(percent / 100.)
        }
        _ => px(length.resolve(basis)).into(),
    }
}

/// A size or margin as GPUI lays it out, or `None` for one that depends on
/// the content, which GPUI works out by itself.
fn dimension_length(dimension: &css::Dimension, basis: f32) -> Option<gpui::Length> {
    match dimension {
        css::Dimension::Auto => Some(gpui::Length::Auto),
        css::Dimension::Length(length) => Some(definite(length, basis).into()),
        css::Dimension::Content => None,
    }
}

/// The width and height of an element's borders and padding together.
fn frame_size(style: &css::ComputedStyle, basis: f32) -> (f32, f32) {
    let padding = &style.padding;
    let border = &style.border;
    (
        border.left.width
            + border.right.width
            + padding.left.resolve(basis)
            + padding.right.resolve(basis),
        border.top.width
            + border.bottom.width
            + padding.top.resolve(basis)
            + padding.bottom.resolve(basis),
    )
}

/// The width an element lays its content out in, when it's laid out in a
/// box `available` pixels wide.
fn content_width(style: &css::ComputedStyle, available: f32) -> f32 {
    let (frame, _) = frame_size(style, available);
    let margin = |margin: &css::Dimension| match margin {
        css::Dimension::Length(length) => length.resolve(available),
        _ => 0.,
    };
    let outer = |length: &css::Length| {
        let length = length.resolve(available);
        if style.border_box {
            length
        } else {
            length + frame
        }
    };
    let width = match &style.width {
        css::Dimension::Length(width) => outer(width),
        _ => available - margin(&style.margin.left) - margin(&style.margin.right),
    };
    let width = match &style.max_width {
        Some(max_width) => width.min(outer(max_width)),
        None => width,
    };
    (width - frame).max(0.)
}

/// How a grid's columns are drawn: GPUI's grids have only columns of the
/// same width, so a grid of others is drawn as the nearest.
#[derive(Clone, Copy)]
enum GridPlan {
    /// `1fr <width> 1fr`, as a page centers its content in a column, with
    /// the items in the middle unless they span every column.
    Centered(f32),
    Columns(u16),
}

fn grid_plan(style: &css::ComputedStyle, width: f32) -> GridPlan {
    let stretches = |track: &css::Track| {
        matches!(
            track,
            css::Track::Flex(_) | css::Track::FlexAtLeast(..) | css::Track::Auto
        )
    };
    if let [first, css::Track::Fixed(middle), last] = style.grid_template_columns.as_slice()
        && stretches(first)
        && stretches(last)
    {
        return GridPlan::Centered(middle.resolve(width));
    }
    let gap = style
        .column_gap
        .as_ref()
        .map_or(0., |gap| gap.resolve(width));
    let columns = style
        .grid_template_columns
        .iter()
        .map(|track| match track {
            css::Track::AutoRepeat(least) => {
                let least = least.resolve(width).max(1.);
                ((width + gap) / (least + gap)).floor().max(1.) as usize
            }
            _ => 1,
        })
        .sum::<usize>()
        .clamp(1, 24);
    GridPlan::Columns(u16::try_from(columns).unwrap_or(1))
}

/// Whether a grid item spans every column, as `grid-column: 1 / -1` does.
fn spans_every_column(style: &css::ComputedStyle) -> bool {
    match (style.grid_column_start, style.grid_column_end) {
        (_, css::GridLine::Line(-1)) => true,
        (css::GridLine::Span(span), _) | (_, css::GridLine::Span(span)) => span >= 3,
        _ => false,
    }
}

/// `item` placed in a grid of `columns` as its style places it.
fn place_in_grid(item: Div, style: Option<&css::ComputedStyle>, columns: u16) -> Div {
    let Some(style) = style else {
        return item;
    };
    let line = |line: i32| i16::try_from(line).ok();
    match (style.grid_column_start, style.grid_column_end) {
        (_, css::GridLine::Line(-1)) => item.col_span_full(),
        (css::GridLine::Span(span), _) | (_, css::GridLine::Span(span)) => {
            item.col_span(u16::try_from(span).unwrap_or(1).min(columns))
        }
        (css::GridLine::Line(start), css::GridLine::Line(end)) if start > 0 && end > start => {
            match (line(start), line(end)) {
                (Some(start), Some(end)) => item.col_start(start).col_end(end),
                _ => item,
            }
        }
        (css::GridLine::Line(start), _) if start > 0 => match line(start) {
            Some(start) => item.col_start(start),
            None => item,
        },
        _ => item,
    }
}

fn content_alignment(alignment: css::Alignment) -> Option<gpui::AlignContent> {
    Some(match alignment {
        css::Alignment::Start => gpui::AlignContent::FlexStart,
        css::Alignment::End => gpui::AlignContent::FlexEnd,
        css::Alignment::Center => gpui::AlignContent::Center,
        css::Alignment::Stretch => gpui::AlignContent::Stretch,
        css::Alignment::SpaceBetween => gpui::AlignContent::SpaceBetween,
        css::Alignment::SpaceAround => gpui::AlignContent::SpaceAround,
        css::Alignment::SpaceEvenly => gpui::AlignContent::SpaceEvenly,
        css::Alignment::Auto | css::Alignment::Normal | css::Alignment::Baseline => return None,
    })
}

fn item_alignment(alignment: css::Alignment) -> Option<gpui::AlignItems> {
    Some(match alignment {
        css::Alignment::Start => gpui::AlignItems::FlexStart,
        css::Alignment::End => gpui::AlignItems::FlexEnd,
        css::Alignment::Center => gpui::AlignItems::Center,
        css::Alignment::Baseline => gpui::AlignItems::Baseline,
        css::Alignment::Stretch => gpui::AlignItems::Stretch,
        _ => return None,
    })
}

/// `element` as a line box: its items side by side, wrapping, a space apart,
/// as text and inline elements run in a line.
fn inline_row(style: &css::ComputedStyle, element: Div) -> Div {
    let element = element
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        // The view's text is read without the spaces around it, which
        // would part it from the elements beside it.
        .gap_x(px(style.font_size * 0.25));
    match style.text_align {
        css::TextAlign::Center => element.justify_center(),
        css::TextAlign::Right => element.justify_end(),
        _ => element,
    }
}

/// `element` laying out its content as an element styled `style` does, in
/// a content box `width` pixels wide: one under another, as flex items, in
/// a grid, or in a line.
fn layout_box(style: &css::ComputedStyle, width: f32, element: Div) -> Div {
    let gap = |gap: &Option<css::Length>| gap.as_ref().map(|gap| definite(gap, width));
    let mut element = match style.display {
        css::Display::Flex | css::Display::InlineFlex => {
            let mut element = element.flex();
            let target = element.style();
            target.flex_direction = Some(match style.flex_direction {
                css::FlexDirection::Row => gpui::FlexDirection::Row,
                css::FlexDirection::RowReverse => gpui::FlexDirection::RowReverse,
                css::FlexDirection::Column => gpui::FlexDirection::Column,
                css::FlexDirection::ColumnReverse => gpui::FlexDirection::ColumnReverse,
            });
            target.flex_wrap = Some(match style.flex_wrap {
                css::FlexWrap::NoWrap => gpui::FlexWrap::NoWrap,
                css::FlexWrap::Wrap => gpui::FlexWrap::Wrap,
                css::FlexWrap::WrapReverse => gpui::FlexWrap::WrapReverse,
            });
            target.justify_content = content_alignment(style.justify_content);
            target.align_content = content_alignment(style.align_content);
            target.align_items = item_alignment(style.align_items);
            element
        }
        css::Display::Grid | css::Display::InlineGrid => match grid_plan(style, width) {
            GridPlan::Centered(_) => element.flex().flex_col(),
            GridPlan::Columns(columns) => element.grid().grid_cols(columns),
        },
        css::Display::TableRow => element.flex().flex_row(),
        css::Display::Inline => return inline_row(style, element),
        _ => return element.block(),
    };
    let target = element.style();
    target.gap.width = gap(&style.column_gap);
    target.gap.height = gap(&style.row_gap);
    element
}

/// A property of the selected node, as the inspector shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Property {
    label: SharedString,
    /// The heading the inspector lists it under.
    group: &'static str,
    kind: Kind,
    target: PropertyTarget,
    /// What it's set to: for a boolean attribute of an element, `true` when
    /// it's there.
    value: String,
    /// Whether the value is a Ruby string shown as its text.
    as_text: bool,
}

impl Property {
    /// Whether the inspector shows it as a check box: an option that's on
    /// or off, and not set to Ruby that decides.
    fn is_flag(&self) -> bool {
        self.kind == Kind::Flag && matches!(self.value.as_str(), "" | "true" | "false")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PropertyTarget {
    Attribute(String),
    Text,
    Argument(ArgumentSlot),
    Ruby,
    /// A CSS property of the node's style.
    Style(String),
}

/// The inspector's description of a node.
struct Description {
    title: String,
    subtitle: &'static str,
    properties: Vec<Property>,
}

/// The attributes every element takes, under their headings.
const ATTRIBUTE_GROUPS: &[(&str, &[Def])] = &[
    (DATA_GROUP, catalog::HOTWIRE_ATTRIBUTES),
    ("Accessibility", catalog::ACCESSIBILITY_ATTRIBUTES),
    ("Global", catalog::GLOBAL_ATTRIBUTES),
];

/// Where the inspector shows a group: what a node is and says first, then
/// how it looks, then how Turbo and Stimulus drive it, and the attributes
/// set least often last.
fn group_rank(group: &str) -> usize {
    match group {
        "Properties" | "Arguments" => 0,
        "Options" => 1,
        "HTML Attributes" => 2,
        "Style" => 3,
        DATA_GROUP => 4,
        "Accessibility" => 5,
        "Global" => 6,
        _ => 2,
    }
}

/// The group of `data-*` attributes: the ones Turbo and Stimulus read, and
/// any others a node has.
const DATA_GROUP: &str = "Data";

fn is_data_attribute(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("data-")
}

/// The attribute named by what's typed in the Data group's add row: `confirm`
/// and `data-confirm` both name `data-confirm`. Spaces and underscores
/// become dashes, as attribute names have neither.
fn data_attribute_name(typed: &str) -> Option<String> {
    let typed = typed.trim().trim_end_matches(':').trim_matches('"');
    let name = typed
        .strip_prefix("data-")
        .unwrap_or(typed)
        .split(|character: char| character.is_whitespace() || character == '_')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    (!name.is_empty()).then(|| format!("data-{name}"))
}

/// What names and styles an element, listed first. Its CSS is set with
/// classes from the app's stylesheets; `style` is a single row for what's
/// left.
const IDENTITY: &[Def] = &[
    Def {
        name: "id",
        kind: Kind::Text,
    },
    Def {
        name: "class",
        kind: Kind::Text,
    },
    Def {
        name: "style",
        kind: Kind::Text,
    },
];

/// The attributes an element of `tag` can take, under their headings: its
/// own first, then the ones every element takes.
fn attribute_defs(tag: &str) -> Vec<(&'static str, &'static [Def])> {
    let mut groups = vec![
        ("Properties", IDENTITY),
        ("Properties", catalog::tag_attributes(tag)),
    ];
    groups.extend(ATTRIBUTE_GROUPS.iter().copied());
    groups
}

fn describe(node: &Node) -> Description {
    let mut description = describe_properties(node);
    // A style the inspector can read is shown property by property, in a
    // group of its own; one with ERB or Ruby in it stays a single row.
    if let Some(styling) = styling(node).filter(|styling| styling.editable) {
        description.properties.retain(|property| {
            !matches!(
                &property.target,
                PropertyTarget::Attribute(name)
                    | PropertyTarget::Argument(ArgumentSlot::Keyword(name))
                    if name == "style"
            )
        });
        description.properties.extend(style_properties(&styling));
    }
    // A stable sort, so each group keeps its own order.
    description
        .properties
        .sort_by_key(|property| group_rank(property.group));
    description
}

fn describe_properties(node: &Node) -> Description {
    match &node.kind {
        NodeKind::Element {
            tag, attributes, ..
        } => {
            let tag_name = tag.to_ascii_lowercase();
            let mut properties = Vec::new();
            let holds_text = match node.children.as_slice() {
                [child] => matches!(child.kind, NodeKind::Text(_)),
                [] => node.inner.is_some(),
                _ => false,
            };
            if holds_text {
                properties.push(Property {
                    label: "Text".into(),
                    group: "Properties",
                    kind: Kind::Text,
                    target: PropertyTarget::Text,
                    value: match node.children.first().map(|child| &child.kind) {
                        Some(NodeKind::Text(text)) => text.clone(),
                        _ => String::new(),
                    },
                    as_text: true,
                });
            }
            let groups = attribute_defs(&tag_name);
            let listed = |name: &str| {
                groups
                    .iter()
                    .any(|(_, defs)| defs.iter().any(|def| def.name.eq_ignore_ascii_case(name)))
            };
            let attribute = |def: &Def, group: &'static str| {
                let existing = node.attribute(def.name);
                let value = if def.kind == Kind::Flag {
                    existing.map(|_| "true".to_string()).unwrap_or_default()
                } else {
                    existing
                        .and_then(|attribute| attribute.value.clone())
                        .unwrap_or_default()
                };
                Property {
                    label: def.name.into(),
                    group,
                    kind: def.kind,
                    target: PropertyTarget::Attribute(def.name.to_string()),
                    value,
                    as_text: true,
                }
            };
            let mut seen = Vec::<&str>::new();
            let (own, shared) = groups.split_at(2);
            for (group, defs) in own {
                for def in defs.iter() {
                    if !seen.contains(&def.name) {
                        seen.push(def.name);
                        properties.push(attribute(def, group));
                    }
                }
            }
            // The attributes it has that aren't listed come after its own,
            // and its `data-*` ones after the listed data attributes.
            let unlisted = attributes
                .iter()
                .filter(|existing| !existing.name.is_empty() && !listed(&existing.name))
                .map(|existing| Property {
                    label: existing.name.clone().into(),
                    group: if is_data_attribute(&existing.name) {
                        DATA_GROUP
                    } else {
                        "Properties"
                    },
                    kind: Kind::Text,
                    target: PropertyTarget::Attribute(existing.name.clone()),
                    value: existing.value.clone().unwrap_or_default(),
                    as_text: true,
                })
                .collect::<Vec<_>>();
            let (data, others): (Vec<_>, Vec<_>) = unlisted
                .into_iter()
                .partition(|property| property.group == DATA_GROUP);
            properties.extend(others);
            for (group, defs) in shared {
                for def in defs.iter() {
                    if !seen.contains(&def.name) {
                        seen.push(def.name);
                        properties.push(attribute(def, group));
                    }
                }
            }
            properties.extend(data);
            Description {
                title: format!("<{}>", tag.to_ascii_lowercase()),
                subtitle: "HTML element",
                properties,
            }
        }
        NodeKind::Text(text) => Description {
            title: "Text".to_string(),
            subtitle: "Text",
            properties: vec![Property {
                label: "Text".into(),
                group: "Properties",
                kind: Kind::Text,
                target: PropertyTarget::Text,
                value: text.clone(),
                as_text: true,
            }],
        },
        NodeKind::Comment(_) => Description {
            title: "Comment".to_string(),
            subtitle: "Comment",
            properties: Vec::new(),
        },
        NodeKind::Output(ruby)
        | NodeKind::Code(ruby)
        | NodeKind::Block { ruby, .. }
        | NodeKind::Branch(ruby) => {
            if let Some(call) = node.helper()
                && let Some(spec) = call.spec()
            {
                let positional = call.positional().collect::<Vec<_>>();
                let mut properties = Vec::new();
                let count = spec.arguments.len().max(positional.len());
                for index in 0..count {
                    let label = spec
                        .arguments
                        .get(index)
                        .map(|label| SharedString::from(*label))
                        .unwrap_or_else(|| format!("Argument {}", index + 1).into());
                    let (value, as_text) = match positional.get(index) {
                        Some(argument) => argument_text(&argument.value),
                        None => (String::new(), TEXT_ARGUMENTS.contains(&label.as_ref())),
                    };
                    properties.push(Property {
                        label,
                        group: "Arguments",
                        kind: if as_text { Kind::Text } else { Kind::Ruby },
                        target: PropertyTarget::Argument(ArgumentSlot::Positional(index)),
                        value,
                        as_text,
                    });
                }
                // Every option the helper takes is listed, set or not: its
                // own, then the HTML attributes of the tag it makes, which
                // it takes among them.
                let takes_attributes = catalog::helper_takes_attributes(&call.name);
                let tag = helper_tag(&call, spec.look);
                let mut groups = Vec::new();
                if takes_attributes {
                    groups.push(("Options", IDENTITY));
                }
                groups.push(("Options", catalog::helper_options(&call.name)));
                let own_groups = groups.len();
                if takes_attributes {
                    if !tag.is_empty() {
                        groups.push(("HTML Attributes", catalog::tag_attributes(&tag)));
                    }
                    groups.extend(ATTRIBUTE_GROUPS.iter().copied());
                }
                let option = |key: &str, kind: Kind, group: &'static str| {
                    let (value, as_text) = match call.keyword(key) {
                        Some(argument) => argument_text(&argument.value),
                        None => (String::new(), kind.is_text()),
                    };
                    Property {
                        label: key.to_string().into(),
                        group,
                        kind,
                        target: PropertyTarget::Argument(ArgumentSlot::Keyword(key.to_string())),
                        value,
                        as_text,
                    }
                };
                let listed = |key: &str| {
                    groups
                        .iter()
                        .any(|(_, defs)| defs.iter().any(|def| def.name == key))
                };
                // The options it's given that aren't listed come after its
                // own, and its `data-*` ones after the listed data
                // attributes.
                let (data, others): (Vec<&String>, Vec<&String>) = call
                    .arguments
                    .iter()
                    .filter_map(|argument| argument.key.as_ref())
                    .filter(|key| !listed(key))
                    .partition(|key| takes_attributes && is_data_attribute(key));
                let mut seen = Vec::<&str>::new();
                for (index, (group, defs)) in groups.iter().enumerate() {
                    for def in defs.iter() {
                        if !seen.contains(&def.name) {
                            seen.push(def.name);
                            properties.push(option(def.name, def.kind, group));
                        }
                    }
                    if index + 1 == own_groups {
                        for key in &others {
                            properties.push(option(key, Kind::Ruby, "Options"));
                        }
                    }
                }
                for key in &data {
                    properties.push(option(key, Kind::Ruby, DATA_GROUP));
                }
                return Description {
                    title: match &call.receiver {
                        Some(receiver) => format!("{receiver}.{}", call.name),
                        None => call.name.clone(),
                    },
                    subtitle: "Rails helper",
                    properties,
                };
            }
            let (title, subtitle) = match &node.kind {
                NodeKind::Output(_) => ("<%= %>", "Ruby output"),
                NodeKind::Code(_) => ("<% %>", "Ruby code"),
                NodeKind::Block { .. } => ("Block", "Ruby block"),
                _ => ("Clause", "Clause of a Ruby block"),
            };
            Description {
                title: title.to_string(),
                subtitle,
                properties: vec![Property {
                    label: "Ruby".into(),
                    group: "Properties",
                    kind: Kind::Ruby,
                    target: PropertyTarget::Ruby,
                    value: ruby.code.clone(),
                    as_text: false,
                }],
            }
        }
    }
}

/// The inspector of the node starting at `node_start`.
struct Inspector {
    node_start: usize,
    title: String,
    subtitle: &'static str,
    properties: Vec<Property>,
}

impl Inspector {
    fn property(&self, target: &PropertyTarget) -> Option<&Property> {
        self.properties
            .iter()
            .find(|property| &property.target == target)
    }
}

/// Whether `property` is among the ones the inspector's filter finds.
fn matches_filter(property: &Property, filter: &str) -> bool {
    let filter = filter.trim();
    filter.is_empty()
        || property
            .label
            .to_lowercase()
            .contains(&filter.to_lowercase())
}

/// Whether the inspector opens the group `title` of `properties` until it's
/// opened or closed by hand: the node's own properties, and any group with
/// one set.
fn group_open_by_default(title: &str, properties: &[Property]) -> bool {
    matches!(title, "Properties" | "Arguments" | "Options")
        || properties
            .iter()
            .any(|property| property.group == title && !property.value.is_empty())
}

/// Moves `offset` past `applied`, edits made one after the other, each as
/// its range and the length of what replaced it.
fn shift(offset: usize, applied: &[(Range<usize>, usize)]) -> usize {
    applied.iter().fold(offset, |offset, (range, new_length)| {
        if range.end <= offset {
            offset - range.len() + new_length
        } else {
            offset
        }
    })
}

pub(crate) struct ErbDesigner {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    buffer: Entity<Buffer>,
    focus_handle: FocusHandle,
    palette_scroll: ScrollHandle,
    canvas_scroll: ScrollHandle,
    inspector_scroll: ScrollHandle,
    search: Entity<InputField>,
    /// The view's nodes, or why Herb can't read it.
    document: Result<Vec<Node>, String>,
    /// The selected node, by where it starts.
    selected: Option<usize>,
    drop_target: Option<DropTarget>,
    /// The drop target the drag move being handled has found so far: every
    /// node under the pointer hears the move, the outermost first.
    drop_candidate: Option<DropTarget>,
    /// The innermost node under the pointer, by where it starts.
    hovered: Option<usize>,
    inspector: Option<Inspector>,
    /// The one field the inspector edits a value in, shown in the row being
    /// typed in.
    property_editor: Entity<InputField>,
    /// The row being typed in.
    editing: Option<PropertyTarget>,
    property_filter: Entity<InputField>,
    /// The name and value fields of the Data group's last row, which adds
    /// a `data-*` attribute.
    data_name: Entity<InputField>,
    data_value: Entity<InputField>,
    /// The inspector's groups opened (`true`) or closed by hand. They stay so
    /// when a value set in them changes how they would start.
    opened_groups: HashMap<&'static str, bool>,
    /// The palette's sections the user opened; they start collapsed.
    opened_sections: HashSet<Section>,
    palette_width: Pixels,
    inspector_width: Pixels,
    /// The width of the inspector's names column.
    label_width: Pixels,
    context_menu: Option<(Entity<ContextMenu>, gpui::Point<Pixels>, Subscription)>,
    /// The stylesheets of the page the view is drawn on, and the layout's
    /// elements around it.
    page_styles: css::PageStyles,
    /// Counts the changes of the view and of its page's stylesheets, which
    /// its styles are computed again for.
    document_version: usize,
    styles_version: usize,
    page: Option<ComputedPage>,
    /// The size of the canvas, as it was last laid out, which the page is
    /// as wide as.
    canvas_size: Rc<Cell<gpui::Size<Pixels>>>,
    /// The fonts installed, which a `font-family` takes the first of.
    font_names: HashSet<String>,
    /// Whether the remote stylesheets read from their copies have been
    /// fetched again.
    refreshed_remote: bool,
    /// Whether the page is drawn as for a user who prefers dark colors.
    dark_page: bool,
    palette_open: bool,
    inspector_open: bool,
    _stylesheets_task: Task<()>,
    _refresh_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl ErbDesigner {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        buffer: Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let buffer_subscription = cx.subscribe_in(
            &buffer,
            window,
            |this, _, event: &BufferEvent, window, cx| match event {
                BufferEvent::Edited { .. } | BufferEvent::Reloaded => this.reparse(window, cx),
                BufferEvent::Saved => {
                    // The view's own `<style>` elements are read from disk.
                    this.load_page_styles(window, cx);
                    cx.emit(ItemEvent::UpdateTab);
                }
                BufferEvent::DirtyChanged | BufferEvent::FileHandleChanged => {
                    cx.emit(ItemEvent::UpdateTab);
                }
                _ => {}
            },
        );
        let search = cx.new(|cx| {
            InputField::new(window, cx, "Search components…").start_icon(IconName::MagnifyingGlass)
        });
        let focus_handle = cx.focus_handle();
        let project_subscription = cx.subscribe_in(
            &project,
            window,
            |this, _, event: &project::Event, window, cx| {
                if let project::Event::WorktreeUpdatedEntries(_, changes) = event
                    && changes.iter().any(|(path, _, _)| {
                        let path = path.as_unix_str();
                        path.ends_with(".css") || path.contains("app/views/layouts/")
                    })
                {
                    this.load_page_styles(window, cx);
                }
            },
        );
        let property_editor = cx.new(|cx| InputField::new(window, cx, ""));
        let property_filter = cx.new(|cx| {
            InputField::new(window, cx, "Filter properties…").start_icon(IconName::MagnifyingGlass)
        });
        let data_name = cx.new(|cx| InputField::new(window, cx, "data-…"));
        let data_value = cx.new(|cx| InputField::new(window, cx, "value"));
        // A value is written when its field is left, unless it was left for
        // itself, as when another row is clicked and it moves there.
        let blur_subscription = {
            let this = cx.weak_entity();
            let editor = property_editor.read(cx).editor().clone();
            editor.clone().subscribe(
                Box::new(move |event, window, cx| {
                    if event == ErasedEditorEvent::Blurred
                        && !editor.focus_handle(cx).contains_focused(window, cx)
                    {
                        this.update(cx, |this, cx| {
                            this.commit_editing(window, cx);
                            this.editing = None;
                            cx.notify();
                        })
                        .log_err();
                    }
                }),
                window,
                cx,
            )
        };
        let mut subscriptions = vec![buffer_subscription, project_subscription, blur_subscription];
        subscriptions.extend(redraw_on_edit([&search, &property_filter], window, cx));
        let mut this = Self {
            workspace,
            project,
            buffer,
            focus_handle,
            palette_scroll: ScrollHandle::new(),
            canvas_scroll: ScrollHandle::new(),
            inspector_scroll: ScrollHandle::new(),
            search,
            document: Ok(Vec::new()),
            selected: None,
            drop_target: None,
            drop_candidate: None,
            hovered: None,
            inspector: None,
            property_editor,
            editing: None,
            property_filter,
            data_name,
            data_value,
            opened_groups: HashMap::default(),
            opened_sections: HashSet::default(),
            palette_width: PALETTE_WIDTH,
            inspector_width: INSPECTOR_WIDTH,
            label_width: LABEL_WIDTH,
            context_menu: None,
            page_styles: css::PageStyles::default(),
            document_version: 0,
            styles_version: 0,
            page: None,
            canvas_size: Rc::new(Cell::new(gpui::size(px(800.), px(600.)))),
            font_names: HashSet::new(),
            refreshed_remote: false,
            dark_page: false,
            palette_open: true,
            inspector_open: true,
            _stylesheets_task: Task::ready(()),
            _refresh_task: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.reparse(window, cx);
        this.load_page_styles(window, cx);
        this
    }

    fn load_page_styles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self
            .buffer
            .read(cx)
            .file()
            .and_then(|file| file.as_local())
            .map(|file| file.abs_path(cx))
        else {
            return;
        };
        let styles = css::load_page_styles(path, cx);
        self._stylesheets_task = cx.spawn_in(window, async move |this, cx| {
            let styles = styles.await;
            this.update_in(cx, |this, window, cx| {
                let cached = styles.cached_remote.clone();
                this.page_styles = styles;
                this.styles_version += 1;
                cx.notify();
                if !this.refreshed_remote && !cached.is_empty() {
                    this.refreshed_remote = true;
                    this.refresh_remote_stylesheets(cached, window, cx);
                }
            })
            .log_err();
        });
    }

    /// Fetches the remote stylesheets read from their copies again, as they
    /// may have changed since, and draws the page with them if they did.
    fn refresh_remote_stylesheets(
        &mut self,
        urls: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let refresh = css::refresh_remote_stylesheets(urls, cx);
        self._refresh_task = cx.spawn_in(window, async move |this, cx| {
            if refresh.await {
                this.update_in(cx, |this, window, cx| this.load_page_styles(window, cx))
                    .log_err();
            }
        });
    }

    /// Computes the styles of the view's elements again, when the view, its
    /// stylesheets, the canvas's size or its light or dark switch changed.
    fn update_page(&mut self, window: &Window) {
        let size = self.canvas_size.get();
        let dark = self.dark_page;
        let key = PageKey {
            document: self.document_version,
            styles: self.styles_version,
            width: f32::from(size.width).round(),
            height: f32::from(size.height).round(),
            dark,
        };
        if self.page.as_ref().is_some_and(|page| page.key == key) {
            return;
        }
        if self.font_names.is_empty() {
            self.font_names = window.text_system().all_font_names().into_iter().collect();
        }
        let mut tree = css::ElementTree::default();
        let mut parent = None;
        let mut ancestors = Vec::new();
        for ancestor in &self.page_styles.ancestors {
            let index = tree.add(parent, &ancestor.tag, ancestor.attributes.clone());
            ancestors.push(index);
            parent = Some(index);
        }
        let mut elements = HashMap::default();
        add_page_elements(&mut tree, &mut elements, self.nodes(), parent);
        let environment = css::Environment {
            viewport_width: key.width,
            viewport_height: key.height,
            dark,
        };
        let styles = self.page_styles.compute(&tree, &environment);
        let mut root = css::ComputedStyle::initial();
        root.display = css::Display::Block;
        root.color = css::system_color("canvastext", dark);
        root.dark = dark;
        self.page = Some(ComputedPage {
            key,
            styles,
            elements,
            ancestors,
            root,
        });
    }

    /// The computed style of the element `node` puts on the page.
    fn element_style(&self, node: &Node) -> Option<&css::ComputedStyle> {
        let page = self.page.as_ref()?;
        page.styles
            .computed
            .get(*page.elements.get(&node.range.start)?)
    }

    /// What the author stylesheets give `node`.
    fn applied_styles(&self, node: &Node) -> Vec<css::Applied> {
        let Some(page) = &self.page else {
            return Vec::new();
        };
        page.elements
            .get(&node.range.start)
            .and_then(|index| page.styles.applied.get(*index))
            .map(|applied| applied.iter().map(css::Applied::from).collect())
            .unwrap_or_default()
    }

    /// The font a `font-family` list draws with: its first installed family,
    /// with the generic ones as the browser takes them.
    fn font_family(&self, families: &[String], cx: &App) -> SharedString {
        let installed = |name: &str| self.font_names.contains(name);
        let system = || -> SharedString {
            if cfg!(target_os = "macos") {
                ".SystemUIFont".into()
            } else {
                theme::theme_settings(cx).ui_font(cx).family.clone()
            }
        };
        for family in families {
            match family.to_ascii_lowercase().as_str() {
                "system-ui" | "-apple-system" | "blinkmacsystemfont" | "ui-sans-serif" => {
                    return system();
                }
                "sans-serif" => {
                    return if installed("Helvetica") {
                        "Helvetica".into()
                    } else {
                        system()
                    };
                }
                "serif" | "ui-serif" => {
                    return ["Times New Roman", "Times"]
                        .into_iter()
                        .find(|name| installed(name))
                        .map_or_else(system, SharedString::from);
                }
                "monospace" | "ui-monospace" => {
                    return theme::theme_settings(cx).buffer_font(cx).family.clone();
                }
                _ if installed(family) => return family.clone().into(),
                _ => {}
            }
        }
        ["Times New Roman", "Times"]
            .into_iter()
            .find(|name| installed(name))
            .map_or_else(system, SharedString::from)
    }

    /// Adds `class` to the selected node's classes, or takes it out.
    fn toggle_selected_class(&mut self, class: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_editing(window, cx);
        let Some(property) = self.inspector.as_ref().and_then(|inspector| {
            inspector
                .properties
                .iter()
                .find(|property| is_class_field(property))
                .cloned()
        }) else {
            return;
        };
        let classes = toggle_class(&property.value, class);
        self.write_property(&property, &classes, window, cx);
    }

    fn nodes(&self) -> &[Node] {
        self.document.as_deref().unwrap_or_default()
    }

    fn selected_node(&self) -> Option<&Node> {
        node_at(self.nodes(), self.selected?)
    }

    fn view_path(&self, cx: &App) -> Option<String> {
        let file = self.buffer.read(cx).file()?;
        Some(file.path().as_unix_str().to_string())
    }

    fn reparse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.document = parse_view(&self.buffer.read(cx).text());
        self.document_version += 1;
        if self.selected_node().is_none() {
            self.selected = None;
        }
        self.sync_inspector(window, cx);
        cx.notify();
    }

    fn selected_point(&self, cx: &App) -> Option<Point> {
        let start = self.selected_node()?.range.start;
        let snapshot = self.buffer.read(cx).snapshot();
        Some(snapshot.offset_to_point(start.min(snapshot.len())))
    }

    fn select(&mut self, start: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected != start {
            let applied = self.commit_inspector(window, cx);
            self.selected = start.map(|start| shift(start, &applied));
            self.sync_inspector(window, cx);
        }
        cx.notify();
    }

    fn show_error(&self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        self.workspace
            .update(cx, |workspace, cx| workspace.show_error(message, cx))
            .log_err();
    }

    fn show_in_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_inspector(window, cx);
        visual_editor::show_code_deferred(self.workspace.clone(), cx.entity_id(), window, cx);
    }

    /// Opens the controller action the selected control goes to, writing an
    /// empty one when the controller lacks it. Returns whether the control
    /// goes to one.
    fn open_controller_action(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(view_path) = self.view_path(cx) else {
            return false;
        };
        let Some(start) = self.selected else {
            return false;
        };
        let Some(target) =
            controller_action::controller_action(&ancestry(self.nodes(), start), &view_path)
        else {
            return false;
        };
        let Some(view_abs_path) = self
            .buffer
            .read(cx)
            .file()
            .and_then(|file| file.as_local())
            .map(|file| file.abs_path(cx))
        else {
            return false;
        };
        let view_abs_path = view_abs_path.to_string_lossy().to_string();
        let Some(app_root) = view_abs_path
            .find("/app/views/")
            .and_then(|index| view_abs_path.get(..index))
        else {
            return false;
        };
        let app_root = PathBuf::from(app_root);
        self.commit_inspector(window, cx);
        let fs = self.project.read(cx).fs().clone();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let mut found = None;
            for controller in &target.controllers {
                let path = app_root
                    .join("app/controllers")
                    .join(format!("{controller}_controller.rb"));
                if fs.is_file(&path).await {
                    found = Some(path);
                    break;
                }
            }
            let Some(controller_path) = found else {
                let name = target
                    .controllers
                    .first()
                    .map(String::as_str)
                    .unwrap_or_default();
                this.update(cx, |this, cx| {
                    this.show_error(
                        format!(
                            "The app has no {}Controller in app/controllers.",
                            camelize(name)
                        ),
                        cx,
                    )
                })?;
                return anyhow::Ok(());
            };
            let item = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_abs_path(
                        controller_path,
                        OpenOptions {
                            focus: Some(true),
                            ..Default::default()
                        },
                        window,
                        cx,
                    )
                })?
                .await?;
            let Some(editor) = item.downcast::<Editor>() else {
                return anyhow::Ok(());
            };
            editor.update_in(cx, |editor, window, cx| {
                let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
                    return;
                };
                let source = buffer.read(cx).text();
                let cursor = match controller_action::action_location(&source, &target.actions) {
                    Some(ActionLocation::Defined(point)) => point,
                    Some(ActionLocation::Missing { at, text, cursor }) => {
                        buffer.update(cx, |buffer, cx| buffer.edit([(at..at, text)], None, cx));
                        cursor
                    }
                    None => return,
                };
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::center()),
                    window,
                    cx,
                    |selections| selections.select_ranges([cursor..cursor]),
                );
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
        true
    }

    /// Whether something is being typed in one of the designer's fields.
    fn typing(&self, window: &Window, cx: &App) -> bool {
        [
            &self.search,
            &self.property_editor,
            &self.property_filter,
            &self.data_name,
            &self.data_value,
        ]
        .into_iter()
        .any(|input| input.focus_handle(cx).contains_focused(window, cx))
    }

    // Changing the view

    /// Makes `edit`, selects the node it says, and reads the view again.
    fn apply_view_edit(&mut self, edit: ViewEdit, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer
            .update(cx, |buffer, cx| buffer.edit(edit.edits, None, cx));
        self.selected = edit.select;
        self.reparse(window, cx);
        window.focus(&self.focus_handle, cx);
    }

    /// Makes one edit for a property and reads the view again.
    fn apply_property_edit(
        &mut self,
        (range, new_text): (Range<usize>, String),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Range<usize>, usize) {
        let new_length = new_text.len();
        self.buffer.update(cx, |buffer, cx| {
            buffer.edit([(range.clone(), new_text)], None, cx)
        });
        self.reparse(window, cx);
        (range, new_length)
    }

    /// Where a component added without a place goes: in the body of a
    /// layout, and at the end of other views.
    fn default_target(&self) -> Option<DropTarget> {
        fn find_body(nodes: &[Node]) -> Option<&Node> {
            nodes.iter().find_map(|node| {
                if node.tag().as_deref() == Some("body") {
                    Some(node)
                } else {
                    find_body(&node.children)
                }
            })
        }
        find_body(self.nodes()).map(|body| DropTarget {
            node: body.range.start,
            placement: Placement::Inside,
        })
    }

    /// Where a double-clicked component goes: in the selected node when it
    /// holds others, and after it otherwise.
    fn selection_target(&self) -> Option<DropTarget> {
        let node = self.selected_node()?;
        Some(DropTarget {
            node: node.range.start,
            placement: if holds_components(node) {
                Placement::Inside
            } else {
                Placement::After
            },
        })
    }

    fn insert_component(
        &mut self,
        index: usize,
        target: Option<DropTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(component) = COMPONENTS.get(index) else {
            return;
        };
        if let Err(error) = &self.document {
            self.show_error(self.unreadable_message(error), cx);
            return;
        }
        let applied = self.commit_inspector(window, cx);
        let target = target
            .map(|target| DropTarget {
                node: shift(target.node, &applied),
                ..target
            })
            .or_else(|| self.default_target());
        let text = self.buffer.read(cx).text();
        let nodes = self.nodes();
        let view_path = self.view_path(cx);
        let edit = match target {
            Some(target) => {
                let mut ancestors = ancestry(nodes, target.node);
                let Some(node) = ancestors.last().copied() else {
                    return;
                };
                if target.placement != Placement::Inside {
                    ancestors.pop();
                }
                let context = insert_context(&ancestors, view_path.as_deref());
                insert(
                    &text,
                    Some(node),
                    target.placement,
                    &(component.snippet)(&context),
                )
            }
            None => {
                let context = insert_context(&[], view_path.as_deref());
                insert(
                    &text,
                    None,
                    Placement::Inside,
                    &(component.snippet)(&context),
                )
            }
        };
        if let Some(edit) = edit {
            self.apply_view_edit(edit, window, cx);
        }
    }

    fn move_node_to(
        &mut self,
        start: usize,
        target: Option<DropTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let applied = self.commit_inspector(window, cx);
        let start = shift(start, &applied);
        let target = target
            .map(|target| DropTarget {
                node: shift(target.node, &applied),
                ..target
            })
            .or_else(|| self.default_target());
        let text = self.buffer.read(cx).text();
        let nodes = self.nodes();
        let Some(node) = node_at(nodes, start) else {
            return;
        };
        let target_node = target.and_then(|target| node_at(nodes, target.node));
        let placement = target.map_or(Placement::Inside, |target| target.placement);
        if let Some(edit) = move_node(&text, node, target_node, placement) {
            self.apply_view_edit(edit, window, cx);
        }
    }

    fn delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let applied = self.commit_inspector(window, cx);
        let Some(start) = self.selected.map(|start| shift(start, &applied)) else {
            return;
        };
        let text = self.buffer.read(cx).text();
        let ancestors = ancestry(self.nodes(), start);
        let Some(node) = ancestors.last().copied() else {
            return;
        };
        if !node.stands_alone() {
            self.show_error(
                "A clause such as else goes with its block. Switch to Code to take it out.",
                cx,
            );
            return;
        }
        let mut edit = delete(&text, node);
        // The node's parent starts before it, so the deletion doesn't move it.
        edit.select = ancestors
            .len()
            .checked_sub(2)
            .and_then(|index| ancestors.get(index))
            .map(|parent| parent.range.start);
        self.apply_view_edit(edit, window, cx);
    }

    fn duplicate_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let applied = self.commit_inspector(window, cx);
        let Some(start) = self.selected.map(|start| shift(start, &applied)) else {
            return;
        };
        let text = self.buffer.read(cx).text();
        let Some(node) = node_at(self.nodes(), start).filter(|node| node.stands_alone()) else {
            return;
        };
        if let Some(edit) = duplicate(&text, node) {
            self.apply_view_edit(edit, window, cx);
        }
    }

    fn select_parent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(start) = self.selected else {
            cx.propagate();
            return;
        };
        let ancestors = ancestry(self.nodes(), start);
        let parent = ancestors
            .len()
            .checked_sub(2)
            .and_then(|index| ancestors.get(index))
            .map(|parent| parent.range.start);
        self.select(parent, window, cx);
    }

    fn unreadable_message(&self, error: &str) -> String {
        format!(
            "This view holds markup the visual editor can't show. Switch to Code to change it.\n{error}"
        )
    }

    // Dragging

    fn can_drop(&self, source: DragSource, target: DropTarget) -> bool {
        match source {
            DragSource::Component(_) => true,
            DragSource::Node(start) => node_at(self.nodes(), start).is_some_and(|node| {
                !(node.range.start <= target.node && target.node < node.range.end)
            }),
        }
    }

    /// Settles the drop target once every node under the pointer has heard
    /// the drag move.
    fn settle_drop_target(&mut self, cx: &mut Context<Self>) {
        if self.drop_target != self.drop_candidate {
            self.drop_target = self.drop_candidate;
            cx.notify();
        }
    }

    fn drop_dragged(
        &mut self,
        dragged: &DesignerDrag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.drop_target.take();
        self.drop_candidate = None;
        // A drag from another designer has its own view's offsets.
        if dragged.designer != cx.entity_id() {
            cx.notify();
            return;
        }
        match dragged.source {
            DragSource::Component(index) => self.insert_component(index, target, window, cx),
            DragSource::Node(start) => self.move_node_to(start, target, window, cx),
        }
        cx.notify();
    }

    // The inspector

    fn sync_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(node) = self.selected_node() else {
            self.inspector = None;
            self.stop_editing(window, cx);
            return;
        };
        let description = describe(node);
        let inspector = Inspector {
            node_start: node.range.start,
            title: description.title,
            subtitle: description.subtitle,
            properties: description.properties,
        };
        let same_node = self
            .inspector
            .as_ref()
            .is_some_and(|old| old.node_start == inspector.node_start);
        let editing_shown = self
            .editing
            .as_ref()
            .is_some_and(|target| inspector.property(target).is_some());
        self.inspector = Some(inspector);
        if !same_node || !editing_shown {
            self.stop_editing(window, cx);
        }
    }

    /// Closes the row being typed in, without writing it.
    fn stop_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.take().is_some()
            && self
                .property_editor
                .focus_handle(cx)
                .contains_focused(window, cx)
        {
            window.focus(&self.focus_handle, cx);
        }
    }

    /// Opens the row of `target` to type its value in.
    fn start_editing(
        &mut self,
        target: PropertyTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing.as_ref() == Some(&target) {
            return;
        }
        self.commit_editing(window, cx);
        let Some(property) = self
            .inspector
            .as_ref()
            .and_then(|inspector| inspector.property(&target))
            .cloned()
        else {
            return;
        };
        let placeholder = if property.as_text { "" } else { "Ruby" };
        let editor = self.property_editor.read(cx).editor().clone();
        editor.set_placeholder_text(placeholder, window, cx);
        self.property_editor
            .update(cx, |input, cx| input.set_text(&property.value, window, cx));
        self.editing = Some(target);
        window.focus(&self.property_editor.focus_handle(cx), cx);
        cx.notify();
    }

    /// Sets the property of `target` to `value` and writes it, as when it's
    /// picked from a list.
    fn set_property(
        &mut self,
        target: &PropertyTarget,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing.as_ref() == Some(target) {
            self.stop_editing(window, cx);
        } else {
            self.commit_editing(window, cx);
        }
        let Some(property) = self
            .inspector
            .as_ref()
            .and_then(|inspector| inspector.property(target))
            .cloned()
        else {
            return;
        };
        if property.value != value {
            self.write_property(&property, value, window, cx);
        }
    }

    /// Writes the row being typed in, and returns the edit made.
    fn commit_inspector(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<(Range<usize>, usize)> {
        self.commit_editing(window, cx).into_iter().collect()
    }

    /// Writes the row being typed in when its value was changed, and returns
    /// the edit made.
    fn commit_editing(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(Range<usize>, usize)> {
        let target = self.editing.clone()?;
        let property = self.inspector.as_ref()?.property(&target)?.clone();
        let value = self.property_editor.read(cx).text(cx);
        if value == property.value {
            return None;
        }
        self.write_property(&property, &value, window, cx)
    }

    /// Makes `value` the value of `property`, and returns the edit made.
    fn write_property(
        &mut self,
        property: &Property,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(Range<usize>, usize)> {
        let inspector = self.inspector.as_ref()?;
        let text = self.buffer.read(cx).text();
        let node = node_at(self.nodes(), inspector.node_start)?;
        let value = value.to_string();
        let edit = match &property.target {
            PropertyTarget::Attribute(name) if property.kind == Kind::Flag => {
                set_flag_attribute(&text, node, name, value == "true")
            }
            PropertyTarget::Attribute(name) => set_attribute(&text, node, name, &value),
            PropertyTarget::Text => {
                if value.trim().is_empty() && matches!(node.kind, NodeKind::Text(_)) {
                    delete(&text, node).edits.into_iter().next()
                } else {
                    set_text(&text, node, &value)
                }
            }
            PropertyTarget::Argument(slot) => node.helper().and_then(|call| {
                set_argument(&call, slot, &argument_code(&value, property.as_text))
            }),
            PropertyTarget::Ruby if value.trim().is_empty() => None,
            PropertyTarget::Ruby => set_ruby(node, value.trim()),
            PropertyTarget::Style(name) => styling(node)
                .filter(|styling| styling.editable)
                .and_then(|styling| {
                    set_style(
                        &text,
                        node,
                        &css::set_declaration(&styling.style, name, &value),
                    )
                }),
        };
        let Some(edit) = edit else {
            if let PropertyTarget::Argument(ArgumentSlot::Positional(_)) = property.target {
                self.show_error(
                    format!(
                        "{} can't be set before the arguments ahead of it.",
                        property.label
                    ),
                    cx,
                );
            }
            if self.editing.as_ref() == Some(&property.target) {
                self.property_editor
                    .update(cx, |input, cx| input.set_text(&property.value, window, cx));
            }
            return None;
        };
        Some(self.apply_property_edit(edit, window, cx))
    }

    fn editor_focused(&self, window: &Window, cx: &App) -> bool {
        self.editing.is_some()
            && self
                .property_editor
                .focus_handle(cx)
                .contains_focused(window, cx)
    }

    fn data_addition_focused(&self, window: &Window, cx: &App) -> bool {
        self.data_name.focus_handle(cx).contains_focused(window, cx)
            || self
                .data_value
                .focus_handle(cx)
                .contains_focused(window, cx)
    }

    /// Adds the `data-*` attribute typed in the Data group's last row: to an
    /// element as an attribute, and to a helper as an option.
    fn commit_data_addition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(inspector) = &self.inspector else {
            return;
        };
        let typed = self.data_name.read(cx).text(cx);
        let Some(name) = data_attribute_name(&typed) else {
            return;
        };
        let value = self.data_value.read(cx).text(cx);
        let text = self.buffer.read(cx).text();
        let Some(node) = node_at(self.nodes(), inspector.node_start) else {
            return;
        };
        let edit = match &node.kind {
            NodeKind::Element { .. } if value.is_empty() => {
                set_flag_attribute(&text, node, &name, true)
            }
            NodeKind::Element { .. } => set_attribute(&text, node, &name, &value),
            _ => node.helper().and_then(|call| {
                let code = if value.is_empty() {
                    "true".to_string()
                } else {
                    argument_code(&value, true)
                };
                set_argument(&call, &ArgumentSlot::Keyword(name), &code)
            }),
        };
        let (name_input, value_input) = (self.data_name.clone(), self.data_value.clone());
        if let Some(edit) = edit {
            self.apply_property_edit(edit, window, cx);
            name_input.update(cx, |input, cx| input.set_text("", window, cx));
            value_input.update(cx, |input, cx| input.set_text("", window, cx));
            window.focus(&name_input.focus_handle(cx), cx);
        }
    }

    fn filter_focused(&self, window: &Window, cx: &App) -> bool {
        self.property_filter
            .focus_handle(cx)
            .contains_focused(window, cx)
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor_focused(window, cx) {
            self.commit_editing(window, cx);
            self.stop_editing(window, cx);
        } else if self.data_addition_focused(window, cx) {
            self.commit_data_addition(window, cx);
        } else if self.filter_focused(window, cx) {
            // Enter in the filter opens the first property it finds.
            let filter = self.property_filter.read(cx).text(cx);
            let first = self.inspector.as_ref().and_then(|inspector| {
                inspector
                    .properties
                    .iter()
                    .find(|property| matches_filter(property, &filter))
                    .map(|property| property.target.clone())
            });
            if let Some(target) = first {
                self.start_editing(target, window, cx);
            }
        } else if self.selected.is_some() {
            self.show_in_code(window, cx);
        }
    }

    /// Escape: puts back what a field held, or clears the search, and goes
    /// back to the canvas.
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor_focused(window, cx) {
            self.stop_editing(window, cx);
        } else if self.data_addition_focused(window, cx) {
            window.focus(&self.focus_handle, cx);
        } else if self.filter_focused(window, cx) {
            self.property_filter
                .update(cx, |filter, cx| filter.set_text("", window, cx));
            window.focus(&self.focus_handle, cx);
        } else if self.search.focus_handle(cx).contains_focused(window, cx) {
            self.search
                .update(cx, |search, cx| search.set_text("", window, cx));
            window.focus(&self.focus_handle, cx);
        } else {
            cx.propagate();
        }
        cx.notify();
    }

    fn deploy_context_menu(
        &mut self,
        start: usize,
        position: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select(Some(start), window, cx);
        let stands_alone = self.selected_node().is_some_and(Node::stands_alone);
        let focus_handle = self.focus_handle.clone();
        let menu = ContextMenu::build(window, cx, move |menu, _, _| {
            menu.context(focus_handle)
                .action("Show in Code", ShowElementInCode.boxed_clone())
                .action("Select Parent", SelectParent.boxed_clone())
                .when(stands_alone, |menu| {
                    menu.separator()
                        .action("Duplicate", DuplicateElement.boxed_clone())
                        .action("Delete", DeleteElement.boxed_clone())
                })
        });
        window.focus(&menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, window, cx| {
                if this
                    .context_menu
                    .as_ref()
                    .is_some_and(|(menu, _, _)| menu.focus_handle(cx).contains_focused(window, cx))
                {
                    window.focus(&this.focus_handle, cx);
                }
                this.context_menu = None;
                cx.notify();
            });
        self.context_menu = Some((menu, position, subscription));
        cx.notify();
    }

    // Rendering: the palette

    fn render_palette(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let query = self.search.read(cx).text(cx).trim().to_lowercase();
        let designer = cx.entity_id();
        let mut items = Vec::new();
        for section in Section::ALL {
            let components = COMPONENTS
                .iter()
                .enumerate()
                .filter(|(_, component)| {
                    component.section == section
                        && (query.is_empty() || component.name.contains(query.as_str()))
                })
                .collect::<Vec<_>>();
            if components.is_empty() {
                continue;
            }
            // A search shows what it finds whatever was collapsed.
            let open = !query.is_empty() || self.opened_sections.contains(&section);
            items.push(
                h_flex()
                    .id(SharedString::from(format!(
                        "erb-palette-section-{}",
                        section.title()
                    )))
                    .w_full()
                    .gap_1()
                    .pt_2()
                    .pb_0p5()
                    .cursor_pointer()
                    .child(
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(
                        Label::new(section.title())
                            .size(LabelSize::Small)
                            .weight(FontWeight::SEMIBOLD)
                            .color(Color::Muted),
                    )
                    .child(div().flex_1())
                    .child(
                        Label::new(components.len().to_string())
                            .size(LabelSize::XSmall)
                            .color(Color::Placeholder),
                    )
                    .when(query.is_empty(), |header| {
                        header.on_click(cx.listener(move |this, _, _, cx| {
                            if !this.opened_sections.remove(&section) {
                                this.opened_sections.insert(section);
                            }
                            cx.notify();
                        }))
                    })
                    .into_any_element(),
            );
            if !open {
                continue;
            }
            for (index, component) in components {
                let label = SharedString::from(component.name);
                items.push(
                    h_flex()
                        .id(("erb-component", index))
                        .w_full()
                        .gap_1p5()
                        .px_1()
                        .py_0p5()
                        .rounded_sm()
                        .cursor_grab()
                        .hover(|style| style.bg(colors.ghost_element_hover))
                        .child(
                            Icon::new(component.icon)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(label.clone())
                                .size(LabelSize::Small)
                                .buffer_font(cx),
                        )
                        .tooltip(Tooltip::text(
                            "Drag onto the view, or double-click to add after the selection.",
                        ))
                        .on_drag(
                            DesignerDrag {
                                designer,
                                source: DragSource::Component(index),
                            },
                            move |_, _, _, cx| {
                                cx.new(|_| DragPreview {
                                    label: label.clone(),
                                })
                            },
                        )
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            if event.click_count() >= 2 {
                                let target = this.selection_target();
                                this.insert_component(index, target, window, cx);
                            }
                        }))
                        .into_any_element(),
                );
            }
        }
        if items.is_empty() {
            items.push(
                div()
                    .pt_2()
                    .child(
                        Label::new("No components match the search.")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .into_any_element(),
            );
        }
        v_flex()
            .relative()
            .flex_none()
            .w(self.palette_width)
            .h_full()
            .min_h_0()
            .child(self.resize_handle(SidePanel::Palette, cx))
            .border_r_1()
            .border_color(colors.border_variant)
            .child(div().flex_none().p_2().child(self.search.clone()))
            // The scrollbar goes on a wrapper rather than on the list: on the
            // list it would scroll with the items and count toward their height.
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .id("erb-palette")
                            .size_full()
                            .px_2()
                            .pb_2()
                            .gap_0p5()
                            .overflow_y_scroll()
                            .track_scroll(&self.palette_scroll)
                            .children(items),
                    )
                    .vertical_scrollbar_for(&self.palette_scroll, window, cx),
            )
            .into_any_element()
    }

    // Rendering: the canvas

    fn render_canvas(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let message = |text: String| {
            div()
                .p_2()
                .child(Label::new(text).size(LabelSize::Small).color(Color::Muted))
                .into_any_element()
        };
        let (content, background) = match &self.document {
            Err(error) => (
                message(self.unreadable_message(error)),
                colors.panel_background,
            ),
            Ok(nodes) if nodes.is_empty() => (
                message("The view is empty. Drag a component from the palette onto it.".into()),
                colors.panel_background,
            ),
            Ok(nodes) => (self.render_page(nodes, cx), self.page_background()),
        };
        let readable = self.document.is_ok();
        let unavailable = self.page_styles.unavailable.first().map(|url| {
            h_flex()
                .flex_none()
                .w_full()
                .px_2()
                .py_1()
                .gap_1()
                .border_b_1()
                .border_color(colors.border_variant)
                .child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::XSmall)
                        .color(Color::Warning),
                )
                .child(
                    Label::new(format!(
                        "Couldn't fetch {url}, so the page is drawn without it."
                    ))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
                )
        });
        let canvas_size = self.canvas_size.clone();
        // The page is as wide as the canvas, which is only known once it's
        // laid out: a new size draws the page again.
        let measure = canvas(
            move |bounds, window, _| {
                if canvas_size.get() != bounds.size {
                    canvas_size.set(bounds.size);
                    window.refresh();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .child(self.render_path_bar(cx))
            .children(unavailable)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(measure)
                    .child(
                        v_flex()
                            .id("erb-canvas")
                            .size_full()
                            .bg(background)
                            .overflow_y_scroll()
                            .track_scroll(&self.canvas_scroll)
                            // Nodes stop the moves over them, so the canvas
                            // hears only the ones over no node.
                            .on_mouse_move(cx.listener(|this, _: &MouseMoveEvent, _, cx| {
                                if this.hovered.take().is_some() {
                                    cx.notify();
                                }
                            }))
                            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                if !hovered && this.hovered.take().is_some() {
                                    cx.notify();
                                }
                            }))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                window.focus(&this.focus_handle, cx);
                                this.select(None, window, cx);
                            }))
                            .when(readable, |canvas| {
                                canvas.on_drop(cx.listener(
                                    |this, dragged: &DesignerDrag, window, cx| {
                                        this.drop_dragged(dragged, window, cx)
                                    },
                                ))
                            })
                            .child(content),
                    )
                    .vertical_scrollbar_for(&self.canvas_scroll, window, cx),
            )
            .into_any_element()
    }

    fn render_path_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let ancestors = self
            .selected
            .map(|start| ancestry(self.nodes(), start))
            .unwrap_or_default();
        let mut parts = Vec::new();
        let last = ancestors.len().saturating_sub(1);
        for (index, node) in ancestors.iter().enumerate() {
            if index > 0 {
                parts.push(
                    Icon::new(IconName::ChevronRight)
                        .size(IconSize::XSmall)
                        .color(Color::Muted)
                        .into_any_element(),
                );
            }
            let start = node.range.start;
            parts.push(
                Button::new(("erb-path", index), shorten(&node_label(node), 28))
                    .label_size(LabelSize::Small)
                    .start_icon(
                        Icon::new(node_icon(node))
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .color(if index == last {
                        Color::Default
                    } else {
                        Color::Muted
                    })
                    .on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.select(Some(start), window, cx)
                        }),
                    )
                    .into_any_element(),
            );
        }
        if parts.is_empty() {
            parts.push(
                Label::new("Select an element to see where it is in the view.")
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .into_any_element(),
            );
        }
        let palette_toggle = IconButton::new(
            "erb-toggle-palette",
            if self.palette_open {
                IconName::ThreadsSidebarLeftOpen
            } else {
                IconName::ThreadsSidebarLeftClosed
            },
        )
        .icon_size(IconSize::Small)
        .toggle_state(self.palette_open)
        .tooltip(Tooltip::text(if self.palette_open {
            "Hide Components"
        } else {
            "Show Components"
        }))
        .on_click(cx.listener(|this, _, _, cx| {
            this.palette_open = !this.palette_open;
            cx.notify();
        }));
        let inspector_toggle = IconButton::new(
            "erb-toggle-inspector",
            if self.inspector_open {
                IconName::ThreadsSidebarRightOpen
            } else {
                IconName::ThreadsSidebarRightClosed
            },
        )
        .icon_size(IconSize::Small)
        .toggle_state(self.inspector_open)
        .tooltip(Tooltip::text(if self.inspector_open {
            "Hide Object Inspector"
        } else {
            "Show Object Inspector"
        }))
        .on_click(cx.listener(|this, _, _, cx| {
            this.inspector_open = !this.inspector_open;
            cx.notify();
        }));
        let dark_switch = Switch::new(
            "erb-dark-page",
            if self.dark_page {
                ToggleState::Selected
            } else {
                ToggleState::Unselected
            },
        )
        .label("Dark")
        .label_size(LabelSize::Small)
        .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
            this.dark_page = *state == ToggleState::Selected;
            cx.notify();
        }));
        h_flex()
            .flex_none()
            .w_full()
            .min_h(px(30.))
            .px_1()
            .gap_1()
            .border_b_1()
            .border_color(colors.border_variant)
            .child(palette_toggle)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .overflow_x_hidden()
                    .children(parts),
            )
            .child(dark_switch)
            .child(inspector_toggle)
            .into_any_element()
    }

    /// What the page's canvas is painted: the root's background, or the
    /// body's when the root has none, or the color scheme's canvas color.
    fn page_background(&self) -> Hsla {
        let Some(page) = &self.page else {
            return gpui::transparent_black();
        };
        page.ancestors
            .iter()
            .take(2)
            .filter_map(|index| page.styles.computed.get(*index))
            .map(|style| style.background_color)
            .find(|color| color.a > 0.)
            .unwrap_or_else(|| css::system_color("canvas", page.key.dark))
            .into()
    }

    /// The view drawn on its page: in the layout's elements around its
    /// `<%= yield %>`, which give it their styles but aren't drawn as nodes.
    fn render_page(&self, nodes: &[Node], cx: &mut Context<Self>) -> AnyElement {
        let Some(page) = &self.page else {
            return div().into_any_element();
        };
        let ancestors = page
            .ancestors
            .iter()
            .filter_map(|index| page.styles.computed.get(*index))
            .collect::<Vec<_>>();
        let mut widths = Vec::new();
        let mut available = page.key.width;
        for style in &ancestors {
            widths.push(available);
            available = content_width(style, available);
        }
        let flow = Flow {
            parent: ancestors.last().copied().unwrap_or(&page.root),
            width: available,
        };
        let mut content = self.render_children(nodes, flow, cx);
        if ancestors.is_empty() {
            return self
                .styled_box(&page.root, page.key.width, cx)
                .children(content)
                .into_any_element();
        }
        // The canvas is painted the root's background, or the body's when
        // the root has none, which is then not painted again.
        let body_on_canvas = ancestors
            .first()
            .is_some_and(|root| root.background_color.a == 0.);
        for (depth, (style, width)) in ancestors.iter().zip(&widths).enumerate().rev() {
            let mut element = self.styled_box(style, *width, cx);
            if depth == 0 || (depth == 1 && body_on_canvas) {
                element.style().background = None;
            }
            content = vec![element.children(content).into_any_element()];
        }
        div().children(content).into_any_element()
    }

    /// A box drawn as CSS draws an element styled `style`, laid out in a box
    /// `basis` pixels wide: its own box, its content's layout and its text.
    fn styled_box(&self, style: &css::ComputedStyle, basis: f32, cx: &App) -> Div {
        let (frame_x, frame_y) = frame_size(style, basis);
        // GPUI sizes a box by its border box, as `box-sizing: border-box`
        // does.
        let size = |dimension: &css::Dimension, frame: f32| match dimension {
            css::Dimension::Length(length) if !style.border_box => {
                Some(px(length.resolve(basis) + frame).into())
            }
            dimension => dimension_length(dimension, basis),
        };
        let max_size = |length: &Option<css::Length>, frame: f32| -> Option<gpui::Length> {
            let length = length.as_ref()?;
            Some(if style.border_box {
                definite(length, basis).into()
            } else {
                px(length.resolve(basis) + frame).into()
            })
        };
        let mut element = layout_box(style, content_width(style, basis), div());
        let target = element.style();
        target.size.width = size(&style.width, frame_x);
        target.size.height = size(&style.height, frame_y);
        if style.min_width != css::Dimension::Auto {
            target.min_size.width = size(&style.min_width, frame_x);
        }
        if style.min_height != css::Dimension::Auto {
            target.min_size.height = size(&style.min_height, frame_y);
        }
        target.max_size.width = max_size(&style.max_width, frame_x);
        target.max_size.height = max_size(&style.max_height, frame_y);
        target.margin.top = dimension_length(&style.margin.top, basis);
        target.margin.right = dimension_length(&style.margin.right, basis);
        target.margin.bottom = dimension_length(&style.margin.bottom, basis);
        target.margin.left = dimension_length(&style.margin.left, basis);
        target.padding.top = Some(definite(&style.padding.top, basis));
        target.padding.right = Some(definite(&style.padding.right, basis));
        target.padding.bottom = Some(definite(&style.padding.bottom, basis));
        target.padding.left = Some(definite(&style.padding.left, basis));
        let border = &style.border;
        target.border_widths.top = Some(px(border.top.width).into());
        target.border_widths.right = Some(px(border.right.width).into());
        target.border_widths.bottom = Some(px(border.bottom.width).into());
        target.border_widths.left = Some(px(border.left.width).into());
        // GPUI draws every side in one color and style.
        if let Some(side) = [&border.top, &border.right, &border.bottom, &border.left]
            .into_iter()
            .find(|side| side.width > 0.)
        {
            target.border_color = Some(side.color.into());
            if matches!(
                side.style,
                css::BorderStyle::Dashed | css::BorderStyle::Dotted
            ) {
                target.border_style = Some(gpui::BorderStyle::Dashed);
            }
        }
        let radius_basis = match &style.width {
            css::Dimension::Length(width) => width.resolve(basis),
            _ => basis,
        };
        let [top_left, top_right, bottom_right, bottom_left] = &style.radius;
        target.corner_radii.top_left = Some(px(top_left.resolve(radius_basis)).into());
        target.corner_radii.top_right = Some(px(top_right.resolve(radius_basis)).into());
        target.corner_radii.bottom_right = Some(px(bottom_right.resolve(radius_basis)).into());
        target.corner_radii.bottom_left = Some(px(bottom_left.resolve(radius_basis)).into());
        if !style.box_shadow.is_empty() {
            target.box_shadow = Some(
                style
                    .box_shadow
                    .iter()
                    .map(|shadow| gpui::BoxShadow {
                        color: shadow.color.into(),
                        offset: gpui::point(px(shadow.offset_x), px(shadow.offset_y)),
                        blur_radius: px(shadow.blur),
                        spread_radius: px(shadow.spread),
                        inset: shadow.inset,
                    })
                    .collect(),
            );
        }
        let overflow = |overflow: css::Overflow| match overflow {
            css::Overflow::Visible => None,
            css::Overflow::Clip => Some(gpui::Overflow::Clip),
            _ => Some(gpui::Overflow::Hidden),
        };
        target.overflow.x = overflow(style.overflow_x);
        target.overflow.y = overflow(style.overflow_y);
        if matches!(
            style.position,
            css::Position::Absolute | css::Position::Fixed | css::Position::Relative
        ) {
            if style.position != css::Position::Relative {
                target.position = Some(gpui::Position::Absolute);
            }
            target.inset.top = dimension_length(&style.inset.top, basis);
            target.inset.right = dimension_length(&style.inset.right, basis);
            target.inset.bottom = dimension_length(&style.inset.bottom, basis);
            target.inset.left = dimension_length(&style.inset.left, basis);
        }
        if style.display == css::Display::TableCell {
            target.flex_grow = Some(1.);
            target.flex_shrink = Some(1.);
            target.flex_basis = Some(relative(0.).into());
        } else {
            target.flex_grow = Some(style.flex_grow);
            target.flex_shrink = Some(style.flex_shrink);
            target.flex_basis = dimension_length(&style.flex_basis, basis);
        }
        target.align_self = item_alignment(style.align_self);
        let background = style.background_color;
        element
            .when(background.a > 0., |element| {
                element.bg(Hsla::from(background))
            })
            .when(style.opacity < 1., |element| element.opacity(style.opacity))
            // Hidden elements show faded, so they can still be selected.
            .when(!style.visible, |element| element.opacity(0.35))
            .text_color(Hsla::from(style.color))
            .font_family(self.font_family(&style.font_family, cx))
            .text_size(px(style.font_size))
            .font_weight(FontWeight(style.font_weight))
            .line_height(px(style.line_height_pixels()))
            .when(style.italic, |element| element.italic())
            .when(style.decorations.underline, |element| element.underline())
            .when(style.decorations.line_through, |element| {
                element.line_through()
            })
            .when(
                matches!(
                    style.white_space,
                    css::WhiteSpace::NoWrap | css::WhiteSpace::Pre
                ),
                |element| element.whitespace_nowrap(),
            )
            .text_align(match style.text_align {
                css::TextAlign::Center => gpui::TextAlign::Center,
                css::TextAlign::Right => gpui::TextAlign::Right,
                css::TextAlign::Left | css::TextAlign::Justify => gpui::TextAlign::Left,
            })
    }

    fn is_list_item(&self, node: &Node) -> bool {
        self.element_style(node)
            .is_some_and(|style| style.display == css::Display::ListItem)
    }

    /// Whether the node runs in a line with the text around it.
    fn is_inline_level(&self, node: &Node) -> bool {
        if let Some(style) = self.element_style(node) {
            return style.display.is_inline_level();
        }
        match &node.kind {
            NodeKind::Text(_) | NodeKind::Code(_) | NodeKind::Comment(_) => true,
            NodeKind::Output(_) => {
                node.helper()
                    .and_then(|call| call.spec().map(|spec| spec.look))
                    != Some(Look::Render)
            }
            _ => false,
        }
    }

    /// The nodes in the element `flow.parent` styles, laid out as its
    /// display lays out its content.
    fn render_children(
        &self,
        nodes: &[Node],
        flow: Flow,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        match flow.parent.display {
            css::Display::Flex | css::Display::InlineFlex | css::Display::TableRow => {
                self.render_flex_items(nodes, flow, cx)
            }
            css::Display::Grid | css::Display::InlineGrid => {
                self.render_grid_items(nodes, flow, cx)
            }
            css::Display::Inline => {
                let mut ordinal = 0;
                let mut elements = Vec::new();
                for node in nodes {
                    if self.is_list_item(node) {
                        ordinal += 1;
                    }
                    elements.push(self.render_node(node, flow, ordinal, cx));
                }
                elements
            }
            _ => self.render_lines(nodes, flow, |this, node| this.is_inline_level(node), cx),
        }
    }

    /// The nodes one under another, with those `in_line` says run in a line
    /// side by side in line boxes, as a block lays out its content.
    fn render_lines(
        &self,
        nodes: &[Node],
        flow: Flow,
        in_line: impl Fn(&Self, &Node) -> bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut elements = Vec::new();
        let mut line = Vec::new();
        let mut ordinal = 0;
        for node in nodes {
            if self.is_list_item(node) {
                ordinal += 1;
            }
            let element = self.render_node(node, flow, ordinal, cx);
            if in_line(self, node) {
                line.push(element);
            } else {
                if !line.is_empty() {
                    elements.push(
                        inline_row(flow.parent, div())
                            .children(std::mem::take(&mut line))
                            .into_any_element(),
                    );
                }
                elements.push(element);
            }
        }
        if !line.is_empty() {
            elements.push(
                inline_row(flow.parent, div())
                    .children(line)
                    .into_any_element(),
            );
        }
        elements
    }

    /// Each element a flex item, with the text and Ruby between them laid
    /// out together as one, as a flex container lays out its content.
    fn render_flex_items(
        &self,
        nodes: &[Node],
        flow: Flow,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        self.render_lines(
            nodes,
            flow,
            |this, node| {
                this.element_style(node).is_none()
                    && !matches!(node.kind, NodeKind::Block { .. } | NodeKind::Branch(_))
            },
            cx,
        )
    }

    /// Each node a grid item, placed as its style places it.
    fn render_grid_items(
        &self,
        nodes: &[Node],
        flow: Flow,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let plan = grid_plan(flow.parent, flow.width);
        let mut ordinal = 0;
        let mut elements = Vec::new();
        for node in nodes {
            if self.is_list_item(node) {
                ordinal += 1;
            }
            let style = self.element_style(node);
            let element = match plan {
                GridPlan::Centered(width) => {
                    let full = style.is_some_and(spans_every_column);
                    let width = if full {
                        flow.width
                    } else {
                        width.min(flow.width)
                    };
                    let element = self.render_node(node, Flow { width, ..flow }, ordinal, cx);
                    div().w(px(width)).max_w_full().mx_auto().child(element)
                }
                GridPlan::Columns(columns) => {
                    let width = flow.width / f32::from(columns);
                    let element = self.render_node(node, Flow { width, ..flow }, ordinal, cx);
                    place_in_grid(div().min_w_0(), style, columns).child(element)
                }
            };
            elements.push(element.into_any_element());
        }
        elements
    }

    fn render_node(
        &self,
        node: &Node,
        flow: Flow,
        ordinal: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(style) = self.element_style(node) {
            return self.render_element(node, style, flow, ordinal, cx);
        }
        match &node.kind {
            NodeKind::Text(text) => {
                let text = transform_text(text, flow.parent.text_transform);
                self.frame(node, div().child(text), false, cx)
            }
            NodeKind::Comment(text) => {
                let label = Label::new(shorten(text.trim(), 80))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted)
                    .italic()
                    .buffer_font(cx);
                self.frame(node, div().child(label), false, cx)
            }
            NodeKind::Code(ruby) => {
                let label = Label::new(format!("<% {} %>", shorten(&ruby.code, 80)))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted)
                    .buffer_font(cx);
                self.frame(node, div().child(label), false, cx)
            }
            NodeKind::Output(ruby) => self.render_ruby_output(node, ruby, cx),
            NodeKind::Block { ruby, .. } => self.render_logic(node, ruby, flow, cx),
            NodeKind::Branch(ruby) => self.render_branch(node, ruby, flow, cx),
            // An element has a style once the page is styled, which it is
            // before it's drawn.
            NodeKind::Element { .. } => {
                let children = self.render_children(&node.children, flow, cx);
                self.frame(node, div().children(children), true, cx)
            }
        }
    }

    fn render_element(
        &self,
        node: &Node,
        style: &css::ComputedStyle,
        flow: Flow,
        ordinal: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if style.display == css::Display::None {
            return self.render_hidden(node, cx);
        }
        if node.tag().as_deref() == Some("br") {
            return self.frame(node, div().w_full().h(px(0.)), false, cx);
        }
        let inner = Flow {
            parent: style,
            width: content_width(style, flow.width),
        };
        let element = self.styled_box(style, flow.width, cx);
        let element = match control_of(node) {
            Some(control) => self.render_control(element, control, node, inner, flow.width, cx),
            None => {
                // An empty element would have no size to select it or drop
                // components into by.
                let empty = node.children.is_empty()
                    && node.inner.is_some()
                    && !style.display.is_inline_level()
                    && style.height == css::Dimension::Auto
                    && style.min_height == css::Dimension::Auto;
                let colors = cx.theme().colors().clone();
                element
                    .children(self.render_children(&node.children, inner, cx))
                    .when(empty, |element| {
                        element.min_h(px(24.)).child(
                            div()
                                .absolute()
                                .inset_0()
                                .border_1()
                                .border_dashed()
                                .border_color(colors.border_variant),
                        )
                    })
            }
        };
        let element = match list_marker(style, ordinal) {
            Some(marker) => element.child(
                div()
                    .absolute()
                    .top_0()
                    .right(relative(1.))
                    .pr(px(style.font_size * 0.5))
                    .whitespace_nowrap()
                    .child(marker),
            ),
            None => element,
        };
        self.frame(node, element, true, cx)
    }

    /// The control or text the element shows in its box, as a browser draws
    /// it, for an element laid out in a box `basis` pixels wide.
    fn render_control(
        &self,
        element: Div,
        control: Control,
        node: &Node,
        inner: Flow,
        basis: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let style = inner.parent;
        let color = Hsla::from(style.color);
        let (frame_x, frame_y) = frame_size(style, basis);
        let no_border = [
            &style.border.top,
            &style.border.right,
            &style.border.bottom,
            &style.border.left,
        ]
        .iter()
        .all(|side| side.width == 0.);
        match control {
            Control::Field {
                text,
                placeholder,
                lines,
                chevron,
            } => {
                let auto_width = style.width == css::Dimension::Auto;
                let content = div()
                    .flex_grow_1()
                    .flex_shrink_1()
                    .min_w_0()
                    .overflow_hidden()
                    .when(lines == 1, |content| content.whitespace_nowrap())
                    .when(placeholder, |content| {
                        content.text_color(color.opacity(0.5))
                    })
                    .child(text);
                element
                    .flex()
                    .flex_row()
                    .gap_x(px(4.))
                    .when(lines == 1, |element| element.items_center())
                    .when(lines > 1, |element| element.items_start())
                    // A field's width, with no CSS width, is about twenty
                    // characters, as a browser's is.
                    .when(auto_width && !chevron, |element| {
                        element.w(px(style.font_size * 11. + frame_x))
                    })
                    .when(auto_width && chevron, |element| {
                        element.min_w(px(style.font_size * 4. + frame_x))
                    })
                    .when(
                        lines > 1 && style.height == css::Dimension::Auto,
                        |element| {
                            element.h(px(lines as f32 * style.line_height_pixels() + frame_y))
                        },
                    )
                    .child(content)
                    .when(chevron, |element| {
                        element.child(
                            Icon::new(IconName::ChevronDown)
                                .size(IconSize::XSmall)
                                .color(Color::Custom(color)),
                        )
                    })
            }
            Control::Check { round, checked } => {
                let fill = if style.background_color.a > 0. {
                    style.background_color
                } else if checked {
                    css::system_color("accentcolor", style.dark)
                } else {
                    css::system_color("field", style.dark)
                };
                let mark = css::system_color("canvas", style.dark);
                // A browser draws a check box its own size, whatever its
                // padding.
                element
                    .p_0()
                    .size(px(13.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(Hsla::from(fill))
                    .when(no_border, |element| {
                        element.border_1().border_color(color.opacity(0.55))
                    })
                    .when(round, |element| element.rounded_full())
                    .when(checked && !round, |element| {
                        element.child(
                            Icon::new(IconName::Check)
                                .size(IconSize::XSmall)
                                .color(Color::Custom(mark.into())),
                        )
                    })
                    .when(checked && round, |element| {
                        element.child(div().size(px(5.)).rounded_full().bg(Hsla::from(mark)))
                    })
            }
            Control::Button(text) => {
                let element = element
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .whitespace_nowrap();
                match text {
                    Some(text) => element.child(transform_text(&text, style.text_transform)),
                    None => element.children(self.render_children(&node.children, inner, cx)),
                }
            }
            Control::Image(text) => {
                let sized =
                    style.width != css::Dimension::Auto || style.height != css::Dimension::Auto;
                element
                    .when(!sized, |element| element.w(px(120.)).h(px(72.)))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .overflow_hidden()
                    .when(no_border, |element| {
                        element
                            .border_1()
                            .border_dashed()
                            .border_color(color.opacity(0.35))
                    })
                    .child(
                        Icon::new(IconName::Image)
                            .size(IconSize::Small)
                            .color(Color::Custom(color.opacity(0.5))),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(color.opacity(0.6))
                            .whitespace_nowrap()
                            .child(shorten(&text, 24)),
                    )
            }
            Control::Text(text) => element.child(transform_text(&text, style.text_transform)),
        }
    }

    /// A node the page doesn't show, as `display: none` hides `<head>` and
    /// hidden fields: its name as a chip, so it can still be selected, with
    /// those of the nodes in it.
    fn render_hidden(&self, node: &Node, cx: &mut Context<Self>) -> AnyElement {
        let children = node
            .children
            .iter()
            .filter(|child| !matches!(child.kind, NodeKind::Text(_)))
            .map(|child| self.render_hidden(child, cx))
            .collect::<Vec<_>>();
        let element = h_flex()
            .flex_wrap()
            .gap_1()
            .py_0p5()
            .child(self.chip(node_label(node), cx))
            .children(children);
        self.frame(node, element, false, cx)
    }

    /// Ruby whose output the page can't know until it runs: its code,
    /// dimmed, where the output goes, or a partial it renders as a chip.
    fn render_ruby_output(&self, node: &Node, ruby: &Ruby, cx: &mut Context<Self>) -> AnyElement {
        let renders = node
            .helper()
            .and_then(|call| call.spec().map(|spec| spec.look))
            == Some(Look::Render);
        let element = if renders {
            div().child(self.chip(shorten(&ruby.code, 80), cx))
        } else {
            div().opacity(0.55).child(shorten(&ruby.code, 60))
        };
        self.frame(node, element, renders, cx)
    }

    /// Ruby that decides whether or how often its nodes show, such as `if`
    /// or `each`: a rail down their side, captioned with its Ruby, by them
    /// laid out as the element they're in lays out its content.
    fn render_logic(
        &self,
        node: &Node,
        ruby: &Ruby,
        flow: Flow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let content = layout_box(flow.parent, flow.width, div())
            .children(self.render_children(&node.children, flow, cx))
            .when(node.children.is_empty(), |content| {
                content.child(
                    Label::new("Drop components here")
                        .size(LabelSize::XSmall)
                        .color(Color::Placeholder),
                )
            });
        let element = div()
            .pl_2()
            .border_l_2()
            .border_color(colors.text_accent.opacity(0.35))
            .child(self.caption(block_caption(&ruby.code), cx))
            .child(content);
        self.frame(node, element, true, cx)
    }

    /// A clause of a block, such as `<% else %>`, over its nodes.
    fn render_branch(
        &self,
        node: &Node,
        ruby: &Ruby,
        flow: Flow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let header = h_flex()
            .w_full()
            .gap_1()
            .child(
                Label::new(ruby.code.clone())
                    .size(LabelSize::XSmall)
                    .color(Color::Muted)
                    .buffer_font(cx),
            )
            .child(div().flex_1().h(px(1.)).bg(colors.border_variant));
        let content = layout_box(flow.parent, flow.width, div()).children(self.render_children(
            &node.children,
            flow,
            cx,
        ));
        self.frame(
            node,
            div().min_h(px(20.)).child(header).child(content),
            false,
            cx,
        )
    }

    /// The node's box, made selectable, draggable and a drop target. Its
    /// outline and its `badge` are drawn over it, so they don't move it.
    fn frame(&self, node: &Node, element: Div, badge: bool, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let start = node.range.start;
        let selected = self.selected == Some(start);
        let dragging = cx.has_active_drag();
        let hovered = !dragging && self.hovered == Some(start);
        let target = self
            .drop_target
            .filter(|target| dragging && target.node == start);
        let accepts_inside = node.inner.is_some();
        let branch = matches!(node.kind, NodeKind::Branch(_));
        let designer = cx.entity_id();
        let label = SharedString::from(node_label(node));
        // The tag shows on the frame's edge, as in a browser's inspector,
        // for the element pointed at and the one selected. It's painted
        // after everything else, or the frame's own border and the boxes
        // around it would be drawn over it.
        let badge = (badge && (selected || hovered) && !dragging).then(|| {
            deferred(
                div()
                    .absolute()
                    .top(px(-9.))
                    .left(px(6.))
                    .px_1()
                    .rounded_sm()
                    .when(selected, |badge| badge.bg(colors.text_accent))
                    .when(!selected, |badge| {
                        badge
                            .bg(colors.elevated_surface_background)
                            .border_1()
                            .border_color(colors.border_variant)
                    })
                    .child(
                        Label::new(shorten(&label, 32))
                            .size(LabelSize::XSmall)
                            .buffer_font(cx)
                            .color(if selected {
                                Color::Custom(colors.editor_background)
                            } else {
                                Color::Muted
                            }),
                    ),
            )
        });
        let inside = target.is_some_and(|target| target.placement == Placement::Inside);
        let outline = (selected || hovered || inside).then(|| {
            div()
                .absolute()
                .inset_0()
                .border_1()
                .border_color(if selected || inside {
                    colors.text_accent
                } else {
                    colors.text_accent.opacity(0.45)
                })
                .when(inside, |outline| outline.bg(colors.drop_target_background))
        });
        element
            .id(("erb-node", start))
            .on_mouse_move(cx.listener(move |this, _: &MouseMoveEvent, _, cx| {
                // The innermost node under the pointer hears the move first.
                cx.stop_propagation();
                if this.hovered != Some(start) {
                    this.hovered = Some(start);
                    cx.notify();
                }
            }))
            .children(outline)
            .children(badge)
            .when_some(
                target.filter(|target| target.placement != Placement::Inside),
                |frame, target| {
                    frame.child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .h(px(2.))
                            .bg(colors.text_accent)
                            .when(target.placement == Placement::After, |line| line.bottom_0())
                            .when(target.placement == Placement::Before, |line| line.top_0()),
                    )
                },
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                cx.stop_propagation();
                window.focus(&this.focus_handle, cx);
                this.select(Some(start), window, cx);
                // A control that sends the browser somewhere opens the
                // controller action that answers it, as a RAD tool opens a
                // button's handler; anything else opens its own code.
                if event.click_count() >= 2 && !this.open_controller_action(window, cx) {
                    this.show_in_code(window, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.deploy_context_menu(start, event.position, window, cx);
                }),
            )
            .when(node.stands_alone(), |frame| {
                frame.on_drag(
                    DesignerDrag {
                        designer,
                        source: DragSource::Node(start),
                    },
                    move |_, _, _, cx| {
                        cx.new(|_| DragPreview {
                            label: label.clone(),
                        })
                    },
                )
            })
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<DesignerDrag>, _, cx| {
                    let position = event.event.position;
                    if !event.bounds.contains(&position) {
                        return;
                    }
                    let dragged = event.drag(cx).clone();
                    if dragged.designer != cx.entity_id() {
                        return;
                    }
                    let height = event.bounds.size.height;
                    let offset = position.y - event.bounds.origin.y;
                    let placement = if branch {
                        Placement::Inside
                    } else if accepts_inside {
                        let edge = (height * 0.25).min(px(12.));
                        if offset < edge {
                            Placement::Before
                        } else if offset > height - edge {
                            Placement::After
                        } else {
                            Placement::Inside
                        }
                    } else if offset < height / 2. {
                        Placement::Before
                    } else {
                        Placement::After
                    };
                    let target = DropTarget {
                        node: start,
                        placement,
                    };
                    if this.can_drop(dragged.source, target) {
                        this.drop_candidate = Some(target);
                    }
                }),
            )
            .on_drop(cx.listener(|this, dragged: &DesignerDrag, window, cx| {
                this.drop_dragged(dragged, window, cx)
            }))
            .into_any_element()
    }

    fn caption(&self, text: String, cx: &App) -> AnyElement {
        Label::new(shorten(&text, 60))
            .size(LabelSize::XSmall)
            .color(Color::Muted)
            .buffer_font(cx)
            .into_any_element()
    }

    /// A node shown by name, as Ruby that renders a partial and the nodes
    /// the page hides are.
    fn chip(&self, text: String, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        h_flex()
            .max_w(px(360.))
            .px_1()
            .rounded_sm()
            .bg(colors.element_background)
            .child(
                Label::new(text)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .buffer_font(cx)
                    .truncate(),
            )
            .into_any_element()
    }

    // Rendering: the inspector

    /// A button next to the class field that lists the stylesheets' classes
    /// by name, to add to the element or take off it.
    fn render_class_picker(
        &self,
        current: &str,
        classes: &[(String, Vec<css::Rule>)],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let current = current.split_whitespace().collect::<Vec<_>>();
        let entries = classes
            .iter()
            .map(|(class, _)| (class.clone(), current.contains(&class.as_str())))
            .collect::<Vec<_>>();
        let designer = cx.weak_entity();
        PopoverMenu::new("erb-class-picker")
            .menu(move |window, cx| {
                let entries = entries.clone();
                let designer = designer.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    if entries.is_empty() {
                        return menu.label("No classes in the page's stylesheets.");
                    }
                    for (class, applied) in entries {
                        let designer = designer.clone();
                        let label = format!(".{class}");
                        menu = menu.custom_entry(
                            move |_, cx| {
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .justify_between()
                                    .child(
                                        Label::new(label.clone())
                                            .size(LabelSize::Small)
                                            .buffer_font(cx),
                                    )
                                    .when(applied, |entry| {
                                        entry.child(
                                            Icon::new(IconName::Check)
                                                .size(IconSize::Small)
                                                .color(Color::Accent),
                                        )
                                    })
                                    .into_any_element()
                            },
                            move |window, cx| {
                                designer
                                    .update(cx, |this, cx| {
                                        this.toggle_selected_class(&class, window, cx)
                                    })
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
            .trigger_with_tooltip(
                IconButton::new("erb-class-picker-button", IconName::ChevronDown)
                    .icon_size(IconSize::Small),
                Tooltip::text("Pick classes from the stylesheets"),
            )
            .anchor(Anchor::TopRight)
            .into_any_element()
    }

    /// A button next to a field that lists the values it's usually set to.
    fn render_choices(
        &self,
        target: &PropertyTarget,
        id: usize,
        options: &'static [&'static str],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let designer = cx.weak_entity();
        let target = target.clone();
        PopoverMenu::new(("erb-choices", id))
            .menu(move |window, cx| {
                let designer = designer.clone();
                let target = target.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    for option in options {
                        let designer = designer.clone();
                        let target = target.clone();
                        menu = menu.entry(*option, None, move |window, cx| {
                            designer
                                .update(cx, |this, cx| {
                                    this.set_property(&target, option, window, cx)
                                })
                                .log_err();
                        });
                    }
                    menu
                }))
            })
            .trigger(
                IconButton::new(("erb-choices-button", id), IconName::ChevronDown)
                    .icon_size(IconSize::XSmall)
                    .icon_color(Color::Muted),
            )
            .anchor(Anchor::TopRight)
            .into_any_element()
    }

    /// A row of the inspector's property grid: the property's name, and the
    /// field that edits its value, with what helps fill it in after it.
    fn grid_row(
        &self,
        label: AnyElement,
        value: AnyElement,
        trailing: Vec<AnyElement>,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        h_flex()
            .w_full()
            .min_h(px(28.))
            .child(self.label_cell("erb-addition-label".into(), label, focused, None, cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .pl_2()
                    .pr_1()
                    .gap_1()
                    .child(div().flex_1().min_w_0().text_sm().child(value))
                    .children(trailing),
            )
    }

    /// The name cell of a row of the inspector, as wide as the names column,
    /// with the strip on its right edge that drags to resize the column and
    /// puts it back on a double click. A name cut short shows whole in
    /// `tooltip`.
    fn label_cell(
        &self,
        id: ElementId,
        label: AnyElement,
        highlighted: bool,
        tooltip: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let handle = div()
            .id("erb-label-resize")
            .absolute()
            .top_0()
            .right(-RESIZE_HANDLE_WIDTH / 2.)
            .h_full()
            .w(RESIZE_HANDLE_WIDTH)
            .cursor_col_resize()
            .on_drag(DraggedLabelEdge, |_, _, _, cx| {
                cx.stop_propagation();
                cx.new(|_| DraggedLabelEdge)
            })
            .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                // The row under the strip isn't opened by resizing.
                cx.stop_propagation();
                if event.click_count() == 2 {
                    this.label_width = LABEL_WIDTH;
                    cx.notify();
                }
            }));
        h_flex()
            .id(id)
            .relative()
            .flex_none()
            .w(self.label_width)
            .self_stretch()
            .px_2()
            .border_r_1()
            .border_color(colors.border_variant)
            .when(highlighted, |cell| cell.bg(colors.ghost_element_selected))
            .when_some(tooltip, |cell, tooltip| {
                cell.tooltip(Tooltip::text(tooltip))
            })
            .child(label)
            .child(handle)
            .into_any_element()
    }

    /// Resizes the inspector's names column so it ends at `x`, within
    /// `bounds`, the designer's.
    fn resize_label_column(
        &mut self,
        x: Pixels,
        bounds: gpui::Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        // The column starts past the inspector's border and padding, and the
        // table's border.
        let start = bounds.right() - self.inspector_width + px(14.);
        let widest = (self.inspector_width - px(120.)).max(MIN_LABEL_WIDTH);
        self.label_width = (x - start).clamp(MIN_LABEL_WIDTH, widest);
        cx.notify();
    }

    /// Rows in a bordered table, with a line between each.
    fn grid(&self, rows: Vec<AnyElement>, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        v_flex()
            .w_full()
            .rounded_md()
            .border_1()
            .border_color(colors.border_variant)
            .bg(colors.editor_background)
            .overflow_hidden()
            .children(rows.into_iter().enumerate().map(|(index, row)| {
                div()
                    .w_full()
                    .when(index > 0, |cell| {
                        cell.border_t_1().border_color(colors.border_variant)
                    })
                    .child(row)
            }))
            .into_any_element()
    }

    /// The row of the property at `index` of the inspector: its value as
    /// text, which a click opens to type in; a check box for an option
    /// that's on or off; and a list of the values it usually takes.
    fn property_row(
        &self,
        index: usize,
        property: &Property,
        classes: &[(String, Vec<css::Rule>)],
        applied: &[css::Applied],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let editing = self.editing.as_ref() == Some(&property.target);
        // An unset CSS property shows what the stylesheets give it.
        let inherited = match &property.target {
            PropertyTarget::Style(name) if property.value.is_empty() => applied
                .iter()
                .rev()
                .find(|applied| &applied.declaration.name == name),
            _ => None,
        };
        let flag = property.is_flag();
        let target = property.target.clone();
        let value: AnyElement = if editing {
            self.property_editor
                .read(cx)
                .editor()
                .clone()
                .render(window, cx)
        } else if flag {
            let target = target.clone();
            let designer = cx.weak_entity();
            Checkbox::new(
                ("erb-flag", index),
                if property.value == "true" {
                    ToggleState::Selected
                } else {
                    ToggleState::Unselected
                },
            )
            .on_click(move |state, window, cx| {
                let value = if *state == ToggleState::Selected {
                    "true"
                } else {
                    ""
                };
                designer
                    .update(cx, |this, cx| this.set_property(&target, value, window, cx))
                    .log_err();
            })
            .into_any_element()
        } else if let Some(inherited) = inherited {
            Label::new(format!(
                "{}  ({})",
                inherited.declaration.value, inherited.selector
            ))
            .size(LabelSize::Small)
            .color(Color::Placeholder)
            .truncate()
            .into_any_element()
        } else {
            let label = Label::new(shorten(property.value.lines().next().unwrap_or(""), 80))
                .size(LabelSize::Small)
                .truncate();
            if property.as_text {
                label.into_any_element()
            } else {
                label.buffer_font(cx).into_any_element()
            }
        };
        let mut trailing = Vec::new();
        if let PropertyTarget::Style(name) = &property.target
            && name.contains("color")
            && let Some(color) = css::parse_color(&property.value).or_else(|| {
                inherited.and_then(|inherited| css::parse_color(&inherited.declaration.value))
            })
        {
            trailing.push(
                div()
                    .flex_none()
                    .size(px(12.))
                    .rounded_sm()
                    .border_1()
                    .border_color(colors.border)
                    .bg(color)
                    .into_any_element(),
            );
        }
        // A data attribute the node has is taken out with its own button: one
        // the lists don't have would otherwise stay as an empty row.
        let listed = catalog::HOTWIRE_ATTRIBUTES
            .iter()
            .any(|def| property.label.as_ref() == def.name);
        let present = !property.value.is_empty() && !(flag && property.value == "false");
        if property.group == DATA_GROUP && (present || !listed) {
            let removed = property.clone();
            trailing.push(
                IconButton::new(("erb-remove-data", index), IconName::Trash)
                    .icon_size(IconSize::XSmall)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text(format!("Remove {}", property.label)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        let value = if removed.kind == Kind::Flag {
                            "false"
                        } else {
                            ""
                        };
                        this.stop_editing(window, cx);
                        this.write_property(&removed, value, window, cx);
                    }))
                    .into_any_element(),
            );
        }
        if is_class_field(property) {
            trailing.push(self.render_class_picker(&property.value, classes, cx));
        } else if !flag {
            let options = property.kind.choices();
            if !options.is_empty() {
                trailing.push(self.render_choices(&property.target, index, options, cx));
            }
        }
        h_flex()
            .id(("erb-property", index))
            .w_full()
            .min_h(px(26.))
            .when(!editing && !flag, |row| {
                row.cursor_pointer()
                    .hover(|row| row.bg(colors.ghost_element_hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.start_editing(target.clone(), window, cx)
                    }))
            })
            .child(
                self.label_cell(
                    ("erb-property-label", index).into(),
                    Label::new(property.label.clone())
                        .size(LabelSize::Small)
                        .color(if property.value.is_empty() {
                            Color::Muted
                        } else {
                            Color::Default
                        })
                        .truncate()
                        .into_any_element(),
                    editing,
                    Some(property.label.clone()),
                    cx,
                ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .pl_2()
                    .pr_1()
                    .gap_1()
                    .child(div().flex_1().min_w_0().text_sm().child(value))
                    .children(trailing),
            )
            .into_any_element()
    }

    /// The Data group's last row, where a `data-*` attribute of any name is
    /// added.
    fn data_addition_row(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let name_editor = self.data_name.read(cx).editor().clone();
        let value_editor = self.data_value.read(cx).editor().clone();
        let name_cell = div()
            .w_full()
            .text_sm()
            .child(name_editor.render(window, cx))
            .into_any_element();
        let value_cell = value_editor.render(window, cx);
        let add = IconButton::new("erb-add-data", IconName::Plus)
            .icon_size(IconSize::XSmall)
            .icon_color(Color::Muted)
            .tooltip(Tooltip::text("Add Data Attribute"))
            .on_click(cx.listener(|this, _, window, cx| this.commit_data_addition(window, cx)))
            .into_any_element();
        self.grid_row(name_cell, value_cell, vec![add], false, cx)
            .into_any_element()
    }

    /// The notes under the class row: what each of the classes sets.
    fn class_notes(
        &self,
        property: &Property,
        classes: &[(String, Vec<css::Rule>)],
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut notes = Vec::new();
        for class in property.value.split_whitespace() {
            let Some((_, rules)) = classes.iter().find(|(name, _)| name == class) else {
                continue;
            };
            for rule in rules {
                notes.push(
                    h_flex()
                        .gap_1()
                        .child(
                            Label::new(rule.written.clone())
                                .size(LabelSize::XSmall)
                                .color(Color::Accent)
                                .buffer_font(cx),
                        )
                        .child(
                            Label::new(rule_summary(rule))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .buffer_font(cx)
                                .truncate(),
                        )
                        .into_any_element(),
                );
            }
        }
        notes
    }

    fn render_inspector_content(
        &self,
        inspector: &Inspector,
        node: &Node,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let classes = self.page_styles.classes();
        let applied = self.applied_styles(node);
        let filter = self.property_filter.read(cx).text(cx);
        let filtering = !filter.trim().is_empty();
        // The groups in the order their first property comes.
        let mut groups = Vec::<(&'static str, Vec<usize>)>::new();
        for (index, property) in inspector.properties.iter().enumerate() {
            if !matches_filter(property, &filter) {
                continue;
            }
            match groups
                .iter_mut()
                .find(|(title, _)| *title == property.group)
            {
                Some((_, indices)) => indices.push(index),
                None => groups.push((property.group, vec![index])),
            }
        }
        let mut sections = Vec::new();
        for (title, indices) in groups {
            let open = filtering
                || self
                    .opened_groups
                    .get(title)
                    .copied()
                    .unwrap_or_else(|| group_open_by_default(title, &inspector.properties));
            let set_count = indices
                .iter()
                .filter(|index| {
                    inspector
                        .properties
                        .get(**index)
                        .is_some_and(|property| !property.value.is_empty())
                })
                .count();
            let header = h_flex()
                .id(SharedString::from(format!("erb-group-{title}")))
                .w_full()
                .gap_1()
                .py_0p5()
                .cursor_pointer()
                .child(
                    Icon::new(if open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
                )
                .child(
                    Label::new(title)
                        .size(LabelSize::Small)
                        .weight(FontWeight::SEMIBOLD)
                        .color(Color::Muted),
                )
                .child(div().flex_1())
                .child(
                    Label::new(if set_count > 0 {
                        format!("{set_count} set")
                    } else {
                        indices.len().to_string()
                    })
                    .size(LabelSize::XSmall)
                    .color(Color::Placeholder),
                )
                .when(!filtering, |header| {
                    header.on_click(cx.listener(move |this, _, _, cx| {
                        this.opened_groups.insert(title, !open);
                        cx.notify();
                    }))
                });
            let mut section = v_flex().w_full().gap_1().child(header);
            if open {
                let mut rows = Vec::new();
                let mut notes = Vec::new();
                for index in indices {
                    let Some(property) = inspector.properties.get(index) else {
                        continue;
                    };
                    if is_class_field(property) {
                        notes = self.class_notes(property, &classes, cx);
                    }
                    rows.push(self.property_row(index, property, &classes, &applied, window, cx));
                }
                if title == DATA_GROUP && !filtering {
                    rows.push(self.data_addition_row(window, cx));
                }
                section = section
                    .child(self.grid(rows, cx))
                    .children(notes.into_iter().map(|note| div().pl_1().child(note)));
            }
            sections.push(section);
        }
        let nothing_found = filtering && sections.is_empty();
        let filter_field = (inspector.properties.len() > 6)
            .then(|| div().w_full().child(self.property_filter.clone()));
        let comment = match &node.kind {
            NodeKind::Comment(text) => Some(
                div()
                    .p_2()
                    .rounded_md()
                    .bg(colors.element_background)
                    .child(
                        Label::new(text.trim().to_string())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .buffer_font(cx),
                    ),
            ),
            _ => None,
        };
        let stands_alone = node.stands_alone();
        let header = h_flex()
            .w_full()
            .gap_2()
            .child(
                div()
                    .flex_none()
                    .size(px(28.))
                    .rounded_md()
                    .bg(colors.element_background)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(node_icon(node))
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        Label::new(inspector.title.clone())
                            .weight(FontWeight::SEMIBOLD)
                            .buffer_font(cx)
                            .truncate(),
                    )
                    .child(
                        Label::new(inspector.subtitle)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .child(
                        IconButton::new("erb-show-in-code", IconName::Code)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .tooltip(Tooltip::text("Show in Code"))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.show_in_code(window, cx)),
                            ),
                    )
                    .when(stands_alone, |actions| {
                        actions
                            .child(
                                IconButton::new("erb-duplicate", IconName::Copy)
                                    .icon_size(IconSize::Small)
                                    .icon_color(Color::Muted)
                                    .tooltip(Tooltip::text("Duplicate"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.duplicate_selected(window, cx)
                                    })),
                            )
                            .child(
                                IconButton::new("erb-delete", IconName::Trash)
                                    .icon_size(IconSize::Small)
                                    .icon_color(Color::Muted)
                                    .tooltip(Tooltip::text("Delete"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.delete_selected(window, cx)
                                    })),
                            )
                    }),
            );
        v_flex()
            .w_full()
            .gap_3()
            .child(header)
            .children(comment)
            .children(filter_field)
            .when(nothing_found, |content| {
                content.child(
                    Label::new("No property has that name.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .children(sections)
            .into_any_element()
    }

    /// The strip on a side panel's inner edge that drags to resize it, and
    /// puts it back to its first width on a double click.
    fn resize_handle(&self, panel: SidePanel, cx: &mut Context<Self>) -> AnyElement {
        let handle = div()
            .id(match panel {
                SidePanel::Palette => "erb-palette-resize",
                SidePanel::Inspector => "erb-inspector-resize",
            })
            .absolute()
            .top_0()
            .h_full()
            .w(RESIZE_HANDLE_WIDTH)
            .cursor_col_resize()
            .on_drag(DraggedPanelEdge(panel), |edge, _, _, cx| {
                cx.stop_propagation();
                cx.new(|_| DraggedPanelEdge(edge.0))
            })
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if event.click_count() == 2 {
                    match panel {
                        SidePanel::Palette => this.palette_width = PALETTE_WIDTH,
                        SidePanel::Inspector => this.inspector_width = INSPECTOR_WIDTH,
                    }
                    cx.notify();
                }
            }))
            .occlude();
        // Half of the strip lies over the canvas, so the edge is easy to grab.
        match panel {
            SidePanel::Palette => handle.right(-RESIZE_HANDLE_WIDTH / 2.),
            SidePanel::Inspector => handle.left(-RESIZE_HANDLE_WIDTH / 2.),
        }
        .into_any_element()
    }

    /// Resizes `panel` so its inner edge is at `x`, within `bounds`, the
    /// designer's.
    fn resize_panel(
        &mut self,
        panel: SidePanel,
        x: Pixels,
        bounds: gpui::Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let other = match panel {
            SidePanel::Palette => self.inspector_width,
            SidePanel::Inspector => self.palette_width,
        };
        let widest = (bounds.size.width - other - MIN_CANVAS_WIDTH).max(MIN_PANEL_WIDTH);
        match panel {
            SidePanel::Palette => {
                self.palette_width = (x - bounds.left()).clamp(MIN_PANEL_WIDTH, widest);
            }
            SidePanel::Inspector => {
                self.inspector_width = (bounds.right() - x).clamp(MIN_PANEL_WIDTH, widest);
            }
        }
        cx.notify();
    }

    fn render_inspector(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let content = match (&self.inspector, self.selected_node()) {
            (Some(inspector), Some(node)) => {
                self.render_inspector_content(inspector, node, window, cx)
            }
            _ => v_flex()
                .w_full()
                .pt_8()
                .gap_2()
                .items_center()
                .child(
                    Icon::new(IconName::ListTree)
                        .size(IconSize::Medium)
                        .color(Color::Muted),
                )
                .child(
                    Label::new("Select an element on the canvas to see its properties.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element(),
        };
        v_flex()
            .relative()
            .flex_none()
            .w(self.inspector_width)
            .h_full()
            .min_h_0()
            .child(self.resize_handle(SidePanel::Inspector, cx))
            .border_l_1()
            .border_color(colors.border_variant)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .id("erb-inspector")
                            .size_full()
                            .p_3()
                            .overflow_y_scroll()
                            .track_scroll(&self.inspector_scroll)
                            .child(content),
                    )
                    .vertical_scrollbar_for(&self.inspector_scroll, window, cx),
            )
            .into_any_element()
    }
}

impl EventEmitter<ItemEvent> for ErbDesigner {}

impl Focusable for ErbDesigner {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for ErbDesigner {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.buffer
            .read(cx)
            .file()
            .and_then(|file| file.path().file_name().map(|name| name.to_string()))
            .unwrap_or_else(|| "View".to_string())
            .into()
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }

    fn breadcrumb_location(&self, _cx: &App) -> ToolbarItemLocation {
        ToolbarItemLocation::PrimaryLeft
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        visual_editor::file_breadcrumbs(&self.buffer, &self.project, cx)
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.buffer.read(cx).is_dirty()
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.buffer.read(cx).has_conflict()
    }

    fn can_save(&self, _cx: &App) -> bool {
        true
    }

    fn save(
        &mut self,
        _options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.commit_inspector(window, cx);
        let buffer = self.buffer.clone();
        project.update(cx, |project, cx| project.save_buffer(buffer, cx))
    }
}

impl Render for ErbDesigner {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_page(window);
        let colors = cx.theme().colors().clone();
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("RailsErbDesigner");
        // Keys such as Backspace act on the selected element only while
        // nothing is being typed in.
        if !self.typing(window, cx) {
            key_context.add("not_editing");
        }
        h_flex()
            .size_full()
            // The pane puts its toolbar above the item, so the item has to
            // shrink to fit under it rather than keep its content's height.
            .min_h_0()
            .key_context(key_context)
            .track_focus(&self.focus_handle)
            .bg(colors.editor_background)
            .on_action(
                cx.listener(|this, _: &DeleteElement, window, cx| this.delete_selected(window, cx)),
            )
            .on_action(cx.listener(|this, _: &DuplicateElement, window, cx| {
                this.duplicate_selected(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &SelectParent, window, cx| this.select_parent(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ShowElementInCode, window, cx| {
                    this.show_in_code(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.cancel(window, cx)))
            .on_action(
                cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                    this.cancel(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &editor::actions::Undo, window, cx| {
                this.commit_inspector(window, cx);
                this.buffer.update(cx, |buffer, cx| {
                    buffer.undo(cx);
                });
            }))
            .on_action(cx.listener(|this, _: &editor::actions::Redo, _, cx| {
                this.buffer.update(cx, |buffer, cx| {
                    buffer.redo(cx);
                });
            }))
            .on_action(
                cx.listener(|this, _: &zed_actions::search::FocusSearch, window, cx| {
                    let editor = this.search.read(cx).editor().clone();
                    window.focus(&editor.focus_handle(cx), cx);
                    editor.select_all(window, cx);
                }),
            )
            // The outermost element hears a drag move first: it starts the
            // search for the node under the pointer, which the nodes carry on.
            .on_drag_move(cx.listener(|this, _: &DragMoveEvent<DesignerDrag>, _, cx| {
                this.drop_candidate = None;
                let designer = cx.weak_entity();
                cx.defer(move |cx| {
                    designer
                        .update(cx, |this, cx| this.settle_drop_target(cx))
                        .log_err();
                });
            }))
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<DraggedPanelEdge>, _, cx| {
                    let panel = event.drag(cx).0;
                    this.resize_panel(panel, event.event.position.x, event.bounds, cx);
                }),
            )
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<DraggedLabelEdge>, _, cx| {
                    this.resize_label_column(event.event.position.x, event.bounds, cx);
                }),
            )
            .when(self.palette_open, |designer| {
                designer.child(self.render_palette(window, cx))
            })
            .child(self.render_canvas(window, cx))
            .when(self.inspector_open, |designer| {
                designer.child(self.render_inspector(window, cx))
            })
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_handles_views() {
        assert!(is_view_path("app/views/posts/index.html.erb"));
        assert!(!is_view_path("config/database.yml.erb"));
        assert!(!is_view_path("app/views/posts/index.json.jbuilder"));
    }

    fn apply(text: &str, edit: &ViewEdit) -> String {
        let mut result = text.to_string();
        let mut edits = edit.edits.clone();
        edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
        for (range, new_text) in edits {
            result.replace_range(range, &new_text);
        }
        result
    }

    fn apply_one(text: &str, edit: Option<(Range<usize>, String)>) -> String {
        let (range, new_text) = edit.expect("an edit");
        let mut result = text.to_string();
        result.replace_range(range, &new_text);
        result
    }

    fn find<'a>(nodes: &'a [Node], predicate: &dyn Fn(&Node) -> bool) -> Option<&'a Node> {
        for node in nodes {
            if predicate(node) {
                return Some(node);
            }
            if let Some(found) = find(&node.children, predicate) {
                return Some(found);
            }
        }
        None
    }

    fn element<'a>(nodes: &'a [Node], tag: &str) -> &'a Node {
        find(nodes, &|node| node.tag().as_deref() == Some(tag)).expect("the element")
    }

    const FORM: &str = r#"<%= form_with(model: customer) do |form| %>
  <% if customer.errors.any? %>
    <div style="color: red">
      <h2><%= pluralize(customer.errors.count, "error") %> prohibited this customer from being saved:</h2>
    </div>
  <% end %>

  <div>
    <%= form.label :name, style: "display: block" %>
    <%= form.text_field :name %>
  </div>

  <div>
    <%= form.submit %>
  </div>
<% end %>
"#;

    #[test]
    fn test_parses_elements_text_and_erb() {
        let text = "<p class=\"lead\" hidden>Hello <b>wörld</b></p>\n<img src=\"a.png\">\n";
        let nodes = parse_view(text).unwrap();
        assert_eq!(nodes.len(), 2);
        let paragraph = &nodes[0];
        assert_eq!(paragraph.tag().as_deref(), Some("p"));
        assert_eq!(
            &text[paragraph.range.clone()],
            "<p class=\"lead\" hidden>Hello <b>wörld</b></p>"
        );
        let class = paragraph.attribute("class").unwrap();
        assert_eq!(class.value.as_deref(), Some("lead"));
        assert_eq!(&text[class.range.clone()], "class=\"lead\"");
        assert_eq!(paragraph.attribute("hidden").unwrap().value, None);
        assert_eq!(paragraph.children[0].kind, NodeKind::Text("Hello".into()));
        let bold = &paragraph.children[1];
        // Herb counts columns in characters, which the offsets convert.
        assert_eq!(&text[bold.range.clone()], "<b>wörld</b>");
        assert_eq!(&text[bold.inner.clone().unwrap()], "wörld");
        let image = &nodes[1];
        assert_eq!(image.inner, None);
        assert_eq!(&text[image.range.clone()], "<img src=\"a.png\">");
    }

    #[test]
    fn test_parses_erb_blocks_and_branches() {
        let nodes = parse_view(FORM).unwrap();
        let [form] = nodes.as_slice() else {
            panic!("one node: {nodes:?}");
        };
        let NodeKind::Block { ruby, output } = &form.kind else {
            panic!("a block: {form:?}");
        };
        assert!(output);
        assert_eq!(ruby.code, "form_with(model: customer) do |form|");
        assert_eq!(&FORM[ruby.range.clone()], ruby.code);
        let call = form.helper().unwrap();
        assert_eq!(call.name, "form_with");
        assert_eq!(call.block_variable.as_deref(), Some("form"));
        assert_eq!(call.keyword("model").unwrap().value, "customer");
        assert!(FORM[form.inner.clone().unwrap()].ends_with("</div>\n"));

        let text = "<% if a %>\n  <p>A</p>\n<% elsif b %>\n  <p>B</p>\n<% else %>\n  <p>C</p>\n<% end %>\n";
        let nodes = parse_view(text).unwrap();
        let block = &nodes[0];
        assert_eq!(block.children.len(), 3);
        assert_eq!(
            block.children[1].kind,
            NodeKind::Branch(Ruby {
                code: "elsif b".into(),
                range: 25..32,
            })
        );
        assert_eq!(
            &text[block.children[1].range.clone()],
            "<% elsif b %>\n  <p>B</p>\n"
        );
        assert_eq!(block.children[2].children[0].tag().as_deref(), Some("p"));
        assert_eq!(&text[block.inner.clone().unwrap()], "\n  <p>A</p>\n");
    }

    #[test]
    fn test_unclosed_tags_are_errors() {
        let error = parse_view("<div>\n  <span>x</span>\n").unwrap_err();
        assert!(error.contains("<div>"), "{error}");
    }

    #[test]
    fn test_reads_the_scaffold_layout() {
        let text = r#"<!DOCTYPE html>
<html>
  <head>
    <title><%= content_for(:title) || "App" %></title>
    <meta name="viewport" content="width=device-width,initial-scale=1">
    <%= csrf_meta_tags %>
    <%# Includes all stylesheet files %>
    <%= stylesheet_link_tag :app, "data-turbo-track": "reload" %>
  </head>
  <body>
    <%= yield %>
  </body>
</html>
"#;
        let nodes = parse_view(text).unwrap();
        assert!(matches!(nodes[0].kind, NodeKind::Comment(_)));
        let body = element(&nodes, "body");
        assert!(matches!(&body.children[0].kind, NodeKind::Output(ruby) if ruby.code == "yield"));
        let stylesheet = find(&nodes, &|node| {
            node.helper()
                .is_some_and(|call| call.name == "stylesheet_link_tag")
        })
        .unwrap()
        .helper()
        .unwrap();
        assert_eq!(stylesheet.arguments.len(), 2);
        assert_eq!(
            stylesheet.arguments[1].key.as_deref(),
            Some("data-turbo-track")
        );
        assert_eq!(stylesheet.arguments[1].value, "\"reload\"");
    }

    #[test]
    fn test_helper_calls() {
        let text = "<%= link_to \"Show\", customer, class: \"button\" %>";
        let nodes = parse_view(text).unwrap();
        let call = nodes[0].helper().unwrap();
        assert_eq!(call.name, "link_to");
        assert_eq!(call.receiver, None);
        assert_eq!(call.string(0).as_deref(), Some("Show"));
        assert_eq!(call.positional_code(1), Some("customer"));
        let class = call.keyword("class").unwrap();
        assert_eq!(&text[class.range.clone()], "class: \"button\"");
        assert_eq!(&text[class.value_range.clone()], "\"button\"");
        assert_eq!(call.spec().unwrap().arguments, &["Text", "Path"]);

        let text = "<%= form.label :name, style: \"display: block\" %>";
        let call = parse_view(text).unwrap()[0].helper().unwrap();
        assert_eq!(call.receiver.as_deref(), Some("form"));
        assert_eq!(call.spec().unwrap().look, Look::Label);

        let text = "<title><%= content_for(:title) || \"App\" %></title>";
        let nodes = parse_view(text).unwrap();
        assert_eq!(nodes[0].children[0].helper(), None);
    }

    #[test]
    fn test_insert_before_after_and_inside() {
        let text = "<div>\n  <p>One</p>\n</div>\n";
        let nodes = parse_view(text).unwrap();
        let paragraph = element(&nodes, "p");
        let edit = insert(text, Some(paragraph), Placement::Before, "<h1>Title</h1>").unwrap();
        let result = apply(text, &edit);
        assert_eq!(result, "<div>\n  <h1>Title</h1>\n  <p>One</p>\n</div>\n");
        assert!(result[edit.select.unwrap()..].starts_with("<h1>"));

        let edit = insert(
            text,
            Some(paragraph),
            Placement::After,
            "<ul>\n  <li>Item</li>\n</ul>",
        )
        .unwrap();
        let result = apply(text, &edit);
        assert_eq!(
            result,
            "<div>\n  <p>One</p>\n  <ul>\n    <li>Item</li>\n  </ul>\n</div>\n"
        );
        assert!(result[edit.select.unwrap()..].starts_with("<ul>"));

        let div = element(&nodes, "div");
        let edit = insert(text, Some(div), Placement::Inside, "<p>Two</p>").unwrap();
        let result = apply(text, &edit);
        assert_eq!(result, "<div>\n  <p>One</p>\n  <p>Two</p>\n</div>\n");
        assert!(result[edit.select.unwrap()..].starts_with("<p>Two"));

        let text = "<section>\n  <div></div>\n</section>\n";
        let nodes = parse_view(text).unwrap();
        let edit = insert(
            text,
            Some(element(&nodes, "div")),
            Placement::Inside,
            "<p>x</p>",
        )
        .unwrap();
        assert_eq!(
            apply(text, &edit),
            "<section>\n  <div>\n    <p>x</p>\n  </div>\n</section>\n"
        );

        let edit = insert("<p>a</p>", None, Placement::Inside, "<p>b</p>").unwrap();
        assert_eq!(apply("<p>a</p>", &edit), "<p>a</p>\n<p>b</p>\n");
    }

    #[test]
    fn test_insert_into_an_erb_block() {
        let text = "<%= form_with url: root_path do |form| %>\n<% end %>\n";
        let nodes = parse_view(text).unwrap();
        let ancestors = ancestry(&nodes, nodes[0].range.start);
        let context = insert_context(&ancestors, None);
        assert_eq!(context.form.as_deref(), Some("form"));
        let text_field = COMPONENTS
            .iter()
            .find(|component| component.name == "text_field")
            .unwrap();
        let snippet = (text_field.snippet)(&context);
        assert_eq!(snippet, "<%= form.text_field :name %>");
        let edit = insert(text, Some(&nodes[0]), Placement::Inside, &snippet).unwrap();
        assert_eq!(
            apply(text, &edit),
            "<%= form_with url: root_path do |form| %>\n  <%= form.text_field :name %>\n<% end %>\n"
        );
        assert_eq!(
            (text_field.snippet)(&insert_context(&[], None)),
            "<%= text_field_tag :name %>"
        );
        assert_eq!(
            insert_context(&[], Some("app/views/posts/_form.html.erb"))
                .model
                .as_deref(),
            Some("@post")
        );
    }

    #[test]
    fn test_move_delete_and_duplicate() {
        let text = "<div>\n  <h1>A</h1>\n  <p>B</p>\n</div>\n<footer></footer>\n";
        let nodes = parse_view(text).unwrap();
        let heading = element(&nodes, "h1");
        let paragraph = element(&nodes, "p");
        let edit = move_node(text, heading, Some(paragraph), Placement::After).unwrap();
        let result = apply(text, &edit);
        assert_eq!(
            result,
            "<div>\n  <p>B</p>\n  <h1>A</h1>\n</div>\n<footer></footer>\n"
        );
        assert!(result[edit.select.unwrap()..].starts_with("<h1>A"));

        let edit = move_node(text, paragraph, Some(heading), Placement::Before).unwrap();
        let result = apply(text, &edit);
        assert_eq!(
            result,
            "<div>\n  <p>B</p>\n  <h1>A</h1>\n</div>\n<footer></footer>\n"
        );
        assert!(result[edit.select.unwrap()..].starts_with("<p>B"));

        let footer = element(&nodes, "footer");
        let edit = move_node(text, heading, Some(footer), Placement::Inside).unwrap();
        let result = apply(text, &edit);
        assert_eq!(
            result,
            "<div>\n  <p>B</p>\n</div>\n<footer>\n  <h1>A</h1>\n</footer>\n"
        );
        assert!(result[edit.select.unwrap()..].starts_with("<h1>A"));

        let div = element(&nodes, "div");
        assert_eq!(
            move_node(text, div, Some(paragraph), Placement::After),
            None
        );

        assert_eq!(
            apply(text, &delete(text, paragraph)),
            "<div>\n  <h1>A</h1>\n</div>\n<footer></footer>\n"
        );
        assert_eq!(
            apply(text, &duplicate(text, paragraph).unwrap()),
            "<div>\n  <h1>A</h1>\n  <p>B</p>\n  <p>B</p>\n</div>\n<footer></footer>\n"
        );
    }

    #[test]
    fn test_set_attribute_and_text() {
        let text = "<div class=\"a\" id=\"x\">Hi</div>";
        let nodes = parse_view(text).unwrap();
        let div = &nodes[0];
        assert_eq!(
            apply_one(text, set_attribute(text, div, "class", "b c")),
            "<div class=\"b c\" id=\"x\">Hi</div>"
        );
        assert_eq!(
            apply_one(text, set_attribute(text, div, "id", "")),
            "<div class=\"a\">Hi</div>"
        );
        assert_eq!(
            apply_one(text, set_attribute(text, div, "title", "Say \"hi\"")),
            "<div class=\"a\" id=\"x\" title=\"Say &quot;hi&quot;\">Hi</div>"
        );
        assert_eq!(set_attribute(text, div, "title", ""), None);
        assert_eq!(
            apply_one(text, set_text(text, div, "Hello")),
            "<div class=\"a\" id=\"x\">Hello</div>"
        );

        let text = "<input type=\"text\" />";
        let nodes = parse_view(text).unwrap();
        assert_eq!(
            apply_one(text, set_attribute(text, &nodes[0], "name", "q")),
            "<input type=\"text\" name=\"q\" />"
        );
    }

    #[test]
    fn test_set_argument() {
        let text = "<%= link_to \"Show\", customer %>";
        let call = parse_view(text).unwrap()[0].helper().unwrap();
        assert_eq!(
            apply_one(
                text,
                set_argument(
                    &call,
                    &ArgumentSlot::Positional(0),
                    &argument_code("View", true)
                )
            ),
            "<%= link_to \"View\", customer %>"
        );
        assert_eq!(
            apply_one(
                text,
                set_argument(&call, &ArgumentSlot::Keyword("class".into()), "\"btn\"")
            ),
            "<%= link_to \"Show\", customer, class: \"btn\" %>"
        );
        assert_eq!(
            apply_one(text, set_argument(&call, &ArgumentSlot::Positional(1), "")),
            "<%= link_to \"Show\" %>"
        );

        let text = "<%= f.submit class: \"btn\" %>";
        let call = parse_view(text).unwrap()[0].helper().unwrap();
        assert_eq!(
            apply_one(
                text,
                set_argument(&call, &ArgumentSlot::Positional(0), "\"Save\"")
            ),
            "<%= f.submit \"Save\", class: \"btn\" %>"
        );
        assert_eq!(
            apply_one(
                text,
                set_argument(&call, &ArgumentSlot::Keyword("class".into()), "")
            ),
            "<%= f.submit %>"
        );

        let text = "<%= image_tag(\"a.png\") %>";
        let call = parse_view(text).unwrap()[0].helper().unwrap();
        assert_eq!(
            apply_one(
                text,
                set_argument(&call, &ArgumentSlot::Keyword("alt".into()), "\"A\"")
            ),
            "<%= image_tag(\"a.png\", alt: \"A\") %>"
        );
        assert_eq!(argument_text("\"Show\""), ("Show".to_string(), true));
        assert_eq!(argument_text("customer"), ("customer".to_string(), false));
    }

    fn property<'a>(description: &'a Description, label: &str) -> Option<&'a Property> {
        description
            .properties
            .iter()
            .find(|property| property.label.as_ref() == label)
    }

    fn labels_in(description: &Description, group: &str) -> Vec<String> {
        description
            .properties
            .iter()
            .filter(|property| property.group == group)
            .map(|property| property.label.to_string())
            .collect()
    }

    #[test]
    fn test_styles_of_elements_and_helpers() {
        let text = r#"<p class="notice big" style="color: green; line-height: 2">Hi</p>"#;
        let nodes = parse_view(text).unwrap();
        let paragraph = element(&nodes, "p");
        let styled = styling(paragraph).unwrap();
        assert!(styled.editable);
        let (tag, attributes) = page_element(paragraph).unwrap();
        assert_eq!(tag, "p");
        assert!(attributes.contains(&("class".to_string(), "notice big".to_string())));

        // The style is shown property by property, in a group of its own.
        let description = describe(paragraph);
        let color = property(&description, "color").unwrap();
        assert_eq!((color.group, color.value.as_str()), ("Style", "green"));
        assert_eq!(
            property(&description, "line-height").map(|property| property.value.as_str()),
            Some("2")
        );
        assert!(property(&description, "style").is_none());
        assert!(!group_open_by_default("Style", &[]));
        assert_eq!(
            apply_one(
                text,
                set_style(
                    text,
                    paragraph,
                    &css::set_declaration(&styled.style, "color", "red")
                )
            ),
            r#"<p class="notice big" style="color: red; line-height: 2">Hi</p>"#
        );

        // A style with ERB in it stays one row.
        let text = r#"<div style="<%= style %>">x</div>"#;
        let nodes = parse_view(text).unwrap();
        let description = describe(element(&nodes, "div"));
        assert!(property(&description, "style").is_some());
        assert!(property(&description, "color").is_none());

        let text = r#"<%= link_to "Home", root_path, style: "color: red" %>"#;
        let nodes = parse_view(text).unwrap();
        let link = &nodes[0];
        assert_eq!(styling(link).unwrap().style, "color: red");
        let (tag, attributes) = page_element(link).unwrap();
        assert_eq!(tag, "a");
        assert!(attributes.contains(&("style".to_string(), "color: red".to_string())));
        let description = describe(link);
        assert!(
            description
                .properties
                .iter()
                .any(|property| is_class_field(property)),
            "a helper offers its class even without one"
        );
        assert_eq!(
            property(&description, "color").map(|property| property.value.as_str()),
            Some("red")
        );
        assert_eq!(
            apply_one(text, set_style(text, link, "color: blue")),
            r#"<%= link_to "Home", root_path, style: "color: blue" %>"#
        );
    }

    #[test]
    fn test_inspector_lists_every_property() {
        let text = "<%= form_with(model: customer) do |form| %>\n<% end %>";
        let nodes = parse_view(text).unwrap();
        let description = describe(&nodes[0]);
        let options = labels_in(&description, "Options");
        assert_eq!(options[..3], ["id", "class", "model"], "{options:?}");
        for option in ["model", "scope", "url", "method", "local", "html", "data"] {
            assert!(options.contains(&option.to_string()), "{option}");
        }
        assert_eq!(
            property(&description, "model").map(|property| property.value.as_str()),
            Some("customer")
        );
        assert_eq!(
            property(&description, "local").map(|property| property.kind),
            Some(Kind::Flag)
        );
        // The form tag's own attributes, but not those its options cover.
        let attributes = labels_in(&description, "HTML Attributes");
        assert!(attributes.contains(&"action".to_string()));
        assert!(!attributes.contains(&"method".to_string()));
        assert!(labels_in(&description, "Accessibility").contains(&"aria-label".to_string()));
        assert!(labels_in(&description, "Global").contains(&"hidden".to_string()));

        // A builder's select takes its HTML attributes in a hash of their own.
        let text = "<%= form.select :status, statuses %>";
        let nodes = parse_view(text).unwrap();
        let description = describe(&nodes[0]);
        assert!(property(&description, "class").is_none());
        assert!(property(&description, "include_blank").is_some());

        let text = r#"<a href="/" data-turbo="false" data-x="1">Home</a>"#;
        let nodes = parse_view(text).unwrap();
        let description = describe(element(&nodes, "a"));
        assert_eq!(
            labels_in(&description, "Properties"),
            [
                "Text",
                "id",
                "class",
                "href",
                "target",
                "rel",
                "download",
                "hreflang",
                "type",
                "referrerpolicy",
                "ping",
            ]
        );
        // Every `data-*` attribute is in the Data group, its own ones last.
        let data = labels_in(&description, "Data");
        assert_eq!(data.first().map(String::as_str), Some("data-controller"));
        assert_eq!(data.last().map(String::as_str), Some("data-x"));
        let turbo = property(&description, "data-turbo").unwrap();
        assert_eq!((turbo.group, turbo.value.as_str()), ("Data", "false"));
        assert!(property(&description, "aria-label").is_some());
        assert!(matches_filter(turbo, "TURBO"));
        assert!(!matches_filter(turbo, "aria"));

        assert_eq!(
            block_caption("form_with(model: customer) do |form|"),
            "form_with(model: customer)"
        );
        assert_eq!(
            block_caption("if customer.errors.any?"),
            "if customer.errors.any?"
        );
        assert_eq!(
            block_caption("turbo_frame_tag :list do"),
            "turbo_frame_tag :list"
        );
    }

    #[test]
    fn test_flags() {
        let text = r#"<input type="text" required>"#;
        let nodes = parse_view(text).unwrap();
        let input = element(&nodes, "input");
        let description = describe(input);
        let required = property(&description, "required").unwrap();
        assert_eq!(required.value, "true");
        assert!(required.is_flag());
        let disabled = property(&description, "disabled").unwrap();
        assert!(disabled.is_flag() && disabled.value.is_empty());
        assert_eq!(
            apply_one(text, set_flag_attribute(text, input, "required", false)),
            r#"<input type="text">"#
        );
        assert_eq!(
            apply_one(text, set_flag_attribute(text, input, "disabled", true)),
            r#"<input type="text" required disabled>"#
        );

        // An option that's Ruby deciding isn't a check box.
        let text = "<%= form.text_field :name, disabled: locked? %>";
        let nodes = parse_view(text).unwrap();
        let description = describe(&nodes[0]);
        assert!(!property(&description, "disabled").unwrap().is_flag());
        assert!(property(&description, "required").unwrap().is_flag());

        // Attributes with dashes are written as quoted keys.
        let call = nodes[0].helper().unwrap();
        assert_eq!(
            apply_one(
                text,
                set_argument(
                    &call,
                    &ArgumentSlot::Keyword("data-turbo-confirm".into()),
                    "\"Sure?\""
                )
            ),
            "<%= form.text_field :name, disabled: locked?, \"data-turbo-confirm\": \"Sure?\" %>"
        );
    }

    #[test]
    fn test_group_order() {
        let groups_of = |view: &str| {
            let nodes = parse_view(view).unwrap();
            let mut groups = Vec::<&str>::new();
            for property in describe(&nodes[0]).properties {
                if !groups.contains(&property.group) {
                    groups.push(property.group);
                }
            }
            groups
        };
        assert_eq!(
            groups_of("<a href=\"/\" data-x=\"1\">Home</a>"),
            ["Properties", "Style", "Data", "Accessibility", "Global"]
        );
        assert_eq!(
            groups_of("<%= link_to \"Home\", root_path %>"),
            [
                "Arguments",
                "Options",
                "HTML Attributes",
                "Style",
                "Data",
                "Accessibility",
                "Global"
            ]
        );
    }

    #[test]
    fn test_data_attribute_name() {
        assert_eq!(
            data_attribute_name("confirm").as_deref(),
            Some("data-confirm")
        );
        assert_eq!(
            data_attribute_name(" data-turbo-confirm ").as_deref(),
            Some("data-turbo-confirm")
        );
        assert_eq!(
            data_attribute_name("Toggle_Target").as_deref(),
            Some("data-toggle-target")
        );
        assert_eq!(data_attribute_name("data-"), None);
        assert_eq!(data_attribute_name("  "), None);
    }

    #[test]
    fn test_toggle_class() {
        assert_eq!(toggle_class("", "notice"), "notice");
        assert_eq!(toggle_class("big notice", "notice"), "big");
        assert_eq!(toggle_class("big", "notice"), "big notice");
    }

    #[test]
    fn test_page_elements_and_styles() {
        let view = r#"<%= form_with model: customer do |form| %>
  <%= form.label :name %>
  <%= form.text_field :name, placeholder: "Your name", required: true %>
  <%= form.hidden_field :token %>
  <% if customer.persisted? %>
    <%= form.submit "Save", class: "primary" %>
  <% end %>
<% end %>"#;
        let nodes = parse_view(view).unwrap_or_default();
        let mut tree = css::ElementTree::default();
        let html = tree.add(None, "html", Vec::new());
        let body = tree.add(Some(html), "body", Vec::new());
        let mut elements = HashMap::default();
        add_page_elements(&mut tree, &mut elements, &nodes, Some(body));
        assert_eq!(
            tree.elements
                .iter()
                .map(|element| (element.tag.as_str(), element.parent))
                .collect::<Vec<_>>(),
            [
                ("html", None),
                ("body", Some(0)),
                ("form", Some(1)),
                ("label", Some(2)),
                ("input", Some(2)),
                ("input", Some(2)),
                // The `if` puts the submit straight in the form.
                ("input", Some(2)),
            ]
        );
        assert_eq!(tree.attribute(4, "type"), Some("text"));
        assert_eq!(tree.attribute(4, "name"), Some("name"));
        assert_eq!(tree.attribute(4, "placeholder"), Some("Your name"));
        assert_eq!(tree.attribute(4, "required"), Some(""));
        assert_eq!(tree.attribute(5, "type"), Some("hidden"));
        assert_eq!(tree.attribute(6, "type"), Some("submit"));
        assert_eq!(tree.attribute(6, "class"), Some("primary"));

        let page = css::PageStyles::with_stylesheet(
            "body { display: grid; grid-template-columns: 1fr min(45rem, 90%) 1fr }
             body > * { grid-column: 2 }
             body > form { grid-column: 1 / -1 }
             input[type=submit].primary { background: rebeccapurple }",
        );
        let environment = css::Environment {
            viewport_width: 1000.,
            viewport_height: 800.,
            dark: false,
        };
        let styles = page.compute(&tree, &environment);
        let style = |index: usize| &styles.computed[index];
        match grid_plan(style(1), content_width(style(1), 1000.)) {
            GridPlan::Centered(width) => assert_eq!(width, 720.),
            GridPlan::Columns(columns) => panic!("expected a centered column, got {columns}"),
        }
        assert!(spans_every_column(style(2)));
        assert_eq!(style(3).display, css::Display::Inline);
        assert_eq!(style(4).display, css::Display::InlineBlock);
        assert_eq!(style(5).display, css::Display::None);
        assert_eq!(
            Hsla::from(style(6).background_color),
            Hsla::from(gpui::rgb(0x663399))
        );
        assert!(matches!(
            control_of(&nodes[0].children[1]),
            Some(Control::Field { text, placeholder: true, .. }) if text == "Your name"
        ));
    }
}
