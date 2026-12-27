//! CSS as a browser reads it, for the view designer's canvas: the
//! stylesheets a view's page loads, the cascade that styles its elements,
//! and the declarations of a `style` attribute.

use std::{
    hash::{DefaultHasher, Hash as _, Hasher as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context as _;
use fs::Fs;
use futures::AsyncReadExt as _;
use gpui::{App, AppContext as _, Hsla, Task};
use http_client::{AsyncBody, HttpClient};
use util::ResultExt as _;

use crate::{
    erb_editor::{Node, NodeKind, parse_view},
    project_facts::{files, rails_root},
    schema_editor::unquote,
};

mod cascade;
mod media;
mod selectors;
mod syntax;
mod values;

pub(crate) use cascade::{
    Alignment, BorderStyle, ComputedStyle, Dimension, Display, FlexDirection, FlexWrap, GridLine,
    Overflow, Position, StyleSet, Styles, TextAlign, TextTransform, Track, WhiteSpace,
    system_color,
};
pub(crate) use media::Environment;
pub(crate) use selectors::ElementTree;
pub(crate) use values::Length;

/// A property and its value, such as `color: red`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Declaration {
    /// The property, in lowercase.
    pub(crate) name: String,
    pub(crate) value: String,
}

/// `text` split at `separator`, except where it's in parentheses or quotes,
/// such as the `;` in `url("a;b")`.
fn split_outside_parentheses(text: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut start = 0;
    for (index, character) in text.char_indices() {
        match (quote, character) {
            (Some(open), _) if character == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(character),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, _) if character == separator && depth == 0 => {
                parts.push(&text[start..index]);
                start = index + character.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// The declarations of a `style` attribute or of a rule's block.
pub(crate) fn parse_declarations(text: &str) -> Vec<Declaration> {
    split_outside_parentheses(text, ';')
        .into_iter()
        .filter_map(|part| {
            let (name, value) = part.split_once(':')?;
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            (!name.is_empty() && !value.is_empty()).then(|| Declaration {
                name,
                value: value.to_string(),
            })
        })
        .collect()
}

/// A `style` attribute's text for `declarations`.
pub(crate) fn write_declarations(declarations: &[Declaration]) -> String {
    declarations
        .iter()
        .map(|declaration| format!("{}: {}", declaration.name, declaration.value))
        .collect::<Vec<_>>()
        .join("; ")
}

/// `style` with the property `name` set to `value`, or taken out when
/// `value` is empty.
pub(crate) fn set_declaration(style: &str, name: &str, value: &str) -> String {
    let name = name.trim().to_ascii_lowercase();
    let value = value.trim().trim_end_matches(';').trim();
    let mut declarations = parse_declarations(style);
    let position = declarations
        .iter()
        .position(|declaration| declaration.name == name);
    // A property written twice takes its last value, so the copies go and
    // the one left takes the new value.
    declarations.retain(|declaration| declaration.name != name);
    if !value.is_empty() {
        let declaration = Declaration {
            name,
            value: value.to_string(),
        };
        match position {
            Some(position) => declarations.insert(position.min(declarations.len()), declaration),
            None => declarations.push(declaration),
        }
    }
    write_declarations(&declarations)
}

/// A color as CSS writes it, in a light page.
pub(crate) fn parse_color(value: &str) -> Option<Hsla> {
    values::parse_all(value, |input| values::parse_color(input, false))
        .map(|color| Hsla::from(color.resolve(values::BLACK)))
}

/// A rule of an author stylesheet, as the inspector sums it up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rule {
    /// The selector as it's written.
    pub(crate) written: String,
    pub(crate) declarations: Vec<Declaration>,
}

/// A property the stylesheets give an element, and the selector of the
/// rule it comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Applied {
    pub(crate) declaration: Declaration,
    pub(crate) selector: String,
}

impl From<&cascade::Applied> for Applied {
    fn from(applied: &cascade::Applied) -> Self {
        Applied {
            declaration: Declaration {
                name: applied.name.clone(),
                value: applied.value.clone(),
            },
            selector: applied.selector.clone(),
        }
    }
}

/// An element of the layout the view is put in, with its attributes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LayoutElement {
    pub(crate) tag: String,
    pub(crate) attributes: Vec<(String, String)>,
}

/// The styles of the page a view is drawn in.
#[derive(Clone, Debug)]
pub(crate) struct PageStyles {
    /// The browser's stylesheet and the page's, in the order it loads them.
    pub(crate) set: StyleSet,
    /// The elements of the layout around its `<%= yield %>`, outermost
    /// first, which the view's elements are matched and inherit in.
    pub(crate) ancestors: Vec<LayoutElement>,
    /// The remote stylesheets that were read from the copies kept of them,
    /// rather than fetched.
    pub(crate) cached_remote: Vec<String>,
    /// Remote stylesheets that have no copy yet and couldn't be fetched.
    pub(crate) unavailable: Vec<String>,
}

impl Default for PageStyles {
    fn default() -> Self {
        PageStyles {
            set: StyleSet::new(),
            ancestors: default_ancestors(),
            cached_remote: Vec::new(),
            unavailable: Vec::new(),
        }
    }
}

fn default_ancestors() -> Vec<LayoutElement> {
    ["html", "body"]
        .into_iter()
        .map(|tag| LayoutElement {
            tag: tag.to_string(),
            attributes: Vec::new(),
        })
        .collect()
}

impl PageStyles {
    /// The classes the author stylesheets name, each with the rules that
    /// name it.
    pub(crate) fn classes(&self) -> Vec<(String, Vec<Rule>)> {
        self.set
            .classes()
            .into_iter()
            .map(|(class, rules)| {
                let rules = rules
                    .into_iter()
                    .map(|(written, declarations)| Rule {
                        written: written.to_string(),
                        declarations: declarations
                            .iter()
                            .map(|declaration| Declaration {
                                name: declaration.name.clone(),
                                value: if declaration.important {
                                    format!("{} !important", declaration.value)
                                } else {
                                    declaration.value.clone()
                                },
                            })
                            .collect(),
                    })
                    .collect();
                (class, rules)
            })
            .collect()
    }

    pub(crate) fn compute(&self, tree: &ElementTree, environment: &Environment) -> Styles {
        self.set.compute(tree, environment)
    }

    /// The styles of a page that loads one stylesheet, `text`.
    #[cfg(test)]
    pub(crate) fn with_stylesheet(text: &str) -> PageStyles {
        let mut styles = PageStyles::default();
        styles.set.add(
            syntax::Stylesheet::parse(text, &supported),
            None,
            Vec::new(),
        );
        styles
    }
}

/// Whether the canvas reads a declaration, which `@supports` asks.
fn supported(name: &str, value: &str) -> bool {
    cascade::supports(name, value)
}

/// What a page's stylesheet comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    File(PathBuf),
    Remote(String),
    /// A `<style>` element's text.
    Inline(String),
}

