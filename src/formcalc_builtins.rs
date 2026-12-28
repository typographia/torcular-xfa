//! Pure FormCalc built-in functions (numeric, string, date/time, finance,
//! logic) plus the explicit clock and host-call policy hooks.
//!
//! Kept separate from the parser so the interpreter reads like grammar and
//! every built-in has one deterministic, side-effect-free definition.  The
//! date epoch matches pdfium's FormCalc context: serial 1 is 1900-01-01.
//! Date()/Time() read the host-supplied clock; Get/Post/Put call the
//! host-supplied hook and never perform network I/O inside this crate.

#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};

use crate::formcalc::{
    check_string, format_number, Value, MAX_XFA_FORMCALC_HOST_ARGS_BYTES,
    MAX_XFA_FORMCALC_HOST_CALLS, MAX_XFA_FORMCALC_STRING_BYTES,
};
use crate::XfaFormCalcClock;

const FINANCE_PRECISION: f64 = 0.00000001;
const MAX_FINANCE_PERIODS: usize = 1_000_000;
const MAX_FINANCE_ITERATIONS: usize = 64;
pub(crate) const MAX_XFA_FORMCALC_TIMEZONE_OFFSET_MINUTES: i32 = 14 * 60;
const DAY_MILLIS: i64 = 86_400_000;

pub(crate) struct BuiltinHost<'a, 'b> {
    pub(crate) clock: XfaFormCalcClock,
    pub(crate) timezone_offset_minutes: i32,
    pub(crate) call: &'a mut dyn FnMut(&str, &[String]) -> Result<String, String>,
    pub(crate) calls: &'b mut usize,
    pub(crate) uuid_counter: &'b mut u64,
}

pub(crate) fn validate_timezone_offset_minutes(offset: i32) -> Result<i32, String> {
    if offset < -MAX_XFA_FORMCALC_TIMEZONE_OFFSET_MINUTES
        || offset > MAX_XFA_FORMCALC_TIMEZONE_OFFSET_MINUTES
    {
        return Err(format!(
            "FormCalc timezone offset {offset} minutes is outside -{MAX_XFA_FORMCALC_TIMEZONE_OFFSET_MINUTES}..={MAX_XFA_FORMCALC_TIMEZONE_OFFSET_MINUTES}"
        ));
    }
    Ok(offset)
}

fn timezone_offset_millis(offset_minutes: i32) -> i64 {
    i64::from(offset_minutes) * 60_000
}

fn local_clock_parts(clock: XfaFormCalcClock, offset_minutes: i32) -> (i64, i64) {
    let shifted = clock
        .time_millis
        .saturating_add(timezone_offset_millis(offset_minutes));
    let day_delta = shifted.div_euclid(DAY_MILLIS);
    let local_millis = shifted.rem_euclid(DAY_MILLIS);
    (clock.date_serial.saturating_add(day_delta), local_millis)
}

fn expect_args(args: &[Value], min: usize, max: usize, name: &str) -> Result<(), String> {
    if args.len() < min || args.len() > max {
        return Err(format!(
            "{name} expects {}..={} arguments, got {}",
            min,
            max,
            args.len()
        ));
    }
    Ok(())
}

fn is_null(value: &Value) -> bool {
    matches!(value, Value::Null)
}

fn text(value: &Value) -> Result<String, String> {
    value.text()
}

fn number(value: &Value) -> f64 {
    value.lenient_number()
}

fn flatten(values: Vec<Value>, out: &mut Vec<Value>) {
    for value in values {
        match value {
            Value::Series(items) => flatten(items, out),
            Value::Null => {}
            other => out.push(other),
        }
    }
}

fn int_value(value: &Value) -> i64 {
    let number = value.lenient_number();
    if !number.is_finite() || number > i64::MAX as f64 {
        i64::MAX
    } else if number < i64::MIN as f64 {
        i64::MIN
    } else {
        number.trunc() as i64
    }
}

fn bounded_index(value: &Value) -> usize {
    let number = int_value(value);
    if number <= 0 {
        0
    } else {
        usize::try_from(number).unwrap_or(usize::MAX)
    }
}

fn check_len(text: String) -> Result<String, String> {
    check_string(text)
}

