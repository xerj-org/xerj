//! Pure-Rust JSON Schema validator and deterministic schema-constrained projector (#1790).
//!
//! Supports the JSON Schema Draft 2020-12 / OpenAI `response_format` subset:
//! - `type`: `object`, `array`, `string`, `number`, `integer`, `boolean`, `null`, and
//!   union arrays such as `["string", "null"]`
//! - Object keywords: `properties`, `required`, `additionalProperties`, `minProperties`, `maxProperties`
//! - Array keywords: `items`, `minItems`, `maxItems`, `uniqueItems`
//! - String keywords: `minLength`, `maxLength`, `pattern` (compiled with a bounded size limit)
//! - Numeric keywords: `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `multipleOf`
//! - Value keywords: `enum`, `const`
//! - Combinators: `anyOf`, `oneOf`, `allOf`
//! - Local references: `$ref` into `#/$defs/...` or `#/definitions/...`
//!
//! # Zero-violation guarantee
//!
//! [`project_to_schema`] validates every candidate value against its property sub-schema and
//! runs [`validate_instance`] on the assembled JSON document before returning. Whenever a
//! required field lacks grounded evidence:
//! - if the property schema permits `null`, it fills `null` (remaining schema-valid) and flags
//!   `abstain = true`, `escalate = true`, with the field recorded in `missing_fields`;
//! - if the property schema is non-nullable, it refuses to fabricate a placeholder value and
//!   returns `value = Value::Null`, `schema_valid = false`, `abstain = true`, `escalate = true`,
//!   with explicit `missing_fields` rather than emitting an unvalidated or hallucinated object.

use std::collections::{BTreeMap, BTreeSet};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

/// Maximum nesting / `$ref` resolution depth allowed in a schema or instance.
pub const MAX_SCHEMA_DEPTH: usize = 32;

/// Compiled regex NFA/DFA size cap (1 MiB) to guard against ReDoS patterns in user schemas.
pub const MAX_REGEX_SIZE_BYTES: usize = 1 << 20;

/// Valid primitive JSON Schema type names.
const VALID_TYPES: &[&str] = &[
    "object", "array", "string", "number", "integer", "boolean", "null",
];

/// Primary non-null JSON Schema type classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaType {
    Object,
    Array,
    String,
    Number,
    Integer,
    Boolean,
    Null,
}

impl SchemaType {
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "object" => Some(Self::Object),
            "array" => Some(Self::Array),
            "string" => Some(Self::String),
            "number" => Some(Self::Number),
            "integer" => Some(Self::Integer),
            "boolean" => Some(Self::Boolean),
            "null" => Some(Self::Null),
            _ => None,
        }
    }
}

/// Errors encountered while validating a JSON Schema definition itself (HTTP 400).
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum SchemaError {
    #[error("schema at `{path}` must be a JSON object or boolean")]
    NotAnObject { path: String },
    #[error("invalid `type` at `{path}`: {detail}")]
    InvalidType { path: String, detail: String },
    #[error("invalid `{keyword}` at `{path}`: {detail}")]
    InvalidKeyword {
        path: String,
        keyword: String,
        detail: String,
    },
    #[error("invalid regex `pattern` at `{path}`: {detail}")]
    InvalidPattern { path: String, detail: String },
    #[error("unresolvable `$ref` `{reference}` at `{path}`")]
    UnresolvableRef { path: String, reference: String },
    #[error("schema exceeds maximum nesting depth ({MAX_SCHEMA_DEPTH}) at `{path}`")]
    DepthExceeded { path: String },
}

/// A single instance-against-schema validation failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationViolation {
    pub path: String,
    pub keyword: String,
    pub message: String,
}

/// Outcome of projecting candidate values onto a validated JSON Schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectionOutcome {
    /// Schema-valid JSON instance when `schema_valid == true`, or `Value::Null` when abstaining
    /// on unfillable non-nullable required fields.
    pub value: Value,
    /// `true` iff `value` passed `validate_instance(schema, &value)` with zero violations.
    pub schema_valid: bool,
    /// Required field paths (dotted for nested objects) that lacked valid grounded evidence.
    pub missing_fields: Vec<String>,
    /// `true` when any required field was missing (or the schema could not be grounded).
    pub abstain: bool,
    /// `true` when downstream callers should escalate (missing required fields or invalid).
    pub escalate: bool,
    /// Any remaining validation violations (always empty when `schema_valid == true`).
    pub violations: Vec<ValidationViolation>,
}

/// Compile a regex pattern with a strict compiled size limit to prevent pathological patterns.
pub fn compile_bounded_regex(pattern: &str) -> Result<Regex, SchemaError> {
    RegexBuilder::new(pattern)
        .size_limit(MAX_REGEX_SIZE_BYTES)
        .build()
        .map_err(|e| SchemaError::InvalidPattern {
            path: "$".to_string(),
            detail: e.to_string(),
        })
}

/// Validate that `schema` is a well-formed JSON Schema within the supported Draft 2020-12 subset.
pub fn validate_schema_definition(schema: &Value) -> Result<(), SchemaError> {
    validate_schema_node(schema, schema, "$", 0)
}

