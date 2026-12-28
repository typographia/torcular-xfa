use std::collections::{BTreeMap, BTreeSet};

use crate::formcalc_builtins;
use crate::som::{
    canonicalize_path_scoped, parse_som_path, unindexed_path, PathEntry, MAX_SOM_INDEX,
};

pub(crate) const MAX_XFA_FORMCALC_TOKENS: usize = 8192;
pub(crate) const MAX_XFA_FORMCALC_STEPS: usize = 16_384;
pub(crate) const MAX_XFA_FORMCALC_DEPTH: usize = 32;
pub(crate) const MAX_XFA_FORMCALC_STRING_BYTES: usize = 256 * 1024;
pub(crate) const MAX_XFA_FORMCALC_HOST_CALLS: usize = 8;
pub(crate) const MAX_XFA_FORMCALC_HOST_ARGS_BYTES: usize = 256 * 1024;
pub(crate) const MAX_XFA_FORMCALC_EVAL_DEPTH: usize = 8;
pub(crate) const MAX_XFA_FORMCALC_LOOP_ITERATIONS: usize = 1024;
pub(crate) const MAX_XFA_FORMCALC_LOCALS: usize = 256;

#[derive(Clone, Debug)]
pub(crate) struct FormCalcOutcome {
    pub result: Option<String>,
    pub reset_data: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Ident(String),
    Number(f64),
    String(String),
    Symbol(String),
    Newline,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Text(String),
    Number(f64),
    Bool(bool),
    Null,
    Series(Vec<Value>),
}

impl Value {
    pub(crate) fn text(&self) -> Result<String, String> {
        match self {
            Self::Text(value) => Ok(value.clone()),
            Self::Number(value) => Ok(format_number(*value)),
            Self::Bool(value) => Ok(if *value { "1" } else { "0" }.to_string()),
            Self::Null => Ok(String::new()),
            Self::Series(values) => {
                let parts = values
                    .iter()
                    .map(Self::text)
                    .collect::<Result<Vec<_>, _>>()?;
                check_string(parts.join(" "))
            }
        }
    }

    pub(crate) fn truthy(&self) -> bool {
        match self {
            Self::Text(value) => {
                let trimmed = value.trim();
                !trimmed.is_empty()
                    && !trimmed.eq_ignore_ascii_case("false")
                    && !trimmed.eq_ignore_ascii_case("null")
                    && trimmed != "0"
            }
            Self::Number(value) => *value != 0.0 && !value.is_nan(),
            Self::Bool(value) => *value,
            Self::Null => false,
            Self::Series(values) => values.iter().any(Self::truthy),
        }
    }

    pub(crate) fn number(&self) -> Result<f64, String> {
        match self {
            Self::Number(value) => Ok(*value),
            Self::Bool(value) => Ok(if *value { 1.0 } else { 0.0 }),
            Self::Null => Ok(0.0),
            Self::Text(value) => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Ok(0.0);
                }
                let parsed: f64 = trimmed
                    .parse()
                    .map_err(|_| format!("non-numeric operand {trimmed:?}"))?;
                if !parsed.is_finite() {
                    return Err("non-finite numeric operand".to_string());
                }
                Ok(parsed)
            }
            Self::Series(values) => {
                if values.len() == 1 {
                    values[0].number()
                } else {
                    Err("a series with more than one value is not a number".to_string())
                }
            }
        }
    }

    pub(crate) fn lenient_number(&self) -> f64 {
        match self {
            Self::Number(value) if value.is_finite() => *value,
            Self::Bool(value) => {
                if *value {
                    1.0
                } else {
                    0.0
                }
            }
            Self::Null => 0.0,
            Self::Text(value) => value
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|number| number.is_finite())
                .unwrap_or(0.0),
            Self::Series(values) => values.first().map(Self::lenient_number).unwrap_or(0.0),
            _ => 0.0,
        }
    }

    pub(crate) fn maybe_number(&self) -> Option<f64> {
        self.number().ok().filter(|value| value.is_finite())
    }
}

pub(crate) fn format_number(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    if value.fract() == 0.0 && value.abs() < 1e15 {
        return format!("{}", value as i64);
    }
    let integer_digits = format!("{:.0}", value.abs().trunc()).len();
    let decimals = 15usize.saturating_sub(integer_digits).min(12);
    let mut text = format!("{value:.decimals$}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text == "-0" {
        "0".to_string()
    } else {
        text
    }
}

pub(crate) fn check_string(value: String) -> Result<String, String> {
    if value.len() > MAX_XFA_FORMCALC_STRING_BYTES {
        return Err(format!(
            "string value exceeds {MAX_XFA_FORMCALC_STRING_BYTES} bytes"
        ));
    }
    Ok(value)
}

fn tokenize(source: &str, tokens_used: &mut usize) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = source.chars().collect();
    let mut index = 0usize;
    let mut tokens = Vec::new();
    let mut push = |tokens: &mut Vec<Token>, token: Token| -> Result<(), String> {
        if *tokens_used >= MAX_XFA_FORMCALC_TOKENS {
            return Err(format!(
                "script exceeds {MAX_XFA_FORMCALC_TOKENS} FormCalc tokens"
            ));
        }
        *tokens_used += 1;
        tokens.push(token);
        Ok(())
    };
    while index < chars.len() {
        let ch = chars[index];
        if ch == ' ' || ch == '\t' || ch == '\r' {
            index += 1;
            continue;
        }
        if ch == '\n' {
            push(&mut tokens, Token::Newline)?;
            index += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            let quote = ch;
            index += 1;
            let mut text = String::new();
            let mut closed = false;
            while index < chars.len() {
                let current = chars[index];
                index += 1;
                if current == quote {
                    if index < chars.len() && chars[index] == quote {
                        text.push(quote);
                        index += 1;
                        continue;
                    }
                    closed = true;
                    break;
                }
                if current == '\\' && index < chars.len() {
                    let escaped = chars[index];
                    index += 1;
                    match escaped {
                        'n' => text.push('\n'),
                        'r' => text.push('\r'),
                        't' => text.push('\t'),
                        '\\' => text.push('\\'),
                        '"' => text.push('"'),
                        '\'' => text.push('\''),
                        other => text.push(other),
                    }
                    continue;
                }
                text.push(current);
            }
            if !closed {
                return Err("unterminated string literal".to_string());
            }
            push(&mut tokens, Token::String(text))?;
            continue;
        }
        if ch.is_ascii_digit()
            || (ch == '.' && index + 1 < chars.len() && chars[index + 1].is_ascii_digit())
        {
            let start = index;
            let mut seen_dot = false;
            while index < chars.len() {
                let current = chars[index];
                if current.is_ascii_digit() {
                    index += 1;
                } else if current == '.' && !seen_dot {
                    seen_dot = true;
                    index += 1;
                } else {
                    break;
                }
            }
            if index < chars.len() && (chars[index] == 'e' || chars[index] == 'E') {
                index += 1;
                if index < chars.len() && (chars[index] == '+' || chars[index] == '-') {
                    index += 1;
                }
                let exponent_start = index;
                while index < chars.len() && chars[index].is_ascii_digit() {
                    index += 1;
                }
                if index == exponent_start {
                    let text: String = chars[start..index].iter().collect();
                    return Err(format!("malformed number {text:?}"));
                }
            }
            let text: String = chars[start..index].iter().collect();
            let number: f64 = text
                .parse()
                .map_err(|_| format!("malformed number {text:?}"))?;
            if !number.is_finite() {
                return Err("non-finite number literal".to_string());
            }
            push(&mut tokens, Token::Number(number))?;
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' || ch == '$' {
            let start = index;
            index += 1;
            while index < chars.len() {
                let current = chars[index];
                if current.is_ascii_alphanumeric() || current == '_' || current == '$' {
                    index += 1;
                } else {
                    break;
                }
            }
            let text: String = chars[start..index].iter().collect();
            push(&mut tokens, Token::Ident(text))?;
            continue;
        }
        let next = chars.get(index + 1).copied();
        let two = match (ch, next) {
            ('<', Some('=')) => Some("<="),
            ('>', Some('=')) => Some(">="),
            ('=', Some('=')) => Some("=="),
            ('!', Some('=')) => Some("!="),
            ('<', Some('>')) => Some("<>"),
            ('&', Some('&')) => Some("&&"),
            ('|', Some('|')) => Some("||"),
            _ => None,
        };
        if let Some(symbol) = two {
            push(&mut tokens, Token::Symbol(symbol.to_string()))?;
            index += 2;
            continue;
        }
        if matches!(
            ch,
            '+' | '-'
                | '*'
                | '/'
                | '%'
                | '='
                | '<'
                | '>'
                | '&'
                | '!'
                | '('
                | ')'
                | ','
                | ';'
                | '.'
                | '['
                | ']'
        ) {
            push(&mut tokens, Token::Symbol(ch.to_string()))?;
            index += 1;
            continue;
        }
        return Err(format!("unsupported FormCalc character {ch:?}"));
    }
    Ok(tokens)
}

#[derive(Clone, Debug, PartialEq)]
struct FunctionDef {
    params: Vec<String>,
    body: Vec<Token>,
}

/// FormCalc function definitions shared across scripts in one XFA run.
#[derive(Default)]
pub(crate) struct FunctionTable {
    functions: BTreeMap<String, FunctionDef>,
}

impl FunctionTable {
    /// Registers top-level `func` declarations from `source` without running it.
    pub(crate) fn preload_source(&mut self, source: &str) -> Result<(), String> {
        let mut tokens_used = 0usize;
        let tokens = tokenize(source, &mut tokens_used)?;
        let mut index = 0usize;
        while index < tokens.len() {
            let is_function = matches!(&tokens[index], Token::Ident(keyword) if keyword.eq_ignore_ascii_case("func"))
                && !matches!(
                    tokens.get(index.wrapping_sub(1)),
                    Some(Token::Symbol(symbol)) if symbol == "." || symbol == "[" || symbol == "!"
                );
            if is_function {
                let (name, params, body_start, body_end) =
                    Interpreter::scan_function(&tokens, index)?;
                register_function_definition(
                    &mut self.functions,
                    &name,
                    params,
                    tokens[body_start..body_end].to_vec(),
                )?;
                index = body_end + 1;
                continue;
            }
            index += 1;
        }
        Ok(())
    }
}

fn register_function_definition(
    functions: &mut BTreeMap<String, FunctionDef>,
    name: &str,
    params: Vec<String>,
    body: Vec<Token>,
) -> Result<(), String> {
    let lower = name.to_ascii_lowercase();
    let definition = FunctionDef { params, body };
    if let Some(existing) = functions.get(&lower) {
        if existing == &definition {
            return Ok(());
        }
        return Err(format!("duplicate FormCalc function {name:?}"));
    }
    functions.insert(lower, definition);
    Ok(())
}

struct Context<'a, 'h> {
    entries: &'a [PathEntry],
    repeatable_paths: &'a BTreeSet<String>,
    target_path: &'a str,
    state: &'a mut BTreeMap<String, String>,
    writes: &'a mut BTreeMap<String, String>,
    defaults: &'a BTreeMap<String, String>,
    reset_data: bool,
    clock: crate::XfaFormCalcClock,
    timezone_offset_minutes: i32,
    host_call: &'h mut dyn FnMut(&str, &[String]) -> Result<String, String>,
    host_calls: usize,
    steps: usize,
    tokens_used: usize,
    eval_depth: usize,
    uuid_counter: u64,
    functions: &'a mut BTreeMap<String, FunctionDef>,
}

impl Context<'_, '_> {
    fn canonical_key(&self, raw: &str) -> Option<(String, bool)> {
        let wildcard = raw.contains("[*]");
        let cleaned = raw.replace("[*]", "");
        let key = canonicalize_path_scoped(
            &cleaned,
            self.entries,
            self.target_path,
            self.repeatable_paths,
        )?;
        Some((key, wildcard))
    }

    fn indexed_values(&self, template: &str) -> Vec<Value> {
        let mut matches: Vec<(String, &String)> = self
            .state
            .iter()
            .filter(|(key, _)| unindexed_path(key) == template && key.as_str() != template)
            .map(|(key, value)| (key.clone(), value))
            .collect();
        matches.sort_by(|(left, _), (right, _)| sort_path_key(left).cmp(&sort_path_key(right)));
        matches
            .into_iter()
            .map(|(_, value)| Value::Text(value.clone()))
            .collect()
    }

    fn read_reference(&self, raw: &str) -> Result<Value, String> {
        let (key, wildcard) = self
            .canonical_key(raw)
            .ok_or_else(|| format!("unknown FormCalc reference {raw:?}"))?;
        let plain = unindexed_path(&key);
        let explicit_index = raw.contains('[');
        let relative = raw.trim_start().starts_with("this") || raw.trim_start().starts_with('$');
        if wildcard {
            let values = self.indexed_values(&plain);
            if values.is_empty() {
                if let Some(value) = self.state.get(&plain) {
                    return Ok(Value::Text(value.clone()));
                }
            }
            if !values.is_empty() {
                return Ok(Value::Series(values));
            }
            return Err(format!("unknown FormCalc reference {raw:?}"));
        }
        if let Some(value) = self.state.get(&key) {
            if !explicit_index && !relative && key == plain {
                let indexed = self.indexed_values(&plain);
                if !indexed.is_empty() {
                    return Ok(Value::Series(indexed));
                }
            }
            return Ok(Value::Text(value.clone()));
        }
        if let Some(value) = self.state.get(&plain) {
            return Ok(Value::Text(value.clone()));
        }
        if !explicit_index {
            let indexed = self.indexed_values(&plain);
            if indexed.len() == 1 {
                return Ok(indexed.into_iter().next().expect("length checked"));
            }
            if indexed.len() > 1 {
                return Ok(Value::Series(indexed));
            }
        }
        Err(format!("unknown FormCalc reference {raw:?}"))
    }

    fn reference_exists(&self, raw: &str) -> bool {
        let Some((key, _)) = self.canonical_key(raw) else {
            return false;
        };
        if self.state.contains_key(&key) {
            return true;
        }
        let plain = unindexed_path(&key);
        self.state.contains_key(&plain) || !self.indexed_values(&plain).is_empty()
    }

    fn write_reference(&mut self, raw: &str, value: Value) -> Result<Value, String> {
        if raw.contains("[*]") {
            return Err("wildcard FormCalc assignment target is ambiguous".to_string());
        }
        let (key, _) = self
            .canonical_key(raw)
            .ok_or_else(|| format!("unsupported FormCalc assignment target {raw:?}"))?;
        let text = check_string(value.text()?)?;
        self.state.insert(key.clone(), text.clone());
        self.writes.insert(key, text.clone());
        Ok(Value::Text(text))
    }

    fn reset(&mut self) {
        *self.state = self.defaults.clone();
        self.writes.clear();
        self.reset_data = true;
    }

    fn builtin_host(&mut self) -> formcalc_builtins::BuiltinHost<'_, '_> {
        formcalc_builtins::BuiltinHost {
            clock: self.clock,
            timezone_offset_minutes: self.timezone_offset_minutes,
            call: &mut *self.host_call,
            calls: &mut self.host_calls,
            uuid_counter: &mut self.uuid_counter,
        }
    }
}

