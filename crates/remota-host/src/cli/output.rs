//! Printing, and lenient readers for the app's JSON answers: a field that is missing or has another
//! type counts as absent.

use std::io::Write;

use serde_json::Value;

/// Write errors are ignored: a closed pipe (`remota status | head`) is not a failure.
pub struct Output<'a> {
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
}

impl Output<'_> {
    pub fn line(&mut self, line: &str) {
        print_line(self.stdout, line);
    }

    pub fn field(&mut self, label: &str, value: &str) {
        let _ = writeln!(self.stdout, "{label}{value}");
    }

    pub fn section(&mut self, header: &str, items: &[String]) {
        print_section(self.stdout, header, items);
    }

    /// Prints an error and returns the exit status for it.
    pub fn fail(&mut self, message: &str) -> i32 {
        let _ = writeln!(self.stderr, "Error: {message}");
        1
    }
}

pub fn print_line(to: &mut dyn Write, line: &str) {
    let _ = writeln!(to, "{line}");
}

pub fn print_section(to: &mut dyn Write, header: &str, items: &[String]) {
    print_line(to, header);
    for item in items {
        let _ = writeln!(to, "  - {item}");
    }
}

pub fn dims(width: i64, height: i64) -> String {
    format!("{width}x{height}")
}

pub fn raw_text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

/// Trimmed; `None` when nothing is left.
pub fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    raw_text(value, key)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

pub fn boolean(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool) == Some(true)
}

pub fn integer(value: &Value, key: &str) -> Option<i64> {
    let number = value.get(key)?;
    number.as_i64().or_else(|| {
        number
            .as_f64()
            .filter(|n| n.fract() == 0.0)
            .map(|n| n as i64)
    })
}

/// Rounded; 0 when absent.
pub fn rounded(value: &Value, key: &str) -> i64 {
    value
        .get(key)
        .and_then(Value::as_f64)
        .map_or(0, |n| n.round() as i64)
}

pub fn object<'a>(value: &'a Value, key: &str) -> &'a Value {
    &value[key]
}

pub fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Empty unless every item is a string.
pub fn strings(value: &Value, key: &str) -> Vec<String> {
    let items: Option<Vec<_>> = array(value, key)
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect();
    items.unwrap_or_default()
}