fn validate_schema_node(
    root: &Value,
    node: &Value,
    path: &str,
    depth: usize,
) -> Result<(), SchemaError> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(SchemaError::DepthExceeded {
            path: path.to_string(),
        });
    }
    if node.is_boolean() {
        return Ok(());
    }
    let Some(obj) = node.as_object() else {
        return Err(SchemaError::NotAnObject {
            path: path.to_string(),
        });
    };

    if let Some(ref_val) = obj.get("$ref") {
        let Some(ref_str) = ref_val.as_str() else {
            return Err(SchemaError::InvalidKeyword {
                path: path.to_string(),
                keyword: "$ref".to_string(),
                detail: "must be a string".to_string(),
            });
        };
        let target = resolve_local_ref(root, ref_str, path)?;
        validate_schema_node(root, target, path, depth + 1)?;
    }

    if let Some(defs) = obj.get("$defs").or_else(|| obj.get("definitions")) {
        let Some(defs_obj) = defs.as_object() else {
            return Err(SchemaError::InvalidKeyword {
                path: path.to_string(),
                keyword: "$defs".to_string(),
                detail: "must be an object".to_string(),
            });
        };
        for (name, sub) in defs_obj {
            validate_schema_node(root, sub, &format!("{path}.$defs.{name}"), depth + 1)?;
        }
    }

    if let Some(ty) = obj.get("type") {
        match ty {
            Value::String(s) => {
                if !VALID_TYPES.contains(&s.as_str()) {
                    return Err(SchemaError::InvalidType {
                        path: path.to_string(),
                        detail: format!("unknown type `{s}`"),
                    });
                }
            }
            Value::Array(arr) => {
                if arr.is_empty() {
                    return Err(SchemaError::InvalidType {
                        path: path.to_string(),
                        detail: "type array must not be empty".to_string(),
                    });
                }
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(SchemaError::InvalidType {
                            path: path.to_string(),
                            detail: "type array elements must be strings".to_string(),
                        });
                    };
                    if !VALID_TYPES.contains(&s) {
                        return Err(SchemaError::InvalidType {
                            path: path.to_string(),
                            detail: format!("unknown type `{s}`"),
                        });
                    }
                }
            }
            _ => {
                return Err(SchemaError::InvalidType {
                    path: path.to_string(),
                    detail: "must be a string or array of strings".to_string(),
                });
            }
        }
    }

    if let Some(props) = obj.get("properties") {
        let Some(props_obj) = props.as_object() else {
            return Err(SchemaError::InvalidKeyword {
                path: path.to_string(),
                keyword: "properties".to_string(),
                detail: "must be an object".to_string(),
            });
        };
        for (k, v) in props_obj {
            validate_schema_node(root, v, &format!("{path}.properties.{k}"), depth + 1)?;
        }
    }

    if let Some(req) = obj.get("required") {
        let Some(req_arr) = req.as_array() else {
            return Err(SchemaError::InvalidKeyword {
                path: path.to_string(),
                keyword: "required".to_string(),
                detail: "must be an array of strings".to_string(),
            });
        };
        for item in req_arr {
            if !item.is_string() {
                return Err(SchemaError::InvalidKeyword {
                    path: path.to_string(),
                    keyword: "required".to_string(),
                    detail: "every element must be a string".to_string(),
                });
            }
        }
    }

    if let Some(ap) = obj.get("additionalProperties") {
        if !ap.is_boolean() {
            validate_schema_node(root, ap, &format!("{path}.additionalProperties"), depth + 1)?;
        }
    }

    if let Some(items) = obj.get("items") {
        validate_schema_node(root, items, &format!("{path}.items"), depth + 1)?;
    }

    if let Some(en) = obj.get("enum") {
        let Some(arr) = en.as_array() else {
            return Err(SchemaError::InvalidKeyword {
                path: path.to_string(),
                keyword: "enum".to_string(),
                detail: "must be a non-empty array".to_string(),
            });
        };
        if arr.is_empty() {
            return Err(SchemaError::InvalidKeyword {
                path: path.to_string(),
                keyword: "enum".to_string(),
                detail: "must not be empty".to_string(),
            });
        }
    }

    let min_len = parse_non_neg_usize(obj, "minLength", path)?;
    let max_len = parse_non_neg_usize(obj, "maxLength", path)?;
    if let (Some(lo), Some(hi)) = (min_len, max_len) {
        if lo > hi {
            return Err(SchemaError::InvalidKeyword {
                path: path.to_string(),
                keyword: "minLength".to_string(),
                detail: format!("minLength ({lo}) > maxLength ({hi})"),
            });
        }
    }

    let min_items = parse_non_neg_usize(obj, "minItems", path)?;
    let max_items = parse_non_neg_usize(obj, "maxItems", path)?;
    if let (Some(lo), Some(hi)) = (min_items, max_items) {
        if lo > hi {
            return Err(SchemaError::InvalidKeyword {
                path: path.to_string(),
                keyword: "minItems".to_string(),
                detail: format!("minItems ({lo}) > maxItems ({hi})"),
            });
        }
    }

    let min_props = parse_non_neg_usize(obj, "minProperties", path)?;
    let max_props = parse_non_neg_usize(obj, "maxProperties", path)?;
    if let (Some(lo), Some(hi)) = (min_props, max_props) {
        if lo > hi {
            return Err(SchemaError::InvalidKeyword {
                path: path.to_string(),
                keyword: "minProperties".to_string(),
                detail: format!("minProperties ({lo}) > maxProperties ({hi})"),
            });
        }
    }

    let minimum = parse_f64_kw(obj, "minimum", path)?;
    let maximum = parse_f64_kw(obj, "maximum", path)?;
    if let (Some(lo), Some(hi)) = (minimum, maximum) {
        if lo > hi {
            return Err(SchemaError::InvalidKeyword {
                path: path.to_string(),
                keyword: "minimum".to_string(),
                detail: format!("minimum ({lo}) > maximum ({hi})"),
            });
        }
    }
    let _ = parse_f64_kw(obj, "exclusiveMinimum", path)?;
    let _ = parse_f64_kw(obj, "exclusiveMaximum", path)?;
    if let Some(m) = parse_f64_kw(obj, "multipleOf", path)? {
        if m <= 0.0 || !m.is_finite() {
            return Err(SchemaError::InvalidKeyword {
                path: path.to_string(),
                keyword: "multipleOf".to_string(),
                detail: "must be a positive finite number".to_string(),
            });
        }
    }

    if let Some(pat) = obj.get("pattern") {
        let Some(pat_str) = pat.as_str() else {
            return Err(SchemaError::InvalidKeyword {
                path: path.to_string(),
                keyword: "pattern".to_string(),
                detail: "must be a string".to_string(),
            });
        };
        RegexBuilder::new(pat_str)
            .size_limit(MAX_REGEX_SIZE_BYTES)
            .build()
            .map_err(|e| SchemaError::InvalidPattern {
                path: path.to_string(),
                detail: e.to_string(),
            })?;
    }

    for comb in ["anyOf", "oneOf", "allOf"] {
        if let Some(val) = obj.get(comb) {
            let Some(arr) = val.as_array() else {
                return Err(SchemaError::InvalidKeyword {
                    path: path.to_string(),
                    keyword: comb.to_string(),
                    detail: "must be a non-empty array of schemas".to_string(),
                });
            };
            if arr.is_empty() {
                return Err(SchemaError::InvalidKeyword {
                    path: path.to_string(),
                    keyword: comb.to_string(),
                    detail: "must not be empty".to_string(),
                });
            }
            for (i, sub) in arr.iter().enumerate() {
                validate_schema_node(root, sub, &format!("{path}.{comb}[{i}]"), depth + 1)?;
            }
        }
    }

    Ok(())
}

