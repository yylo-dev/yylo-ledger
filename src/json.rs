//! Pure-Rust JSON parser and deterministic serializer (zero external crates).

use std::collections::BTreeMap;

use crate::types::{validate_record_id, RecordKind, RecordRevision, RecordStatus, Relation};

const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

/// Escape `s` as a quoted JSON string literal (`"..."`).
pub fn escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    write_escaped_str(s, &mut out);
    out
}

fn write_escaped_str(s: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let b = c as u8;
                out.push_str("\\u00");
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

impl JsonValue {
    /// Serialize deterministically to compact single-line JSON.
    pub fn to_json_string(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    fn write_json(&self, out: &mut String) {
        match self {
            JsonValue::Null => out.push_str("null"),
            JsonValue::Bool(true) => out.push_str("true"),
            JsonValue::Bool(false) => out.push_str("false"),
            JsonValue::Int(n) => {
                use std::fmt::Write;
                let _ = write!(out, "{n}");
            }
            JsonValue::Str(s) => write_escaped_str(s, out),
            JsonValue::Array(items) => {
                out.push('[');
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            JsonValue::Object(map) => {
                out.push('{');
                for (idx, (k, v)) in map.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    write_escaped_str(k, out);
                    out.push(':');
                    v.write_json(out);
                }
                out.push('}');
            }
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            JsonValue::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            JsonValue::Int(n) if *n >= 0 => Some(*n as u64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsonValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            JsonValue::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            JsonValue::Object(m) => Some(m),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            JsonValue::Object(m) => m.get(key),
            _ => None,
        }
    }
}

/// Parse a JSON document into a `JsonValue`.
pub fn parse(input: &str) -> Result<JsonValue, String> {
    let mut parser = Parser::new(input);
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!(
            "unexpected trailing character at byte {}",
            parser.pos
        ));
    }
    Ok(value)
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.skip_ws();
        let b = self
            .peek()
            .ok_or_else(|| "unexpected end of JSON input".to_string())?;
        match b {
            b'n' => self.parse_null(),
            b't' => self.parse_true(),
            b'f' => self.parse_false(),
            b'"' => self.parse_string().map(JsonValue::Str),
            b'[' => self.parse_array(depth + 1),
            b'{' => self.parse_object(depth + 1),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(format!(
                "unexpected byte 0x{other:02x} at position {}",
                self.pos
            )),
        }
    }

    fn parse_null(&mut self) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(b"null") {
            self.pos += 4;
            Ok(JsonValue::Null)
        } else {
            Err(format!("invalid token at byte {}", self.pos))
        }
    }

    fn parse_true(&mut self) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(b"true") {
            self.pos += 4;
            Ok(JsonValue::Bool(true))
        } else {
            Err(format!("invalid token at byte {}", self.pos))
        }
    }

    fn parse_false(&mut self) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(b"false") {
            self.pos += 5;
            Ok(JsonValue::Bool(false))
        } else {
            Err(format!("invalid token at byte {}", self.pos))
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > MAX_DEPTH {
            return Err(format!("JSON nesting depth exceeds maximum of {MAX_DEPTH}"));
        }
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let val = self.parse_value(depth)?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                Some(other) => {
                    return Err(format!(
                        "expected ',' or ']' in array at byte {}, found 0x{other:02x}",
                        self.pos
                    ));
                }
                None => return Err("unterminated JSON array".to_string()),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > MAX_DEPTH {
            return Err(format!("JSON nesting depth exceeds maximum of {MAX_DEPTH}"));
        }
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!(
                    "expected string key in object at byte {}",
                    self.pos
                ));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' after object key at byte {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                Some(other) => {
                    return Err(format!(
                        "expected ',' or '}}' in object at byte {}, found 0x{other:02x}",
                        self.pos
                    ));
                }
                None => return Err("unterminated JSON object".to_string()),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("expected '\"' at byte {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        let mut chunk_start = self.pos;

        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    out.push_str(&self.src[chunk_start..self.pos]);
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    out.push_str(&self.src[chunk_start..self.pos]);
                    self.pos += 1;
                    let esc = self
                        .peek()
                        .ok_or_else(|| "unterminated escape sequence in string".to_string())?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let u1 = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&u1) {
                                // High surrogate: must be followed by \uXXXX low surrogate.
                                if !self.bytes[self.pos..].starts_with(b"\\u") {
                                    return Err(format!(
                                        "unpaired UTF-16 high surrogate \\u{u1:04x} at byte {}",
                                        self.pos
                                    ));
                                }
                                self.pos += 2;
                                let u2 = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&u2) {
                                    return Err(format!(
                                        "invalid UTF-16 low surrogate \\u{u2:04x} at byte {}",
                                        self.pos
                                    ));
                                }
                                let cp = 0x10000
                                    + ((((u1 as u32) - 0xD800) << 10) | ((u2 as u32) - 0xDC00));
                                let ch = char::from_u32(cp)
                                    .ok_or_else(|| "invalid Unicode scalar value".to_string())?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&u1) {
                                return Err(format!(
                                    "unpaired UTF-16 low surrogate \\u{u1:04x} at byte {}",
                                    self.pos
                                ));
                            } else {
                                let ch = char::from_u32(u1 as u32)
                                    .ok_or_else(|| "invalid Unicode scalar value".to_string())?;
                                out.push(ch);
                            }
                        }
                        other => {
                            return Err(format!(
                                "invalid escape sequence '\\{}' at byte {}",
                                other as char, self.pos
                            ));
                        }
                    }
                    chunk_start = self.pos;
                }
                0x00..=0x1f => {
                    return Err(format!(
                        "unescaped control character 0x{b:02x} in string at byte {}",
                        self.pos
                    ));
                }
                _ => {
                    self.pos += 1;
                }
            }
        }
        Err("unterminated JSON string".to_string())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("incomplete \\uXXXX unicode escape".to_string());
        }
        let mut val: u16 = 0;
        for _ in 0..4 {
            let b = self.bytes[self.pos];
            let digit = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => {
                    return Err(format!(
                        "invalid hex digit in \\uXXXX escape at byte {}",
                        self.pos
                    ));
                }
            };
            val = (val << 4) | digit;
            self.pos += 1;
        }
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(format!("leading zeros not allowed in JSON number at byte {start}"));
                }
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(format!("invalid JSON number at byte {start}"));
            }
        }

        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!(
                    "expected digit after decimal point at byte {}",
                    self.pos
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }

        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!(
                    "expected digit in exponent at byte {}",
                    self.pos
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }

        let slice = &self.src[start..self.pos];
        if !is_float {
            let n = slice
                .parse::<i64>()
                .map_err(|_| format!("integer out of i64 range: '{slice}'"))?;
            Ok(JsonValue::Int(n))
        } else {
            let f = slice
                .parse::<f64>()
                .map_err(|_| format!("invalid floating-point number: '{slice}'"))?;
            if !f.is_finite() {
                return Err(format!("non-finite number: '{slice}'"));
            }
            // Prevent silent saturation when casting out-of-range floats/exponents to i64.
            // i64::MIN is exact in f64 (-2^63); 2^63 (9223372036854775808.0) is the exact
            // exclusive upper bound since i64::MAX rounds up to 2^63 in IEEE 754 f64.
            const I64_MIN_F64: f64 = -9223372036854775808.0;
            const I64_UPPER_F64: f64 = 9223372036854775808.0;
            if !(I64_MIN_F64..I64_UPPER_F64).contains(&f) {
                return Err(format!("number out of i64 range: '{slice}'"));
            }
            Ok(JsonValue::Int(f as i64))
        }
    }
}

