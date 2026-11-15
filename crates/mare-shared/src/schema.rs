//! Offline, bounded validator for the tool JSON Schema subset (SPEC §3.2) and structured outputs.
use serde_json::Value;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};

const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 10_000;
const MAX_ENUM_VALUES: usize = 128;
const MAX_VALIDATION_STEPS: usize = 50_000;
const PATTERN_BACKTRACK_LIMIT: usize = 10_000;
const STEP_BUDGET_KEYWORD: &str = "__mare_step_budget__";

thread_local! {
    static VALIDATION_BUDGET: Cell<Option<(usize, bool)>> = const { Cell::new(None) };
    #[cfg(test)]
    static STEP_KEYWORD_CALLS: Cell<usize> = const { Cell::new(0) };
}

fn consume_validation_step(weight: usize) -> bool {
    #[cfg(test)]
    STEP_KEYWORD_CALLS.with(|c| c.set(c.get().saturating_add(1)));
    VALIDATION_BUDGET.with(|cell| {
        let Some((remaining, exceeded)) = cell.get() else {
            return true;
        };
        if exceeded || remaining < weight {
            cell.set(Some((0, true)));
            false
        } else {
            cell.set(Some((remaining - weight, false)));
            true
        }
    })
}

struct StepBudgetGuard {
    previous: Option<(usize, bool)>,
}

impl StepBudgetGuard {
    fn new(budget: usize) -> Self {
        let previous = VALIDATION_BUDGET.with(|cell| cell.replace(Some((budget, false))));
        Self { previous }
    }

    fn exceeded(&self) -> bool {
        VALIDATION_BUDGET.with(|cell| cell.get().is_some_and(|(_, exceeded)| exceeded))
    }
}

impl Drop for StepBudgetGuard {
    fn drop(&mut self) {
        VALIDATION_BUDGET.with(|cell| cell.set(self.previous));
    }
}

struct StepBudgetKeyword {
    weight: usize,
}

impl<'i> jsonschema::Keyword<'i> for StepBudgetKeyword {
    fn validate(&self, _instance: &'i Value) -> Result<(), jsonschema::ValidationError<'i>> {
        if consume_validation_step(self.weight) {
            Ok(())
        } else {
            Err(jsonschema::ValidationError::custom("schema validation resource limit exceeded"))
        }
    }

    fn is_valid(&self, _instance: &'i Value) -> bool {
        consume_validation_step(self.weight)
    }
}

fn instrument_schema_map(val: Option<&mut Value>, is_output_schema: bool) {
    if let Some(Value::Object(map)) = val {
        for sub in map.values_mut() {
            instrument_schema(sub, is_output_schema);
        }
    }
}

fn instrument_schema_list(val: Option<&mut Value>, is_output_schema: bool) {
    if let Some(Value::Array(arr)) = val {
        for sub in arr.iter_mut() {
            instrument_schema(sub, is_output_schema);
        }
    }
}

fn instrument_schema(v: &mut Value, is_output_schema: bool) {
    let Some(obj) = v.as_object_mut() else {
        return;
    };
    let mut weight = 1usize;
    for key in ["allOf", "anyOf", "oneOf"] {
        if let Some(Value::Array(arr)) = obj.get(key) {
            weight = weight.saturating_add(arr.len());
        }
    }
    instrument_schema_map(obj.get_mut("properties"), is_output_schema);
    if let Some(sub) = obj.get_mut("additionalProperties")
        && sub.is_object()
    {
        instrument_schema(sub, is_output_schema);
    }
    if let Some(items) = obj.get_mut("items") {
        if items.is_array() {
            instrument_schema_list(Some(items), is_output_schema);
        } else {
            instrument_schema(items, is_output_schema);
        }
    }
    instrument_schema_list(obj.get_mut("oneOf"), is_output_schema);

    if is_output_schema {
        for key in ["not", "if", "then", "else", "contentSchema"] {
            if let Some(sub) = obj.get_mut(key) {
                instrument_schema(sub, true);
            }
        }
        for key in ["allOf", "anyOf", "prefixItems"] {
            instrument_schema_list(obj.get_mut(key), true);
        }
        for key in ["patternProperties", "$defs", "definitions"] {
            instrument_schema_map(obj.get_mut(key), true);
        }
        for key in ["dependentSchemas", "dependencies"] {
            if let Some(Value::Object(map)) = obj.get_mut(key) {
                for sub in map.values_mut() {
                    if sub.is_object() {
                        instrument_schema(sub, true);
                    }
                }
            }
        }
        for key in ["unevaluatedProperties", "additionalItems", "unevaluatedItems", "contains", "propertyNames"] {
            if let Some(sub) = obj.get_mut(key)
                && sub.is_object()
            {
                instrument_schema(sub, true);
            }
        }
    }

    obj.insert(STEP_BUDGET_KEYWORD.to_string(), Value::from(weight as u64));
}

struct OfflineRetriever;

impl jsonschema::Retrieve for OfflineRetriever {
    fn retrieve(&self, uri: &jsonschema::Uri<String>) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err(format!("external $ref {uri:?} is not supported (offline validator)").into())
    }
}