fn parse_non_neg_usize(
    obj: &Map<String, Value>,
    keyword: &str,
    path: &str,
) -> Result<Option<usize>, SchemaError> {
    let Some(val) = obj.get(keyword) else {
        return Ok(None);
    };
    let Some(n) = val.as_u64() else {
        return Err(SchemaError::InvalidKeyword {
            path: path.to_string(),
            keyword: keyword.to_string(),
            detail: "must be a non-negative integer".to_string(),
        });
    };
    usize::try_from(n)
        .map(Some)
        .map_err(|_| SchemaError::InvalidKeyword {
            path: path.to_string(),
            keyword: keyword.to_string(),
            detail: "integer out of range".to_string(),
        })
}

fn parse_f64_kw(
    obj: &Map<String, Value>,
    keyword: &str,
    path: &str,
) -> Result<Option<f64>, SchemaError> {
    let Some(val) = obj.get(keyword) else {
        return Ok(None);
    };
    let Some(f) = val.as_f64() else {
        return Err(SchemaError::InvalidKeyword {
            path: path.to_string(),
            keyword: keyword.to_string(),
            detail: "must be a number".to_string(),
        });
    };
    if !f.is_finite() {
        return Err(SchemaError::InvalidKeyword {
            path: path.to_string(),
            keyword: keyword.to_string(),
            detail: "must be finite".to_string(),
        });
    }
    Ok(Some(f))
}

/// Resolve a local JSON pointer `$ref` (e.g. `#/$defs/Address` or `#/definitions/Address`).
pub fn resolve_local_ref<'a>(
    root: &'a Value,
    reference: &str,
    path: &str,
) -> Result<&'a Value, SchemaError> {
    if reference == "#" {
        return Ok(root);
    }
    let Some(pointer) = reference.strip_prefix('#') else {
        return Err(SchemaError::UnresolvableRef {
            path: path.to_string(),
            reference: reference.to_string(),
        });
    };
    root.pointer(pointer)
        .ok_or_else(|| SchemaError::UnresolvableRef {
            path: path.to_string(),
            reference: reference.to_string(),
        })
}

/// Dereference `$ref` chains up to `MAX_SCHEMA_DEPTH`.
pub fn deref_schema<'a>(root: &'a Value, mut node: &'a Value) -> &'a Value {
    for _ in 0..MAX_SCHEMA_DEPTH {
        if let Some(ref_str) = node.get("$ref").and_then(Value::as_str) {
            if let Ok(target) = resolve_local_ref(root, ref_str, "$") {
                node = target;
                continue;
            }
        }
        break;
    }
    node
}