fn sort_path_key(path: &str) -> Vec<(String, usize)> {
    parse_som_path(path)
        .map(|segments| {
            segments
                .into_iter()
                .map(|segment| (segment.name, segment.index.unwrap_or(usize::MAX)))
                .collect()
        })
        .unwrap_or_else(|_| vec![(path.to_string(), usize::MAX)])
}

#[derive(Clone, Debug, PartialEq)]
enum Flow {
    Break,
    Continue,
    Return(Option<Value>),
    Exit,
}

struct Interpreter<'a, 'b, 'h> {
    tokens: Vec<Token>,
    pos: usize,
    ctx: &'a mut Context<'b, 'h>,
    depth: usize,
    locals: BTreeMap<String, Value>,
    flow: Option<Flow>,
}

impl Interpreter<'_, '_, '_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn bump(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.pos).cloned();
        if token.is_some() {
            self.pos += 1;
        }
        token
    }

    fn bump_symbol(&mut self, expected: &str) -> Result<(), String> {
        match self.bump() {
            Some(Token::Symbol(symbol)) if symbol == expected => Ok(()),
            _ => Err(format!("expected {expected:?}")),
        }
    }

    fn peek_symbol(&self, expected: &str) -> bool {
        matches!(self.peek(), Some(Token::Symbol(symbol)) if symbol == expected)
    }

    fn peek_keyword(&self, expected: &str) -> bool {
        matches!(self.peek(), Some(Token::Ident(name)) if name.eq_ignore_ascii_case(expected))
    }

    fn bump_keyword(&mut self, expected: &str) -> bool {
        if self.peek_keyword(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn looks_like_if_statement(&self) -> bool {
        if !self.peek_keyword("if") {
            return false;
        }
        let next = self.tokens.get(self.pos + 1);
        if !matches!(next, Some(Token::Symbol(symbol)) if symbol == "(") {
            return true;
        }
        let mut depth = 0usize;
        let mut index = self.pos + 1;
        while let Some(token) = self.tokens.get(index) {
            match token {
                Token::Symbol(symbol) if symbol == "(" => depth += 1,
                Token::Symbol(symbol) if symbol == ")" => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return matches!(
                            self.tokens.get(index + 1),
                            Some(Token::Ident(name)) if name.eq_ignore_ascii_case("then")
                        );
                    }
                }
                _ => {}
            }
            index += 1;
        }
        true
    }

    fn skip_separators(&mut self) {
        while matches!(self.peek(), Some(Token::Newline)) || self.peek_symbol(";") {
            self.pos += 1;
        }
    }

    fn step(&mut self) -> Result<(), String> {
        self.ctx.steps += 1;
        if self.ctx.steps > MAX_XFA_FORMCALC_STEPS {
            return Err(format!(
                "script exceeds {MAX_XFA_FORMCALC_STEPS} FormCalc steps"
            ));
        }
        Ok(())
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_XFA_FORMCALC_DEPTH {
            return Err(format!(
                "script exceeds {MAX_XFA_FORMCALC_DEPTH} FormCalc nesting levels"
            ));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn run(&mut self) -> Result<Option<Value>, String> {
        self.pre_register_functions()?;
        self.run_body()
    }

    fn run_body(&mut self) -> Result<Option<Value>, String> {
        let mut last = None;
        self.skip_separators();
        while self.peek().is_some() {
            self.step()?;
            if let Some(value) = self.parse_statement()? {
                last = Some(value);
            }
            if self.flow.is_some() {
                break;
            }
            self.skip_separators();
        }
        if let Some(flow) = self.flow.take() {
            match flow {
                Flow::Break | Flow::Continue => {
                    return Err("break or continue outside a loop".to_string());
                }
                Flow::Return(value) => {
                    last = Some(value.unwrap_or(Value::Null));
                }
                Flow::Exit => {}
            }
        }
        Ok(last)
    }

    fn parse_statement(&mut self) -> Result<Option<Value>, String> {
        if self.looks_like_if_statement() {
            self.parse_if()
        } else if self.peek_keyword("while") {
            self.parse_while()
        } else if self.peek_keyword("for") {
            self.parse_for()
        } else if self.peek_keyword("foreach") {
            self.parse_foreach()
        } else if self.peek_keyword("do") {
            self.parse_do_block()
        } else if self.peek_keyword("func") {
            self.parse_function()
        } else if self.peek_keyword("var") {
            self.parse_var()
        } else if self.peek_keyword("return") {
            self.parse_return()
        } else if self.peek_keyword("exit") {
            self.bump();
            self.flow = Some(Flow::Exit);
            Ok(None)
        } else if self.peek_keyword("throw") {
            self.bump();
            let value = self.expression()?;
            Err(format!("FormCalc throw: {}", value.text()?))
        } else if self.peek_keyword("break") {
            self.bump();
            self.flow = Some(Flow::Break);
            Ok(None)
        } else if self.peek_keyword("continue") {
            self.bump();
            self.flow = Some(Flow::Continue);
            Ok(None)
        } else if self.looks_like_reset_call() {
            self.consume_reset_call()?;
            Ok(None)
        } else if self.looks_like_assignment() {
            Ok(Some(self.parse_assignment()?))
        } else {
            Ok(Some(self.expression()?))
        }
    }

    fn looks_like_reset_call(&self) -> bool {
        let mut index = self.pos;
        let mut parts = 0usize;
        while let Some(Token::Ident(name)) = self.tokens.get(index) {
            if name.eq_ignore_ascii_case("if")
                || name.eq_ignore_ascii_case("then")
                || name.eq_ignore_ascii_case("else")
                || name.eq_ignore_ascii_case("endif")
            {
                return false;
            }
            parts += 1;
            index += 1;
            if matches!(self.tokens.get(index), Some(Token::Symbol(symbol)) if symbol == ".") {
                index += 1;
            } else {
                break;
            }
        }
        if parts == 0 {
            return false;
        }
        let last = match self.tokens.get(index.saturating_sub(1)) {
            Some(Token::Ident(name)) => name.eq_ignore_ascii_case("resetData"),
            _ => false,
        };
        last && matches!(self.tokens.get(index), Some(Token::Symbol(symbol)) if symbol == "(")
    }

    fn consume_reset_call(&mut self) -> Result<(), String> {
        loop {
            match self.bump() {
                Some(Token::Ident(_)) => {}
                Some(Token::Symbol(symbol)) if symbol == "." => {}
                Some(Token::Symbol(symbol)) if symbol == "(" => break,
                _ => return Err("malformed resetData call".to_string()),
            }
        }
        match self.bump() {
            Some(Token::Symbol(symbol)) if symbol == ")" => {}
            _ => return Err("resetData takes no arguments".to_string()),
        }
        self.ctx.reset();
        Ok(())
    }

    fn looks_like_assignment(&self) -> bool {
        let Some(Token::Ident(first)) = self.peek() else {
            return false;
        };
        if matches!(
            first.to_ascii_lowercase().as_str(),
            "if" | "then"
                | "else"
                | "elseif"
                | "endif"
                | "and"
                | "or"
                | "not"
                | "true"
                | "false"
                | "null"
                | "while"
                | "for"
                | "foreach"
                | "in"
                | "var"
                | "do"
                | "upto"
                | "downto"
                | "step"
                | "endwhile"
                | "endfor"
                | "endforeach"
                | "return"
                | "exit"
        ) {
            return false;
        }
        let Some(mut end) = self.path_end(self.pos) else {
            return false;
        };
        let is_resolve_call = matches!(
            self.tokens.get(end),
            Some(Token::Symbol(symbol)) if symbol == "("
        ) && matches!(
            self.tokens.get(end.saturating_sub(1)),
            Some(Token::Ident(name)) if name.eq_ignore_ascii_case("resolveNode")
        );
        if is_resolve_call {
            let mut depth = 0usize;
            let mut index = end;
            let mut closed = None;
            while let Some(token) = self.tokens.get(index) {
                match token {
                    Token::Symbol(symbol) if symbol == "(" => depth += 1,
                    Token::Symbol(symbol) if symbol == ")" => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            closed = Some(index + 1);
                            break;
                        }
                    }
                    _ => {}
                }
                index += 1;
            }
            let Some(mut after) = closed else {
                return false;
            };
            if matches!(self.tokens.get(after), Some(Token::Symbol(symbol)) if symbol == ".") {
                let Some(Token::Ident(property)) = self.tokens.get(after + 1) else {
                    return false;
                };
                if !matches!(
                    property.to_ascii_lowercase().as_str(),
                    "rawvalue" | "value" | "formattedvalue"
                ) {
                    return false;
                }
                after += 2;
            }
            end = after;
        }
        matches!(self.tokens.get(end), Some(Token::Symbol(symbol)) if symbol == "=")
    }

    fn path_end(&self, start: usize) -> Option<usize> {
        let Some(Token::Ident(_)) = self.tokens.get(start) else {
            return None;
        };
        let mut index = start + 1;
        loop {
            match self.tokens.get(index) {
                Some(Token::Symbol(symbol)) if symbol == "." => match self.tokens.get(index + 1) {
                    Some(Token::Ident(_)) => index += 2,
                    _ => return None,
                },
                Some(Token::Symbol(symbol)) if symbol == "[" => {
                    let wildcard = matches!(
                        self.tokens.get(index + 1),
                        Some(Token::Symbol(star)) if star == "*"
                    );
                    if wildcard {
                        match self.tokens.get(index + 2) {
                            Some(Token::Symbol(close)) if close == "]" => index += 3,
                            _ => return None,
                        }
                    } else {
                        match self.tokens.get(index + 1) {
                            Some(Token::Number(number))
                                if number.fract() == 0.0
                                    && *number >= 0.0
                                    && *number <= MAX_SOM_INDEX as f64 =>
                            {
                                match self.tokens.get(index + 2) {
                                    Some(Token::Symbol(close)) if close == "]" => index += 3,
                                    _ => return None,
                                }
                            }
                            _ => return None,
                        }
                    }
                }
                _ => return Some(index),
            }
        }
    }

    fn read_path_tokens(&mut self) -> Result<String, String> {
        let Some(end) = self.path_end(self.pos) else {
            return Err("malformed FormCalc reference".to_string());
        };
        let mut raw = String::new();
        while self.pos < end {
            match self.bump() {
                Some(Token::Ident(name)) => raw.push_str(&name),
                Some(Token::Symbol(symbol)) if symbol == "." => raw.push('.'),
                Some(Token::Symbol(symbol)) if symbol == "[" => {
                    raw.push('[');
                    if self.peek_symbol("*") {
                        self.bump();
                        raw.push('*');
                    } else {
                        match self.bump() {
                            Some(Token::Number(number)) => raw.push_str(&format_number(number)),
                            _ => return Err("malformed FormCalc index".to_string()),
                        }
                    }
                    match self.bump() {
                        Some(Token::Symbol(symbol)) if symbol == "]" => raw.push(']'),
                        _ => return Err("malformed FormCalc index".to_string()),
                    }
                }
                _ => return Err("malformed FormCalc reference".to_string()),
            }
        }
        Ok(raw)
    }

    fn parse_assignment(&mut self) -> Result<Value, String> {
        let path_end = self
            .path_end(self.pos)
            .ok_or_else(|| "malformed FormCalc assignment target".to_string())?;
        let is_resolve_call = matches!(
            self.tokens.get(path_end),
            Some(Token::Symbol(symbol)) if symbol == "("
        ) && matches!(
            self.tokens.get(path_end.saturating_sub(1)),
            Some(Token::Ident(name)) if name.eq_ignore_ascii_case("resolveNode")
        );
        let raw = if is_resolve_call {
            let _prefix = self.read_path_tokens()?;
            self.bump_symbol("(")?;
            self.enter()?;
            let args = self.parse_args_until_close();
            self.leave();
            let args = args?;
            if args.len() != 1 {
                return Err("resolveNode expects one path argument".to_string());
            }
            let path = args[0].text()?;
            if self.peek_symbol(".") {
                self.bump();
                match self.bump() {
                    Some(Token::Ident(property))
                        if matches!(
                            property.to_ascii_lowercase().as_str(),
                            "rawvalue" | "value" | "formattedvalue"
                        ) => {}
                    _ => return Err("unsupported FormCalc assignment property".to_string()),
                }
            }
            path
        } else {
            self.read_path_tokens()?
        };
        self.bump_symbol("=")?;
        let value = self.expression()?;
        if !is_resolve_call && !raw.contains('.') && !raw.contains('[') {
            if self.locals.contains_key(&raw) {
                self.locals.insert(raw, value.clone());
                return Ok(value);
            }
        }
        self.ctx.write_reference(&raw, value)
    }

    fn parse_if(&mut self) -> Result<Option<Value>, String> {
        self.enter()?;
        let result = (|| {
            if !self.bump_keyword("if") {
                return Err("expected if".to_string());
            }
            let condition = self.expression()?;
            self.skip_newlines();
            if !self.bump_keyword("then") {
                return Err("expected then".to_string());
            }
            let mut selected = condition.truthy();
            let mut value = None;
            if selected {
                value = self.parse_block(&["elseif", "else", "endif"])?;
                if self.flow.is_some() {
                    self.skip_block(&["endif"])?;
                    if !self.bump_keyword("endif") {
                        return Err("expected endif".to_string());
                    }
                    return Ok(value);
                }
            } else {
                self.skip_block(&["elseif", "else", "endif"])?;
            }
            while self.bump_keyword("elseif") {
                let condition = self.expression()?;
                self.skip_newlines();
                if !self.bump_keyword("then") {
                    return Err("expected then".to_string());
                }
                if selected {
                    self.skip_block(&["elseif", "else", "endif"])?;
                    continue;
                }
                if condition.truthy() {
                    selected = true;
                    value = self.parse_block(&["elseif", "else", "endif"])?;
                    if self.flow.is_some() {
                        self.skip_block(&["endif"])?;
                        if !self.bump_keyword("endif") {
                            return Err("expected endif".to_string());
                        }
                        return Ok(value);
                    }
                } else {
                    self.skip_block(&["elseif", "else", "endif"])?;
                }
            }
            if self.bump_keyword("else") {
                if selected {
                    self.skip_block(&["endif"])?;
                } else {
                    value = self.parse_block(&["endif"])?;
                    if self.flow.is_some() {
                        self.skip_block(&["endif"])?;
                    }
                }
            }
            if !self.bump_keyword("endif") {
                return Err("expected endif".to_string());
            }
            Ok(value)
        })();
        self.leave();
        result
    }

    fn skip_block(&mut self, stops: &[&str]) -> Result<(), String> {
        let mut blocks: Vec<&'static str> = Vec::new();
        self.skip_separators();
        while self.peek().is_some() {
            if blocks.is_empty() && stops.iter().any(|keyword| self.peek_keyword(keyword)) {
                break;
            }
            if self.looks_like_if_statement() {
                blocks.push("endif");
                self.step()?;
                self.bump();
                continue;
            }
            if self.peek_keyword("while") {
                blocks.push("endwhile");
                self.step()?;
                self.bump();
                continue;
            }
            if self.peek_keyword("for") {
                blocks.push("endfor");
                self.step()?;
                self.bump();
                continue;
            }
            if self.peek_keyword("foreach") {
                blocks.push("endforeach");
                self.step()?;
                self.bump();
                continue;
            }
            if let Some(end) = blocks.last().copied() {
                if self.peek_keyword(end) {
                    blocks.pop();
                    self.step()?;
                    self.bump();
                    continue;
                }
            }
            self.step()?;
            self.bump();
        }
        Ok(())
    }

    fn parse_block(&mut self, stops: &[&str]) -> Result<Option<Value>, String> {
        let mut last = None;
        self.skip_separators();
        while self.peek().is_some() && !stops.iter().any(|keyword| self.peek_keyword(keyword)) {
            self.step()?;
            if let Some(value) = self.parse_statement()? {
                last = Some(value);
            }
            if self.flow.is_some() {
                break;
            }
            self.skip_separators();
        }
        Ok(last)
    }

    fn parse_var(&mut self) -> Result<Option<Value>, String> {
        if !self.bump_keyword("var") {
            return Err("expected var".to_string());
        }
        let Some(Token::Ident(name)) = self.bump() else {
            return Err("expected variable name after var".to_string());
        };
        let value = if self.peek_symbol("=") {
            self.bump();
            self.expression()?
        } else {
            Value::Null
        };
        self.declare_local(&name, value.clone())?;
        Ok(Some(value))
    }

    fn declare_local(&mut self, name: &str, value: Value) -> Result<(), String> {
        if !self.locals.contains_key(name) && self.locals.len() >= MAX_XFA_FORMCALC_LOCALS {
            return Err(format!(
                "script exceeds {MAX_XFA_FORMCALC_LOCALS} FormCalc local variables"
            ));
        }
        self.locals.insert(name.to_string(), value);
        Ok(())
    }

    fn local_number(&self, name: &str) -> Result<f64, String> {
        let Some(value) = self.locals.get(name) else {
            return Err(format!("unknown FormCalc local {name:?}"));
        };
        let number = value.number()?;
        if !number.is_finite() {
            return Err("non-finite loop value".to_string());
        }
        Ok(number)
    }

    fn skip_newlines(&mut self) {
        while matches!(self.peek(), Some(Token::Newline)) {
            self.pos += 1;
        }
    }

    fn for_loop(
        &mut self,
        name: String,
        start: f64,
        limit: f64,
        step: f64,
        upto: bool,
        body_start: usize,
    ) -> Result<Option<Value>, String> {
        self.declare_local(&name, Value::Number(start))?;
        let mut last = None;
        let mut iterations = 0usize;
        loop {
            let current = self.local_number(&name)?;
            let condition = if upto {
                current <= limit
            } else {
                current >= limit
            };
            if !condition {
                if !self.peek_keyword("endfor") {
                    self.pos = body_start;
                    self.skip_block(&["endfor"])?;
                }
                break;
            }
            if iterations >= MAX_XFA_FORMCALC_LOOP_ITERATIONS {
                return Err(format!(
                    "loop exceeds {MAX_XFA_FORMCALC_LOOP_ITERATIONS} FormCalc iterations"
                ));
            }
            iterations += 1;
            self.step()?;
            self.pos = body_start;
            if let Some(value) = self.parse_block(&["endfor"])? {
                last = Some(value);
            }
            if let Some(flow) = self.flow.take() {
                if !self.peek_keyword("endfor") {
                    self.skip_block(&["endfor"])?;
                }
                match flow {
                    Flow::Break => break,
                    Flow::Continue => {}
                    Flow::Return(_) | Flow::Exit => {
                        self.flow = Some(flow);
                        break;
                    }
                }
            }
            let current = self.local_number(&name)?;
            let next = if upto { current + step } else { current - step };
            if !next.is_finite() {
                return Err("for loop counter is out of range".to_string());
            }
            self.declare_local(&name, Value::Number(next))?;
        }
        if !self.bump_keyword("endfor") {
            return Err("expected endfor".to_string());
        }
        Ok(last)
    }

    fn parse_for(&mut self) -> Result<Option<Value>, String> {
        self.enter()?;
        let result = (|| {
            if !self.bump_keyword("for") {
                return Err("expected for".to_string());
            }
            let Some(Token::Ident(name)) = self.bump() else {
                return Err("expected loop variable after for".to_string());
            };
            self.bump_symbol("=")?;
            let start_value = self.expression()?;
            self.skip_newlines();
            let upto = if self.bump_keyword("upto") {
                true
            } else if self.bump_keyword("downto") {
                false
            } else {
                return Err("expected upto or downto".to_string());
            };
            let limit_value = self.expression()?;
            self.skip_newlines();
            let step_value = if self.bump_keyword("step") {
                let value = self.expression()?;
                self.skip_newlines();
                value
            } else {
                Value::Number(1.0)
            };
            if !self.bump_keyword("do") {
                return Err("expected do in for loop".to_string());
            }
            let start = start_value.number()?;
            let limit = limit_value.number()?;
            let step = step_value.number()?.abs();
            if !start.is_finite() || !limit.is_finite() || !step.is_finite() || step <= 0.0 {
                return Err("for loop bounds must be finite and step positive".to_string());
            }
            let body_start = self.pos;
            self.for_loop(name, start, limit, step, upto, body_start)
        })();
        self.leave();
        result
    }

    fn at_statement_end(&self) -> bool {
        match self.peek() {
            None | Some(Token::Newline) => true,
            Some(Token::Symbol(symbol)) if symbol == ";" => true,
            Some(Token::Ident(name))
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "elseif" | "else" | "endif" | "endfor" | "endwhile" | "endforeach"
                ) =>
            {
                true
            }
            _ => false,
        }
    }

    fn parse_do_block(&mut self) -> Result<Option<Value>, String> {
        self.enter()?;
        let result = (|| {
            if !self.bump_keyword("do") {
                return Err("expected do".to_string());
            }
            let value = self.parse_block(&["end"])?;
            if !self.bump_keyword("end") {
                return Err("expected end".to_string());
            }
            Ok(value)
        })();
        self.leave();
        result
    }

    fn parse_return(&mut self) -> Result<Option<Value>, String> {
        if !self.bump_keyword("return") {
            return Err("expected return".to_string());
        }
        if self.at_statement_end() {
            self.flow = Some(Flow::Return(None));
            return Ok(None);
        }
        let value = self.expression()?;
        self.flow = Some(Flow::Return(Some(value)));
        Ok(None)
    }

    fn scan_function(
        tokens: &[Token],
        start: usize,
    ) -> Result<(String, Vec<String>, usize, usize), String> {
        let Some(Token::Ident(keyword)) = tokens.get(start) else {
            return Err("expected func".to_string());
        };
        if !keyword.eq_ignore_ascii_case("func") {
            return Err("expected func".to_string());
        }
        let mut index = start + 1;
        let Some(Token::Ident(name)) = tokens.get(index) else {
            return Err("expected function name after func".to_string());
        };
        let name = name.clone();
        index += 1;
        match tokens.get(index) {
            Some(Token::Symbol(symbol)) if symbol == "(" => index += 1,
            _ => return Err("expected '(' after function name".to_string()),
        }
        let mut params = Vec::new();
        loop {
            while matches!(tokens.get(index), Some(Token::Newline)) {
                index += 1;
            }
            match tokens.get(index) {
                Some(Token::Symbol(symbol)) if symbol == ")" => {
                    index += 1;
                    break;
                }
                Some(Token::Ident(param)) => {
                    if params.iter().any(|existing| existing == param) {
                        return Err(format!("duplicate function parameter {param:?}"));
                    }
                    if params.len() >= MAX_XFA_FORMCALC_LOCALS {
                        return Err(format!(
                            "function exceeds {MAX_XFA_FORMCALC_LOCALS} parameters"
                        ));
                    }
                    params.push(param.clone());
                    index += 1;
                    while matches!(tokens.get(index), Some(Token::Newline)) {
                        index += 1;
                    }
                    if matches!(tokens.get(index), Some(Token::Symbol(symbol)) if symbol == ",")
                    {
                        index += 1;
                        continue;
                    }
                    match tokens.get(index) {
                        Some(Token::Symbol(symbol)) if symbol == ")" => {
                            index += 1;
                            break;
                        }
                        _ => {
                            return Err(
                                "expected ',' or ')' in function definition".to_string()
                            );
                        }
                    }
                }
                _ => {
                    return Err("expected parameter name in function definition".to_string());
                }
            }
        }
        while matches!(tokens.get(index), Some(Token::Newline)) {
            index += 1;
        }
        match tokens.get(index) {
            Some(Token::Ident(word)) if word.eq_ignore_ascii_case("do") => index += 1,
            _ => return Err("expected do after function signature".to_string()),
        }
        let body_start = index;
        let mut body_end = None;
        while index < tokens.len() {
            if matches!(&tokens[index], Token::Ident(keyword) if keyword.eq_ignore_ascii_case("endfunc"))
            {
                body_end = Some(index);
                break;
            }
            index += 1;
        }
        let Some(body_end) = body_end else {
            return Err("expected endfunc".to_string());
        };
        Ok((name, params, body_start, body_end))
    }

    fn register_function(
        &mut self,
        name: &str,
        params: Vec<String>,
        body: Vec<Token>,
    ) -> Result<(), String> {
        register_function_definition(self.ctx.functions, name, params, body)
    }

    fn pre_register_functions(&mut self) -> Result<(), String> {
        let tokens = self.tokens.clone();
        let mut index = 0usize;
        while index < tokens.len() {
            let is_function = matches!(&tokens[index], Token::Ident(keyword) if keyword.eq_ignore_ascii_case("func"))
                && !matches!(
                    tokens.get(index.wrapping_sub(1)),
                    Some(Token::Symbol(symbol)) if symbol == "." || symbol == "[" || symbol == "!"
                );
            if is_function {
                let (name, params, body_start, body_end) =
                    Self::scan_function(&tokens, index)?;
                self.register_function(&name, params, tokens[body_start..body_end].to_vec())?;
                index = body_end + 1;
                continue;
            }
            index += 1;
        }
        Ok(())
    }

    fn parse_function(&mut self) -> Result<Option<Value>, String> {
        self.enter()?;
        let result = (|| {
            let (name, params, body_start, body_end) =
                Self::scan_function(&self.tokens, self.pos)?;
            let body = self.tokens[body_start..body_end].to_vec();
            self.pos = body_end + 1;
            self.register_function(&name, params, body)?;
            Ok(None)
        })();
        self.leave();
        result
    }

    fn call_user_function(&mut self, key: &str, args: Vec<Value>) -> Result<Value, String> {
        let Some(function) = self.ctx.functions.get(key).cloned() else {
            return Err(format!("unsupported function {key}"));
        };
        if args.len() != function.params.len() {
            return Err(format!(
                "function {key} expects {} arguments, got {}",
                function.params.len(),
                args.len()
            ));
        }
        let mut locals = BTreeMap::new();
        for (name, value) in function.params.iter().zip(args) {
            locals.insert(name.clone(), value);
        }
        let depth = self.depth;
        let ctx = &mut *self.ctx;
        let mut nested = Interpreter {
            tokens: function.body,
            pos: 0,
            ctx,
            depth,
            locals,
            flow: None,
        };
        let last = nested.run_body()?;
        Ok(last.unwrap_or(Value::Null))
    }

    fn flatten_foreach_values(values: Vec<Value>) -> Result<Vec<Value>, String> {
        let mut out = Vec::new();
        let mut stack: Vec<Value> = values.into_iter().rev().collect();
        while let Some(value) = stack.pop() {
            match value {
                Value::Series(nested) => {
                    if stack.len().saturating_add(nested.len()) > MAX_XFA_FORMCALC_LOOP_ITERATIONS {
                        return Err(format!(
                            "loop exceeds {MAX_XFA_FORMCALC_LOOP_ITERATIONS} FormCalc iterations"
                        ));
                    }
                    stack.extend(nested.into_iter().rev());
                }
                Value::Null => {}
                other => {
                    if out.len() >= MAX_XFA_FORMCALC_LOOP_ITERATIONS {
                        return Err(format!(
                            "loop exceeds {MAX_XFA_FORMCALC_LOOP_ITERATIONS} FormCalc iterations"
                        ));
                    }
                    out.push(other);
                }
            }
        }
        Ok(out)
    }

    fn parse_foreach(&mut self) -> Result<Option<Value>, String> {
        self.enter()?;
        let result = (|| {
            if !self.bump_keyword("foreach") {
                return Err("expected foreach".to_string());
            }
            let Some(Token::Ident(name)) = self.bump() else {
                return Err("expected loop variable after foreach".to_string());
            };
            if !self.bump_keyword("in") {
                return Err("expected in after foreach variable".to_string());
            }
            let source = self.expression()?;
            self.skip_newlines();
            if !self.bump_keyword("do") {
                return Err("expected do in foreach loop".to_string());
            }
            let items = match source {
                Value::Series(values) => Self::flatten_foreach_values(values)?,
                Value::Null => Vec::new(),
                other => vec![other],
            };
            let body_start = self.pos;
            let mut last = None;
            let mut iterations = 0usize;
            if items.is_empty() {
                if !self.peek_keyword("endforeach") {
                    self.pos = body_start;
                    self.skip_block(&["endforeach"])?;
                }
            } else {
                for item in items {
                    if iterations >= MAX_XFA_FORMCALC_LOOP_ITERATIONS {
                        return Err(format!(
                            "loop exceeds {MAX_XFA_FORMCALC_LOOP_ITERATIONS} FormCalc iterations"
                        ));
                    }
                    iterations += 1;
                    self.step()?;
                    self.declare_local(&name, item)?;
                    self.pos = body_start;
                    if let Some(value) = self.parse_block(&["endforeach"])? {
                        last = Some(value);
                    }
                    if let Some(flow) = self.flow.take() {
                        if !self.peek_keyword("endforeach") {
                            self.skip_block(&["endforeach"])?;
                        }
                        match flow {
                            Flow::Break => break,
                            Flow::Continue => {}
                            Flow::Return(_) | Flow::Exit => {
                                self.flow = Some(flow);
                                break;
                            }
                        }
                    }
                }
            }
            if !self.bump_keyword("endforeach") {
                return Err("expected endforeach".to_string());
            }
            Ok(last)
        })();
        self.leave();
        result
    }

    fn find_while_body_start(&self, header_start: usize) -> Result<usize, String> {
        if !matches!(self.tokens.get(header_start), Some(Token::Symbol(symbol)) if symbol == "(") {
            return Err("expected '(' after while".to_string());
        }
        let mut depth = 1usize;
        let mut index = header_start + 1;
        while let Some(token) = self.tokens.get(index) {
            match token {
                Token::Symbol(symbol) if symbol == "(" => depth += 1,
                Token::Symbol(symbol) if symbol == ")" => {
                    depth -= 1;
                    if depth == 0 {
                        index += 1;
                        break;
                    }
                }
                _ => {}
            }
            index += 1;
        }
        if depth != 0 {
            return Err("unterminated while condition".to_string());
        }
        while matches!(self.tokens.get(index), Some(Token::Newline)) {
            index += 1;
        }
        match self.tokens.get(index) {
            Some(Token::Ident(name)) if name.eq_ignore_ascii_case("do") => Ok(index + 1),
            _ => Err("expected do after while condition".to_string()),
        }
    }

    fn parse_while(&mut self) -> Result<Option<Value>, String> {
        self.enter()?;
        let result = (|| {
            if !self.bump_keyword("while") {
                return Err("expected while".to_string());
            }
            self.skip_newlines();
            let header_start = self.pos;
            let body_start = self.find_while_body_start(header_start)?;
            let mut last = None;
            let mut iterations = 0usize;
            loop {
                self.pos = header_start;
                self.bump_symbol("(")?;
                let condition = self.expression()?;
                self.skip_expression_newlines();
                self.bump_symbol(")")?;
                self.skip_newlines();
                if !self.bump_keyword("do") {
                    return Err("expected do after while condition".to_string());
                }
                if !condition.truthy() {
                    if !self.peek_keyword("endwhile") {
                        self.pos = body_start;
                        self.skip_block(&["endwhile"])?;
                    }
                    break;
                }
                if iterations >= MAX_XFA_FORMCALC_LOOP_ITERATIONS {
                    return Err(format!(
                        "loop exceeds {MAX_XFA_FORMCALC_LOOP_ITERATIONS} FormCalc iterations"
                    ));
                }
                iterations += 1;
                self.step()?;
                self.pos = body_start;
                if let Some(value) = self.parse_block(&["endwhile"])? {
                    last = Some(value);
                }
                if let Some(flow) = self.flow.take() {
                    if !self.peek_keyword("endwhile") {
                        self.skip_block(&["endwhile"])?;
                    }
                    match flow {
                        Flow::Break => break,
                        Flow::Continue => {}
                        Flow::Return(_) | Flow::Exit => {
                            self.flow = Some(flow);
                            break;
                        }
                    }
                }
            }
            if !self.bump_keyword("endwhile") {
                return Err("expected endwhile".to_string());
            }
            Ok(last)
        })();
        self.leave();
        result
    }

    fn expression(&mut self) -> Result<Value, String> {
        self.or_expression()
    }

    fn or_expression(&mut self) -> Result<Value, String> {
        let mut left = self.and_expression()?;
        loop {
            let keyword = self.peek_keyword("or") || self.peek_symbol("||");
            if !keyword {
                break;
            }
            self.bump();
            let right = self.and_expression()?;
            left = Value::Bool(left.truthy() || right.truthy());
        }
        Ok(left)
    }

    fn and_expression(&mut self) -> Result<Value, String> {
        let mut left = self.not_expression()?;
        loop {
            let keyword = self.peek_keyword("and") || self.peek_symbol("&&");
            if !keyword {
                break;
            }
            self.bump();
            let right = self.not_expression()?;
            left = Value::Bool(left.truthy() && right.truthy());
        }
        Ok(left)
    }

    fn not_expression(&mut self) -> Result<Value, String> {
        if self.peek_keyword("not") || self.peek_symbol("!") {
            self.bump();
            let value = self.not_expression()?;
            return Ok(Value::Bool(!value.truthy()));
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Result<Value, String> {
        let mut left = self.additive()?;
        loop {
            let Some(operator) = self.comparison_operator() else {
                break;
            };
            self.bump();
            let right = self.additive()?;
            left = Value::Bool(compare(&left, &right, &operator)?);
        }
        Ok(left)
    }

    fn comparison_operator(&self) -> Option<String> {
        let token = self.peek()?;
        match token {
            Token::Symbol(symbol)
                if matches!(
                    symbol.as_str(),
                    "=" | "==" | "!=" | "<>" | "<" | "<=" | ">" | ">="
                ) =>
            {
                Some(symbol.clone())
            }
            Token::Ident(name) => {
                let lower = name.to_ascii_lowercase();
                matches!(lower.as_str(), "eq" | "ne" | "lt" | "le" | "gt" | "ge").then_some(lower)
            }
            _ => None,
        }
    }

    fn additive(&mut self) -> Result<Value, String> {
        let mut left = self.multiplicative()?;
        loop {
            let operator = if self.peek_symbol("+") {
                "+"
            } else if self.peek_symbol("-") {
                "-"
            } else if self.peek_symbol("&") {
                "&"
            } else {
                break;
            };
            self.bump();
            let right = self.multiplicative()?;
            left = match operator {
                "+" => match (left.maybe_number(), right.maybe_number()) {
                    (Some(a), Some(b)) => numeric(a + b)?,
                    _ => Value::Text(check_string(format!("{}{}", left.text()?, right.text()?))?),
                },
                "-" => {
                    let a = left.number()?;
                    let b = right.number()?;
                    numeric(a - b)?
                }
                "&" => Value::Text(check_string(format!("{}{}", left.text()?, right.text()?))?),
                _ => unreachable!(),
            };
        }
        Ok(left)
    }

    fn multiplicative(&mut self) -> Result<Value, String> {
        let mut left = self.unary()?;
        loop {
            let operator = if self.peek_symbol("*") {
                "*"
            } else if self.peek_symbol("/") {
                "/"
            } else if self.peek_symbol("%") || self.peek_keyword("mod") {
                "%"
            } else {
                break;
            };
            self.bump();
            let right = self.unary()?;
            let a = left.number()?;
            let b = right.number()?;
            left = match operator {
                "*" => numeric(a * b)?,
                "/" => {
                    if b == 0.0 {
                        return Err("division by zero".to_string());
                    }
                    numeric(a / b)?
                }
                "%" => {
                    if b == 0.0 {
                        return Err("modulo by zero".to_string());
                    }
                    numeric(a % b)?
                }
                _ => unreachable!(),
            };
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Value, String> {
        if self.peek_symbol("-") {
            self.bump();
            let value = self.unary()?;
            return numeric(-value.number()?);
        }
        if self.peek_symbol("+") {
            self.bump();
            let value = self.unary()?;
            return numeric(value.number()?);
        }
        self.primary()
    }

    fn skip_expression_newlines(&mut self) {
        while matches!(self.peek(), Some(Token::Newline)) {
            self.pos += 1;
        }
    }

    fn parse_args_until_close(&mut self) -> Result<Vec<Value>, String> {
        let mut args = Vec::new();
        self.skip_expression_newlines();
        if self.peek_symbol(")") {
            self.bump();
            return Ok(args);
        }
        loop {
            self.step()?;
            let value = self.expression()?;
            args.push(value);
            self.skip_expression_newlines();
            if self.peek_symbol(",") {
                self.bump();
                self.skip_expression_newlines();
                continue;
            }
            self.bump_symbol(")")?;
            break;
        }
        Ok(args)
    }

    fn call_named_function(&mut self, name: &str) -> Result<Value, String> {
        self.enter()?;
        let result = (|| {
            self.bump_symbol("(")?;
            let lower = name.to_ascii_lowercase();
            if lower == "exists" {
                self.skip_expression_newlines();
                if matches!(self.peek(), Some(Token::String(_))) {
                    let _ = self.expression()?;
                    self.skip_expression_newlines();
                    self.bump_symbol(")")?;
                    return Ok(Value::Bool(false));
                }
                if let Some(end) = self.path_end(self.pos) {
                    let mut after = end;
                    while matches!(self.tokens.get(after), Some(Token::Newline)) {
                        after += 1;
                    }
                    let ends_argument = matches!(
                        self.tokens.get(after),
                        Some(Token::Symbol(symbol)) if symbol == ")" || symbol == ","
                    );
                    if ends_argument {
                        let raw = self.read_path_tokens()?;
                        self.skip_expression_newlines();
                        if self.peek_symbol(",") {
                            self.bump();
                            self.skip_expression_newlines();
                            let _ = self.parse_args_until_close()?;
                        } else {
                            self.bump_symbol(")")?;
                        }
                        return Ok(Value::Bool(self.ctx.reference_exists(&raw)));
                    }
                }
                let args = self.parse_args_until_close()?;
                return Ok(Value::Bool(
                    args.first()
                        .map(|value| !matches!(value, Value::Null))
                        .unwrap_or(false),
                ));
            }
            let args = self.parse_args_until_close()?;
            if lower == "eval" {
                let value = self.eval_builtin(args)?;
                return Ok(value);
            }
            let lower = name.to_ascii_lowercase();
            if self.ctx.functions.contains_key(&lower) {
                return self.call_user_function(&lower, args);
            }
            let mut host = self.ctx.builtin_host();
            formcalc_builtins::call(name, args, &mut host)
        })();
        self.leave();
        result
    }

    fn eval_builtin(&mut self, args: Vec<Value>) -> Result<Value, String> {
        if args.len() != 1 {
            return Err(format!("Eval expects 1..=1 arguments, got {}", args.len()));
        }
        if matches!(args[0], Value::Null) {
            return Ok(Value::Null);
        }
        let source = args[0].text()?;
        if source.len() > MAX_XFA_FORMCALC_STRING_BYTES {
            return Err(format!(
                "string value exceeds {MAX_XFA_FORMCALC_STRING_BYTES} bytes"
            ));
        }
        if source.is_empty() {
            return Ok(Value::Null);
        }
        self.eval_nested(&source)
    }

    fn eval_nested(&mut self, source: &str) -> Result<Value, String> {
        if self.ctx.eval_depth >= MAX_XFA_FORMCALC_EVAL_DEPTH {
            return Err(format!(
                "Eval exceeds {MAX_XFA_FORMCALC_EVAL_DEPTH} nested evaluations"
            ));
        }
        self.ctx.eval_depth += 1;
        let depth = self.depth;
        let result = {
            let ctx = &mut *self.ctx;
            (|| -> Result<Value, String> {
                let tokens = tokenize(source, &mut ctx.tokens_used)
                    .map_err(|error| format!("Eval: {error}"))?;
                let mut nested = Interpreter {
                    tokens,
                    pos: 0,
                    ctx,
                    depth,
                    locals: BTreeMap::new(),
                    flow: None,
                };
                let last = nested.run().map_err(|error| format!("Eval: {error}"))?;
                Ok(last.unwrap_or(Value::Null))
            })()
        };
        self.ctx.eval_depth -= 1;
        result
    }

    fn parse_property_suffix(&mut self, raw: &str) -> Result<Value, String> {
        if self.peek_symbol(".") {
            self.bump();
            match self.bump() {
                Some(Token::Ident(property)) => {
                    let lower = property.to_ascii_lowercase();
                    match lower.as_str() {
                        "isnull" => return Ok(Value::Bool(!self.ctx.reference_exists(raw))),
                        "rawvalue" | "value" | "formattedvalue" => {}
                        _ => return Err(format!("unsupported property {property}")),
                    }
                }
                _ => return Err("malformed FormCalc property access".to_string()),
            }
        }
        self.ctx.read_reference(raw)
    }

    fn primary(&mut self) -> Result<Value, String> {
        self.step()?;
        match self.bump() {
            Some(Token::Number(value)) => Ok(Value::Number(value)),
            Some(Token::String(value)) => Ok(Value::Text(value)),
            Some(Token::Ident(name)) => {
                let lower = name.to_ascii_lowercase();
                match lower.as_str() {
                    "true" => return Ok(Value::Bool(true)),
                    "false" => return Ok(Value::Bool(false)),
                    "null" => return Ok(Value::Null),
                    _ => {}
                }
                if self.peek_symbol("(") {
                    return self.call_named_function(&name);
                }
                let mut raw = name;
                loop {
                    if self.peek_symbol(".") {
                        self.bump();
                        match self.bump() {
                            Some(Token::Ident(part)) => {
                                raw.push('.');
                                raw.push_str(&part);
                            }
                            _ => return Err("malformed FormCalc reference".to_string()),
                        }
                    } else if self.peek_symbol("[") {
                        self.bump();
                        let index = if self.peek_symbol("*") {
                            self.bump();
                            "*".to_string()
                        } else {
                            match self.bump() {
                                Some(Token::Number(number))
                                    if number.fract() == 0.0
                                        && number >= 0.0
                                        && number <= MAX_SOM_INDEX as f64 =>
                                {
                                    format_number(number)
                                }
                                _ => return Err("malformed FormCalc index".to_string()),
                            }
                        };
                        self.bump_symbol("]")?;
                        raw.push('[');
                        raw.push_str(&index);
                        raw.push(']');
                    } else {
                        break;
                    }
                }
                if self.peek_symbol("(") {
                    let last = raw.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
                    if last == "resolvenode" {
                        self.enter()?;
                        let result = (|| {
                            self.bump_symbol("(")?;
                            let args = self.parse_args_until_close()?;
                            if args.len() != 1 {
                                return Err("resolveNode expects one path argument".to_string());
                            }
                            let path = args[0].text()?;
                            self.parse_property_suffix(&path)
                        })();
                        self.leave();
                        return result;
                    }
                    return Err(format!("unsupported function {raw}"));
                }
                if !raw.contains('.') && !raw.contains('[') {
                    if let Some(value) = self.locals.get(&raw) {
                        return Ok(value.clone());
                    }
                }
                // A property suffix such as `A.rawValue` was already folded
                // into `raw`; reads canonicalise and strip properties.
                self.ctx.read_reference(&raw)
            }
            Some(Token::Symbol(symbol)) if symbol == "(" => {
                self.enter()?;
                let value = self.expression()?;
                let closed = self.bump_symbol(")");
                self.leave();
                closed?;
                Ok(value)
            }
            Some(Token::Newline) => {
                while matches!(self.peek(), Some(Token::Newline)) {
                    self.pos += 1;
                }
                self.primary()
            }
            Some(other) => Err(format!("unsupported FormCalc token {other:?}")),
            None => Err("unexpected end of FormCalc script".to_string()),
        }
    }
}

fn numeric(value: f64) -> Result<Value, String> {
    if !value.is_finite() {
        return Err("non-finite arithmetic result".to_string());
    }
    Ok(Value::Number(value))
}

fn compare(left: &Value, right: &Value, operator: &str) -> Result<bool, String> {
    let ordering = match (left.maybe_number(), right.maybe_number()) {
        (Some(a), Some(b)) => a.partial_cmp(&b),
        _ => Some(left.text()?.cmp(&right.text()?)),
    };
    let Some(ordering) = ordering else {
        return Ok(matches!(operator, "!=" | "<>" | "ne"));
    };
    Ok(match operator {
        "=" | "==" | "eq" => ordering.is_eq(),
        "!=" | "<>" | "ne" => ordering.is_ne(),
        "<" | "lt" => ordering.is_lt(),
        "<=" | "le" => ordering.is_le(),
        ">" | "gt" => ordering.is_gt(),
        ">=" | "ge" => ordering.is_ge(),
        _ => return Err(format!("unsupported FormCalc operator {operator}")),
    })
}

#[cfg(test)]
pub(crate) fn evaluate<'h>(
    source: &str,
    entries: &[PathEntry],
    repeatable_paths: &BTreeSet<String>,
    target_path: &str,
    state: &mut BTreeMap<String, String>,
    writes: &mut BTreeMap<String, String>,
    defaults: &BTreeMap<String, String>,
    clock: crate::XfaFormCalcClock,
    host_call: &'h mut dyn FnMut(&str, &[String]) -> Result<String, String>,
) -> Result<FormCalcOutcome, String> {
    evaluate_with_timezone(
        source,
        entries,
        repeatable_paths,
        target_path,
        state,
        writes,
        defaults,
        clock,
        0,
        host_call,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_with_timezone<'h>(
    source: &str,
    entries: &[PathEntry],
    repeatable_paths: &BTreeSet<String>,
    target_path: &str,
    state: &mut BTreeMap<String, String>,
    writes: &mut BTreeMap<String, String>,
    defaults: &BTreeMap<String, String>,
    clock: crate::XfaFormCalcClock,
    timezone_offset_minutes: i32,
    host_call: &'h mut dyn FnMut(&str, &[String]) -> Result<String, String>,
) -> Result<FormCalcOutcome, String> {
    let mut functions = FunctionTable::default();
    evaluate_with_timezone_and_functions(
        source,
        entries,
        repeatable_paths,
        target_path,
        state,
        writes,
        defaults,
        clock,
        timezone_offset_minutes,
        host_call,
        &mut functions,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_with_timezone_and_functions<'h>(
    source: &str,
    entries: &[PathEntry],
    repeatable_paths: &BTreeSet<String>,
    target_path: &str,
    state: &mut BTreeMap<String, String>,
    writes: &mut BTreeMap<String, String>,
    defaults: &BTreeMap<String, String>,
    clock: crate::XfaFormCalcClock,
    timezone_offset_minutes: i32,
    host_call: &'h mut dyn FnMut(&str, &[String]) -> Result<String, String>,
    functions: &mut FunctionTable,
) -> Result<FormCalcOutcome, String> {
    let timezone_offset_minutes =
        formcalc_builtins::validate_timezone_offset_minutes(timezone_offset_minutes)?;
    let mut tokens_used = 0usize;
    let tokens = tokenize(source, &mut tokens_used)?;
    let mut ctx = Context {
        entries,
        repeatable_paths,
        target_path,
        state,
        writes,
        defaults,
        reset_data: false,
        clock,
        timezone_offset_minutes,
        host_call,
        host_calls: 0,
        steps: 0,
        tokens_used,
        eval_depth: 0,
        uuid_counter: 0,
        functions: &mut functions.functions,
    };
    let mut interpreter = Interpreter {
        tokens,
        pos: 0,
        ctx: &mut ctx,
        depth: 0,
        locals: BTreeMap::new(),
        flow: None,
    };
    let last = interpreter.run()?;
    let result = match last {
        Some(value) => Some(check_string(value.text()?)?),
        None => None,
    };
    Ok(FormCalcOutcome {
        result,
        reset_data: interpreter.ctx.reset_data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<PathEntry> {
        vec![
            PathEntry::new("form1".to_string(), "form1".to_string()),
            PathEntry::new("form1.Total".to_string(), "Total".to_string()),
            PathEntry::new("form1.Items".to_string(), "Items".to_string()),
            PathEntry::new("form1.Items.V".to_string(), "V".to_string()),
        ]
    }

    fn run(source: &str, target_path: &str) -> Result<String, String> {
        run_with_clock(
            source,
            target_path,
            crate::XfaFormCalcClock {
                date_serial: 1,
                time_millis: 0,
            },
        )
    }

    fn run_with_clock(
        source: &str,
        target_path: &str,
        clock: crate::XfaFormCalcClock,
    ) -> Result<String, String> {
        run_with_clock_and_offset(source, target_path, clock, 0)
    }

    fn run_with_clock_and_offset(
        source: &str,
        target_path: &str,
        clock: crate::XfaFormCalcClock,
        timezone_offset_minutes: i32,
    ) -> Result<String, String> {
        let entries = entries();
        let repeats = BTreeSet::from(["form1.Items".to_string()]);
        let mut state: BTreeMap<String, String> = BTreeMap::from([
            ("form1.Items[0].V".to_string(), "2".to_string()),
            ("form1.Items[1].V".to_string(), "3".to_string()),
            ("form1.Total".to_string(), "0".to_string()),
        ]);
        let defaults = state.clone();
        let mut writes = BTreeMap::new();
        let mut host_call =
            |_: &str, _: &[String]| Err("host calls are disabled in this test".to_string());
        let outcome = evaluate_with_timezone(
            source,
            &entries,
            &repeats,
            target_path,
            &mut state,
            &mut writes,
            &defaults,
            clock,
            timezone_offset_minutes,
            &mut host_call,
        )?;
        Ok(outcome.result.unwrap_or_default())
    }

    fn run_number(source: &str) -> f64 {
        run(source, "form1.Total")
            .unwrap()
            .parse::<f64>()
            .expect("numeric FormCalc result")
    }

    fn assert_close(actual: f64, expected: f64) {
        let tolerance = 1e-6 * expected.abs().max(1.0);
        assert!(
            (actual - expected).abs() <= tolerance,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn numeric_aggregate_and_string_builtins_match_reference_semantics() {
        assert_eq!(run("Sum(2, 4, 6, 8)", "form1.Total").unwrap(), "20");
        assert_eq!(run("Avg(1, 2, 3)", "form1.Total").unwrap(), "2");
        assert_eq!(run("Min(234, 15, 107)", "form1.Total").unwrap(), "15");
        assert_eq!(run("Max(234, 15, 107)", "form1.Total").unwrap(), "234");
        assert_eq!(run("Count(1, null, 3)", "form1.Total").unwrap(), "2");
        assert_eq!(
            run("Round(12.389764537, 4)", "form1.Total").unwrap(),
            "12.3898"
        );
        assert_eq!(run("Mod(64, -3)", "form1.Total").unwrap(), "1");
        assert_eq!(run("Abs(-3.5)", "form1.Total").unwrap(), "3.5");
        assert_eq!(
            run(
                "Concat(Left(\"ABCDEFGH\", 3), \"-\", Right(\"ABCDEFGH\", 2))",
                "form1.Total"
            )
            .unwrap(),
            "ABC-GH"
        );
        assert_eq!(run("Len(\"ABCDEFGH\")", "form1.Total").unwrap(), "8");
        assert_eq!(
            run("Upper(\"Tony Blue\")", "form1.Total").unwrap(),
            "TONY BLUE"
        );
        assert_eq!(
            run("Lower(\"Tony Blue\")", "form1.Total").unwrap(),
            "tony blue"
        );
        assert_eq!(run("Ltrim(\"   ABCD\")", "form1.Total").unwrap(), "ABCD");
        assert_eq!(run("Rtrim(\"ABCD   \")", "form1.Total").unwrap(), "ABCD");
        assert_eq!(
            run("Replace(\"ABCDEFGH\", \"D\")", "form1.Total").unwrap(),
            "ABCEFGH"
        );
        assert_eq!(
            run("Replace(\"Tony Blue\", \"Tony\", \"Chris\")", "form1.Total").unwrap(),
            "Chris Blue"
        );
        assert_eq!(
            run("Substr(\"ABCDEFG\", 5, 4)", "form1.Total").unwrap(),
            "EFG"
        );
        assert_eq!(
            run("Stuff(\"TonyBlue\", 5, 0, \" \")", "form1.Total").unwrap(),
            "Tony Blue"
        );
        assert_eq!(
            run("Stuff(\"ABCDEFGH\", 4, 2)", "form1.Total").unwrap(),
            "ABCFGH"
        );
        assert_eq!(run("At(\"ABCDEFGH\", \"F\")", "form1.Total").unwrap(), "6");
        assert_eq!(run("Space(3)", "form1.Total").unwrap(), "   ");
        assert_eq!(run("Str(4.532, 6, 4)", "form1.Total").unwrap(), "4.5320");
        assert_eq!(
            run(
                "Choose(3, \"Taxes\", \"Price\", \"Person\", \"Teller\")",
                "form1.Total"
            )
            .unwrap(),
            "Person"
        );
        assert_eq!(run("Oneof(3, 1, 25)", "form1.Total").unwrap(), "0");
        assert_eq!(
            run("Oneof(\"John\", \"Bill\", \"John\")", "form1.Total").unwrap(),
            "1"
        );
        assert_eq!(run("Within(1.5, 0, 2)", "form1.Total").unwrap(), "1");
        assert_eq!(run("HasValue(\" \")", "form1.Total").unwrap(), "0");
        assert_eq!(run("IsNull(Null)", "form1.Total").unwrap(), "1");
        assert_eq!(run("IsNull(0)", "form1.Total").unwrap(), "0");
        assert_eq!(run("IsNull(\"\")", "form1.Total").unwrap(), "0");
        assert_eq!(
            run("If(2 > 1, \"yes\", \"no\")", "form1.Total").unwrap(),
            "yes"
        );
        assert_eq!(
            run("Format(\"$9,999,999.99\", 1234567.89)", "form1.Total").unwrap(),
            "$1,234,567.89"
        );
        assert_eq!(
            run("Format(\"0.00%\", 0.5)", "form1.Total").unwrap(),
            "50.00%"
        );
        assert_eq!(
            run("Format(\"0.0%\", -0.125)", "form1.Total").unwrap(),
            "-12.5%"
        );
        assert_eq!(
            run("Format(\"$#,##0.00;($#,##0.00)\", -1234.56)", "form1.Total").unwrap(),
            "($1,234.56)"
        );
        assert_eq!(
            run("Format(\"0.0;(0.0)\", 12.34)", "form1.Total").unwrap(),
            "12.3"
        );
        assert_eq!(
            run("Format(\"HH:MM:SS\", 3661000)", "form1.Total").unwrap(),
            "01:01:01"
        );
        assert_eq!(
            run("Format(\"h:MM A\", 46800000)", "form1.Total").unwrap(),
            "1:00 PM"
        );
        assert_eq!(run("Round(Pi(), 4)", "form1.Total").unwrap(), "3.1416");
        assert_eq!(run("Round(Sin(Pi() / 6), 6)", "form1.Total").unwrap(), "0.5");
        assert_eq!(run("Round(Cos(Pi()), 6)", "form1.Total").unwrap(), "-1");
        assert_eq!(run("Round(Tan(0), 6)", "form1.Total").unwrap(), "0");
        assert_eq!(run("Round(Asin(1), 6)", "form1.Total").unwrap(), "1.570796");
        assert_eq!(run("Round(Acos(-1), 6)", "form1.Total").unwrap(), "3.141593");
        assert_eq!(run("Round(Atan(1), 6)", "form1.Total").unwrap(), "0.785398");
        assert_eq!(run("Round(Exp(1), 6)", "form1.Total").unwrap(), "2.718282");
        assert_eq!(run("Log(Exp(1))", "form1.Total").unwrap(), "1");
        assert_eq!(run("Sin(Null)", "form1.Total").unwrap(), "");
        assert!(run("Asin(2)", "form1.Total").is_err());
        assert!(run("Acos(-2)", "form1.Total").is_err());
        assert!(run("Log(0)", "form1.Total").is_err());
        assert!(run("Log(-1)", "form1.Total").is_err());
        assert!(run("Pi(1)", "form1.Total").is_err());
    }

    #[test]
    fn user_defined_functions_support_parameters_recursion_and_state_writes() {
        assert_eq!(
            run(
                "func add(a, b) do\n  return a + b\nendfunc\nadd(2, 3)",
                "form1.Total"
            )
            .unwrap(),
            "5"
        );
        assert_eq!(
            run(
                "func fact(n) do\n  if (n <= 1) then\n    return 1\n  endif\n  return n * fact(n - 1)\nendfunc\nfact(5)",
                "form1.Total"
            )
            .unwrap(),
            "120"
        );
        assert_eq!(
            run(
                "func sum_to(n) do\n  var i\n  var total\n  total = 0\n  for i = 1 upto n do\n    total = total + i\n  endfor\n  return total\nendfunc\nsum_to(10)",
                "form1.Total"
            )
            .unwrap(),
            "55"
        );
        assert_eq!(
            run(
                "func set_total(x) do\n  form1.Total = x\n  return x\nendfunc\nset_total(42)",
                "form1.Total"
            )
            .unwrap(),
            "42"
        );
        assert!(run("func add(a, b) do\n  return a + b\nendfunc\nadd(1)", "form1.Total").is_err());
        assert!(run(
            "func loop(n) do\n  return loop(n + 1)\nendfunc\nloop(0)",
            "form1.Total"
        )
        .is_err());
        assert_eq!(
            run(
                "func double(x) do\n  return x * 2\nendfunc\nvar r\nr = double(21)\nr",
                "form1.Total"
            )
            .unwrap(),
            "42"
        );
        assert_eq!(
            run(
                "add(20, 22)\nfunc add(a, b) do\n  return a + b\nendfunc",
                "form1.Total"
            )
            .unwrap(),
            "42"
        );
        assert_eq!(
            run(
                "func even(n) do\n  if (n = 0) then return 1 endif\n  return odd(n - 1)\nendfunc\nfunc odd(n) do\n  if (n = 0) then return 0 endif\n  return even(n - 1)\nendfunc\neven(10)",
                "form1.Total"
            )
            .unwrap(),
            "1"
        );
        assert_eq!(
            run(
                "do\n  form1.Total = 4\n  form1.Total = form1.Total + 3\nend",
                "form1.Total"
            )
            .unwrap(),
            "7"
        );
        assert_eq!(
            run(
                "if (false) then do form1.Total = 99 end endif\ndo form1.Total = 8 end",
                "form1.Total"
            )
            .unwrap(),
            "8"
        );
    }

    #[test]
    fn date_and_time_builtins_use_the_1900_serial_epoch() {
        assert_eq!(
            run("Date2Num(\"1/1/1900\", \"D/M/YYYY\")", "form1.Total").unwrap(),
            "1"
        );
        assert_eq!(
            run("Date2Num(\"03/15/96\", \"MM/DD/YY\")", "form1.Total").unwrap(),
            "35138"
        );
        assert_eq!(
            run(
                "Date2Num(\"96-08-20\", \"YY-MM-DD\", \"fr_FR\")",
                "form1.Total"
            )
            .unwrap(),
            "35296"
        );
        assert_eq!(run("IsoDate2Num(\"1900\")", "form1.Total").unwrap(), "1");
        assert_eq!(run("IsoDate2Num(\"1900-01\")", "form1.Total").unwrap(), "1");
        assert_eq!(
            run("IsoDate2Num(\"19960315T20:20:20\")", "form1.Total").unwrap(),
            "35138"
        );
        assert_eq!(
            run(
                "IsoDate2Num(\"2000-03-01\") - IsoDate2Num(\"20000201\")",
                "form1.Total"
            )
            .unwrap(),
            "29"
        );
        assert_eq!(
            run("Num2Date(1, \"DD/MM/YYYY\")", "form1.Total").unwrap(),
            "01/01/1900"
        );
        assert_eq!(
            run("Num2Date(35139, \"DD-MMM-YYYY\", \"de_DE\")", "form1.Total").unwrap(),
            "16-Mrz-1996"
        );
        assert_eq!(
            run("Num2Date(1, \"EEE, MMM D, YYYY\")", "form1.Total").unwrap(),
            "Mon, Jan 1, 1900"
        );
        assert_eq!(
            run(
                "Num2Date(IsoDate2Num(\"2002-09-01\"), \"EEEE, MMMM D, YYYY\")",
                "form1.Total"
            )
            .unwrap(),
            "Sunday, September 1, 2002"
        );
        assert_eq!(
            run("Num2Date(35139, \"EE, DD.MM.YYYY\", \"de_DE\")", "form1.Total").unwrap(),
            "Sa, 16.03.1996"
        );
        assert_eq!(
            run(
                "Num2Date(IsoDate2Num(\"2002-09-01\"), \"EEEE d MMMM yyyy\", \"fr_FR\")",
                "form1.Total"
            )
            .unwrap(),
            "dimanche 1 septembre 2002"
        );
        assert_eq!(
            run("Parse(\"d MMMM yyyy\", \"1 septembre 2002\")", "form1.Total").unwrap(),
            "2002-09-01"
        );
        assert_eq!(run("Num2Date(Date2Num(\"2000-03-01\", \"YYYY-MM-DD\") - Date2Num(\"2000-02-01\", \"YYYY-MM-DD\"))", "form1.Total").unwrap(), "1900-01-29");
        assert_eq!(
            run("Time2Num(\"00:00:01 GMT\", \"HH:MM:SS Z\")", "form1.Total").unwrap(),
            "1001"
        );
        assert_eq!(
            run("Num2Time(3600001, \"HH:MM:SS\")", "form1.Total").unwrap(),
            "01:00:00"
        );
    }

    #[test]
    fn aggregate_nested_references_and_resolve_node_read_repeated_instances() {
        assert_eq!(run("Sum(Items[*].V)", "form1.Total").unwrap(), "5");
        assert_eq!(run("Sum(Items.V)", "form1.Total").unwrap(), "5");
        assert_eq!(run("Avg(Items.V)", "form1.Total").unwrap(), "2.5");
        assert_eq!(run("Count(Items[*].V)", "form1.Total").unwrap(), "2");
        assert_eq!(run("form1.Items[1].V + 1", "form1.Total").unwrap(), "4");
        assert_eq!(
            run("xfa.resolveNode(\"Items[1].V\").rawValue", "form1.Total").unwrap(),
            "3"
        );
        assert_eq!(run("Exists(form1.Items[0].V)", "form1.Total").unwrap(), "1");
        assert_eq!(run("Exists(form1.Missing)", "form1.Total").unwrap(), "0");
        assert_eq!(run("this", "form1.Items[0].V").unwrap(), "2");
        assert_eq!(run("parent.V", "form1.Items[1].V").unwrap(), "3");
    }

    #[test]
    fn assignments_and_if_blocks_still_drive_calculate_results() {
        assert_eq!(
            run("if (Sum(Items[*].V) > 4) then this.rawValue = \"big\" else this.rawValue = \"small\" endif", "form1.Total").unwrap(),
            "big"
        );
        assert_eq!(
            run("this.rawValue = Round(7 / 2, 0)", "form1.Total").unwrap(),
            "4"
        );
        let entries = entries();
        let repeats = BTreeSet::from(["form1.Items".to_string()]);
        let mut state: BTreeMap<String, String> = BTreeMap::from([
            ("form1.Items[0].V".to_string(), "2".to_string()),
            ("form1.Items[1].V".to_string(), "3".to_string()),
            ("form1.Total".to_string(), "0".to_string()),
        ]);
        let defaults = state.clone();
        let mut writes = BTreeMap::new();
        let clock = crate::XfaFormCalcClock {
            date_serial: 1,
            time_millis: 0,
        };
        let mut host_call =
            |_: &str, _: &[String]| Err("host calls are disabled in this test".to_string());
        evaluate(
            "xfa.resolveNode(\"Items[1].V\").rawValue = 9",
            &entries,
            &repeats,
            "form1.Total",
            &mut state,
            &mut writes,
            &defaults,
            clock,
            &mut host_call,
        )
        .unwrap();
        assert_eq!(state.get("form1.Items[1].V").map(String::as_str), Some("9"));
        assert_eq!(state.get("form1.Items[0].V").map(String::as_str), Some("2"));
    }

    #[test]
    fn finance_builtins_match_reference_formulas_and_enforce_bounds() {
        assert_close(run_number("Apr(35000, 269.50, 360)"), 0.08515404566);
        assert_close(
            run_number("Apr(210000 * 0.75, 850 + 110, 25 * 26)"),
            0.07161332404,
        );
        assert_close(run_number("Cterm(0.10, 500000, 12000)"), 39.13224648502);
        assert_close(
            run_number("FV(400, 0.10 / 12, 30 * 12)"),
            904195.16991842445,
        );
        assert_close(run_number("fv(1000, 0.075 / 4, 10 * 4)"), 58791.96145535981);
        assert_close(
            run_number("Ipmt(30000, 0.085, 295.50, 7, 3)"),
            624.8839283142,
        );
        assert_close(
            run_number("IPmt(160000, 0.0475, 980, 24, 12)"),
            7103.80833569485,
        );
        assert_close(run_number("Ipmt(15000, 0.065, 65.50, 15, 1)"), 0.0);
        assert_close(run_number("NPV(0.065, 5000)"), 4694.83568075117);
        assert_close(
            run_number("NPV(0.10, 500, 1500, 4000, 10000)"),
            11529.60863329007,
        );
        assert_close(
            run_number("NPV(0.0275 / 12, 50, 60, 40, 100, 25)"),
            273.14193838457,
        );
        assert_close(run_number("NPV(0.1, Items[*].V)"), 2.0 / 1.1 + 3.0 / 1.21);
        assert_close(run_number("Pmt(25000, 0.085, 12)"), 3403.82145169876);
        assert_close(run_number("Pmt(5000, 0.01, 1)"), 5050.0);
        assert_close(run_number("Pmt(5000, 0.01, 1.5)"), 5050.0);
        assert_close(
            run_number("Pmt(30000.00, .085 / 12, 12 * 12)"),
            333.01666929435,
        );
        assert_close(run_number("Pmt(10000, .08 / 12, 10)"), 1037.03208935916);
        assert_close(
            run_number("Pmt(150000, 0.0475 / 12, 25 * 12)"),
            855.17604207164,
        );
        assert_close(run_number("Pmt(1000, 0, 10)"), 100.0);
        assert_close(
            run_number("PPmt(30000, 0.085, 295.50, 7, 3)"),
            261.6160716858,
        );
        assert_close(
            run_number("PPmt(160000, 0.0475, 980, 24, 12)"),
            4656.19166430515,
        );
        assert_close(run_number("PV(400, 0.10 / 12, 30 * 12)"), 45580.32799074439);
        assert_close(run_number("PV(1000, 0.075 / 4, 10 * 4)"), 27964.88770467326);
        assert_close(run_number("PV(100, 0, 10)"), 1000.0);
        assert_close(run_number("Rate(12000, 8000, 5)"), 0.0844717712);
        assert_close(
            run_number("Rate(10000, 0.25 * 5000, 4 * 12)"),
            0.04427378243,
        );
        assert_close(
            run_number("Term(2500, 0.0275 + 0.0025, 5000)"),
            1.97128786369,
        );
        assert_close(run_number("FV(100, 0, 10)"), 1000.0);
        assert_eq!(run("FV(null, 0.1, 10)", "form1.Total").unwrap(), "");

        for bad in [
            "Apr(2, 2, 2147483648)",
            "FV(2, 2, 2147483648)",
            "Pmt(2, 2, 99999997952)",
            "PV(2, 2, 2147483648)",
            "Rate(2, 2, 2147483648)",
            "Pmt(0, 0.1, 10)",
            "NPV(0, 1)",
            "Cterm(0, 1, 1)",
            "PPmt(15000, 0.065, 65.50, 15, 1)",
        ] {
            assert!(run(bad, "form1.Total").is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn date_time_clock_builtins_are_bounded_and_input_safe() {
        let clock = crate::XfaFormCalcClock {
            date_serial: 35139,
            time_millis: 3_600_001,
        };
        assert_eq!(
            run_with_clock("Date()", "form1.Total", clock).unwrap(),
            "35139"
        );
        assert_eq!(
            run_with_clock("Time()", "form1.Total", clock).unwrap(),
            "3600001"
        );
        assert_eq!(
            run("Num2GMTime(65593001, \"HH:MM:SS Z\")", "form1.Total").unwrap(),
            "18:13:13 GMT"
        );
        assert_eq!(
            run(
                "Num2GMTime(43993001, TimeFmt(4, \"de_DE\"), \"de_DE\")",
                "form1.Total"
            )
            .unwrap(),
            "12.13 Uhr GMT"
        );
        assert_eq!(
            run("Num2Time(3600001, \"h:MM A\")", "form1.Total").unwrap(),
            "1:00 AM"
        );
        assert_eq!(run("Time2Num(\"\", \"\", 1)", "form1.Total").unwrap(), "0");
        assert_eq!(
            run("Time2Num(\"not a time\", \"HH:MM:SS\")", "form1.Total").unwrap(),
            "0"
        );
        assert_eq!(
            run("Time2Num(\"00:00:00 GMT\", \"HH:MM:SS Z\")", "form1.Total").unwrap(),
            "1"
        );
        assert_eq!(
            run(
                "Time2Num(\"13:13:13 GMT\", \"HH:MM:SS Z\", \"fr_FR\")",
                "form1.Total"
            )
            .unwrap(),
            "47593001"
        );
        assert_eq!(
            run("IsoTime2Num(\"19960315T20:20:20.123\")", "form1.Total").unwrap(),
            "73220124"
        );
        assert_eq!(
            run("IsoTime2Num(\"00:00:00Z\")", "form1.Total").unwrap(),
            "1"
        );
        assert_eq!(
            run("IsoTime2Num(\"19960315\")", "form1.Total").unwrap(),
            "0"
        );
        assert_eq!(
            run("Date2Num(\"Mar 15, 1996\")", "form1.Total").unwrap(),
            "35138"
        );
        assert_eq!(
            run("Date2Num(\"1996-03-15\", \"QQQ\")", "form1.Total").unwrap(),
            "0"
        );
        assert_eq!(run("Num2Date(1e300)", "form1.Total").unwrap(), "");
        assert_eq!(
            run("Time2Num(\"1:2:3.\u{e9}\", \"HH:MM:SS\")", "form1.Total").unwrap(),
            "3723001"
        );
        assert_eq!(
            run("Date2Num(\"\u{e9}\", \"MMM\")", "form1.Total").unwrap(),
            "0"
        );
        assert_eq!(
            run("Date2Num(\"Ma\", \"MMM\")", "form1.Total").unwrap(),
            "0"
        );
    }

    #[test]
    fn additional_locale_month_and_weekday_names_format_and_parse() {
        assert_eq!(
            run(r#"Num2Date(37499, "d MMMM yyyy", "es_ES")"#, "form1.Total").unwrap(),
            "1 septiembre 2002"
        );
        assert_eq!(
            run(r#"Num2Date(37499, "d MMMM yyyy", "it_IT")"#, "form1.Total").unwrap(),
            "1 settembre 2002"
        );
        assert_eq!(
            run(r#"Num2Date(37499, "d MMMM yyyy", "pt_BR")"#, "form1.Total").unwrap(),
            "1 setembro 2002"
        );
        assert_eq!(
            run(r#"Num2Date(37499, "EEE d MMM yy", "nl_NL")"#, "form1.Total").unwrap(),
            "zo 1 sep 02"
        );
        assert_eq!(
            run(r#"Parse("d MMMM yyyy", "1 septiembre 2002")"#, "form1.Total").unwrap(),
            "2002-09-01"
        );
        assert_eq!(
            run(r#"Parse("EEE d MMM yy", "zo 1 sep 02")"#, "form1.Total").unwrap(),
            "2002-09-01"
        );
    }

    #[test]
    fn timezone_offset_drives_local_clock_rollover_and_zoned_formatting() {
        let late = crate::XfaFormCalcClock {
            date_serial: 35139,
            time_millis: 23 * 3_600_000 + 30 * 60_000,
        };
        assert_eq!(
            run_with_clock_and_offset("Date()", "form1.Total", late, 90).unwrap(),
            "35140"
        );
        assert_eq!(
            run_with_clock_and_offset("Time()", "form1.Total", late, 90).unwrap(),
            "3600000"
        );
        assert_eq!(
            run_with_clock_and_offset("Date()", "form1.Total", late, -60).unwrap(),
            "35139"
        );
        assert_eq!(
            run_with_clock_and_offset("Time()", "form1.Total", late, -60).unwrap(),
            "81000000"
        );
        let early = crate::XfaFormCalcClock {
            date_serial: 35139,
            time_millis: 30 * 60_000,
        };
        assert_eq!(
            run_with_clock_and_offset("Date()", "form1.Total", early, -60).unwrap(),
            "35138"
        );
        assert_eq!(
            run_with_clock_and_offset("Time()", "form1.Total", early, -60).unwrap(),
            "84600000"
        );

        let utc_0100 = crate::XfaFormCalcClock {
            date_serial: 35139,
            time_millis: 3_600_001,
        };
        assert_eq!(
            run_with_clock_and_offset(
                "Num2Time(Time(), \"HH:MM:SS Z\")",
                "form1.Total",
                utc_0100,
                330
            )
            .unwrap(),
            "06:30:00 GMT+05:30"
        );
        assert_eq!(
            run_with_clock_and_offset(
                "Num2GMTime(Time(), \"HH:MM:SS Z\")",
                "form1.Total",
                utc_0100,
                330
            )
            .unwrap(),
            "01:00:00 GMT"
        );
        assert_eq!(
            run_with_clock_and_offset("Num2Time(1, \"HH:MM:SS Z\")", "form1.Total", utc_0100, -240)
                .unwrap(),
            "00:00:00 GMT-04:00"
        );
        assert_eq!(
            run_with_clock_and_offset(
                "Time2Num(\"01:00:00 GMT\", \"HH:MM:SS Z\")",
                "form1.Total",
                utc_0100,
                330
            )
            .unwrap(),
            "23400001"
        );
        assert_eq!(
            run_with_clock_and_offset(
                "Time2Num(\"06:30:00\", \"HH:MM:SS Z\")",
                "form1.Total",
                utc_0100,
                330
            )
            .unwrap(),
            "23400001"
        );
        assert_eq!(
            run_with_clock_and_offset(
                "Format(\"HH:MM:SS Z\", Time())",
                "form1.Total",
                utc_0100,
                330
            )
            .unwrap(),
            "06:30:00 GMT+05:30"
        );
        assert_eq!(
            run_with_clock_and_offset(
                "Format(\"HH:MM:SS Z\", 3600001)",
                "form1.Total",
                utc_0100,
                -240
            )
            .unwrap(),
            "01:00:00 GMT-04:00"
        );
        assert_eq!(
            run_with_clock_and_offset(
                "Time2Num(\"01:00:00 GMT+02:00\", \"HH:MM:SS\")",
                "form1.Total",
                utc_0100,
                330
            )
            .unwrap(),
            "16200001"
        );
        assert_eq!(
            run_with_clock_and_offset(
                "IsoTime2Num(\"19960315T01:00:00Z\")",
                "form1.Total",
                utc_0100,
                330
            )
            .unwrap(),
            "23400001"
        );
        for source in [
            "01:00:00 GMT+25:00",
            "01:00:00 GMT+05:99",
            "01:00:00 GMT+ab",
            "01:00:00 +99",
        ] {
            let script = format!("Time2Num(\"{source}\", \"HH:MM:SS\")");
            assert_eq!(
                run_with_clock_and_offset(&script, "form1.Total", utc_0100, 330).unwrap(),
                "0",
                "{source}"
            );
        }

        assert_eq!(
            run_with_clock_and_offset("Date()", "form1.Total", late, 840).unwrap(),
            "35140"
        );
        for bad in [841, -841, 900, -1440, i32::MAX, i32::MIN] {
            let error =
                run_with_clock_and_offset("Date()", "form1.Total", utc_0100, bad).unwrap_err();
            assert!(error.contains("timezone offset"), "{bad}: {error}");
        }
    }

    #[test]
    fn bounded_foreach_return_and_exit_work() {
        assert_eq!(
            run(
                "var s = 0\nforeach v in Items[*].V do s = s + v endforeach\ns",
                "form1.Total"
            )
            .unwrap(),
            "5"
        );
        assert_eq!(
            run(
                "var s = 0\nforeach v in Items.V do s = s + v endforeach\ns",
                "form1.Total"
            )
            .unwrap(),
            "5"
        );
        assert_eq!(
            run(
                "var s = 0\nforeach v in form1.Items[0].V do s = s + v endforeach\ns",
                "form1.Total"
            )
            .unwrap(),
            "2"
        );
        assert_eq!(
            run(
                "var s = 0\nforeach v in Items[*].V do if (v == 3) then continue endif s = s + v endforeach\ns",
                "form1.Total"
            )
            .unwrap(),
            "2"
        );
        assert_eq!(
            run(
                "var s = 0\nforeach v in Items[*].V do if (v == 3) then break endif s = s + v endforeach\ns",
                "form1.Total"
            )
            .unwrap(),
            "2"
        );
        assert_eq!(
            run(
                "foreach v in Items[*].V do return v endforeach\n0",
                "form1.Total"
            )
            .unwrap(),
            "2"
        );
        assert_eq!(
            run(
                "for i = 1 upto 5 do if (i == 3) then return i * 10 endif endfor\n0",
                "form1.Total"
            )
            .unwrap(),
            "30"
        );
        assert_eq!(run("return 42", "form1.Total").unwrap(), "42");
        assert_eq!(run("return", "form1.Total").unwrap(), "");
        assert_eq!(
            run(
                "var s = 0\nforeach v in Items[*].V do s = s + v endforeach\nexit\ns + 100",
                "form1.Total"
            )
            .unwrap(),
            "5"
        );
        assert_eq!(run("exit", "form1.Total").unwrap(), "");
        assert!(run(r#"throw "boom""#, "form1.Total")
            .unwrap_err()
            .contains("boom"));
        assert!(run(r#"if (1 == 1) then throw "nested" endif"#, "form1.Total")
            .unwrap_err()
            .contains("nested"));
        assert!(run("foreach v in Missing do v endforeach", "form1.Total").is_err());
        assert!(run("foreach v in Items[*].V do v", "form1.Total").is_err());
    }

    #[test]
    fn host_functions_use_the_policy_hook_with_call_and_size_bounds() {
        fn evaluate_host<F>(source: &str, host_call: &mut F) -> Result<FormCalcOutcome, String>
        where
            F: FnMut(&str, &[String]) -> Result<String, String>,
        {
            let entries = entries();
            let repeats = BTreeSet::from(["form1.Items".to_string()]);
            let mut state: BTreeMap<String, String> =
                BTreeMap::from([("form1.Total".to_string(), "0".to_string())]);
            let defaults = state.clone();
            let mut writes = BTreeMap::new();
            evaluate(
                source,
                &entries,
                &repeats,
                "form1.Total",
                &mut state,
                &mut writes,
                &defaults,
                crate::XfaFormCalcClock {
                    date_serial: 1,
                    time_millis: 0,
                },
                host_call,
            )
        }

        let mut calls: Vec<(String, Vec<String>)> = Vec::new();
        let mut host = |function: &str, args: &[String]| {
            calls.push((function.to_string(), args.to_vec()));
            Ok(format!("<{function}:{}>", args.len()))
        };
        let outcome = evaluate_host(
            "Concat(Get(\"http://example.invalid/a\"), \
             Post(\"http://example.invalid/b\", \"data\", \"text/plain\"), \
             Put(\"http://example.invalid/c\", \"x\"))",
            &mut host,
        )
        .unwrap();
        assert_eq!(outcome.result.as_deref(), Some("<Get:1><Post:3><Put:2>"));
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].0, "Get");
        assert_eq!(calls[0].1, vec!["http://example.invalid/a".to_string()]);
        assert_eq!(calls[1].0, "Post");
        assert_eq!(calls[1].1.len(), 3);
        assert_eq!(calls[2].0, "Put");
        assert_eq!(
            calls[2].1,
            vec!["http://example.invalid/c".to_string(), "x".to_string()]
        );

        let source = "Concat(Get(\"1\"), Get(\"2\"), Get(\"3\"), Get(\"4\"), \
                      Get(\"5\"), Get(\"6\"), Get(\"7\"), Get(\"8\"), Get(\"9\"))";
        let mut count = 0usize;
        let mut counting = |_: &str, _: &[String]| {
            count += 1;
            Ok("x".to_string())
        };
        let error = evaluate_host(source, &mut counting).unwrap_err();
        assert!(error.contains("host calls"), "{error}");
        assert_eq!(count, MAX_XFA_FORMCALC_HOST_CALLS);

        let mut eval_calls = 0usize;
        let mut eval_host = |_: &str, _: &[String]| {
            eval_calls += 1;
            Ok("via-eval".to_string())
        };
        let outcome = evaluate_host(
            r#"Eval("Get(\"http://example.invalid/e\")")"#,
            &mut eval_host,
        )
        .unwrap();
        assert_eq!(outcome.result.as_deref(), Some("via-eval"));
        assert_eq!(eval_calls, 1);

        let mut denied = |_: &str, _: &[String]| Err("network disabled".to_string());
        let error = evaluate_host("Get(\"http://example.invalid\")", &mut denied).unwrap_err();
        assert!(error.contains("network disabled"), "{error}");
        let mut oversized =
            |_: &str, _: &[String]| Ok("x".repeat(MAX_XFA_FORMCALC_STRING_BYTES + 1));
        let error = evaluate_host("Get(\"http://example.invalid\")", &mut oversized).unwrap_err();
        assert!(error.contains("exceeds"), "{error}");
    }

    #[test]
    fn eval_parse_and_encoding_builtins_are_bounded() {
        assert_eq!(run(r#"Eval("10*3+5*4")"#, "form1.Total").unwrap(), "50");
        assert_eq!(run("Eval(10 * 3)", "form1.Total").unwrap(), "30");
        assert_eq!(
            run(r#"Eval("Concat(\"a\", \"b\")")"#, "form1.Total").unwrap(),
            "ab"
        );
        assert_eq!(
            run(r#"Eval("Sum(Items[*].V)")"#, "form1.Total").unwrap(),
            "5"
        );
        assert_eq!(
            run(r#"Eval("this.rawValue = 7")"#, "form1.Total").unwrap(),
            "7"
        );
        assert!(run(r#"Eval("1 +")"#, "form1.Total").is_err());
        assert_eq!(run("Eval(null)", "form1.Total").unwrap(), "");

        assert_eq!(
            run(r#"Parse("MMM D, YYYY", "Sep 1, 2002")"#, "form1.Total").unwrap(),
            "2002-09-01"
        );
        assert_eq!(
            run(r#"Parse("MMM D, YYYY", "Mar 15, 1996")"#, "form1.Total").unwrap(),
            "1996-03-15"
        );
        assert_eq!(
            run(r#"Parse("EEE, MMM D, YYYY", "Sun, Sep 1, 2002")"#, "form1.Total").unwrap(),
            "2002-09-01"
        );
        assert_eq!(
            run(r#"Parse("EEE, MMM D, YYYY", "Mon, Sep 1, 2002")"#, "form1.Total").unwrap(),
            ""
        );
        assert_eq!(
            run(r#"Parse("$9,999,999.99", "$1,234,567.89")"#, "form1.Total").unwrap(),
            "1234567.89"
        );
        assert_eq!(
            run(r#"Parse("0.00%", "50.00%")"#, "form1.Total").unwrap(),
            "0.5"
        );
        assert_eq!(
            run(r#"Parse("num{0.0%}", "-12.5%")"#, "form1.Total").unwrap(),
            "-0.125"
        );
        assert_eq!(
            run(r#"Parse("$9,999,999.99", "-$1,234,567.89")"#, "form1.Total").unwrap(),
            "-1234567.89"
        );
        assert_eq!(
            run(r#"Parse("$9,999,999.99", "$-1,234,567.89")"#, "form1.Total").unwrap(),
            "-1234567.89"
        );
        assert_eq!(
            run(r#"Parse("0.00", "(123.45)")"#, "form1.Total").unwrap(),
            "-123.45"
        );
        assert_eq!(
            run(r#"Parse("zzz,zz9.99", "1,234.50")"#, "form1.Total").unwrap(),
            "1234.5"
        );
        assert_eq!(
            run(r#"Parse("HH:MM:SS", "01:02:03")"#, "form1.Total").unwrap(),
            "01:02:03"
        );
        assert_eq!(
            run(r#"Parse("HH-MM-SS", "01-02-03")"#, "form1.Total").unwrap(),
            "01:02:03"
        );
        assert_eq!(
            run(r#"Parse("h:MM A", "1:02 PM")"#, "form1.Total").unwrap(),
            "13:02:00"
        );
        assert_eq!(
            run(r#"Parse("HH:MM:SS.f", "01:02:03.4")"#, "form1.Total").unwrap(),
            "01:02:03"
        );
        assert_eq!(
            run(r#"Parse("'at' HH:MM", "at 13:14")"#, "form1.Total").unwrap(),
            "13:14:00"
        );
        assert_eq!(
            run(r#"Parse("HH:MM:SS 'GMT'", "13:13:13 GMT")"#, "form1.Total").unwrap(),
            "13:13:13"
        );
        assert_eq!(
            run(r#"Parse("h:MM A", "12:02 AM")"#, "form1.Total").unwrap(),
            "00:02:00"
        );
        assert_eq!(
            run(r#"Parse("HH:MM Z", "13:14 GMT+05:30")"#, "form1.Total").unwrap(),
            "07:44:00"
        );
        assert_eq!(
            run_with_clock_and_offset(
                r#"Parse("HH:MM Z", "13:14 GMT+05:30")"#,
                "form1.Total",
                crate::XfaFormCalcClock { date_serial: 1, time_millis: 0 },
                120
            )
            .unwrap(),
            "09:44:00"
        );
        assert_eq!(
            run(r#"Parse("YYYY-MM-DDTHH:MM Z", "2002-09-01T13:14 GMT+05:30")"#, "form1.Total")
                .unwrap(),
            "2002-09-01T07:44:00"
        );
        assert_eq!(
            run(r#"Parse("YY-MM-DD", "29-01-02")"#, "form1.Total").unwrap(),
            "2029-01-02"
        );
        assert_eq!(
            run(r#"Parse("YY-MM-DD", "30-01-02")"#, "form1.Total").unwrap(),
            "1930-01-02"
        );
        assert_eq!(
            run(r#"Parse("MM/DD/YYYY|DD/MM/YYYY", "31/12/2023")"#, "form1.Total").unwrap(),
            "2023-12-31"
        );
        assert_eq!(
            run(r#"Parse("date{MM/DD/YYYY|DD/MM/YYYY}", "31/12/2023")"#, "form1.Total").unwrap(),
            "2023-12-31"
        );
        assert_eq!(
            run(r#"Parse("HH:MM:SS|HH:MM", "12:34")"#, "form1.Total").unwrap(),
            "12:34:00"
        );
        assert_eq!(
            run(r#"Format("0.00|0.0", 1.25)"#, "form1.Total").unwrap(),
            "1.25"
        );
        assert_eq!(
            run(r#"Parse("'at' HH:MM", "13:14")"#, "form1.Total").unwrap(),
            ""
        );
        assert_eq!(
            run(
                r#"Parse("YYYY-MM-DDTHH:MM:SS", "2002-09-01T12:30:45")"#,
                "form1.Total"
            )
            .unwrap(),
            "2002-09-01T12:30:45"
        );
        assert_eq!(
            run(r#"Parse("num{9.99}", "12.50")"#, "form1.Total").unwrap(),
            "12.5"
        );
        assert_eq!(
            run(r#"Parse("text{...}", "hello")"#, "form1.Total").unwrap(),
            "hello"
        );
        assert_eq!(
            run(r#"Parse("MMM D, YYYY", "not a date")"#, "form1.Total").unwrap(),
            ""
        );
        assert_eq!(
            run(
                r#"Parse("YYYY-MM-DD", "2023-02-30") == null"#,
                "form1.Total"
            )
            .unwrap(),
            "1"
        );

        assert_eq!(
            run(r#"Encode("X/~&^*<=>?|")"#, "form1.Total").unwrap(),
            "X%2f%7e%26%5e*%3c%3d%3e%3f%7c"
        );
        assert_eq!(
            run(r#"Encode("X/~&^*<=>?|", "url")"#, "form1.Total").unwrap(),
            "X%2f%7e%26%5e*%3c%3d%3e%3f%7c"
        );
        assert_eq!(
            run(r#"Encode("X/~&^*<=>?|", "xml")"#, "form1.Total").unwrap(),
            "X/~&amp;^*&lt;=&gt;?|"
        );
        assert_eq!(
            run(r#"Encode("X/~&^*<=>?|", "html")"#, "form1.Total").unwrap(),
            "X/~&amp;^*&lt;=&gt;?|"
        );
        assert_eq!(
            run(r#"Encode("a b&c", "url")"#, "form1.Total").unwrap(),
            "a%20b%26c"
        );
        assert_eq!(run(r#"Encode("õ", "url")"#, "form1.Total").unwrap(), "%f5");
        assert_eq!(
            run(r#"Encode("õ", "xml")"#, "form1.Total").unwrap(),
            "&#xf5;"
        );
        assert_eq!(
            run(r#"Encode("õ", "html")"#, "form1.Total").unwrap(),
            "&otilde;"
        );
        assert_eq!(run(r#"Encode(null, "url")"#, "form1.Total").unwrap(), "");
        assert_eq!(
            run(r#"Encode("hello", "base64")"#, "form1.Total").unwrap(),
            "aGVsbG8="
        );
        assert_eq!(
            run(r#"Decode("aGVsbG8=", "base64")"#, "form1.Total").unwrap(),
            "hello"
        );
        assert_eq!(
            run(r#"Encode("hi~", "hex")"#, "form1.Total").unwrap(),
            "68697e"
        );
        assert_eq!(
            run(r#"Decode("68697E", "hex")"#, "form1.Total").unwrap(),
            "hi~"
        );
        assert_eq!(
            run(r#"Encode("a \"b\" \\ \n\t", "json")"#, "form1.Total").unwrap(),
            "a \\\"b\\\" \\\\ \\n\\t"
        );
        assert_eq!(
            run(r#"Decode("a \\\"b\\\" \\\\ \\n\\t", "json")"#, "form1.Total")
                .unwrap(),
            "a \"b\" \\ \n\t"
        );
        assert_eq!(
            run(r#"Decode("\\u0041", "json")"#, "form1.Total").unwrap(),
            "A"
        );
        assert_eq!(
            run(r#"Decode("\\ud83d\\ude00", "json")"#, "form1.Total").unwrap(),
            "😀"
        );

        assert_eq!(
            run(r#"Decode("~%26^&*()_+|`{", "url")"#, "form1.Total").unwrap(),
            "~&^&*()_+|`{"
        );
        assert_eq!(run(r#"Decode("?%", "url")"#, "form1.Total").unwrap(), "");
        assert_eq!(run(r#"Decode("~%~~")"#, "form1.Total").unwrap(), "");
        assert_eq!(
            run(r#"Decode("abc&amp;def", "xml")"#, "form1.Total").unwrap(),
            "abc&def"
        );
        assert_eq!(
            run(
                r#"Decode("&#x0041;&AElig;&Aacute;", "html")"#,
                "form1.Total"
            )
            .unwrap(),
            "AÆÁ"
        );
        assert_eq!(
            run(r#"Decode("&#65;&#x42;", "html")"#, "form1.Total").unwrap(),
            "AB"
        );
        assert_eq!(
            run(
                r#"Decode("abc&NoneSuchButVeryLongIndeed;", "html")"#,
                "form1.Total"
            )
            .unwrap(),
            "abc"
        );
        assert_eq!(
            run(r#"Decode("xyz&#", "html")"#, "form1.Total").unwrap(),
            "xyz"
        );
        assert_eq!(
            run(r#"Decode("|&zzzzzz;|", "html")"#, "form1.Total").unwrap(),
            "||"
        );
        assert_eq!(run(r#"Decode("x", "json")"#, "form1.Total").unwrap(), "x");
    }

    #[test]
    fn parse_date_patterns_match_names_literals_and_validation() {
        assert_eq!(
            run(
                r#"Parse("date{d MMMM yyyy}", "1 février 2002")"#,
                "form1.Total"
            )
            .unwrap(),
            "2002-02-01"
        );
        assert_eq!(
            run(r#"Parse("d MMMM yyyy", "1 août 2002")"#, "form1.Total").unwrap(),
            "2002-08-01"
        );
        assert_eq!(
            run(r#"Parse("d MMMM yyyy", "15 März 2020")"#, "form1.Total").unwrap(),
            "2020-03-15"
        );
        assert_eq!(
            run(r#"Parse("d MMM yyyy", "1 févr. 2002")"#, "form1.Total").unwrap(),
            "2002-02-01"
        );
        assert_eq!(
            run(
                r#"Parse("EEE d MMM yyyy", "dim. 1 septembre 2002")"#,
                "form1.Total"
            )
            .unwrap(),
            "2002-09-01"
        );
        assert_eq!(
            run(
                r#"Parse("EEE d MMM yyyy", "lun. 1 septembre 2002")"#,
                "form1.Total"
            )
            .unwrap(),
            ""
        );
        assert_eq!(
            run(
                r#"Parse("EE, DD.MM.YYYY", "Sa, 16.03.1996")"#,
                "form1.Total"
            )
            .unwrap(),
            "1996-03-16"
        );
        assert_eq!(
            run(r#"Parse("date{MM/DD/YY}", "03/15/96")"#, "form1.Total").unwrap(),
            "1996-03-15"
        );
        assert_eq!(
            run(r#"Parse("date{MM/DD/YY}", "03/15/05")"#, "form1.Total").unwrap(),
            "2005-03-15"
        );
        assert_eq!(
            run(
                r#"Parse("d 'of' MMMM yyyy", "1 of September 2002")"#,
                "form1.Total"
            )
            .unwrap(),
            "2002-09-01"
        );
        assert_eq!(
            run(
                r#"Parse("d 'of' MMMM yyyy", "1 on September 2002")"#,
                "form1.Total"
            )
            .unwrap(),
            ""
        );
        assert_eq!(
            run(
                r#"Parse("YYYY'年'M'月'D'日'", "2020年1月2日")"#,
                "form1.Total"
            )
            .unwrap(),
            "2020-01-02"
        );
        assert_eq!(
            run(r#"Parse("DD.MM.YYYY", "01/02/2020")"#, "form1.Total").unwrap(),
            "2020-02-01"
        );
        assert_eq!(
            run(r#"Parse("YYYY-MM-DD", "2020.02.01")"#, "form1.Total").unwrap(),
            "2020-02-01"
        );
        assert_eq!(
            run(r#"Parse("YYYY-MM-DD", "2020-02-01extra")"#, "form1.Total").unwrap(),
            ""
        );
        assert_eq!(
            run(r#"Parse("YYYY 'x' MM", "2020 y 02")"#, "form1.Total").unwrap(),
            ""
        );
        assert_eq!(
            run(
                r#"Date2Num("2002-09-01", "") == Date2Num("2002-09-01")"#,
                "form1.Total"
            )
            .unwrap(),
            "1"
        );
    }

    #[test]
    fn parse_numeric_patterns_handle_decimal_commas_signs_and_exponents() {
        assert_eq!(
            run(r#"Parse("9.999,99", "1.234,56")"#, "form1.Total").unwrap(),
            "1234.56"
        );
        assert_eq!(
            run(r#"Parse("0,00", "12,5")"#, "form1.Total").unwrap(),
            "12.5"
        );
        assert_eq!(
            run(r#"Parse("0,00%", "12,5%")"#, "form1.Total").unwrap(),
            "0.125"
        );
        assert_eq!(
            run(r#"Parse("num{9.999,99}", "-1.234,5")"#, "form1.Total").unwrap(),
            "-1234.5"
        );
        assert_eq!(
            run(r#"Parse("$9,999", "$1,234")"#, "form1.Total").unwrap(),
            "1234"
        );
        assert_eq!(
            run(
                r#"Parse("$#,##0.00;($#,##0.00)", "($1,234.56)")"#,
                "form1.Total"
            )
            .unwrap(),
            "-1234.56"
        );
        assert_eq!(
            run(r#"Parse("$#,##0.00", "$(1,234.56)")"#, "form1.Total").unwrap(),
            "-1234.56"
        );
        assert_eq!(
            run(r#"Parse("$#,##0.00", "(1,234.56) EUR")"#, "form1.Total").unwrap(),
            "-1234.56"
        );
        assert_eq!(
            run(r#"Parse("0.00", "+12.5")"#, "form1.Total").unwrap(),
            "12.5"
        );
        assert_eq!(
            run(r#"Parse("0.00E+00", "1.25E+3")"#, "form1.Total").unwrap(),
            "1250"
        );
        assert_eq!(
            run(r#"Parse("0.00E+00", "2.5e-2")"#, "form1.Total").unwrap(),
            "0.025"
        );
        assert_eq!(
            run(r#"Parse("0.00E+00", "-1.25E+3")"#, "form1.Total").unwrap(),
            "-1250"
        );
        assert_eq!(
            run(r#"Parse("$#,##0.00", "$1,234.56")"#, "form1.Total").unwrap(),
            "1234.56"
        );
        assert_eq!(
            run(r#"Parse("$#,##0.00", "(1,234.56)")"#, "form1.Total").unwrap(),
            "-1234.56"
        );
    }

    #[test]
    fn parse_time_patterns_enforce_twelve_hour_and_literal_tokens() {
        assert_eq!(
            run(r#"Parse("h:MM A", "13:02 PM")"#, "form1.Total").unwrap(),
            ""
        );
        assert_eq!(
            run(r#"Parse("h:MM A", "0:02 AM")"#, "form1.Total").unwrap(),
            ""
        );
        assert_eq!(
            run(r#"Parse("h:MM A", "12:00 AM")"#, "form1.Total").unwrap(),
            "00:00:00"
        );
        assert_eq!(
            run(r#"Parse("h:MM A", "12:00 PM")"#, "form1.Total").unwrap(),
            "12:00:00"
        );
        assert_eq!(
            run(r#"Parse("h:MM A", "1:02 PM extra")"#, "form1.Total").unwrap(),
            ""
        );
        assert_eq!(
            run(
                r#"Parse("HH:MM:SS Z", "13:14:15 GMT-04:00")"#,
                "form1.Total"
            )
            .unwrap(),
            "17:14:15"
        );
        assert_eq!(
            run(r#"Parse("KK:MM", "24:05")"#, "form1.Total").unwrap(),
            "00:05:00"
        );
        assert_eq!(run(r#"Parse("KK:MM", "25:05")"#, "form1.Total").unwrap(), "");
    }

    #[test]
    fn unit_and_uuid_builtins_match_reference_conversions() {
        assert_eq!(run(r#"UnitType("36 in")"#, "form1.Total").unwrap(), "in");
        assert_eq!(
            run(r#"UnitType("2.54centimeters")"#, "form1.Total").unwrap(),
            "cm"
        );
        assert_eq!(run(r#"UnitType("picas")"#, "form1.Total").unwrap(), "pt");
        assert_eq!(run(r#"UnitType("2.cm")"#, "form1.Total").unwrap(), "cm");
        assert_eq!(
            run(r#"UnitType("2.zero cm")"#, "form1.Total").unwrap(),
            "in"
        );
        assert_eq!(
            run(r#"UnitType("kilometers")"#, "form1.Total").unwrap(),
            "in"
        );
        assert_eq!(run(r#"UnitType("2.5mm")"#, "form1.Total").unwrap(), "mm");
        assert_eq!(run(r#"UnitType("5mp")"#, "form1.Total").unwrap(), "mp");
        assert_eq!(run("UnitType(null)", "form1.Total").unwrap(), "");

        assert_close(run_number(r#"UnitValue("2in")"#), 2.0);
        assert_close(run_number(r#"UnitValue("2in", "cm")"#), 5.08);
        assert_close(run_number(r#"UnitValue("2in", "mm")"#), 50.8);
        assert_close(run_number(r#"UnitValue("1in", "points")"#), 72.0);
        assert_close(run_number(r#"UnitValue("72points", "in")"#), 1.0);
        assert_close(run_number(r#"UnitValue("25.4millimeters", "inches")"#), 1.0);
        assert_close(run_number(r#"UnitValue("6", "pt")"#), 432.0);
        assert_close(run_number(r#"UnitValue("1in", "mp")"#), 72000.0);
        assert_close(run_number(r#"UnitValue("10mm", "cm")"#), 1.0);
        assert_close(run_number(r#"UnitValue("1pc", "pt")"#), 12.0);
        assert_eq!(run("UnitValue(null)", "form1.Total").unwrap(), "");

        let uuid32 = run("Uuid()", "form1.Total").unwrap();
        assert_eq!(uuid32.len(), 32);
        assert!(uuid32
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_lowercase()));
        assert_eq!(uuid32.as_bytes()[12], b'4');
        assert!(matches!(uuid32.as_bytes()[16], b'8' | b'9' | b'A' | b'B'));
        assert_eq!(run("Uuid()", "form1.Total").unwrap(), uuid32);
        let uuid36 = run("Uuid(1)", "form1.Total").unwrap();
        assert_eq!(uuid36.len(), 36);
        assert_eq!(uuid36.matches('-').count(), 4);
        assert!(uuid36
            .chars()
            .filter(|ch| *ch != '-')
            .all(|ch| ch.is_ascii_hexdigit()));
        let combined = run(r#"Concat(Uuid(), "|", Uuid())"#, "form1.Total").unwrap();
        let (left, right) = combined.split_once('|').unwrap();
        assert_eq!(left.len(), 32);
        assert_eq!(right.len(), 32);
        assert_ne!(left, right);
        assert_eq!(run("Uuid(null)", "form1.Total").unwrap().len(), 32);
        assert_eq!(run("Uuid(0)", "form1.Total").unwrap().len(), 32);
    }

    #[test]
    fn iso8601_clock_parsing_is_validated() {
        let clock = crate::XfaFormCalcClock::from_iso8601("2002-09-01T12:30:45.5Z").unwrap();
        assert_eq!(clock.date_serial, 37499);
        assert_eq!(clock.time_millis, 12 * 3_600_000 + 30 * 60_000 + 45_500);
        assert_eq!(
            crate::XfaFormCalcClock::from_iso8601("2002-09-01")
                .unwrap()
                .time_millis,
            0
        );
        assert!(crate::XfaFormCalcClock::from_iso8601("2002-02-30").is_none());
        assert!(crate::XfaFormCalcClock::from_iso8601("2002-09-01T24:00:00").is_none());
        assert!(crate::XfaFormCalcClock::from_iso8601("2002-09-01T12:00:00.1234").is_none());
    }

    #[test]
    fn bounded_loops_locals_and_control_flow_work() {
        assert_eq!(run("var y = 8", "form1.Total").unwrap(), "8");
        assert_eq!(
            run(
                "var s = 0\nfor i = 1 upto 10 step 3 do s = s + i endfor\ns",
                "form1.Total"
            )
            .unwrap(),
            "22"
        );
        assert_eq!(
            run(
                "var s = 0\nfor i = 5 downto 1 do\n if (i == 2) then break endif\n s = s + i\nendfor\ns",
                "form1.Total"
            )
            .unwrap(),
            "12"
        );
        assert_eq!(
            run(
                "var i = 0\nvar s = 0\nwhile (i < 5) do\n i = i + 1\n if (i == 3) then continue endif\n s = s + i\nendwhile\ns",
                "form1.Total"
            )
            .unwrap(),
            "12"
        );
        assert_eq!(
            run(
                "var x = 3\nif (x > 2) then 10 elseif (x > 1) then 20 else 30 endif",
                "form1.Total"
            )
            .unwrap(),
            "10"
        );
        assert_eq!(
            run(
                "var x = 1\nif (x > 2) then 10 elseif (x > 0) then 20 else 30 endif",
                "form1.Total"
            )
            .unwrap(),
            "20"
        );
        assert_eq!(
            run(
                "var i = 0\nwhile (i < 4) do i = i + 1 endwhile\ni",
                "form1.Total"
            )
            .unwrap(),
            "4"
        );
        assert_eq!(
            run(
                "for i = 1 upto 2 do this.rawValue = Concat(this.rawValue, i) endfor",
                "form1.Total"
            )
            .unwrap(),
            "012"
        );
        assert_eq!(
            run(
                "var s = 0\nfor i = 1 upto 3 do for j = 1 upto 2 do s = s + i * j endfor endfor\ns",
                "form1.Total"
            )
            .unwrap(),
            "18"
        );
        assert!(run("break", "form1.Total").is_err());
        assert!(run("continue", "form1.Total").is_err());
        assert!(run("for i = 1 upto 3 step 0 do i endfor", "form1.Total").is_err());
        let error = run(
            "var i = 0\nwhile (i < 2000) do i = i + 1 endwhile\ni",
            "form1.Total",
        )
        .unwrap_err();
        assert!(error.contains("iterations"), "{error}");
        let error = run("while (1) do endwhile", "form1.Total").unwrap_err();
        assert!(error.contains("iterations"), "{error}");
        let script = (0..=MAX_XFA_FORMCALC_LOCALS)
            .map(|index| format!("var v{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let error = run(&script, "form1.Total").unwrap_err();
        assert!(error.contains("local variables"), "{error}");
    }

    #[test]
    fn eval_enforces_recursion_token_and_host_bounds() {
        let mut nested = "1".to_string();
        for _ in 0..(MAX_XFA_FORMCALC_EVAL_DEPTH + 2) {
            nested = format!(
                "Eval(\"{}\")",
                nested.replace('\\', "\\\\").replace('"', "\\\"")
            );
        }
        let error = run(&nested, "form1.Total").unwrap_err();
        assert!(
            error.contains("Eval") && error.contains("nested"),
            "{error}"
        );

        let long = format!("Eval(\"{}\")", "1+".repeat(MAX_XFA_FORMCALC_TOKENS) + "1");
        let error = run(&long, "form1.Total").unwrap_err();
        assert!(error.contains("FormCalc tokens"), "{error}");

        let error = run(
            r#"Eval("Get(\"http://example.invalid/x\")")"#,
            "form1.Total",
        )
        .unwrap_err();
        assert!(error.contains("host calls are disabled"), "{error}");
    }
}
