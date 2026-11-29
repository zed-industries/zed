use serde_json::{Map, Value};

pub struct DocumentClassifier {
    schema: Value,
}

pub struct ContainerView<'a> {
    properties: Option<&'a Map<String, Value>>,
    additional: Option<&'a Value>,
}

impl<'a> ContainerView<'a> {
    pub fn child_schema(&self, key: &str) -> Option<&'a Value> {
        self.properties
            .and_then(|properties| properties.get(key))
            .or(self.additional)
    }

    pub fn is_struct(&self) -> bool {
        self.additional.is_none()
            && self
                .properties
                .is_some_and(|properties| !properties.is_empty())
    }

    pub fn declares(&self, key: &str) -> bool {
        self.properties
            .is_some_and(|properties| properties.contains_key(key))
    }
}

impl DocumentClassifier {
    pub fn new(schema: Value) -> Self {
        Self { schema }
    }

    pub fn root_schema(&self) -> &Value {
        &self.schema
    }

    pub fn container_view<'a>(&'a self, schema: &'a Value) -> Option<ContainerView<'a>> {
        let object = self.resolve(schema)?.as_object()?;
        if object
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| !required.is_empty())
        {
            return None;
        }

        let properties = object.get("properties").and_then(Value::as_object);
        let additional = object
            .get("additionalProperties")
            .filter(|additional| additional.is_object());
        let has_pattern_properties = object
            .get("patternProperties")
            .and_then(Value::as_object)
            .is_some_and(|pattern_properties| !pattern_properties.is_empty());
        if properties.is_some_and(|properties| !properties.is_empty())
            || additional.is_some()
            || has_pattern_properties
        {
            return Some(ContainerView {
                properties,
                additional,
            });
        }
        self.container_view(single_non_null_branch(object)?)
    }

    fn resolve<'a>(&'a self, schema: &'a Value) -> Option<&'a Value> {
        let Some(reference) = schema.get("$ref").and_then(Value::as_str) else {
            return Some(schema);
        };
        let definition_name = reference.strip_prefix("#/$defs/")?;
        self.resolve(self.schema.get("$defs")?.get(definition_name)?)
    }
}

fn single_non_null_branch(object: &Map<String, Value>) -> Option<&Value> {
    let mut non_null_branches = object
        .get("anyOf")?
        .as_array()?
        .iter()
        .filter(|branch| branch.get("type").and_then(Value::as_str) != Some("null"));
    let first = non_null_branches.next()?;
    non_null_branches.next().is_none().then_some(first)
}