fn build_validator(schema: &Value, is_output_schema: bool) -> Result<jsonschema::Validator, String> {
    let mut instrumented = schema.clone();
    instrument_schema(&mut instrumented, is_output_schema);
    jsonschema::options()
        .with_retriever(OfflineRetriever)
        .with_pattern_options(jsonschema::PatternOptions::fancy_regex().backtrack_limit(PATTERN_BACKTRACK_LIMIT))
        .with_keyword(STEP_BUDGET_KEYWORD, |_, val, _| {
            let weight = val.as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(1).max(1);
            Ok(Box::new(StepBudgetKeyword { weight }))
        })
        .build(&instrumented)
        .map_err(|e| format!("$: {e}"))
}

fn validate_with_budget(
    validator: &jsonschema::Validator,
    value: &Value,
    schema_nodes: usize,
    instance_nodes: usize,
) -> Result<(), String> {
    let guard = StepBudgetGuard::new(MAX_VALIDATION_STEPS);
    // Run `is_valid` first so budget exhaustion or valid inputs never trigger `collect_errors`,
    // which in `anyOf`/`oneOf` unconditionally traverses every failing branch.
    let valid = validator.is_valid(value);
    if guard.exceeded() {
        return Err("$: schema validation resource limit exceeded".into());
    }
    if valid {
        return Ok(());
    }
    if schema_nodes.saturating_mul(instance_nodes) > MAX_VALIDATION_STEPS {
        return Err("$: value does not match schema".into());
    }
    let result = validator.validate(value);
    if guard.exceeded() {
        return Err("$: schema validation resource limit exceeded".into());
    }
    result.map_err(|e| format_validation_error(&e))
}

fn format_validation_error(err: &jsonschema::ValidationError<'_>) -> String {
    let instance_path = err.instance_path().as_str();
    let path = if instance_path.is_empty() { "$" } else { &format!("${instance_path}") };
    format!("{path}: {err}")
}

/// An owned tool schema snapshot. Compilation rejects unsupported or malformed keywords.
#[derive(Clone, Debug)]
pub struct Schema(jsonschema::Validator, bool, usize);

impl Schema {
    pub fn compile(value: Value) -> Result<Self, String> {
        let is_object_root = value.get("type") == Some(&Value::String("object".into()));
        let mut schema = Self::compile_value(value)?;
        if !is_object_root {
            return Err("$: root schema must have type object".into());
        }
        schema.1 = true;
        Ok(schema)
    }

    /// A canonical result may be any lossless JSON value; argument schemas remain objects.
    pub fn compile_value(value: Value) -> Result<Self, String> {
        check_value(&value, "$", 0, &mut MAX_NODES.clone())?;
        let mut budget = MAX_NODES;
        check_schema(&value, "$", 0, &mut budget)?;
        let schema_nodes = MAX_NODES - budget;
        Ok(Self(build_validator(&value, false)?, false, schema_nodes))
    }

    pub fn validate(&self, value: &Value) -> Result<(), String> {
        if self.1 && !value.is_object() {
            return Err("$: arguments must be an object".into());
        }
        let mut val_budget = MAX_NODES;
        check_value(value, "$", 0, &mut val_budget)?;
        let instance_nodes = MAX_NODES - val_budget;
        validate_with_budget(&self.0, value, self.2, instance_nodes)
    }
}

/// An owned structured-output JSON Schema snapshot.
#[derive(Clone, Debug)]
pub struct OutputSchema {
    value: Value,
    validator: jsonschema::Validator,
    schema_nodes: usize,
}

impl OutputSchema {
    pub fn compile(value: Value) -> Result<Self, String> {
        check_value(&value, "$", 0, &mut MAX_NODES.clone())?;
        if !value.is_object() {
            return Err("$: schema must be an object".into());
        }
        let mut budget = MAX_NODES;
        check_output_schema(&value, "$", &mut budget)?;
        let schema_nodes = MAX_NODES - budget;
        let validator = build_validator(&value, true)?;
        Ok(Self { value, validator, schema_nodes })
    }

    pub fn value(&self) -> &Value {
        &self.value
    }

    pub fn validate(&self, value: &Value) -> Result<(), String> {
        let mut val_budget = MAX_NODES;
        check_value(value, "$", 0, &mut val_budget)?;
        let instance_nodes = MAX_NODES - val_budget;
        validate_with_budget(&self.validator, value, self.schema_nodes, instance_nodes)
    }

    pub fn validate_json_text(&self, text: &str) -> Result<Value, String> {
        let value: Value = serde_json::from_str(text).map_err(|e| format!("response is not valid JSON: {e}"))?;
        self.validate(&value)?;
        Ok(value)
    }
}

