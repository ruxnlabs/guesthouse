//! The host's requests, read as the C# read them with JavaScriptSerializer: a JSON object of values,
//! whose fields the helper takes as text (Str) or as a whole number (Num), with .NET's conversions.

/// A JSON value. A number keeps its text, as .NET kept it as an int, a long, a decimal or a double.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(String),
    Text(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

// JavaScriptSerializer's RecursionLimit.
const DEEPEST: usize = 100;

impl Value {
    /// A field of an object, the last of that name as the serializer's dictionary kept it.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(fields) => {
                fields.iter().rev().find(|(name, _)| name == key).map(|(_, value)| value)
            }
            _ => None,
        }
    }

    pub fn is_object(&self) -> bool {
        matches!(self, Value::Object(_))
    }

    /// The value as Convert.ToString(value, InvariantCulture) gives it.
    pub fn text(&self) -> String {
        match self {
            Value::Null => String::new(),
            Value::Bool(true) => "True".to_owned(),
            Value::Bool(false) => "False".to_owned(),
            Value::Number(text) => number_text(text),
            Value::Text(text) => text.clone(),
            Value::Array(_) => "System.Object[]".to_owned(),
            Value::Object(_) => {
                "System.Collections.Generic.Dictionary`2[System.String,System.Object]".to_owned()
            }
        }
    }

    /// The value as Convert.ToInt64(value, InvariantCulture) gives it, or None where that throws.
    pub fn whole(&self) -> Option<i64> {
        match self {
            Value::Bool(value) => Some(i64::from(*value)),
            Value::Number(text) => text.parse::<i64>().ok().or_else(|| rounded(text.parse::<f64>().ok()?)),
            // Int64.Parse: white space around, a sign before.
            Value::Text(text) => {
                text.trim_matches(['\t', '\n', '\u{b}', '\u{c}', '\r', ' ']).parse::<i64>().ok()
            }
            _ => None,
        }
    }
}

// A number that is not whole is rounded to the nearest, ties to even, as Convert.ToInt64 rounds a decimal or a double.
fn rounded(value: f64) -> Option<i64> {
    let value = value.round_ties_even();
    // NaN is in no range
    (-9.223_372_036_854_776e18..9.223_372_036_854_776e18).contains(&value).then_some(value as i64)
}

// The text .NET gives a number it read: an int or a long as its digits, a decimal as it was written, a double as its value.
fn number_text(text: &str) -> String {
    if let Ok(whole) = text.parse::<i64>() {
        return whole.to_string();
    }
    if !text.contains(['e', 'E']) {
        return text.to_owned();
    }
    text.parse::<f64>().map_or_else(|_| text.to_owned(), |value| value.to_string())
}

/// Str: a field as text, "" when it is not there or null.
pub fn text(r: &Value, key: &str) -> String {
    r.get(key).map(Value::text).unwrap_or_default()
}

/// Num: a field as a whole number, the fallback when it is not there, null or no number.
pub fn num(r: &Value, key: &str, fallback: i64) -> i64 {
    match r.get(key) {
        None | Some(Value::Null) => fallback,
        Some(value) => value.whole().unwrap_or(fallback),
    }
}

/// The line as an object, or None when it is no JSON or no object.
pub fn parse_object(line: &str) -> Option<Value> {
    let mut reader = Reader { line, text: line.as_bytes(), at: 0 };
    reader.space();
    let value = reader.value(0)?;
    reader.space();
    (reader.at == reader.text.len() && value.is_object()).then_some(value)
}

struct Reader<'a> {
    line: &'a str,
    text: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn space(&mut self) {
        while self.at < self.text.len() && matches!(self.text[self.at], b' ' | b'\t' | b'\n' | b'\r') {
            self.at += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn word(&mut self, word: &str) -> bool {
        if self.text[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        if depth > DEEPEST {
            return None;
        }
        match self.peek()? {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => self.string().map(Value::Text),
            b't' => self.word("true").then_some(Value::Bool(true)),
            b'f' => self.word("false").then_some(Value::Bool(false)),
            b'n' => self.word("null").then_some(Value::Null),
            _ => self.number(),
        }
    }

    fn object(&mut self, depth: usize) -> Option<Value> {
        self.at += 1;
        let mut fields = Vec::new();
        self.space();
        if self.peek()? == b'}' {
            self.at += 1;
            return Some(Value::Object(fields));
        }
        loop {
            self.space();
            if self.peek()? != b'"' {
                return None;
            }
            let name = self.string()?;
            self.space();
            if self.peek()? != b':' {
                return None;
            }
            self.at += 1;
            self.space();
            let value = self.value(depth + 1)?;
            fields.push((name, value));
            self.space();
            match self.peek()? {
                b',' => self.at += 1,
                b'}' => {
                    self.at += 1;
                    return Some(Value::Object(fields));
                }
                _ => return None,
            }
        }
    }

    fn array(&mut self, depth: usize) -> Option<Value> {
        self.at += 1;
        let mut items = Vec::new();
        self.space();
        if self.peek()? == b']' {
            self.at += 1;
            return Some(Value::Array(items));
        }
        loop {
            self.space();
            items.push(self.value(depth + 1)?);
            self.space();
            match self.peek()? {
                b',' => self.at += 1,
                b']' => {
                    self.at += 1;
                    return Some(Value::Array(items));
                }
                _ => return None,
            }
        }
    }

    fn number(&mut self) -> Option<Value> {
        let start = self.at;
        while self.at < self.text.len()
            && matches!(self.text[self.at], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
        {
            self.at += 1;
        }
        let text = std::str::from_utf8(&self.text[start..self.at]).ok()?;
        text.parse::<f64>().ok().filter(|value| value.is_finite())?;
        Some(Value::Number(text.to_owned()))
    }

    fn string(&mut self) -> Option<String> {
        self.at += 1;
        let mut units: Vec<u16> = Vec::new();
        loop {
            let byte = self.peek()?;
            match byte {
                b'"' => {
                    self.at += 1;
                    return Some(String::from_utf16_lossy(&units));
                }
                b'\\' => {
                    self.at += 1;
                    let escape = self.peek()?;
                    self.at += 1;
                    match escape {
                        b'"' => units.push(u16::from(b'"')),
                        b'\\' => units.push(u16::from(b'\\')),
                        b'/' => units.push(u16::from(b'/')),
                        b'b' => units.push(8),
                        b'f' => units.push(12),
                        b'n' => units.push(10),
                        b'r' => units.push(13),
                        b't' => units.push(9),
                        b'u' => {
                            let hex = std::str::from_utf8(self.text.get(self.at..self.at + 4)?).ok()?;
                            units.push(u16::from_str_radix(hex, 16).ok()?);
                            self.at += 4;
                        }
                        _ => return None,
                    }
                }
                _ => {
                    // One character, as UTF-16: the reader only ever stops between characters.
                    let one = self.line[self.at..].chars().next()?;
                    let mut buffer = [0u16; 2];
                    units.extend_from_slice(one.encode_utf16(&mut buffer));
                    self.at += one.len_utf8();
                }
            }
        }
    }
}