/// Serialize a `RecordRevision` into a compact single-line JSON string containing all fields.
pub fn revision_to_json(rev: &RecordRevision) -> String {
    let mut map = BTreeMap::new();
    map.insert("id".to_string(), JsonValue::Str(rev.id.clone()));
    map.insert(
        "kind".to_string(),
        JsonValue::Str(rev.kind.as_str().to_string()),
    );
    map.insert("profile".to_string(), JsonValue::Str(rev.profile.clone()));
    map.insert("title".to_string(), JsonValue::Str(rev.title.clone()));
    map.insert("slug".to_string(), JsonValue::Str(rev.slug.clone()));
    map.insert(
        "status".to_string(),
        JsonValue::Str(rev.status.as_str().to_string()),
    );
    map.insert(
        "tags".to_string(),
        JsonValue::Array(rev.tags.iter().cloned().map(JsonValue::Str).collect()),
    );
    map.insert(
        "blocked_by".to_string(),
        JsonValue::Array(rev.blocked_by.iter().cloned().map(JsonValue::Str).collect()),
    );
    map.insert(
        "relations".to_string(),
        JsonValue::Array(
            rev.relations
                .iter()
                .map(|r| {
                    let mut rm = BTreeMap::new();
                    rm.insert("rel_type".to_string(), JsonValue::Str(r.rel_type.clone()));
                    rm.insert("target_id".to_string(), JsonValue::Str(r.target_id.clone()));
                    JsonValue::Object(rm)
                })
                .collect(),
        ),
    );
    map.insert(
        "revision".to_string(),
        JsonValue::Int(i64::try_from(rev.revision).unwrap_or(i64::MAX)),
    );
    map.insert(
        "content_sha256".to_string(),
        JsonValue::Str(rev.content_sha256.clone()),
    );
    map.insert(
        "content_size".to_string(),
        JsonValue::Int(i64::try_from(rev.content_size).unwrap_or(i64::MAX)),
    );
    map.insert(
        "media_type".to_string(),
        JsonValue::Str(rev.media_type.clone()),
    );
    map.insert(
        "created_at".to_string(),
        JsonValue::Str(rev.created_at.clone()),
    );
    map.insert(
        "updated_at".to_string(),
        JsonValue::Str(rev.updated_at.clone()),
    );
    map.insert(
        "git_head".to_string(),
        match &rev.git_head {
            Some(s) => JsonValue::Str(s.clone()),
            None => JsonValue::Null,
        },
    );
    map.insert(
        "git_ref".to_string(),
        match &rev.git_ref {
            Some(s) => JsonValue::Str(s.clone()),
            None => JsonValue::Null,
        },
    );
    map.insert(
        "provenance".to_string(),
        JsonValue::Object(
            rev.provenance
                .iter()
                .map(|(k, v)| (k.clone(), JsonValue::Str(v.clone())))
                .collect(),
        ),
    );
    map.insert("message".to_string(), JsonValue::Str(rev.message.clone()));
    map.insert(
        "commit_hash".to_string(),
        match &rev.commit_hash {
            Some(s) => JsonValue::Str(s.clone()),
            None => JsonValue::Null,
        },
    );
    map.insert(
        "agent_response".to_string(),
        match &rev.agent_response {
            Some(s) => JsonValue::Str(s.clone()),
            None => JsonValue::Null,
        },
    );

    JsonValue::Object(map).to_json_string()
}

