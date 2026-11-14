//! Offline, bounded validator for the tool JSON Schema subset (SPEC §3.2) and structured outputs.
use serde_json::Value;
use std::collections::HashSet;

const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 10_000;
const MAX_ENUM_VALUES: usize = 128;

#[derive(Copy, Clone, Eq, PartialEq)]
enum SchemaMode {
    Tool,
    Output,
}

/// An owned tool schema snapshot. Compilation rejects unsupported or malformed keywords.
#[derive(Clone, Debug)]
pub struct Schema(Value, bool);

impl Schema {
    pub fn compile(value: Value) -> Result<Self, String> {
        let mut schema = Self::compile_value(value)?;
        if schema.0.get("type") != Some(&Value::String("object".into())) {
            return Err("$: root schema must have type object".into());
        }
        schema.1 = true;
        Ok(schema)
    }

    /// A canonical result may be any lossless JSON value; argument schemas remain objects.
    pub fn compile_value(value: Value) -> Result<Self, String> {
        check_value(&value, "$", 0, &mut MAX_NODES.clone())?;
        let mut budget = MAX_NODES;
        check_schema(&value, "$", 0, &mut budget, SchemaMode::Tool, &value)?;
        Ok(Self(value, false))
    }

    pub fn validate(&self, value: &Value) -> Result<(), String> {
        if self.1 && !value.is_object() {
            return Err("$: arguments must be an object".into());
        }
        check_value(value, "$", 0, &mut MAX_NODES.clone())?;
        let mut budget = MAX_NODES;
        validate(&self.0, value, "$", 0, &mut budget, &self.0)
    }
}

/// An owned structured-output JSON Schema snapshot.
#[derive(Clone, Debug)]
pub struct OutputSchema(Value);

impl OutputSchema {
    pub fn compile(value: Value) -> Result<Self, String> {
        check_value(&value, "$", 0, &mut MAX_NODES.clone())?;
        let mut budget = MAX_NODES;
        check_schema(&value, "$", 0, &mut budget, SchemaMode::Output, &value)?;
        Ok(Self(value))
    }

    pub fn value(&self) -> &Value {
        &self.0
    }

    pub fn validate(&self, value: &Value) -> Result<(), String> {
        check_value(value, "$", 0, &mut MAX_NODES.clone())?;
        let mut budget = MAX_NODES;
        validate(&self.0, value, "$", 0, &mut budget, &self.0)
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

fn resolve_local_ref<'a>(root: &'a Value, reference: &str) -> Result<&'a Value, String> {
    let pointer = reference
        .strip_prefix('#')
        .ok_or_else(|| format!("unsupported $ref {reference:?}: only local `#/...` pointers are supported"))?;
    if pointer.is_empty() {
        return Ok(root);
    }
    let Some(rest) = pointer.strip_prefix('/') else {
        return Err(format!("invalid JSON pointer $ref {reference:?}"));
    };
    let mut cur = root;
    for raw in rest.split('/') {
        let key = raw.replace("~1", "/").replace("~0", "~");
        cur = match cur {
            Value::Object(map) => map.get(&key),
            Value::Array(arr) => key.parse::<usize>().ok().and_then(|i| arr.get(i)),
            _ => None,
        }
        .ok_or_else(|| format!("unresolved $ref {reference:?}"))?;
    }
    if !cur.is_object() {
        return Err(format!("$ref {reference:?} does not point to a schema object"));
    }
    Ok(cur)
}

fn check_schema_list(
    val: &Value,
    path: &str,
    depth: usize,
    budget: &mut usize,
    mode: SchemaMode,
    root: &Value,
) -> Result<(), String> {
    let a = val.as_array().filter(|a| !a.is_empty()).ok_or_else(|| format!("{path}: expected a nonempty array"))?;
    for (i, s) in a.iter().enumerate() {
        check_schema(s, &format!("{path}/{i}"), depth + 1, budget, mode, root)?;
    }
    Ok(())
}

