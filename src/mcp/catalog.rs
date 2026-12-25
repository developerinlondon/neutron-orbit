//! Interactive MCP discovery. Nothing in the catalog grants authority to a
//! message-scoped worker. Core validates full schemas and grants on every call.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct Catalog {
    tools: Option<Vec<Value>>,
}

fn valid_schema(schema: &Value) -> bool {
    schema["type"] == "object"
        && schema.get("properties").is_none_or(Value::is_object)
        && schema.get("required").is_none_or(|required| {
            required
                .as_array()
                .is_some_and(|keys| keys.iter().all(Value::is_string))
        })
}

fn definitions(mut reply: Value) -> Result<Vec<Value>> {
    let Some(Value::Array(tools)) = reply.get_mut("tools").map(Value::take) else {
        anyhow::bail!("missing tools")
    };
    let mut names = HashSet::new();
    for tool in &tools {
        let name = tool["name"].as_str().context("missing name")?;
        ensure!(
            (1..=128).contains(&name.len())
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
                && names.insert(name)
                && valid_schema(&tool["inputSchema"])
                && tool.get("outputSchema").is_none_or(valid_schema)
                && tool.get("description").is_none_or(Value::is_string)
                && tool.get("annotations").is_none_or(Value::is_object),
            "invalid catalog"
        );
    }
    Ok(tools)
}

impl Catalog {
    pub(super) fn load(
        &mut self,
        refresh: bool,
        call: impl FnOnce(&str, &Value) -> Result<Value>,
    ) -> Result<&[Value]> {
        if refresh || self.tools.is_none() {
            // A failed refresh must not keep the previous list callable.
            self.tools = None;
            let response = call("catalog", &json!({"category":"tools"}))?;
            self.tools = Some(definitions(response)?);
        }
        self.tools.as_deref().context("catalog unavailable")
    }
}

// Reject obviously invalid frames locally. Complex schema constraints and
// service-specific checks stay on the server that published the schema.
pub(super) fn accepts(schema: &Value, value: &Value) -> bool {
    let Some(fields) = value.as_object() else {
        return false;
    };
    if let Some(keys) = schema["required"].as_array()
        && !keys
            .iter()
            .all(|key| key.as_str().is_some_and(|k| fields.contains_key(k)))
    {
        return false;
    }
    fields.iter().all(|(key, value)| {
        let Some(field) = schema["properties"].get(key) else {
            return schema["additionalProperties"] != false;
        };
        if field.get("const").is_some_and(|expected| expected != value) {
            return false;
        }
        if field["enum"]
            .as_array()
            .is_some_and(|values| !values.contains(value))
        {
            return false;
        }
        match field["type"].as_str() {
            Some("string") => value.as_str().is_some_and(|s| {
                let len = s.chars().count() as u64;
                len >= field["minLength"].as_u64().unwrap_or(0)
                    && len <= field["maxLength"].as_u64().unwrap_or(u64::MAX)
            }),
            Some("integer") => {
                (value.is_i64() || value.is_u64())
                    && field["minimum"]
                        .as_f64()
                        .is_none_or(|min| value.as_f64().is_some_and(|v| v >= min))
                    && field["maximum"]
                        .as_f64()
                        .is_none_or(|max| value.as_f64().is_some_and(|v| v <= max))
            }
            Some("number") => value.is_number(),
            Some("array") => value.is_array(),
            Some("object") => value.is_object(),
            Some("boolean") => value.is_boolean(),
            Some("null") => value.is_null(),
            _ => true,
        }
    })
}

pub(super) fn valid_output(definition: &Value, value: &Value) -> bool {
    let Some(schema) = definition.get("outputSchema") else {
        return true;
    };
    if schema["properties"].get("untrusted").is_some() && value["untrusted"] != true {
        return false;
    }
    accepts(schema, value)
}