fn req_str(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<String, String> {
    obj.get(key)
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("missing or non-string field '{key}'"))
}

fn opt_str_or_default(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<String, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(String::new()),
        Some(JsonValue::Str(s)) => Ok(s.clone()),
        Some(_) => Err(format!("field '{key}' must be a string")),
    }
}

fn opt_nullable_str(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Str(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("field '{key}' must be a string or null")),
    }
}

fn opt_str_vec(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<Vec<String>, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(Vec::new()),
        Some(JsonValue::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("array '{key}' must contain only strings"))?;
                out.push(s.to_string());
            }
            Ok(out)
        }
        Some(_) => Err(format!("field '{key}' must be an array of strings")),
    }
}

/// Deserialize a `RecordRevision` from a JSON line produced by `revision_to_json`.
pub fn revision_from_json(line: &str) -> Result<RecordRevision, String> {
    let val = parse(line)?;
    let obj = val
        .as_object()
        .ok_or_else(|| "revision JSON must be an object".to_string())?;

    let id = req_str(obj, "id")?;
    validate_record_id(&id)?;
    let kind_raw = req_str(obj, "kind")?;
    let kind = RecordKind::parse(&kind_raw)
        .ok_or_else(|| format!("unknown record kind '{kind_raw}'"))?;
    let profile = opt_str_or_default(obj, "profile")?;
    let title = req_str(obj, "title")?;
    let slug = opt_str_or_default(obj, "slug")?;
    let status_raw = req_str(obj, "status")?;
    let status = RecordStatus::parse(&status_raw)
        .ok_or_else(|| format!("unknown record status '{status_raw}'"))?;
    let tags = opt_str_vec(obj, "tags")?;
    let blocked_by = opt_str_vec(obj, "blocked_by")?;

    let relations = match obj.get("relations") {
        None | Some(JsonValue::Null) => Vec::new(),
        Some(JsonValue::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let robj = item
                    .as_object()
                    .ok_or_else(|| "each relation must be an object".to_string())?;
                let rel_type = req_str(robj, "rel_type")?;
                let target_id = req_str(robj, "target_id")?;
                out.push(Relation {
                    rel_type,
                    target_id,
                });
            }
            out
        }
        Some(_) => return Err("field 'relations' must be an array".to_string()),
    };

    let revision = obj
        .get("revision")
        .and_then(JsonValue::as_u64)
        .filter(|&r| r >= 1)
        .ok_or_else(|| "missing or invalid u64 field 'revision' (must be >= 1)".to_string())?;
    let content_sha256 = req_str(obj, "content_sha256")?;
    if content_sha256.len() != 64 || !content_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid sha256 field 'content_sha256': '{content_sha256}'"));
    }
    let content_size = obj
        .get("content_size")
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| "missing or invalid u64 field 'content_size'".to_string())?;
    let media_type = opt_str_or_default(obj, "media_type")?;
    let created_at = req_str(obj, "created_at")?;
    let updated_at = req_str(obj, "updated_at")?;
    let git_head = opt_nullable_str(obj, "git_head")?;
    let git_ref = opt_nullable_str(obj, "git_ref")?;

    let provenance = match obj.get("provenance") {
        None | Some(JsonValue::Null) => BTreeMap::new(),
        Some(JsonValue::Object(pmap)) => {
            let mut out = BTreeMap::new();
            for (k, v) in pmap {
                let sv = v
                    .as_str()
                    .ok_or_else(|| format!("provenance value for '{k}' must be a string"))?;
                out.insert(k.clone(), sv.to_string());
            }
            out
        }
        Some(_) => return Err("field 'provenance' must be an object".to_string()),
    };

    let message = opt_str_or_default(obj, "message")?;
    let commit_hash = opt_nullable_str(obj, "commit_hash")?;
    let agent_response = opt_nullable_str(obj, "agent_response")?;

    Ok(RecordRevision {
        id,
        kind,
        profile,
        title,
        slug,
        status,
        tags,
        blocked_by,
        relations,
        revision,
        content_sha256,
        content_size,
        media_type,
        created_at,
        updated_at,
        git_head,
        git_ref,
        provenance,
        message,
        commit_hash,
        agent_response,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_and_parse_special_chars() {
        let raw = "line1\nline2\r\ttab\"quote\\slash\u{0008}\u{000c}\u{0000}\u{001f}";
        let escaped = escape_str(raw);
        assert_eq!(
            escaped,
            "\"line1\\nline2\\r\\ttab\\\"quote\\\\slash\\b\\f\\u0000\\u001f\""
        );
        let parsed = parse(&escaped).expect("should parse escaped string");
        assert_eq!(parsed.as_str(), Some(raw));
    }

    #[test]
    fn parse_unicode_and_surrogate_pairs() {
        // Basic BMP escape + UTF-16 surrogate pair for U+1F680 (ROCKET 🚀 = \uD83D\uDE80)
        // and U+1D11E (MUSICAL SYMBOL G CLEF 𝄞 = \uD834\uDD1E).
        let input = r#""caf\u00e9 \/ \uD83D\uDE80 \uD834\uDD1E""#;
        let parsed = parse(input).expect("valid unicode escapes");
        assert_eq!(parsed.as_str(), Some("café / 🚀 𝄞"));
    }

    #[test]
    fn reject_invalid_surrogates() {
        assert!(parse(r#""\uD83D""#).is_err());
        assert!(parse(r#""\uD83Dabc""#).is_err());
        assert!(parse(r#""\uD83D\u0041""#).is_err());
        assert!(parse(r#""\uDE80""#).is_err());
    }

    #[test]
    fn parse_primitives_and_floats() {
        assert_eq!(parse("null").unwrap(), JsonValue::Null);
        assert_eq!(parse("true").unwrap().as_bool(), Some(true));
        assert_eq!(parse("false").unwrap().as_bool(), Some(false));
        assert_eq!(parse("-42").unwrap().as_i64(), Some(-42));
        assert_eq!(parse("-42").unwrap().as_u64(), None);
        assert_eq!(parse("0").unwrap().as_u64(), Some(0));
        assert_eq!(parse("-9223372036854775808").unwrap().as_i64(), Some(i64::MIN));
        assert_eq!(parse("9223372036854775807").unwrap().as_i64(), Some(i64::MAX));
        assert_eq!(parse("3.75").unwrap().as_i64(), Some(3));
        assert_eq!(parse("1.5e2").unwrap().as_i64(), Some(150));
    }

    #[test]
    fn reject_malformed_inputs() {
        let bad = [
            "",
            "   ",
            "nul",
            "tru",
            "fals",
            "01",
            "-01",
            "1.",
            "1e",
            "1e+",
            "-",
            "[1, 2,]",
            "{\"a\": 1,}",
            "{\"a\" 1}",
            "{1: 2}",
            "\"unterminated",
            "\"raw\nnewline\"",
            "\"\\x20\"",
            "\"\\u123\"",
            "123 456",
            "[] extra",
        ];
        for sample in bad {
            assert!(
                parse(sample).is_err(),
                "expected parse error for malformed input: {sample:?}"
            );
        }
    }

    #[test]
    fn recursion_depth_guard_64() {
        let ok_nested = format!("{}{}", "[".repeat(64), "]".repeat(64));
        assert!(parse(&ok_nested).is_ok());

        let too_deep = format!("{}{}", "[".repeat(65), "]".repeat(65));
        assert!(parse(&too_deep).is_err());

        let too_deep_obj = format!("{}{}", "{\"a\":".repeat(65), "1".to_string() + &"}".repeat(65));
        assert!(parse(&too_deep_obj).is_err());
    }

    #[test]
    fn record_revision_full_round_trip() {
        let mut provenance = BTreeMap::new();
        provenance.insert("actor".to_string(), "builder-a".to_string());
        provenance.insert("notes".to_string(), "line1\n\"quoted\"\t🚀".to_string());

        let rev = RecordRevision {
            id: "task_01abc".to_string(),
            kind: RecordKind::Task,
            profile: "implementation".to_string(),
            title: "Build \"fast\" ledger\nwith UTF-8 🚀".to_string(),
            slug: "task_01abc-build-fast-ledger".to_string(),
            status: RecordStatus::InProgress,
            tags: vec!["rust".to_string(), "v1.0".to_string()],
            blocked_by: vec!["task_00prev".to_string()],
            relations: vec![
                Relation {
                    rel_type: "implements".to_string(),
                    target_id: "doc_pdr01".to_string(),
                },
                Relation {
                    rel_type: "produces".to_string(),
                    target_id: "artifact_bench01".to_string(),
                },
            ],
            revision: 3,
            content_sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                .to_string(),
            content_size: 4096,
            media_type: "text/markdown".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-02T12:34:56Z".to_string(),
            git_head: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            git_ref: Some("refs/heads/main".to_string()),
            provenance,
            message: "Initial commit\nwith details".to_string(),
            commit_hash: Some("fedcba9876543210fedcba9876543210fedcba98".to_string()),
            agent_response: Some("Completed successfully.".to_string()),
        };

        let encoded = revision_to_json(&rev);
        assert!(
            !encoded.contains('\n') && !encoded.contains('\r'),
            "revision_to_json must be compact single-line JSON"
        );
        let decoded = revision_from_json(&encoded).expect("round-trip should succeed");
        assert_eq!(decoded, rev);

        // Also verify optional None fields round-trip cleanly.
        let minimal = RecordRevision {
            git_head: None,
            git_ref: None,
            commit_hash: None,
            agent_response: None,
            tags: Vec::new(),
            blocked_by: Vec::new(),
            relations: Vec::new(),
            provenance: BTreeMap::new(),
            ..rev
        };
        let encoded_min = revision_to_json(&minimal);
        let decoded_min = revision_from_json(&encoded_min).expect("minimal round-trip");
        assert_eq!(decoded_min, minimal);
    }

    #[test]
    fn deterministic_key_order_and_accessors() {
        let val = parse(r#"{"z": 1, "a": [true, null, "hi"]}"#).unwrap();
        assert_eq!(val.to_json_string(), r#"{"a":[true,null,"hi"],"z":1}"#);
        assert_eq!(val.get("z").and_then(JsonValue::as_i64), Some(1));
        assert_eq!(val.get("a").and_then(JsonValue::as_array).map(|a| a.len()), Some(3));
        assert!(val.get("missing").is_none());
    }

    #[test]
    fn rejects_out_of_range_exponents_and_invalid_revision_metadata() {
        // Out-of-range floats/exponents must fail rather than silently saturating to i64::MAX/MIN.
        assert!(parse("1e20").is_err());
        assert!(parse("-1e20").is_err());
        assert!(parse("9223372036854775808.0").is_err());
        assert!(parse("99999999999999999999").is_err());
        // Valid edge numbers still succeed.
        assert_eq!(parse("-0").unwrap().as_i64(), Some(0));
        assert_eq!(parse("1.5e-3").unwrap().as_i64(), Some(0));
        assert_eq!(parse("1e10").unwrap().as_i64(), Some(10_000_000_000));

        // revision_from_json rejects rev=0, traversal ID, and invalid sha256.
        let valid_sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let rev0 = format!(
            r#"{{"id":"task_01","kind":"task","title":"T","status":"todo","revision":0,"content_sha256":"{valid_sha}","content_size":0,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}}"#
        );
        assert!(revision_from_json(&rev0).is_err());

        let bad_id = format!(
            r#"{{"id":"../evil","kind":"task","title":"T","status":"todo","revision":1,"content_sha256":"{valid_sha}","content_size":0,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}}"#
        );
        assert!(revision_from_json(&bad_id).is_err());

        let bad_sha = r#"{"id":"task_01","kind":"task","title":"T","status":"todo","revision":1,"content_sha256":"../../etc/passwd","content_size":0,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}"#;
        assert!(revision_from_json(bad_sha).is_err());
    }
}