fn is_remote(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://") || url.starts_with("//")
}

fn absolute_url(url: &str) -> String {
    if url.starts_with("//") {
        format!("https:{url}")
    } else {
        url.to_string()
    }
}

/// Where the copy of a remote stylesheet is kept.
fn cached_path(url: &str) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    paths::data_dir()
        .join("rails")
        .join("stylesheets")
        .join(format!("{:016x}.css", hasher.finish()))
}

async fn fetch(http: &Arc<dyn HttpClient>, url: &str) -> anyhow::Result<String> {
    let mut response = http.get(url, AsyncBody::default(), true).await?;
    anyhow::ensure!(
        response.status().is_success(),
        "{url} answered {}",
        response.status()
    );
    let mut text = String::new();
    response
        .body_mut()
        .read_to_string(&mut text)
        .await
        .with_context(|| format!("reading {url}"))?;
    Ok(text)
}

/// Fetches the remote stylesheets again and keeps their copies, returning
/// whether any changed.
pub(crate) fn refresh_remote_stylesheets(urls: Vec<String>, cx: &App) -> Task<bool> {
    let fs = <dyn Fs>::global(cx);
    let http = cx.http_client();
    cx.background_spawn(async move {
        let mut changed = false;
        for url in urls {
            let Some(text) = fetch(&http, &url).await.log_err() else {
                continue;
            };
            let path = cached_path(&url);
            let kept = fs.load(&path).await.ok();
            if kept.as_deref() != Some(text.as_str()) {
                if let Some(directory) = path.parent() {
                    fs.create_dir(directory).await.log_err();
                }
                fs.save(&path, &text.as_str().into(), Default::default())
                    .await
                    .log_err();
                changed = true;
            }
        }
        changed
    })
}