/// Validate a JSON `instance` against `schema`. Returns `Ok(())` iff there are zero violations.
pub fn validate_instance(schema: &Value, instance: &Value) -> Result<(), Vec<ValidationViolation>> {
    let mut violations = Vec::new();
    validate_instance_node(schema, schema, instance, "$", 0, &mut violations);
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

fn validate_instance_node(
    root: &Value,
    schema: &Value,
    instance: &Value,
    path: &str,
    depth: usize,
    violations: &mut Vec<ValidationViolation>,
) {
    if depth > MAX_SCHEMA_DEPTH {
        violations.push(ValidationViolation {
            path: path.to_string(),
            keyword: "$depth".to_string(),
            message: format!("exceeded max validation depth ({MAX_SCHEMA_DEPTH})"),
        });
        return;
    }

    if let Some(b) = schema.as_bool() {
        if !b {
            violations.push(ValidationViolation {
                path: path.to_string(),
                keyword: "false".to_string(),
                message: "schema `false` rejects all values".to_string(),
            });
        }
        return;
    }

    let Some(obj) = schema.as_object() else {
        violations.push(ValidationViolation {
            path: path.to_string(),
            keyword: "schema".to_string(),
            message: "schema node is not an object or boolean".to_string(),
        });
        return;
    };

    if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
        match resolve_local_ref(root, ref_str, path) {
            Ok(target) => {
                validate_instance_node(root, target, instance, path, depth + 1, violations);
            }
            Err(e) => {
                violations.push(ValidationViolation {
                    path: path.to_string(),
                    keyword: "$ref".to_string(),
                    message: e.to_string(),
                });
            }
        }
    }

    // `type`
    if let Some(ty) = obj.get("type") {
        let matched = match ty {
            Value::String(s) => value_matches_type(instance, s),
            Value::Array(arr) => arr
                .iter()
                .filter_map(Value::as_str)
                .any(|s| value_matches_type(instance, s)),
            _ => false,
        };
        if !matched {
            violations.push(ValidationViolation {
                path: path.to_string(),
                keyword: "type".to_string(),
                message: format!("expected type {ty}, got {}", json_value_type_name(instance)),
            });
        }
    }

    // `const`
    if let Some(expected) = obj.get("const") {
        if !json_values_equal(instance, expected) {
            violations.push(ValidationViolation {
                path: path.to_string(),
                keyword: "const".to_string(),
                message: format!("value does not equal const {expected}"),
            });
        }
    }

    // `enum`
    if let Some(Value::Array(allowed)) = obj.get("enum") {
        if !allowed.iter().any(|v| json_values_equal(instance, v)) {
            violations.push(ValidationViolation {
                path: path.to_string(),
                keyword: "enum".to_string(),
                message: format!("value {instance} is not in enum"),
            });
        }
    }

    // String keywords
    if let Some(s) = instance.as_str() {
        let char_len = s.chars().count();
        if let Some(min_len) = obj.get("minLength").and_then(Value::as_u64) {
            if (char_len as u64) < min_len {
                violations.push(ValidationViolation {
                    path: path.to_string(),
                    keyword: "minLength".to_string(),
                    message: format!("string length {char_len} < minLength {min_len}"),
                });
            }
        }
        if let Some(max_len) = obj.get("maxLength").and_then(Value::as_u64) {
            if (char_len as u64) > max_len {
                violations.push(ValidationViolation {
                    path: path.to_string(),
                    keyword: "maxLength".to_string(),
                    message: format!("string length {char_len} > maxLength {max_len}"),
                });
            }
        }
        if let Some(pat) = obj.get("pattern").and_then(Value::as_str) {
            match compile_bounded_regex(pat) {
                Ok(re) => {
                    if !re.is_match(s) {
                        violations.push(ValidationViolation {
                            path: path.to_string(),
                            keyword: "pattern".to_string(),
                            message: format!("string does not match pattern `{pat}`"),
                        });
                    }
                }
                Err(e) => {
                    violations.push(ValidationViolation {
                        path: path.to_string(),
                        keyword: "pattern".to_string(),
                        message: e.to_string(),
                    });
                }
            }
        }
    }

    // Numeric keywords
    if let Some(num) = instance.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(Value::as_f64) {
            if num < min {
                violations.push(ValidationViolation {
                    path: path.to_string(),
                    keyword: "minimum".to_string(),
                    message: format!("number {num} < minimum {min}"),
                });
            }
        }
        if let Some(max) = obj.get("maximum").and_then(Value::as_f64) {
            if num > max {
                violations.push(ValidationViolation {
                    path: path.to_string(),
                    keyword: "maximum".to_string(),
                    message: format!("number {num} > maximum {max}"),
                });
            }
        }
        if let Some(ex_min) = obj.get("exclusiveMinimum").and_then(Value::as_f64) {
            if num <= ex_min {
                violations.push(ValidationViolation {
                    path: path.to_string(),
                    keyword: "exclusiveMinimum".to_string(),
                    message: format!("number {num} <= exclusiveMinimum {ex_min}"),
                });
            }
        }
        if let Some(ex_max) = obj.get("exclusiveMaximum").and_then(Value::as_f64) {
            if num >= ex_max {
                violations.push(ValidationViolation {
                    path: path.to_string(),
                    keyword: "exclusiveMaximum".to_string(),
                    message: format!("number {num} >= exclusiveMaximum {ex_max}"),
                });
            }
        }
        if let Some(mult) = obj.get("multipleOf").and_then(Value::as_f64) {
            if mult > 0.0 {
                let quotient = num / mult;
                let nearest = quotient.round();
                if (quotient - nearest).abs() > 1e-9 {
                    violations.push(ValidationViolation {
                        path: path.to_string(),
                        keyword: "multipleOf".to_string(),
                        message: format!("number {num} is not a multiple of {mult}"),
                    });
                }
            }
        }
    }

    // Array keywords
    if let Some(arr) = instance.as_array() {
        if let Some(min_items) = obj.get("minItems").and_then(Value::as_u64) {
            if (arr.len() as u64) < min_items {
                violations.push(ValidationViolation {
                    path: path.to_string(),
                    keyword: "minItems".to_string(),
                    message: format!("array length {} < minItems {min_items}", arr.len()),
                });
            }
        }
        if let Some(max_items) = obj.get("maxItems").and_then(Value::as_u64) {
            if (arr.len() as u64) > max_items {
                violations.push(ValidationViolation {
                    path: path.to_string(),
                    keyword: "maxItems".to_string(),
                    message: format!("array length {} > maxItems {max_items}", arr.len()),
                });
            }
        }
        if obj.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
            'outer: for i in 0..arr.len() {
                for j in (i + 1)..arr.len() {
                    if json_values_equal(&arr[i], &arr[j]) {
                        violations.push(ValidationViolation {
                            path: path.to_string(),
                            keyword: "uniqueItems".to_string(),
                            message: format!("duplicate array elements at indices {i} and {j}"),
                        });
                        break 'outer;
                    }
                }
            }
        }
        if let Some(items_schema) = obj.get("items") {
            for (i, elem) in arr.iter().enumerate() {
                validate_instance_node(
                    root,
                    items_schema,
                    elem,
                    &format!("{path}[{i}]"),
                    depth + 1,
                    violations,
                );
            }
        }
    }

    // Object keywords
    if let Some(inst_obj) = instance.as_object() {
        if let Some(min_props) = obj.get("minProperties").and_then(Value::as_u64) {
            if (inst_obj.len() as u64) < min_props {
                violations.push(ValidationViolation {
                    path: path.to_string(),
                    keyword: "minProperties".to_string(),
                    message: format!(
                        "object property count {} < minProperties {min_props}",
                        inst_obj.len()
                    ),
                });
            }
        }
        if let Some(max_props) = obj.get("maxProperties").and_then(Value::as_u64) {
            if (inst_obj.len() as u64) > max_props {
                violations.push(ValidationViolation {
                    path: path.to_string(),
                    keyword: "maxProperties".to_string(),
                    message: format!(
                        "object property count {} > maxProperties {max_props}",
                        inst_obj.len()
                    ),
                });
            }
        }
        if let Some(Value::Array(required)) = obj.get("required") {
            for req_key in required.iter().filter_map(Value::as_str) {
                if !inst_obj.contains_key(req_key) {
                    violations.push(ValidationViolation {
                        path: format!("{path}.{req_key}"),
                        keyword: "required".to_string(),
                        message: format!("missing required property `{req_key}`"),
                    });
                }
            }
        }
        let props_map = obj.get("properties").and_then(Value::as_object);
        if let Some(props) = props_map {
            for (prop_key, prop_schema) in props {
                if let Some(prop_val) = inst_obj.get(prop_key) {
                    validate_instance_node(
                        root,
                        prop_schema,
                        prop_val,
                        &format!("{path}.{prop_key}"),
                        depth + 1,
                        violations,
                    );
                }
            }
        }
        if let Some(ap) = obj.get("additionalProperties") {
            for (key, val) in inst_obj {
                let is_declared = props_map.is_some_and(|p| p.contains_key(key));
                if !is_declared {
                    match ap {
                        Value::Bool(false) => {
                            violations.push(ValidationViolation {
                                path: format!("{path}.{key}"),
                                keyword: "additionalProperties".to_string(),
                                message: format!("additional property `{key}` is not allowed"),
                            });
                        }
                        Value::Bool(true) => {}
                        sub_schema => {
                            validate_instance_node(
                                root,
                                sub_schema,
                                val,
                                &format!("{path}.{key}"),
                                depth + 1,
                                violations,
                            );
                        }
                    }
                }
            }
        }
    }

    // Combinators
    if let Some(Value::Array(branches)) = obj.get("anyOf") {
        let any_ok = branches.iter().any(|sub| {
            let mut sub_v = Vec::new();
            validate_instance_node(root, sub, instance, path, depth + 1, &mut sub_v);
            sub_v.is_empty()
        });
        if !any_ok {
            violations.push(ValidationViolation {
                path: path.to_string(),
                keyword: "anyOf".to_string(),
                message: "value did not satisfy any branch of `anyOf`".to_string(),
            });
        }
    }
    if let Some(Value::Array(branches)) = obj.get("oneOf") {
        let match_count = branches
            .iter()
            .filter(|sub| {
                let mut sub_v = Vec::new();
                validate_instance_node(root, sub, instance, path, depth + 1, &mut sub_v);
                sub_v.is_empty()
            })
            .count();
        if match_count != 1 {
            violations.push(ValidationViolation {
                path: path.to_string(),
                keyword: "oneOf".to_string(),
                message: format!("value matched {match_count} branches of `oneOf` (expected 1)"),
            });
        }
    }
    if let Some(Value::Array(branches)) = obj.get("allOf") {
        for sub in branches {
            validate_instance_node(root, sub, instance, path, depth + 1, violations);
        }
    }
}

