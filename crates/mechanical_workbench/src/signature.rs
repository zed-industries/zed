//! Reads how the engine describes the inputs of a command, such as
//! `{edges: EdgeRefs, radius?: LengthExpr}`, so that forms follow the engine.

use std::collections::HashMap;

use gpui::SharedString;
use serde::Deserialize;

/// Types can name other types, but not without end.
const DEEPEST_TYPE: usize = 4;

/// The reply to SolidCraft's `describe_command`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CommandDetails {
    input: Option<String>,
    /// How the engine explains the inputs to a person.
    #[cfg(test)]
    #[serde(default, rename = "params")]
    pub words: String,
    #[serde(default)]
    types: HashMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Parameter {
    pub name: SharedString,
    pub is_required: bool,
    pub kind: ValueKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ValueKind {
    Length,
    Angle,
    Number,
    Toggle,
    Choice(Vec<SharedString>),
    Text,
    /// A shape that cannot be typed, such as a list of points.
    Other,
}

impl CommandDetails {
    pub fn parameters(&self) -> Vec<Parameter> {
        let input = self.input.as_deref().unwrap_or_default();
        let Some(fields) = input.strip_prefix('{').map(up_to_closing_brace) else {
            return Vec::new();
        };
        split(fields, ',')
            .into_iter()
            .filter_map(|field| {
                let (name, kind) = field.split_once(':')?;
                let name = name.trim();
                Some(Parameter {
                    name: SharedString::new(name.trim_end_matches('?')),
                    is_required: !name.ends_with('?'),
                    kind: self.kind(kind.trim(), 0),
                })
            })
            .collect()
    }

    fn kind(&self, name: &str, depth: usize) -> ValueKind {
        match name {
            "LengthExpr" => return ValueKind::Length,
            "AngleExpr" => return ValueKind::Angle,
            "num" | "int" | "num | str" | "NumberExpr" => return ValueKind::Number,
            "bool" => return ValueKind::Toggle,
            "str" => return ValueKind::Text,
            _ => {}
        }
        if let Some(meaning) = self.types.get(name) {
            return if depth < DEEPEST_TYPE {
                self.kind(meaning, depth + 1)
            } else {
                ValueKind::Other
            };
        }
        let choices: Vec<_> = split(name, '|')
            .into_iter()
            .map(|choice| choice.trim_matches('"'))
            .filter(|choice| *choice != "null")
            .collect();
        let is_word = |choice: &&str| {
            !matches!(*choice, "str" | "num" | "int" | "bool" | "any" | "object")
                && !self.types.contains_key(*choice)
                && choice
                    .chars()
                    .all(|letter| letter.is_ascii_alphanumeric() || "_-".contains(letter))
        };
        if choices.len() > 1 && choices.iter().all(is_word) {
            ValueKind::Choice(choices.into_iter().map(SharedString::new).collect())
        } else {
            ValueKind::Other
        }
    }
}

fn depth_after(depth: i32, letter: char) -> i32 {
    match letter {
        '{' | '[' | '(' => depth + 1,
        '}' | ']' | ')' => depth - 1,
        _ => depth,
    }
}

fn up_to_closing_brace(text: &str) -> &str {
    let mut depth = 1;
    for (index, letter) in text.char_indices() {
        depth = depth_after(depth, letter);
        if depth == 0 {
            return text.get(..index).unwrap_or(text);
        }
    }
    text
}

/// The parts between separators that are not inside brackets.
fn split(text: &str, separator: char) -> Vec<&str> {
    let mut depth = 0;
    text.split(|letter| {
        depth = depth_after(depth, letter);
        depth == 0 && letter == separator
    })
    .map(str::trim)
    .filter(|part| !part.is_empty())
    .collect()
}

/// `thread_class` as a person reads it: "Thread Class".
pub fn title(name: &str) -> String {
    let mut title = String::new();
    let mut previous = ' ';
    for letter in name.chars() {
        let letter = if letter == '_' { ' ' } else { letter };
        if letter.is_ascii_digit() && previous.is_ascii_alphabetic() {
            title.push(' ');
        }
        if previous == ' ' {
            title.extend(letter.to_uppercase());
        } else {
            title.push(letter);
        }
        previous = letter;
    }
    title
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn test_reads_the_inputs_of_a_command() {
        let details: CommandDetails = serde_json::from_value(json!({
            "input": "{edges: EdgeRefs, at?: {x: num, y: num} | str, radius: LengthExpr, \
                type?: Kind, flip?: bool, count?: num | str, side?: left|right|null, turn: AngleExpr} \
                (needs one of: a | b)",
            "types": { "EdgeRefs": "EdgeRef[]", "EdgeRef": "num[]", "Kind": "Inner", "Inner": "constant|g2" },
        }))
        .unwrap();
        let choice = |names: [&'static str; 2]| {
            ValueKind::Choice(names.into_iter().map(SharedString::from).collect())
        };
        let read: Vec<_> = details
            .parameters()
            .into_iter()
            .map(|parameter| {
                (
                    parameter.name.to_string(),
                    parameter.is_required,
                    parameter.kind,
                )
            })
            .collect();
        let expected = [
            ("edges", true, ValueKind::Other),
            ("at", false, ValueKind::Other),
            ("radius", true, ValueKind::Length),
            ("type", false, choice(["constant", "g2"])),
            ("flip", false, ValueKind::Toggle),
            ("count", false, ValueKind::Number),
            ("side", false, choice(["left", "right"])),
            ("turn", true, ValueKind::Angle),
        ];
        assert_eq!(
            read,
            expected.map(|(name, is, kind)| (name.to_owned(), is, kind))
        );
        assert!(CommandDetails::default().parameters().is_empty());
    }

    #[test]
    fn test_names_become_titles() {
        assert_eq!(title("tangent_chain"), "Tangent Chain");
        assert_eq!(title("count2"), "Count 2");
        assert_eq!(title("one_side"), "One Side");
    }
}