/// Reads the styles of the page the view at `view_path` is drawn in, in
/// the background.
pub(crate) fn load_page_styles(view_path: PathBuf, cx: &App) -> Task<PageStyles> {
    let fs = <dyn Fs>::global(cx);
    let http = cx.http_client();
    cx.background_spawn(async move { read_page_styles(&fs, &http, &view_path).await })
}

/// The layout the view at `view_path` is rendered in: its controller's, or
/// the application's. `None` for a view that is a layout itself.
async fn layout_path(fs: &Arc<dyn Fs>, root: &Path, view_path: &Path) -> Option<PathBuf> {
    let views = root.join("app/views");
    let relative = view_path.strip_prefix(&views).ok()?;
    let directory = relative.parent()?;
    if directory.starts_with("layouts") {
        return None;
    }
    let mut candidates = Vec::new();
    if !directory.as_os_str().is_empty() {
        candidates.push(
            views
                .join("layouts")
                .join(directory)
                .with_extension("html.erb"),
        );
    }
    candidates.push(views.join("layouts/application.html.erb"));
    for candidate in candidates {
        if fs.is_file(&candidate).await {
            return Some(candidate);
        }
    }
    None
}

/// The stylesheets `nodes` load, in order, each with its `media`.
fn page_parts(nodes: &[Node], sources: &mut Vec<(SheetReference, Option<String>)>) {
    for node in nodes {
        match &node.kind {
            NodeKind::Element { tag, .. } => {
                let tag = tag.to_ascii_lowercase();
                let attribute = |name: &str| {
                    node.attribute(name)
                        .and_then(|attribute| attribute.value.clone())
                        .filter(|value| !value.contains("<%"))
                };
                if tag == "link"
                    && attribute("rel").is_some_and(|rel| {
                        rel.split_ascii_whitespace()
                            .any(|word| word.eq_ignore_ascii_case("stylesheet"))
                    })
                    && let Some(href) = attribute("href")
                {
                    sources.push((SheetReference::Href(href), attribute("media")));
                } else if tag == "style" {
                    let text = node
                        .children
                        .iter()
                        .filter_map(|child| match &child.kind {
                            NodeKind::Text(text) => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>();
                    sources.push((SheetReference::Inline(text), attribute("media")));
                }
            }
            NodeKind::Output(_) => {
                if let Some(call) = node.helper()
                    && call.name == "stylesheet_link_tag"
                {
                    let media = call
                        .keyword("media")
                        .and_then(|argument| unquote(&argument.value));
                    for argument in call.positional() {
                        let value = argument.value.trim();
                        let reference = match value {
                            ":app" | ":all" => SheetReference::AllAppStylesheets,
                            _ => match unquote(value)
                                .or_else(|| value.strip_prefix(':').map(str::to_string))
                            {
                                Some(name) => SheetReference::Asset(name),
                                None => continue,
                            },
                        };
                        sources.push((reference, media.clone()));
                    }
                }
            }
            _ => {}
        }
        page_parts(&node.children, sources);
    }
}

/// How a page names a stylesheet.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SheetReference {
    /// A `<link>`'s `href`.
    Href(String),
    /// A name `stylesheet_link_tag` takes, such as `"application"`.
    Asset(String),
    /// `stylesheet_link_tag :app`: every stylesheet of the app.
    AllAppStylesheets,
    Inline(String),
}

/// The elements from the top of `nodes` down to the `<%= yield %>`.
fn yield_ancestors(nodes: &[Node]) -> Option<Vec<LayoutElement>> {
    for node in nodes {
        if let NodeKind::Output(ruby) = &node.kind
            && (ruby.code == "yield" || ruby.code == "yield()")
        {
            return Some(Vec::new());
        }
        if let Some(mut below) = yield_ancestors(&node.children) {
            if let NodeKind::Element {
                tag, attributes, ..
            } = &node.kind
            {
                below.insert(
                    0,
                    LayoutElement {
                        tag: tag.to_ascii_lowercase(),
                        attributes: attributes
                            .iter()
                            .filter_map(|attribute| {
                                let value = attribute.value.clone().unwrap_or_default();
                                (!value.contains("<%"))
                                    .then(|| (attribute.name.to_ascii_lowercase(), value))
                            })
                            .collect(),
                    },
                );
            }
            return Some(below);
        }
    }
    None
}

/// The directories an asset's name is looked up in, as Propshaft and the
/// bundlers serve them.
const ASSET_DIRECTORIES: &[&str] = &[
    "app/assets/stylesheets",
    "app/assets/builds",
    "vendor/assets/stylesheets",
    "lib/assets/stylesheets",
    "public",
    "public/assets",
];

async fn find_asset(fs: &Arc<dyn Fs>, root: &Path, name: &str) -> Option<PathBuf> {
    let name = name.trim_start_matches('/');
    let name = name.strip_prefix("assets/").unwrap_or(name);
    let file = if Path::new(name).extension().is_some() {
        name.to_string()
    } else {
        format!("{name}.css")
    };
    for directory in ASSET_DIRECTORIES {
        let candidate = root.join(directory).join(&file);
        if fs.is_file(&candidate).await {
            return Some(candidate);
        }
    }
    None
}

async fn resolve_reference(
    fs: &Arc<dyn Fs>,
    root: &Path,
    reference: &SheetReference,
) -> Vec<Source> {
    match reference {
        SheetReference::Inline(text) => vec![Source::Inline(text.clone())],
        SheetReference::AllAppStylesheets => {
            let mut stylesheets = files(fs, &root.join("app/assets/stylesheets"))
                .await
                .into_iter()
                .filter(|(_, relative)| relative.ends_with(".css"))
                .collect::<Vec<_>>();
            // Propshaft links them in the order of their paths.
            stylesheets.sort_by(|(_, first), (_, second)| first.cmp(second));
            stylesheets
                .into_iter()
                .map(|(path, _)| Source::File(path))
                .collect()
        }
        SheetReference::Href(name) | SheetReference::Asset(name) => {
            if is_remote(name) {
                return vec![Source::Remote(absolute_url(name))];
            }
            // A digested asset path, `/assets/app-1a2b3c.css`, names `app`.
            let undigested = digestless(name);
            for candidate in [name.as_str(), undigested.as_str()] {
                if let Some(path) = find_asset(fs, root, candidate).await {
                    return vec![Source::File(path)];
                }
            }
            Vec::new()
        }
    }
}

/// An asset path without the digest Propshaft adds to it.
fn digestless(name: &str) -> String {
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return name.to_string();
    };
    match stem.rsplit_once('-') {
        Some((base, digest))
            if digest.len() >= 7
                && digest
                    .chars()
                    .all(|character| character.is_ascii_hexdigit()) =>
        {
            format!("{base}.{extension}")
        }
        _ => name.to_string(),
    }
}