fn check_schema_map(
    val: &Value,
    path: &str,
    depth: usize,
    budget: &mut usize,
    mode: SchemaMode,
    root: &Value,
) -> Result<(), String> {
    let map = val.as_object().ok_or_else(|| format!("{path}: expected an object"))?;
    for (name, schema) in map {
        check_schema(
            schema,
            &format!("{path}/{}", name.replace('~', "~0").replace('/', "~1")),
            depth + 1,
            budget,
            mode,
            root,
        )?;
    }
    Ok(())
}

fn check_schema(
    v: &Value,
    path: &str,
    depth: usize,
    budget: &mut usize,
    mode: SchemaMode,
    root: &Value,
) -> Result<(), String> {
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
            "properties" => check_schema_map(val, &p, depth, budget, mode, root)?,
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
            "additionalProperties" | "items" => check_schema(val, &p, depth + 1, budget, mode, root)?,
            "oneOf" => check_schema_list(val, &p, depth, budget, mode, root)?,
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
            _ if mode == SchemaMode::Output => match key.as_str() {
                "$schema" | "$id" | "format" => {
                    if !val.is_string() {
                        return Err(format!("{p}: expected a string"));
                    }
                }
                "readOnly" | "writeOnly" | "deprecated" | "nullable" | "uniqueItems" => {
                    if !val.is_boolean() {
                        return Err(format!("{p}: expected a boolean"));
                    }
                }
                "anyOf" | "allOf" => check_schema_list(val, &p, depth, budget, mode, root)?,
                "not" => check_schema(val, &p, depth + 1, budget, mode, root)?,
                "$defs" | "definitions" => check_schema_map(val, &p, depth, budget, mode, root)?,
                "$ref" => {
                    let s = val.as_str().ok_or_else(|| format!("{p}: expected a string"))?;
                    resolve_local_ref(root, s).map_err(|e| format!("{p}: {e}"))?;
                }
                "pattern" => {
                    let s = val.as_str().ok_or_else(|| format!("{p}: expected a string"))?;
                    regex::Regex::new(s).map_err(|e| format!("{p}: invalid regex pattern: {e}"))?;
                }
                "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties" | "maxProperties" => {
                    if val.as_u64().is_none() {
                        return Err(format!("{p}: expected a non-negative integer"));
                    }
                }
                "minimum" | "maximum" => {
                    if !val.is_number() {
                        return Err(format!("{p}: expected a number"));
                    }
                }
                "exclusiveMinimum" | "exclusiveMaximum" => {
                    if !val.is_number() && !val.is_boolean() {
                        return Err(format!("{p}: expected a number or boolean"));
                    }
                }
                "multipleOf" => {
                    if !val.as_f64().is_some_and(|n| n.is_finite() && n > 0.0) {
                        return Err(format!("{p}: expected a positive number"));
                    }
                }
                k if k.starts_with("x-") => {}
                _ => return Err(format!("{p}: unsupported schema keyword")),
            },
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

fn as_i128(n: &serde_json::Number) -> Option<i128> {
    n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from))
}

