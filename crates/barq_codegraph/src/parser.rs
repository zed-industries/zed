use crate::error::CodeGraphError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;
use tree_sitter::{Language, Node, Parser};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SupportedLanguage {
    Rust,
    TypeScript,
    Tsx,
    Python,
    Go,
}

impl SupportedLanguage {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension().and_then(|value| value.to_str())?;
        match ext.to_ascii_lowercase().as_str() {
            "rs" => Some(Self::Rust),
            "ts" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            "py" => Some(Self::Python),
            "go" => Some(Self::Go),
            _ => None,
        }
    }

    fn tree_sitter_language(self) -> Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolChunk {
    pub id: String,
    pub file_path: String,
    pub name: String,
    pub kind: String,
    pub signature: String,
    pub body: String,
    pub start_line: u32,
    pub end_line: u32,
    pub is_test: bool,
    pub calls: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParsedFile {
    pub file_path: String,
    pub language: SupportedLanguage,
    pub has_error: bool,
    pub symbols: Vec<SymbolChunk>,
}

pub fn parse_source_file(relative_path: &str, source: &str) -> Result<ParsedFile, CodeGraphError> {
    let language = SupportedLanguage::from_path(Path::new(relative_path))
        .ok_or_else(|| CodeGraphError::UnsupportedLanguage(relative_path.to_string()))?;

    let mut parser = Parser::new();
    parser
        .set_language(&language.tree_sitter_language())
        .map_err(|err| CodeGraphError::ParseError(err.to_string()))?;

    let tree = parser
        .parse(source, None)
        .ok_or_else(|| CodeGraphError::ParseError(format!("failed to parse {relative_path}")))?;

    let root = tree.root_node();
    let has_error = root.has_error();
    let mut symbols = Vec::new();
    collect_symbols(relative_path, language, root, source, &mut symbols);

    Ok(ParsedFile {
        file_path: relative_path.to_string(),
        language,
        has_error,
        symbols,
    })
}

fn collect_symbols(
    file_path: &str,
    language: SupportedLanguage,
    node: Node<'_>,
    source: &str,
    output: &mut Vec<SymbolChunk>,
) {
    if let Some((kind_label, name)) = classify_symbol_node(language, node, source) {
        let start_line = node.start_position().row as u32 + 1;
        let end_line = node.end_position().row as u32 + 1;
        let body = node_text(node, source).to_string();
        let signature = body.lines().next().unwrap_or_default().trim().to_string();
        let is_test = detect_is_test(language, &name, node, source);

        let mut call_set = BTreeSet::new();
        collect_calls(language, node, source, &name, &mut call_set);

        output.push(SymbolChunk {
            id: format!("{file_path}:{name}:{start_line}"),
            file_path: file_path.to_string(),
            name,
            kind: kind_label.to_string(),
            signature,
            body,
            start_line,
            end_line,
            is_test,
            calls: call_set.into_iter().collect(),
        });
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_symbols(file_path, language, child, source, output);
    }
}

fn classify_symbol_node(
    language: SupportedLanguage,
    node: Node<'_>,
    source: &str,
) -> Option<(&'static str, String)> {
    let kind = node.kind();
    let symbol_kind = match language {
        SupportedLanguage::Rust => match kind {
            "function_item" => Some("function"),
            "struct_item" => Some("struct"),
            "enum_item" => Some("enum"),
            "trait_item" => Some("trait"),
            _ => None,
        },
        SupportedLanguage::TypeScript | SupportedLanguage::Tsx => match kind {
            "function_declaration" => Some("function"),
            "method_definition" => Some("method"),
            "class_declaration" => Some("class"),
            "interface_declaration" => Some("interface"),
            _ => None,
        },
        SupportedLanguage::Python => match kind {
            "function_definition" => Some("function"),
            "class_definition" => Some("class"),
            _ => None,
        },
        SupportedLanguage::Go => match kind {
            "function_declaration" => Some("function"),
            "method_declaration" => Some("method"),
            "type_spec" => Some("type"),
            _ => None,
        },
    }?;

    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, source).trim().to_string();
    if name.is_empty() {
        return None;
    }
    Some((symbol_kind, name))
}

fn detect_is_test(language: SupportedLanguage, name: &str, node: Node<'_>, source: &str) -> bool {
    match language {
        SupportedLanguage::Rust => {
            if name.starts_with("test_") {
                return true;
            }
            let mut prev = node.prev_sibling();
            while let Some(sibling) = prev {
                if sibling.kind() == "attribute_item" {
                    let attr = node_text(sibling, source);
                    if attr.contains("test") {
                        return true;
                    }
                    prev = sibling.prev_sibling();
                } else {
                    break;
                }
            }
            false
        }
        SupportedLanguage::Python => name.starts_with("test_"),
        SupportedLanguage::Go => name.starts_with("Test"),
        SupportedLanguage::TypeScript | SupportedLanguage::Tsx => {
            name.starts_with("test") || name.contains("Spec")
        }
    }
}

fn collect_calls(
    language: SupportedLanguage,
    node: Node<'_>,
    source: &str,
    enclosing_name: &str,
    calls: &mut BTreeSet<String>,
) {
    let kind = node.kind();
    let is_call = match language {
        SupportedLanguage::Rust => kind == "call_expression",
        SupportedLanguage::TypeScript | SupportedLanguage::Tsx => kind == "call_expression",
        SupportedLanguage::Python => kind == "call",
        SupportedLanguage::Go => kind == "call_expression",
    };

    if is_call {
        if let Some(callee_node) = node.child_by_field_name("function") {
            if let Some(identifier) = extract_callee_identifier(callee_node, source) {
                if identifier != enclosing_name {
                    calls.insert(identifier);
                }
            }
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_calls(language, child, source, enclosing_name, calls);
    }
}

fn extract_callee_identifier(node: Node<'_>, source: &str) -> Option<String> {
    match node.kind() {
        "identifier" | "field_identifier" | "property_identifier" => {
            Some(node_text(node, source).trim().to_string())
        }
        "scoped_identifier" => node
            .child_by_field_name("name")
            .map(|child| node_text(child, source).trim().to_string()),
        "field_expression" | "member_expression" | "attribute" | "selector_expression" => {
            if let Some(field) = node
                .child_by_field_name("field")
                .or_else(|| node.child_by_field_name("property"))
                .or_else(|| node.child_by_field_name("attribute"))
            {
                return Some(node_text(field, source).trim().to_string());
            }
            u32::try_from(node.named_child_count().saturating_sub(1))
                .ok()
                .and_then(|idx| node.named_child(idx))
                .map(|child| node_text(child, source).trim().to_string())
        }
        _ => None,
    }
}

fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.start_byte()..node.end_byte()).unwrap_or("")
}