/// What a stylesheet's `@import` names, from where the stylesheet is.
fn resolve_import(from: &Source, url: &str) -> Option<Source> {
    if is_remote(url) {
        return Some(Source::Remote(absolute_url(url)));
    }
    match from {
        Source::File(path) => Some(Source::File(path.parent()?.join(url))),
        Source::Remote(base) => url::Url::parse(base)
            .and_then(|base| base.join(url))
            .ok()
            .map(|url| Source::Remote(url.to_string())),
        Source::Inline(_) => None,
    }
}

struct Loader<'a> {
    fs: &'a Arc<dyn Fs>,
    http: &'a Arc<dyn HttpClient>,
    styles: PageStyles,
}

impl Loader<'_> {
    async fn text(&mut self, source: &Source) -> Option<String> {
        match source {
            Source::File(path) => self.fs.load(path).await.log_err(),
            Source::Inline(text) => Some(text.clone()),
            Source::Remote(url) => {
                let path = cached_path(url);
                if let Ok(text) = self.fs.load(&path).await {
                    if !self.styles.cached_remote.contains(url) {
                        self.styles.cached_remote.push(url.clone());
                    }
                    return Some(text);
                }
                match fetch(self.http, url).await {
                    Ok(text) => {
                        if let Some(directory) = path.parent() {
                            self.fs.create_dir(directory).await.log_err();
                        }
                        self.fs
                            .save(&path, &text.as_str().into(), Default::default())
                            .await
                            .log_err();
                        Some(text)
                    }
                    Err(error) => {
                        log::info!("couldn't fetch the stylesheet {url}: {error:#}");
                        if !self.styles.unavailable.contains(url) {
                            self.styles.unavailable.push(url.clone());
                        }
                        None
                    }
                }
            }
        }
    }

    /// Adds the stylesheet at `source`, after the ones it imports. `seen`
    /// keeps an import cycle from going round.
    async fn add(
        &mut self,
        source: Source,
        layer: Option<Vec<String>>,
        media: Vec<media::MediaList>,
        seen: &mut Vec<Source>,
    ) {
        if seen.contains(&source) || seen.len() > 32 {
            return;
        }
        seen.push(source.clone());
        let Some(text) = self.text(&source).await else {
            return;
        };
        let sheet = syntax::Stylesheet::parse(&text, &supported);
        for import in &sheet.imports {
            if !import.supported {
                continue;
            }
            let Some(imported) = resolve_import(&source, &import.url) else {
                continue;
            };
            let layer = match &import.layer {
                None => layer.clone(),
                Some(Some(name)) => Some(
                    layer
                        .iter()
                        .flatten()
                        .cloned()
                        .chain(name.clone())
                        .collect(),
                ),
                Some(None) => Some(self.styles.set.anonymous_layer(layer.as_deref())),
            };
            let mut media = media.clone();
            media.push(import.media.clone());
            Box::pin(self.add(imported, layer, media, seen)).await;
        }
        self.styles.set.add(sheet, layer, media);
    }
}