pub(crate) fn call(
    name: &str,
    args: Vec<Value>,
    host: &mut BuiltinHost<'_, '_>,
) -> Result<Value, String> {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "null" => {
            expect_args(&args, 0, 0, name)?;
            Ok(Value::Null)
        }
        "true" => Ok(Value::Bool(true)),
        "false" => Ok(Value::Bool(false)),
        "abs" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            numeric_value(number(&args[0]).abs())
        }
        "ceil" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            numeric_value(number(&args[0]).ceil())
        }
        "floor" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            numeric_value(number(&args[0]).floor())
        }
        "int" | "trunc" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            numeric_value(number(&args[0]).trunc())
        }
        "sign" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let value = number(&args[0]);
            Ok(Value::Number(if value > 0.0 {
                1.0
            } else if value < 0.0 {
                -1.0
            } else {
                0.0
            }))
        }
        "sqrt" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let value = number(&args[0]);
            if value < 0.0 {
                return Err("sqrt of a negative number".to_string());
            }
            numeric_value(value.sqrt())
        }
        "pow" => {
            expect_args(&args, 2, 2, name)?;
            if is_null(&args[0]) || is_null(&args[1]) {
                return Ok(Value::Null);
            }
            numeric_value(number(&args[0]).powf(number(&args[1])))
        }
        "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "exp" | "log" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let value = number(&args[0]);
            let result = match lower.as_str() {
                "sin" => value.sin(),
                "cos" => value.cos(),
                "tan" => value.tan(),
                "asin" => {
                    if !(-1.0..=1.0).contains(&value) {
                        return Err("asin argument outside -1..=1".to_string());
                    }
                    value.asin()
                }
                "acos" => {
                    if !(-1.0..=1.0).contains(&value) {
                        return Err("acos argument outside -1..=1".to_string());
                    }
                    value.acos()
                }
                "atan" => value.atan(),
                "exp" => value.exp(),
                _ => {
                    if value <= 0.0 {
                        return Err("log of a non-positive number".to_string());
                    }
                    value.ln()
                }
            };
            numeric_value(result)
        }
        "pi" => {
            expect_args(&args, 0, 0, name)?;
            Ok(Value::Number(std::f64::consts::PI))
        }
        "mod" => {
            expect_args(&args, 2, 2, name)?;
            if is_null(&args[0]) || is_null(&args[1]) {
                return Ok(Value::Null);
            }
            let left = number(&args[0]);
            let right = number(&args[1]);
            if right == 0.0 {
                return Err("modulo by zero".to_string());
            }
            numeric_value(left - right * (left / right).trunc())
        }
        "round" => {
            expect_args(&args, 1, 2, name)?;
            if is_null(&args[0]) || (args.len() > 1 && is_null(&args[1])) {
                return Ok(Value::Null);
            }
            let value = number(&args[0]);
            let precision = if args.len() > 1 {
                int_value(&args[1]).clamp(0, 12) as i32
            } else {
                0
            };
            let scale = 10f64.powi(precision);
            numeric_value(((value * scale).round()) / scale)
        }
        "min" | "max" | "sum" | "avg" | "count" => {
            let mut values = Vec::new();
            flatten(args, &mut values);
            match lower.as_str() {
                "count" => Ok(Value::Number(values.len() as f64)),
                "sum" => {
                    if values.is_empty() {
                        Ok(Value::Null)
                    } else {
                        let sum: f64 = values.iter().map(number).sum();
                        numeric_value(sum)
                    }
                }
                "avg" => {
                    if values.is_empty() {
                        Ok(Value::Null)
                    } else {
                        let sum: f64 = values.iter().map(number).sum();
                        numeric_value(sum / values.len() as f64)
                    }
                }
                "min" => {
                    if values.is_empty() {
                        Ok(Value::Null)
                    } else {
                        let mut result = number(&values[0]);
                        for value in &values[1..] {
                            result = result.min(number(value));
                        }
                        numeric_value(result)
                    }
                }
                _ => {
                    if values.is_empty() {
                        Ok(Value::Null)
                    } else {
                        let mut result = number(&values[0]);
                        for value in &values[1..] {
                            result = result.max(number(value));
                        }
                        numeric_value(result)
                    }
                }
            }
        }
        "if" => {
            expect_args(&args, 3, 3, name)?;
            Ok(if args[0].truthy() {
                args[1].clone()
            } else {
                args[2].clone()
            })
        }
        "choose" => {
            expect_args(&args, 2, usize::MAX, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let index = int_value(&args[0]);
            if index < 1 {
                return Ok(Value::Text(String::new()));
            }
            let mut position = 0i64;
            let mut flattened = Vec::new();
            for arg in &args[1..] {
                match arg {
                    Value::Series(items) => {
                        for item in items {
                            flattened.push(item.clone());
                        }
                    }
                    Value::Null => flattened.push(Value::Null),
                    other => flattened.push(other.clone()),
                }
            }
            for item in flattened {
                position += 1;
                if position == index {
                    return Ok(match item {
                        Value::Null => Value::Text(String::new()),
                        other => other,
                    });
                }
            }
            Ok(Value::Text(String::new()))
        }
        "isnull" => {
            expect_args(&args, 1, 1, name)?;
            Ok(Value::Bool(is_null(&args[0])))
        }
        "hasvalue" => {
            expect_args(&args, 1, 1, name)?;
            Ok(Value::Bool(match &args[0] {
                Value::Null => false,
                Value::Text(value) => !value.trim().is_empty(),
                Value::Number(_) | Value::Bool(_) => true,
                Value::Series(items) => items.iter().any(Value::truthy),
            }))
        }
        "oneof" => {
            expect_args(&args, 2, usize::MAX, name)?;
            let mut candidates = Vec::new();
            flatten(args[1..].to_vec(), &mut candidates);
            Ok(Value::Bool(
                candidates
                    .iter()
                    .any(|candidate| loose_equal(&args[0], candidate)),
            ))
        }
        "within" => {
            expect_args(&args, 3, 3, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            if args.iter().all(|value| {
                matches!(value, Value::Number(_) | Value::Null) || value.maybe_number().is_some()
            }) && args[0].maybe_number().is_some()
            {
                let value = number(&args[0]);
                let low = number(&args[1]);
                let high = number(&args[2]);
                Ok(Value::Bool(value >= low && value <= high))
            } else {
                let value = text(&args[0])?;
                let low = text(&args[1])?;
                let high = text(&args[2])?;
                Ok(Value::Bool(
                    value.as_str() >= low.as_str() && value.as_str() <= high.as_str(),
                ))
            }
        }
        "concat" => {
            if args.is_empty() {
                return Err("Concat expects at least 1 argument".to_string());
            }
            let mut out = String::new();
            let mut all_null = true;
            let mut flat = Vec::new();
            flatten(args, &mut flat);
            for value in flat {
                all_null = false;
                let piece = value.text()?;
                if out.len().saturating_add(piece.len())
                    > crate::formcalc::MAX_XFA_FORMCALC_STRING_BYTES
                {
                    return Err(format!(
                        "string value exceeds {} bytes",
                        crate::formcalc::MAX_XFA_FORMCALC_STRING_BYTES
                    ));
                }
                out.push_str(&piece);
            }
            Ok(if all_null {
                Value::Null
            } else {
                Value::Text(out)
            })
        }
        "left" => {
            expect_args(&args, 2, 2, name)?;
            if is_null(&args[0]) || is_null(&args[1]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            let count = bounded_index(&args[1]);
            Ok(Value::Text(check_len(
                source.chars().take(count).collect::<String>(),
            )?))
        }
        "right" => {
            expect_args(&args, 2, 2, name)?;
            if is_null(&args[0]) || is_null(&args[1]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            let count = bounded_index(&args[1]);
            let chars: Vec<char> = source.chars().collect();
            let start = chars.len().saturating_sub(count);
            Ok(Value::Text(check_len(chars[start..].iter().collect())?))
        }
        "len" | "strlen" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            Ok(Value::Number(source.chars().count() as f64))
        }
        "lower" => {
            expect_args(&args, 1, 2, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            Ok(Value::Text(check_len(source.to_lowercase())?))
        }
        "upper" => {
            expect_args(&args, 1, 2, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            Ok(Value::Text(check_len(source.to_uppercase())?))
        }
        "ltrim" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            Ok(Value::Text(source.trim_start().to_string()))
        }
        "rtrim" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            Ok(Value::Text(source.trim_end().to_string()))
        }
        "trim" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            Ok(Value::Text(source.trim().to_string()))
        }
        "replace" => {
            expect_args(&args, 2, 3, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            let search = text(&args[1])?;
            let replacement = if args.len() > 2 {
                text(&args[2])?
            } else {
                String::new()
            };
            let out = if search.is_empty() {
                source
            } else {
                let mut out = String::new();
                let mut rest = source.as_str();
                while let Some(position) = rest.find(&search) {
                    let prefix = &rest[..position];
                    if out
                        .len()
                        .saturating_add(prefix.len())
                        .saturating_add(replacement.len())
                        > crate::formcalc::MAX_XFA_FORMCALC_STRING_BYTES
                    {
                        return Err(format!(
                            "string value exceeds {} bytes",
                            crate::formcalc::MAX_XFA_FORMCALC_STRING_BYTES
                        ));
                    }
                    out.push_str(prefix);
                    out.push_str(&replacement);
                    rest = &rest[position + search.len()..];
                }
                if out.len().saturating_add(rest.len())
                    > crate::formcalc::MAX_XFA_FORMCALC_STRING_BYTES
                {
                    return Err(format!(
                        "string value exceeds {} bytes",
                        crate::formcalc::MAX_XFA_FORMCALC_STRING_BYTES
                    ));
                }
                out.push_str(rest);
                out
            };
            Ok(Value::Text(check_len(out)?))
        }
        "space" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let count = bounded_index(&args[0]);
            if count > 65_536 {
                return Err("Space argument is too large".to_string());
            }
            Ok(Value::Text(check_len(" ".repeat(count))?))
        }
        "str" => {
            expect_args(&args, 1, 3, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let value = number(&args[0]);
            let width = if args.len() > 1 {
                int_value(&args[1])
            } else {
                10
            };
            if width > 65_536 {
                return Err("Str width is too large".to_string());
            }
            let width = width.max(0) as usize;
            let precision = if args.len() > 2 {
                int_value(&args[2]).clamp(0, 15) as usize
            } else {
                0
            };
            let rendered = format!("{value:.precision$}");
            let (integer, fraction) = match rendered.split_once('.') {
                Some((integer, fraction)) => (integer, Some(fraction)),
                None => (rendered.as_str(), None),
            };
            if integer.len() > width || (precision > 0 && integer.len() + precision >= width) {
                return Ok(Value::Text("*".repeat(width)));
            }
            let mut out = String::new();
            let used = integer.len() + if precision > 0 { precision + 1 } else { 0 };
            for _ in used..width {
                out.push(' ');
            }
            out.push_str(integer);
            if precision > 0 {
                out.push('.');
                if let Some(fraction) = fraction {
                    out.push_str(fraction);
                    for _ in fraction.len()..precision {
                        out.push('0');
                    }
                } else {
                    for _ in 0..precision {
                        out.push('0');
                    }
                }
            }
            Ok(Value::Text(out))
        }
        "stuff" => {
            expect_args(&args, 3, 4, name)?;
            if is_null(&args[0]) || is_null(&args[1]) || is_null(&args[2]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            let chars: Vec<char> = source.chars().collect();
            let len = chars.len();
            let start = if len == 0 {
                1
            } else {
                int_value(&args[1]).clamp(1, len as i64) as usize
            };
            let delete = if len == 0 {
                0
            } else {
                int_value(&args[2]).clamp(0, (len - start + 1) as i64) as usize
            };
            let insert = if args.len() > 3 {
                text(&args[3])?
            } else {
                String::new()
            };
            let mut out: String = chars[..start - 1].iter().collect();
            out.push_str(&insert);
            let tail = (start - 1 + delete).min(len);
            out.extend(&chars[tail..]);
            Ok(Value::Text(check_len(out)?))
        }
        "substr" | "mid" => {
            expect_args(&args, 3, 3, name)?;
            if is_null(&args[0]) || is_null(&args[1]) || is_null(&args[2]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            let chars: Vec<char> = source.chars().collect();
            let start = (int_value(&args[1]).max(1) - 1) as usize;
            if start >= chars.len() {
                return Ok(Value::Text(String::new()));
            }
            let count = int_value(&args[2]).max(0) as usize;
            let end = start.saturating_add(count).min(chars.len());
            Ok(Value::Text(chars[start..end].iter().collect()))
        }
        "at" => {
            expect_args(&args, 2, 2, name)?;
            if is_null(&args[0]) || is_null(&args[1]) {
                return Ok(Value::Null);
            }
            let haystack = text(&args[0])?;
            let needle = text(&args[1])?;
            if needle.is_empty() {
                return Ok(Value::Number(1.0));
            }
            let position = haystack
                .chars()
                .collect::<Vec<_>>()
                .windows(needle.chars().count())
                .position(|window| window.iter().collect::<String>() == needle)
                .map(|index| index as f64 + 1.0)
                .unwrap_or(0.0);
            Ok(Value::Number(position))
        }
        "date" => {
            expect_args(&args, 0, 0, name)?;
            let (serial, _) = local_clock_parts(host.clock, host.timezone_offset_minutes);
            Ok(Value::Number(serial as f64))
        }
        "time" => {
            expect_args(&args, 0, 0, name)?;
            let (_, millis) = local_clock_parts(host.clock, host.timezone_offset_minutes);
            Ok(Value::Number(millis as f64))
        }
        "date2num" => {
            expect_args(&args, 1, 3, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            let format = if args.len() > 1 {
                let value = text(&args[1])?;
                if value.is_empty() {
                    None
                } else {
                    Some(value)
                }
            } else {
                None
            };
            Ok(Value::Number(
                date_to_serial(&source, format.as_deref()) as f64
            ))
        }
        "isodate2num" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            Ok(Value::Number(iso_date_to_serial(&source) as f64))
        }
        "num2date" => {
            expect_args(&args, 1, 3, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let serial = number(&args[0]).trunc() as i64;
            if !(1..=max_date_serial()).contains(&serial) {
                return Ok(Value::Null);
            }
            let format = if args.len() > 1 {
                let value = text(&args[1])?;
                if value.is_empty() {
                    "YYYY-MM-DD".to_string()
                } else {
                    value
                }
            } else {
                "YYYY-MM-DD".to_string()
            };
            let locale = if args.len() > 2 {
                let value = text(&args[2])?;
                if value.is_empty() {
                    "en_US".to_string()
                } else {
                    value
                }
            } else {
                "en_US".to_string()
            };
            let (year, month, day) = serial_to_date(serial);
            Ok(Value::Text(format_date(
                &format, year, month, day, &locale,
            )?))
        }
        "time2num" => {
            expect_args(&args, 1, 3, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            let format = if args.len() > 1 {
                let value = text(&args[1])?;
                if value.is_empty() {
                    None
                } else {
                    Some(value)
                }
            } else {
                None
            };
            match time_to_local_millis(&source, format.as_deref(), host.timezone_offset_minutes) {
                Some(millis) => Ok(Value::Number(millis as f64 + 1.0)),
                None => Ok(Value::Number(0.0)),
            }
        }
        "isotime2num" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let source = text(&args[0])?;
            let time = match source.split_once('T') {
                Some((_, time)) => time,
                None if source.contains(':') => source.as_str(),
                None => "",
            };
            if time.is_empty() {
                return Ok(Value::Number(0.0));
            }
            match time_to_local_millis(time, Some("HH:MM:SS"), host.timezone_offset_minutes) {
                Some(millis) => Ok(Value::Number(millis as f64 + 1.0)),
                None => Ok(Value::Number(0.0)),
            }
        }
        "num2time" | "num2gmtime" => {
            expect_args(&args, 1, 3, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let raw = number(&args[0]);
            if !raw.is_finite() || raw.abs() >= i64::MAX as f64 {
                return Err(format!("{name}: time value is out of range"));
            }
            let millis = raw.trunc() as i64 - 1;
            if millis < 0 {
                return Ok(Value::Null);
            }
            let format = if args.len() > 1 {
                let value = text(&args[1])?;
                if value.is_empty() {
                    "HH:MM:SS".to_string()
                } else {
                    value
                }
            } else {
                "HH:MM:SS".to_string()
            };
            let gm = lower == "num2gmtime";
            let display_millis = if gm {
                millis.saturating_sub(timezone_offset_millis(host.timezone_offset_minutes))
            } else {
                millis
            };
            let zone_offset = if gm { 0 } else { host.timezone_offset_minutes };
            Ok(Value::Text(format_time(
                &format,
                display_millis,
                zone_offset,
            )?))
        }
        "datefmt" | "localdatefmt" => {
            expect_args(&args, 0, 2, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let style = if args.is_empty() || is_null(&args[0]) {
                0
            } else {
                int_value(&args[0]).clamp(0, 4)
            };
            let locale = if args.len() > 1 && !is_null(&args[1]) {
                text(&args[1])?
            } else {
                "en_US".to_string()
            };
            Ok(Value::Text(
                date_format_pattern(style, &locale, lower == "localdatefmt").to_string(),
            ))
        }
        "timefmt" | "localtimefmt" => {
            expect_args(&args, 0, 2, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let style = if args.is_empty() || is_null(&args[0]) {
                0
            } else {
                int_value(&args[0]).clamp(0, 4)
            };
            let locale = if args.len() > 1 && !is_null(&args[1]) {
                text(&args[1])?
            } else {
                "en_US".to_string()
            };
            Ok(Value::Text(
                time_format_pattern(style, &locale, lower == "localtimefmt").to_string(),
            ))
        }
        "format" => {
            expect_args(&args, 2, 3, name)?;
            if is_null(&args[0]) || is_null(&args[1]) {
                return Ok(Value::Null);
            }
            let pattern = text(&args[0])?;
            let locale = if args.len() > 2 && !is_null(&args[2]) {
                text(&args[2])?
            } else {
                "en_US".to_string()
            };
            Ok(Value::Text(format_value(
                &pattern,
                &args[1],
                &locale,
                host.timezone_offset_minutes,
            )?))
        }
        "wordnum" => {
            expect_args(&args, 1, 3, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            let value = number(&args[0]);
            let style = if args.len() > 1 && !is_null(&args[1]) {
                int_value(&args[1])
            } else {
                0
            };
            Ok(Value::Text(word_number(value, style)))
        }
        "ref" => {
            expect_args(&args, 1, 1, name)?;
            Ok(Value::Text(text(&args[0])?))
        }
        "apr" => {
            expect_args(&args, 3, 3, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let principal = number(&args[0]);
            let payment = number(&args[1]);
            let periods = validated_periods(&args[2], name)?;
            if principal <= 0.0 || payment <= 0.0 {
                return Err(format!("{name}: principal and payment must be positive"));
            }
            let n = periods as f64;
            let mut r = 2.0 * (n * payment - principal) / (n * principal);
            let mut result = None;
            for _ in 0..MAX_FINANCE_ITERATIONS {
                if !r.is_finite() {
                    return Err(format!("{name}: non-finite rate"));
                }
                let base = 1.0 + r;
                if base <= 0.0 {
                    return Err(format!("{name}: rate iteration left the positive domain"));
                }
                let factor = base.powf(n);
                if !factor.is_finite() {
                    return Err(format!("{name}: non-finite result"));
                }
                let denominator = factor - 1.0;
                if denominator.abs() < f64::EPSILON {
                    return Err(format!("{name}: rate function is singular"));
                }
                let residual = r * factor / denominator - payment / principal;
                if !residual.is_finite() {
                    return Err(format!("{name}: non-finite result"));
                }
                if residual.abs() <= FINANCE_PRECISION {
                    result = Some(r * 12.0);
                    break;
                }
                let growth = factor / base;
                let derivative = ((factor + r * n * growth) * denominator
                    - r * factor * n * growth)
                    / (denominator * denominator);
                if !derivative.is_finite() || derivative.abs() < 1e-18 {
                    return Err(format!("{name}: rate derivative became singular"));
                }
                r -= residual / derivative;
            }
            let Some(result) = result else {
                return Err(format!("{name}: rate iteration did not converge"));
            };
            finance_result(result, name)
        }
        "cterm" => {
            expect_args(&args, 3, 3, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let rate = number(&args[0]);
            let future = number(&args[1]);
            let initial = number(&args[2]);
            if rate <= 0.0 || future <= 0.0 || initial <= 0.0 {
                return Err(format!("{name}: rate and amounts must be positive"));
            }
            let denominator = (1.0 + rate).ln();
            if !denominator.is_finite() || denominator == 0.0 {
                return Err(format!("{name}: rate is outside the valid domain"));
            }
            finance_result((future / initial).ln() / denominator, name)
        }
        "fv" => {
            expect_args(&args, 3, 3, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let amount = number(&args[0]);
            let rate = number(&args[1]);
            let periods = validated_periods(&args[2], name)?;
            if amount <= 0.0 || rate < 0.0 {
                return Err(format!(
                    "{name}: amount must be positive and rate non-negative"
                ));
            }
            let n = periods as f64;
            let result = if rate == 0.0 {
                amount * n
            } else {
                amount * ((1.0 + rate).powf(n) - 1.0) / rate
            };
            finance_result(result, name)
        }
        "ipmt" | "ppmt" => {
            expect_args(&args, 5, 5, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let principal = number(&args[0]);
            let rate = number(&args[1]);
            let payment = number(&args[2]);
            let first_month = bounded_month(&args[3], name, "firstMonth")?;
            let months = bounded_month(&args[4], name, "numberOfMonths")?;
            if principal <= 0.0 || rate <= 0.0 || payment <= 0.0 {
                return Err(format!(
                    "{name}: principal, rate and payment must be positive"
                ));
            }
            let monthly_rate = rate / 12.0;
            if payment < principal * monthly_rate {
                if lower == "ipmt" {
                    return Ok(Value::Number(0.0));
                }
                return Err(format!("{name}: payment does not cover interest"));
            }
            let ratio = payment / principal;
            let divisor = ratio - monthly_rate;
            let log_base = (1.0 + monthly_rate).log10();
            if ratio <= 0.0 || divisor <= 0.0 || log_base <= 0.0 || !log_base.is_finite() {
                return Err(format!(
                    "{name}: payment schedule is outside the valid domain"
                ));
            }
            let computed = ((ratio.log10() - divisor.log10()) / log_base).trunc();
            if !computed.is_finite() {
                return Err(format!("{name}: non-finite schedule length"));
            }
            let total_periods = computed.max(0.0).min(MAX_FINANCE_PERIODS as f64) as i64;
            let first = first_month as i64;
            let end_limit = first + months as i64 - 1;
            let end = end_limit.min(total_periods);
            let start = (first - 1).max(0);
            let mut remaining = principal;
            for _ in 0..start.min(MAX_FINANCE_PERIODS as i64) {
                let interest = remaining * monthly_rate;
                remaining -= payment - interest;
                if !remaining.is_finite() {
                    return Err(format!("{name}: non-finite schedule"));
                }
            }
            let mut total = 0.0;
            for _ in start..end {
                let interest = remaining * monthly_rate;
                if lower == "ipmt" {
                    total += interest;
                    remaining -= payment - interest;
                } else {
                    let principal_part = payment - interest;
                    total += principal_part;
                    remaining -= principal_part;
                }
                if !total.is_finite() || !remaining.is_finite() {
                    return Err(format!("{name}: non-finite schedule"));
                }
            }
            finance_result(total, name)
        }
        "npv" => {
            expect_args(&args, 2, usize::MAX, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let rate = number(&args[0]);
            if rate <= 0.0 {
                return Err(format!("{name}: rate must be positive"));
            }
            let mut data = Vec::new();
            for arg in &args[1..] {
                collect_npv_values(arg, &mut data)?;
            }
            let divisor = 1.0 + rate;
            let mut total = 0.0;
            for value in data.iter().rev() {
                total = (total + number(value)) / divisor;
                if !total.is_finite() {
                    return Err(format!("{name}: non-finite result"));
                }
            }
            finance_result(total, name)
        }
        "pmt" => {
            expect_args(&args, 3, 3, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let principal = number(&args[0]);
            let rate = number(&args[1]);
            let periods = validated_periods(&args[2], name)?;
            if principal <= 0.0 || rate < 0.0 {
                return Err(format!(
                    "{name}: principal must be positive and rate non-negative"
                ));
            }
            let n = periods as f64;
            let result = if rate == 0.0 {
                principal / n
            } else {
                let factor = (1.0 + rate).powf(n);
                let denominator = factor - 1.0;
                if denominator.abs() < f64::EPSILON {
                    return Err(format!("{name}: payment function is singular"));
                }
                principal * rate * factor / denominator
            };
            finance_result(result, name)
        }
        "pv" => {
            expect_args(&args, 3, 3, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let amount = number(&args[0]);
            let rate = number(&args[1]);
            let periods = validated_periods(&args[2], name)?;
            if amount <= 0.0 || rate < 0.0 {
                return Err(format!(
                    "{name}: amount must be positive and rate non-negative"
                ));
            }
            let n = periods as f64;
            let result = if rate == 0.0 {
                amount * n
            } else {
                let factor = 1.0 / (1.0 + rate).powf(n);
                amount * (1.0 - factor) / rate
            };
            finance_result(result, name)
        }
        "rate" => {
            expect_args(&args, 3, 3, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let future = number(&args[0]);
            let present = number(&args[1]);
            let periods = validated_periods(&args[2], name)?;
            if future <= 0.0 || present <= 0.0 {
                return Err(format!("{name}: amounts must be positive"));
            }
            let ratio = future / present;
            if ratio <= 0.0 || !ratio.is_finite() {
                return Err(format!("{name}: amounts are outside the valid domain"));
            }
            finance_result(ratio.powf(1.0 / periods as f64) - 1.0, name)
        }
        "term" => {
            expect_args(&args, 3, 3, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let amount = number(&args[0]);
            let rate = number(&args[1]);
            let future = number(&args[2]);
            if amount <= 0.0 || rate <= 0.0 || future <= 0.0 {
                return Err(format!(
                    "{name}: amount, rate and future value must be positive"
                ));
            }
            let argument = future / amount * rate + 1.0;
            let denominator = (1.0 + rate).ln();
            if argument <= 0.0 || !denominator.is_finite() || denominator == 0.0 {
                return Err(format!("{name}: term is outside the valid domain"));
            }
            finance_result(argument.ln() / denominator, name)
        }
        "parse" => {
            expect_args(&args, 2, 2, name)?;
            if is_null(&args[1]) {
                return Ok(Value::Null);
            }
            let pattern = check_len(text(&args[0])?)?;
            let value = check_len(text(&args[1])?)?;
            parse_formatted(&pattern, &value, host.timezone_offset_minutes)
        }
        "encode" | "decode" => {
            expect_args(&args, 1, 2, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let source = check_len(text(&args[0])?)?;
            let encoding = text_encoding(args.get(1))?;
            let output = if lower == "encode" {
                match encoding {
                    TextEncoding::Url => encode_url(&source)?,
                    TextEncoding::Html => encode_html(&source)?,
                    TextEncoding::Xml => encode_xml(&source)?,
                    TextEncoding::Base64 => encode_base64(&source)?,
                    TextEncoding::Hex => encode_hex(&source)?,
                    TextEncoding::Json => encode_json(&source)?,
                }
            } else {
                match encoding {
                    TextEncoding::Url => decode_url(&source)?,
                    TextEncoding::Html => decode_markup(&source, true)?,
                    TextEncoding::Xml => decode_markup(&source, false)?,
                    TextEncoding::Base64 => decode_base64(&source)?,
                    TextEncoding::Hex => decode_hex(&source)?,
                    TextEncoding::Json => decode_json(&source)?,
                }
            };
            Ok(Value::Text(check_string(output)?))
        }
        "unittype" => {
            expect_args(&args, 1, 1, name)?;
            if is_null(&args[0]) {
                return Ok(Value::Null);
            }
            unit_type(&check_len(text(&args[0])?)?)
        }
        "unitvalue" => {
            expect_args(&args, 1, 2, name)?;
            if args.iter().any(is_null) {
                return Ok(Value::Null);
            }
            let source = check_len(text(&args[0])?)?;
            let target = if args.len() > 1 {
                Some(check_len(text(&args[1])?)?)
            } else {
                None
            };
            unit_value(&source, target.as_deref())
        }
        "uuid" => {
            expect_args(&args, 0, 1, name)?;
            let separator = args
                .first()
                .is_some_and(|value| !is_null(value) && (value.lenient_number() as i64) != 0);
            uuid_value(separator, host.uuid_counter)
        }
        "get" => {
            expect_args(&args, 1, 1, name)?;
            invoke_host(host, "Get", &args)
        }
        "post" => {
            expect_args(&args, 2, 5, name)?;
            invoke_host(host, "Post", &args)
        }
        "put" => {
            expect_args(&args, 2, 3, name)?;
            invoke_host(host, "Put", &args)
        }
        _ => Err(format!("unsupported function {name}")),
    }
}

fn bounded_push(out: &mut String, text: &str) -> Result<(), String> {
    if out.len().saturating_add(text.len()) > MAX_XFA_FORMCALC_STRING_BYTES {
        return Err(format!(
            "string value exceeds {MAX_XFA_FORMCALC_STRING_BYTES} bytes"
        ));
    }
    out.push_str(text);
    Ok(())
}

fn bounded_push_char(out: &mut String, ch: char) -> Result<(), String> {
    let mut buffer = [0u8; 4];
    bounded_push(out, ch.encode_utf8(&mut buffer))
}

#[derive(Clone, Copy)]
enum TextEncoding {
    Url,
    Html,
    Xml,
    Base64,
    Hex,
    Json,
}

fn text_encoding(value: Option<&Value>) -> Result<TextEncoding, String> {
    let Some(value) = value else {
        return Ok(TextEncoding::Url);
    };
    let raw = value.text()?.trim().to_ascii_lowercase();
    match raw.as_str() {
        "" | "url" => Ok(TextEncoding::Url),
        "html" => Ok(TextEncoding::Html),
        "xml" => Ok(TextEncoding::Xml),
        "base64" | "b64" => Ok(TextEncoding::Base64),
        "hex" => Ok(TextEncoding::Hex),
        "json" => Ok(TextEncoding::Json),
        other => Err(format!("unsupported FormCalc encoding {other:?}")),
    }
}

const HTML_ENTITIES: &[(u32, &str)] = &[
    (34, "quot"),
    (38, "amp"),
    (39, "apos"),
    (60, "lt"),
    (62, "gt"),
    (160, "nbsp"),
    (161, "iexcl"),
    (162, "cent"),
    (163, "pund"),
    (164, "current"),
    (165, "yen"),
    (166, "brvbar"),
    (167, "sect"),
    (168, "uml"),
    (169, "copy"),
    (170, "ordf"),
    (171, "laquo"),
    (172, "not"),
    (173, "shy"),
    (174, "reg"),
    (175, "macr"),
    (176, "deg"),
    (177, "plusmn"),
    (178, "sup2"),
    (179, "sup3"),
    (180, "acute"),
    (181, "micro"),
    (182, "para"),
    (183, "middot"),
    (184, "cedil"),
    (185, "sup1"),
    (186, "ordm"),
    (187, "raquo"),
    (188, "frac14"),
    (189, "frac12"),
    (190, "frac34"),
    (191, "iquest"),
    (192, "Agrave"),
    (193, "Aacute"),
    (194, "Acirc"),
    (195, "Atilde"),
    (196, "Auml"),
    (197, "Aring"),
    (198, "AElig"),
    (199, "Ccedil"),
    (200, "Egrave"),
    (201, "Eacute"),
    (202, "Ecirc"),
    (203, "Euml"),
    (204, "lgrave"),
    (205, "lacute"),
    (206, "lcirc"),
    (207, "luml"),
    (208, "ETH"),
    (209, "Ntilde"),
    (210, "Ograve"),
    (211, "Oacute"),
    (212, "Ocirc"),
    (213, "Otilde"),
    (214, "Ouml"),
    (215, "times"),
    (216, "Oslash"),
    (217, "Ugrave"),
    (218, "Uacute"),
    (219, "Ucirc"),
    (220, "Uuml"),
    (221, "Yacute"),
    (222, "THORN"),
    (223, "szlig"),
    (224, "agrave"),
    (225, "aacute"),
    (226, "acirc"),
    (227, "atilde"),
    (228, "auml"),
    (229, "aring"),
    (230, "aelig"),
    (231, "ccedil"),
    (232, "egrave"),
    (233, "eacute"),
    (234, "ecirc"),
    (235, "euml"),
    (236, "igrave"),
    (237, "iacute"),
    (238, "icirc"),
    (239, "iuml"),
    (240, "eth"),
    (241, "ntilde"),
    (242, "ograve"),
    (243, "oacute"),
    (244, "ocirc"),
    (245, "otilde"),
    (246, "ouml"),
    (247, "divide"),
    (248, "oslash"),
    (249, "ugrave"),
    (250, "uacute"),
    (251, "ucirc"),
    (252, "uuml"),
    (253, "yacute"),
    (254, "thorn"),
    (255, "yuml"),
    (338, "OElig"),
    (339, "oelig"),
    (352, "Scaron"),
    (353, "saron"),
    (376, "Yuml"),
    (402, "fnof"),
    (710, "circ"),
    (732, "tilde"),
    (913, "Alpha"),
    (914, "Beta"),
    (915, "Gamma"),
    (916, "Delta"),
    (917, "Epsilon"),
    (918, "Zeta"),
    (919, "Eta"),
    (920, "Theta"),
    (921, "lota"),
    (922, "Kappa"),
    (923, "Lambda"),
    (924, "Mu"),
    (925, "Nu"),
    (926, "Xi"),
    (927, "Omicron"),
    (928, "Pi"),
    (929, "Rho"),
    (931, "Sigma"),
    (932, "Tau"),
    (933, "Upsilon"),
    (934, "Phi"),
    (935, "Chi"),
    (936, "Psi"),
    (937, "Omega"),
    (945, "alpha"),
    (946, "beta"),
    (947, "gamma"),
    (948, "delta"),
    (949, "epsilon"),
    (950, "zeta"),
    (951, "eta"),
    (952, "theta"),
    (953, "iota"),
    (954, "kappa"),
    (955, "lambda"),
    (956, "mu"),
    (957, "nu"),
    (958, "xi"),
    (959, "omicron"),
    (960, "pi"),
    (961, "rho"),
    (962, "sigmaf"),
    (963, "sigma"),
    (964, "tau"),
    (965, "upsilon"),
    (966, "phi"),
    (967, "chi"),
    (968, "psi"),
    (969, "omega"),
    (977, "thetasym"),
    (978, "upsih"),
    (982, "piv"),
    (8194, "ensp"),
    (8195, "emsp"),
    (8201, "thinsp"),
    (8204, "zwnj"),
    (8205, "zwj"),
    (8206, "lrm"),
    (8207, "rlm"),
    (8211, "ndash"),
    (8212, "mdash"),
    (8216, "lsquo"),
    (8217, "rsquo"),
    (8218, "sbquo"),
    (8220, "ldquo"),
    (8221, "tdquo"),
    (8222, "bdquo"),
    (8224, "dagger"),
    (8225, "Dagger"),
    (8226, "bull"),
    (8230, "hellip"),
    (8240, "permil"),
    (8242, "prime"),
    (8249, "lsaquo"),
    (8250, "rsaquo"),
    (8254, "oline"),
    (8260, "frasl"),
    (8364, "euro"),
    (8465, "image"),
    (8472, "weierp"),
    (8476, "real"),
    (8482, "trade"),
    (8501, "alefsym"),
    (8592, "larr"),
    (8593, "uarr"),
    (8594, "rarr"),
    (8595, "darr"),
    (8596, "harr"),
    (8629, "crarr"),
    (8656, "lArr"),
    (8657, "uArr"),
    (8658, "rArr"),
    (8659, "dArr"),
    (8660, "hArr"),
    (8704, "forall"),
    (8706, "part"),
    (8707, "exist"),
    (8709, "empty"),
    (8711, "nabla"),
    (8712, "isin"),
    (8713, "notin"),
    (8715, "ni"),
    (8719, "prod"),
    (8721, "sum"),
    (8722, "minus"),
    (8727, "lowast"),
    (8730, "radic"),
    (8733, "prop"),
    (8734, "infin"),
    (8736, "ang"),
    (8743, "and"),
    (8744, "or"),
    (8745, "cap"),
    (8746, "cup"),
    (8747, "int"),
    (8756, "there4"),
    (8764, "sim"),
    (8773, "cong"),
    (8776, "asymp"),
    (8800, "ne"),
    (8801, "equiv"),
    (8804, "le"),
    (8805, "ge"),
    (8834, "sub"),
    (8835, "sup"),
    (8836, "nsub"),
    (8838, "sube"),
    (8839, "supe"),
    (8853, "oplus"),
    (8855, "otimes"),
    (8869, "perp"),
    (8901, "sdot"),
    (8968, "lceil"),
    (8969, "rceil"),
    (8970, "lfloor"),
    (8971, "rfloor"),
    (9001, "lang"),
    (9002, "rang"),
    (9674, "loz"),
    (9824, "spades"),
    (9827, "clubs"),
    (9829, "hearts"),
    (9830, "diams"),
];

fn html_entity_name(code: u32) -> Option<&'static str> {
    HTML_ENTITIES
        .binary_search_by_key(&code, |&(entity_code, _)| entity_code)
        .ok()
        .map(|index| HTML_ENTITIES[index].1)
}

fn html_entity_code(name: &str) -> Option<u32> {
    HTML_ENTITIES
        .iter()
        .find(|&&(_, entity_name)| entity_name == name)
        .map(|&(code, _)| code)
}

fn encode_hex(source: &str) -> Result<String, String> {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(source.len().saturating_mul(2));
    for byte in source.as_bytes() {
        bounded_push_char(&mut out, char::from(DIGITS[usize::from(byte >> 4)]))?;
        bounded_push_char(&mut out, char::from(DIGITS[usize::from(byte & 0x0f)]))?;
    }
    Ok(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_hex(source: &str) -> Result<String, String> {
    let bytes = source.as_bytes();
    if bytes.len() % 2 != 0 {
        return Err("Decode: hex input has an odd number of digits".to_string());
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let high = hex_digit(pair[0]).ok_or_else(|| "Decode: invalid hex digit".to_string())?;
        let low = hex_digit(pair[1]).ok_or_else(|| "Decode: invalid hex digit".to_string())?;
        out.push((high << 4) | low);
    }
    String::from_utf8(out).map_err(|_| "Decode: hex input is not valid UTF-8".to_string())
}

fn encode_base64(source: &str) -> Result<String, String> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = (u32::from(chunk[0]) << 16)
            | (u32::from(chunk.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        bounded_push_char(&mut out, char::from(TABLE[((group >> 18) & 63) as usize]))?;
        bounded_push_char(&mut out, char::from(TABLE[((group >> 12) & 63) as usize]))?;
        if chunk.len() > 1 {
            bounded_push_char(&mut out, char::from(TABLE[((group >> 6) & 63) as usize]))?;
        } else {
            bounded_push_char(&mut out, '=')?;
        }
        if chunk.len() > 2 {
            bounded_push_char(&mut out, char::from(TABLE[(group & 63) as usize]))?;
        } else {
            bounded_push_char(&mut out, '=')?;
        }
    }
    Ok(out)
}

fn base64_digit(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_base64(source: &str) -> Result<String, String> {
    let cleaned: Vec<u8> = source
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if cleaned.len() % 4 != 0 {
        return Err("Decode: base64 length must be a multiple of four".to_string());
    }
    let mut out = Vec::with_capacity(cleaned.len() / 4 * 3);
    for (index, chunk) in cleaned.chunks_exact(4).enumerate() {
        let last = index + 1 == cleaned.len() / 4;
        let pad = chunk.iter().filter(|byte| **byte == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return Err("Decode: invalid base64 padding".to_string());
        }
        let a = base64_digit(chunk[0]).ok_or_else(|| "Decode: invalid base64 byte".to_string())?;
        let b = base64_digit(chunk[1]).ok_or_else(|| "Decode: invalid base64 byte".to_string())?;
        let c = if chunk[2] == b'=' {
            0
        } else {
            base64_digit(chunk[2]).ok_or_else(|| "Decode: invalid base64 byte".to_string())?
        };
        let d = if chunk[3] == b'=' {
            0
        } else {
            base64_digit(chunk[3]).ok_or_else(|| "Decode: invalid base64 byte".to_string())?
        };
        if (chunk[2] == b'=' && chunk[3] != b'=') || (pad == 2 && chunk[2] != b'=') {
            return Err("Decode: invalid base64 padding".to_string());
        }
        let group =
            (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(c) << 6) | u32::from(d);
        out.push(((group >> 16) & 0xff) as u8);
        if chunk[2] != b'=' {
            out.push(((group >> 8) & 0xff) as u8);
        }
        if chunk[3] != b'=' {
            out.push((group & 0xff) as u8);
        }
    }
    String::from_utf8(out).map_err(|_| "Decode: base64 input is not valid UTF-8".to_string())
}

fn encode_url(source: &str) -> Result<String, String> {
    const UNSAFE: &[char] = &[
        ' ', '<', '>', '"', '#', '%', '{', '}', '|', '\\', '^', '~', '[', ']', '`',
    ];
    const RESERVED: &[char] = &[';', '/', '?', ':', '@', '=', '&'];
    let mut out = String::new();
    for ch in source.chars() {
        let code = ch as u32;
        let needs_escape = code <= 0x1f
            || (0x7f..=0xff).contains(&code)
            || UNSAFE.contains(&ch)
            || RESERVED.contains(&ch);
        if needs_escape && code <= 0xff {
            bounded_push(&mut out, &format!("%{code:02x}"))?;
        } else if !needs_escape && (0x20..=0x7e).contains(&code) {
            bounded_push_char(&mut out, ch)?;
        } else {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                for byte in unit.to_be_bytes() {
                    bounded_push(&mut out, &format!("%{byte:02x}"))?;
                }
            }
        }
    }
    Ok(out)
}

fn encode_html(source: &str) -> Result<String, String> {
    let mut out = String::new();
    for ch in source.chars() {
        let code = ch as u32;
        if let Some(name) = html_entity_name(code) {
            bounded_push(&mut out, &format!("&{name};"))?;
        } else if (0x20..=0x7e).contains(&code) {
            bounded_push_char(&mut out, ch)?;
        } else if code < 0x100 {
            bounded_push(&mut out, &format!("&#x{code:02x};"))?;
        } else if code < 0x1_0000 {
            bounded_push(&mut out, &format!("&#x{code:04x};"))?;
        }
    }
    Ok(out)
}

fn encode_xml(source: &str) -> Result<String, String> {
    let mut out = String::new();
    for ch in source.chars() {
        match ch {
            '"' => bounded_push(&mut out, "&quot;")?,
            '&' => bounded_push(&mut out, "&amp;")?,
            '\'' => bounded_push(&mut out, "&apos;")?,
            '<' => bounded_push(&mut out, "&lt;")?,
            '>' => bounded_push(&mut out, "&gt;")?,
            _ => {
                let code = ch as u32;
                if (0x20..=0x7e).contains(&code) {
                    bounded_push_char(&mut out, ch)?;
                } else if code < 0x100 {
                    bounded_push(&mut out, &format!("&#x{code:02x};"))?;
                } else if code < 0x1_0000 {
                    bounded_push(&mut out, &format!("&#x{code:04x};"))?;
                }
            }
        }
    }
    Ok(out)
}

fn encode_json(source: &str) -> Result<String, String> {
    let mut out = String::new();
    for ch in source.chars() {
        match ch {
            '"' => bounded_push(&mut out, "\\\"")?,
            '\\' => bounded_push(&mut out, "\\\\")?,
            '\u{08}' => bounded_push(&mut out, "\\b")?,
            '\u{0c}' => bounded_push(&mut out, "\\f")?,
            '\n' => bounded_push(&mut out, "\\n")?,
            '\r' => bounded_push(&mut out, "\\r")?,
            '\t' => bounded_push(&mut out, "\\t")?,
            other if (other as u32) < 0x20 => {
                bounded_push(&mut out, &format!("\\u{:04x}", other as u32))?;
            }
            other => bounded_push_char(&mut out, other)?,
        }
    }
    Ok(out)
}

fn decode_json(source: &str) -> Result<String, String> {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::new();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch != '\\' {
            bounded_push_char(&mut out, ch)?;
            index += 1;
            continue;
        }
        index += 1;
        if index >= chars.len() {
            break;
        }
        let escape = chars[index];
        index += 1;
        match escape {
            '"' => bounded_push_char(&mut out, '"')?,
            '\\' => bounded_push_char(&mut out, '\\')?,
            '/' => bounded_push_char(&mut out, '/')?,
            'b' => bounded_push_char(&mut out, '\u{08}')?,
            'f' => bounded_push_char(&mut out, '\u{0c}')?,
            'n' => bounded_push_char(&mut out, '\n')?,
            'r' => bounded_push_char(&mut out, '\r')?,
            't' => bounded_push_char(&mut out, '\t')?,
            'u' => {
                let Some(unit) = decode_hex_unit(&chars, &mut index) else {
                    break;
                };
                let code = if (0xd800..=0xdbff).contains(&unit)
                    && chars.get(index) == Some(&'\\')
                    && chars.get(index + 1) == Some(&'u')
                {
                    let mut next_index = index + 2;
                    let Some(low) = decode_hex_unit(&chars, &mut next_index) else {
                        break;
                    };
                    if (0xdc00..=0xdfff).contains(&low) {
                        index = next_index;
                        0x10000 + ((u32::from(unit) - 0xd800) << 10)
                            + (u32::from(low) - 0xdc00)
                    } else {
                        break;
                    }
                } else {
                    u32::from(unit)
                };
                let Some(decoded) = char::from_u32(code) else {
                    break;
                };
                bounded_push_char(&mut out, decoded)?;
            }
            other => bounded_push_char(&mut out, other)?,
        }
    }
    Ok(out)
}

fn decode_hex_unit(chars: &[char], index: &mut usize) -> Option<u16> {
    if *index + 4 > chars.len() {
        return None;
    }
    let mut unit = 0u16;
    for offset in 0..4 {
        let digit = chars[*index + offset].to_digit(16)?;
        unit = (unit << 4) | digit as u16;
    }
    *index += 4;
    Some(unit)
}

fn decode_url(source: &str) -> Result<String, String> {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::new();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch != '%' {
            bounded_push_char(&mut out, ch)?;
            index += 1;
            continue;
        }
        if index + 2 >= chars.len() {
            return Ok(String::new());
        }
        let Some(high) = chars[index + 1].to_digit(16) else {
            return Ok(String::new());
        };
        let Some(low) = chars[index + 2].to_digit(16) else {
            return Ok(String::new());
        };
        let Some(decoded) = char::from_u32(high * 16 + low) else {
            return Ok(String::new());
        };
        bounded_push_char(&mut out, decoded)?;
        index += 3;
    }
    Ok(out)
}

fn decode_markup(source: &str, html: bool) -> Result<String, String> {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::new();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch != '&' {
            bounded_push_char(&mut out, ch)?;
            index += 1;
            continue;
        }
        index += 1;
        if index >= chars.len() {
            break;
        }
        if chars[index] == '#' {
            index += 1;
            if index >= chars.len() {
                break;
            }
            let hex = if chars[index] == 'x' || chars[index] == 'X' {
                index += 1;
                if index >= chars.len() {
                    break;
                }
                true
            } else if chars[index].is_ascii_digit() {
                false
            } else {
                return Ok(String::new());
            };
            let radix = if hex { 16 } else { 10 };
            let mut code = 0u32;
            let mut digits = 0usize;
            while index < chars.len() && chars[index] != ';' {
                let Some(digit) = chars[index].to_digit(radix) else {
                    return Ok(String::new());
                };
                code = code.saturating_mul(radix).saturating_add(digit);
                digits += 1;
                index += 1;
            }
            if index < chars.len() && chars[index] == ';' {
                index += 1;
            }
            if digits > 0 {
                if let Some(decoded) = char::from_u32(code) {
                    bounded_push_char(&mut out, decoded)?;
                }
            }
            continue;
        }
        let mut name = String::new();
        let mut name_count = 0usize;
        while index < chars.len() && chars[index] != ';' {
            if name_count < 8 {
                name.push(chars[index]);
                name_count += 1;
            }
            index += 1;
        }
        if index < chars.len() && chars[index] == ';' {
            index += 1;
        }
        let decoded = if html {
            html_entity_code(&name).and_then(char::from_u32)
        } else {
            match name.as_str() {
                "quot" => Some('"'),
                "amp" => Some('&'),
                "apos" => Some('\''),
                "lt" => Some('<'),
                "gt" => Some('>'),
                _ => None,
            }
        };
        if let Some(decoded) = decoded {
            bounded_push_char(&mut out, decoded)?;
        }
    }
    Ok(out)
}

fn unit_type(raw: &str) -> Result<Value, String> {
    if raw.is_empty() {
        return Ok(Value::Text(String::new()));
    }
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Start,
        Invalid,
        HaveDigit,
        HaveDigitWhite,
        IsCm,
        IsMm,
        IsPt,
        IsMp,
        IsIn,
    }
    let is_number = |ch: char| ch.is_ascii_digit() || ch == '-' || ch == '.';
    let lower = raw.to_ascii_lowercase();
    let chars: Vec<char> = lower.chars().collect();
    let len = chars.len();
    let mut index = 0usize;
    while index < len && chars[index].is_whitespace() {
        index += 1;
    }
    let mut state = State::Start;
    while index < len {
        let ch = chars[index];
        if ch.is_whitespace() {
            if state != State::HaveDigit && state != State::HaveDigitWhite {
                state = State::IsIn;
                break;
            }
            state = State::HaveDigitWhite;
        } else if is_number(ch) {
            if state == State::HaveDigitWhite {
                state = State::IsIn;
                break;
            }
            state = State::HaveDigit;
        } else if (ch == 'c' || ch == 'p') && index + 1 < len {
            let next = chars[index + 1];
            if matches!(
                state,
                State::Start | State::HaveDigit | State::HaveDigitWhite
            ) && !is_number(next)
            {
                state = if ch == 'c' { State::IsCm } else { State::IsPt };
                break;
            }
            state = State::Invalid;
        } else if ch == 'm' && index + 1 < len {
            let next = chars[index + 1];
            if matches!(
                state,
                State::Start | State::HaveDigit | State::HaveDigitWhite
            ) && !is_number(next)
            {
                state = State::IsMm;
                if next == 'p'
                    || (index + 5 < len
                        && chars[index + 1] == 'i'
                        && chars[index + 2] == 'l'
                        && chars[index + 3] == 'l'
                        && chars[index + 4] == 'i'
                        && chars[index + 5] == 'p')
                {
                    state = State::IsMp;
                }
                break;
            }
            state = State::Invalid;
        } else {
            state = State::Invalid;
        }
        index += 1;
    }
    let unit = match state {
        State::IsCm => "cm",
        State::IsMm => "mm",
        State::IsPt => "pt",
        State::IsMp => "mp",
        _ => "in",
    };
    Ok(Value::Text(unit.to_string()))
}

fn unit_value(source: &str, target: Option<&str>) -> Result<Value, String> {
    let chars: Vec<char> = source.chars().collect();
    let len = chars.len();
    let is_number = |ch: char| ch.is_ascii_digit() || ch == '-' || ch == '.';
    let mut index = 0usize;
    while index < len && chars[index].is_whitespace() {
        index += 1;
    }
    let number_start = index;
    while index < len && is_number(chars[index]) {
        index += 1;
    }
    let number: f64 = chars[number_start..index]
        .iter()
        .collect::<String>()
        .parse()
        .ok()
        .filter(|value: &f64| value.is_finite())
        .unwrap_or(0.0);
    while index < len && chars[index].is_whitespace() {
        index += 1;
    }
    let unit_start = index;
    while index < len && !chars[index].is_whitespace() {
        index += 1;
    }
    let first_unit = chars[unit_start..index]
        .iter()
        .collect::<String>()
        .to_ascii_lowercase();
    let unit = if let Some(target) = target {
        let target_chars: Vec<char> = target.chars().collect();
        let mut position = 0usize;
        while position < target_chars.len() && target_chars[position].is_whitespace() {
            position += 1;
        }
        while position < target_chars.len()
            && (target_chars[position].is_ascii_digit() || target_chars[position] == '.')
        {
            position += 1;
        }
        while position < target_chars.len() && target_chars[position].is_whitespace() {
            position += 1;
        }
        let start = position;
        while position < target_chars.len() && !target_chars[position].is_whitespace() {
            position += 1;
        }
        target_chars[start..position]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase()
    } else {
        first_unit.clone()
    };
    let per_inch = |unit: &str| -> f64 {
        match unit {
            "in" | "inch" | "inches" => 1.0,
            "mm" | "millimeter" | "millimeters" => 25.4,
            "cm" | "centimeter" | "centimeters" => 2.54,
            "pt" | "point" | "points" => 72.0,
            "mp" | "millipoint" | "millipoints" => 72_000.0,
            "pc" | "pica" | "picas" => 6.0,
            _ => 1.0,
        }
    };
    let result = number / per_inch(&first_unit) * per_inch(&unit);
    if !result.is_finite() {
        return Err("UnitValue: non-finite result".to_string());
    }
    Ok(Value::Number(result))
}

fn uuid_value(separator: bool, counter: &mut u64) -> Result<Value, String> {
    *counter = counter.wrapping_add(1);
    let mut state = counter
        .wrapping_mul(0xBF58_476D_1CE4_E5B9)
        .rotate_left(17)
        ^ 0x94D0_49BB_1331_11EB;
    if state == 0 {
        state = 0x9E37_79B9_7F4A_7C15;
    }
    let mut data = [0u8; 16];
    for byte in &mut data {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let value = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        *byte = (value >> 56) as u8;
    }
    data[6] = (data[6] & 0x0f) | 0x40;
    data[8] = (data[8] & 0x3f) | 0x80;
    let mut out = String::new();
    for (index, byte) in data.iter().enumerate() {
        if separator && matches!(index, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push_str(&format!("{byte:02X}"));
    }
    Ok(Value::Text(check_len(out)?))
}

fn split_pattern_alternatives(pattern: &str) -> Vec<&str> {
    let mut alternatives = Vec::new();
    let mut start = 0usize;
    let mut quoted = false;
    let mut depth = 0usize;
    for (index, ch) in pattern.char_indices() {
        if ch == '\'' {
            quoted = !quoted;
            continue;
        }
        if quoted {
            continue;
        }
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            '|' if depth == 0 => {
                alternatives.push(&pattern[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    alternatives.push(&pattern[start..]);
    alternatives
}

fn parse_formatted(pattern: &str, value: &str, host_offset: i32) -> Result<Value, String> {
    let alternatives = split_pattern_alternatives(pattern);
    if alternatives.len() > 1 {
        let mut last_error = None;
        for alternative in alternatives {
            match parse_formatted_single(alternative, value, host_offset) {
                Ok(Value::Text(text)) if text.is_empty() => {}
                Ok(value) => return Ok(value),
                Err(error) => last_error = Some(error),
            }
        }
        return match last_error {
            Some(error) => Err(error),
            None => Ok(Value::Text(String::new())),
        };
    }
    parse_formatted_single(pattern, value, host_offset)
}

fn parse_formatted_single(
    pattern: &str,
    value: &str,
    host_offset: i32,
) -> Result<Value, String> {
    for (prefix, kind) in [
        ("datetime{", "datetime"),
        ("date{", "date"),
        ("time{", "time"),
        ("num{", "num"),
        ("text{", "text"),
    ] {
        if pattern.starts_with(prefix) && pattern.ends_with('}') {
            let inner = &pattern[prefix.len()..pattern.len() - 1];
            if kind == "text" {
                return Ok(Value::Text(check_string(value.to_string())?));
            }
            let mut last_error = None;
            for alternative in split_pattern_alternatives(inner) {
                let parsed = match kind {
                    "num" => parse_numeric_pattern(alternative, value),
                    "date" => parse_date_result(alternative, value),
                    "time" => parse_time_result(alternative, value, host_offset),
                    "datetime" => parse_datetime_result(alternative, value, host_offset),
                    _ => unreachable!(),
                };
                match parsed {
                    Ok(Value::Text(text)) if text.is_empty() => {}
                    Ok(value) => return Ok(value),
                    Err(error) => last_error = Some(error),
                }
            }
            return match last_error {
                Some(error) => Err(error),
                None => Ok(Value::Text(String::new())),
            };
        }
    }
    if pattern.is_empty() {
        return match parse_numeric_value(value) {
            Some(number) => numeric_value(number),
            None => Ok(Value::Text(check_string(value.to_string())?)),
        };
    }
    let datetime_like = pattern.contains('T')
        && pattern
            .chars()
            .any(|ch| matches!(ch, 'Y' | 'D'))
        && pattern
            .chars()
            .any(|ch| matches!(ch, 'H' | 'h' | 'K' | 'k'))
        && !pattern.contains('9')
        && !pattern.contains('$');
    if datetime_like {
        return parse_datetime_result(pattern, value, host_offset);
    }
    let time_like = pattern
        .chars()
        .any(|ch| matches!(ch, 'H' | 'h' | 'K' | 'k'))
        && !pattern.contains('9')
        && !pattern.contains('$');
    if time_like {
        return parse_time_result(pattern, value, host_offset);
    }
    let date_like = pattern
        .chars()
        .any(|ch| matches!(ch, 'Y' | 'D') || (ch == 'M' && pattern.matches('M').count() > 1))
        && !pattern.contains('9')
        && !pattern.contains('$');
    if date_like {
        return parse_date_result(pattern, value);
    }
    parse_numeric_pattern(pattern, value)
}

fn parse_numeric_pattern(pattern: &str, value: &str) -> Result<Value, String> {
    match parse_numeric_value_with_decimal(value, pattern_decimal_separator(pattern)) {
        Some(number) => {
            let scaled = if pattern.contains('%') {
                number / 100.0
            } else {
                number
            };
            numeric_value(scaled)
        }
        None => Ok(Value::Text(String::new())),
    }
}

fn pattern_decimal_separator(pattern: &str) -> Option<char> {
    let mut last_dot = None;
    let mut last_comma = None;
    let mut comma_count = 0usize;
    let mut in_quote = false;
    for (index, ch) in pattern.char_indices() {
        if ch == '\'' {
            in_quote = !in_quote;
            continue;
        }
        if in_quote {
            continue;
        }
        match ch {
            '.' => last_dot = Some(index),
            ',' => {
                last_comma = Some(index);
                comma_count += 1;
            }
            _ => {}
        }
    }
    match (last_dot, last_comma) {
        (Some(dot), Some(comma)) => Some(if comma > dot { ',' } else { '.' }),
        (Some(_), None) => Some('.'),
        (None, Some(comma)) => {
            if comma_count == 1 {
                let after = &pattern[comma + 1..];
                let digits = after
                    .chars()
                    .filter(|ch| matches!(ch, '0' | '9' | '#'))
                    .count();
                if (1..=2).contains(&digits) {
                    return Some(',');
                }
            }
            None
        }
        (None, None) => None,
    }
}

fn parse_date_result(pattern: &str, value: &str) -> Result<Value, String> {
    let serial = date_to_serial(value, Some(pattern));
    if serial < 1 || serial > max_date_serial() {
        return Ok(Value::Text(String::new()));
    }
    let (year, month, day) = serial_to_date(serial);
    Ok(Value::Text(format!("{year:04}-{month:02}-{day:02}")))
}

fn parse_time_result(pattern: &str, value: &str, host_offset: i32) -> Result<Value, String> {
    let Some((millis, zone)) = parse_time_clock_with_pattern(value, pattern) else {
        return Ok(Value::Text(String::new()));
    };
    let millis = apply_parse_zone(millis, zone, host_offset);
    Ok(Value::Text(format_time("HH:MM:SS", millis, 0)?))
}

fn parse_datetime_result(
    pattern: &str,
    value: &str,
    host_offset: i32,
) -> Result<Value, String> {
    let Some((date_pattern, time_pattern)) = pattern.split_once('T') else {
        return Ok(Value::Text(String::new()));
    };
    if date_pattern.is_empty() || time_pattern.is_empty() {
        return Ok(Value::Text(String::new()));
    }
    let Some((date_value, time_value)) = value.split_once('T') else {
        return Ok(Value::Text(String::new()));
    };
    let serial = date_to_serial(date_value, Some(date_pattern));
    let Some((millis, zone)) = parse_time_clock_with_pattern(time_value, time_pattern) else {
        return Ok(Value::Text(String::new()));
    };
    let millis = apply_parse_zone(millis, zone, host_offset);
    if serial < 1 || serial > max_date_serial() {
        return Ok(Value::Text(String::new()));
    }
    let (year, month, day) = serial_to_date(serial);
    Ok(Value::Text(format!(
        "{year:04}-{month:02}-{day:02}T{}",
        format_time("HH:MM:SS", millis, 0)?
    )))
}

fn apply_parse_zone(wall: i64, zone: Option<i64>, host_offset: i32) -> i64 {
    let local = match zone {
        Some(zone_offset) => wall
            .saturating_sub(zone_offset.saturating_mul(60_000))
            .saturating_add(timezone_offset_millis(host_offset)),
        None => wall,
    };
    local.rem_euclid(DAY_MILLIS)
}

fn parse_numeric_result(value: &str) -> Result<Value, String> {
    match parse_numeric_value(value) {
        Some(number) => numeric_value(number),
        None => Ok(Value::Text(String::new())),
    }
}

fn parse_numeric_value(value: &str) -> Option<f64> {
    parse_numeric_value_with_decimal(value, None)
}

fn parse_numeric_value_with_decimal(value: &str, decimal_pattern: Option<char>) -> Option<f64> {
    let trimmed = value.trim();
    let parenthesized = parenthesized_negative(trimmed);
    let decimal = decimal_pattern.unwrap_or('.');
    let grouping = if decimal == ',' { '.' } else { ',' };
    let chars: Vec<char> = trimmed.chars().collect();
    let mut index = 0usize;
    let mut negative = parenthesized;
    while index < chars.len() {
        let ch = chars[index];
        if ch.is_ascii_digit() || ch == decimal {
            break;
        }
        if ch == '-' {
            negative = true;
        }
        index += 1;
    }
    if index >= chars.len() {
        return None;
    }
    let mut cleaned = String::new();
    if negative {
        cleaned.push('-');
    }
    let mut seen_digit = false;
    let mut seen_decimal = false;
    let mut seen_exponent = false;
    while index < chars.len() {
        let ch = chars[index];
        if ch.is_ascii_digit() {
            seen_digit = true;
            cleaned.push(ch);
        } else if ch == grouping {
        } else if ch == decimal && !seen_decimal && !seen_exponent {
            seen_decimal = true;
            cleaned.push('.');
        } else if (ch == '-' || ch == '+')
            && seen_exponent
            && matches!(cleaned.chars().last(), Some('e') | Some('E'))
        {
            cleaned.push(ch);
        } else if (ch == 'e' || ch == 'E') && seen_digit && !seen_exponent {
            seen_exponent = true;
            cleaned.push('e');
            if index + 1 < chars.len() && matches!(chars[index + 1], '+' | '-') {
                index += 1;
                cleaned.push(chars[index]);
            }
        } else {
            break;
        }
        index += 1;
    }
    if !seen_digit {
        return None;
    }
    let number: f64 = cleaned.parse().ok()?;
    number.is_finite().then_some(number)
}

fn parenthesized_negative(value: &str) -> bool {
    let Some(open) = value.find('(') else {
        return false;
    };
    let Some(close) = value.rfind(')') else {
        return false;
    };
    if open >= close {
        return false;
    }
    let inside = &value[open + 1..close];
    let before = &value[..open];
    let after = &value[close + 1..];
    inside.chars().any(|ch| ch.is_ascii_digit())
        && !before.chars().any(|ch| ch.is_alphanumeric())
        && !after.chars().any(|ch| ch.is_ascii_digit())
}

fn numeric_value(value: f64) -> Result<Value, String> {
    if !value.is_finite() {
        return Err("non-finite arithmetic result".to_string());
    }
    Ok(Value::Number(value))
}

fn finance_result(value: f64, name: &str) -> Result<Value, String> {
    if !value.is_finite() {
        return Err(format!("{name}: non-finite result"));
    }
    Ok(Value::Number(value))
}

fn validated_periods(value: &Value, name: &str) -> Result<usize, String> {
    let raw = number(value);
    if !raw.is_finite() {
        return Err(format!("{name}: non-finite period count"));
    }
    let periods = raw.trunc();
    if periods < 1.0 || periods > MAX_FINANCE_PERIODS as f64 {
        return Err(format!(
            "{name}: period count must be between 1 and {MAX_FINANCE_PERIODS}"
        ));
    }
    Ok(periods as usize)
}

fn bounded_month(value: &Value, name: &str, argument: &str) -> Result<usize, String> {
    let raw = number(value);
    if !raw.is_finite() {
        return Err(format!("{name}: non-finite {argument}"));
    }
    let months = raw.trunc();
    if months < 0.0 || months > MAX_FINANCE_PERIODS as f64 {
        return Err(format!(
            "{name}: {argument} must be between 0 and {MAX_FINANCE_PERIODS}"
        ));
    }
    Ok(months as usize)
}

fn collect_npv_values(value: &Value, out: &mut Vec<Value>) -> Result<(), String> {
    match value {
        Value::Series(values) => {
            for item in values {
                collect_npv_values(item, out)?;
            }
            Ok(())
        }
        Value::Null => Ok(()),
        other => {
            if !other.lenient_number().is_finite() {
                return Err("NPV: non-finite cash flow".to_string());
            }
            out.push(other.clone());
            Ok(())
        }
    }
}

fn invoke_host(
    host: &mut BuiltinHost<'_, '_>,
    function: &str,
    args: &[Value],
) -> Result<Value, String> {
    if args.iter().any(is_null) {
        return Ok(Value::Null);
    }
    let mut texts = Vec::with_capacity(args.len());
    let mut total = 0usize;
    for arg in args {
        let piece = arg.text()?;
        total = total.saturating_add(piece.len());
        if total > MAX_XFA_FORMCALC_HOST_ARGS_BYTES {
            return Err(format!(
                "{function}: arguments exceed {MAX_XFA_FORMCALC_HOST_ARGS_BYTES} bytes"
            ));
        }
        texts.push(piece);
    }
    let calls = host.calls.saturating_add(1);
    *host.calls = calls;
    if calls > MAX_XFA_FORMCALC_HOST_CALLS {
        return Err(format!(
            "script exceeds {MAX_XFA_FORMCALC_HOST_CALLS} FormCalc host calls"
        ));
    }
    let output = (host.call)(function, &texts)?;
    Ok(Value::Text(check_string(output)?))
}

fn max_date_serial() -> i64 {
    serial_from_ymd(9999, 12, 31)
}

/// Default UTC clock for FormCalc `Date()`/`Time()`.
///
/// Native targets read the wall clock (no network); wasm targets without a
/// clock import fall back to the fixed Unix epoch so nothing panics.
pub(crate) fn default_clock() -> XfaFormCalcClock {
    #[cfg(target_arch = "wasm32")]
    {
        return XfaFormCalcClock {
            date_serial: 25_568,
            time_millis: 0,
        };
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Ok(duration) = SystemTime::now().duration_since(UNIX_EPOCH) {
            let seconds = duration.as_secs().min(i64::MAX as u64) as i64;
            let days = seconds.div_euclid(86_400);
            let day_seconds = seconds.rem_euclid(86_400);
            let time_millis = day_seconds
                .saturating_mul(1000)
                .saturating_add(i64::from(duration.subsec_millis()));
            let (year, month, day) = civil_from_days(days);
            let date_serial = serial_from_ymd(year, month, day);
            if date_serial >= 1 {
                return XfaFormCalcClock {
                    date_serial,
                    time_millis: time_millis.rem_euclid(86_400_000),
                };
            }
        }
        XfaFormCalcClock {
            date_serial: 25_568,
            time_millis: 0,
        }
    }
}

fn loose_equal(left: &Value, right: &Value) -> bool {
    let left_text = left.text().unwrap_or_default();
    let right_text = right.text().unwrap_or_default();
    if let (Some(a), Some(b)) = (left.maybe_number(), right.maybe_number()) {
        (a - b).abs() <= f64::EPSILON * a.abs().max(b.abs()).max(1.0)
    } else {
        left_text == right_text
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * adjusted_month + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m, d)
}

pub(crate) fn serial_from_ymd(year: i64, month: i64, day: i64) -> i64 {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return 0;
    }
    let days_in_month = days_in_month(year, month);
    if day > days_in_month || year < 1900 || year > 9999 {
        return 0;
    }
    days_from_civil(year, month, day) - days_from_civil(1900, 1, 1) + 1
}

fn serial_to_date(serial: i64) -> (i64, i64, i64) {
    civil_from_days(days_from_civil(1900, 1, 1) + serial - 1)
}

fn leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn month_names(locale: &str, abbreviated: bool) -> ([&'static str; 12], [&'static str; 12]) {
    let lower = locale.to_ascii_lowercase();
    if lower.starts_with("fr") {
        let short = [
            "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.",
            "nov.", "déc.",
        ];
        if abbreviated {
            (short, short)
        } else {
            (
                [
                    "janvier",
                    "février",
                    "mars",
                    "avril",
                    "mai",
                    "juin",
                    "juillet",
                    "août",
                    "septembre",
                    "octobre",
                    "novembre",
                    "décembre",
                ],
                short,
            )
        }
    } else if lower.starts_with("de") {
        if abbreviated {
            (
                [
                    "Jan", "Feb", "Mrz", "Apr", "Mai", "Jun", "Jul", "Aug", "Sep", "Okt", "Nov",
                    "Dez",
                ],
                [
                    "Jan", "Feb", "Mrz", "Apr", "Mai", "Jun", "Jul", "Aug", "Sep", "Okt", "Nov",
                    "Dez",
                ],
            )
        } else {
            (
                [
                    "Januar",
                    "Februar",
                    "März",
                    "April",
                    "Mai",
                    "Juni",
                    "Juli",
                    "August",
                    "September",
                    "Oktober",
                    "November",
                    "Dezember",
                ],
                [
                    "Jan", "Feb", "Mrz", "Apr", "Mai", "Jun", "Jul", "Aug", "Sep", "Okt", "Nov",
                    "Dez",
                ],
            )
        }
    } else if lower.starts_with("es") {
        let short = [
            "ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic",
        ];
        if abbreviated {
            (short, short)
        } else {
            (
                [
                    "enero", "febrero", "marzo", "abril", "mayo", "junio", "julio", "agosto",
                    "septiembre", "octubre", "noviembre", "diciembre",
                ],
                short,
            )
        }
    } else if lower.starts_with("it") {
        let short = [
            "gen", "feb", "mar", "apr", "mag", "giu", "lug", "ago", "set", "ott", "nov", "dic",
        ];
        if abbreviated {
            (short, short)
        } else {
            (
                [
                    "gennaio", "febbraio", "marzo", "aprile", "maggio", "giugno", "luglio",
                    "agosto", "settembre", "ottobre", "novembre", "dicembre",
                ],
                short,
            )
        }
    } else if lower.starts_with("pt") {
        let short = [
            "jan", "fev", "mar", "abr", "mai", "jun", "jul", "ago", "set", "out", "nov", "dez",
        ];
        if abbreviated {
            (short, short)
        } else {
            (
                [
                    "janeiro", "fevereiro", "março", "abril", "maio", "junho", "julho", "agosto",
                    "setembro", "outubro", "novembro", "dezembro",
                ],
                short,
            )
        }
    } else if lower.starts_with("nl") {
        let short = [
            "jan", "feb", "mrt", "apr", "mei", "jun", "jul", "aug", "sep", "okt", "nov", "dec",
        ];
        if abbreviated {
            (short, short)
        } else {
            (
                [
                    "januari", "februari", "maart", "april", "mei", "juni", "juli", "augustus",
                    "september", "oktober", "november", "december",
                ],
                short,
            )
        }
    } else if abbreviated {
        (
            [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ],
            [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ],
        )
    } else {
        (
            [
                "January",
                "February",
                "March",
                "April",
                "May",
                "June",
                "July",
                "August",
                "September",
                "October",
                "November",
                "December",
            ],
            [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ],
        )
    }
}

fn normalized_name(text: &str) -> String {
    text.trim_end_matches('.').to_lowercase()
}

fn matches_month_name(lower: &str, name: &str) -> bool {
    let name = normalized_name(name);
    if lower == name {
        return true;
    }
    let chars: Vec<char> = name.chars().collect();
    let lower_len = lower.chars().count();
    [3usize, 4].iter().any(|length| {
        *length == lower_len
            && *length <= chars.len()
            && lower == chars[..*length].iter().collect::<String>()
    })
}

fn weekday_names(locale: &str, abbreviated: bool) -> ([&'static str; 7], [&'static str; 7]) {
    let lower = locale.to_ascii_lowercase();
    if lower.starts_with("fr") {
        let short = ["dim.", "lun.", "mar.", "mer.", "jeu.", "ven.", "sam."];
        if abbreviated {
            (short, short)
        } else {
            (
                [
                    "dimanche", "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi",
                ],
                short,
            )
        }
    } else if lower.starts_with("de") {
        if abbreviated {
            (
                ["So", "Mo", "Di", "Mi", "Do", "Fr", "Sa"],
                ["So", "Mo", "Di", "Mi", "Do", "Fr", "Sa"],
            )
        } else {
            (
                [
                    "Sonntag", "Montag", "Dienstag", "Mittwoch", "Donnerstag", "Freitag",
                    "Samstag",
                ],
                ["So", "Mo", "Di", "Mi", "Do", "Fr", "Sa"],
            )
        }
    } else if lower.starts_with("es") {
        let short = ["dom", "lun", "mar", "mié", "jue", "vie", "sáb"];
        if abbreviated {
            (short, short)
        } else {
            (
                [
                    "domingo", "lunes", "martes", "miércoles", "jueves", "viernes", "sábado",
                ],
                short,
            )
        }
    } else if lower.starts_with("it") {
        let short = ["dom", "lun", "mar", "mer", "gio", "ven", "sab"];
        if abbreviated {
            (short, short)
        } else {
            (
                [
                    "domenica", "lunedì", "martedì", "mercoledì", "giovedì", "venerdì", "sabato",
                ],
                short,
            )
        }
    } else if lower.starts_with("pt") {
        let short = ["dom", "seg", "ter", "qua", "qui", "sex", "sáb"];
        if abbreviated {
            (short, short)
        } else {
            (
                [
                    "domingo",
                    "segunda-feira",
                    "terça-feira",
                    "quarta-feira",
                    "quinta-feira",
                    "sexta-feira",
                    "sábado",
                ],
                short,
            )
        }
    } else if lower.starts_with("nl") {
        let short = ["zo", "ma", "di", "wo", "do", "vr", "za"];
        if abbreviated {
            (short, short)
        } else {
            (
                [
                    "zondag", "maandag", "dinsdag", "woensdag", "donderdag", "vrijdag", "zaterdag",
                ],
                short,
            )
        }
    } else if abbreviated {
        (
            ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"],
            ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"],
        )
    } else {
        (
            [
                "Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday",
            ],
            ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"],
        )
    }
}

fn weekday_from_name(text: &str) -> Option<i64> {
    let lower = normalized_name(text);
    for locale in ["en_US", "de_DE", "fr_FR", "es_ES", "it_IT", "pt_BR", "nl_NL"] {
        let (full, abbreviated) = weekday_names(locale, false);
        for names in [&full, &abbreviated] {
            for (index, name) in names.iter().enumerate() {
                if normalized_name(name) == lower {
                    return Some(index as i64);
                }
            }
        }
    }
    None
}

fn month_from_name(text: &str) -> Option<i64> {
    let lower = normalized_name(text);
    for locale in ["en_US", "de_DE", "fr_FR", "es_ES", "it_IT", "pt_BR", "nl_NL"] {
        let (full, abbreviated) = month_names(locale, false);
        for names in [&full, &abbreviated] {
            for (index, name) in names.iter().enumerate() {
                if matches_month_name(&lower, name) {
                    return Some(index as i64 + 1);
                }
            }
        }
    }
    if lower == "mär" {
        return Some(3);
    }
    None
}

fn iso_date_to_serial(source: &str) -> i64 {
    let source = source.trim();
    let date = source.split('T').next().unwrap_or(source);
    let digits: String = date.chars().filter(|ch| ch.is_ascii_digit()).collect();
    if date.contains('-') {
        let parts: Vec<&str> = date.split('-').collect();
        if parts.len() < 2 {
            return 0;
        }
        let year = parts[0].parse::<i64>().unwrap_or(0);
        let month = if parts.len() > 1 {
            parts[1].parse::<i64>().unwrap_or(1)
        } else {
            1
        };
        let day = if parts.len() > 2 {
            parts[2].parse::<i64>().unwrap_or(1)
        } else {
            1
        };
        return serial_from_ymd(year, month, day);
    }
    if digits.len() == 4 {
        return serial_from_ymd(digits.parse().unwrap_or(0), 1, 1);
    }
    if digits.len() == 6 {
        let year = digits[..4].parse().unwrap_or(0);
        let month = digits[4..].parse().unwrap_or(0);
        return serial_from_ymd(year, month, 1);
    }
    if digits.len() >= 8 {
        let year = digits[..4].parse().unwrap_or(0);
        let month = digits[4..6].parse().unwrap_or(0);
        let day = digits[6..8].parse().unwrap_or(0);
        return serial_from_ymd(year, month, day);
    }
    0
}

struct DatePatternToken<'a> {
    literal: bool,
    text: &'a str,
}

fn pattern_tokens(pattern: &str) -> Vec<DatePatternToken<'_>> {
    let mut tokens = Vec::new();
    let chars: Vec<(usize, char)> = pattern.char_indices().collect();
    let mut index = 0usize;
    while index < chars.len() {
        let (start, ch) = chars[index];
        if ch == '\'' {
            let mut end = pattern.len();
            for &(position, next) in &chars[index + 1..] {
                if next == '\'' {
                    end = position;
                    break;
                }
            }
            let text = &pattern[start + 1..end];
            tokens.push(DatePatternToken {
                literal: true,
                text,
            });
            while index < chars.len() && chars[index].0 <= end {
                index += 1;
            }
            continue;
        }
        let mut next = index + 1;
        while next < chars.len() && chars[next].1 == ch && ch.is_ascii_alphabetic() {
            next += 1;
        }
        let end = chars
            .get(next)
            .map(|(position, _)| *position)
            .unwrap_or(pattern.len());
        let text = &pattern[start..end];
        tokens.push(DatePatternToken {
            literal: !ch.is_ascii_alphabetic(),
            text,
        });
        index = next;
    }
    tokens
}

fn date_to_serial(source: &str, format: Option<&str>) -> i64 {
    let Some(format) = format else {
        let compact = iso_date_to_serial(source);
        if compact != 0 {
            return compact;
        }
        for pattern in [
            "MM/DD/YYYY",
            "D/M/YYYY",
            "YYYY-MM-DD",
            "DD-MMM-YYYY",
            "MMM D, YYYY",
            "DD MMM YYYY",
        ] {
            if let Some(serial) = parse_date_with_pattern(source, pattern) {
                if serial != 0 {
                    return serial;
                }
            }
        }
        return 0;
    };
    parse_date_with_pattern(source, format).unwrap_or(0)
}

fn parse_date_with_pattern(source: &str, pattern: &str) -> Option<i64> {
    let source = source.trim();
    let tokens = pattern_tokens(pattern);
    let source_chars: Vec<char> = source.chars().collect();
    let mut cursor = 0usize;
    let mut year = 0i64;
    let mut month = 0i64;
    let mut day = 0i64;
    let mut signed_year = false;
    let mut seen_year = false;
    let mut seen_month = false;
    let mut seen_day = false;
    let mut seen_weekday: Option<i64> = None;
    let read_digits = |cursor: &mut usize, min: usize, max: usize| -> Option<i64> {
        let start = *cursor;
        while *cursor < source_chars.len()
            && source_chars[*cursor].is_ascii_digit()
            && *cursor - start < max
        {
            *cursor += 1;
        }
        if *cursor - start < min {
            return None;
        }
        source_chars[start..*cursor]
            .iter()
            .collect::<String>()
            .parse::<i64>()
            .ok()
    };
    let read_name = |cursor: &mut usize| -> Option<String> {
        let start = *cursor;
        while *cursor < source_chars.len() && source_chars[*cursor].is_alphabetic() {
            *cursor += 1;
        }
        if *cursor == start {
            return None;
        }
        Some(source_chars[start..*cursor].iter().collect())
    };
    for (token_index, token) in tokens.iter().enumerate() {
        if token.literal {
            for ch in token.text.chars() {
                if ch.is_whitespace() {
                    if !source_chars
                        .get(cursor)
                        .is_some_and(|actual| actual.is_whitespace())
                    {
                        return None;
                    }
                    while cursor < source_chars.len() && source_chars[cursor].is_whitespace() {
                        cursor += 1;
                    }
                    continue;
                }
                let actual = *source_chars.get(cursor)?;
                if actual == ch
                    || (ch.is_alphanumeric() && actual.to_lowercase().eq(ch.to_lowercase()))
                {
                    cursor += 1;
                } else if !ch.is_alphanumeric() && !actual.is_alphanumeric() {
                    cursor += 1;
                } else {
                    return None;
                }
            }
            continue;
        }
        let upper = token.text.to_ascii_uppercase();
        let next_is_literal_dot = tokens
            .get(token_index + 1)
            .is_some_and(|next| next.literal && next.text.starts_with('.'));
        match upper.as_str() {
            "YYYY" | "Y" => {
                if cursor < source_chars.len()
                    && (source_chars[cursor] == '-' || source_chars[cursor] == '+')
                {
                    signed_year = source_chars[cursor] == '-';
                    cursor += 1;
                }
                year = read_digits(&mut cursor, 1, 6)?;
                if signed_year {
                    year = -year;
                }
                seen_year = true;
            }
            "YY" => {
                let value = read_digits(&mut cursor, 1, 2)?;
                year = if value <= 29 {
                    2000 + value
                } else {
                    1900 + value
                };
                seen_year = true;
            }
            "MMMM" | "MMM" | "MM" | "M" => {
                if source_chars
                    .get(cursor)
                    .is_some_and(|ch| ch.is_alphabetic())
                {
                    let name = read_name(&mut cursor)?;
                    month = month_from_name(&name)?;
                    if !next_is_literal_dot && source_chars.get(cursor) == Some(&'.') {
                        cursor += 1;
                    }
                } else {
                    month = read_digits(&mut cursor, 1, 2)?;
                }
                seen_month = true;
            }
            "DD" | "D" | "DDDD" | "JJJJ" => {
                day = read_digits(&mut cursor, 1, 2)?;
                seen_day = true;
            }
            "E" | "EE" | "EEE" | "EEEE" => {
                let name = read_name(&mut cursor)?;
                seen_weekday = Some(weekday_from_name(&name)?);
                if !next_is_literal_dot && source_chars.get(cursor) == Some(&'.') {
                    cursor += 1;
                }
            }
            _ => {}
        }
    }
    if cursor != source_chars.len() {
        return None;
    }
    if !seen_year && !seen_month && !seen_day {
        return None;
    }
    if !seen_year {
        year = 1900;
    }
    if !seen_month {
        month = 1;
    }
    if !seen_day {
        day = 1;
    }
    let serial = serial_from_ymd(year, month, day);
    if serial == 0 {
        return None;
    }
    if let Some(expected) = seen_weekday {
        if expected != ((serial % 7) + 7) % 7 {
            return None;
        }
    }
    Some(serial)
}
fn format_date(
    pattern: &str,
    year: i64,
    month: i64,
    day: i64,
    locale: &str,
) -> Result<String, String> {
    let (full, abbr) = month_names(locale, false);
    let (full_abbr, _) = month_names(locale, true);
    let (weekday_full, weekday_abbr) = weekday_names(locale, false);
    let weekday = (((serial_from_ymd(year, month, day) % 7) + 7) % 7).clamp(0, 6) as usize;
    let upper = pattern.to_ascii_uppercase();
    let time_mode = upper.contains('H') || upper.contains('K') && !upper.contains('Y');
    let _ = time_mode;
    let mut out = String::new();
    for token in pattern_tokens(pattern) {
        if token.literal {
            out.push_str(token.text);
            continue;
        }
        let upper = token.text.to_ascii_uppercase();
        match upper.as_str() {
            "YYYY" | "Y" => out.push_str(&format!("{year:04}")),
            "YY" => out.push_str(&format!("{:02}", year.rem_euclid(100))),
            "EEEE" => out.push_str(weekday_full[weekday]),
            "EEE" | "EE" | "E" => out.push_str(weekday_abbr[weekday]),
            "MMMM" => out.push_str(full[(month - 1).clamp(0, 11) as usize]),
            "MMM" => out.push_str(full_abbr[(month - 1).clamp(0, 11) as usize]),
            "MM" => out.push_str(&format!("{month:02}")),
            "M" => out.push_str(&format!("{month}")),
            "DD" | "DDDD" => out.push_str(&format!("{day:02}")),
            "D" | "JJJJ" => out.push_str(&format!("{day}")),
            "J" | "JJ" => out.push_str(&format!("{day}")),
            _ if upper.chars().all(|ch| !ch.is_ascii_alphabetic()) => out.push_str(token.text),
            _ => out.push_str(token.text),
        }
    }
    // German abbreviated months differ from locale full list; the explicit
    // check above uses locale tables so `de_DE` renders Maerz as "März"/"Mrz".
    if locale.to_ascii_lowercase().starts_with("de") && pattern.contains("MMM") {
        // Rebuild only when an abbreviation was requested; full names already
        // came from the German table.
        if !pattern.contains("MMMM") {
            out.clear();
            for token in pattern_tokens(pattern) {
                if token.literal {
                    out.push_str(token.text);
                    continue;
                }
                let upper = token.text.to_ascii_uppercase();
                match upper.as_str() {
                    "YYYY" | "Y" => out.push_str(&format!("{year:04}")),
                    "YY" => out.push_str(&format!("{:02}", year.rem_euclid(100))),
                    "EEEE" => out.push_str(weekday_full[weekday]),
                    "EEE" | "EE" | "E" => out.push_str(weekday_abbr[weekday]),
                    "MMM" => out.push_str(abbr[(month - 1).clamp(0, 11) as usize]),
                    "MM" => out.push_str(&format!("{month:02}")),
                    "M" => out.push_str(&format!("{month}")),
                    "DD" => out.push_str(&format!("{day:02}")),
                    "D" => out.push_str(&format!("{day}")),
                    _ => out.push_str(token.text),
                }
            }
        }
    }
    Ok(out)
}

fn parse_offset_minutes(raw: &str) -> Option<i64> {
    let bytes = raw.as_bytes();
    let sign = match bytes.first().copied()? {
        b'+' => 1i64,
        b'-' => -1i64,
        _ => return None,
    };
    let rest = &raw[1..];
    let (hour_text, minute_text) = if let Some((hours, minutes)) = rest.split_once(':') {
        if hours.is_empty()
            || hours.len() > 2
            || minutes.len() != 2
            || !hours.bytes().all(|byte| byte.is_ascii_digit())
            || !minutes.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        (hours, minutes)
    } else if rest.len() == 4 && rest.bytes().all(|byte| byte.is_ascii_digit()) {
        (&rest[..2], &rest[2..])
    } else if !rest.is_empty() && rest.len() <= 2 && rest.bytes().all(|byte| byte.is_ascii_digit())
    {
        (rest, "00")
    } else {
        return None;
    };
    let hours = hour_text.parse::<i64>().ok()?;
    let minutes = minute_text.parse::<i64>().ok()?;
    if minutes >= 60 {
        return None;
    }
    let total = hours.checked_mul(60)?.checked_add(minutes)?;
    if total > i64::from(MAX_XFA_FORMCALC_TIMEZONE_OFFSET_MINUTES) {
        return None;
    }
    Some(sign * total)
}

fn strip_zone_name(text: &str) -> Option<&str> {
    let trimmed = text.trim_end();
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("gmt") {
        Some(&trimmed[..trimmed.len() - 3])
    } else if lower.ends_with("utc") {
        Some(&trimmed[..trimmed.len() - 3])
    } else {
        None
    }
}

fn split_time_zone(source: &str) -> Option<(String, Option<i64>)> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Some((String::new(), None));
    }
    if let Some((index, last)) = trimmed.char_indices().next_back() {
        if last == 'Z' || last == 'z' {
            return Some((trimmed[..index].trim().to_string(), Some(0)));
        }
    }
    let mut rest = trimmed;
    let mut zone = None;
    if let Some(position) = trimmed.rfind(['+', '-']) {
        if position > 0 {
            let candidate = &trimmed[position..];
            let separated = trimmed[..position]
                .chars()
                .last()
                .is_some_and(char::is_whitespace);
            let explicit_zone = candidate.contains(':') || candidate.len() == 5 || separated;
            if candidate
                .as_bytes()
                .get(1)
                .is_some_and(|byte| byte.is_ascii_digit())
                && explicit_zone
            {
                zone = Some(parse_offset_minutes(candidate)?);
                rest = trimmed[..position].trim_end();
            } else if strip_zone_name(&trimmed[..position]).is_some() {
                return None;
            }
        }
    }
    if let Some(prefix) = strip_zone_name(rest) {
        rest = prefix.trim_end();
        if zone.is_none() {
            zone = Some(0);
        }
    }
    Some((rest.to_string(), zone))
}

fn parse_time_parts(source: &str) -> Option<(i64, i64, i64, i64, Option<i64>)> {
    let (clock_source, zone) = split_time_zone(source)?;
    let trimmed = clock_source.trim();
    let upper = trimmed.to_ascii_uppercase();
    let (clock, meridiem) = if let Some(rest) = upper.strip_suffix(" AM") {
        (&trimmed[..rest.len()], Some(false))
    } else if let Some(rest) = upper.strip_suffix(" PM") {
        (&trimmed[..rest.len()], Some(true))
    } else if let Some(rest) = upper.strip_suffix("AM") {
        (&trimmed[..rest.len()], Some(false))
    } else if let Some(rest) = upper.strip_suffix("PM") {
        (&trimmed[..rest.len()], Some(true))
    } else {
        (trimmed, None)
    };
    let mut parts = clock.split(|ch: char| matches!(ch, ':' | '.' | ',' | '-' | '/' | ' '));
    let mut hour = parts.next()?.parse::<i64>().ok()?;
    let minute = parts
        .next()
        .and_then(|part| part.parse::<i64>().ok())
        .unwrap_or(0);
    let second = parts
        .next()
        .and_then(|part| part.parse::<i64>().ok())
        .unwrap_or(0);
    let millis = parts
        .next()
        .map(|part| {
            let mut digits: String = part.chars().take(3).collect();
            while digits.chars().count() < 3 {
                digits.push('0');
            }
            digits.parse::<i64>().unwrap_or(0)
        })
        .unwrap_or(0);
    if let Some(pm) = meridiem {
        if pm && hour < 12 {
            hour += 12;
        } else if !pm && hour == 12 {
            hour = 0;
        }
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
        return None;
    }
    Some((hour, minute, second, millis, zone))
}

fn wants_clock_format(format: Option<&str>) -> bool {
    let Some(format) = format else {
        return true;
    };
    let tokens = pattern_tokens(format);
    tokens.iter().any(|token| {
        !token.literal
            && token
                .text
                .chars()
                .all(|ch| matches!(ch, 'H' | 'h' | 'K' | 'k' | 'M' | 'm' | 'S' | 's'))
    })
}

fn parse_time_clock_with_pattern(source: &str, pattern: &str) -> Option<(i64, Option<i64>)> {
    if let Some((hour, minute, second, millis, zone)) = parse_time_pattern(source, pattern) {
        return Some((
            hour * 3_600_000 + minute * 60_000 + second * 1000 + millis,
            zone,
        ));
    }
    let has_word_literal = pattern_tokens(pattern)
        .iter()
        .any(|token| token.literal && token.text.chars().any(|ch| ch.is_alphanumeric()));
    let has_strict_token = pattern_tokens(pattern).iter().any(|token| {
        !token.literal
            && token
                .text
                .chars()
                .any(|ch| matches!(ch, 'h' | 'k' | 'a' | 'A' | 'Z' | 'z' | 'F' | 'f'))
    });
    if has_word_literal || has_strict_token {
        return None;
    }
    wall_time_millis(source, Some(pattern)).map(|millis| (millis, None))
}

fn parse_time_pattern(source: &str, pattern: &str) -> Option<(i64, i64, i64, i64, Option<i64>)> {
    let tokens = pattern_tokens(pattern);
    let mut has_time_token = false;
    for token in &tokens {
        if token.literal {
            continue;
        }
        let upper = token.text.to_ascii_uppercase();
        if upper
            .chars()
            .all(|ch| matches!(ch, 'H' | 'h' | 'K' | 'k' | 'M' | 'm' | 'S' | 's' | 'F' | 'f' | 'A' | 'a' | 'Z' | 'z'))
            && upper.chars().any(|ch| matches!(ch, 'H' | 'h' | 'K' | 'k' | 'M' | 'm' | 'S' | 's' | 'F' | 'f'))
        {
            has_time_token = true;
            break;
        }
    }
    if !has_time_token {
        return None;
    }
    let chars: Vec<char> = source.trim().chars().collect();
    let mut cursor = 0usize;
    let mut hour = 0i64;
    let mut minute = 0i64;
    let mut second = 0i64;
    let mut millis = 0i64;
    let mut meridiem: Option<bool> = None;
    let mut zone_offset: Option<i64> = None;
    let mut seen_hour = false;
    let mut seen_minute = false;
    let mut seen_second = false;
    let read_digits = |cursor: &mut usize, min: usize, max: usize| -> Option<i64> {
        while *cursor < chars.len() && chars[*cursor].is_whitespace() {
            *cursor += 1;
        }
        let start = *cursor;
        while *cursor < chars.len()
            && chars[*cursor].is_ascii_digit()
            && *cursor - start < max
        {
            *cursor += 1;
        }
        if *cursor - start < min {
            return None;
        }
        chars[start..*cursor]
            .iter()
            .collect::<String>()
            .parse::<i64>()
            .ok()
    };
    for token in tokens {
        if token.literal {
            for ch in token.text.chars() {
                if ch.is_whitespace() {
                    if !chars
                        .get(cursor)
                        .is_some_and(|actual| actual.is_whitespace())
                    {
                        return None;
                    }
                    while cursor < chars.len() && chars[cursor].is_whitespace() {
                        cursor += 1;
                    }
                    continue;
                }
                let actual = *chars.get(cursor)?;
                if actual == ch
                    || (ch.is_alphanumeric() && actual.to_lowercase().eq(ch.to_lowercase()))
                {
                    cursor += 1;
                } else if !ch.is_alphanumeric() && !actual.is_alphanumeric() {
                    cursor += 1;
                } else {
                    return None;
                }
            }
            continue;
        }
        let first = token.text.chars().next()?;
        match first {
            'H' | 'K' => {
                let value = read_digits(&mut cursor, 1, 2)?;
                if value == 24 && first == 'K' {
                    hour = 0;
                } else if (0..=23).contains(&value) {
                    hour = value;
                } else {
                    return None;
                }
                seen_hour = true;
            }
            'h' | 'k' => {
                let value = read_digits(&mut cursor, 1, 2)?;
                if !(1..=12).contains(&value) {
                    return None;
                }
                hour = value;
                seen_hour = true;
            }
            'M' | 'm' => {
                minute = read_digits(&mut cursor, 1, 2)?;
                if minute > 59 {
                    return None;
                }
                seen_minute = true;
            }
            'S' | 's' => {
                second = read_digits(&mut cursor, 1, 2)?;
                if second > 59 {
                    return None;
                }
                seen_second = true;
            }
            'F' | 'f' => {
                while cursor < chars.len() && chars[cursor].is_whitespace() {
                    cursor += 1;
                }
                if chars.get(cursor).is_some_and(|ch| *ch == '.' || *ch == ',') {
                    cursor += 1;
                }
                let mut digits = String::new();
                while cursor < chars.len()
                    && chars[cursor].is_ascii_digit()
                    && digits.len() < 3
                {
                    digits.push(chars[cursor]);
                    cursor += 1;
                }
                if digits.is_empty() {
                    return None;
                }
                while digits.len() < 3 {
                    digits.push('0');
                }
                millis = digits.parse::<i64>().ok()?;
            }
            'A' | 'a' => {
                while cursor < chars.len() && chars[cursor].is_whitespace() {
                    cursor += 1;
                }
                let start = cursor;
                while cursor < chars.len() && chars[cursor].is_alphabetic() {
                    cursor += 1;
                }
                if cursor == start {
                    return None;
                }
                let word: String = chars[start..cursor].iter().collect();
                if word.eq_ignore_ascii_case("AM") {
                    meridiem = Some(false);
                } else if word.eq_ignore_ascii_case("PM") {
                    meridiem = Some(true);
                } else {
                    return None;
                }
            }
            'Z' | 'z' => {
                while cursor < chars.len() && chars[cursor].is_whitespace() {
                    cursor += 1;
                }
                if cursor >= chars.len() {
                    return None;
                }
                let start = cursor;
                while cursor < chars.len() && !chars[cursor].is_whitespace() {
                    cursor += 1;
                }
                let zone: String = chars[start..cursor].iter().collect();
                let upper_zone = zone.to_ascii_uppercase();
                if upper_zone == "Z" || upper_zone == "GMT" || upper_zone == "UTC" {
                    zone_offset = Some(0);
                } else if let Some(rest) = upper_zone
                    .strip_prefix("GMT")
                    .or_else(|| upper_zone.strip_prefix("UTC"))
                {
                    zone_offset = Some(parse_offset_minutes(rest)?);
                } else if upper_zone.starts_with(['+', '-']) {
                    zone_offset = Some(parse_offset_minutes(&upper_zone)?);
                } else {
                    return None;
                }
            }
            _ => {}
        }
    }
    if cursor != chars.len() {
        return None;
    }
    if !seen_hour && !seen_minute && !seen_second {
        return None;
    }
    if let Some(pm) = meridiem {
        if pm && hour < 12 {
            hour += 12;
        } else if !pm && hour == 12 {
            hour = 0;
        }
        if hour > 23 {
            return None;
        }
    }
    Some((hour, minute, second, millis, zone_offset))
}

fn wall_time_millis(source: &str, format: Option<&str>) -> Option<i64> {
    if !wants_clock_format(format) {
        return None;
    }
    parse_time_parts(source).map(|(hour, minute, second, millis, _)| {
        hour * 3_600_000 + minute * 60_000 + second * 1000 + millis
    })
}

fn time_to_local_millis(source: &str, format: Option<&str>, host_offset: i32) -> Option<i64> {
    if !wants_clock_format(format) {
        return None;
    }
    let (hour, minute, second, millis, zone) = parse_time_parts(source)?;
    let wall = hour * 3_600_000 + minute * 60_000 + second * 1000 + millis;
    let local = match zone {
        Some(zone_offset) => wall
            .saturating_sub(zone_offset.saturating_mul(60_000))
            .saturating_add(timezone_offset_millis(host_offset)),
        None => wall,
    };
    Some(local.rem_euclid(DAY_MILLIS))
}

fn timezone_label(offset_minutes: i32) -> String {
    if offset_minutes == 0 {
        return "GMT".to_string();
    }
    let absolute = i64::from(offset_minutes).abs();
    let sign = if offset_minutes > 0 { '+' } else { '-' };
    format!("GMT{sign}{:02}:{:02}", absolute / 60, absolute % 60)
}

fn format_time(pattern: &str, millis: i64, zone_offset_minutes: i32) -> Result<String, String> {
    let total = millis.rem_euclid(86_400_000);
    let hour24 = total / 3_600_000;
    let zone_label = timezone_label(zone_offset_minutes);
    let hour12 = match hour24 % 12 {
        0 => 12,
        hour => hour,
    };
    let minute = (total / 60_000) % 60;
    let second = (total / 1000) % 60;
    let millis_part = total % 1000;
    let mut out = String::new();
    for token in pattern_tokens(pattern) {
        if token.literal {
            out.push_str(token.text);
            continue;
        }
        match token.text {
            "HH" => out.push_str(&format!("{hour24:02}")),
            "H" => out.push_str(&format!("{hour24}")),
            "HHH" => out.push_str(&format!("{:03}", total / 3_600_000)),
            "hh" => out.push_str(&format!("{hour12:02}")),
            "h" => out.push_str(&format!("{hour12}")),
            "MM" | "mm" => out.push_str(&format!("{minute:02}")),
            "M" | "m" => out.push_str(&format!("{minute}")),
            "SS" | "ss" => out.push_str(&format!("{second:02}")),
            "S" | "s" => out.push_str(&format!("{second}")),
            "FFF" => out.push_str(&format!("{millis_part:03}")),
            "A" | "AM" => out.push_str(if hour24 < 12 { "AM" } else { "PM" }),
            "a" | "am" => out.push_str(if hour24 < 12 { "am" } else { "pm" }),
            "Z" | "z" => out.push_str(&zone_label),
            other => out.push_str(other),
        }
    }
    Ok(out)
}

fn format_value(
    pattern: &str,
    value: &Value,
    locale: &str,
    timezone_offset_minutes: i32,
) -> Result<String, String> {
    let alternatives = split_pattern_alternatives(pattern);
    if alternatives.len() > 1 {
        let mut last_error = None;
        for alternative in alternatives {
            match format_value_single(alternative, value, locale, timezone_offset_minutes) {
                Ok(text) if !text.is_empty() => return Ok(text),
                Ok(_) => {}
                Err(error) => last_error = Some(error),
            }
        }
        return match last_error {
            Some(error) => Err(error),
            None => Ok(String::new()),
        };
    }
    format_value_single(pattern, value, locale, timezone_offset_minutes)
}

fn format_value_single(
    pattern: &str,
    value: &Value,
    locale: &str,
    timezone_offset_minutes: i32,
) -> Result<String, String> {
    let time_like = !pattern.contains('9')
        && !pattern.contains('$')
        && !pattern.contains('Y')
        && !pattern.contains('D')
        && pattern
            .chars()
            .any(|ch| matches!(ch, 'H' | 'h' | 'K' | 'k'))
        && pattern
            .chars()
            .any(|ch| matches!(ch, 'M' | 'm' | 'S' | 's'));
    if time_like {
        let millis = match value {
            Value::Number(number) => number.trunc() as i64,
            other => other.text()?.trim().parse::<f64>().map(|v| v.trunc() as i64).unwrap_or(0),
        };
        return format_time(pattern, millis, timezone_offset_minutes);
    }
    let date_like = pattern
        .chars()
        .any(|ch| matches!(ch, 'Y' | 'D') || (ch == 'M' && pattern.matches('M').count() > 1))
        && !pattern.contains('9')
        && !pattern.contains('$');
    if date_like {
        let raw = value.text()?;
        let serial = match value {
            Value::Number(number) => number.trunc() as i64,
            _ => {
                let compact = iso_date_to_serial(&raw);
                if compact != 0 {
                    compact
                } else {
                    let parsed = date_to_serial(&raw, None);
                    if parsed != 0 {
                        parsed
                    } else {
                        raw.trim()
                            .parse::<f64>()
                            .map(|v| v.trunc() as i64)
                            .unwrap_or(0)
                    }
                }
            }
        };
        if serial < 1 || serial > max_date_serial() {
            return Ok(raw);
        }
        let (year, month, day) = serial_to_date(serial);
        return format_date(pattern, year, month, day, locale);
    }
    let mut numeric = number(value);
    let sections: Vec<&str> = pattern.split(';').collect();
    let (pattern, explicit_negative) = if numeric < 0.0 && sections.len() >= 2 {
        (sections[1], true)
    } else if numeric == 0.0 && sections.len() >= 3 {
        (sections[2], false)
    } else {
        (sections[0], false)
    };
    if explicit_negative {
        numeric = numeric.abs();
    }
    if pattern.contains('%') {
        numeric *= 100.0;
    }
    if !pattern.chars().any(|ch| ch.is_ascii_digit())
        && !pattern.contains('#')
        && !pattern.contains('$')
    {
        return Ok(format_number(numeric));
    }
    let mut precision = 0usize;
    if let Some((_, fraction)) = pattern.rsplit_once('.') {
        precision = fraction
            .chars()
            .take_while(|ch| matches!(ch, '0' | '9' | '#'))
            .count();
    }
    let grouping = pattern.contains(',');
    let leading_zeros = pattern
        .split('.')
        .next()
        .unwrap_or(pattern)
        .chars()
        .filter(|ch| *ch == '0')
        .count();
    let prefix: String = pattern
        .chars()
        .take_while(|ch| !matches!(ch, '0'..='9' | '#' | '.' | ','))
        .collect();
    let suffix: String = pattern
        .chars()
        .rev()
        .take_while(|ch| !matches!(ch, '0'..='9' | '#' | '.' | ','))
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let rounded = if precision > 0 {
        let scale = 10f64.powi(precision as i32);
        (numeric * scale).round() / scale
    } else {
        numeric.round()
    };
    let negative = rounded < 0.0;
    let absolute = rounded.abs();
    let mut rendered = format!("{absolute:.precision$}");
    let mut integer = rendered.split('.').next().unwrap_or_default().to_string();
    let fraction = rendered
        .split_once('.')
        .map(|(_, fraction)| fraction.to_string());
    while integer.len() < leading_zeros {
        integer.insert(0, '0');
    }
    if grouping {
        let mut grouped = String::new();
        for (index, ch) in integer.chars().rev().enumerate() {
            if index > 0 && index % 3 == 0 {
                grouped.insert(0, ',');
            }
            grouped.insert(0, ch);
        }
        integer = grouped;
    }
    rendered = integer;
    if let Some(fraction) = fraction {
        rendered.push('.');
        rendered.push_str(&fraction);
    }
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(&prefix);
    out.push_str(&rendered);
    out.push_str(&suffix);
    Ok(out)
}

fn date_format_pattern(style: i64, locale: &str, local: bool) -> &'static str {
    let lower = locale.to_ascii_lowercase();
    if local {
        if lower.starts_with("de_ch") {
            return match style {
                3 => "t. MMMM jjjj",
                4 => "EEEE, j. MMMM aaaa",
                _ => "dd.MM.yyyy",
            };
        }
        if lower.starts_with("fr") {
            return match style {
                3 => "j MMMM yyyy",
                4 => "EEEE j MMMM aaaa",
                _ => "aaaa-MM-jj",
            };
        }
    }
    if lower.starts_with("de") {
        return match style {
            3 => "D. MMMM YYYY",
            4 => "EEEE, D. MMMM YYYY",
            _ => "DD.MM.YYYY",
        };
    }
    if lower.starts_with("fr_ca") {
        return match style {
            4 => "EEEE d MMMM yyyy",
            _ => "YY-MM-DD",
        };
    }
    match style {
        0 => "M/D/YY",
        1 => "M/D/YY",
        2 => "M/D/YYYY",
        3 => "MMM D, YYYY",
        4 => "EEEE, MMMM D, YYYY",
        _ => "M/D/YYYY",
    }
}

fn time_format_pattern(style: i64, locale: &str, local: bool) -> &'static str {
    let lower = locale.to_ascii_lowercase();
    if local && lower.starts_with("de_ch") {
        return match style {
            3 => "HH:mm:ss z",
            4 => "HH.' h 'mm z",
            _ => "HH:mm",
        };
    }
    if lower.starts_with("de") && style >= 4 {
        return "H.MM' Uhr 'Z";
    }
    match style {
        0 | 1 => "h:MM A",
        2 => "HH:MM:SS",
        3 => "HH:MM:SS Z",
        _ => "H.MM' Uhr 'Z",
    }
}

fn word_number(value: f64, style: i64) -> String {
    if !value.is_finite() || value < 0.0 || value >= 1e15 || !(0..=2).contains(&style) {
        return "*".to_string();
    }
    let cents_total = (value * 100.0).round() as u64;
    let dollars = cents_total / 100;
    let cents = cents_total % 100;
    let mut out = words_u64(dollars);
    if style >= 1 {
        out.push_str(" Dollars");
    }
    if style >= 2 {
        out.push_str(" And ");
        out.push_str(&words_u64(cents));
        out.push_str(" Cents");
    }
    out
}

fn words_u64(value: u64) -> String {
    const SMALL: [&str; 20] = [
        "Zero",
        "One",
        "Two",
        "Three",
        "Four",
        "Five",
        "Six",
        "Seven",
        "Eight",
        "Nine",
        "Ten",
        "Eleven",
        "Twelve",
        "Thirteen",
        "Fourteen",
        "Fifteen",
        "Sixteen",
        "Seventeen",
        "Eighteen",
        "Nineteen",
    ];
    const TENS: [&str; 10] = [
        "", "", "Twenty", "Thirty", "Forty", "Fifty", "Sixty", "Seventy", "Eighty", "Ninety",
    ];
    const SCALES: [&str; 5] = ["", "Thousand", "Million", "Billion", "Trillion"];
    fn below_thousand(value: u64, small: &[&str; 20], tens: &[&str; 10]) -> String {
        let mut parts = Vec::new();
        let hundreds = value / 100;
        if hundreds > 0 {
            parts.push(format!("{} Hundred", small[hundreds as usize]));
        }
        let rest = value % 100;
        if rest >= 20 {
            let tens_part = tens[(rest / 10) as usize].to_string();
            let unit = rest % 10;
            if unit > 0 {
                parts.push(format!(
                    "{tens_part}-{}",
                    small[unit as usize].to_lowercase()
                ));
            } else {
                parts.push(tens_part);
            }
        } else if rest > 0 {
            parts.push(small[rest as usize].to_string());
        }
        parts.join(" ")
    }
    if value == 0 {
        return SMALL[0].to_string();
    }
    let mut groups = Vec::new();
    let mut remaining = value;
    let mut scale = 0usize;
    while remaining > 0 {
        let chunk = remaining % 1000;
        if chunk > 0 {
            let text = below_thousand(chunk, &SMALL, &TENS);
            if scale > 0 {
                groups.push(format!("{text} {}", SCALES[scale]));
            } else {
                groups.push(text);
            }
        } else if scale > 0 && !groups.is_empty() {
            // pdfium emits zero groups between populated high groups
            // ("One Million Two Hundred Thirty-four Thousand Zero").
        }
        remaining /= 1000;
        scale += 1;
    }
    groups.reverse();
    groups.join(" ")
}
