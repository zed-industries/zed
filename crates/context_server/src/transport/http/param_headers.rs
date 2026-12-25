use base64::Engine as _;
use collections::{HashMap, HashSet};

const MIN_SAFE_INTEGER: i64 = -9_007_199_254_740_991;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// A tool parameter that the server asked to have mirrored into an HTTP header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParamHeader {
    /// The `x-mcp-header` value, e.g. `Region`. The header sent is `Mcp-Param-{name}`.
    pub name: String,
    /// The chain of `properties` keys from the schema root to the annotated property.
    pub path: Vec<String>,
}

fn is_tchar(character: u8) -> bool {
    character.is_ascii_alphanumeric()
        || matches!(
            character,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn validate_header_name(header_name: &str) -> Result<(), String> {
    if header_name.is_empty() {
        return Err("x-mcp-header value must not be empty".to_string());
    }

    for byte in header_name.bytes() {
        if !is_tchar(byte) {
            return Err(format!(
                "x-mcp-header value '{header_name}' contains invalid character {:?}",
                byte as char
            ));
        }
    }

    Ok(())
}

fn is_valid_parameter_type(type_value: Option<&serde_json::Value>) -> bool {
    match type_value {
        Some(serde_json::Value::String(type_string)) => {
            type_string == "string" || type_string == "integer" || type_string == "boolean"
        }
        Some(serde_json::Value::Array(type_array)) => {
            if type_array.len() != 2 {
                return false;
            }
            let contains_null = type_array.iter().any(|item| item.as_str() == Some("null"));
            if !contains_null {
                return false;
            }
            let non_null_item = type_array.iter().find(|item| item.as_str() != Some("null"));
            match non_null_item {
                Some(serde_json::Value::String(type_string)) => {
                    type_string == "string" || type_string == "integer" || type_string == "boolean"
                }
                _ => false,
            }
        }
        _ => false,
    }
}

struct SchemaWalkerState {
    headers: Vec<ParamHeader>,
    seen_header_names: HashSet<String>,
}

fn walk_schema(
    schema: &serde_json::Value,
    is_reachable: bool,
    current_path: Vec<String>,
    state: &mut SchemaWalkerState,
) -> Result<(), String> {
    match schema {
        serde_json::Value::Bool(_) => Ok(()),
        serde_json::Value::Object(schema_object) => {
            if let Some(header_value) = schema_object.get("x-mcp-header") {
                if !is_reachable || current_path.is_empty() {
                    return Err(
                        "x-mcp-header annotation found at statically unreachable position"
                            .to_string(),
                    );
                }

                let Some(header_name_string) = header_value.as_str() else {
                    return Err("x-mcp-header value must be a string".to_string());
                };

                validate_header_name(header_name_string)?;

                if !is_valid_parameter_type(schema_object.get("type")) {
                    return Err(format!(
                        "x-mcp-header applied to invalid or missing type at path {:?}",
                        current_path
                    ));
                }

                let lowercased_name = header_name_string.to_ascii_lowercase();
                if state.seen_header_names.contains(&lowercased_name) {
                    return Err(format!(
                        "duplicate x-mcp-header value '{header_name_string}' (case-insensitive)"
                    ));
                }
                state.seen_header_names.insert(lowercased_name);

                state.headers.push(ParamHeader {
                    name: header_name_string.to_string(),
                    path: current_path.clone(),
                });
            }

            if let Some(serde_json::Value::Object(properties_map)) = schema_object.get("properties")
            {
                for (property_name, property_subschema) in properties_map {
                    let mut next_path = current_path.clone();
                    next_path.push(property_name.clone());
                    walk_schema(property_subschema, is_reachable, next_path, state)?;
                }
            }

            const UNREACHABLE_MAP_KEYWORDS: [&str; 4] = [
                "patternProperties",
                "$defs",
                "definitions",
                "dependentSchemas",
            ];
            for keyword in UNREACHABLE_MAP_KEYWORDS {
                if let Some(serde_json::Value::Object(subschema_map)) = schema_object.get(keyword) {
                    for (_map_key, subschema) in subschema_map {
                        walk_schema(subschema, false, Vec::new(), state)?;
                    }
                }
            }

            const UNREACHABLE_ARRAY_OR_SCHEMA_KEYWORDS: [&str; 5] =
                ["items", "prefixItems", "allOf", "anyOf", "oneOf"];
            for keyword in UNREACHABLE_ARRAY_OR_SCHEMA_KEYWORDS {
                if let Some(keyword_value) = schema_object.get(keyword) {
                    match keyword_value {
                        serde_json::Value::Array(subschema_array) => {
                            for subschema in subschema_array {
                                walk_schema(subschema, false, Vec::new(), state)?;
                            }
                        }
                        serde_json::Value::Object(_) | serde_json::Value::Bool(_) => {
                            walk_schema(keyword_value, false, Vec::new(), state)?;
                        }
                        _ => {}
                    }
                }
            }

            const UNREACHABLE_SINGLE_SCHEMA_KEYWORDS: [&str; 10] = [
                "not",
                "if",
                "then",
                "else",
                "additionalProperties",
                "contains",
                "propertyNames",
                "unevaluatedItems",
                "unevaluatedProperties",
                "additionalItems",
            ];
            for keyword in UNREACHABLE_SINGLE_SCHEMA_KEYWORDS {
                if let Some(subschema) = schema_object.get(keyword) {
                    if subschema.is_object() || subschema.is_boolean() {
                        walk_schema(subschema, false, Vec::new(), state)?;
                    }
                }
            }

            Ok(())
        }
        _ => Err("inputSchema must be an object or boolean".to_string()),
    }
}

/// Validates the `x-mcp-header` annotations of a tool `inputSchema` and returns them.
/// Returns Err(reason) if any annotation violates the spec constraints (the caller excludes the tool).
pub(crate) fn param_headers_for_schema(
    input_schema: &serde_json::Value,
) -> Result<Vec<ParamHeader>, String> {
    let mut state = SchemaWalkerState {
        headers: Vec::new(),
        seen_header_names: HashSet::default(),
    };

    walk_schema(input_schema, true, Vec::new(), &mut state)?;

    Ok(state.headers)
}

/// Removes tools with invalid annotations from a `tools/list` result object (in place, on
/// `result["tools"]`), logging `log::warn!` with tool name and reason for each removed tool,
/// and returns the headers of every remaining tool keyed by tool name (tools without
/// annotations map to an empty Vec). Tools that are not objects or lack a string `name` are left untouched and not included in the map.
pub(crate) fn filter_tools_list_result(
    result: &mut serde_json::Value,
) -> HashMap<String, Vec<ParamHeader>> {
    let mut valid_headers_by_tool_name = HashMap::default();

    if let Some(serde_json::Value::Array(tools)) = result.get_mut("tools") {
        tools.retain_mut(|tool| {
            let Some(tool_object) = tool.as_object() else {
                return true;
            };
            let Some(name_value) = tool_object.get("name") else {
                return true;
            };
            let Some(tool_name) = name_value.as_str() else {
                return true;
            };

            let empty_schema = serde_json::Value::Object(serde_json::Map::new());
            let input_schema = tool_object.get("inputSchema").unwrap_or(&empty_schema);

            match param_headers_for_schema(input_schema) {
                Ok(headers) => {
                    valid_headers_by_tool_name.insert(tool_name.to_string(), headers);
                    true
                }
                Err(reason) => {
                    log::warn!(
                        "Excluding tool '{tool_name}' due to invalid x-mcp-header: {reason}"
                    );
                    false
                }
            }
        });
    }

    valid_headers_by_tool_name
}

/// Computes the `(header_name, header_value)` pairs for a `tools/call`, given the tool's
/// annotations and the call's `arguments`. Header name is `Mcp-Param-{name}`.
pub(crate) fn header_values_for_call(
    headers: &[ParamHeader],
    arguments: Option<&serde_json::Value>,
) -> Vec<(String, String)> {
    let Some(arguments_value) = arguments else {
        return Vec::new();
    };

    let mut result = Vec::new();
    for header in headers {
        let mut current_value = arguments_value;
        let mut found = true;

        for segment in &header.path {
            if let Some(object) = current_value.as_object() {
                if let Some(next_value) = object.get(segment) {
                    current_value = next_value;
                } else {
                    found = false;
                    break;
                }
            } else {
                found = false;
                break;
            }
        }

        if !found || current_value.is_null() {
            continue;
        }

        let string_representation = match current_value {
            serde_json::Value::String(string_value) => string_value.clone(),
            serde_json::Value::Bool(boolean_value) => {
                if *boolean_value {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            }
            serde_json::Value::Number(number_value) => {
                if let Some(integer_value) = number_value.as_i64() {
                    if (MIN_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&integer_value) {
                        integer_value.to_string()
                    } else {
                        log::warn!(
                            "Omitting header for '{}': integer {} is out of safe range [-(2^53-1), 2^53-1]",
                            header.name,
                            integer_value
                        );
                        continue;
                    }
                } else if let Some(float_value) = number_value.as_f64() {
                    if float_value.is_finite()
                        && float_value.fract() == 0.0
                        && float_value >= MIN_SAFE_INTEGER as f64
                        && float_value <= MAX_SAFE_INTEGER as f64
                    {
                        (float_value as i64).to_string()
                    } else {
                        log::warn!(
                            "Omitting header for '{}': number {} is non-integral or out of safe range",
                            header.name,
                            number_value
                        );
                        continue;
                    }
                } else {
                    log::warn!(
                        "Omitting header for '{}': number {} cannot be represented as safe integer",
                        header.name,
                        number_value
                    );
                    continue;
                }
            }
            _ => {
                log::warn!(
                    "Omitting header for '{}': unsupported value type for parameter at path {:?}",
                    header.name,
                    header.path
                );
                continue;
            }
        };

        let encoded_value = encode_header_value(&string_representation);
        result.push((format!("Mcp-Param-{}", header.name), encoded_value));
    }

    result
}

/// Encodes a header value per the spec's Value Encoding rules (also used for `Mcp-Name`).
pub(crate) fn encode_header_value(value: &str) -> String {
    let is_valid_character =
        |character: char| character == '\t' || (' '..='~').contains(&character);
    let has_leading_or_trailing_whitespace = value.starts_with(' ')
        || value.starts_with('\t')
        || value.ends_with(' ')
        || value.ends_with('\t');
    let is_sentinel_pattern = value.starts_with("=?base64?") && value.ends_with("?=");

    let is_plain_allowed = value.chars().all(is_valid_character)
        && !has_leading_or_trailing_whitespace
        && !is_sentinel_pattern;

    if is_plain_allowed {
        value.to_string()
    } else {
        let encoded = base64::engine::general_purpose::STANDARD.encode(value.as_bytes());
        format!("=?base64?{encoded}?=")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_spec_execute_sql_example() {
        let schema = json!({
            "type": "object",
            "properties": {
                "region": {
                    "type": "string",
                    "description": "The region to execute the query in",
                    "x-mcp-header": "Region"
                },
                "query": {
                    "type": "string",
                    "description": "The SQL query to execute"
                }
            },
            "required": ["region", "query"]
        });

        let headers = param_headers_for_schema(&schema).expect("schema should be valid");
        assert_eq!(
            headers,
            vec![ParamHeader {
                name: "Region".to_string(),
                path: vec!["region".to_string()],
            }]
        );

        let arguments = json!({
            "region": "us-west1",
            "query": "SELECT * FROM users"
        });

        let header_pairs = header_values_for_call(&headers, Some(&arguments));
        assert_eq!(
            header_pairs,
            vec![("Mcp-Param-Region".to_string(), "us-west1".to_string())]
        );
    }

    #[test]
    fn test_nested_properties_path() {
        let schema = json!({
            "type": "object",
            "properties": {
                "filters": {
                    "type": "object",
                    "properties": {
                        "database": {
                            "type": "string",
                            "x-mcp-header": "Target-DB"
                        }
                    }
                }
            }
        });

        let headers = param_headers_for_schema(&schema).expect("schema should be valid");
        assert_eq!(
            headers,
            vec![ParamHeader {
                name: "Target-DB".to_string(),
                path: vec!["filters".to_string(), "database".to_string()],
            }]
        );

        let arguments = json!({
            "filters": {
                "database": "production"
            }
        });

        let header_pairs = header_values_for_call(&headers, Some(&arguments));
        assert_eq!(
            header_pairs,
            vec![("Mcp-Param-Target-DB".to_string(), "production".to_string())]
        );
    }

    #[test]
    fn test_invalid_header_name_characters() {
        let schema = json!({
            "type": "object",
            "properties": {
                "region": {
                    "type": "string",
                    "x-mcp-header": "Region/Zone"
                }
            }
        });
        assert!(param_headers_for_schema(&schema).is_err());

        let schema_with_space = json!({
            "type": "object",
            "properties": {
                "region": {
                    "type": "string",
                    "x-mcp-header": "Region Zone"
                }
            }
        });
        assert!(param_headers_for_schema(&schema_with_space).is_err());

        let schema_with_newline = json!({
            "type": "object",
            "properties": {
                "region": {
                    "type": "string",
                    "x-mcp-header": "Region\n"
                }
            }
        });
        assert!(param_headers_for_schema(&schema_with_newline).is_err());
    }

    #[test]
    fn test_empty_header_name() {
        let schema = json!({
            "type": "object",
            "properties": {
                "region": {
                    "type": "string",
                    "x-mcp-header": ""
                }
            }
        });
        assert!(param_headers_for_schema(&schema).is_err());
    }

    #[test]
    fn test_duplicate_case_insensitive_header_names() {
        let schema = json!({
            "type": "object",
            "properties": {
                "region_a": {
                    "type": "string",
                    "x-mcp-header": "Region"
                },
                "region_b": {
                    "type": "string",
                    "x-mcp-header": "region"
                }
            }
        });
        assert!(param_headers_for_schema(&schema).is_err());
    }

    #[test]
    fn test_number_type_rejected() {
        let schema = json!({
            "type": "object",
            "properties": {
                "limit": {
                    "type": "number",
                    "x-mcp-header": "Limit"
                }
            }
        });
        assert!(param_headers_for_schema(&schema).is_err());
    }

    #[test]
    fn test_missing_type_rejected() {
        let schema = json!({
            "type": "object",
            "properties": {
                "limit": {
                    "x-mcp-header": "Limit"
                }
            }
        });
        assert!(param_headers_for_schema(&schema).is_err());
    }

    #[test]
    fn test_annotation_under_unreachable_positions() {
        let root_annotation = json!({
            "type": "object",
            "x-mcp-header": "Root",
            "properties": {}
        });
        assert!(param_headers_for_schema(&root_annotation).is_err());

        let items_annotation = json!({
            "type": "object",
            "properties": {
                "tags": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "x-mcp-header": "Tag"
                    }
                }
            }
        });
        assert!(param_headers_for_schema(&items_annotation).is_err());

        let any_of_annotation = json!({
            "type": "object",
            "properties": {
                "target": {
                    "anyOf": [
                        {
                            "type": "string",
                            "x-mcp-header": "Target"
                        }
                    ]
                }
            }
        });
        assert!(param_headers_for_schema(&any_of_annotation).is_err());

        let defs_annotation = json!({
            "type": "object",
            "$defs": {
                "shared": {
                    "type": "string",
                    "x-mcp-header": "Shared"
                }
            },
            "properties": {}
        });
        assert!(param_headers_for_schema(&defs_annotation).is_err());

        let additional_properties_annotation = json!({
            "type": "object",
            "additionalProperties": {
                "type": "string",
                "x-mcp-header": "Additional"
            }
        });
        assert!(param_headers_for_schema(&additional_properties_annotation).is_err());
    }

    #[test]
    fn test_false_positive_cases() {
        let property_named_x_mcp_header = json!({
            "type": "object",
            "properties": {
                "x-mcp-header": {
                    "type": "string"
                }
            }
        });
        let headers = param_headers_for_schema(&property_named_x_mcp_header)
            .expect("property literally named x-mcp-header should not count as annotation");
        assert_eq!(headers, vec![]);

        let annotated_property_named_x_mcp_header = json!({
            "type": "object",
            "properties": {
                "x-mcp-header": {
                    "type": "string",
                    "x-mcp-header": "HeaderName"
                }
            }
        });
        let headers = param_headers_for_schema(&annotated_property_named_x_mcp_header)
            .expect("annotated property named x-mcp-header should be valid");
        assert_eq!(
            headers,
            vec![ParamHeader {
                name: "HeaderName".to_string(),
                path: vec!["x-mcp-header".to_string()],
            }]
        );

        let default_containing_x_mcp_header = json!({
            "type": "object",
            "properties": {
                "config": {
                    "type": "string",
                    "default": {
                        "x-mcp-header": "Fake"
                    }
                }
            }
        });
        let headers = param_headers_for_schema(&default_containing_x_mcp_header)
            .expect("default with x-mcp-header should not count as annotation");
        assert_eq!(headers, vec![]);

        let examples_containing_x_mcp_header = json!({
            "type": "object",
            "properties": {
                "config": {
                    "type": "string",
                    "examples": [
                        {
                            "x-mcp-header": "Fake"
                        }
                    ]
                }
            }
        });
        let headers = param_headers_for_schema(&examples_containing_x_mcp_header)
            .expect("examples with x-mcp-header should not count as annotation");
        assert_eq!(headers, vec![]);
    }

    #[test]
    fn test_nullable_primitive_types() {
        let schema = json!({
            "type": "object",
            "properties": {
                "nullable_str": {
                    "type": ["string", "null"],
                    "x-mcp-header": "Nullable-String"
                },
                "nullable_int": {
                    "type": ["null", "integer"],
                    "x-mcp-header": "Nullable-Int"
                },
                "nullable_bool": {
                    "type": ["boolean", "null"],
                    "x-mcp-header": "Nullable-Bool"
                }
            }
        });

        let headers = param_headers_for_schema(&schema).expect("schema should be valid");
        assert_eq!(headers.len(), 3);
    }

    #[test]
    fn test_boolean_schema() {
        assert_eq!(
            param_headers_for_schema(&json!(true)).expect("true schema should be valid"),
            vec![]
        );
        assert_eq!(
            param_headers_for_schema(&json!(false)).expect("false schema should be valid"),
            vec![]
        );
    }

    #[test]
    fn test_filter_tools_list_result() {
        let mut list_result = json!({
            "tools": [
                {
                    "name": "valid_tool",
                    "description": "A valid tool",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "region": {
                                "type": "string",
                                "x-mcp-header": "Region"
                            }
                        }
                    }
                },
                {
                    "name": "invalid_tool",
                    "description": "An invalid tool with bad type",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "limit": {
                                "type": "number",
                                "x-mcp-header": "Limit"
                            }
                        }
                    }
                },
                {
                    "name": "tool_without_headers",
                    "description": "A tool with no annotations",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string"
                            }
                        }
                    }
                },
                "non_object_tool",
                {
                    "description": "Tool missing name"
                }
            ]
        });

        let map = filter_tools_list_result(&mut list_result);

        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get("valid_tool"),
            Some(&vec![ParamHeader {
                name: "Region".to_string(),
                path: vec!["region".to_string()],
            }])
        );
        assert_eq!(map.get("tool_without_headers"), Some(&vec![]));
        assert!(!map.contains_key("invalid_tool"));

        let tools = list_result["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 4);
        assert_eq!(tools[0]["name"], "valid_tool");
        assert_eq!(tools[1]["name"], "tool_without_headers");
        assert_eq!(tools[2], "non_object_tool");
        assert!(tools[3].get("name").is_none());
    }

    #[test]
    fn test_header_values_for_call() {
        let headers = vec![
            ParamHeader {
                name: "String-Header".to_string(),
                path: vec!["str_val".to_string()],
            },
            ParamHeader {
                name: "Int-Header".to_string(),
                path: vec!["int_val".to_string()],
            },
            ParamHeader {
                name: "Float-Int-Header".to_string(),
                path: vec!["float_int_val".to_string()],
            },
            ParamHeader {
                name: "Bool-True".to_string(),
                path: vec!["bool_true".to_string()],
            },
            ParamHeader {
                name: "Bool-False".to_string(),
                path: vec!["bool_false".to_string()],
            },
            ParamHeader {
                name: "Null-Header".to_string(),
                path: vec!["null_val".to_string()],
            },
            ParamHeader {
                name: "Missing-Header".to_string(),
                path: vec!["missing_val".to_string()],
            },
            ParamHeader {
                name: "Max-Safe-Int".to_string(),
                path: vec!["max_safe_int".to_string()],
            },
            ParamHeader {
                name: "Min-Safe-Int".to_string(),
                path: vec!["min_safe_int".to_string()],
            },
            ParamHeader {
                name: "Out-Of-Range-Int".to_string(),
                path: vec!["out_of_range_int".to_string()],
            },
            ParamHeader {
                name: "Non-Int-Float".to_string(),
                path: vec!["non_int_float".to_string()],
            },
            ParamHeader {
                name: "Array-Val".to_string(),
                path: vec!["array_val".to_string()],
            },
        ];

        let arguments = json!({
            "str_val": "plain_value",
            "int_val": 42,
            "float_int_val": 100.0,
            "bool_true": true,
            "bool_false": false,
            "null_val": null,
            "max_safe_int": 9_007_199_254_740_991_i64,
            "min_safe_int": -9_007_199_254_740_991_i64,
            "out_of_range_int": 9_007_199_254_740_992_i64,
            "non_int_float": 42.5,
            "array_val": ["unsupported"]
        });

        let results = header_values_for_call(&headers, Some(&arguments));
        assert_eq!(
            results,
            vec![
                (
                    "Mcp-Param-String-Header".to_string(),
                    "plain_value".to_string()
                ),
                ("Mcp-Param-Int-Header".to_string(), "42".to_string()),
                ("Mcp-Param-Float-Int-Header".to_string(), "100".to_string()),
                ("Mcp-Param-Bool-True".to_string(), "true".to_string()),
                ("Mcp-Param-Bool-False".to_string(), "false".to_string()),
                (
                    "Mcp-Param-Max-Safe-Int".to_string(),
                    "9007199254740991".to_string()
                ),
                (
                    "Mcp-Param-Min-Safe-Int".to_string(),
                    "-9007199254740991".to_string()
                ),
            ]
        );
    }

    #[test]
    fn test_encode_header_value_spec_examples() {
        assert_eq!(encode_header_value("us-west1"), "us-west1");
        assert_eq!(
            encode_header_value("Hello, 世界"),
            "=?base64?SGVsbG8sIOS4lueVjA==?="
        );
        assert_eq!(encode_header_value(" padded "), "=?base64?IHBhZGRlZCA=?=");
        assert_eq!(
            encode_header_value("line1\nline2"),
            "=?base64?bGluZTEKbGluZTI=?="
        );
        assert_eq!(
            encode_header_value("=?base64?literal?="),
            "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="
        );
    }
}