async fn read_page_styles(
    fs: &Arc<dyn Fs>,
    http: &Arc<dyn HttpClient>,
    view_path: &Path,
) -> PageStyles {
    let mut loader = Loader {
        fs,
        http,
        styles: PageStyles::default(),
    };
    let Some(root) = rails_root(fs, view_path).await else {
        return loader.styles;
    };
    let layout = layout_path(fs, &root, view_path).await;
    let mut references = Vec::new();
    match &layout {
        Some(layout) => {
            if let Some(nodes) = fs
                .load(layout)
                .await
                .log_err()
                .and_then(|text| parse_view(&text).ok())
            {
                page_parts(&nodes, &mut references);
                if let Some(ancestors) = yield_ancestors(&nodes)
                    && !ancestors.is_empty()
                {
                    loader.styles.ancestors = ancestors;
                }
            }
        }
        // A layout is its own page: its nodes are the elements.
        None => loader.styles.ancestors = Vec::new(),
    }
    // The view's own stylesheets come after the layout's, where it puts the
    // view.
    if let Some(nodes) = fs
        .load(view_path)
        .await
        .ok()
        .and_then(|text| parse_view(&text).ok())
    {
        page_parts(&nodes, &mut references);
    }
    let mut seen = Vec::new();
    for (reference, media) in references {
        let media = media
            .map(|media| vec![media::MediaList::parse_text(&media)])
            .unwrap_or_default();
        for source in resolve_reference(fs, &root, &reference).await {
            loader.add(source, None, media.clone(), &mut seen).await;
        }
    }
    loader.styles
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_declarations() {
        let declarations = parse_declarations("color: red; background: url(\"a;b\") ;; margin:0");
        assert_eq!(
            declarations
                .iter()
                .map(|declaration| (declaration.name.as_str(), declaration.value.as_str()))
                .collect::<Vec<_>>(),
            [
                ("color", "red"),
                ("background", "url(\"a;b\")"),
                ("margin", "0")
            ]
        );
        assert_eq!(
            set_declaration("color: green", "color", "red"),
            "color: red"
        );
        assert_eq!(
            set_declaration("color: green", "padding", "4px;"),
            "color: green; padding: 4px"
        );
        assert_eq!(
            set_declaration("color: green; padding: 4px; color: blue", "color", ""),
            "padding: 4px"
        );
        assert_eq!(
            set_declaration("color: green; padding: 4px; color: blue", "color", "red"),
            "color: red; padding: 4px"
        );
        assert_eq!(parse_color("green"), Some(Hsla::from(gpui::rgb(0x008000))));
        assert_eq!(parse_color("var(--accent)"), None);
    }

    #[test]
    fn test_page_parts() {
        let layout = r#"<!DOCTYPE html>
<html lang="en">
  <head>
    <%= stylesheet_link_tag :app, "data-turbo-track": "reload" %>
    <%= stylesheet_link_tag "print", media: "print" %>
    <link rel="stylesheet" href="https://cdn.simplecss.org/simple.min.css">
    <style>p { color: red }</style>
  </head>
  <body class="<%= controller_name %>">
    <main class="container">
      <%= yield %>
    </main>
  </body>
</html>"#;
        let nodes = parse_view(layout).unwrap_or_default();
        let mut references = Vec::new();
        page_parts(&nodes, &mut references);
        assert_eq!(
            references,
            [
                (SheetReference::AllAppStylesheets, None),
                (SheetReference::Asset("print".into()), Some("print".into())),
                (
                    SheetReference::Href("https://cdn.simplecss.org/simple.min.css".into()),
                    None
                ),
                (SheetReference::Inline("p { color: red }".into()), None),
            ]
        );
        let ancestors = yield_ancestors(&nodes).unwrap_or_default();
        assert_eq!(
            ancestors,
            [
                LayoutElement {
                    tag: "html".into(),
                    attributes: vec![("lang".into(), "en".into())],
                },
                LayoutElement {
                    tag: "body".into(),
                    attributes: Vec::new(),
                },
                LayoutElement {
                    tag: "main".into(),
                    attributes: vec![("class".into(), "container".into())],
                },
            ]
        );
        assert_eq!(
            digestless("/assets/application-1a2b3c4d.css"),
            "/assets/application.css"
        );
        assert_eq!(digestless("simple.min.css"), "simple.min.css");
        assert_eq!(
            resolve_import(
                &Source::Remote("https://a.org/css/main.css".into()),
                "base.css"
            ),
            Some(Source::Remote("https://a.org/css/base.css".into()))
        );
    }

    #[gpui::test]
    async fn test_load_page_styles(cx: &mut gpui::TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(
            "/app",
            serde_json::json!({
                "config": { "application.rb": "" },
                "app": {
                    "assets": { "stylesheets": {
                        "application.css": "@import url(\"base.css\") layer(base); .notice { color: green }",
                        "base.css": "p { margin: 0 }",
                    }},
                    "views": {
                        "layouts": { "application.html.erb": "<html><head><%= stylesheet_link_tag :app %><link rel=\"stylesheet\" href=\"https://cdn.example.com/x.css\"></head><body><%= yield %></body></html>" },
                        "customers": { "_form.html.erb": "<p class=\"notice\">Hi</p>" },
                    },
                },
            }),
        )
        .await;
        let fs: Arc<dyn Fs> = fs;
        let http: Arc<dyn HttpClient> = http_client::FakeHttpClient::create(|request| async move {
            assert_eq!(request.uri().to_string(), "https://cdn.example.com/x.css");
            Ok(http_client::Response::builder()
                .status(200)
                .body("body { margin: 0 }".into())?)
        });
        let styles = read_page_styles(
            &fs,
            &http,
            Path::new("/app/app/views/customers/_form.html.erb"),
        )
        .await;
        assert_eq!(
            styles
                .ancestors
                .iter()
                .map(|element| element.tag.as_str())
                .collect::<Vec<_>>(),
            ["html", "body"]
        );
        assert!(styles.cached_remote.is_empty());
        assert!(styles.unavailable.is_empty());
        let classes = styles.classes();
        assert_eq!(
            classes
                .iter()
                .map(|(class, rules)| (class.as_str(), rules.len()))
                .collect::<Vec<_>>(),
            [("notice", 1)]
        );
        // The remote sheet was kept, and is read from its copy the next time.
        assert!(
            fs.is_file(&cached_path("https://cdn.example.com/x.css"))
                .await
        );
        let styles = read_page_styles(
            &fs,
            &http,
            Path::new("/app/app/views/customers/_form.html.erb"),
        )
        .await;
        assert_eq!(styles.cached_remote, ["https://cdn.example.com/x.css"]);
    }
}
