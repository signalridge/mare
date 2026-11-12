//! Offline, bounded validator for the tool JSON Schema subset (SPEC §3.2).
use serde_json::Value;
use std::collections::HashSet;

const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 10_000;
const MAX_ENUM_VALUES: usize = 128;

/// An owned schema snapshot. Compilation rejects unsupported or malformed keywords.
#[derive(Clone, Debug)]
pub struct Schema(Value);

impl Schema {
    pub fn compile(value: Value) -> Result<Self, String> {
        check_value(&value, "$", 0, &mut MAX_NODES.clone())?;
        let mut budget = MAX_NODES;
        check_schema(&value, "$", 0, &mut budget)?;
        if value.get("type") != Some(&Value::String("object".into())) {
            return Err("$: root schema must have type object".into());
        }
        Ok(Self(value))
    }

    pub fn validate(&self, value: &Value) -> Result<(), String> {
        if !value.is_object() {
            return Err("$: arguments must be an object".into());
        }
        check_value(value, "$", 0, &mut MAX_NODES.clone())?;
        let mut budget = MAX_NODES;
        validate(&self.0, value, "$", 0, &mut budget)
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
            "properties" => {
                let props = val.as_object().ok_or_else(|| format!("{p}: expected an object"))?;
                for (name, schema) in props {
                    check_schema(
                        schema,
                        &format!("{p}/{}", name.replace('~', "~0").replace('/', "~1")),
                        depth + 1,
                        budget,
                    )?;
                }
            }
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
            "oneOf" => {
                let a = val
                    .as_array()
                    .filter(|a| !a.is_empty())
                    .ok_or_else(|| format!("{p}: expected a nonempty array"))?;
                for (i, s) in a.iter().enumerate() {
                    check_schema(s, &format!("{p}/{i}"), depth + 1, budget)?;
                }
            }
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

fn validate(s: &Value, v: &Value, path: &str, depth: usize, budget: &mut usize) -> Result<(), String> {
    consume(path, depth, budget)?;
    let obj = s.as_object().expect("compiled schema");
    if let Some(t) = obj.get("type") {
        let matches = |name: &str| match name {
            "object" => v.is_object(),
            "array" => v.is_array(),
            "string" => v.is_string(),
            "number" => v.is_number(),
            "integer" => v.as_i64().is_some() || v.as_u64().is_some() || v.as_f64().is_some_and(|n| n.fract() == 0.0),
            "boolean" => v.is_boolean(),
            "null" => v.is_null(),
            _ => false,
        };
        let ok = match t {
            Value::String(t) => matches(t),
            Value::Array(a) => a.iter().any(|t| matches(t.as_str().unwrap())),
            _ => false,
        };
        if !ok {
            return Err(format!("{path}: expected type {t}"));
        }
    }
    if let Some(c) = obj.get("const")
        && !json_equal(c, v)
    {
        return Err(format!("{path}: value does not match const"));
    }
    if let Some(Value::Array(a)) = obj.get("enum")
        && !a.iter().any(|x| json_equal(x, v))
    {
        return Err(format!("{path}: value is not in enum"));
    }
    if let Some(Value::Array(branches)) = obj.get("oneOf") {
        let mut matches = 0;
        for branch in branches {
            match validate(branch, v, path, depth + 1, budget) {
                Ok(()) => matches += 1,
                Err(e) if e.contains("resource limit exceeded") => return Err(e),
                Err(_) => {}
            }
        }
        if matches != 1 {
            return Err(format!("{path}: oneOf matched {matches} branches"));
        }
    }
    if let Value::Object(values) = v {
        if let Some(Value::Array(required)) = obj.get("required") {
            for key in required {
                let key = key.as_str().unwrap();
                if !values.contains_key(key) {
                    return Err(format!("{path}: missing required parameter `{key}`"));
                }
            }
        }
        let props = obj.get("properties").and_then(Value::as_object);
        for (key, value) in values {
            let p = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
            if let Some(schema) = props.and_then(|p| p.get(key)) {
                validate(schema, value, &p, depth + 1, budget)?;
            } else if let Some(additional) = obj.get("additionalProperties") {
                match additional {
                    Value::Bool(false) => return Err(format!("{p}: additional property is not allowed")),
                    Value::Bool(true) => {}
                    schema => validate(schema, value, &p, depth + 1, budget)?,
                }
            }
        }
    }
    if let (Value::Array(values), Some(items)) = (v, obj.get("items")) {
        for (i, value) in values.iter().enumerate() {
            validate(items, value, &format!("{path}/{i}"), depth + 1, budget)?;
        }
    }
    Ok(())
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
    }
}