fn cmp_i128_f64(a: i128, b: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    // 2^127 is exact in f64; i128::MIN == -2^127 and i128::MAX == 2^127 - 1.
    const TWO_POW_127: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    if b >= TWO_POW_127 {
        return Ordering::Less;
    }
    if b < -TWO_POW_127 {
        return Ordering::Greater;
    }
    if b.fract() == 0.0 {
        return a.cmp(&(b as i128));
    }
    let trunc = b.trunc() as i128;
    match a.cmp(&trunc) {
        Ordering::Less => Ordering::Less,
        Ordering::Greater => Ordering::Greater,
        Ordering::Equal => {
            if b > 0.0 {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
    }
}

fn cmp_numbers(a: &serde_json::Number, b: &serde_json::Number) -> std::cmp::Ordering {
    match (as_i128(a), as_i128(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(x), None) => cmp_i128_f64(x, b.as_f64().expect("finite json number")),
        (None, Some(y)) => cmp_i128_f64(y, a.as_f64().expect("finite json number")).reverse(),
        (None, None) => {
            let x = a.as_f64().expect("finite json number");
            let y = b.as_f64().expect("finite json number");
            x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal)
        }
    }
}

fn mul_mod_u128(mut a: u128, mut b: u128, m: u128) -> u128 {
    a %= m;
    b %= m;
    if let Some(prod) = a.checked_mul(b) {
        return prod % m;
    }
    let mut res = 0_u128;
    while b > 0 {
        if b & 1 == 1 {
            res = match res.checked_add(a) {
                Some(sum) => sum % m,
                None => res.wrapping_sub(m - a),
            };
        }
        a = match a.checked_add(a) {
            Some(dbl) => dbl % m,
            None => a.wrapping_sub(m - a),
        };
        b >>= 1;
    }
    res
}

fn mod_pow_u128(mut base: u128, mut exp: u128, m: u128) -> u128 {
    if m == 1 {
        return 0;
    }
    let mut res = 1_u128 % m;
    base %= m;
    while exp > 0 {
        if exp & 1 == 1 {
            res = mul_mod_u128(res, base, m);
        }
        base = mul_mod_u128(base, base, m);
        exp >>= 1;
    }
    res
}

fn is_multiple_of(num: &serde_json::Number, step: &serde_json::Number) -> bool {
    let (_, n_digits, n_exp) = decimal_parts(&num.to_string());
    let (s_neg, s_digits, s_exp) = decimal_parts(&step.to_string());
    let Ok(s) = s_digits.parse::<u128>() else {
        return false;
    };
    if s_neg || s == 0 {
        return false;
    }
    if n_digits == "0" {
        return true;
    }
    let Ok(n) = n_digits.parse::<u128>() else {
        return false;
    };
    // |num| / step == (n / s) * 10^(n_exp - s_exp). Since decimal_parts strips trailing zeros,
    // 10 never divides n, so a negative exponent difference can never yield an integer quotient.
    let Ok(diff) = u128::try_from(i128::from(n_exp) - i128::from(s_exp)) else {
        return false;
    };
    let pow10_mod_s = mod_pow_u128(10, diff, s);
    mul_mod_u128(n, pow10_mod_s, s) == 0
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

fn validate(s: &Value, v: &Value, path: &str, depth: usize, budget: &mut usize, root: &Value) -> Result<(), String> {
    consume(path, depth, budget)?;
    let obj = s.as_object().expect("compiled schema");
    if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
        let target = resolve_local_ref(root, reference).map_err(|e| format!("{path}: {e}"))?;
        validate(target, v, path, depth + 1, budget, root)?;
    }
    let nullable_null = v.is_null() && obj.get("nullable") == Some(&Value::Bool(true));
    if !nullable_null && let Some(t) = obj.get("type") {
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
            match validate(branch, v, path, depth + 1, budget, root) {
                Ok(()) => matches += 1,
                Err(e) if e.contains("resource limit exceeded") => return Err(e),
                Err(_) => {}
            }
        }
        if matches != 1 {
            return Err(format!("{path}: oneOf matched {matches} branches"));
        }
    }
    if let Some(Value::Array(branches)) = obj.get("anyOf") {
        let mut matched = false;
        for branch in branches {
            match validate(branch, v, path, depth + 1, budget, root) {
                Ok(()) => {
                    matched = true;
                    break;
                }
                Err(e) if e.contains("resource limit exceeded") => return Err(e),
                Err(_) => {}
            }
        }
        if !matched {
            return Err(format!("{path}: value did not match anyOf"));
        }
    }
    if let Some(Value::Array(branches)) = obj.get("allOf") {
        for branch in branches {
            validate(branch, v, path, depth + 1, budget, root)?;
        }
    }
    if let Some(forbidden) = obj.get("not") {
        match validate(forbidden, v, path, depth + 1, budget, root) {
            Ok(()) => return Err(format!("{path}: value must not match `not` schema")),
            Err(e) if e.contains("resource limit exceeded") => return Err(e),
            Err(_) => {}
        }
    }
    if let Value::String(text) = v {
        let chars = text.chars().count() as u64;
        if let Some(min) = obj.get("minLength").and_then(Value::as_u64)
            && chars < min
        {
            return Err(format!("{path}: string length {chars} is less than minLength {min}"));
        }
        if let Some(max) = obj.get("maxLength").and_then(Value::as_u64)
            && chars > max
        {
            return Err(format!("{path}: string length {chars} exceeds maxLength {max}"));
        }
        if let Some(pat) = obj.get("pattern").and_then(Value::as_str)
            && !regex::Regex::new(pat).expect("compiled pattern").is_match(text)
        {
            return Err(format!("{path}: string does not match pattern {pat:?}"));
        }
    }
    if let Value::Number(num) = v {
        if let Some(min) = obj.get("minimum").and_then(Value::as_number)
            && cmp_numbers(num, min).is_lt()
        {
            return Err(format!("{path}: {num} is less than minimum {min}"));
        }
        if let Some(max) = obj.get("maximum").and_then(Value::as_number)
            && cmp_numbers(num, max).is_gt()
        {
            return Err(format!("{path}: {num} exceeds maximum {max}"));
        }
        if let Some(ex_min) = obj.get("exclusiveMinimum") {
            let violated = match ex_min {
                Value::Number(m) => cmp_numbers(num, m).is_le(),
                Value::Bool(true) => {
                    obj.get("minimum").and_then(Value::as_number).is_some_and(|m| cmp_numbers(num, m).is_le())
                }
                _ => false,
            };
            if violated {
                return Err(format!("{path}: {num} violates exclusiveMinimum"));
            }
        }
        if let Some(ex_max) = obj.get("exclusiveMaximum") {
            let violated = match ex_max {
                Value::Number(m) => cmp_numbers(num, m).is_ge(),
                Value::Bool(true) => {
                    obj.get("maximum").and_then(Value::as_number).is_some_and(|m| cmp_numbers(num, m).is_ge())
                }
                _ => false,
            };
            if violated {
                return Err(format!("{path}: {num} violates exclusiveMaximum"));
            }
        }
        if let Some(step) = obj.get("multipleOf").and_then(Value::as_number)
            && !is_multiple_of(num, step)
        {
            return Err(format!("{path}: {num} is not a multipleOf {step}"));
        }
    }
    if let Value::Object(values) = v {
        if let Some(min) = obj.get("minProperties").and_then(Value::as_u64)
            && (values.len() as u64) < min
        {
            return Err(format!("{path}: object has fewer than {min} properties"));
        }
        if let Some(max) = obj.get("maxProperties").and_then(Value::as_u64)
            && (values.len() as u64) > max
        {
            return Err(format!("{path}: object has more than {max} properties"));
        }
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
                validate(schema, value, &p, depth + 1, budget, root)?;
            } else if let Some(additional) = obj.get("additionalProperties") {
                match additional {
                    Value::Bool(false) => return Err(format!("{p}: additional property is not allowed")),
                    Value::Bool(true) => {}
                    schema => validate(schema, value, &p, depth + 1, budget, root)?,
                }
            }
        }
    }
    if let Value::Array(values) = v {
        if let Some(min) = obj.get("minItems").and_then(Value::as_u64)
            && (values.len() as u64) < min
        {
            return Err(format!("{path}: array length {} is less than minItems {min}", values.len()));
        }
        if let Some(max) = obj.get("maxItems").and_then(Value::as_u64)
            && (values.len() as u64) > max
        {
            return Err(format!("{path}: array length {} exceeds maxItems {max}", values.len()));
        }
        if obj.get("uniqueItems") == Some(&Value::Bool(true)) {
            for (i, item) in values.iter().enumerate() {
                if values[..i].iter().any(|prev| json_equal(prev, item)) {
                    return Err(format!("{path}/{i}: duplicate array item"));
                }
            }
        }
        if let Some(items) = obj.get("items") {
            for (i, value) in values.iter().enumerate() {
                validate(items, value, &format!("{path}/{i}"), depth + 1, budget, root)?;
            }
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