/// JSON Schema type check (Draft 2020-12 semantics: whole floats such as `1.0` are valid integers).
pub fn value_matches_type(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => {
            value.is_i64()
                || value.is_u64()
                || value
                    .as_f64()
                    .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
        }
        _ => false,
    }
}

fn json_value_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// JSON Schema semantic equality (notably `1 == 1.0`).
pub fn json_values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(na), Value::Number(nb)) => match (na.as_f64(), nb.as_f64()) {
            (Some(fa), Some(fb)) => fa == fb,
            _ => na == nb,
        },
        (Value::Array(aa), Value::Array(ab)) => {
            aa.len() == ab.len()
                && aa
                    .iter()
                    .zip(ab.iter())
                    .all(|(x, y)| json_values_equal(x, y))
        }
        (Value::Object(oa), Value::Object(ob)) => {
            oa.len() == ob.len()
                && oa
                    .iter()
                    .all(|(k, va)| ob.get(k).is_some_and(|vb| json_values_equal(va, vb)))
        }
        _ => a == b,
    }
}

/// Returns `true` if `schema` accepts `Value::Null`.
pub fn schema_allows_null(root: &Value, schema: &Value) -> bool {
    let mut violations = Vec::new();
    validate_instance_node(root, schema, &Value::Null, "$", 0, &mut violations);
    violations.is_empty()
}