fn check_value(v: &Value, path: &str, depth: usize, budget: &mut usize) -> Result<(), String> {
    consume(path, depth, budget)?;
    match v {
        Value::Object(m) => {
            for (key, value) in m {
                check_value(value, &format!("{path}/{key}"), depth + 1, budget)?;
            }
        }
        Value::Array(a) => {
            for (index, value) in a.iter().enumerate() {
                check_value(value, &format!("{path}/{index}"), depth + 1, budget)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn check_schema_list(val: &Value, path: &str, depth: usize, budget: &mut usize) -> Result<(), String> {
    let a = val.as_array().filter(|a| !a.is_empty()).ok_or_else(|| format!("{path}: expected a nonempty array"))?;
    for (i, s) in a.iter().enumerate() {
        check_schema(s, &format!("{path}/{i}"), depth + 1, budget)?;
    }
    Ok(())
}

fn check_schema_map(val: &Value, path: &str, depth: usize, budget: &mut usize) -> Result<(), String> {
    let map = val.as_object().ok_or_else(|| format!("{path}: expected an object"))?;
    for (name, schema) in map {
        check_schema(schema, &format!("{path}/{}", name.replace('~', "~0").replace('/', "~1")), depth + 1, budget)?;
    }
    Ok(())
}

fn check_schema(v: &Value, path: &str, depth: usize, budget: &mut usize) -> Result<(), String> {
    consume(path, depth, budget)?;
    let obj = v.as_object().ok_or_else(|| format!("{path}: schema must be an object"))?;
    for (key, val) in obj {
        let p = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
        match key.as_str() {
            "type" => {
                let types: Vec<&Value> = match val {
                    Value::String(_) => vec![val],
                    Value::Array(a) if !a.is_empty() => a.iter().collect(),
                    _ => return Err(format!("{p}: expected a type name or nonempty array of type names")),
                };
                let mut seen = HashSet::new();
                for t in types {
                    let name = t.as_str().ok_or_else(|| format!("{p}: type must be a string"))?;
                    if !matches!(name, "object" | "array" | "string" | "number" | "integer" | "boolean" | "null")
                        || !seen.insert(name)
                    {
                        return Err(format!("{p}: invalid or duplicate type {name:?}"));
                    }
                }
            }
            "properties" => check_schema_map(val, &p, depth, budget)?,
            "required" => {
                let a = val.as_array().ok_or_else(|| format!("{p}: expected an array"))?;
                let mut seen = HashSet::new();
                for v in a {
                    let s = v.as_str().ok_or_else(|| format!("{p}: expected strings"))?;
                    if !seen.insert(s) {
                        return Err(format!("{p}: duplicate required property {s:?}"));
                    }
                }
            }
            "additionalProperties" if val.is_boolean() => {}
            "additionalProperties" | "items" => check_schema(val, &p, depth + 1, budget)?,
            "oneOf" => check_schema_list(val, &p, depth, budget)?,
            "enum" => {
                let a = val
                    .as_array()
                    .filter(|a| !a.is_empty())
                    .ok_or_else(|| format!("{p}: expected a nonempty array"))?;
                if a.len() > MAX_ENUM_VALUES {
                    return Err(format!("{p}: enum exceeds {MAX_ENUM_VALUES} values"));
                }
                for (i, v) in a.iter().enumerate() {
                    if a[..i].iter().any(|other| json_equal(other, v)) {
                        return Err(format!("{p}: duplicate enum value"));
                    }
                }
            }
            "title" | "description" if val.is_string() => {}
            "title" | "description" => return Err(format!("{p}: expected a string")),
            "examples" if !val.is_array() => return Err(format!("{p}: expected an array")),
            "x-mare-order" => {
                let a = val.as_array().ok_or_else(|| format!("{p}: expected an array of strings"))?;
                if !a.iter().all(Value::is_string) {
                    return Err(format!("{p}: expected an array of strings"));
                }
            }
            "default" | "examples" | "const" => {}
            _ => return Err(format!("{p}: unsupported schema keyword")),
        }
    }
    Ok(())
}

fn consume(path: &str, depth: usize, budget: &mut usize) -> Result<(), String> {
    if depth > MAX_DEPTH || *budget == 0 {
        return Err(format!("{path}: schema validation resource limit exceeded"));
    }
    *budget -= 1;
    Ok(())
}

fn resolve_local_pointer<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    if pointer.is_empty() {
        return Some(root);
    }
    let rest = pointer.strip_prefix('/')?;
    let mut cur = root;
    for raw in rest.split('/') {
        let key = raw.replace("~1", "/").replace("~0", "~");
        cur = match cur {
            Value::Object(map) => map.get(&key)?,
            Value::Array(arr) => key.parse::<usize>().ok().and_then(|i| arr.get(i))?,
            _ => return None,
        };
    }
    Some(cur)
}

fn merge_hits(acc: &mut HashMap<String, usize>, other: HashMap<String, usize>, sum: bool) {
    for (k, v) in other {
        let entry = acc.entry(k).or_insert(0);
        *entry = if sum { (*entry).saturating_add(v) } else { (*entry).max(v) };
    }
}

/// Bounds `$ref` and combinator expansion in `OutputSchema` at compile time:
/// - rejects same-instance `$ref` cycles (which cannot terminate on any finite instance),
/// - rejects exponential `$ref`/combinator DAGs exceeding `MAX_NODES`, and
/// - rejects recursive `$ref` cycles with combinator branching factor > 1 on the same instance.
fn check_output_schema(root: &Value, path: &str, budget: &mut usize) -> Result<(), String> {
    let mut active_refs = vec![("#".to_string(), false)];
    check_output_node(root, root, path, 0, budget, &mut active_refs)?;
    Ok(())
}

fn check_output_node(
    root: &Value,
    s: &Value,
    path: &str,
    depth: usize,
    budget: &mut usize,
    active_refs: &mut Vec<(String, bool)>,
) -> Result<HashMap<String, usize>, String> {
    consume(path, depth, budget)?;
    let Some(obj) = s.as_object() else {
        return Ok(HashMap::new());
    };
    let mut hits = HashMap::new();

    if let Some(reference) = obj.get("$ref").and_then(Value::as_str)
        && let Some(target) = resolve_local_pointer(root, reference)
    {
        if let Some((_, descended)) = active_refs.iter().rev().find(|(r, _)| r == reference) {
            if !*descended {
                return Err(format!("{path}: schema validation resource limit exceeded"));
            }
            *hits.entry(reference.to_string()).or_insert(0) += 1;
        } else {
            active_refs.push((reference.to_string(), false));
            let mut sub_hits = check_output_node(root, target, path, depth + 1, budget, active_refs)?;
            active_refs.pop();
            if sub_hits.remove(reference).unwrap_or(0) > 1 {
                return Err(format!("{path}: schema validation resource limit exceeded"));
            }
            merge_hits(&mut hits, sub_hits, true);
        }
    }

    for key in ["not", "if", "then", "else", "contentSchema"] {
        if let Some(sub) = obj.get(key) {
            let sub_hits = check_output_node(root, sub, &format!("{path}/{key}"), depth + 1, budget, active_refs)?;
            merge_hits(&mut hits, sub_hits, true);
        }
    }
    for key in ["allOf", "anyOf", "oneOf"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for (i, sub) in arr.iter().enumerate() {
                let sub_hits =
                    check_output_node(root, sub, &format!("{path}/{key}/{i}"), depth + 1, budget, active_refs)?;
                merge_hits(&mut hits, sub_hits, true);
            }
        }
    }
    for key in ["dependentSchemas", "dependencies"] {
        if let Some(map) = obj.get(key).and_then(Value::as_object) {
            for (name, sub) in map {
                if sub.is_object() || sub.is_boolean() {
                    let sub_hits =
                        check_output_node(root, sub, &format!("{path}/{key}/{name}"), depth + 1, budget, active_refs)?;
                    merge_hits(&mut hits, sub_hits, true);
                }
            }
        }
    }

    // Instance-descending keywords advance to a child value, allowing safe structural recursion.
    let saved_descended: Vec<bool> = active_refs.iter().map(|(_, d)| *d).collect();
    for (_, d) in active_refs.iter_mut() {
        *d = true;
    }

    if let Some(map) = obj.get("properties").and_then(Value::as_object) {
        let mut prop_hits = HashMap::new();
        for (name, sub) in map {
            let sub_hits =
                check_output_node(root, sub, &format!("{path}/properties/{name}"), depth + 1, budget, active_refs)?;
            merge_hits(&mut prop_hits, sub_hits, false);
        }
        merge_hits(&mut hits, prop_hits, true);
    }
    if let Some(arr) = obj.get("prefixItems").and_then(Value::as_array) {
        let mut tuple_hits = HashMap::new();
        for (i, sub) in arr.iter().enumerate() {
            let sub_hits =
                check_output_node(root, sub, &format!("{path}/prefixItems/{i}"), depth + 1, budget, active_refs)?;
            merge_hits(&mut tuple_hits, sub_hits, false);
        }
        merge_hits(&mut hits, tuple_hits, true);
    }
    if let Some(items) = obj.get("items") {
        if let Some(arr) = items.as_array() {
            let mut tuple_hits = HashMap::new();
            for (i, sub) in arr.iter().enumerate() {
                let sub_hits =
                    check_output_node(root, sub, &format!("{path}/items/{i}"), depth + 1, budget, active_refs)?;
                merge_hits(&mut tuple_hits, sub_hits, false);
            }
            merge_hits(&mut hits, tuple_hits, true);
        } else {
            let sub_hits = check_output_node(root, items, &format!("{path}/items"), depth + 1, budget, active_refs)?;
            merge_hits(&mut hits, sub_hits, true);
        }
    }
    if let Some(map) = obj.get("patternProperties").and_then(Value::as_object) {
        for (pat, sub) in map {
            let sub_hits = check_output_node(
                root,
                sub,
                &format!("{path}/patternProperties/{pat}"),
                depth + 1,
                budget,
                active_refs,
            )?;
            merge_hits(&mut hits, sub_hits, true);
        }
    }
    for key in [
        "additionalProperties",
        "unevaluatedProperties",
        "additionalItems",
        "unevaluatedItems",
        "contains",
        "propertyNames",
    ] {
        if let Some(sub) = obj.get(key) {
            let sub_hits = check_output_node(root, sub, &format!("{path}/{key}"), depth + 1, budget, active_refs)?;
            merge_hits(&mut hits, sub_hits, true);
        }
    }

    for ((_, d), saved) in active_refs.iter_mut().zip(saved_descended) {
        *d = saved;
    }

    Ok(hits)
}

// Compare JSON numbers as decimal values without rounding large integers through f64.
fn decimal_parts(s: &str) -> (bool, String, i64) {
    let (negative, s) = match s.strip_prefix('-') {
        Some(s) => (true, s),
        None => (false, s),
    };
    let (mantissa, exponent) = match s.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i64>().unwrap_or(0)),
        None => (s, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return (false, "0".into(), 0);
    }
    let significant = trimmed.trim_end_matches('0');
    (negative, significant.to_string(), exponent - fraction.len() as i64 + (trimmed.len() - significant.len()) as i64)
}

pub fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => decimal_parts(&a.to_string()) == decimal_parts(&b.to_string()),
        (Value::Array(a), Value::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| json_equal(a, b)),
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| json_equal(v, w)))
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_constraints_and_json_identity() {
        let schema = Schema::compile(json!({
            "type":"object", "required":["value","list"], "additionalProperties":false,
            "properties":{
                "value":{"oneOf":[{"type":"null"},{"type":"integer", "enum":[1,2]}]},
                "list":{"type":"array", "items":{"type":"object", "required":["x"],
                    "properties":{"x":{"const":{ "a": [] }}}}}
            }
        }))
        .unwrap();
        assert!(schema.validate(&json!({"value":null,"list":[{"x":{"a":[]}}]})).is_ok());
        assert!(schema.validate(&json!({"value":1.0,"list":[]})).is_ok());
        for bad in [
            json!({"value":1.5,"list":[]}),
            json!({"value":null,"list":[{"x":{"a":{}}}]}),
            json!({"value":null,"list":[],"extra":0}),
            json!({"list":[]}),
        ] {
            assert!(schema.validate(&bad).is_err(), "{bad}");
        }
        let overlapping = Schema::compile(json!({"type":"object","oneOf":[{},{}]})).unwrap();
        assert!(overlapping.validate(&json!({})).is_err());
    }

    #[test]
    fn rejects_unknown_and_malformed_keywords_with_paths() {
        for (schema, path) in [
            (json!({"type":"object","properties":{"x":{"minimum":0}}}), "$/properties/x/minimum"),
            (json!({"type":"object","items":[]}), "$/items"),
            (json!({"type":"object","required":["x","x"]}), "$/required"),
            (json!({"type":"object","type_bad":"string"}), "$/type_bad"),
            (json!({"type":"object","oneOf":[]}), "$/oneOf"),
            (json!({"type":"array"}), "$"),
        ] {
            let err = Schema::compile(schema).unwrap_err();
            assert!(err.contains(path), "{err}");
        }
    }

    #[test]
    fn json_numbers_compare_as_decimals_without_losing_large_integer_precision() {
        assert!(json_equal(&json!(1), &json!(1.0)));
        assert!(!json_equal(&json!(9_007_199_254_740_993u64), &json!(9_007_199_254_740_992u64)));
        assert!(Schema::compile(json!({"type":"object","enum":[{"v":1},{"v":1.0}]})).is_err());
    }

    #[test]
    fn rejects_values_beyond_resource_limits() {
        let mut nested = json!(0);
        for _ in 0..65 {
            nested = json!([nested]);
        }
        assert!(Schema::compile(json!({"type":"object","default":nested})).is_err());
        let schema = Schema::compile(json!({"type":"object"})).unwrap();
        assert!(schema.validate(&json!({"values":vec![0; MAX_NODES]})).is_err());
        let out_schema = OutputSchema::compile(json!({"type":"object"})).unwrap();
        assert!(out_schema.validate(&json!({"values":vec![0; MAX_NODES]})).is_err());
    }

    #[test]
    fn output_schema_supports_refs_combinators_and_text_validation() {
        let schema = OutputSchema::compile(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {
                "item": {
                    "type": "object",
                    "required": ["name", "score"],
                    "additionalProperties": false,
                    "properties": {
                        "name": { "type": "string", "minLength": 2 },
                        "score": { "type": "integer", "minimum": 0, "maximum": 100 }
                    }
                }
            },
            "type": "object",
            "required": ["status", "items"],
            "additionalProperties": false,
            "properties": {
                "status": { "anyOf": [{ "const": "ok" }, { "const": "warn" }] },
                "items": { "type": "array", "minItems": 1, "items": { "$ref": "#/$defs/item" } }
            }
        }))
        .unwrap();
        let parsed = schema.validate_json_text(r#"{"status":"ok","items":[{"name":"ab","score":42}]}"#).unwrap();
        assert_eq!(parsed["items"][0]["score"], 42);
        assert!(schema.validate_json_text("not json").is_err());
        assert!(schema.validate_json_text(r#"{"status":"bad","items":[{"name":"ab","score":42}]}"#).is_err());
        assert!(schema.validate_json_text(r#"{"status":"ok","items":[{"name":"a","score":42}]}"#).is_err());
        assert!(OutputSchema::compile(json!({"$ref": "#/$defs/missing"})).is_err());
        assert!(OutputSchema::compile(json!("not-an-object")).is_err());
    }

    #[test]
    fn output_schema_supports_recursive_refs_and_rejects_external_refs() {
        let recursive = OutputSchema::compile(json!({
            "$defs": {
                "node": {
                    "type": "object",
                    "required": ["value"],
                    "additionalProperties": false,
                    "properties": {
                        "value": { "type": "integer" },
                        "next": { "$ref": "#/$defs/node" }
                    }
                }
            },
            "$ref": "#/$defs/node"
        }))
        .unwrap();
        assert!(recursive.validate(&json!({"value": 1, "next": {"value": 2}})).is_ok());
        assert!(recursive.validate(&json!({"value": 1, "next": {"value": "bad"}})).is_err());

        // Self-referential / cyclic $ref must not hang or stack-overflow at compile or validate time.
        let cyclic = OutputSchema::compile(json!({ "$ref": "#" })).unwrap_err();
        assert!(cyclic.contains("resource limit exceeded"), "{cyclic}");

        // External $refs must be rejected offline.
        assert!(OutputSchema::compile(json!({"$ref": "https://example.com/schema.json"})).is_err());
        assert!(OutputSchema::compile(json!({"$ref": "file:///etc/passwd"})).is_err());
    }

    #[test]
    fn output_schema_bounds_ref_and_combinator_expansion() {
        // Mutual same-instance $ref cycle must be rejected with a budget error.
        let mutual_cycle = OutputSchema::compile(json!({
            "$defs": {
                "a": { "$ref": "#/$defs/b" },
                "b": { "$ref": "#/$defs/a" }
            },
            "$ref": "#/$defs/a"
        }))
        .unwrap_err();
        assert!(mutual_cycle.contains("resource limit exceeded"), "{mutual_cycle}");

        // Exponential $ref + anyOf/oneOf/allOf DAG (2^16 > MAX_NODES) must hit the budget limit cleanly.
        let mut defs = serde_json::Map::new();
        for i in 0..16 {
            let next = if i + 1 == 16 {
                json!({ "type": "integer" })
            } else {
                json!({ "$ref": format!("#/$defs/s{}", i + 1) })
            };
            defs.insert(format!("s{i}"), json!({ "anyOf": [next.clone(), next] }));
        }
        let exp_dag = OutputSchema::compile(json!({
            "$defs": defs,
            "$ref": "#/$defs/s0"
        }))
        .unwrap_err();
        assert!(exp_dag.contains("resource limit exceeded"), "{exp_dag}");

        // Recursive $ref with combinator branching > 1 on the same instance must hit the budget limit cleanly.
        let branching_rec = OutputSchema::compile(json!({
            "$defs": {
                "node": {
                    "anyOf": [
                        { "properties": { "next": { "$ref": "#/$defs/node" } } },
                        { "properties": { "next": { "$ref": "#/$defs/node" } } }
                    ]
                }
            },
            "$ref": "#/$defs/node"
        }))
        .unwrap_err();
        assert!(branching_rec.contains("resource limit exceeded"), "{branching_rec}");

        // Valid recursive $ref with non-branching combinator and binary tree must still succeed.
        let list = OutputSchema::compile(json!({
            "$defs": {
                "node": {
                    "anyOf": [
                        { "type": "null" },
                        {
                            "type": "object",
                            "required": ["val"],
                            "properties": {
                                "val": { "type": "integer" },
                                "next": { "$ref": "#/$defs/node" }
                            }
                        }
                    ]
                }
            },
            "$ref": "#/$defs/node"
        }))
        .unwrap();
        assert!(list.validate(&json!({"val": 1, "next": {"val": 2, "next": null}})).is_ok());

        let tree = OutputSchema::compile(json!({
            "$defs": {
                "tree": {
                    "type": "object",
                    "properties": {
                        "left": { "$ref": "#/$defs/tree" },
                        "right": { "$ref": "#/$defs/tree" }
                    }
                }
            },
            "$ref": "#/$defs/tree"
        }))
        .unwrap();
        assert!(tree.validate(&json!({"left": {}, "right": {"left": {}}})).is_ok());
    }

    #[test]
    fn output_schema_supports_ecmascript_patterns_and_bounds_backtracking() {
        // Lookahead is ECMAScript-only (unsupported by standard Rust `regex`).
        let ecmascript = OutputSchema::compile(json!({
            "type": "string",
            "pattern": "^(?=.*[0-9])(?=.*[a-z])[a-z0-9]+$"
        }))
        .unwrap();
        assert!(ecmascript.validate(&json!("abc123")).is_ok());
        assert!(ecmascript.validate(&json!("abcdef")).is_err());
        assert!(ecmascript.validate(&json!("123456")).is_err());

        // Catastrophic backtracking must be bounded by backtrack_limit instead of hanging.
        let redos = OutputSchema::compile(json!({
            "type": "string",
            "pattern": "^(a+)+$"
        }))
        .unwrap();
        let evil = format!("{}!", "a".repeat(30));
        assert!(redos.validate(&json!(evil)).is_err());
    }

    #[test]
    fn validation_bounds_quadratic_schema_times_instance_steps() {
        // 100-branch oneOf schema (~200 schema nodes, well under MAX_NODES=10_000)
        // validated against a 1,000-item array (~1,001 instance nodes, depth 2).
        // Both pass individual node/depth caps, yet 100 * 1,000 > MAX_VALIDATION_STEPS.
        let branches: Vec<Value> = (0..100).map(|i| json!({ "const": i })).collect();
        let output_schema = OutputSchema::compile(json!({
            "$defs": {
                "item": {
                    "oneOf": branches
                }
            },
            "type": "array",
            "items": { "$ref": "#/$defs/item" }
        }))
        .unwrap();

        let small_valid = Value::Array((0..10).map(|i| json!(i)).collect());
        assert!(output_schema.validate(&small_valid).is_ok());

        let large_instance = Value::Array((0..1_000).map(|i| json!(i % 100)).collect());
        let err = output_schema.validate(&large_instance).unwrap_err();
        assert!(err.contains("resource limit exceeded"), "{err}");

        // `not` must not invert a budget-exhausted failure into a pass.
        let negated = OutputSchema::compile(json!({
            "not": {
                "type": "array",
                "items": { "oneOf": (0..100).map(|i| json!({ "type": "integer", "const": i })).collect::<Vec<_>>() }
            }
        }))
        .unwrap();
        let neg_err = negated.validate(&large_instance).unwrap_err();
        assert!(neg_err.contains("resource limit exceeded"), "{neg_err}");

        // Tool `Schema` must also enforce the step budget.
        let tool_schema = Schema::compile(json!({
            "type": "object",
            "properties": {
                "list": {
                    "type": "array",
                    "items": {
                        "oneOf": (0..100).map(|i| json!({ "const": i })).collect::<Vec<_>>()
                    }
                }
            }
        }))
        .unwrap();
        assert!(tool_schema.validate(&json!({ "list": [0, 1, 2] })).is_ok());
        let tool_err = tool_schema.validate(&json!({ "list": large_instance })).unwrap_err();
        assert!(tool_err.contains("resource limit exceeded"), "{tool_err}");
    }

    #[test]
    fn validation_truncates_adversarial_any_of_without_collecting_all_branch_errors() {
        // 20 outer anyOf branches, each wrapping items -> 100-branch anyOf (~2,000 expanded nodes).
        // Validating a 1,000-item array has 2,000,000 potential branch/item evaluations.
        let inner_branches: Vec<Value> = (0..100).map(|i| json!({ "const": i })).collect();
        let outer_branches: Vec<Value> =
            (0..20).map(|_| json!({ "type": "array", "items": { "$ref": "#/$defs/item" } })).collect();
        let schema = OutputSchema::compile(json!({
            "$defs": {
                "item": { "anyOf": inner_branches }
            },
            "anyOf": outer_branches
        }))
        .unwrap();

        // Case 1: Budget exhausted mid-validation (items 0..500 match last inner branch, 501 fails):
        // must abort without invoking `collect_errors` across all 20 outer branches x 1,000 items.
        let mut late_fail: Vec<Value> = (0..1_000).map(|_| json!(99)).collect();
        late_fail[501] = json!("bad");
        STEP_KEYWORD_CALLS.with(|c| c.set(0));
        let err = schema.validate(&Value::Array(late_fail)).unwrap_err();
        let calls = STEP_KEYWORD_CALLS.with(|c| c.get());
        assert!(err.contains("resource limit exceeded"), "{err}");
        assert!(calls < MAX_VALIDATION_STEPS, "expected early truncation, got {calls} keyword calls");

        // Case 2: Fails at item 0 (is_valid returns false under budget), yet schema * instance >
        // MAX_VALIDATION_STEPS so error collection must not traverse all 1,000 items x 20 branches.
        let mut early_fail: Vec<Value> = (0..1_000).map(|_| json!(99)).collect();
        early_fail[0] = json!("bad");
        STEP_KEYWORD_CALLS.with(|c| c.set(0));
        let err = schema.validate(&Value::Array(early_fail)).unwrap_err();
        let calls = STEP_KEYWORD_CALLS.with(|c| c.get());
        assert!(err.contains("does not match schema"), "{err}");
        assert!(calls < 5_000, "expected collect_errors to be skipped, got {calls} keyword calls");
    }

    #[test]
    fn numeric_bounds_compare_large_integers_and_fractional_boundaries_exactly() {
        let min_schema = OutputSchema::compile(json!({
            "type": "number",
            "minimum": 9_007_199_254_740_993_u64
        }))
        .unwrap();
        assert!(min_schema.validate(&json!(9_007_199_254_740_993_u64)).is_ok());
        assert!(min_schema.validate(&json!(9_007_199_254_740_992_u64)).is_err());
        assert!(min_schema.validate_json_text("9007199254740992.5").is_err());

        let max_schema = OutputSchema::compile(json!({
            "type": "number",
            "maximum": 9_007_199_254_740_992_u64
        }))
        .unwrap();
        assert!(max_schema.validate(&json!(9_007_199_254_740_992_u64)).is_ok());
        assert!(max_schema.validate(&json!(9_007_199_254_740_993_u64)).is_err());

        let ex_bounds = OutputSchema::compile(json!({
            "type": "integer",
            "exclusiveMinimum": 9_007_199_254_740_992_u64,
            "exclusiveMaximum": 9_007_199_254_740_994_u64
        }))
        .unwrap();
        assert!(ex_bounds.validate(&json!(9_007_199_254_740_993_u64)).is_ok());
        assert!(ex_bounds.validate(&json!(9_007_199_254_740_992_u64)).is_err());
        assert!(ex_bounds.validate(&json!(9_007_199_254_740_994_u64)).is_err());

        // Draft-04 boolean exclusiveMinimum/exclusiveMaximum.
        let draft4 = OutputSchema::compile(json!({
            "$schema": "http://json-schema.org/draft-04/schema#",
            "type": "integer",
            "minimum": 9_007_199_254_740_992_u64,
            "exclusiveMinimum": true
        }))
        .unwrap();
        assert!(draft4.validate(&json!(9_007_199_254_740_992_u64)).is_err());
        assert!(draft4.validate(&json!(9_007_199_254_740_993_u64)).is_ok());

        // u64::MAX and i64::MIN boundaries (including f64-rounded boundaries).
        let u64_max_schema = OutputSchema::compile(json!({
            "type": "integer",
            "minimum": u64::MAX,
            "maximum": u64::MAX
        }))
        .unwrap();
        assert!(u64_max_schema.validate(&json!(u64::MAX)).is_ok());
        assert!(u64_max_schema.validate(&json!(u64::MAX - 1)).is_err());
        assert!(u64_max_schema.validate(&json!(u64::MAX as f64)).is_err());

        let i64_min_schema = OutputSchema::compile(json!({
            "type": "integer",
            "minimum": i64::MIN,
            "maximum": i64::MIN + 1
        }))
        .unwrap();
        assert!(i64_min_schema.validate(&json!(i64::MIN)).is_ok());
        assert!(i64_min_schema.validate(&json!(i64::MIN + 1)).is_ok());
        assert!(i64_min_schema.validate(&json!(i64::MIN + 2)).is_err());

        // Fractional boundaries (both positive and negative).
        let frac_schema = OutputSchema::compile(json!({
            "type": "number",
            "minimum": -1.5,
            "maximum": 4_503_599_627_370_495.5_f64
        }))
        .unwrap();
        assert!(frac_schema.validate(&json!(-1)).is_ok());
        assert!(frac_schema.validate(&json!(-2)).is_err());
        assert!(frac_schema.validate(&json!(4_503_599_627_370_495_u64)).is_ok());
        assert!(frac_schema.validate(&json!(4_503_599_627_370_496_u64)).is_err());

        // multipleOf with large integers and decimals.
        let mult_two = OutputSchema::compile(json!({
            "type": "integer",
            "multipleOf": 2
        }))
        .unwrap();
        assert!(mult_two.validate(&json!(9_007_199_254_740_992_u64)).is_ok());
        assert!(mult_two.validate(&json!(9_007_199_254_740_993_u64)).is_err());

        let mult_dec = OutputSchema::compile(json!({
            "type": "number",
            "multipleOf": 0.1
        }))
        .unwrap();
        assert!(mult_dec.validate(&json!(0.3)).is_ok());
        assert!(mult_dec.validate(&json!(0.35)).is_err());
        assert!(mult_dec.validate(&json!(0.30000000001)).is_err());

        let mult_one = OutputSchema::compile(json!({
            "type": "number",
            "multipleOf": 1
        }))
        .unwrap();
        assert!(mult_one.validate(&json!(1e-10)).is_err());
        assert!(mult_one.validate(&json!(1.0000000001)).is_err());

        let mult_cent = OutputSchema::compile(json!({
            "type": "number",
            "multipleOf": 0.01
        }))
        .unwrap();
        assert!(mult_cent.validate(&json!(0.03)).is_ok());
        assert!(mult_cent.validate(&json!(0.03000000001)).is_err());
    }
}

#[cfg(test)]
mod value_tests {
    #[test]
    fn scalar_output_schema_does_not_weaken_argument_schemas() {
        let schema = super::Schema::compile_value(serde_json::json!({"type":"boolean"})).unwrap();
        assert!(schema.validate(&serde_json::json!(false)).is_ok());
        assert!(schema.validate(&serde_json::json!("false")).is_err());
        assert!(super::Schema::compile(serde_json::json!({"type":"boolean"})).is_err());
    }
}
