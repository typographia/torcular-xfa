use std::collections::{BTreeMap, BTreeSet};

use crate::som::{canonicalize_path, unindexed_path, PathEntry, MAX_SOM_INDEX};

pub(crate) const MAX_XFA_FORMCALC_TOKENS: usize = 8192;
pub(crate) const MAX_XFA_FORMCALC_STEPS: usize = 16_384;
pub(crate) const MAX_XFA_FORMCALC_DEPTH: usize = 32;
pub(crate) const MAX_XFA_FORMCALC_STRING_BYTES: usize = 256 * 1024;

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
enum Value {
    Text(String),
    Number(f64),
    Bool(bool),
    Null,
}

impl Value {
    fn text(&self) -> Result<String, String> {
        match self {
            Self::Text(value) => Ok(value.clone()),
            Self::Number(value) => Ok(format_number(*value)),
            Self::Bool(value) => Ok(if *value { "1" } else { "0" }.to_string()),
            Self::Null => Ok(String::new()),
        }
    }

    fn truthy(&self) -> bool {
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
        }
    }

    fn number(&self) -> Result<f64, String> {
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
        }
    }

    fn maybe_number(&self) -> Option<f64> {
        self.number().ok().filter(|value| value.is_finite())
    }
}

fn format_number(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    if value.fract() == 0.0 && value.abs() < 1e15 {
        return format!("{}", value as i64);
    }
    let mut text = format!("{value:.10}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

fn check_string(value: String) -> Result<String, String> {
    if value.len() > MAX_XFA_FORMCALC_STRING_BYTES {
        return Err(format!(
            "string value exceeds {MAX_XFA_FORMCALC_STRING_BYTES} bytes"
        ));
    }
    Ok(value)
}

fn tokenize(source: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = source.chars().collect();
    let mut index = 0usize;
    let mut tokens = Vec::new();
    let push = |tokens: &mut Vec<Token>, token: Token| -> Result<(), String> {
        if tokens.len() >= MAX_XFA_FORMCALC_TOKENS {
            return Err(format!(
                "script exceeds {MAX_XFA_FORMCALC_TOKENS} FormCalc tokens"
            ));
        }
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
            '+' | '-' | '*' | '/' | '%' | '=' | '<' | '>' | '&' | '!' | '(' | ')' | ',' | ';' | '.'
                | '[' | ']'
        ) {
            push(&mut tokens, Token::Symbol(ch.to_string()))?;
            index += 1;
            continue;
        }
        return Err(format!("unsupported FormCalc character {ch:?}"));
    }
    Ok(tokens)
}

struct Context<'a> {
    entries: &'a [PathEntry],
    repeatable_paths: &'a BTreeSet<String>,
    target_path: &'a str,
    state: &'a mut BTreeMap<String, String>,
    writes: &'a mut BTreeMap<String, String>,
    defaults: &'a BTreeMap<String, String>,
    reset_data: bool,
}

impl Context<'_> {
    fn read_reference(&self, raw: &str) -> Result<Value, String> {
        let key = canonicalize_path(raw, self.entries, self.target_path, self.repeatable_paths)
            .ok_or_else(|| format!("unknown FormCalc reference {raw:?}"))?;
        if let Some(value) = self.state.get(&key) {
            return Ok(Value::Text(value.clone()));
        }
        let plain = unindexed_path(&key);
        if let Some(value) = self.state.get(&plain) {
            return Ok(Value::Text(value.clone()));
        }
        Err(format!("unknown FormCalc reference {raw:?}"))
    }

    fn write_reference(&mut self, raw: &str, value: Value) -> Result<Value, String> {
        let key = canonicalize_path(raw, self.entries, self.target_path, self.repeatable_paths)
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
}

struct Interpreter<'a, 'b> {
    tokens: Vec<Token>,
    pos: usize,
    ctx: &'a mut Context<'b>,
    steps: usize,
    depth: usize,
}

impl Interpreter<'_, '_> {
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

    fn skip_separators(&mut self) {
        while matches!(self.peek(), Some(Token::Newline))
            || self.peek_symbol(";")
        {
            self.pos += 1;
        }
    }

    fn step(&mut self) -> Result<(), String> {
        self.steps += 1;
        if self.steps > MAX_XFA_FORMCALC_STEPS {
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
        let mut last = None;
        self.skip_separators();
        while self.peek().is_some() {
            self.step()?;
            if self.peek_keyword("if") {
                let value = self.parse_if()?;
                if value.is_some() {
                    last = value;
                }
            } else if self.looks_like_reset_call() {
                self.consume_reset_call()?;
            } else if self.looks_like_assignment() {
                let value = self.parse_assignment()?;
                last = Some(value);
            } else {
                let value = self.expression()?;
                last = Some(value);
            }
            self.skip_separators();
        }
        Ok(last)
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
            "if" | "then" | "else" | "endif" | "and" | "or" | "not" | "true" | "false" | "null"
        ) {
            return false;
        }
        let Some(end) = self.path_end(self.pos) else {
            return false;
        };
        matches!(self.tokens.get(end), Some(Token::Symbol(symbol)) if symbol == "=")
    }