/// Unwrap `$ref` and nullable `anyOf`/`oneOf` wrappers (e.g. `anyOf: [T, {"type": "null"}]`)
/// to expose the primary non-null sub-schema for type/constraint inspection.
pub fn unwrap_nullable_schema<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    let node = deref_schema(root, schema);
    let Some(obj) = node.as_object() else {
        return node;
    };
    for comb in ["anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = obj.get(comb) {
            let non_null: Vec<&Value> = branches
                .iter()
                .map(|b| deref_schema(root, b))
                .filter(|b| b.get("type").and_then(Value::as_str) != Some("null"))
                .collect();
            if non_null.len() == 1 {
                return non_null[0];
            }
        }
    }
    node
}

/// Determine the primary non-null [`SchemaType`] of a schema node.
pub fn schema_primary_type(root: &Value, schema: &Value) -> Option<SchemaType> {
    let node = unwrap_nullable_schema(root, schema);
    let obj = node.as_object()?;
    if let Some(ty) = obj.get("type") {
        match ty {
            Value::String(s) => return SchemaType::from_str(s),
            Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        if s != "null" {
                            if let Some(st) = SchemaType::from_str(s) {
                                return Some(st);
                            }
                        }
                    }
                }
                if arr.iter().any(|v| v.as_str() == Some("null")) {
                    return Some(SchemaType::Null);
                }
            }
            _ => {}
        }
    }
    // Infer type when omitted but structural keywords are present.
    if obj.contains_key("properties") {
        return Some(SchemaType::Object);
    }
    if obj.contains_key("items") {
        return Some(SchemaType::Array);
    }
    if let Some(Value::Array(en)) = obj.get("enum") {
        for v in en {
            if !v.is_null() {
                return Some(match v {
                    Value::String(_) => SchemaType::String,
                    Value::Bool(_) => SchemaType::Boolean,
                    Value::Number(n) if n.is_i64() || n.is_u64() => SchemaType::Integer,
                    Value::Number(_) => SchemaType::Number,
                    Value::Array(_) => SchemaType::Array,
                    Value::Object(_) => SchemaType::Object,
                    Value::Null => SchemaType::Null,
                });
            }
        }
    }
    if let Some(c) = obj.get("const") {
        return Some(match c {
            Value::String(_) => SchemaType::String,
            Value::Bool(_) => SchemaType::Boolean,
            Value::Number(n) if n.is_i64() || n.is_u64() => SchemaType::Integer,
            Value::Number(_) => SchemaType::Number,
            Value::Array(_) => SchemaType::Array,
            Value::Object(_) => SchemaType::Object,
            Value::Null => SchemaType::Null,
        });
    }
    None
}

