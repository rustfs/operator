// Copyright 2025 RustFS Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use serde_json::Value;

/// The document and revision returned by a single GetPolicy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustfsPolicySnapshot {
    pub document: String,
    pub etag: Option<String>,
}

/// RustFS exports IAM actions and resources as arrays and uses AWS lifecycle
/// names. Apply those spelling changes only to IAM policies, preserving the
/// existing bucket policy hashes.
pub fn normalize_canned_policy_document(document: &str) -> Result<String, String> {
    let mut value = serde_json::from_str::<Value>(document)
        .map_err(|error| format!("policy document must be valid JSON: {error}"))?;
    if !value.is_object() {
        return Err("policy document must be a JSON object".to_owned());
    }
    if let Some(statements) = value.get_mut("Statement").and_then(Value::as_array_mut) {
        for statement in statements {
            for key in ["Action", "NotAction", "Resource", "NotResource"] {
                let Some(field) = statement.get_mut(key) else {
                    continue;
                };
                if field.is_string() {
                    *field = Value::Array(vec![field.take()]);
                }
                if matches!(key, "Action" | "NotAction")
                    && let Some(actions) = field.as_array_mut()
                {
                    for action in actions {
                        *action = match action.as_str() {
                            Some("s3:GetBucketLifecycle") => "s3:GetLifecycleConfiguration".into(),
                            Some("s3:PutBucketLifecycle") => "s3:PutLifecycleConfiguration".into(),
                            _ => continue,
                        };
                    }
                }
            }
        }
    }
    normalized_json(value)
}

pub fn normalize_policy_document(document: &str) -> Result<String, String> {
    let value = serde_json::from_str::<Value>(document)
        .map_err(|error| format!("policy document must be valid JSON: {error}"))?;
    normalized_json(value)
}

fn normalized_json(value: Value) -> Result<String, String> {
    let normalized = normalize_policy_value(value);
    serde_json::to_string(&normalized)
        .map_err(|error| format!("failed to normalize policy document: {error}"))
}

fn normalize_policy_value(value: Value) -> Value {
    match value {
        Value::Object(mut object) => {
            if object
                .get("ID")
                .and_then(Value::as_str)
                .is_some_and(|id| id.is_empty())
            {
                object.remove("ID");
            }

            match object.get("Statement").cloned() {
                Some(Value::Array(statements)) => {
                    let mut normalized_statements = statements
                        .iter()
                        .map(normalize_policy_statement)
                        .collect::<Vec<_>>();
                    normalized_statements.sort_by_key(statement_sort_key);
                    object.insert("Statement".to_string(), Value::Array(normalized_statements));
                }
                Some(statement) => {
                    object.insert(
                        "Statement".to_string(),
                        normalize_policy_statement(&statement),
                    );
                }
                None => {}
            }

            Value::Object(object)
        }
        value => value,
    }
}

fn normalize_policy_statement(statement: &Value) -> Value {
    match statement {
        Value::Object(object) => {
            let mut normalized = object.clone();
            for key in ["Action", "NotAction", "Resource", "NotResource"] {
                if let Some(value) = normalized.get(key).cloned() {
                    normalized.insert(key.to_string(), normalize_string_or_string_array(&value));
                }
            }
            if normalized
                .get("Sid")
                .and_then(Value::as_str)
                .is_some_and(|sid| sid.is_empty())
            {
                normalized.remove("Sid");
            }
            if normalized
                .get("Condition")
                .is_some_and(is_empty_json_object)
            {
                normalized.remove("Condition");
            }
            Value::Object(normalized)
        }
        statement => statement.clone(),
    }
}

fn normalize_string_or_string_array(value: &Value) -> Value {
    match value {
        Value::String(action) => Value::String(action.clone()),
        Value::Array(items) => {
            let mut normalized = items.clone();
            normalized.sort_by(|left, right| {
                left.as_str()
                    .unwrap_or_default()
                    .cmp(right.as_str().unwrap_or_default())
            });
            Value::Array(normalized)
        }
        _ => value.clone(),
    }
}

fn is_empty_json_object(value: &Value) -> bool {
    value.as_object().is_some_and(|object| object.is_empty())
}

fn statement_sort_key(statement: &Value) -> String {
    normalize_policy_statement(statement).to_string()
}