    fn path_end(&self, start: usize) -> Option<usize> {
        let Some(Token::Ident(_)) = self.tokens.get(start) else {
            return None;
        };
        let mut index = start + 1;
        loop {
            match self.tokens.get(index) {
                Some(Token::Symbol(symbol)) if symbol == "." => {
                    match self.tokens.get(index + 1) {
                        Some(Token::Ident(_)) => index += 2,
                        _ => return None,
                    }
                }
                Some(Token::Symbol(symbol)) if symbol == "[" => {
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
                    match self.bump() {
                        Some(Token::Number(number)) => raw.push_str(&format_number(number)),
                        _ => return Err("malformed FormCalc index".to_string()),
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
        let raw = self.read_path_tokens()?;
        self.bump_symbol("=")?;
        let value = self.expression()?;
        self.ctx.write_reference(&raw, value)
    }

    fn parse_if(&mut self) -> Result<Option<Value>, String> {
        self.enter()?;
        let result = (|| {
            if !self.bump_keyword("if") {
                return Err("expected if".to_string());
            }
            let condition = self.expression()?;
            if !self.bump_keyword("then") {
                return Err("expected then".to_string());
            }
            let selected = condition.truthy();
            let then_value = if selected {
                self.parse_block(&["else", "endif"])?
            } else {
                self.skip_block(&["else", "endif"])?;
                None
            };
            let else_value = if selected {
                if self.bump_keyword("else") {
                    self.skip_block(&["endif"])?;
                }
                None
            } else if self.bump_keyword("else") {
                self.parse_block(&["endif"])?
            } else {
                None
            };
            if !self.bump_keyword("endif") {
                return Err("expected endif".to_string());
            }
            Ok(if selected { then_value } else { else_value })
        })();
        self.leave();
        result
    }

    fn skip_block(&mut self, stops: &[&str]) -> Result<(), String> {
        let mut nested_if = 0usize;
        self.skip_separators();
        while self.peek().is_some() {
            if nested_if == 0 && stops.iter().any(|keyword| self.peek_keyword(keyword)) {
                break;
            }
            if self.peek_keyword("if") {
                nested_if += 1;
                self.step()?;
                self.bump();
                continue;
            }
            if self.peek_keyword("endif") {
                if nested_if == 0 {
                    break;
                }
                nested_if -= 1;
                self.step()?;
                self.bump();
                continue;
            }
            self.step()?;
            self.bump();
        }
        Ok(())
    }

    fn parse_block(&mut self, stops: &[&str]) -> Result<Option<Value>, String> {
        let mut last = None;
        self.skip_separators();
        while self.peek().is_some()
            && !stops.iter().any(|keyword| self.peek_keyword(keyword))
        {
            self.step()?;
            if self.peek_keyword("if") {
                let value = self.parse_if()?;
                if value.is_some() {
                    last = value;
                }
            } else if self.looks_like_reset_call() {
                self.consume_reset_call()?;
            } else if self.looks_like_assignment() {
                let value = self.parse_assignment()?;
                last = Some(value);
            } else {
                let value = self.expression()?;
                last = Some(value);
            }
            self.skip_separators();
        }
        Ok(last)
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
                    _ => Value::Text(check_string(format!(
                        "{}{}",
                        left.text()?,
                        right.text()?
                    ))?),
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
                    return Err(format!("unsupported function {name}"));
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
                        let index = match self.bump() {
                            Some(Token::Number(number))
                                if number.fract() == 0.0
                                    && number >= 0.0
                                    && number <= MAX_SOM_INDEX as f64 =>
                            {
                                format_number(number)
                            }
                            _ => return Err("malformed FormCalc index".to_string()),
                        };
                        self.bump_symbol("]")?;
                        raw.push('[');
                        raw.push_str(&index);
                        raw.push(']');
                    } else {
                        break;
                    }
                }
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

pub(crate) fn evaluate(
    source: &str,
    entries: &[PathEntry],
    repeatable_paths: &BTreeSet<String>,
    target_path: &str,
    state: &mut BTreeMap<String, String>,
    writes: &mut BTreeMap<String, String>,
    defaults: &BTreeMap<String, String>,
) -> Result<FormCalcOutcome, String> {
    let tokens = tokenize(source)?;
    let mut ctx = Context {
        entries,
        repeatable_paths,
        target_path,
        state,
        writes,
        defaults,
        reset_data: false,
    };
    let mut interpreter = Interpreter {
        tokens,
        pos: 0,
        ctx: &mut ctx,
        steps: 0,
        depth: 0,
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