/// Deterministically project a map of candidate extracted values onto `schema` with strict
/// validation guarantees.
///
/// `candidates` keys are property names (or dotted paths like `"contact.email"` for nested
/// objects). Every candidate is validated against its property sub-schema; invalid candidates
/// are discarded rather than emitted.
pub fn project_to_schema(
    schema: &Value,
    candidates: &BTreeMap<String, Value>,
    strict: bool,
) -> ProjectionOutcome {
    let mut missing_fields = Vec::new();
    let mut unfillable_required = false;

    let built = project_object_node(
        schema,
        schema,
        "",
        candidates,
        strict,
        0,
        &mut missing_fields,
        &mut unfillable_required,
    );

    missing_fields.sort();
    missing_fields.dedup();

    if unfillable_required {
        return ProjectionOutcome {
            value: Value::Null,
            schema_valid: false,
            abstain: true,
            escalate: true,
            missing_fields,
            violations: Vec::new(),
        };
    }

    match validate_instance(schema, &built) {
        Ok(()) => {
            let abstain = !missing_fields.is_empty();
            ProjectionOutcome {
                value: built,
                schema_valid: true,
                abstain,
                escalate: abstain,
                missing_fields,
                violations: Vec::new(),
            }
        }
        Err(violations) => {
            // Never emit a non-null instance that fails schema validation.
            ProjectionOutcome {
                value: Value::Null,
                schema_valid: false,
                abstain: true,
                escalate: true,
                missing_fields,
                violations,
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn project_object_node(
    root: &Value,
    schema: &Value,
    prefix: &str,
    candidates: &BTreeMap<String, Value>,
    strict: bool,
    depth: usize,
    missing_fields: &mut Vec<String>,
    unfillable_required: &mut bool,
) -> Value {
    if depth > MAX_SCHEMA_DEPTH {
        *unfillable_required = true;
        return Value::Null;
    }

    let node = unwrap_nullable_schema(root, schema);
    let Some(obj) = node.as_object() else {
        return Value::Object(Map::new());
    };

    let required_set: BTreeSet<String> = obj
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let props = obj.get("properties").and_then(Value::as_object);
    let mut out = Map::new();

    if let Some(props_map) = props {
        // Iterate in deterministic sorted order (`BTreeMap`-like via sorted keys).
        let mut keys: Vec<&String> = props_map.keys().collect();
        keys.sort();

        for key in keys {
            let prop_schema = &props_map[key];
            let full_path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            let is_required = required_set.contains(key);
            let allows_null = schema_allows_null(root, prop_schema);

            // Check if this property is a nested object with its own `properties`.
            let unwrapped_prop = unwrap_nullable_schema(root, prop_schema);
            let is_nested_object = schema_primary_type(root, prop_schema)
                == Some(SchemaType::Object)
                && unwrapped_prop
                    .get("properties")
                    .and_then(Value::as_object)
                    .is_some();

            if is_nested_object && !candidates.contains_key(&full_path) {
                let child_prefix = format!("{full_path}.");
                let has_any_child = candidates.keys().any(|k| k.starts_with(&child_prefix));
                if !has_any_child {
                    if is_required {
                        missing_fields.push(full_path);
                        if allows_null {
                            out.insert(key.clone(), Value::Null);
                        } else {
                            *unfillable_required = true;
                        }
                    }
                    continue;
                }
                let mut child_missing = Vec::new();
                let mut child_unfillable = false;
                let nested_val = project_object_node(
                    root,
                    prop_schema,
                    &full_path,
                    candidates,
                    strict,
                    depth + 1,
                    &mut child_missing,
                    &mut child_unfillable,
                );
                if child_unfillable {
                    missing_fields.extend(child_missing);
                    if is_required {
                        if allows_null {
                            out.insert(key.clone(), Value::Null);
                        } else {
                            *unfillable_required = true;
                        }
                    }
                } else {
                    missing_fields.extend(child_missing);
                    let mut v = Vec::new();
                    validate_instance_node(root, prop_schema, &nested_val, &full_path, 0, &mut v);
                    if v.is_empty() {
                        out.insert(key.clone(), nested_val);
                    } else if is_required {
                        missing_fields.push(full_path);
                        if allows_null {
                            out.insert(key.clone(), Value::Null);
                        } else {
                            *unfillable_required = true;
                        }
                    }
                }
                continue;
            }

            if let Some(cand) = candidates.get(&full_path) {
                let mut v = Vec::new();
                validate_instance_node(root, prop_schema, cand, &full_path, 0, &mut v);
                if v.is_empty() {
                    out.insert(key.clone(), cand.clone());
                    continue;
                }
            }

            // Missing or invalid candidate.
            if is_required {
                missing_fields.push(full_path);
                if allows_null {
                    out.insert(key.clone(), Value::Null);
                } else {
                    *unfillable_required = true;
                }
            }
        }
    }

    // If `required` mentions keys not declared in `properties`, handle them honestly.
    for req_key in &required_set {
        let declared = props.is_some_and(|p| p.contains_key(req_key));
        if !declared && !out.contains_key(req_key) {
            let full_path = if prefix.is_empty() {
                req_key.clone()
            } else {
                format!("{prefix}.{req_key}")
            };
            if let Some(cand) = candidates.get(&full_path) {
                if !strict && obj.get("additionalProperties") != Some(&Value::Bool(false)) {
                    out.insert(req_key.clone(), cand.clone());
                    continue;
                }
            }
            missing_fields.push(full_path);
            *unfillable_required = true;
        }
    }

    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn schema_definition_rejects_malformed_types_and_patterns() {
        assert!(validate_schema_definition(&json!("not-an-object")).is_err());
        assert!(validate_schema_definition(&json!({ "type": "bogus" })).is_err());
        assert!(validate_schema_definition(&json!({ "type": [] })).is_err());
        assert!(
            validate_schema_definition(&json!({ "type": "string", "pattern": "[unclosed" }))
                .is_err()
        );
        assert!(validate_schema_definition(
            &json!({ "type": "string", "minLength": 5, "maxLength": 2 })
        )
        .is_err());
        assert!(validate_schema_definition(
            &json!({ "type": "number", "minimum": 10, "maximum": 5 })
        )
        .is_err());
        assert!(validate_schema_definition(&json!({ "enum": [] })).is_err());
        assert!(validate_schema_definition(&json!({ "$ref": "#/$defs/Missing" })).is_err());
    }

    #[test]
    fn schema_instance_validates_draft_2020_12_subset() {
        let schema = json!({
            "type": "object",
            "properties": {
                "email": { "type": "string", "pattern": "^[^@\\s]+@[^@\\s]+\\.[^@\\s]+$" },
                "tier": { "type": "string", "enum": ["starter", "pro", "enterprise"] },
                "price": { "type": "number", "minimum": 0, "maximum": 10000 },
                "seats": { "type": "integer", "minimum": 1 },
                "active": { "type": "boolean" },
                "notes": { "type": ["string", "null"], "minLength": 2, "maxLength": 20 },
                "tags": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 3 },
                "version": { "const": 2 }
            },
            "required": ["email", "tier", "price", "seats", "active", "notes"],
            "additionalProperties": false
        });
        validate_schema_definition(&schema).expect("valid schema");

        let valid = json!({
            "email": "ops@acme.io",
            "tier": "pro",
            "price": 49.99,
            "seats": 5,
            "active": true,
            "notes": null,
            "tags": ["cloud", "ssd"],
            "version": 2
        });
        assert!(validate_instance(&schema, &valid).is_ok());

        let invalid = json!({
            "email": "not-an-email",
            "tier": "gold",
            "price": -1,
            "seats": 2.5,
            "active": "yes",
            "notes": "x",
            "tags": [],
            "version": 3,
            "extra": true
        });
        let errs = validate_instance(&schema, &invalid).unwrap_err();
        assert!(
            errs.len() >= 8,
            "expected multiple violations, got: {errs:?}"
        );
    }

    #[test]
    fn schema_anyof_oneof_and_refs() {
        let schema = json!({
            "$defs": {
                "Contact": {
                    "type": "object",
                    "properties": {
                        "email": { "type": "string" }
                    },
                    "required": ["email"],
                    "additionalProperties": false
                }
            },
            "type": "object",
            "properties": {
                "contact": { "$ref": "#/$defs/Contact" },
                "id": { "oneOf": [{ "type": "string" }, { "type": "integer" }] },
                "nullable_url": { "anyOf": [{ "type": "string" }, { "type": "null" }] }
            },
            "required": ["contact", "id", "nullable_url"],
            "additionalProperties": false
        });
        validate_schema_definition(&schema).expect("valid ref schema");
        assert!(validate_instance(
            &schema,
            &json!({ "contact": { "email": "a@b.co" }, "id": 42, "nullable_url": null })
        )
        .is_ok());
        assert!(validate_instance(
            &schema,
            &json!({ "contact": { "email": "a@b.co" }, "id": true, "nullable_url": null })
        )
        .is_err());
    }

    #[test]
    fn schema_projection_guarantees_zero_violations_on_missing_fields() {
        let nullable_schema = json!({
            "type": "object",
            "properties": {
                "email": { "type": ["string", "null"] },
                "price": { "type": ["number", "null"] }
            },
            "required": ["email", "price"],
            "additionalProperties": false
        });
        let mut cands = BTreeMap::new();
        cands.insert("email".to_string(), json!("sales@host.io"));
        let out = project_to_schema(&nullable_schema, &cands, true);
        assert!(out.schema_valid);
        assert!(out.abstain);
        assert!(out.escalate);
        assert_eq!(out.missing_fields, vec!["price"]);
        assert_eq!(
            out.value,
            json!({ "email": "sales@host.io", "price": null })
        );
        assert!(validate_instance(&nullable_schema, &out.value).is_ok());

        let strict_non_null = json!({
            "type": "object",
            "properties": {
                "email": { "type": "string" },
                "price": { "type": "number" }
            },
            "required": ["email", "price"],
            "additionalProperties": false
        });
        let out2 = project_to_schema(&strict_non_null, &cands, true);
        assert!(!out2.schema_valid);
        assert!(out2.abstain);
        assert!(out2.escalate);
        assert_eq!(out2.missing_fields, vec!["price"]);
        assert_eq!(out2.value, Value::Null);
    }
}
